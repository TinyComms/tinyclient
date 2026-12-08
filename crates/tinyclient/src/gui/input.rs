//! The text field: one line for search, or many for the composer. It began as GPUI's
//! `examples/input.rs` (Zed Industries, Apache-2.0) and keeps its IME handling; the editing itself
//! is `composer::edit`, which has the tests.
//!
//! A multi-line field wraps at its width, grows to `MAX_ROWS` lines and then scrolls inside.
//! Nothing here runs a timer: the caret does not blink, so an idle field costs no frames.

use super::composer::edit::{Editor, Motion, PlainRows, Rows};
use super::theme;
use super::components::{menu, menu_item, menu_item_disabled, menu_separator};
use palette::IntoColor;
use gpui::{
    actions, div, fill, point, prelude::*, px, relative, size, AnyElement, App, Bounds, ClipboardEntry, ClipboardItem, Context,
    CursorStyle, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, Font, GlobalElementId, Hsla, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollWheelEvent,
    CaretPosition, FontStyle, FontWeight, SharedString, ShapedText, StrikethroughStyle, Style, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window,
};
use std::ops::Range;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

/// Lines a multi-line field shows before it scrolls.
pub const MAX_ROWS: usize = 8;

/// A phone's field grows to five lines (120 pt) and then scrolls inside, as the dock in
/// `01-ia-navigation.md` Q3 does.
pub fn max_rows() -> usize {
    if crate::gui::phone::active() {
        5
    } else {
        MAX_ROWS
    }
}

actions!(
    text_input,
    [
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToLineStart,
        DeleteToLineEnd,
        Left,
        Right,
        Up,
        Down,
        WordLeft,
        WordRight,
        LineStart,
        LineEnd,
        DocStart,
        DocEnd,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectWordLeft,
        SelectWordRight,
        SelectLineStart,
        SelectLineEnd,
        SelectDocStart,
        SelectDocEnd,
        SelectAll,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Undo,
        Redo,
        Submit,
        SubmitAlways,
        Newline,
        Escape,
        Tab,
        SubmitAlt,
        PageUp,
        PageDown,
        FormatBold,
        FormatItalic,
        FormatUnderline,
        FormatStrike,
        FormatLink,
        FormatBulletList,
        FormatOrderedList,
        FormatCode,
        FormatCodeBlock,
        FormatQuote,
        FormatSpoiler,
    ]
);

// A grid's own key, bound where the holder says a cell of it is chosen (`PickerGrid`).
actions!(picker, [Star]);

// The composer's own keys, bound where its card is focused.
actions!(composer, [PickEmoji, PickGifs]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(text_bindings());
    // F stars the chosen GIF or sticker; with no cell chosen it is a letter for the search.
    cx.bind_keys([KeyBinding::new("f", Star, Some("PickerGrid"))]);
    let composer = Some("Composer");
    cx.bind_keys([
        KeyBinding::new("secondary-e", PickEmoji, composer),
        KeyBinding::new("secondary-shift-g", PickGifs, composer),
    ]);
}

pub(super) fn text_bindings() -> Vec<KeyBinding> {
    let context = Some("TextInput");
    let bindings = vec![
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("shift-backspace", Backspace, context),
        KeyBinding::new("delete", Delete, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "alt-backspace" } else { "ctrl-backspace" }, DeleteWordLeft, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "alt-delete" } else { "ctrl-delete" }, DeleteWordRight, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "cmd-backspace" } else { "ctrl-shift-backspace" }, DeleteToLineStart, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("up", Up, context),
        KeyBinding::new("down", Down, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "alt-left" } else { "ctrl-left" }, WordLeft, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "alt-right" } else { "ctrl-right" }, WordRight, context),
        KeyBinding::new("home", LineStart, context),
        KeyBinding::new("end", LineEnd, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "cmd-up" } else { "ctrl-home" }, DocStart, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "cmd-down" } else { "ctrl-end" }, DocEnd, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("shift-up", SelectUp, context),
        KeyBinding::new("shift-down", SelectDown, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "alt-shift-left" } else { "ctrl-shift-left" }, SelectWordLeft, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "alt-shift-right" } else { "ctrl-shift-right" }, SelectWordRight, context),
        KeyBinding::new("shift-home", SelectLineStart, context),
        KeyBinding::new("shift-end", SelectLineEnd, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "cmd-shift-up" } else { "ctrl-shift-home" }, SelectDocStart, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "cmd-shift-down" } else { "ctrl-shift-end" }, SelectDocEnd, context),
        KeyBinding::new("secondary-a", SelectAll, context),
        KeyBinding::new("secondary-v", Paste, context),
        KeyBinding::new("secondary-c", Copy, context),
        KeyBinding::new("secondary-x", Cut, context),
        KeyBinding::new("secondary-z", Undo, context),
        KeyBinding::new("secondary-shift-z", Redo, context),
        KeyBinding::new(if cfg!(target_os = "macos") { "ctrl-cmd-space" } else { "ctrl-alt-space" }, ShowCharacterPalette, context),
        KeyBinding::new("enter", Submit, context),
        KeyBinding::new("secondary-enter", SubmitAlways, context),
        KeyBinding::new("shift-enter", Newline, context),
        KeyBinding::new("alt-enter", SubmitAlt, context),
        KeyBinding::new("escape", Escape, context),
        KeyBinding::new("tab", Tab, context),
        KeyBinding::new("pageup", PageUp, context),
        KeyBinding::new("pagedown", PageDown, context),
    ];
    // Redo is also Ctrl+Y where the platform says so. On macOS that key is Emacs's yank.
    #[cfg(not(target_os = "macos"))]
    let bindings = bindings.into_iter().chain([KeyBinding::new("ctrl-y", Redo, context)]).collect();
    #[cfg(target_os = "macos")]
    let bindings = bindings.into_iter().chain([
        KeyBinding::new("cmd-left", LineStart, context),
        KeyBinding::new("cmd-right", LineEnd, context),
        KeyBinding::new("cmd-shift-left", SelectLineStart, context),
        KeyBinding::new("cmd-shift-right", SelectLineEnd, context),
        KeyBinding::new("ctrl-h", Backspace, context),
        KeyBinding::new("ctrl-d", Delete, context),
        KeyBinding::new("ctrl-w", DeleteWordLeft, context),
        KeyBinding::new("ctrl-k", DeleteToLineEnd, context),
        KeyBinding::new("ctrl-b", Left, context),
        KeyBinding::new("ctrl-f", Right, context),
        KeyBinding::new("ctrl-p", Up, context),
        KeyBinding::new("ctrl-n", Down, context),
        KeyBinding::new("ctrl-a", LineStart, context),
        KeyBinding::new("ctrl-e", LineEnd, context),
    ]).collect();
    bindings
}

pub enum InputEvent {
    Changed,
    Submit,
}

/// Option-Return in a field whose holder asked for it (`set_alt_submits`): a silent send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmitSilently;

/// Keys the field has no use for itself, for whoever holds it: Escape always; Up and Down in a
/// single-line field, and Up in an empty multi-line one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKey {
    Escape,
    Up,
    Down,
}

/// Keys for a grid the holder draws under a one-line field (`set_grid`): Page Up and Down and
/// Shift-Return always; while a cell is chosen (`set_in_grid`), Left, Right and Command-Up and
/// Down too, which otherwise move the caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputGrid {
    Left,
    Right,
    /// Page Up, Command-Up: the previous section.
    SectionUp,
    /// Page Down, Command-Down: the next section.
    SectionDown,
    /// Shift-Return: choose and keep the grid open.
    Keep,
}

/// Keys for a list the holder has open over the field (`set_list_open`): while it is, the
/// arrows, Return and Tab go to the list and not to the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputList {
    Up,
    Down,
    Complete,
}

/// A paste that was not text, for the holder to attach. The field takes nothing from it.
#[derive(Debug, Clone, PartialEq)]
pub enum InputPaste {
    Image(gpui::Image),
    Files(Vec<std::path::PathBuf>),
}

impl EventEmitter<InputEvent> for TextInput {}
impl EventEmitter<InputKey> for TextInput {}
impl EventEmitter<InputList> for TextInput {}
impl EventEmitter<InputGrid> for TextInput {}
impl EventEmitter<InputPaste> for TextInput {}
impl EventEmitter<SubmitSilently> for TextInput {}

/// One visual line of the field as last drawn.
struct Row {
    range: Range<usize>,
    /// The hard line it is a piece of, and where that line starts in the text.
    line: usize,
    line_start: usize,
    /// Which visual line of its hard line this is, counted from the top.
    index: usize,
    /// Soft-wrapped: the next row continues the same hard line.
    wraps: bool,
}

/// Display text and the translation between editor and painted byte offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DisplayText {
    text: SharedString,
    /// Grapheme boundaries in the real value. No secret bytes enter the shaped text.
    source_offsets: Option<Vec<usize>>,
}

impl DisplayText {
    fn new(text: &str, secret: bool) -> Self {
        if !secret {
            return Self { text: text.to_owned().into(), source_offsets: None };
        }
        let mut offsets: Vec<usize> = text.grapheme_indices(true).map(|(offset, _)| offset).collect();
        let masked = "•".repeat(offsets.len());
        offsets.push(text.len());
        Self { text: masked.into(), source_offsets: Some(offsets) }
    }

    fn painted(&self, offset: usize) -> usize {
        match &self.source_offsets {
            Some(offsets) => offsets.partition_point(|at| *at <= offset).saturating_sub(1) * "•".len(),
            None => offset.min(self.text.len()),
        }
    }

