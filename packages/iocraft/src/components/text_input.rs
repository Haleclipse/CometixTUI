use crate::{
    component,
    components::{TextDecoration, TextDrawer, TextWrap, View},
    element,
    hooks::{Ref, State, UseMemo, UseState, UseTerminalEvents},
    segmented_string::SegmentedString,
    AnyElement, CanvasTextStyle, Color, Component, ComponentDrawer, ComponentUpdater, HandlerMut,
    Hook, Hooks, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, LayoutStyle, Overflow, Position,
    Props, Size, StyleOverlay, TerminalEvent, Weight,
};
use std::sync::Arc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

trait UseCursorOverlay {
    fn use_cursor_overlay(&mut self) -> &mut CursorOverlayState;
}

impl UseCursorOverlay for Hooks<'_, '_> {
    fn use_cursor_overlay(&mut self) -> &mut CursorOverlayState {
        self.use_hook(CursorOverlayState::default)
    }
}

#[derive(Default)]
struct CursorOverlayState {
    col: u16,
    row: u16,
    char_width: u16,
    active: bool,
    physical_cursor: bool,
}

impl Hook for CursorOverlayState {
    fn post_component_draw(&mut self, drawer: &mut ComponentDrawer) {
        if !self.active {
            return;
        }
        if !self.physical_cursor {
            let overlay = StyleOverlay {
                invert: Some(true),
                ..Default::default()
            };
            let mut canvas = drawer.canvas();
            for offset in 0..self.char_width {
                canvas.set_overlay((self.col + offset) as isize, self.row as isize, overlay);
            }
        }
        drawer
            .canvas()
            .declare_cursor(self.col as isize, self.row as isize, self.physical_cursor);
    }
}

/// A handle which can be used for imperative control of a [`TextInput`] component.
///
/// # Example
///
/// ```
/// # use iocraft::prelude::*;
/// # #[component]
/// # fn FormField(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
/// # let mut value = hooks.use_state(|| "".to_string());
/// # let initial_cursor_position = 0;
/// let mut handle = hooks.use_ref_default::<TextInputHandle>();
///
/// hooks.use_effect(
///     move || handle.write().set_cursor_offset(initial_cursor_position),
///     (),
/// );
///
/// element! {
///     View(
///         background_color: Color::DarkGrey,
///         width: 30,
///     ) {
///         TextInput(
///             has_focus: true,
///             value: value.to_string(),
///             on_change: move |new_value| value.set(new_value),
///             handle,
///         )
///     }
/// }
/// # }
/// ```
#[derive(Default)]
pub struct TextInputHandle {
    inner: Option<TextInputHandleInner>,
}

struct TextInputHandleInner {
    cursor_offset: State<usize>,
    requested_cursor_offset: State<Option<usize>>,
}

impl TextInputHandle {
    /// Sets the cursor position to the specified offset.
    ///
    /// The offset is in bytes, not characters.
    pub fn set_cursor_offset(&mut self, offset: usize) {
        if let Some(inner) = &mut self.inner {
            inner.requested_cursor_offset.set(Some(offset));
        }
    }

    /// Gets the current cursor offset.
    ///
    /// The offset is in bytes, not characters.
    pub fn cursor_offset(&self) -> usize {
        self.inner
            .as_ref()
            .map_or(0, |inner| inner.cursor_offset.get())
    }
}

/// The props which can be passed to the [`TextInput`] component.
#[non_exhaustive]
#[derive(Default, Props)]
pub struct TextInputProps {
    /// The color to make the text.
    pub color: Option<Color>,

    /// The weight (boldness) of the text.
    pub weight: Weight,

    /// The text decoration.
    pub decoration: TextDecoration,

    /// Whether the text is italicized.
    pub italic: bool,

    /// Whether the foreground and background colors are inverted.
    pub invert: bool,

    /// The current value.
    pub value: String,

    /// True if the input has focus and should process keyboard input.
    pub has_focus: bool,

    /// The handler to invoke when the value changes.
    pub on_change: HandlerMut<'static, String>,

    /// If true, the input will fill 100% of the height of its container and handle multiline input.
    pub multiline: bool,

    /// An optional handle which can be used for imperative control of the input.
    pub handle: Option<Ref<TextInputHandle>>,

    /// When `true`, uses the terminal's native block cursor (**ratatui model**) instead
    /// of rendering the cursor via [`StyleOverlay`] (**ink model**, the default).
    ///
    /// - **ratatui model** (`true`): the terminal guarantees cursor contrast and
    ///   respects the user's cursor shape/color preferences.
    /// - **ink model** (`false`, default): the cursor is rendered as an inverted cell.
    ///   The physical cursor is positioned for IME but hidden.
    pub physical_cursor: bool,

    /// If true (requires [`Self::multiline`]), the input auto-grows its height
    /// to fit wrapped content instead of filling its container's height.
    pub auto_grow: bool,
}

trait UseSize<'a> {
    fn use_size(&mut self) -> (u16, u16);
}

