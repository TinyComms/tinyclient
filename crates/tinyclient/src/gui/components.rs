//! The pieces every screen is built from (`docs/design/01-system.md`, section 3). All four
//! networks use the same ones. A component is a function that returns an element in its resting
//! look with its hover, pressed and focus states attached; the caller adds the click.
//!
//! Overlays are placed with [`placed`] (`components/place.rs`), which keeps every one inside the
//! window.

// Not every piece has a caller in every build; they are the system the other views draw from.
#![allow(dead_code)]

mod avatar;
pub mod scroll;
pub use scroll::scroll_frame;
mod overlay;
pub mod place;

#[allow(unused_imports)]
pub use avatar::{group_faces, initials, pair, pair_or, presence_dot, square, tint_from, tint_of, topic_fill, Avatar, Shape};
#[allow(unused_imports)]
pub use overlay::*;
#[allow(unused_imports)]
pub use place::{placed, Layer, Place};

use super::assets::{brand_asset, glyph_asset, network_asset};
use super::theme::{self, Type};
use gpui::{
    div, img, prelude::*, px, svg, Div, ElementId, Hsla, Img, Rgba, SharedString, Stateful, Svg,
};
use protocol::{Badge, Conversation, ConversationKind, Link, Network};
use palette::IntoColor;

/// A row that stands in for an invite link or a sign-in code while Streamer mode is on.
/// `on_reveal` shows the text again; the caller remembers that choice.
pub fn sensitive_cover(
    id: impl Into<ElementId>,
    on_reveal: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> Div {
    div()
        .max_w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.))
        .px(px(8.))
        .py(px(4.))
        .rounded(px(theme::R_CONTROL))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::border())
        .type_small()
        .text_color(theme::text_soft())
        .child(glyph("icons/eye-off.svg", 13., theme::text_faint()))
        .child(
            div()
                .min_w_0()
                .flex_shrink_1()
                .whitespace_normal()
                .child("Hidden in Streamer mode (invite link or sign-in code)."),
        )
        .child(
            div()
                .id(id)
                .flex_none()
                .cursor_pointer()
                .font_weight(theme::MEDIUM)
                .text_color(theme::accent_text())
                .hover(|style| style.underline())
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(on_reveal)
                .child("Reveal"),
        )
}

/// A monochrome interface glyph, drawn with a 1.5 pt stroke at any size.
pub fn glyph(name: &'static str, size: f32, color: impl IntoColor<Hsla>) -> Svg {
    svg()
        .path(glyph_asset(name, size))
        .size(px(size))
        .flex_none()
        .text_color(color.into_color())
}

/// The network's own icon, in its own colors. Never tinted or put on a plate. Only on the rail,
/// the conversation strip, the account menu and sign-in (C5).
pub fn network_icon(network: Network, size: f32) -> Img {
    img(network_asset(network, size)).size(px(size)).flex_none()
}

/// The network's mark in one color, for a list that mixes networks while two or more are signed
/// in: 14, `text_faint`, leading the title (C5). The logo's shape drawn as a mask.
pub fn network_mark(network: Network, size: f32, color: impl IntoColor<Hsla>) -> Svg {
    svg().path(crate::gui::assets::network_mark_asset(network, size)).size(px(size)).flex_none().text_color(color.into_color())
}

// Badges.

fn badge_shell(label: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .h(theme::line(17.))
        .min_w(theme::line(17.))
        .flex()
        .items_center()
        .justify_center()
        .type_small()
        .font_weight(theme::SEMIBOLD)
        .child(label.into())
}

fn counted(count: u32) -> String {
    match count {
        0..=99 => count.to_string(),
        _ => "99+".to_owned(),
    }
}

/// Messages to me (a DM, a group DM): the bare numeral, `text_soft`, flush with the row's end.
/// [`badge_count_unread`] on a row that is unread.
pub fn badge_count(count: u32) -> Div {
    badge_shell(counted(count)).justify_end().text_color(theme::text_soft())
}

/// The count on an unread row: `text`.
pub fn badge_count_unread(count: u32) -> Div {
    badge_count(count).text_color(theme::text())
}

/// A mention of me: the one filled pill, accent, the numeral alone. Also on a muted row.
pub fn badge_mention(count: u32) -> Div {
    badge_pill(count).bg(theme::mention()).text_color(theme::on_accent())
}

/// A count on a fill the caller gives it: a mention, or one that overhangs a face.
pub fn badge_pill(count: u32) -> Div {
    badge_shell(counted(count)).px(px(5.)).rounded_full()
}

/// A mention inside something muted keeps the same accent pill (C6); the name stays for callers.
pub fn badge_quiet(count: u32) -> Div {
    badge_mention(count)
}

/// A dot, flush with the end of the 16 pt slot a badge would take, as the counts above it are.
pub fn badge_dot(diameter: f32, color: impl IntoColor<Hsla>) -> Div {
    div().flex_none().size(px(16.)).flex().items_center().justify_end().child(
        div().size(px(diameter)).rounded(px(diameter / 2.)).bg(color.into_color()),
    )
}

/// A badge overhanging the top-right of an icon, on a 2 pt ring of the surface behind it.
pub fn badge_on_icon(badge: Div, surface: Rgba) -> Div {
    div()
        .absolute()
        .top(px(-6.))
        .right(px(-8.))
        .rounded(px(10.))
        .border_2()
        .border_color(surface)
        .bg(surface)
        .child(badge)
}

