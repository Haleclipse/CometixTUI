use crate::{
    canvas::{Canvas, CanvasSubviewMut, DamageRegion, ScrollHint},
    component::{ComponentHelperExt, Components, InstantiatedComponent},
    context::{Context, ContextStack, ExitOnCtrlCContext, SystemContext},
    element::ElementExt,
    multimap::AppendOnlyMultimap,
    props::AnyProps,
    terminal::{
        plan_terminal_canvas_diff, plan_terminal_scroll_hint_patch, terminal_scroll_hint_to_ansi,
        MockTerminalConfig, MockTerminalOutputStream, PendingTerminalFlush, PendingTerminalQuery,
        Terminal, TerminalCanvasDiffContext, TerminalCanvasDiffTarget, TerminalCanvasRepaintReason,
        TerminalDiffPlanning, TerminalEvents, TerminalQuery, TerminalScrollHintBounds,
        TerminalScrollHintPatchOptions, TerminalScrollHintPatchPlan,
        TerminalScrollHintPatchSkipReason, TerminalScrollHintRejection,
    },
};
use core::{
    any::Any,
    cell::{Ref, RefMut},
    pin::Pin,
    task::{self, Poll},
};
use futures::{
    future::{select, Either, FutureExt, LocalBoxFuture},
    stream::{Stream, StreamExt},
};
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    io,
    time::Duration,
};
use taffy::{
    AvailableSpace, Display, Layout, NodeId, Overflow, Point, Position, Rect, Size, Style,
    TaffyTree,
};

/// Maps to: CC `ink/styles.ts:406-418` `applyPositionStyles` — a box is
/// `absolute`, or `relative` for anything else. Taffy's default is `static`,
/// which ignores insets and is no containing block, a position CC's boxes
/// never have. Every style reaches the layout engine through here.
fn apply_position_styles(mut style: Style) -> Style {
    if style.position != Position::Absolute {
        style.position = Position::Relative;
    }
    style
}

pub(crate) struct UpdateContext<'a, 'w> {
    terminal: Option<&'a mut Terminal<'w>>,
    layout_engine: &'a mut LayoutEngine,
    did_clear_terminal_output: bool,
    force_full_repaint: bool,
    invalidate_prev_frame: bool,
    layout_invalidations: LayoutInvalidations,
}

/// How many Taffy cache invalidations one update pass issued, by entry point.
/// Each `set_style` / measure-func swap / `set_children` clears the node's
/// cache and its ancestors'; `set_children_same` counts the calls whose child
/// list had not changed. Reported by `IOCRAFT_DEBUG=layout`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LayoutInvalidations {
    set_style: usize,
    set_measure: usize,
    set_children: usize,
    set_children_same: usize,
}

impl LayoutInvalidations {
    fn add(&mut self, other: Self) {
        self.set_style += other.set_style;
        self.set_measure += other.set_measure;
        self.set_children += other.set_children;
        self.set_children_same += other.set_children_same;
    }
}

/// Opt-in gate for the profiling-only changed-cell count: an O(canvas) scan
/// that would otherwise dominate profiled frames on large sessions. Enable
/// with `IOCRAFT_DEBUG=cells` when the analysis actually needs per-frame
/// changed-cell numbers.
fn changed_cell_count_enabled() -> bool {
    #[cfg(test)]
    {
        match CHANGED_CELL_COUNT_TEST_OVERRIDE.with(|cell| cell.get()) {
            1 => return false,
            2 => return true,
            _ => {}
        }
    }
    crate::debug_env::diagnostics().cells
}

#[cfg(test)]
thread_local! {
    static CHANGED_CELL_COUNT_TEST_OVERRIDE: std::cell::Cell<u8> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_changed_cell_count_for_tests(enabled: Option<bool>) {
    CHANGED_CELL_COUNT_TEST_OVERRIDE.with(|cell| {
        cell.set(match enabled {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        })
    });
}

/// Callback invoked after a terminal render-loop frame when frame profiling is enabled.
pub type FrameProfileCallback<'a> = Box<dyn FnMut(RenderFrameProfile) + Send + 'a>;

/// Per-frame render-loop profiling event.
///
/// This is the Rust-native counterpart to CC Ink's `FrameEvent`: it reports
/// phase timings, repaint cause, canvas size, and retained-canvas change counts
/// without forcing any particular logging or analytics policy into the framework.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderFrameProfile {
    /// Total wall-clock duration of the frame.
    pub duration: Duration,
    /// Phase timings and counters collected for the frame.
    pub phases: RenderFramePhases,
    /// Repaint metadata for the frame, if terminal output was written.
    pub repaint: Option<DebugRepaintInfo>,
}

/// Phase timings and counters for one render-loop frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderFramePhases {
    /// Component update/reconciliation time.
    pub update: Duration,
    /// Layout calculation time.
    pub layout: Duration,
    /// Canvas drawing time.
    pub draw: Duration,
    /// Time spent counting retained-canvas changed cells for profiling.
    pub changed_cell_scan: Duration,
    /// Time spent evaluating repaint guards, including retained canvas equality.
    pub repaint_check: Duration,
    /// Terminal diff/write/cursor-positioning time.
    pub terminal_write: Duration,
    /// Number of retained-canvas rows scanned by the active diff planner.
    pub diff_rows_scanned: usize,
    /// Number of retained-canvas cells that differed from the previous frame.
    pub changed_cells: usize,
    /// Width of the rendered canvas in terminal cells.
    pub canvas_width: usize,
    /// Height of the rendered canvas in terminal rows.
    pub canvas_height: usize,
    /// Number of leaf measure-function invocations during layout — the
    /// counterpart of CC ink's per-frame `yogaMeasured` counter. A jump here
    /// on an otherwise idle frame means Taffy's measure cache missed.
    pub layout_measures: usize,
    /// Time spent rebuilding the mouse-event cell snapshot from the committed
    /// canvas (O(canvas) today; a candidate for damage-driven updates).
    pub event_snapshot: Duration,
    /// Time spent allocating/zeroing the frame's fresh canvas (O(canvas)).
    pub canvas_alloc: Duration,
    /// Time spent installing the new canvas as the retained previous frame,
    /// including dropping the old one (O(canvas) worst case).
    pub canvas_swap: Duration,
    /// Render-phase settle rounds taken this frame (push-wake only): extra
    /// same-frame update re-runs consuming update-phase state writes.
    pub settle_rounds: usize,
    /// Total live layout-engine nodes — the taffy counterpart of CC ink's
    /// per-frame `yogaLive` counter.
    pub layout_nodes: usize,
    /// Wall time of the whole synchronized-update section; total minus this
    /// is the loop's own bookkeeping, and this minus the summed inner phases
    /// exposes flush/wrapper overhead that has no phase of its own.
    pub sync_wrap: Duration,
}

/// Accumulator for [`RenderFrameProfile`] events.
///
/// Benchmark harnesses can pass [`RenderLoopFuture::on_frame_profile`](crate::RenderLoopFuture::on_frame_profile)
/// a closure that records into this struct and then compare totals, maxima, or
/// averages across renderer implementations. The helper is deliberately small
/// and deterministic: it does not sample clocks itself, spawn threads, write
/// logs, or depend on terminal mode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderFrameProfileStats {
    /// Number of frames recorded.
    pub frames: usize,
    /// Number of frames that wrote terminal output.
    pub repaint_frames: usize,
    /// Total wall-clock frame duration.
    pub total_duration: Duration,
    /// Maximum single-frame duration.
    pub max_duration: Duration,
    /// Total update/reconciliation time.
    pub total_update: Duration,
    /// Total layout time.
    pub total_layout: Duration,
    /// Total canvas draw time.
    pub total_draw: Duration,
    /// Total changed-cell profiling scan time.
    pub total_changed_cell_scan: Duration,
    /// Total repaint guard/equality-check time.
    pub total_repaint_check: Duration,
    /// Total terminal diff/write/cursor-positioning time.
    pub total_terminal_write: Duration,
    /// Total retained-canvas rows scanned by the active diff planner.
    pub total_diff_rows_scanned: usize,
    /// Maximum retained-canvas rows scanned by the active diff planner in any frame.
    pub max_diff_rows_scanned: usize,
    /// Sum of retained-canvas changed cells across frames.
    pub total_changed_cells: usize,
    /// Maximum retained-canvas changed cells in any frame.
    pub max_changed_cells: usize,
}

impl RenderFrameProfileStats {
    /// Records one frame profile.
    pub fn record(&mut self, event: &RenderFrameProfile) {
        self.frames = self.frames.saturating_add(1);
        if event.repaint.is_some() {
            self.repaint_frames = self.repaint_frames.saturating_add(1);
        }
        saturating_duration_add(&mut self.total_duration, event.duration);
        self.max_duration = self.max_duration.max(event.duration);
        saturating_duration_add(&mut self.total_update, event.phases.update);
        saturating_duration_add(&mut self.total_layout, event.phases.layout);
        saturating_duration_add(&mut self.total_draw, event.phases.draw);
        saturating_duration_add(
            &mut self.total_changed_cell_scan,
            event.phases.changed_cell_scan,
        );
        saturating_duration_add(&mut self.total_repaint_check, event.phases.repaint_check);
        saturating_duration_add(&mut self.total_terminal_write, event.phases.terminal_write);
        self.total_diff_rows_scanned = self
            .total_diff_rows_scanned
            .saturating_add(event.phases.diff_rows_scanned);
        self.max_diff_rows_scanned = self
            .max_diff_rows_scanned
            .max(event.phases.diff_rows_scanned);
        self.total_changed_cells = self
            .total_changed_cells
            .saturating_add(event.phases.changed_cells);
        self.max_changed_cells = self.max_changed_cells.max(event.phases.changed_cells);
    }

    /// Average frame duration, or zero when no frames were recorded.
    pub fn average_duration(&self) -> Duration {
        average_duration(self.total_duration, self.frames)
    }

    /// Average update/reconciliation time.
    pub fn average_update(&self) -> Duration {
        average_duration(self.total_update, self.frames)
    }

    /// Average layout time.
    pub fn average_layout(&self) -> Duration {
        average_duration(self.total_layout, self.frames)
    }

    /// Average canvas draw time.
    pub fn average_draw(&self) -> Duration {
        average_duration(self.total_draw, self.frames)
    }

    /// Average changed-cell profiling scan time.
    pub fn average_changed_cell_scan(&self) -> Duration {
        average_duration(self.total_changed_cell_scan, self.frames)
    }

    /// Average repaint guard/equality-check time.
    pub fn average_repaint_check(&self) -> Duration {
        average_duration(self.total_repaint_check, self.frames)
    }

    /// Average terminal write time.
    pub fn average_terminal_write(&self) -> Duration {
        average_duration(self.total_terminal_write, self.frames)
    }

    /// Average changed cell count per frame.
    pub fn average_changed_cells(&self) -> f64 {
        if self.frames == 0 {
            0.0
        } else {
            self.total_changed_cells as f64 / self.frames as f64
        }
    }

    /// Fraction of recorded frames that repainted terminal output.
    pub fn repaint_ratio(&self) -> f64 {
        if self.frames == 0 {
            0.0
        } else {
            self.repaint_frames as f64 / self.frames as f64
        }
    }
}

fn saturating_duration_add(total: &mut Duration, delta: Duration) {
    *total = total.checked_add(delta).unwrap_or(Duration::MAX);
}

