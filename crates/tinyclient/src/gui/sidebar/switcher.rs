//! The quick switcher (`cmd-K`, `design/polish/04-unified.md` §5): never blank. Nothing typed is
//! who needs me, then where I was. Typed letters are grouped into Conversations, People and
//! Spaces, each ranked, and what arrives later from the networks goes in below the selected row,
//! never above it. chatd finds the conversations (`Find`) and people (`People`); the shell ranks.

use palette::IntoColor;
use super::rank;
use super::Mode;
use crate::client::ask;
use crate::gui::components::{arrows_keycap, fade_in, glyph, keycap, place::switcher_frame, row_badge, rollup_badge, Avatar, Shape};
use crate::gui::input::{InputEvent, InputKey, TextInput};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use crate::view::now;
use gpui::{
    div, prelude::*, px, Context, Div, Entity, Focusable, FontWeight, HighlightStyle, MouseButton, ScrollHandle, SharedString, Stateful,
    StyledText, Subscription, Window,
};
use protocol::{
    AccountKey, AccountStatus, Badge, CallSupport, Conversation, ConversationKind, GroupTransport, Key, Link, Network, Person, Relation, Request, Response,
    Space, SEARCH_MIN_CHARS,
};
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

/// Before anything is typed: who needs me, then where I was.
const NEEDS_YOU: usize = 5;
const RECENT: usize = 8;
/// Typed: the most of each group.
const CONVERSATIONS: usize = 6;
const PEOPLE: usize = 4;
const SPACES: usize = 3;
const ROW: f32 = 44.;
const HEADER: f32 = 28.;
/// Commands beside places, and how well one has to match to be there: `rank::matches` gives this
/// to a word of the name that starts with the letters.
const COMMANDS: usize = 8;
const COMMAND_SCORE: u32 = 500;
/// The commands about the open conversation, in the order they are listed.
const HERE: [&str; 10] = [
    "conversation-mute", "mark-unread", "mark-read", "start-call", "star", "copy-link", "open-in", "details", "search-here", "attach",
];
/// Conversations asked of chatd for one query: several times what is shown, so ranking has
/// something to choose from.
const FOUND: u32 = 80;
/// The networks are asked for people once the typing has paused this long.
/// A ranked group: score, recency, row.
type Ranked = Vec<(u32, i64, Hit)>;

const PAUSE: Duration = Duration::from_millis(300);

#[derive(Clone)]
pub enum Target {
    Conversation(Rc<Conversation>),
    Space(Key),
    Person(Box<Person>),
    /// Create a new group conversation (e.g. Google Messages) with two or more members.
    CreateGroup {
        account: AccountKey,
        members: Vec<String>,
        name: Option<String>,
    },
    /// The last row: search messages for what was typed.
    Search(String),
    /// "Asking Slack and Telegram…": not a place.
    Asking(String),
    /// A command. The id is one `keymap` knows how to run.
    Command(&'static str),
}

impl Target {
    /// What a row is, across answers: the selection follows it.
    fn identity(&self) -> String {
        match self {
            Target::Conversation(c) => format!("c/{:?}/{}/{}", c.key.network, c.key.account, c.key.id),
            Target::Space(key) => format!("s/{:?}/{}/{}", key.network, key.account, key.id),
            Target::Person(person) => format!("p/{:?}/{}/{}", person.key.network, person.key.account, person.key.id),
            Target::CreateGroup { account, members, .. } => format!("g/{:?}/{}/{}", account.network, account.account, members.join(",")),
            Target::Search(_) => "search".into(),
            Target::Asking(_) => "asking".into(),
            Target::Command(id) => format!("cmd/{id}"),
        }
    }
}

#[derive(Clone)]
pub struct Hit {
    pub title: String,
    /// Where it is: `Moss & Lichen › Projects`, `Harbor Labs · Direct message`, `Friend`.
    pub context: String,
    pub matched: Vec<Range<usize>>,
    pub target: Target,
    /// The header drawn above this row: `Needs you`, `Recent`, `Conversations`.
    pub section: Option<&'static str>,
    /// Words in place of a badge: `Previous`, `New message`.
    pub trailing: Option<&'static str>,
}

/// "Add people": the switcher as a picker of one Tiny server's members, for one conversation.
/// The picks are `Switcher::group_people`.
pub struct Adding {
    /// The direct message that grows into a group, or the group being added to.
    pub conversation: Key,
    pub group: bool,
    /// Already in and not removable: the direct's other person, or the group's members.
    pub fixed: Vec<Person>,
    /// The picks join the call that is up, instead of only the conversation.
    pub for_call: bool,
    /// One line under the title, when the confirm does more than add members.
    pub line: Option<String>,
}

/// The picker's rows: the server's people by what was typed, by name. Never the viewer, never a
/// bot. Someone already in is still listed, and drawn as in.
pub fn add_people_hits(query: &str, people: &[Person], account: &AccountKey) -> Vec<Hit> {
    let query = query.trim().trim_start_matches('@');
    let mut rows: Vec<(u32, Hit)> = people
        .iter()
        .filter(|person| person.key.account() == *account && person.key.id != account.account && !person.bot)
        .filter_map(|person| {
            let (score, matched) = if query.is_empty() { (0, Vec::new()) } else { match_person(query, &person.name, &person.handle)? };
            Some((score, Hit { title: person.name.clone(), context: String::new(), matched, target: Target::Person(Box::new(person.clone())), section: None, trailing: None }))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.to_lowercase().cmp(&b.1.title.to_lowercase())));
    rows.into_iter().map(|(_, hit)| hit).collect()
}

/// A pick toggles. Someone already in stays in. No count limits the picks: the server says when
/// a group is too large for it.
pub fn toggle_added(picked: &mut Vec<Person>, fixed: &[Person], person: Person) {
    if fixed.iter().any(|already| already.key == person.key) {
        return;
    }
    match picked.iter().position(|pick| pick.key == person.key) {
        Some(at) => drop(picked.remove(at)),
        None => picked.push(person),
    }
}

/// The confirm button: a direct message makes (or finds) a group, a group takes more people.
/// A call says so on its own.
pub fn add_people_confirm(group: bool, for_call: bool) -> &'static str {
    if for_call { "Add to call" } else if group { "Add people" } else { "Create group" }
}

pub struct Switcher {
    pub input: Entity<TextInput>,
    /// Set while the sheet is the "Add people" picker.
    pub adding: Option<Adding>,
    conversations: Vec<Rc<Conversation>>,
    people: Vec<Person>,
    /// People staged for a new group conversation (`Request::StartGroup`).
    group_people: Vec<Person>,
    /// Optional title for the staged group conversation.
    group_title: Entity<TextInput>,
    /// What chatd says a staged Messages group will be sent over (`Request::GroupTransport`).
    /// It is said of the people picked now; whose answer may be kept is `TransportAsks`.
    group_transport: GroupTransport,
    /// Recent places, newest first, as rows.
    recent: Vec<Rc<Conversation>>,
    pub hits: Vec<Hit>,
    pub selected: usize,
    scroll: ScrollHandle,
    /// chatd did not answer when the switcher opened.
    down: bool,
    /// The networks still being asked for people.
    asking: Vec<Network>,
    people_asked: u64,
    found_asked: u64,
    _subscriptions: [Subscription; 2],
}

/// What a conversation is, in words, when its place does not say it.
fn kind_word(c: &Conversation) -> &'static str {
    match c.kind {
        ConversationKind::Direct => "Direct message",
        ConversationKind::Group if c.meeting => "Meeting",
        ConversationKind::Group => "Group",
        ConversationKind::Channel | ConversationKind::Announcement => "Channel",
        ConversationKind::Voice => "Voice channel",
        ConversationKind::Forum => "Forum",
        ConversationKind::Thread => "Thread",
    }
}

/// The account name on a Discord row when more than one Discord account is signed in.
pub fn discord_context(base: &str, name: &str, several: bool) -> String {
    if several && !name.is_empty() {
        if base.is_empty() { name.to_owned() } else { format!("{name} · {base}") }
    } else {
        base.to_owned()
    }
}

/// Where a conversation is, for the row's second column: its place for a channel, its kind for
/// a DM, group or meeting, after the workspace on Slack and Teams.
pub fn context(c: &Conversation) -> String {
    let place: Vec<&str> = [c.space_title.as_str(), c.group_title.as_str()].into_iter().filter(|part| !part.is_empty()).collect();
    match (c.kind.is_direct(), place.first()) {
        // Only Slack and Teams keep DMs inside a workspace worth naming.
        (true, Some(space)) if matches!(c.key.network, Network::Slack | Network::Teams) => format!("{space} · {}", kind_word(c)),
        (true, _) => kind_word(c).to_owned(),
        (false, Some(_)) => place.join(" › "),
        (false, None) if matches!(c.key.network, Network::Telegram | Network::Signal | Network::Messages) => kind_word(c).to_owned(),
        (false, None) => c.key.network.label().to_owned(),
    }
}

/// How well typed letters name a command: as they name a place, or each word typed starts a word
/// of it, so "text big" finds "Bigger text".
fn match_command(query: &str, title: &str) -> Option<(u32, Vec<Range<usize>>)> {
    let whole = rank::matches(query, title);
    if whole.as_ref().is_some_and(|(score, _)| *score >= 600) {
        return whole;
    }
    let words = query.split_whitespace().map(|word| rank::matches(word, title).filter(|(score, _)| *score >= 600).map(|(_, at)| at));
    match words.collect::<Option<Vec<_>>>() {
        Some(mut at) if !at.is_empty() => {
            at.sort_by_key(|ranges| ranges.first().map(|range| range.start));
            let mut ranges: Vec<Range<usize>> = at.into_iter().flatten().collect();
            ranges.dedup_by(|next, before| next.start < before.end);
            Some((COMMAND_SCORE, ranges))
        }
        _ => whole,
    }
}

/// The commands a query names, best first and otherwise in the order they are listed. Nothing
/// typed is all of them.
fn command_rows(query: &str, commands: Vec<(&'static str, String)>, least: u32, most: usize) -> Vec<(u32, Hit)> {
    let mut rows: Vec<(u32, Hit)> = commands
        .into_iter()
        .filter_map(|(id, title)| {
            let (score, matched) = match_command(query, &title).filter(|(score, _)| query.is_empty() || *score >= least)?;
            Some((score, Hit { title, context: String::new(), matched, target: Target::Command(id), section: None, trailing: None }))
        })
        .collect();
    rows.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    rows.truncate(most);
    if let Some((_, first)) = rows.first_mut() {
        first.section = Some("Commands");
    }
    rows
}

/// Puts the commands after the places and before the message search, or first when one is named
/// better than any place is.
fn with_commands(query: &str, mut places: Vec<Hit>, commands: Vec<(u32, Hit)>) -> Vec<Hit> {
    let best = |hit: &Hit| match hit.target {
        Target::Search(_) | Target::Asking(_) => 0,
        // Found by a handle, say: it is there for a reason the name does not show.
        _ => rank::matches(query, &hit.title).map_or(COMMAND_SCORE, |(score, _)| score),
    };
    let place = places.iter().map(best).max().unwrap_or(0);
    let lead = commands.first().is_some_and(|(score, _)| *score > place);
    let at = if lead { 0 } else { places.iter().position(|hit| matches!(hit.target, Target::Search(_))).unwrap_or(places.len()) };
    places.splice(at..at, commands.into_iter().map(|(_, hit)| hit));
    places
}

/// A menu's title as a row's: sentence case, as every list has it. The menu bar keeps its own.
fn sentence(title: &str) -> String {
    let mut words = title.split(' ');
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |line, word| {
        let titled = word.chars().skip(1).all(|c| !c.is_uppercase());
        format!("{line} {}", if titled { word.to_lowercase() } else { word.to_owned() })
    })
}

fn command_icon(id: &str) -> &'static str {
    match id {
        "catch-up" => "icons/list.svg",
        "mark-read" => "icons/check.svg",
        "mark-all-read" => "icons/check-check.svg",
        "mark-unread" => "icons/mail.svg",
        "star" => "icons/star.svg",
        "start-call" => "icons/phone.svg",
        "open-in" => "icons/external-link.svg",
        "copy-link" => "icons/link.svg",
        "new-message" => "icons/square-pen.svg",
        "attach" => "icons/paperclip.svg",
        "details" => "icons/info.svg",
        "search-here" | "search-all" | "quick-switcher" => "icons/search.svg",
        "conversation-mute" => "icons/bell-off.svg",
        "add-account" => "icons/plus.svg",
        "toggle-mute" => "icons/mic-off.svg",
        id if id.starts_with("pause-") => "icons/bell-off.svg",
        id if id.starts_with("theme-") => "icons/sun-moon.svg",
        id if id.starts_with("settings") => "icons/settings.svg",
        id if id.starts_with("sign-in-") => "icons/log-in.svg",
        id if id.starts_with("place-") => "icons/arrow-right.svg",
        _ => "icons/command.svg",
    }
}