// Rows.

/// The colors and weight of a conversation row: the six states of `06-live-signals.md`, first
/// match wins, in the tokens of `01-system.md`.
pub struct RowTone {
    pub title: Rgba,
    pub weight: gpui::FontWeight,
    pub preview: Rgba,
    pub time: Rgba,
}

/// `one_line` rows rest one level quieter: a tree is for finding a name.
pub fn row_tone(conversation: &Conversation, selected: bool, one_line: bool) -> RowTone {
    // `text_faint` never sits on `selected`; it steps up there.
    let faint = if selected { theme::text_soft() } else { theme::text_faint() };
    let tone = |title, weight, preview, time| RowTone { title, weight, preview, time };
    // A name over a message is always the stronger of the two; a tree's row has nothing under it.
    let read = if one_line { theme::REGULAR } else { theme::SEMIBOLD };
    if conversation.muted {
        return tone(faint, read, faint, faint);
    }
    match conversation.badge() {
        // Unread is the preview lifted to `text`, and the time with it (C1, C2).
        Badge::Count(_) | Badge::Dot => tone(theme::text(), theme::SEMIBOLD, theme::text(), theme::text_soft()),
        Badge::None => {
            let title = if one_line && !selected { theme::text_soft() } else { theme::text() };
            tone(title, read, theme::text_soft(), faint)
        }
    }
}

/// What a conversation's badge slot says (C6), the one rule every list, the switcher and the
/// folder tabs draw from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeLook {
    None,
    /// A mention of me: the filled accent pill. Wins over everything, muted included.
    Mention(u32),
    /// Messages to me in a DM or group DM: the outlined count.
    Count(u32),
    /// A muted row's own unread, drawn as the quiet outlined count (Telegram's grey count,
    /// `03` §4; the other networks leave a muted row's plain unread undrawn).
    Quiet(u32),
    /// Anything else unread.
    Dot,
}

/// The mute mark of a two-line row (`03` §4): a muted Telegram row draws the bell-off beside
/// its quiet count, always when muted, count or not. The other networks keep the row dim
/// only — their glyph lives on hover and in the row's menu (`01` §2, `02` R8).
pub fn mute_mark(conversation: &Conversation) -> Option<&'static str> {
    (conversation.muted && conversation.key.network == Network::Telegram).then_some("icons/bell-off.svg")
}

pub fn badge_look(conversation: &Conversation) -> BadgeLook {
    // A one-to-one DM is all to me, so its mentions are its count; elsewhere a mention is the pill.
    let pill = conversation.mentions > 0 && (conversation.kind != ConversationKind::Direct || conversation.muted);
    if pill {
        return BadgeLook::Mention(conversation.mentions);
    }
    // Telegram draws a muted row's count, quiet (`03` §4); the other networks draw nothing
    // for a muted row's plain unread (D7, R8). Its waiting join requests are the network's own
    // count too, and draw the same way, in place of the unread.
    if conversation.muted && conversation.key.network == Network::Telegram {
        let count = match conversation.badge() {
            Badge::Count(count) => count,
            _ => conversation.unread,
        };
        if count > 0 {
            return BadgeLook::Quiet(count);
        }
    }
    match (conversation.badge(), conversation.muted) {
        (_, true) | (Badge::None, _) => BadgeLook::None,
        (Badge::Count(count), false) => BadgeLook::Count(count),
        (Badge::Dot, false) => BadgeLook::Dot,
    }
}

/// The element for a [`BadgeLook`].
pub fn badge_for(look: BadgeLook) -> Option<Div> {
    match look {
        BadgeLook::None => None,
        BadgeLook::Mention(count) => Some(badge_mention(count)),
        BadgeLook::Count(count) => Some(badge_count_unread(count)),
        BadgeLook::Quiet(count) => Some(badge_count(count)),
        BadgeLook::Dot => Some(badge_dot(9., theme::unread())),
    }
}

/// What sits in a conversation row's badge slot (C6): a mention of me is the accent pill, messages
/// to me a bare count, anything else unread a dot. Muted shows nothing but a mention.
pub fn row_badge(conversation: &Conversation) -> Option<Div> {
    badge_for(badge_look(conversation))
}

/// A roll-up on a Space row, a collapsed group, a network or pinned rail button: a dot, accent
/// when a mention is inside (C6). The one number is the Inbox's, a [`badge_mention`].
pub fn rollup_badge(attention: u32, unread: bool) -> Option<Div> {
    match (attention, unread) {
        (0, false) => None,
        (0, true) => Some(badge_dot(8., theme::unread())),
        (_, _) => Some(badge_dot(8., theme::mention())),
    }
}

/// A list row: `height` tall (28 or 48), inset from the pane and clear of the desktop track, with its fill for
/// hover and selection and a ring for keyboard focus. `content` is laid out in a row.
pub fn list_row(
    id: impl Into<ElementId>,
    height: f32,
    selected: bool,
    focused: bool,
    content: Div,
) -> Stateful<Div> {
    list_row_in(id, height, selected, focused, content, false)
}

/// A [`list_row`] at least `height` tall that grows when `content` is taller.
/// The activity cover uses this so a wrapped Reveal stays inside the row.
pub fn list_row_fit(
    id: impl Into<ElementId>,
    height: f32,
    selected: bool,
    focused: bool,
    content: Div,
) -> Stateful<Div> {
    list_row_in(id, height, selected, focused, content, true)
}