fn average_duration(total: Duration, count: usize) -> Duration {
    if count == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(total.as_secs_f64() / count as f64)
    }
}

/// Reason a frame wrote terminal output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugRepaintReason {
    /// No previous frame existed, so the terminal needed an initial paint.
    FirstFrame,
    /// Application code cleared terminal output during update.
    TerminalCleared,
    /// Dynamic alternate-screen state changed and invalidated the previous buffer.
    AlternateScreenChanged,
    /// The terminal size changed.
    TerminalResized,
    /// The current canvas requested a full repaint.
    ForceFullRepaint,
    /// The current canvas carries explicit damage metadata.
    CurrentDamage,
    /// The previous retained canvas carried damage metadata that must be cleaned up.
    PreviousDamage,
    /// The logical retained canvas changed.
    CanvasChanged,
}

/// Debug repaint metadata for a frame that wrote terminal output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugRepaintInfo {
    /// Why the frame wrote terminal output.
    pub reason: DebugRepaintReason,
    /// Current canvas damage region, if any.
    pub damage: Option<DamageRegion>,
    /// Previous canvas damage region, if any.
    pub previous_damage: Option<DamageRegion>,
    /// Number of changed retained-canvas cells observed for this frame.
    pub changed_cells: usize,
    /// Width of the rendered canvas in terminal cells.
    pub canvas_width: usize,
    /// Height of the rendered canvas in terminal rows.
    pub canvas_height: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct RenderPhaseProfile {
    update: Duration,
    layout: Duration,
    draw: Duration,
    layout_measures: usize,
    canvas_alloc: Duration,
    settle_rounds: usize,
}

mod absolute_descendants;
mod dirty_tree;
mod layout_shift;
mod node_cache;
mod render_children;
mod render_node_to_output;
mod render_scrolled_children;
mod renderer_state;
mod scroll_fast_path;
pub(crate) mod wake;

pub use absolute_descendants::*;
pub use dirty_tree::*;
pub use layout_shift::*;
pub use node_cache::*;
pub use render_children::*;
pub use render_node_to_output::*;
pub use render_scrolled_children::*;
pub use renderer_state::*;
pub use scroll_fast_path::*;

/// Provides information and operations that low level component implementations may need to
/// utilize during the update phase.
pub struct ComponentUpdater<'a, 'b: 'a, 'c: 'a, 'w> {
    node_id: NodeId,
    transparent_layout: bool,
    skip_child_poll: bool,
    retained_children: bool,
    children: &'a mut Components,
    unattached_child_node_ids: &'a mut Vec<NodeId>,
    context: &'a mut UpdateContext<'b, 'w>,
    component_context_stack: &'a mut ContextStack<'c>,
    // Wake state of the component being updated: every child instantiated
    // during this update hangs its own state off it (dirty-path W2 parent
    // link), which also carries the shared route to the render loop.
    wake_parent: std::sync::Arc<wake::ComponentWakeState>,
}

impl<'a, 'b, 'c, 'w> ComponentUpdater<'a, 'b, 'c, 'w> {
    pub(crate) fn new(
        node_id: NodeId,
        children: &'a mut Components,
        unattached_child_node_ids: &'a mut Vec<NodeId>,
        context: &'a mut UpdateContext<'b, 'w>,
        component_context_stack: &'a mut ContextStack<'c>,
        wake_parent: std::sync::Arc<wake::ComponentWakeState>,
    ) -> Self {
        Self {
            node_id,
            transparent_layout: false,
            skip_child_poll: false,
            retained_children: false,
            children,
            unattached_child_node_ids,
            context,
            component_context_stack,
            wake_parent,
        }
    }

    /// Puts the terminal into raw mode if it isn't already, and returns a stream of terminal
    /// events.
    pub fn terminal_events(&mut self) -> Option<TerminalEvents> {
        self.context.terminal.as_mut().and_then(|t| t.events().ok())
    }

    /// Sends a CC Ink-style terminal query on the render output side band.
    ///
    /// Pair this with [`Self::flush_terminal_queries`] to resolve unsupported
    /// queries without timeouts. Sending a query starts the backend event stream
    /// so any parsed [`crate::TerminalEvent::Response`] values can be routed by
    /// the render loop into the query queue even when no component separately
    /// subscribes to input.
    pub fn send_terminal_query(
        &mut self,
        query: TerminalQuery,
    ) -> io::Result<Option<PendingTerminalQuery>> {
        if let Some(terminal) = self.context.terminal.as_mut() {
            terminal.send_terminal_query(query).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Sends the DA1 sentinel used to flush pending terminal queries.
    pub fn flush_terminal_queries(&mut self) -> io::Result<Option<PendingTerminalFlush>> {
        if let Some(terminal) = self.context.terminal.as_mut() {
            terminal.flush_terminal_queries().map(Some)
        } else {
            Ok(None)
        }
    }

    /// Returns whether the terminal input supports raw mode.
    pub fn is_terminal_raw_mode_supported(&self) -> bool {
        self.context
            .terminal
            .as_ref()
            .map(|t| t.is_raw_mode_supported())
            .unwrap_or(false)
    }

    /// Returns whether the terminal is in raw mode.
    pub fn is_terminal_raw_mode_enabled(&self) -> bool {
        self.context
            .terminal
            .as_ref()
            .map(|t| t.is_raw_mode_enabled())
            .unwrap_or(false)
    }

    /// Removes the currently rendered output from the terminal, e.g. to allow for the printing of
    /// output above the component.
    pub fn clear_terminal_output(&mut self) {
        if !self.context.did_clear_terminal_output {
            if let Some(terminal) = self.context.terminal.as_mut() {
                terminal.clear_canvas().unwrap();
            }
            self.context.did_clear_terminal_output = true;
        }
    }

    /// Clears the visible terminal screen while preserving scrollback, then treats
    /// the next canvas write as a fresh frame. This mirrors Ink's main-screen
    /// repaint path: no alternate screen, native terminal scrollback remains usable.
    pub fn clear_screen(&mut self) {
        if !self.context.did_clear_terminal_output {
            if let Some(terminal) = self.context.terminal.as_mut() {
                terminal.clear_screen().unwrap();
            }
            self.context.did_clear_terminal_output = true;
        }
    }

    /// Clears the full terminal screen and scrollback, then treats the next canvas
    /// write as a fresh frame.
    pub fn clear_terminal(&mut self) {
        if !self.context.did_clear_terminal_output {
            if let Some(terminal) = self.context.terminal.as_mut() {
                terminal.clear_terminal().unwrap();
            }
            self.context.did_clear_terminal_output = true;
        }
    }

    /// Requests a full repaint for the current frame. Unlike clearing helpers,
    /// this does not write to the terminal immediately; it marks the canvas so
    /// the backend refreshes every row during the normal frame commit. This is
    /// useful for one-shot recovery from contaminated retained output.
    pub fn force_full_repaint(&mut self) {
        self.context.force_full_repaint = true;
    }

    /// Marks the previously retained frame as untrustworthy without clearing the
    /// terminal. The next rendered canvas is tagged with full-screen damage,
    /// mirroring CC Ink's `invalidatePrevFrame()` / `prevFrameContaminated`
    /// path: all rows are considered during diffing, but scroll optimizations
    /// such as DECSTBM remain available.
    pub fn invalidate_previous_frame(&mut self) {
        self.context.invalidate_prev_frame = true;
    }

    /// Returns a mutable reference to the terminal, if we're in a terminal render loop.
    pub(crate) fn terminal_mut(&mut self) -> Option<&mut Terminal<'w>> {
        self.context.terminal.as_deref_mut()
    }

    #[doc(hidden)]
    pub fn component_context_stack(&self) -> &ContextStack<'c> {
        self.component_context_stack
    }