/// Handle matches rank too, but their byte ranges do not belong to the displayed name.
fn match_person(query: &str, name: &str, handle: &str) -> Option<(u32, Vec<Range<usize>>)> {
    let named = rank::matches(query, name);
    let handled = (!handle.is_empty()).then(|| rank::matches(query, handle.trim_start_matches('@'))).flatten();
    match (named, handled) {
        (Some(named), Some((score, _))) if score > named.0 => Some((score, Vec::new())),
        (Some(named), _) => Some(named),
        (None, Some((score, _))) => Some((score, Vec::new())),
        (None, None) => None,
    }
}

fn space_word(network: Network) -> &'static str {
    match network {
        Network::Discord => "Server",
        Network::Slack => "Workspace",
        Network::Teams => "Team",
        Network::Telegram => "Folder",
        // Signal has no Spaces; this is never asked of it.
        Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost => "Group",
    }
}

/// A network named first narrows to it: `slack mara`.
fn narrowed(query: &str) -> (Option<Network>, &str) {
    let typed = query.trim_start();
    for network in Network::ALL {
        let word = network.label();
        let Some((prefix, rest)) = typed.split_at_checked(word.len()) else {
            continue;
        };
        if prefix.eq_ignore_ascii_case(word) && rest.starts_with(' ') {
            return (Some(network), rest.trim_start());
        }
    }
    (None, typed)
}

/// Networks chatd will actually search: connected accounts, optionally one network, once each.
fn live_networks(accounts: &[AccountStatus], wanted: Option<Network>) -> Vec<Network> {
    let mut live = Vec::new();
    for account in accounts {
        if account.link != Link::Connected {
            continue;
        }
        if wanted.is_some_and(|wanted| wanted != account.key.network) {
            continue;
        }
        if !live.contains(&account.key.network) {
            live.push(account.key.network);
        }
    }
    live
}

/// Drops a network from "Asking…" once every connected account of it already searched.
fn retain_asking(asking: &mut Vec<Network>, live: &[AccountKey], settled: &[AccountKey]) {
    asking.retain(|network| live.iter().any(|account| account.network == *network && !settled.contains(account)));
}

/// Only a search narrowed to Telegram carries an explicit username lookup request.
fn people_query(query: &str) -> (Option<Network>, &str) {
    let (network, name) = narrowed(query);
    (network, if network == Some(Network::Telegram) { name.trim_start_matches('#') } else { name.trim_start_matches(['#', '@']) })
}

fn conversation_hit(c: &Rc<Conversation>, matched: Vec<Range<usize>>, section: Option<&'static str>) -> Hit {
    Hit { title: c.title.clone(), context: context(c), matched, target: Target::Conversation(c.clone()), section, trailing: None }
}

/// Nothing typed: who needs me (mentions, then unread DMs, newest first), then the places last
/// opened, the one before this first.
pub fn waiting_and_recent(conversations: &[Rc<Conversation>], recent: &[Rc<Conversation>], open: Option<&Key>) -> Vec<Hit> {
    let mut seen: std::collections::HashSet<&Key> = std::collections::HashSet::new();
    let mut waiting: Vec<&Rc<Conversation>> = conversations
        .iter()
        .filter(|c| seen.insert(&c.key))
        .filter(|c| !c.muted && !c.bot && matches!(c.badge(), Badge::Count(_)) && open != Some(&c.key))
        .collect();
    waiting.sort_by_key(|c| (c.mentions == 0, std::cmp::Reverse(c.updated)));
    waiting.truncate(NEEDS_YOU);
    let mut rows: Vec<Hit> = waiting.iter().enumerate().map(|(ix, c)| conversation_hit(c, Vec::new(), (ix == 0).then_some("Needs you"))).collect();
    let mut shown: Vec<&Key> = waiting.iter().map(|c| &c.key).collect();
    let mut first = true;
    for c in recent {
        if shown.contains(&&c.key) || open == Some(&c.key) {
            continue;
        }
        let mut hit = conversation_hit(c, Vec::new(), first.then_some("Recent"));
        if first {
            hit.trailing = Some("Previous");
        }
        first = false;
        shown.push(&c.key);
        rows.push(hit);
        if rows.len() >= waiting.len() + RECENT {
            break;
        }
    }
    rows
}

/// The rows for what is typed: Conversations, People and Spaces, each group ordered by rank and
/// the groups by their best hit, then the search row.
pub fn hits(query: &str, conversations: &[Rc<Conversation>], spaces: &[Space], people: &[Person], asking: &[Network], can_search: bool, now: i64) -> Vec<Hit> {
    let (network, typed) = narrowed(query.trim());
    let only_people = typed.starts_with('@');
    let only_channels = typed.starts_with('#');
    let words = typed.trim_start_matches(['#', '@']).to_owned();
    let mut seen: std::collections::HashSet<&Key> = std::collections::HashSet::new();
    let ours = |key: &Key| network.is_none_or(|network| key.network == network);
    let mut chats: Vec<(u32, i64, Hit)> = Vec::new();
    let mut discovered: Vec<(u32, i64, Hit)> = Vec::new();
    for c in conversations.iter().filter(|c| seen.insert(&c.key) && ours(&c.key)) {
        // `#` leaves out people; `@` leaves out everything else.
        if (only_channels && c.kind.is_direct()) || (only_people && !c.kind.is_direct()) || c.kind == ConversationKind::Thread {
            continue;
        }
        let peer = people.iter().find(|p| {
            c.peer.as_deref() == Some(&p.key.id) && c.key.account == p.key.account && c.key.network == p.key.network
        });
        if let Some((score, matched)) = match_person(typed, &c.title, peer.map_or("", |p| p.handle.as_str())) {
            let badge = c.badge();
            let lift = rank::boost(matches!(badge, Badge::Count(_)), badge != Badge::None, c.kind.is_direct(), c.updated, now);
            let hit = (score + lift, c.updated, conversation_hit(c, matched, None));
            // A Telegram search hit stays out of the chat list until the user joins it.
            let preview = c.key.network == Network::Telegram && !c.joined && c.kind != ConversationKind::Direct;
            if preview { discovered.push(hit) } else { chats.push(hit) }
        }
    }
    let mut places: Vec<(u32, i64, Hit)> = Vec::new();
    if !only_people && !only_channels {
        for space in spaces.iter().filter(|s| ours(&s.key)) {
            if let Some((score, matched)) = rank::matches(typed, &space.name) {
                let target = Target::Space(space.key.clone());
                let hit = Hit { title: space.name.clone(), context: space_word(space.key.network).to_owned(), matched, target, section: None, trailing: None };
                places.push((score + rank::boost(space.attention > 0, space.unread, false, 0, now), 0, hit));
            }
        }
    }
    let mut folk: Vec<(u32, i64, Hit)> = Vec::new();
    if !only_channels {
        for person in people.iter().filter(|p| !p.bot && ours(&p.key)) {
            // A person with a DM is found once, as the DM.
            let known = conversations.iter().any(|c| c.peer.as_deref() == Some(&person.key.id) && c.key.account == person.key.account && c.key.network == person.key.network);
            if known {
                continue;
            }
            let Some((score, matched)) = match_person(typed, &person.name, &person.handle) else {
                continue;
            };
            let relation = match person.relation {
                Relation::Friend => "Friend",
                Relation::Contact => "Contact",
                _ => person.key.network.label(),
            };
            let context = match person.handle.trim_start_matches('@') {
                "" => relation.to_owned(),
                handle => format!("{relation} · @{handle}"),
            };
            let hit = Hit { title: person.name.clone(), context, matched, target: Target::Person(Box::new(person.clone())), section: None, trailing: Some("New message") };
            folk.push((score, 0, hit));
        }
    }
    let rank = |group: &mut Vec<(u32, i64, Hit)>, most: usize| {
        group.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then_with(|| a.2.title.cmp(&b.2.title)));
        group.truncate(most);
    };
    rank(&mut chats, CONVERSATIONS);
    rank(&mut discovered, CONVERSATIONS);
    rank(&mut folk, PEOPLE);
    rank(&mut places, SPACES);
    // "Asking…" stays with People. The new section is only chats the account has not joined.
    if !asking.is_empty() && !only_channels {
        let names: Vec<&str> = asking.iter().map(|n| n.label()).collect();
        let words = match names.split_last() {
            Some((last, [])) => format!("Asking {last}…"),
            Some((last, rest)) => format!("Asking {} and {last}…", rest.join(", ")),
            None => String::new(),
        };
        let hit = Hit { title: words.clone(), context: String::new(), matched: Vec::new(), target: Target::Asking(words), section: None, trailing: None };
        folk.push((0, 0, hit));
    }
    let mut groups: Vec<(&'static str, Ranked)> = vec![
        ("Conversations", chats),
        ("Channels and groups", discovered),
        ("People", folk),
        ("Spaces", places),
    ];
    groups.sort_by_key(|(_, group)| std::cmp::Reverse(group.iter().map(|(score, ..)| *score).max().unwrap_or(0)));
    let mut rows = Vec::new();
    for (label, group) in groups {
        for (ix, (_, _, mut hit)) in group.into_iter().enumerate() {
            hit.section = (ix == 0).then_some(label);
            rows.push(hit);
        }
    }
    if can_search && !words.is_empty() {
        let target = Target::Search(words.clone());
        rows.push(Hit { title: format!("Search messages for “{words}”"), context: String::new(), matched: Vec::new(), target, section: None, trailing: None });
    }
    rows
}

/// When the user types a phone number (e.g. `(555) 010-0099` or `+15550100099`) and a
/// Google Messages account is connected, offers a "Text <number>" row that calls `StartDirect`.
/// Emergency numbers are never offered.
pub fn text_number_hit(query: &str, accounts: &[AccountStatus]) -> Option<Hit> {
    let (network, typed) = narrowed(query.trim());
    if network.is_some_and(|n| n != Network::Messages) {
        return None;
    }
    let raw = typed.trim_start_matches('@').trim();
    if raw.is_empty()
        || !raw
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '(' | ')' | ' ' | '.'))
    {
        return None;
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if !(7..=15).contains(&digits.len()) {
        return None;
    }
    let messages = accounts
        .iter()
        .find(|a| a.key.network == Network::Messages && a.link == Link::Connected)?;
    let person = Person::new(Key::new(&messages.key, raw), raw.to_owned());
    Some(Hit {
        title: format!("Text {raw}"),
        context: "Messages · Text a number".to_owned(),
        matched: Vec::new(),
        target: Target::Person(Box::new(person)),
        section: Some("People"),
        trailing: Some("New message"),
    })
}

/// When the user enters two or more comma-separated numbers or contact names (optionally
/// prefixed with `Group name: ...`) and a Messages account is connected, offers a row to create
/// a group conversation and warns whether it will use RCS or MMS.
pub fn create_group_hit(query: &str, accounts: &[AccountStatus], people: &[Person]) -> Option<Hit> {
    let (network, typed) = narrowed(query.trim());
    if network.is_some_and(|n| n != Network::Messages) {
        return None;
    }
    let raw = typed.trim_start_matches('@').trim();
    if !raw.contains(',') {
        return None;
    }
    let (name, list_part) = match raw.split_once(':') {
        Some((group_name, rest)) if !group_name.trim().is_empty() && rest.contains(',') => {
            (Some(group_name.trim().to_owned()), rest)
        }
        _ => (None, raw),
    };
    let messages = accounts
        .iter()
        .find(|a| a.key.network == Network::Messages && a.link == Link::Connected)?;
    let mut members = Vec::new();
    let mut labels = Vec::new();
    for part in list_part.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let digits: String = token.chars().filter(char::is_ascii_digit).collect();
        let is_phone = (7..=15).contains(&digits.len())
            && token
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '(' | ')' | ' ' | '.'));
        if is_phone {
            if !members.iter().any(|m: &String| m == token) {
                members.push(token.to_owned());
                labels.push(token.to_owned());
            }
        } else if let Some(found) = people.iter().find(|p| {
            p.key.network == Network::Messages
                && p.key.account == messages.key.account
                && p.name.to_lowercase().contains(&token.to_lowercase())
        }) {
            if !members.contains(&found.key.id) {
                members.push(found.key.id.clone());
                labels.push(found.name.clone());
            }
        }
    }
    if members.len() < 2 {
        return None;
    }
    let title = match &name {
        Some(group_name) => format!("New group “{group_name}” ({})", labels.join(", ")),
        None => format!("New group: {}", labels.join(", ")),
    };
    Some(Hit {
        title,
        context: "Messages · Group (RCS if all support RCS, otherwise MMS)".to_owned(),
        matched: Vec::new(),
        target: Target::CreateGroup {
            account: messages.key.clone(),
            members,
            name,
        },
        section: Some("People"),
        trailing: Some("New group"),
    })
}

/// Fewest people to pick before a group can be started. A Messages group is one text to several
/// people at once: the phone makes a chat with one of them a plain conversation.
pub fn group_minimum(network: Network) -> usize {
    match network {
        Network::Messages => 2,
        _ => 1,
    }
}

