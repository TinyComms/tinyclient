//! One block of styled text as an element: `StyledText` with what it cannot do itself painted
//! around it. Rounded backgrounds go behind the glyphs, custom emoji over their slots, and the
//! pointer finds links, mentions and spoilers through the same layout.

use super::rich::Inline;
use super::tokens;
use crate::gui::theme;
use palette::IntoColor;
use gpui::{
    fill, font, point, prelude::*, px, quad, size, App, BorderStyle, Bounds, CaretPosition, CursorStyle,
    DispatchPhase, ElementId, FontStyle, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    RenderImage, StrikethroughStyle, StyledText, TextLayout, TextRun, UnderlineStyle, Window,
};
use protocol::MentionKind;
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

/// What the pointer did to a block of text.
pub enum TextEvent {
    /// The pointer is over this run, or over none of the ones that act.
    Hover(Option<usize>),
    /// A click on this run.
    /// Clicked on a run (index, alt_held).
    Click(usize, bool),
    /// The button went down on this byte of the shown text.
    Down(usize),
    /// The pointer is at this byte with the button held, in this block or one dragged into.
    Drag(usize),
}

/// Finds the decoded image of a custom emoji.
pub type Decoded<'a> = &'a mut dyn FnMut(&protocol::MediaFile) -> Found;
/// A decoded image, when there is one.
pub type Found = Option<Arc<RenderImage>>;

/// What a block is drawn with, beyond its runs.
pub struct Look<'a> {
    pub color: Hsla,
    /// The run under the pointer, if it acts.
    pub hovered: Option<usize>,
    /// Spoilers the user has opened, by the span's start.
    pub revealed: &'a dyn Fn(u32) -> bool,
    /// My own id on this account: a mention of it is drawn stronger.
    pub me: &'a str,
    /// The message as a whole mentions me, which is what makes `@everyone` mine.
    pub mentions_me: bool,
    /// The image of a custom emoji, once decoded.
    pub emoji: Decoded<'a>,
    pub selection: Option<Range<usize>>,
    /// A drag that began in another block of this message is under way.
    pub dragging: bool,
    /// The edited mark opens earlier wordings. Off when this network does not keep them.
    pub history: bool,
}

type Handler = Rc<dyn Fn(TextEvent, &mut Window, &mut App)>;

/// The image to paint over a custom emoji's slot. The emoji is always asked for, because asking
/// is what has the window request a file that is not on disk yet; but it is only painted once it
/// is on disk, since until then the run is the `:name:` text and there is no slot to paint over.
fn emoji_image(emoji: Option<&protocol::MediaFile>, find: Decoded<'_>) -> Found {
    let file = emoji?;
    let image = find(file);
    image.filter(|_| file.path.is_some())
}

pub struct Rich {
    id: ElementId,
    text: StyledText,
    /// The runs, kept to lay the text out again with [`Glue`]'s breaks.
    runs: Vec<TextRun>,
    /// Rounded backgrounds, behind the glyphs.
    boxes: Vec<(Range<usize>, Hsla)>,
    images: Vec<(Range<usize>, Arc<RenderImage>)>,
    /// The runs that act on a click, by run index.
    hot: Vec<(Range<usize>, usize)>,
    /// Runs that show a tooltip on hover without turning the cursor into a pointer (timestamps).
    tips: Vec<(Range<usize>, usize)>,
    selection: Option<Range<usize>>,
    dragging: bool,
    /// The shown text, for telling a line that holds only a box's padding.
    shown: gpui::SharedString,
    handler: Handler,
}

#[derive(Default, Clone)]
struct Pointer {
    /// Where the button went down, while it is down.
    down: Rc<Cell<Option<usize>>>,
    dragged: Rc<Cell<bool>>,
    hovered: Rc<Cell<Option<usize>>>,
}