impl<'a> UseSize<'a> for Hooks<'a, '_> {
    fn use_size(&mut self) -> (u16, u16) {
        self.use_hook(UseSizeImpl::default).size
    }
}

#[derive(Default)]
struct UseSizeImpl {
    size: (u16, u16),
}

impl Hook for UseSizeImpl {
    fn pre_component_draw(&mut self, drawer: &mut ComponentDrawer) {
        let s = drawer.size();
        self.size = (s.width, s.height);
    }
}

struct TextBufferRow {
    offset: usize,
    len: usize,
    width: usize,
}

#[derive(Default)]
struct TextBuffer {
    text: String,
    rows: Vec<TextBufferRow>,
}

impl TextBuffer {
    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn new<S: Into<String>>(text: S, width: usize) -> Self {
        let text = text.into();
        let s = SegmentedString::from(text.as_str());
        let lines = s.wrap(width);
        let mut rows: Vec<TextBufferRow> = Vec::with_capacity(lines.len());
        for line in lines {
            rows.push(TextBufferRow {
                offset: line
                    .segments
                    .first()
                    .map(|s| s.offset)
                    .unwrap_or_else(|| rows.last().map_or(0, |r| r.offset)),
                len: line.segments.first().map_or(0, |s| s.text.len()),
                width: line.width,
            });
        }
        Self { rows, text }
    }

    fn row_column_for_offset(&self, offset: usize) -> (u16, u16) {
        for (i, row) in self.rows.iter().enumerate() {
            if offset >= row.offset {
                let offset_in_row = offset - row.offset;
                if offset_in_row <= row.len {
                    let col =
                        crate::canvas::string_display_width(&self.text[row.offset..offset]) as u16;
                    return (i as _, col);
                }
            }
        }
        (
            self.rows.len() as _,
            self.rows.last().map_or(0, |r| r.width as _),
        )
    }

    fn lines(&self) -> impl Iterator<Item = &str> {
        self.rows.iter().map(move |row| {
            let start = row.offset;
            let end = start + row.len;
            &self.text[start..end]
        })
    }

    fn left_of_offset(&self, offset: usize) -> usize {
        if offset == 0 {
            0
        } else {
            self.text[..offset]
                .char_indices()
                .last()
                .map_or(0, |(i, _)| i)
        }
    }

    fn right_of_offset(&self, offset: usize) -> usize {
        if offset >= self.text.len() {
            self.text.len()
        } else {
            self.text[offset..]
                .char_indices()
                .nth(1)
                .map_or(self.text.len(), |(i, _)| offset + i)
        }
    }

    fn offset_for_closest_column_in_row(&self, row: u16, col: u16) -> usize {
        let row = &self.rows[row as usize];
        let col = col as usize;
        if col >= row.width {
            row.offset + row.len
        } else {
            let mut width = 0;
            for (idx, c) in self.text[row.offset..].char_indices() {
                if width >= col {
                    return row.offset + idx;
                }
                width += c.width().unwrap_or(0);
            }
            row.offset + row.len
        }
    }

    fn above_offset(&self, offset: usize, col_preference: Option<u16>) -> usize {
        let (row, col) = self.row_column_for_offset(offset);
        if row == 0 {
            return offset;
        }
        self.offset_for_closest_column_in_row(row - 1, col_preference.unwrap_or(col))
    }

    fn below_offset(&self, offset: usize, col_preference: Option<u16>) -> usize {
        let (row, col) = self.row_column_for_offset(offset);
        if row as usize + 1 >= self.rows.len() {
            return offset;
        }
        self.offset_for_closest_column_in_row(row + 1, col_preference.unwrap_or(col))
    }

    fn row_start_offset(&self, offset: usize) -> usize {
        let (row, _) = self.row_column_for_offset(offset);
        self.rows[row as usize].offset
    }

    fn row_end_offset(&self, offset: usize) -> usize {
        let (row, _) = self.row_column_for_offset(offset);
        let r = &self.rows[row as usize];
        r.offset + r.len
    }
}

#[derive(Default, Props)]
struct TextBufferViewProps {
    color: Option<Color>,
    weight: Weight,
    underline: bool,
    italic: bool,
    invert: bool,
    auto_grow: bool,
    buffer: Arc<TextBuffer>,
}

#[derive(Default)]
struct TextBufferView {
    text_style: CanvasTextStyle,
    buffer: Arc<TextBuffer>,
}

impl Component for TextBufferView {
    type Props<'a> = TextBufferViewProps;

    fn new(_props: &Self::Props<'_>) -> Self {
        Self::default()
    }