    /// Gets an immutable reference to context of the given type.
    pub fn get_context<T: Any>(&self) -> Option<Ref<'_, T>> {
        self.component_context_stack.get_context()
    }

    /// Gets a mutable reference to context of the given type.
    pub fn get_context_mut<T: Any>(&self) -> Option<RefMut<'_, T>> {
        self.component_context_stack.get_context_mut()
    }

    /// Sets the layout style of the current component.
    pub fn set_layout_style(&mut self, layout_style: taffy::style::Style) {
        let layout_style = apply_position_styles(layout_style);
        self.context.layout_invalidations.set_style += 1;
        // The measure function receives the style, so memoized results
        // may not survive a style change.
        if let Some(cx) = self
            .context
            .layout_engine
            .get_node_context_mut(self.node_id)
        {
            cx.measure_memo.clear();
        }
        self.context
            .layout_engine
            .set_style(self.node_id, layout_style)
            .expect("we should be able to set the style");
    }

    /// Sets the layout style only when it differs from the current style.
    ///
    /// This mirrors CC Ink's style equality guard: rebuilding an equivalent
    /// style value should not dirty layout or wake Taffy recomputation.
    /// Returns `true` when the style was changed.
    pub fn set_layout_style_if_changed(&mut self, layout_style: taffy::style::Style) -> bool {
        let layout_style = apply_position_styles(layout_style);
        if self
            .context
            .layout_engine
            .style(self.node_id)
            .is_ok_and(|current| current == &layout_style)
        {
            return false;
        }

        self.set_layout_style(layout_style);
        true
    }

    /// Sets the measure function of the current component, which is invoked to calculate the area
    /// that the component's content should occupy.
    pub fn set_measure_func(&mut self, measure_func: MeasureFunc) {
        self.context.layout_invalidations.set_measure += 1;
        let cx = self
            .context
            .layout_engine
            .get_node_context_mut(self.node_id)
            .expect("we should be able to get the node");
        cx.measure_func = Some(measure_func);
        cx.measure_memo.clear();
        self.context
            .layout_engine
            .mark_dirty(self.node_id)
            .expect("we should be able to mark the node as dirty");
    }

    /// If set to `true`, the layout of the current component will be transparent, meaning that
    /// children will effectively be direct descendants of the parent of the current component for
    /// layout purposes.
    pub fn set_transparent_layout(&mut self, transparent_layout: bool) {
        if transparent_layout {
            let transparent_style = Style {
                display: Display::None,
                ..Default::default()
            };
            if self
                .context
                .layout_engine
                .style(self.node_id)
                .is_ok_and(|current| current != &transparent_style)
            {
                self.context
                    .layout_engine
                    .set_style(self.node_id, transparent_style)
                    .expect("we should be able to set the style");
            }
        }
        self.transparent_layout = transparent_layout;
    }

    pub(crate) fn has_transparent_layout(&self) -> bool {
        self.transparent_layout
    }

    pub(crate) fn should_skip_child_poll(&self) -> bool {
        self.skip_child_poll
    }

    /// Whether this update retained its children without re-entering them
    /// (memo comparator matched and no retained child signaled a change).
    /// The draw phase uses this as the safety invariant for the retained-blit
    /// fast path: a retained subtree's output is cell-identical to the
    /// previous frame.
    pub(crate) fn did_retain_children(&self) -> bool {
        self.retained_children
    }

    /// Sets whether retained children should be polled while this component is idle.
    ///
    /// This is an explicit opt-in escape hatch for wrappers that intentionally
    /// freeze an offscreen subtree. Component and hook polling for the wrapper
    /// itself still runs so lifecycle state can recover when the wrapper thaws.
    pub fn set_skip_child_poll(&mut self, skip_child_poll: bool) {
        self.skip_child_poll = skip_child_poll;
    }

    /// Returns whether any retained child component signaled an internal change.
    ///
    /// Memo-like wrappers can use this to keep ordinary state/focus/input updates
    /// flowing even when their explicit props comparator says the wrapper inputs
    /// are unchanged.
    pub fn children_have_pending_change(&self) -> bool {
        self.children.has_pending_change()
    }

    /// Retains the current child component tree without updating child props.
    ///
    /// Memo-like transparent wrappers use this to keep retained child layout
    /// nodes attached to the parent layout tree when their comparator bails.
    pub fn retain_children(&mut self) {
        self.retained_children = true;
        let mut child_node_ids = Vec::new();
        for component in self.children.components.iter() {
            component.append_retained_layout_node_ids(&mut child_node_ids);
        }
        if self.transparent_layout {
            self.unattached_child_node_ids
                .extend(child_node_ids.iter().copied());
            Self::count_set_children(self.context, self.node_id, &[]);
            self.context
                .layout_engine
                .set_children(self.node_id, &[])
                .expect("we should be able to set the children");
        } else {
            Self::count_set_children(self.context, self.node_id, &child_node_ids);
            self.context
                .layout_engine
                .set_children(self.node_id, &child_node_ids)
                .expect("we should be able to set the children");
        }
    }

    // Takes the context field rather than `&mut self` so it can run inside
    // `update_children`'s closure, which already borrows other fields.
    fn count_set_children(
        context: &mut UpdateContext<'_, '_>,
        node_id: NodeId,
        children: &[NodeId],
    ) {
        let same = context
            .layout_engine
            .children(node_id)
            .map(|current| current == children)
            .unwrap_or(false);
        if same {
            context.layout_invalidations.set_children_same += 1;
        } else {
            context.layout_invalidations.set_children += 1;
        }
    }

    /// Updates the children of the current component.
    pub fn update_children<I, T>(&mut self, children: I, context: Option<Context>)
    where
        I: IntoIterator<Item = T>,
        T: ElementExt,
    {
        self.component_context_stack
            .with_context(context, |component_context_stack| {
                let mut used_components = AppendOnlyMultimap::default();

                let mut direct_child_node_ids = Vec::new();
                let child_node_ids = if self.transparent_layout {
                    &mut self.unattached_child_node_ids
                } else {
                    &mut direct_child_node_ids
                };

                for mut child in children {
                    let mut component: InstantiatedComponent =
                        match self.children.components.pop_front(child.key()) {
                            Some(component)
                                if component.component().type_id()
                                    == child.helper().component_type_id() =>
                            {
                                child_node_ids.push(component.node_id());
                                component
                            }
                            _ => {
                                let new_node_id = self
                                    .context
                                    .layout_engine
                                    .new_leaf_with_context(
                                        apply_position_styles(Style::default()),
                                        LayoutEngineNodeContext::for_component(
                                            child.helper().component_type_name(),
                                        ),
                                    )
                                    .expect("we should be able to add the node");
                                child_node_ids.push(new_node_id);
                                let h = child.helper();
                                InstantiatedComponent::new(
                                    new_node_id,
                                    child.props_mut(),
                                    h,
                                    wake::ComponentWakeState::new_child(&self.wake_parent),
                                )
                            }
                        };
                    component.update(
                        self.context,
                        child_node_ids,
                        component_context_stack,
                        child.props_mut(),
                    );

                    used_components.push_back(child.key().clone(), component);
                }

                Self::count_set_children(self.context, self.node_id, &direct_child_node_ids);
                self.context
                    .layout_engine
                    .set_children(self.node_id, &direct_child_node_ids)
                    .expect("we should be able to set the children");

                for component in self.children.components.iter() {
                    self.context
                        .layout_engine
                        .remove(component.node_id())
                        .expect("we should be able to remove the node");
                }
                self.children.components = used_components.into();
            });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeferredNoSelectRegion {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

struct DrawContext<'a> {
    layout_engine: &'a LayoutEngine,
    canvas: &'a mut Canvas,
    deferred_no_select: &'a mut Vec<DeferredNoSelectRegion>,
    /// Previous frame's committed canvas, when trustworthy (None after
    /// clear-terminal, resize, resume, or on the first frame). Enables the
    /// retained-blit fast path for memo-retained subtrees.
    prev_canvas: Option<&'a Canvas>,
}

/// Gate for the retained-blit draw fast path (B3-α): a memo-retained subtree
/// is cell-identical to its last draw, so it is blitted from the previous
/// canvas instead of re-drawn (CC Ink's clean-node blit). On by default since
/// an A/B against the full-traversal draw showed no visible cell difference
/// on a resumed 2M session (screen + scrollback, 13 interaction checkpoints);
/// `IOCRAFT_DISABLE=retained-blit` is the kill-switch.
fn retained_blit_enabled() -> bool {
    #[cfg(test)]
    {
        match RETAINED_BLIT_TEST_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
            1 => return false,
            2 => return true,
            _ => {}
        }
    }
    !crate::debug_env::disabled().retained_blit
}

/// 0 = no override, 1 = forced off, 2 = forced on. Tests cannot rely on the
/// process-wide OnceLock: whichever parallel test touches the gate first
/// would freeze it for the rest.
#[cfg(test)]
static RETAINED_BLIT_TEST_OVERRIDE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

