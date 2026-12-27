//! The two-line conversation row (`design/polish/01-system.md` §2, `04-unified.md` §2): the one
//! row the Inbox, the Discord DMs and the Telegram and Teams chat lists share. Avatar 32, line
//! one the name, its context and the time, line two what happened last and one badge.

use super::row_id;
use crate::gui::components::{badge_look, glyph, list_row, mute_mark, pair_or, row_badge, row_tone, tint_from, tint_of, topic_fill, Avatar, Shape};
use crate::gui::layout::Menu;
use crate::gui::people::presence;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use crate::gui::time;
use crate::view::now;
use gpui::{div, prelude::*, px, Context, Div, MouseButton, Rgba, SharedString, Stateful};
use palette::IntoColor;
use protocol::{Badge, Conversation, ConversationKind, Key, Mark, Network, Receipt, Special};
use std::rc::Rc;

/// Leave the title and time intact before adding a separator and at least six letters of context.
fn context_fits(available: f32, title_chars: usize, stamp_chars: usize, scale: f32) -> bool {
    let fixed_text = stamp_chars as f32 * 6.5 + title_chars.min(24) as f32 * 7.6;
    available > (fixed_text + 6. * 7. + 14.) * scale
}

/// How a list draws its two-line rows.
#[derive(Clone, Copy, Default)]
pub struct Look {
    /// The list mixes networks and two or more are signed in: a monochrome mark leads the name.
    pub mark: bool,
    /// Say the Space after the name (` · Harbor Labs`).
    pub context: bool,
    /// The time column is drawn at rest (Discord's DM list shows it only on hover).
    pub time: bool,
    /// A DM's line two says what the person is doing before what they said (Discord).
    pub status: bool,
    /// The network's own pins are said on the row (Telegram's home).
    pub pin: bool,
    /// A call is up in it, with this many people, said after the name (a Tiny server's Messages
    /// on a phone). The caller knows: a row's own occupants leave out a call I am in.
    pub live: Option<u32>,
    /// Their presence as the caller knows it, for a face the people hub says nothing about.
    pub presence: Option<protocol::Presence>,
}

/// The time on a row, in the one date table (`polish/01-system.md` §2): the clock today, then
/// "Yesterday", the short weekday ("Mon") this week, "Oct 2" this year, else the short date.
pub fn row_time(now: i64, at: i64) -> String {
    if at <= 0 {
        return String::new();
    }
    time::stamp(now, at)
}

/// Shown instead of a message preview until this session passes the age gate.
pub(in crate::gui) const AGE_GATE_LINE: &str = "Age-restricted channel";

/// Sidebar text occupies one visual line, even when a message or draft has paragraphs.
pub(in crate::gui) fn one_line(text: &str) -> std::borrow::Cow<'_, str> {
    if text.chars().any(|c| c.is_whitespace() && c != ' ') {
        std::borrow::Cow::Owned(text.split_whitespace().collect::<Vec<_>>().join(" "))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Where a preview names me, as `@name`. Looking a name up reads a person from the hub, and a
/// preview that names nobody never needs one.
fn names_me(preview: &str, names: impl Iterator<Item = String>) -> Option<std::ops::Range<usize>> {
    if !preview.contains('@') {
        return None;
    }
    names.filter(|name| !name.is_empty()).find_map(|name| {
        preview.match_indices('@').map(|(at, _)| at..at + 1 + name.len()).find(|span| {
            preview.get(span.start + 1..span.end) == Some(name.as_str()) && !preview[span.end..].starts_with(|c: char| c.is_alphanumeric())
        })
    })
}

/// A conversation's name as a list writes it: a channel's with its hash.
pub(super) fn row_title(c: &Conversation) -> String {
    let hashed = matches!(c.kind, ConversationKind::Channel | ConversationKind::Announcement | ConversationKind::Voice | ConversationKind::Forum)
        && !matches!(c.key.network, Network::Telegram | Network::Teams);
    if hashed { format!("#{}", c.title.trim_start_matches('#')) } else { c.title.clone() }
}

/// The words a stored preview uses for an attachment, and the glyph that goes before them.
pub fn attachment_glyph(preview: &str) -> Option<&'static str> {
    let words = preview.trim();
    let counted = |one: &str, many: &str| {
        words == one || words.split_once(' ').is_some_and(|(n, rest)| rest == many && n.parse::<u32>().is_ok())
    };
    if counted("Photo", "photos") || counted("GIF", "GIFs") {
        Some("icons/image.svg")
    } else if counted("Video", "videos") {
        Some("icons/video.svg")
    } else if words == "Voice message" {
        Some("icons/mic.svg")
    } else if words == "Sticker" {
        Some("icons/smile.svg")
    } else if counted("File", "files") {
        Some("icons/paperclip.svg")
    } else {
        None
    }
}

