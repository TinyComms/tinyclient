//! A Tiny server, laid out as Discord lays out a server and with voice controls as TeamSpeak has
//! them (`docs/design/10-tiny-server.md`).
//!
//! - The sidebar is the server's column (`column`): a header with the server's name, icon and
//!   menu, the channel list in folding categories with who sits in each call, and the user
//!   panel at its foot (`panel`), under the call dock while a call is up.
//! - The pane is the server's home (`home`) with no channel picked, else the channel (`channel`):
//!   its header and a stage of tiles. The member list (`members`) sits beside it and toggles.
//! - Whatever floats is drawn by `tiny_layer`: the person, channel and header menus (`menus`),
//!   the modals (`modals`), the hover card, the connection popover, and Server Settings
//!   (`settings`), a full-window overlay. An owner of a server nobody has set up is asked about
//!   it first, on a page over all of these (`setup`).
//!
//! What this account may do decides what is drawn (`model`): a control the account cannot use is
//! absent, never disabled. On a server older than roles and capabilities, every check falls back
//! to the saved role and only what that server knows is offered. Changes arrive from chatd's live
//! socket (`Change::Tiny`, `Occupants`, `Presence`); nothing here polls, except the connection
//! numbers while a call is up.

pub(super) mod channel;
pub(super) mod column;
pub(super) mod feed;
mod home;
mod layer;
mod loading;
mod look;
pub(in crate::gui) mod members;
mod menus;
mod messages;
mod modals;
pub(super) mod model;
pub(in crate::gui) mod pane;
pub(super) mod panel;
mod said;
pub(super) mod settings;
mod setup;
mod share;

use super::input::{InputEvent, InputKey, TextInput};
use super::sidebar::Mode;
use super::state::Shell;
use crate::client::ask;
use crate::gui::call::health;
use gpui::{prelude::*, Bounds, ClipboardItem, Context, Entity, Focusable, PathPromptOptions, Pixels, Point, Task, Window};
use protocol::{AccountKey, CallStats, Change, Key, Link, Network, Presence, Request, Response, TinyCommunity};
use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::io;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How long the pointer rests on someone before their card shows.
const CARD_REST: Duration = Duration::from_millis(280);

/// Shown when the server's token cannot be wrapped with this server's address.
const UNMADE: &str = "The invite could not be made into a code.";
const ROOM_NAME_SIZE: &str = "A name is 1 to 80 characters.";
/// How often the connection's numbers are read while a call is up.
const STATS_EVERY: Duration = Duration::from_secs(1);

/// What floats over the window: one at a time.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::gui) enum Float {
    /// The server header's menu.
    Header,
    Person { user_id: String, at: Point<Pixels> },
    Channel { room_id: String, at: Point<Pixels> },
    TextChannel { id: String, at: Point<Pixels> },
    /// A category's header; `key` is its id, or empty for the rooms in none.
    Category { key: String, at: Point<Pixels> },
    /// The connection's numbers, over the user panel.
    Stats,
}

/// A person menu's submenu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sub {
    Move,
    Timeout,
    Roles,
}

/// What kind of channel the Create channel modal is making.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NewChannelKind {
    Text,
    Voice,
}

/// The modal on show.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Modal {
    Invite,
    /// The code made, shown once: the paste, the server it opens, and its terms in words.
    Code { paste: String, origin: String, terms: String, role: String },
    Kick(String),
    Ban(String),
    DeleteRoom(String),
    DeleteChannel(String),
    DeleteCategory(String),
    /// A new channel (text or voice), in this category.
    NewChannel {
        category: Option<String>,
        kind: NewChannelKind,
        e2ee: bool,
    },
    RenameRoom(String),
    EditChannel(String),
    NewCategory,
    Profile(String),
    /// Signing out of the server: the encrypted history kept on this device (the default) or
    /// erased.
    SignOut {
        erase: bool,
    },
    /// Permanently deleting this account on the server, the server's name typed first.
    DeleteAccount,
    /// Reporting a message, member, or channel on a Tiny server (`POST /v1/reports`).
    Report {
        account: AccountKey,
        kind: String,
        target_id: String,
        label: String,
        /// Decrypted text of the message, sent only when `include_evidence` is ticked.
        message_text: Option<String>,
        category: &'static str,
        include_evidence: bool,
    },
    /// Server Settings' confirmations.
    DeleteRole(String),
    KickMany(Vec<String>),
    Unban(String),
    /// Every invite this account may revoke; `typed` asks for the server's name first.
    RevokeInvites {
        typed: bool,
    },
    /// Ownership to this member, the server's name typed first.
    Transfer(String),
    SignOutEverywhere,
    /// What to share in a call: a screen or a window.
    Share,
    /// Passkey links for members, made from setup: who is ticked, then the links the server
    /// made, shown once. They are dropped when it closes and never written anywhere.
    PasskeyLinks { picked: Vec<String>, links: Vec<protocol::TinyClaimLink>, busy: bool, error: Option<String> },
    /// A fresh set of this account's recovery codes, shown once. They live only here, go when it
    /// closes, and are never written anywhere.
    RecoveryCodes(Vec<String>),
    /// One of this account's passkeys, to remove, by id, with its name for the words.
    RemovePasskey { id: String, label: String },
    /// Pick a member of this server to open a direct message with.
    NewDirect,
}

impl Modal {
    /// It shows something that is gone once it closes (recovery codes, passkey links made), so a
    /// stray click on the scrim does not close it: only its own Done or Close does, or Escape.
    pub(super) fn holds_secrets(&self) -> bool {
        match self {
            Modal::RecoveryCodes(_) => true,
            Modal::PasskeyLinks { links, .. } => !links.is_empty(),
            _ => false,
        }
    }
}

/// The invite being made.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct InviteDraft {
    pub roles: Vec<String>,
    pub uses: Option<u32>,
    pub expiry: Option<u32>,
    /// On a server without invite options: `member` or `admin`.
    pub legacy_role: &'static str,
}

impl Default for InviteDraft {
    fn default() -> InviteDraft {
        InviteDraft { roles: Vec::new(), uses: Some(1), expiry: Some(604_800), legacy_role: "member" }
    }
}

/// Something dragged in the channel list.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Dragged {
    Person {
        user_id: String,
        name: String,
    },
    Room {
        room_id: String,
        name: String,
    },
    Channel {
        channel_id: String,
        name: String,
    },
    Category {
        category_id: String,
        name: String,
    },
    /// A role in Server Settings › Roles.
    Role {
        role_id: String,
        name: String,
    },
}

/// At most one read and one trailing refresh for a burst. A write that
/// completes during a read stays busy until a later read has seen it.
#[derive(Default)]
struct PageReads {
    active: bool,
    pending: Option<Option<u64>>,
}

impl PageReads {
    fn begin(&mut self, action: Option<u64>) -> bool {
        if self.active {
            self.pending = Some(action.or(self.pending.flatten()));
            return false;
        }
        self.active = true;
        true
    }

    fn finish(&mut self) -> Option<Option<u64>> {
        self.active = false;
        self.pending.take()
    }
}

/// What the server page holds. An invite's token stays until Done and is never logged.
pub struct State {
    seen: bool,
    pub(crate) account: Option<AccountKey>,
    load_epoch: u64,
    action_epoch: u64,
    reads: PageReads,
    retry_count: u8,
    pub(crate) community: Option<TinyCommunity>,
    /// `community` is chatd's kept copy: the server has not answered yet. What changes the server
    /// waits, as a role list built on an old page would undo what others did since.
    kept: bool,
    error: Option<String>,
    busy: bool,
    /// The action whose buttons stay quiet until a read started after it returns. Any such read
    /// will do: a live update's read can overtake the action's own and drop its answer.
    clears_busy: Option<u64>,
    /// A mute, deafen, or role was drawn on the page before the server confirmed it. A refusal
    /// reads the page again so the draw does not stick.
    drawn_ahead: bool,
    /// A join or leave is with the server. It has its own quiet.
    call_busy: bool,
    call_epoch: u64,
    /// When chatd was last told a call may come soon (`Request::CallWarm`).
    warmed: Option<Instant>,
    /// What the server said no to, under the channel.
    pub(in crate::gui) call_error: Option<String>,

    /// The voice room on show. Without one, a phone shows its server tab.
    pub(in crate::gui) channel: Option<String>,
    phone_tab: pane::PhoneTab,
    /// A room deep link waiting for its server page to finish loading.
    pending_room_link: Option<(AccountKey, String)>,
    /// The share picker's screens and windows, `None` while `mediad --screens` looks.
    screens: Option<Vec<protocol::ScreenSource>>,
    /// The picker shows windows, not screens.
    screen_windows: bool,
    /// The one picked in the picker, by id.
    screen_pick: Option<String>,
    /// Invalidates a previous asynchronous enumeration when the picker is reopened.
    screen_request: u64,
    share_resolution: protocol::ShareResolution,
    share_fps: u32,
    share_advanced: bool,
    /// How much the share spends, as the picker has it. Kept for the next share.
    share_quality: protocol::ShareQuality,
    /// Whether my share shows my pointer, as the picker has it. Kept for the next share.
    share_cursor: bool,
    /// Whether my share sends the screen's sound. Kept for the next share. A phone never offers it.
    pub(in crate::gui) share_sound: bool,
    /// Whether a small preview of my share is posted outside the encrypted stream. A phone sends none.
    pub(in crate::gui) share_preview: bool,
    /// What my share sends, as the picker listed it, for my own stream's tile.
    pub(in crate::gui) shared: Option<protocol::ScreenSource>,
    /// Categories folded, by key ([`model::LOOSE`] for the rooms in none).
    folded: HashSet<String>,
    /// Voice rooms whose seat list is expanded past [`model::SIDEBAR_SEAT_CAP`].
    expanded_rooms: HashSet<String>,
    members_open: bool,
    /// The People drawer shows all of this server's DMs, not just the newest few.
    pub(in crate::gui) directs_expanded: bool,
    /// The drawer was asked for by hand where it does not fit beside the pane: it replaces the pane.
    pub(in crate::gui) drawer_asked: bool,
    /// The Home timeline's filter chip.
    pub(super) home_filter: home::Filter,

    float: Option<Float>,
    menu_popup: super::menu_popup::Popup,
    sub: Option<Sub>,
    /// Where the submenu's item was drawn, so the submenu opens beside it.
    sub_anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    modal: Option<Modal>,
    modal_error: Option<String>,
    /// The hover card: whose, and what the pointer rests on.
    pub(in crate::gui) card: Option<(String, layer::Near)>,
    /// The card about to show, and when the last one went: the first waits for the pointer to
    /// rest, the next person's is there at once.
    card_wait: Option<(String, Task<()>)>,
    card_left: Option<Instant>,
    invite: InviteDraft,
    ban_days: Option<u32>,
    copied: bool,

    /// Mute and deafen chosen while not in a call, for the next one.
    preset: (bool, bool),
    /// The call the presets were last sent to.
    applied: Option<Key>,

    stats: Option<CallStats>,
    /// The poll before `stats`, so the audio counters (counts over the whole call) can be read
    /// as what grew in the last second.
    stats_before: Option<CallStats>,
    /// The last minute of ping and receive bitrate for Call health's time graph.
    stats_chart: VecDeque<health::ChartSample>,
    stats_tab: panel::StatsTab,
    /// The polls over the last several seconds: what the bars and the numbers show.
    steady: health::Steady,
    /// Why there are no numbers, when mediad said.
    stats_note: Option<String>,
    stats_task: Option<Task<()>>,

    name_input: Entity<TextInput>,
    topic_input: Entity<TextInput>,
    label_input: Entity<TextInput>,
    reason_input: Entity<TextInput>,
    search_input: Entity<TextInput>,
    /// A phone's "Find in <server>", under its tabs.
    find_input: Entity<TextInput>,
    new_direct_input: Entity<TextInput>,
    /// Who is ticked on a phone's New message page, by id, in the order they were ticked.
    new_direct_picks: Vec<String>,
    /// Last-read encryption status for an account, used by the Create channel modal.
    e2ee_status: Option<(AccountKey, protocol::E2eeStatus)>,

    /// Server Settings, while open.
    pub(in crate::gui) settings: Option<settings::Overlay>,
    settings_fields: settings::Fields,
    /// First-run setup, for owners, and the form Server Settings › Privacy shares with it.
    setup: setup::State,

    /// This account's own passkeys, for Server Settings › Sign-in.
    passkeys: settings::Passkeys,
}

