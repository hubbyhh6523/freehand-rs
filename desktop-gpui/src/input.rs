use std::ops::Range;

use gpui::{
    actions, div, fill, point, prelude::*, px, relative, rgb, size, App, AvailableSpace, Bounds,
    ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::lines;

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
        Submit,
        Newline,
        CtrlSubmit,
        Up,
        Down,
        Escape,
    ]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextInput")),
        KeyBinding::new("delete", Delete, Some("TextInput")),
        KeyBinding::new("left", Left, Some("TextInput")),
        KeyBinding::new("right", Right, Some("TextInput")),
        KeyBinding::new("up", Up, Some("TextInput")),
        KeyBinding::new("down", Down, Some("TextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("TextInput")),
        KeyBinding::new("ctrl-a", SelectAll, Some("TextInput")),
        KeyBinding::new("ctrl-v", Paste, Some("TextInput")),
        KeyBinding::new("shift-insert", Paste, Some("TextInput")),
        KeyBinding::new("ctrl-insert", Copy, Some("TextInput")),
        KeyBinding::new("ctrl-c", Copy, Some("TextInput")),
        KeyBinding::new("ctrl-x", Cut, Some("TextInput")),
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("enter", Submit, Some("TextInput")),
        KeyBinding::new("shift-enter", Newline, Some("TextInput")),
        KeyBinding::new("ctrl-enter", CtrlSubmit, Some("TextInput")),
        KeyBinding::new("escape", Escape, Some("TextInput")),
    ]);
}

pub struct Submitted(pub String);

/// The text changed (every key); carries the whole text now.
pub struct Changed(pub String);

/// Escape was pressed while the input had the focus: the form should cancel.
pub struct Cancelled;

/// The field was right-clicked at this window position: the owner should show a menu.
pub struct MenuRequested(pub Point<Pixels>);

impl EventEmitter<Submitted> for TextInput {}
impl EventEmitter<Changed> for TextInput {}
impl EventEmitter<Cancelled> for TextInput {}
impl EventEmitter<MenuRequested> for TextInput {}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    /// Shows bullets instead of the text (for a secret); the real text stays in `content`.
    masked: bool,
    /// A form field: Enter reports the text but leaves it in place.
    keeps: bool,
    /// Reports an empty submission too, for a message box whose attachments carry the turn.
    allow_empty: bool,
    /// Shift+Enter or Ctrl+Enter adds a line; long lines wrap. Off: one line, a paste's
    /// line breaks become spaces.
    multiline: bool,
    /// A text area: Enter adds a line and Ctrl+Enter submits (the message box has it the
    /// other way round).
    enter_newline: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_lines: Vec<gpui::WrappedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    last_line_height: Pixels,
    is_selecting: bool,
}

impl TextInput {
    pub fn new(placeholder: &str, cx: &mut Context<Self>) -> Self {
        TextInput {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.to_string().into(),
            masked: false,
            keeps: false,
            allow_empty: false,
            multiline: false,
            enter_newline: false,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_lines: Vec::new(),
            last_bounds: None,
            last_line_height: px(24.),
            is_selecting: false,
        }
    }

    /// The message box: several lines, growing as it fills.
    pub fn message(placeholder: &str, cx: &mut Context<Self>) -> Self {
        let mut input = Self::new(placeholder, cx);
        input.multiline = true;
        input.allow_empty = true;
        input
    }

    pub fn field(placeholder: &str, secret: bool, cx: &mut Context<Self>) -> Self {
        let mut input = Self::new(placeholder, cx);
        input.masked = secret;
        input.keeps = true;
        input
    }

    /// A multi-line text area for a form: Enter and Shift+Enter add a line; Ctrl+Enter reports
    /// the text but leaves it in place.
    pub fn area(placeholder: &str, cx: &mut Context<Self>) -> Self {
        let mut input = Self::field(placeholder, false, cx);
        input.multiline = true;
        input.enter_newline = true;
        input
    }

    pub fn secret(placeholder: &str, cx: &mut Context<Self>) -> Self {
        let mut input = Self::new(placeholder, cx);
        input.masked = true;
        input
    }

    pub fn focus_handle_clone(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn text(&self) -> String {
        self.content.trim().to_string()
    }

    /// Replaces the hint shown while the text is empty (a form opened in edit mode).
    pub fn set_placeholder(&mut self, placeholder: &str, cx: &mut Context<Self>) {
        self.placeholder = placeholder.to_string().into();
        cx.notify();
    }

    /// Replaces the text (and puts the cursor at its end), as typing it would.
    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.content = text.to_string().into();
        self.selected_range = text.len()..text.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_lines.clear();
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(Changed(self.content.to_string()));
        cx.notify();
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        if self.enter_newline {
            self.add_line(window, cx);
        } else {
            self.submit_now(window, cx);
        }
    }

    /// Escape: lets the owner of the field cancel what it is for (a rename, a search).
    fn escape(&mut self, _: &Escape, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(Cancelled);
    }

