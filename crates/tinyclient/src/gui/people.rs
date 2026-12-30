//! People: who they are, whether they are around, and who is typing.
//!
//! # For the other views
//!
//! This is the one sender of `Watch`. A view that draws people says who is on screen, and looks
//! up what chatd says about them as it draws. Everything goes through the [`Hub`], which every
//! view reaches as `shell.people_state.hub()` (a cheap handle; keep a clone if you are an entity).
//!
//! - `hub.watch("my-view", keys, cx)`: the people this view draws now, replacing what it said
//!   before. Call it when the visible rows change (a `uniform_list` range callback is the place),
//!   and with no keys when the view goes away. The union of all views is sent to chatd, debounced.
//! - `hub.watch_conversation(Some(&key), cx)`: the open conversation. The composer does this.
//! - `hub.watch_space(Some(&key), cx)`: the Space whose tree is on show. The sidebar does this.
//! - `hub.set_occupants(&channel, &occupants)` and `hub.in_voice(&person)`: who is in voice.
//! - `hub.presence_of(&person)` and `hub.status_of(&person)`: at render. `Unknown` draws nothing.
//! - `hub.typists_in(&conversation)`: who is typing there now, already timed out.
//! - `hub.avatar(&account, file, cx)`: the same `MediaFile` with its path once it is on disk;
//!   it asks `Fetch` for it otherwise and repaints when it lands. Only for rows on screen.
//! - `hub.learn(&people)`: tell the hub about people an answer carried, so a key is enough later.
//!
//! Drawing: `presence::dot(shape, avatar_size, &Ring)` is the corner shape for any avatar box
//! (`Ring::row` for list rows, `Ring::on` for a flat surface); `Shell::person_avatar` is the
//! whole avatar of a person.
//!
//! Hooks on `Shell`: `open_profile(key, anchor, cx)`, `open_person(person, cx)` (their
//! conversation, from what is held, then the store, then `StartDirect`), `start_direct(person,
//! cx)` (the same), `toggle_members(cx)`, `own_presence()`, `presence_of(key)`, `in_call(key)`,
//! `header_status(conversation)`, `person_picture(key, cx)`. The layout's slots are
//! `draw_people`, `draw_own_menu`, `presence_slot` and `typing_slot`.

mod card;
mod hub;
mod info;
pub(in crate::gui) use info::profile::facts::{
    mask, mask_email, rough_last_seen,
    archive_label, can_archive, can_clear_history, can_close_direct, can_edit_folders, can_pin_on_network, huddle_link, network_pin_label,
    slack_workspace_url, SLACK_WORKSPACE_LINKS,
};
mod list;
mod members;
pub mod presence;
#[cfg(feature = "gui-shot")]
pub(super) mod shot;
mod status;

pub(in crate::gui) use info::profile::facts::{thousands, INLINE_MEMBERS};
pub use hub::{ask_later, Hub};

use super::anim::Play;
use super::components::Avatar;
use super::composer::typing_preview_for;
use super::layout::{RightKind, RightPane};
use super::sidebar::Mode;
use super::state::Shell;
use super::theme;
use card::{Float, Floating};
use gpui::{
    prelude::*, AnyElement, Context, Div, Entity, Pixels, Point, Rgba, SharedString, Window,
};
use info::InfoPane;
use list::PeopleList;
use members::MemberList;
use presence::{Ring, Shape};
use protocol::{
    AccountKey, Change, Conversation, ConversationKind, InboxFilter, Key, Link,
    MediaFile, Network, Person, Presence, RelateAction, Request, Response, PAGE_LIMIT,
};
use status::StatusMenu;
use std::cell::{Cell, OnceCell};
use std::path::PathBuf;

/// What the People views keep between frames. The views are made when first drawn.
#[derive(Default)]
pub struct State {
    hub: Hub,
    attached: Cell<bool>,
    list: OnceCell<Entity<PeopleList>>,
    members: OnceCell<Entity<MemberList>>,
    info: OnceCell<Entity<InfoPane>>,
    floating: OnceCell<Entity<Floating>>,
    status: OnceCell<Entity<StatusMenu>>,
}

impl State {
    /// The person menu reads commands the shell just stored.
    pub(in crate::gui) fn wake_floating(&self, cx: &mut gpui::App) {
        if let Some(float) = self.floating.get() {
            float.update(cx, |_, cx| cx.notify());
        }
    }
}

/// One signed-in account, and how others see us on it.
#[derive(Clone, PartialEq)]
pub(in crate::gui) struct Own {
    pub key: AccountKey,
    pub name: String,
    pub link: Link,
    /// Offline, but trying again soon.
    pub reconnecting: bool,
    /// Our own person id on it.
    pub me: String,
    pub presence: Presence,
    pub status: String,
    pub status_emoji: String,
    pub status_until: Option<i64>,
    pub avatar: Option<MediaFile>,
    pub can: protocol::Capabilities,
}

