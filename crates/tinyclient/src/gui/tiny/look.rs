//! The few shapes a Tiny server's screens are drawn with, so its Home, its column, its People and
//! its phone page read as one place: faces over one another, a plain count, a raised button, a
//! quiet field, and the sizes a name and what stands beside it have.

use super::{model, Page};
use crate::gui::call::ringed;
use crate::gui::components::{badge_mention, glyph, Avatar, BadgeLook};
use crate::gui::phone::{self, tokens};
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, Div, FontWeight, Rgba, SharedString, Stateful, Styled};
use protocol::{Conversation, Key, Occupant, TinyMember};
use std::path::PathBuf;

/// Someone as a picture needs them: who, by which name, and their picture on disk.
pub(super) type Face = (Key, String, Option<PathBuf>);

/// Between a row's glyph and its name, in the channel list.
pub(super) const GAP: f32 = 9.;

/// The name a row is of.
pub(super) fn name<E: Styled>(el: E) -> E {
    el.text_size(theme::sized(14.)).line_height(theme::sized(19.)).font_weight(theme::SEMIBOLD)
}

/// What stands beside or under it: a time, a number, a reason.
pub(super) fn aside<E: Styled>(el: E) -> E {
    el.text_size(theme::sized(11.)).line_height(theme::sized(15.)).font_weight(theme::REGULAR)
}

/// A kind's glyph before a name.
pub(super) fn kind_size() -> f32 {
    if phone::active() { 18. } else { 16. }
}

/// Someone here, in their role's colour, as every list on this server has them. My own name is
/// never coloured: it is not someone to look for.
pub(super) fn ink(page: &Page, user_id: &str, surface: Rgba) -> Option<Rgba> {
    let member = page.community.member(user_id).filter(|_| user_id != page.me)?;
    model::color_of(page.community, member).map(|color| theme::role_color_on(color, surface, 4.5))
}

pub(super) fn face(page: &Page, member: &TinyMember) -> Face {
    (page.key(&member.user_id), model::name_of(member), page.picture(&member.user_id))
}

pub(super) fn avatar((key, name, picture): Face, size: f32) -> Div {
    Avatar::new(&key, &name, size).image_at(picture).build()
}

/// Someone in a group's call.
pub(super) fn occupant(page: &Page, one: &Occupant) -> Face {
    let picture = one.avatar.as_ref().and_then(|file| file.path.as_deref()).map(PathBuf::from);
    (one.person.clone(), one.name.clone(), picture.or_else(|| page.picture(&one.person.id)))
}

/// The people a group's picture can show: who is in its call, else the members its title lists.
pub(super) fn group_people(page: &Page, chat: &Conversation) -> Vec<Face> {
    let seated = chat.occupants.as_ref().map(|inside| inside.people.as_slice()).unwrap_or_default();
    if seated.len() > 1 {
        return seated.iter().map(|one| occupant(page, one)).collect();
    }
    let named = |name: &str| page.community.members.iter().find(|member| model::name_of(member) == name);
    chat.title.split(',').map(str::trim).filter_map(named).map(|member| face(page, member)).collect()
}

/// A group: two of its people over one another when they are known, else its two letters.
pub(super) fn group(page: &Page, chat: &Conversation, size: f32, surface: Rgba) -> Div {
    if let Some(path) = chat.avatar.as_ref().and_then(|file| file.path.as_deref()) {
        return Avatar::new(&chat.key, &chat.title, size).image_at(Some(path.into())).build();
    }
    let mut people = group_people(page, chat).into_iter();
    let (Some(back), Some(front)) = (people.next(), people.next()) else {
        return Avatar::new(&chat.key, &chat.title, size).letters(2).build();
    };
    let small = (size * 0.66).round();
    div().relative().size(px(size)).flex_none().child(avatar(back, small)).child(
        div().absolute().right(px(-2.)).bottom(px(-2.)).rounded_full().bg(surface).p(px(2.)).child(avatar(front, small)),
    )
}