impl State {
    pub(super) fn new(cx: &mut Context<Shell>) -> State {
        let name_input = cx.new(|cx| TextInput::new("Name", cx));
        let topic_input = cx.new(|cx| TextInput::new("Topic (optional)", cx));
        let label_input = cx.new(|cx| TextInput::new("Who it's for (optional)", cx));
        let reason_input = cx.new(|cx| TextInput::new("Reason (optional, goes in the audit log)", cx));
        let search_input = cx.new(|cx| TextInput::new("Find someone", cx));
        let find_input = cx.new(|cx| TextInput::new("Find", cx));
        let new_direct_input = cx.new(|cx| TextInput::new("Search members", cx));
        for input in [&name_input, &topic_input] {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.submit_name(cx),
                InputEvent::Changed => {
                    this.tiny_state.modal_error = None;
                    cx.notify();
                }
            })
            .detach();
        }
        for input in [&name_input, &topic_input, &label_input, &reason_input, &new_direct_input] {
            cx.subscribe(input, |this, _, event: &InputKey, cx| {
                if *event == InputKey::Escape {
                    this.close_modal(cx);
                }
            })
            .detach();
        }
        cx.subscribe(&find_input, |this, _, event: &InputKey, cx| {
            if *event == InputKey::Escape {
                this.tiny_clear_find(cx);
            }
        })
        .detach();
        for input in [&search_input, &find_input, &new_direct_input] {
            cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Changed) {
                    cx.notify();
                }
            })
            .detach();
        }
        let settings_fields = settings::Fields::new(cx);
        State {
            seen: false,
            account: None,
            load_epoch: 0,
            action_epoch: 0,
            reads: PageReads::default(),
            retry_count: 0,
            community: None,
            kept: false,
            error: None,
            busy: false,
            clears_busy: None,
            drawn_ahead: false,
            call_busy: false,
            call_epoch: 0,
            warmed: None,
            call_error: None,
            channel: None,
            phone_tab: pane::PhoneTab::default(),
            pending_room_link: None,
            screens: None,
            screen_windows: false,
            screen_pick: None,
            screen_request: 0,
            share_resolution: protocol::ShareResolution::default(),
            share_fps: 60,
            share_advanced: false,
            share_quality: protocol::ShareQuality::default(),
            share_cursor: true,
            // A Linux portal can select a window after this picker. System sound is opt-in.
            share_sound: !cfg!(target_os = "linux"),
            share_preview: true,
            shared: None,
            folded: HashSet::new(),
            expanded_rooms: HashSet::new(),
            members_open: true,
            directs_expanded: false,
            drawer_asked: false,
            home_filter: home::Filter::default(),
            float: None,
            menu_popup: Default::default(),
            sub: None,
            sub_anchor: Rc::default(),
            modal: None,
            modal_error: None,
            card: None,
            card_wait: None,
            card_left: None,
            invite: InviteDraft::default(),
            ban_days: Some(7),
            copied: false,
            preset: (false, false),
            applied: None,
            stats: None,
            stats_before: None,
            stats_chart: VecDeque::new(),
            stats_tab: panel::StatsTab::default(),
            steady: health::Steady::default(),
            stats_note: None,
            stats_task: None,
            name_input,
            topic_input,
            label_input,
            reason_input,
            search_input,
            find_input,
            new_direct_input,
            new_direct_picks: Vec::new(),
            e2ee_status: None,
            settings: None,
            settings_fields,
            setup: setup::State::default(),
            passkeys: settings::Passkeys::default(),
        }
    }

    /// Everything that belongs to one server's page, when another is shown.
    fn forget_page(&mut self) {
        self.load_epoch += 1;
        self.reads = PageReads::default();
        self.retry_count = 0;
        self.community = None;
        self.kept = false;
        self.error = None;
        self.channel = None;
        self.phone_tab = pane::PhoneTab::default();
        self.directs_expanded = false;
        self.drawer_asked = false;
        self.home_filter = home::Filter::default();
        self.call_error = None;
        self.drawn_ahead = false;
        self.float = None;
        self.sub = None;
        self.modal = None;
        self.modal_error = None;
        self.card = None;
        self.card_wait = None;
        self.settings = None;
        self.setup = setup::State::default();
        self.passkeys = settings::Passkeys::default();
    }

    /// Nothing that changes the server can be sent now.
    pub(super) fn quiet(&self) -> bool {
        self.busy || self.kept
    }

    pub(super) fn members_open(&self) -> bool {
        self.members_open
    }

    pub(super) fn set_members_open(&mut self, open: bool) {
        self.members_open = open;
    }

    pub(in crate::gui) fn channel(&self) -> Option<String> {
        self.channel.clone()
    }
}

/// The server on show. The one already open stays, including while it is still connecting.
/// Otherwise the first connected server, then any Tiny server that is still signed in.
fn preferred_tiny(accounts: &[(AccountKey, Link)], current: Option<&AccountKey>) -> Option<AccountKey> {
    let signed_in = |key: &AccountKey, link: Link| key.network == Network::Tiny && link != Link::SignedOut;
    if let Some(current) = current {
        if accounts.iter().any(|(key, link)| key == current && signed_in(key, *link)) {
            return Some(current.clone());
        }
    }
    accounts
        .iter()
        .find(|(key, link)| key.network == Network::Tiny && *link == Link::Connected)
        .or_else(|| accounts.iter().find(|(key, link)| signed_in(key, *link)))
        .map(|(key, _)| key.clone())
}

/// chatd's kept copy of `asked`'s page is drawn only while that server is still the one on show
/// and has no page: a page already there is as new, or the server's own.
fn kept_page_fits(shown: Option<&AccountKey>, asked: &AccountKey, has_page: bool) -> bool {
    shown == Some(asked) && !has_page
}

/// An explicit server selection preserves a conversation only on the chosen server.
fn navigate_to_server(mode: &Mode, open: Option<&Key>, account: &AccountKey) -> bool {
    !matches!(mode, Mode::Network(Network::Tiny)) || open.is_some_and(|key| key.account() != *account)
}

/// A join in flight does not swallow a leave. The leave is the cancel.
/// How often chatd is told a call may come soon, while a place that can call stays open.
const WARM_EVERY: Duration = Duration::from_secs(4 * 60);

pub(crate) fn call_accepts(busy: bool, leave: bool) -> bool {
    !busy || leave
}

/// The drawer belongs to a Tiny server's own screens: its home, its channels, its direct
/// messages. Any other network's conversation has none.
fn drawer_context(mode: &Mode, open: Option<&protocol::Conversation>) -> bool {
    matches!(mode, Mode::Network(Network::Tiny)) && open.is_none_or(|open| open.key.network == Network::Tiny)
}

/// The narrowest the pane may get before the drawer gives way to it.
pub(in crate::gui) const DRAWER_MAIN_MIN: f32 = crate::gui::layout::CONVERSATION_MIN;

/// `width` is what the pane and the drawer share.
pub(in crate::gui) fn drawer_fits(width: f32) -> bool {
    width - members::MEMBERS_WIDTH >= DRAWER_MAIN_MIN
}

/// Why Join cannot be pressed now.
fn join_blocked(live: bool, media: &str) -> Option<&'static str> {
    match media {
        _ if !live => Some("Tiny server isn't connected. Join once it is."),
        "down" => Some("This server's audio is down. Try again later."),
        _ => None,
    }
}

/// The key of a Tiny person, for their avatar's tint and picture.
fn person_key(account: &AccountKey, user_id: &str) -> Key {
    Key { network: Network::Tiny, account: account.account.clone(), id: user_id.to_owned() }
}

/// The page as the panes use it: the community, and the facts every pane asks.
pub(in crate::gui) struct Page<'a> {
    pub community: &'a TinyCommunity,
    pub account: &'a AccountKey,
    pub may: model::May,
    /// The live socket is up: presence and seats are current.
    pub live: bool,
    pub me: &'a str,
    /// The room whose call I am in, if any.
    pub mine: Option<&'a str>,
    /// The server's audio is up: a join is a call with sound.
    pub audio: bool,
    pub name: String,
    /// The server's picture as its network's list has it, for a server that sends none here.
    pub space_icon: Option<std::path::PathBuf>,
}

impl Page<'_> {
    pub fn online(&self, user_id: &str) -> Option<Presence> {
        self.live.then(|| if self.community.online.iter().any(|id| id == user_id) { Presence::Online } else { Presence::Offline })
    }

    pub fn key(&self, user_id: &str) -> Key {
        person_key(self.account, user_id)
    }

    pub fn icon(&self) -> Option<std::path::PathBuf> {
        self.community.server.as_ref().map(|server| server.icon_path.clone()).filter(|path| !path.is_empty()).map(std::path::PathBuf::from).or_else(|| self.space_icon.clone())
    }

    /// Their picture on disk, once chatd has fetched it.
    pub fn picture(&self, user_id: &str) -> Option<std::path::PathBuf> {
        self.community.member(user_id).map(|member| member.avatar_path.clone()).filter(|path| !path.is_empty()).map(std::path::PathBuf::from)
    }
}

impl Shell {
    /// Loads the server when the window is actually showing it, and again the next time it is.
    /// Each frame, too: a Tiny call that just began gets its volumes and presets, and the
    /// connection's numbers are read while one is up.
    pub(super) fn note_tiny_page(&mut self, cx: &mut Context<Self>) {
        self.note_tiny_call(cx);
        if let Some(account) = self.tiny_server_active() {
            if self.tiny_state.seen && self.tiny_state.account.as_ref() == Some(&account) {
                return;
            }
            self.tiny_state.seen = true;
            // Arriving at a server opens its People drawer, wherever it was last put away.
            self.tiny_state.members_open = true;
            self.tiny_state.drawer_asked = false;
            // Opening the server again asks the owner again what they put off.
            self.tiny_state.setup.put_off_ends();
            self.fetch(account, None, cx);
            return;
        }
        self.tiny_state.seen = false;
        // Returning to an Inbox conversation after leaving it starts a fresh
        // attempt even when the last delayed retry expired off screen.
        if self.tiny_state.error.is_some() && !self.open.as_ref().is_some_and(|key| Some(&key.account()) == self.tiny_state.account.as_ref()) {
            self.tiny_state.error = None;
            self.tiny_state.retry_count = 0;
        }
        self.warm_tiny_conversation(cx);
    }

