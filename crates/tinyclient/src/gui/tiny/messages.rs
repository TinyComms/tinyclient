//! A Tiny server's people on a phone (`docs/design/10-tiny-server.md` §6): the find field under
//! the server's tabs and what it finds, the Messages tab, and the page that starts a new message.
//! The desktop has the People drawer (`members`) and a dialog (`modals`) for the same.

use super::{members, model, Float, Modal, Page};
use crate::gui::components::{badge_look, button, field_on, glyph, icon_button, list_row, pane_title, section_header, Avatar, BadgeLook, ButtonKind};
use crate::gui::input::TextInput;
use crate::gui::phone::{self, tokens};
use crate::gui::sidebar::{chat::Look, rank};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, AnyElement, Context, Div, Entity, Focusable, SharedString, Stateful, Window};
use protocol::{Conversation, ConversationKind, Key, Request, TinyCommunity, TinyMember, TINY_FEATURE_DIRECT_CALLS};
use std::rc::Rc;

/// One thing the find field found.
#[derive(Clone, Debug, PartialEq)]
enum Hit {
    Channel(Rc<Conversation>),
    /// A voice room, by id.
    Voice(String),
    /// A direct or group conversation.
    Direct(Rc<Conversation>),
    /// Someone with no direct conversation yet, by id.
    Person(String),
}

/// What of the typed words is looked for: a `#` or `@` before a name is how it is said, not part
/// of it. Empty when nothing is being looked for.
fn wanted(query: &str) -> &str {
    query.trim().trim_start_matches(['#', '@']).trim()
}

/// How well `query` names `title`. Letters merely in order are no match: this list is short, and
/// a wrong name in it reads as a mistake.
fn score(query: &str, title: &str) -> Option<u32> {
    rank::matches(query, title).map(|(score, _)| score).filter(|score| *score >= 400)
}

fn score_member(query: &str, member: &TinyMember) -> Option<u32> {
    // An address is a way to find someone, never a better match than their name. Its host is
    // everyone's, so it counts only once an `@` is typed.
    let email = member.email.to_lowercase();
    let address = if query.contains('@') { email.as_str() } else { email.split('@').next().unwrap_or_default() };
    score(query, &model::name_of(member)).or_else(|| address.contains(&query.to_lowercase()).then_some(300))
}

fn is_direct(chat: &Conversation) -> bool {
    matches!(chat.kind, ConversationKind::Direct | ConversationKind::Group)
}

/// Direct and group conversations, newest first.
fn directs(chats: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
    let mut rows: Vec<_> = chats.iter().filter(|chat| is_direct(chat)).cloned().collect();
    rows.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.title.cmp(&b.title)));
    rows
}

/// Everyone but me, who is online first, then by name.
fn everyone<'a>(community: &'a TinyCommunity, me: &str) -> Vec<&'a TinyMember> {
    let mut people: Vec<_> = community.members.iter().filter(|member| member.user_id != me).collect();
    people.sort_by_cached_key(|member| (!community.online.contains(&member.user_id), model::name_of(member).to_lowercase()));
    people
}

/// Everyone I have no one-to-one conversation with yet, in the order of [`everyone`].
fn not_met<'a>(community: &'a TinyCommunity, me: &str, chats: &[Rc<Conversation>]) -> Vec<&'a TinyMember> {
    let met = |id: &str| chats.iter().any(|chat| chat.kind == ConversationKind::Direct && chat.peer.as_deref() == Some(id));
    everyone(community, me).into_iter().filter(|member| !met(&member.user_id)).collect()
}