    fn source(&self, offset: usize) -> usize {
        match &self.source_offsets {
            Some(offsets) => offsets[(offset / "•".len()).min(offsets.len() - 1)],
            None => offset.min(self.text.len()),
        }
    }
}

/// Secret fields never publish their value to Copy, Cut or PRIMARY.
fn exported_text(text: &str, secret: bool) -> Option<String> {
    (!secret).then(|| text.to_owned())
}

/// Native input services need a document with the same UTF-16 and scalar indices.
fn native_text(text: &str, secret: bool) -> Option<String> {
    Some(if secret {
        // Android computes surrounding deletion in both UTF-16 units and Unicode scalars.
        // Keep both coordinate systems intact without giving its mirrored buffer plaintext.
        // Painting uses the separate grapheme mask, so these symbols are never drawn.
        text.chars().map(|ch| if ch.len_utf16() == 2 { '🔒' } else { '•' }).collect()
    } else {
        text.to_owned()
    })
}

/// The field's text as shaped for one width.
struct Laid {
    lines: Vec<ShapedText>,
    rows: Vec<Row>,
    text: SharedString,
    display: DisplayText,
    line_height: Pixels,
}

impl Laid {
    /// The x of `offset` within its row. Positions are measured within each visual line, so a
    /// row starts at 0. At the end of a soft-wrapped row the caret stays on that row, as it did
    /// when the row was measured against the unwrapped line.
    fn x(&self, row: &Row, offset: usize) -> Pixels {
        let line = &self.lines[row.line];
        let offset = offset.clamp(row.range.start, row.range.end) - row.line_start;
        let caret = if row.wraps && offset == row.range.end - row.line_start {
            CaretPosition::attached_to_previous_cluster(offset)
        } else {
            CaretPosition::attached_to_next_cluster(offset)
        };
        line.visual_position_for_caret(caret, self.line_height).map_or(px(0.), |point| point.x)
    }
}

impl Rows for Laid {
    fn count(&self) -> usize {
        self.rows.len()
    }

    fn range(&self, row: usize) -> Range<usize> {
        let range = &self.rows[row].range;
        self.display.source(range.start)..self.display.source(range.end)
    }

    fn x_of(&self, row: usize, offset: usize) -> f32 {
        self.x(&self.rows[row], self.display.painted(offset)).into()
    }

    fn offset_at(&self, row: usize, x: f32) -> usize {
        let row = &self.rows[row];
        // Hit-test at the middle of the row's own band, so the y picks this visual line.
        let y = self.line_height * row.index as f32 + self.line_height / 2.;
        let hit = self.lines[row.line].closest_byte_index_for_pixel_point(point(px(x.max(0.)), y), self.line_height);
        let found = row.line_start + hit.unwrap_or_else(|index| index);
        // The end of a wrapped row is the start of the next; stay on this one.
        let end = if row.wraps {
            self.text[row.range.clone()]
                .char_indices()
                .next_back()
                .map_or(row.range.start, |(ix, _)| row.range.start + ix)
        } else {
            row.range.end
        };
        self.display.source(found.clamp(row.range.start, end.max(row.range.start)))
    }
}