/// The line under the chips of a Messages group, said before anything is made.
pub fn messages_group_line(picked: usize, transport: GroupTransport) -> &'static str {
    if picked < group_minimum(Network::Messages) {
        "A Messages group needs two people. Pick one more."
    } else {
        match transport {
            GroupTransport::Rcs => "Your chats with everyone here are RCS, so this group will be an RCS chat.",
            GroupTransport::Mms => "Someone here gets texts, not RCS, so this group will be sent as MMS.",
            GroupTransport::Unknown => "Google Messages picks RCS or MMS for this group when it is made.",
        }
    }
}

/// What the sheet asks chatd about the picked people: how a Messages group will be sent over.
/// Only a Messages group has that line, and only once enough people are picked for a group.
pub fn group_transport_ask(picked: &[Person]) -> Option<Request> {
    let first = picked.first()?;
    (first.key.network == Network::Messages && picked.len() >= group_minimum(Network::Messages)).then(|| Request::GroupTransport {
        account: first.key.account(),
        members: picked.iter().map(|person| person.key.id.clone()).collect(),
    })
}

/// The picker's asks of chatd about how a Messages group will be sent ([`group_transport_ask`]).
/// It is kept beside the sheets, not in one, so its count does not start over when the picker is
/// reopened: an answer to the sheet before is then never taken for the sheet on show.
#[derive(Debug, Default)]
pub struct TransportAsks {
    /// The newest ask, counted over every sheet so far.
    newest: u64,
}

/// One ask of chatd: its number among all asks, and what was asked.
#[derive(Debug)]
pub struct TransportAsk {
    number: u64,
    request: Request,
}

impl TransportAsks {
    /// The ask for the people picked now, `None` until there are enough for a group. Every pick
    /// is a new ask, so an answer to the picks before is no longer the sheet's.
    pub fn ask(&mut self, picked: &[Person]) -> Option<TransportAsk> {
        self.newest += 1;
        group_transport_ask(picked).map(|request| TransportAsk { number: self.newest, request })
    }

    /// chatd's answer to `ask`, once it is still the sheet's: no pick came after the ask, and the
    /// ask named exactly who is picked now. Anything else comes back `None`, and is dropped.
    pub fn answered(&self, ask: &TransportAsk, picked: &[Person], transport: GroupTransport) -> Option<GroupTransport> {
        let Request::GroupTransport { members, .. } = &ask.request else { return None };
        let named = picked.iter().map(|person| person.key.id.as_str()).eq(members.iter().map(String::as_str));
        (self.newest == ask.number && named).then_some(transport)
    }
}

/// Who a row offers to pick for a new group: a person on their own row and, on Messages, a
/// contact you already text with, who is listed as that chat. A chat that cannot be replied to,
/// and a group, offer no one.
pub fn group_candidate(target: &Target) -> Option<Person> {
    match target {
        Target::Person(person) => Some((**person).clone()),
        Target::Conversation(c) if c.key.network == Network::Messages && c.kind == ConversationKind::Direct && !c.read_only => {
            c.peer.as_deref().filter(|peer| !peer.is_empty()).map(|peer| Person::new(Key::new(&c.key.account(), peer), c.title.clone()))
        }
        _ => None,
    }
}

/// What chatd's answer to a group being started means: the row to open, or the words to show.
pub(in crate::gui) fn group_started(answer: std::io::Result<Response>) -> Result<(Key, String), String> {
    match answer {
        Ok(Response::Conversation { conversation }) => Ok((conversation.key, conversation.title)),
        Ok(Response::Error { detail, .. }) => Err(detail),
        Ok(_) => Err(crate::client::OTHER_ANSWER.to_owned()),
        Err(err) => Err(crate::client::trouble_words("start a group", &err)),
    }
}

/// New rows from a later answer, with the ones down to the selected row kept where they were:
/// what arrives goes in below what the user is aiming at.
pub fn settle(old: &[Hit], selected: usize, new: Vec<Hit>) -> Vec<Hit> {
    if old.is_empty() || selected == 0 && old.first().map(|hit| hit.target.identity()) == new.first().map(|hit| hit.target.identity()) {
        return new;
    }
    let kept: Vec<Hit> = old.iter().take(selected + 1).cloned().collect();
    let held: std::collections::HashSet<String> = kept.iter().map(|hit| hit.target.identity()).collect();
    // A row still being asked about goes when its answer comes.
    let fresh_targets: std::collections::HashSet<String> = new.iter().map(|hit| hit.target.identity()).collect();
    let mut rows: Vec<Hit> = kept.into_iter().filter(|hit| fresh_targets.contains(&hit.target.identity()) || !matches!(hit.target, Target::Asking(_))).collect();
    rows.extend(new.into_iter().filter(|hit| !held.contains(&hit.target.identity())));
    rows
}

impl Shell {
    pub(in crate::gui) fn open_switcher(&mut self, prefix: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_switcher_as(prefix, None, window, cx);
    }

    /// "Add people" on a Tiny direct message or group (`facts::can_add_people`): the picker, with
    /// who is already in fixed.
    pub(in crate::gui) fn open_add_people(&mut self, open: &Conversation, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_state.switcher.is_some() {
            self.close_switcher(window, cx);
        }
        let group = open.kind == ConversationKind::Group;
        let account = open.key.account();
        let fixed = match open.peer.as_deref().filter(|peer| !group && !peer.is_empty()) {
            Some(peer) => vec![Person::new(Key::new(&account, peer), open.title.clone())],
            None => Vec::new(),
        };
        let conversation = open.key.clone();
        self.open_switcher_as("", Some(Adding { conversation: conversation.clone(), group, fixed, for_call: false, line: None }), window, cx);
        if !group {
            return;
        }
        // The group's people, a page at a time until the last: each is shown as already in.
        let read = move || {
            let mut members: Vec<Person> = Vec::new();
            loop {
                let page = Request::Members { conversation: conversation.clone(), offset: members.len() as u32, limit: 100 };
                match ask(&page) {
                    Ok(Response::Members { members: more, .. }) if !more.is_empty() => members.extend(more),
                    _ => return members,
                }
            }
        };
        self.off_thread(cx, read, |this, members, cx| {
            if let Some(adding) = this.sidebar_state.switcher.as_mut().and_then(|switcher| switcher.adding.as_mut()) {
                adding.fixed = members;
                cx.notify();
            }
        });
    }

    /// "Add people" on the call that is up. Who is already seated stays fixed. A direct says
    /// that confirming moves the call into a group.
    pub(in crate::gui) fn open_call_people(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ready = {
            let Some(snapshot) = self.snapshot.as_ref() else { return };
            let Some(call) = self.call_shown(snapshot) else { return };
            let account = call.conversation.account();
            let row = snapshot.open.as_ref().filter(|open| open.key == call.conversation).cloned()
                .or_else(|| self.sidebar_state.find(&self.trees, &call.conversation));
            let group = row.as_ref().is_some_and(|row| row.kind == ConversationKind::Group);
            let mut fixed: Vec<Person> = call.participants.iter().map(|who| Person::new(Key::new(&account, &who.id), who.name.clone())).collect();
            if let Some(peer) = row.as_ref().and_then(|row| row.peer.clone()).filter(|id| !id.is_empty() && !group) {
                if !fixed.iter().any(|person| person.key.id == peer) {
                    let name = row.as_ref().map(|row| row.title.clone()).filter(|name| !name.is_empty()).unwrap_or_else(|| "Them".to_owned());
                    fixed.push(Person::new(Key::new(&account, peer), name));
                }
            }
            let line = if group {
                None
            } else {
                let peer = fixed.first().map(|person| person.name.clone()).unwrap_or_else(|| "They".to_owned());
                Some(format!("This starts a group call with everyone you pick. {peer} stays in the call."))
            };
            (call.conversation.clone(), group, fixed, line)
        };
        let (conversation, group, fixed, line) = ready;
        self.open_switcher_as("", Some(Adding { conversation, group, fixed, for_call: true, line }), window, cx);
    }

    fn toggle_added_person(&mut self, person: Person, cx: &mut Context<Self>) {
        let Some(switcher) = &mut self.sidebar_state.switcher else { return };
        let Some(adding) = &switcher.adding else { return };
        toggle_added(&mut switcher.group_people, &adding.fixed, person);
        cx.notify();
    }

