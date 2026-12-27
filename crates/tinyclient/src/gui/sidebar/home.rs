//! The network homes that are lists of faces (`design/polish/02-discord-slack.md` §3,
//! `03-telegram-teams.md` §2, §5): Discord's Friends, requests, In voice, DMs and servers in
//! folders; Telegram's one chat list under folder tabs, with its Archive; Teams' Pinned, Chats,
//! Meetings and teams. Slack's home is its workspace's tree (`tree.rs`). Rows are 48 and 28
//! mixed, so the list is a GPUI `list` whose heights are known from each item's kind.

use crate::gui::layout::has_servers;
use protocol::{AccountStatus, Badge, Conversation, Folder, Key, Link, MeetingEvent, Network, Space, Special};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Discord DMs before "Show n more" (product rulings: 10).
pub const DMS_SHOWN: usize = 10;
/// In-voice rows before "n more".
pub const VOICE_SHOWN: usize = 3;
/// Teams chats shown at least, before "Show n more".
pub const CHATS_SHOWN: usize = 8;
/// A Teams chat active this recently is shown without asking.
pub const CHATS_ACTIVE: i64 = 7 * 86_400;
/// A meeting chat quiet this long moves into the Meetings fold.
pub const MEETING_QUIET: i64 = 14 * 86_400;

/// A list the home drills into, replacing itself until `‹`.
#[derive(Clone, PartialEq, Debug)]
pub enum Drill {
    /// All unread conversations and their unread messages in one list (#606).
    Unreads(Option<Key>),
    /// A Slack workspace's followed threads.
    Threads(Key),
    /// A Slack workspace's active drafts.
    Drafts(Key),
    /// Telegram's archive.
    Archive,
    /// Recent calls across an account's chats.
    Calls,
    /// Discord's message requests.
    Requests,
    /// A forum's topics.
    Topics(Rc<Conversation>),
    /// Discord's public servers.
    Discover,
}

/// What an action row does.
#[derive(Clone, PartialEq, Debug)]
pub enum Act {
    Friends,
    Requests,
    MoreDms,
    MoreVoice,
    Archive,
    Calls,
    CallsMissedToggle,
    CallsMore,
    CallsAccount(protocol::AccountKey),
    VoicemailMore,
    Meetings,
    MoreChats,
    /// Mark every unread conversation in the All Unreads view as read (#606).
    MarkAllUnreadsRead,
    /// Show or hide a team's opted-out channels. The id is the team's.
    Hidden(String),
    /// Discord's public-server list.
    Discover,
    /// Join one server from that list. The id is a snowflake, never a URL.
    JoinFound(String),
    /// The sheet that picks people for a new Messages group.
    NewGroup,
}

/// A section of the Discord home the user can fold and move.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Voice,
    Dms,
    Servers,
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Section::Voice => "In voice",
            Section::Dms => "Direct messages",
            Section::Servers => "Servers",
        }
    }
}

/// Consecutive calls with the same person collapsed into one row with a count.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CollapsedCall {
    pub latest: protocol::CallLogEntry,
    pub count: u32,
    pub message_ids: Vec<String>,
}

/// Collapses consecutive entries with the same conversation and missedness into one row,
/// matching the official Telegram Calls list.
pub fn collapse_call_entries(entries: &[protocol::CallLogEntry]) -> Vec<CollapsedCall> {
    let mut out: Vec<CollapsedCall> = Vec::new();
    for entry in entries {
        let is_missed = entry.note.outcome == protocol::CallOutcome::Missed && !entry.outgoing;
        if let Some(last) = out.last_mut() {
            let last_missed = last.latest.note.outcome == protocol::CallOutcome::Missed && !last.latest.outgoing;
            if last.latest.conversation == entry.conversation && last_missed == is_missed {
                last.count += 1;
                last.message_ids.push(entry.message_id.clone());
                continue;
            }
        }
        out.push(CollapsedCall {
            latest: entry.clone(),
            count: 1,
            message_ids: vec![entry.message_id.clone()],
        });
    }
    out
}