/// Shapes `content` for inside [`list_row`] / [`list_row_fit`]: a column stack left-aligns and
/// centers vertically instead of letting `.items_center()` horizontally center its children.
pub(in crate::gui) fn list_row_inner(mut content: Div, grow: bool) -> Div {
    let column = content.style().flex_direction == Some(gpui::FlexDirection::Column);
    let inner = if grow { content.w_full() } else { content.size_full() }.flex();
    if column {
        inner.items_start().justify_center()
    } else {
        inner.items_center()
    }
}

fn list_row_in(
    id: impl Into<ElementId>,
    height: f32,
    selected: bool,
    focused: bool,
    content: Div,
    grow: bool,
) -> Stateful<Div> {
    // A finger has no hover: on a phone the row shows its press instead.
    let phone = super::phone::active();
    // A fixed height clips a cover that wraps. Growing rows take their height from the content.
    // Wrap `content` inside the stateful row face so a caller's `.group(...)` on `content` is
    // preserved rather than overwritten by `"list-row"`.
    let inner = list_row_inner(content, grow);
    let face = div()
        .id("row-face")
        .group("list-row")
        .map(|face| if grow { face.w_full() } else { face.size_full() })
        .px(px(8.))
        // A tall row is a card when it is lit; a thin one keeps a control's corner.
        .rounded(px(if height >= theme::ROW_TWO { theme::R_MODAL } else { theme::R_CONTROL }))
        .flex()
        .items_center()
        .when(selected, |row| row.bg(theme::selected()))
        // Rows abut, so the keyboard's ring is inset, over any fill.
        .when(focused, |row| row.shadow(theme::focus_ring_inset()))
        .child(inner);
    let row = div().id(id).w_full();
    let row = if grow { row.min_h(px(height)) } else { row.h(px(height)) };
    // The desktop's track is the room at the right; a phone has none.
    let row = row.pl(px(theme::INSET)).pr(px((theme::INSET - scroll::gutter()).max(0.))).py(px(1.)).cursor_pointer();
    // The face must be stateful: GPUI only keeps `hover_state` and notifies on enter/leave when
    // the hovered element has an id. Hover on an anonymous child painted the fill only when
    // something else happened to redraw, so the highlight lagged and skipped rows (R18).
    if phone && !selected {
        row.child(face.active(|style| style.bg(theme::pressed())))
    } else if !selected {
        row.child(face.hover(|style| style.bg(theme::hover())))
    } else {
        row.child(face)
    }
}

/// The one style a section's words have, wherever they stand: 11/500 `text_faint`, in sentence
/// case, or as typed when a person made the name. A count is a number beside it.
pub fn section_label(label: impl Into<SharedString>, count: Option<usize>) -> Div {
    let label = label.into();
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .type_micro()
        .text_color(theme::text_faint())
        .child(spoken(gpui::Role::Heading, label.clone()).min_w_0().truncate().child(label))
        .children(count.map(|count| div().flex_none().font_weight(gpui::FontWeight::NORMAL).child(count.to_string())))
}

/// A list's section header (`polish/01-system.md` §2): 28 tall (24 for the first in a list),
/// label 11/500 `text_faint` at the text start, sitting 8 above the first row, so the gap above
/// it is the group's spacing. No count, no rule, no fill. The caller appends a chevron or a dot
/// into its right slot when the section folds.
pub fn section_header(label: impl Into<SharedString>, first: bool) -> Div {
    let height = if first { theme::SECTION_FIRST } else { theme::SECTION };
    div()
        .flex_none()
        .w_full()
        .h(px(height))
        .px(px(theme::PANE_PAD))
        .pb(px(4.))
        .flex()
        .items_end()
        .gap(px(4.))
        .child(section_label(label, None))
}

/// Words a screen reader can reach. Plain text is not in the accessibility tree: only an
/// element with an id and a role is, named by its label. The words are the id, which keeps two
/// lines under one parent apart. The caller adds the words as the child, styled as before.
pub fn spoken(role: gpui::Role, words: impl Into<SharedString>) -> Stateful<Div> {
    let words = words.into();
    div().id(words.clone()).role(role).aria_label(words)
}

#[test]
fn headings_banners_and_empty_states_are_in_the_accessibility_tree() {
    use gpui::Element;
    let heading = spoken(gpui::Role::Heading, "Direct messages");
    let mut node = gpui::accesskit::Node::new(heading.a11y_role().unwrap());
    heading.write_a11y_info(&mut node);
    assert_eq!((node.role(), node.label()), (gpui::Role::Heading, Some("Direct messages")));
}

/// A collapsible [`section_header`]: the 12 chevron right of the label shows while collapsed (and
/// on hover, by the caller's group), and a collapsed section with hidden unread shows its dot at
/// the right.
pub fn section_header_folding(label: impl Into<SharedString>, first: bool, collapsed: bool, hidden_unread: Option<Div>) -> Div {
    let chevron = if collapsed { "icons/chevron-right.svg" } else { "icons/chevron-down.svg" };
    section_header(label, first)
        .pr(px(theme::PANE_PAD))
        .child(glyph(chevron, 12., theme::text_faint()).when(!collapsed, |chevron| chevron.opacity(0.)))
        .child(div().flex_1())
        .children(hidden_unread.filter(|_| collapsed))
}