    /// The picker's confirm. From a direct message: the group of the two of us and the picks,
    /// found if it exists. From a group: each pick is added, one request each.
    fn confirm_add_people(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(switcher) = self.sidebar_state.switcher.as_ref() else { return };
        let Some(adding) = switcher.adding.as_ref() else { return };
        if switcher.group_people.is_empty() {
            return;
        }
        let (conversation, group, for_call) = (adding.conversation.clone(), adding.group, adding.for_call);
        let account = conversation.account();
        let picks = switcher.group_people.clone();
        let people: Vec<Key> = adding.fixed.iter().chain(&picks).map(|person| person.key.clone()).collect();
        self.close_switcher(window, cx);
        let alert = Some(("icons/circle-alert.svg", theme::danger()));
        if for_call {
            let ids: Vec<String> = picks.iter().map(|person| person.key.id.clone()).collect();
            let request = Request::CallAddPeople { people: ids };
            self.off_thread(cx, move || ask(&request), move |this, answer, cx| match answer {
                Ok(Response::Conversation { conversation }) => this.open_now(conversation.key, &conversation.title, cx),
                Ok(Response::Error { detail, .. }) => this.toast(alert, detail, cx),
                _ => {}
            });
            return;
        }
        if group {
            for person in picks {
                let request = Request::MembersAdd { conversation: conversation.clone(), people: vec![person.key.id.clone()], share_history: None };
                self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
                    if let Ok(Response::Error { detail, .. }) = answer {
                        this.toast(alert, format!("{}: {detail}", person.name), cx);
                    }
                });
            }
            return;
        }
        // shortcut: "already existed" is a group this window already held; one it had not loaded opens without the toast. Upgrade when StartGroup's answer says so itself.
        let held: Vec<Key> = self.held_rows().filter(|row| row.kind == ConversationKind::Group && row.key.account() == account).map(|row| row.key.clone()).collect();
        let request = Request::StartGroup { account, people, title: None };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| match answer {
            Ok(Response::Conversation { conversation }) => {
                if held.contains(&conversation.key) {
                    this.toast(None, "You already have a group with these people.", cx);
                }
                this.open_now(conversation.key, &conversation.title, cx);
            }
            Ok(Response::Error { detail, .. }) => this.toast(alert, detail, cx),
            _ => {}
        });
    }

    fn open_switcher_as(&mut self, prefix: &str, adding: Option<Adding>, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_state.switcher.is_some() {
            self.close_switcher(window, cx);
            return;
        }
        // With nothing signed in there is nowhere to jump, and the sheet would not be drawn:
        // it must not take the keys from the first-launch card.
        if !self.snapshot.as_ref().is_some_and(|snapshot| !snapshot.signed_in().is_empty()) {
            return;
        }
        self.layout_state.menu = None;
        let input = cx.new(|cx| {
            let words = if adding.is_some() { "Search people" } else { "Jump to a conversation, a person or a server, or type a command" };
            let mut input = TextInput::new(words, cx);
            input.set_text(prefix, cx);
            input
        });
        let subscriptions = [
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => this.requery(cx),
                // In the picker Return toggles the row and Command-Return (Ctrl on Windows and Linux) confirms.
                InputEvent::Submit if window.modifiers().secondary() && this.sidebar_state.switcher.as_ref().is_some_and(|switcher| switcher.adding.is_some()) => {
                    this.confirm_add_people(window, cx);
                }
                InputEvent::Submit => this.pick(None, window, cx),
            }),
            cx.subscribe_in(&input, window, |this, _, event: &InputKey, window, cx| match event {
                InputKey::Escape => this.close_switcher(window, cx),
                InputKey::Up => this.move_pick(false, cx),
                InputKey::Down => this.move_pick(true, cx),
            }),
        ];
        window.focus(&input.focus_handle(cx), cx);
        // What the sidebar already holds can be matched before chatd answers.
        let held: Vec<Rc<Conversation>> =
            self.sidebar_state.held().cloned().chain(self.trees.values().flat_map(|tree| tree.conversations.iter().cloned())).collect();
        let recent = self.recent_places(&held);
        let group_title = cx.new(|cx| TextInput::new("Group name (optional)", cx));
        self.sidebar_state.switcher = Some(Switcher {
            input,
            adding,
            conversations: held,
            people: Vec::new(),
            group_people: Vec::new(),
            group_title,
            group_transport: GroupTransport::default(),
            recent,
            hits: Vec::new(),
            selected: 0,
            scroll: ScrollHandle::new(),
            down: false,
            asking: Vec::new(),
            people_asked: 0,
            found_asked: 0,
            _subscriptions: subscriptions,
        });
        self.requery(cx);
    }

    /// The conversations opened before this one, newest first, as rows.
    fn recent_places(&self, held: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
        let mut out: Vec<Rc<Conversation>> = Vec::new();
        for location in self.sidebar_state.history.behind() {
            let Some((key, title)) = &location.open else {
                continue;
            };
            if out.iter().any(|c| &c.key == key) {
                continue;
            }
            let row = held.iter().find(|c| &c.key == key).cloned().or_else(|| self.sidebar_state.find(&self.trees, key).map(Rc::new));
            out.push(row.unwrap_or_else(|| Rc::new(Conversation::new(key.clone(), ConversationKind::Channel, title.clone()))));
            if out.len() >= RECENT {
                break;
            }
        }
        out
    }

    /// The rows for what is typed now, from what chatd last found. `keep`: a later answer to
    /// the same letters, which must not move the rows above the selection.
    fn rehit(&mut self, keep: bool, cx: &mut Context<Self>) {
        let can_search = self.slots.search.is_some();
        let open = self.open.clone();
        let live = self
            .snapshot
            .as_ref()
            .map(|snapshot| live_networks(&snapshot.accounts, None));
        let query = {
            let Some(switcher) = &mut self.sidebar_state.switcher else {
                return;
            };
            if let Some(live) = &live {
                switcher.asking.retain(|network| live.contains(network));
            }
            switcher.input.read(cx).text().to_owned()
        };
        if query.trim_start().starts_with('>') {
            let hits = self.command_hits(query.trim().trim_start_matches('>').trim());
            if let Some(switcher) = &mut self.sidebar_state.switcher {
                let selected = if keep { switcher.selected.min(hits.len().saturating_sub(1)) } else { 0 };
                switcher.hits = hits;
                switcher.selected = selected;
            }
            cx.notify();
            return;
        }
        // `#`, `@` and a network's name ask for places alone.
        let words = query.trim();
        let commands = if words.chars().count() >= 2 && !words.starts_with(['#', '@']) && narrowed(words).0.is_none() {
            command_rows(words, self.commands(), COMMAND_SCORE, COMMANDS)
        } else {
            Vec::new()
        };
        let accounts = self.snapshot.as_ref().map(|s| s.accounts.as_slice()).unwrap_or(&[]);
        let Some(switcher) = &mut self.sidebar_state.switcher else {
            return;
        };
        let mut fresh = if let Some(adding) = &switcher.adding {
            add_people_hits(&query, &switcher.people, &adding.conversation.account())
        } else if narrowed(query.trim()).1.trim_start_matches(['#', '@']).is_empty() && !query.trim().starts_with('@') {
            waiting_and_recent(&switcher.conversations, &switcher.recent, open.as_ref())
        } else {
            hits(&query, &switcher.conversations, &self.spaces, &switcher.people, &switcher.asking, can_search, now())
        };
        if switcher.adding.is_some() {
        } else if let Some(group_hit) = create_group_hit(&query, accounts, &switcher.people) {
            fresh.insert(0, group_hit);
        } else if let Some(number_hit) = text_number_hit(&query, accounts) {
            fresh.insert(0, number_hit);
        }
        tag_discord(&mut fresh, accounts);
        if switcher.adding.is_none() {
            fresh = with_commands(query.trim(), fresh, commands);
        }
        if keep {
            switcher.hits = settle(&switcher.hits, switcher.selected, fresh);
            switcher.selected = switcher.selected.min(switcher.hits.len().saturating_sub(1));
        } else {
            switcher.hits = fresh;
            switcher.selected = 0;
        }
        cx.notify();
    }

    pub(in crate::gui) fn close_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_state.switcher.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    /// Matches again what is typed and asks chatd's store for conversations by that name at
    /// once; people are asked once the typing pauses, which is also when chatd asks networks.
    fn requery(&mut self, cx: &mut Context<Self>) {
        self.rehit(false, cx);
        let Some(switcher) = &mut self.sidebar_state.switcher else {
            return;
        };
        let query = switcher.input.read(cx).text().trim().to_owned();
        // The picker reads the server's people from chatd's cache at once, typed or not.
        if let Some(network) = switcher.adding.as_ref().map(|adding| adding.conversation.network) {
            switcher.people_asked += 1;
            let asked = switcher.people_asked;
            self.ask_people(query, Some(network), asked, cx);
            return;
        }
        if query.starts_with('>') {
            return;
        }
        let name = narrowed(&query).1.trim_start_matches(['#', '@']).to_owned();
        switcher.people_asked += 1;
        switcher.asking.clear();
        let people_asked = switcher.people_asked;
        self.find_typed(cx);
        if name.chars().count() < SEARCH_MIN_CHARS || query.starts_with('#') {
            return;
        }
        let (network, name) = people_query(&query);
        let name = name.to_owned();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PAUSE).await;
            let _ = this.update(cx, |this, cx| {
                let connected = this.snapshot.as_ref().map(|snapshot| live_networks(&snapshot.accounts, network)).unwrap_or_default();
                let Some(switcher) = this.sidebar_state.switcher.as_mut().filter(|s| s.people_asked == people_asked) else {
                    return;
                };
                switcher.asking = connected;
                this.rehit(true, cx);
                this.ask_people(name, network, people_asked, cx);
            });
        })
        .detach();
    }

    fn ask_people(&mut self, name: String, network: Option<Network>, asked: u64, cx: &mut Context<Self>) {
        let adding = self.sidebar_state.switcher.as_ref().is_some_and(|switcher| switcher.adding.is_some());
        let limit = if adding { protocol::PAGE_LIMIT } else { 20 };
        let request = Request::People { network, relation: None, query: Some(name), offset: 0, limit };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            let Ok(Response::People { people, settled, .. }) = answer else {
                return;
            };
            let live = this.snapshot.as_ref().map(|snapshot| {
                snapshot.accounts.iter().filter(|account| account.link == Link::Connected).map(|account| account.key.clone()).collect::<Vec<_>>()
            }).unwrap_or_default();
            {
                let Some(switcher) = &mut this.sidebar_state.switcher else {
                    return;
                };
                if switcher.people_asked != asked {
                    return;
                }
                switcher.people = people;
                if !settled.is_empty() {
                    retain_asking(&mut switcher.asking, &live, &settled);
                }
            }
            this.rehit(true, cx);
        });
    }

    /// A network finished its people search: its "Asking…" goes and its answer is read.
    pub(in crate::gui) fn switcher_searched(&mut self, network: Network, cx: &mut Context<Self>) {
        let Some(switcher) = &mut self.sidebar_state.switcher else {
            return;
        };
        if !switcher.asking.contains(&network) {
            return;
        }
        switcher.asking.retain(|n| *n != network);
        let query = switcher.input.read(cx).text().trim().to_owned();
        let (narrow, name) = people_query(&query);
        let (name, asked) = (name.to_owned(), switcher.people_asked);
        // The first find ran before this search stored its previews.
        self.find_typed(cx);
        self.ask_people(name, narrow, asked, cx);
    }

    /// The store's matches for what is typed. A finished network search calls it again: a
    /// public channel is a row only after that search, and the first find could not see it.
    fn find_typed(&mut self, cx: &mut Context<Self>) {
        let Some(switcher) = &mut self.sidebar_state.switcher else {
            return;
        };
        let query = switcher.input.read(cx).text().trim().to_owned();
        if query.starts_with('>') {
            return;
        }
        let name = narrowed(&query).1.trim_start_matches(['#', '@']).to_owned();
        switcher.found_asked += 1;
        let found_asked = switcher.found_asked;
        let find = Request::Find { network: narrowed(&query).0, query: name, limit: FOUND };
        self.off_thread(cx, move || ask(&find), move |this, answer, cx| {
            let Some(switcher) = this.sidebar_state.switcher.as_mut().filter(|switcher| switcher.found_asked == found_asked) else {
                return;
            };
            match answer {
                Ok(Response::Conversations { conversations, .. }) if !conversations.is_empty() || !name_is_empty(&switcher.input, cx) => {
                    switcher.conversations = conversations.into_iter().map(Rc::new).collect();
                    switcher.down = false;
                }
                Ok(_) => switcher.down = false,
                Err(_) => switcher.down = true,
            }
            this.rehit(true, cx);
        });
    }

    fn move_pick(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some(switcher) = &mut self.sidebar_state.switcher else {
            return;
        };
        let pickable = |hit: &Hit| !matches!(hit.target, Target::Asking(_));
        let next = if down {
            (switcher.selected + 1..switcher.hits.len()).find(|ix| pickable(&switcher.hits[*ix]))
        } else {
            (0..switcher.selected).rev().find(|ix| pickable(&switcher.hits[*ix]))
        };
        if let Some(next) = next {
            switcher.selected = next;
            switcher.scroll.scroll_to_item(next);
        }
        cx.notify();
    }

    /// Opens the selected row, or the one clicked.
    fn pick(&mut self, row: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(switcher) = &self.sidebar_state.switcher else {
            return;
        };
        let Some(hit) = switcher.hits.get(row.unwrap_or(switcher.selected)).cloned() else {
            return;
        };
        if matches!(hit.target, Target::Asking(_)) {
            return;
        }
        if switcher.adding.is_some() {
            if let Target::Person(person) = hit.target {
                self.toggle_added_person(*person, cx);
            }
            return;
        }
        self.close_switcher(window, cx);
        match hit.target {
            Target::Conversation(c) => self.select(c.key.clone(), &c.title, cx),
            // Picking a Space is the one case where the sidebar follows.
            Target::Space(space) => self.go(Mode::Space(space), cx),
            // Their conversation if there is one; a new one only when there is not.
            Target::Person(person) => self.open_person(&person, cx),
            Target::CreateGroup { account, members, name } => {
                let request = Request::CreateGroup { account, members, name };
                self.off_thread(cx, move || ask(&request), move |this, answer, cx| match group_started(answer) {
                    Ok((key, title)) => this.select(key, &title, cx),
                    Err(words) => this.toast(None, words, cx),
                });
            }
            Target::Search(words) => {
                if let Some(search) = self.slots.search {
                    search(self, words, window, cx);
                }
            }
            Target::Asking(_) => {}
            Target::Command(id) => self.run_command(id, window, cx),
        }
    }

    /// A command: status, a pause, mute, sign-in, a theme, a settings page, or a menu action.
    fn run_command(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = crate::gui::keymap::run_of(id) else {
            return;
        };
        match run {
            crate::gui::keymap::CommandRun::Status(word) => self.set_command_status(word, cx),
            crate::gui::keymap::CommandRun::Pause(word) => self.pause_command(word, cx),
            crate::gui::keymap::CommandRun::Mute => self.call_mute(cx),
            crate::gui::keymap::CommandRun::SignIn(network) => self.sign_in(network, cx),
            crate::gui::keymap::CommandRun::OpenSettings(name) => {
                if let Some(section) = crate::gui::settings::Section::ALL.into_iter().find(|section| section.name() == name) {
                    crate::gui::settings::open(section, cx);
                }
            }
            crate::gui::keymap::CommandRun::Theme(theme) => {
                let mut choices = crate::gui::app::prefs::choices();
                crate::gui::settings::pages::pick_theme_choice(&mut choices, theme, theme::system_is_dark());
                crate::gui::app::prefs::set_choices(choices);
                self.save_prefs(cx);
                cx.refresh_windows();
            }
            crate::gui::keymap::CommandRun::MarkAllRead => self.mark_all_read(cx),
            crate::gui::keymap::CommandRun::Binding(binding) => {
                crate::gui::dispatch_binding(binding, window, cx);
            }
        }
    }

    fn set_command_status(&mut self, word: &str, cx: &mut Context<Self>) {
        let presence = match word {
            "idle" => protocol::Presence::Idle,
            "dnd" => protocol::Presence::Dnd,
            "offline" => protocol::Presence::Offline,
            _ => protocol::Presence::Online,
        };
        let accounts = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.accounts.iter().filter(|account| account.link == Link::Connected).map(|account| account.key.clone()).collect::<Vec<_>>())
            .unwrap_or_default();
        for account in accounts {
            let request = Request::SetPresence { account, presence, status: None, status_emoji: None, clear_at: None };
            cx.background_executor().spawn(async move { ask(&request) }).detach();
        }
    }

    fn pause_command(&mut self, word: &str, cx: &mut Context<Self>) {
        let now = now();
        let value = match word {
            "hour" => Some((now + 3_600).to_string()),
            "morning" => Some(command_morning(now).to_string()),
            "resume" => Some("resume".to_owned()),
            _ => None,
        };
        let request = Request::Set { scope: protocol::settings::GLOBAL.to_owned(), key: protocol::settings::PAUSED_UNTIL.to_owned(), value };
        cx.background_executor().spawn(async move { ask(&request) }).detach();
    }

    fn command_hits(&self, query: &str) -> Vec<Hit> {
        command_rows(query, self.commands(), 400, usize::MAX).into_iter().map(|(_, hit)| hit).collect()
    }

    /// Every command that can be run now, by the name it has here: what acts on the open
    /// conversation first, and only what that conversation allows.
    fn commands(&self) -> Vec<(&'static str, String)> {
        let mut rows: Vec<(&'static str, String)> = HERE.into_iter().filter_map(|id| Some((id, self.name_here(id)?))).collect();
        for (ix, mode) in self.places().into_iter().enumerate() {
            let Some(id) = crate::gui::keymap::place_id(ix) else {
                continue;
            };
            let name = match &mode {
                Mode::Network(network) => network.label().to_owned(),
                Mode::Space(key) => self.spaces.iter().find(|space| &space.key == key).map(|space| space.name.clone()).unwrap_or_else(|| key.id.clone()),
                Mode::Inbox => "Inbox".to_owned(),
                Mode::People => "People".to_owned(),
            };
            rows.push((id, format!("Go to {name}")));
        }
        let ringing = self.snapshot.as_ref().and_then(|snapshot| snapshot.call.as_ref()).map(|call| matches!(call.state, protocol::CallState::RingingIn { .. }));
        for command in crate::gui::keymap::with_live(|map| map.commands("")) {
            let fits = match command.id {
                "accept" | "decline" => ringing == Some(true),
                "leave-call" | "deafen" | "go-to-call" | "popout-call" | "toggle-mute" => ringing == Some(false),
                id => !HERE.contains(&id) && id != "quick-switcher",
            };
            if fits {
                let menu = matches!(command.run, crate::gui::keymap::CommandRun::Binding(_));
                rows.push((command.id, if menu { sentence(&command.title) } else { command.title }));
            }
        }
        rows
    }

    /// What a command about the open conversation is called there. `None` where it does nothing.
    fn name_here(&self, id: &str) -> Option<String> {
        let snapshot = self.snapshot.as_ref()?;
        let c = snapshot.open.as_ref()?;
        let can = snapshot.account(&c.key.account()).map(|account| account.can).unwrap_or_default();
        let waiting = c.unread > 0 || c.mentions > 0;
        let title = &c.title;
        match id {
            "conversation-mute" if c.muted => can.timed_mute.then(|| format!("Unmute {title}")),
            "conversation-mute" => can.timed_mute.then(|| format!("Mute {title}…")),
            "mark-unread" => (!waiting).then(|| "Mark as unread".to_owned()),
            "mark-read" => waiting.then(|| "Mark as read".to_owned()),
            "start-call" => match (c.call, c.key.network) {
                (CallSupport::Native, _) => Some(if c.kind == ConversationKind::Voice { format!("Join {title}") } else { format!("Call {title}") }),
                (CallSupport::Handoff, Network::Slack) => Some("Open huddle in Slack".to_owned()),
                (CallSupport::Handoff, Network::Messages) => Some("Call in phone app".to_owned()),
                _ => None,
            },
            "star" => Some(if c.starred { format!("Unstar {title}") } else { format!("Star {title}") }),
            "copy-link" => self.row_reach(c).0.map(|_| "Copy link".to_owned()),
            "open-in" => match c.key.network {
                Network::Telegram => (c.call == CallSupport::Handoff).then(|| "Open chat in Telegram".to_owned()),
                network => self.row_reach(c).0.map(|_| format!("Open in {}", network.label())),
            },
            "details" => Some("Show details".to_owned()),
            "search-here" => Some("Search in conversation".to_owned()),
            "attach" => (!c.read_only).then(|| "Attach file…".to_owned()),
            _ => None,
        }
    }

    pub(in crate::gui) fn can_here(&self, id: &str) -> bool {
        self.name_here(id).is_some()
    }

    /// Runs a command about the open conversation: from here, the menu bar, or its shortcut.
    pub(in crate::gui) fn act_here(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.clone()).filter(|_| self.can_here(id)) else {
            return;
        };
        match id {
            "star" => self.star(c.key.clone(), !c.starred, cx),
            "conversation-mute" if c.muted => self.set_row_mute(c.key.clone(), false, cx),
            "conversation-mute" => {
                // Under the conversation's strip, at its right: where its other menus open.
                let at = gpui::point(window.viewport_size().width - px(296.), px(crate::gui::layout::TOP_BAR));
                self.open_mute(c.into(), at, cx);
            }
            "start-call" if c.call == CallSupport::Native => self.call_start(c.key.clone(), cx),
            "start-call" => self.call_handoff(c.key.clone(), cx),
            "open-in" if c.key.network == Network::Telegram => self.call_handoff(c.key.clone(), cx),
            "open-in" => {
                if let Some(link) = self.row_reach(&c).0 {
                    cx.open_url(&link);
                }
            }
            "copy-link" => {
                if let Some(link) = self.row_reach(&c).0 {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(link));
                    self.toast(Some(("icons/check.svg", theme::text_soft())), "Link copied", cx);
                }
            }
            _ => {}
        }
    }

    fn hit_row(&self, ix: usize, hit: &Hit, selected: bool, marks: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let surface = theme::over(if selected { theme::selected() } else { gpui::rgba(0) }, theme::overlay());
        let leading = match &hit.target {
            Target::Conversation(c) => self.conversation_avatar(c, 28., surface, cx),
            Target::Space(key) => {
                let space = self.spaces.iter().find(|space| &space.key == key);
                let icon = space.and_then(|space| self.media_path(key, space.icon.as_ref()));
                Avatar::new(key, &hit.title, 28.).shape(Shape::Place).image_at(icon).build()
            }
            Target::Person(person) => Avatar::new(&person.key, &person.name, 28.).image_at(self.person_picture(&person.key, cx)).build(),
            Target::CreateGroup { .. } => div().size(px(28.)).flex_none().flex().items_center().justify_center().child(glyph("icons/users.svg", 16., theme::text_soft())),
            Target::Search(_) => div().size(px(28.)).flex_none().flex().items_center().justify_center().child(glyph("icons/search.svg", 16., theme::text_soft())),
            Target::Command(id) => div().size(px(28.)).flex_none().flex().items_center().justify_center().child(glyph(command_icon(id), 16., theme::text_soft())),
            Target::Asking(words) => {
                return div().id(("asking", ix)).h(px(28.)).px(px(10.)).flex().items_center().type_small().text_color(theme::text_soft()).child(words.clone());
            }
        };
        let network = match &hit.target {
            Target::Conversation(c) => Some(c.key.network),
            Target::Space(key) => Some(key.network),
            Target::Person(person) => Some(person.key.network),
            Target::CreateGroup { account, .. } => Some(account.network),
            _ => None,
        };
        let trailing = match (&hit.target, hit.trailing) {
            (_, Some(words)) => Some(div().flex_none().type_small().text_color(theme::text_soft()).child(words)),
            (Target::Conversation(c), None) => row_badge(c),
            (Target::Space(key), None) => self.spaces.iter().find(|s| &s.key == key).and_then(|s| rollup_badge(s.attention, s.unread)),
            // A phone has no keys to name.
            (Target::Search(_), None) if !crate::gui::phone::active() => Some(keycap("⌘⇧F")),
            (Target::Command(id), None) if crate::gui::keymap::run_of(id) == Some(crate::gui::keymap::CommandRun::Theme(theme::active_theme())) => {
                Some(div().flex_none().type_small().text_color(theme::text_soft()).child("Current"))
            }
            (Target::Command(id), None) => Some(crate::gui::keymap::glyph_for(id)).filter(|keys| !keys.is_empty()).map(keycap),
            _ => None,
        };
        // The letters that matched are heavier: the order is the rank, and this is why.
        let lit = HighlightStyle { color: Some(theme::text().into_color()), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() };
        let title = hit.title.trim_start_matches('#');
        let shift = hit.title.len() - title.len();
        let highlights: Vec<(Range<usize>, HighlightStyle)> =
            hit.matched.iter().filter(|range| range.start >= shift).map(|range| (range.start - shift..range.end - shift, lit)).collect();
        let (channel, voice) = prefix(&hit.target);
        let shown_title = if channel { format!("#{title}") } else { title.to_owned() };
        let highlights = if channel { highlights.into_iter().map(|(r, s)| (r.start + 1..r.end + 1, s)).collect() } else { highlights };
        let word = if hit.matched.is_empty() { theme::text() } else { theme::text_soft() };
        let adding = self.sidebar_state.switcher.as_ref().and_then(|switcher| switcher.adding.as_ref().map(|adding| (adding, &switcher.group_people)));
        let add_to_group = match (&hit.target, adding) {
            (Target::Person(person), Some((adding, picked))) => {
                let already = adding.fixed.iter().any(|fixed| fixed.key == person.key);
                let picked = picked.iter().any(|pick| pick.key == person.key);
                let words = if already { "Already in" } else if picked { "Added" } else { "Add" };
                Some(
                    div()
                        .id(("add-grp", ix))
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(theme::R_CONTROL))
                        .bg(if picked { theme::accent() } else { theme::raised() })
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .type_small()
                        .text_color(if picked { theme::on_accent() } else if already { theme::text_faint() } else { theme::text_soft() })
                        .when(picked, |el| el.child(glyph("icons/check.svg", 12., theme::on_accent())))
                        .child(words),
                )
            }
            // A person on their own row, or on Messages a contact you already text with, who is
            // listed as that chat.
            (_, None) => match group_candidate(&hit.target) {
                Some(person) => {
                    let account = person.key.account();
                    let cap = self.snapshot.as_ref().and_then(|s| s.account(&account)).map(|a| a.can.groups).unwrap_or(0);
                    let switcher = self.sidebar_state.switcher.as_ref();
                    let same_account = switcher
                        .and_then(|sw| sw.group_people.first())
                        .is_none_or(|first| first.key.account() == account);
                    let picked = switcher.is_some_and(|sw| sw.group_people.iter().any(|p| p.key == person.key));
                    let discord_non_friend = person.key.network == Network::Discord && person.relation != protocol::Relation::Friend;
                    (cap > 0 && same_account && !discord_non_friend).then(|| {
                        let who = person.clone();
                        div()
                            .id(("add-grp", ix))
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(theme::R_CONTROL))
                            .bg(if picked { theme::accent() } else { theme::raised() })
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .type_small()
                            .text_color(if picked { theme::on_accent() } else { theme::text_soft() })
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group_person(who.clone(), cx)))
                            .when(picked, |el| el.child(glyph("icons/check.svg", 12., theme::on_accent())))
                            .child(if picked { "Group" } else { "+ Group" })
                    })
                }
                None => None,
            },
            _ => None,
        };
        let already_in = adding.is_some_and(|(adding, _)| matches!(&hit.target, Target::Person(person) if adding.fixed.iter().any(|fixed| fixed.key == person.key)));
        div()
            .id(("hit", ix))
            .h(px(ROW))
            .flex_none()
            .px(px(10.))
            .rounded(px(theme::R_CONTROL))
            .flex()
            .items_center()
            .gap(px(10.))
            .cursor_pointer()
            .when(already_in, |row| row.opacity(0.55).cursor_default())
            .when(selected, |row| row.bg(theme::selected()))
            .when(!selected, |row| row.hover(|style| style.bg(theme::hover())))
            .on_click(cx.listener(move |this, _, window, cx| this.pick(Some(ix), window, cx)))
            .child(leading)
            .child(
                div()
                    .flex_none()
                    // A command is its name alone, with the row to itself.
                    .max_w(px(if matches!(hit.target, Target::Command(_)) { 400. } else { 240. }))
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(3.))
                    .children(voice.then(|| glyph("icons/volume-2.svg", 12., word)))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .type_ui()
                            .text_color(word)
                            .child(StyledText::new(SharedString::from(shown_title)).with_highlights(highlights)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .children(network.filter(|_| marks && !hit.context.is_empty()).map(|network| super::chat::mark(network, 12., theme::text_soft())))
                    .child(div().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(hit.context.clone())),
            )
            .children(add_to_group)
            .children(trailing)
    }

    fn toggle_group_person(&mut self, person: Person, cx: &mut Context<Self>) {
        let Some(switcher) = self.sidebar_state.switcher.as_mut() else { return };
        if let Some(pos) = switcher.group_people.iter().position(|p| p.key == person.key) {
            switcher.group_people.remove(pos);
        } else {
            if person.key.network == Network::Discord && person.relation != protocol::Relation::Friend {
                return;
            }
            let cap = self
                .snapshot
                .as_ref()
                .and_then(|s| s.account(&person.key.account()))
                .map(|a| a.can.groups)
                .unwrap_or(0) as usize;
            let same_account = switcher
                .group_people
                .first()
                .is_none_or(|first| first.key.account() == person.key.account());
            if same_account && cap > 0 && switcher.group_people.len() < cap {
                switcher.group_people.push(person);
            }
        }
        cx.notify();
        self.ask_group_transport(cx);
    }

    /// Asks chatd what a Messages group of the picked people will be sent over, so the sheet can
    /// say it before anything is made. Only an answer that is still the sheet's is kept
    /// (`TransportAsks::answered`).
    fn ask_group_transport(&mut self, cx: &mut Context<Self>) {
        let question = {
            let state = &mut self.sidebar_state;
            let Some(switcher) = state.switcher.as_mut() else { return };
            switcher.group_transport = GroupTransport::default();
            state.transport_asks.ask(&switcher.group_people)
        };
        let Some(question) = question else { return };
        let request = question.request.clone();
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            let Ok(Response::GroupTransport { transport }) = answer else { return };
            let state = &mut this.sidebar_state;
            let Some(switcher) = state.switcher.as_mut() else { return };
            if let Some(said) = state.transport_asks.answered(&question, &switcher.group_people, transport) {
                switcher.group_transport = said;
                cx.notify();
            }
        });
    }

    fn start_group_from_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(switcher) = self.sidebar_state.switcher.as_ref() else { return };
        let Some(first) = switcher.group_people.first() else { return };
        if switcher.group_people.len() < group_minimum(first.key.network) {
            return;
        }
        let account = first.key.account();
        let people: Vec<Key> = switcher.group_people.iter().map(|p| p.key.clone()).collect();
        let title = {
            let t = switcher.group_title.read(cx).text().trim().to_owned();
            (!t.is_empty()).then_some(t)
        };
        self.close_switcher(window, cx);
        let req = Request::StartGroup { account, people, title };
        cx.spawn(async move |shell, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&req) }).await;
            // The new row is opened as it is; the refusal is said where the sheet was.
            let _ = shell.update(cx, |this, cx| match group_started(answer) {
                Ok((key, title)) => this.open_now(key, &title, cx),
                Err(words) => this.toast(None, words, cx),
            });
        })
        .detach();
    }

    /// The switcher's sheet, over the window, or nothing when it is closed.
    pub(in crate::gui) fn switcher(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let switcher = self.sidebar_state.switcher.as_ref()?;
        let query = switcher.input.read(cx).text().trim().to_owned();
        let viewport = window.viewport_size();
        let phone = crate::gui::phone::active();
        let (wide, tall) = (f32::from(viewport.width), f32::from(viewport.height));
        // On a phone the switcher is a page of its own: the whole screen, under the status bar.
        let frame = if phone {
            crate::gui::components::place::Frame { x: 0., y: 0., w: wide, h: tall - crate::gui::phone::tokens::safe_top() - crate::gui::phone::tokens::safe_bottom() + 32. + 10. }
        } else {
            switcher_frame((wide, tall), ROW)
        };
        let hint_of = |keys: Div, words: &'static str| div().flex().items_center().gap(px(6.)).child(keys).child(words);
        let hint = |keys: &'static str, words: &'static str| hint_of(keycap(keys), words);
        let nothing = switcher.hits.iter().all(|hit| matches!(hit.target, Target::Search(_) | Target::Asking(_)));
        let commands = query.starts_with('>');
        let said = if switcher.adding.is_some() {
            switcher.hits.is_empty().then(|| if query.is_empty() { "No one else is on this server yet".to_owned() } else { format!("No one called “{query}”") })
        } else if commands && switcher.hits.is_empty() {
            Some("No command by that name".to_owned())
        } else if switcher.down {
            Some("tinyclient isn't answering".to_owned())
        } else if nothing && !query.is_empty() {
            Some(format!("No one and nothing called “{query}”"))
        } else if switcher.hits.is_empty() {
            Some("Nothing waiting, and nowhere visited yet".to_owned())
        } else {
            None
        };
        let marks = self.marks_shown();
        let mut rows = div().id("hits").p(px(4.)).pb(px(6.)).size_full().overflow_y_scroll().track_scroll(&switcher.scroll).flex().flex_col();
        for (ix, hit) in switcher.hits.iter().enumerate() {
            let label = hit.section.map(|section| {
                div().h(px(HEADER)).px(px(10.)).pb(px(4.)).flex().items_end().type_micro().text_color(theme::text_soft()).child(section)
            });
            rows = rows.child(div().flex_none().children(label).child(self.hit_row(ix, hit, ix == switcher.selected, marks, cx)));
        }
        let close = cx.listener(|this, _: &gpui::ClickEvent, window, cx| this.close_switcher(window, cx));
        let sheet = div()
            .w(px(frame.w))
            .when(!phone, |sheet| {
                sheet.max_h(px(frame.h)).rounded(px(theme::R_MODAL)).bg(theme::overlay()).border_1().border_color(theme::overlay_edge()).shadow(theme::shadow_modal())
            })
            .when(phone, |sheet| {
                sheet.h_full().bg(theme::sidebar()).pt(px(crate::gui::phone::tokens::safe_top())).pb(px(crate::gui::phone::tokens::safe_bottom()))
            })
            .occlude()
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .h(px(52.))
                    .flex_none()
                    .px(px(16.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .border_b_1()
                    .border_color(theme::hairline())
                    .child(glyph("icons/search.svg", 16., theme::text_soft()))
                    .child(div().flex_1().min_w_0().text_size(px(16.)).line_height(px(22.)).child(switcher.input.clone()))
                    .when(!phone, |strip| strip.child(keycap("esc")))
                    // No Escape key on a phone: Cancel says how out.
                    .when(phone, |strip| {
                        strip.mr(px(-8.)).child(
                            div()
                                .id("switcher-cancel")
                                .flex_none()
                                .h(px(44.))
                                .px(px(8.))
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .type_ui()
                                .text_color(theme::accent_text())
                                .on_click(close)
                                .child("Cancel"),
                        )
                    }),
            )
            .children(switcher.adding.as_ref().map(|adding| {
                let mut chips = div().flex().flex_wrap().items_center().gap(px(4.));
                // Who is already in: a direct's other person is a chip that cannot be taken off.
                // A group's people are not listed here; each is marked on their row.
                for person in adding.fixed.iter().filter(|_| !adding.group) {
                    chips = chips.child(div().px(px(6.)).py(px(2.)).rounded(px(theme::R_CONTROL)).bg(theme::raised()).type_small().text_color(theme::text_soft()).child(person.name.clone()));
                }
                for (i, person) in switcher.group_people.iter().enumerate() {
                    let who = person.clone();
                    chips = chips.child(
                        div()
                            .id(("add-chip", i))
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(theme::R_CONTROL))
                            .bg(theme::selected())
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .type_small()
                            .text_color(theme::text())
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_added_person(who.clone(), cx)))
                            .child(person.name.clone())
                            .child(glyph("icons/x.svg", 11., theme::text_faint())),
                    );
                }
                let ready = !switcher.group_people.is_empty();
                let title = if adding.for_call { "Add people to this call" } else { "Add people to this conversation" };
                let line = adding.line.clone();
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(theme::hairline())
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(div().type_ui().font_weight(theme::MEDIUM).text_color(theme::text()).child(title))
                    .children(line.map(|line| div().type_small().text_color(theme::text_soft()).child(line)))
                    .child(
                        div().flex().items_center().gap(px(8.)).child(chips.flex_1().min_w_0()).child(
                            crate::gui::components::button("add-people-confirm", crate::gui::components::ButtonKind::Primary, add_people_confirm(adding.group, adding.for_call))
                                .when(!ready, |button| button.opacity(0.45).cursor_default())
                                .on_click(cx.listener(|this, _, window, cx| this.confirm_add_people(window, cx))),
                        ),
                    )
            }))
            .when(!switcher.group_people.is_empty() && switcher.adding.is_none(), |sheet| {
                let mut chips = div().flex().flex_wrap().items_center().gap(px(4.));
                for (i, person) in switcher.group_people.iter().enumerate() {
                    let who = person.clone();
                    chips = chips.child(
                        div()
                            .id(("grp-chip", i))
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(theme::R_CONTROL))
                            .bg(theme::selected())
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .type_small()
                            .text_color(theme::text())
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group_person(who.clone(), cx)))
                            .child(person.name.clone())
                            .child(glyph("icons/x.svg", 11., theme::text_faint())),
                    );
                }
                let network = switcher.group_people.first().map(|p| p.key.network);
                let discord_group = network == Some(Network::Discord);
                // A Messages group is said to be RCS or MMS before it is made, and needs two people.
                let messages_group = network == Some(Network::Messages);
                let few = switcher.group_people.len() < network.map_or(1, group_minimum);
                sheet.child(
                    div()
                        .px(px(12.))
                        .py(px(8.))
                        .border_b_1()
                        .border_color(theme::hairline())
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(chips)
                        .when(discord_group, |box_| {
                            box_.child(
                                div()
                                    .type_micro()
                                    .text_color(theme::text_faint())
                                    .child("Only Discord friends can join a group DM (up to 10 people including you)."),
                            )
                        })
                        .when(messages_group, |box_| {
                            box_.child(
                                div()
                                    .type_small()
                                    .text_color(theme::text_soft())
                                    .child(messages_group_line(switcher.group_people.len(), switcher.group_transport)),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    crate::gui::components::field_on(
                                        switcher.group_title.focus_handle(cx).is_focused(window),
                                        theme::overlay(),
                                    )
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().flex_1().min_w_0().child(switcher.group_title.clone())),
                                )
                                .child(
                                    crate::gui::components::button(
                                        "start-group",
                                        crate::gui::components::ButtonKind::Primary,
                                        format!("Start group ({})", switcher.group_people.len()),
                                    )
                                    .when(few, |button| button.opacity(0.45).cursor_default())
                                    .on_click(cx.listener(|this, _, window, cx| this.start_group_from_switcher(window, cx))),
                                ),
                        ),
                )
            })
            .children(said.map(|words| div().h(px(ROW)).flex_none().px(px(16.)).flex().items_center().type_ui().text_color(theme::text_soft()).child(words)))
            .child(div().flex_1().min_h_0().child(crate::gui::components::scroll_frame("switcher-scroll-frame", switcher.scroll.clone(), rows).fit_content().keyboard(false)))
            // The keys it names are a keyboard's; a phone has none.
            .when(!phone, |sheet| sheet.child(
                div()
                    .h(px(32.))
                    .flex_none()
                    .min_w_0()
                    .overflow_hidden()
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .border_t_1()
                    .border_color(theme::hairline())
                    .type_small()
                    .text_color(theme::text_soft())
                    .child(hint_of(arrows_keycap(), "Move"))
                    .when_some(switcher.adding.as_ref(), |hints, adding| hints.child(hint("↵", "Pick")).child(hint("⌘↵", add_people_confirm(adding.group, adding.for_call))))
                    .when(switcher.adding.is_none(), |hints| hints.child(hint("↵", "Open")).child(hint("#", "Channels")).child(hint("@", "People")).child(hint(">", "Commands"))),
            ));
        Some(
            gpui::deferred(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .pt(px(frame.y))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.close_switcher(window, cx)))
                    .child(fade_in("switcher", 120, sheet)),
            )
            .priority(crate::gui::components::Layer::Switcher as usize)
            .into_any_element(),
        )
    }
}