impl Rich {
    pub fn new(
        id: impl Into<ElementId>,
        inline: &Inline,
        look: Look,
        handler: impl Fn(TextEvent, &mut Window, &mut App) + 'static,
    ) -> Rich {
        let mut runs = Vec::with_capacity(inline.runs.len());
        let mut boxes = Vec::new();
        let mut images = Vec::new();
        let mut hot = Vec::new();
        let mut tips = Vec::new();
        for (ix, (range, run)) in inline.ranges().enumerate() {
            let mut face = font(if run.code { tokens::MONO } else { theme::FONT });
            let mut color = look.color;
            let mut underline = run.underline;
            if run.bold {
                face.weight = FontWeight::SEMIBOLD;
            }
            if run.italic {
                face.style = FontStyle::Italic;
            }
            if run.strike || run.emoji.is_some() {
                color = theme::text_soft().into_color();
            }
            if run.mark {
                color = theme::text_faint().into_color();
                tips.push((range.clone(), ix));
            }
            if run.code {
                boxes.push((range.clone(), tokens::code_inline().into_color()));
            }
            if run.time.is_some() {
                boxes.push((range.clone(), tokens::code_inline().into_color()));
                tips.push((range.clone(), ix));
            }
            if run.link.is_some() || run.action.is_some() {
                color = tokens::link().into_color();
                underline |= look.hovered == Some(ix);
                hot.push((range.clone(), ix));
            }
            if run.mark && look.history {
                hot.push((range.clone(), ix));
            }
            if let Some((kind, id)) = &run.mention {
                let mine = match kind {
                    MentionKind::User => !look.me.is_empty() && id == look.me,
                    MentionKind::Everyone | MentionKind::Role => look.mentions_me,
                    MentionKind::Channel | MentionKind::Command => false,
                };
                face.weight = FontWeight::MEDIUM;
                color = if mine {
                    theme::mention_me_text().into_color()
                } else {
                    tokens::link().into_color()
                };
                let fill: Hsla = if mine { tokens::mention_me().into_color() } else { theme::accent_soft().into_color() };
                boxes.push((range.clone(), fill));
                if run.link.is_none() {
                    hot.push((range.clone(), ix));
                }
            }
            if let Some(spoiler) = run.spoiler {
                if (look.revealed)(spoiler) {
                    boxes.push((range.clone(), tokens::code_inline().into_color()));
                } else {
                    // Hidden text is painted in the color of its cover, so nothing shows through.
                    color = tokens::spoiler().into_color();
                    underline = false;
                    boxes.push((range.clone(), tokens::spoiler().into_color()));
                    hot.retain(|(_, run)| *run != ix);
                    tips.retain(|(_, run)| *run != ix);
                    hot.push((range.clone(), ix));
                }
            }
            if let Some(image) = emoji_image(run.emoji.as_ref(), &mut *look.emoji) {
                images.push((range.clone(), image));
            }
            runs.push(TextRun {
                len: run.len,
                font: face,
                color,
                background_color: None,
                underline: underline.then_some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(color),
                    wavy: false,
                }),
                strikethrough: run.strike.then_some(StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(color),
                }),
                letter_spacing: None,
            });
        }
        let shown: gpui::SharedString = inline.text.clone().into();
        Rich {
            id: id.into(),
            text: StyledText::new(shown.clone()).with_runs(runs.clone()),
            runs,
            dragging: look.dragging,
            shown,
            boxes,
            images,
            hot,
            tips,
            selection: look.selection.map(|range| range.start.min(inline.text.len())..range.end.min(inline.text.len())),
            handler: Rc::new(handler),
        }
    }
}

/// The byte under `position`, or the nearest one when it is past the end of a line.
fn index_at(layout: &TextLayout, position: gpui::Point<Pixels>) -> usize {
    match layout.index_for_position(position) {
        Ok(ix) | Err(ix) => ix,
    }
}

/// The box of `range` on each visual line it touches.
pub fn segments(layout: &TextLayout, range: &Range<usize>) -> Vec<Bounds<Pixels>> {
    parts(layout, range).into_iter().map(|(_, bounds)| bounds).collect()
}

/// One selection quad on a visual line. A failed caret must not paint a negative width: that
/// fills a blue accent across the pane and can leave the next click looking stuck.
pub(crate) fn selection_part(origin_x: Pixels, y: Pixels, left: Pixels, right: Pixels, line_height: Pixels) -> Bounds<Pixels> {
    let width = (right - left).max(px(0.));
    Bounds::new(point(origin_x + left, y), size(width, line_height))
}