#[derive(Clone, PartialEq, Debug)]
pub enum Item {
    Header { label: &'static str, first: bool },
    /// A section header that folds its rows and can be reordered with the other sections.
    Section { which: Section, open: bool, first: bool },
    Chat(Rc<Conversation>),
    /// A voice channel or DM call with friends in it.
    Voice(Rc<Conversation>),
    /// A recent-calls row, optionally collapsed with adjacent entries.
    Call(CollapsedCall),
    Voicemail(protocol::Voicemail),
    Status(String),
    /// A 28 row that does something: `words` and the faint words or number after them.
    Action { act: Act, icon: &'static str, words: String, after: String, dot: Option<bool> },
    /// A server or team. `child`: inside a folder, on its spine.
    Space { index: usize, child: Option<u32>, open: Option<bool> },
    Folder { key: Key, name: String, color: Option<u32>, open: bool, lit: bool, mention: bool },
    /// A team's channel under its row.
    Channel(Rc<Conversation>),
    /// One of today's meetings, soonest first under Upcoming.
    Meeting(MeetingEvent),
    /// A conversation header inside the All Unreads view (#606), with its per-group Mark as read action.
    UnreadGroupHeader(Rc<protocol::UnreadGroup>),
    /// One unread message row inside the All Unreads view (#606).
    UnreadMessage { conversation: Key, title: String, message: Rc<protocol::Message> },
}

impl Item {
    pub fn height(&self) -> f32 {
        match self {
            Item::Header { first: true, .. } => crate::gui::theme::SECTION_FIRST,
            Item::Header { first: false, .. } => crate::gui::theme::SECTION,
            Item::Section { .. } if crate::gui::phone::active() => crate::gui::theme::row_height(crate::gui::theme::ROW_ONE),
            Item::Section { first: true, .. } => crate::gui::theme::SECTION_FIRST,
            Item::Section { first: false, .. } => crate::gui::theme::SECTION,
            Item::UnreadGroupHeader(_) => crate::gui::theme::row_height(32.),
            Item::UnreadMessage { .. } => crate::gui::theme::row_height(44.),
            Item::Chat(_) | Item::Voice(_) | Item::Call(_) | Item::Meeting(_) => {
                crate::gui::theme::row_height(crate::gui::theme::ROW_TWO)
            }
            Item::Voicemail(_) => crate::gui::theme::row_height(78.),
            _ => crate::gui::theme::row_height(crate::gui::theme::ROW_ONE),
        }
    }

    pub fn conversation(&self) -> Option<&Rc<Conversation>> {
        match self {
            Item::Chat(c) | Item::Voice(c) | Item::Channel(c) => Some(c),
            _ => None,
        }
    }

    pub fn anchor(&self) -> Option<String> {
        match self {
            Item::Chat(c) | Item::Voice(c) | Item::Channel(c) => Some(format!("c/{}", c.key.id)),
            Item::UnreadGroupHeader(g) => Some(format!("ug/{}", g.conversation.key.id)),
            Item::UnreadMessage { conversation, message, .. } => Some(format!("um/{}/{}", conversation.id, message.id)),
            Item::Call(c) => Some(format!("call/{}", c.latest.message_id)),
            Item::Voicemail(v) => Some(format!("voicemail/{}", v.id)),
            Item::Meeting(event) => Some(format!("m/{}", event.id)),
            Item::Folder { key, .. } => Some(format!("f/{}", key.id)),
            Item::Header { label, .. } => Some(format!("h/{label}")),
            Item::Section { which, .. } => Some(format!("h/{}", which.label())),
            _ => None,
        }
    }
}

/// Everything a home shows, read from chatd.
#[derive(Default)]
pub struct Home {
    pub network: Option<Network>,
    /// The network's own list: DMs, chats, in its order.
    pub chats: Vec<Rc<Conversation>>,
    /// Discord's message requests, counted.
    pub requests: u32,
    pub in_voice: Vec<Rc<Conversation>>,
    pub folders: Vec<Folder>,
    /// Discord friends online, and friend requests waiting (`Around`).
    pub online: usize,
    pub friend_requests: u32,
    /// Telegram's archive: its newest three and how many.
    pub archive: Vec<Rc<Conversation>>,
    pub archive_total: u32,
    /// The rows of the list drilled into.
    pub drilled: Vec<Rc<Conversation>>,
    /// Unread groups loaded for `Drill::Unreads` (#606).
    pub unreads: Vec<Rc<protocol::UnreadGroup>>,
    /// Recent calls loaded for `Drill::Calls`, newest first.
    pub calls: Vec<protocol::CallLogEntry>,
    pub calls_missed: bool,
    pub calls_next: Option<String>,
    pub calls_more: bool,
    pub calls_account: Option<protocol::AccountKey>,
    pub calls_error: String,
    pub voicemail: Vec<protocol::Voicemail>,
    pub voicemail_next: Option<String>,
    pub voicemail_error: String,
    /// The Telegram folder chosen, by id.
    pub folder: Option<String>,
    pub loaded: bool,
    /// The home has completed a read; sublist loading keeps its cached rows ready.
    pub loaded_once: bool,
    pub epoch: u64,
    // The user's folds, for this session.
    pub dms_all: bool,
    pub voice_all: bool,
    /// The user folded a section of the Discord home away.
    pub voice_folded: bool,
    pub servers_folded: bool,
    pub dms_folded: bool,
    /// The order of the Discord home sections, for this session.
    pub section_order: Vec<Section>,
    pub chats_all: bool,
    pub meetings_open: bool,
    pub opened: HashSet<String>,
    /// Teams whose hidden channels are listed, by team id.
    pub hidden_shown: HashSet<String>,
    /// Public servers from the Discover list, and the search that asked for them.
    pub discover: Vec<protocol::DiscoveredGuild>,
    pub discover_query: String,
    pub discover_total: u32,
    pub discover_error: String,
    /// Today's meetings for `upcoming_account`, soonest first.
    pub upcoming: Vec<MeetingEvent>,
    pub upcoming_account: String,
}

impl Home {
    /// Save the outgoing home and restore the destination without waiting for chatd.
    pub fn switch_network(&mut self, network: Option<Network>, saved: &mut HashMap<Network, Home>) {
        if self.network == network {
            return;
        }
        let mut outgoing = std::mem::take(self);
        // An answer started before leaving must never overwrite a restored home.
        outgoing.epoch += 1;
        outgoing.loaded = outgoing.loaded_once;
        outgoing.drilled.clear();
        outgoing.unreads.clear();
        if let Some(previous) = outgoing.network {
            saved.insert(previous, outgoing);
        }
        *self = network
            .map(|n| saved.remove(&n).unwrap_or_else(|| Home::for_network(n)))
            .unwrap_or_default();
    }

    pub fn for_network(network: Network) -> Home {
        let section_order = if has_servers(network) {
            // Order is intentional: In voice, then Servers, then Direct messages (changed from
            // the previous In voice, Direct messages, Servers).
            vec![Section::Voice, Section::Servers, Section::Dms]
        } else {
            Vec::new()
        };
        Home { network: Some(network), section_order, ..Home::default() }
    }

    /// Move a Discord home section into the other section's place (remove-then-insert so
    /// dragging the 4th onto the 1st shifts the 1st down rather than swapping it to the bottom).
    pub fn move_section(&mut self, moved: Section, target: Section) {
        if moved == target {
            return;
        }
        for section in [Section::Voice, Section::Servers, Section::Dms] {
            if !self.section_order.contains(&section) {
                self.section_order.push(section);
            }
        }
        if let Some(from) = self.section_order.iter().position(|section| *section == moved) {
            let section = self.section_order.remove(from);
            if let Some(to) = self.section_order.iter().position(|section| *section == target) {
                self.section_order.insert(to, section);
            } else {
                self.section_order.push(section);
            }
        }
    }
}

fn needs_me(c: &Conversation) -> bool {
    matches!(c.badge(), Badge::Count(_))
}

fn header(out: &mut Vec<Item>, label: &'static str) {
    out.push(Item::Header { label, first: out.is_empty() });
}

/// The Discord or Fluxer home: Friends and Message requests, then In voice, DMs and servers in the user's
/// section order. `open_space`: the Space of the open conversation. `unread`: the Unread segment,
/// which keeps only what has news.
pub fn discord(home: &Home, spaces: &[Space], open_space: Option<&str>, unread: bool) -> Vec<Item> {
    // Spaces arrive separately. Showing them before chats inserts DMs above visible rows.
    if !home.loaded_once {
        return Vec::new();
    }
    let mut out = Vec::new();
    if !unread || home.friend_requests > 0 {
        let after = if home.online > 0 { format!("{} online", home.online) } else { String::new() };
        out.push(Item::Action { act: Act::Friends, icon: "icons/users.svg", words: "Friends".into(), after, dot: None });
    }
    // Only Discord lists its public servers here.
    if !unread && home.network == Some(Network::Discord) {
        out.push(Item::Action { act: Act::Discover, icon: "icons/search.svg", words: "Discover".into(), after: String::new(), dot: None });
    }
    if home.requests > 0 && !unread {
        out.push(Item::Action { act: Act::Requests, icon: "icons/mail.svg", words: "Message requests".into(), after: home.requests.to_string(), dot: None });
    }
    let mut voice_rows = Vec::new();
    if !home.in_voice.is_empty() && !unread {
        let open = !home.voice_folded;
        voice_rows.push(Item::Section { which: Section::Voice, open, first: false });
        if open {
            let shown = if home.voice_all { home.in_voice.len() } else { VOICE_SHOWN.min(home.in_voice.len()) };
            voice_rows.extend(home.in_voice.iter().take(shown).cloned().map(Item::Voice));
            if home.in_voice.len() > shown {
                voice_rows.push(Item::Action { act: Act::MoreVoice, icon: "icons/chevron-down.svg", words: format!("{} more", home.in_voice.len() - shown), after: String::new(), dot: None });
            }
        }
    }
    let mut dm_rows = Vec::new();
    let dms = shown_dms(&home.chats, home.dms_all, unread);
    if !dms.0.is_empty() {
        let open = !home.dms_folded || unread;
        dm_rows.push(Item::Section { which: Section::Dms, open, first: false });
        if open {
            dm_rows.extend(dms.0.into_iter().map(Item::Chat));
            if dms.1 > 0 {
                dm_rows.push(Item::Action { act: Act::MoreDms, icon: "icons/chevron-down.svg", words: format!("Show {} more", dms.1), after: String::new(), dot: None });
            }
        }
    }
    let mut server_rows = Vec::new();
    let servers = servers(home.network, spaces, &home.folders, &home.opened, open_space, unread);
    if !servers.is_empty() {
        let open = !home.servers_folded || unread;
        server_rows.push(Item::Section { which: Section::Servers, open, first: false });
        if open {
            server_rows.extend(servers);
        }
    }
    let mut order = home.section_order.clone();
    for section in [Section::Voice, Section::Servers, Section::Dms] {
        if !order.contains(&section) {
            order.push(section);
        }
    }
    for section in order {
        let rows = match section {
            Section::Voice => &voice_rows,
            Section::Servers => &server_rows,
            Section::Dms => &dm_rows,
        };
        for mut item in rows.iter().cloned() {
            if let Item::Section { first, .. } = &mut item {
                *first = out.is_empty();
            }
            out.push(item);
        }
    }
    out
}

/// Every DM with a number, then the newest up to ten in all, in Discord's order. Answers the
/// rows and how many more there are.
pub fn shown_dms(chats: &[Rc<Conversation>], all: bool, unread: bool) -> (Vec<Rc<Conversation>>, usize) {
    if unread {
        return (chats.iter().filter(|c| c.badge() != Badge::None).cloned().collect(), 0);
    }
    if all {
        return (chats.to_vec(), 0);
    }
    let numbered = chats.iter().filter(|c| needs_me(c)).count();
    let mut room = DMS_SHOWN.saturating_sub(numbered);
    let shown: Vec<Rc<Conversation>> = chats
        .iter()
        .filter(|c| {
            if needs_me(c) {
                return true;
            }
            let take = room > 0;
            room = room.saturating_sub(1);
            take
        })
        .cloned()
        .collect();
    let more = chats.len() - shown.len();
    (shown, more)
}

/// The network's servers in the user's order, folders as groups. A folder starts collapsed and still lists
/// the open server and every server holding a number (rule 3).
pub fn servers(network: Option<Network>, spaces: &[Space], folders: &[Folder], opened: &HashSet<String>, open_space: Option<&str>, unread: bool) -> Vec<Item> {
    let mut out = Vec::new();
    let mut done: HashSet<&str> = HashSet::new();
    let news = |space: &Space| space.attention > 0 || space.unread;
    let wanted = |space: &Space| !unread || news(space) || open_space == Some(space.key.id.as_str());
    // Keep indices into the shell's mixed-network list. Look up each folder member
    // by account and id without rescanning the list or cloning the servers.
    let own = spaces.iter().enumerate().filter(|(_, s)| Some(s.key.network) == network);
    let mut by_folder = HashMap::new();
    let mut by_server = HashMap::new();
    for folder in folders {
        by_folder.entry((folder.key.account.as_str(), folder.key.id.as_str())).or_insert(folder);
    }
    if !folders.is_empty() {
        for (index, space) in own.clone() {
            by_server.entry((space.key.account.as_str(), space.key.id.as_str())).or_insert((index, space));
        }
    }
    for (index, space) in own {
        if done.contains(space.key.id.as_str()) {
            continue;
        }
        let account = space.key.account.as_str();
        let folder = space.folder.as_deref().and_then(|id| by_folder.get(&(account, id)).copied());
        let Some(folder) = folder.filter(|folder| folder.spaces.len() > 1) else {
            done.insert(&space.key.id);
            if wanted(space) {
                out.push(Item::Space { index, child: None, open: None });
            }
            continue;
        };
        let members: Vec<(usize, &Space)> = folder
            .spaces
            .iter()
            .filter_map(|id| by_server.get(&(account, id.as_str())).copied())
            .collect();
        for (_, member) in &members {
            done.insert(&member.key.id);
        }
        let open = opened.contains(&folder.key.id);
        let shown = |s: &Space| if open { wanted(s) } else { s.attention > 0 || open_space == Some(s.key.id.as_str()) };
        let hidden_news = members.iter().any(|(_, s)| news(s) && !shown(s));
        if unread && !members.iter().any(|(_, s)| news(s)) {
            continue;
        }
        let name = if folder.name.is_empty() {
            members.iter().take(3).map(|(_, s)| s.name.as_str()).collect::<Vec<_>>().join(", ")
        } else {
            folder.name.clone()
        };
        let mention = members.iter().any(|(_, s)| s.attention > 0) && hidden_news;
        out.push(Item::Folder { key: folder.key.clone(), name, color: folder.color, open, lit: hidden_news, mention });
        let color = folder.color.unwrap_or(0);
        out.extend(members.into_iter().filter(|(_, s)| shown(s)).map(|(index, _)| Item::Space { index, child: Some(color), open: None }));
    }
    out
}

/// The Telegram home: the Archive row first in All, then the chats (Telegram's pins first,
/// then newest; chatd's order), each once.
pub fn telegram(home: &Home) -> Vec<Item> {
    let mut out = Vec::new();
    if home.folder.is_none() {
        out.push(Item::Action { act: Act::Calls, icon: "icons/phone.svg", words: "Calls".into(), after: String::new(), dot: None });
    }
    if home.folder.is_none() && home.archive_total > 0 {
        let names: Vec<&str> = home.archive.iter().take(3).map(|c| c.title.as_str()).collect();
        let mention = home.archive.iter().any(|c| c.mentions > 0);
        let unread = home.archive.iter().any(|c| c.badge() != Badge::None);
        out.push(Item::Action { act: Act::Archive, icon: "icons/inbox.svg", words: "Archive".into(), after: names.join(", "), dot: (mention || unread).then_some(mention) });
    }
    let pinned = home.chats.iter().any(|c| c.pin.is_some());
    if pinned {
        header(&mut out, "Pinned");
        out.extend(home.chats.iter().filter(|c| c.pin.is_some()).cloned().map(Item::Chat));
        header(&mut out, "Chats");
    }
    out.extend(home.chats.iter().filter(|c| c.pin.is_none()).cloned().map(Item::Chat));
    out
}

/// The Signal home: the chats, starred ones first. Signal has no Spaces, folders or archive a
/// linked device hears of.
pub fn signal(home: &Home) -> Vec<Item> {
    let mut out = Vec::new();
    let starred = home.chats.iter().any(|c| c.starred);
    if starred {
        header(&mut out, "Pinned");
        out.extend(home.chats.iter().filter(|c| c.starred).cloned().map(Item::Chat));
        header(&mut out, "Chats");
    }
    out.extend(home.chats.iter().filter(|c| !c.starred).cloned().map(Item::Chat));
    out
}

/// Whether a network's home offers starting a group: a connected account of it may
/// (`Capabilities::groups`). Absent, not disabled, everywhere else.
pub fn offers_new_group(network: Network, accounts: &[AccountStatus]) -> bool {
    accounts.iter().any(|account| account.key.network == network && account.link == Link::Connected && account.can.groups > 0)
}

/// The Messages home: "New group" on an account that may start one, then the phone's Archive and
/// its Spam & blocked folder as rows when they hold something, then the chats.
pub fn messages(home: &Home, new_group: bool) -> Vec<Item> {
    let mut out = Vec::new();
    if new_group {
        out.push(Item::Action { act: Act::NewGroup, icon: "icons/users.svg", words: "New group".into(), after: String::new(), dot: None });
    }
    if home.archive_total > 0 {
        let names: Vec<&str> = home.archive.iter().take(3).map(|c| c.title.as_str()).collect();
        out.push(Item::Action { act: Act::Archive, icon: "icons/inbox.svg", words: "Archive".into(), after: names.join(", "), dot: None });
    }
    if home.requests > 0 {
        out.push(Item::Action { act: Act::Requests, icon: "icons/mail.svg", words: "Spam & blocked".into(), after: home.requests.to_string(), dot: None });
    }
    out.extend(signal(home));
    out
}

// CONTRACT: `Space` says nothing of a team being archived, so the "Archived teams" fold of
// `03` §5 is not drawn; archived teams list with the rest.
/// The Teams home: Pinned, Chats (never collapsed, at least eight), the Meetings fold, then the
/// teams, collapsed, each showing the channels that need me (rule 3) or all when opened.
pub fn teams(home: &Home, spaces: &[Space], channels: &dyn Fn(&Key) -> Vec<Rc<Conversation>>, open: Option<&Key>, now: i64) -> Vec<Item> {
    let mut out = vec![Item::Action { act: Act::Calls, icon: "icons/phone.svg", words: "Calls".into(), after: String::new(), dot: None }];
    let mut upcoming: Vec<&MeetingEvent> = home.upcoming.iter().filter(|event| event.start > 0 && crate::gui::time::same_day(event.start, now)).collect();
    upcoming.sort_by_key(|event| event.start);
    if !upcoming.is_empty() {
        header(&mut out, "Upcoming");
        out.extend(upcoming.into_iter().cloned().map(Item::Meeting));
    }
    if home.requests > 0 {
        out.push(Item::Action {
            act: Act::Requests,
            icon: "icons/mail.svg",
            words: "Message requests".into(),
            after: home.requests.to_string(),
            dot: None,
        });
    }
    let pinned_chats: Vec<&Rc<Conversation>> = home.chats.iter().filter(|c| c.starred || c.pin.is_some()).collect();
    let mut pinned_channels: Vec<Rc<Conversation>> = spaces
        .iter()
        .filter(|s| s.key.network == Network::Teams)
        .flat_map(|team| channels(&team.key))
        .filter(|c| c.pin.is_some())
        .collect();
    pinned_channels.sort_by_key(|c| c.pin.unwrap_or(i32::MAX));
    if !pinned_chats.is_empty() || !pinned_channels.is_empty() {
        header(&mut out, "Pinned");
        out.extend(pinned_chats.iter().map(|c| Item::Chat(Rc::clone(c))));
        out.extend(pinned_channels.into_iter().map(Item::Channel));
    }
    let rest: Vec<&Rc<Conversation>> = home.chats.iter().filter(|c| !(c.starred || c.pin.is_some())).collect();
    let quiet_meeting = |c: &Conversation| c.meeting && now - c.updated > MEETING_QUIET && c.badge() == Badge::None && open != Some(&c.key);
    let (meetings, chats): (Vec<&Rc<Conversation>>, Vec<&Rc<Conversation>>) = rest.into_iter().partition(|c| quiet_meeting(c));
    // My own Notes close the chats, as in Teams, whatever its last message.
    let (notes, chats): (Vec<&Rc<Conversation>>, Vec<&Rc<Conversation>>) = chats.into_iter().partition(|c| c.special == Special::Saved);
    let keep = |(ix, c): &(usize, &&Rc<Conversation>)| {
        home.chats_all || *ix < CHATS_SHOWN || c.badge() != Badge::None || !c.draft.is_empty() || now - c.updated <= CHATS_ACTIVE || open == Some(&c.key)
    };
    let shown: Vec<&Rc<Conversation>> = chats.iter().enumerate().filter(keep).map(|(_, c)| *c).collect();
    if !chats.is_empty() || !meetings.is_empty() || !notes.is_empty() {
        header(&mut out, "Chats");
        out.extend(shown.iter().chain(&notes).map(|c| Item::Chat(Rc::clone(c))));
        if chats.len() > shown.len() {
            out.push(Item::Action { act: Act::MoreChats, icon: "icons/chevron-down.svg", words: format!("Show {} more", chats.len() - shown.len()), after: String::new(), dot: None });
        }
        if !meetings.is_empty() {
            let names: Vec<&str> = meetings.iter().take(3).map(|c| c.title.as_str()).collect();
            let dot = meetings.iter().any(|c| c.badge() != Badge::None).then_some(false);
            out.push(Item::Action { act: Act::Meetings, icon: "icons/calendar.svg", words: "Meetings".into(), after: names.join(", "), dot });
            if home.meetings_open {
                out.extend(meetings.iter().map(|c| Item::Chat(Rc::clone(c))));
            }
        }
    }
    let teams: Vec<(usize, &Space)> = spaces.iter().enumerate().filter(|(_, s)| s.key.network == Network::Teams).collect();
    if !teams.is_empty() {
        header(&mut out, "Teams");
        for (index, team) in teams {
            let opened = home.opened.contains(&team.key.id);
            out.push(Item::Space { index, child: None, open: Some(opened) });
            let listed = channels(&team.key);
            let hidden = listed.iter().filter(|c| c.opted_out).count();
            let show_hidden = home.hidden_shown.contains(&team.key.id);
            let shown = listed.iter().filter(|c| {
                if c.pin.is_some() {
                    false
                } else if c.opted_out {
                    show_hidden && opened
                } else {
                    opened || c.badge() != Badge::None || open == Some(&c.key)
                }
            });
            out.extend(shown.map(|c| Item::Channel(Rc::clone(c))));
            if opened && hidden > 0 {
                let words = if show_hidden { "Hide hidden channels".to_owned() } else { format!("Show hidden ({hidden})") };
                out.push(Item::Action { act: Act::Hidden(team.key.id.clone()), icon: "icons/chevron-down.svg", words, after: String::new(), dot: None });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AccountKey, ConversationKind};

    fn key(id: &str) -> Key {
        Key { network: Network::Discord, account: "me".into(), id: id.into() }
    }

    fn chat(id: &str, unread: u32) -> Rc<Conversation> {
        let mut c = crate::gui::sidebar::tests::row(id, ConversationKind::Direct);
        c.unread = unread;
        Rc::new(c)
    }

    fn space(id: &str, folder: Option<&str>, attention: u32, unread: bool) -> Space {
        Space { key: key(id), name: id.into(), icon: None, position: 0, attention, unread, folder: folder.map(Into::into), muted: false, hide_muted: false, can_create_channels: false, can_create_invites: false, opt_in_channels: false, rights: protocol::SpaceRights::default(), can_manage_webhooks: false, can_manage_guild: false, can_manage_expressions: false }
    }

    fn folder(id: &str, spaces: &[&str]) -> Folder {
        Folder { key: key(id), name: id.into(), position: 0, color: Some(0x5865f2), spaces: spaces.iter().map(|s| (*s).to_owned()).collect(), unread: 0, mentions: 0 }
    }

    fn shape(items: &[Item], spaces: &[Space]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                Item::Header { label, .. } => format!("[{label}]"),
            Item::Section { which, open, .. } => format!("[{}{}]", which.label(), if *open { "" } else { "+" }),
                Item::Chat(c) | Item::Voice(c) | Item::Channel(c) => c.key.id.clone(),
                Item::Action { words, .. } => format!("<{words}>"),
                Item::Space { index, child, .. } => format!("{}{}", if child.is_some() { "." } else { "" }, spaces[*index].name),
                Item::Folder { name, open, lit, .. } => format!("{}{name}{}", if *open { "v" } else { ">" }, if *lit { "*" } else { "" }),
                Item::Call(c) => format!("call:{}", c.latest.name),
                Item::Voicemail(v) => format!("voicemail:{}", v.caller),
                Item::Status(words) => words.clone(),
                Item::Meeting(event) => format!("meet:{}", event.title),
                Item::UnreadGroupHeader(group) => format!("[{}]", group.conversation.title),
                Item::UnreadMessage { title, message, .. } => format!("{title}:{}", message.id),
            })
            .collect()
    }

    #[test]
    fn switching_networks_restores_chats_and_folds_without_a_read() {
        let mut saved = HashMap::new();
        let mut home = Home {
            loaded: true,
            loaded_once: true,
            chats: vec![chat("club", 0)],
            chats_all: true,
            epoch: 7,
            ..Home::for_network(Network::Signal)
        };
        home.switch_network(Some(Network::Discord), &mut saved);
        assert!(!home.loaded);
        home.switch_network(None, &mut saved);
        home.switch_network(Some(Network::Signal), &mut saved);
        assert!(home.loaded && home.loaded_once && home.chats_all);
        assert_eq!(home.chats[0].key.id, "club");
        assert_ne!(home.epoch, 7, "a pre-navigation read must be stale");
        assert_eq!(shape(&signal(&home), &[]), ["club"]);
    }

    #[test]
    fn leaving_a_sublist_restores_the_completed_home_loading_state() {
        let mut saved = HashMap::new();
        let mut home = Home {
            loaded_once: true,
            loaded: false,
            drilled: vec![chat("request", 0)],
            ..Home::for_network(Network::Discord)
        };
        home.switch_network(Some(Network::Signal), &mut saved);
        home.switch_network(Some(Network::Discord), &mut saved);
        assert!(home.loaded);
        assert!(home.drilled.is_empty());
        let epoch = home.epoch;
        home.switch_network(Some(Network::Discord), &mut saved);
        assert_eq!(home.epoch, epoch);
    }

    #[test]
    fn dms_show_every_one_with_a_number_then_the_newest_up_to_ten() {
        let mut chats: Vec<_> = (0..14).map(|n| chat(&format!("d{n}"), 0)).collect();
        chats[12] = chat("waiting", 2);
        let (shown, more) = shown_dms(&chats, false, false);
        assert_eq!(shown.len(), 10);
        assert_eq!(shown.last().unwrap().key.id, "waiting", "an older DM with a number is still shown");
        assert_eq!(shown[8].key.id, "d8");
        assert_eq!(more, 4);
        assert_eq!(shown_dms(&chats, true, false).0.len(), 14);
        assert_eq!(shown_dms(&chats, false, true).0.len(), 1);
    }

    #[test]
    fn discord_rows_keep_global_indices_and_folder_order_across_mixed_networks() {
        let mut other = space("first", None, 1, true);
        other.key.network = Network::Slack;
        let spaces = [
            other,
            space("last", Some("trail"), 0, false),
            space("lobby", None, 1, true),
            space("first", Some("trail"), 0, true),
        ];
        let mut wrong = folder("trail", &["lobby", "last"]);
        wrong.key.account = "other".into();
        let folders = [wrong, folder("trail", &["first", "missing", "last"])];
        let open = HashSet::from(["trail".to_owned()]);
        let rows = servers(Some(Network::Discord), &spaces, &folders, &open, None, false);
        assert_eq!(shape(&rows, &spaces), ["vtrail", ".first", ".last", "lobby"]);
        let indices: Vec<_> = rows.iter().filter_map(|row| match row {
            Item::Space { index, .. } => Some(*index),
            _ => None,
        }).collect();
        assert_eq!(indices, [3, 1, 2]);
        let unread = servers(Some(Network::Discord), &spaces, &folders, &open, None, true);
        assert_eq!(shape(&unread, &spaces), ["vtrail", ".first", "lobby"]);
    }

    #[test]
    fn a_collapsed_folder_still_lists_the_open_server_and_any_with_a_number() {
        let spaces = [
            space("loose", None, 0, false),
            space("a", Some("trail"), 0, true),
            space("b", Some("trail"), 2, false),
            space("c", Some("trail"), 0, false),
            space("d", Some("trail"), 0, false),
        ];
        let folders = [folder("trail", &["a", "b", "c", "d"])];
        let closed = servers(Some(Network::Discord), &spaces, &folders, &HashSet::new(), Some("d"), false);
        // `a` is plain unread and hidden: the folder itself lights up.
        assert_eq!(shape(&closed, &spaces), ["loose", ">trail*", ".b", ".d"]);
        let opened = servers(Some(Network::Discord), &spaces, &folders, &HashSet::from(["trail".to_owned()]), None, false);
        assert_eq!(shape(&opened, &spaces), ["loose", "vtrail", ".a", ".b", ".c", ".d"]);
        // Unread keeps only what has news.
        let news = servers(Some(Network::Discord), &spaces, &folders, &HashSet::from(["trail".to_owned()]), None, true);
        assert_eq!(shape(&news, &spaces), ["vtrail", ".a", ".b"]);
    }

    #[test]
    fn the_discord_home_reads_friends_requests_voice_dms_then_servers() {
        let spaces = [space("moss", None, 0, false)];
        let home = Home {
            chats: vec![chat("ines", 1), chat("kofi", 0)],
            in_voice: (0..5).map(|n| chat(&format!("v{n}"), 0)).collect(),
            requests: 2,
            online: 6,
            loaded: true,
            loaded_once: true,
            ..Home::for_network(Network::Discord)
        };
        let got = shape(&discord(&home, &spaces, None, false), &spaces);
        assert_eq!(got, ["<Friends>", "<Discover>", "<Message requests>", "[In voice]", "v0", "v1", "v2", "<2 more>", "[Servers]", "moss", "[Direct messages]", "ines", "kofi"]);
        assert_eq!(shape(&discord(&home, &spaces, None, true), &spaces), ["[Direct messages]", "ines"]);
    }

    #[test]
    fn the_fluxer_home_has_the_same_sections_its_own_servers_and_no_discover() {
        let mut dune = space("dune", None, 0, false);
        dune.key.network = Network::Fluxer;
        let spaces = [space("moss", None, 0, false), dune];
        let home = Home { chats: vec![chat("ines", 1)], loaded: true, loaded_once: true, ..Home::for_network(Network::Fluxer) };
        assert_eq!(shape(&discord(&home, &spaces, None, false), &spaces), ["<Friends>", "[Servers]", "dune", "[Direct messages]", "ines"]);
    }

    #[test]
    fn discord_waits_for_chats_before_showing_cached_servers() {
        let spaces = [space("moss", None, 0, false)];
        let mut home = Home::for_network(Network::Discord);
        assert!(discord(&home, &spaces, None, false).is_empty());
        assert!(discord(&home, &spaces, None, true).is_empty());

        home.chats = vec![chat("ines", 1)];
        home.loaded = true;
        home.loaded_once = true;
        let ready = shape(&discord(&home, &spaces, None, false), &spaces);
        assert_eq!(ready, ["<Friends>", "<Discover>", "[Servers]", "moss", "[Direct messages]", "ines"]);
        // Refreshes and sublist loading keep the cached home ready.
        home.epoch += 1;
        home.loaded = false;
        assert_eq!(shape(&discord(&home, &spaces, None, false), &spaces), ready);
    }

    #[test]
    fn the_servers_fold_away_and_say_how_many_they_hold() {
        let spaces = [space("moss", None, 0, false), space("fern", None, 0, false)];
        let mut home = Home { loaded: true, loaded_once: true, ..Home::for_network(Network::Discord) };
        assert_eq!(shape(&discord(&home, &spaces, None, false), &spaces), ["<Friends>", "<Discover>", "[Servers]", "moss", "fern"]);
        home.servers_folded = true;
        assert_eq!(shape(&discord(&home, &spaces, None, false), &spaces), ["<Friends>", "<Discover>", "[Servers+]"]);
        // The Unread segment lists only what has news, folded or not.
        let news = [space("moss", None, 3, false)];
        assert_eq!(shape(&discord(&home, &news, None, true), &news), ["[Servers]", "moss"]);
    }

    #[test]
    fn dms_fold_and_can_go_above_the_servers() {
        let spaces = [space("moss", None, 0, false)];
        let mut home = Home { chats: vec![chat("ines", 1)], loaded: true, loaded_once: true, ..Home::for_network(Network::Discord) };
        let at = |home: &Home| shape(&discord(home, &spaces, None, false), &spaces);
        home.dms_folded = true;
        assert_eq!(at(&home), ["<Friends>", "<Discover>", "[Servers]", "moss", "[Direct messages+]"]);
        home.move_section(Section::Dms, Section::Servers);
        assert_eq!(at(&home), ["<Friends>", "<Discover>", "[Direct messages+]", "[Servers]", "moss"]);
    }

    #[test]
    fn discord_voice_folds_and_swaps_with_the_other_home_sections() {
        let spaces = [space("moss", None, 0, false)];
        let mut home = Home {
            chats: vec![chat("ines", 1)],
            in_voice: (0..4).map(|n| chat(&format!("v{n}"), 0)).collect(),
            loaded: true,
            loaded_once: true,
            ..Home::for_network(Network::Discord)
        };
        let at = |home: &Home| shape(&discord(home, &spaces, None, false), &spaces);
        // New default order: In voice, Servers, Direct messages
        assert_eq!(at(&home), ["<Friends>", "<Discover>", "[In voice]", "v0", "v1", "v2", "<1 more>", "[Servers]", "moss", "[Direct messages]", "ines"]);

        home.voice_folded = true;
        assert_eq!(at(&home), ["<Friends>", "<Discover>", "[In voice+]", "[Servers]", "moss", "[Direct messages]", "ines"]);

        home.voice_folded = false;
        // Move Voice to Dms position (remove-then-insert): [Voice, Servers, Dms] -> remove Voice -> [Servers, Dms] -> insert at Dms (idx 1) -> [Servers, Voice, Dms]
        home.move_section(Section::Voice, Section::Dms);
        assert_eq!(at(&home), ["<Friends>", "<Discover>", "[Servers]", "moss", "[In voice]", "v0", "v1", "v2", "<1 more>", "[Direct messages]", "ines"]);
        // Move Voice to Servers position: [Servers, Voice, Dms] -> remove Voice -> [Servers, Dms] -> insert at Servers (idx 0) -> [Voice, Servers, Dms]
        home.move_section(Section::Voice, Section::Servers);
        assert_eq!(at(&home), ["<Friends>", "<Discover>", "[In voice]", "v0", "v1", "v2", "<1 more>", "[Servers]", "moss", "[Direct messages]", "ines"]);
    }

    #[test]
    fn discord_shows_servers_after_a_completed_empty_chat_read() {
        let spaces = [space("moss", None, 0, false)];
        let home = Home { loaded: true, loaded_once: true, ..Home::for_network(Network::Discord) };
        assert_eq!(shape(&discord(&home, &spaces, None, false), &spaces), ["<Friends>", "<Discover>", "[Servers]", "moss"]);
    }

    #[test]
    fn discord_servers_arriving_after_chats_append_below_them_when_dms_come_first() {
        let mut home = Home { loaded: true, loaded_once: true, chats: vec![chat("ines", 0)], ..Home::for_network(Network::Discord) };
        home.move_section(Section::Dms, Section::Servers);
        let chats = shape(&discord(&home, &[], None, false), &[]);
        let spaces = [space("moss", None, 0, false)];
        let complete = shape(&discord(&home, &spaces, None, false), &spaces);
        assert!(complete.starts_with(&chats));
    }

    #[test]
    fn teams_keeps_quiet_meetings_in_their_fold_and_shows_unread_channels_of_closed_teams() {
        const NOW: i64 = 100 * 86_400;
        let at = |id: &str, days: i64, meeting: bool, unread: u32| {
            let mut c = (*chat(id, unread)).clone();
            (c.updated, c.meeting) = (NOW - days * 86_400, meeting);
            Rc::new(c)
        };
        let home = Home {
            chats: vec![at("ana", 0, false, 0), at("standup", 2, true, 0), at("review", 20, true, 0), at("offsite", 30, true, 1)],
            ..Home::for_network(Network::Teams)
        };
        let team = Space { key: Key { network: Network::Teams, ..key("t") }, ..space("Platform", None, 0, true) };
        let channels = |_: &Key| vec![at("general", 1, false, 0), at("releases", 1, false, 3)];
        let got = shape(&teams(&home, std::slice::from_ref(&team), &channels, None, NOW), std::slice::from_ref(&team));
        assert_eq!(got, ["<Calls>", "[Chats]", "ana", "standup", "offsite", "<Meetings>", "[Teams]", "Platform", "releases"]);
    }

    #[test]
    fn signal_lists_its_chats_with_the_starred_first() {
        let mut grace = (*chat("grace", 1)).clone();
        grace.starred = true;
        let home = Home { chats: vec![chat("club", 0), Rc::new(grace)], ..Home::for_network(Network::Signal) };
        assert_eq!(shape(&signal(&home), &[]), ["[Pinned]", "grace", "[Chats]", "club"]);
        let plain = Home { chats: vec![chat("club", 0)], ..Home::for_network(Network::Signal) };
        assert_eq!(shape(&signal(&plain), &[]), ["club"]);
    }

    #[test]
    fn teams_notes_close_the_chats_however_new() {
        let mut notes = (*chat("notes", 0)).clone();
        (notes.special, notes.updated) = (Special::Saved, 99);
        let mut ana = (*chat("ana", 0)).clone();
        ana.updated = 50;
        let home = Home { chats: vec![Rc::new(notes), Rc::new(ana)], ..Home::for_network(Network::Teams) };
        let got = shape(&teams(&home, &[], &|_: &Key| Vec::new(), None, 100), &[]);
        assert_eq!(got, ["<Calls>", "[Chats]", "ana", "notes"]);
    }

    fn local_noon() -> i64 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_secs() as i64).unwrap_or(0);
        let clock = crate::gui::time::local(now);
        now - clock.hour as i64 * 3600 - clock.minute as i64 * 60 - now.rem_euclid(60) + 12 * 3600
    }