    /// A Tiny conversation is open and the server home is not. The header still needs that
    /// member's picture and role, which are on the same page the server home reads. Loaded
    /// once. The header draws the picture and the role name, never the email.
    fn warm_tiny_conversation(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()) else {
            return;
        };
        if open.key.network != Network::Tiny {
            return;
        }
        let account = open.key.account();
        if self.tiny_state.account.as_ref() == Some(&account)
            && ((self.tiny_state.community.is_some() && !self.tiny_state.kept) || self.tiny_state.reads.active || self.tiny_state.error.is_some()) {
            return;
        }
        self.fetch(account, None, cx);
    }

    /// Their picture on disk, once the server page has fetched it. Nothing is logged.
    /// Named apart from the channel strip's `tiny_picture`, which draws a call.
    pub(in crate::gui) fn tiny_member_picture(&self, account: &AccountKey, user_id: &str) -> Option<std::path::PathBuf> {
        if account.network != Network::Tiny || user_id.is_empty() {
            return None;
        }
        let community = self.tiny_state.community.as_ref().filter(|_| self.tiny_state.account.as_ref() == Some(account))?;
        community.member(user_id).map(|member| member.avatar_path.clone()).filter(|path| !path.is_empty()).map(std::path::PathBuf::from)
    }

    /// The server's own page (home or a voice channel) is what the pane shows. `seen` also holds
    /// while a Tiny conversation is open, so the page is not drawn over it.
    pub(super) fn tiny_open(&self) -> bool {
        (self.tiny_state.seen && self.snapshot.as_ref().is_none_or(|snapshot| snapshot.open.is_none())) || loading::shot_loading()
    }

    /// The server the page is showing, when one has been chosen.
    pub(super) fn tiny_account(&self) -> Option<&AccountKey> {
        self.tiny_state.account.as_ref()
    }

    /// The server this window is on: its home or a voice channel, a text channel or a direct
    /// message of it. A Tiny conversation names its own server.
    fn tiny_server_active(&self) -> Option<AccountKey> {
        if self.shown().empty_state().is_some() {
            return None;
        }
        if !matches!(self.sidebar_state.mode, Mode::Network(Network::Tiny)) {
            return None;
        }
        let snapshot = self.snapshot.as_ref()?;
        let accounts: Vec<(AccountKey, Link)> = snapshot.accounts.iter().map(|status| (status.key.clone(), status.link)).collect();
        match snapshot.open.as_ref() {
            None => preferred_tiny(&accounts, self.tiny_state.account.as_ref()),
            Some(open) if open.key.network == Network::Tiny => {
                let account = open.key.account();
                accounts.iter().any(|(key, link)| *key == account && *link != Link::SignedOut).then_some(account)
            }
            Some(_) => None,
        }
    }

    /// Both the rail and the header select a destination. Background account updates
    /// only change the preference and must not navigate away from another network.
    pub(in crate::gui) fn switch_tiny_server(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        if navigate_to_server(&self.sidebar_state.mode, self.open.as_ref(), &account) {
            self.go(Mode::Network(Network::Tiny), cx);
        }
        self.prefer_tiny(account, cx);
    }

    /// Remembers which server the page shows. When the page is up, it loads that server now.
    pub(in crate::gui) fn prefer_tiny(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        if self.tiny_state.account.as_ref() == Some(&account) && ((self.tiny_state.community.is_some() && !self.tiny_state.kept) || self.tiny_state.reads.active) {
            return;
        }
        let showing = matches!(self.sidebar_state.mode, Mode::Network(Network::Tiny)) && self.snapshot.as_ref().is_some_and(|snapshot| snapshot.open.is_none());
        if showing {
            self.tiny_state.seen = true;
            self.tiny_state.members_open = true;
            self.tiny_state.drawer_asked = false;
            self.tiny_state.setup.put_off_ends();
            self.fetch(account, None, cx);
        } else {
            self.tiny_state.account = Some(account);
            self.tiny_state.seen = false;
            self.tiny_state.forget_page();
        }
    }

    /// An attention banner belongs to one server. Reload it even if its home is cached:
    /// the core's Look action reconnects a session replaced by another device.
    pub(in crate::gui) fn tiny_reconnect(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        if account.network != Network::Tiny { return; }
        self.go(Mode::Network(Network::Tiny), cx);
        self.tiny_state.seen = true;
        self.fetch(account, None, cx);
    }

    /// The name of the Tiny room `key` names, and its server's, for the call dock.
    pub(super) fn tiny_room(&self, key: &Key) -> Option<(String, String)> {
        let community = self.tiny_state.community.as_ref().filter(|_| self.tiny_state.account.as_ref() == Some(&key.account()))?;
        let room = community.rooms.iter().find(|room| room.id == key.id)?;
        let account = self.snapshot.as_ref().and_then(|snapshot| snapshot.account(&key.account()).map(|status| status.name.clone())).unwrap_or_default();
        Some((room.name.clone(), model::server_name(community, &account)))
    }

    /// The Tiny server's column is on show with this call's server: its user panel holds mute
    /// and deafen, so the dock above it need only say where the call is.
    pub(in crate::gui) fn tiny_column_has(&self, key: &Key) -> bool {
        matches!(self.sidebar_state.mode, Mode::Network(Network::Tiny)) && self.tiny_state.account.as_ref() == Some(&key.account()) && self.tiny_state.community.is_some()
    }

    fn tiny_live(&self) -> bool {
        self.tiny_state.account.as_ref().is_some_and(|account| {
            self.snapshot.as_ref().is_some_and(|snapshot| snapshot.accounts.iter().any(|status| &status.key == account && status.link == Link::Connected))
        })
    }

    /// The Tiny call on show, if this server has one, in whatever state: its room.
    pub(in crate::gui) fn tiny_call(&self) -> Option<protocol::Call> {
        let account = self.tiny_state.account.as_ref()?;
        self.call_shown(self.snapshot.as_ref()?).filter(|call| {
            call.conversation.account() == *account && self.tiny_room(&call.conversation).is_some()
        })
    }

    /// The same, but only chatd's own word: not a join this window drew as Connecting before
    /// chatd had one. Mute, deafen and the stats poll speak to chatd's call, so they use this.
    fn tiny_call_chatd(&self) -> Option<protocol::Call> {
        let account = self.tiny_state.account.as_ref()?;
        let call = self.snapshot.as_ref()?.call.clone()?;
        (call.conversation.account() == *account && self.tiny_room(&call.conversation).is_some()).then_some(call)
    }

    /// Where a made-up call of `--shot` goes: the room I sit in, else the first.
    #[cfg(feature = "gui-shot")]
    pub(super) fn tiny_shot_room(&self) -> Option<Key> {
        let page = self.tiny_page_facts()?;
        let room = page.mine.map(str::to_owned).or_else(|| page.community.rooms.first().map(|room| room.id.clone()))?;
        Some(Key { network: Network::Tiny, account: page.account.account.clone(), id: room })
    }

    /// Everyone but me seated in `room`, with their names: a made-up call's roster.
    #[cfg(feature = "gui-shot")]
    pub(in crate::gui) fn tiny_shot_others(&self, room: &str) -> Vec<(String, String)> {
        let Some(page) = self.tiny_page_facts() else {
            return Vec::new();
        };
        let seats = page.community.rooms.iter().find(|r| r.id == room).map(|r| r.participants.as_slice()).unwrap_or_default();
        seats.iter().filter(|seat| seat.user_id != page.me).map(|seat| (seat.user_id.clone(), model::name_by_id(page.community, &seat.user_id))).collect()
    }

    /// The page, when it has loaded.
    pub(in crate::gui) fn tiny_page_facts(&self) -> Option<Page<'_>> {
        if loading::shot_loading() {
            return None;
        }
        let community = self.tiny_state.community.as_ref()?;
        let account = self.tiny_state.account.as_ref()?;
        let me = if community.me.is_empty() { account.account.as_str() } else { community.me.as_str() };
        let mine = community.rooms.iter().find(|room| room.participants.iter().any(|seat| seat.user_id == me)).map(|room| room.id.as_str());
        let account_name = self.snapshot.as_ref().and_then(|snapshot| snapshot.account(account).map(|status| status.name.clone())).unwrap_or_default();
        Some(Page {
            community,
            account,
            may: model::may(community),
            live: self.tiny_live(),
            me,
            mine,
            audio: community.media == "up",
            name: model::server_name(community, &account_name),
            space_icon: self.spaces.iter().find(|space| space.key.id == "server" && space.key.account() == *account).and_then(|space| self.media_path(&space.key, space.icon.as_ref())),
        })
    }

    /// `clear_busy` is the action whose button stays quiet until this read, or a later one, returns.
    fn fetch(&mut self, account: AccountKey, clear_busy: Option<u64>, cx: &mut Context<Self>) {
        let switched = self.tiny_state.account.as_ref() != Some(&account);
        if switched {
            self.tiny_state.forget_page();
            self.tiny_state.members_open = true;
            self.tiny_state.drawer_asked = false;
            self.tiny_state.invite = InviteDraft::default();
            self.tiny_state.action_epoch += 1;
            self.tiny_state.busy = false;
            self.tiny_state.clears_busy = None;
            self.tiny_state.call_epoch += 1;
            self.tiny_state.call_busy = false;
            self.call_state.connecting = None;
        }
        self.tiny_state.account = Some(account.clone());
        if !self.tiny_state.reads.begin(clear_busy) { return; }
        self.tiny_state.error = None;
        if clear_busy.is_some() {
            self.tiny_state.clears_busy = clear_busy;
        }
        self.tiny_state.load_epoch += 1;
        let epoch = self.tiny_state.load_epoch;
        if self.tiny_state.community.is_none() {
            let asked = account.clone();
            let request = Request::TinyCommunity { account: account.clone(), cached: true };
            self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
                if let Ok(Response::TinyCommunity { community }) = answer {
                    if kept_page_fits(this.tiny_state.account.as_ref(), &asked, this.tiny_state.community.is_some()) {
                        this.tiny_kept_loaded(community, cx);
                    }
                }
            });
        }
        self.off_thread(cx, move || ask(&Request::TinyCommunity { account, cached: false }), move |this, answer, cx| {
            if this.tiny_state.load_epoch != epoch {
                return;
            }
            let pending = this.tiny_state.reads.finish();
            if let Some(action) = this.tiny_state.clears_busy.take() {
                if this.tiny_state.action_epoch == action {
                    this.tiny_state.busy = false;
                }
            }
            match answer {
                Ok(Response::TinyCommunity { community }) => {
                    if community.unavailable.is_empty() {
                        this.tiny_state.retry_count = 0;
                    }
                    this.tiny_state.error = None;
                    this.tiny_loaded(community, cx);
                }
                Ok(Response::Error { detail, .. }) => this.tiny_state.error = Some(detail),
                Ok(_) => this.tiny_state.error = Some(crate::client::OTHER_ANSWER.to_owned()),
                Err(err) => this.tiny_state.error = Some(crate::client::trouble_words("tiny", &err)),
            }
            if let Some(account) = this.tiny_state.account.clone() {
                if let Some(action) = pending {
                    this.fetch(account, action, cx);
                } else if this.tiny_state.error.is_some() && this.tiny_state.retry_count < 3 {
                    let delay = Duration::from_secs(2 << this.tiny_state.retry_count);
                    this.tiny_state.retry_count += 1;
                    cx.spawn(async move |weak, cx| {
                        cx.background_executor().timer(delay).await;
                        let _ = weak.update(cx, |shell, cx| {
                            let visible = shell.tiny_state.seen || shell.open.as_ref().is_some_and(|key| key.account() == account);
                            if visible && shell.tiny_state.load_epoch == epoch && shell.tiny_state.error.is_some() {
                                shell.fetch(account, None, cx);
                            }
                        });
                    }).detach();
                }
            }
            cx.notify();
        });
    }

    /// chatd's kept copy, drawn until the server answers. It only draws: what a first page starts
    /// (setup, settings, a room link, a call warmed) waits for the server's own.
    fn tiny_kept_loaded(&mut self, community: TinyCommunity, cx: &mut Context<Self>) {
        if let Some(account) = self.tiny_state.account.as_ref() {
            self.people_state.hub().learn_tiny_pictures(account, &community.members);
        }
        self.tiny_state.community = Some(community);
        self.tiny_state.kept = true;
        self.tiny_clear_find(cx);
        self.tiny_find_named(cx);
        cx.notify();
    }

    fn tiny_find_named(&mut self, cx: &mut Context<Self>) {
        if let Some(name) = self.tiny_page_facts().map(|page| page.name) {
            self.tiny_state.find_input.update(cx, |input, _| input.set_placeholder(format!("Find in {name}")));
        }
    }

    /// A fresh read of the page. What it no longer has goes from the panes and menus with it.
    fn tiny_loaded(&mut self, mut community: TinyCommunity, cx: &mut Context<Self>) {
        if !community.unavailable.is_empty() {
            self.tiny_state.error = Some(format!("Couldn't refresh {}.", community.unavailable.join(", ")));
            if community.unavailable.iter().any(|list| list == "channels") {
                if let Some(previous) = &self.tiny_state.community {
                    community.channels.clone_from(&previous.channels);
                }
            }
        }
        let had_channel = |id: &str| {
            self.tiny_state
                .community
                .as_ref()
                .is_some_and(|prev| prev.channels.iter().any(|ch| ch.id == id))
        };
        let channel_gone = |id: &String| community.channels.iter().all(|ch| &ch.id != id);
        if let (Some(account), Some(open)) = (self.tiny_state.account.as_ref(), self.open.as_ref()) {
            if open.network == Network::Tiny && open.account == account.account && had_channel(&open.id) && channel_gone(&open.id) {
                self.clear_open(cx);
            }
        }
        let state = &mut self.tiny_state;
        let room_gone = |id: &String| community.rooms.iter().all(|room| &room.id != id);
        let person_gone = |id: &String| community.members.iter().all(|member| &member.user_id != id);
        if state.channel.as_ref().is_some_and(room_gone) {
            state.channel = None;
            state.call_error = None;
        }
        let stale = match &state.float {
            Some(Float::Person { user_id, .. }) => person_gone(user_id),
            Some(Float::Channel { room_id, .. }) => room_gone(room_id),
            Some(Float::TextChannel { id, .. }) => !community.channels.is_empty() && channel_gone(id),
            _ => false,
        };
        if stale {
            state.float = None;
            state.sub = None;
        }
        let stale = match &state.modal {
            Some(Modal::Kick(id) | Modal::Ban(id) | Modal::Profile(id)) => person_gone(id),
            Some(Modal::DeleteRoom(id) | Modal::RenameRoom(id)) => room_gone(id),
            Some(Modal::DeleteChannel(id) | Modal::EditChannel(id)) => !community.channels.is_empty() && channel_gone(id),
            _ => false,
        };
        if stale {
            state.modal = None;
        }
        if state.card.as_ref().is_some_and(|(id, _)| person_gone(id)) {
            state.card = None;
        }
        let appeared = state.community.is_none();
        let first = appeared || std::mem::take(&mut state.kept);
        let callable = community.allowed("community.calls.join") && !community.rooms.is_empty();
        let passkeys_active = community
            .server
            .as_ref()
            .is_some_and(|server| matches!(server.sign_in_methods.as_str(), "any" | "passkey" | "passkey_or_password" | "password"));
        let check_passkeys = passkeys_active && state.passkeys.list.is_none() && !state.passkeys.older;
        if let Some(account) = state.account.as_ref() {
            self.people_state.hub().learn_tiny_pictures(account, &community.members);
        }
        state.community = Some(community);
        if callable {
            self.tiny_warm(cx);
        }
        if appeared {
            self.tiny_clear_find(cx);
        }
        if first {
            self.tiny_settings_loaded(cx);
        }
        self.tiny_find_named(cx);
        if check_passkeys {
            self.tiny_passkeys_read(cx);
        }
        self.tiny_settings_refreshed(cx);
        self.tiny_setup_page_loaded(first, cx);
        if let Some((account, room_id)) = self.tiny_state.pending_room_link.take() {
            if self.tiny_state.account.as_ref() == Some(&account) {
                if self.tiny_state.community.as_ref().is_some_and(|c| c.rooms.iter().any(|r| r.id == room_id)) {
                    self.tiny_pick_channel(Some(room_id), cx);
                } else {
                    self.toast(None, "That channel isn't available.", cx);
                }
            }
        }
    }

    /// Sends one request whose answer is `Ok` or a code, then reads the page again.
    fn act(&mut self, request: Request, cx: &mut Context<Self>) {
        if self.tiny_state.quiet() {
            return;
        }
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        self.tiny_state.busy = true;
        self.tiny_state.modal_error = None;
        self.tiny_state.action_epoch += 1;
        let epoch = self.tiny_state.action_epoch;
        cx.notify();
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| this.acted(epoch, account, answer, cx));
    }

    fn acted(&mut self, epoch: u64, account: AccountKey, answer: io::Result<Response>, cx: &mut Context<Self>) {
        if self.tiny_state.action_epoch != epoch {
            return;
        }
        let ahead = std::mem::take(&mut self.tiny_state.drawn_ahead);
        if self.tiny_state.account.as_ref() != Some(&account) {
            self.tiny_state.busy = false;
            cx.notify();
            return;
        }
        let refused = match answer {
            Ok(Response::Ok) => {
                // A modal that asked for this is done; the code stays until Done.
                if !matches!(self.tiny_state.modal, Some(Modal::Code { .. }) | Some(Modal::Invite)) {
                    self.tiny_state.modal = None;
                }
                self.tiny_settings_saved(cx);
                self.fetch(account, Some(epoch), cx);
                None
            }
            Ok(Response::TinyChannelCreated { id, name }) => {
                self.tiny_state.modal = None;
                self.tiny_settings_saved(cx);
                let key = Key { network: Network::Tiny, account: account.account.clone(), id };
                self.fetch(account, Some(epoch), cx);
                self.select(key, &name, cx);
                None
            }
            Ok(Response::TinyCode { code }) => {
                self.tiny_state.modal = Some(match protocol::invite_url(&code.origin, &code.token) {
                    Some(paste) => {
                        let draft = &self.tiny_state.invite;
                        let legacy = self.tiny_state.community.as_ref().is_some_and(|community| !community.has(protocol::TINY_FEATURE_INVITE_OPTIONS));
                        let terms = if legacy { model::invite_terms(Some(1), Some(604_800)) } else { model::invite_terms(draft.uses, draft.expiry) };
                        Modal::Code { paste, origin: code.origin, terms, role: code.role }
                    }
                    None => {
                        self.tiny_state.modal_error = Some(UNMADE.to_owned());
                        Modal::Invite
                    }
                });
                self.tiny_state.copied = false;
                self.fetch(account, Some(epoch), cx);
                None
            }
            Ok(Response::Error { detail, .. }) => Some(detail),
            Ok(_) => Some(crate::client::OTHER_ANSWER.to_owned()),
            Err(err) => Some(crate::client::trouble_words("tiny", &err)),
        };
        if let Some(detail) = refused {
            self.tiny_state.busy = false;
            // A save refused is said in the unsaved-changes bar, a modal's in the modal, anything
            // else in a toast.
            let saving = self.tiny_state.settings.as_ref().is_some_and(|overlay| overlay.saving);
            self.tiny_settings_failed(&detail);
            if self.tiny_state.modal.is_some() {
                self.tiny_state.modal_error = Some(detail);
            } else if !saving {
                self.toast(Some(("icons/circle-alert.svg", super::theme::danger())), detail, cx);
            }
            // The click was drawn at once. The server said no, so the page is read again and the
            // draw goes back to what the server still has.
            if ahead {
                if let Some(account) = self.tiny_state.account.clone() {
                    self.fetch(account, None, cx);
                }
            }
        }
        cx.notify();
    }

    /// Several requests, one after another, as one action: the first refusal stops the rest and is
    /// said as `act` says one. The page is read again either way.
    fn act_all(&mut self, requests: Vec<Request>, cx: &mut Context<Self>) {
        if requests.is_empty() {
            self.tiny_settings_saved(cx);
            cx.notify();
            return;
        }
        if self.tiny_state.quiet() {
            return;
        }
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        self.tiny_state.busy = true;
        self.tiny_state.modal_error = None;
        self.tiny_state.action_epoch += 1;
        let epoch = self.tiny_state.action_epoch;
        cx.notify();
        self.off_thread(
            cx,
            move || {
                for request in &requests {
                    match ask(request) {
                        Ok(Response::Ok) => {}
                        other => return other,
                    }
                }
                Ok(Response::Ok)
            },
            move |this, answer, cx| {
                let failed = !matches!(answer, Ok(Response::Ok));
                this.acted(epoch, account.clone(), answer, cx);
                // Some may have gone through before the refusal: read what the server holds now.
                if failed && this.tiny_state.action_epoch == epoch {
                    this.fetch(account, None, cx);
                }
            },
        );
    }

    /// Opens the Tiny abuse report modal for a message, member, or channel.
    pub(in crate::gui) fn tiny_open_report(
        &mut self,
        account: AccountKey,
        kind: &str,
        target_id: String,
        label: String,
        message_text: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tiny_open_modal(
            Modal::Report {
                account,
                kind: kind.to_owned(),
                target_id,
                label,
                message_text,
                category: "spam",
                include_evidence: false,
            },
            window,
            cx,
        );
    }

    /// Submits the open `Modal::Report`. Never logs the note or evidence.
    pub(super) fn tiny_send_report(&mut self, cx: &mut Context<Self>) {
        if self.tiny_state.busy {
            return;
        }
        let Some(Modal::Report { account, kind, target_id, message_text, category, include_evidence, .. }) = self.tiny_state.modal.clone() else {
            return;
        };
        let note_text = self.tiny_state.reason_input.read(cx).text().trim().to_owned();
        let note = (!note_text.is_empty()).then_some(note_text);
        let evidence = if include_evidence { message_text.filter(|t| !t.is_empty()) } else { None };
        let request = Request::TinyReport {
            account,
            kind,
            target_id,
            category: category.to_owned(),
            note,
            evidence,
        };
        self.tiny_state.busy = true;
        self.tiny_state.modal_error = None;
        cx.notify();
        self.off_thread(
            cx,
            move || ask(&request),
            |this, answer, cx| {
                this.tiny_state.busy = false;
                match answer {
                    Ok(Response::TinyReported { duplicate }) => {
                        this.tiny_state.modal = None;
                        let msg = if duplicate { "You already reported this" } else { "Reported" };
                        this.toast(Some(("icons/check.svg", super::theme::positive())), msg.to_owned(), cx);
                    }
                    Ok(Response::Error { detail, .. }) => this.tiny_state.modal_error = Some(detail),
                    Ok(_) => this.tiny_state.modal_error = Some(crate::client::OTHER_ANSWER.to_owned()),
                    Err(err) => this.tiny_state.modal_error = Some(crate::client::trouble_words("tiny", &err)),
                }
                cx.notify();
            },
        );
    }

    /// Permanently deletes this account on the server and wipes local session, keys, and cache.
    pub(super) fn tiny_delete_account(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        if self.tiny_state.busy {
            return;
        }
        self.tiny_state.busy = true;
        self.tiny_state.modal_error = None;
        cx.notify();
        self.off_thread(
            cx,
            move || ask(&Request::TinyDeleteAccount { account }),
            |this, answer, cx| {
                this.tiny_state.busy = false;
                match answer {
                    Ok(Response::Error { detail, .. }) => this.tiny_state.modal_error = Some(detail),
                    Ok(_) => {
                        this.tiny_state.modal = None;
                        this.tiny_state.settings = None;
                    }
                    Err(err) => this.tiny_state.modal_error = Some(crate::client::trouble_words("tiny", &err)),
                }
                cx.notify();
            },
        );
    }

    /// Ends every session of this account on the server, then forgets it here, as signing out does.
    pub(super) fn tiny_sign_out_everywhere(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        if self.tiny_state.busy {
            return;
        }
        self.tiny_state.busy = true;
        self.tiny_state.modal_error = None;
        cx.notify();
        self.off_thread(
            cx,
            move || ask(&Request::TinySignOutEverywhere { account }),
            |this, answer, cx| {
                this.tiny_state.busy = false;
                match answer {
                    Ok(Response::Error { detail, .. }) => this.tiny_state.modal_error = Some(detail),
                    Ok(_) => {
                        this.tiny_state.modal = None;
                        this.tiny_state.settings = None;
                    }
                    Err(err) => this.tiny_state.modal_error = Some(crate::client::trouble_words("tiny", &err)),
                }
                cx.notify();
            },
        );
    }

    /// A call request. Nothing is read again on success: the seats arrive as `Occupants`.
    fn call(&mut self, request: Request, cx: &mut Context<Self>) {
        let leave = matches!(request, Request::TinyCallLeave { .. });
        if !call_accepts(self.tiny_state.call_busy, leave) {
            return;
        }
        self.tiny_state.call_busy = true;
        self.tiny_state.call_error = None;
        self.tiny_state.call_epoch += 1;
        let epoch = self.tiny_state.call_epoch;
        cx.notify();
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            if this.tiny_state.call_epoch != epoch {
                return;
            }
            this.tiny_state.call_busy = false;
            if leave {
                // The next call may follow; chatd's engine for this one is going.
                this.tiny_state.warmed = None;
                this.tiny_warm(cx);
            }
            this.call_connecting_over(matches!(answer, Ok(Response::Ok)), cx);
            this.tiny_state.call_error = match answer {
                Ok(Response::Ok) => None,
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => Some(crate::client::OTHER_ANSWER.to_owned()),
                Err(err) => Some(crate::client::trouble_words("tiny", &err)),
            };
            cx.notify();
        });
    }

    fn with_account(&self) -> Option<AccountKey> {
        self.tiny_state.account.clone()
    }

    /// Closes a text chat so a voice room can take the pane. The caller records history first.
    fn leave_chat_for_channel(&mut self, cx: &mut Context<Self>) {
        self.open = None;
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.open = None;
        }
        self.call_state.view = None;
        self.sync_popout_composers(cx);
    }

    /// Shows `room_id` and closes any text chat covering the server page. History is the caller's.
    fn show_channel(&mut self, room_id: Option<String>, cx: &mut Context<Self>) {
        let channel_changes = self.tiny_state.channel != room_id;
        if channel_changes {
            self.tiny_state.call_error = None;
            self.call_state.focus = None;
        }
        if channel_changes || self.open.is_some() {
            self.leave_chat_for_channel(cx);
        } else {
            self.call_state.view = None;
        }
        self.tiny_state.channel = room_id;
        cx.notify();
    }

    pub(super) fn tiny_join(&mut self, room_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        if self.tiny_state.channel.as_deref() != Some(room_id.as_str()) || self.open.is_some() {
            self.remember();
            self.leave_chat_for_channel(cx);
        } else {
            self.call_state.view = None;
        }
        self.tiny_state.channel = Some(room_id.clone());
        self.call_asked();
        // Connecting is drawn from the click, not from chatd's first word about the call: chatd
        // has to start its engine first. The ask below answers with the real state or a refusal.
        let key = Key { network: Network::Tiny, account: account.account.clone(), id: room_id.clone() };
        if call_accepts(self.tiny_state.call_busy, false) {
            let preset = self.tiny_state.preset;
            self.call_connecting_now(key, preset, cx);
        }
        self.call(Request::TinyCallJoin { account, room_id }, cx);
    }

    /// Tells chatd a call may come soon, so its call engine is started before the click. It
    /// opens no microphone, camera or connection. Said again only when the last was a while ago:
    /// chatd lets a ready engine go after ten minutes unused.
    fn tiny_warm(&mut self, cx: &mut Context<Self>) {
        if self.tiny_state.warmed.is_some_and(|at| at.elapsed() < WARM_EVERY) {
            return;
        }
        self.tiny_state.warmed = Some(Instant::now());
        self.off_thread(cx, || ask(&Request::CallWarm), |_, _, _| {});
    }

    pub(in crate::gui) fn tiny_leave(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        self.call_connecting_over(false, cx);
        self.call(Request::TinyCallLeave { account }, cx);
    }

    /// Mute, from the user panel or the channel's bar: the call's own while one is up, else
    /// what the next call starts with.
    pub(in crate::gui) fn tiny_toggle_mute(&mut self, cx: &mut Context<Self>) {
        if self.tiny_call_chatd().is_some() {
            self.call_mute(cx);
            return;
        }
        let (muted, deafened) = self.tiny_state.preset;
        // Unmuting while deafened undeafens too, as a call does.
        self.tiny_state.preset = if muted || deafened { (false, false) } else { (true, false) };
        cx.notify();
    }

    pub(in crate::gui) fn tiny_toggle_deafen(&mut self, cx: &mut Context<Self>) {
        if self.tiny_call_chatd().is_some() {
            self.call_deafen(cx);
            return;
        }
        let deafened = self.tiny_state.preset.1;
        self.tiny_state.preset = if deafened { (false, false) } else { (true, true) };
        cx.notify();
    }

    /// Mute and deafen as the panel draws them.
    pub(in crate::gui) fn tiny_quiet(&self) -> (bool, bool) {
        match self.tiny_call_chatd() {
            Some(call) => (call.muted || call.deafened, call.deafened),
            None => self.tiny_state.preset,
        }
    }

    /// A call that just began on this server gets the mute chosen before it (everyone's volume
    /// it has from chatd); the connection's numbers are read about once a second while it lasts.
    fn note_tiny_call(&mut self, cx: &mut Context<Self>) {
        // A call that failed or only rings has no connection to measure.
        let live = |call: &protocol::Call| !matches!(call.state, protocol::CallState::Failed { .. } | protocol::CallState::RingingIn { .. });
        let call = self.tiny_call_chatd().filter(live).map(|call| call.conversation.clone());
        if call.is_none() {
            self.tiny_state.applied = None;
            if self.tiny_state.stats_task.take().is_some() {
                self.tiny_state.stats = None;
                self.tiny_state.stats_before = None;
                self.tiny_state.stats_chart.clear();
                self.tiny_state.steady = health::Steady::default();
                self.tiny_state.stats_note = None;
            }
            return;
        }
        if self.tiny_state.applied == call {
            return;
        }
        self.tiny_state.applied = call;
        #[cfg(feature = "gui-shot")]
        if let Some(stats) = crate::gui::call::shot_stats() {
            self.tiny_state.stats_chart = health::seed_chart(&stats, Instant::now());
            self.tiny_state.stats = Some(stats);
            return;
        }
        let (muted, deafened) = std::mem::take(&mut self.tiny_state.preset);
        if muted || deafened {
            self.off_thread(cx, move || ask(&Request::CallSet { muted, deafened }), |_, _, _| {});
        }
        self.tiny_state.stats_task = Some(cx.spawn(async move |this, cx| loop {
            let answer = cx.background_executor().spawn(async { ask(&Request::CallStats) }).await;
            let going = this.update(cx, |this, cx| {
                match answer {
                    Ok(Response::CallStats { stats }) => {
                        this.tiny_state.steady.feed(&stats, Instant::now());
                        health::push_chart(&mut this.tiny_state.stats_chart, &stats, Instant::now());
                        this.tiny_state.stats_before = this.tiny_state.stats.replace(stats);
                        this.tiny_state.stats_note = None;
                    }
                    // Before media flows mediad says why there is nothing to measure yet.
                    Ok(Response::Error { detail, .. }) => {
                        this.tiny_state.stats = None;
                        this.tiny_state.stats_before = None;
                        this.tiny_state.stats_chart.clear();
                        this.tiny_state.steady = health::Steady::default();
                        this.tiny_state.stats_note = Some(detail);
                    }
                    _ => {}
                }
                cx.notify();
            });
            if going.is_err() {
                return;
            }
            cx.background_executor().timer(STATS_EVERY).await;
        }));
    }

    pub(super) fn tiny_copy(&mut self, text: String, words: &'static str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast(Some(("icons/check.svg", super::theme::text_soft())), words, cx);
    }

    #[track_caller]
    pub(in crate::gui) fn tiny_pick_channel(&mut self, room_id: Option<String>, cx: &mut Context<Self>) {
        let channel_changes = self.tiny_state.channel != room_id;
        let leaving_chat = self.open.is_some();
        if channel_changes || leaving_chat {
            // `travel` and `call_go` already recorded this place. Remembering again would
            // drop the forward stack that Back just filled.
            let caller = std::panic::Location::caller().file();
            let already_recorded = caller.contains("sidebar.rs") || caller.contains("call.rs");
            if !already_recorded {
                self.remember();
            }
        }
        self.show_channel(room_id, cx);
    }

    /// Open a `tinyclient://room?server=<host>&id=<id>` link: switch to that server and show the
    /// room without joining its call, or toast when the server or room isn't available.
    pub(in crate::gui) fn tiny_open_room_link(&mut self, server: &str, room_id: &str, cx: &mut Context<Self>) {
        let matched = self
            .tiny_state
            .community
            .as_ref()
            .filter(|c| protocol::join_host(&c.origin).eq_ignore_ascii_case(server))
            .and_then(|_| self.tiny_state.account.clone())
            .or_else(|| {
                self.spaces
                    .iter()
                    .find(|s| s.key.network == Network::Tiny && s.name.eq_ignore_ascii_case(server))
                    .map(|s| s.key.account())
            })
            .or_else(|| {
                self.snapshot.as_ref()?.accounts.iter().find_map(|a| {
                    (a.key.network == Network::Tiny
                        && (a.name.eq_ignore_ascii_case(server)
                            || protocol::join_host(&a.name).eq_ignore_ascii_case(server)))
                    .then(|| a.key.clone())
                })
            });
        let Some(account) = matched else {
            self.toast(None, "You're not signed in to that server.", cx);
            return;
        };
        let loaded = self.tiny_state.account.as_ref() == Some(&account) && self.tiny_state.community.is_some() && !self.tiny_state.kept;
        let room_here = loaded && self.tiny_state.community.as_ref().is_some_and(|c| c.rooms.iter().any(|r| r.id == room_id));
        // Already on this server: picking records the open chat, then closes it. `go` closes
        // that chat first, so Back would never see it.
        if room_here && matches!(self.sidebar_state.mode, Mode::Network(Network::Tiny)) {
            self.tiny_pick_channel(Some(room_id.to_owned()), cx);
            return;
        }
        if self.open.is_some() || !matches!(self.sidebar_state.mode, Mode::Network(Network::Tiny)) {
            self.remember();
        }
        self.go(Mode::Network(Network::Tiny), cx);
        if room_here {
            self.show_channel(Some(room_id.to_owned()), cx);
        } else if loaded {
            self.toast(None, "That channel isn't available.", cx);
        } else {
            self.tiny_state.pending_room_link = Some((account.clone(), room_id.to_owned()));
            self.prefer_tiny(account, cx);
        }
    }

    /// Open a `tinyclient://signin#<origin>` link. A server already here is shown, and signed in
    /// to again when its session is gone; any other is offered on the sheet's address step, which
    /// the user confirms. `false` while the accounts are not known yet or the sheet is busy.
    pub(in crate::gui) fn tiny_open_signin_link(&mut self, origin: &str, cx: &mut Context<Self>) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else { return false };
        let host = protocol::join_host(origin);
        let found = snapshot.accounts.iter().find(|a| {
            a.key.network == Network::Tiny && (a.name.eq_ignore_ascii_case(&host) || protocol::join_host(&a.name).eq_ignore_ascii_case(&host))
        });
        let Some((account, link)) = found.map(|a| (a.key.clone(), a.link.clone())) else {
            let offered = super::signin::open_signin(origin, cx);
            if offered {
                tracing::info!("sign-in link: a new server, offered on the address step");
            }
            return offered;
        };
        tracing::info!(?link, "sign-in link: a server already here");
        if self.open.is_some() || !matches!(self.sidebar_state.mode, Mode::Network(Network::Tiny)) {
            self.remember();
        }
        self.go(Mode::Network(Network::Tiny), cx);
        self.prefer_tiny(account.clone(), cx);
        if matches!(link, Link::SignedOut | Link::Expired) {
            self.sign_in_account(account, cx);
        }
        true
    }

    /// Server origin (`https://host[:port]`) for a signed-in Tiny account, for building message links.
    pub(in crate::gui) fn tiny_origin(&self, account: &AccountKey) -> Option<String> {
        if self.tiny_state.account.as_ref() == Some(account) {
            if let Some(origin) = self.tiny_state.community.as_ref().map(|c| c.origin.trim()).filter(|o| !o.is_empty()) {
                return Some(origin.to_owned());
            }
        }
        let host = self
            .snapshot
            .as_ref()
            .and_then(|s| s.accounts.iter().find(|a| a.key == *account))
            .map(|a| a.name.trim())
            .filter(|n| !n.is_empty())?;
        if host.starts_with("https://") || host.starts_with("http://") {
            Some(host.to_owned())
        } else {
            Some(format!("https://{host}"))
        }
    }

    /// Open a `tinyclient://message#<origin>/<conversation_id>/<message_id>` link:
    /// find the signed-in account for `origin`, open the conversation, and jump to the message.
    pub(in crate::gui) fn tiny_open_message_link(
        &mut self,
        origin: &str,
        conversation_id: &str,
        message_id: &str,
        cx: &mut Context<Self>,
    ) {
        let server = protocol::join_host(origin);
        let matched = self
            .tiny_state
            .community
            .as_ref()
            .filter(|c| protocol::join_host(&c.origin).eq_ignore_ascii_case(&server))
            .and_then(|_| self.tiny_state.account.clone())
            .or_else(|| {
                self.spaces
                    .iter()
                    .find(|s| s.key.network == Network::Tiny && s.name.eq_ignore_ascii_case(&server))
                    .map(|s| s.key.account())
            })
            .or_else(|| {
                self.snapshot.as_ref()?.accounts.iter().find_map(|a| {
                    (a.key.network == Network::Tiny
                        && (a.name.eq_ignore_ascii_case(&server)
                            || protocol::join_host(&a.name).eq_ignore_ascii_case(&server)))
                    .then(|| a.key.clone())
                })
            });
        let Some(account) = matched else {
            self.toast(None, "That message is on a server you're not signed in to.", cx);
            return;
        };
        let key = Key::new(&account, conversation_id);
        let msg_id = message_id.to_owned();
        if self.open.as_ref() == Some(&key) {
            let pane = self.pane(cx);
            pane.update(cx, |pane, cx| pane.jump_to(&msg_id, cx));
            return;
        }
        let held = self.held_rows().find(|r| r.key == key).cloned();
        if let Some(row) = held {
            let pane = self.pane(cx);
            pane.update(cx, |pane, _| pane.land_next(msg_id));
            self.select(row.key, &row.title, cx);
            return;
        }
        let asked = key.clone();
        self.off_thread(
            cx,
            move || ask(&Request::Conversation { conversation: asked }),
            move |this, answer, cx| match answer {
                Ok(Response::Conversation { conversation }) => {
                    let pane = this.pane(cx);
                    pane.update(cx, |pane, _| pane.land_next(msg_id));
                    this.select(conversation.key, &conversation.title, cx);
                }
                _ => {
                    this.toast(None, "That message isn't available.", cx);
                }
            },
        );
    }

    pub(super) fn tiny_fold(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.tiny_state.folded.remove(&key) {
            self.tiny_state.folded.insert(key);
        }
        cx.notify();
    }

    /// The People drawer can be drawn here: a Tiny server's home, a voice or text channel, or a
    /// direct message of the server that is loaded.
    pub(in crate::gui) fn tiny_drawer_context(&self, snapshot: &super::state::Snapshot) -> bool {
        drawer_context(&self.sidebar_state.mode, snapshot.open.as_ref()) && self.tiny_state.community.is_some() && self.tiny_open_account_matches(snapshot.open.as_ref())
    }

    /// The same for one open conversation.
    pub(in crate::gui) fn tiny_drawer_context_for(&self, open: &protocol::Conversation) -> bool {
        drawer_context(&self.sidebar_state.mode, Some(open)) && self.tiny_state.community.is_some() && self.tiny_open_account_matches(Some(open))
    }

    fn tiny_open_account_matches(&self, open: Option<&protocol::Conversation>) -> bool {
        open.is_none_or(|open| self.tiny_state.account.as_ref() == Some(&open.key.account()))
    }

    /// Whether the drawer is on screen now: beside the pane while it is open and fits, else only
    /// when asked for by hand (it then replaces the pane). A pane pushed into the right slot, as
    /// Details is, holds the place and hides it.
    pub(in crate::gui) fn tiny_drawer_visible(&self, window: &Window) -> bool {
        if self.layout_state.right.is_some() && !self.pane_tucked() {
            return false;
        }
        if self.tiny_drawer_beside(Some(window)) {
            self.tiny_state.members_open
        } else {
            self.tiny_state.drawer_asked
        }
    }

    /// There is room for the drawer beside the pane, as `tiny_page` measures it.
    pub(in crate::gui) fn tiny_drawer_beside(&self, window: Option<&Window>) -> bool {
        let Some(window) = window else {
            return !crate::gui::phone::active() && !self.pane_narrow();
        };
        if crate::gui::phone::active() {
            return false;
        }
        drawer_fits(self.tiny_drawer_room(window))
    }

    /// The header's People button. Where Details holds the right slot, it gives way; beside the
    /// pane the drawer opens or closes; where there is no room it is the page, asked by hand.
    pub(in crate::gui) fn tiny_toggle_drawer(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.layout_state.right.is_some() && !self.pane_tucked() {
            // `take_in` clears the pane's own stack once the slot is closed.
            self.close_right(window.as_deref_mut(), cx);
            self.tiny_state.members_open = true;
        } else if self.tiny_drawer_beside(window.as_deref()) {
            self.tiny_state.members_open = !self.tiny_state.members_open;
        } else {
            self.tiny_state.drawer_asked = !self.tiny_state.drawer_asked;
        }
        self.tiny_state.card = None;
        self.save_prefs(cx);
        cx.notify();
    }

    pub(in crate::gui) fn tiny_open_float(&mut self, float: Float, cx: &mut Context<Self>) {
        self.tiny_state.menu_popup = Default::default();
        self.tiny_state.float = Some(float);
        self.tiny_state.sub = None;
        self.tiny_drop_card();
        self.call_state.sliding = None;
        cx.notify();
    }

    pub(super) fn tiny_close_float(&mut self, cx: &mut Context<Self>) {
        // A volume being dragged is kept where it was let go.
        self.call_slide_end(cx);
        self.tiny_state.float = None;
        self.tiny_state.sub = None;
        cx.notify();
    }

    /// The pointer came onto someone (their row, their seat, their name), or left them. Leaving
    /// one for the next may be told after arriving, so only the card of the one left is put away.
    pub(super) fn tiny_hover_card(&mut self, user_id: &str, over: bool, near: layer::Near, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state;
        let shown = state.card.as_ref().is_some_and(|(shown, _)| shown == user_id);
        let waiting = state.card_wait.as_ref().is_some_and(|(next, _)| next == user_id);
        if !over {
            if waiting {
                state.card_wait = None;
            }
            if shown {
                state.card = None;
                state.card_left = Some(Instant::now());
                cx.notify();
            }
            return;
        }
        if shown || waiting || state.float.is_some() {
            return;
        }
        if state.card.is_some() || state.card_left.is_some_and(|left| left.elapsed() < CARD_REST) {
            state.card = Some((user_id.to_owned(), near));
            state.card_wait = None;
            cx.notify();
            return;
        }
        let next = user_id.to_owned();
        let rest = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CARD_REST).await;
            let _ = this.update(cx, |this, cx| {
                if let Some((next, _)) = this.tiny_state.card_wait.take() {
                    this.tiny_state.card = Some((next, near));
                    cx.notify();
                }
            });
        });
        state.card_wait = Some((next, rest));
    }

    pub(super) fn tiny_drop_card(&mut self) {
        self.tiny_state.card = None;
        self.tiny_state.card_wait = None;
    }

    /// A press on someone, wherever they are named: my conversation with them, or for myself my
    /// profile. Who they are is on the hover card, and what can be done about them in the menu.
    pub(super) fn tiny_open_person(&mut self, user_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.tiny_drop_card();
        if self.tiny_page_facts().is_some_and(|page| page.me == user_id) {
            self.tiny_open_modal(Modal::Profile(user_id), window, cx);
            return;
        }
        if self.tiny_state.settings.is_some() {
            self.tiny_close_settings(cx);
        }
        self.tiny_message(user_id, cx);
    }

    /// Back on a phone: a submenu, menu or dialog of the Tiny page closes, then Server Settings.
    /// The member hover card is not a page, so back passes it by. False when none was up.
    pub(in crate::gui) fn tiny_back(&mut self, cx: &mut Context<Self>) -> bool {
        let state = &self.tiny_state;
        if state.sub.is_none() && state.float.is_none() && state.modal.is_none() && state.settings.is_none() {
            return self.call_escape(cx);
        }
        self.tiny_escape(cx)
    }

    /// Escape, from the window's keys: the top layer here closes first. False when nothing here
    /// was open.
    pub(super) fn tiny_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if matches!(self.tiny_state.modal, Some(Modal::PasskeyLinks { .. })) {
            // Opened from the first-run screen, and drawn over it: it closes before the screen goes.
            self.close_modal(cx);
        } else if self.tiny_state.setup.prompt {
            self.tiny_setup_later(cx);
        } else if self.tiny_state.sub.is_some() {
            self.tiny_state.sub = None;
        } else if self.tiny_state.float.is_some() {
            self.tiny_close_float(cx);
        } else if self.tiny_state.modal.is_some() {
            self.close_modal(cx);
        } else if self.tiny_state.settings.is_some() {
            self.tiny_close_settings(cx);
        } else if self.tiny_state.card.is_some() {
            self.tiny_state.card = None;
        } else {
            return false;
        }
        cx.notify();
        true
    }

    /// What chatd's live socket says about the server on show. Seats and presence change the
    /// page where it is; anything else is read again.
    pub(super) fn tiny_changed(&mut self, change: &Change, cx: &mut Context<Self>) {
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        match change {
            Change::Tiny { account: changed } if *changed == account => {
                // A page not on show reads again when it is shown.
                if self.tiny_state.seen || self.tiny_state.reads.active
                    || (self.tiny_state.error.is_some() && self.open.as_ref().is_some_and(|key| key.account() == account)) {
                    self.fetch(account, None, cx);
                }
                // Device changes affect approval/revocation as well as link progress.
                self.tiny_e2ee_changed(change, cx);
            }
            Change::Occupants { conversation, occupants } if conversation.account() == account => {
                let Some(room) = self.tiny_state.community.as_mut().and_then(|community| community.rooms.iter_mut().find(|room| room.id == conversation.id)) else {
                    return;
                };
                // Occupants carry only mute and deafen; what the server says of a seat beyond that
                // (server mute, priority) stays as the last read of the page had it.
                let before = std::mem::take(&mut room.participants);
                room.participants = occupants
                    .people
                    .iter()
                    .map(|occupant| {
                        let was = before.iter().find(|seat| seat.user_id == occupant.person.id).cloned().unwrap_or_default();
                        protocol::TinySeat { user_id: occupant.person.id.clone(), muted: occupant.muted, deafened: occupant.deafened, speaking: occupant.speaking, ..was }
                    })
                    .collect();
                cx.notify();
            }
            Change::Presence { person, presence, .. } if person.account() == account => {
                let Some(community) = self.tiny_state.community.as_mut() else {
                    return;
                };
                let online = *presence == Presence::Online;
                let known = community.online.iter().position(|id| *id == person.id);
                match (online, known) {
                    (true, None) => community.online.push(person.id.clone()),
                    (false, Some(at)) => {
                        community.online.remove(at);
                    }
                    _ => return,
                }
                cx.notify();
            }
            Change::Conversation { conversation } if conversation.account() == account => {
                cx.notify();
            }
            _ => {}
        }
    }

    // What the menus and modals send.

    pub(in crate::gui) fn tiny_moderate(&mut self, user_id: String, muted: Option<bool>, deafened: Option<bool>, cx: &mut Context<Self>) {
        if self.tiny_state.quiet() {
            return;
        }
        let Some(account) = self.with_account() else {
            return;
        };
        let Some(room_id) = self.tiny_state.community.as_ref().and_then(|community| model::seat_of(community, &user_id)).map(|(room, _)| room.id.clone()) else {
            return;
        };
        let patched = self.tiny_state.community.as_mut().and_then(|community| {
            let seat = community.rooms.iter_mut().find_map(|room| room.participants.iter_mut().find(|seat| seat.user_id == user_id))?;
            model::draw_moderation(seat, muted, deafened);
            Some(())
        });
        if patched.is_some() {
            self.tiny_state.drawn_ahead = true;
        }
        self.act(Request::TinyCallModerate { account, room_id, user_id, server_muted: muted, server_deafened: deafened }, cx);
    }

    pub(super) fn tiny_move(&mut self, user_id: String, room_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        self.act(Request::TinyCallMove { account, user_id, room_id }, cx);
    }

    pub(in crate::gui) fn tiny_disconnect(&mut self, user_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        let Some(room_id) = self.tiny_state.community.as_ref().and_then(|community| model::seat_of(community, &user_id)).map(|(room, _)| room.id.clone()) else {
            return;
        };
        self.act(Request::TinyCallKick { account, room_id, user_id }, cx);
    }

    /// Times someone out for `secs` from now, or with `None` ends their timeout.
    pub(super) fn tiny_timeout(&mut self, user_id: String, secs: Option<i64>, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64);
        let until = secs.map(|secs| protocol::tiny_time(now + secs));
        self.act(Request::TinyTimeout { account, user_id, until, reason: String::new() }, cx);
    }

    pub(super) fn tiny_toggle_role(&mut self, user_id: String, role_id: String, cx: &mut Context<Self>) {
        if self.tiny_state.quiet() {
            return;
        }
        let Some(account) = self.with_account() else {
            return;
        };
        let Some(role_ids) = self.tiny_state.community.as_mut().and_then(|community| {
            let member = community.members.iter_mut().find(|member| member.user_id == user_id)?;
            model::draw_role(&mut member.roles, &role_id);
            Some(member.roles.clone())
        }) else {
            return;
        };
        self.tiny_state.drawn_ahead = true;
        self.act(Request::TinyMemberRoles { account, user_id, role_ids }, cx);
    }

    pub(super) fn tiny_legacy_role(&mut self, user_id: String, role: &'static str, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        self.act(Request::TinyRole { account, user_id, role: role.to_owned() }, cx);
    }

    pub(super) fn tiny_layout(&mut self, groups: Vec<protocol::TinyLayoutGroup>, cx: &mut Context<Self>) {
        if self.tiny_state.kept {
            return;
        }
        let Some(account) = self.with_account() else {
            return;
        };
        // Drawn in the new order at once; the server's answer reads the page again.
        if let Some(community) = self.tiny_state.community.as_mut() {
            model::apply_layout(community, &groups);
        }
        self.act(Request::TinyLayout { account, groups }, cx);
    }

    pub(super) fn tiny_sign_out(&mut self, erase: bool, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        self.tiny_state.modal = None;
        self.sign_out(account, erase, cx);
    }

    /// The name field's Return: whichever modal holds it.
    fn submit_name(&mut self, cx: &mut Context<Self>) {
        match self.tiny_state.modal.clone() {
            Some(Modal::NewChannel { category, kind: NewChannelKind::Voice, .. }) => self.tiny_create_room(category, cx),
            Some(Modal::NewChannel { category, kind: NewChannelKind::Text, e2ee }) => self.tiny_create_channel(category, e2ee, cx),
            Some(Modal::RenameRoom(room_id)) => self.tiny_rename_room(room_id, cx),
            Some(Modal::EditChannel(channel_id)) => self.tiny_update_channel(channel_id, cx),
            Some(Modal::NewCategory) => self.tiny_create_category(cx),
            _ => {}
        }
    }

    fn typed_name(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let typed = self.tiny_state.name_input.read(cx).text().to_owned();
        let name = protocol::tiny_name(&typed).map(str::to_owned);
        if name.is_none() {
            self.tiny_state.modal_error = Some(ROOM_NAME_SIZE.to_owned());
            cx.notify();
        }
        name
    }

    pub(super) fn tiny_create_room(&mut self, category: Option<String>, cx: &mut Context<Self>) {
        let (Some(account), Some(name)) = (self.with_account(), self.typed_name(cx)) else {
            return;
        };
        let modern = self.tiny_state.community.as_ref().is_some_and(|community| community.has(protocol::TINY_FEATURE_CATEGORIES));
        let request = if modern {
            Request::TinyRoomCreateWith { account, room: protocol::TinyRoomEdit { name: Some(name), category_id: category, ..Default::default() } }
        } else {
            Request::TinyRoomCreate { account, name }
        };
        self.act(request, cx);
    }

    pub(super) fn tiny_e2ee_status_for(&self, account: &AccountKey) -> Option<&protocol::E2eeStatus> {
        self.tiny_state
            .settings
            .as_ref()
            .and_then(|overlay| overlay.encryption.status.as_ref())
            .or_else(|| self.tiny_state.e2ee_status.as_ref().filter(|(acc, _)| acc == account).map(|(_, status)| status))
    }

    fn tiny_load_e2ee_status(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        let asked_account = account.clone();
        self.off_thread(
            cx,
            move || ask(&Request::TinyE2ee { account, ask: protocol::E2eeAsk::Status }),
            move |this, answer, cx| {
                if let Ok(Response::TinyE2ee { status }) = answer {
                    let default_e2ee = matches!(status.mode.as_str(), "new_required" | "required")
                        || (status.mode == "optional" && status.device == protocol::DeviceState::Ready);
                    this.tiny_state.e2ee_status = Some((asked_account.clone(), status));
                    if this.tiny_state.account.as_ref() == Some(&asked_account) {
                        if let Some(Modal::NewChannel { e2ee, .. }) = this.tiny_state.modal.as_mut() {
                            *e2ee = default_e2ee;
                        }
                    }
                    cx.notify();
                }
            },
        );
    }

    pub(super) fn tiny_create_channel(&mut self, category: Option<String>, e2ee: bool, cx: &mut Context<Self>) {
        let (Some(account), Some(name)) = (self.with_account(), self.typed_name(cx)) else {
            return;
        };
        let topic_raw = self.tiny_state.topic_input.read(cx).text().trim().to_owned();
        if topic_raw.chars().count() > protocol::TINY_CHANNEL_TOPIC_MAX {
            self.tiny_state.modal_error = Some("A topic is at most 1024 characters.".to_owned());
            cx.notify();
            return;
        }
        let has_e2ee_feature = self.tiny_state.community.as_ref().is_some_and(|c| c.has(protocol::TINY_FEATURE_E2EE_TEXT));
        let status = self.tiny_e2ee_status_for(&account);
        let mode = status.map(|s| s.mode.as_str()).unwrap_or("off");
        let ready = status.is_some_and(|s| s.device == protocol::DeviceState::Ready);
        let want_e2ee = if !has_e2ee_feature {
            false
        } else {
            match mode {
                "new_required" | "required" => {
                    if !ready {
                        self.tiny_state.modal_error = Some("This device isn't set up for encrypted messages yet. Open Encryption in the server's settings.".to_owned());
                        cx.notify();
                        return;
                    }
                    true
                }
                "optional" => e2ee && ready,
                _ => false,
            }
        };
        let topic = (!topic_raw.is_empty()).then_some(topic_raw);
        let request = Request::TinyChannelCreate {
            account,
            channel: protocol::TinyChannelEdit {
                name: Some(name),
                topic,
                category_id: category,
                position: None,
                e2ee: want_e2ee.then_some(true),
            },
        };
        self.act(request, cx);
    }

    pub(super) fn tiny_rename_room(&mut self, room_id: String, cx: &mut Context<Self>) {
        let (Some(account), Some(name)) = (self.with_account(), self.typed_name(cx)) else {
            return;
        };
        self.act(Request::TinyRoomRename { account, room_id, name }, cx);
    }

    pub(super) fn tiny_update_channel(&mut self, channel_id: String, cx: &mut Context<Self>) {
        let (Some(account), Some(name)) = (self.with_account(), self.typed_name(cx)) else {
            return;
        };
        let topic = self.tiny_state.topic_input.read(cx).text().trim().to_owned();
        if topic.chars().count() > protocol::TINY_CHANNEL_TOPIC_MAX {
            self.tiny_state.modal_error = Some("A topic is at most 1024 characters.".to_owned());
            cx.notify();
            return;
        }
        self.act(
            Request::TinyChannelUpdate {
                account,
                channel_id,
                channel: protocol::TinyChannelEdit {
                    name: Some(name),
                    topic: Some(topic),
                    ..Default::default()
                },
            },
            cx,
        );
    }

    pub(super) fn tiny_delete_channel(&mut self, channel_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        if self.open.as_ref().is_some_and(|key| key.network == Network::Tiny && key.account == account.account && key.id == channel_id) {
            self.open = None;
            self.sync_popout_composers(cx);
        }
        self.act(Request::TinyChannelDelete { account, channel_id }, cx);
    }

    pub(super) fn tiny_text_channel_can_manage(&self, page: &Page, channel_id: &str) -> bool {
        if let (Some(access), Some(channel)) = (
            page.community.access.as_ref(),
            page.community.channels.iter().find(|ch| ch.id == channel_id),
        ) {
            return access.has_in_channel(channel, protocol::TINY_MANAGE_CHANNELS);
        }
        page.may.edit_room
    }

    pub(super) fn tiny_text_channel_info(&self, channel_id: &str) -> (String, String) {
        if let Some(ch) = self
            .tiny_state
            .community
            .as_ref()
            .and_then(|c| c.channels.iter().find(|ch| ch.id == channel_id))
        {
            return (ch.name.clone(), ch.topic.clone());
        }
        if let Some(chat) = self.tiny_chats().into_iter().find(|c| c.key.id == channel_id) {
            return (chat.title.clone(), chat.topic.clone());
        }
        (String::new(), String::new())
    }

    pub(super) fn tiny_create_category(&mut self, cx: &mut Context<Self>) {
        let (Some(account), Some(name)) = (self.with_account(), self.typed_name(cx)) else {
            return;
        };
        self.act(Request::TinyCategoryCreate { account, name }, cx);
    }

    pub(super) fn tiny_open_modal(&mut self, modal: Modal, window: &mut Window, cx: &mut Context<Self>) {
        self.tiny_state.float = None;
        self.tiny_state.sub = None;
        self.tiny_state.card = None;
        self.tiny_state.modal_error = None;
        self.tiny_state.copied = false;
        let mut modal = modal;
        let focus = match &mut modal {
            Modal::NewChannel { e2ee, .. } => {
                self.tiny_state.name_input.update(cx, |input, cx| input.set_text("", cx));
                self.tiny_state.topic_input.update(cx, |input, cx| input.set_text("", cx));
                if let Some(account) = self.tiny_state.account.clone() {
                    if let Some(status) = self.tiny_e2ee_status_for(&account) {
                        *e2ee = matches!(status.mode.as_str(), "new_required" | "required")
                            || (status.mode == "optional" && status.device == protocol::DeviceState::Ready);
                    } else {
                        self.tiny_load_e2ee_status(account, cx);
                    }
                }
                Some(self.tiny_state.name_input.clone())
            }
            Modal::NewCategory => {
                self.tiny_state.name_input.update(cx, |input, cx| input.set_text("", cx));
                Some(self.tiny_state.name_input.clone())
            }
            Modal::RenameRoom(room_id) => {
                let now = self.tiny_state.community.as_ref().and_then(|community| community.rooms.iter().find(|room| room.id == *room_id)).map(|room| room.name.clone()).unwrap_or_default();
                self.tiny_state.name_input.update(cx, |input, cx| input.set_text(&now, cx));
                Some(self.tiny_state.name_input.clone())
            }
            Modal::EditChannel(channel_id) => {
                let (name_now, topic_now) = self.tiny_text_channel_info(channel_id);
                self.tiny_state.name_input.update(cx, |input, cx| input.set_text(&name_now, cx));
                self.tiny_state.topic_input.update(cx, |input, cx| input.set_text(&topic_now, cx));
                Some(self.tiny_state.name_input.clone())
            }
            Modal::Transfer(_) | Modal::RevokeInvites { typed: true } | Modal::DeleteAccount => {
                let confirm = self.tiny_state.settings_fields.confirm.clone();
                confirm.update(cx, |input, cx| input.set_text("", cx));
                Some(confirm)
            }
            Modal::KickMany(_) | Modal::Report { .. } => {
                self.tiny_state.reason_input.update(cx, |input, cx| input.set_text("", cx));
                Some(self.tiny_state.reason_input.clone())
            }
            Modal::Kick(_) | Modal::Ban(_) => {
                self.tiny_state.reason_input.update(cx, |input, cx| input.set_text("", cx));
                self.tiny_state.ban_days = Some(7);
                Some(self.tiny_state.reason_input.clone())
            }
            Modal::Invite => {
                self.tiny_state.label_input.update(cx, |input, cx| input.set_text("", cx));
                self.tiny_state.invite = InviteDraft::default();
                None
            }
            Modal::NewDirect => {
                self.tiny_state.new_direct_picks.clear();
                self.tiny_state.new_direct_input.update(cx, |input, cx| input.set_text("", cx));
                Some(self.tiny_state.new_direct_input.clone())
            }
            _ => None,
        };
        if let Some(input) = focus {
            window.focus(&input.focus_handle(cx), cx);
        }
        self.tiny_state.modal = Some(modal);
        cx.notify();
    }

    pub(super) fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.tiny_state.modal = None;
        self.tiny_state.modal_error = None;
        cx.notify();
    }

    /// Opens a direct message with someone on this server in place, without leaving the server.
    pub(super) fn tiny_message(&mut self, user_id: String, cx: &mut Context<Self>) {
        let Some(page) = self.tiny_page_facts() else {
            return;
        };
        if user_id == page.me {
            return;
        }
        let name = page.community.member(&user_id).map(model::name_of).unwrap_or_else(|| "Someone".to_owned());
        let person = protocol::Person::new(page.key(&user_id), name);
        drop(page);
        self.close_modal(cx);
        self.tiny_close_float(cx);
        self.open_person(&person, cx);
    }

    /// Rings someone on this server directly from the person menu.
    pub(super) fn tiny_call_person(&mut self, user_id: String, cx: &mut Context<Self>) {
        let Some(page) = self.tiny_page_facts() else {
            return;
        };
        if user_id == page.me {
            return;
        }
        let name = page.community.member(&user_id).map(model::name_of).unwrap_or_else(|| "Someone".to_owned());
        let person = protocol::Person::new(page.key(&user_id), name);
        drop(page);
        self.close_modal(cx);
        self.tiny_close_float(cx);
        // A member call is a direct call: `call_person` reaches `call_start`, which opens the stage.
        self.call_state.stage_dismissed_for = None;
        self.call_person(&person, cx);
    }

    /// The system's file panel. The picture chosen becomes this account's avatar.
    pub(super) fn tiny_pick_avatar(&mut self, cx: &mut Context<Self>) {
        let asked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Use as your picture".into()) });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = asked.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| this.tiny_send_avatar(Some(path.to_string_lossy().into_owned()), cx));
                }
            }
        })
        .detach();
    }

    /// Sends a picture, or with `None` removes the one this account has.
    pub(super) fn tiny_send_avatar(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        self.off_thread(cx, move || ask(&Request::TinyAvatar { account, path }), |this, answer, cx| {
            let failed = match answer {
                Ok(Response::Ok) => None,
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => Some(crate::client::OTHER_ANSWER.to_owned()),
                Err(err) => Some(crate::client::trouble_words("tiny", &err)),
            };
            if let Some(detail) = failed {
                this.toast(Some(("icons/circle-alert.svg", super::theme::danger())), detail, cx);
            }
            if let Some(account) = this.tiny_state.account.clone() {
                this.fetch(account, None, cx);
            }
            cx.notify();
        });
    }

    pub(super) fn tiny_send_invite(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        let options = self.tiny_state.community.as_ref().is_some_and(|community| community.has(protocol::TINY_FEATURE_INVITE_OPTIONS));
        let request = if options {
            let draft = &self.tiny_state.invite;
            let label = self.tiny_state.label_input.read(cx).text().trim().to_owned();
            Request::TinyInviteWith {
                account,
                options: protocol::TinyInviteOptions { role_ids: draft.roles.clone(), label, max_uses: draft.uses, expires_in_secs: draft.expiry, default_expiry: false },
            }
        } else {
            Request::TinyInvite { account, role: self.tiny_state.invite.legacy_role.to_owned() }
        };
        self.act(request, cx);
    }

    pub(super) fn tiny_send_kick(&mut self, user_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        let modern = self.tiny_state.community.as_ref().is_some_and(|community| community.access.is_some());
        let reason = self.tiny_state.reason_input.read(cx).text().trim().to_owned();
        let request = if modern { Request::TinyKick { account, user_id, reason } } else { Request::TinyRemove { account, user_id } };
        self.act(request, cx);
    }

    /// Kicks everyone listed, with one reason for all of them.
    pub(super) fn tiny_send_kicks(&mut self, user_ids: Vec<String>, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        let reason = self.tiny_state.reason_input.read(cx).text().trim().to_owned();
        let requests = user_ids.into_iter().map(|user_id| Request::TinyKick { account: account.clone(), user_id, reason: reason.clone() }).collect();
        if let Some(overlay) = self.tiny_state.settings.as_mut() {
            overlay.members.selected.clear();
        }
        self.act_all(requests, cx);
    }

    pub(super) fn tiny_delete_role(&mut self, role_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        self.act(Request::TinyRoleDelete { account, role_id }, cx);
    }

    pub(super) fn tiny_send_ban(&mut self, user_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        let reason = self.tiny_state.reason_input.read(cx).text().trim().to_owned();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64);
        let expires_at = self.tiny_state.ban_days.map(|days| protocol::tiny_time(now + i64::from(days) * 86_400));
        self.act(Request::TinyBan { account, user_id, reason, expires_at }, cx);
    }

    pub(super) fn tiny_delete_room(&mut self, room_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        if self.tiny_state.channel.as_ref() == Some(&room_id) {
            self.tiny_state.channel = None;
        }
        self.act(Request::TinyRoomDelete { account, room_id }, cx);
    }

    pub(super) fn tiny_delete_category(&mut self, category_id: String, cx: &mut Context<Self>) {
        let Some(account) = self.with_account() else {
            return;
        };
        self.act(Request::TinyCategoryDelete { account, category_id }, cx);
    }
}