/// What the views need from the shell each time they draw.
#[derive(Clone, Default, PartialEq)]
pub(in crate::gui) struct Scene {
    /// The open conversation, and the person on the other side of it.
    pub open: Option<Key>,
    pub peer: Option<Key>,
    pub open_kind: Option<ConversationKind>,
    pub links: Vec<(Network, Link)>,
    pub accounts: Vec<Own>,
    /// The people in the call that is up.
    pub in_call: Vec<Key>,
    /// Tiny accounts that can ring any member, including before a direct exists.
    pub callable_accounts: Vec<AccountKey>,
    pub close_direct_accounts: Vec<AccountKey>,
    /// Accounts whose server/network supports pinned messages (`Capabilities::pins`).
    pub pins_accounts: Vec<AccountKey>,
    /// Accounts whose server/network supports blocking (`Capabilities::blocks`).
    pub blocks_accounts: Vec<AccountKey>,
}

/// True when this run only draws a state for `--shot`: nothing that changes the user's state on
/// a network may be sent from it.
pub(in crate::gui) fn only_draws() -> bool {
    #[cfg(feature = "gui-shot")]
    {
        static SHOT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SHOT.get_or_init(|| std::env::args().any(|arg| arg == "--shot") || std::env::var_os("TINYCLIENT_S6").is_some())
    }
    #[cfg(not(feature = "gui-shot"))]
    false
}

/// In the call we are in, or in a voice channel chatd told us about.
fn in_call(hub: &Hub, scene: &Scene, person: &Key) -> bool {
    scene.in_call.contains(person) || in_voice(hub, person)
}

/// In a voice channel chatd told us about. Not on Slack: its occupants are the people in a
/// huddle, which is said as "In a huddle" and is not a call.
fn in_voice(hub: &Hub, person: &Key) -> bool {
    person.network != Network::Slack && hub.in_voice(person)
}

/// The direct conversation with `person` among rows already read, on the same account.
fn existing_direct<'a>(rows: impl IntoIterator<Item = &'a Conversation>, person: &Key) -> Option<&'a Conversation> {
    rows.into_iter().find(|row| {
        row.kind == ConversationKind::Direct
            && row.peer.as_deref() == Some(person.id.as_str())
            && row.key.network == person.network
            && row.key.account == person.account
    })
}

/// The presence word in the direct header, in its own color, then what they say.
/// A call takes the place of both while it lasts. `None` when nothing is known.
pub(super) struct PeerLine {
    pub word: &'static str,
    pub tone: Rgba,
    pub extra: String,
}

pub(super) fn peer_words(presence: Presence, network: Network, status: &str, in_call: bool) -> Option<PeerLine> {
    if in_call {
        return Some(PeerLine { word: "In a call", tone: theme::online(), extra: String::new() });
    }
    let word = presence::word(presence, network);
    let extra = status.trim();
    if word.is_empty() && extra.is_empty() {
        return None;
    }
    Some(PeerLine { word, tone: presence::tone(presence), extra: extra.to_owned() })
}

/// The line under a direct conversation's title: the word for their presence, then what they
/// say. A call takes the place of both while it lasts. `None` when nothing is known.
fn header_line(word: &str, status: &str, in_call: bool) -> Option<String> {
    match (in_call, word.is_empty(), status.is_empty()) {
        (true, ..) => Some("In a call".to_owned()),
        (false, true, true) => None,
        (false, true, false) => Some(status.to_owned()),
        (false, false, true) => Some(word.to_owned()),
        (false, false, false) => Some(format!("{word} · {status}")),
    }
}

/// Whether tinyclient can ring this person itself. Discord always can. A Tiny person can
/// when their account advertises direct calls, even before a direct conversation exists.
fn can_call(scene: &Scene, person: &Key) -> bool {
    match person.network {
        Network::Discord => true,
        Network::Tiny => scene.callable_accounts.contains(&person.account()),
        _ => false,
    }
}

fn scene_can_close_direct(scene: &Scene, person: &Key) -> bool {
    scene.close_direct_accounts.contains(&person.account())
}

impl State {
    pub fn hub(&self) -> Hub {
        self.hub.clone()
    }

    /// Lets the hub repaint the window. The first hook to run does it.
    pub fn attach(&self, cx: &mut Context<Shell>) {
        if self.attached.replace(true) {
            return;
        }
        // By id, not through the entity: the hub is often told from inside the shell's own update.
        let shell = cx.entity_id();
        self.hub.on_change(move |cx| cx.notify(shell));
        #[cfg(feature = "gui-shot")]
        {
            let shell = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = shell.update(cx, |shell, cx| shell.stage(cx));
            });
        }
    }
}

