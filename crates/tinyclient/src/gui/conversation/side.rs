//! The right pane on the window: `pane`'s rules applied as the open conversation changes, the
//! layout's one slot kept in step with them, and the pane's body.
//!
//! The rules run in an observer of the shell, which GPUI calls after every change and before
//! the next frame is drawn: a switch and the pane that follows it land in the same frame, and
//! the old subject is never drawn beside the new conversation.

use palette::IntoColor;
use crate::gui::pane::{self, Layer, Showing, Stack, Step};
use super::{Pane, PaneEvent};
use crate::client::ask;
use crate::gui::components::{button, empty_state, empty_state_with, glyph, ButtonKind};
use crate::gui::input::{InputEvent, InputKey, TextInput};
use crate::gui::layout::{RightKind, RightPane};
use crate::gui::sidebar::chat;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use crate::gui::time;
use crate::view::{age, now};
use gpui::{div, prelude::*, px, AnyElement, Context, Entity, Focusable, FontWeight, HighlightStyle, MouseButton, SharedString, StyledText, Window};
use protocol::{BrowsedChannel, Capabilities, ConversationKind, Key, Link, Message, MessageHit, Network, Person, Request, Response, SharedItem, ThreadSummary};
use std::ops::Range;
use std::rc::Rc;

/// The window keeps of the right pane.
#[derive(Default)]
pub struct Side {
    pub stack: Stack,
    pub switches: pane::Switches,
    /// Threads put away on leaving their conversation, by conversation.
    threads: pane::Memory<Rc<Message>>,
    /// The message search's page: what was typed, and what the cache holds for it.
    pub search: Option<SearchPage>,
    /// The pane search temporarily replaced, including any pushed layer.
    before_search: Option<Stack>,
    /// The search pane's field and its wiring, alive while the pane is.
    search_input: Option<SearchField>,
    /// The search box in the conversation header, replaced when its key changes.
    /// How often the cache was asked for the search pane, counted across pages: a page remade
    /// starts at nothing, and its number must never meet an older ask's.
    search_asks: u32,
    /// The conversation and resolved partner the stack was last fitted to.
    fitted: Option<pane::Open>,
    /// The kind this view last put in the layout's slot, so another view's change can be told
    /// from its own.
    installed: Option<RightKind>,
    /// The pins of a conversation, once asked for.
    pins: Option<Pins>,
    /// Active / archived threads of a channel (`Layer::Threads`).
    channel_threads: Option<ChannelThreadsPane>,
    /// The switches were read from what the window remembers.
    restored: bool,
    /// The window is too narrow for the pane beside the conversation: the layout says so each
    /// frame. Details hides then, and a thread waits to be asked for (07 §4).
    narrow: std::cell::Cell<bool>,
    /// Details was opened by hand at this width, as a one-off that replaces the conversation.
    asked: bool,
    /// The conversation region's width in the last frame, for what its strip can hold.
    room: std::cell::Cell<f32>,
}

/// Active result tab in the Search pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchTab {
    #[default]
    Messages,
    Files,
    Channels,
    People,
}

impl SearchTab {
    fn label(self) -> &'static str {
        match self {
            SearchTab::Messages => "Messages",
            SearchTab::Files => "Files",
            SearchTab::Channels => "Channels",
            SearchTab::People => "People",
        }
    }
}

/// One message search's page: the scope asked, what was typed, and what the cache holds for it.
#[derive(Default)]
pub struct SearchPage {
    pub scope: Scope,
    pub tab: SearchTab,
    pub words: String,
    /// What the cache answered: `None` while the read is outstanding or failed.
    pub hits: Option<Vec<MessageHit>>,
    /// The cache could not be asked.
    pub failed: bool,
    /// The hit the keyboard is on (`(conversation, message_id)`): drawn lit, opened on Enter.
    pub picked: Option<(Key, String)>,
    /// How often the cache was asked, so an older answer never lands over a newer one.
    asked: u32,
    /// The shell's ask count the network ask last carried, so a word or scope change drops a
    /// late answer on the way.
    network_asked: u32,
    /// The words the network ask carried: Enter asks once for them while in flight or after a
    /// successful answer, until they or the scope change.
    network_asked_for: Option<String>,
    /// Where the network is being asked right now, while an ask is in flight.
    pub network_asking: Option<String>,
    /// What the network answered on Enter, with where it was asked. `None` until asked, gone
    /// when the words or the scope change.
    pub network: Option<NetworkFound>,
    /// Active search filters (has file/image/link, mentions me, etc.).
    pub filters: protocol::SearchFilters,
    filters_open: bool,
    /// Cursor for "Load more" network results.
    pub network_cursor: Option<String>,
    /// Total hits reported by the network for the current search, when known.
    pub network_total: Option<u32>,
    /// Connected networks that could not be asked during an everywhere search.
    pub not_searched: Vec<Network>,
    /// Files tab results (`Request::SearchFiles`).
    pub files: Option<Vec<SharedItem>>,
    pub files_cursor: Option<String>,
    pub files_loading: bool,
    pub files_error: Option<String>,
    /// Channels tab results (`Request::BrowseChannels` / `Request::Find`).
    pub channels: Option<Vec<BrowsedChannel>>,
    pub channels_loading: bool,
    /// People tab results (`Request::People`).
    pub people: Option<Vec<Person>>,
    pub people_loading: bool,
}

/// What the network said on Enter: where that was, and its hits, or its word for why not.
pub struct NetworkFound {
    pub where_at: String,
    pub result: Result<Vec<MessageHit>, String>,
}

/// How far a search asks: the conversation open now, its Space, all DMs (Discord), or everywhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    Everywhere,
    Conversation,
    Space,
    AllDms,
    /// Every direct message on one Discord account. Not a search of every server.
    Home,
}

/// Whether the pane's Enter asks this account's network itself: the account's capabilities say
/// it searches, and the scope is one the network takes. Slack and Discord search a Space or
/// one conversation, Discord also searches all DMs, Telegram searches one conversation or global.
fn network_searches(can: &Capabilities, network: Network, scope: Scope) -> bool {
    if scope == Scope::Home {
        return network == Network::Discord && can.search;
    }
    if scope == Scope::Everywhere || scope == Scope::AllDms {
        return can.search_global;
    }
    if !can.search {
        return false;
    }
    match network {
        Network::Discord | Network::Slack | Network::Teams => true,
        Network::Tiny => scope != Scope::Everywhere,
        Network::Telegram => scope == Scope::Conversation,
        _ => false,
    }
}

impl Scope {
    fn label(self, network: Option<Network>) -> &'static str {
        match (self, network) {
            (Scope::Conversation, _) => "This conversation",
            (Scope::Space, Some(Network::Discord)) => "This server",
            (Scope::Space, Some(Network::Teams)) => "This team",
            (Scope::Space, _) => "This space",
            (Scope::AllDms, _) => "All DMs",
            (Scope::Home, _) => "Direct messages",
            (Scope::Everywhere, _) => "Everywhere",
        }
    }
}

/// The Discord account a direct-message search names: the open conversation's, or the first
/// connected Discord account.
fn discord_home_target(shell: &Shell) -> Option<protocol::AccountKey> {
    if let Some(open) = shell.open_key().filter(|key| key.network == Network::Discord) {
        return Some(open.account());
    }
    shell.snapshot.as_ref().and_then(|snapshot| {
        snapshot
            .accounts
            .iter()
            .find(|account| account.key.network == Network::Discord && account.link == Link::Connected)
            .map(|account| account.key.clone())
    })
}

/// Enter may ask Discord for every direct message when that account is connected and searches.
fn discord_home_asks(shell: &Shell) -> bool {
    let Some(target) = discord_home_target(shell) else {
        return false;
    };
    shell.snapshot.as_ref().and_then(|snapshot| snapshot.account(&target)).is_some_and(|status| {
        status.link == Link::Connected && status.can.search
    })
}

/// A scope's filters for `SearchMessages`: the one conversation, or the Space's key, or neither.
/// A scope about the conversation falls back to everywhere with nothing open, as the switcher's
/// own search row does.
fn scope_filters(scope: Scope, open: Option<(&Key, Option<&str>)>) -> (Option<Key>, Option<Key>) {
    match (scope, open) {
        (Scope::Conversation, Some((key, _))) => (Some(key.clone()), None),
        (Scope::Space, Some((key, Some(space)))) => {
            (None, Some(Key { network: key.network, account: key.account.clone(), id: space.to_owned() }))
        }
        _ => (None, None),
    }
}

/// The search pane's field and the subscriptions that carry its keys to the shell.
struct SearchField {
    input: Entity<TextInput>,
    _subscriptions: Vec<gpui::Subscription>,
}

/// The page a fresh search opens with: the scope, and the words it starts asked for. The
/// switcher's row seeds its words here, so the first ask carries them without relying on the
/// field's `set_text`, which is not an edit and emits nothing.
fn fresh_page(scope: Scope, words: &str) -> SearchPage {
    SearchPage { scope, words: words.to_owned(), ..SearchPage::default() }
}

/// Resets an open search page to a new scope and query (e.g. clicking a hashtag).
fn apply_search_query(page: &mut SearchPage, scope: Scope, words: &str) {
    page.scope = scope;
    page.words = words.to_owned();
    page.hits = None;
    page.picked = None;
    page.reset_network();
}

/// The user's word for what went wrong asking the network.
fn asked_words(code: protocol::ErrorCode, detail: &str) -> String {
    if detail.contains("does not understand") {
        crate::client::OTHER_ANSWER.to_owned()
    } else if detail.starts_with("the network did not answer") {
        "The network did not answer. Try again.".to_owned()
    } else if let Some(network) = detail.strip_suffix(" is not signed in") {
        format!("{network} isn't signed in.")
    } else {
        crate::client::refusal_words("search", code, detail)
    }
}

impl SearchPage {
    /// The hits as listed: the cache's and the network's own merged by message id — the
    /// network's not doubling what the cache had — newest first, each with whether the cache
    /// said it.
    fn listed(&self) -> Vec<(&MessageHit, bool)> {
        let cache = self.hits.as_deref().unwrap_or_default();
        if self.filters.sort == protocol::SearchSort::Relevance {
            let mut listed: Vec<(&MessageHit, bool)> = Vec::new();
            let mut seen: std::collections::HashSet<(&Key, &str)> = std::collections::HashSet::new();
            if let Some(Ok(found)) = self.network.as_ref().map(|found| &found.result) {
                for hit in found {
                    if seen.insert((&hit.conversation, hit.message_id.as_str())) {
                        listed.push((hit, false));
                    }
                }
            }
            for hit in cache {
                if seen.insert((&hit.conversation, hit.message_id.as_str())) {
                    listed.push((hit, true));
                }
            }
            return listed;
        }
        let mut listed: Vec<(&MessageHit, bool)> = cache.iter().map(|hit| (hit, true)).collect();
        if let Some(Ok(found)) = self.network.as_ref().map(|found| &found.result) {
            let seen: std::collections::HashSet<(&Key, &str)> =
                listed.iter().map(|(hit, _)| (&hit.conversation, hit.message_id.as_str())).collect();
            listed.extend(
                found
                    .iter()
                    .filter(|hit| !seen.contains(&(&hit.conversation, hit.message_id.as_str())))
                    .map(|hit| (hit, false)),
            );
        }
        match self.filters.sort {
            protocol::SearchSort::Oldest => listed.sort_by_key(|(hit, _)| hit.sent),
            protocol::SearchSort::Newest | protocol::SearchSort::Relevance => {
                listed.sort_by_key(|(hit, _)| std::cmp::Reverse(hit.sent));
            }
        }
        listed
    }

    fn reset_network(&mut self) {
        self.network = None;
        self.network_asking = None;
        self.network_asked_for = None;
        self.network_asked = 0;
        self.network_cursor = None;
        self.network_total = None;
        self.not_searched.clear();
        self.files = None;
        self.files_cursor = None;
        self.files_loading = false;
        self.files_error = None;
        self.channels = None;
        self.channels_loading = false;
        self.people = None;
        self.people_loading = false;
    }

    /// Moves the keyboard pick up or down in the merged list. Up from row 0 clears the pick so
    /// Enter can ask the network again.
    fn move_pick(&mut self, down: bool) {
        let listed = self.listed();
        if listed.is_empty() {
            return;
        }
        let current = self.picked.as_ref().and_then(|(conv, id)| {
            listed.iter().position(|(hit, _)| &hit.conversation == conv && hit.message_id == *id)
        });
        let next = match (current, down) {
            (Some(at), true) => Some((at + 1).min(listed.len() - 1)),
            (Some(0), false) => None,
            (Some(at), false) => Some(at - 1),
            (None, true) => Some(0),
            (None, false) => Some(listed.len() - 1),
        };
        self.picked = next.map(|ix| {
            let (hit, _) = listed[ix];
            (hit.conversation.clone(), hit.message_id.clone())
        });
    }
}

/// The letters of the query inside a hit's text, for the heavier drawing.
fn matched(text: &str, words: &str) -> Vec<Range<usize>> {
    let (lower, needle) = (text.to_lowercase(), words.to_lowercase());
    if needle.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = lower[from..].find(&needle) {
        let (start, end) = (from + at, from + at + needle.len());
        // A lowercased index can sit inside a letter that shrank or grew; such a range is skipped.
        if text.is_char_boundary(start) && text.is_char_boundary(end) {
            out.push(start..end);
        }
        from = end;
    }
    out
}

/// The heavier letters a match is drawn with, as the switcher's rows do.
fn lit() -> HighlightStyle {
    HighlightStyle { color: Some(theme::text().into_color()), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() }
}

impl Side {
    fn toggle_info(&mut self, open: &pane::Open, tiny_drawer: bool) {
        // Explicit requests on a phone open one page. A desktop drawer alone
        // would be tucked away immediately and make the info button a no-op.
        let wanted = if open.direct.is_some() { pane::ChannelSwitch::Off } else { pane::ChannelSwitch::Details };
        if self.reveal_once(wanted, open) {
            return;
        }
        let before = self.stack.clone();
        let (stack, switches) = pane::toggle_details(&before, self.switches, open);
        if !tiny_drawer {
            self.switches = switches;
        }
        self.stack = stack;
        pane::keep_thread(&before, &self.stack, &mut self.threads);
    }

    /// A Details or Members button pressed in a window too narrow for the pane beside the
    /// conversation: it opens once, in place of the conversation, and a second press puts it
    /// away again. The switches are left as they were. False when the window has room.
    fn reveal_once(&mut self, wanted: pane::ChannelSwitch, open: &pane::Open) -> bool {
        if !self.narrow.get() || self.stack.push.is_some() {
            return false;
        }
        let layer = match (wanted, &open.direct) {
            (_, Some(peer)) => peer.clone().map(Layer::Profile),
            (pane::ChannelSwitch::Members, None) => Some(Layer::Members(open.key.clone())),
            (_, None) => Some(Layer::Details(open.key.clone())),
        };
        let Some(layer) = layer else {
            return false;
        };
        let before = self.stack.clone();
        if self.asked && self.stack.base.as_ref() == Some(&layer) {
            self.stack = Stack { base: pane::derived(self.switches, open), push: None };
            self.asked = false;
        } else {
            self.stack = Stack { base: Some(layer), push: None };
            self.asked = true;
        }
        pane::keep_thread(&before, &self.stack, &mut self.threads);
        true
    }
}

struct Pins {
    conversation: Key,
    messages: Option<Result<Vec<Rc<Message>>, String>>,
}

struct ChannelThreadsPane {
    conversation: Key,
    archived: bool,
    query: String,
    threads: Option<Result<Vec<protocol::ChannelThread>, String>>,
    cursor: Option<String>,
    more: bool,
    loading: bool,
}

fn kind_of(layer: &Layer) -> RightKind {
    match layer {
        Layer::Profile(_) | Layer::Details(_) | Layer::Space(_) => RightKind::Info,
        Layer::Members(_) => RightKind::Members,
        Layer::Thread { .. } | Layer::Pinned(_) | Layer::Threads(_) => RightKind::Thread,
        Layer::Search => RightKind::Search,
    }
}

/// The open conversation as the pane's rules need it.
fn pane_open(open: &protocol::Conversation) -> pane::Open {
    let direct = (open.kind == ConversationKind::Direct)
        .then(|| open.peer.as_ref().map(|peer| Key { id: peer.clone(), ..open.key.clone() }));
    pane::Open { key: open.key.clone(), direct }
}