/// The title strip that starts every pane: 52 high, title 16/600 at x 16, actions as 28 icon
/// buttons 4 apart and 12 from the right. Pass `rule` for conversation and right-pane strips,
/// which have a hairline under them; the sidebar's has none. Make it drag the window with
/// `layout::drags_window`.
pub fn title_strip(title: impl Into<SharedString>, rule: bool) -> Div {
    div()
        .flex_none()
        .h(px(theme::STRIP))
        .pl(px(theme::PANE_PAD))
        .pr(px(12.))
        .flex()
        .items_center()
        .gap(px(4.))
        .when(rule, |strip| strip.border_b_1().border_color(theme::hairline()))
        .child(pane_title(title))
}

/// A static placeholder in a row's final geometry, for a page that has not arrived.
pub fn skeleton(width: f32, height: f32) -> Div {
    div().w(px(width)).h(px(height)).rounded(px(theme::R_CHIP)).bg(theme::hover())
}

// Buttons.

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// One per view.
    Primary,
    Secondary,
    Ghost,
    Danger,
}

/// A state fill made opaque. The focus ring is a shadow with no blur, which is painted under the
/// whole control, so a translucent control would show it as a fill.
fn opaque(fill: Rgba) -> Rgba {
    theme::over(fill, theme::canvas())
}

fn button_box() -> Div {
    div()
        .flex_none()
        .h(px(if super::phone::active() { 36. } else { theme::CONTROL }))
        .px(px(12.))
        .rounded(px(theme::R_CONTROL))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .type_ui()
        .font_weight(theme::MEDIUM)
}

fn button_shell(label: impl IntoElement) -> Div {
    button_box().child(label)
}

fn button_styled(id: impl Into<ElementId>, kind: ButtonKind, label: SharedString, shell: Div) -> Stateful<Div> {
    let shell = shell.id(id).role(gpui::Role::Button).aria_label(label).cursor_pointer().tab_index(0);
    match kind {
        ButtonKind::Primary => shell
            .bg(theme::accent())
            .text_color(theme::on_accent())
            .hover(|style| style.bg(theme::accent_hover()))
            .active(|style| style.bg(theme::accent_pressed()))
            .focus_visible(|style| style.shadow(theme::focus_ring_gap(theme::canvas()))),
        ButtonKind::Secondary => shell
            .bg(theme::hover())
            .border_1()
            .border_color(theme::border())
            .text_color(theme::text())
            .hover(|style| style.bg(theme::selected()).border_color(theme::border_strong()))
            .active(|style| style.bg(theme::pressed()))
            .focus_visible(|style| style.bg(opaque(theme::hover())).shadow(theme::focus_ring())),
        ButtonKind::Ghost => shell
            .text_color(theme::text_soft())
            .hover(|style| style.bg(theme::hover()).text_color(theme::text()))
            .active(|style| style.bg(theme::selected()))
            .focus_visible(|style| style.bg(opaque(theme::hover())).shadow(theme::focus_ring())),
        ButtonKind::Danger => shell
            .group("danger-btn")
            .bg(theme::danger_soft())
            .text_color(theme::danger())
            .hover(|style| style.bg(theme::danger_fill()).text_color(theme::on_accent()))
            .active(|style| style.bg(theme::danger_fill()).text_color(theme::on_accent()))
            .focus_visible(|style| style.bg(opaque(theme::danger_soft())).shadow(theme::focus_ring())),
    }
}

/// A 28 pt button. `.h(px(24.))` makes it small, `.h(px(32.))` a dialog's main action.
pub fn button(id: impl Into<ElementId>, kind: ButtonKind, label: impl Into<SharedString>) -> Stateful<Div> {
    let label: SharedString = label.into();
    button_styled(id, kind, label.clone(), button_shell(label))
}

/// A styled 28 pt button shell with no initial text child, so callers can compose custom
/// icon/truncating-label children while still giving assistive tech a real `aria_label`.
pub(in crate::gui) fn button_bare(id: impl Into<ElementId>, kind: ButtonKind, label: impl Into<SharedString>) -> Stateful<Div> {
    button_styled(id, kind, label.into(), button_box())
}

/// A button led by a 16 pt glyph: 10 on the icon side, 12 on the text side.
pub fn button_with_icon(
    id: impl Into<ElementId>,
    kind: ButtonKind,
    icon: &'static str,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    let icon_el: gpui::AnyElement = match kind {
        ButtonKind::Danger => div()
            .relative()
            .size(px(16.))
            .flex_none()
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .group_hover("danger-btn", |s| s.opacity(0.))
                    .child(glyph(icon, 16., theme::danger())),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .opacity(0.)
                    .group_hover("danger-btn", |s| s.opacity(1.))
                    .child(glyph(icon, 16., theme::on_accent())),
            )
            .into_any_element(),
        ButtonKind::Primary => glyph(icon, 16., theme::on_accent()).into_any_element(),
        ButtonKind::Secondary | ButtonKind::Ghost => glyph(icon, 16., theme::text_soft()).into_any_element(),
    };
    let label: SharedString = label.into();
    button_styled(id, kind, label.clone(), button_box().pl(px(10.)).child(icon_el).child(label))
}

/// Disabled, and also busy: a busy button says so in words ("Sending…") in this look.
pub fn button_disabled(label: impl Into<SharedString>) -> Div {
    let label = label.into();
    button_shell(div().id(label.clone()).role(gpui::Role::Button).aria_label(label.clone()).aria_disabled(true).child(label))
        .bg(theme::hover()).text_color(theme::text_disabled())
}