#[cfg(test)]
pub(crate) fn set_retained_blit_for_tests(enabled: Option<bool>) {
    RETAINED_BLIT_TEST_OVERRIDE.store(
        match enabled {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Provides information and operations that low level component implementations may need to
/// utilize during the draw phase.
pub struct ComponentDrawer<'a> {
    node_id: NodeId,
    node_position: Point<i16>,
    node_size: Size<u16>,
    clip_rect: Rect<u16>,
    vertical_clip_active: bool,
    skip_children: bool,
    context: DrawContext<'a>,
}

impl ComponentDrawer<'_> {
    /// Union of the absolute canvas rectangles of `node_ids`, which must all
    /// be laid out as children of the current node (the transparent-wrapper
    /// case: a memo's retained layout nodes are exposed to — and positioned
    /// relative to — the wrapper's parent). Returns None when the union is
    /// empty or degenerate, or when any node's position resolves negative
    /// (clamped overlays cannot be blitted from cached coordinates).
    pub(crate) fn union_layout_rect(
        &self,
        node_ids: &[NodeId],
    ) -> Option<(usize, usize, usize, usize)> {
        let mut left = i32::MAX;
        let mut top = i32::MAX;
        let mut right = i32::MIN;
        let mut bottom = i32::MIN;
        for id in node_ids {
            let layout = self.context.layout_engine.layout(*id).ok()?;
            if layout.size.width <= 0.0 || layout.size.height <= 0.0 {
                continue;
            }
            let x = self.node_position.x as i32 + layout.location.x as i32;
            let y = self.node_position.y as i32 + layout.location.y as i32;
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + layout.size.width as i32);
            bottom = bottom.max(y + layout.size.height as i32);
        }
        if left == i32::MAX || left < 0 || top < 0 || right <= left || bottom <= top {
            return None;
        }
        Some((
            left as usize,
            top as usize,
            (right - left) as usize,
            (bottom - top) as usize,
        ))
    }

    /// Retained-blit fast path: copy this node's rectangle from the previous
    /// frame's canvas instead of re-drawing the subtree.
    ///
    /// The caller guarantees the subtree's output is cell-identical to the
    /// previous frame (memo comparator matched AND no retained child signaled
    /// a change — the same invariant CC Ink's clean-node blit relies on, where
    /// `!node.dirty` + unchanged layout short-circuits to
    /// `output.blit(prevScreen, ...)` in render-node-to-output.ts:452-480).
    /// This method owns the remaining safety guards:
    /// * gate is on, a trustworthy previous canvas exists;
    /// * the rectangle is fully inside both canvases (a clipped or shifted
    ///   node falls back to a normal draw);
    /// * the previous frame's cursor declaration is not inside the rectangle
    ///   (a blitted subtree runs no draw hooks, so it could not re-declare it).
    pub(crate) fn try_retained_blit(&mut self, rect: (usize, usize, usize, usize)) -> bool {
        if !retained_blit_enabled() {
            return false;
        }
        let Some(prev) = self.context.prev_canvas else {
            return false;
        };
        let (x, y, width, height) = rect;
        if width == 0 || height == 0 {
            return false;
        }
        let dst = &self.context.canvas;
        if x + width > dst.width()
            || y + height > dst.height()
            || x + width > prev.width()
            || y + height > prev.height()
        {
            return false;
        }
        // Clipped subtrees drew partially last frame; their cells cannot be
        // assumed representative of the full subtree. Fall back.
        if self.vertical_clip_active
            || (x as u16) < self.clip_rect.left
            || ((x + width) as u16) > self.clip_rect.right
            || (y as u16) < self.clip_rect.top
            || ((y + height) as u16) > self.clip_rect.bottom
        {
            return false;
        }
        if let Some(cursor) = prev.cursor_declaration() {
            let (cx, cy) = (cursor.x, cursor.y);
            if cx >= x && cx < x + width && cy >= y && cy < y + height {
                return false;
            }
        }
        // `prev` here is exactly the terminal diff baseline (the previous
        // committed frame). The copied rows count as written, as CC Ink's
        // `blitRegion` adds its rectangle to the damage its diff scans
        // (`ink/screen.ts`), but no forced-repaint damage is added: see
        // `Canvas::blit_region_from_baseline`.
        self.context
            .canvas
            .blit_region_from_baseline(prev, x, y, width, height);
        true
    }

    /// Gets the calculated layout of the current node.
    pub fn layout(&self) -> Layout {
        *self
            .context
            .layout_engine
            .layout(self.node_id)
            .expect("we should be able to get the layout")
    }

    /// Gets the style of the current node.
    pub fn style(&self) -> &Style {
        self.context
            .layout_engine
            .style(self.node_id)
            .expect("we should be able to get the style")
    }

    /// Gets the size of the component.
    pub fn size(&self) -> Size<u16> {
        self.node_size
    }

    /// Gets the drawable content size of the component, excluding padding and border.
    ///
    /// This mirrors CC Ink's `get-max-width.ts` helper, generalized to both
    /// axes: content width/height are the computed node size minus computed
    /// padding and border. Values saturate at zero.
    pub fn content_size(&self) -> Size<u16> {
        let layout = self.layout();
        Size {
            width: (layout.size.width
                - layout.padding.left
                - layout.padding.right
                - layout.border.left
                - layout.border.right)
                .max(0.0) as u16,
            height: (layout.size.height
                - layout.padding.top
                - layout.padding.bottom
                - layout.border.top
                - layout.border.bottom)
                .max(0.0) as u16,
        }
    }

    /// Gets the visible component size inside the current canvas clip.
    pub fn visible_size(&self) -> Size<u16> {
        let x = self.node_position.x as isize;
        let y = self.node_position.y as isize;
        let node_right = x + self.node_size.width as isize;
        let node_bottom = y + self.node_size.height as isize;
        let left = x.max(self.clip_rect.left as isize).max(0);
        let top = y.max(self.clip_rect.top as isize).max(0);
        let right = node_right.min(self.clip_rect.right as isize).max(0);
        let bottom = node_bottom.min(self.clip_rect.bottom as isize).max(0);
        Size {
            width: (right - left).max(0) as u16,
            height: (bottom - top).max(0) as u16,
        }
    }

    /// Gets the component size remaining before the root canvas edge.
    ///
    /// Text renderers use this to mirror CC Ink's `render-node-to-output.ts`
    /// clamp of `getMaxWidth(yogaNode)` to `output.width - x`. Yoga can compute
    /// an overflowing cross-axis width that is wider than the terminal canvas;
    /// wrapping against this clamped width keeps rendered line count consistent
    /// with the cells that can actually exist in the screen buffer.
    pub fn remaining_canvas_size(&self) -> Size<u16> {
        let x = self.node_position.x as isize;
        let y = self.node_position.y as isize;
        Size {
            width: (self.context.canvas.width() as isize - x)
                .max(0)
                .min(self.node_size.width as isize) as u16,
            height: (self.context.canvas.height() as isize - y)
                .max(0)
                .min(self.node_size.height as isize) as u16,
        }
    }

    /// Gets the position of the component relative to the top left of the canvas.
    pub fn canvas_position(&self) -> Point<i16> {
        self.node_position
    }

    pub(crate) fn clip_rect(&self) -> Rect<u16> {
        self.clip_rect
    }

    /// Requests that this frame be fully repainted even if the produced canvas
    /// is otherwise identical to the previous frame. Use this as a one-shot
    /// recovery path when previously rendered terminal cells may be contaminated
    /// by external output or post-render overlays.
    pub fn force_full_repaint(&mut self) {
        self.context.canvas.force_full_repaint();
    }

    /// Marks this component's current canvas bounds as damaged. Damaged rows
    /// are repainted even if their cells are otherwise equal to the previous
    /// frame, mirroring CC Ink's screen damage escape hatch for retained-output
    /// contamination.
    pub fn mark_damage(&mut self) {
        self.mark_damage_region(
            0,
            0,
            self.node_size.width as usize,
            self.node_size.height as usize,
        );
    }

    /// Marks a component-local rectangle as damaged. Coordinates are relative
    /// to this component's top-left canvas position.
    pub fn mark_damage_region(&mut self, x: usize, y: usize, width: usize, height: usize) {
        if width == 0 || height == 0 {
            return;
        }

        let node_width = self.node_size.width as usize;
        let node_height = self.node_size.height as usize;
        if x >= node_width || y >= node_height {
            return;
        }

        let local_left = x;
        let local_top = y;
        let local_right = x.saturating_add(width).min(node_width);
        let local_bottom = y.saturating_add(height).min(node_height);

        let abs_left = self.node_position.x as isize + local_left as isize;
        let abs_top = self.node_position.y as isize + local_top as isize;
        let abs_right = self.node_position.x as isize + local_right as isize;
        let abs_bottom = self.node_position.y as isize + local_bottom as isize;

        let clipped_left = abs_left.max(self.clip_rect.left as isize).max(0);
        let clipped_top = abs_top.max(self.clip_rect.top as isize).max(0);
        let clipped_right = abs_right.min(self.clip_rect.right as isize).max(0);
        let clipped_bottom = abs_bottom.min(self.clip_rect.bottom as isize).max(0);

        if clipped_right <= clipped_left || clipped_bottom <= clipped_top {
            return;
        }

        self.context.canvas.mark_damage(DamageRegion {
            x: clipped_left as usize,
            y: clipped_top as usize,
            width: (clipped_right - clipped_left) as usize,
            height: (clipped_bottom - clipped_top) as usize,
        });
    }

    /// Marks this component's current canvas bounds as excluded from fullscreen
    /// text selection. This mirrors CC Ink's `noSelect` metadata: it has no
    /// terminal output effect and is consumed by selection/copy overlays.
    pub fn mark_no_select(&mut self) {
        self.mark_no_select_region(
            0,
            0,
            self.node_size.width as usize,
            self.node_size.height as usize,
        );
    }

    /// Marks a component-local rectangle as excluded from fullscreen text selection.
    pub fn mark_no_select_region(&mut self, x: usize, y: usize, width: usize, height: usize) {
        self.mark_no_select_region_signed(x as isize, y as isize, width, height);
    }

    pub(crate) fn mark_no_select_region_signed(
        &mut self,
        x: isize,
        y: isize,
        width: usize,
        height: usize,
    ) {
        if width == 0 || height == 0 {
            return;
        }

        let clipped = self.clipped_canvas_region(x, y, width, height);
        self.canvas().mark_no_select_region(x, y, width, height);
        if let Some((x, y, width, height)) = clipped {
            // CC Ink's Output applies noSelect ops after writes and blits so
            // a parent <NoSelect> still wins when a clean child subtree is
            // restored from a cached/previous screen buffer. Keep the immediate
            // mark above so retained snapshots also preserve noSelect metadata,
            // then replay it before post-render overlays and at frame end.
            self.context
                .deferred_no_select
                .push(DeferredNoSelectRegion {
                    x,
                    y,
                    width,
                    height,
                });
        }
    }

    fn clipped_canvas_region(
        &self,
        x: isize,
        y: isize,
        width: usize,
        height: usize,
    ) -> Option<(usize, usize, usize, usize)> {
        let mut left = self.node_position.x as isize + x;
        let mut top = self.node_position.y as isize + y;
        let mut right = left + width as isize;
        let mut bottom = top + height as isize;

        left = left.max(self.clip_rect.left as isize).max(0);
        top = top.max(self.clip_rect.top as isize).max(0);
        right = right.min(self.clip_rect.right as isize).max(0);
        bottom = bottom.min(self.clip_rect.bottom as isize).max(0);

        if right <= left || bottom <= top {
            return None;
        }

        Some((
            left as usize,
            top as usize,
            (right - left) as usize,
            (bottom - top) as usize,
        ))
    }

    /// Declares that this component's fullscreen rows shifted vertically since
    /// the previous frame. The terminal renderer may turn this into a DECSTBM
    /// hardware scroll and then repaint the rows that changed.
    pub fn set_scroll_hint(&mut self, delta: i32) {
        if delta == 0 || self.node_size.height == 0 {
            return;
        }

        let canvas_width = self.context.canvas.width() as isize;
        if canvas_width <= 0 {
            return;
        }

        let abs_left = self.node_position.x as isize;
        let abs_right = self.node_position.x as isize + self.node_size.width as isize;
        let clipped_left = abs_left.max(self.clip_rect.left as isize).max(0);
        let clipped_right = abs_right
            .min(self.clip_rect.right as isize)
            .min(canvas_width)
            .max(0);
        if clipped_left != 0 || clipped_right < canvas_width {
            return;
        }

        let abs_top = self.node_position.y as isize;
        let abs_bottom = self.node_position.y as isize + self.node_size.height as isize;
        let clipped_top = abs_top.max(self.clip_rect.top as isize).max(0);
        let clipped_bottom = abs_bottom.min(self.clip_rect.bottom as isize).max(0);
        if clipped_bottom <= clipped_top {
            return;
        }

        self.context.canvas.set_scroll_hint(ScrollHint {
            top: clipped_top as usize,
            bottom: (clipped_bottom - 1) as usize,
            delta,
        });
    }

    /// Skips drawing this component's children for the current frame.
    ///
    /// This is intended for retained/cached subtree components that have
    /// already restored their child output into the canvas during
    /// `pre_component_draw`, mirroring CC Ink's clean-subtree blit fast path.
    pub fn skip_children(&mut self) {
        self.skip_children = true;
    }

    pub(crate) fn take_skip_children(&mut self) -> bool {
        let skip = self.skip_children;
        self.skip_children = false;
        skip
    }

    pub(crate) fn replay_deferred_no_select(&mut self) {
        // Re-apply queued noSelect regions without draining them. A later sibling
        // blit can still overwrite the bitmap, so ancestors/root replay the same
        // regions again before their post-render overlay hooks run.
        for region in self.context.deferred_no_select.iter().copied() {
            self.context.canvas.mark_no_select_region(
                region.x,
                region.y,
                region.width,
                region.height,
            );
        }
    }

    pub(crate) fn clear_deferred_no_select(&mut self) {
        self.context.deferred_no_select.clear();
    }

    /// Gets the root canvas for crate-level post-render hooks.
    pub(crate) fn root_canvas_mut(&mut self) -> &mut Canvas {
        self.context.canvas
    }

    /// Gets the region of the canvas that the component should be drawn to.
    pub fn canvas(&mut self) -> CanvasSubviewMut<'_> {
        self.context.canvas.subview_mut(
            self.node_position.x as _,
            self.node_position.y as _,
            self.clip_rect.left as _,
            self.clip_rect.top as _,
            self.clip_rect.right.saturating_sub(self.clip_rect.left) as _,
            self.clip_rect.bottom.saturating_sub(self.clip_rect.top) as _,
        )
    }

    /// Prepares to begin drawing a node by moving to the node's position and invoking the given
    /// closure.
    pub(crate) fn for_child_node_layout<F>(&mut self, node_id: NodeId, f: F)
    where
        F: FnOnce(&mut Self),
    {
        let old_node_id = self.node_id;
        let old_node_position = self.node_position;
        let old_node_size = self.node_size;
        let old_skip_children = self.skip_children;
        self.skip_children = false;
        self.node_id = node_id;
        let layout = self.layout();
        let mut next_position = Point {
            x: self.node_position.x + layout.location.x as i16,
            y: self.node_position.y + layout.location.y as i16,
        };
        if next_position.y < 0
            && self.style().position == Position::Absolute
            && !self.vertical_clip_active
        {
            // CC Ink's render-node-to-output.ts clamps negative screen-space Y
            // for absolute overlays so menus/tooltips that extend above the
            // viewport keep their top rows visible instead of clipping them.
            // iocraft's ScrollView uses an absolute child translated upward
            // inside an overflow-hidden viewport, so retain negative Y while
            // vertical clipping is active to preserve scroll-window semantics.
            next_position.y = 0;
        }
        self.node_position = next_position;
        self.node_size = Size {
            width: layout.size.width as u16,
            height: layout.size.height as u16,
        };
        f(self);
        let requested_skip_children = self.skip_children;
        self.node_id = old_node_id;
        self.node_position = old_node_position;
        self.node_size = old_node_size;
        self.skip_children = old_skip_children || requested_skip_children;
    }

    /// Returns whether this component is a zero-height box sharing a row with a sibling.
    ///
    /// CC Ink's `render-node-to-output.ts` uses this as a ghost-text guard for
    /// boxes whose Yoga height is squeezed to zero: if a later sibling paints on
    /// the same row, the zero-height box's children must not leave tail glyphs
    /// behind that sibling.
    pub(crate) fn zero_height_sibling_shares_y(&self) -> bool {
        let layout = self.layout();
        if layout.size.height != 0.0 {
            return false;
        }
        let Some(parent) = self.context.layout_engine.parent(self.node_id) else {
            return false;
        };
        let Ok(siblings) = self.context.layout_engine.children(parent) else {
            return false;
        };
        let Some(index) = siblings.iter().position(|sibling| *sibling == self.node_id) else {
            return false;
        };
        let my_top = layout.location.y;
        siblings[index + 1..]
            .iter()
            .chain(siblings[..index].iter().rev())
            .any(|sibling| {
                self.context
                    .layout_engine
                    .layout(*sibling)
                    .is_ok_and(|sibling_layout| sibling_layout.location.y == my_top)
            })
    }

    /// Prepares to begin drawing a node's children by shrinking the clipping rectangle if necessary.
    pub(crate) fn with_clip_rect_for_children<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Self),
    {
        let overflow = self.style().overflow;
        if overflow.x == Overflow::Visible && overflow.y == Overflow::Visible {
            // No need to do anything.
            f(self);
            return;
        }

        let old_clip_rect = self.clip_rect;
        let old_vertical_clip_active = self.vertical_clip_active;
        let layout = self.layout();
        // The node size is a u16; it must not pass through i16, or a size
        // past i16::MAX wraps negative and clips every child away.
        let boundary = |coordinate: i64| coordinate.clamp(0, i64::from(u16::MAX)) as u16;
        if overflow.x != Overflow::Visible {
            let x = i64::from(self.node_position.x);
            self.clip_rect.left = self
                .clip_rect
                .left
                .max(boundary(x + i64::from(layout.border.left as i32)));
            self.clip_rect.right = self.clip_rect.right.min(boundary(
                x + i64::from(self.node_size.width) - i64::from(layout.border.right as i32),
            ));
        }
        if overflow.y != Overflow::Visible {
            self.vertical_clip_active = true;
            let y = i64::from(self.node_position.y);
            self.clip_rect.top = self
                .clip_rect
                .top
                .max(boundary(y + i64::from(layout.border.top as i32)));
            self.clip_rect.bottom = self.clip_rect.bottom.min(boundary(
                y + i64::from(self.node_size.height) - i64::from(layout.border.bottom as i32),
            ));
        }
        f(self);
        self.clip_rect = old_clip_rect;
        self.vertical_clip_active = old_vertical_clip_active;
    }
}