/// The key a thread is read and posted under: its own id, on its conversation's account.
/// Slack's is `{channel}:{root}` and Teams' is `{channel};messageid={root}`, even before the
/// first reply. Discord's does not exist until the thread channel is created.
pub(super) fn thread_key(conversation: &Key, kind: ConversationKind, root: &Message) -> Option<Key> {
    let caps = Capabilities {
        threads: matches!(conversation.network, Network::Slack | Network::Teams | Network::Discord | Network::Tiny | Network::Mattermost),
        direct_threads: matches!(conversation.network, Network::Slack | Network::Mattermost),
        ..Capabilities::default()
    };
    let id = if let Some(thread) = &root.thread {
        thread.id.clone()
    } else if super::actions::starts_thread(root, &caps, kind) {
        match conversation.network {
            Network::Slack | Network::Tiny | Network::Mattermost if !conversation.id.contains(':') && !root.id.contains(':') => {
                format!("{}:{}", conversation.id, root.id)
            }
            Network::Teams if !conversation.id.contains(";messageid=") && !root.id.contains(";messageid=") => {
                format!("{};messageid={}", conversation.id, root.id)
            }
            _ => return None,
        }
    } else {
        return None;
    };
    Some(Key { id, ..conversation.clone() })
}

/// Whether a thread of `conversation` may be drawn, composer and all, beside `open`. The one
/// gate the pane's body passes before it draws a thread: never beside another conversation.
pub(super) fn thread_belongs(conversation: &Key, open: Option<&Key>) -> bool {
    open == Some(conversation)
}