/// What `query` finds on this server, under a heading for each kind, the best match first in each
/// and the kind with the best match first. A person I already talk to is their conversation.
fn find(community: &TinyCommunity, me: &str, chats: &[Rc<Conversation>], query: &str) -> Vec<(&'static str, Vec<Hit>)> {
    let query = wanted(query);
    if query.is_empty() {
        return Vec::new();
    }
    let scored = |title: &'static str, mut hits: Vec<(u32, Hit)>| {
        // Stable: a tie keeps the order the list already has.
        hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        (hits.first().map_or(0, |(score, _)| *score), title, hits.into_iter().map(|(_, hit)| hit).collect::<Vec<_>>())
    };
    let channels = chats
        .iter()
        .filter(|chat| chat.kind == ConversationKind::Channel)
        .filter_map(|chat| Some((score(query, &chat.title)?, Hit::Channel(chat.clone()))))
        .collect();
    let voice = community.rooms.iter().filter_map(|room| Some((score(query, &room.name)?, Hit::Voice(room.id.clone())))).collect();
    let messages = directs(chats)
        .into_iter()
        .filter_map(|chat| {
            let peer = chat.peer.as_deref().filter(|_| chat.kind == ConversationKind::Direct).and_then(|id| community.member(id));
            let best = score(query, &chat.title).max(peer.and_then(|member| score_member(query, member)))?;
            Some((best, Hit::Direct(chat)))
        })
        .collect();
    let people = not_met(community, me, chats)
        .into_iter()
        .filter_map(|member| Some((score_member(query, member)?, Hit::Person(member.user_id.clone()))))
        .collect();
    let mut found = vec![scored("Channels", channels), scored("Voice", voice), scored("Messages", messages), scored("People", people)];
    found.retain(|(_, _, hits)| !hits.is_empty());
    found.sort_by_key(|(best, _, _)| std::cmp::Reverse(*best));
    found.into_iter().map(|(_, title, hits)| (title, hits)).collect()
}

/// The badge on the Messages tab: the counts its rows wear, added up. It is the filled pill when
/// one of them is a mention of me.
pub(super) fn waiting(chats: &[Rc<Conversation>]) -> BadgeLook {
    let mut count = 0u32;
    let mut mention = false;
    for chat in chats.iter().filter(|chat| is_direct(chat)) {
        match badge_look(chat) {
            BadgeLook::Mention(n) => {
                mention = true;
                count = count.saturating_add(n);
            }
            BadgeLook::Count(n) => count = count.saturating_add(n),
            BadgeLook::Quiet(_) | BadgeLook::Dot | BadgeLook::None => {}
        }
    }
    match (count, mention) {
        (0, _) => BadgeLook::None,
        (count, true) => BadgeLook::Mention(count),
        (count, false) => BadgeLook::Count(count),
    }
}

/// A thumb's field, growing with the text run: the Inbox's "Jump to…" has the same height.
pub(super) fn field_height() -> f32 {
    (f32::from(theme::line(18.)) + 12.).max(tokens::TOUCH)
}

impl Shell {
    fn tiny_finding(&self, cx: &Context<Self>) -> bool {
        !wanted(self.tiny_state.find_input.read(cx).text()).is_empty()
    }

    /// Empties the find field. False when it was empty.
    pub(super) fn tiny_clear_find(&mut self, cx: &mut Context<Self>) -> bool {
        let input = self.tiny_state.find_input.clone();
        if input.read(cx).text().is_empty() {
            return false;
        }
        input.update(cx, |input, cx| input.set_text("", cx));
        cx.notify();
        true
    }

    /// A search field with a thumb's Clear at its end.
    fn tiny_phone_field(&self, id: &'static str, input: &Entity<TextInput>, window: &Window, cx: &mut Context<Self>) -> Div {
        let focused = input.focus_handle(cx).is_focused(window);
        let typed = !input.read(cx).text().is_empty();
        let clear = input.clone();
        field_on(focused, theme::sidebar())
            .flex_1()
            .min_w_0()
            .h(px(field_height()))
            .child(glyph("icons/search.svg", 14., theme::text_faint()))
            .child(div().flex_1().min_w_0().child(input.clone()))
            .when(typed, |field| {
                field.child(icon_button(id, "icons/x.svg", false).size(px(tokens::TOUCH)).mr(px(-8.)).aria_label("Clear").on_click(cx.listener(move |_, _, _, cx| {
                    clear.update(cx, |input, cx| input.set_text("", cx));
                    cx.notify();
                })))
            })
    }