/// A 28 pt square holding a 16 pt glyph; `.size(px(24.))` in a toolbar. Give it a tooltip.
pub fn icon_button(id: impl Into<ElementId>, icon: &'static str, toggled: bool) -> Stateful<Div> {
    icon_box(id, icon, toggled, 16., bar_ink(toggled)).size(px(theme::CONTROL)).rounded(px(theme::R_CONTROL))
}

/// The same over a picture, washed with the ground as it is: full ink.
pub fn photo_button(id: impl Into<ElementId>, icon: &'static str) -> Stateful<Div> {
    icon_box(id, icon, false, 16., theme::text()).size(px(theme::CONTROL)).rounded(px(theme::R_CONTROL))
}

fn bar_ink(toggled: bool) -> Rgba {
    if toggled { theme::text() } else { theme::text_soft() }
}

/// An action beside a page's name: a 20 pt glyph in 36, or a thumb's square on a phone.
pub fn bar_button(id: impl Into<ElementId>, icon: &'static str, toggled: bool) -> Stateful<Div> {
    let side = if super::phone::active() { super::phone::tokens::TOUCH } else { 36. };
    icon_box(id, icon, toggled, 20., bar_ink(toggled)).size(px(side)).rounded(px(theme::R_FLOAT))
}

fn icon_box(id: impl Into<ElementId>, icon: &'static str, toggled: bool, size: f32, ink: Rgba) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tab_index(0)
        .when(toggled, |button| button.bg(theme::selected()))
        .hover(|style| style.bg(theme::hover()))
        .active(|style| style.bg(theme::pressed()))
        .focus_visible(|style| style.bg(opaque(theme::hover())).shadow(theme::focus_ring()))
        // An SVG does not take its color from the text around it, so hover cannot brighten it.
        .child(glyph(icon, size, ink))
}

// Fields.

/// The box of a text field on `surface`: the caller puts the input inside. Focus is a `focus`
/// border and a 3 pt halo, always shown, because a field with the caret in it is where typing goes.
pub fn field_on(focused: bool, surface: Rgba) -> Div {
    div()
        .h(px(theme::CONTROL))
        .px(px(10.))
        .rounded(px(theme::R_CARD))
        .bg(theme::field())
        .border_1()
        .flex()
        .items_center()
        .gap(px(6.))
        .type_ui()
        .map(|field| {
            if focused {
                // Opaque, or the halo would show through the field as a fill.
                field.bg(theme::over(theme::field(), surface)).border_color(theme::focus()).shadow(theme::field_halo())
            } else {
                field.border_color(theme::hairline()).hover(|style| style.border_color(theme::border_strong()))
            }
        })
}

/// The box of a text field on the canvas surface.
pub fn field(focused: bool) -> Div {
    field_on(focused, theme::canvas())
}

/// A field whose value was refused. Put [`field_error_line`] 4 below it.
#[allow(dead_code)]
pub fn field_error() -> Div {
    field(false).border_color(theme::danger())
}

#[allow(dead_code)]
pub fn field_error_line(words: impl Into<SharedString>) -> Div {
    let words = words.into();
    div().mt(px(4.)).type_small().text_color(theme::danger()).child(spoken(gpui::Role::Alert, words.clone()).child(words))
}

/// A keycap such as `⌘K`. A phone has no keyboard to press it on: there it is nothing.
pub fn keycap(keys: impl Into<SharedString>) -> Div {
    let keys: SharedString = keys.into();
    if crate::gui::phone::active() {
        return div();
    }
    cap().child(crate::gui::shortcuts::label(&keys))
}

/// Up and Down on one keycap.
pub fn arrows_keycap() -> Div {
    let arrow = |name| glyph(name, 11., theme::text_faint());
    cap().child(arrow("icons/arrow-up.svg")).child(arrow("icons/arrow-down.svg"))
}

fn cap() -> Div {
    div()
        .flex_none()
        .h(px(18.))
        .px(px(4.))
        .rounded(px(theme::R_CHIP))
        .border_1()
        .border_color(theme::border())
        .flex()
        .items_center()
        .text_size(px(11.))
        .line_height(px(14.))
        .font_weight(theme::MEDIUM)
        .text_color(theme::text_faint())
}

/// The search field's box, with its glyph. The caller adds the input, then a keycap or a clear.
pub fn search_field(focused: bool) -> Div {
    field(focused).child(glyph("icons/search.svg", 14., theme::text_faint()))
}

// Switches and lines.

/// A segmented switch of two to four [`segment`]s.
pub fn segmented() -> Div {
    div()
        .flex_none()
        .h(px(theme::CONTROL))
        .p(px(2.))
        .rounded(px(theme::R_CONTROL))
        .bg(theme::hover())
        .flex()
        .items_center()
}

pub fn segment(id: impl Into<ElementId>, label: impl Into<SharedString>, selected: bool) -> Stateful<Div> {
    let label: SharedString = label.into();
    div()
        .id(id)
        .h(px(24.))
        .px(px(10.))
        .rounded(px(theme::R_CHIP))
        .flex()
        .items_center()
        .cursor_pointer()
        .type_ui()
        .font_weight(theme::MEDIUM)
        .map(|segment| {
            if selected {
                segment.bg(theme::segment()).text_color(theme::text())
            } else {
                segment.text_color(theme::text_soft()).hover(|style| style.text_color(theme::text()))
            }
        })
        .child(crate::gui::shortcuts::label(&label))
}