impl Shell {
    fn open_key(&self) -> Option<&Key> {
        self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).map(|open| &open.key)
    }

    /// Starts applying the pane's rules after every change. Called while drawing the window,
    /// whatever it shows: a pane standing in for the conversation must follow too.
    pub(in crate::gui) fn follow_changes(&self, cx: &mut Context<Self>) {
        self.conversation_state.following.get_or_init(|| {
            #[cfg(feature = "gui-shot")]
            super::shot::steps(cx);
            cx.observe_self(|shell, cx| shell.follow_open(cx))
        });
    }

    /// After any change: a new conversation gets the pane its rules say; otherwise another
    /// view's change to the slot is taken in.
    fn follow_open(&mut self, cx: &mut Context<Self>) {
        self.restore_switches();
        let open = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref());
        let to = open.map(pane_open);
        if to == self.conversation_state.side.fitted {
            self.take_in(cx);
            return;
        }
        self.close_header_overflow();
        let in_tiny_drawer = self.in_tiny_drawer(to.as_ref());
        let side = &mut self.conversation_state.side;
        // Tiny's right pane is its own drawer: Discord/Slack's sticky switches must not cover it.
        let switches = if in_tiny_drawer { pane::Switches::default() } else { side.switches };
        if let Some(previous) = side.before_search.as_mut() {
            *previous = pane::follow(previous, switches, to.as_ref(), &mut side.threads, side.narrow.get());
        }
        side.stack = pane::follow(&side.stack, switches, to.as_ref(), &mut side.threads, side.narrow.get());
        side.fitted = to;
        side.asked = false;
        self.install(cx);
    }

    /// Whether `to` is a Tiny conversation shown inside Tiny's own home (its right pane is the
    /// Tiny drawer there, not the shared sticky Details/Members switches).
    fn in_tiny_drawer(&self, to: Option<&pane::Open>) -> bool {
        matches!(self.sidebar_state.mode, crate::gui::sidebar::Mode::Network(Network::Tiny))
            && to.is_some_and(|open| open.key.network == Network::Tiny)
    }

    /// Reads the two switches from what the window remembers, once, before anything uses them:
    /// a header button pressed before the first change would otherwise be undone by it.
    fn restore_switches(&mut self) {
        if self.conversation_state.side.restored {
            return;
        }
        let state = &self.layout_state;
        let side = &mut self.conversation_state.side;
        side.restored = true;
        side.switches.direct = state.details_directs;
        side.switches.channel = if state.details_channels { pane::ChannelSwitch::Members } else { pane::ChannelSwitch::Off };
    }

    /// For `--shot`: the channel switch on Members, as a wider window would have left it.
    #[cfg(feature = "gui-shot")]
    pub(super) fn members_switch_on(&mut self, cx: &mut Context<Self>) {
        self.restore_switches();
        self.conversation_state.side.switches.channel = pane::ChannelSwitch::Members;
        self.conversation_state.side.fitted = None;
        self.follow_open(cx);
    }

    /// Puts what the stack says in the layout's slot, and builds the views it needs.
    fn install(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.conversation_state.side.stack.base, Some(Layer::Search)) {
            self.conversation_state.side.before_search = None;
        }
        self.remember_switches(cx);
        let stack = self.conversation_state.side.stack.clone();
        match stack.thread() {
            Some((conversation, root)) => self.keep_thread(conversation, root, cx),
            None => drop(self.conversation_state.thread.borrow_mut().take()),
        }
        let top = stack.top().cloned();
        if let Some(layer @ (Layer::Profile(_) | Layer::Details(_))) = &top {
            // A person picked inside a Space is shown as that Space knows them.
            let space = self.snapshot.as_ref().and_then(|s| s.open.as_ref()).filter(|open| open.kind != ConversationKind::Direct);
            let space = space.and_then(|open| open.space.clone().map(|id| Key { id, ..open.key.clone() }));
            self.pane_show(layer, space, cx);
        }
        if let Some(Layer::Pinned(conversation)) = &top {
            self.ask_pins(conversation, cx);
        }
        if let Some(Layer::Threads(conversation)) = &top {
            let needs_load = self
                .conversation_state
                .side
                .channel_threads
                .as_ref()
                .is_none_or(|pane| pane.conversation != *conversation);
            if needs_load {
                self.ask_channel_threads(conversation.clone(), false, String::new(), None, cx);
            }
        }
        match top {
            Some(layer) => {
                let kind = kind_of(&layer);
                self.conversation_state.side.installed = Some(kind);
                self.open_right(RightPane { kind, title: layer.title().into(), count: None, body: draw_side }, cx);
            }
            None => {
                if self.conversation_state.side.installed.take().is_some() && self.right_kind().is_some() {
                    self.close_right(None, cx);
                }
            }
        }
        // Opening or closing the main thread moves that thread's draft.
        self.sync_popout_composers(cx);
    }

    /// Another view changed the slot: the ✕, `cmd-.`, a member row's profile, the members
    /// toggle. The stack takes the change in and the slot gets this view's body back.
    fn take_in(&mut self, cx: &mut Context<Self>) {
        let side = &self.conversation_state.side;
        let slot = self.right_kind();
        let mine = side.stack.top().map(kind_of);
        let shown = self.pane_subject(cx);
        if slot == mine {
            // The same kind, but another view may have put someone else in Details.
            let top = side.stack.top().filter(|top| matches!(top, Layer::Profile(_) | Layer::Details(_) | Layer::Space(_)));
            if let (Some(top), Some(shown)) = (top, shown) {
                if *top != shown {
                    let side = &mut self.conversation_state.side;
                    side.stack = pane::open(&side.stack, shown);
                    self.install(cx);
                }
            }
            return;
        }
        if slot.is_none() && matches!(self.conversation_state.side.stack.top(), Some(Layer::Search)) {
            self.dismiss_search(cx);
            return;
        }
        let mut thread_closed = false;
        let side = &mut self.conversation_state.side;
        match slot {
            // In a narrow window the pane stood in for the conversation, and "‹ #channel" or ✕
            // went back to it: sticky Details goes back to hiding with its switch still on.
            None if side.installed.is_some() && side.narrow.get() && side.stack.base.as_ref().is_some_and(Layer::is_details) => {
                let open = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).map(pane_open);
                let side = &mut self.conversation_state.side;
                side.stack = Stack { base: open.and_then(|open| pane::derived(side.switches, &open)), push: None };
                side.asked = false;
                self.install(cx);
            }
            None if side.installed.is_some() => {
                side.switches = pane::close(&side.stack, side.switches);
                side.stack = Stack::default();
                side.installed = None;
                // A search pane the ✕ closed goes with its stack, exactly as Esc's closing
                // does: no page behind, no field holding the keys.
                side.search = None;
                side.search_input = None;
                self.conversation_state.thread.borrow_mut().take();
                thread_closed = true;
            }
            Some(RightKind::Info) => {
                if let Some(shown) = shown {
                    side.asked = true;
                    side.stack = pane::open(&side.stack, shown);
                    self.install(cx);
                }
            }
            Some(RightKind::Members) => {
                if let Some(open) = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).map(pane_open) {
                    let side = &mut self.conversation_state.side;
                    side.switches.channel = pane::ChannelSwitch::Members;
                    side.stack = Stack { base: pane::derived(side.switches, &open), push: None };
                    self.install(cx);
                }
            }
            // Something this view does not draw (search, a sheet): the stack makes way, and a
            // thread in it is kept for its conversation.
            _ => {
                pane::keep_thread(&side.stack, &Stack::default(), &mut side.threads);
                side.stack = Stack::default();
                side.installed = None;
                thread_closed = true;
            }
        }
        if thread_closed {
            self.sync_popout_composers(cx);
        }
    }

    /// The open conversation's kind, when this thread still belongs to it. Anything else is
    /// treated as a thread, which does not synthesize a new one.
    fn open_kind(&self, conversation: &Key) -> ConversationKind {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.open.as_ref())
            .filter(|open| open.key == *conversation)
            .map(|open| open.kind)
            .unwrap_or(ConversationKind::Thread)
    }

    /// The thread view for this root, made once and kept while the stack holds it.
    fn keep_thread(&mut self, conversation: &Key, root: &Rc<Message>, cx: &mut Context<Self>) {
        let Some(key) = thread_key(conversation, self.open_kind(conversation), root) else {
            return;
        };
        let held = self.conversation_state.thread.borrow().as_ref().and_then(|thread| thread.read(cx).key().cloned());
        if held.as_ref() == Some(&key) {
            return;
        }
        let (title, rights) = self
            .snapshot
            .as_ref()
            .and_then(|s| s.open.as_ref())
            .map(|open| (open.title.clone(), open.rights))
            .unwrap_or_default();
        let can = self
            .snapshot
            .as_ref()
            .and_then(|s| s.account(&conversation.account()))
            .map(|status| status.can)
            .unwrap_or_default();
        let me = self.me(conversation);
        let (age_restricted, gated) = self.thread_age_gate(&key, conversation);
        let shell = cx.weak_entity();
        let root = root.clone();
        let view = cx.new(|cx| {
            // On a phone the thread is a page of its own, read as the conversation is.
            let metrics = if crate::gui::phone::active() { super::tokens::Metrics::PHONE } else { super::tokens::Metrics::DENSE };
            let mut view = Pane::new(metrics, true, shell, cx);
            view.show_thread(key, &title, &me, can, rights, root, age_restricted, gated, cx);
            view
        });
        *self.conversation_state.thread.borrow_mut() = Some(view);
    }

    /// The reply line under a message of the open conversation was clicked.
    pub(in crate::gui) fn open_thread_of(&mut self, conversation: Key, root: Rc<Message>, cx: &mut Context<Self>) {
        // A click that raced a switch belongs to a conversation no longer open.
        if self.open_key() != Some(&conversation) {
            return;
        }
        let kind = self.open_kind(&conversation);
        if thread_key(&conversation, kind, &root).is_some() {
            self.reveal_thread(conversation, root, cx);
            return;
        }
        // Discord's thread id is a channel that does not exist yet. Creating it is the click.
        let can = self
            .snapshot
            .as_ref()
            .and_then(|s| s.account(&conversation.account()))
            .map(|status| status.can)
            .unwrap_or_default();
        if conversation.network == Network::Discord && super::actions::starts_thread(&root, &can, kind) {
            self.start_discord_thread(conversation, root, cx);
        }
    }

    /// Puts the thread pane up. The root already names the thread, so the pane can load it.
    fn reveal_thread(&mut self, conversation: Key, root: Rc<Message>, cx: &mut Context<Self>) {
        if self.open_key() != Some(&conversation) {
            return;
        }
        let side = &mut self.conversation_state.side;
        side.threads.forget(&conversation);
        side.stack = pane::open(&side.stack, Layer::Thread { conversation, root });
        self.install(cx);
    }

    /// Asks Discord to create the thread, then opens it. The layer waits until the channel id
    /// is known: opening before that finds nothing to mount and would ask again.
    fn start_discord_thread(&mut self, conversation: Key, root: Rc<Message>, cx: &mut Context<Self>) {
        let request = Request::StartThread {
            conversation: conversation.clone(),
            message: Some(root.id.clone()),
            name: String::new(),
            private: false,
            auto_archive_minutes: None,
            first_message: String::new(),
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.open_key() != Some(&conversation) {
                    return;
                }
                let id = match answer {
                    Ok(Response::Conversation { conversation: started }) => started.key.id,
                    Ok(Response::Error { detail, .. }) => {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                        return;
                    }
                    Ok(_) => {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), "The thread could not be started.", cx);
                        return;
                    }
                    Err(err) => {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), crate::client::trouble_words("page", &err), cx);
                        return;
                    }
                };
                let mut message = (*root).clone();
                message.thread = Some(ThreadSummary { id, replies: 0, last: 0, participants: Vec::new(), unread: 0 });
                shell.reveal_thread(conversation, Rc::new(message), cx);
            });
        })
        .detach();
    }

    /// The header's Details button.
    pub(in crate::gui) fn toggle_details(&mut self, cx: &mut Context<Self>) {
        self.restore_switches();
        let Some(open) = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).map(pane_open) else {
            return;
        };
        let in_tiny_drawer = self.in_tiny_drawer(Some(&open));
        self.conversation_state.side.toggle_info(&open, in_tiny_drawer);
        self.install(cx);
    }

    /// The header's Members button.
    pub(in crate::gui) fn toggle_member_list(&mut self, cx: &mut Context<Self>) {
        self.restore_switches();
        let Some(open) = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).map(pane_open) else {
            return;
        };
        let side = &mut self.conversation_state.side;
        if !side.reveal_once(pane::ChannelSwitch::Members, &open) {
            let before = side.stack.clone();
            (side.stack, side.switches) = pane::toggle_members(&side.stack, side.switches, &open);
            pane::keep_thread(&before, &side.stack, &mut side.threads);
        }
        self.install(cx);
    }

    /// The switcher's "Search messages" row: the pane opens with the words already asked for.
    /// The field is filled to match, whose `set_text` is not an edit and emits nothing - the
    /// ask carries the words, so nothing depends on it emitting.
    pub(in crate::gui) fn open_message_search(&mut self, words: String, window: &mut Window, cx: &mut Context<Self>) {
        self.new_search_with(Scope::Everywhere, &words, window, cx);
    }

    /// Search in the conversation, or everywhere: the pane opens with its field focused, or,
    /// standing already, the scope switches and the asking starts again.
    pub(in crate::gui) fn open_search(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        // When another layer sits on top of Search, starting a search starts over. And a
        // conversation scope with nothing open names nothing — it asks everywhere, as the
        // switcher's row does, so a chip is lit.
        let scope = if scope == Scope::Conversation && self.open_key().is_none() {
            Scope::Everywhere
        } else {
            scope
        };
        if !matches!(self.conversation_state.side.stack.top(), Some(Layer::Search)) {
            self.conversation_state.side.search = None;
            self.conversation_state.side.search_input = None;
            self.new_search_with(scope, "", window, cx);
            return;
        }
        if let Some(page) = self.conversation_state.side.search.as_mut() {
            page.scope = scope;
            page.hits = None;
            page.picked = None;
            page.reset_network();
        }
        self.reask_search(cx);
        if let Some(field) = &self.conversation_state.side.search_input {
            window.focus(&field.input.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// Opens the search pane (or updates it when already open) pre-filled with `words`
    /// (for example when clicking a `#hashtag` or `$CASHTAG` in a message).
    pub(in crate::gui) fn open_search_with(&mut self, scope: Scope, words: &str, window: &mut Window, cx: &mut Context<Self>) {
        let scope = if scope == Scope::Conversation && self.open_key().is_none() {
            Scope::Everywhere
        } else {
            scope
        };
        if !matches!(self.conversation_state.side.stack.top(), Some(Layer::Search)) {
            self.conversation_state.side.search = None;
            self.conversation_state.side.search_input = None;
            self.new_search_with(scope, words, window, cx);
            return;
        }
        if let Some(page) = self.conversation_state.side.search.as_mut() {
            apply_search_query(page, scope, words);
        }
        if let Some(field) = &self.conversation_state.side.search_input {
            field.input.update(cx, |input, cx| input.set_text(words, cx));
            window.focus(&field.input.focus_handle(cx), cx);
        }
        self.reask_search(cx);
        cx.notify();
    }

    /// The strip's search button: Find in this conversation, or back out of it.
    pub(super) fn toggle_conversation_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.conversation_state.side.stack.top(), Some(Layer::Search)) {
            self.close_search(window, cx);
        } else {
            self.open_search(Scope::Conversation, window, cx);
        }
    }

    /// The Edit menu's two finds.
    pub(in crate::gui) fn search_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_search(Scope::Conversation, window, cx);
    }

    pub(in crate::gui) fn search_everywhere(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_search(Scope::Everywhere, window, cx);
    }

    /// A fresh search, seeded with the words it starts asked for. `open_search` and the
    /// switcher's row both come through here.
    fn new_search_with(&mut self, scope: Scope, words: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::new("Search messages", cx));
        let changed = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| match event {
            InputEvent::Changed => this.search_typed(cx),
            InputEvent::Submit => this.enter_search(cx),
        });
        let keys = cx.subscribe_in(&input, window, |this, _, event: &InputKey, window, cx| match event {
            InputKey::Escape => this.close_search(window, cx),
            InputKey::Up => this.move_search_pick(false, cx),
            InputKey::Down => this.move_search_pick(true, cx),
        });
        {
            let side = &mut self.conversation_state.side;
            side.search_input = Some(SearchField { input, _subscriptions: vec![changed, keys] });
            side.search = Some(fresh_page(scope, words));
            if !matches!(side.stack.base, Some(Layer::Search)) {
                side.before_search = Some(side.stack.clone());
            }
            side.stack = pane::open(&side.stack, Layer::Search);
        }
        self.install(cx);
        if let Some(field) = &self.conversation_state.side.search_input {
            window.focus(&field.input.focus_handle(cx), cx);
        }
        if !words.is_empty() {
            // The field is filled to match the ask. `set_text` is not an edit and emits
            // nothing, which is why the ask above carries the words itself.
            if let Some(field) = &self.conversation_state.side.search_input {
                field.input.update(cx, |input, cx| input.set_text(words, cx));
            }
        }
        self.reask_search(cx);
    }

    /// Restore the pane search replaced, whether closed by its button, Escape or clearing.
    fn dismiss_search(&mut self, cx: &mut Context<Self>) {
        let side = &mut self.conversation_state.side;
        side.search = None;
        side.search_input = None;
        side.stack = side.before_search.take().unwrap_or_default();
        self.install(cx);
    }

    /// Esc in the field: restore the previous pane and return the conversation's keys.
    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.conversation_state.side.stack.top(), Some(Layer::Search)) {
            return;
        }
        self.dismiss_search(cx);
        self.composer_focus(window, cx);
    }

    /// What the field holds now is what the cache is asked for.
    fn search_typed(&mut self, cx: &mut Context<Self>) {
        let words = self
            .conversation_state
            .side
            .search_input
            .as_ref()
            .map(|field| field.input.read(cx).text().to_owned())
            .unwrap_or_default();
        let Some(page) = self.conversation_state.side.search.as_mut() else {
            return;
        };
        if words == page.words {
            return;
        }
        page.words = words;
        page.hits = None;
        page.picked = None;
        page.reset_network();
        self.reask_search(cx);
    }

    /// Asks the cache for the page's words within its scope. The pane's scopes name the
    /// conversation open now, so a switch of conversation re-resolves the next ask.
    fn reask_search(&mut self, cx: &mut Context<Self>) {
        let (words, scope, asked) = {
            let side = &mut self.conversation_state.side;
            let Some(page) = side.search.as_mut() else {
                return;
            };
            side.search_asks += 1;
            page.failed = false;
            page.asked = side.search_asks;
            (page.words.clone(), page.scope, page.asked)
        };
        if words.trim().is_empty() {
            if let Some(page) = self.conversation_state.side.search.as_mut() {
                page.hits = None;
                page.reset_network();
            }
            cx.notify();
            return;
        }
        let open = self.open_with_space();
        let home = scope == Scope::Home;
        // A disconnected account can still search its cached DMs. Keep the
        // network request's connected-account policy separate.
        let home_account = home.then(|| {
            discord_home_target(self).or_else(|| {
                self.snapshot.as_ref()?.accounts.iter()
                    .find(|account| account.key.network == Network::Discord && account.link != Link::SignedOut)
                    .map(|account| account.key.clone())
            })
        }).flatten();
        let (conversation, space) = if home {
            (None, None)
        } else {
            scope_filters(scope, open.as_ref().map(|(key, space)| (key, space.as_deref())))
        };
        let request = Request::SearchMessages {
            home: home_account.clone(),
            conversation,
            network: home.then_some(Network::Discord),
            space,
            query: words.clone(),
            limit: protocol::PAGE_LIMIT,
        };
        self.off_thread(
            cx,
            move || ask(&request),
            move |this, answer, cx| {
                let Some(page) = this
                    .conversation_state
                    .side
                    .search
                    .as_mut()
                    .filter(|page| page.asked == asked && page.words == words && page.scope == scope)
                else {
                    return;
                };
                match answer {
                    Ok(Response::MessageHits { mut hits, .. }) => {
                        if home {
                            hits.retain(|hit| {
                                hit.space_title.is_empty()
                                    && hit.conversation.network == Network::Discord
                                    && home_account.as_ref().is_none_or(|account| &hit.conversation.account() == account)
                            });
                        }
                        page.hits = Some(hits);
                    }
                    Ok(_) | Err(_) => page.failed = true,
                }
                cx.notify();
            },
        );
    }

    /// The conversation open now, with the Space it sits in: what the pane's scopes name.
    fn open_with_space(&self) -> Option<(Key, Option<String>)> {
        let key = self.open_key()?.clone();
        let mut held = self
            .sidebar_state
            .held()
            .cloned()
            .chain(self.trees.values().flat_map(|tree| tree.conversations.iter().cloned()));
        let space = held.find(|conversation| conversation.key == key).and_then(|conversation| conversation.space.clone());
        Some((key, space))
    }

    /// Enter in the field: with a hit picked, open it; otherwise the network itself is asked
    /// when it can search here, or the first hit opens.
    fn enter_search(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.conversation_state.side.search.as_ref().map(|p| p.tab) {
            match tab {
                SearchTab::Files => {
                    self.ask_files(None, cx);
                    return;
                }
                SearchTab::Channels => {
                    self.ask_channels(cx);
                    return;
                }
                SearchTab::People => {
                    self.ask_side_people(cx);
                    return;
                }
                SearchTab::Messages => {}
            }
        }
        let (scope, first, picked) = match self.conversation_state.side.search.as_ref() {
            Some(page) => {
                let listed = page.listed();
                let first = listed.first().map(|(hit, _)| (*hit).clone());
                let picked = page.picked.as_ref().and_then(|(conv, id)| {
                    listed.iter().find(|(hit, _)| &hit.conversation == conv && hit.message_id == *id).map(|(hit, _)| (*hit).clone())
                });
                (page.scope, first, picked)
            }
            None => return,
        };
        if let Some(hit) = picked {
            self.open_search_hit(&hit, cx);
            return;
        }
        let can_ask_network = if scope == Scope::Everywhere {
            self.snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.accounts.iter().any(|a| a.link == Link::Connected && a.can.search_global))
        } else if scope == Scope::Home {
            discord_home_asks(self)
        } else {
            self.open_key().is_some_and(|key| {
                let can = self.snapshot.as_ref().and_then(|snapshot| snapshot.account(&key.account())).map(|account| account.can).unwrap_or_default();
                network_searches(&can, key.network, scope)
            })
        };
        if !can_ask_network {
            if let Some(hit) = first {
                self.open_search_hit(&hit, cx);
            }
            return;
        }
        self.ask_network(None, cx);
    }

    fn toggle_search_has(&mut self, has: protocol::SearchHas, cx: &mut Context<Self>) {
        if let Some(page) = self.conversation_state.side.search.as_mut() {
            page.filters.has = if page.filters.has == Some(has) { None } else { Some(has) };
            page.reset_network();
        }
        cx.notify();
    }

    fn toggle_search_mentions_me(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = self.conversation_state.side.search.as_mut() {
            page.filters.mentions_me = !page.filters.mentions_me;
            page.reset_network();
        }
        cx.notify();
    }

    fn toggle_search_pinned(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = self.conversation_state.side.search.as_mut() {
            page.filters.pinned = if page.filters.pinned == Some(true) { None } else { Some(true) };
            page.reset_network();
        }
        cx.notify();
    }

    fn set_search_sort(&mut self, sort: protocol::SearchSort, cx: &mut Context<Self>) {
        let (was_searched, tab) = if let Some(page) = self.conversation_state.side.search.as_mut() {
            if page.filters.sort == sort {
                return;
            }
            let had = page.network.is_some();
            page.filters.sort = sort;
            page.reset_network();
            (had, page.tab)
        } else {
            return;
        };
        if was_searched {
            match tab {
                SearchTab::Messages => self.ask_network(None, cx),
                SearchTab::Files => self.ask_files(None, cx),
                _ => {}
            }
        }
        cx.notify();
    }

    /// Channels and people visible for the active account, used for search token completion and parsing.
    fn search_lookup_lists(&self, account: Option<&protocol::AccountKey>) -> (Vec<(String, String)>, Vec<(String, String)>) {
        let mut channels: Vec<(String, String)> = Vec::new();
        let mut seen_ch = std::collections::HashSet::new();
        let all_rows = self.held_rows().chain(
            self.trees.values().flat_map(|tree| tree.conversations.iter().map(|row| row.as_ref())),
        );
        for row in all_rows {
            if account.is_some_and(|a| row.key.account() != *a) {
                continue;
            }
            if matches!(row.kind, ConversationKind::Channel | ConversationKind::Forum | ConversationKind::Thread)
                && seen_ch.insert(row.key.id.clone())
            {
                channels.push((row.title.clone(), row.key.id.clone()));
            }
        }
        let mut people: Vec<(String, String)> = Vec::new();
        let mut seen_p = std::collections::HashSet::new();
        for row in self.held_rows() {
            if account.is_some_and(|a| row.key.account() != *a) {
                continue;
            }
            if row.kind == ConversationKind::Direct {
                let id = row.peer.clone().unwrap_or_default();
                if !id.is_empty() && seen_p.insert(id.clone()) {
                    people.push((row.title.clone(), id));
                }
            }
        }
        (channels, people)
    }

    fn select_search_tab(&mut self, tab: SearchTab, cx: &mut Context<Self>) {
        if let Some(page) = self.conversation_state.side.search.as_mut() {
            page.tab = tab;
        }
        match tab {
            SearchTab::Files => self.ask_files(None, cx),
            SearchTab::Channels => self.ask_channels(cx),
            SearchTab::People => self.ask_side_people(cx),
            SearchTab::Messages => {}
        }
        cx.notify();
    }

    fn ask_files(&mut self, cursor: Option<String>, cx: &mut Context<Self>) {
        let Some(page) = self.conversation_state.side.search.as_ref() else {
            return;
        };
        let query = page.words.trim().to_owned();
        if query.is_empty() {
            return;
        }
        let sort = page.filters.sort;
        let scope = page.scope;
        let load_more = cursor.is_some();
        let open = self.open_with_space();
        let (conversation, space, account) = match scope {
            Scope::Conversation => (open.as_ref().map(|(k, _)| k.clone()), None, None),
            Scope::Space => (
                None,
                open.as_ref().and_then(|(k, sp)| {
                    sp.as_ref().map(|id| Key {
                        network: k.network,
                        account: k.account.clone(),
                        id: id.clone(),
                    })
                }),
                None,
            ),
            Scope::Everywhere => (
                None,
                None,
                open.as_ref().map(|(k, _)| k.account()).or_else(|| {
                    self.snapshot
                        .as_ref()
                        .and_then(|s| s.accounts.iter().find(|a| a.key.network == Network::Slack && a.link == Link::Connected))
                        .map(|a| a.key.clone())
                }),
            ),
            // Discord's direct-message scopes have no files search.
            Scope::AllDms | Scope::Home => return,
        };
        let asked = {
            let side = &mut self.conversation_state.side;
            side.search_asks += 1;
            if let Some(page) = side.search.as_mut() {
                page.network_asked = side.search_asks;
                page.files_loading = true;
                page.files_error = None;
            }
            side.search_asks
        };
        let request = Request::SearchFiles { conversation, space, account, query, sort, cursor };
        self.off_thread(
            cx,
            move || ask(&request),
            move |this, answer, cx| {
                let Some(page) = this.conversation_state.side.search.as_mut().filter(|p| p.network_asked == asked) else {
                    return;
                };
                page.files_loading = false;
                match answer {
                    Ok(Response::AccountFiles { items, cursor, .. }) => {
                        page.files_cursor = cursor;
                        if load_more {
                            page.files.get_or_insert_with(Vec::new).extend(items);
                        } else {
                            page.files = Some(items);
                        }
                    }
                    Ok(Response::Error { detail, .. }) => page.files_error = Some(detail),
                    Ok(_) => page.files_error = Some(crate::client::OTHER_ANSWER.to_owned()),
                    Err(err) => page.files_error = Some(crate::client::trouble_words("search files", &err)),
                }
                cx.notify();
            },
        );
    }

    fn ask_channels(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.conversation_state.side.search.as_ref() else {
            return;
        };
        let query = page.words.trim().to_owned();
        if query.is_empty() {
            return;
        }
        let open = self.open_with_space();
        let space = open
            .as_ref()
            .and_then(|(k, sp)| {
                sp.as_ref().map(|id| Key {
                    network: k.network,
                    account: k.account.clone(),
                    id: id.clone(),
                })
            })
            .or_else(|| self.spaces.iter().find(|s| s.key.network == Network::Slack).map(|s| s.key.clone()));
        let asked = {
            let side = &mut self.conversation_state.side;
            side.search_asks += 1;
            if let Some(page) = side.search.as_mut() {
                page.network_asked = side.search_asks;
                page.channels_loading = true;
            }
            side.search_asks
        };
        if let Some(space) = space {
            let request = Request::BrowseChannels { space, query, cursor: None, limit: 50 };
            self.off_thread(
                cx,
                move || ask(&request),
                move |this, answer, cx| {
                    let Some(page) = this.conversation_state.side.search.as_mut().filter(|p| p.network_asked == asked) else {
                        return;
                    };
                    page.channels_loading = false;
                    if let Ok(Response::BrowsedChannels { channels, .. }) = answer {
                        page.channels = Some(channels);
                    } else {
                        page.channels = Some(Vec::new());
                    }
                    cx.notify();
                },
            );
        } else {
            let request = Request::Find { network: None, query, limit: 50 };
            self.off_thread(
                cx,
                move || ask(&request),
                move |this, answer, cx| {
                    let Some(page) = this.conversation_state.side.search.as_mut().filter(|p| p.network_asked == asked) else {
                        return;
                    };
                    page.channels_loading = false;
                    if let Ok(Response::Conversations { conversations, .. }) = answer {
                        page.channels = Some(
                            conversations
                                .into_iter()
                                .map(|c| BrowsedChannel {
                                    key: c.key,
                                    name: c.title,
                                    topic: c.topic,
                                    members: 0,
                                    joined: c.joined,
                                    private: c.private,
                                    archived: c.archived,
                                })
                                .collect(),
                        );
                    } else {
                        page.channels = Some(Vec::new());
                    }
                    cx.notify();
                },
            );
        }
    }

    fn ask_side_people(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.conversation_state.side.search.as_ref() else {
            return;
        };
        let query = page.words.trim().to_owned();
        if query.is_empty() {
            return;
        }
        let network = if page.scope == Scope::Everywhere {
            None
        } else {
            self.open_key().map(|k| k.network)
        };
        let asked = {
            let side = &mut self.conversation_state.side;
            side.search_asks += 1;
            if let Some(page) = side.search.as_mut() {
                page.network_asked = side.search_asks;
                page.people_loading = true;
            }
            side.search_asks
        };
        let request = Request::People { network, relation: None, query: Some(query), offset: 0, limit: 50 };
        self.off_thread(
            cx,
            move || ask(&request),
            move |this, answer, cx| {
                let Some(page) = this.conversation_state.side.search.as_mut().filter(|p| p.network_asked == asked) else {
                    return;
                };
                page.people_loading = false;
                if let Ok(Response::People { people, .. }) = answer {
                    page.people = Some(people);
                } else {
                    page.people = Some(Vec::new());
                }
                cx.notify();
            },
        );
    }

    fn preview_and_open_channel(&mut self, key: Key, title: String, message_id: Option<String>, cx: &mut Context<Self>) {
        let req_key = key.clone();
        self.off_thread(
            cx,
            move || ask(&Request::PreviewChannel { conversation: req_key }),
            move |this, _, cx| {
                this.open_resolved_link(key.clone(), message_id.clone(), &title, cx);
            },
        );
    }

    fn apply_search_suggestion(&mut self, insert: &str, cx: &mut Context<Self>) {
        let next = {
            let Some(page) = self.conversation_state.side.search.as_mut() else {
                return;
            };
            let updated = apply_search_completion(&page.words, insert);
            page.words = updated.clone();
            page.reset_network();
            updated
        };
        if let Some(field) = self.conversation_state.side.search_input.as_ref() {
            field.input.update(cx, |input, cx| input.set_text(&next, cx));
        }
        self.reask_search(cx);
        cx.notify();
    }

    /// Asks the network itself for the page's words: a Space's own search, one conversation's,
    /// all Discord DMs, or everywhere across connected accounts that support global search.
    fn ask_network(&mut self, cursor: Option<String>, cx: &mut Context<Self>) {
        let Some(page) = self.conversation_state.side.search.as_ref() else {
            return;
        };
        let (words, scope, base_filters) = (page.words.clone(), page.scope, page.filters.clone());
        let raw: String = words.trim().chars().take(1024).collect();
        let (conversation, space, account_scope, where_at) = match scope {
            Scope::Conversation => {
                let Some(open) = self.snapshot.as_ref().and_then(|s| s.open.as_ref()) else {
                    return;
                };
                let key = open.key.clone();
                let name = if open.title.is_empty() { key.id.clone() } else { open.title.clone() };
                let where_at = format!("{} · {}", key.network.label(), name);
                (Some(key), None, None, where_at)
            }
            Scope::Space => {
                let Some((key, Some(space))) = self.open_with_space() else {
                    return;
                };
                let known = self
                    .spaces
                    .iter()
                    .find(|known| known.key.network == key.network && known.key.account == key.account && known.key.id == space)
                    .map_or_else(String::new, |known| known.name.clone());
                let where_at = format!("{} · {}", key.network.label(), if known.is_empty() { space.clone() } else { known });
                let space = Key { network: key.network, account: key.account.clone(), id: space };
                (None, Some(space), None, where_at)
            }
            Scope::Home => {
                if !discord_home_asks(self) {
                    return;
                }
                let Some(account) = discord_home_target(self) else {
                    return;
                };
                (None, None, Some(account), format!("{} · Direct messages", Network::Discord.label()))
            }
            Scope::AllDms => {
                let Some(key) = self.open_key().cloned() else {
                    return;
                };
                let where_at = format!("{} · All DMs", key.network.label());
                (None, None, Some(key.account()), where_at)
            }
            Scope::Everywhere => (None, None, None, "connected networks".to_owned()),
        };
        let target_account = conversation
            .as_ref()
            .map(Key::account)
            .or_else(|| space.as_ref().map(Key::account))
            .or_else(|| account_scope.clone());
        let (channels, people) = self.search_lookup_lists(target_account.as_ref());
        let parse_tokens = target_account.as_ref().is_none_or(|a| a.network != Network::Slack);
        let (trimmed, filters) = if parse_tokens {
            parse_search_query(&raw, &base_filters, target_account.as_ref(), &channels, &people, now())
        } else {
            (raw.clone(), base_filters)
        };
        if trimmed.is_empty() && filters.is_empty() {
            return;
        }
        let load_more = cursor.is_some();
        if !load_more && page.network_asked_for.as_deref() == Some(raw.as_str()) {
            return;
        }
        let asked = {
            let side = &mut self.conversation_state.side;
            side.search_asks += 1;
            if let Some(page) = side.search.as_mut() {
                page.network_asked = side.search_asks;
                page.network_asked_for = Some(raw.clone());
                page.network_asking = Some(where_at.clone());
            }
            side.search_asks
        };
        cx.notify();
        let request = Request::SearchNetwork {
            conversation,
            space,
            account: account_scope,
            network: None,
            query: trimmed,
            filters,
            cursor,
            home: scope == Scope::Home,
        };
        self.off_thread(
            cx,
            move || ask(&request),
            move |this, answer, cx| {
                let Some(page) = this.conversation_state.side.search.as_mut().filter(|page| page.network_asked == asked) else {
                    return;
                };
                page.network_asking = None;
                match answer {
                    Ok(Response::MessageHits { hits, cursor, not_searched, total, .. }) => {
                        page.network_cursor = cursor;
                        if total.is_some() || !load_more {
                            page.network_total = total;
                        }
                        if !not_searched.is_empty() || !load_more {
                            page.not_searched = not_searched;
                        }
                        if load_more {
                            if let Some(NetworkFound { result: Ok(existing), .. }) = page.network.as_mut() {
                                existing.extend(hits);
                            } else {
                                page.network = Some(NetworkFound { where_at, result: Ok(hits) });
                            }
                        } else {
                            page.network = Some(NetworkFound { where_at, result: Ok(hits) });
                        }
                    }
                    Ok(Response::Error { code, detail }) => {
                        page.network_asked_for = None;
                        page.network = Some(NetworkFound { where_at, result: Err(asked_words(code, &detail)) });
                    }
                    Ok(_) => {
                        page.network_asked_for = None;
                        page.network = Some(NetworkFound { where_at, result: Err(crate::client::OTHER_ANSWER.to_owned()) });
                    }
                    Err(err) => {
                        page.network_asked_for = None;
                        page.network = Some(NetworkFound { where_at, result: Err(crate::client::trouble_words("page", &err)) });
                    }
                }
                cx.notify();
            },
        );
    }

    /// The keyboard moves over the hits; Up from row 0 steps off the list so Enter can ask
    /// the network again.
    fn move_search_pick(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some(page) = self.conversation_state.side.search.as_mut() else {
            return;
        };
        page.move_pick(down);
        cx.notify();
    }

    /// Opens a conversation resolved from an in-app message/channel link, landing on `message_id`
    /// when supplied.
    pub(in crate::gui) fn open_resolved_link(
        &mut self,
        key: Key,
        message_id: Option<String>,
        title: &str,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane(cx);
        if self.open.as_ref() == Some(&key) {
            if let Some(id) = message_id {
                pane.update(cx, |pane, cx| pane.jump_to(&id, cx));
            }
            return;
        }
        if let Some(id) = message_id {
            pane.update(cx, |pane, _| pane.land_next(id));
        }
        let title = if title.is_empty() { key.id.clone() } else { title.to_owned() };
        self.select(key, &title, cx);
    }

    /// A search hit was clicked: its conversation opens on the message, or, being open already,
    /// jumps to it. An unjoined Slack channel hit opens as a read-only preview (`PreviewChannel`).
    pub(in crate::gui) fn open_search_hit(&mut self, hit: &MessageHit, cx: &mut Context<Self>) {
        let key = hit.conversation.clone();
        let title = if hit.title.is_empty() { hit.conversation.id.clone() } else { hit.title.clone() };
        if key.network == Network::Slack && !self.held_rows().any(|r| r.key == key) {
            self.preview_and_open_channel(key, title, Some(hit.message_id.clone()), cx);
            return;
        }
        // The pane may never have been built: nothing may have opened yet. It is made here, so
        // the landing reaches it before the conversation is told to open.
        let pane = self.pane(cx);
        if self.open.as_ref() == Some(&key) {
            pane.update(cx, |pane, cx| pane.jump_to(&hit.message_id, cx));
            return;
        }
        pane.update(cx, |pane, _| pane.land_next(hit.message_id.clone()));
        self.select(key, &title, cx);
    }

    /// For slice D's Details: the open conversation's pinned messages, over Details.
    pub(in crate::gui) fn open_pins(&mut self, cx: &mut Context<Self>) {
        let Some(conversation) = self.open_key().cloned() else {
            return;
        };
        let side = &mut self.conversation_state.side;
        side.stack = pane::open(&side.stack, Layer::Pinned(conversation));
        self.install(cx);
    }

    /// Opens or closes the channel's Active / Archived Threads browser pane.
    pub(super) fn toggle_channel_threads(&mut self, cx: &mut Context<Self>) {
        let Some(conversation) = self.open_key().cloned() else {
            return;
        };
        let showing = matches!(self.conversation_state.side.stack.top(), Some(Layer::Threads(k)) if k == &conversation);
        if showing {
            if !self.pane_pop(cx) {
                self.conversation_state.side.stack = Stack::default();
                self.install(cx);
            }
            return;
        }
        let side = &mut self.conversation_state.side;
        side.stack = pane::open(&side.stack, Layer::Threads(conversation.clone()));
        self.install(cx);
    }

    /// Loads active or archived threads for one channel from chatd.
    pub(super) fn ask_channel_threads(
        &mut self,
        conversation: Key,
        archived: bool,
        query: String,
        cursor: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let append = cursor.is_some();
        let existing = if append {
            self.conversation_state
                .side
                .channel_threads
                .as_ref()
                .filter(|p| p.conversation == conversation && p.archived == archived && p.query == query)
                .and_then(|p| p.threads.as_ref().and_then(|r| r.as_ref().ok()).cloned())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.conversation_state.side.channel_threads = Some(ChannelThreadsPane {
            conversation: conversation.clone(),
            archived,
            query: query.clone(),
            threads: if append { Some(Ok(existing.clone())) } else { None },
            cursor: cursor.clone(),
            more: false,
            loading: true,
        });
        cx.notify();
        let request = Request::ChannelThreads {
            conversation: conversation.clone(),
            archived,
            query: query.clone(),
            cursor,
        };
        self.off_thread(
            cx,
            move || ask(&request),
            move |this, answer, cx| {
                let Some(pane) = this
                    .conversation_state
                    .side
                    .channel_threads
                    .as_mut()
                    .filter(|p| p.conversation == conversation && p.archived == archived && p.query == query)
                else {
                    return;
                };
                pane.loading = false;
                match answer {
                    Ok(Response::ChannelThreads { mut threads, cursor, more, .. }) => {
                        if append {
                            let mut merged = existing;
                            for item in threads.drain(..) {
                                if !merged.iter().any(|e| e.conversation.key == item.conversation.key) {
                                    merged.push(item);
                                }
                            }
                            pane.threads = Some(Ok(merged));
                        } else {
                            pane.threads = Some(Ok(threads));
                        }
                        pane.cursor = cursor;
                        pane.more = more;
                    }
                    Ok(Response::Error { detail, .. }) => {
                        pane.threads = Some(Err(detail));
                        pane.more = false;
                    }
                    Ok(_) => {
                        pane.threads = Some(Err("Threads could not be loaded.".to_owned()));
                        pane.more = false;
                    }
                    Err(err) => {
                        pane.threads = Some(Err(crate::client::trouble_words("threads", &err)));
                        pane.more = false;
                    }
                }
                cx.notify();
            },
        );
    }

    /// Joins (`on: true`) or leaves (`on: false`) a Discord thread.
    pub(in crate::gui) fn toggle_follow_thread(&mut self, thread: Key, on: bool, cx: &mut Context<Self>) {
        let request = Request::FollowThread { conversation: thread.clone(), on };
        self.off_thread(
            cx,
            move || ask(&request),
            move |this, answer, cx| {
                match answer {
                    Ok(Response::Ok) => {
                        if let Some(pane) = this.conversation_state.side.channel_threads.as_mut() {
                            if let Some(Ok(list)) = pane.threads.as_mut() {
                                if let Some(item) = list.iter_mut().find(|t| t.conversation.key == thread) {
                                    item.conversation.followed = on;
                                }
                            }
                        }
                        this.refresh_row(thread, cx);
                    }
                    Ok(Response::Error { detail, .. }) => {
                        this.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                    }
                    Ok(_) => {
                        this.toast(Some(("icons/circle-alert.svg", theme::danger())), "Could not update thread membership.".to_owned(), cx);
                    }
                    Err(err) => {
                        this.toast(Some(("icons/circle-alert.svg", theme::danger())), crate::client::trouble_words("thread", &err), cx);
                    }
                }
                cx.notify();
            },
        );
    }

    /// The two switches go to the window's prefs, which keep them across a restart. Members
    /// or Details beside channels is this session's; the prefs say only on or off.
    fn remember_switches(&mut self, cx: &mut Context<Self>) {
        let switches = self.conversation_state.side.switches;
        let wanted = (switches.channel != pane::ChannelSwitch::Off, switches.direct);
        let state = &mut self.layout_state;
        if (state.details_channels, state.details_directs) != wanted {
            (state.details_channels, state.details_directs) = wanted;
            self.save_prefs(cx);
        }
    }

    /// What the header lights: the kind on screen now. Details hidden by a narrow window is
    /// not on screen, so its button is unlit.
    pub(super) fn pane_shows(&self, kind: fn(&Layer) -> bool) -> bool {
        !self.pane_tucked() && self.conversation_state.side.stack.top().is_some_and(kind)
    }

    /// The layout, each frame: whether the window is too narrow for the pane beside the
    /// conversation, and how wide the conversation is drawn.
    pub(in crate::gui) fn note_room(&self, narrow: bool, room: Option<f32>) {
        let side = &self.conversation_state.side;
        side.narrow.set(narrow);
        if let Some(room) = room {
            side.room.set(room);
        }
    }

    pub(in crate::gui) fn pane_narrow(&self) -> bool {
        self.conversation_state.side.narrow.get()
    }

    /// The conversation region's width in the last frame; 0 before the first.
    pub(in crate::gui) fn conversation_room(&self) -> f32 {
        self.conversation_state.side.room.get()
    }

    /// Details is on but hidden, because the window is too narrow for it (07 §4).
    pub(in crate::gui) fn pane_tucked(&self) -> bool {
        let side = &self.conversation_state.side;
        pane::tucked(&side.stack, side.narrow.get(), side.asked)
    }

    /// The crumb's way back: the pushed layer goes.
    fn pop(&mut self, cx: &mut Context<Self>) {
        self.pane_pop(cx);
    }

    /// Back from a layer pushed over another in the right pane (a Profile over Members): the
    /// pushed one goes. False when nothing was pushed, so back closes the pane.
    pub(in crate::gui) fn pane_pop(&mut self, cx: &mut Context<Self>) -> bool {
        let side = &mut self.conversation_state.side;
        if side.stack.base.is_none() || side.stack.push.take().is_none() {
            return false;
        }
        self.install(cx);
        true
    }

    /// What is up that the Escape ladder (07 §6) passes before the pane. The composer's own
    /// list, edit and reply are its to close while it has the keys.
    fn showing(&self, cx: &mut Context<Self>) -> Showing {
        let viewer = self.conversation_state.pane.get().is_some_and(|pane| pane.read(cx).viewer.is_some());
        Showing {
            autocomplete: false,
            menu: self.layout_state.menu.is_some() || self.conversation_state.header_overflow.get(),
            card: self.pane_card_open(cx),
            viewer,
            switcher: self.sidebar_state.switcher.is_some(),
            floating_sidebar: self.layout_state.floating,
            editing: self.composer_editing(cx).is_some(),
            replying: self.composer_replying(cx),
        }
    }

    /// Escape (07 §6), one step per press. False when the step belongs to a view that takes
    /// the key itself (the viewer, an edit, the card): nothing here closes in its place, so
    /// Details is never closed for it.
    pub(in crate::gui) fn pane_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let showing = self.showing(cx);
        let step = pane::escape(showing, &self.conversation_state.side.stack);
        self.escape_step(step, Some(window), cx)
    }

    /// For the composer: Escape found nothing of its own to close (no list, no edit, no reply),
    /// so the ladder goes on from there instead of the field letting go of the keys. One press
    /// closes a thread; with nothing open it reads to the newest, and the composer keeps focus.
    #[allow(dead_code)]
    pub(in crate::gui) fn composer_escaped(&mut self, cx: &mut Context<Self>) {
        // On a phone Escape is back (Android's back key arrives as it): one pushed page, so the
        // composer's having the keys does not keep the conversation from being left.
        if crate::gui::phone::active() {
            self.phone_back(None, cx);
            return;
        }
        if self.catch_up_escaped(cx) {
            return;
        }
        let showing = Showing { autocomplete: false, editing: false, replying: false, ..self.showing(cx) };
        let step = pane::escape(showing, &self.conversation_state.side.stack);
        self.escape_step(step, None, cx);
    }

    fn escape_step(&mut self, step: Step, window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        match step {
            Step::Menu => {
                self.menu_back();
                cx.notify();
            }
            Step::Switcher => match window {
                Some(window) => self.close_switcher(window, cx),
                None => return false,
            },
            Step::FloatingSidebar => {
                self.layout_state.floating = false;
                cx.notify();
            }
            Step::Pop => self.pop(cx),
            Step::ClosePane => {
                if matches!(self.conversation_state.side.stack.top(), Some(Layer::Search)) {
                    self.dismiss_search(cx);
                    if let Some(window) = window {
                        self.composer_focus(window, cx);
                    }
                    return true;
                }
                let side = &mut self.conversation_state.side;
                side.stack = Stack { base: None, push: None };
                side.search = None;
                side.search_input = None;
                self.install(cx);
                // The thread's composer may have had the keys: they go back to the conversation's.
                if let Some(window) = window {
                    self.composer_focus(window, cx);
                }
            }
            Step::Latest => {
                // A pane this view did not put there (search results, a sheet) closes first.
                if self.conversation_state.side.installed.is_none() && self.right_kind().is_some() {
                    self.close_right(window, cx);
                    return true;
                }
                if let Some(pane) = self.conversation_state.pane.get().cloned() {
                    pane.update(cx, |pane, cx| pane.go_to_bottom(cx));
                }
                self.mark_open_read(cx);
                if let Some(window) = window {
                    self.composer_focus(window, cx);
                }
            }
            Step::Autocomplete | Step::Card | Step::Viewer | Step::Edit | Step::Reply => return false,
        }
        true
    }

    fn ask_pins(&mut self, conversation: &Key, cx: &mut Context<Self>) {
        let side = &mut self.conversation_state.side;
        if side.pins.as_ref().is_some_and(|pins| pins.conversation == *conversation) {
            return;
        }
        side.pins = Some(Pins { conversation: conversation.clone(), messages: None });
        self.read_pins(conversation, cx);
    }

    /// Asks the network for the pins. What is listed stays until the answer replaces it.
    fn read_pins(&mut self, conversation: &Key, cx: &mut Context<Self>) {
        let request = Request::Pinned { conversation: conversation.clone() };
        let conversation = conversation.clone();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let messages = match answer {
                Ok(Response::Pinned { messages, .. }) => Ok(messages.into_iter().map(Rc::new).collect()),
                Ok(Response::Error { detail, .. }) => Err(detail),
                Ok(_) => Err("The pins could not be read.".to_owned()),
                Err(err) => Err(crate::client::trouble_words("page", &err)),
            };
            let _ = this.update(cx, |shell, cx| {
                if let Some(pins) = shell.conversation_state.side.pins.as_mut().filter(|pins| pins.conversation == conversation) {
                    pins.messages = Some(messages);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// A pin was clicked: the conversation shows it, as a reply quote would.
    /// Reloads the pins pane if it is currently showing `conversation`.
    pub(in crate::gui) fn refresh_pins(&mut self, conversation: &Key, cx: &mut Context<Self>) {
        // Asked again here: opening the pane a second time reads nothing, its list is already held.
        if self.conversation_state.side.pins.as_ref().is_some_and(|pins| pins.conversation == *conversation) {
            self.read_pins(conversation, cx);
        }
    }

    /// Unpins a message from the pins pane (every pin for `None`), reloading the list once the
    /// network confirms.
    fn unpin_message(&mut self, conversation: Key, message_id: Option<String>, cx: &mut Context<Self>) {
        let request = match message_id {
            Some(message_id) => Request::Pin { conversation: conversation.clone(), message_id, pinned: false, notify: false, me_only: false },
            None => Request::UnpinAll { conversation: conversation.clone() },
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Response::Ok) => {
                    this.refresh_pins(&conversation, cx);
                    if let Some(pane) = this.conversation_state.pane.get().cloned() {
                        pane.update(cx, |pane, cx| pane.refresh_pin_bar(cx));
                    }
                }
                Ok(Response::Error { detail, .. }) => {
                    if let Some(pane) = this.conversation_state.pane.get().cloned() {
                        pane.update(cx, |pane, cx| pane.say(detail, cx));
                    }
                }
                Err(err) => {
                    let why = crate::client::trouble_words("unpin", &err);
                    if let Some(pane) = this.conversation_state.pane.get().cloned() {
                        pane.update(cx, |pane, cx| pane.say(why, cx));
                    }
                }
                _ => {}
            });
        })
        .detach();
    }

    fn jump_to_pin(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(pane) = self.conversation_state.pane.get().cloned() {
            let id = id.to_owned();
            pane.update(cx, |pane, cx| pane.jump_to(&id, cx));
        }
    }

    pub(super) fn subscribe_pane(&self, pane: &Entity<Pane>, cx: &mut Context<Self>) {
        self.conversation_state.listening.get_or_init(|| {
            cx.subscribe(pane, |shell, pane, event: &PaneEvent, cx| match event {
                PaneEvent::OpenThread(root) => {
                    if let Some(conversation) = pane.read(cx).key().cloned() {
                        shell.open_thread_of(conversation, root.clone(), cx);
                    }
                }
                PaneEvent::OpenStory { peer, story_id } => {
                    shell.open_story_viewer(peer.clone(), story_id.clone(), cx);
                }
                PaneEvent::StopLiveLocation { conversation, message_id } => {
                    shell.stop_live_location(conversation.clone(), message_id.clone(), cx);
                }
            })
        });
    }
}