/// How a hit reads: a text channel takes `#` before its title, a voice channel takes its volume
/// glyph there, and everything else reads plain.
fn prefix(target: &Target) -> (bool, bool) {
    match target {
        Target::Conversation(c) if c.kind == ConversationKind::Voice => (false, true),
        Target::Conversation(c) => {
            (!c.kind.is_direct() && c.key.network != Network::Telegram && c.key.network != Network::Teams, false)
        }
        _ => (false, false),
    }
}

/// The next 08:00 local after `now`. Settings uses the same sum for "Until tomorrow".
fn command_morning(now: i64) -> i64 {
    let local = crate::gui::time::local(now);
    let minutes = (local.hour * 60 + local.minute) as i64;
    let until = (8 * 60 - minutes).rem_euclid(24 * 60);
    let until = if until == 0 { 24 * 60 } else { until };
    now - now.rem_euclid(60) + until * 60
}

/// Names the Discord account on a row when two of them are signed in.
fn tag_discord(hits: &mut [Hit], accounts: &[AccountStatus]) {
    let discord: Vec<&AccountStatus> = accounts.iter().filter(|account| account.key.network == Network::Discord && account.link != Link::SignedOut).collect();
    if discord.len() < 2 {
        return;
    }
    for hit in hits {
        let Target::Conversation(conversation) = &hit.target else {
            continue;
        };
        if conversation.key.network != Network::Discord {
            continue;
        }
        let name = discord.iter().find(|account| account.key == conversation.key.account()).map(|account| account.name.as_str()).unwrap_or("");
        hit.context = discord_context(&hit.context, name, true);
    }
}