/// `Sender: ` before a group's or channel's preview, by first name; `You: ` for mine.
pub fn sender(c: &Conversation) -> Option<String> {
    if c.preview_mine {
        return Some("You".to_owned());
    }
    let group = !matches!(c.kind, ConversationKind::Direct) && !matches!(c.kind, ConversationKind::Announcement);
    let from = c.preview_from.split_whitespace().next().unwrap_or_default();
    (group && !from.is_empty()).then(|| from.to_owned())
}

/// The tick that leads line two when my message is the newest (`polish/03-telegram-teams.md`):
/// a clock while it goes, one check once sent, two once delivered, two brighter once read. A
/// network that tells neither (Discord, Slack) stays at one check.
pub fn tick(receipt: Receipt) -> (&'static str, f32, Rgba) {
    match receipt {
        Receipt::Sending => ("icons/clock.svg", 12., theme::text_faint()),
        Receipt::Sent => ("icons/check.svg", 14., theme::text_faint()),
        Receipt::Delivered => ("icons/check-check.svg", 14., theme::text_faint()),
        Receipt::Read => ("icons/check-check.svg", 14., theme::text_soft()),
    }
}

/// The tag after a name: a bot or app, a guest, another organization, a warning.
pub fn tag(words: &'static str, danger: bool) -> Div {
    div()
        .flex_none()
        .h(px(16.))
        .px(px(4.))
        .rounded(px(theme::R_CHIP))
        .bg(if danger { theme::danger_soft() } else { theme::quiet_fill() })
        .flex()
        .items_center()
        .text_size(px(11.))
        .line_height(px(14.))
        .font_weight(if danger { theme::SEMIBOLD } else { theme::MEDIUM })
        .text_color(if danger { theme::danger() } else { theme::text_soft() })
        .child(words)
}

/// A network's monochrome mark in a mixed list (C5).
pub fn mark(network: Network, size: f32, color: Rgba) -> gpui::AnyElement {
    crate::gui::components::network_mark(network, size, color).into_any_element()
}

/// What follows a name, at most one thing (C4).
pub fn name_mark(c: &Conversation) -> Option<Div> {
    if c.key.network == Network::Telegram {
        if let Some(occ) = c.occupants.as_ref() {
            if occ.live || occ.total > 0 {
                return Some(
                    div()
                        .flex_none()
                        .h(px(16.))
                        .px(px(5.))
                        .rounded(px(theme::R_CHIP))
                        .bg(theme::accent_soft())
                        .flex()
                        .items_center()
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .font_weight(theme::SEMIBOLD)
                        .text_color(theme::accent_text())
                        .child("Live"),
                );
            }
            if occ.is_scheduled() {
                return Some(div().flex_none().child(glyph("icons/clock.svg", 13., theme::accent())));
            }
        }
    }
    match c.mark {
        Some(Mark::Scam) => Some(tag("Scam", true)),
        Some(Mark::Fake) => Some(tag("Fake", true)),
        // Lucide's `badge-check`, so it never reads as the sent tick.
        Some(Mark::Verified) => Some(div().flex_none().child(glyph("icons/badge-check.svg", 14., theme::text_soft()))),
        Some(Mark::Guest) => Some(tag("Guest", false)),
        Some(Mark::External) => Some(tag("External", false)),
        Some(Mark::Deactivated) => Some(tag("Deactivated", false)),
        None if c.bot => Some(tag(if c.key.network == Network::Telegram { "bot" } else { "App" }, false)),
        None if c.kind == ConversationKind::Forum && c.key.network == Network::Telegram => {
            Some(div().flex_none().child(glyph("icons/messages-square.svg", 14., theme::text_faint())))
        }
        None => None,
    }
}