/// The right pane's body, whatever its kind. Nothing is drawn that is about a conversation
/// other than the open one, not even for a frame.
fn draw_side(shell: &Shell, window: &mut Window, cx: &mut Context<Shell>) -> AnyElement {
    let stack = &shell.conversation_state.side.stack;
    let open = shell.open_key();
    let Some(top) = stack.top() else {
        return div().into_any_element();
    };
    if stack.layers().filter_map(Layer::conversation).any(|conversation| Some(conversation) != open) {
        return div().into_any_element();
    }
    let body = match top {
        Layer::Profile(_) | Layer::Details(_) | Layer::Space(_) => shell.pane_details(window, cx),
        Layer::Members(_) => shell.pane_members(window, cx),
        Layer::Thread { conversation, .. } => draw_thread(shell, conversation, cx),
        Layer::Pinned(conversation) => draw_pins(shell, conversation, cx),
        Layer::Threads(conversation) => draw_channel_threads(shell, conversation, cx),
        Layer::Search => draw_search(shell, window, cx),
    };
    // A phone's page has one way back, its strip's chevron, which pops the pushed layer first:
    // no second back bar under it.
    let crumb = stack.push.as_ref().and(stack.base.as_ref()).filter(|_| !crate::gui::phone::active()).map(|base| crumb(base.title(), cx));
    div()
        .size_full()
        .flex()
        .flex_col()
        .children(crumb)
        .child(div().flex_1().min_h_0().child(body))
        .into_any_element()
}