    /// Shift+Enter: a new line in the message box and in a text area. A single-line field
    /// ignores it.
    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        self.add_line(window, cx);
    }

    /// Ctrl+Enter: sends in the message box, saves in a text area. A single-line field ignores
    /// the new line it stands for there.
    fn ctrl_submit(&mut self, _: &CtrlSubmit, window: &mut Window, cx: &mut Context<Self>) {
        if self.enter_newline {
            self.submit_now(window, cx);
        } else {
            self.add_line(window, cx);
        }
    }

    fn add_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline && self.marked_range.is_none() {
            self.replace_text_in_range(None, "\n", window, cx);
        }
    }

    /// What Enter does, for a send button to do as well.
    pub fn submit_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            return;
        }
        let text = self.content.trim().to_string();
        if text.is_empty() && !self.allow_empty {
            return;
        }
        if self.keeps {
            cx.emit(Submitted(text));
            return;
        }
        self.content = "".into();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.last_lines.clear();
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(Submitted(text));
        cx.notify();
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx)
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx)
        }
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.move_to(lines::up(&self.content, self.cursor_offset()), window, cx);
        }
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.move_to(lines::down(&self.content, self.cursor_offset()), window, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.select_all_text(window, cx);
    }

    /// Whether the field has text selected.
    pub fn has_selection(&self) -> bool {
        !self.selected_range.is_empty()
    }

    /// Whether the field shows bullets instead of the text it holds.
    pub fn is_masked(&self) -> bool {
        self.masked
    }

    /// Selects everything in the field, for the context menu.
    pub fn select_all_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let to = if self.multiline {
            lines::line_start(&self.content, self.cursor_offset())
        } else {
            0
        };
        self.move_to(to, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let to = if self.multiline {
            lines::line_end(&self.content, self.cursor_offset())
        } else {
            self.content.len()
        };
        self.move_to(to, window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                return;
            }
            self.select_to(prev, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                return;
            }
            self.select_to(next, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), window, cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        cx.stop_propagation();
        cx.emit(MenuRequested(event.position));
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        self.paste_text(window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        self.copy_selection_text(cx);
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        self.cut_selection_text(window, cx);
    }

    /// Pastes the clipboard into the field, keeping one line for a single-line field.
    pub fn paste_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            let text = if self.multiline {
                text
            } else {
                text.replace('\n', " ")
            };
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    /// Copies the selected text; a masked field never copies its secret.
    pub fn copy_selection_text(&mut self, cx: &mut Context<Self>) -> bool {
        if self.masked || self.selected_range.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(
            self.content[self.selected_range.clone()].to_string(),
        ));
        true
    }

    /// Copies and removes the selected text, for the context menu.
    pub fn cut_selection_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.masked {
            return;
        }
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let Some(bounds) = self.last_bounds.as_ref() else {
            return 0;
        };
        if self.last_lines.is_empty() {
            return 0;
        }
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        let local = position - bounds.origin;
        let mut y = px(0.);
        let mut start = 0usize;
        for line in &self.last_lines {
            let height = line.size(self.last_line_height).height;
            if local.y < y + height {
                let inside = point(local.x, local.y - y);
                let found = line
                    .closest_index_for_position(inside, self.last_line_height)
                    .unwrap_or_else(|edge| edge);
                return (start + found).min(self.content.len());
            }
            y += height;
            start += line.len() + 1;
        }
        self.content.len()
    }

    /// Where byte `offset` of the shown text sits, relative to the text's top-left.
    fn position_for_offset(&self, offset: usize) -> Option<Point<Pixels>> {
        let mut y = px(0.);
        let mut start = 0usize;
        for line in &self.last_lines {
            let end = start + line.len();
            if offset <= end {
                let inside = line.position_for_index(offset - start, self.last_line_height)?;
                return Some(point(inside.x, y + inside.y));
            }
            y += line.size(self.last_line_height).height;
            start = end + 1;
        }
        None
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        window.notify_text_input_changed(&self.focus_handle);
        if !self.masked {
            cx.emit(Changed(self.content.to_string()));
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_length_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(insertion_start_utf16 + selected.start.min(inserted_length_utf16)
                        ..insertion_start_utf16 + selected.end.min(inserted_length_utf16)),
                )
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.masked {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        let from = self.position_for_offset(range.start)?;
        let to = self.position_for_offset(range.end)?;
        Some(Bounds::from_corners(
            point(bounds.left() + from.x, bounds.top() + from.y),
            point(
                bounds.left() + to.x,
                bounds.top() + to.y + self.last_line_height,
            ),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.last_bounds?.localize(&point)?;
        let utf8_index = self.index_for_mouse_position(point);
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    lines: Vec<gpui::WrappedLine>,
    line_height: Pixels,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
}

/// The most lines the message box grows to before it scrolls.
const MAX_ROWS: usize = 8;

impl gpui::Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        if !input.multiline {
            style.size.height = window.line_height().into();
            return (window.request_layout(style, [], cx), ());
        }
        // Height follows the wrapped row count, measured at the width layout offers.
        let text: SharedString = if input.content.is_empty() {
            input.placeholder.clone()
        } else {
            input.content.clone()
        };
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let run = TextRun {
            len: text.len(),
            font: text_style.font(),
            color: text_style.color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let layout = window.request_measured_layout(style, move |known, available, window, _cx| {
            let width = known.width.unwrap_or(match available.width {
                AvailableSpace::Definite(w) => w,
                _ => px(10_000.),
            });
            let rows = window
                .text_system()
                .shape_text(
                    text.clone(),
                    font_size,
                    std::slice::from_ref(&run),
                    Some(width),
                    None,
                )
                .map(|shaped| {
                    shaped
                        .iter()
                        .map(|line| (line.size(line_height).height / line_height).round() as usize)
                        .sum::<usize>()
                })
                .unwrap_or(1)
                .clamp(1, MAX_ROWS);
            size(width, line_height * rows)
        });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let multiline = input.multiline;
        let style = window.text_style();

        // A secret shows one bullet per character; offsets are translated to match.
        const BULLET: &str = "\u{2022}";
        let masked = input.masked;
        let to_shown = |offset: usize| -> usize {
            if masked {
                content[..offset.min(content.len())].chars().count() * BULLET.len()
            } else {
                offset
            }
        };
        let shown: SharedString = if masked && !content.is_empty() {
            BULLET.repeat(content.chars().count()).into()
        } else {
            content.clone()
        };
        let selected_range = to_shown(selected_range.start)..to_shown(selected_range.end);
        let cursor = to_shown(cursor);
        let marked = if masked {
            None
        } else {
            input.marked_range.clone()
        };

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), gpui::hsla(0., 0., 0.55, 1.0))
        } else {
            (shown, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = marked.as_ref() {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let wrap = if multiline {
            Some(bounds.size.width)
        } else {
            None
        };
        let lines: Vec<gpui::WrappedLine> = window
            .text_system()
            .shape_text(display_text, font_size, &runs, wrap, None)
            .map(|lines| lines.into_iter().collect())
            .unwrap_or_default();

        // Where an offset of the shown text is, relative to the text's top-left.
        let place = |offset: usize| -> Point<Pixels> {
            let mut y = px(0.);
            let mut start = 0usize;
            for line in &lines {
                let end = start + line.len();
                if offset <= end {
                    if let Some(inside) = line.position_for_index(offset - start, line_height) {
                        return point(inside.x, y + inside.y);
                    }
                    break;
                }
                y += line.size(line_height).height;
                start = end + 1;
            }
            point(px(0.), y)
        };

        let mut selections = Vec::new();
        let mut cursor_quad = None;
        if selected_range.is_empty() {
            let at = place(cursor);
            cursor_quad = Some(fill(
                Bounds::new(
                    point(bounds.left() + at.x, bounds.top() + at.y),
                    size(px(2.), line_height),
                ),
                rgb(0x569cd6),
            ));
        } else {
            // One rectangle per visual row the selection crosses.
            let from = place(selected_range.start);
            let to = place(selected_range.end);
            let mut row_y = from.y;
            while row_y <= to.y {
                let left = if row_y == from.y { from.x } else { px(0.) };
                let right = if row_y == to.y {
                    to.x
                } else {
                    bounds.size.width
                };
                selections.push(fill(
                    Bounds::from_corners(
                        point(bounds.left() + left, bounds.top() + row_y),
                        point(
                            bounds.left() + right.max(left + px(4.)),
                            bounds.top() + row_y + line_height,
                        ),
                    ),
                    gpui::rgba(0x3f7fd980),
                ));
                row_y += line_height;
            }
        }
        PrepaintState {
            lines,
            line_height,
            cursor: cursor_quad,
            selections,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for selection in prepaint.selections.drain(..) {
            window.paint_quad(selection)
        }
        let line_height = prepaint.line_height;
        let mut origin = bounds.origin;
        for line in &prepaint.lines {
            line.paint(
                origin,
                line_height,
                gpui::TextAlign::Left,
                Some(bounds),
                window,
                cx,
            )
            .unwrap();
            origin.y += line.size(line_height).height;
        }

        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        let lines = std::mem::take(&mut prepaint.lines);
        self.input.update(cx, |input, _cx| {
            // A placeholder is not the text: keep no layout, so the mouse finds offset 0.
            input.last_lines = if input.content.is_empty() {
                Vec::new()
            } else {
                lines
            };
            input.last_bounds = Some(bounds);
            input.last_line_height = line_height;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::ctrl_submit))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::escape))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .w_full()
            .line_height(px(24.))
            .text_size(px(15.))
            .text_color(rgb(0xe6e6e6))
            .child(div().w_full().child(TextElement { input: cx.entity() }))
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
