//! What happened on a server, in words that still know who and what they are about. The log's
//! sentences are written with `format!` as any other; a person, a role or a channel goes into one
//! as a mark ([`person`], [`role`], [`chat`], [`room`]), which [`bits`] takes apart again. So the
//! Home's activity and the audit log draw each the way the rest of the app does: a person in
//! their role's colour, a role in its own, and all of them open what they name.

use super::layer::Near;
use super::model;
use super::settings::Page as SettingsPage;
use super::Page;
use crate::gui::components::{glyph, Avatar};
use crate::gui::phone;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use palette::IntoColor;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, ElementId, HighlightStyle, InteractiveText, Rgba, SharedString, StyledText, Window};
use protocol::TinyCommunity;
use std::ops::Range;
use std::rc::Rc;

/// Private-use characters around a mark: its kind and id, then its name.
const OPEN: char = '\u{E000}';
const NAME: char = '\u{E001}';
const SHUT: char = '\u{E002}';

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum What {
    Person,
    Role,
    Chat,
    Room,
}

/// A piece of a sentence: plain words, or a name and what it names. The id is empty when the log
/// did not say it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Bit {
    Words(String),
    Name { what: What, id: String, name: String },
}

/// Text from a server, without the characters the marks are made of.
pub(super) fn clean(text: &str) -> String {
    text.chars().filter(|c| !matches!(*c, OPEN | NAME | SHUT)).collect()
}

fn mark(kind: char, id: &str, name: &str) -> String {
    format!("{OPEN}{kind}{}{NAME}{}{SHUT}", clean(id), clean(name))
}

pub(super) fn person(id: &str, name: &str) -> String {
    mark('p', id, name)
}

pub(super) fn role(id: &str, name: &str) -> String {
    mark('r', id, name)
}

/// A text channel, by its name without the hash.
pub(super) fn chat(id: &str, name: &str) -> String {
    mark('c', id, &format!("#{name}"))
}

/// A voice channel.
pub(super) fn room(id: &str, name: &str) -> String {
    mark('v', id, name)
}

pub(super) fn bits(said: &str) -> Vec<Bit> {
    let mut out = Vec::new();
    for (ix, part) in said.split(OPEN).enumerate() {
        // What stands before the first mark; every later part starts with one.
        let words = if ix == 0 {
            part
        } else {
            let Some((marked, words)) = part.split_once(SHUT) else { continue };
            let Some((head, name)) = marked.split_once(NAME) else { continue };
            let mut head = head.chars();
            let what = match head.next() {
                Some('p') => What::Person,
                Some('r') => What::Role,
                Some('c') => What::Chat,
                _ => What::Room,
            };
            out.push(Bit::Name { what, id: head.collect(), name: name.to_owned() });
            words
        };
        if !words.is_empty() {
            out.push(Bit::Words(words.to_owned()));
        }
    }
    out
}

/// The sentence as plain text.
pub(super) fn plain(said: &str) -> String {
    bits(said).into_iter().map(|bit| match bit { Bit::Words(words) => words, Bit::Name { name, .. } => name }).collect()
}

/// What a name is drawn in: a person in their role's colour and a role in its own, as the People
/// list has them, anything else in the page's own ink.
fn ink(community: &TinyCommunity, what: What, id: &str, surface: Rgba) -> Rgba {
    let color = match what {
        What::Person => community.member(id).and_then(|member| model::color_of(community, member)),
        What::Role => community.roles.iter().find(|role| role.id == id).and_then(|role| role.color.as_deref().and_then(model::hex)),
        What::Chat | What::Room => None,
    };
    color.map_or_else(theme::text, |color| theme::role_color_on(color, surface, 4.5))
}

/// Whether what is named is still here to be opened.
fn opens(page: &Page, what: What, id: &str) -> bool {
    match what {
        What::Person => page.community.member(id).is_some(),
        What::Role => page.community.roles.iter().any(|role| role.id == id) && SettingsPage::Roles.visible(page),
        What::Chat => page.community.channels.iter().any(|channel| channel.id == id),
        What::Room => page.community.rooms.iter().any(|room| room.id == id),
    }
}