/// The way back from a pushed layer to the base, at the pane's top.
// CONTRACT: the design puts the crumb in the pane's title strip, which `layout.rs` draws; it
// can call `side::crumb` there and this row goes.
fn crumb(base: &'static str, cx: &mut Context<Shell>) -> AnyElement {
    div()
        .flex_none()
        .h(px(36.))
        .px(px(8.))
        .flex()
        .items_center()
        .border_b_1()
        .border_color(theme::hairline())
        .child(
            div()
                .id("pane-crumb")
                .h(px(28.))
                .pl(px(4.))
                .pr(px(8.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()))
                .active(|style| style.bg(theme::pressed()))
                .child(glyph("icons/chevron-left.svg", 16., theme::text_soft()))
                .child(div().type_ui().font_weight(theme::MEDIUM).text_color(theme::text_soft()).child(base))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|shell, _, _, cx| shell.pop(cx))),
        )
        .into_any_element()
}

/// The message search's pane: what was asked, and the cache's hits, newest first. A cache row
/// says "cached". A direct-message hit Discord itself returned says "Discord".
fn draw_search(shell: &Shell, window: &mut Window, cx: &mut Context<Shell>) -> AnyElement {
    let Some(page) = shell.conversation_state.side.search.as_ref() else {
        return div().into_any_element();
    };
    let field = shell.conversation_state.side.search_input.as_ref().map(|field| field.input.clone());
    let head = div()
        .h(px(44.))
        .flex_none()
        .px(px(12.))
        .flex()
        .items_center()
        .gap(px(8.))
        .border_b_1()
        .border_color(theme::hairline())
        .child(match field {
            Some(field) => {
                let focused = field.focus_handle(cx).is_focused(window);
                crate::gui::components::search_field(focused)
                    .flex_1()
                    .min_w_0()
                    .child(div().flex_1().min_w_0().child(field))
                    .into_any_element()
            }
            None => div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(glyph("icons/search.svg", 14., theme::text_soft()))
                .child(div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text()).child(page.words.clone()))
                .into_any_element(),
        })
        .when(matches!(page.tab, SearchTab::Messages | SearchTab::Files), |head| {
            let label = if page.tab == SearchTab::Files { "Sort" } else { "Filters" };
            let arrow = if page.filters_open { "icons/chevron-up.svg" } else { "icons/chevron-down.svg" };
            let tone = if page.filters_open || !page.filters.is_empty() { theme::accent_text() } else { theme::text_soft() };
            head.child(
                div()
                    .id("search-options-toggle")
                    .role(gpui::Role::Button)
                    .aria_label(label)
                    .aria_expanded(page.filters_open)
                    .tab_index(0)
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .h(px(30.))
                    .px(px(6.))
                    .rounded(px(theme::R_CONTROL))
                    .type_small()
                    .text_color(tone)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .focus_visible(|s| s.shadow(theme::focus_ring_inset()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(page) = this.conversation_state.side.search.as_mut() {
                            page.filters_open = !page.filters_open;
                            cx.notify();
                        }
                    }))
                    .child(label)
                    .child(glyph(arrow, 13., tone)),
            )
        });
    // The scope's chips: the conversation open now, its Space, Discord's direct messages, or
    // the whole cache. One is the scope asked; a chip that cannot be asked is not drawn.
    let open = shell.open_with_space();
    let network = open.as_ref().map(|(key, _)| key.network);
    let in_space = open.as_ref().and_then(|(_, space)| space.as_deref()).is_some();
    let mut chips = div().flex_none().px(px(8.)).pt(px(8.)).pb(px(2.)).flex().flex_wrap().gap(px(6.));
    for candidate in [Scope::Conversation, Scope::Space, Scope::AllDms, Scope::Home, Scope::Everywhere] {
        let available = match candidate {
            Scope::Conversation => open.is_some(),
            Scope::Space => in_space,
            Scope::AllDms => network == Some(Network::Discord),
            // Inside a Discord conversation "All DMs" is this same search, so one chip is drawn.
            Scope::Home => network != Some(Network::Discord) && discord_home_target(shell).is_some(),
            Scope::Everywhere => true,
        };
        if !available {
            continue;
        }
        let lit = candidate == page.scope;
        chips = chips.child(
            div()
                .id(("search-scope", candidate as usize))
                .px(px(10.))
                .h(px(24.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .type_small()
                .cursor_pointer()
                .text_color(if lit { theme::text() } else { theme::text_soft() })
                .when(lit, |chip| chip.bg(theme::selected()))
                .hover(|style| style.bg(theme::hover()))
                .on_click(cx.listener(move |this, _, window, cx| this.open_search(candidate, window, cx)))
                .child(candidate.label(network)),
        );
    }
    // What the network said on Enter: a line that names what is being searched, what was
    // searched (with total count when the network gives one), or its word for why nothing came.
    let said = if let Some(where_at) = &page.network_asking {
        Some(format!("Searching {where_at}…"))
    } else {
        page.network.as_ref().map(|found| match &found.result {
            Ok(_) => match page.network_total {
                Some(total) => format!(
                    "Searched {} · {} result{}",
                    found.where_at,
                    total,
                    if total == 1 { "" } else { "s" }
                ),
                None => format!("Searched {}.", found.where_at),
            },
            Err(why) => why.clone(),
        })
    };
    let mut tabs_bar = div().flex_none().px(px(8.)).pt(px(4.)).pb(px(2.)).flex().flex_wrap().gap(px(4.));
    for tab in [SearchTab::Messages, SearchTab::Files, SearchTab::Channels, SearchTab::People] {
        let lit = page.tab == tab;
        tabs_bar = tabs_bar.child(
            div()
                .id(("search-tab", tab as usize))
                .px(px(8.))
                .h(px(22.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .type_small()
                .cursor_pointer()
                .text_color(if lit { theme::text() } else { theme::text_soft() })
                .when(lit, |chip| chip.bg(theme::selected()))
                .hover(|style| style.bg(theme::hover()))
                .on_click(cx.listener(move |this, _, _, cx| this.select_search_tab(tab, cx)))
                .child(tab.label()),
        );
    }

    let advanced = page.filters_open && matches!(page.tab, SearchTab::Messages | SearchTab::Files);
    let options = div()
        .id("search-options")
        .flex_none()
        .max_h(px(search_options_height(f32::from(window.viewport_size().height))))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .pb(px(6.))
        .border_b_1()
        .border_color(theme::hairline())
        .child(tabs_bar)
        .child(chips)
        .children(advanced.then(|| search_filters(shell, page, cx)));
    let body = search_results(shell, page, cx);
    let load_more = match page.tab {
        SearchTab::Messages => page.network_cursor.clone().map(|cursor| {
            div()
                .flex_none()
                .px(px(12.))
                .py(px(6.))
                .border_t_1()
                .border_color(theme::hairline())
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("search-load-more")
                        .px(px(12.))
                        .py(px(4.))
                        .rounded(px(theme::R_CONTROL))
                        .bg(theme::raised())
                        .type_small()
                        .text_color(theme::accent_text())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover()))
                        .on_click(cx.listener(move |this, _, _, cx| this.ask_network(Some(cursor.clone()), cx)))
                        .child("Load more"),
                )
        }),
        SearchTab::Files => page.files_cursor.clone().map(|cursor| {
            div()
                .flex_none()
                .px(px(12.))
                .py(px(6.))
                .border_t_1()
                .border_color(theme::hairline())
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("search-files-load-more")
                        .px(px(12.))
                        .py(px(4.))
                        .rounded(px(theme::R_CONTROL))
                        .bg(theme::raised())
                        .type_small()
                        .text_color(theme::accent_text())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover()))
                        .on_click(cx.listener(move |this, _, _, cx| this.ask_files(Some(cursor.clone()), cx)))
                        .child("Load more"),
                )
        }),
        SearchTab::Channels | SearchTab::People => None,
    };

    let footer = (!page.not_searched.is_empty()).then(|| {
        let names: Vec<&'static str> = page.not_searched.iter().map(|n| n.label()).collect();
        div()
            .flex_none()
            .px(px(12.))
            .py(px(6.))
            .border_t_1()
            .border_color(theme::hairline())
            .type_micro()
            .text_color(theme::text_faint())
            .child(format!("Not searched: {} — only what is on this PC", names.join(", ")))
    });

    let is_e2ee = |enc: protocol::Encryption| {
        matches!(enc, protocol::Encryption::EndToEnd | protocol::Encryption::EndToEndAfterPlain)
    };
    let encrypted_note = !page.words.trim().is_empty()
        && match page.scope {
            Scope::Conversation => shell.open_key().is_some_and(|key| {
                key.network == Network::Tiny
                    && shell.held_rows().any(|r| r.key == *key && is_e2ee(r.encryption))
            }),
            Scope::Space => shell.open_key().is_some_and(|key| {
                key.network == Network::Tiny
                    && shell.held_rows().any(|r| r.key.account() == key.account() && is_e2ee(r.encryption))
            }),
            Scope::Everywhere | Scope::AllDms | Scope::Home => false,
        };
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::canvas())
        .child(head)
        .child(options)
        .children(said.map(|line| div().flex_none().px(px(12.)).pb(px(4.)).type_small().text_color(theme::text_soft()).child(line)))
        .child(body)
        .children(load_more)
        .children(footer)
        .children(encrypted_note.then(|| {
            div()
                .flex_none()
                .px(px(12.))
                .py(px(8.))
                .border_t_1()
                .border_color(theme::hairline())
                .type_small()
                .text_color(theme::text_faint())
                .child("Encrypted conversations are searched on this device only. Messages this device hasn't loaded aren't included.")
        }))
        .into_any_element()
}


// Preserve room for results on a short window or at a large text size.
fn search_options_height(viewport: f32) -> f32 {
    (viewport * 0.35).clamp(76., 272.)
}