/// A row of [`text_tab`]s on a hairline: more choices than a segmented switch holds. It scrolls
/// sideways where they do not fit.
pub fn text_tabs(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(32.))
        .flex_none()
        .min_w_0()
        .overflow_x_scroll()
        .px(px(theme::PANE_PAD))
        .flex()
        .items_end()
        .gap(px(16.))
        .border_b_1()
        .border_color(theme::hairline())
}

/// One word of [`text_tabs`]; the chosen one is `text` over a 2 pt bar.
pub fn text_tab(id: impl Into<ElementId>, label: &'static str, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Tab)
        .aria_label(label)
        .aria_selected(on)
        .tab_index(0)
        .flex_none()
        .h(px(32.))
        .flex()
        .items_center()
        .gap(px(4.))
        .cursor_pointer()
        .type_ui()
        .font_weight(theme::MEDIUM)
        .text_color(if on { theme::text() } else { theme::text_soft() })
        // The bar's room is always there, so choosing a tab moves no word.
        .border_b_2()
        .border_color(if on { theme::text() } else { gpui::rgba(0) })
        .hover(|tab| tab.text_color(theme::text()))
        .focus_visible(|tab| tab.shadow(theme::focus_ring_inset()))
        .child(label)
}

/// One of [`segmented`]'s, sharing the track's width evenly.
pub fn segment_compact(id: impl Into<ElementId>, label: impl Into<SharedString>, selected: bool) -> Stateful<Div> {
    segment(id, label, selected).flex_1().min_w_0().px(px(6.)).justify_center().type_small()
}

/// The filters over a sidebar's list: words on the ground, no track. They scroll sideways where
/// they do not fit.
pub fn filter_bar(id: impl Into<ElementId>) -> Stateful<Div> {
    div().id(id).w_full().min_w_0().overflow_x_scroll().flex().items_center().gap(px(18.))
}

/// One word of a [`filter_bar`]: the chosen one is `text`, its count a lighter number after it.
pub fn filter_word(id: impl Into<ElementId>, label: impl Into<SharedString>, count: u32, on: bool) -> Stateful<Div> {
    let label: SharedString = label.into();
    let height = if super::phone::active() { super::phone::tokens::TOUCH } else { theme::CONTROL };
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(if count > 0 { format!("{label}, {count}") } else { label.to_string() })
        .when(on, |word| word.aria_description("Selected"))
        .tab_index(0)
        .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
        .flex_none()
        .h(px(height).max(theme::line(18.)))
        .flex()
        .items_center()
        .gap(px(5.))
        .cursor_pointer()
        .type_ui()
        .font_weight(theme::SEMIBOLD)
        .text_color(if on { theme::text() } else { theme::text_faint() })
        .when(!on, |word| word.hover(|style| style.text_color(theme::text_soft())))
        .child(crate::gui::shortcuts::label(&label))
        .children((count > 0).then(|| div().font_weight(theme::REGULAR).child(counted(count))))
}

/// A 1 pt line between sections.
pub fn divider() -> Div {
    div().flex_none().h(px(1.)).w_full().bg(theme::hairline())
}

/// The line between panes.
#[allow(dead_code)]
pub fn divider_vertical() -> Div {
    div().flex_none().w(px(1.)).h_full().bg(theme::hairline())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    /// The link is in trouble by itself and is trying again: reconnecting, starting.
    Warning,
    /// The network wants something only its own app can do.
    Attention,
    Danger,
    /// Waiting on macOS's keychain prompt.
    Keychain,
}

/// Which banner wins when several apply: at most one per pane (`polish/01-system.md` §2).
/// Lower is stronger: service > account needs you > signed out > reconnecting > offline.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum BannerRank {
    Service,
    NeedsYou,
    SignedOut,
    Reconnecting,
    Offline,
}

/// One line under a pane's strip, inset 8: 32 high, `raised` with a hairline, the glyph alone in
/// the tone's color, words that truncate. Shown only while the state is abnormal. Append a
/// [`banner_action`] for the one thing the user can do about it; give it a tooltip with the full
/// words where they may not fit (`.id(..).tooltip(tip(words, None))`).
pub fn banner(tone: Tone, words: impl Into<SharedString>) -> Div {
    let words = words.into();
    let (icon, color) = match tone {
        Tone::Info => ("icons/info.svg", theme::text_soft()),
        Tone::Warning => ("icons/refresh-cw.svg", theme::text_soft()),
        Tone::Attention => ("icons/circle-alert.svg", theme::warning()),
        Tone::Danger => ("icons/circle-alert.svg", theme::danger()),
        Tone::Keychain => ("icons/key.svg", theme::text_soft()),
    };
    div()
        .flex_none()
        .h(px(theme::BANNER))
        .pl(px(10.))
        .pr(px(4.))
        .rounded(px(theme::R_CONTROL))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::hairline())
        .flex()
        .items_center()
        .gap(px(8.))
        .type_ui()
        .text_color(theme::text())
        .child(glyph(icon, 16., color))
        // Said when it appears: a banner is the only word that a connection or an account broke.
        .child(spoken(gpui::Role::Status, words.clone()).aria_live(gpui::accesskit::Live::Polite).flex_1().min_w_0().truncate().child(words))
}

pub fn banner_action(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    button(id, ButtonKind::Ghost, label).h(px(24.)).px(px(8.)).text_color(theme::text()).whitespace_nowrap()
}