/// The layout's People slot: the list under the sidebar's title strip.
pub fn draw_people(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> Option<AnyElement> {
    let state = &shell.people_state;
    state.attach(cx);
    let scene = shell.scene();
    let hub = state.hub();
    let list = state
        .list
        .get_or_init(|| {
            let weak = cx.weak_entity();
            cx.new(|cx| PeopleList::new(weak, hub, cx))
        })
        .clone();
    list.update(cx, |list, cx| list.see(scene, cx));
    #[cfg(feature = "gui-shot")]
    shot::stage_people(&list, cx);
    shell.watch_peer(cx);
    Some(
        gpui::div()
            .size_full()
            .child(list)
            .into_any_element(),
    )
}

/// The layout's own-avatar slot: every account's link, our presence on it, and setting both.
pub fn draw_own_menu(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> Option<AnyElement> {
    let state = &shell.people_state;
    state.attach(cx);
    let (scene, hub) = (shell.scene(), state.hub());
    let menu = state
        .status
        .get_or_init(|| {
            let weak = cx.weak_entity();
            cx.new(|cx| StatusMenu::new(weak, hub, cx))
        })
        .clone();
    menu.update(cx, |menu, cx| menu.see(scene, cx));
    #[cfg(feature = "gui-shot")]
    shot::stage_status(&menu, cx);
    Some(menu.into_any_element())
}

/// The layout's presence slot, for the avatars of direct rows.
pub fn presence_slot(shell: &Shell, person: &Key) -> Presence {
    shell.people_state.hub.presence_of(person)
}

/// The layout's typing slot: what a row says while someone is typing, recording, or uploading in it.
pub fn typing_slot(shell: &Shell, conversation: &Key) -> Option<SharedString> {
    let typists = shell.people_state.hub.typists_in(conversation);
    // CONTRACT: the slot is handed a key, not the row, so a group cannot be told from a direct
    // conversation here unless it is open; two typists can only be a group.
    let group = typists.len() > 1
        || shell
            .snapshot
            .as_ref()
            .and_then(|s| s.open.as_ref())
            .is_some_and(|open| open.key == *conversation && open.kind != protocol::ConversationKind::Direct);
    typing_preview_for(&typists, group).map(SharedString::from)
}

fn draw_members(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> AnyElement {
    let state = &shell.people_state;
    state.attach(cx);
    let scene = shell.scene();
    let hub = state.hub();
    let members = state
        .members
        .get_or_init(|| {
            let weak = cx.weak_entity();
            cx.new(|cx| MemberList::new(weak, hub, cx))
        })
        .clone();
    members.update(cx, |members, cx| members.see(scene, cx));
    #[cfg(feature = "gui-shot")]
    shot::stage_members(&members, shell.open.clone(), cx);
    members.into_any_element()
}

fn draw_info(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> AnyElement {
    shell.people_state.attach(cx);
    let scene = shell.scene();
    let info = shell.info_entity(cx);
    info.update(cx, |info, cx| info.see(scene, cx));
    info.into_any_element()
}

impl Shell {
    fn info_entity(&self, cx: &mut Context<Self>) -> Entity<InfoPane> {
        let hub = self.people_state.hub();
        self.people_state
            .info
            .get_or_init(|| {
                let weak = cx.weak_entity();
                cx.new(|_| InfoPane::new(weak, hub))
            })
            .clone()
    }

    /// The Info pane opens with a picture across its top, which the pane's strip lies over.
    pub(super) fn info_pictured(&self, cx: &gpui::App) -> bool {
        self.people_state.info.get().is_some_and(|info| info.read(cx).hero().is_some())
    }

    /// Puts a person in the right pane: who they are, what the network says of them, and what
    /// was shared in the conversation with them. Replaces whatever the pane held.
    pub(super) fn show_info(&mut self, person: Key, cx: &mut Context<Self>) {
        self.people_state.attach(cx);
        let info = self.info_entity(cx);
        info.update(cx, |info, cx| info.show(person, cx));
        if self.right_kind() != Some(RightKind::Info) {
            self.open_right(RightPane { kind: RightKind::Info, title: "Profile".into(), count: None, body: draw_info }, cx);
        }
        cx.notify();
    }

    /// The header's button in a direct conversation: the other person, in the right pane.
    #[allow(dead_code)]
    pub(super) fn toggle_info(&mut self, cx: &mut Context<Self>) {
        let peer = self.scene().peer;
        let shown = self.people_state.info.get().and_then(|info| info.read(cx).person().cloned());
        match peer {
            Some(peer) if self.right_kind() != Some(RightKind::Info) || shown.as_ref() != Some(&peer) => {
                self.show_info(peer, cx);
            }
            _ => self.close_right(None, cx),
        }
    }

    fn scene(&self) -> Scene {
        let Some(snapshot) = &self.snapshot else {
            return Scene::default();
        };
        let open = snapshot.open.as_ref();
        Scene {
            open: open.map(|open| open.key.clone()),
            peer: open.and_then(peer_of),
            open_kind: open.map(|open| open.kind),
            links: snapshot
                .networks
                .iter()
                .map(|status| (status.network, status.link))
                .collect(),
            accounts: snapshot
                .accounts
                .iter()
                .map(|account| Own {
                    key: account.key.clone(),
                    name: account.name.clone(),
                    link: account.link,
                    reconnecting: account.reconnecting,
                    me: account.me.clone(),
                    presence: account.presence,
                    status: account.status.clone(),
                    status_emoji: account.status_emoji.clone(),
                    status_until: account.status_until,
                    avatar: account.avatar.clone(),
                    can: account.can,
                })
                .collect(),
            in_call: snapshot
                .call
                .iter()
                .filter(|call| call.state == protocol::CallState::Joined)
                .flat_map(|call| {
                    call.participants.iter().map(|person| Key {
                        id: person.id.clone(),
                        ..call.conversation.clone()
                    })
                })
                .collect(),
            callable_accounts: snapshot.accounts.iter()
                .filter(|account| account.key.network == Network::Tiny && account.can.direct_calls)
                .map(|account| account.key.clone()).collect(),
            close_direct_accounts: snapshot.accounts.iter()
                .filter(|account| account.can.close_direct)
                .map(|account| account.key.clone()).collect(),
            pins_accounts: snapshot.accounts.iter()
                .filter(|account| account.can.pins)
                .map(|account| account.key.clone()).collect(),
            blocks_accounts: snapshot.accounts.iter()
                .filter(|account| account.can.blocks)
                .map(|account| account.key.clone()).collect(),
        }
    }

    /// Presence, typing and the owned lists changing. Called for every change chatd reports.
    pub(super) fn people_changed(&mut self, change: &Change, cx: &mut Context<Self>) {
        self.people_state.attach(cx);
        self.people_state.hub.changed(change, cx);
        let state = &self.people_state;
        match change {
            Change::People { account, person } => {
                // A list refresh is account-wide. A note from another device names one person
                // and must not refetch every open card or restart the people list.
                if person.is_none() {
                    if let Some(list) = state.list.get() {
                        list.update(cx, |list, cx| list.people_changed(account, cx));
                    }
                } else if let Some(who) = person {
                    if let Some(floating) = state.floating.get() {
                        floating.update(cx, |floating, cx| {
                            if floating.card_person() == Some(who) {
                                floating.refresh_profile(account, cx);
                            }
                        });
                    }
                    if let Some(info) = state.info.get() {
                        info.update(cx, |info, cx| {
                            if info.person() == Some(who) {
                                info.refresh_profile(account, cx);
                            }
                        });
                    }
                }
            }
            // Someone pinned or unpinned: a pins list that is open reads itself again.
            Change::Pins { conversation } => self.refresh_pins(conversation, cx),
            Change::Members { conversation } => {
                if let Some(members) = state.members.get() {
                    members.update(cx, |members, cx| members.members_changed(conversation, cx));
                }
            }
            Change::Searched { account, query } => {
                if let Some(list) = state.list.get() {
                    list.update(cx, |list, cx| list.searched(account, query, cx));
                }
                self.switcher_searched(account.network, cx);
            }
            _ => {}
        }
        self.sweep(cx);
    }

    /// The rows the shell holds now, wherever they are drawn.
    /// "Add people" belongs on this conversation's strip (`facts::can_add_people`).
    pub(in crate::gui) fn can_add_people(&self, open: &Conversation) -> bool {
        let account = open.key.account();
        self.snapshot.as_ref().and_then(|snapshot| snapshot.account(&account)).is_some_and(|status| info::profile::facts::can_add_people(open, &status.can))
    }

    pub(in crate::gui) fn held_rows(&self) -> impl Iterator<Item = &Conversation> {
        let open = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref());
        let lists = self.sidebar_state.held();
        let trees = self.trees.values().flat_map(|tree| &tree.conversations);
        open.into_iter().chain(lists.chain(trees).map(|row| &**row))
    }

    /// The open conversation's other person is drawn in its header, so they are watched.
    fn watch_peer(&self, cx: &mut Context<Self>) {
        let peer = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).and_then(peer_of);
        self.people_state.hub.watch("header", peer, cx);
    }

    /// What is known of a person's presence now. `Unknown` draws nothing.
    pub(super) fn presence_of(&self, person: &Key) -> Presence {
        self.people_state.hub.presence_of(person)
    }

    /// In the call we are in, in a voice channel chatd reported, or in a call the network says
    /// they are on.
    pub(super) fn in_call(&self, person: &Key) -> bool {
        let joined = self.snapshot.as_ref().and_then(|snapshot| snapshot.call.as_ref()).filter(|call| call.state == protocol::CallState::Joined);
        let calling = self.people_state.hub.person(person).and_then(|known| known.activity).is_some_and(|a| a.kind == protocol::ActivityKind::InCall);
        joined.is_some_and(|call| {
            call.conversation.account() == person.account() && call.participants.iter().any(|who| who.id == person.id)
        }) || calling
            || in_voice(&self.people_state.hub, person)
    }

    /// The line under the title of a direct conversation, with the presence word's color.
    /// `None` for anything that is not one, and when nothing is known of the other person.
    pub(super) fn peer_line(&self, conversation: &Key) -> Option<PeerLine> {
        let row = self.held_rows().find(|row| &row.key == conversation)?;
        if row.kind != ConversationKind::Direct {
            return None;
        }
        let peer = peer_of(row)?;
        let hub = &self.people_state.hub;
        let known = hub.person(&peer);
        let presence = match hub.presence_of(&peer) {
            Presence::Unknown => known.as_ref().map_or(Presence::Unknown, |person| person.presence),
            seen => seen,
        };
        let status = match hub.status_of(&peer) {
            status if status.is_empty() => known.map(|person| person.status).unwrap_or_default(),
            status => status,
        };
        peer_words(presence, peer.network, &status, self.in_call(&peer))
    }

    /// The same line as one string: `Online · heads down until 4`.
    pub(super) fn header_status(&self, conversation: &Key) -> Option<SharedString> {
        let line = self.peer_line(conversation)?;
        header_line(line.word, &line.extra, false).map(SharedString::from)
    }

    /// Where a person's picture is on disk. When it is not there yet it is asked for, and the
    /// window repaints as it lands. Only for what is on screen.
    pub(super) fn person_picture(&self, person: &Key, cx: &mut Context<Self>) -> Option<PathBuf> {
        let hub = &self.people_state.hub;
        let file = hub.person(person).and_then(|known| known.avatar).or_else(|| {
            // We are a person too, and no list names us.
            let accounts = &self.snapshot.as_ref()?.accounts;
            accounts.iter().find(|own| own.key == person.account() && own.me == person.id)?.avatar.clone()
        })?;
        hub.file(&person.account(), &file, cx).path.map(PathBuf::from)
    }

    /// Lets go of what a list watched once it has left the screen.
    pub(super) fn sweep(&self, cx: &mut Context<Self>) {
        let hub = &self.people_state.hub;
        if self.sidebar_state.mode != Mode::People {
            hub.watch(list::SOURCE, [], cx);
        }
        if self.right_kind() != Some(RightKind::Members) {
            hub.watch(members::SOURCE, [], cx);
            hub.watch_members(None, cx);
            if let Some(members) = self.people_state.members.get() {
                members.update(cx, |members, _| members.pause());
            }
        }
        if self.right_kind() != Some(RightKind::Info) {
            if let Some(info) = self.people_state.info.get().filter(|info| info.read(cx).person().is_some()) {
                info.clone().update(cx, |info, cx| info.hide(cx));
            }
        }
    }

    /// The profile card and row menu, hosted by the window root above every pane.
    pub(super) fn floating(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.watch_peer(cx);
        let floating = self.people_state.floating.get()?.clone();
        let scene = self.scene();
        floating.update(cx, |floating, cx| floating.see(scene, cx));
        floating.read(cx).is_open().then(|| floating.into_any_element())
    }

    fn floating_entity(&self, cx: &mut Context<Self>) -> Entity<Floating> {
        let hub = self.people_state.hub();
        self.people_state
            .floating
            .get_or_init(|| {
                let weak = cx.weak_entity();
                cx.new(|_| Floating::new(weak, hub))
            })
            .clone()
    }

    /// Opens the profile card of a person beside `anchor`: a click's position, or an avatar's
    /// corner. Escape or a click outside closes it.
    pub(super) fn open_profile(&mut self, person: Key, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        // A phone has no room for a card over the conversation: the person opens as the
        // Profile page, the right pane pushed full-screen.
        if super::phone::active() {
            return self.phone_profile(person, cx);
        }
        // With the side pane on people (a member list, or someone already), a person clicked
        // goes there and stays while the conversation is read. A thread is not given up for it.
        if matches!(self.right_kind(), Some(RightKind::Members | RightKind::Info)) {
            return self.show_info(person, cx);
        }
        self.people_state.attach(cx);
        let floating = self.floating_entity(cx);
        floating.update(cx, |floating, cx| floating.open(Float::Card(person), anchor, cx));
        cx.notify();
    }

    /// A person on a phone: their Profile page, seen from the open conversation's Space.
    pub(super) fn phone_profile(&mut self, person: Key, cx: &mut Context<Self>) {
        let open = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref());
        let space = info::space_of(open, &person).map(|(key, _)| key);
        self.details_person(person, space, cx);
    }

    fn open_row_menu(&mut self, person: Key, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        self.ask_person_apps(&person, cx);
        let floating = self.floating_entity(cx);
        floating.update(cx, |floating, cx| floating.open(Float::Menu(person), anchor, cx));
        cx.notify();
    }

    /// Opens the conversation with a person: at once when a list on show holds it, else from
    /// the store, and only when there is none does chatd make one. Nothing reaches the other
    /// person until a message is sent.
    pub(super) fn open_person(&mut self, person: &Person, cx: &mut Context<Self>) {
        self.open_person_then(person, false, cx);
    }

    /// The same as [`Shell::open_person`].
    #[allow(dead_code)]
    pub(super) fn start_direct(&mut self, person: &Person, cx: &mut Context<Self>) {
        self.open_person_then(person, false, cx);
    }

    /// The same, and then rings them.
    pub(super) fn call_person(&mut self, person: &Person, cx: &mut Context<Self>) {
        self.open_person_then(person, true, cx);
    }

    fn open_person_then(&mut self, person: &Person, call: bool, cx: &mut Context<Self>) {
        if let Some(row) = existing_direct(self.held_rows(), &person.key).cloned() {
            self.show_direct(row, call, cx);
            return;
        }
        let (key, name) = (person.key.clone(), person.name.clone());
        let read = move || -> std::io::Result<Response> {
            let stored = Request::Inbox {
                network: Some(key.network),
                filter: InboxFilter::Directs,
                offset: 0,
                limit: PAGE_LIMIT,
            };
            if let Response::Conversations { conversations, .. } = crate::client::ask(&stored)? {
                if let Some(row) = existing_direct(&conversations, &key) {
                    return Ok(Response::Conversation {
                        conversation: row.clone(),
                    });
                }
            }
            if only_draws() {
                return Ok(Response::Ok);
            }
            let request = if call && key.network == Network::Tiny {
                Request::StartDirectCall { person: key }
            } else {
                Request::StartDirect { person: key }
            };
            crate::client::ask(&request)
        };
        self.off_thread(cx, read, move |shell, answer, cx| {
            let refused = match answer {
                Ok(Response::Conversation { conversation }) => {
                    shell.show_direct(conversation, call, cx);
                    None
                }
                Ok(Response::Ok) => None,
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => Some(crate::client::OTHER_ANSWER.to_owned()),
                Err(err) => Some(crate::client::trouble_words("people", &err)),
            };
            shell.people_note(refused.map(|why| format!("Can't open {name}: {why}")), cx);
        });
    }

    fn show_direct(&mut self, row: Conversation, call: bool, cx: &mut Context<Self>) {
        let key = row.key.clone();
        self.select(key.clone(), &row.title, cx);
        // The row is in hand, so the header need not wait for it to be read.
        if let Some(snapshot) = self.snapshot.as_mut().filter(|_| self.open.as_ref() == Some(&key)) {
            if snapshot.open.as_ref().is_none_or(|open| open.key != key || open.peer.is_none()) {
                snapshot.open = Some(row);
            }
        }
        if call && !only_draws() {
            self.call_start(key, cx);
        }
        cx.notify();
    }

    /// What went wrong with something the user did to a person: the People list's one line
    /// when it is on show, else a toast.
    fn people_note(&mut self, words: Option<String>, cx: &mut Context<Self>) {
        match self.people_state.list.get().filter(|_| self.sidebar_state.mode == Mode::People) {
            Some(list) => list.update(cx, |list, cx| list.refused(words, cx)),
            None => {
                if let Some(words) = words {
                    self.toast(Some(("icons/circle-alert.svg", super::theme::danger())), words, cx);
                }
            }
        }
    }

    /// Answers, withdraws or ends a friendship, or blocks: only ever from a click. The row
    /// changes in place when the network has agreed.
    pub(in crate::gui) fn confirm_block(&mut self, person: Key, cx: &mut Context<Self>) {
        self.open_float(card::Float::Confirm(person, RelateAction::Block), gpui::Point::default(), cx);
    }

    pub(in crate::gui) fn relate(&mut self, person: &Person, action: RelateAction, cx: &mut Context<Self>) {
        if only_draws() {
            return;
        }
        // The list may be what called this, so it is only touched once the answer is back.
        let list = self.people_state.list.get().cloned();
        let (key, name, hub) = (person.key.clone(), person.name.clone(), self.people_state.hub());
        let request = Request::Relate { person: key.clone(), action };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let refused = match answer {
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => None,
                Err(err) => Some(crate::client::trouble_words("people", &err)),
            };
            if refused.is_none() {
                hub.related(&key, action);
            }
            if let Some(list) = list {
                list.update(cx, |list, cx| list.related(&key, action, refused.is_none(), cx));
            }
            let words = refused.map(|why| format!("{}: {why}", relate_failed(action, &name)));
            let _ = this.update(cx, |shell, cx| shell.people_note(words, cx));
        });
    }

    /// Opens the report sheet for one message, on a network that takes such reports itself.
    pub(in crate::gui) fn open_message_report(&mut self, conversation: Key, message_id: String, cx: &mut Context<Self>) {
        self.people_state.attach(cx);
        let floating = self.floating_entity(cx);
        let float = Float::Report {
            target: protocol::ReportTarget::Message { conversation, message_id },
            name: "this message".to_owned(),
            link: String::new(),
            reason: protocol::ReportReason::Spam,
            block: false,
        };
        floating.update(cx, |floating, cx| floating.open(float, Point::default(), cx));
        cx.notify();
    }

    /// Times out, kicks or bans a member of a Space, once the confirm is answered.
    pub(in crate::gui) fn moderate_member(&mut self, space: Key, person: &Person, act: info::profile::facts::Act, cx: &mut Context<Self>) {
        let Some(action) = act.moderation(crate::view::now()).filter(|_| !only_draws()) else {
            return;
        };
        let name = person.name.clone();
        let request = Request::Moderate { space, person: person.key.clone(), action, reason: String::new() };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let (icon, words) = match answer {
                Ok(Response::Error { detail, .. }) => (("icons/circle-alert.svg", theme::danger()), detail),
                Ok(_) => (("icons/check.svg", theme::text_soft()), format!("Done: {name}.")),
                Err(err) => (("icons/circle-alert.svg", theme::danger()), crate::client::trouble_words("people", &err)),
            };
            let _ = this.update(cx, |shell, cx| shell.toast(Some(icon), words, cx));
        });
    }

    /// Narrows People to one network's own list (Discord's Friends), or back to who is around.
    pub(super) fn people_scope(&mut self, scope: Option<Network>, cx: &mut Context<Self>) {
        self.people_at(scope, list::Chip::Online, cx);
    }

    /// Discord's friend requests.
    pub(super) fn people_pending(&mut self, cx: &mut Context<Self>) {
        self.people_at(Some(Network::Discord), list::Chip::Pending, cx);
    }

    fn people_at(&mut self, scope: Option<Network>, chip: list::Chip, cx: &mut Context<Self>) {
        self.people_state.attach(cx);
        let hub = self.people_state.hub();
        let list = self
            .people_state
            .list
            .get_or_init(|| {
                let weak = cx.weak_entity();
                cx.new(|cx| PeopleList::new(weak, hub, cx))
            })
            .clone();
        list.update(cx, |list, cx| list.pick_scope(scope, Some(chip), cx));
    }

    /// Types into People's search, for `--people-search`.
    #[cfg(feature = "gui-shot")]
    pub(super) fn people_search(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(list) = self.people_state.list.get().cloned() {
            list.update(cx, |list, cx| list.type_search(text, cx));
        }
    }

    /// Shows or hides the member list of the open conversation in the right pane.
    pub(super) fn toggle_members(&mut self, cx: &mut Context<Self>) {
        if self.right_kind() == Some(RightKind::Members) {
            self.close_right(None, cx);
            return;
        }
        let count = self.people_state.members.get().and_then(|members| members.read(cx).total());
        self.open_right(RightPane { kind: RightKind::Members, title: "Members".into(), count, body: draw_members }, cx);
    }

    /// The rail's avatar menu is opening: its head shows us, not a half-made edit.
    pub(super) fn own_menu_opened(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.people_state.status.get() {
            menu.update(cx, |menu, cx| menu.opened(cx));
        }
    }

    /// Our own presence, for the rail's avatar: the most available among the connected accounts.
    pub(super) fn own_presence(&self) -> Presence {
        let accounts = self.snapshot.as_ref().map(|snapshot| snapshot.accounts.as_slice()).unwrap_or_default();
        status::most_available(accounts.iter().filter(|own| own.link == Link::Connected).map(|own| own.presence))
    }

    /// A person's avatar with their picture and presence. `ring` is the opaque color behind it.
    #[allow(dead_code)]
    pub(super) fn person_avatar(&self, person: &Person, size: f32, ring: &Ring, cx: &mut Context<Self>) -> Div {
        person_avatar(&self.people_state.hub, person, size, ring, self.in_call(&person.key), cx)
    }
}