fn message_hits(shell: &Shell, page: &SearchPage, cx: &mut Context<Shell>) -> AnyElement {
    let listed = page.listed();
    if page.words.trim().is_empty() && page.filters.is_empty() {
        empty_state("icons/search.svg", "Search messages", "Type a word or phrase to find messages on this device.").into_any_element()
    } else if page.failed {
        let again = button("search-retry", ButtonKind::Secondary, "Try again").on_click(cx.listener(|this, _, _, cx| this.reask_search(cx)));
        empty_state_with("icons/search.svg", "Search didn't work", "", again).into_any_element()
    } else if page.hits.is_none() && page.network.is_none() && page.network_asking.is_none() {
        empty_state("icons/search.svg", "Searching messages…", "").into_any_element()
    } else if listed.is_empty() {
        let why = if page.network_asking.is_some() {
            "Searching…"
        } else {
            match page.network.as_ref().map(|found| &found.result) {
                Some(Ok(_)) => "Try another word or a different search scope.",
                Some(Err(why)) => why.as_str(),
                None => "No results on this device.",
            }
        };
        empty_state("icons/search.svg", "No matching messages", why).into_any_element()
    } else {
        let mut rows = div().id("search-hits").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().p(px(4.)).pb(px(4. + crate::gui::phone::tokens::safe_bottom()));
        for (ix, (hit, cached)) in listed.iter().enumerate() {
            let clicked = (*hit).clone();
            let picked = page
                .picked
                .as_ref()
                .is_some_and(|(conv, id)| conv == &hit.conversation && *id == hit.message_id);
            rows = rows.child(
                div()
                    .id(("hit", ix))
                    .flex_none()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .cursor_pointer()
                    .when(picked, |row| row.bg(theme::selected()))
                    .hover(|style| style.bg(theme::hover()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(page) = this.conversation_state.side.search.as_mut() {
                            page.picked = Some((clicked.conversation.clone(), clicked.message_id.clone()));
                        }
                        this.open_search_hit(&clicked, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(chat::mark(hit.conversation.network, 13., theme::text_faint()))
                            .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_faint()).child(said_at(hit)))
                            .child(div().flex_none().type_small().text_color(theme::text_soft()).child(age(now(), hit.sent))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child({
                                let gated = hit.age_restricted && !shell.age_gate_passed(&hit.conversation);
                                let snippet = if gated { chat::AGE_GATE_LINE.to_owned() } else { hit.snippet.clone() };
                                let highlights: Vec<(Range<usize>, HighlightStyle)> = if gated {
                                    Vec::new()
                                } else {
                                    matched(&hit.snippet, &page.words).into_iter().map(|range| (range, lit())).collect()
                                };
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .type_small()
                                    .text_color(theme::text_soft())
                                    .child(StyledText::new(SharedString::from(snippet)).with_highlights(highlights))
                            })
                            .when(*cached, |row| {
                                row.child(div().flex_none().type_micro().text_color(theme::text_soft()).child("cached"))
                            })
                            .when(!*cached && page.scope == Scope::Home, |row| {
                                row.child(div().flex_none().type_micro().text_color(theme::text_soft()).child("Discord"))
                            }),
                    ),
            );
        }
        crate::gui::components::scroll::scroll_page("search-scroll-frame", rows).into_any_element()
    }
}

fn search_filters(shell: &Shell, page: &SearchPage, cx: &mut Context<Shell>) -> AnyElement {
    let mut filter_chips = div().flex_none().px(px(8.)).pb(px(4.)).flex().flex_wrap().gap(px(4.));
    for (id, label, has) in [
        ("sf-files", "Has file", protocol::SearchHas::Files),
        ("sf-images", "Has image", protocol::SearchHas::Images),
        ("sf-videos", "Has video", protocol::SearchHas::Videos),
        ("sf-links", "Has link", protocol::SearchHas::Links),
    ] {
        let on = page.filters.has == Some(has);
        filter_chips = filter_chips.child(
            div()
                .id(id)
                .px(px(8.))
                .h(px(22.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .type_micro()
                .cursor_pointer()
                .text_color(if on { theme::on_accent() } else { theme::text_faint() })
                .bg(if on { theme::accent() } else { theme::raised() })
                .hover(|s| if on { s } else { s.bg(theme::hover()) })
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_search_has(has, cx)))
                .child(label),
        );
    }
    let mentions_on = page.filters.mentions_me;
    filter_chips = filter_chips.child(
        div()
            .id("sf-mentions")
            .px(px(8.))
            .h(px(22.))
            .rounded(px(theme::R_CONTROL))
            .flex()
            .items_center()
            .type_micro()
            .cursor_pointer()
            .text_color(if mentions_on { theme::on_accent() } else { theme::text_faint() })
            .bg(if mentions_on { theme::accent() } else { theme::raised() })
            .hover(|s| if mentions_on { s } else { s.bg(theme::hover()) })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_search_mentions_me(cx)))
            .child("Mentions me"),
    );
    let pinned_on = page.filters.pinned == Some(true);
    filter_chips = filter_chips.child(
        div()
            .id("sf-pinned")
            .px(px(8.))
            .h(px(22.))
            .rounded(px(theme::R_CONTROL))
            .flex()
            .items_center()
            .type_micro()
            .cursor_pointer()
            .text_color(if pinned_on { theme::on_accent() } else { theme::text_faint() })
            .bg(if pinned_on { theme::accent() } else { theme::raised() })
            .hover(|s| if pinned_on { s } else { s.bg(theme::hover()) })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_search_pinned(cx)))
            .child("Pinned"),
    );

    let mut sort_row = div().flex_none().px(px(8.)).pb(px(4.)).flex().flex_wrap().items_center().gap(px(4.));
    sort_row = sort_row.child(div().type_micro().text_color(theme::text_faint()).child("Sort:"));
    for (id, label, sort) in [
        ("sf-sort-newest", "Newest", protocol::SearchSort::Newest),
        ("sf-sort-oldest", "Oldest", protocol::SearchSort::Oldest),
        ("sf-sort-relevant", "Relevant", protocol::SearchSort::Relevance),
    ] {
        let on = page.filters.sort == sort;
        sort_row = sort_row.child(
            div()
                .id(id)
                .px(px(7.))
                .h(px(20.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .type_micro()
                .cursor_pointer()
                .text_color(if on { theme::text() } else { theme::text_faint() })
                .when(on, |chip| chip.bg(theme::selected()))
                .hover(|s| if on { s } else { s.bg(theme::hover()) })
                .on_click(cx.listener(move |this, _, _, cx| this.set_search_sort(sort, cx)))
                .child(label),
        );
    }

    let open_network = shell.open_key().map(|k| k.network);
    let modifier_suggestions = if matches!(open_network, Some(Network::Slack | Network::Discord)) {
        let account = shell.open_key().map(|k| k.account());
        let (channels_pairs, people) = shell.search_lookup_lists(account.as_ref());
        let items = if open_network == Some(Network::Discord) {
            discord_search_completions(&page.words, &channels_pairs, &people)
        } else {
            let channels: Vec<String> = channels_pairs
                .into_iter()
                .map(|(name, _)| if name.starts_with('#') { name } else { format!("#{name}") })
                .take(30)
                .collect();
            slack_search_completions(&page.words, &channels, &people)
        };
        (!items.is_empty()).then(|| {
            let mut row = div().flex_none().px(px(8.)).pb(px(4.)).flex().flex_wrap().gap(px(4.));
            for (six, item) in items.into_iter().take(6).enumerate() {
                let insert = item.insert.clone();
                row = row.child(
                    div()
                        .id(("sf-mod-comp", six))
                        .px(px(7.))
                        .h(px(20.))
                        .rounded(px(theme::R_CHIP))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .type_micro()
                        .cursor_pointer()
                        .bg(theme::raised())
                        .text_color(theme::text_soft())
                        .hover(|s| s.bg(theme::hover()).text_color(theme::text()))
                        .on_click(cx.listener(move |this, _, _, cx| this.apply_search_suggestion(&insert, cx)))
                        .child(item.label),
                );
            }
            row
        })
    } else {
        None
    };
    div()
        .flex_none()
        .flex()
        .flex_col()
        .pt(px(6.))
        .gap(px(4.))
        .when(page.tab == SearchTab::Messages, |filters| filters.child(filter_chips))
        .child(sort_row)
        .when(page.tab == SearchTab::Messages, |filters| filters.children(modifier_suggestions))
        .into_any_element()
}

fn search_results(shell: &Shell, page: &SearchPage, cx: &mut Context<Shell>) -> AnyElement {
    match page.tab {
        SearchTab::Files => {
            if page.words.trim().is_empty() {
                empty_state("icons/file.svg", "Search files.", "Type a filename or keyword.").into_any_element()
            } else if page.files_loading && page.files.is_none() {
                empty_state("icons/file.svg", "Searching files…", "Asking the network.").into_any_element()
            } else if let Some(err) = &page.files_error {
                empty_state("icons/file.svg", "Couldn't search files.", err).into_any_element()
            } else {
                let items = page.files.as_deref().unwrap_or_default();
                if items.is_empty() {
                    empty_state("icons/file.svg", "No matching files.", "Try another query.").into_any_element()
                } else {
                    let mut rows = div().id("search-files").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().p(px(4.)).pb(px(4. + crate::gui::phone::tokens::safe_bottom()));
                    for (ix, item) in items.iter().enumerate() {
                        let url = item.url.clone();
                        rows = rows.child(
                            div()
                                .id(("search-file", ix))
                                .flex_none()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(theme::R_CONTROL))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .cursor_pointer()
                                .hover(|style| style.bg(theme::hover()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !url.is_empty() {
                                        this.open_external_link(&url, window, cx);
                                    }
                                }))
                                .child(div().truncate().type_small().text_color(theme::text()).child(item.title.clone()))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .type_micro()
                                        .text_color(theme::text_soft())
                                        .child(div().min_w_0().truncate().child(item.sender.clone()))
                                        .child(div().flex_none().child(age(now(), item.sent))),
                                ),
                        );
                    }
                    crate::gui::components::scroll::scroll_page("search-files-scroll", rows).into_any_element()
                }
            }
        }
        SearchTab::Channels => {
            if page.words.trim().is_empty() {
                empty_state("icons/hash.svg", "Search channels.", "Type a channel name or topic.").into_any_element()
            } else if page.channels_loading && page.channels.is_none() {
                empty_state("icons/hash.svg", "Searching channels…", "").into_any_element()
            } else {
                let items = page.channels.as_deref().unwrap_or_default();
                if items.is_empty() {
                    empty_state("icons/hash.svg", "No matching channels.", "").into_any_element()
                } else {
                    let mut rows = div().id("search-channels").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().p(px(4.)).pb(px(4. + crate::gui::phone::tokens::safe_bottom()));
                    for (ix, ch) in items.iter().enumerate() {
                        let key = ch.key.clone();
                        let name = ch.name.clone();
                        let joined = ch.joined;
                        rows = rows.child(
                            div()
                                .id(("search-ch", ix))
                                .flex_none()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(theme::R_CONTROL))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .cursor_pointer()
                                .hover(|style| style.bg(theme::hover()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if joined {
                                        this.select(key.clone(), &name, cx);
                                    } else {
                                        this.preview_and_open_channel(key.clone(), name.clone(), None, cx);
                                    }
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(div().flex_1().truncate().type_small().text_color(theme::text()).child(ch.name.clone()))
                                        .when(!ch.joined, |row| {
                                            row.child(div().type_micro().text_color(theme::text_faint()).child("Preview"))
                                        }),
                                )
                                .when(!ch.topic.is_empty(), |row| {
                                    row.child(div().truncate().type_micro().text_color(theme::text_soft()).child(ch.topic.clone()))
                                }),
                        );
                    }
                    crate::gui::components::scroll::scroll_page("search-ch-scroll", rows).into_any_element()
                }
            }
        }
        SearchTab::People => {
            if page.words.trim().is_empty() {
                empty_state("icons/users.svg", "Search people.", "Type a name or handle.").into_any_element()
            } else if page.people_loading && page.people.is_none() {
                empty_state("icons/users.svg", "Searching people…", "").into_any_element()
            } else {
                let items = page.people.as_deref().unwrap_or_default();
                if items.is_empty() {
                    empty_state("icons/users.svg", "No matching people.", "").into_any_element()
                } else {
                    let mut rows = div().id("search-people").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().p(px(4.)).pb(px(4. + crate::gui::phone::tokens::safe_bottom()));
                    for (ix, person) in items.iter().enumerate() {
                        let key = person.key.clone();
                        rows = rows.child(
                            div()
                                .id(("search-person", ix))
                                .flex_none()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(theme::R_CONTROL))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .cursor_pointer()
                                .hover(|style| style.bg(theme::hover()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.details_person(key.clone(), None, cx);
                                }))
                                .child(div().truncate().type_small().text_color(theme::text()).child(person.name.clone()))
                                .when(!person.title.is_empty() || !person.handle.is_empty(), |row| {
                                    let sub = if !person.title.is_empty() { person.title.clone() } else { format!("@{}", person.handle) };
                                    row.child(div().truncate().type_micro().text_color(theme::text_soft()).child(sub))
                                }),
                        );
                    }
                    crate::gui::components::scroll::scroll_page("search-people-scroll", rows).into_any_element()
                }
            }
        }
        SearchTab::Messages => message_hits(shell, page, cx),
    }
}

/// The thread and its composer. The composer posts to the thread's own key, and only while
/// that thread belongs to the open conversation.
fn draw_thread(shell: &Shell, conversation: &Key, cx: &mut Context<Shell>) -> AnyElement {
    let thread = shell.conversation_state.thread.borrow().clone();
    let Some(thread) = thread.filter(|_| thread_belongs(conversation, shell.open_key())) else {
        return div().into_any_element();
    };
    let composer = thread.read(cx).open.as_ref().map(|open| (open.key.clone(), open.title.clone(), open.rights));
    let link = shell.snapshot.as_ref().map_or(Link::Offline, |snapshot| snapshot.account_link(conversation));
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::canvas())
        .child(div().flex_1().min_h_0().child(thread))
        .children(composer.map(|(key, title, rights)| shell.thread_composer(&key, &title, rights, link, cx)))
        .into_any_element()
}

fn draw_pins(shell: &Shell, conversation: &Key, cx: &mut Context<Shell>) -> AnyElement {
    let pins = shell.conversation_state.side.pins.as_ref().filter(|pins| pins.conversation == *conversation);
    let messages = match pins.and_then(|pins| pins.messages.as_ref()) {
        None => return div().into_any_element(),
        Some(Err(why)) => return empty_state("icons/pin.svg", "Pins aren't available", why).into_any_element(),
        Some(Ok(messages)) if messages.is_empty() => {
            return empty_state("icons/pin.svg", "Nothing pinned", "Pinned messages show here.").into_any_element();
        }
        Some(Ok(messages)) => messages,
    };
    let can_unpin = shell.snapshot.as_ref().is_some_and(|snapshot| {
        let caps = snapshot.account(&conversation.account()).map(|a| a.can).unwrap_or_default();
        let rights = snapshot.open.as_ref().filter(|o| o.key == *conversation).map(|o| o.rights).unwrap_or_default();
        caps.pins && rights.pin
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64);
    let rows = messages.iter().map(|message| {
        let id = message.id.clone();
        let unpin_id = message.id.clone();
        let unpin_conv = conversation.clone();
        let said = if !message.text.is_empty() {
            message.text.clone()
        } else if let Some(first) = message.attachments.first() {
            first.name.clone()
        } else {
            "Attachment".to_owned()
        };
        div()
            .id(gpui::ElementId::Name(format!("pin-{}", message.id).into()))
            .px(px(theme::PANE_PAD))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(8.))
                    .child(div().min_w_0().truncate().type_ui().font_weight(theme::SEMIBOLD).child(message.sender.name.clone()))
                    .child(div().flex_none().type_micro().text_color(theme::text_faint()).child(time::stamp(now, message.sent)))
                    .children(can_unpin.then(|| {
                        div()
                            .id(gpui::ElementId::Name(format!("unpin-{}", message.id).into()))
                            .ml_auto()
                            .flex_none()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(theme::R_CONTROL))
                            .type_micro()
                            .text_color(theme::text_soft())
                            .cursor_pointer()
                            .hover(|style| style.bg(theme::pressed()).text_color(theme::text()))
                            .child("Unpin")
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                cx.stop_propagation();
                                shell.unpin_message(unpin_conv.clone(), Some(unpin_id.clone()), cx);
                            }))
                    })),
            )
            .child(div().type_ui().text_color(theme::text_soft()).line_clamp(3).child(said))
            .children(message.pinned_by.as_ref().map(|who| {
                let meta = match message.pinned_at {
                    Some(at) if at > 0 => format!("Pinned by {who} · {}", time::stamp(now, at)),
                    _ => format!("Pinned by {who}"),
                };
                div().type_micro().text_color(theme::text_faint()).child(meta)
            }))
            .on_click(cx.listener(move |shell, _, _, cx| shell.jump_to_pin(&id, cx)))
    });
    // Telegram unpins a whole chat in one request.
    let unpin_all = (can_unpin && unpin_all_offered(conversation.network, messages.len())).then(|| {
        let all = conversation.clone();
        div().px(px(theme::PANE_PAD)).py(px(6.)).flex().justify_end().child(
            button("unpin-all", ButtonKind::Ghost, "Unpin all").on_click(cx.listener(move |shell, _, _, cx| shell.unpin_message(all.clone(), None, cx))),
        )
    });
    crate::gui::components::scroll::scroll_page(
        "pins-scroll-frame",
        div().id("pins").size_full().overflow_y_scroll().pt(px(4.)).pb(px(4. + crate::gui::phone::tokens::safe_bottom())).children(unpin_all).children(rows),
    )
    .into_any_element()
}

/// "Unpin all" is drawn where the network has the request and there is more than one pin.
fn unpin_all_offered(network: protocol::Network, pins: usize) -> bool {
    network == protocol::Network::Telegram && pins > 1
}

