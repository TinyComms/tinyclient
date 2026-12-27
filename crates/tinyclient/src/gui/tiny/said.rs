//! What happened on a server, in words that still know who and what they are about. The log's
//! sentences are written with `format!` as any other; a person, a role or a channel goes into one
//! as a mark ([`person`], [`role`], [`chat`], [`room`]), which [`bits`] takes apart again. So the
//! Home's activity and the audit log draw each the way the rest of the app does: a person in
//! their role's colour, a role in its own, and all of them open what they name.

use super::layer::Near;
use super::{look, model};
use super::settings::Page as SettingsPage;
use super::Page;
use crate::gui::components::glyph;
use crate::gui::phone;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use palette::IntoColor;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, ElementId, HighlightStyle, InteractiveText, Rgba, SharedString, StyledText, Window};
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

/// The sentence as said to `me`: "You timed out Jonas", "Halvard moved you to lounge", "Mara
/// changed your roles".
pub(super) fn to(me: &str, said: &str) -> String {
    let mut out = String::new();
    let mut owned = false;
    for bit in bits(said) {
        match bit {
            Bit::Name { what: What::Person, id, .. } if id == me && !me.is_empty() => {
                // Whether what follows is mine is known once it is read: the mark is closed there.
                owned = true;
                continue;
            }
            Bit::Words(words) if owned => {
                let (you, rest) = match words.strip_prefix("'s") {
                    Some(rest) => ("your", rest),
                    None => ("you", words.as_str()),
                };
                let begins = out.is_empty();
                push_me(&mut out, me, you);
                // "You changed your picture"; what someone typed, in quotes, stays as it is.
                out.push_str(&if begins && !rest.contains('“') { rest.replace(" their ", " your ") } else { rest.to_owned() });
            }
            Bit::Words(words) => out.push_str(&words),
            Bit::Name { what, id, name } => {
                if owned {
                    push_me(&mut out, me, "you");
                }
                out.push_str(&match what {
                    What::Person => person(&id, &name),
                    What::Role => role(&id, &name),
                    What::Chat => mark('c', &id, &name),
                    What::Room => room(&id, &name),
                });
            }
        }
        owned = false;
    }
    if owned {
        push_me(&mut out, me, "you");
    }
    out
}

fn push_me(out: &mut String, me: &str, word: &str) {
    let word = if out.is_empty() { format!("Y{}", &word[1..]) } else { word.to_owned() };
    out.push_str(&person(me, &word));
}

/// What a name is drawn in: a person in their role's colour and a role in its own, as the People
/// list has them, anything else in the page's own ink.
fn ink(page: &Page, what: What, id: &str, surface: Rgba) -> Rgba {
    match what {
        What::Person => look::ink(page, id, surface),
        What::Role => page.community.roles.iter().find(|role| role.id == id).and_then(|role| role.color.as_deref().and_then(model::hex)).map(|color| theme::role_color_on(color, surface, 4.5)),
        What::Chat | What::Room => None,
    }
    .unwrap_or_else(theme::text)
}

/// The sentence with each name in its own ink, what each name that opens something is of, and
/// where in the text it stands.
pub(super) fn styled(page: &Page, said: &str, surface: Rgba) -> (StyledText, Vec<(What, String)>, Vec<Range<usize>>) {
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
                    // Its dot never stands alone at a line's end.
                    text.push_str("●\u{A0}");
                }
                text.push_str(&name);
                let span = start..text.len();
                looks.push((span.clone(), HighlightStyle { color: Some(ink(page, what, &id, surface).into_color()), font_weight: Some(theme::SEMIBOLD), ..HighlightStyle::default() }));
                if opens(page, what, &id) {
                    links.push((what, id));
                    spans.push(span);
                }
            }
        }
    }
    (StyledText::new(SharedString::from(text)).with_highlights(looks), links, spans)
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
        self.tiny_said_in(div().min_w_0().whitespace_normal().type_ui().text_color(theme::text_soft()), id, page, said, surface, cx)
    }

    /// [`Shell::tiny_said`] in a `line` of the caller's: its size, its ink, and whether it wraps.
    pub(super) fn tiny_said_in(&self, line: Div, id: impl Into<ElementId>, page: &Page, said: &str, surface: Rgba, cx: &mut Context<Self>) -> AnyElement {
        let (styled, links, spans) = styled(page, said, surface);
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

/// What leads a row of the log: the face of who did it, and over it who it was done to. The act's
/// glyph alone where the server did it or nobody is named.
pub(super) fn lead(page: &Page, said: &str, (icon, tone): (&'static str, Rgba), surface: Rgba) -> Div {
    // Two of them are as wide as one face of the rows around, and end where it does.
    let box_size = theme::row_avatar();
    let face = (box_size * 0.7).round();
    let mut people: Vec<look::Face> = Vec::new();
    for bit in bits(said) {
        if let Bit::Name { what: What::Person, id, name } = bit {
            // The page knows my name where the sentence says "You".
            let name = page.community.member(&id).map_or(name, model::name_of);
            if people.len() < 2 && people.iter().all(|(key, ..)| key.id != id) {
                people.push((page.key(&id), name, page.picture(&id)));
            }
        }
    }
    let faces = if people.is_empty() {
        div().size(px(face)).rounded_full().bg(theme::hover()).flex().items_center().justify_center().child(glyph(icon, 14., tone))
    } else {
        look::faces(people.into_iter().map(|who| (who, false)), face, 2. * face - box_size, 2.5, surface)
    };
    div().w(px(box_size)).flex_none().flex().child(faces)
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
    fn a_sentence_about_me_is_said_to_me() {
        let says = |said: String| plain(&to("me", &said));
        assert_eq!(says(format!("{} timed out {}.", person("me", "Robin"), person("j", "Jonas"))), "You timed out Jonas.");
        assert_eq!(says(format!("{} moved {} to {}.", person("h", "Halvard"), person("me", "Robin"), room("r", "lounge"))), "Halvard moved you to lounge.");
        assert_eq!(says(format!("{} changed {}'s roles.", person("h", "Halvard"), person("me", "Robin"))), "Halvard changed your roles.");
        assert_eq!(says(format!("{} gave {} {}", person("h", "Halvard"), person("me", "Robin"), role("c", "Captain"))), "Halvard gave you Captain");
        assert_eq!(says(format!("{} changed their picture", person("me", "Robin"))), "You changed your picture");
        assert_eq!(says(format!("{} banned {}", person("h", "Halvard"), person("me", "Robin"))), "Halvard banned you");
        assert_eq!(says(format!("{} joined {}", person("j", "Jonas"), chat("c", "clips"))), "Jonas joined #clips");
    }

    #[test]
    fn a_name_cannot_pass_for_a_mark() {
        let sly = format!("Eve{SHUT}{OPEN}pm{NAME}Mara");
        let parts = bits(&person("e", &sly));
        assert_eq!(parts, [Bit::Name { what: What::Person, id: "e".into(), name: "EvepmMara".into() }]);
    }
}