fn relate_failed(action: RelateAction, name: &str) -> String {
    match action {
        RelateAction::Add => format!("Can't send a friend request to {name}"),
        RelateAction::Accept => format!("Can't accept {name}"),
        RelateAction::Ignore => format!("Can't ignore {name}"),
        RelateAction::Cancel => format!("Can't cancel the request to {name}"),
        RelateAction::Remove => format!("Can't remove {name}"),
        RelateAction::Block => format!("Can't block {name}"),
        RelateAction::Unblock => format!("Can't unblock {name}"),
        RelateAction::IgnoreUser => format!("Can't ignore {name}"),
        RelateAction::UnignoreUser => format!("Can't stop ignoring {name}"),
    }
}

/// The other person of a direct conversation.
fn peer_of(conversation: &Conversation) -> Option<Key> {
    let peer = conversation.peer.as_ref()?;
    Some(Key { id: peer.clone(), ..conversation.key.clone() })
}

/// The avatar of a person: the picture when it is on disk, the tint until then, and the
/// presence shape on its corner. Bots never carry one.
fn person_avatar(hub: &Hub, person: &Person, size: f32, ring: &Ring, in_call: bool, cx: &mut gpui::App) -> Div {
    let picture = hub.person_picture(person, cx);
    // Only the profile card draws a person this large: there a moving picture plays as the
    // autoplay setting says; in a list, under the pointer.
    let play = if size >= info::profile::draw::AVATAR { Play::Inline } else { Play::Hover };
    let avatar = Avatar::new(&person.key, &person.name, size).image_at(picture).playing(play).build();
    let shape = match (person.bot, in_call) {
        (true, _) => None,
        (false, true) => Some(Shape::InCall),
        (false, false) => Shape::of(shown_presence(hub, person)),
    };
    let avatar = avatar.children(shape.and_then(|shape| presence::dot(shape, size, ring)));
    match hub.story_ring(&person.key) {
        Some(story_ring) => super::stories::wrap_avatar_ring(avatar, size, story_ring.has_unseen(), story_ring.close_friends),
        None => avatar,
    }
}