/// Active and archived threads of one Discord channel. Clicking a thread opens it without joining;
/// Join / Leave updates thread membership explicitly.
fn draw_channel_threads(shell: &Shell, conversation: &Key, cx: &mut Context<Shell>) -> AnyElement {
    let pane = shell
        .conversation_state
        .side
        .channel_threads
        .as_ref()
        .filter(|p| p.conversation == *conversation);
    let archived = pane.is_some_and(|p| p.archived);
    let conv_active = conversation.clone();
    let conv_archived = conversation.clone();
    let tab = |id: &'static str, label: &'static str, selected: bool, target_archived: bool, conv: Key| {
        div()
            .id(id)
            .px(px(10.))
            .py(px(4.))
            .rounded(px(theme::R_CONTROL))
            .type_small()
            .cursor_pointer()
            .when(selected, |el| el.bg(theme::selected()).text_color(theme::text()).font_weight(theme::MEDIUM))
            .when(!selected, |el| el.text_color(theme::text_soft()).hover(|s| s.bg(theme::hover())))
            .on_click(cx.listener(move |shell, _, _, cx| {
                shell.ask_channel_threads(conv.clone(), target_archived, String::new(), None, cx);
            }))
            .child(label)
    };
    let tabs = div()
        .flex_none()
        .px(px(theme::PANE_PAD))
        .py(px(8.))
        .border_b_1()
        .border_color(theme::hairline())
        .flex()
        .items_center()
        .gap(px(6.))
        .child(tab("threads-tab-active", "Active", !archived, false, conv_active))
        .child(tab("threads-tab-archived", "Archived", archived, true, conv_archived));

    let body: AnyElement = match pane.and_then(|p| p.threads.as_ref()) {
        None => div()
            .p(px(theme::PANE_PAD))
            .type_ui()
            .text_color(theme::text_faint())
            .child("Loading threads…")
            .into_any_element(),
        Some(Err(why)) => empty_state("icons/messages-square.svg", "Threads aren't available", why).into_any_element(),
        Some(Ok(list)) if list.is_empty() => {
            let empty_msg = if archived { "No archived threads in this channel." } else { "No active threads in this channel." };
            empty_state("icons/messages-square.svg", "No threads", empty_msg).into_any_element()
        }
        Some(Ok(list)) => {
            let clock = now();
            let rows = list.iter().map(|item| {
                let open_key = item.conversation.key.clone();
                let open_title = item.conversation.title.clone();
                let follow_key = item.conversation.key.clone();
                let joined = item.conversation.followed;
                let replies_label = if item.replies == 1 {
                    "1 reply".to_owned()
                } else {
                    format!("{} replies", item.replies)
                };
                let meta = if item.last_activity > 0 {
                    format!("{replies_label} · {}", time::stamp(clock, item.last_activity))
                } else {
                    replies_label
                };
                div()
                    .id(gpui::ElementId::Name(format!("chan-thread-{}", item.conversation.key.id).into()))
                    .px(px(theme::PANE_PAD))
                    .py(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.open_now(open_key.clone(), &open_title, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .children((item.conversation.private || item.locked).then(|| glyph("icons/lock.svg", 12., theme::text_faint())))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .type_ui()
                                    .font_weight(theme::SEMIBOLD)
                                    .text_color(theme::text())
                                    .child(item.conversation.title.clone()),
                            )
                            .child(
                                div()
                                    .id(gpui::ElementId::Name(format!("chan-thread-join-{}", item.conversation.key.id).into()))
                                    .flex_none()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(theme::R_CONTROL))
                                    .border_1()
                                    .border_color(theme::border())
                                    .type_micro()
                                    .text_color(if joined { theme::text_soft() } else { theme::accent_text() })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme::pressed()))
                                    .on_click(cx.listener(move |shell, _, _, cx| {
                                        cx.stop_propagation();
                                        shell.toggle_follow_thread(follow_key.clone(), !joined, cx);
                                    }))
                                    .child(if joined { "Leave" } else { "Join" }),
                            ),
                    )
                    .child(div().type_micro().text_color(theme::text_faint()).child(meta))
            });
            let load_more = pane.filter(|p| p.more && !p.loading).and_then(|p| {
                let cursor = p.cursor.clone()?;
                let conv = p.conversation.clone();
                let query = p.query.clone();
                Some(
                    div()
                        .px(px(theme::PANE_PAD))
                        .py(px(8.))
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .id("chan-threads-more")
                                .px(px(12.))
                                .py(px(4.))
                                .rounded(px(theme::R_CONTROL))
                                .bg(theme::raised())
                                .type_small()
                                .text_color(theme::accent_text())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover()))
                                .on_click(cx.listener(move |shell, _, _, cx| {
                                    shell.ask_channel_threads(conv.clone(), archived, query.clone(), Some(cursor.clone()), cx);
                                }))
                                .child("Load more"),
                        ),
                )
            });
            crate::gui::components::scroll::scroll_page(
                "channel-threads-scroll",
                div()
                    .id("channel-threads-list")
                    .size_full()
                    .overflow_y_scroll()
                    .pt(px(4.))
                    .pb(px(4. + crate::gui::phone::tokens::safe_bottom()))
                    .children(rows)
                    .children(load_more),
            )
            .into_any_element()
        }
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::canvas())
        .child(tabs)
        .child(div().flex_1().min_h_0().child(body))
        .into_any_element()
}

/// Where the message was said, as the spec's result line has it: the Space it sits in and the
/// conversation, or the conversation's id when it has no title yet.
fn said_at(hit: &MessageHit) -> String {
    let name = if hit.title.is_empty() {
        hit.conversation.id.as_str()
    } else {
        hit.title.as_str()
    };
    if hit.space_title.is_empty() {
        name.to_owned()
    } else {
        format!("{} › {name}", hit.space_title)
    }
}

/// One Slack search modifier completion suggestion shown as a clickable chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSuggestion {
    pub label: String,
    pub insert: String,
}

/// Computes Slack search modifier completion suggestions (`in:`, `from:`, `to:`, `has:`, `is:`,
/// `before:`, `after:`, `on:`, `during:`) for the active trailing token of `query`.
pub fn slack_search_completions(
    query: &str,
    channels: &[String],
    people: &[(String, String)],
) -> Vec<SearchSuggestion> {
    let trailing_space = query.ends_with(char::is_whitespace);
    let active = if trailing_space {
        ""
    } else {
        query.split_whitespace().last().unwrap_or("")
    };
    let lower = active.to_ascii_lowercase();
    let mut out = Vec::new();
    if let Some(rest) = lower.strip_prefix("in:") {
        let needle = rest.trim_start_matches('#');
        for ch in channels {
            let name = ch.trim_start_matches('#');
            if needle.is_empty() || name.to_ascii_lowercase().starts_with(needle) {
                let value = format!("in:#{name}");
                out.push(SearchSuggestion { label: value.clone(), insert: value });
            }
        }
        return out;
    }
    if let Some(rest) = lower.strip_prefix("from:").or_else(|| lower.strip_prefix("to:")) {
        let prefix = if lower.starts_with("from:") { "from:" } else { "to:" };
        let needle = rest.trim_start_matches('@');
        for (name, id) in people {
            let handle = name.trim().trim_start_matches('@');
            if needle.is_empty()
                || handle.to_ascii_lowercase().contains(needle)
                || id.to_ascii_lowercase().starts_with(needle)
            {
                let insert = if !id.is_empty() && (id.starts_with('U') || id.starts_with('W')) {
                    format!("{prefix}<@{id}>")
                } else {
                    format!("{prefix}@{handle}")
                };
                out.push(SearchSuggestion {
                    label: format!("{prefix}@{handle}"),
                    insert,
                });
            }
        }
        return out;
    }
    if let Some(rest) = lower.strip_prefix("has:") {
        for kind in ["link", "pin", "reaction", "file", "star"] {
            if rest.is_empty() || kind.starts_with(rest) {
                let value = format!("has:{kind}");
                out.push(SearchSuggestion { label: value.clone(), insert: value });
            }
        }
        return out;
    }
    if let Some(rest) = lower.strip_prefix("is:") {
        for kind in ["thread", "saved", "dm"] {
            if rest.is_empty() || kind.starts_with(rest) {
                let value = format!("is:{kind}");
                out.push(SearchSuggestion { label: value.clone(), insert: value });
            }
        }
        return out;
    }
    for date_prefix in ["before:", "after:", "on:", "during:"] {
        if let Some(rest) = lower.strip_prefix(date_prefix) {
            for preset in ["today", "yesterday", "this-week", "this-month"] {
                if rest.is_empty() || preset.starts_with(rest) {
                    let value = format!("{date_prefix}{preset}");
                    out.push(SearchSuggestion { label: value.clone(), insert: value });
                }
            }
            return out;
        }
    }
    // Suggest top-level Slack modifiers matching the current prefix (or default quick list when empty).
    let modifiers = [
        ("in:", "in:"),
        ("from:", "from:"),
        ("to:", "to:"),
        ("has:link", "has:link"),
        ("has:pin", "has:pin"),
        ("has:reaction", "has:reaction"),
        ("is:thread", "is:thread"),
        ("before:", "before:"),
        ("after:", "after:"),
        ("on:", "on:"),
        ("during:", "during:"),
    ];
    for (label, insert) in modifiers {
        if lower.is_empty() || label.starts_with(&lower) {
            out.push(SearchSuggestion {
                label: label.to_owned(),
                insert: insert.to_owned(),
            });
        }
    }
    out
}

/// Replaces the active trailing token in `query` with `insert`. Complete modifier values
/// (not ending in `:`) get a trailing space so the user can keep typing.
pub fn apply_search_completion(query: &str, insert: &str) -> String {
    let suffix = if insert.ends_with(':') { "" } else { " " };
    if query.is_empty() {
        return format!("{insert}{suffix}");
    }
    if query.ends_with(char::is_whitespace) {
        return format!("{query}{insert}{suffix}");
    }
    match query.rfind(char::is_whitespace) {
        Some(pos) => format!("{}{insert}{suffix}", &query[..=pos]),
        None => format!("{insert}{suffix}"),
    }
}

/// Computes Discord search modifier completion suggestions (`from:`, `mentions:`, `in:`, `has:`,
/// `before:`, `after:`, `during:`, `pinned:`, `authorType:`) for the active trailing token.
pub fn discord_search_completions(
    query: &str,
    channels: &[(String, String)],
    people: &[(String, String)],
) -> Vec<SearchSuggestion> {
    let trailing_space = query.ends_with(char::is_whitespace);
    let active = if trailing_space {
        ""
    } else {
        query.split_whitespace().last().unwrap_or("")
    };
    let lower = active.to_ascii_lowercase();
    let mut out = Vec::new();
    if let Some(rest) = lower.strip_prefix("in:") {
        let needle = rest.trim_start_matches('#');
        for (name, _) in channels {
            let bare = name.trim_start_matches('#');
            if needle.is_empty() || bare.to_ascii_lowercase().contains(needle) {
                let value = format!("in:#{bare}");
                out.push(SearchSuggestion { label: value.clone(), insert: value });
            }
        }
        return out;
    }
    if let Some(rest) = lower.strip_prefix("from:").or_else(|| lower.strip_prefix("mentions:")) {
        let prefix = if lower.starts_with("from:") { "from:" } else { "mentions:" };
        let needle = rest.trim_start_matches('@');
        for (name, id) in people {
            let handle = name.trim().trim_start_matches('@');
            if needle.is_empty()
                || handle.to_ascii_lowercase().contains(needle)
                || id.to_ascii_lowercase().starts_with(needle)
            {
                let value = format!("{prefix}{}", if id.is_empty() { handle } else { id });
                out.push(SearchSuggestion {
                    label: format!("{prefix}@{handle}"),
                    insert: value,
                });
            }
        }
        return out;
    }
    if let Some(rest) = lower.strip_prefix("has:") {
        for kind in ["link", "embed", "file", "image", "video", "sound", "sticker", "poll"] {
            if rest.is_empty() || kind.starts_with(rest) {
                let value = format!("has:{kind}");
                out.push(SearchSuggestion { label: value.clone(), insert: value });
            }
        }
        return out;
    }
    if let Some(rest) = lower.strip_prefix("pinned:") {
        for val in ["true", "false"] {
            if rest.is_empty() || val.starts_with(rest) {
                let value = format!("pinned:{val}");
                out.push(SearchSuggestion { label: value.clone(), insert: value });
            }
        }
        return out;
    }
    if let Some(rest) = lower.strip_prefix("authortype:") {
        for val in ["user", "bot", "webhook"] {
            if rest.is_empty() || val.starts_with(rest) {
                let value = format!("authorType:{val}");
                out.push(SearchSuggestion { label: value.clone(), insert: value });
            }
        }
        return out;
    }
    for date_prefix in ["before:", "after:", "during:"] {
        if let Some(rest) = lower.strip_prefix(date_prefix) {
            for preset in ["today", "yesterday", "this-week", "this-month"] {
                if rest.is_empty() || preset.starts_with(rest) {
                    let value = format!("{date_prefix}{preset}");
                    out.push(SearchSuggestion { label: value.clone(), insert: value });
                }
            }
            return out;
        }
    }
    for (label, insert) in [
        ("from:", "from:"),
        ("mentions:", "mentions:"),
        ("in:", "in:"),
        ("has:", "has:"),
        ("before:", "before:"),
        ("after:", "after:"),
        ("during:", "during:"),
        ("pinned:true", "pinned:true"),
        ("authorType:", "authorType:"),
    ] {
        if lower.is_empty() || label.to_ascii_lowercase().starts_with(&lower) {
            out.push(SearchSuggestion { label: label.to_owned(), insert: insert.to_owned() });
        }
    }
    out
}

/// Converts a civil UTC date `(year, month 1..=12, day 1..=31)` to Unix seconds at 00:00:00 UTC.
fn ymd_to_unix(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(1970..=2999).contains(&y) {
        return None;
    }
    let (y_adj, m_adj) = if m <= 2 { (y - 1, m as i64 + 9) } else { (y, m as i64 - 3) };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let doy = (153 * m_adj + 2) / 5 + (d as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400)
}

/// Parses a search date value (`YYYY-MM-DD`, `today`, `yesterday`, `this-week`, `this-month`) into
/// a `(start_unix, end_unix)` UTC range.
fn parse_date_range(value: &str, now_unix: i64) -> Option<(i64, i64)> {
    const DAY: i64 = 86_400;
    let day_start = now_unix.div_euclid(DAY) * DAY;
    match value.to_ascii_lowercase().as_str() {
        "today" => Some((day_start, day_start + DAY)),
        "yesterday" => Some((day_start - DAY, day_start)),
        "this-week" => Some((day_start - 6 * DAY, day_start + DAY)),
        "this-month" => Some((day_start - 29 * DAY, day_start + DAY)),
        other => {
            let mut parts = other.split('-');
            let y: i64 = parts.next()?.parse().ok()?;
            let m: u32 = parts.next()?.parse().ok()?;
            let d: u32 = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            let start = ymd_to_unix(y, m, d)?;
            Some((start, start + DAY))
        }
    }
}