    fn update(
        &mut self,
        props: &mut Self::Props<'_>,
        _hooks: Hooks,
        updater: &mut ComponentUpdater,
    ) {
        self.text_style = CanvasTextStyle {
            color: props.color,
            weight: props.weight,
            underline: props.underline,
            italic: props.italic,
            invert: props.invert,
            ..Default::default()
        };
        self.buffer = props.buffer.clone();
        if props.auto_grow {
            // Auto-grow: explicit height (row count) and full parent width
            // instead of absolute positioning, so taffy's flex layout derives
            // the height from wrapped content. This avoids `set_measure_func`
            // and its `mark_dirty` side-effects entirely.
            let row_count = props.buffer.row_count().max(1);
            updater.set_layout_style_if_changed(
                LayoutStyle {
                    width: Size::Percent(100.0),
                    height: Size::Length(row_count as u32),
                    ..Default::default()
                }
                .into(),
            );
        } else {
            updater.set_layout_style_if_changed(
                LayoutStyle {
                    position: Position::Absolute,
                    top: 0.into(),
                    left: 0.into(),
                    ..Default::default()
                }
                .into(),
            );
        }
    }

    fn draw(&mut self, drawer: &mut ComponentDrawer<'_>) {
        if drawer.zero_height_sibling_shares_y() {
            return;
        }
        let mut drawer = TextDrawer::new(drawer, 0, false);
        drawer.append_lines(self.buffer.lines(), self.text_style);
    }
}