    /// Under the tabs on Channels and Messages: find anything on this server, and write to someone.
    pub(super) fn tiny_phone_find(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        div()
            .flex_none()
            .px(px(theme::PANE_PAD))
            .pb(px(8.))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(self.tiny_phone_field("tiny-find-clear", &self.tiny_state.find_input, window, cx))
            .child(
                icon_button("tiny-compose", "icons/square-pen.svg", false)
                    .size(px(field_height()))
                    .aria_label("New message")
                    .on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(Modal::NewDirect, window, cx))),
            )
    }

    /// What the find field found, in place of the tab under it. `None` while it is empty.
    pub(super) fn tiny_phone_found(&self, page: &Page, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.tiny_finding(cx) {
            return None;
        }
        let query = self.tiny_state.find_input.read(cx).text().trim().to_owned();
        let found = find(page.community, page.me, &self.tiny_chats(), &query);
        let mut list = phone_list("tiny-found");
        if found.is_empty() {
            list = list.child(quiet_line(format!("Nothing here called “{query}”")));
        }
        for (ix, (title, hits)) in found.into_iter().enumerate() {
            list = list.child(section_header(title, ix == 0));
            for hit in hits {
                let row = match hit {
                    Hit::Channel(chat) => super::column::text_row(self, &chat, false, cx).into_any_element(),
                    Hit::Voice(id) => match page.community.rooms.iter().find(|room| room.id == id) {
                        Some(room) => self.room_row(page, room, cx),
                        None => continue,
                    },
                    Hit::Direct(chat) => self.tiny_message_row("tiny-found-message", page, &chat, cx).into_any_element(),
                    Hit::Person(id) => match page.community.member(&id) {
                        Some(member) => self.tiny_person_row(page, member, cx),
                        None => continue,
                    },
                };
                list = list.child(row);
            }
        }
        Some(crate::gui::components::scroll::scroll_page("tiny-found-frame", list).into_any_element())
    }

    /// The Messages tab: this server's conversations as the Inbox lists them, newest first, then
    /// the people I have not written to yet.
    pub(super) fn tiny_phone_messages(&self, page: &Page, cx: &mut Context<Self>) -> AnyElement {
        let chats = self.tiny_chats();
        let rows = directs(&chats);
        let people = not_met(page.community, page.me, &chats);
        let mut list = phone_list("tiny-messages");
        if rows.is_empty() {
            list = list.child(quiet_line(if people.is_empty() { "You're the only one here so far." } else { "No messages yet. Tap someone to write to them." }));
        }
        for chat in &rows {
            list = list.child(self.tiny_message_row("tiny-message", page, chat, cx));
        }
        if !people.is_empty() {
            list = list.child(section_header("People", rows.is_empty()));
        }
        for member in people {
            list = list.child(self.tiny_person_row(page, member, cx));
        }
        crate::gui::components::scroll::scroll_page("tiny-messages-frame", list).into_any_element()
    }

    /// A conversation of this server as the Inbox draws it, with its call when one is up. A tap
    /// opens it; resting on it opens the Inbox's own sheet.
    pub(super) fn tiny_message_row(&self, id: &'static str, page: &Page, chat: &Rc<Conversation>, cx: &mut Context<Self>) -> Stateful<Div> {
        let call = self.snapshot.as_ref().and_then(|snapshot| snapshot.call.as_ref());
        let live = members::live_count(chat, call, page.community.has(TINY_FEATURE_DIRECT_CALLS));
        let presence = chat.peer.as_deref().and_then(|id| page.online(id));
        self.chat_row(id, chat, Look { time: true, live, presence, ..Look::default() }, false, cx).flex_none()
    }

    fn tiny_face(page: &Page, member: &TinyMember, surface: gpui::Rgba) -> Div {
        let avatar = Avatar::new(&page.key(&member.user_id), &model::name_of(member), theme::row_avatar()).image_at(page.picture(&member.user_id));
        match page.online(&member.user_id) {
            Some(presence) => avatar.presence(presence, surface).build(),
            None => avatar.build(),
        }
    }

    /// Someone I have not written to: a tap starts the conversation, resting opens their sheet.
    fn tiny_person_row(&self, page: &Page, member: &TinyMember, cx: &mut Context<Self>) -> AnyElement {
        let content = div()
            .gap(px(10.))
            .child(Self::tiny_face(page, member, theme::sidebar()))
            .child(div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text()).child(model::name_of(member)));
        let (id, held) = (member.user_id.clone(), member.user_id.clone());
        let row = list_row(SharedString::from(format!("tiny-person-{id}")), theme::row_height(theme::ROW_MID), false, false, content)
            .flex_none()
            .role(gpui::Role::ListItem)
            .aria_label(format!("Message {}", model::name_of(member)))
            .relative()
            .child(self.tiny_person_hold(held, cx));
        let token = phone::token(&["tiny-person", &page.account.account, &id]);
        self.tap(row, token, None, move |this, _, cx| this.tiny_message(id.clone(), cx), cx).into_any_element()
    }

    /// Resting a finger on someone opens their sheet: message, call, volume and what I may do here.
    pub(super) fn tiny_person_hold(&self, user_id: String, cx: &mut Context<Self>) -> AnyElement {
        phone::long_press(cx.listener(move |this, event: &gpui::LongPressEvent, _, cx| {
            this.phone_state.press_cancel();
            this.tiny_open_float(Float::Person { user_id: user_id.clone(), at: event.start_position }, cx);
        }))
        .into_any_element()
    }

    /// New message, a page of its own: everyone here, online first. A tap on a name writes to that
    /// person; ticking names makes a group of them, where the server has groups.
    pub(super) fn tiny_new_message_page(&self, page: &Page, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let query = self.tiny_state.new_direct_input.read(cx).text().trim().to_owned();
        let picks = &self.tiny_state.new_direct_picks;
        let groups = self.snapshot.as_ref().and_then(|snapshot| snapshot.account(page.account)).map_or(0, |account| account.can.groups) as usize;
        let mut people: Vec<(u32, &TinyMember)> =
            everyone(page.community, page.me).into_iter().filter_map(|member| Some((if wanted(&query).is_empty() { 0 } else { score_member(wanted(&query), member)? }, member))).collect();
        people.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        let mut list = phone_list("tiny-new-message");
        if people.is_empty() {
            list = list.child(quiet_line(if query.is_empty() { "You're the only one here so far.".to_owned() } else { format!("Nobody here called “{query}”") }));
        }
        for (_, member) in people {
            let name = model::name_of(member);
            let picked = picks.contains(&member.user_id);
            let (id, tick) = (member.user_id.clone(), member.user_id.clone());
            let choosing = !picks.is_empty();
            let content = div()
                .gap(px(10.))
                .child(Self::tiny_face(page, member, theme::sidebar()))
                .child(div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text()).child(name.clone()))
                .when(groups > 1 && (picked || picks.len() < groups), |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("tiny-new-message-tick-{id}")))
                            .flex_none()
                            .size(px(tokens::TOUCH))
                            .mr(px(-8.))
                            .flex()
                            .items_center()
                            .justify_center()
                            // The tick is its own target: a press on it is not a tap on the row.
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.tiny_pick_person(&tick, cx);
                            }))
                            .child(super::settings::check_box(SharedString::from(format!("tiny-new-message-box-{id}")), Some(picked), true).aria_label(format!("Add {name}"))),
                    )
                });
            let row = list_row(SharedString::from(format!("tiny-new-message-{id}")), theme::row_height(theme::ROW_MID), false, false, content).flex_none();
            let token = phone::token(&["tiny-new-message", &page.account.account, &id]);
            list = list.child(self.tap(
                row,
                token,
                None,
                move |this, _, cx| {
                    if choosing {
                        this.tiny_pick_person(&id, cx);
                    } else {
                        this.tiny_message(id.clone(), cx);
                    }
                },
                cx,
            ));
        }
        let start = (!picks.is_empty()).then(|| {
            let words = if picks.len() == 1 { "Message".to_owned() } else { format!("Start group with {} people", picks.len()) };
            div().flex_none().px(px(tokens::GUTTER)).py(px(8.)).child(
                button("tiny-new-message-start", ButtonKind::Primary, words).w_full().h(px(field_height())).justify_center().on_click(cx.listener(|this, _, _, cx| this.tiny_start_picked(cx))),
            )
        });
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .pt(px(tokens::safe_top()))
            .pb(px(tokens::bottom_padding(tokens::safe_bottom(), tokens::keyboard())))
            .bg(theme::sidebar())
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .h(px(tokens::NAV))
                    .pl(px(4.))
                    .pr(px(tokens::GUTTER))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(icon_button("tiny-new-message-back", "icons/chevron-left.svg", false).size(px(tokens::TOUCH)).aria_label("Back").on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))))
                    .child(pane_title("New message")),
            )
            .child(div().flex_none().flex().px(px(theme::PANE_PAD)).pb(px(8.)).child(self.tiny_phone_field("tiny-new-message-clear", &self.tiny_state.new_direct_input, window, cx)))
            .child(div().flex_1().min_h_0().child(crate::gui::components::scroll::scroll_page("tiny-new-message-frame", list)))
            .children(start)
            .child(self.phone_edge(cx))
            .into_any_element()
    }

    fn tiny_pick_person(&mut self, user_id: &str, cx: &mut Context<Self>) {
        let picks = &mut self.tiny_state.new_direct_picks;
        match picks.iter().position(|id| id == user_id) {
            Some(at) => drop(picks.remove(at)),
            None => picks.push(user_id.to_owned()),
        }
        cx.notify();
    }

    /// One person picked is a direct message; more are a group.
    fn tiny_start_picked(&mut self, cx: &mut Context<Self>) {
        let mut picks = std::mem::take(&mut self.tiny_state.new_direct_picks);
        if picks.len() < 2 {
            if let Some(user_id) = picks.pop() {
                self.tiny_message(user_id, cx);
            }
            return;
        }
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        self.close_modal(cx);
        let people: Vec<Key> = picks.iter().map(|user_id| super::person_key(&account, user_id)).collect();
        let request = Request::StartGroup { account, people, title: None };
        self.off_thread(cx, move || crate::client::ask(&request), |this, answer, cx| match crate::gui::sidebar::switcher::group_started(answer) {
            Ok((key, title)) => this.open_now(key, &title, cx),
            Err(words) => this.toast(Some(("icons/circle-alert.svg", theme::danger())), words, cx),
        });
    }
}