/// The lab's selection-clamp driver. A backwards caret pair paints no width.
pub(crate) fn prove_selection_clamp() -> Result<(), &'static str> {
    let part = selection_part(px(10.), px(20.), px(80.), px(40.), px(16.));
    if part.size.width == px(0.) && part.origin == point(px(90.), px(20.)) {
        Ok(())
    } else {
        Err("a backwards selection caret pair would paint a negative accent")
    }
}

/// The same, with the bytes each box holds.
fn parts(layout: &TextLayout, range: &Range<usize>) -> Vec<(Range<usize>, Bounds<Pixels>)> {
    let origin = layout.bounds().origin;
    let line_height = layout.line_height();
    let mut found = Vec::new();
    let mut line_start = 0;
    let mut y = origin.y;
    for line in layout.line_layouts() {
        // Each visual line is one row; a soft wrap starts the next row at its first byte.
        for row in line.visual_lines() {
            let start = range.start.max(line_start + row.text_range.start);
            let end = range.end.min(line_start + row.text_range.end);
            if start < end {
                // Positions are measured within the visual line, so a row starts at 0. The right
                // edge stays on this row: at a soft wrap the caret is placed before the break.
                let x_at = |caret: CaretPosition| line.visual_position_for_caret(caret, line_height).map_or(px(0.), |at| at.x);
                let left = x_at(CaretPosition::attached_to_next_cluster(start - line_start));
                let right = x_at(CaretPosition::attached_to_previous_cluster(end - line_start));
                found.push((start..end, selection_part(origin.x, y, left, right, line_height)));
            }
            y += line_height;
        }
        line_start += line.len() + 1;
    }
    found
}

/// Where a block's text is broken by hand at one width: GPUI's wrapper lets a line start with
/// `?` (and other marks it does not treat as part of a word), which leaves "morning" on one
/// line and "?" alone on the next. The space before such a word becomes a line end instead:
/// one byte for one, so every index into the text still holds.
#[derive(Default)]
struct Glue {
    text: gpui::SharedString,
    width: Option<Pixels>,
    breaks: Vec<usize>,
}

impl Glue {
    /// The text with the breaks in, when there are any.
    fn apply(&self) -> Option<gpui::SharedString> {
        if self.breaks.is_empty() {
            return None;
        }
        let mut bytes = self.text.as_bytes().to_vec();
        for at in &self.breaks {
            bytes[*at] = b'\n';
        }
        String::from_utf8(bytes).ok().map(Into::into)
    }

    /// After a layout at `width`: true when it must be laid out again. A new width starts
    /// over; a lone mark found adds a break before its word.
    fn fit(&mut self, width: Pixels, shown: &gpui::SharedString, layout: &TextLayout) -> bool {
        if self.text != *shown || self.width != Some(width) {
            let had = !self.breaks.is_empty();
            *self = Glue { text: shown.clone(), width: Some(width), breaks: Vec::new() };
            if had {
                return true;
            }
        }
        let mut line_start = 0;
        let mut found = Vec::new();
        for line in layout.line_layouts() {
            // Every visual line after the first starts with a soft-wrap break.
            for row in line.visual_lines().iter().skip(1) {
                found.extend(orphan_break(shown, line_start + row.text_range.start));
            }
            line_start += line.len() + 1;
        }
        found.retain(|at| !self.breaks.contains(at));
        self.breaks.extend(&found);
        !found.is_empty()
    }
}

/// A soft wrap at `at` that leaves only punctuation on the next line's first word: the space
/// before the word it was cut from, which is where the line should end instead.
pub fn orphan_break(text: &str, at: usize) -> Option<usize> {
    let (before, after) = (text.get(..at)?, text.get(at..)?);
    let last = before.chars().next_back()?;
    if last.is_whitespace() {
        return None;
    }
    let tail = after.split(char::is_whitespace).next()?;
    if tail.is_empty() || tail.chars().any(char::is_alphanumeric) {
        return None;
    }
    let space = before.rfind(' ')?;
    // A word too long for a line has nowhere better to break.
    before[..space].chars().next_back().filter(|c| !c.is_whitespace())?;
    Some(space)
}