/// Byte ranges of the markup characters in one line, which stay visible but step back.
fn markup(line: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if trimmed.starts_with("```") {
        found.push(indent..indent + 3);
        return found;
    }
    for lead in ["> ", "- ", "* "] {
        if trimmed.starts_with(lead) {
            found.push(indent..indent + 1);
        }
    }
    let bytes = line.as_bytes();
    let mut at = found.last().map_or(0, |range: &Range<usize>| range.end);
    while at < bytes.len() {
        let marker = [("**", 2), ("~~", 2), ("`", 1), ("_", 1), ("*", 1)]
            .into_iter()
            .find(|(marker, _)| line[at..].starts_with(marker));
        let Some((marker, len)) = marker else {
            at += line[at..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        // A marker opens only against text, and needs its partner later in the line.
        let inside = &line[at + len..];
        let opens = inside.chars().next().is_some_and(|ch| !ch.is_whitespace())
            && (marker != "_" || line[..at].chars().next_back().is_none_or(|ch| !ch.is_alphanumeric()));
        match inside.find(marker).filter(|close| opens && *close > 0) {
            Some(close) => {
                found.push(at..at + len);
                found.push(at + len + close..at + 2 * len + close);
                at += 2 * len + close;
            }
            None => at += len,
        }
    }
    found
}

pub struct TextInput {
    focus_handle: FocusHandle,
    editor: Editor,
    placeholder: SharedString,
    secret: bool,
    laid: Option<Rc<Laid>>,
    bounds: Option<Bounds<Pixels>>,
    line_height: Pixels,
    /// How far the text is scrolled: down in a multi-line field, sideways in a single-line one.
    scroll: Pixels,
    /// When true, prepaint keeps the caret's row inside the viewport. Cleared after painting
    /// and on wheel/scrollbar scrolling so the user can scroll away from the caret freely.
    follow_caret: bool,
    /// Active drag on the multiline scrollbar thumb: pointer's offset from the thumb's top.
    scrollbar_drag: Option<Pixels>,
    is_selecting: bool,
    list_open: bool,
    alt_submits: bool,
    grid: bool,
    in_grid: bool,
    /// Ranges drawn as mentions. The holder keeps them in step with the text.
    highlights: Vec<Range<usize>>,
    /// Misspellings in a composer field. Empty unless [`TextInput::set_checking`] is on.
    misses: Vec<super::spell::Miss>,
    /// Bumped on each edit so a check that finished late does not paint over a newer draft.
    spell_generation: u64,
    checking: bool,
    edit_menu: Option<EditMenu>,
    /// Network whose markdown this draft paints and formats. `None` for plain fields.
    format_network: Option<protocol::Network>,
}

#[derive(Clone)]
struct EditMenu {
    at: Point<Pixels>,
    can_paste: bool,
    has_image: bool,
    miss: Option<super::spell::Miss>,
}

impl TextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> TextInput {
        TextInput::with(false, placeholder, cx)
    }

    /// A single-line value whose actual text is kept only by the editor and its holder.
    pub fn secret(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> TextInput {
        let mut input = TextInput::new(placeholder, cx);
        input.secret = true;
        input
    }

    /// Return sends, Shift-Return breaks the line.
    pub fn multiline(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> TextInput {
        TextInput::with(true, placeholder, cx)
    }

    fn with(multiline: bool, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> TextInput {
        TextInput {
            focus_handle: cx.focus_handle().tab_index(0).tab_stop(true),
            editor: Editor::new(multiline),
            placeholder: placeholder.into(),
            secret: false,
            laid: None,
            bounds: None,
            line_height: px(20.),
            scroll: px(0.),
            follow_caret: true,
            scrollbar_drag: None,
            is_selecting: false,
            list_open: false,
            alt_submits: false,
            grid: false,
            in_grid: false,
            highlights: Vec::new(),
            misses: Vec::new(),
            spell_generation: 0,
            checking: false,
            edit_menu: None,
            format_network: None,
        }
    }

    /// Paint and format markdown for `network` while this draft is open. `None` for plain fields.
    pub fn set_format_network(&mut self, network: Option<protocol::Network>, cx: &mut Context<Self>) {
        if self.format_network != network {
            self.format_network = network;
            cx.notify();
        }
    }

    pub fn selection(&self) -> Range<usize> {
        self.editor.selection()
    }

    /// The selection bar and the format keys share this.
    pub fn format_with(&mut self, kind: super::composer::format::Kind, cx: &mut Context<Self>) {
        self.apply_format(kind, cx);
    }

    /// Underline misspellings. Only the composer asks for this.
    pub fn set_checking(&mut self, on: bool) {
        self.checking = on;
    }

    pub fn text(&self) -> &str {
        self.editor.text()
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>) {
        self.placeholder = placeholder.into();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.set_text("", cx);
        cx.emit(InputEvent::Changed);
    }

    /// Puts another draft in the field, caret at its end. Not an edit: nothing is emitted and
    /// undo does not lead back to the text that was here.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.edit_menu = None;
        self.editor.set_text(text);
        self.laid = None;
        self.scroll = px(0.);
        self.follow_caret = true;
        self.scrollbar_drag = None;
        self.is_selecting = false;
        cx.notify();
        self.schedule_spell(cx);
    }

    pub fn cursor(&self) -> usize {
        self.editor.cursor()
    }

    pub fn set_list_open(&mut self, open: bool) {
        self.list_open = open;
    }

    /// The holder draws a grid under the field and takes its keys (`InputGrid`).
    pub fn set_grid(&mut self, on: bool) {
        self.grid = on;
    }

    /// A cell of the holder's grid is chosen: the arrows sideways move it, not the caret.
    pub fn set_in_grid(&mut self, on: bool) {
        self.in_grid = on;
    }

    /// Option-Return sends silently rather than breaking the line.
    pub fn set_alt_submits(&mut self, on: bool) {
        self.alt_submits = on;
    }

    pub fn set_highlights(&mut self, highlights: Vec<Range<usize>>, cx: &mut Context<Self>) {
        if self.highlights != highlights {
            self.highlights = highlights;
            cx.notify();
        }
    }

    /// Types `text` at the caret, as a key would.
    pub fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        self.editor.insert(text);
        self.edited(cx);
    }

    /// Puts `text` in place of `range`, caret after it: one step for undo.
    pub fn replace(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.editor.replace(range, text);
        self.edited(cx);
    }

    fn rows(&self) -> Rc<dyn Rows> {
        match &self.laid {
            Some(laid) if laid.display == DisplayText::new(self.editor.text(), self.secret) => laid.clone(),
            _ => Rc::new(PlainRows::new(self.editor.text(), None)),
        }
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        self.edit_menu = None;
        self.follow_caret = true;
        cx.emit(InputEvent::Changed);
        cx.notify();
        self.schedule_spell(cx);
    }

    /// Ask the system checker off this thread, and only after a short pause, so a frame never waits.
    fn schedule_spell(&mut self, cx: &mut Context<Self>) {
        let on = self.checking && self.editor.is_multiline() && !self.secret && super::app::prefs::choices().spell;
        self.spell_generation = self.spell_generation.wrapping_add(1);
        self.misses.clear();
        if !on {
            return;
        }
        let text = self.editor.text().to_owned();
        let caret = self.editor.cursor();
        let extra = self.highlights.clone();
        let generation = self.spell_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
            let still = this.update(cx, |this, _| this.spell_generation == generation).unwrap_or(false);
            if !still {
                return;
            }
            let checked = text.clone();
            let misses = cx.background_executor().spawn(async move { super::spell::check(&checked, caret, &extra) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.spell_generation != generation || this.editor.text() != text {
                    return;
                }
                this.misses = misses;
                cx.notify();
            });
        })
        .detach();
    }

    fn forget_word(&mut self, word: &str, cx: &mut Context<Self>) {
        let text = self.editor.text().to_owned();
        self.misses.retain(|miss| !text.get(miss.range.clone()).is_some_and(|got| got.eq_ignore_ascii_case(word)));
        cx.notify();
    }

    fn go(&mut self, motion: Motion, extend: bool, cx: &mut Context<Self>) {
        let rows = self.rows();
        self.editor.go(motion, extend, rows.as_ref());
        self.follow_caret = true;
        if extend { self.publish_primary(cx); }
        cx.notify();
    }

    fn remove(&mut self, motion: Motion, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows();
        if self.editor.delete(motion, rows.as_ref()) {
            self.edited(cx);
        } else {
            window.play_system_bell();
        }
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        self.remove(Motion::Left, window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        self.remove(Motion::Right, window, cx);
    }

    fn delete_word_left(&mut self, _: &DeleteWordLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.remove(Motion::WordLeft, window, cx);
    }

    fn delete_word_right(&mut self, _: &DeleteWordRight, window: &mut Window, cx: &mut Context<Self>) {
        self.remove(Motion::WordRight, window, cx);
    }

    fn delete_to_line_start(&mut self, _: &DeleteToLineStart, window: &mut Window, cx: &mut Context<Self>) {
        self.remove(Motion::LineStart, window, cx);
    }

    fn delete_to_line_end(&mut self, _: &DeleteToLineEnd, _: &mut Window, cx: &mut Context<Self>) {
        if self.editor.delete_to_line_end() {
            self.edited(cx);
        }
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        match self.grid && self.in_grid {
            true => cx.emit(InputGrid::Left),
            false => self.go(Motion::Left, false, cx),
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        match self.grid && self.in_grid {
            true => cx.emit(InputGrid::Right),
            false => self.go(Motion::Right, false, cx),
        }
    }

    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        match self.grid {
            true => cx.emit(InputGrid::SectionUp),
            false => cx.propagate(),
        }
    }

    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        match self.grid {
            true => cx.emit(InputGrid::SectionDown),
            false => cx.propagate(),
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_open {
            cx.emit(InputList::Up);
        } else if !self.editor.is_multiline() || self.editor.text().is_empty() {
            cx.emit(InputKey::Up);
        } else {
            self.go(Motion::Up, false, cx);
        }
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_open {
            cx.emit(InputList::Down);
        } else if self.editor.is_multiline() {
            self.go(Motion::Down, false, cx);
        } else {
            cx.emit(InputKey::Down);
        }
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::WordLeft, false, cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::WordRight, false, cx);
    }

    fn line_start(&mut self, _: &LineStart, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::LineStart, false, cx);
    }

    fn line_end(&mut self, _: &LineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::LineEnd, false, cx);
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        match self.grid && self.in_grid {
            true => cx.emit(InputGrid::SectionUp),
            false => self.go(Motion::DocStart, false, cx),
        }
    }

    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        match self.grid && self.in_grid {
            true => cx.emit(InputGrid::SectionDown),
            false => self.go(Motion::DocEnd, false, cx),
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::Left, true, cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::Right, true, cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::Up, true, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::Down, true, cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::WordLeft, true, cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::WordRight, true, cx);
    }

    fn select_line_start(&mut self, _: &SelectLineStart, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::LineStart, true, cx);
    }

    fn select_line_end(&mut self, _: &SelectLineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::LineEnd, true, cx);
    }

    fn select_doc_start(&mut self, _: &SelectDocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::DocStart, true, cx);
    }

    fn select_doc_end(&mut self, _: &SelectDocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.go(Motion::DocEnd, true, cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.editor.select_all();
        self.publish_primary(cx);
        cx.notify();
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        // Return during composition belongs to the input method.
        if self.editor.marked().is_some() {
            return;
        }
        if self.list_open {
            cx.emit(InputList::Complete);
        } else if self.editor.is_multiline() && super::app::prefs::choices().command_return {
            // Settings › Messages › Send with ⌘Return (M1): Return adds a line.
            self.newline(&Newline, window, cx);
        } else {
            cx.emit(InputEvent::Submit);
        }
    }

    /// Tab completes from an open list. With none, a multi-line field takes nothing from it;
    /// a single-line field leaves the key to whoever holds it.
    fn tab(&mut self, _: &Tab, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_open {
            cx.emit(InputList::Complete);
        } else {
            cx.propagate();
        }
    }

    fn submit_always(&mut self, _: &SubmitAlways, _: &mut Window, cx: &mut Context<Self>) {
        self.editor.unmark();
        cx.emit(InputEvent::Submit);
    }

    fn submit_alt(&mut self, _: &SubmitAlt, window: &mut Window, cx: &mut Context<Self>) {
        if !self.alt_submits || !self.editor.is_multiline() {
            self.newline(&Newline, window, cx);
        } else if self.editor.marked().is_none() {
            cx.emit(SubmitSilently);
        }
    }

    fn newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        if self.grid && !self.editor.is_multiline() {
            if self.editor.marked().is_none() {
                cx.emit(InputGrid::Keep);
            }
        } else if self.editor.newline() {
            self.edited(cx);
        } else if self.editor.marked().is_none() {
            cx.emit(InputEvent::Submit);
        }
    }

    fn escape(&mut self, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        if self.edit_menu.take().is_some() {
            cx.notify();
        } else {
            cx.emit(InputKey::Escape);
        }
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.undo() {
            self.edited(cx);
        } else {
            window.play_system_bell();
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.redo() {
            self.edited(cx);
        } else {
            window.play_system_bell();
        }
    }

    fn show_character_palette(&mut self, _: &ShowCharacterPalette, window: &mut Window, _: &mut Context<Self>) {
        window.show_character_palette();
    }

    fn apply_format(&mut self, kind: super::composer::format::Kind, cx: &mut Context<Self>) {
        let supported = self
            .format_network
            .is_some_and(|network| super::composer::format::supports(network, kind));
        if !supported || self.secret {
            return;
        }
        let (text, range) = super::composer::format::apply(self.editor.text(), self.editor.selection(), kind);
        if text == self.editor.text() {
            return;
        }
        let end = self.editor.text().len();
        self.editor.replace(0..end, &text);
        self.editor.select(range);
        self.edited(cx);
    }

    fn format_bold(&mut self, _: &FormatBold, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::Bold, cx);
    }

    fn format_italic(&mut self, _: &FormatItalic, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::Italic, cx);
    }

    /// ⌘U is also Attach File. A field whose network does not support underline gives the key back.
    fn format_underline(&mut self, _: &FormatUnderline, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .format_network
            .is_some_and(|network| super::composer::format::supports(network, super::composer::format::Kind::Underline))
        {
            self.apply_format(super::composer::format::Kind::Underline, cx);
        } else {
            window.dispatch_action(Box::new(crate::gui::AttachFile), cx);
        }
    }

    fn format_strike(&mut self, _: &FormatStrike, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::Strike, cx);
    }

    fn format_link(&mut self, _: &FormatLink, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::Link, cx);
    }

    fn format_bullet_list(&mut self, _: &FormatBulletList, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::BulletList, cx);
    }

    fn format_ordered_list(&mut self, _: &FormatOrderedList, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::OrderedList, cx);
    }

    fn format_code(&mut self, _: &FormatCode, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::Code, cx);
    }

    fn format_code_block(&mut self, _: &FormatCodeBlock, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::CodeBlock, cx);
    }

    fn format_quote(&mut self, _: &FormatQuote, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::Quote, cx);
    }

    fn format_spoiler(&mut self, _: &FormatSpoiler, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_format(super::composer::format::Kind::Spoiler, cx);
    }

    /// Finder files first, then a picture that came with no text, else text: a browser's copy
    /// carries both a picture and its words, and stays words.
    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if self.edit_menu.take().is_some() { cx.notify(); }
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        if self.secret {
            if let Some(text) = item.text() {
                self.editor.insert(&text);
                self.edited(cx);
            }
            return;
        }
        match pasted(item.entries()) {
            Pasted::Files(paths) => cx.emit(InputPaste::Files(paths)),
            Pasted::Image(image) => cx.emit(InputPaste::Image(image)),
            Pasted::Text => {
                if let Some(text) = item.text() {
                    if self
                        .format_network
                        .is_some_and(|network| super::composer::format::supports(network, super::composer::format::Kind::Link))
                        && !self.secret
                    {
                        if let Some((next, range)) = super::composer::format::mask_link(self.editor.text(), self.editor.selection(), &text) {
                            let end = self.editor.text().len();
                            self.editor.replace(0..end, &next);
                            self.editor.select(range);
                            self.edited(cx);
                            return;
                        }
                    }
                    self.editor.insert(&text);
                    self.edited(cx);
                }
            }
            Pasted::Nothing => {}
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.editor.selection().is_empty() {
            if let Some(text) = exported_text(self.editor.selected_text(), self.secret) {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if self.secret { return; }
        if let Some(cut) = self.editor.cut() {
            cx.write_to_clipboard(ClipboardItem::new_string(cut));
            self.edited(cx);
        }
    }

    /// Linux PRIMARY is selected text, separate from the Copy/Paste clipboard.
    fn publish_primary(&self, _cx: &App) {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if !self.editor.selection().is_empty() {
            if let Some(text) = exported_text(self.editor.selected_text(), self.secret) {
                _cx.write_to_primary(ClipboardItem::new_string(text));
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn on_middle_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Read before moving the caret: the selected text may belong to this field.
        let text = cx.read_from_primary().and_then(|item| item.text());
        let offset = self.index_for_mouse_position(event.position);
        window.focus(&self.focus_handle(cx), cx);
        self.is_selecting = false;
        if paste_primary_text(&mut self.editor, text.as_deref(), offset) {
            self.edited(cx);
        }
        cx.stop_propagation();
    }

    fn on_right_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.is_selecting = false;
        let offset = self.index_for_mouse_position(event.position);
        context_caret(&mut self.editor, offset);
        let clipboard = cx.read_from_clipboard();
        let entries = clipboard.as_ref().map_or(&[][..], |item| item.entries());
        let paste = pasted(entries);
        let can_paste = if self.secret || !self.editor.is_multiline() {
            clipboard.as_ref().and_then(|item| item.text()).is_some()
        } else {
            !matches!(paste, Pasted::Nothing)
        };
        let has_image = self.editor.is_multiline()
            && !self.secret
            && !matches!(paste, Pasted::Image(_))
            && entries.iter().any(|entry| matches!(entry, ClipboardEntry::Image(_)));
        let miss = if self.editor.is_multiline() && !self.secret {
            self.misses.iter().find(|miss| miss.range.start <= offset && offset <= miss.range.end).cloned()
        } else {
            None
        };
        self.edit_menu = Some(EditMenu { at: event.position, can_paste, has_image, miss });
        cx.stop_propagation();
        cx.notify();
    }

    fn draw_edit_menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let edit = self.edit_menu.clone()?;
        let (at, can_paste, has_image) = (edit.at, edit.can_paste, edit.has_image);
        let selected = !self.editor.selection().is_empty();
        let item = |id, label, shortcut, enabled| {
            if enabled { menu_item(id, None, label, shortcut) } else { menu_item_disabled(id, None, label, shortcut) }
        };
        let cut = (!self.secret).then(|| {
            item("input-cut", "Cut", Some("⌘X"), selected).when(selected, |row| row.on_click(cx.listener(|this, _, window, cx| {
                this.edit_menu = None;
                this.cut(&Cut, window, cx);
                cx.notify();
            })))
        });
        let copy = (!self.secret).then(|| {
            item("input-copy", "Copy", Some("⌘C"), selected).when(selected, |row| row.on_click(cx.listener(|this, _, window, cx| {
                this.edit_menu = None;
                this.copy(&Copy, window, cx);
                cx.notify();
            })))
        });
        let paste = item("input-paste", "Paste", Some("⌘V"), can_paste).when(can_paste, |row| row.on_click(cx.listener(|this, _, window, cx| {
            this.edit_menu = None;
            this.paste(&Paste, window, cx);
            cx.notify();
        })));
        let picture = has_image.then(|| menu_item("input-paste-image", None, "Paste image", None).on_click(cx.listener(|this, _, _, cx| {
            this.edit_menu = None;
            if let Some(image) = cx.read_from_clipboard().and_then(|item| image_from(item.entries())) {
                cx.emit(InputPaste::Image(image));
            }
            cx.notify();
        })));
        let all = item("input-select-all", "Select all", Some("⌘A"), !self.editor.text().is_empty()).when(!self.editor.text().is_empty(), |row| row.on_click(cx.listener(|this, _, window, cx| {
            this.edit_menu = None;
            this.select_all(&SelectAll, window, cx);
            cx.notify();
        })));
        let spell = edit.miss.as_ref().map(|miss| self.spell_rows(miss, cx)).unwrap_or_default();
        let max_w = (f32::from(window.viewport_size().width) - 16.).max(160.);
        let mut menu = menu().id("input-edit-menu").w(px(200.0_f32.min(max_w))).occlude()
            // Menu clicks must not move the caret or replace the field's selection.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| { this.edit_menu = None; cx.notify(); }));
        if !spell.is_empty() {
            menu = menu.children(spell).child(menu_separator());
        }
        let menu = menu.children(cut).children(copy).child(paste).children(picture).child(menu_separator()).child(all);
        Some(super::components::place::placed(
            "input-edit-menu-scroll",
            super::components::place::Place::Pointer(at),
            super::components::place::Layer::Menu,
            window,
            menu,
        ))
    }

    fn spell_rows(&self, miss: &super::spell::Miss, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let entries = super::spell::menu_entries(&miss.suggestions);
        let suggestions = entries.len().saturating_sub(2);
        let word = self.editor.text().get(miss.range.clone()).unwrap_or("").to_owned();
        let mut rows = Vec::new();
        for (index, label) in entries.into_iter().enumerate() {
            let range = miss.range.clone();
            let word = word.clone();
            let kept = label.clone();
            rows.push(
                menu_item(SharedString::from(format!("input-spell-{index}")), None, label, None)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.edit_menu = None;
                        if index < suggestions {
                            this.replace(range.clone(), &kept, cx);
                        } else {
                            super::spell::allow(&word, index == suggestions);
                            this.forget_word(&word, cx);
                        }
                    }))
                    .into_any_element(),
            );
        }
        rows
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.edit_menu = None;
        if self.editor.is_multiline() {
            if let (Some(laid), Some(bounds)) = (&self.laid, self.bounds) {
                let total = self.line_height * laid.rows.len() as f32;
                if let Some((thumb_top, thumb_len)) = scrollbar_metrics(total, bounds.size.height, self.scroll) {
                    if event.position.x >= bounds.right() - px(10.) {
                        let y = event.position.y - bounds.top();
                        let most = (total - bounds.size.height).max(px(0.));
                        let travel = (bounds.size.height - thumb_len).max(px(0.));
                        if y >= thumb_top && y <= thumb_top + thumb_len {
                            self.scrollbar_drag = Some(y - thumb_top);
                        } else {
                            let next_top = (y - thumb_len / 2.).clamp(px(0.), travel);
                            self.scroll = if travel > px(0.) { most * (next_top / travel) } else { px(0.) };
                            self.scrollbar_drag = Some(thumb_len / 2.);
                        }
                        self.follow_caret = false;
                        self.is_selecting = false;
                        cx.notify();
                        return;
                    }
                }
            }
        }
        let offset = self.index_for_mouse_position(event.position);
        self.is_selecting = select_on_press(&mut self.editor, offset, event.modifiers.shift, event.click_count);
        self.follow_caret = true;
        if !self.is_selecting { self.publish_primary(cx); }
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.scrollbar_drag = None;
        if std::mem::replace(&mut self.is_selecting, false) {
            self.publish_primary(cx);
        }
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(grab) = self.scrollbar_drag {
            if let (Some(laid), Some(bounds)) = (&self.laid, self.bounds) {
                let total = self.line_height * laid.rows.len() as f32;
                if let Some((_, thumb_len)) = scrollbar_metrics(total, bounds.size.height, self.scroll) {
                    let most = (total - bounds.size.height).max(px(0.));
                    let travel = (bounds.size.height - thumb_len).max(px(0.));
                    let next_top = (event.position.y - bounds.top() - grab).clamp(px(0.), travel);
                    let next = if travel > px(0.) { most * (next_top / travel) } else { px(0.) };
                    self.follow_caret = false;
                    if next != self.scroll {
                        self.scroll = next;
                        cx.notify();
                    }
                }
            }
            return;
        }
        if self.is_selecting {
            self.editor.select_to(self.index_for_mouse_position(event.position));
            self.follow_caret = true;
            cx.notify();
        }
    }

    /// Scrolls a multi-line field by one wheel event. Returns `true` when the field overflows
    /// (and therefore owns the scroll gesture), `false` when it fits without scrolling.
    pub fn scroll_wheel(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) -> bool {
        let (Some(laid), Some(bounds)) = (&self.laid, self.bounds) else {
            return false;
        };
        if !self.editor.is_multiline() {
            return false;
        }
        let most = (self.line_height * laid.rows.len() as f32 - bounds.size.height).max(px(0.));
        if most <= px(0.) {
            return false;
        }
        let next = (self.scroll - event.delta.pixel_delta(self.line_height).y).clamp(px(0.), most);
        self.follow_caret = false;
        if next != self.scroll {
            self.scroll = next;
            cx.notify();
        }
        true
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.scroll_wheel(event, cx) {
            cx.stop_propagation();
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let (Some(bounds), Some(laid)) = (self.bounds, self.laid.as_ref()) else {
            return 0;
        };
        if self.editor.text().is_empty() || laid.display != DisplayText::new(self.editor.text(), self.secret) {
            return self.editor.text().len().min(self.editor.cursor());
        }
        let (scroll_x, scroll_y) = self.scrolled();
        let y = position.y - bounds.top() + scroll_y;
        if y < px(0.) {
            return 0;
        }
        let row = (y / self.line_height) as usize;
        if row >= laid.rows.len() {
            return self.editor.text().len();
        }
        laid.offset_at(row, (position.x - bounds.left() + scroll_x).into())
    }

    fn scrolled(&self) -> (Pixels, Pixels) {
        if self.editor.is_multiline() {
            (px(0.), self.scroll)
        } else {
            (self.scroll, px(0.))
        }
    }
}