/// Faces in a line, each over the one before and clear of it by a ring of the surface.
pub(super) fn faces(people: impl IntoIterator<Item = Face>, size: f32, over: f32, ring: f32, surface: Rgba) -> Div {
    div().flex_none().flex().items_center().children(people.into_iter().enumerate().map(|(ix, who)| {
        div()
            .relative()
            .size(px(size))
            .flex_none()
            .when(ix > 0, |face| face.ml(px(-over)))
            .child(div().absolute().top(px(-ring)).left(px(-ring)).size(px(size + 2. * ring)).rounded_full().bg(surface))
            .child(avatar(who, size))
    }))
}

/// Between two faces of a call.
pub(super) const CALLERS_GAP: f32 = 4.;

/// The people of a call, side by side: `true` beside a face is its speaking ring, and one face
/// over another would cut it.
pub(super) fn callers(people: impl IntoIterator<Item = (Face, bool)>, size: f32) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(CALLERS_GAP))
        .children(people.into_iter().map(|(who, talking)| ringed(avatar(who, size), size, talking)))
}

/// What is unread. A number for me is only a bold number; a mention is the one thing filled; a
/// channel with something new has a dot.
pub(super) fn badge(look: BadgeLook) -> Option<Div> {
    let count = |count: u32, color: Rgba| {
        aside(div().flex_none()).font_weight(FontWeight::BOLD).text_color(color).child(if count > 99 { "99+".to_owned() } else { count.to_string() })
    };
    match look {
        BadgeLook::None => None,
        BadgeLook::Mention(n) => Some(badge_mention(n)),
        BadgeLook::Count(n) => Some(count(n, theme::text())),
        BadgeLook::Quiet(n) => Some(count(n, theme::text_faint())),
        BadgeLook::Dot => Some(div().flex_none().size(px(9.)).rounded_full().bg(theme::unread())),
    }
}

/// A square button of one glyph, as tall as a raised button beside it: 44 for a thumb. `on` fills it.
pub(super) fn icon_button(id: &'static str, icon: &'static str, words: &'static str, on: bool) -> Stateful<Div> {
    let phone = phone::active();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(words)
        .flex_none()
        .size(if phone { px(tokens::TOUCH) } else { theme::sized(31.) })
        .rounded(px(theme::R_FLOAT))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tab_index(0)
        .when(on, |button| button.bg(theme::raised()))
        .map(|button| if phone { button } else { button.hover(|style| style.bg(theme::over(theme::hover(), theme::raised()))) })
        .active(|style| style.bg(theme::pressed()))
        .focus_visible(|style| style.shadow(theme::focus_ring()))
        .child(glyph(icon, if phone { 20. } else { 18. }, if on { theme::text() } else { theme::text_soft() }))
}

/// The box of a search field: a raised fill and no line around it until it is typed in.
pub(super) fn field(focused: bool) -> Div {
    div()
        .w_full()
        .h(if phone::active() { px(super::messages::field_height()) } else { theme::sized(31.) })
        .px(px(12.))
        .rounded(px(theme::R_FLOAT))
        .bg(theme::raised())
        .border_1()
        .border_color(if focused { theme::focus() } else if theme::is_high_contrast() { theme::border() } else { theme::raised() })
        .when(focused, |field| field.shadow(theme::field_halo()))
        .flex()
        .items_center()
        .gap(px(8.))
        .type_ui()
        .child(glyph("icons/search.svg", 16., theme::text_faint()))
}

/// A list's section: its name, then how many, on the list's own text edge.
pub(super) fn head(label: impl Into<SharedString>, count: Option<usize>, color: Option<Rgba>) -> Div {
    let label: SharedString = label.into();
    aside(div().flex_1().min_w_0())
        .flex()
        .items_center()
        .gap(px(7.))
        .text_color(theme::text_faint())
        .children(color.map(|color| div().flex_none().size(px(8.)).rounded_full().bg(color)))
        .child(
            crate::gui::components::spoken(gpui::Role::Heading, label.clone())
                .min_w_0()
                .truncate()
                .font_weight(theme::SEMIBOLD)
                .when_some(color, |label, color| label.text_color(color))
                .child(label),
        )
        .children(count.map(|count| div().flex_none().child(count.to_string())))
}