impl Shell {
    /// The sentence, each name in its own ink and open to a click. On a phone the row it is in is
    /// the one target: a name is too small for a finger.
    pub(super) fn tiny_said(&self, id: impl Into<ElementId>, page: &Page, said: &str, surface: Rgba, cx: &mut Context<Self>) -> AnyElement {
        let mut text = String::new();
        let mut looks: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
        let mut links: Vec<(What, String)> = Vec::new();
        let mut spans: Vec<Range<usize>> = Vec::new();
        for bit in bits(said) {
            let start = text.len();
            match bit {
                Bit::Words(words) => text.push_str(&words),
                Bit::Name { what, id, name } => {
                    if what == What::Role {
                        // Its dot, as over its people in the drawer: a role beside a person of that role is not more of their name.
                        text.push_str("● ");
                    }
                    text.push_str(&name);
                    let span = start..text.len();
                    looks.push((span.clone(), HighlightStyle { color: Some(ink(page.community, what, &id, surface).into_color()), font_weight: Some(theme::MEDIUM), ..HighlightStyle::default() }));
                    if opens(page, what, &id) {
                        links.push((what, id));
                        spans.push(span);
                    }
                }
            }
        }
        let styled = StyledText::new(SharedString::from(text)).with_highlights(looks);
        let line = div().min_w_0().whitespace_normal().type_ui().text_color(theme::text_soft());
        if links.is_empty() || phone::active() {
            return line.child(styled).into_any_element();
        }
        let people: Rc<Vec<(Range<usize>, String)>> =
            Rc::new(spans.iter().cloned().zip(&links).filter(|(_, (what, _))| *what == What::Person).map(|(span, (_, id))| (span, id.clone())).collect());
        let open = cx.listener(move |this, ix: &usize, window, cx| {
            // The row under it goes somewhere of its own.
            cx.stop_propagation();
            let (what, id) = links[*ix].clone();
            this.tiny_open_named(what, id, window, cx);
        });
        let id = id.into();
        if people.is_empty() {
            return line.child(InteractiveText::new(id, styled).on_click(spans, move |ix, window, cx| open(&ix, window, cx))).into_any_element();
        }
        // Resting on a person's name shows their card; the text does not say when it is left.
        let shell = cx.entity().downgrade();
        let named = Rc::clone(&people);
        let text = InteractiveText::new(id.clone(), styled).on_click(spans, move |ix, window, cx| open(&ix, window, cx)).on_hover(move |ix, event, _, cx| {
            let over = ix.and_then(|ix| named.iter().find(|(span, _)| span.contains(&ix)));
            let near = Near::Name(event.position);
            let _ = shell.update(cx, |this, cx| {
                for (_, id) in named.iter().filter(|(_, id)| over.is_none_or(|(_, over)| over != id)) {
                    this.tiny_hover_card(id, false, near, cx);
                }
                if let Some((_, id)) = over {
                    this.tiny_hover_card(id, true, near, cx);
                }
            });
        });
        line.id(ElementId::NamedChild(std::sync::Arc::new(id), "line".into()))
            .on_hover(cx.listener(move |this, over: &bool, window, cx| {
                for (_, id) in people.iter().filter(|_| !*over) {
                    this.tiny_hover_card(id, false, Near::Name(window.mouse_position()), cx);
                }
            }))
            .child(text)
            .into_any_element()
    }

    fn tiny_open_named(&mut self, what: What, id: String, window: &mut Window, cx: &mut Context<Self>) {
        match what {
            What::Person => self.tiny_open_person(id, window, cx),
            What::Role => self.tiny_open_settings(SettingsPage::Roles, None, window, cx),
            What::Chat => {
                let Some(chat) = self.tiny_chats().into_iter().find(|chat| chat.key.id == id) else { return };
                self.tiny_leave_settings(cx);
                self.select(chat.key.clone(), &chat.title, cx);
            }
            What::Room => {
                self.tiny_leave_settings(cx);
                self.tiny_pick_channel(Some(id), cx);
            }
        }
    }

    /// From the audit log to a channel: Settings is over it, and nothing on that page is unsaved.
    fn tiny_leave_settings(&mut self, cx: &mut Context<Self>) {
        if self.tiny_state.settings.is_some() {
            self.tiny_close_settings(cx);
        }
    }
}

/// What leads a row of the log: the face of who did it with the act's glyph at its corner, or the
/// glyph alone where the server did it or nobody is named.
pub(super) fn lead(page: &Page, said: &str, (icon, tone): (&'static str, Rgba), surface: Rgba) -> Div {
    let size = theme::row_avatar();
    let Some(Bit::Name { what: What::Person, id, name }) = bits(said).into_iter().next() else {
        return div().size(px(size)).flex_none().rounded_full().bg(theme::hover()).flex().items_center().justify_center().child(glyph(icon, 16., tone));
    };
    div().relative().size(px(size)).flex_none().child(Avatar::new(&page.key(&id), &name, size).image_at(page.picture(&id)).build()).child(
        div()
            .absolute()
            .right(px(-5.))
            .bottom(px(-4.))
            .size(px(18.))
            .rounded_full()
            .bg(surface)
            .p(px(2.))
            .child(div().size_full().rounded_full().bg(theme::over(theme::hover(), surface)).flex().items_center().justify_center().child(glyph(icon, 9., tone))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sentence_comes_apart_into_its_names_and_reads_the_same() {
        let said = format!("{} gave {} {} in {}.", person("m", "Mara"), person("", "Leila"), role("r1", "Moderator"), chat("c1", "general"));
        assert_eq!(plain(&said), "Mara gave Leila Moderator in #general.");
        let parts = bits(&said);
        assert_eq!(parts[0], Bit::Name { what: What::Person, id: "m".into(), name: "Mara".into() });
        assert_eq!(parts[1], Bit::Words(" gave ".into()));
        assert_eq!(parts[2], Bit::Name { what: What::Person, id: String::new(), name: "Leila".into() });
        assert_eq!(parts.last(), Some(&Bit::Words(".".into())));
        assert_eq!(plain("The server was set up."), "The server was set up.");
    }

    #[test]
    fn a_name_cannot_pass_for_a_mark() {
        let sly = format!("Eve{SHUT}{OPEN}pm{NAME}Mara");
        let parts = bits(&person("e", &sly));
        assert_eq!(parts, [Bit::Name { what: What::Person, id: "e".into(), name: "EvepmMara".into() }]);
    }
}