impl Shell {
    /// Whether rows in a list that mixes networks carry the network's mark (C5).
    pub(in crate::gui) fn marks_shown(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| snapshot.signed_in().len() >= 2)
    }

    /// Where a conversation's preview names me. The current account is tried first. A workspace
    /// can be named for the workspace itself, so only Discord and Telegram fall back to their
    /// account names.
    fn mention_in(&self, c: &Conversation, preview: &str) -> Option<std::ops::Range<usize>> {
        let snapshot = self.snapshot.as_ref()?;
        let hub = self.people_state.hub();
        let current = |a: &protocol::AccountStatus| a.key.network == c.key.network && a.key.account == c.key.account;
        let ordered = snapshot.accounts.iter().filter(|a| current(a)).chain(snapshot.accounts.iter().filter(|a| !current(a)));
        let names = ordered.filter_map(|account| {
            let me = Key::new(&account.key, account.me.clone());
            hub.person(&me).map(|person| person.name)
                .or_else(|| matches!(account.key.network, Network::Discord | Network::Telegram).then(|| account.name.clone()))
        });
        // A first name alone is me only where the network says I was named.
        let first = |name: String| {
            let short = name.split_whitespace().next().filter(|short| c.mentions > 0 && *short != name).map(str::to_owned);
            [Some(name), short].into_iter().flatten()
        };
        names_me(preview, names.flat_map(first))
    }

    /// The picture of a conversation: a person round with their presence, a group as two of its
    /// people, a channel as its Space's icon, a Telegram place as a rounded square.
    /// The dot on a direct conversation's face. `None` for a bot, a special conversation or
    /// nothing known, where there is none.
    pub(in crate::gui) fn presence_dot(&self, c: &Conversation) -> Option<presence::Shape> {
        if c.kind != ConversationKind::Direct || c.bot || c.special != Special::None {
            return None;
        }
        let peer = c.peer.as_ref()?;
        let person = Key { id: peer.clone(), ..c.key.clone() };
        let presence = self.presence_of(&person);
        if self.in_call(&person) {
            Some(presence::Shape::InCall)
        } else if c.key.network == Network::Telegram && presence != protocol::Presence::Online {
            // Telegram's "last seen" is words, never a dot (`03` §2).
            None
        } else {
            presence::Shape::of(presence)
        }
    }

    /// What the dot means, for its tooltip.
    pub(in crate::gui) fn presence_words(&self, c: &Conversation) -> Option<&'static str> {
        self.presence_dot(c)?;
        self.peer_line(&c.key).map(|line| line.word).filter(|word| !word.is_empty())
    }

    pub(in crate::gui) fn conversation_avatar(&self, c: &Conversation, size: f32, surface: Rgba, cx: &mut Context<Self>) -> Div {
        self.conversation_avatar_with_ring(c, size, surface, &presence::Ring::on(surface), cx)
    }

    pub(super) fn conversation_avatar_with_ring(&self, c: &Conversation, size: f32, surface: Rgba, ring: &presence::Ring, cx: &mut Context<Self>) -> Div {
        let picture = self.conversation_face(c, cx);
        match c.special {
            // My own notes: Telegram's Saved Messages is its bookmark; Teams' Notes and Slack's
            // DM to myself are my picture, the bookmark until it lands.
            Special::Saved => {
                let mine = (c.key.network != Network::Telegram).then(|| self.own_avatar(&c.key.account())).flatten();
                return match mine {
                    Some(path) => Avatar::new(&c.key, &c.title, size).image_at(Some(path)).build(),
                    None => Avatar::channel("icons/bookmark.svg", size).shape(Shape::Person).build(),
                };
            }
            Special::Service if picture.is_none() => {
                return div().size(px(size)).flex_none().flex().items_center().justify_center().child(crate::gui::components::network_icon(c.key.network, size));
            }
            _ => {}
        }
        match c.kind {
            ConversationKind::Direct => {
                let avatar = Avatar::new(&c.key, &c.title, size).image_at(picture).shape(if c.bot && c.key.network != Network::Telegram { Shape::Place } else { Shape::Person }).build();
                if c.bot || c.special != Special::None {
                    return avatar;
                }
                avatar.children(self.presence_dot(c).and_then(|shape| presence::dot(shape, size, ring)))
            }
            // One look per group at every size: its picture, else two of its people when its
            // title names them, else its two letters (`components::pair`).
            ConversationKind::Group if c.meeting && picture.is_none() => Avatar::channel("icons/calendar.svg", size).build(),
            ConversationKind::Group => {
                let shape = if c.key.network == Network::Telegram { Shape::Place } else { Shape::Person };
                match picture {
                    Some(path) => Avatar::new(&c.key, &c.title, size).shape(shape).image_at(Some(path)).build(),
                    None => pair_or(&c.key, &c.title, &c.title, size, surface, shape),
                }
            }
            // A Slack channel keeps its hash or lock. The workspace photo stays on the workspace.
            kind if picture.is_none() && c.key.network == Network::Slack => {
                let glyph = if c.mark == Some(Mark::External) { "icons/building-2.svg" } else { super::kind_glyph(kind, c.private, c.call) };
                Avatar::channel(glyph, size).build()
            }
            kind if picture.is_none() => match c.space.as_ref().and_then(|id| self.spaces.iter().find(|s| s.key.id == *id && s.key.account == c.key.account)) {
                // A channel is drawn as where it is: its Space's icon.
                Some(space) => {
                    let icon = self.media_path(&space.key, space.icon.as_ref());
                    Avatar::new(&space.key, &space.name, size).shape(Shape::Place).image_at(icon).build()
                }
                None if c.key.network == Network::Telegram => {
                    // A topic's own tile: the color Telegram packs in `icon_color`, exactly
                    // the one its own list paints, else the palette's hue for that row.
                    // The official tile carries the title's FIRST non-emoji letter alone,
                    // not a pair of initials.
                    match topic_fill(c.topic_icon) {
                        Some(color) => Avatar::new(&c.key, &c.title, size).shape(Shape::Place).fill(color).letters(1).build(),
                        None => Avatar::new(&c.key, &c.title, size).tint(tint_from(&c.title, c.topic_icon)).shape(Shape::Place).build(),
                    }
                }
                None => Avatar::channel(super::kind_glyph(kind, c.private, c.call), size).build(),
            },
            _ => Avatar::new(&c.key, &c.title, size).shape(Shape::Place).image_at(picture).build(),
        }
    }

    /// Line two, first match wins: not sent, typing, a draft when nothing is unread, then the
    /// preview with its sender and my ticks.
    pub(in crate::gui) fn line_two(&self, c: &Conversation, look: Look, color: Rgba) -> Div {
        let line = div().flex_1().min_w_0().h(theme::line(16.)).overflow_hidden().flex().items_center().gap(px(4.)).type_small();
        // A4 off: no words of any message, for screen sharing. Typing and Not sent still say so.
        let previews = crate::gui::app::prefs::choices().previews;
        if self.send_failed_in(&c.key) {
            let hidden = self.age_gated(c);
            let has_preview = previews && !hidden && !c.preview.trim().is_empty();
            return line
                .child(glyph("icons/circle-alert.svg", 12., theme::danger()))
                .child(div().flex_none().text_color(theme::danger()).child("Not sent"))
                .when(has_preview, |line| line.child(div().min_w_0().truncate().text_color(theme::text_faint()).child(format!("· {}", one_line(&c.preview)))));
        }
        let typing = self.slots.typing.and_then(|typing| typing(self, &c.key));
        if let Some(words) = typing {
            let typing_color = if c.muted { color } else { theme::accent_text() };
            return line.child(div().min_w_0().truncate().text_color(typing_color).child(one_line(&words).into_owned()));
        }
        if !previews {
            return line;
        }
        // A muted row is one grey throughout (C7): `color` is already its faint.
        let quiet = |lit: Rgba| if c.muted { color } else { lit };
        if look.status {
            if let Some(doing) = self.doing(c, c.muted.then_some(color)) {
                return doing;
            }
        }
        let draft = self.draft_of(c);
        if !draft.is_empty() && c.badge() == Badge::None {
            return line
                .child(glyph("icons/pencil.svg", 12., quiet(theme::text_faint())))
                .child(div().flex_none().text_color(quiet(theme::text())).font_weight(if c.muted { theme::REGULAR } else { theme::MEDIUM }).child("Draft:"))
                .child(div().min_w_0().truncate().text_color(quiet(theme::text_soft())).child(one_line(draft).into_owned()));
        }
        if self.age_gated(c) {
            return line.text_color(color).child(AGE_GATE_LINE);
        }
        let preview = c.preview.as_str();
        if preview.starts_with("Missed call") {
            let tone = quiet(theme::danger());
            return line
                .child(glyph("icons/phone-missed.svg", 12., tone))
                .child(div().min_w_0().truncate().text_color(tone).child("Missed call"));
        }
        self.said_line(line, c, color)
    }

    /// The newest message on `line`: who spoke, in the color they have everywhere, then the words,
    /// with a mention of me lit. My own shows its ticks where the network has them.
    pub(in crate::gui) fn said_line(&self, line: Div, c: &Conversation, color: Rgba) -> Div {
        let quiet = |lit: Rgba| if c.muted { color } else { lit };
        let preview = c.preview.as_str();
        let ticks = c.receipt().filter(|_| matches!(c.kind, ConversationKind::Direct | ConversationKind::Group) && c.special == Special::None).map(|receipt| {
            let (icon, size, color) = tick(receipt);
            glyph(icon, size, quiet(color))
        });
        // My own ticks already say it was me.
        let who = sender(c).filter(|_| ticks.is_none()).map(|name| {
            let ink = if c.preview_mine { color } else { quiet(theme::person_ink(tint_of(&c.preview_from))) };
            div().flex_none().font_weight(if c.preview_mine { theme::REGULAR } else { theme::SEMIBOLD }).text_color(ink).child(if c.preview_mine { format!("{name}:") } else { name })
        });
        let attached = attachment_glyph(preview).map(|icon| glyph(icon, 12., quiet(theme::text_faint())));
        let words = one_line(preview);
        let me = self.mention_in(c, &words).filter(|_| !c.muted).map(|span| {
            (span, gpui::HighlightStyle { color: Some(theme::accent_text().into_color()), font_weight: Some(theme::SEMIBOLD), ..Default::default() })
        });
        let words = gpui::StyledText::new(gpui::SharedString::from(words.into_owned())).with_highlights(me);
        line.text_color(color)
            .children(ticks)
            .children(who)
            .children(attached)
            .child(div().min_w_0().truncate().child(words))
    }

    /// What the other side of a DM is doing, for a home that shows it over the last message:
    /// in a call, then an activity, then their status. `muted` is the one color of a muted row.
    fn doing(&self, c: &Conversation, muted: Option<Rgba>) -> Option<Div> {
        let peer = Key { id: c.peer.clone()?, ..c.key.clone() };
        let line = |color: Rgba| div().flex_1().min_w_0().h(theme::line(16.)).overflow_hidden().flex().items_center().gap(px(4.)).type_small().text_color(muted.unwrap_or(color));
        let glyph = |icon: &'static str, size: f32, color: Rgba| glyph(icon, size, muted.unwrap_or(color));
        let person = self.people_state.hub().person(&peer);
        let voice = person.as_ref().and_then(|p| p.activity.as_ref()).filter(|a| a.kind == protocol::ActivityKind::InVoice && !a.name.is_empty());
        if let Some(voice) = voice {
            return Some(line(theme::accent_text()).child(glyph("icons/volume-2.svg", 12., theme::accent_text())).child(div().min_w_0().truncate().child(format!("In {}", one_line(&voice.name)))));
        }
        if self.in_call(&peer) {
            return Some(line(theme::accent_text()).child(glyph("icons/phone.svg", 12., theme::accent_text())).child("In a call"));
        }
        let person = person?;
        if let Some(activity) = &person.activity {
            use protocol::ActivityKind::*;
            let verb = match activity.kind {
                Playing => "Playing",
                Listening => "Listening to",
                Watching => "Watching",
                Streaming => "Streaming",
                Competing => "Competing in",
                InVoice | InCall => "In",
                Huddle => "In a huddle",
                InMeeting => "In a meeting",
                Presenting => "Presenting",
            };
            let words = if activity.name.is_empty() { verb.to_owned() } else { format!("{verb} {}", activity.name) };
            return Some(line(theme::text_soft()).child(div().min_w_0().truncate().child(one_line(&words).into_owned())));
        }
        let status = self.people_state.hub().status_of(&peer);
        let status = if status.is_empty() { person.status.clone() } else { status };
        (!status.is_empty() || !person.emoji.is_empty()).then(|| {
            line(theme::text_soft()).child(div().min_w_0().truncate().child(one_line(&presence::status_words(&person.emoji, &status)).into_owned()))
        })
    }

    /// One two-line row. `context` is the faint words after the name; `trailing` replaces the
    /// badge (a Join button, a close on hover).
    pub(in crate::gui) fn chat_row(&self, id: &'static str, c: &Rc<Conversation>, look: Look, focused: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let selected = self.open.as_ref() == Some(&c.key);
        let tone = row_tone(c, selected, false);
        let surface = theme::row_surface(selected);
        let several = self.snapshot.as_ref().is_some_and(|snapshot| snapshot.accounts_of(c.key.network) > 1);
        let place = (look.context && (!c.kind.is_direct() || several) && !c.space_title.is_empty()).then(|| c.space_title.clone()).unwrap_or_default();
        let labeled = if c.key.network == Network::Discord && several {
            let account_name = self.snapshot.as_ref().and_then(|snapshot| snapshot.account(&c.key.account()))
                .map(|account| account.name.as_str()).unwrap_or_default();
            super::switcher::discord_context(&place, account_name, several)
        } else {
            place
        };
        let context = (!labeled.is_empty()).then_some(labeled);
        let stamp = if look.time { row_time(now(), c.updated) } else { String::new() };
        let faint = if selected { theme::text_soft() } else { theme::text_faint() };
        let title = row_title(c);
        // The Space gives way first and goes when fewer than six letters of it would show (C11).
        let avatar_size = theme::row_avatar();
        let badge = look.live.map(crate::gui::tiny::members::live_pill).or_else(|| name_mark(c));
        let mark_w = if badge.is_some() { 56. } else { 0. };
        let pin_w = if look.pin && c.pin.is_some() { 18. } else { 0. };
        let scale = f32::from(theme::sized(13.)) / 13.;
        let room = self.sidebar_state.width.get() - crate::gui::components::scroll::gutter()
            - 2. * theme::INSET - 16. - avatar_size - 10. - 12.
            - if look.mark { 20. } else { 0. }
            - pin_w
            - mark_w;
        let context = context.filter(|_| context_fits(room, title.chars().count(), stamp.chars().count(), scale));
        let has_context = context.is_some();
        let title_el = div()
            .min_w_0()
            .when(has_context, |t| t.max_w(px(180.)))
            .truncate()
            .type_ui()
            .font_weight(tone.weight)
            .text_color(tone.title)
            .map(|name| match title.strip_prefix('#') {
                Some(rest) => {
                    let hash = gpui::HighlightStyle { color: Some(faint.into_color()), font_weight: Some(theme::REGULAR), ..Default::default() };
                    name.child(gpui::StyledText::new(gpui::SharedString::from(format!("#{}", one_line(rest)))).with_highlights([(0..1, hash)]))
                }
                None => name.child(one_line(&title).into_owned()),
            });
        // The network after the name: the eye goes down the names, which start on one line.
        let after = || {
            look.mark.then(|| mark(c.key.network, 14., faint)).into_iter()
                .chain((look.pin && c.pin.is_some()).then(|| glyph("icons/pin.svg", 12., faint).into_any_element()))
        };
        let stamp_id = gpui::SharedString::from(format!("{id}-stamp-{}/{}/{}", c.key.network.label(), c.key.account, c.key.id));
        let stamp_tip = crate::gui::time::tooltip(c.updated);
        let line_one = div()
            .h(theme::line(18.))
            .flex_none()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(6.))
            .map(|line| match context {
                Some(context) => line
                    .child(title_el)
                    .children(after())
                    .children(badge)
                    .child(div().flex_1().min_w_0().truncate().type_small().text_color(faint).child(one_line(&context).into_owned())),
                None => line.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(title_el)
                        .children(after())
                        .children(badge),
                ),
            })
            .when(!stamp.is_empty(), |line| {
                line.child(
                    div()
                        .id(stamp_id)
                        .flex_none()
                        .type_micro()
                        .font_weight(theme::REGULAR)
                        .text_color(tone.time)
                        .when(!crate::gui::phone::active(), |s| s.tooltip(crate::gui::components::tip(stamp_tip, None)))
                        .child(stamp),
                )
            });
        let badge = row_badge(c);
        let ring = presence::Ring::row(theme::sidebar(), selected, "list-row");
        let known = self.presence_dot(c).is_some();
        let dot = look.presence.filter(|_| !known).and_then(presence::Shape::of).and_then(|shape| presence::dot(shape, avatar_size, &ring));
        let content = div()
            .gap(px(12.))
            .child(self.conversation_avatar_with_ring(c, avatar_size, surface, &ring, cx).children(dot))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(line_one)
                    .child(
                        div().h(theme::line(16.)).flex_none().overflow_hidden().flex().items_center().gap(px(6.))
                            .child(self.line_two(c, look, tone.preview))
                            // The bell sits with the count it qualifies (`03` §4), faint as the row is.
                            .children(mute_mark(c).map(|icon| glyph(icon, 12., faint)))
                            .children(badge),
                    ),
            );
        let (picked, menu_row) = (c.clone(), c.clone());
        let accessible = c.clone();
        // Keep the target visible while the pointer moves into its menu, without changing selection.
        let menu_open = matches!(&self.layout_state.menu, Some(Menu::Row(row, _)) if row.key == c.key);
        let row = list_row(row_id(id, &c.key), theme::row_height(theme::ROW_TWO), selected || menu_open, focused, content)
            .role(gpui::Role::ListItem)
            .aria_label(conversation_label(c))
            .aria_selected(selected)
            .when(focused, |row| row.aria_active_descendant())
            .on_a11y_action(gpui::AccessibleAction::Click, {
                let shell = cx.weak_entity();
                move |_, _, cx| {
                    let _ = shell.update(cx, |this, cx| this.pick_row(&accessible, cx));
                }
            });
        let row = if crate::gui::phone::active() {
            let token = crate::gui::phone::token(&[id, picked.key.network.label(), &picked.key.account, &picked.key.id]);
            self.tap(row, token, Some(picked.clone()), move |this, _, cx| this.pick_row(&picked, cx), cx)
        } else {
            let open = picked.clone();
            row.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if crate::gui::conversation::modifier_click(event.click_count, event.modifiers) {
                        this.pop_out_conversation(open.key.clone(), cx);
                        return;
                    }
                    // The first press of that double-click must not open the row.
                    if !crate::gui::conversation::press_opens_row(crate::gui::conversation::modifier_held(event.modifiers)) {
                        return;
                    }
                    this.click_chat(&open, window, cx);
                }),
            )
        };
        let row = row.on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
            cx.stop_propagation();
            this.open_menu(Menu::Row(menu_row.clone(), event.position), cx);
        }));
        if crate::gui::phone::active() { self.swiped_row(id, row, c, cx) } else { row }
    }

    /// A row on a phone, swiped left: Mute and Mark as read are uncovered at its right edge, and
    /// a long swipe marks it read (or unread) by itself. Its long press has both.
    fn swiped_row(&self, id: &'static str, row: Stateful<Div>, c: &Rc<Conversation>, cx: &mut Context<Self>) -> Stateful<Div> {
        use crate::gui::phone::{swipe::{self, Kind, Release}, SwipedRow};
        let mute = mutes(c.key.network);
        let kind = Kind::Row { width: self.sidebar_state.width.get(), actions: 1 + u8::from(mute) };
        let held = SwipedRow(c.clone());
        let offset = self.phone_state.swipe.offset(&held, std::time::Instant::now(), crate::gui::app::reduce_motion());
        let tile = |id: &'static str, icon: &'static str, word: &'static str, says: &'static str, lit: bool| {
            let color = if lit { theme::on_accent() } else { theme::text() };
            div()
                .id(id)
                .role(gpui::Role::Button)
                .aria_label(says)
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .rounded(px(theme::R_CONTROL))
                .bg(if lit { theme::accent() } else { theme::selected() })
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(2.))
                .whitespace_nowrap()
                .type_micro()
                .text_color(color)
                .child(glyph(icon, 16., color))
                .child(word)
        };
        let actions = (offset < -theme::INSET).then(|| {
            let (read, muted) = (c.clone(), c.clone());
            let (icon, word, says) = if unread(c) { ("icons/check.svg", "Read", "Mark as read") } else { ("icons/mail.svg", "Unread", "Mark as unread") };
            let full = kind.release(offset) == Release::Act;
            div()
                .absolute()
                .top(px(1.))
                .bottom(px(1.))
                .right(px(theme::INSET))
                .w(px(-offset - theme::INSET))
                .flex()
                .gap(px(4.))
                // The next tap anywhere else only shuts the row.
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if this.phone_state.swipe.shut(std::time::Instant::now()) {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .children((mute && !full).then(|| {
                    let (icon, word) = if c.muted { ("icons/bell.svg", "Unmute") } else { ("icons/bell-off.svg", "Mute") };
                    tile("swipe-mute", icon, word, word, false).on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                        this.phone_state.swipe.shut(std::time::Instant::now());
                        let timed = this.snapshot.as_ref().and_then(|s| s.account(&muted.key.account())).is_some_and(|a| a.can.timed_mute);
                        if timed && !muted.muted {
                            this.open_mute(muted.clone(), event.position(), cx);
                        } else {
                            this.set_row_mute(muted.key.clone(), !muted.muted, cx);
                        }
                        cx.notify();
                    }))
                }))
                .child(tile("swipe-read", icon, word, says, true).on_click(cx.listener(move |this, _, _, cx| {
                    this.phone_state.swipe.shut(std::time::Instant::now());
                    this.toggle_row_read(&read, cx);
                    cx.notify();
                })))
        });
        div()
            .id(gpui::SharedString::from(format!("{id}-swipe-{}/{}/{}", c.key.network.label(), c.key.account, c.key.id)))
            .relative()
            .w_full()
            .overflow_hidden()
            .on_scroll_wheel(cx.listener(move |this, event, _, cx| {
                if this.phone_state.swipe.take(held.clone(), kind, swipe::sideways(event)) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(row.left(px(offset)))
            .children(actions)
    }

    pub(in crate::gui) fn toggle_row_read(&mut self, row: &Conversation, cx: &mut Context<Self>) {
        if unread(row) {
            self.mark_read(row.key.clone(), cx);
        } else {
            self.mark_conversation_unread(row.key.clone(), cx);
        }
    }

    /// A one-line action row (28): Friends, Message requests, Archive, Show n more, folds.
    pub(super) fn action_row(&self, id: impl Into<gpui::ElementId>, icon: Option<&'static str>, words: SharedString, lit: bool, trailing: Option<Div>, focused: bool) -> Stateful<Div> {
        let content = div()
            .gap(px(8.))
            .children(icon.map(|icon| div().size(px(20.)).flex_none().flex().items_center().justify_center().child(glyph(icon, 16., if lit { theme::text() } else { theme::text_soft() }))))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .type_ui()
                    .font_weight(if lit { theme::SEMIBOLD } else { theme::REGULAR })
                    .text_color(if lit { theme::text() } else { theme::text_soft() })
                    .child(words),
            )
            .children(trailing);
        list_row(id, theme::row_height(theme::ROW_ONE), false, focused, content)
    }
}