fn name_is_empty(input: &Entity<TextInput>, cx: &gpui::App) -> bool {
    narrowed(input.read(cx).text().trim()).1.trim_start_matches(['#', '@']).is_empty()
}

impl super::State {
    /// The conversation open before this one, which leads the switcher's recent places.
    #[allow(dead_code)]
    pub fn previous(&self) -> Option<Key> {
        self.history.behind().find_map(|location| location.open.as_ref().map(|(key, _)| key.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AccountKey, Presence};

    #[test]
    fn two_discord_accounts_are_named_on_the_switcher_row() {
        assert_eq!(discord_context("Direct message", "Work", true), "Work · Direct message");
        assert_eq!(discord_context("", "Work", true), "Work");
        assert_eq!(discord_context("Direct message", "Work", false), "Direct message");
        let key = Key { network: Network::Discord, account: "1000".into(), id: "3001".into() };
        let mut hits = vec![Hit {
            title: "Mara".into(),
            context: "Direct message".into(),
            matched: Vec::new(),
            target: Target::Conversation(Rc::new(Conversation::new(key, ConversationKind::Direct, "Mara".to_owned()))),
            section: None,
            trailing: None,
        }];
        let mut work = account(Network::Discord, Link::Connected);
        work.key.account = "1000".into();
        work.name = "Work".into();
        let mut home = account(Network::Discord, Link::Connected);
        home.key.account = "2000".into();
        home.name = "Home".into();
        tag_discord(&mut hits, &[work.clone()]);
        assert_eq!(hits[0].context, "Direct message");
        tag_discord(&mut hits, &[work, home]);
        assert_eq!(hits[0].context, "Work · Direct message");
    }

    fn account(network: Network, link: Link) -> AccountStatus {
        AccountStatus {
            key: AccountKey {
                network,
                account: network.label().into(),
            },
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
            presence: Presence::Unknown,
            status: String::new(),
            status_emoji: String::new(),
            status_until: None,
            can: Default::default(),
            send_as: Vec::new(),
        }
    }

    #[test]
    fn people_search_waits_only_on_networks_that_are_connected() {
        let accounts = vec![
            account(Network::Discord, Link::Connected),
            account(Network::Slack, Link::Offline),
            account(Network::Teams, Link::Connected),
            account(Network::Discord, Link::Connected),
            account(Network::Telegram, Link::Expired),
        ];
        assert_eq!(
            live_networks(&accounts, None),
            vec![Network::Discord, Network::Teams]
        );
        assert_eq!(
            live_networks(&accounts, Some(Network::Teams)),
            vec![Network::Teams]
        );
        assert!(live_networks(&accounts, Some(Network::Slack)).is_empty());
        let key = |network, id: &str| AccountKey { network, account: id.into() };
        let (discord, other, slack) = (key(Network::Discord, "d"), key(Network::Discord, "d2"), key(Network::Slack, "s"));
        let live = vec![discord.clone(), other.clone(), slack.clone()];
        let mut asking = vec![Network::Discord, Network::Slack];
        retain_asking(&mut asking, &live, &[discord.clone()]);
        assert_eq!(asking, vec![Network::Discord, Network::Slack]);
        retain_asking(&mut asking, &live, &[discord, other]);
        assert_eq!(asking, vec![Network::Slack]);
        retain_asking(&mut asking, &live, &[slack]);
        assert!(asking.is_empty());
    }

    #[test]
    fn network_narrowing_handles_unicode_queries() {
        for query in ["Вал", "Валерій", "你好世界", "😀😀", "Вал name", "slackВал"] {
            assert_eq!(narrowed(query), (None, query));
        }
        for network in Network::ALL {
            let query = format!("  {}   Вал", network.label().to_ascii_uppercase());
            assert_eq!(narrowed(&query), (Some(network), "Вал"));
            assert_eq!(narrowed(network.label()), (None, network.label()));
        }
        assert_eq!(narrowed("slack "), (Some(Network::Slack), ""));
        assert_eq!(narrowed("slack\tВал"), (None, "slack\tВал"));
    }

    fn key(id: &str) -> Key {
        Key { network: Network::Discord, account: "me".into(), id: id.into() }
    }

    fn row(id: &str, kind: ConversationKind, updated: i64) -> Rc<Conversation> {
        let mut c = Conversation::new(key(id), kind, id);
        c.updated = updated;
        Rc::new(c)
    }

    fn titles(hits: &[Hit]) -> Vec<String> {
        hits.iter().map(|hit| format!("{}{}", hit.section.map_or(String::new(), |s| format!("[{s}] ")), hit.title)).collect()
    }

    #[test]
    fn the_add_people_picker_lists_the_servers_people_and_toggles_picks_with_no_limit() {
        let account = AccountKey { network: Network::Tiny, account: "me".into() };
        let on = |account: &AccountKey, id: &str, name: &str| Person::new(Key::new(account, id), name);
        let elsewhere = AccountKey { network: Network::Tiny, account: "other-server".into() };
        let mut bot = on(&account, "bot", "Bea Bot");
        bot.bot = true;
        let people = vec![on(&account, "me", "Ada"), on(&account, "cy", "Cy"), on(&account, "bea", "Bea"), bot, on(&elsewhere, "dee", "Dee")];
        // Everyone on this server by name: not me, not a bot, nobody from another server.
        assert_eq!(titles(&add_people_hits("", &people, &account)), ["Bea", "Cy"]);
        assert_eq!(titles(&add_people_hits("cy", &people, &account)), ["Cy"]);
        assert!(add_people_hits("zz", &people, &account).is_empty());

        // A pick toggles; someone already in never does; nothing counts the picks.
        let fixed = vec![on(&account, "bea", "Bea")];
        let mut picked = Vec::new();
        toggle_added(&mut picked, &fixed, on(&account, "bea", "Bea"));
        assert!(picked.is_empty(), "the person already in is not a pick");
        for n in 0..500 {
            toggle_added(&mut picked, &fixed, on(&account, &format!("p{n}"), "P"));
        }
        assert_eq!(picked.len(), 500, "no maximum of the picker's own");
        toggle_added(&mut picked, &fixed, on(&account, "p7", "P"));
        assert_eq!(picked.len(), 499);
        assert_eq!(
            (add_people_confirm(false, false), add_people_confirm(true, false), add_people_confirm(false, true)),
            ("Create group", "Add people", "Add to call"),
        );
    }

    fn person(id: &str) -> Person {
        Person { relation: Relation::Friend, ..Person::new(key(id), id) }
    }

    fn section_of<'a>(hits: &'a [Hit], title: &str) -> Option<&'a str> {
        let mut current = None;
        for hit in hits {
            if let Some(section) = hit.section {
                current = Some(section);
            }
            if hit.title == title {
                return current;
            }
        }
        None
    }