/// The measure function of the current component, which is invoked to calculate the area that the
/// component's content should occupy.
///
/// Results are memoized per node on the known width and the available
/// width (see `MeasureMemo`), so a measure function must depend on nothing
/// else: not the known or available height, and not the style. Definite
/// widths must also be monotone: for any known or definite available width
/// at or above the width the function reports for a very wide definite
/// width, it must return that same size — the "nothing wraps above the
/// natural width" rule that lets a probe at a new width reuse the natural
/// size. (`AvailableSpace::MaxContent` may measure differently, e.g. keep
/// trailing spaces; it is not used for this rule.)
pub type MeasureFunc =
    Box<dyn Fn(Size<Option<f32>>, Size<AvailableSpace>, &Style) -> Size<f32> + Send>;

#[derive(Default)]
pub(crate) struct LayoutEngineNodeContext {
    measure_func: Option<MeasureFunc>,
    measure_memo: MeasureMemo,
    /// The component whose node this is, for `IOCRAFT_DEBUG=layout-dump`.
    component_name: Option<&'static str>,
}

impl LayoutEngineNodeContext {
    fn for_component(component_name: &'static str) -> Self {
        Self {
            component_name: Some(component_name),
            ..Self::default()
        }
    }
}

// Taffy probes a flex item with up to seven distinct (known, available)
// combinations per pass (min/max-content, the base-size, hypothetical-cross
// and final passes, each axis); match its own nine-entry measure cache so a
// pass never evicts what the next pass asks for.
const MEASURE_MEMO_SLOTS: usize = 9;

/// The inputs a measure function's result depends on: the known width and
/// the available width. Both height inputs are deliberately absent: see
/// [`MeasureMemo`]. A known height is folded into the result by
/// `compute_leaf_layout` after the measure function returns, so it never
/// changes what the function computes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct MeasureKey {
    known_width: u32,
    available_width: u32,
}

impl std::fmt::Debug for MeasureKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dim = |bits: u32| match bits {
            Self::NONE => "-".to_string(),
            Self::MIN_CONTENT => "min".to_string(),
            Self::MAX_CONTENT => "max".to_string(),
            bits => format!("{}", f32::from_bits(bits)),
        };
        write!(
            f,
            "kw={} aw={}",
            dim(self.known_width),
            dim(self.available_width)
        )
    }
}

impl MeasureKey {
    const NONE: u32 = u32::MAX;
    const MIN_CONTENT: u32 = u32::MAX - 1;
    const MAX_CONTENT: u32 = u32::MAX - 2;

    fn new(known: Size<Option<f32>>, available: Size<AvailableSpace>) -> Self {
        Self {
            known_width: known.width.map_or(Self::NONE, f32::to_bits),
            available_width: match available.width {
                AvailableSpace::Definite(value) => value.to_bits(),
                AvailableSpace::MinContent => Self::MIN_CONTENT,
                AvailableSpace::MaxContent => Self::MAX_CONTENT,
            },
        }
    }
}

/// The last results of a node's measure function, keyed on the known width
/// and the available width only.
///
/// Taffy keys every size probe on the full known dimensions and available
/// space, and a flex container hands its children its own height in both:
/// as their available height (the final pass passes `container_size`, the
/// hypothetical-cross pass the item's target main size) and, in some probes,
/// as a known height. On an inline canvas that height is the content
/// height, so every appended line changes the key of every leaf below it and
/// the whole tree re-measures: over 100k text measurements per frame on a
/// long session, two seconds a frame. Yoga's `canUseCachedMeasurement`
/// relaxes the height dimension for exactly this case, and Ink's text height
/// depends on width alone. No measure function in this crate reads either
/// height input, so a hit here returns what the function would have.
///
/// Cleared whenever the measure function or the node's style is replaced.
/// `IOCRAFT_DISABLE=measure-memo` bypasses it.
#[derive(Default)]
struct MeasureMemo {
    entries: [Option<(MeasureKey, Size<f32>)>; MEASURE_MEMO_SLOTS],
    next: usize,
    /// The size the measure function reports for a definite width wider than
    /// any terminal (`NATURAL_PROBE_WIDTH`): the node's natural size along
    /// the definite-width path. Computed on the first definite-width miss.
    natural: Option<Size<f32>>,
}

/// The definite width used to probe a node's natural size: wider than any
/// terminal, small enough that column arithmetic in a wrapper cannot
/// overflow. Deliberately not `AvailableSpace::MaxContent`, which text
/// measures along a different path (the raw content, trailing spaces kept).
const NATURAL_PROBE_WIDTH: f32 = u32::MAX as f32;

impl MeasureKey {
    /// The width the measure function will lay out against: the known width
    /// when given, else a definite available width. `None` for the
    /// min-content and max-content probes.
    fn effective_width(&self) -> Option<f32> {
        match (self.known_width, self.available_width) {
            (Self::NONE, Self::MIN_CONTENT | Self::MAX_CONTENT) => None,
            (Self::NONE, bits) => Some(f32::from_bits(bits)),
            (bits, _) => Some(f32::from_bits(bits)),
        }
    }
}

impl MeasureMemo {
    fn get(&self, key: MeasureKey) -> Option<Size<f32>> {
        if let Some((_, size)) = self
            .entries
            .iter()
            .flatten()
            .find(|(entry_key, _)| *entry_key == key)
        {
            return Some(*size);
        }
        self.natural_for(key)
    }

    /// Yoga's second `canUseCachedMeasurement` rule: a definite-width probe
    /// at or above the node's natural width sees the natural size, because
    /// nothing wraps or truncates. This is the contract documented on
    /// `MeasureFunc`; the width is floored the way the text components floor
    /// it before wrapping.
    fn natural_for(&self, key: MeasureKey) -> Option<Size<f32>> {
        let effective = key.effective_width()?.floor();
        self.natural.filter(|natural| natural.width <= effective)
    }

    fn store(&mut self, key: MeasureKey, size: Size<f32>) {
        self.entries[self.next] = Some((key, size));
        self.next = (self.next + 1) % MEASURE_MEMO_SLOTS;
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn keys(&self) -> Vec<MeasureKey> {
        self.entries.iter().flatten().map(|(key, _)| *key).collect()
    }
}

/// Newtype around [`TaffyTree`] that restores `Send`.
///
/// SAFETY: `TaffyTree` lost its `Send` implementation in taffy 0.8, solely because the
/// `calc()` feature stores type-erased `*const ()` handles inside style values
/// (`CompactLength`'s tagged-pointer representation). iocraft never constructs `calc()`
/// values — `TaffyTree`'s high-level API offers no way to do so, and every style we set
/// comes from `LayoutStyle`, which only produces `length`/`percent`/`auto` variants.
/// Therefore no actual pointer is ever stored, let alone dereferenced across threads.
///
/// This approach was endorsed by the taffy maintainer in
/// <https://github.com/ccbrown/iocraft/issues/119>. If iocraft ever exposes `calc()`,
/// this impl must be replaced with the generic-`Calc` mechanism tracked in
/// <https://github.com/DioxusLabs/taffy/pull/855>.
pub(crate) struct LayoutEngine(TaffyTree<LayoutEngineNodeContext>);

unsafe impl Send for LayoutEngine {}

impl LayoutEngine {
    pub fn new() -> Self {
        Self(TaffyTree::new())
    }
}

impl std::ops::Deref for LayoutEngine {
    type Target = TaffyTree<LayoutEngineNodeContext>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for LayoutEngine {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

struct Tree<'a> {
    layout_engine: LayoutEngine,
    wrapper_node_id: NodeId,
    root_component: InstantiatedComponent,
    root_component_props: AnyProps<'a>,
    system_context: SystemContext,
    root_view_event_context: crate::components::ViewFocusParentContext,
    // One animation clock per tree, provided at the root the way Ink's own
    // root `App` mounts `ClockProvider` (CC `ink/components/App.tsx:219`).
    clock: crate::components::Clock,
}

struct RenderOutput {
    canvas: Canvas,
    did_clear_terminal_output: bool,
    alternate_screen_changed: bool,
    phase_profile: RenderPhaseProfile,
}

impl<'a> Tree<'a> {
    fn new(mut props: AnyProps<'a>, helper: Box<dyn ComponentHelperExt>) -> Self {
        let mut layout_engine = LayoutEngine::new();
        let root_node_id = layout_engine
            .new_leaf_with_context(
                apply_position_styles(Style::default()),
                LayoutEngineNodeContext::for_component(helper.component_type_name()),
            )
            .expect("we should be able to add the root");
        let wrapper_node_id = layout_engine
            .new_with_children(apply_position_styles(Style::default()), &[root_node_id])
            .expect("we should be able to add the root");
        Self {
            layout_engine,
            wrapper_node_id,
            root_component: InstantiatedComponent::new(
                root_node_id,
                props.borrow(),
                helper,
                wake::ComponentWakeState::new_root(std::sync::Arc::new(
                    wake::RootWakeSlot::default(),
                )),
            ),
            root_component_props: props,
            system_context: SystemContext::new(),
            root_view_event_context: crate::components::ViewFocusParentContext::shared_root(),
            clock: crate::components::Clock::new(),
        }
    }