fn unread(row: &Conversation) -> bool {
    row.unread > 0 || row.mentions > 0
}

/// Whether a conversation of this network can be muted. Tiny keeps it on this device.
pub(in crate::gui) fn mutes(network: Network) -> bool {
    matches!(network, Network::Discord | Network::Slack | Network::Teams | Network::Telegram | Network::Tiny)
}

pub(super) fn conversation_label(conversation: &Conversation) -> String {
    let mut label = conversation.title.clone();
    match conversation.unread {
        0 => {}
        1 => label.push_str(", 1 unread message"),
        count => label.push_str(&format!(", {count} unread messages")),
    }
    match conversation.mentions {
        0 => {}
        1 => label.push_str(", 1 mention"),
        count => label.push_str(&format!(", {count} mentions")),
    }
    if conversation.muted {
        label.push_str(", muted");
    }
    // The Inbox mixes networks, and the row says which only with an icon.
    label.push_str(", ");
    label.push_str(conversation.key.network.label());
    label
}

#[test]
fn a_muted_conversation_still_announces_its_unread_count() {
    let key = Key { network: Network::Telegram, account: "me".into(), id: "c".into() };
    let mut room = Conversation::new(key, ConversationKind::Group, "Fernhill");
    room.muted = true;
    room.unread = 2;
    assert_eq!(conversation_label(&room), "Fernhill, 2 unread messages, muted, Telegram");
    room.unread = 1;
    room.mentions = 1;
    assert_eq!(conversation_label(&room), "Fernhill, 1 unread message, 1 mention, muted, Telegram");
}