/// A full-pane message: glyph 20 `text_faint`, title 16/600, one line 13 `text_soft`, centered at
/// 45% of the region's height. Add at most one secondary button with [`empty_state_with`]. No
/// disc, no illustration.
pub fn empty_state(icon: &'static str, title: &str, detail: &str) -> Div {
    empty_state_column(glyph(icon, 20., theme::text_faint()), title, detail)
}

/// [`empty_state`] with its one action under the line.
pub fn empty_state_with(icon: &'static str, title: &str, detail: &str, action: impl IntoElement) -> Div {
    let column = empty_state_body(glyph(icon, 20., theme::text_faint()), title, detail).child(div().mt(px(12.)).child(action));
    centered_high(column)
}

/// The app's own mark in its own colors. Only where the window speaks as tinyclient: nothing
/// open, and the first launch.
pub fn brand_mark(size: f32) -> Img {
    img(brand_asset(size)).size(px(size)).flex_none()
}

/// [`empty_state`] with the app's mark in place of the glyph, for the window with nothing open.
pub fn brand_state(title: &str, detail: &str) -> Div {
    centered_high(empty_state_body(brand_mark(theme::BRAND_MARK), title, detail))
}

fn empty_state_body(icon: impl IntoElement, title: &str, detail: &str) -> Div {
    // Full width of the region, children centred: a shrink-wrapped title with only
    // `text_center` can drift to the right after a resize (GPUI keeps a stale text
    // width). Cap both lines the same way the mockup does (`max-width: 320px`).
    div()
        .w_full()
        .flex_none()
        .px(px(theme::PANE_PAD))
        .flex()
        .flex_col()
        .items_center()
        .child(icon)
        .child(
            spoken(gpui::Role::Heading, title.to_owned())
                .mt(px(12.))
                .w_full()
                .max_w(px(320.))
                .text_align(gpui::TextAlign::Center)
                .type_title()
                .text_color(theme::text())
                .child(title.to_owned()),
        )
        .when(!detail.is_empty(), |body| {
            body.child(
                spoken(gpui::Role::Label, detail.to_owned())
                    .mt(px(4.))
                    .w_full()
                    .max_w(px(320.))
                    .text_align(gpui::TextAlign::Center)
                    .type_ui()
                    .text_color(theme::text_soft())
                    .child(crate::gui::shortcuts::label(detail)),
            )
        })
}

fn empty_state_column(icon: Svg, title: &str, detail: &str) -> Div {
    centered_high(empty_state_body(icon, title, detail))
}

/// Puts `content` a little above the middle: the free height splits 45 above to 55 below.
fn centered_high(content: Div) -> Div {
    let spacer = |grow: f32| {
        let mut spacer = div().w_full().flex_basis(px(0.)).min_h(px(0.));
        spacer.style().flex_grow = Some(grow);
        spacer
    };
    div()
        .size_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .items_center()
        .child(spacer(45.))
        .child(content)
        .child(spacer(55.))
}

/// The title inside a pane's 52 pt strip: 16/600, one line. See [`title_strip`].
pub fn pane_title(title: impl Into<SharedString>) -> Div {
    let title = title.into();
    div().flex_1().min_w_0().truncate().type_title().text_color(theme::text()).child(spoken(gpui::Role::Heading, title.clone()).min_w_0().truncate().child(title))
}

// Links, in words. A connected network says nothing; these are for the abnormal states.

pub fn link_word(link: Link) -> &'static str {
    match link {
        Link::Connected => "Connected",
        Link::Offline => "Reconnecting",
        Link::Expired => "Signed out",
        Link::SignedOut => "Not signed in",
    }
}