/// Scrollbar thumb `(top, height)` relative to `bounds.top()` when multiline text overflows.
fn scrollbar_metrics(total: Pixels, view_height: Pixels, scroll: Pixels) -> Option<(Pixels, Pixels)> {
    if total <= view_height || view_height <= px(0.) {
        return None;
    }
    let length = (view_height * (view_height / total)).max(px(16.)).min(view_height);
    let travel = (view_height - length).max(px(0.));
    let most = total - view_height;
    let at = if most > px(0.) { travel * (scroll.clamp(px(0.), most) / most) } else { px(0.) };
    Some((at, length))
}

#[derive(Debug, PartialEq)]
enum Pasted {
    Files(Vec<std::path::PathBuf>),
    Image(gpui::Image),
    Text,
    Nothing,
}

/// A context menu preserves a selected range, otherwise it uses the clicked caret.
fn context_caret(editor: &mut Editor, offset: usize) {
    if editor.selection().is_empty() {
        editor.place(offset);
    }
}

/// Explicit image paste is available even when a browser also copied text.
fn image_from(entries: &[ClipboardEntry]) -> Option<gpui::Image> {
    entries.iter().find_map(|entry| match entry {
        ClipboardEntry::Image(image) => Some(image.clone()),
        _ => None,
    })
}