    #[test]
    fn teams_lists_todays_meetings_soonest_first() {
        let noon = local_noon();
        let event = |id: &str, title: &str, start: i64| MeetingEvent {
            id: id.into(),
            title: title.into(),
            start,
            end: start + 1800,
            ..MeetingEvent::default()
        };
        let home = Home {
            upcoming: vec![
                event("later", "Design review", noon + 3 * 3600),
                event("soon", "Standup", noon + 3600),
                event("old", "Yesterday sync", noon - 20 * 3600),
            ],
            ..Home::for_network(Network::Teams)
        };
        let got = shape(&teams(&home, &[], &|_: &Key| Vec::new(), None, noon), &[]);
        assert_eq!(got, ["<Calls>", "[Upcoming]", "meet:Standup", "meet:Design review"]);
    }

    #[test]
    fn teams_shows_message_requests_row_when_pending() {
        let home = Home {
            requests: 2,
            chats: vec![chat("ana", 0)],
            ..Home::for_network(Network::Teams)
        };
        let got = shape(&teams(&home, &[], &|_: &Key| Vec::new(), None, 100), &[]);
        assert_eq!(got, ["<Calls>", "<Message requests>", "[Chats]", "ana"]);
    }

    #[test]
    fn messages_shows_the_phones_archive_and_spam_folders_when_they_hold_something() {
        let mut home = Home { chats: vec![chat("ana", 0)], ..Home::for_network(Network::Messages) };
        assert_eq!(shape(&messages(&home, false), &[]), ["ana"]);
        (home.archive_total, home.requests) = (1, 2);
        assert_eq!(shape(&messages(&home, false), &[]), ["<Archive>", "<Spam & blocked>", "ana"]);
        // "New group" leads, above both.
        assert_eq!(shape(&messages(&home, true), &[]), ["<New group>", "<Archive>", "<Spam & blocked>", "ana"]);
    }