    #[test]
    fn an_unjoined_telegram_chat_is_listed_under_channels_and_groups() {
        let telegram = |id: &str, kind, title: &str, joined: bool| {
            let mut row = Conversation::new(Key { network: Network::Telegram, account: "7001".into(), id: id.into() }, kind, title);
            row.joined = joined;
            Rc::new(row)
        };
        let mut discord = Conversation::new(Key { network: Network::Discord, account: "me".into(), id: "general".into() }, ConversationKind::Channel, "Notes lounge");
        discord.joined = false;
        let rows = vec![
            telegram("c1", ConversationKind::Channel, "Notes desk", false),
            telegram("c2", ConversationKind::Group, "Notes trail", false),
            telegram("c3", ConversationKind::Channel, "Notes crew", true),
            Rc::new(discord),
        ];
        let found = hits("notes", &rows, &[], &[], &[], false, 100);
        assert_eq!(section_of(&found, "Notes desk"), Some("Channels and groups"));
        assert_eq!(section_of(&found, "Notes trail"), Some("Channels and groups"));
        assert_eq!(section_of(&found, "Notes crew"), Some("Conversations"));
        assert_eq!(section_of(&found, "Notes lounge"), Some("Conversations"));
    }

    #[test]
    fn people_filter_searches_cached_names_and_only_telegram_keeps_the_prefix() {
        let mut robin = person("robin");
        robin.name = "Robin Vale".into();
        robin.handle = "@forest_wren".into();
        for query in ["@rob", "discord @rob", "slack @rob", "teams @rob"] {
            assert_eq!(people_query(query).1, "rob");
        }
        assert_eq!(people_query("telegram @forest_wren"), (Some(Network::Telegram), "@forest_wren"));
        let found = hits("@rob", &[], &[], &[robin], &[], false, 100);
        assert_eq!(titles(&found), ["[People] Robin Vale"]);
        assert!(!found[0].matched.is_empty());
    }

    #[test]
    fn usernames_find_people_and_their_existing_direct_conversations() {
        let mut user = person("7002");
        user.key.network = Network::Telegram;
        user.name = "Robin Vale".into();
        user.handle = "@forest_wren".into();
        let mut dm = Conversation::new(Key { id: "u7002".into(), ..user.key.clone() }, ConversationKind::Direct, "Robin Vale");
        dm.peer = Some(user.key.id.clone());
        for query in ["@FOREST_wren", "forest_wren", "telegram @forest_wren"] {
            let found = hits(query, &[], &[], &[user.clone()], &[], false, 100);
            assert_eq!(found.len(), 1);
            assert!(matches!(found[0].target, Target::Person(_)));
            assert!(found[0].matched.is_empty());
            let found = hits(query, &[Rc::new(dm.clone())], &[], &[user.clone()], &[], false, 100);
            assert_eq!(found.len(), 1);
            assert!(matches!(found[0].target, Target::Conversation(_)));
            assert!(found[0].matched.is_empty());
        }
    }

    #[test]
    fn a_text_channel_reads_with_a_hash_a_voice_channel_with_its_glyph_and_the_rest_plain() {
        use ConversationKind::{Channel, Direct, Voice};
        let on = |network: Network, id: &str, kind: ConversationKind| {
            Target::Conversation(Rc::new(Conversation::new(Key { network, account: "me".into(), id: id.into() }, kind, id)))
        };
        assert_eq!(prefix(&on(Network::Discord, "general", Channel)), (true, false));
        assert_eq!(prefix(&on(Network::Discord, "lounge", Voice)), (false, true));
        assert_eq!(prefix(&on(Network::Discord, "ada", Direct)), (false, false));
        assert_eq!(prefix(&on(Network::Telegram, "chat", Channel)), (false, false));
        assert_eq!(prefix(&on(Network::Teams, "chat", Channel)), (false, false));
        assert_eq!(prefix(&Target::Person(Box::new(person("bea")))), (false, false));
    }

    #[test]
    fn nothing_typed_lists_who_needs_me_mentions_first_then_where_i_was() {
        use ConversationKind::{Channel, Direct};
        let with = |c: Rc<Conversation>, unread, mentions| {
            let mut c = (*c).clone();
            (c.unread, c.mentions) = (unread, mentions);
            Rc::new(c)
        };
        let rows = vec![with(row("ines", Direct, 50), 2, 0), with(row("general", Channel, 40), 3, 1), row("old", Channel, 10), with(row("muted", Direct, 90), 2, 0)];
        let muted = {
            let mut m = (*rows[3]).clone();
            m.muted = true;
            Rc::new(m)
        };
        let rows = vec![rows[0].clone(), rows[1].clone(), rows[2].clone(), muted];
        let recent = vec![row("before", Channel, 0), row("ines", Direct, 0), row("older", Channel, 0)];
        let got = waiting_and_recent(&rows, &recent, None);
        assert_eq!(titles(&got), ["[Needs you] general", "ines", "[Recent] before", "older"]);
        assert_eq!(got[2].trailing, Some("Previous"));
    }

    #[test]
    fn typed_letters_group_conversations_people_and_spaces_and_end_with_search() {
        use ConversationKind::{Channel, Direct};
        let mut desmond = (*row("Desmond", Direct, 10)).clone();
        desmond.peer = Some("desmond".into());
        let rows = vec![row("design", Channel, 10), row("redesign", Channel, 10), Rc::new(desmond), row("general", Channel, 99)];
        let space = Space { key: key("s"), name: "Design Guild".into(), icon: None, position: 0, attention: 0, unread: false, folder: None, muted: false, hide_muted: false, can_create_channels: false, can_create_invites: false, opt_in_channels: false, rights: protocol::SpaceRights::default(), can_manage_webhooks: false, can_manage_guild: false, can_manage_expressions: false };
        let people = vec![person("desmond"), person("Desiree")];
        // Long after anything was said, so recency lifts nothing.
        let found = hits("des", &rows, std::slice::from_ref(&space), &people, &[], true, 10_000_000);
        // Desmond is a DM, so he is listed once, as the DM.
        assert_eq!(titles(&found), ["[Conversations] Desmond", "design", "redesign", "[People] Desiree", "[Spaces] Design Guild", "Search messages for “des”"]);
        // `#` leaves out people and Spaces; `@` leaves out channels.
        assert_eq!(titles(&hits("#des", &rows, std::slice::from_ref(&space), &people, &[], false, 100)), ["[Conversations] design", "redesign"]);
        assert_eq!(titles(&hits("@des", &rows, &[space], &people, &[], false, 100)), ["[Conversations] Desmond", "[People] Desiree"]);
        // A network named first narrows to it.
        assert_eq!(narrowed("slack mara"), (Some(Network::Slack), "mara"));
        assert!(hits("telegram des", &rows, &[], &people, &[], false, 100).is_empty());
    }

    #[test]
    fn later_answers_go_in_below_the_selected_row_never_above_it() {
        use ConversationKind::Channel;
        let rows = vec![row("design", Channel, 10), row("redesign", Channel, 10)];
        let first = hits("des", &rows, &[], &[], &[Network::Slack], false, 100);
        assert_eq!(titles(&first), ["[Conversations] design", "redesign", "[People] Asking Slack…"]);
        // The user moved to `redesign`; the network then finds a better person.
        let later = hits("des", &rows, &[], &[person("Des")], &[], false, 100);
        assert_eq!(titles(&later)[0], "[People] Des");
        let settled = settle(&first, 1, later);
        assert_eq!(titles(&settled), ["[Conversations] design", "redesign", "[People] Des"]);
    }

    #[test]
    fn a_row_says_where_it_is_so_two_channels_of_one_name_differ() {
        let mut moss = (*row("general", ConversationKind::Channel, 10)).clone();
        (moss.space_title, moss.group_title) = ("Moss & Lichen".into(), "Trail".into());
        assert_eq!(context(&moss), "Moss & Lichen › Trail");
        let mut slack = (*row("mara", ConversationKind::Direct, 0)).clone();
        slack.key.network = Network::Slack;
        slack.space_title = "Harbor Labs".into();
        assert_eq!(context(&slack), "Harbor Labs · Direct message");
        assert_eq!(context(&row("ines", ConversationKind::Direct, 0)), "Direct message");
    }