/// Parses inline `key:value` filter tokens (`from:`, `mentions:`, `in:`, `has:`, `before:`,
/// `after:`, `during:`, `pinned:`, `authorType:`) out of a search string into structured
/// [`protocol::SearchFilters`], returning the remaining free-text query and merged filters.
pub fn parse_search_query(
    raw: &str,
    base: &protocol::SearchFilters,
    account: Option<&protocol::AccountKey>,
    channels: &[(String, String)],
    people: &[(String, String)],
    now_unix: i64,
) -> (String, protocol::SearchFilters) {
    let mut filters = base.clone();
    let mut words: Vec<&str> = Vec::new();
    let resolve_person = |val: &str| -> Option<Key> {
        let acct = account?;
        let cleaned = val.trim_start_matches("<@").trim_end_matches('>').trim_start_matches('@');
        if cleaned.is_empty() {
            return None;
        }
        if cleaned.bytes().all(|b| b.is_ascii_digit()) {
            return Some(Key::new(acct, cleaned));
        }
        let needle = cleaned.to_ascii_lowercase();
        people
            .iter()
            .find(|(name, id)| {
                name.trim().trim_start_matches('@').eq_ignore_ascii_case(&needle)
                    || id.eq_ignore_ascii_case(&needle)
            })
            .filter(|(_, id)| !id.is_empty())
            .map(|(_, id)| Key::new(acct, id))
    };
    let resolve_channel = |val: &str| -> Option<Key> {
        let acct = account?;
        let cleaned = val.trim_start_matches("<#").trim_end_matches('>').trim_start_matches('#');
        if cleaned.is_empty() {
            return None;
        }
        if cleaned.bytes().all(|b| b.is_ascii_digit()) {
            return Some(Key::new(acct, cleaned));
        }
        let needle = cleaned.to_ascii_lowercase();
        channels
            .iter()
            .find(|(name, id)| {
                name.trim().trim_start_matches('#').eq_ignore_ascii_case(&needle)
                    || id.eq_ignore_ascii_case(&needle)
            })
            .map(|(_, id)| Key::new(acct, id))
    };

    for token in raw.split_whitespace() {
        let Some((k, v)) = token.split_once(':') else {
            words.push(token);
            continue;
        };
        if v.is_empty() {
            words.push(token);
            continue;
        }
        match k.to_ascii_lowercase().as_str() {
            "from" => {
                if let Some(key) = resolve_person(v) {
                    filters.from = Some(key);
                } else {
                    words.push(token);
                }
            }
            "mentions" => {
                if v.eq_ignore_ascii_case("me") {
                    filters.mentions_me = true;
                } else if let Some(key) = resolve_person(v) {
                    filters.mentions = Some(key);
                } else {
                    words.push(token);
                }
            }
            "in" => {
                if let Some(key) = resolve_channel(v) {
                    filters.in_channel = Some(key);
                } else {
                    words.push(token);
                }
            }
            "has" => match v.to_ascii_lowercase().as_str() {
                "file" | "files" => filters.has = Some(protocol::SearchHas::Files),
                "link" | "links" => filters.has = Some(protocol::SearchHas::Links),
                "image" | "images" => filters.has = Some(protocol::SearchHas::Images),
                "video" | "videos" => filters.has = Some(protocol::SearchHas::Videos),
                "embed" | "embeds" => filters.has = Some(protocol::SearchHas::Embeds),
                "sound" | "sounds" | "audio" => filters.has = Some(protocol::SearchHas::Sounds),
                "sticker" | "stickers" => filters.has = Some(protocol::SearchHas::Stickers),
                "poll" | "polls" => filters.has = Some(protocol::SearchHas::Polls),
                _ => words.push(token),
            },
            "before" => {
                if let Some((start, _)) = parse_date_range(v, now_unix) {
                    filters.before = Some(start);
                } else {
                    words.push(token);
                }
            }
            "after" => {
                if let Some((_, end)) = parse_date_range(v, now_unix) {
                    filters.after = Some(end);
                } else {
                    words.push(token);
                }
            }
            "during" => {
                if let Some((start, end)) = parse_date_range(v, now_unix) {
                    filters.after = Some(start);
                    filters.before = Some(end);
                } else {
                    words.push(token);
                }
            }
            "pinned" => match v.to_ascii_lowercase().as_str() {
                "true" | "yes" => filters.pinned = Some(true),
                "false" | "no" => filters.pinned = Some(false),
                _ => words.push(token),
            },
            "authortype" => match v.to_ascii_lowercase().as_str() {
                "user" | "bot" | "webhook" => filters.author_type = Some(v.to_ascii_lowercase()),
                _ => words.push(token),
            },
            _ => words.push(token),
        }
    }
    (words.join(" "), filters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AccountKey, Network, ReplyTo, ThreadSummary};

    #[test]
    fn tiny_phone_info_opens_a_visible_page_without_changing_desktop_preferences() {
        let mut side = Side::default();
        side.narrow.set(true);
        let key = Key::new(&AccountKey { network: Network::Tiny, account: "example".into() }, "lobby");
        let open = pane::Open { key: key.clone(), direct: None };
        side.toggle_info(&open, true);
        assert_eq!(side.stack.top(), Some(&Layer::Details(key)));
        assert!(!pane::tucked(&side.stack, true, side.asked));
        assert_eq!(side.switches.channel, pane::ChannelSwitch::Off);
        side.toggle_info(&open, true);
        assert!(side.stack.top().is_none());
    }

    #[test]
    fn search_keeps_filters_out_of_the_way_until_requested() {
        assert!(!fresh_page(Scope::Conversation, "").filters_open);
        assert_eq!(search_options_height(720.), 252.);
        assert!(search_options_height(380.) < 140.);
        assert_eq!(search_options_height(1200.), 272.);
    }

    #[test]
    fn unpin_all_is_offered_on_telegram_with_more_than_one_pin() {
        assert!(unpin_all_offered(Network::Telegram, 2));
        assert!(!unpin_all_offered(Network::Telegram, 1));
        assert!(!unpin_all_offered(Network::Discord, 5));
    }

    fn key(id: &str) -> Key {
        Key::new(&AccountKey { network: Network::Slack, account: "T1".into() }, id)
    }

    #[test]
    fn slack_huddle_opens_its_thread_even_before_the_first_reply() {
        let conversation = Key { network: Network::Slack, account: "T1".into(), id: "C1".into() };
        let mut root = Message::plain("1760000200.000200", "Slack", "A huddle happened", 1760000200, false);
        root.kind = protocol::MessageKind::System;
        root.call = Some(protocol::CallNote {
            outcome: protocol::CallOutcome::Ended, caller_id: "U1".into(), seconds: None,
            participants: Vec::new(), video: false, call_id: None,
        });
        root.thread = Some(protocol::ThreadSummary {
            id: "C1:1760000200.000200".into(), replies: 0, unread: 0, last: 1760000200, participants: Vec::new(),
        });
        let thread = thread_key(&conversation, ConversationKind::Channel, &root).unwrap();
        assert_eq!(thread, Key { id: "C1:1760000200.000200".into(), ..conversation.clone() });
        assert_eq!(Layer::Thread { conversation, root: Rc::new(root) }.title(), "Huddle thread");
    }

    #[test]
    fn a_thread_posts_under_its_own_key_and_only_beside_its_conversation() {
        let mut root = Message::plain("m1", "Ines", "root", 0, false);
        let channel = ConversationKind::Channel;
        // Slack names the thread a first reply would start: the channel and this message.
        let started = thread_key(&key("C_a"), channel, &root).unwrap();
        assert_eq!((started.id.as_str(), started.account()), ("C_a:m1", key("C_a").account()));
        let discord = Key::new(&AccountKey { network: Network::Discord, account: "1".into() }, "C_a");
        assert_eq!(thread_key(&discord, channel, &root), None, "Discord's thread id is a channel that does not exist yet");
        let teams = Key::new(&AccountKey { network: Network::Teams, account: "1".into() }, "19:general@thread.tacv2");
        let chain = thread_key(&teams, channel, &root).unwrap();
        assert_eq!(chain.id, "19:general@thread.tacv2;messageid=m1");
        assert_eq!(thread_key(&teams, ConversationKind::Direct, &root), None, "a Teams chat does not start a thread");
        // Mattermost names it as Slack does, in a channel and in a chat, since a reply there is a thread.
        let mattermost = Key::new(&AccountKey { network: Network::Mattermost, account: "mm".into() }, "chan1");
        assert_eq!(thread_key(&mattermost, channel, &root).unwrap().id, "chan1:m1");
        assert_eq!(thread_key(&mattermost, ConversationKind::Direct, &root).unwrap().id, "chan1:m1");
        let mut broadcast = root.clone();
        broadcast.reply_to = Some(ReplyTo { id: "parent".into(), sender: "Ana".into(), snippet: "earlier".into(), person: None, deleted: false, thumb: None, story: false });
        assert_eq!(thread_key(&key("C_a"), channel, &broadcast), None);
        root.thread = Some(ThreadSummary { id: "C_a:m1".into(), replies: 2, last: 0, participants: Vec::new(), unread: 0 });
        let thread = thread_key(&key("C_a"), channel, &root).unwrap();
        assert_eq!((thread.id.as_str(), thread.account()), ("C_a:m1", key("C_a").account()));
        // Drawn, composer and all, only while its conversation is the one open.
        assert!(thread_belongs(&key("C_a"), Some(&key("C_a"))));
        assert!(!thread_belongs(&key("C_a"), Some(&key("C_b"))));
        assert!(!thread_belongs(&key("C_a"), None));
    }

    #[test]
    fn enter_asks_a_network_only_where_the_account_says_it_searches_and_for_a_scope_it_takes() {
        let searching = Capabilities { search: true, ..Capabilities::default() };
        assert!(network_searches(&searching, Network::Slack, Scope::Conversation));
        assert!(network_searches(&searching, Network::Slack, Scope::Space));
        assert!(network_searches(&searching, Network::Discord, Scope::Space));
        assert!(network_searches(&searching, Network::Discord, Scope::Home));
        assert!(!network_searches(&searching, Network::Slack, Scope::Home));
        assert!(!network_searches(&searching, Network::Telegram, Scope::Home), "direct messages are a Discord search");
        assert!(network_searches(&searching, Network::Tiny, Scope::Conversation));
        assert!(network_searches(&searching, Network::Tiny, Scope::Space));
        assert!(!network_searches(&searching, Network::Tiny, Scope::Everywhere));
        assert!(network_searches(&searching, Network::Telegram, Scope::Conversation));
        assert!(!network_searches(&searching, Network::Telegram, Scope::Space), "Telegram searches one conversation at a time");
        assert!(network_searches(&searching, Network::Teams, Scope::Conversation));
        assert!(network_searches(&searching, Network::Teams, Scope::Space));
        assert!(!network_searches(&searching, Network::Slack, Scope::Everywhere), "Everywhere requires search_global");
        let global = Capabilities { search: true, search_global: true, ..Capabilities::default() };
        assert!(network_searches(&global, Network::Telegram, Scope::Everywhere), "Telegram global search asks at Everywhere scope");
        assert!(network_searches(&global, Network::Teams, Scope::Everywhere), "Teams global search asks at Everywhere scope");
        // A network that has not said it searches is never asked, whatever the scope.
        let quiet = Capabilities::default();
        assert!(!network_searches(&quiet, Network::Slack, Scope::Conversation));
        assert!(!network_searches(&quiet, Network::Telegram, Scope::Conversation), "the demo answers no network search");
        assert!(!network_searches(&quiet, Network::Discord, Scope::Home));
        assert_eq!(Scope::Home.label(Some(Network::Discord)), "Direct messages");
    }

    #[test]
    fn a_scope_names_what_is_open_and_falls_back_to_everywhere() {
        let channel = key("C_a");
        let space = Key::new(&AccountKey { network: Network::Slack, account: "T1".into() }, "guild");

        // Everywhere asks for the whole cache, whatever is open.
        assert_eq!(scope_filters(Scope::Everywhere, None), (None, None));
        assert_eq!(scope_filters(Scope::Everywhere, Some((&channel, Some("guild")))), (None, None));

        // The conversation and its Space name what is open now.
        assert_eq!(scope_filters(Scope::Conversation, Some((&channel, Some("guild")))), (Some(channel.clone()), None));
        assert_eq!(scope_filters(Scope::Space, Some((&channel, Some("guild")))), (None, Some(space)));

        // A direct conversation has no Space, and with nothing open both name nothing: the
        // cache answers as a whole, as the switcher's row does.
        assert_eq!(scope_filters(Scope::Space, Some((&channel, None))), (None, None));
        assert_eq!(scope_filters(Scope::Conversation, None), (None, None));
        assert_eq!(scope_filters(Scope::Space, None), (None, None));
    }

    #[test]
    fn a_hit_row_names_its_space_and_conversation_or_falls_back_to_its_id() {
        let mut hit = MessageHit {
            conversation: key("C_a"),
            message_id: "1".into(),
            sent: 0,
            sender: "Ines".into(),
            snippet: "rules".into(),
            title: "general".into(),
            space_title: "Northwind".into(),
            outgoing: false,
            age_restricted: false,
        };
        assert_eq!(said_at(&hit), "Northwind › general");
        hit.space_title.clear();
        assert_eq!(said_at(&hit), "general");
        hit.title.clear();
        assert_eq!(said_at(&hit), "C_a");
        hit.space_title = "Northwind".into();
        assert_eq!(said_at(&hit), "Northwind › C_a");
    }

    #[test]
    fn the_switcher_s_words_start_asked_for() {
        // The switcher's row seeds its words into the page, so the first ask carries them
        // without relying on the field's `set_text`, which is not an edit and emits nothing.
        let page = fresh_page(Scope::Everywhere, "rules");
        assert_eq!((page.scope, page.words.as_str()), (Scope::Everywhere, "rules"));
        assert!(page.hits.is_none() && page.picked.is_none());
    }

    #[test]
    fn the_networks_hits_join_the_cache_s_and_the_picked_message_keeps_its_identity() {
        let mut page = SearchPage { words: "rules".into(), ..SearchPage::default() };
        let hit_of = |id: &str, sent: i64, conversation: &Key| MessageHit {
            conversation: conversation.clone(),
            message_id: id.into(),
            sent,
            sender: "mara".into(),
            snippet: "the rules".into(),
            title: String::new(),
            space_title: String::new(),
            outgoing: false,
            age_restricted: false,
        };
        page.hits = Some(vec![hit_of("1", 20, &key("C_a"))]);
        assert_eq!(page.listed().iter().map(|(hit, cached)| (hit.message_id.as_str(), *cached)).collect::<Vec<_>>(), [("1", true)]);
        // Picking the first row records its (conversation, message_id), and Up from row 0 clears it
        // so Enter can ask the network again.
        page.move_pick(true);
        assert_eq!(page.picked, Some((key("C_a"), "1".into())));
        page.move_pick(false);
        assert_eq!(page.picked, None);
        page.move_pick(true);
        // The network's own join newest first, and the one the cache already had dropped by id;
        // the picked message stays "1" even when a newer network hit lands above it.
        page.network = Some(NetworkFound {
            where_at: "Discord · Moss & Lichen".into(),
            result: Ok(vec![hit_of("1", 20, &key("C_a")), hit_of("2", 25, &key("C_b")), hit_of("3", 15, &key("C_c"))]),
        });
        assert_eq!(
            page.listed().iter().map(|(hit, cached)| (hit.message_id.as_str(), *cached)).collect::<Vec<_>>(),
            [("2", false), ("1", true), ("3", false)]
        );
        assert_eq!(page.picked, Some((key("C_a"), "1".into())));
    }

    #[test]
    fn slack_search_modifier_completions_and_formatting() {
        let channels = vec!["#general".into(), "#deployments".into(), "#design".into()];
        let people = vec![("Ana".into(), "U0ANA".into()), ("Ben".into(), "U0BEN".into())];

        let in_hits = slack_search_completions("deploy in:de", &channels, &people);
        assert_eq!(
            in_hits.iter().map(|s| s.insert.as_str()).collect::<Vec<_>>(),
            vec!["in:#deployments", "in:#design"]
        );
        assert_eq!(apply_search_completion("deploy in:de", "in:#deployments"), "deploy in:#deployments ");

        let from_hits = slack_search_completions("from:an", &channels, &people);
        assert_eq!(from_hits.len(), 1);
        assert_eq!(from_hits[0].label, "from:@Ana");
        assert_eq!(from_hits[0].insert, "from:<@U0ANA>");
        assert_eq!(apply_search_completion("from:an", "from:<@U0ANA>"), "from:<@U0ANA> ");

        let has_hits = slack_search_completions("has:p", &channels, &people);
        assert_eq!(has_hits.iter().map(|s| s.insert.as_str()).collect::<Vec<_>>(), vec!["has:pin"]);

        let before_hits = slack_search_completions("before:", &channels, &people);
        assert!(before_hits.iter().any(|s| s.insert == "before:today"));

        let during_hits = slack_search_completions("during:this", &channels, &people);
        assert!(during_hits.iter().any(|s| s.insert == "during:this-month"));

        // Prefix-only insertion does not add a trailing space so completion continues immediately.
        assert_eq!(apply_search_completion("deploy ", "from:"), "deploy from:");
    }

    #[test]
    fn discord_search_tokens_parse_into_structured_filters_and_completions() {
        let acct = AccountKey { network: Network::Discord, account: "1000".into() };
        let channels = vec![("general".into(), "4101".into()), ("design".into(), "4102".into())];
        let people = vec![("Ines".into(), "2001".into()), ("Sam".into(), "2002".into())];

        let (text, filters) = parse_search_query(
            "from:Ines mentions:Sam in:#general has:video during:2026-01-15 pinned:true authorType:bot hello world",
            &protocol::SearchFilters::default(),
            Some(&acct),
            &channels,
            &people,
            1_768_500_000,
        );
        assert_eq!(text, "hello world");
        assert_eq!(filters.from, Some(Key::new(&acct, "2001")));
        assert_eq!(filters.mentions, Some(Key::new(&acct, "2002")));
        assert_eq!(filters.in_channel, Some(Key::new(&acct, "4101")));
        assert_eq!(filters.has, Some(protocol::SearchHas::Videos));
        assert_eq!(filters.pinned, Some(true));
        assert_eq!(filters.author_type.as_deref(), Some("bot"));
        let expected_start = ymd_to_unix(2026, 1, 15).unwrap();
        assert_eq!(filters.after, Some(expected_start));
        assert_eq!(filters.before, Some(expected_start + 86_400));

        let has_sugg = discord_search_completions("has:v", &channels, &people);
        assert_eq!(has_sugg.iter().map(|s| s.insert.as_str()).collect::<Vec<_>>(), vec!["has:video"]);
        let from_sugg = discord_search_completions("from:in", &channels, &people);
        assert_eq!(from_sugg[0].insert, "from:2001");
        let in_sugg = discord_search_completions("in:des", &channels, &people);
        assert_eq!(in_sugg[0].insert, "in:#design");
    }

    #[test]
    fn hashtag_click_fills_search_field_and_resets_previous_hits() {
        let mut page = fresh_page(Scope::Conversation, "#rust");
        assert_eq!((page.scope, page.words.as_str()), (Scope::Conversation, "#rust"));
        assert!(page.hits.is_none());

        page.hits = Some(vec![MessageHit {
            conversation: key("u7002"),
            message_id: "10".into(),
            sent: 100,
            sender: "Odalys".into(),
            snippet: "learning #rust".into(),
            title: "Odalys".into(),
            space_title: String::new(),
            outgoing: false,
            age_restricted: false,
        }]);
        page.picked = Some((key("u7002"), "10".into()));

        apply_search_query(&mut page, Scope::Conversation, "$BTC");
        assert_eq!((page.scope, page.words.as_str()), (Scope::Conversation, "$BTC"));
        assert!(page.hits.is_none() && page.picked.is_none() && page.network.is_none());
    }
}