fn phone_list(id: &'static str) -> Stateful<Div> {
    div().id(id).size_full().overflow_y_scroll().pt(px(4.)).pb(px(12.)).flex().flex_col()
}

fn quiet_line(words: impl Into<SharedString>) -> Div {
    div().flex_none().px(px(theme::PANE_PAD)).py(px(8.)).whitespace_normal().type_ui().text_color(theme::text_soft()).child(words.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AccountKey, Network, TinyRoom};

    fn chat(id: &str, title: &str, kind: ConversationKind, updated: i64, peer: Option<&str>) -> Rc<Conversation> {
        let account = AccountKey { network: Network::Tiny, account: "host".into() };
        let mut chat = Conversation::new(Key::new(&account, id), kind, title);
        chat.updated = updated;
        chat.peer = peer.map(str::to_owned);
        Rc::new(chat)
    }

    /// Me, Ana (a conversation), Hana, Mariana and Zed; Mariana and Zed are online.
    fn server() -> (TinyCommunity, Vec<Rc<Conversation>>) {
        let mut community = model::blank_community();
        community.members = ["me", "ana", "hana", "mariana", "zed"]
            .map(|id| TinyMember { user_id: id.into(), display_name: id[..1].to_uppercase() + &id[1..], email: format!("{id}@host.example"), ..TinyMember::default() })
            .to_vec();
        community.online = vec!["me".into(), "zed".into(), "mariana".into()];
        community.rooms = vec![TinyRoom::new("r-1", "Analysis"), TinyRoom::new("r-2", "Lounge")];
        let chats = vec![
            chat("c-1", "banana", ConversationKind::Channel, 9, None),
            chat("c-2", "general", ConversationKind::Channel, 8, None),
            chat("d-1", "Ana", ConversationKind::Direct, 1, Some("ana")),
            chat("g-1", "Ana, Hana", ConversationKind::Group, 5, None),
        ];
        (community, chats)
    }

    fn ids(hits: &[Hit]) -> Vec<&str> {
        hits.iter()
            .map(|hit| match hit {
                Hit::Channel(chat) | Hit::Direct(chat) => chat.key.id.as_str(),
                Hit::Voice(id) | Hit::Person(id) => id.as_str(),
            })
            .collect()
    }

    #[test]
    fn find_groups_what_it_found_with_the_best_match_first() {
        let (community, chats) = server();
        let found = find(&community, "me", &chats, " @ANA ");
        assert_eq!(found.iter().map(|(title, _)| *title).collect::<Vec<_>>(), ["Messages", "Voice", "Channels", "People"], "the whole name, a prefix, then inside a word");
        assert_eq!(ids(&found[0].1), ["d-1", "g-1"], "the exact name beats the newer group");
        assert_eq!(ids(&found[3].1), ["mariana", "hana"], "online first on a tie, and Ana is her conversation, not a person again");
        assert!(find(&community, "me", &chats, "me").iter().all(|(_, hits)| !ids(hits).contains(&"me")), "never myself");
    }

    #[test]
    fn find_takes_an_address_but_not_scattered_letters_and_nothing_for_nothing() {
        let (community, chats) = server();
        assert_eq!(find(&community, "me", &chats, "zed@host"), [("People", vec![Hit::Person("zed".into())])]);
        assert!(find(&community, "me", &chats, "gnl").is_empty(), "general has these letters in order, which is not its name");
        assert!(find(&community, "me", &chats, "host").is_empty(), "every address here has this host");
        for nothing in ["", "  ", "#", "@ "] {
            assert!(find(&community, "me", &chats, nothing).is_empty());
        }
    }

    #[test]
    fn messages_are_newest_first_and_people_are_who_i_have_not_written_to() {
        let (community, chats) = server();
        assert_eq!(directs(&chats).iter().map(|chat| chat.key.id.as_str()).collect::<Vec<_>>(), ["g-1", "d-1"]);
        // Hana is only in a group with me: she is still someone to write to.
        assert_eq!(not_met(&community, "me", &chats).iter().map(|member| member.user_id.as_str()).collect::<Vec<_>>(), ["mariana", "zed", "hana"]);
        assert_eq!(not_met(&community, "me", &[]).len(), 4);
    }

    #[test]
    fn the_tab_adds_up_what_its_rows_count() {
        let (_, mut chats) = server();
        assert_eq!(waiting(&chats), BadgeLook::None);
        let edit = |chats: &mut Vec<Rc<Conversation>>, at: usize, change: fn(&mut Conversation)| change(Rc::make_mut(&mut chats[at]));
        edit(&mut chats, 0, |channel| channel.unread = 40);
        assert_eq!(waiting(&chats), BadgeLook::None, "a channel's unread is not a message to me");
        edit(&mut chats, 2, |dm| dm.unread = 2);
        edit(&mut chats, 3, |group| group.unread = 3);
        assert_eq!(waiting(&chats), BadgeLook::Count(5));
        edit(&mut chats, 2, |dm| dm.muted = true);
        assert_eq!(waiting(&chats), BadgeLook::Count(3), "a muted conversation is not counted");
        edit(&mut chats, 3, |group| group.mentions = 1);
        assert_eq!(waiting(&chats), BadgeLook::Mention(1));
    }
}