    #[test]
    fn a_group_or_meeting_is_named_for_what_it_is_not_a_direct_message() {
        let mut group = (*row("fernhill", ConversationKind::Group, 0)).clone();
        group.key.network = Network::Telegram;
        assert_eq!(context(&group), "Group");
        let mut teams = group.clone();
        (teams.key.network, teams.space_title) = (Network::Teams, "Northwind".into());
        assert_eq!(context(&teams), "Northwind · Group");
        teams.meeting = true;
        assert_eq!(context(&teams), "Northwind · Meeting");
        let mut channel = (*row("news", ConversationKind::Channel, 0)).clone();
        channel.key.network = Network::Telegram;
        assert_eq!(context(&channel), "Channel");
    }

    #[test]
    fn phone_number_query_offers_text_a_number_for_messages() {
        let accounts = vec![AccountStatus {
            key: AccountKey { network: Network::Messages, account: "phone-ada".into() },
            name: "Ada".into(),
            me: "phone-ada".into(),
            avatar: None,
            link: Link::Connected,
            detail: String::new(),
            attention: 0,
            unread: false,
            reconnecting: false,
            required: String::new(),
            ended_soon_after_sign_in: false,
            presence: protocol::Presence::Unknown,
            status: String::new(),
            status_emoji: String::new(),
            status_until: None,
            can: protocol::Capabilities::default(),
            send_as: Vec::new(),
        }];
        let hit = text_number_hit("@(555) 010-0099", &accounts).expect("text a number hit");
        assert_eq!(hit.title, "Text (555) 010-0099");
        assert!(matches!(hit.target, Target::Person(ref p) if p.key.network == Network::Messages && p.key.id == "(555) 010-0099"));
        assert!(text_number_hit("911", &accounts).is_none());
        assert!(text_number_hit("Grace", &accounts).is_none());
        assert!(text_number_hit("slack (555) 010-0099", &accounts).is_none());

        let people = vec![
            Person::new(Key::new(&accounts[0].key, "participant-grace"), "Grace Ombra"),
            Person::new(Key::new(&accounts[0].key, "participant-alan"), "Alan Ferro"),
        ];
        let group = create_group_hit("Weekend: Grace, Alan, (555) 010-0099", &accounts, &people)
            .expect("group creation hit");
        assert!(group.title.contains("Weekend"));
        assert!(group.context.contains("RCS") && group.context.contains("MMS"));
        match group.target {
            Target::CreateGroup { members, name, .. } => {
                assert_eq!(name.as_deref(), Some("Weekend"));
                assert_eq!(members, ["participant-grace", "participant-alan", "(555) 010-0099"]);
            }
            _ => panic!("expected Target::CreateGroup"),
        }
    }

    #[test]
    fn a_messages_group_needs_two_people_and_says_beforehand_how_it_will_be_sent() {
        assert_eq!(
            (group_minimum(Network::Messages), group_minimum(Network::Telegram), group_minimum(Network::Discord)),
            (2, 1, 1)
        );
        for transport in [GroupTransport::Rcs, GroupTransport::Mms, GroupTransport::Unknown] {
            let line = messages_group_line(1, transport);
            assert!(line.contains("two") && !line.contains("RCS"), "{line}: one person is not a group yet");
        }
        let rcs = messages_group_line(2, GroupTransport::Rcs);
        let mms = messages_group_line(2, GroupTransport::Mms);
        let unsaid = messages_group_line(3, GroupTransport::Unknown);
        assert!(rcs.contains("RCS") && !rcs.contains("MMS"), "{rcs}");
        assert!(mms.contains("MMS") && !mms.contains("RCS chat"), "{mms}");
        assert!(unsaid.contains("RCS") && unsaid.contains("MMS") && unsaid.contains("picks"), "{unsaid}");

        // The words come from one ask, for a Messages group of enough people only.
        let account = AccountKey { network: Network::Messages, account: "phone-ada".into() };
        let on = |network: Network, id: &str| Person::new(Key { network, account: account.account.clone(), id: id.into() }, id);
        assert!(group_transport_ask(&[]).is_none());
        assert!(group_transport_ask(&[on(Network::Messages, "participant-grace")]).is_none(), "one person is not a group yet");
        let asked = group_transport_ask(&[on(Network::Messages, "participant-grace"), on(Network::Messages, "participant-linnea")]).expect("the ask");
        assert_eq!(asked, Request::GroupTransport { account: account.clone(), members: vec!["participant-grace".into(), "participant-linnea".into()] });
        assert!(group_transport_ask(&[on(Network::Telegram, "u1"), on(Network::Telegram, "u2")]).is_none(), "other networks have no such line");
    }

    #[test]
    fn chatds_answer_is_kept_only_by_the_sheet_and_the_people_it_was_asked_for() {
        let account = AccountKey { network: Network::Messages, account: "phone-ada".into() };
        let on = |id: &str| Person::new(Key { network: Network::Messages, account: account.account.clone(), id: id.into() }, id);
        let grace_alan = [on("participant-grace"), on("participant-alan")];
        let linnea_mara = [on("participant-linnea"), on("participant-mara")];
        let mut asks = TransportAsks::default();

        // The first sheet asks about Grace and Alan, and chatd is slow to answer.
        let slow = asks.ask(&grace_alan).expect("the first sheet's ask");
        // The sheet is closed and opened again, and two other people are picked. The count went
        // on while no sheet was open, so this ask does not carry the first one's number.
        let quick = asks.ask(&linnea_mara).expect("the second sheet's ask");
        assert_ne!(quick.number, slow.number, "a reopened sheet must not reuse an earlier ask's number");

        // chatd's answer to the first sheet arrives now, with Linnea and Mara on show: it is
        // dropped, and cannot say their group is MMS. The answer to their own ask is kept.
        assert_eq!(asks.answered(&slow, &linnea_mara, GroupTransport::Mms), None, "an answer about Grace and Alan labelled a group of Linnea and Mara");
        assert_eq!(asks.answered(&quick, &linnea_mara, GroupTransport::Rcs), Some(GroupTransport::Rcs));

        // In one sheet too: a pick after an ask makes its answer late.
        let three = [on("participant-linnea"), on("participant-mara"), on("participant-noor")];
        let wider = asks.ask(&three).expect("the ask for three");
        assert_eq!(asks.answered(&quick, &three, GroupTransport::Rcs), None, "an ask from before the third was picked is not the newest");
        assert_eq!(asks.answered(&wider, &three, GroupTransport::Unknown), Some(GroupTransport::Unknown));

        // The same people picked again in the sheet opened later are a new ask: the answer to the
        // sheet before is not theirs, even though it names the same people.
        let again = asks.ask(&grace_alan).expect("Grace and Alan, picked again");
        assert_eq!(asks.answered(&slow, &grace_alan, GroupTransport::Mms), None, "the first sheet's answer came for the second");
        assert_eq!(asks.answered(&again, &grace_alan, GroupTransport::Mms), Some(GroupTransport::Mms));

        // A sheet opened again has asked nothing yet, so the count is still the closed sheet's:
        // only who was asked for tells that the answer is not this sheet's.
        let mut asks = TransportAsks::default();
        let slow = asks.ask(&grace_alan).expect("the ask");
        assert_eq!(asks.answered(&slow, &[], GroupTransport::Mms), None, "nothing is picked in the sheet on show");
        assert_eq!(asks.answered(&slow, &[on("participant-grace")], GroupTransport::Mms), None, "one of the two asked for is not both");
        // One person is nothing to ask about, and still moves past the closed sheet's ask.
        assert!(asks.ask(&[on("participant-grace")]).is_none(), "one person is not a group yet");
        assert_eq!(asks.answered(&slow, &[on("participant-grace")], GroupTransport::Mms), None, "the closed sheet's ask is no longer the newest");
    }

    #[test]
    fn a_contact_you_text_is_picked_for_a_new_group_from_the_row_of_that_chat() {
        let account = AccountKey { network: Network::Messages, account: "phone-ada".into() };
        let mut chat = Conversation::new(Key::new(&account, "phone-grace"), ConversationKind::Direct, "Grace Ombra");
        assert!(group_candidate(&Target::Conversation(Rc::new(chat.clone()))).is_none(), "a chat with no peer names nobody");
        chat.peer = Some("participant-grace".into());
        let who = group_candidate(&Target::Conversation(Rc::new(chat.clone()))).expect("Grace is picked from her chat");
        assert_eq!(who.key, Key::new(&account, "participant-grace"));
        assert_eq!(who.name, "Grace Ombra");
        // Not from a chat that cannot be replied to, a group, or another network's chat.
        let mut quiet = chat.clone();
        quiet.read_only = true;
        assert!(group_candidate(&Target::Conversation(Rc::new(quiet))).is_none());
        let mut club = chat.clone();
        club.kind = ConversationKind::Group;
        assert!(group_candidate(&Target::Conversation(Rc::new(club))).is_none(), "a group is nobody to text");
        let other = Conversation::new(Key { network: Network::Telegram, account: "7001".into(), id: "u2".into() }, ConversationKind::Direct, "Mara");
        assert!(group_candidate(&Target::Conversation(Rc::new(other))).is_none(), "other networks pick a person, not a chat");
        // A person's own row still offers that person.
        let linnea = Person::new(Key::new(&account, "participant-linnea"), "Linnea Sol");
        assert_eq!(group_candidate(&Target::Person(Box::new(linnea.clone()))), Some(linnea));
        assert!(group_candidate(&Target::Search("abc".into())).is_none());
    }

    #[test]
    fn chatds_answer_to_a_started_group_opens_its_row_or_says_why_not() {
        let group = Conversation::new(key("phone-group-2"), ConversationKind::Group, "Weekend trip");
        let made = Ok(Response::Conversation { conversation: group.clone() });
        assert_eq!(group_started(made), Ok((group.key.clone(), "Weekend trip".to_owned())));
        let words = "A group conversation needs at least two people.";
        let refused = Ok(Response::Error { code: protocol::ErrorCode::Refused, detail: words.to_owned() });
        assert_eq!(group_started(refused).unwrap_err(), words);
        assert_eq!(group_started(Ok(Response::Ok)).unwrap_err(), crate::client::OTHER_ANSWER);
        let down = group_started(Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))).unwrap_err();
        assert!(down.contains("background service") && !down.contains("os error"), "{down}");
    }

    #[test]
    fn a_command_is_found_by_the_words_of_its_name() {
        let commands = || {
            vec![
                ("conversation-mute", "Mute Yusuf Demirci…".to_owned()),
                ("mark-unread", "Mark as unread".to_owned()),
                ("mark-all-read", "Mark all read".to_owned()),
                ("theme-nord", "Theme: Nord".to_owned()),
                ("bigger-text", "Bigger text".to_owned()),
            ]
        };
        let found = |query: &str| command_rows(query, commands(), COMMAND_SCORE, COMMANDS).into_iter().map(|(_, hit)| hit).collect::<Vec<_>>();
        assert_eq!(titles(&found("mute")), ["[Commands] Mute Yusuf Demirci…"]);
        assert_eq!(titles(&found("mark")), ["[Commands] Mark as unread", "Mark all read"]);
        assert_eq!(titles(&found("nord")), ["[Commands] Theme: Nord"]);
        assert_eq!(titles(&found("text big")), ["[Commands] Bigger text"]);
        assert_eq!(found("text big")[0].matched, vec![0..3, 7..11]);
        // Letters inside a word, or merely in order, are a person's name being typed.
        assert!(found("ead").is_empty() && found("mrk").is_empty());
    }

    #[test]
    fn commands_come_after_places_unless_one_is_named_better() {
        let place = |title: &str| Hit { title: title.into(), context: String::new(), matched: Vec::new(), target: Target::Space(Key::new(&AccountKey { network: Network::Discord, account: "1".into() }, title)), section: None, trailing: None };
        let search = || Hit { title: "Search messages".into(), context: String::new(), matched: Vec::new(), target: Target::Search("mark".into()), section: None, trailing: None };
        let commands = || command_rows("mark", vec![("mark-all-read", "Mark all read".to_owned())], COMMAND_SCORE, COMMANDS);
        assert_eq!(titles(&with_commands("mark", vec![place("Marketing"), search()], commands())), ["Marketing", "[Commands] Mark all read", "Search messages"]);
        assert_eq!(titles(&with_commands("mark", vec![place("Denmark"), search()], commands())), ["[Commands] Mark all read", "Denmark", "Search messages"]);
        assert_eq!(titles(&with_commands("mark", vec![search()], commands())), ["[Commands] Mark all read", "Search messages"]);
        assert_eq!(titles(&with_commands("mark", vec![place("Marketing")], Vec::new())), ["Marketing"]);
    }

    #[test]
    fn a_menu_title_reads_as_a_sentence() {
        assert_eq!(sentence("Next Unread"), "Next unread");
        assert_eq!(sentence("Check for Updates…"), "Check for updates…");
        assert_eq!(sentence("About tinyclient"), "About tinyclient");
    }
}