impl IntoElement for Rich {
    type Element = Rich;

    fn into_element(self) -> Rich {
        self
    }
}

impl Element for Rich {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        // Breaks found last frame at this text's width go in as line ends, so a wrap never
        // leaves a lone "?" on a line of its own.
        if let Some(global_id) = global_id {
            let shown = self.shown.clone();
            let glued = window.with_element_state::<Glue, _>(global_id, |glue, _| {
                let glue = glue.filter(|glue| glue.text == shown).unwrap_or_else(|| Glue { text: shown.clone(), ..Glue::default() });
                (glue.apply(), glue)
            });
            if let Some(glued) = glued {
                self.text = StyledText::new(glued).with_runs(self.runs.clone());
            }
        }
        self.text.request_layout(None, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        self.text.prepaint(None, inspector, bounds, state, window, cx);
        if let Some(global_id) = global_id {
            let layout = self.text.layout().clone();
            let width = bounds.size.width;
            let again = window.with_element_state::<Glue, _>(global_id, |glue, _| {
                let mut glue = glue.unwrap_or_default();
                let again = glue.fit(width, &self.shown, &layout);
                (again, glue)
            });
            if again {
                window.request_animation_frame();
            }
        }
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.text.layout().clone();
        for (range, color) in &self.boxes {
            for (bytes, part) in parts(&layout, range) {
                // A box that wraps leaves its trailing padding alone on the next line: no pill.
                if self.shown.get(bytes).is_none_or(super::rich::is_padding) {
                    continue;
                }
                // Two points clear of the line above and below, so stacked lines do not merge.
                let part = Bounds::new(part.origin + point(px(0.), px(2.)), size(part.size.width, part.size.height - px(4.)));
                window.paint_quad(quad(part, px(4.), *color, px(0.), gpui::transparent_black(), BorderStyle::default()));
            }
        }
        if let Some(selection) = &self.selection {
            for part in segments(&layout, selection) {
                window.paint_quad(fill(part, theme::selection()));
            }
        }
        self.text.paint(None, inspector, bounds, &mut (), &mut (), window, cx);
        for (range, image) in &self.images {
            let Some(slot) = segments(&layout, range).into_iter().next() else {
                continue;
            };
            let side = px(18.);
            let at = Bounds::new(
                point(slot.center().x - side / 2., slot.center().y - side / 2.),
                size(side, side),
            );
            crate::gui::anim::paint(at, image, gpui::ObjectFit::Fill, px(0.), crate::gui::anim::Play::Inline, window, cx);
        }

        let over = |position, layout: &TextLayout, hot: &[(Range<usize>, usize)]| {
            let ix = layout.index_for_position(position).ok()?;
            hot.iter().find(|(range, _)| range.contains(&ix)).map(|(_, run)| *run)
        };
        if hitbox.is_hovered(window) {
            let acts = over(window.mouse_position(), &layout, &self.hot).is_some();
            let style = if acts { CursorStyle::PointingHand } else { CursorStyle::IBeam };
            window.set_cursor_style(style, hitbox);
        }

        let Some(global_id) = global_id else {
            return;
        };
        let pointer = window.with_element_state::<Pointer, _>(global_id, |pointer, _| {
            let pointer = pointer.unwrap_or_default();
            (pointer.clone(), pointer)
        });
        let hot: Rc<[(Range<usize>, usize)]> = std::mem::take(&mut self.hot).into();
        let tips: Rc<[(Range<usize>, usize)]> = std::mem::take(&mut self.tips).into();

        window.on_mouse_event({
            let (pointer, hitbox, layout, handler) = (pointer.clone(), hitbox.clone(), layout.clone(), self.handler.clone());
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left && hitbox.is_hovered(window) {
                    let at = index_at(&layout, event.position);
                    pointer.down.set(Some(at));
                    pointer.dragged.set(false);
                    handler(TextEvent::Down(at), window, cx);
                }
            }
        });
        window.on_mouse_event({
            let (pointer, hitbox, layout) = (pointer.clone(), hitbox.clone(), layout.clone());
            let (hot, tips, handler, dragging) = (hot.clone(), tips.clone(), self.handler.clone(), self.dragging);
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if event.pressed_button == Some(MouseButton::Left) && (pointer.down.get().is_some() || dragging) {
                    // The block the pointer is level with speaks, so a drag runs on into the
                    // next block and back.
                    let level = (bounds.top()..bounds.bottom()).contains(&event.position.y);
                    let head = index_at(&layout, event.position);
                    let moved = pointer.down.get().is_none_or(|anchor| head != anchor) || pointer.dragged.get();
                    if level && moved {
                        pointer.dragged.set(true);
                        handler(TextEvent::Drag(head), window, cx);
                    }
                    return;
                }
                let now = hitbox
                    .is_hovered(window)
                    .then(|| over(event.position, &layout, &hot).or_else(|| over(event.position, &layout, &tips)))
                    .flatten();
                if pointer.hovered.replace(now) != now {
                    handler(TextEvent::Hover(now), window, cx);
                }
            }
        });
        window.on_mouse_event({
            let (hitbox, handler) = (hitbox.clone(), self.handler.clone());
            move |event: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                    return;
                }
                let Some(anchor) = pointer.down.take() else {
                    return;
                };
                if pointer.dragged.get() || !hitbox.is_hovered(window) {
                    return;
                }
                // A click is a press and a release on the same run.
                let run = over(event.position, &layout, &hot);
                let pressed = hot.iter().find(|(range, _)| range.contains(&anchor)).map(|(_, run)| *run);
                if let (Some(run), true) = (run, run == pressed) {
                    handler(TextEvent::Click(run, event.modifiers.alt), window, cx);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{emoji_image, orphan_break, selection_part};
    use gpui::{point, px};
    use protocol::{MediaFile, MediaKind};

    #[test]
    fn a_custom_emoji_not_on_disk_yet_is_still_asked_for_but_not_painted() {
        let mut asked = Vec::new();
        let mut find = |file: &MediaFile| {
            asked.push(file.id.clone());
            Some(std::sync::Arc::new(gpui::RenderImage::new(Vec::new())))
        };
        let waiting = MediaFile::new("emoji:parrot", MediaKind::Emoji);
        assert!(emoji_image(Some(&waiting), &mut find).is_none(), "no slot to paint over yet");
        let mut landed = waiting.clone();
        landed.path = Some("/tmp/parrot.png".into());
        assert!(emoji_image(Some(&landed), &mut find).is_some());
        assert!(emoji_image(None, &mut find).is_none());
        assert_eq!(asked, ["emoji:parrot", "emoji:parrot"], "asked even before it had a path");
    }

    #[test]
    fn a_backwards_selection_caret_pair_does_not_paint_a_negative_width() {
        let part = selection_part(px(10.), px(20.), px(80.), px(40.), px(16.));
        assert_eq!(part.size.width, px(0.));
        assert_eq!(part.origin, point(px(90.), px(20.)));
        let forward = selection_part(px(10.), px(20.), px(40.), px(80.), px(16.));
        assert_eq!(forward.size.width, px(40.));
    }

    #[test]
    fn a_wrap_that_leaves_a_lone_question_mark_breaks_before_its_word() {
        let text = "Did you see the frost flowers by the weir this morning?";
        let mark = text.find('?').unwrap();
        // GPUI wrapped before the "?": the line should end at the space before "morning".
        assert_eq!(orphan_break(text, mark), Some(text.find(" morning").unwrap()));
        // A wrap between words is already right, and so is one inside a word.
        assert_eq!(orphan_break(text, text.find("morning").unwrap()), None);
        assert_eq!(orphan_break("path/to/file", 4), None);
        assert_eq!(orphan_break("see a/b?c=1 now", 7), None, "more than marks follows");
        // A first word with nowhere to break before it stays as it is.
        assert_eq!(orphan_break("morning?", 7), None);
        assert_eq!(orphan_break("well… really?!", "well… really".len()), Some("well…".len()));
    }
}