/// The lab's telegram-mute-bell driver (`03` §4): a muted Telegram row draws the bell-off beside
/// its quiet count, always when muted, count or not, and a muted row of another network stays
/// dim only. These are the two reads `chat_row` draws its line two from.
pub(crate) fn prove_telegram_mute_bell() -> Result<(), &'static str> {
    let of = |network: Network, unread: u32| {
        let key = Key { network, account: "me".into(), id: "c".into() };
        let mut row = Conversation::new(key, ConversationKind::Group, "Fernhill");
        row.muted = true;
        row.unread = unread;
        row
    };
    let telegram = of(Network::Telegram, 3);
    if mute_mark(&telegram) != Some("icons/bell-off.svg") {
        return Err("a muted Telegram row draws no bell-off");
    }
    if badge_look(&telegram) != crate::gui::components::BadgeLook::Quiet(3) {
        return Err("a muted Telegram row's unread is not drawn quiet");
    }
    // Muted with nothing to read: the bell stays, the count slot collapses.
    if mute_mark(&of(Network::Telegram, 0)) != Some("icons/bell-off.svg") {
        return Err("a muted Telegram row with no unread still draws no bell-off");
    }
    let discord = of(Network::Discord, 7);
    if mute_mark(&discord).is_some() || badge_look(&discord) != crate::gui::components::BadgeLook::None {
        return Err("a muted row of another network is not dim only");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_yields_to_the_chat_name_and_time_at_large_text_sizes() {
        assert!(context_fits(185., 9, 3, 1.));
        assert!(!context_fits(185., 9, 3, 1.7));
        assert!(!context_fits(130., 9, 3, 1.));
    }

    #[test]
    fn multiline_previews_and_drafts_stay_on_one_sidebar_line() {
        for (text, expected) in [
            ("@everyone\n\nWe will be performing network upgrade…", "@everyone We will be performing network upgrade…"),
            ("UI Updates:\r\n+ RFQ builder now…", "UI Updates: + RFQ builder now…"),
            ("first\u{2028}second\u{2029}third", "first second third"),
            ("draft\titem\nnext", "draft item next"),
        ] {
            assert_eq!(one_line(text), expected);
        }
        assert!(matches!(one_line("You: Nice."), std::borrow::Cow::Borrowed(_)));
        assert_eq!(one_line("two  spaces"), "two  spaces");
    }

    #[test]
    fn a_preview_marks_where_it_names_me_and_looks_no_one_up_when_it_names_nobody() {
        let names = || ["", "Robin Vale", "Robin"].into_iter().map(str::to_owned);
        for text in ["", "Photo", "hello Robin", "Meeting tomorrow"] {
            assert_eq!(names_me(text, names().inspect(|_| panic!("unnecessary lookup"))), None);
        }
        let named = |text: &str| names_me(text, names()).map(|span| text[span].to_owned());
        assert_eq!(named("hi @Robin Vale, are you in?").as_deref(), Some("@Robin Vale"));
        assert_eq!(named("@other and @Robin").as_deref(), Some("@Robin"));
        assert_eq!(named("@Robinson hi"), None);
        assert_eq!(named("é@Ro"), None);
    }

    #[test]
    fn a_preview_names_its_attachment() {
        assert_eq!(attachment_glyph("2 photos"), Some("icons/image.svg"));
        assert_eq!(attachment_glyph("Photo"), Some("icons/image.svg"));
        assert_eq!(attachment_glyph("Voice message"), Some("icons/mic.svg"));
        assert_eq!(attachment_glyph("Photos of the trail"), None);
    }

    #[test]
    fn my_newest_message_leads_with_its_tick_on_every_network() {
        let mut c = crate::gui::sidebar::tests::row("d", ConversationKind::Direct);
        assert_eq!(c.receipt(), None);
        c.preview_mine = true;
        // Discord and Slack tell no more than sent: one check.
        assert_eq!(tick(c.receipt().unwrap()).0, "icons/check.svg");
        c.delivered = true;
        assert!(tick(c.receipt().unwrap()) == ("icons/check-check.svg", 14., theme::text_faint()));
        c.seen = true;
        assert!(tick(c.receipt().unwrap()) == ("icons/check-check.svg", 14., theme::text_soft()));
        c.sending = true;
        assert_eq!(tick(c.receipt().unwrap()).0, "icons/clock.svg");
    }

    #[test]
    fn a_group_says_who_spoke_by_first_name_and_mine_says_you() {
        let mut c = crate::gui::sidebar::tests::row("g", ConversationKind::Group);
        c.preview_from = "Dita Novak".into();
        assert_eq!(sender(&c).as_deref(), Some("Dita"));
        c.kind = ConversationKind::Direct;
        assert_eq!(sender(&c), None);
        c.preview_mine = true;
        assert_eq!(sender(&c).as_deref(), Some("You"));
    }
}