/// What is known now beats what the list said when it was read.
fn shown_presence(hub: &Hub, person: &Person) -> Presence {
    match hub.presence_of(&person.key) {
        Presence::Unknown => person.presence,
        known => known,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(account: &str, id: &str) -> Key {
        Key { network: Network::Discord, account: account.into(), id: id.into() }
    }

    fn row(account: &str, id: &str, kind: ConversationKind, peer: Option<&str>) -> Conversation {
        Conversation {
            key: key(account, id),
            kind,
            title: id.to_owned(),
            space: None,
            space_title: String::new(),
            group: None,
            group_title: String::new(),
            topic: String::new(),
            parent: None,
            root: None,
            position: 0,
            avatar: None,
            peer: peer.map(str::to_owned),
            unread: 0,
            mentions: 0,
            unread_reactions: 0,
            muted: false,
            starred: false,
            preview: String::new(),
            updated: 0,
            last_read: None,
            call: protocol::CallSupport::None,
            call_video: false,
            occupants: None,
            limit: 0,
            read_only: false,
            private: false,
            shared: false,
            encryption: protocol::Encryption::Unknown,
            draft: String::new(),
            folders: Vec::new(), archived: false, pin: None, hidden: false, followed: false, bot: false, meeting: false, special: Default::default(), mark: None, topic_icon: None, opted_out: false, quiet: false, preview_from: String::new(), preview_mine: false, seen: false, delivered: false, sending: false, max_file_bytes: 0, read_only_reason: String::new(), spam: false, rights: Default::default(), disappearing: None, moderate: false, can_pin: false, joined: true, slowmode_seconds: 0, slowmode_until: None, locked: false, age_restricted: false, tags: Vec::new(), message_count: 0, total_message_sent: 0, thumbnail: None, reaction: String::new(), owner: String::new(), voice_notes_forbidden: String::new(), pending_requests: 0,
        }
    }

    #[test]
    fn a_member_can_be_called_without_a_cached_direct_on_a_capable_account() {
        let person = Key { network: Network::Tiny, account: "capable".into(), id: "bea".into() };
        let scene = Scene { callable_accounts: vec![person.account()], ..Scene::default() };
        assert!(can_call(&scene, &person));
        assert!(!can_call(&Scene::default(), &person), "older servers offer no call");
        assert!(!can_call(&scene, &Key { account: "older".into(), ..person }), "another account's capability is irrelevant");
    }

    #[test]
    fn a_person_opens_the_direct_conversation_already_held_on_their_account() {
        use ConversationKind::{Direct, Group};
        let rows = [
            row("1", "group", Group, Some("ines")),
            row("2", "other-account", Direct, Some("ines")),
            row("1", "dm-kofi", Direct, Some("kofi")),
            row("1", "dm-ines", Direct, Some("ines")),
            row("1", "channel", ConversationKind::Channel, None),
        ];
        assert_eq!(existing_direct(&rows, &key("1", "ines")).map(|row| row.key.id.as_str()), Some("dm-ines"));
        assert_eq!(existing_direct(&rows, &key("2", "ines")).map(|row| row.key.id.as_str()), Some("other-account"));
        // Nobody to open: this is when `StartDirect` is asked.
        assert!(existing_direct(&rows, &key("1", "mara")).is_none());
        let slack = Key { network: Network::Slack, ..key("1", "ines") };
        assert!(existing_direct(&rows, &slack).is_none());
    }

    #[test]
    fn the_header_says_the_word_then_the_status_and_a_call_replaces_both() {
        assert_eq!(header_line("Online", "heads down until 4", false).as_deref(), Some("Online · heads down until 4"));
        assert_eq!(header_line("Away", "", false).as_deref(), Some("Away"));
        assert_eq!(header_line("", "On holiday", false).as_deref(), Some("On holiday"));
        assert_eq!(header_line("", "", false), None);
        assert_eq!(header_line("Do not disturb", "Presenting", true).as_deref(), Some("In a call"));
    }

    /// chatd reports the people in a Slack huddle as their conversation's occupants, the way it
    /// does a voice channel's. A huddle is not a call: "In a huddle" is said of them another way.
    #[test]
    fn a_slack_person_in_a_huddle_is_not_in_a_call() {
        let hub = Hub::default();
        let seated = |network: Network, id: &str| {
            protocol::Occupants {
                people: vec![protocol::Occupant {
                    person: Key { network, account: "acme".into(), id: id.into() },
                    name: id.into(),
                    avatar: None,
                    muted: false,
                    deafened: false,
                    server_muted: false,
                    server_deafened: false,
                    suppressed: false,
                    streaming: false,
                    camera: false,
                    speaking: false,
                    hand_raised: false,
                    is_channel: false,
                }],
                total: 1,
                ..Default::default()
            }
        };
        let in_slack = Key { network: Network::Slack, account: "acme".into(), id: "U0ANA".into() };
        hub.set_occupants(&Key { id: "C0GEN".into(), ..in_slack.clone() }, &seated(Network::Slack, "U0ANA"));
        assert!(hub.in_voice(&in_slack), "the hub files a huddle's people with a voice channel's");
        assert!(!in_voice(&hub, &in_slack), "which is not a call");

        let in_tiny = Key { network: Network::Tiny, account: "acme".into(), id: "bea".into() };
        hub.set_occupants(&Key { id: "room".into(), ..in_tiny.clone() }, &seated(Network::Tiny, "bea"));
        assert!(in_voice(&hub, &in_tiny), "a voice channel's people are in a call, as before");
    }

    #[test]
    fn online_is_green_and_a_call_replaces_the_status() {
        let online = peer_words(Presence::Online, Network::Tiny, "", false).unwrap();
        assert_eq!((online.word, online.tone, online.extra.as_str()), ("Online", theme::online(), ""));
        let noted = peer_words(Presence::Online, Network::Tiny, "heads down until 4", false).unwrap();
        assert_eq!(noted.extra, "heads down until 4");
        assert_eq!(noted.tone, theme::online());
        let calling = peer_words(Presence::Dnd, Network::Tiny, "Presenting", true).unwrap();
        assert_eq!((calling.word, calling.extra.as_str()), ("In a call", ""));
        assert_eq!(calling.tone, theme::online());
        assert_eq!(peer_words(Presence::Offline, Network::Tiny, "", false).unwrap().tone, theme::text_faint());
        assert!(peer_words(Presence::Unknown, Network::Tiny, "  ", false).is_none());
    }
}