/// What to say of a session the network ended within a minute of the sign-in that made it
/// (`AccountStatus.ended_soon_after_sign_in`, #1121): what happened and no cause; then that
/// another sign-in at once usually ends the same way, and that each attempt looks to the network
/// like a stolen token, which is what the issue says of it. `which` names the session: "this
/// session", or the account's own where several are shown.
pub fn ended_soon_words(network: &str, which: &str) -> String {
    format!("{network} ended {which} within a minute of the sign-in. Signing in again at once usually ends the same way, and each attempt looks to {network} like a stolen token.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Key;

    fn row(kind: ConversationKind, unread: u32, mentions: u32, muted: bool) -> Conversation {
        let key = Key { network: Network::Telegram, account: "me".into(), id: "c".into() };
        Conversation { unread, mentions, muted, ..Conversation::new(key, kind, "Fernhill") }
    }

    #[test]
    fn a_mention_is_the_pill_wherever_it_is_and_messages_to_me_are_a_count() {
        use BadgeLook::*;
        // The group of the UAT finding: unread 7, two of them name me. Mentions win.
        assert_eq!(badge_look(&row(ConversationKind::Group, 7, 2, false)), Mention(2));
        assert_eq!(badge_look(&row(ConversationKind::Group, 7, 0, false)), Count(7));
        assert_eq!(badge_look(&row(ConversationKind::Direct, 3, 0, false)), Count(3));
        assert_eq!(badge_look(&row(ConversationKind::Direct, 3, 3, false)), Count(3));
        assert_eq!(badge_look(&row(ConversationKind::Channel, 5, 0, false)), Dot);
        assert_eq!(badge_look(&row(ConversationKind::Channel, 5, 1, false)), Mention(1));
        // Muted on Telegram: the count draws quiet (`03` §4), a mention keeps the same pill.
        assert_eq!(badge_look(&row(ConversationKind::Group, 7, 0, true)), Quiet(7));
        assert_eq!(badge_look(&row(ConversationKind::Direct, 3, 0, true)), Quiet(3));
        assert_eq!(badge_look(&row(ConversationKind::Channel, 5, 0, true)), Quiet(5));
        assert_eq!(badge_look(&row(ConversationKind::Group, 7, 1, true)), Mention(1));
        assert_eq!(badge_look(&row(ConversationKind::Direct, 3, 1, true)), Mention(1));
        assert_eq!(badge_look(&row(ConversationKind::Channel, 0, 0, false)), None);
        // Elsewhere a muted row stays blank until it names me (D7, R8).
        let elsewhere = |kind, unread: u32, mentions: u32, muted: bool| {
            let key = Key { network: Network::Discord, account: "me".into(), id: "c".into() };
            Conversation { unread, mentions, muted, ..Conversation::new(key, kind, "Fernhill") }
        };
        assert_eq!(badge_look(&elsewhere(ConversationKind::Group, 7, 0, true)), None);
        assert_eq!(badge_look(&elsewhere(ConversationKind::Channel, 5, 1, true)), Mention(1));
    }

    #[test]
    fn a_muted_telegram_row_draws_the_bell_off_and_the_other_networks_stay_dim_only() {
        // `03` §4: the bell-off is always on a muted Telegram row, count or not.
        assert_eq!(mute_mark(&row(ConversationKind::Group, 7, 0, true)), Some("icons/bell-off.svg"));
        assert_eq!(mute_mark(&row(ConversationKind::Direct, 0, 0, true)), Some("icons/bell-off.svg"));
        assert_eq!(mute_mark(&row(ConversationKind::Channel, 5, 1, true)), Some("icons/bell-off.svg"));
        assert_eq!(mute_mark(&row(ConversationKind::Group, 7, 0, false)), None);
        // Discord keeps its rows dim only; the bell lives on hover and in the menu (`01` §2, D7).
        let elsewhere = |kind, unread: u32, mentions: u32, muted: bool| {
            let key = Key { network: Network::Discord, account: "me".into(), id: "c".into() };
            Conversation { unread, mentions, muted, ..Conversation::new(key, kind, "Fernhill") }
        };
        assert_eq!(mute_mark(&elsewhere(ConversationKind::Group, 7, 0, true)), None);
    }

    #[test]
    fn waiting_join_requests_are_a_rows_number_and_draw_quiet_on_a_muted_row() {
        use BadgeLook::*;
        let waiting = |kind, unread: u32, muted: bool, pending: u32| Conversation { pending_requests: pending, ..row(kind, unread, 0, muted) };
        assert_eq!(badge_look(&waiting(ConversationKind::Channel, 0, false, 2)), Count(2));
        // Unread that is only a dot gives way to the requests' number.
        assert_eq!(badge_look(&waiting(ConversationKind::Channel, 5, false, 1)), Count(1));
        // Muted on Telegram they draw as the muted count does, in place of the unread.
        assert_eq!(badge_look(&waiting(ConversationKind::Channel, 0, true, 1)), Quiet(1));
        assert_eq!(badge_look(&waiting(ConversationKind::Channel, 5, true, 0)), Quiet(5));
        assert_eq!(badge_look(&waiting(ConversationKind::Channel, 0, false, 0)), None);
    }

    #[test]
    fn list_row_inner_left_aligns_column_content_instead_of_centering_it() {
        let mut col = list_row_inner(div().flex().flex_col(), false);
        assert_eq!(col.style().align_items, Some(gpui::AlignItems::FlexStart));
        assert_eq!(col.style().justify_content, Some(gpui::JustifyContent::Center));

        let mut row = list_row_inner(div().flex(), false);
        assert_eq!(row.style().align_items, Some(gpui::AlignItems::Center));
    }
}

/// Hover fill must notify on enter/leave (`docs/product/polish/07-panes-selection.md` R18).
/// GPUI only tracks that when the hovered element is stateful.
#[cfg(all(test, feature = "gui-shot"))]
mod list_row_hover_tests {
    use super::*;
    use gpui::{point, Context, Render, TestApp, Window};
    use std::cell::Cell;
    use std::rc::Rc;

    struct Rows {
        paints: Rc<Cell<usize>>,
    }

    impl Render for Rows {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.paints.set(self.paints.get() + 1);
            let height = theme::row_height(theme::ROW_TWO);
            div()
                .w(px(280.))
                .h(px(160.))
                .bg(theme::sidebar())
                .child(list_row("a", height, false, false, div().child("Alpha")))
                .child(list_row("b", height, false, false, div().child("Beta")))
        }
    }

    #[test]
    fn list_row_hover_notifies_so_the_fill_keeps_up_with_the_pointer() {
        let paints = Rc::new(Cell::new(0));
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| Rows { paints: paints.clone() });
        window.draw();
        let after_draw = paints.get();
        assert!(after_draw >= 1);

        let height = theme::row_height(theme::ROW_TWO);
        let x = px(40.);
        window.simulate_mouse_move(point(x, px(height / 2.)));
        assert!(
            paints.get() > after_draw,
            "entering a list row must notify so the hover fill paints this frame"
        );

        let mid = paints.get();
        window.simulate_mouse_move(point(x, px(height + height / 2.)));
        assert!(
            paints.get() > mid,
            "moving to the next row must notify so the previous hover clears"
        );
    }
}