    fn render(
        &mut self,
        max_width: Option<usize>,
        mut terminal: Option<&mut Terminal<'_>>,
        profile_enabled: bool,
        prev_canvas: Option<&Canvas>,
    ) -> RenderOutput {
        self.system_context.begin_render_frame();
        let update_start = profile_enabled.then(std::time::Instant::now);
        let exit_on_ctrl_c = terminal
            .as_deref()
            .map(Terminal::exit_on_ctrl_c)
            .unwrap_or(true);
        // `ClockProvider` sets the clock's base tick from `useTerminalFocus`;
        // an unknown focus state counts as focused, as there.
        let terminal_focused = terminal
            .as_deref()
            .and_then(Terminal::terminal_focus_state)
            .unwrap_or(true);
        self.clock
            .set_tick_interval(crate::components::clock_context::tick_interval_for_focus(
                terminal_focused,
            ));
        let mut wrapper_child_node_ids = vec![self.root_component.node_id()];
        let mut did_clear_terminal_output = false;
        let mut force_full_repaint = false;
        let mut invalidate_prev_frame = false;
        // Render-phase update settling (push mode): an update body that writes
        // a State would otherwise schedule a whole extra frame just to let the
        // tree observe the new value — the frame renders with the stale value
        // and a follow-up frame converges. Re-running the update in the same
        // frame (React's render-phase update semantics) lets the frame commit
        // the settled values directly. Capped to avoid livelock on
        // pathological update-loops; the leftover change then simply schedules
        // a normal frame like today.
        let mut settle_rounds_left = if wake::push_wake_enabled() { 2 } else { 0 };
        let mut settle_rounds_taken = 0usize;
        let mut layout_invalidations = LayoutInvalidations::default();
        loop {
            wrapper_child_node_ids.truncate(1);
            let (did_clear, force_full, invalidate, invalidations) = {
                let mut context = UpdateContext {
                    terminal: terminal.as_deref_mut(),
                    layout_engine: &mut self.layout_engine,
                    did_clear_terminal_output: false,
                    force_full_repaint: false,
                    invalidate_prev_frame: false,
                    layout_invalidations: LayoutInvalidations::default(),
                };
                let mut component_context_stack = ContextStack::root(&mut self.system_context);
                // CC Ink dispatches hit-test/focus events from a single DOM root.
                // Seed an equivalent root event context for the whole iocraft tree so
                // transparent root components (Fragment, ContextProvider, etc.) share
                // one topmost click/hover registry instead of acting like independent
                // roots. The hovered set persists across frames like CC Ink's
                // `hoveredNodes`, while the per-frame hit registries are rebuilt below.
                self.root_view_event_context.begin_root_event_frame();
                component_context_stack.with_context(
                    Some(Context::owned(ExitOnCtrlCContext(exit_on_ctrl_c))),
                    |component_context_stack| {
                        component_context_stack.with_context(
                            Some(Context::owned(self.root_view_event_context.clone())),
                            |component_context_stack| {
                                component_context_stack.with_context(
                                    Some(Context::owned(self.clock.clone())),
                                    |component_context_stack| {
                                        self.root_component.update(
                                            &mut context,
                                            &mut wrapper_child_node_ids,
                                            component_context_stack,
                                            self.root_component_props.borrow(),
                                        );
                                    },
                                );
                            },
                        );
                    },
                );
                (
                    context.did_clear_terminal_output,
                    context.force_full_repaint,
                    context.invalidate_prev_frame,
                    context.layout_invalidations,
                )
            };
            layout_invalidations.add(invalidations);
            did_clear_terminal_output |= did_clear;
            force_full_repaint |= force_full;
            invalidate_prev_frame |= invalidate;
            if settle_rounds_left == 0 {
                break;
            }
            settle_rounds_left -= 1;
            if !self.root_component.settle_render_phase() {
                break;
            }
            settle_rounds_taken += 1;
        }
        let update_duration = update_start.map_or(Duration::ZERO, |start| start.elapsed());
        let layout_start = profile_enabled.then(std::time::Instant::now);
        let measure_invocations = std::cell::Cell::new(0usize);
        let measure_probes = std::cell::Cell::new(0usize);
        let measure_memo_enabled = !crate::debug_env::disabled().measure_memo;
        let layout_stats = crate::debug_env::diagnostics().layout;
        // `IOCRAFT_DEBUG=layout`: the first memo misses of each frame, with
        // the keys the node had, to tell a key that carries a variable from a
        // node that simply sees more distinct probes than it has slots.
        let miss_dump_left = std::cell::Cell::new(if layout_stats { 12usize } else { 0 });
        // Misses by memo state: empty (node new or just cleared), partial
        // (still filling), full (all slots held and the key still missed).
        let miss_empty = std::cell::Cell::new(0usize);
        let miss_partial = std::cell::Cell::new(0usize);
        let miss_full = std::cell::Cell::new(0usize);
        let dirty_before = layout_stats
            .then(|| count_dirty_layout_nodes(&self.layout_engine, self.wrapper_node_id));
        let alternate_screen_changed = terminal
            .as_deref_mut()
            .map(|term| {
                term.set_dynamic_alternate_screen(self.system_context.alternate_screen_request())
                    .unwrap()
            })
            .unwrap_or(false);
        let terminal_layout_height = terminal
            .as_ref()
            .and_then(|term| term.size().map(|(_, rows)| rows as usize));
        let fullscreen_size = terminal.as_ref().and_then(|term| {
            if term.is_fullscreen() {
                term.size()
                    .map(|(cols, rows)| (cols as usize, rows as usize))
            } else {
                None
            }
        });
        // Both set_children and set_style mark the wrapper dirty in Taffy,
        // which would make the root's dirty bit useless as a "layout inputs
        // changed" signal and defeat Taffy's layout caches. Skip the no-op
        // writes.
        let children_unchanged = self
            .layout_engine
            .children(self.wrapper_node_id)
            .map(|current| current == wrapper_child_node_ids)
            .unwrap_or(false);
        if !children_unchanged {
            self.layout_engine
                .set_children(self.wrapper_node_id, &wrapper_child_node_ids)
                .expect("we should be able to set the children");
        }
        let mut wrapper_style = apply_position_styles(Style::default());
        if let Some(max_width) = max_width {
            // Mirror CC Ink's root layout contract: when rendering to a
            // terminal, the root is laid out against the terminal columns, so
            // percentage widths and right/center alignment resolve against the
            // viewport instead of shrink-wrapping to content.
            wrapper_style.size.width = taffy::style::Dimension::length(max_width as f32);
        }
        if let Some((_, rows)) = fullscreen_size {
            // Alt-screen's screen buffer is exactly terminalRows tall. Make the
            // root layout definite as well, so percentage heights resolve
            // against the viewport just like CC Ink's <AlternateScreen> Box.
            wrapper_style.size.height = taffy::style::Dimension::length(rows as f32);
        }
        let wrapper_style_unchanged = self
            .layout_engine
            .style(self.wrapper_node_id)
            .map(|current| *current == wrapper_style)
            .unwrap_or(false);
        if !wrapper_style_unchanged {
            self.layout_engine
                .set_style(self.wrapper_node_id, wrapper_style)
                .expect("we should be able to set the wrapper style");
        }

        self.layout_engine
            .compute_layout_with_measure(
                self.wrapper_node_id,
                Size {
                    width: max_width
                        .map(|w| AvailableSpace::Definite(w as _))
                        .unwrap_or(AvailableSpace::MaxContent),
                    height: fullscreen_size
                        .map(|(_, rows)| AvailableSpace::Definite(rows as _))
                        .or_else(|| {
                            // CC Ink keeps terminalRows as the main-screen
                            // viewport while native scrollback still uses the
                            // rendered Yoga height. In iocraft/Taffy, supplying
                            // a definite terminal-height constraint keeps
                            // percentage/flex measurements stable without
                            // clamping canvas height outside alt-screen mode.
                            terminal_layout_height.map(|rows| AvailableSpace::Definite(rows as _))
                        })
                        .unwrap_or(AvailableSpace::MaxContent),
                },
                // taffy 0.14 (#1091): the measure closure receives LayoutInput
                // and returns LayoutOutput; compute_leaf_layout preserves the
                // old leaf-measurement behavior around our Size-based funcs.
                // `measure_invocations` counts the measure functions actually
                // run; probes answered by the node's MeasureMemo are counted
                // in `measure_probes`.
                |inputs, node_id, node_context, style| {
                    taffy::compute_leaf_layout(
                        inputs,
                        style,
                        |_, _| 0.0,
                        |known_dimensions, available_space| {
                            let Some(cx) = node_context else {
                                return Size::ZERO;
                            };
                            let Some(f) = cx.measure_func.as_ref() else {
                                return Size::ZERO;
                            };
                            measure_probes.set(measure_probes.get() + 1);
                            let key = MeasureKey::new(known_dimensions, available_space);
                            if measure_memo_enabled {
                                if let Some(size) = cx.measure_memo.get(key) {
                                    return size;
                                }
                                // First definite-width miss: learn the natural
                                // size once, so every later probe at or above
                                // it is answered without a measurement.
                                if key.effective_width().is_some()
                                    && cx.measure_memo.natural.is_none()
                                {
                                    measure_invocations.set(measure_invocations.get() + 1);
                                    cx.measure_memo.natural = Some(f(
                                        Size {
                                            width: None,
                                            height: None,
                                        },
                                        Size {
                                            width: AvailableSpace::Definite(NATURAL_PROBE_WIDTH),
                                            height: AvailableSpace::MaxContent,
                                        },
                                        style,
                                    ));
                                    if let Some(size) = cx.measure_memo.natural_for(key) {
                                        return size;
                                    }
                                }
                            }
                            if layout_stats {
                                let had = cx.measure_memo.keys();
                                let class = match had.len() {
                                    0 => &miss_empty,
                                    n if n >= MEASURE_MEMO_SLOTS - 2 => &miss_full,
                                    _ => &miss_partial,
                                };
                                class.set(class.get() + 1);
                                if miss_dump_left.get() > 0 && had.len() >= MEASURE_MEMO_SLOTS - 2 {
                                    miss_dump_left.set(miss_dump_left.get() - 1);
                                    eprintln!(
                                        "iocraft-memo-miss node={node_id:?} key={key:?} had={had:?}"
                                    );
                                }
                            }
                            measure_invocations.set(measure_invocations.get() + 1);
                            let size = f(known_dimensions, available_space, style);
                            if measure_memo_enabled {
                                cx.measure_memo.store(key, size);
                            }
                            size
                        },
                    )
                },
            )
            .expect("we should be able to compute the layout");

        if let Some((dirty, total)) = dirty_before {
            eprintln!(
                "iocraft-layout-stats measures={} probes={} miss_empty={} miss_partial={} miss_full={} dirty_before={}/{} set_style={} set_measure={} set_children={} set_children_same={} settle_rounds={}",
                measure_invocations.get(),
                measure_probes.get(),
                miss_empty.get(),
                miss_partial.get(),
                miss_full.get(),
                dirty,
                total,
                layout_invalidations.set_style,
                layout_invalidations.set_measure,
                layout_invalidations.set_children,
                layout_invalidations.set_children_same,
                settle_rounds_taken,
            );
        }

        debug_dump_layout_tree(&self.layout_engine, self.wrapper_node_id);
        let layout_duration = layout_start.map_or(Duration::ZERO, |start| start.elapsed());
        let draw_start = profile_enabled.then(std::time::Instant::now);
        let wrapper_layout = self
            .layout_engine
            .layout(self.wrapper_node_id)
            .expect("we should be able to get the wrapper layout");
        let canvas_width = fullscreen_size
            .map(|(cols, _)| cols)
            .unwrap_or(wrapper_layout.size.width as usize);
        let canvas_height = fullscreen_size
            .map(|(_, rows)| rows)
            .unwrap_or(wrapper_layout.size.height as usize);
        let canvas_alloc_start = profile_enabled.then(std::time::Instant::now);
        let mut canvas = Canvas::new(canvas_width, canvas_height);
        let canvas_alloc = canvas_alloc_start.map_or(Duration::ZERO, |start| start.elapsed());
        let mut deferred_no_select = Vec::new();
        let root_layout = self
            .layout_engine
            .layout(self.root_component.node_id())
            .expect("we should be able to get the root layout");
        {
            let mut drawer = ComponentDrawer {
                node_id: self.root_component.node_id(),
                node_position: Point {
                    x: root_layout.location.x as _,
                    y: root_layout.location.y as _,
                },
                node_size: Size {
                    width: root_layout.size.width as _,
                    height: root_layout.size.height as _,
                },
                clip_rect: Rect {
                    left: 0,
                    right: canvas_width as _,
                    top: 0,
                    bottom: canvas_height as _,
                },
                vertical_clip_active: false,
                skip_children: false,
                context: DrawContext {
                    layout_engine: &self.layout_engine,
                    canvas: &mut canvas,
                    deferred_no_select: &mut deferred_no_select,
                    // Invalidated alongside the render-loop's own prev_canvas
                    // (clear-terminal / resize / resume all pass None), so a
                    // blit can never copy from a stale or cleared frame.
                    prev_canvas: if invalidate_prev_frame || did_clear_terminal_output {
                        None
                    } else {
                        prev_canvas
                    },
                },
            };
            self.root_component.draw(&mut drawer);
            drawer.replay_deferred_no_select();
            drawer.clear_deferred_no_select();
        }
        if force_full_repaint {
            canvas.force_full_repaint();
        }
        // A layout shift adds no damage here. CC Ink damages the whole screen
        // on one (`ink.tsx`) because its diff scans only the damage; the row
        // diff here scans every row either frame wrote, which covers wherever
        // content moved from or to, and iocraft damage would force rewriting
        // rows whose cells did not change.
        if invalidate_prev_frame {
            canvas.mark_damage(DamageRegion {
                x: 0,
                y: 0,
                width: canvas.width(),
                height: canvas.height(),
            });
        }
        let draw_duration = draw_start.map_or(Duration::ZERO, |start| start.elapsed());
        RenderOutput {
            canvas,
            did_clear_terminal_output,
            alternate_screen_changed,
            phase_profile: RenderPhaseProfile {
                update: update_duration,
                layout: layout_duration,
                draw: draw_duration,
                layout_measures: measure_invocations.get(),
                canvas_alloc,
                settle_rounds: settle_rounds_taken,
            },
        }
    }