#[cfg(feature = "gui-shot")]
impl Shell {
    /// `--tiny-*`: one state of the server page, opened without clicking, for a screenshot.
    pub(super) fn tiny_shot(&mut self, flag: fn(&str) -> Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(community) = self.tiny_state.community.clone() else {
            return;
        };
        let rooms: Vec<String> = model::lines(&community, &HashSet::new(), None, &HashSet::new())
            .into_iter()
            .filter_map(|line| match line {
                model::Line::Room { id } => Some(id),
                _ => None,
            })
            .collect();
        let seats: Vec<String> = community.rooms.iter().flat_map(|room| room.participants.iter().map(|seat| seat.user_id.clone())).filter(|id| *id != community.me).collect();
        let at = Point::new(gpui::px(420.), gpui::px(220.));
        let tab = flag("--tiny-tab");
        if tab.is_some() {
            // A tab asked for is what the shot is of: a call up at the same time is its bar.
            self.call_phone_minimise(cx);
        }
        match tab.as_deref() {
            Some("home") => self.tiny_state.phone_tab = pane::PhoneTab::Home,
            Some("messages") => self.tiny_state.phone_tab = pane::PhoneTab::Messages,
            _ => {}
        }
        if let Some(words) = flag("--tiny-find") {
            self.tiny_state.find_input.clone().update(cx, |input, cx| input.set_text(&words, cx));
        }
        if std::env::args().any(|arg| arg == "--tiny-people") {
            self.tiny_state.drawer_asked = true;
        }
        if let Some(user_id) = flag("--tiny-message") {
            self.tiny_message(user_id, cx);
        }
        if let Some(ix) = flag("--tiny-room").and_then(|n| n.parse::<usize>().ok()) {
            self.tiny_state.channel = rooms.get(ix).cloned();
        }
        if let Some(ix) = flag("--tiny-focus").and_then(|n| n.parse::<usize>().ok()) {
            let room = self.tiny_state.channel.as_ref().and_then(|id| community.rooms.iter().find(|room| room.id == *id));
            self.call_state.focus = room.and_then(|room| room.participants.get(ix)).map(|seat| crate::gui::call::stage::Focus::Person(seat.user_id.clone()));
        }
        // My own stream, filling the stage (a made-up call that has me sharing, `tiny_sharing`).
        if std::env::args().any(|arg| arg == "--tiny-stream") {
            self.call_state.focus = Some(crate::gui::call::stage::Focus::Stream(community.me.clone()));
        }
        // The picture mediad would have painted for my tile is read as a call's change reads it.
        if std::env::var("TINYCLIENT_SHOT_CALL").is_ok_and(|name| name == "tiny_sharing") {
            if let Some(call) = self.snapshot.as_ref().and_then(|snapshot| self.call_shown(snapshot)) {
                self.feed_follow(Some(&call), cx);
            }
        }
        match flag("--tiny-menu").as_deref() {
            Some("stats-video") => {
                self.tiny_state.stats_tab = panel::StatsTab::Video;
                self.tiny_open_float(Float::Stats, cx);
            }
            Some("header") => self.tiny_open_float(Float::Header, cx),
            Some("stats") => self.tiny_open_float(Float::Stats, cx),
            Some("message") => {
                let chat = self.tiny_chats().into_iter().find(|chat| chat.kind == protocol::ConversationKind::Direct);
                if let Some(chat) = chat {
                    self.open_menu(crate::gui::layout::Menu::Row(chat, at), cx);
                }
            }
            Some("channel") => {
                if let Some(room_id) = self.tiny_state.channel.clone().or_else(|| rooms.first().cloned()) {
                    self.tiny_open_float(Float::Channel { room_id, at }, cx);
                }
            }
            Some(person) if person.starts_with("person") => {
                let mut parts = person.split(':').skip(1);
                let ix = parts.next().and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
                if let Some(user_id) = seats.get(ix).cloned() {
                    self.tiny_open_float(Float::Person { user_id, at }, cx);
                    if parts.next() == Some("sub") {
                        self.tiny_state.sub = Some(Sub::Move);
                    }
                }
            }
            _ => {}
        }
        let target = seats.first().cloned().unwrap_or_default();
        match flag("--tiny-modal").as_deref() {
            Some("invite") => self.tiny_open_modal(Modal::Invite, window, cx),
            Some("code") => {
                let paste = protocol::invite_url(&community.origin, "Nf3kQ8xLw2pZ7rT1").unwrap_or_default();
                self.tiny_open_modal(Modal::Code { paste, origin: community.origin.clone(), terms: model::invite_terms(Some(5), Some(86_400)), role: "member".into() }, window, cx);
            }
            Some("kick") => self.tiny_open_modal(Modal::Kick(target), window, cx),
            Some("ban") => self.tiny_open_modal(Modal::Ban(target), window, cx),
            Some("profile") => self.tiny_open_modal(Modal::Profile(target), window, cx),
            Some("new-message") => {
                self.tiny_open_modal(Modal::NewDirect, window, cx);
                if let Some(picked) = flag("--tiny-pick").and_then(|n| n.parse::<usize>().ok()) {
                    self.tiny_state.new_direct_picks = seats.iter().take(picked).cloned().collect();
                }
            }
            _ => {}
        }
        if std::env::args().any(|arg| arg == "--tiny-owner") {
            if let Some(community) = self.tiny_state.community.as_mut() {
                community.access = Some(protocol::TinyAccess { owner: true, ..community.access.clone().unwrap_or_default() });
                if let Some(me) = community.members.iter_mut().find(|member| member.user_id == community.me) {
                    me.owner = true;
                }
            }
        }
        if let Some(how) = flag("--tiny-setup") {
            self.tiny_shot_setup(&how, window, cx);
            if let Some(down) = flag("--tiny-scroll").and_then(|n| n.parse::<f32>().ok()) {
                self.tiny_state.setup.scroll.set_offset(Point::new(gpui::px(0.), gpui::px(-down)));
            }
        }
        if std::env::args().any(|arg| arg == "--tiny-settings") {
            let asked = flag("--tiny-settings").unwrap_or_default();
            let page = settings::Page::ALL.into_iter().find(|page| page.label().to_lowercase().replace('-', "").starts_with(&asked)).filter(|_| !asked.is_empty() && asked != "dirty");
            self.tiny_open_settings(page.unwrap_or(settings::Page::Overview), None, window, cx);
            if asked == "dirty" {
                let name = self.tiny_state.settings_fields.name.clone();
                name.update(cx, |input, cx| input.set_text("Night Shift HQ", cx));
            }
            if let Some(ix) = flag("--tiny-pick").and_then(|n| n.parse::<usize>().ok()) {
                let roles: Vec<String> = settings::roles_in_order(&community);
                match self.tiny_state.settings.as_ref().map(|overlay| overlay.page) {
                    Some(settings::Page::Roles) => self.tiny_roles_select(roles.get(ix).cloned(), cx),
                    Some(settings::Page::Channels) => self.tiny_channels_select(rooms.get(ix).cloned().map(settings::Sel::Room), cx),
                    Some(settings::Page::Members) => {
                        if let Some(overlay) = self.tiny_state.settings.as_mut() {
                            overlay.members.selected = community.members.iter().filter(|member| settings::tickable(&community, member)).take(ix).map(|member| member.user_id.clone()).collect();
                        }
                    }
                    _ => {}
                }
            }
            // A made-up set of recovery codes over Sign-in, as "New recovery codes" shows them.
            if flag("--tiny-confirm").as_deref() == Some("codes") {
                let codes = ["7KQM-2XPD", "R4TW-9HCN", "B8LF-3VZJ", "M2YE-6QSA", "W9GD-4KTR", "H3PX-8NMB", "C6UJ-1FWL", "T5RA-7DYQ", "N1ZS-5GEH", "F8VK-2BCU"];
                self.tiny_show_codes(codes.iter().map(|code| (*code).to_owned()).collect(), cx);
            }
            if flag("--tiny-confirm").as_deref() == Some("transfer") {
                let heir = community.members.iter().find(|member| member.user_id != community.me && !model::is_owner(member)).map(|member| member.user_id.clone());
                if let (Some(heir), Some(overlay)) = (heir, self.tiny_state.settings.as_mut()) {
                    overlay.danger.heir = Some(heir.clone());
                    overlay.danger.step_down = true;
                    self.tiny_open_modal(Modal::Transfer(heir), window, cx);
                    let confirm = self.tiny_state.settings_fields.confirm.clone();
                    confirm.update(cx, |input, cx| input.set_text("Night Shift", cx));
                }
            }
            if let Some(down) = flag("--tiny-scroll").and_then(|n| n.parse::<f32>().ok()) {
                if let Some(overlay) = self.tiny_state.settings.as_ref() {
                    overlay.scroll.set_offset(Point::new(gpui::px(0.), gpui::px(-down)));
                }
            }
            if let Some(role) = flag("--tiny-override") {
                if let Some(overlay) = self.tiny_state.settings.as_mut() {
                    overlay.channels.role = community.roles.iter().find(|known| known.name.eq_ignore_ascii_case(&role)).map(|known| known.id.clone());
                }
            }
        }
        if let Some(ix) = flag("--tiny-card").and_then(|n| n.parse::<usize>().ok()) {
            let groups = model::groups(&community, self.tiny_live(), "", self.tiny_channel_overrides());
            if let Some(user_id) = groups.iter().flat_map(|group| group.people.iter()).nth(ix).cloned() {
                self.tiny_state.card = Some((user_id, layer::Near::Member(200.)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_key(account: &str) -> AccountKey {
        AccountKey { network: Network::Tiny, account: account.to_owned() }
    }

    #[test]
    fn community_reads_coalesce_bursts_and_remember_the_latest_action() {
        let mut reads = PageReads::default();
        assert!(reads.begin(None));
        assert!(!reads.begin(Some(8)));
        assert!(!reads.begin(None));
        assert!(!reads.begin(Some(9)));
        assert_eq!(reads.finish(), Some(Some(9)));
        assert!(reads.begin(Some(9)));
        assert_eq!(reads.finish(), None);
        assert!(reads.begin(None));
        assert!(!reads.begin(None));
        assert_eq!(reads.finish(), Some(None));
    }

    #[test]
    fn a_kept_page_never_replaces_a_page_or_lands_on_another_server() {
        let (one, two) = (tiny_key("one"), tiny_key("two"));
        assert!(kept_page_fits(Some(&one), &one, false));
        assert!(!kept_page_fits(Some(&one), &one, true), "the server answered first");
        assert!(!kept_page_fits(Some(&two), &one, false), "another server was picked meanwhile");
        assert!(!kept_page_fits(None, &one, false));
    }

    #[test]
    fn an_explicit_server_switch_leaves_the_previous_chat_but_reselecting_keeps_it() {
        let first = tiny_key("one");
        let chat = Key::new(&first, "general");
        let tiny = Mode::Network(Network::Tiny);
        assert!(navigate_to_server(&tiny, Some(&chat), &tiny_key("two")));
        assert!(!navigate_to_server(&tiny, Some(&chat), &first));
        assert!(navigate_to_server(&Mode::Inbox, Some(&chat), &first));
    }

    #[test]
    fn the_open_server_stays_and_a_new_one_is_reachable() {
        let first = tiny_key("one");
        let second = tiny_key("two");
        let accounts = [(first.clone(), Link::Connected), (second.clone(), Link::Connected)];
        assert_eq!(preferred_tiny(&accounts, None).as_ref(), Some(&first));
        assert_eq!(preferred_tiny(&accounts, Some(&second)).as_ref(), Some(&second));
        let offline = [(first.clone(), Link::Offline), (second.clone(), Link::Connected)];
        assert_eq!(preferred_tiny(&offline, Some(&first)).as_ref(), Some(&first));
        assert_eq!(preferred_tiny(&offline, None).as_ref(), Some(&second));
        let gone = [(second.clone(), Link::Connected)];
        assert_eq!(preferred_tiny(&gone, Some(&first)).as_ref(), Some(&second));
        assert_eq!(preferred_tiny(&[(first.clone(), Link::SignedOut)], Some(&first)), None);
    }

    #[test]
    fn the_drawer_belongs_to_tiny_home_channels_and_direct_messages() {
        let tiny = Mode::Network(Network::Tiny);
        let tiny_dm = protocol::Conversation::new(Key::new(&tiny_key("one"), "dm"), protocol::ConversationKind::Direct, "Ada");
        let discord_dm = protocol::Conversation::new(Key::new(&AccountKey { network: Network::Discord, account: "d".into() }, "dm"), protocol::ConversationKind::Direct, "Bo");
        assert!(drawer_context(&tiny, None), "home and voice channels");
        assert!(drawer_context(&tiny, Some(&tiny_dm)), "a Tiny text channel or DM");
        assert!(!drawer_context(&tiny, Some(&discord_dm)));
        assert!(!drawer_context(&Mode::People, None));
        assert!(!drawer_context(&Mode::Inbox, Some(&tiny_dm)));
        assert!(drawer_fits(members::MEMBERS_WIDTH + DRAWER_MAIN_MIN));
        assert!(!drawer_fits(members::MEMBERS_WIDTH + DRAWER_MAIN_MIN - 1.));
    }

    #[test]
    fn a_leave_is_accepted_while_a_join_is_in_flight() {
        assert!(call_accepts(true, true), "a join in flight swallowed the leave");
        assert!(!call_accepts(true, false), "a second join waits");
        assert!(call_accepts(false, false));
    }

    #[test]
    fn join_says_what_stands_in_its_way() {
        assert_eq!(join_blocked(true, "off"), None);
        assert_eq!(join_blocked(true, ""), None, "an older server has no audio to ask for");
        assert_eq!(join_blocked(true, "up"), None, "a server with audio takes a join with audio");
        assert!(join_blocked(true, "down").is_some_and(|words| words.contains("down")));
        assert!(join_blocked(false, "off").is_some_and(|words| words.contains("connected")));
    }

    #[test]
    fn a_volume_is_what_chatd_keeps_else_the_default() {
        let kept = [("a".to_owned(), 150u16, false), ("b".to_owned(), 100u16, true)];
        assert_eq!(crate::gui::call::kept_gain(&kept, "a"), (150, false));
        assert_eq!(crate::gui::call::kept_gain(&kept, "b"), (100, true));
        assert_eq!(crate::gui::call::kept_gain(&kept, "c"), (100, false));
    }
}