/// Only a plain click starts a drag. Word, line and shift selections are complete
/// on press and must survive a move event at the same pointer position.
fn select_on_press(editor: &mut Editor, offset: usize, shift: bool, clicks: usize) -> bool {
    match (shift, clicks) {
        (true, _) => editor.select_to(offset),
        (false, 2) => editor.select_word_at(offset),
        (false, 3..) => editor.select_line_at(offset),
        (false, _) => { editor.place(offset); return true; }
    }
    false
}

#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn paste_primary_text(editor: &mut Editor, text: Option<&str>, offset: usize) -> bool {
    let Some(text) = text.filter(|text| !text.is_empty()) else { return false; };
    editor.place(offset);
    editor.insert(text);
    true
}

fn pasted(entries: &[ClipboardEntry]) -> Pasted {
    let paths: Vec<std::path::PathBuf> = entries
        .iter()
        .filter_map(|entry| match entry {
            ClipboardEntry::ExternalPaths(paths) => Some(paths.paths().to_vec()),
            _ => None,
        })
        .flatten()
        .collect();
    if !paths.is_empty() {
        return Pasted::Files(paths);
    }
    let text = entries.iter().any(|entry| matches!(entry, ClipboardEntry::String(_)));
    let image = entries.iter().find_map(|entry| match entry {
        ClipboardEntry::Image(image) => Some(image.clone()),
        _ => None,
    });
    match (text, image) {
        (true, _) => Pasted::Text,
        (false, Some(image)) => Pasted::Image(image),
        (false, None) => Pasted::Nothing,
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
        let range = self.editor.range_from_utf16(&range_utf16);
        actual_range.replace(self.editor.range_to_utf16(&range));
        native_text(&self.editor.text()[range], self.secret)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.editor.range_to_utf16(&self.editor.selection()),
            reversed: self.editor.reversed(),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.select_utf16(range_utf16);
        self.follow_caret = true;
        cx.notify();
    }

    fn marked_text_range(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        self.editor.marked().map(|range| self.editor.range_to_utf16(&range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.editor.unmark();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.ime_replace(range_utf16, new_text);
        self.edited(cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.ime_mark(range_utf16, new_text, new_selected_range_utf16);
        self.edited(cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let laid = self.laid.as_ref()?;
        let range = self.editor.range_from_utf16(&range_utf16);
        let index = laid.row_of(range.start);
        let row = laid.rows.get(index)?;
        let (scroll_x, scroll_y) = self.scrolled();
        let top = bounds.top() + self.line_height * index as f32 - scroll_y;
        Some(Bounds::from_corners(
            point(bounds.left() + laid.x(row, laid.display.painted(range.start)) - scroll_x, top),
            point(bounds.left() + laid.x(row, laid.display.painted(range.end)) - scroll_x, top + self.line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.bounds?.contains(&point).then_some(())?;
        Some(self.editor.offset_to_utf16(self.index_for_mouse_position(point)))
    }
}

/// What shaping needs from the text style in force where the field is drawn.
#[derive(Clone)]
struct Shaping {
    font: Font,
    font_size: Pixels,
    color: Hsla,
}

impl Shaping {
    /// Shapes each hard line by itself, so a run never has to be split across a line break.
    /// `room` is the width the field was given: a placeholder is one line and ends in an
    /// ellipsis when it does not fit, where the text itself wraps.
    fn lay_out(&self, input: &TextInput, room: Option<Pixels>, window: &mut Window) -> Laid {
        let content = input.editor.text();
        let display = DisplayText::new(content, input.secret);
        let (text, placeholder): (SharedString, bool) = if content.is_empty() {
            // A placeholder never wraps or breaks.
            (input.placeholder.replace('\n', " ").into(), true)
        } else {
            (display.text.clone(), false)
        };
        let marked = input.editor.marked().filter(|_| !placeholder).map(|range| display.painted(range.start)..display.painted(range.end));
        let squiggle: Hsla = theme::danger().into_color();
        let run = |len: usize, font: Font, color: Hsla, background: Option<Hsla>, underline: Option<bool>, strike: bool| TextRun {
            len,
            font,
            color,
            background_color: background,
            underline: underline.map(|wavy| UnderlineStyle {
                color: Some(if wavy { squiggle } else { color }),
                thickness: px(1.),
                wavy: wavy && super::spell::wavy(),
            }),
            strikethrough: strike.then(|| StrikethroughStyle { thickness: px(1.), color: Some(color) }),
            letter_spacing: None,
        };
        let faint: Hsla = theme::text_faint().into_color();
        let mention: Hsla = theme::accent_text().into_color();
        let code_wash: Hsla = theme::field().into_color();
        let spoiler_wash: Hsla = theme::segment().into_color();
        let quote_wash: Hsla = theme::accent_wash().into_color();
        let formatting = input.format_network.is_some() && !input.secret;
        let styled = if formatting && !content.is_empty() { super::composer::format::paint(content) } else { Vec::new() };
        let mut lines = Vec::new();
        let mut rows = Vec::new();
        let mut line_start = 0;
        for line in text.split('\n') {
            // A placeholder is a single line and the field clips it: end it in an ellipsis
            // rather than cutting a letter in half at the edge on both desktop and phone.
            let line = match (placeholder, room) {
                (true, Some(room)) if room > px(0.) => fitted(line, room, self, window),
                _ => line.to_owned(),
            };
            // Cut points where the color or the underline changes. A Discord draft uses the
            // markdown reader instead of the plain marker dimming, so a fence can cross lines.
            let preview = formatting && !placeholder;
            let dim = if placeholder || !input.editor.is_multiline() || preview { Vec::new() } else { markup(&line) };
            let looks: Vec<super::composer::format::Look> = if preview {
                styled
                    .iter()
                    .filter_map(|look| {
                        let start = look.range.start.saturating_sub(line_start).min(line.len());
                        let end = look.range.end.saturating_sub(line_start).min(line.len());
                        (start < end && line.is_char_boundary(start) && line.is_char_boundary(end)).then(|| {
                            let mut sliced = look.clone();
                            sliced.range = start..end;
                            sliced
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let marked = marked.as_ref().map(|marked| {
                marked.start.saturating_sub(line_start).min(line.len())
                    ..marked.end.saturating_sub(line_start).min(line.len())
            });
            let within = |range: &Range<usize>| {
                range.start.saturating_sub(line_start).min(line.len())..range.end.saturating_sub(line_start).min(line.len())
            };
            let named: Vec<Range<usize>> = if placeholder || input.secret { Vec::new() } else { input.highlights.iter().map(within).collect() };
            let spell_on = input.checking && super::app::prefs::choices().spell;
            let misses: Vec<Range<usize>> = if placeholder || !spell_on {
                Vec::new()
            } else {
                input.misses.iter().map(|miss| within(&miss.range)).filter(|range| range.start < range.end && line.is_char_boundary(range.start) && line.is_char_boundary(range.end)).collect()
            };
            let mut cuts = vec![0, line.len()];
            cuts.extend(dim.iter().flat_map(|range| [range.start, range.end]));
            cuts.extend(looks.iter().flat_map(|look| [look.range.start, look.range.end]));
            cuts.extend(named.iter().flat_map(|range| [range.start, range.end]).filter(|cut| line.is_char_boundary(*cut)));
            cuts.extend(misses.iter().flat_map(|range| [range.start, range.end]));
            cuts.extend(marked.iter().flat_map(|range| [range.start, range.end]));
            cuts.sort_unstable();
            cuts.dedup();
            let runs: Vec<TextRun> = cuts
                .windows(2)
                .map(|cut| {
                    let look = looks.iter().find(|look| look.range.start <= cut[0] && cut[1] <= look.range.end);
                    let dimmed = placeholder || dim.iter().any(|range| range.start <= cut[0] && cut[1] <= range.end) || look.is_some_and(|look| look.marker);
                    let composed = marked.as_ref().is_some_and(|range| range.start <= cut[0] && cut[1] <= range.end);
                    let missed = misses.iter().any(|range| range.start <= cut[0] && cut[1] <= range.end);
                    let named = named.iter().any(|range| range.start <= cut[0] && cut[1] <= range.end);
                    let mut font = self.font.clone();
                    let mut background = None;
                    let mut strike = false;
                    let mut format_underline = false;
                    let mut link = false;
                    if let Some(look) = look.filter(|look| !look.marker) {
                        if look.bold {
                            font.weight = FontWeight::SEMIBOLD;
                        }
                        if look.italic {
                            font.style = FontStyle::Italic;
                        }
                        if look.code {
                            font.family = theme::MONO.into();
                            background = Some(code_wash);
                        }
                        if look.spoiler {
                            background = Some(spoiler_wash);
                        }
                        if look.quote && background.is_none() {
                            background = Some(quote_wash);
                        }
                        format_underline = look.underline;
                        strike = look.strike;
                        link = look.link;
                    }
                    let mut color = match (dimmed, named) {
                        (true, _) => faint,
                        (false, true) => mention,
                        (false, false) => self.color,
                    };
                    if link && !named && !dimmed {
                        color = mention;
                    }
                    // A composition underline stays straight. A misspelling is the wavy one.
                    let underline = if composed { Some(false) } else if missed { Some(true) } else if format_underline { Some(false) } else { None };
                    run(cut[1] - cut[0], font, color, background, underline, strike)
                })
                .collect();
            let wrap = room.filter(|_| !placeholder && input.editor.is_multiline());
            let shaped = window
                .text_system()
                .shape_text(SharedString::new(line.clone()), self.font_size, &runs, wrap, None)
                .ok()
                // A line the text system refuses is shown as nothing, as the default was before.
                .unwrap_or_else(|| window.text_system().shape_text("", px(0.), &[], None, None).expect("empty text shapes"));
            // The visual lines after the first each start a row: their first byte is the break.
            let starts: Vec<usize> = shaped.visual_lines().iter().skip(1).map(|visual| visual.text_range.start).collect();
            let mut row_start = 0;
            for (index, &at) in starts.iter().enumerate() {
                rows.push(Row { range: line_start + row_start..line_start + at, line: lines.len(), line_start, index, wraps: true });
                row_start = at;
            }
            rows.push(Row {
                range: line_start + row_start..line_start + line.len(),
                line: lines.len(),
                line_start,
                index: starts.len(),
                wraps: false,
            });
            lines.push(shaped);
            line_start += line.len() + 1;
        }
        Laid { lines, rows, text, display, line_height: window.line_height() }
    }
}

/// The longest start of a placeholder that still leaves room for an ellipsis. One extra
/// shaping pass, and only when the placeholder overflows the field.
fn fitted(line: &str, room: Pixels, shaping: &Shaping, window: &mut Window) -> String {
    let measure = |text: &str| -> Option<ShapedText> {
        let runs = [TextRun {
            len: text.len(),
            font: shaping.font.clone(),
            color: shaping.color,
            background_color: None,
            underline: None,
            strikethrough: None,
            letter_spacing: None,
        }];
        window
            .text_system()
            .shape_text(SharedString::from(text.to_owned()), shaping.font_size, &runs, None, None)
            .ok()
    };
    let Some(full) = measure(line) else {
        return line.to_owned();
    };
    if full.width <= room {
        return line.to_owned();
    }
    let dot = measure("…").map_or(px(0.), |layout| layout.width);
    // The last character boundary whose start still leaves room for the ellipsis.
    let mut cut = 0;
    for (index, _) in line.char_indices() {
        let x = full.visual_position_for_byte_index(index, shaping.font_size).map_or(px(0.), |point| point.x);
        if x + dot > room {
            break;
        }
        cut = index;
    }
    match line.get(..cut).map(str::trim_end) {
        Some(head) if !head.is_empty() => format!("{head}…"),
        _ => "…".to_owned(),
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    laid: Rc<Laid>,
    shaping: Shaping,
    cursor: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
    quotes: Vec<PaintQuad>,
    thumb: Option<PaintQuad>,
    scroll: (Pixels, Pixels),
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = Shaping;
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
        let text_style = window.text_style();
        let shaping = Shaping {
            font: text_style.font(),
            font_size: text_style.font_size.to_pixels(window.rem_size()),
            color: text_style.color,
        };
        let line_height = window.line_height();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        if !self.input.read(cx).editor.is_multiline() {
            style.size.height = line_height.into();
            return (window.request_layout(style, [], cx), shaping);
        }
        // The height follows the text at the width the field is given.
        let input = self.input.clone();
        let measuring = shaping.clone();
        let layout = window.request_measured_layout(style, move |known, available, window, cx| {
            let width = known.width.or(match available.width {
                gpui::AvailableSpace::Definite(width) => Some(width),
                _ => None,
            });
            let rows = match width {
                Some(width) => measuring.lay_out(input.read(cx), Some(width), window).rows.len(),
                None => 1,
            };
            size(width.unwrap_or_default(), line_height * rows.clamp(1, max_rows()) as f32)
        });
        (layout, shaping)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        shaping: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let line_height = window.line_height();
        let input = self.input.read(cx);
        let multiline = input.editor.is_multiline();
        let initial = shaping.lay_out(input, Some(bounds.size.width), window);
        // When multiline text scrolls, reserve an 8px right gutter so the 4px scrollbar thumb
        // never paints over wrapped characters.
        let laid = if multiline && line_height * initial.rows.len() as f32 > bounds.size.height {
            Rc::new(shaping.lay_out(input, Some((bounds.size.width - px(8.)).max(px(1.))), window))
        } else {
            Rc::new(initial)
        };
        let empty = input.editor.text().is_empty();
        let selection = if empty { 0..0 } else {
            let selected = input.editor.selection();
            laid.display.painted(selected.start)..laid.display.painted(selected.end)
        };
        let caret = if empty { 0 } else { laid.display.painted(input.editor.cursor()) };
        let caret_row = laid.row_of(if empty { 0 } else { input.editor.cursor() });
        let caret_x = laid.x(&laid.rows[caret_row], caret);

        // Follow the caret only after an edit, motion, or selection drag; manual wheel and
        // scrollbar scrolling stays where the user put it, clamped to the text height.
        let mut scroll = input.scroll;
        if multiline {
            let most = (line_height * laid.rows.len() as f32 - bounds.size.height).max(px(0.));
            if input.follow_caret {
                let top = line_height * caret_row as f32;
                scroll = scroll.clamp((top + line_height - bounds.size.height).max(px(0.)), top);
            }
            scroll = scroll.clamp(px(0.), most);
            if !input.follow_caret && most > px(0.) {
                let caret_top = line_height * caret_row as f32;
                if caret_top + line_height <= scroll || caret_top >= scroll + bounds.size.height {
                    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        tracing::info!("composer: multiline input scrolled away from caret");
                    }
                }
            }
        } else {
            let room = bounds.size.width - px(2.);
            scroll = scroll.clamp((caret_x - room).max(px(0.)), caret_x);
        }
        let (scroll_x, scroll_y) = if multiline { (px(0.), scroll) } else { (scroll, px(0.)) };
        let origin = point(bounds.left() - scroll_x, bounds.top() - scroll_y);

        let cursor = selection.is_empty().then(|| {
            fill(
                Bounds::new(
                    point(origin.x + caret_x, origin.y + line_height * caret_row as f32),
                    size(px(2.), line_height),
                ),
                theme::accent_text(),
            )
        });
        let selected = laid
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| selection.start <= row.range.end && row.range.start < selection.end)
            .filter(|_| !selection.is_empty())
            .map(|(ix, row)| {
                let from = laid.x(row, selection.start.max(row.range.start));
                // A selected line break shows as a sliver past the line's end.
                let past = if selection.end > row.range.end { px(6.) } else { px(0.) };
                let to = laid.x(row, selection.end.min(row.range.end)) + past;
                fill(
                    Bounds::from_corners(
                        point(origin.x + from, origin.y + line_height * ix as f32),
                        point(origin.x + to, origin.y + line_height * (ix + 1) as f32),
                    ),
                    theme::selection(),
                )
            })
            .collect();
        let quotes = if input.format_network.is_some() {
            let source = input.editor.text();
            laid.rows
                .iter()
                .enumerate()
                .filter(|(_, row)| super::composer::format::line_quoted(source, row.line_start))
                .map(|(ix, _)| {
                    fill(
                        Bounds::new(point(origin.x, origin.y + line_height * ix as f32), size(px(2.), line_height)),
                        theme::accent_text(),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let total = line_height * laid.rows.len() as f32;
        let thumb = multiline.then(|| scrollbar_metrics(total, bounds.size.height, scroll_y)).flatten().map(|(at, length)| {
            fill(
                Bounds::new(point(bounds.right() - px(4.), bounds.top() + at), size(px(4.), length)),
                if input.scrollbar_drag.is_some() { theme::text_soft() } else { theme::selected() },
            )
            .corner_radii(px(2.))
        });
        PrepaintState {
            laid,
            shaping: shaping.clone(),
            cursor,
            selection: selected,
            quotes,
            thumb,
            scroll: (scroll_x, scroll_y),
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
        window.handle_input(&focus_handle, ElementInputHandler::new(bounds, self.input.clone()), cx);
        let line_height = window.line_height();
        let (scroll_x, scroll_y) = prepaint.scroll;
        let laid = prepaint.laid.clone();
        let focused = focus_handle.is_focused(window);
        let _ = &prepaint.shaping;
        window.with_content_mask(Some(gpui::ContentMask { bounds, fade_out: Default::default() }), |window| {
            for selection in prepaint.selection.drain(..) {
                window.paint_quad(selection);
            }
            for quote in prepaint.quotes.drain(..) {
                window.paint_quad(quote);
            }
            let mut row = 0;
            for line in &laid.lines {
                let origin = point(bounds.left() - scroll_x, bounds.top() - scroll_y + line_height * row as f32);
                let rows = line.visual_lines().len().max(1);
                let visible = origin.y < bounds.bottom() && origin.y + line_height * rows as f32 > bounds.top();
                if visible {
                    let _ = line.paint(origin, line_height, TextAlign::Left, None, window, cx);
                }
                row += rows;
            }
            if let Some(cursor) = prepaint.cursor.take().filter(|_| focused) {
                window.paint_quad(cursor);
            }
            if let Some(thumb) = prepaint.thumb.take() {
                window.paint_quad(thumb);
            }
        });

        self.input.update(cx, |input, _| {
            input.laid = Some(laid);
            input.bounds = Some(bounds);
            input.line_height = line_height;
            input.scroll = if input.editor.is_multiline() { scroll_y } else { scroll_x };
            input.follow_caret = false;
        });
    }
}

/// `TextInput` is the unpadded inner text element; its outer container (`components::field` or
/// `composer::card`) and blinking caret indicate focus. Returning `None` ensures keyboard typing
/// never paints a duplicate inset rectangle around the text bounds.
pub(super) fn text_input_inner_focus_ring() -> Option<Vec<gpui::BoxShadow>> {
    None
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("text-input")
            .role(if self.secret { gpui::Role::PasswordInput } else if self.editor.is_multiline() {
                gpui::Role::MultilineTextInput
            } else { gpui::Role::TextInput })
            .aria_label(if self.editor.is_multiline() { "Message".into() } else { self.placeholder.clone() })
            .aria_placeholder(self.placeholder.clone())
            .when(!self.secret, |input| input.aria_value(self.editor.text().to_owned()))
            .flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_word_right))
            .on_action(cx.listener(Self::delete_to_line_start))
            .on_action(cx.listener(Self::delete_to_line_end))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::line_start))
            .on_action(cx.listener(Self::line_end))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_line_start))
            .on_action(cx.listener(Self::select_line_end))
            .on_action(cx.listener(Self::select_doc_start))
            .on_action(cx.listener(Self::select_doc_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::format_bold))
            .on_action(cx.listener(Self::format_italic))
            .on_action(cx.listener(Self::format_underline))
            .on_action(cx.listener(Self::format_strike))
            .on_action(cx.listener(Self::format_link))
            .on_action(cx.listener(Self::format_bullet_list))
            .on_action(cx.listener(Self::format_ordered_list))
            .on_action(cx.listener(Self::format_code))
            .on_action(cx.listener(Self::format_code_block))
            .on_action(cx.listener(Self::format_quote))
            .on_action(cx.listener(Self::format_spoiler))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::submit_always))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::submit_alt))
            .on_action(cx.listener(Self::escape))
            .on_action(cx.listener(Self::tab))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_down))
            .map(|input| {
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                let input = input.on_mouse_down(MouseButton::Middle, cx.listener(Self::on_middle_down));
                input
            })
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .child(TextElement { input: cx.entity() })
            .children(self.draw_edit_menu(window, cx))
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(all(test, feature = "gui-shot"))]
mod secret_input_gui_tests {
    use super::*;

    #[test]
    fn tab_leaves_an_unobstructed_composer_and_shift_tab_returns_to_it() {
        use crate::gui::{FocusNext, FocusPrevious};
        use gpui::{Div, ParentElement};

        struct Controls {
            input: Entity<TextInput>,
            send: FocusHandle,
        }

        impl Render for Controls {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> Div {
                div().key_context("Shell")
                    .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
                    .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
                    .child(self.input.clone())
                    .child(crate::gui::components::button("send", crate::gui::components::ButtonKind::Primary, "Send message")
                        .track_focus(&self.send))
            }
        }

        let mut app = gpui::TestApp::new();
        let mut window = app.open_window(|window, cx| {
            bind_keys(cx);
            cx.bind_keys([
                KeyBinding::new("tab", FocusNext, Some("Shell")),
                KeyBinding::new("shift-tab", FocusPrevious, Some("Shell")),
            ]);
            let input = cx.new(|cx| TextInput::multiline("Write a message", cx));
            window.focus(&input.focus_handle(cx), cx);
            Controls { input, send: cx.focus_handle().tab_index(0).tab_stop(true) }
        });
        window.draw();
        window.simulate_keystrokes("tab");
        window.update(|this, window, _| assert!(this.send.is_focused(window)));
        window.simulate_keystrokes("shift-tab");
        window.update(|this, window, cx| assert!(this.input.focus_handle(cx).is_focused(window)));
    }

    #[test]
    fn multiline_wheel_scroll_moves_away_from_caret_and_stays_across_redraws() {
        use gpui::{Div, ParentElement};

        struct Host {
            input: Entity<TextInput>,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> Div {
                div().w(px(360.)).flex().flex_col().child(div().w_full().flex().child(self.input.clone()))
            }
        }

        let mut app = gpui::TestApp::new();
        let mut window = app.open_window(|window, cx| {
            bind_keys(cx);
            let input = cx.new(|cx| {
                let mut field = TextInput::multiline("Write a message", cx);
                let lines = (1..=18).map(|i| format!("Line {i} of a long chat draft")).collect::<Vec<_>>().join("\n");
                field.set_text(&lines, cx);
                field
            });
            window.focus(&input.focus_handle(cx), cx);
            Host { input }
        });
        window.draw();
        let at_bottom = window.read(|host, cx| host.input.read(cx).scroll);
        assert!(at_bottom > px(0.), "long draft with caret at end should start scrolled down");

        // Wheel up away from the caret at the bottom; redrawing must keep the new scroll offset.
        window.update(|host, _, cx| {
            let event = ScrollWheelEvent {
                delta: gpui::ScrollDelta::Lines(point(0., 6.)),
                ..Default::default()
            };
            assert!(host.input.update(cx, |input, cx| input.scroll_wheel(&event, cx)));
        });
        window.draw();
        let after_up = window.read(|host, cx| host.input.read(cx).scroll);
        assert!(after_up < at_bottom, "wheel up must stay scrolled up after prepaint/paint (got {after_up:?}, was {at_bottom:?})");

        // Wheel down moves forward and also sticks across redraws.
        window.update(|host, _, cx| {
            let event = ScrollWheelEvent {
                delta: gpui::ScrollDelta::Lines(point(0., -2.)),
                ..Default::default()
            };
            assert!(host.input.update(cx, |input, cx| input.scroll_wheel(&event, cx)));
        });
        window.draw();
        let after_down = window.read(|host, cx| host.input.read(cx).scroll);
        assert!(after_down > after_up && after_down <= at_bottom, "wheel down must move scroll forward");

        // Typing brings the caret at the bottom back into view.
        window.update(|host, _, cx| host.input.update(cx, |input, cx| input.insert("!", cx)));
        window.draw();
        let after_type = window.read(|host, cx| host.input.read(cx).scroll);
        assert_eq!(after_type, at_bottom, "typing should follow the caret back into view");
    }

    #[test]
    fn secret_input_paint_and_composition_never_shape_the_passphrase() {
        let mut app = gpui::TestApp::new();
        let mut window = app.open_window(|window, cx| {
            let mut input = TextInput::secret("Backup passphrase", cx);
            input.set_text("aé👩🏽‍💻e\u{301}", cx);
            window.focus(&input.focus_handle, cx);
            input
        });
        window.draw();
        window.read(|input, _| {
            let laid = input.laid.as_ref().expect("secret input was painted");
            assert_eq!(&*laid.text, "••••");
            assert_eq!(&*laid.lines[0].text, "••••");
            assert_eq!(laid.range(0), 0..input.text().len());
            assert_eq!(laid.display.source(laid.display.painted(input.cursor())), input.cursor());
        });
        window.update(|input, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(input, None, "秘密", None, window, cx);
            assert_eq!(input.text(), "aé👩🏽‍💻e\u{301}秘密");
        });
        window.draw();
        window.read(|input, _| {
            let laid = input.laid.as_ref().unwrap();
            assert_eq!(&*laid.lines[0].text, "••••••");
        });
    }

    #[test]
    fn secret_input_native_readback_and_copy_cut_leave_the_clipboard_untouched() {
        let mut app = gpui::TestApp::new();
        let mut window = app.open_window(|_, cx| TextInput::secret("Backup passphrase", cx));
        window.update(|input, window, cx| {
            input.set_text("secret café 🔑", cx);
            input.editor.select_all();
            cx.write_to_clipboard(ClipboardItem::new_string("clipboard sentinel".to_owned()));
            input.copy(&Copy, window, cx);
            input.cut(&Cut, window, cx);
            input.publish_primary(cx);
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("clipboard sentinel"));
            assert_eq!(input.text(), "secret café 🔑", "Cut is disabled for secret values");
            let mut actual = None;
            let snapshot = EntityInputHandler::text_for_range(input, 0..100, &mut actual, window, cx).unwrap();
            assert_eq!(snapshot, native_text(input.text(), true).unwrap());
            assert_eq!(actual, Some(0..input.text().encode_utf16().count()));
            EntityInputHandler::set_selected_text_range(input, 10..7, window, cx);
            let selected = EntityInputHandler::selected_text_range(input, false, window, cx).unwrap();
            assert_eq!(selected.range, 7..10);
            assert!(selected.reversed);
            let config = EntityInputHandler::text_input_configuration(input, window, cx);
            assert!(!config.autocorrect && !config.suggestions);
            assert_eq!(config.autocapitalize, gpui::Autocapitalize::None);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{markup, pasted, Pasted};
    use gpui::{ClipboardEntry, ClipboardString, ExternalPaths, Image, ImageFormat};
    use std::path::PathBuf;

    #[test]
    fn secret_input_shapes_only_grapheme_masks_and_preserves_the_editor_value() {
        let raw = "café e\u{301} 👩🏽‍💻 🇺🇸";
        let mut editor = super::Editor::new(false);
        editor.set_text(raw);
        let display = super::DisplayText::new(editor.text(), true);
        assert_eq!(&*display.text, "••••••••••");
        assert_eq!(editor.text(), raw, "the backup still needs the exact passphrase");
        assert_eq!(&*super::DisplayText::new(raw, false).text, raw);
    }

    #[test]
    fn secret_input_maps_multibyte_and_combining_carets_and_selections() {
        let raw = "aé👩🏽‍💻e\u{301}";
        let display = super::DisplayText::new(raw, true);
        let source = [0, 1, 3, 18, 21];
        for (grapheme, offset) in source.into_iter().enumerate() {
            assert_eq!(display.painted(offset), grapheme * "•".len());
            assert_eq!(display.source(grapheme * "•".len()), offset);
        }
        assert_eq!(display.painted(2), 3, "inside a UTF-8 character snaps to its mask");
        assert_eq!(display.painted(20), 9, "combining sequence stays one mask");
        assert_eq!(display.source(usize::MAX), raw.len());
    }

    #[test]
    fn secret_input_does_not_export_plaintext_to_clipboards() {
        assert_eq!(super::exported_text("private café 🔑", true), None);
        assert_eq!(super::exported_text("ordinary text", false), Some("ordinary text".to_owned()));
    }

    #[test]
    fn secret_input_editing_keeps_unicode_passphrase_and_mask_caret_in_step() {
        let mut editor = super::Editor::new(false);
        editor.set_text("aé🔑");
        editor.go(super::Motion::Left, true, &super::PlainRows::new(editor.text(), None));
        assert_eq!(editor.selected_text(), "🔑");
        editor.insert("e\u{301}");
        let display = super::DisplayText::new(editor.text(), true);
        assert_eq!(editor.text(), "aée\u{301}");
        assert_eq!(&*display.text, "•••");
        assert_eq!(display.painted(editor.cursor()), 9);
        assert!(editor.undo());
        assert_eq!(editor.text(), "aé🔑");
    }

    #[test]
    fn secret_input_native_snapshot_preserves_each_scalars_utf16_width_without_plaintext() {
        let raw = "Aé😀e\u{301}👩🏽‍💻Z";
        let snapshot = super::native_text(raw, true).expect("Android deletion needs Some native text");
        assert_eq!(snapshot.chars().map(char::len_utf16).collect::<Vec<_>>(), raw.chars().map(char::len_utf16).collect::<Vec<_>>());
        assert!(snapshot.chars().all(|ch| ch == '•' || ch == '🔒'));
        assert_eq!(super::native_text(raw, false).as_deref(), Some(raw));
    }

    #[test]
    fn secret_input_native_codepoint_deletion_keeps_supplementary_and_combining_offsets() {
        for (raw, before, expected) in [("A😀B", 2, "A"), ("Ae\u{301}B", 2, "Ae"), ("aé👩🏽‍💻Z", 2, "aé👩🏽‍")] {
            let mut editor = super::Editor::new(false);
            editor.set_text(raw);
            let snapshot = super::native_text(editor.text(), true).expect("Android must receive a masked document");
            // Android counts scalars in its snapshot, then sends the resulting UTF-16 range.
            let cut = snapshot.chars().count().saturating_sub(before);
            let start = snapshot.chars().take(cut).map(char::len_utf16).sum();
            let end = snapshot.encode_utf16().count();
            editor.ime_replace(Some(start..end), "");
            assert_eq!(editor.text(), expected);
        }
    }

    #[test]
    fn word_line_and_shift_selections_survive_a_stationary_move() {
        for (clicks, shift, expected) in [(2, false, "second"), (3, false, "first second third"), (1, true, "second thi")] {
            let mut editor = super::Editor::new(true);
            editor.set_text("first second third");
            editor.place(16);
            let dragging = super::select_on_press(&mut editor, 6, shift, clicks);
            if dragging { editor.select_to(6); }
            assert!(!dragging);
            assert_eq!(editor.selected_text(), expected);
        }
        let mut editor = super::Editor::new(true);
        editor.set_text("first second");
        assert!(super::select_on_press(&mut editor, 6, false, 1));
        editor.select_to(12);
        assert_eq!(editor.selected_text(), "second");
    }

    #[test]
    fn middle_paste_inserts_at_the_click_without_replacing_selected_text() {
        let mut editor = super::Editor::new(true);
        editor.set_text("hello 世界");
        editor.select_all();
        assert!(super::paste_primary_text(&mut editor, Some("https://example.invalid "), 6));
        assert_eq!(editor.text(), "hello https://example.invalid 世界");
        assert!(editor.selection().is_empty());
        editor.undo();
        assert_eq!(editor.text(), "hello 世界");
    }

    #[test]
    fn an_empty_primary_selection_does_not_move_or_replace_the_draft() {
        let mut editor = super::Editor::new(true);
        editor.set_text("draft");
        editor.select_all();
        for text in [None, Some("")] {
            assert!(!super::paste_primary_text(&mut editor, text, 2));
            assert_eq!(editor.text(), "draft");
            assert_eq!(editor.selected_text(), "draft");
        }
        let mut search = super::Editor::new(false);
        assert!(super::paste_primary_text(&mut search, Some("one\r\ntwo"), 0));
        assert_eq!(search.text(), "one two");
    }

    #[test]
    fn context_menu_preserves_selected_text_or_places_an_unselected_caret() {
        let mut editor = super::Editor::new(true);
        editor.set_text("hello 世界");
        editor.select_all();
        super::context_caret(&mut editor, 2);
        assert_eq!(editor.selected_text(), "hello 世界");
        editor.place(0);
        super::context_caret(&mut editor, 6);
        editor.insert("link ");
        assert_eq!(editor.text(), "hello link 世界");
    }

    #[test]
    fn explicit_picture_paste_can_choose_pixels_from_a_mixed_browser_clipboard() {
        let words = ClipboardEntry::String(ClipboardString::new("https://example.invalid/picture".into()));
        let picture = ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, vec![1, 2, 3]));
        let entries = [words, picture];
        assert_eq!(pasted(&entries), Pasted::Text);
        let image = super::image_from(&entries).expect("explicit Paste image keeps the pixels");
        assert_eq!(image.format, ImageFormat::Png);
        assert!(super::image_from(&[]).is_none());
    }

    #[test]
    fn finder_files_come_first_then_a_picture_without_words_else_words() {
        let words = ClipboardEntry::String(ClipboardString::new("trail.pdf".into()));
        let files = ClipboardEntry::ExternalPaths(ExternalPaths([PathBuf::from("/Users/me/trail.pdf")].into_iter().collect()));
        let picture = ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, vec![1, 2, 3]));
        assert_eq!(pasted(&[words.clone(), files]), Pasted::Files(vec![PathBuf::from("/Users/me/trail.pdf")]));
        assert!(matches!(pasted(std::slice::from_ref(&picture)), Pasted::Image(image) if image.format == ImageFormat::Png));
        assert_eq!(pasted(&[picture, words.clone()]), Pasted::Text, "a browser's copy stays words");
        assert_eq!(pasted(&[words]), Pasted::Text);
        assert_eq!(pasted(&[]), Pasted::Nothing);
    }

    fn marked(line: &str) -> Vec<&str> {
        markup(line).into_iter().map(|range| &line[range]).collect()
    }

    #[test]
    fn markup_characters_are_found_only_in_pairs() {
        assert_eq!(marked("hold **20 minutes** now"), ["**", "**"]);
        assert_eq!(marked("under `0.1%` and ~~not~~ _really_"), ["`", "`", "~~", "~~", "_", "_"]);
        assert_eq!(marked("2 * 3 and snake_case_name and a lone ` tick"), Vec::<&str>::new());
        assert_eq!(marked("- canary at 22:00"), ["-"]);
        assert_eq!(marked("  > quoted *text*"), [">", "*", "*"]);
        assert_eq!(marked("```rust"), ["```"]);
        assert_eq!(marked("naïve **café** 👍"), ["**", "**"]);
    }

    #[test]
    fn single_line_context_caret_and_secret_export_policy() {
        let mut single = super::Editor::new(false);
        single.set_text("hello world");
        single.select_all();
        super::context_caret(&mut single, 3);
        assert_eq!(single.selected_text(), "hello world");
        assert_eq!(super::exported_text(single.selected_text(), false).as_deref(), Some("hello world"));
        assert_eq!(super::exported_text(single.selected_text(), true), None);
    }

    #[test]
    fn scrollbar_metrics_maps_top_middle_and_bottom() {
        use gpui::px;
        assert_eq!(super::scrollbar_metrics(px(100.), px(160.), px(0.)), None);
        let (top, len) = super::scrollbar_metrics(px(320.), px(160.), px(0.)).unwrap();
        assert_eq!(top, px(0.));
        assert_eq!(len, px(80.));
        let (bot, _) = super::scrollbar_metrics(px(320.), px(160.), px(160.)).unwrap();
        assert_eq!(bot, px(80.));
    }
}