    fn account(network: Network, link: Link, groups: u32) -> AccountStatus {
        AccountStatus {
            key: AccountKey { network, account: network.label().into() },
            name: String::new(),
            link,
            detail: String::new(),
            me: String::new(),
            attention: 0,
            unread: false,
            reconnecting: false,
            required: String::new(),
            ended_soon_after_sign_in: false,
            avatar: None,
            presence: protocol::Presence::Unknown,
            status: String::new(),
            status_emoji: String::new(),
            status_until: None,
            can: protocol::Capabilities { groups, ..protocol::Capabilities::default() },
            send_as: Vec::new(),
        }
    }

    #[test]
    fn a_home_offers_a_new_group_only_where_a_connected_account_may_start_one() {
        let able = account(Network::Messages, Link::Connected, 99);
        assert!(offers_new_group(Network::Messages, &[able.clone()]));
        // Signed out, offline, or an account that cannot start one: no row.
        for unable in [account(Network::Messages, Link::SignedOut, 99), account(Network::Messages, Link::Offline, 99), account(Network::Messages, Link::Connected, 0)] {
            assert!(!offers_new_group(Network::Messages, &[unable]));
        }
        // Another network's account says nothing for Messages.
        assert!(!offers_new_group(Network::Messages, &[account(Network::Discord, Link::Connected, 9)]));
        // Of two accounts, the one that may is enough.
        assert!(offers_new_group(Network::Messages, &[account(Network::Messages, Link::Offline, 0), able]));
    }

    #[test]
    fn telegram_calls_collapse_consecutive_same_person_entries() {
        let entry = |id: &str, peer: &str, outgoing: bool, outcome: protocol::CallOutcome| protocol::CallLogEntry {
            conversation: Key { network: Network::Telegram, account: "7001".into(), id: peer.into() },
            person_id: peer.into(),
            name: peer.into(),
            message_id: id.into(),
            outgoing,
            note: protocol::CallNote { outcome, caller_id: peer.into(), seconds: None, participants: Vec::new(), video: false, call_id: None },
            time: 100,
        };
        let list = vec![
            entry("10", "u7002", false, protocol::CallOutcome::Missed),
            entry("9", "u7002", false, protocol::CallOutcome::Missed),
            entry("8", "u7002", true, protocol::CallOutcome::Ended),
            entry("7", "u7003", true, protocol::CallOutcome::Ended),
        ];
        let collapsed = collapse_call_entries(&list);
        assert_eq!(collapsed.len(), 3);
        assert_eq!(collapsed[0].count, 2);
        assert_eq!(collapsed[0].message_ids, vec!["10", "9"]);
        assert_eq!(collapsed[1].count, 1);
        assert_eq!(collapsed[2].latest.conversation.id, "u7003");
    }
}