/// `TextInput` is a component that can receive text input from the user.
///
/// It will fill the available width and display the current value. Typically, you will want to
/// render it in a [`View`](crate::components::View) component of the desired text field size.
///
/// # Example
///
/// ```
/// # use iocraft::prelude::*;
/// # #[component]
/// # fn FormField(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
/// let mut value = hooks.use_state(|| "".to_string());
///
/// element! {
///     View(
///         border_style: BorderStyle::Round,
///         border_color: Color::Blue,
///     ) {
///         View(width: 15) {
///             Text(content: "Input: ")
///         }
///         View(
///             background_color: Color::DarkGrey,
///             width: 30,
///         ) {
///             TextInput(
///                 has_focus: true,
///                 value: value.to_string(),
///                 on_change: move |new_value| value.set(new_value),
///             )
///         }
///     }
/// }
/// # }
/// ```
#[component]
pub fn TextInput(mut hooks: Hooks, props: &mut TextInputProps) -> impl Into<AnyElement<'static>> {
    let multiline = props.multiline;
    // Auto-grow only applies to multiline inputs; single-line keeps its
    // fixed one-row height and horizontal scrolling.
    let auto_grow = props.auto_grow && multiline;
    let has_focus = props.has_focus;
    let wrap = if multiline {
        TextWrap::Wrap
    } else {
        TextWrap::NoWrap
    };

    let mut prev_value = hooks.use_state(|| "".to_string());
    let mut cursor_offset = hooks.use_state(|| 0usize);
    let mut requested_cursor_offset = hooks.use_state(|| None);
    let mut new_cursor_offset_hint = hooks.use_state(|| NewCursorOffsetHint::None);
    let mut scroll_offset_row = hooks.use_state(|| 0u16);
    let mut scroll_offset_col = hooks.use_state(|| 0u16);
    let mut vertical_movement_col_preference = hooks.use_state(|| None);
    let (width, height) = hooks.use_size();

    if let Some(handle_ref) = props.handle.as_mut() {
        handle_ref.set(TextInputHandle {
            inner: Some(TextInputHandleInner {
                cursor_offset,
                requested_cursor_offset,
            }),
        });
    }

    let max_text_width = if wrap == TextWrap::Wrap {
        // Reserve the last column for the cursor.
        width.max(1) - 1
    } else {
        usize::MAX as _
    };

    let buffer = hooks.use_memo(
        {
            let text = props.value.clone();
            move || Arc::new(TextBuffer::new(text, max_text_width as _))
        },
        (&props.value, max_text_width),
    );

    // Update the cursor position if the value has changed.
    if props.value.as_str() != prev_value.read().as_str() {
        let new_cursor_offset = new_cursor_offset(
            &prev_value.read(),
            cursor_offset.get(),
            &props.value,
            new_cursor_offset_hint.get(),
        );
        if cursor_offset != new_cursor_offset {
            cursor_offset.set(new_cursor_offset);
        }
        prev_value.set(props.value.clone());
        new_cursor_offset_hint.set(NewCursorOffsetHint::None);
    }

    // Update the cursor position if the user requested it.
    if let Some(requested) = requested_cursor_offset.get() {
        let requested = clamp_to_char_boundary(&props.value, requested);
        if cursor_offset != requested {
            cursor_offset.set(requested);
        }
        requested_cursor_offset.set(None);
    }

    let safe_cursor_offset = clamp_to_char_boundary(&props.value, cursor_offset.get());
    if safe_cursor_offset != cursor_offset.get() {
        cursor_offset.set(safe_cursor_offset);
    }

    let (cursor_row, mut cursor_col) = buffer.row_column_for_offset(safe_cursor_offset);

    // If we're wrapping, don't let the cursor go past the visible area. No non-whitespace
    // characters will extend that far.
    if wrap == TextWrap::Wrap && cursor_col >= width && width > 0 {
        cursor_col = width - 1;
    }

    // Update the offset if the cursor is out of bounds.
    if width > 0 && height > 0 {
        if cursor_row >= scroll_offset_row.get() + height {
            scroll_offset_row.set(cursor_row - height + 1);
        } else if cursor_row < scroll_offset_row.get() {
            scroll_offset_row.set(cursor_row as _);
        }
        if auto_grow {
            // Content wraps into extra rows instead of scrolling sideways.
            if scroll_offset_col.get() != 0 {
                scroll_offset_col.set(0);
            }
        } else if cursor_col >= scroll_offset_col.get() + width {
            scroll_offset_col.set(cursor_col - width + 1);
        } else if cursor_col < scroll_offset_col.get() {
            scroll_offset_col.set(cursor_col as _);
        }

        // Scroll back when the content shrinks so it isn't cut off.
        let content_width = props.value.width() as u16;
        let max_scroll_offset_col = (content_width + 1).saturating_sub(width);
        if scroll_offset_col.get() > max_scroll_offset_col {
            scroll_offset_col.set(max_scroll_offset_col);
        }
    }

    // Cursor overlay: post-render styling at the cursor position, replacing the old
    // extra absolute-positioned background block view. The hook applies the overlay in
    // post_component_draw — after TextBufferView has drawn the text — so the cursor is a
    // pure style layer that doesn't interfere with the text content.
    let cursor_overlay = hooks.use_cursor_overlay();
    cursor_overlay.active = has_focus;
    cursor_overlay.col = cursor_col.saturating_sub(scroll_offset_col.get());
    cursor_overlay.row = cursor_row.saturating_sub(scroll_offset_row.get());
    cursor_overlay.physical_cursor = props.physical_cursor;
    cursor_overlay.char_width = if has_focus && safe_cursor_offset < props.value.len() {
        props.value[safe_cursor_offset..]
            .chars()
            .next()
            .map(|c| c.width().unwrap_or(0).max(1) as u16)
            .unwrap_or(1)
    } else {
        1
    };

    hooks.use_propagated_terminal_events({
        let buffer = buffer.clone();
        let mut value = props.value.clone();
        let mut temp_cursor_offset = safe_cursor_offset;
        let mut on_change = props.on_change.take();
        move |event| {
            if !has_focus {
                return;
            }
            let propagated = event;
            let event = propagated.event().clone();
            let mut handled = false;

            match event {
                TerminalEvent::Paste(text) => {
                    // Bracketed paste delivers the entire pasted text as one event, so
                    // we insert it in a single pass: one on_change, one re-render —
                    // instead of one per character. In single-line mode, newlines are
                    // replaced with spaces (matching typical browser input behavior).
                    let text = if multiline {
                        text
                    } else {
                        let mut normalized = String::with_capacity(text.len());
                        let mut chars = text.chars().peekable();
                        while let Some(ch) = chars.next() {
                            match ch {
                                '\r' => {
                                    if matches!(chars.peek(), Some('\n')) {
                                        chars.next();
                                    }
                                    normalized.push(' ');
                                }
                                '\n' => normalized.push(' '),
                                other => normalized.push(other),
                            }
                        }
                        normalized
                    };
                    value.insert_str(temp_cursor_offset, &text);
                    temp_cursor_offset += text.len();
                    on_change(value.clone());
                    vertical_movement_col_preference.set(None);
                    handled = true;
                }
                TerminalEvent::Key(KeyEvent {
                    code,
                    kind,
                    modifiers,
                    ..
                }) if kind != KeyEventKind::Release
                    && modifiers.contains(KeyModifiers::CONTROL)
                    && !is_altgr_char(code, modifiers) =>
                {
                    match code {
                        KeyCode::Char('a') => {
                            cursor_offset.set(buffer.row_start_offset(cursor_offset.get()));
                            vertical_movement_col_preference.set(None);
                            handled = true;
                        }
                        KeyCode::Char('e') => {
                            cursor_offset.set(buffer.row_end_offset(cursor_offset.get()));
                            vertical_movement_col_preference.set(None);
                            handled = true;
                        }
                        _ => {}
                    }
                }
                TerminalEvent::Key(KeyEvent {
                    code,
                    kind,
                    modifiers,
                    ..
                }) if kind != KeyEventKind::Release
                    && (!modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        || is_altgr_char(code, modifiers)) =>
                {
                    let mut clear_vertical_movement_col_preference = true;

                    match code {
                        KeyCode::Char(c) => {
                            value.insert(temp_cursor_offset, c);
                            temp_cursor_offset += c.len_utf8();
                            on_change(value.clone());
                            handled = true;
                        }
                        KeyCode::Backspace => {
                            if temp_cursor_offset > 0 {
                                temp_cursor_offset -= value[..temp_cursor_offset]
                                    .chars()
                                    .last()
                                    .unwrap()
                                    .len_utf8();
                                value.remove(temp_cursor_offset);
                            }
                            on_change(value.clone());
                            new_cursor_offset_hint.set(NewCursorOffsetHint::Backspace);
                            handled = true;
                        }
                        KeyCode::Delete => {
                            if temp_cursor_offset < value.len() {
                                value.remove(temp_cursor_offset);
                            }
                            on_change(value.clone());
                            new_cursor_offset_hint.set(NewCursorOffsetHint::Deletion);
                            handled = true;
                        }
                        KeyCode::Enter if multiline => {
                            value.insert(temp_cursor_offset, '\n');
                            temp_cursor_offset += 1;
                            on_change(value.clone());
                            handled = true;
                        }
                        KeyCode::Left => {
                            cursor_offset.set(buffer.left_of_offset(cursor_offset.get()));
                            handled = true;
                        }
                        KeyCode::Right => {
                            cursor_offset.set(buffer.right_of_offset(cursor_offset.get()));
                            handled = true;
                        }
                        KeyCode::Up if multiline => {
                            clear_vertical_movement_col_preference = false;
                            if vertical_movement_col_preference.get().is_none() {
                                let (_, col) = buffer.row_column_for_offset(cursor_offset.get());
                                vertical_movement_col_preference.set(Some(col));
                            }
                            cursor_offset.set(buffer.above_offset(
                                cursor_offset.get(),
                                vertical_movement_col_preference.get(),
                            ));
                            handled = true;
                        }
                        KeyCode::Down if multiline => {
                            clear_vertical_movement_col_preference = false;
                            if vertical_movement_col_preference.get().is_none() {
                                let (_, col) = buffer.row_column_for_offset(cursor_offset.get());
                                vertical_movement_col_preference.set(Some(col));
                            }
                            cursor_offset.set(buffer.below_offset(
                                cursor_offset.get(),
                                vertical_movement_col_preference.get(),
                            ));
                            handled = true;
                        }
                        KeyCode::Home => {
                            cursor_offset.set(buffer.row_start_offset(cursor_offset.get()));
                            handled = true;
                        }
                        KeyCode::End => {
                            cursor_offset.set(buffer.row_end_offset(cursor_offset.get()));
                            handled = true;
                        }
                        _ => {
                            clear_vertical_movement_col_preference = false;
                        }
                    }

                    if clear_vertical_movement_col_preference {
                        vertical_movement_col_preference.set(None);
                    }
                }
                _ => {}
            }
            if handled {
                propagated.stop_propagation();
            }
        }
    });

    element! {
        View(overflow: Overflow::Hidden, width: 100pct, height: if auto_grow { Size::Auto } else if multiline { Size::Percent(100.0) } else { Size::Length(1) }, position: Position::Relative) {
            View(position: if auto_grow { Position::Relative } else { Position::Absolute }, top: if auto_grow { 0 } else { -(scroll_offset_row.get() as i32) }, left: if auto_grow { 0 } else { -(scroll_offset_col.get() as i32) }) {
                TextBufferView(
                    buffer,
                    color: props.color,
                    weight: props.weight,
                    underline: props.decoration == TextDecoration::Underline,
                    italic: props.italic,
                    invert: props.invert,
                    auto_grow,
                )
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum NewCursorOffsetHint {
    #[default]
    None,
    Backspace,
    Deletion,
}

/// Returns whether a keypress is using AltGr, always false for platforms other than Windows.
/// Windows reports AltGr (used for characters like '@', '{' and '€' on many keyboard layouts)
/// as Ctrl+Alt, so these key presses should be typed rather than treated as shortcuts.
/// Letters and digits are excluded, since they are used for shortcuts.
fn is_altgr_char(code: KeyCode, modifiers: KeyModifiers) -> bool {
    cfg!(windows)
        && modifiers.contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && matches!(code, KeyCode::Char(c) if !c.is_control() && !c.is_ascii_alphanumeric())
}

fn clamp_to_char_boundary(value: &str, offset: usize) -> usize {
    let mut offset = offset.min(value.len());
    while offset > 0 && !value.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn new_cursor_offset(
    prev_value: &str,
    cursor_offset: usize,
    value: &str,
    hint: NewCursorOffsetHint,
) -> usize {
    let cursor_offset = clamp_to_char_boundary(prev_value, cursor_offset);
    let prev_head = &prev_value[..cursor_offset];
    let prev_tail = &prev_value[cursor_offset..];
    let has_same_head = value
        .get(..cursor_offset)
        .is_some_and(|head| head == prev_head);
    let has_same_tail = value.ends_with(prev_tail);

    let offset = if value.len() >= prev_value.len() && has_same_head && has_same_tail {
        // insertion (or no change)
        cursor_offset + (value.len() - prev_value.len())
    } else if value.len() < prev_value.len() && has_same_tail && has_same_head {
        // ambiguous case, could be backspace or deletion
        if hint == NewCursorOffsetHint::Deletion {
            cursor_offset
        } else {
            // bias towards backspace
            cursor_offset.saturating_sub(prev_value.len() - value.len())
        }
    } else if value.len() < prev_value.len() && has_same_tail {
        // backspace
        cursor_offset.saturating_sub(prev_value.len() - value.len())
    } else if value.len() < prev_value.len() && has_same_head {
        // deletion
        cursor_offset
    } else {
        // unknown, put the cursor at the end
        value.len()
    };
    clamp_to_char_boundary(value, offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;
    use futures::stream::{self, StreamExt};
    use macro_rules_attribute::apply;
    use smol_macros::test;

    #[derive(Default, Props)]
    struct MyComponentProps {
        initial_value: String,
    }

    #[component]
    fn MyComponent(mut hooks: Hooks, props: &MyComponentProps) -> impl Into<AnyElement<'static>> {
        let mut system = hooks.use_context_mut::<SystemContext>();
        let mut value = hooks.use_state(|| props.initial_value.clone());

        if value.read().contains("!") {
            system.exit();
        }

        element! {
            View(height: 1, width: 11, padding_left: 1) {
                TextInput(
                    has_focus: true,
                    value: value.to_string(),
                    on_change: move |new_value| value.set(new_value),
                )
            }
        }
    }

    #[component]
    fn MyMultilineComponent(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
        let mut system = hooks.use_context_mut::<SystemContext>();
        let mut value = hooks.use_state(|| "".to_string());

        if value.read().contains("!") {
            system.exit();
        }

        element! {
            View(height: 3, width: 11, padding_left: 1) {
                TextInput(
                    has_focus: true,
                    value: value.to_string(),
                    on_change: move |new_value| value.set(new_value),
                    multiline: true,
                )
            }
        }
    }

    #[derive(Default, Props)]
    struct CursorProbeProps {
        initial_value: String,
        width: Size,
        height: Size,
        multiline: bool,
        physical_cursor: bool,
    }

    #[component]
    fn CursorProbe(mut hooks: Hooks, props: &CursorProbeProps) -> impl Into<AnyElement<'static>> {
        let mut system = hooks.use_context_mut::<SystemContext>();
        let mut should_exit = hooks.use_state(|| false);
        hooks.use_terminal_events(move |event| {
            if matches!(event, TerminalEvent::Resize(..)) {
                should_exit.set(true);
            }
        });
        if should_exit.get() {
            system.exit();
        }

        element! {
            View(width: props.width, height: props.height) {
                TextInput(
                    has_focus: true,
                    value: props.initial_value.clone(),
                    on_change: |_| {},
                    multiline: props.multiline,
                    physical_cursor: props.physical_cursor,
                )
            }
        }
    }

    #[apply(test!)]
    async fn test_text_input() {
        let actual = element!(MyComponent)
            .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
                vec![
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('f'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('f'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('o'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('o'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('o'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('!'))),
                ],
            )))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .await;
        let expected = vec!["  \n", " foo! \n"];
        assert_eq!(actual, expected);
    }

    /// A focused TextInput must declare the physical cursor position on the canvas so
    /// the renderer can anchor the terminal cursor (and thus the IME pre-edit window)
    /// to the caret.
    #[apply(test!)]
    async fn test_text_input_declares_physical_cursor() {
        let canvases: Vec<_> = element!(MyComponent)
            .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
                vec![
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('f'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                ],
            )))
            .collect::<Vec<_>>()
            .await;
        use crate::canvas::CursorDeclaration;
        let cd = |x, y| CursorDeclaration {
            x,
            y,
            visible: false,
        };
        // Initial frame: empty value, caret at the input's origin. MyComponent has
        // padding_left: 1, so the input's canvas-absolute origin is column 1.
        assert_eq!(canvases[0].cursor_declaration(), Some(cd(1, 0)));
        // After typing "f" then "!", the caret has advanced past the typed text.
        let last = canvases.last().unwrap();
        assert_eq!(last.cursor_declaration(), Some(cd(3, 0)));
    }

    #[apply(test!)]
    async fn test_text_input_paste() {
        // A bracketed paste delivers the whole text as one event and one insertion.
        let actual = element!(MyComponent)
            .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
                vec![
                    TerminalEvent::Paste("foo".to_string()),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                ],
            )))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .await;
        let expected = vec!["  \n", " foo! \n"];
        assert_eq!(actual, expected);
    }

    #[apply(test!)]
    async fn test_text_input_paste_strips_newlines_in_single_line_mode() {
        // Pasting multi-line text into a single-line input must not be interpreted
        // as pressing Enter; newlines are replaced with spaces.
        let actual = element!(MyComponent)
            .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
                vec![
                    TerminalEvent::Paste("a\r\nb".to_string()),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                ],
            )))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .await;
        let expected = vec!["  \n", " a b! \n"];
        assert_eq!(actual, expected);
    }

    #[apply(test!)]
    async fn test_text_input_initial_value() {
        let actual = element! {
            MyComponent(initial_value: "foo")
        }
        .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
            vec![
                TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('!'))),
            ],
        )))
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .await;
        let expected = vec![" foo \n", " foo! \n"];
        assert_eq!(actual, expected);
    }

    #[apply(test!)]
    async fn test_text_input_overflow() {
        let actual = element!(MyComponent)
            .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
                vec![
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Repeat, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('x'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('!'))),
                ],
            )))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .await;
        let expected = vec!["  \n", " xxxxxxxx! \n"];
        assert_eq!(actual, expected);
    }

    #[apply(test!)]
    async fn test_text_input_kanji() {
        let actual = element!(MyComponent)
            .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
                vec![
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('一'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('一'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('二'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('二'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('!'))),
                ],
            )))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .await;
        let expected = vec!["  \n", " 一二! \n"];
        assert_eq!(actual, expected);
    }

    #[apply(test!)]
    async fn test_text_input_multiline_newline() {
        let actual = element!(MyMultilineComponent)
            .mock_terminal_render_loop(MockTerminalConfig::with_events(futures::stream::iter(
                vec![
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('f'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('f'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('o'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('o'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('o'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('o'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('\n'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('\n'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('!'))),
                    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Release, KeyCode::Char('!'))),
                ],
            )))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .await;
        let expected = vec!["  \n\n\n", " foo\n ! \n\n"];
        assert_eq!(actual, expected);
    }

    /// `auto_grow` derives the input's height from its wrapped row count
    /// instead of filling the container, so the rendered row count follows the
    /// content. Matches upstream #225.
    #[test]
    fn test_text_input_auto_grow_height_follows_wrapped_rows() {
        #[derive(Default, Props)]
        struct AutoGrowProps {
            value: String,
        }

        #[component]
        fn AutoGrowInput(props: &AutoGrowProps) -> impl Into<AnyElement<'static>> {
            element! {
                View(width: 6, height: 4) {
                    TextInput(
                        has_focus: false,
                        multiline: true,
                        auto_grow: true,
                        value: props.value.clone(),
                        on_change: |_| {},
                    )
                }
            }
        }

        let one_row = element!(AutoGrowInput(value: "a".to_string()))
            .render(None)
            .to_string();
        let three_rows = element!(AutoGrowInput(value: "abc".to_string()))
            .render(None)
            .to_string();

        // Height tracks the wrapped row count rather than staying fixed.
        assert_eq!(one_row.lines().filter(|l| !l.is_empty()).count(), 1);
        assert_eq!(three_rows.lines().filter(|l| !l.is_empty()).count(), 3);
    }

    #[apply(test!)]
    async fn test_default_cursor_uses_pure_inversion_without_forced_white() {
        let canvases: Vec<_> = element! {
            CursorProbe(initial_value: "".to_string(), width: 3, height: 1)
        }
        .mock_terminal_render_loop(MockTerminalConfig::with_events(stream::iter(vec![
            TerminalEvent::Resize(80, 24),
        ])))
        .collect()
        .await;

        let first = &canvases[0];
        let style = first
            .resolved_text_style(0, 0)
            .expect("cursor overlay missing");
        assert!(style.invert, "default cursor should invert the cell");
        assert_eq!(
            style.color, None,
            "default cursor should not force white fg"
        );
    }

    #[apply(test!)]
    async fn test_physical_cursor_mode_no_overlay_but_visible_declaration() {
        use crate::canvas::CursorDeclaration;
        let canvases: Vec<_> = element! {
            CursorProbe(initial_value: "".to_string(), width: 3, height: 1, physical_cursor: true)
        }
        .mock_terminal_render_loop(MockTerminalConfig::with_events(stream::iter(vec![
            TerminalEvent::Resize(80, 24),
        ])))
        .collect()
        .await;

        let first = &canvases[0];
        assert_eq!(
            first.resolved_text_style(0, 0),
            None,
            "physical_cursor mode should NOT apply any overlay"
        );
        assert_eq!(
            first.cursor_declaration(),
            Some(CursorDeclaration {
                x: 0,
                y: 0,
                visible: true,
            }),
            "physical_cursor mode should declare visible cursor"
        );
    }

    #[apply(test!)]
    async fn test_cursor_overlay_covers_both_cells_of_wide_character() {
        let canvases: Vec<_> = element! {
            CursorProbe(initial_value: "一二".to_string(), width: 6, height: 1)
        }
        .mock_terminal_render_loop(MockTerminalConfig::with_events(stream::iter(vec![
            TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Left)),
            TerminalEvent::Resize(80, 24),
        ])))
        .collect()
        .await;

        let last = canvases.last().unwrap();
        assert!(last.resolved_text_style(2, 0).unwrap().invert);
        assert!(last.resolved_text_style(3, 0).unwrap().invert);
    }

    #[apply(test!)]
    async fn test_cursor_overlay_is_visible_at_multiline_trailing_newline_eof() {
        let canvases: Vec<_> = element! {
            CursorProbe(initial_value: "a\n".to_string(), width: 4, height: 2, multiline: true)
        }
        .mock_terminal_render_loop(MockTerminalConfig::with_events(stream::iter(vec![
            TerminalEvent::Resize(80, 24),
        ])))
        .collect()
        .await;

        let first = &canvases[0];
        let style = first
            .resolved_text_style(0, 1)
            .expect("expected cursor overlay on trailing newline row");
        assert!(style.invert);
    }

    #[test]
    fn test_text_buffer_cursor_movement() {
        let buffer = TextBuffer::new("foo\nbar baz", 10);
        assert_eq!(buffer.left_of_offset(2), 1);
        assert_eq!(buffer.right_of_offset(2), 3);
        assert_eq!(buffer.above_offset(2, None), 2);
        assert_eq!(buffer.below_offset(2, None), 6);
        assert_eq!(buffer.below_offset(2, Some(5)), 9);
        assert_eq!(buffer.above_offset(5, None), 1);
        assert_eq!(buffer.below_offset(5, None), 5);
        assert_eq!(buffer.above_offset(5, Some(6)), 3);
    }

    #[test]
    fn test_test_buffer_row_column_for_offset() {
        assert_eq!(
            TextBuffer::new("一二!", 10).row_column_for_offset(7),
            (0, 5)
        );

        assert_eq!(
            TextBuffer::new("foo bar bazqux", 10).row_column_for_offset(9),
            (1, 1)
        );

        assert_eq!(
            TextBuffer::new("1234512345", 10).row_column_for_offset(10),
            (0, 10)
        );

        assert_eq!(
            TextBuffer::new("12345123451", 10).row_column_for_offset(11),
            (1, 1)
        );

        assert_eq!(
            TextBuffer::new("asd asd asd", 10).row_column_for_offset(11),
            (1, 3)
        );

        assert_eq!(
            TextBuffer::new("12345123 5 ", 10).row_column_for_offset(11),
            (0, 11)
        );

        assert_eq!(
            TextBuffer::new("asd\n", 10).row_column_for_offset(4),
            (1, 0)
        );
    }

    #[test]
    fn test_new_cursor_offset() {
        let mixed_text = "你好世界，Hello World";
        let cursor_offset = mixed_text.find('W').unwrap();
        assert_eq!(
            new_cursor_offset(
                mixed_text,
                cursor_offset,
                "你好世界，Hello aWorld",
                NewCursorOffsetHint::None
            ),
            cursor_offset + 1
        );

        assert_eq!(
            new_cursor_offset("", 0, "foo", NewCursorOffsetHint::None),
            3
        );
        assert_eq!(
            new_cursor_offset("foo", 3, "foobar", NewCursorOffsetHint::None),
            6
        );
        assert_eq!(
            new_cursor_offset("foobar", 3, "foobar", NewCursorOffsetHint::None),
            3
        );
        assert_eq!(
            new_cursor_offset("foobar", 3, "fooar", NewCursorOffsetHint::None),
            3
        );
        assert_eq!(
            new_cursor_offset("foobar", 3, "fooasdbar", NewCursorOffsetHint::None),
            6
        );
        assert_eq!(
            new_cursor_offset("a\n", 0, "\n", NewCursorOffsetHint::None),
            0
        );
        assert_eq!(
            new_cursor_offset(
                "asddasd\nasdasd",
                3,
                "asdasd\nasdasd",
                NewCursorOffsetHint::Backspace
            ),
            2
        );
        assert_eq!(
            new_cursor_offset(
                "asddasd\nasdasd",
                3,
                "asdasd\nasdasd",
                NewCursorOffsetHint::Deletion
            ),
            3
        );
    }

    #[test]
    fn test_cursor_offsets_are_clamped_to_char_boundaries() {
        assert_eq!(clamp_to_char_boundary("éx", 0), 0);
        assert_eq!(clamp_to_char_boundary("éx", 1), 0);
        assert_eq!(clamp_to_char_boundary("éx", 2), 2);
        assert_eq!(clamp_to_char_boundary("éx", 99), 3);

        assert_eq!(
            new_cursor_offset("éx", 1, "é!x", NewCursorOffsetHint::None),
            4
        );
    }

    // Upstream #233.
    #[cfg(windows)]
    #[test]
    fn test_is_altgr_char() {
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert!(is_altgr_char(KeyCode::Char('@'), ctrl_alt));
        assert!(is_altgr_char(KeyCode::Char('€'), ctrl_alt));
        assert!(!is_altgr_char(KeyCode::Char('a'), ctrl_alt));
        assert!(!is_altgr_char(KeyCode::Char('1'), ctrl_alt));
        assert!(!is_altgr_char(KeyCode::Char('@'), KeyModifiers::CONTROL));
    }

    #[cfg(not(windows))]
    #[test]
    fn test_is_altgr_char() {
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert!(!is_altgr_char(KeyCode::Char('@'), ctrl_alt));
    }
}