    async fn terminal_render_loop(
        &mut self,
        mut term: Terminal<'_>,
        throttle: Option<std::time::Duration>,
        mut frame_profile: Option<FrameProfileCallback<'_>>,
    ) -> io::Result<()> {
        term.start_event_stream()?;
        let mut prev_canvas: Option<Canvas> = None;
        let mut prev_terminal_size: Option<(u16, u16)> = None;
        let mut mouse_capture_enabled: Option<bool> = None;
        loop {
            // Self-healing: if the process was just resumed from suspension (Ctrl+Z
            // followed by `fg`), the shell has reset the terminal modes and overwritten
            // parts of the screen. Re-apply our modes and forget the previous canvas so
            // the next write is a full redraw rather than a row diff against content
            // that no longer exists.
            if term.take_resumed() {
                term.reinitialize_after_resume()?;
                prev_canvas = None;
                prev_terminal_size = None;
            }
            term.refresh_size();
            let terminal_size = term.size();
            let terminal_size_changed =
                prev_canvas.is_some() && prev_terminal_size != terminal_size;
            let profile_enabled = frame_profile.is_some();
            let frame_start = profile_enabled.then(std::time::Instant::now);
            let mut frame_phases = RenderFramePhases::default();
            let mut repaint = None;
            let sync_wrap_start = profile_enabled.then(std::time::Instant::now);
            term.synchronized_update(|mut term| {
                let mut output = self.render(
                    terminal_size.map(|(w, _)| w as usize),
                    Some(&mut term),
                    profile_enabled,
                    if terminal_size_changed {
                        None
                    } else {
                        prev_canvas.as_ref()
                    },
                );
                let terminal_diff_planning = term.canvas_diff_planning();
                let (should_repaint, repaint_reason, changed_cells, diff_rows_scanned) =
                    if matches!(
                        terminal_diff_planning,
                        TerminalDiffPlanning::SinglePass { .. }
                    ) {
                        let repaint_check_start = profile_enabled.then(std::time::Instant::now);
                        let plan = plan_terminal_canvas_diff(
                            prev_canvas.as_ref(),
                            &output.canvas,
                            terminal_diff_planning,
                            TerminalCanvasDiffContext {
                                terminal_cleared: output.did_clear_terminal_output,
                                alternate_screen_changed: output.alternate_screen_changed,
                                terminal_size_changed,
                                target: if term.is_fullscreen() {
                                    TerminalCanvasDiffTarget::Fullscreen
                                } else {
                                    TerminalCanvasDiffTarget::MainScreen
                                },
                            },
                        );
                        frame_phases.repaint_check =
                            repaint_check_start.map_or(Duration::ZERO, |start| start.elapsed());
                        (
                            plan.should_repaint,
                            plan.reason
                                .map(debug_repaint_reason_from_terminal_plan)
                                .unwrap_or(DebugRepaintReason::CanvasChanged),
                            plan.changed_cells.unwrap_or(0),
                            plan.rows_scanned,
                        )
                    } else {
                        let changed_cell_scan_start = profile_enabled.then(std::time::Instant::now);
                        // The observer-effect trap: this O(canvas) scan exists
                        // only for profiling and was dominating profiled frames
                        // (~5.8ms on a 380k-cell resumed session). Gate it so
                        // frame logs stay cheap unless cell counts are asked
                        // for explicitly.
                        let changed_cells = if profile_enabled && changed_cell_count_enabled() {
                            count_changed_cells(prev_canvas.as_ref(), &output.canvas)
                        } else {
                            0
                        };
                        frame_phases.changed_cell_scan =
                            changed_cell_scan_start.map_or(Duration::ZERO, |start| start.elapsed());
                        let repaint_check_start = profile_enabled.then(std::time::Instant::now);
                        let should_repaint = output.did_clear_terminal_output
                            || output.alternate_screen_changed
                            || terminal_size_changed
                            || output.canvas.should_force_full_repaint()
                            || output.canvas.has_damage()
                            || prev_canvas
                                .as_ref()
                                .is_some_and(|canvas| canvas.has_damage())
                            || prev_canvas.as_ref() != Some(&output.canvas);
                        frame_phases.repaint_check =
                            repaint_check_start.map_or(Duration::ZERO, |start| start.elapsed());
                        (
                            should_repaint,
                            classify_debug_repaint_reason(
                                &output,
                                prev_canvas.as_ref(),
                                terminal_size_changed,
                            ),
                            changed_cells,
                            0,
                        )
                    };
                debug_log_render_frame(
                    &output,
                    prev_canvas.as_ref(),
                    terminal_size,
                    terminal_size_changed,
                    changed_cells,
                );
                let previous_damage = prev_canvas.as_ref().and_then(Canvas::damage_region);
                if should_repaint {
                    repaint = Some(DebugRepaintInfo {
                        reason: repaint_reason,
                        damage: output.canvas.damage_region(),
                        previous_damage,
                        changed_cells,
                        canvas_width: output.canvas.width(),
                        canvas_height: output.canvas.height(),
                    });
                    let write_start = profile_enabled.then(std::time::Instant::now);
                    let prev =
                        if output.did_clear_terminal_output || output.alternate_screen_changed {
                            None
                        } else {
                            prev_canvas.as_ref()
                        };
                    term.write_canvas_after_repaint_check(prev, &output.canvas)?;
                    // Position (or hide) the physical cursor after the frame has been
                    // committed, so IMEs and screen readers can anchor to the caret of
                    // a focused text input.
                    term.position_cursor(output.canvas.cursor_declaration())?;
                    frame_phases.terminal_write =
                        write_start.map_or(Duration::ZERO, |start| start.elapsed());
                }
                frame_phases.update = output.phase_profile.update;
                frame_phases.layout = output.phase_profile.layout;
                frame_phases.draw = output.phase_profile.draw;
                frame_phases.layout_measures = output.phase_profile.layout_measures;
                frame_phases.canvas_alloc = output.phase_profile.canvas_alloc;
                frame_phases.settle_rounds = output.phase_profile.settle_rounds;
                frame_phases.layout_nodes = self.layout_engine.total_node_count();
                frame_phases.diff_rows_scanned = diff_rows_scanned;
                frame_phases.changed_cells = changed_cells;
                frame_phases.canvas_width = output.canvas.width();
                frame_phases.canvas_height = output.canvas.height();
                output.canvas.clear_force_full_repaint();
                // Keep damage on the retained previous canvas. CC Ink's
                // diffEach unions prev.damage with next.damage so cleanup
                // frames still scan regions dirtied by the last render, while
                // Canvas equality ignores damage so this does not wake idle
                // renders by itself.
                let canvas_swap_start = profile_enabled.then(std::time::Instant::now);
                prev_canvas = Some(output.canvas);
                frame_phases.canvas_swap =
                    canvas_swap_start.map_or(Duration::ZERO, |start| start.elapsed());
                if let Some(canvas) = prev_canvas.as_ref() {
                    let snapshot_start = profile_enabled.then(std::time::Instant::now);
                    term.set_event_cell_snapshot(canvas);
                    frame_phases.event_snapshot =
                        snapshot_start.map_or(Duration::ZERO, |start| start.elapsed());
                }
                prev_terminal_size = terminal_size;
                Ok(())
            })?;
            frame_phases.sync_wrap =
                sync_wrap_start.map_or(Duration::ZERO, |start| start.elapsed());
            if let (Some(callback), Some(start)) = (frame_profile.as_mut(), frame_start) {
                callback(RenderFrameProfile {
                    duration: start.elapsed(),
                    phases: frame_phases,
                    repaint,
                });
            }
            let last_frame = std::time::Instant::now();
            if let Some(requested) = self.system_context.mouse_capture() {
                if mouse_capture_enabled != Some(requested) {
                    if requested {
                        term.enable_mouse_capture()?;
                    } else {
                        term.disable_mouse_capture()?;
                    }
                    mouse_capture_enabled = Some(requested);
                }
            }
            if let Some(flags) = self.system_context.keyboard_enhancement_flags() {
                term.set_keyboard_enhancement_flags(flags)?;
            }
            if let Some(request) = self.system_context.take_terminal_handoff() {
                // Terminal ownership handoff: release modes, run the job, then
                // reacquire and force a full repaint. The job itself decides
                // whether to spawn a process, print, prompt, etc.
                let release = term.release_terminal();
                if let Some(job) = request.take_job() {
                    job(release);
                }
                term.reacquire_terminal()?;
                prev_canvas = None;
                prev_terminal_size = None;
                continue;
            }
            if self.system_context.should_exit() || term.received_ctrl_c() {
                break;
            }
            if let Either::Right((result, _)) =
                select(self.root_component.wait().boxed(), term.wait().boxed()).await
            {
                result?;
            }
            // A suspend or resume ends the terminal's wait in the poll that
            // may also have dispatched a Ctrl+C, before the hooks saw it;
            // leave its decision to the next round.
            if term.take_resumed() {
                term.reinitialize_after_resume()?;
                prev_canvas = None;
                prev_terminal_size = None;
                continue;
            }
            // Otherwise a Ctrl+C the select read has reached the hooks it
            // woke when the tree's side returned, which polls them. Decide
            // its default exit now, before the poll below reads more input.
            // (A resize that ends the terminal's wait in the same poll as a
            // Ctrl+C still decides it early; that predates this order.)
            term.resolve_pending_ctrl_c();
            // `select` polls the tree first, so a tree that is already dirty
            // every time the loop waits would keep the terminal from ever
            // reading input. One non-blocking poll drains whatever input is
            // buffered; the throttle loop below is bounded by its timer and
            // needs no such guard. A Ctrl+C read here has not reached any
            // hook yet; it stays pending until the next select has polled
            // them, so a component can still consume it.
            if let Some(result) = term.wait().now_or_never() {
                result?;
            }
            if term.take_resumed() {
                term.reinitialize_after_resume()?;
                prev_canvas = None;
                prev_terminal_size = None;
                continue;
            }
            // Symmetric with the pre-select check: `system.exit()` during the
            // preceding render must not be missed when the component's wait
            // resolves before the terminal's. A Ctrl+C no component listens
            // for exits here, however it was read.
            if self.system_context.should_exit() || term.received_ctrl_c() {
                break;
            }
            // Frame throttling: after the first change, keep absorbing further changes
            // until the frame interval has elapsed, so high-frequency state updates
            // (animations, streaming output, progress ticks) coalesce into one frame.
            //
            // Crucially this keeps polling the component tree the whole time: component
            // futures (use_future et al) are driven by this loop, so a plain sleep
            // would freeze them and merely slow the app down instead of coalescing.
            // Input latency is bounded by the interval (≤ ~17ms at the default 60fps).
            if let Some(throttle) = throttle {
                let last = last_frame;
                let mut resumed_during_throttle = false;
                loop {
                    let remaining = throttle.saturating_sub(last.elapsed());
                    if remaining.is_zero() {
                        break;
                    }
                    let timed_out = {
                        let timer = futures_timer::Delay::new(remaining);
                        let timed_out = match futures::future::select(
                            timer,
                            select(self.root_component.wait().boxed(), term.wait().boxed()),
                        )
                        .await
                        {
                            futures::future::Either::Left(_) => true,
                            futures::future::Either::Right((wakeup, _)) => {
                                if let Either::Right((result, _)) = wakeup {
                                    result?;
                                }
                                false
                            }
                        };
                        if term.take_resumed() {
                            term.reinitialize_after_resume()?;
                            prev_canvas = None;
                            prev_terminal_size = None;
                            resumed_during_throttle = true;
                        }
                        term.resolve_pending_ctrl_c();
                        Ok::<bool, io::Error>(timed_out)
                    }?;
                    if resumed_during_throttle {
                        break;
                    }
                    if timed_out || self.system_context.should_exit() || term.received_ctrl_c() {
                        break;
                    }
                }
                if resumed_during_throttle {
                    continue;
                }
                if self.system_context.should_exit() || term.received_ctrl_c() {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn count_changed_cells(prev: Option<&Canvas>, next: &Canvas) -> usize {
    let mut count = 0;
    if let Some(prev) = prev {
        prev.diff_each(next, |_| {
            count += 1;
            false
        });
    } else {
        let empty = Canvas::new(0, 0);
        empty.diff_each(next, |_| {
            count += 1;
            false
        });
    }
    count
}

/// `IOCRAFT_DEBUG=layout`: (dirty, total) Taffy nodes under `root`, where
/// dirty means the node's layout cache is empty and it will be re-laid out.
fn count_dirty_layout_nodes(layout_engine: &LayoutEngine, root: NodeId) -> (usize, usize) {
    let mut dirty = 0;
    let mut total = 0;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        total += 1;
        if layout_engine.dirty(node).unwrap_or(false) {
            dirty += 1;
        }
        if let Ok(children) = layout_engine.children(node) {
            stack.extend(children);
        }
    }
    (dirty, total)
}

/// `IOCRAFT_DEBUG=layout-dump=PATH`: append this frame's layout tree to PATH.
fn debug_dump_layout_tree(layout_engine: &LayoutEngine, root_node_id: NodeId) {
    let Some(path) = crate::debug_env::diagnostics().layout_dump.as_ref() else {
        return;
    };
    let mut buf = String::new();
    fn rec(layout_engine: &LayoutEngine, node_id: NodeId, depth: usize, buf: &mut String) {
        if let Ok(layout) = layout_engine.layout(node_id) {
            let child_count = layout_engine
                .children(node_id)
                .map(|c| c.len())
                .unwrap_or(0);
            let style = layout_engine.style(node_id).ok();
            // The owning component's type name without its module path;
            // generic parameters, if any, stay so `View` and `Text` differ
            // from an app component that happens to share the last segment.
            let name = layout_engine
                .get_node_context(node_id)
                .and_then(|cx| cx.component_name)
                .map(|name| {
                    let end = name.find('<').unwrap_or(name.len());
                    let base = &name[..end];
                    let short = base.rsplit("::").next().unwrap_or(base);
                    format!("{short}{}", &name[end..])
                })
                .unwrap_or_default();
            let _ = std::fmt::Write::write_fmt(
                buf,
                format_args!(
                    "{indent}{:?} name={name} x={:.1} y={:.1} w={:.1} h={:.1} children={} style={:?}\n",
                    node_id,
                    layout.location.x,
                    layout.location.y,
                    layout.size.width,
                    layout.size.height,
                    child_count,
                    style.map(|s| (
                        &s.display,
                        &s.flex_direction,
                        &s.size,
                        &s.min_size,
                        &s.max_size,
                        &s.gap,
                        &s.padding,
                        &s.margin,
                        s.flex_grow,
                        s.flex_shrink
                    )),
                    indent = "  ".repeat(depth),
                ),
            );
        }
        if depth >= 12 {
            return;
        }
        if let Ok(children) = layout_engine.children(node_id) {
            for child in children {
                rec(layout_engine, child, depth + 1, buf);
            }
        }
    }
    buf.push_str("--- layout ---\n");
    rec(layout_engine, root_node_id, 0, &mut buf);
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, buf.as_bytes()));
}

/// `IOCRAFT_DEBUG=frame-log=PATH`: append one line per frame to PATH with the
/// canvas geometry, the repaint reason inputs, and the trailing blank rows.
fn debug_log_render_frame(
    output: &RenderOutput,
    prev_canvas: Option<&Canvas>,
    terminal_size: Option<(u16, u16)>,
    terminal_size_changed: bool,
    changed_cells: usize,
) {
    let Some(path) = crate::debug_env::diagnostics().frame_log.as_ref() else {
        return;
    };

    let mut visible_rows = 0usize;
    let mut last_nonblank_row = 0usize;
    let canvas_text = output.canvas.to_string();
    for (idx, line) in canvas_text.lines().enumerate() {
        visible_rows = idx + 1;
        if !line.trim().is_empty() {
            last_nonblank_row = idx + 1;
        }
    }
    let trailing_blank_rows = visible_rows.saturating_sub(last_nonblank_row);

    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };

    use std::io::Write as _;
    let _ = writeln!(
        file,
        "canvas={}x{} term={:?} prev={} cursor={:?} changed={} clear={} alt={} resize={} last_nonblank={} trailing_blank={}",
        output.canvas.width(),
        output.canvas.height(),
        terminal_size,
        prev_canvas.map(Canvas::height).unwrap_or(0),
        output.canvas.cursor_declaration(),
        changed_cells,
        output.did_clear_terminal_output,
        output.alternate_screen_changed,
        terminal_size_changed,
        last_nonblank_row,
        trailing_blank_rows,
    );
}

fn classify_debug_repaint_reason(
    output: &RenderOutput,
    prev_canvas: Option<&Canvas>,
    terminal_size_changed: bool,
) -> DebugRepaintReason {
    if output.did_clear_terminal_output {
        DebugRepaintReason::TerminalCleared
    } else if output.alternate_screen_changed {
        DebugRepaintReason::AlternateScreenChanged
    } else if terminal_size_changed {
        DebugRepaintReason::TerminalResized
    } else if output.canvas.should_force_full_repaint() {
        DebugRepaintReason::ForceFullRepaint
    } else if output.canvas.has_damage() {
        DebugRepaintReason::CurrentDamage
    } else if prev_canvas.is_some_and(Canvas::has_damage) {
        DebugRepaintReason::PreviousDamage
    } else if prev_canvas.is_none() {
        DebugRepaintReason::FirstFrame
    } else {
        DebugRepaintReason::CanvasChanged
    }
}

fn debug_repaint_reason_from_terminal_plan(
    reason: TerminalCanvasRepaintReason,
) -> DebugRepaintReason {
    match reason {
        TerminalCanvasRepaintReason::FirstFrame => DebugRepaintReason::FirstFrame,
        TerminalCanvasRepaintReason::TerminalCleared => DebugRepaintReason::TerminalCleared,
        TerminalCanvasRepaintReason::AlternateScreenChanged => {
            DebugRepaintReason::AlternateScreenChanged
        }
        TerminalCanvasRepaintReason::TerminalResized => DebugRepaintReason::TerminalResized,
        TerminalCanvasRepaintReason::ForceFullRepaint => DebugRepaintReason::ForceFullRepaint,
        TerminalCanvasRepaintReason::CurrentDamage => DebugRepaintReason::CurrentDamage,
        TerminalCanvasRepaintReason::PreviousDamage => DebugRepaintReason::PreviousDamage,
        TerminalCanvasRepaintReason::CanvasChanged => DebugRepaintReason::CanvasChanged,
    }
}

pub(crate) fn render<E: ElementExt>(mut e: E, max_width: Option<usize>) -> Canvas {
    let h = e.helper();
    let mut tree = Tree::new(e.props_mut(), h);
    tree.render(max_width, None, false, None).canvas
}

pub(crate) async fn terminal_render_loop<E>(
    e: &mut E,
    term: Terminal<'_>,
    throttle: Option<std::time::Duration>,
    frame_profile: Option<FrameProfileCallback<'_>>,
) -> io::Result<()>
where
    E: ElementExt,
{
    let h = e.helper();
    let mut tree = Tree::new(e.props_mut(), h);
    tree.terminal_render_loop(term, throttle, frame_profile)
        .await
}

pub(crate) struct MockTerminalRenderLoop<'a> {
    output: MockTerminalOutputStream,
    render_loop: LocalBoxFuture<'a, io::Result<()>>,
    render_loop_is_done: bool,
}

impl Stream for MockTerminalRenderLoop<'_> {
    type Item = Canvas;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.as_mut();

        if !this.render_loop_is_done && this.render_loop.poll_unpin(cx).is_ready() {
            this.render_loop_is_done = true;
        }

        this.output.poll_next_unpin(cx)
    }
}

pub(crate) fn mock_terminal_render_loop<'a, E>(
    e: &'a mut E,
    config: MockTerminalConfig,
) -> MockTerminalRenderLoop<'a>
where
    E: ElementExt + 'a,
{
    mock_terminal_render_loop_with_profile(e, config, None)
}

pub(crate) fn mock_terminal_render_loop_with_profile<'a, E>(
    e: &'a mut E,
    config: MockTerminalConfig,
    frame_profile: Option<FrameProfileCallback<'a>>,
) -> MockTerminalRenderLoop<'a>
where
    E: ElementExt + 'a,
{
    let (term, output) = Terminal::mock(config);
    MockTerminalRenderLoop {
        // No throttling for mock terminals: tests rely on deterministic, immediate
        // frame production.
        render_loop: terminal_render_loop(e, term, None, frame_profile).boxed_local(),
        render_loop_is_done: false,
        output,
    }
}

#[cfg(test)]
mod tests;
