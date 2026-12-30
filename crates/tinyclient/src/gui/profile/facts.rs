//! What a profile, a conversation's details and a Space's details show, decided from the data
//! alone, so it can be tested without a window. A section exists only with a value: nothing
//! here ever yields a label without one.

use crate::gui::time;
use protocol::{
    Activity, ActivityKind, CallSupport, Contact, ContactKind, Conversation, ConversationInfo, ConversationKind, Mark,
    Network, Person, Presence, Profile, Relation, Warning,
};

/// Role chips before "+n".
pub const ROLES_SHOWN: usize = 6;
/// Shared Spaces named before "n more".
pub const SPACES_SHOWN: usize = 5;
/// Rows in Right now.
pub const RIGHT_NOW: usize = 3;
/// A group DM lists its members inline up to this many; past it, one row opens the list.
pub const INLINE_MEMBERS: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Card,
    Pane,
}

/// Where the person is seen from: what the shell knows that the profile does not.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Seen {
    /// The account can ring members even when no direct is cached.
    pub native_calls: bool,
    /// The open conversation is the one with them.
    pub in_their_dm: bool,
    /// Their direct conversation, when one is held: how it calls and whether it is muted.
    pub direct: Option<(CallSupport, bool)>,
    /// Their network is connected. Off: what shows is the cache.
    pub online: bool,
    /// The account supports closing a direct conversation (`Request::CloseDirect`).
    pub close_direct: bool,
    /// The account supports blocking and unblocking people (`Capabilities::blocks`).
    pub can_block: bool,
    /// The account supports setting a private nickname on a friend (`Capabilities::friend_nickname`).
    pub can_friend_nickname: bool,
    /// What this account may do to them as a member of the Space they are seen in
    /// (`Request::Moderate`). `None` outside a Space, and for ourselves.
    pub moderate: Option<protocol::SpaceRights>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Native,
    /// The official app carries it: the button's words.
    Handoff(String),
    /// The person's privacy settings restrict calls from this account.
    Restricted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actions {
    pub message: bool,
    pub call: Option<Call>,
    /// A friend request waits: Accept and Ignore replace Message and Call.
    pub request: bool,
    /// The DM pane's Notifications switch, which carries mute there.
    pub notifications: bool,
    /// The "…" button. The card has none.
    pub more: bool,
}

pub fn handoff_words(network: Network) -> String {
    match network {
        Network::Slack => "Huddle in Slack".to_owned(),
        Network::Telegram => "Open chat in Telegram".to_owned(),
        other => format!("Call in {}", other.label()),
    }
}

/// What the Call button says. Beside Message a hand-off is one word and its arrow (the full
/// words in its tooltip), so Message, Call and "…" fit the 268 row.
pub fn call_label(call: &Call, network: Network, beside_message: bool) -> String {
    match (call, beside_message) {
        (Call::Native, _) => "Call".to_owned(),
        (Call::Restricted, _) => "Call".to_owned(),
        (Call::Handoff(words), false) => words.clone(),
        (Call::Handoff(_), true) if network == Network::Slack => "Huddle".to_owned(),
        (Call::Handoff(_), true) if network == Network::Telegram => "Telegram".to_owned(),
        (Call::Handoff(_), true) => "Call".to_owned(),
    }
}

/// The buttons under a person's head, in the design's order.
///
/// One place per action: in their DM the conversation header carries Call (its pill is drawn
/// from the same `CallSupport`), so the pane and the card leave it out there.
pub fn actions(person: &Person, seen: &Seen, surface: Surface) -> Actions {
    let network = person.key.network;
    let request = person.relation == Relation::Incoming && network == Network::Discord;
    let gone = person.mark == Some(Mark::Deactivated);
    let call = match (request || person.bot || gone || seen.in_their_dm, seen.direct.map(|(call, _)| call)) {
        (true, _) => None,
        (false, Some(CallSupport::Native)) => Some(Call::Native),
        (false, Some(CallSupport::Handoff)) => Some(Call::Handoff(handoff_words(network))),
        (false, Some(CallSupport::Restricted)) => Some(Call::Restricted),
        (false, Some(CallSupport::None)) => None,
        // No direct conversation held yet: Discord rings from here; a Telegram person's call
        // opens in Telegram's own app, as their DM's does.
        (false, None) => match network {
            Network::Discord => Some(Call::Native),
            Network::Tiny if seen.native_calls => Some(Call::Native),
            Network::Telegram if person.mark != Some(Mark::Verified) => Some(Call::Handoff(handoff_words(network))),
            _ => None,
        },
    };
    Actions {
        message: !request && !seen.in_their_dm && !gone,
        call,
        request,
        notifications: surface == Surface::Pane && seen.in_their_dm && seen.direct.is_some(),
        more: surface == Surface::Pane,
    }
}

/// A profile offers a request only to active Discord people without a relationship.
pub fn friendship_action(person: &Person) -> Option<(protocol::RelateAction, &'static str)> {
    if person.key.network != Network::Discord || person.bot || person.mark == Some(Mark::Deactivated) {
        return None;
    }
    match person.relation {
        Relation::None => Some((protocol::RelateAction::Add, "Add friend")),
        Relation::Outgoing => Some((protocol::RelateAction::Cancel, "Cancel request")),
        _ => None,
    }
}

/// The one heads-up line, by severity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadsUp {
    /// The network is unreachable: what shows is what this Mac holds. Outranks the rest.
    Offline,
    Flagged(Warning),
    Blocked,
    Away { until: Option<i64>, note: String },
    NotFriends,
}

pub fn heads_up(person: &Person, profile: Option<&Profile>, online: bool) -> Option<HeadsUp> {
    if !online {
        return Some(HeadsUp::Offline);
    }
    let marked = match person.mark {
        Some(Mark::Scam) => Some(Warning::Scam),
        Some(Mark::Fake) => Some(Warning::Fake),
        _ => None,
    };
    if let Some(warning) = profile.and_then(|profile| profile.warning).or(marked) {
        return Some(HeadsUp::Flagged(warning));
    }
    if person.relation == Relation::Blocked {
        return Some(HeadsUp::Blocked);
    }
    if let Some(profile) = profile.filter(|profile| !profile.away.is_empty() || profile.away_until.is_some()) {
        return Some(HeadsUp::Away { until: profile.away_until, note: profile.away.clone() });
    }
    // Discord is the network where a stranger's message can go unseen in requests.
    let stranger = person.key.network == Network::Discord && person.relation == Relation::None && !person.bot;
    stranger.then_some(HeadsUp::NotFriends)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Danger,
    Warning,
    Soft,
}

/// The heads-up's glyph, colour, words and second line.
pub struct HeadsUpWords {
    pub glyph: &'static str,
    pub tone: Tone,
    pub line: String,
    pub note: Option<String>,
}

// CONTRACT: the design's `shield-alert`, `ban` and `plane` glyphs are not in the shell's asset
// list (`gui/assets.rs`, slice A); the nearest ones stand in.
pub fn heads_up_words(heads_up: &HeadsUp, name: &str, network: Network, now: i64) -> HeadsUpWords {
    let net = network.label();
    match heads_up {
        HeadsUp::Offline => HeadsUpWords {
            glyph: "icons/wifi-off.svg",
            tone: Tone::Warning,
            line: crate::host::offline(net),
            note: None,
        },
        HeadsUp::Flagged(warning) => {
            let (line, note) = match warning {
                Warning::Scam => (format!("{net} flags this account as a scam."), "Never send codes or money."),
                Warning::Fake => (format!("{net} flags this account as fake."), "It may be pretending to be someone else."),
                Warning::Spam => (format!("{net} flags this account for spam."), "Never send codes or money."),
            };
            HeadsUpWords { glyph: "icons/triangle-alert.svg", tone: Tone::Danger, line, note: Some(note.to_owned()) }
        }
        HeadsUp::Blocked => {
            HeadsUpWords { glyph: "icons/circle-alert.svg", tone: Tone::Danger, line: format!("You blocked {name}"), note: None }
        }
        HeadsUp::Away { until, note } => HeadsUpWords {
            glyph: "icons/clock.svg",
            tone: Tone::Warning,
            line: match until {
                Some(until) if time::same_day(now, *until) => format!("Out of office until {}", time::clock(*until)),
                Some(until) => format!("Out of office until {}", short_day(*until)),
                None => "Out of office".to_owned(),
            },
            note: (!note.is_empty()).then(|| note.clone()),
        },
        HeadsUp::NotFriends => HeadsUpWords {
            glyph: "icons/info.svg",
            tone: Tone::Soft,
            line: "Not friends · they may not see your message".to_owned(),
            note: None,
        },
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `Mon, Oct 19`: a day ahead, in the short form the heads-up uses.
pub fn short_day(unix: i64) -> String {
    let day = time::local(unix);
    format!("{}, {} {}", WEEKDAYS[day.weekday % 7], MONTHS[day.month % 12], day.day)
}

/// Today, tomorrow and yesterday in words; else the divider's words.
fn day_words(now: i64, unix: i64) -> String {
    if time::same_day(now + 86_400, unix) {
        return "tomorrow".to_owned();
    }
    match time::day(now, unix).as_str() {
        "Today" => "today".to_owned(),
        "Yesterday" => "yesterday".to_owned(),
        other => other.to_owned(),
    }
}

/// `Dec 2017`, from the formatter's `Dec 21, 2017`.
pub fn month_year(unix: i64) -> String {
    let date = time::date(unix);
    match (date.split_whitespace().next(), date.rsplit(' ').next()) {
        (Some(month), Some(year)) => format!("{month} {year}"),
        _ => date,
    }
}

/// `12,408`
pub fn thousands(count: u32) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The line under the name: handle and pronouns; Teams, which has no handle, its title.
pub fn handle_line(person: &Person, profile: Option<&Profile>) -> String {
    let handle = person.handle.trim_start_matches('@');
    let pronouns = profile.map_or("", |profile| profile.pronouns.as_str());
    if person.key.network == Network::Teams || handle.is_empty() {
        let title = profile.map(|profile| profile.title.as_str()).filter(|title| !title.is_empty()).unwrap_or(&person.title);
        if person.key.network == Network::Teams {
            return match (title, pronouns) {
                ("", "") => String::new(),
                (t, "") => t.to_owned(),
                ("", p) => p.to_owned(),
                (t, p) => format!("{t} · {p}"),
            };
        }
        return pronouns.to_owned();
    }
    match pronouns {
        "" => format!("@{handle}"),
        pronouns => format!("@{handle} · {pronouns}"),
    }
}

/// The presence line: glyph shape, the word, what they say, until when.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PresenceLine {
    /// The presence drawn as a glyph; `None` draws words only.
    pub glyph: Option<Presence>,
    pub word: String,
    pub status: String,
    pub until: String,
}

impl PresenceLine {
    pub fn is_empty(&self) -> bool {
        self.word.is_empty() && self.status.is_empty()
    }
}

/// `presence` and `status` are what is known now (the hub's, else the row's). A call takes the
/// place of the word while it lasts.
pub fn presence_line(
    person: &Person,
    profile: Option<&Profile>,
    presence: Presence,
    status: &str,
    in_call: bool,
    now: i64,
) -> PresenceLine {
    let network = person.key.network;
    let emoji = person.emoji.trim();
    let status = match (emoji.is_empty(), status.trim().is_empty()) {
        (true, _) => status.trim().to_owned(),
        (false, true) => emoji.to_owned(),
        (false, false) => format!("{emoji} {}", status.trim()),
    };
    let until = match profile.and_then(|profile| profile.status_until).filter(|_| !status.is_empty()) {
        Some(until) if time::same_day(now, until) => format!("until {}", time::clock(until)),
        Some(until) => format!("until {}", day_words(now, until)),
        None => String::new(),
    };
    if person.bot {
        // An app has no presence of its own: only a status it set.
        return PresenceLine { glyph: None, word: String::new(), status, until };
    }
    if in_call {
        return PresenceLine { glyph: Some(Presence::Online), word: "In a call".to_owned(), status, until };
    }
    let last_seen = profile.and_then(|profile| profile.last_seen).filter(|_| !presence.is_around());
    if let Some(seen) = last_seen {
        // One last seen: the exact time wins over Telegram's rough words, which then go.
        let status = if rough_last_seen(&status) { String::new() } else { status };
        let word = match day_words(now, seen).as_str() {
            "today" | "yesterday" => format!("Last seen {} at {}", day_words(now, seen), time::clock(seen)),
            day => format!("Last seen {day}"),
        };
        return PresenceLine { glyph: Some(Presence::Offline), word, status, until };
    }
    let word = crate::gui::people::presence::word(presence, network).to_owned();
    PresenceLine { glyph: (presence != Presence::Unknown).then_some(presence), word, status, until }
}

/// Telegram's own rough words for someone who hides their last seen ("last seen recently").
pub fn rough_last_seen(status: &str) -> bool {
    status.trim().to_lowercase().starts_with("last seen")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// Slack, Teams.
    Work { title: String, department: String },
    /// Discord, a Telegram group: who they are in the Space it was opened from.
    Place { nickname: String, place: String, roles: Vec<String>, more: usize },
}

/// `place` is the Space's name when the profile was asked from one; without it there is no
/// nickname or role to show.
pub fn role(person: &Person, profile: &Profile, place: Option<&str>) -> Option<Role> {
    let title = if profile.title.is_empty() { person.title.clone() } else { profile.title.clone() };
    if !title.is_empty() || !profile.department.is_empty() {
        return Some(Role::Work { title, department: profile.department.clone() });
    }
    let place = place.filter(|place| !place.is_empty())?;
    if profile.nickname.is_empty() && profile.roles.is_empty() {
        return None;
    }
    let shown = profile.roles.len().min(ROLES_SHOWN);
    Some(Role::Place {
        nickname: profile.nickname.clone(),
        place: place.to_owned(),
        roles: profile.roles[..shown].to_vec(),
        more: profile.roles.len() - shown,
    })
}

/// `+44 •••• ••42`: the country code and the last two digits; every other digit a dot.
pub fn mask(phone: &str) -> String {
    let code = if phone.starts_with('+') {
        match phone.find(char::is_whitespace) {
            Some(space) if space <= 5 => space,
            _ => 0,
        }
    } else {
        0
    };
    let digits = phone.char_indices().filter(|(ix, ch)| *ix >= code && ch.is_ascii_digit()).count();
    let mut seen = 0;
    phone
        .char_indices()
        .map(|(ix, ch)| {
            if !ch.is_ascii_digit() || ix < code {
                return ch;
            }
            seen += 1;
            if seen + 2 > digits {
                ch
            } else {
                '•'
            }
        })
        .collect()
}

/// `t•••@•••.com`: keeps the first character of the local part and the top-level suffix,
/// masking the rest so an email address stays unreadable on stream.
pub fn mask_email(email: &str) -> String {
    let trimmed = email.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return "••••••".to_owned();
    };
    let head = local.chars().next().map(|ch| ch.to_string()).unwrap_or_default();
    let domain_masked = match domain.rsplit_once('.') {
        Some((_, tld)) if !tld.is_empty() && tld.len() <= 8 => format!("•••.{tld}"),
        _ => "••••••".to_owned(),
    };
    format!("{head}•••@{domain_masked}")
}

/// The Contact section's lines. Never on Discord, which shares neither.
pub fn contacts(person: &Person, profile: &Profile) -> Vec<Contact> {
    if person.key.network == Network::Discord || person.bot {
        return Vec::new();
    }
    profile.contacts.iter().filter(|contact| !contact.value.trim().is_empty()).cloned().collect()
}

/// What a contact line reads: masked phones until Show.
pub fn contact_words(contact: &Contact, shown: bool) -> String {
    contact_words_for(contact, shown, false)
}

/// What a contact line reads, respecting Streamer mode (where phones and emails stay masked
/// even if Show was previously clicked).
pub fn contact_words_for(contact: &Contact, shown: bool, streamer: bool) -> String {
    if streamer {
        return match contact.kind {
            ContactKind::Email => mask_email(&contact.value),
            ContactKind::Phone => mask(&contact.value),
            ContactKind::Other if contact.masked => mask(&contact.value),
            ContactKind::Other => contact.value.clone(),
        };
    }
    let masked = contact.kind == ContactKind::Phone || contact.masked;
    if masked && !shown {
        mask(&contact.value)
    } else {
        contact.value.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InCommon {
    pub names: Vec<String>,
    /// Beyond the names listed.
    pub more: u32,
    /// "4 groups in common": the network counted but named none.
    pub words: String,
}

pub fn place_word(network: Network, count: u32) -> &'static str {
    match (network, count) {
        (Network::Discord, 1) => "server",
        (Network::Discord, _) => "servers",
        (Network::Slack, 1) => "workspace",
        (Network::Slack, _) => "workspaces",
        (Network::Teams, 1) => "team",
        (Network::Teams, _) => "teams",
        (Network::Telegram, 1) => "group",
        (Network::Telegram, _) => "groups",
        (Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost, 1) => "group",
        (Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost, _) => "groups",
    }
}

pub fn mutual_friends_words(count: u32) -> String {
    if count == 1 {
        "1 mutual friend".to_owned()
    } else {
        format!("{count} mutual friends")
    }
}

pub fn in_common(network: Network, profile: &Profile) -> Option<InCommon> {
    let listed = profile.mutual_spaces.len() as u32;
    let total = profile.mutual_total.max(listed);
    if total == 0 {
        return None;
    }
    let shown = profile.mutual_spaces.len().min(SPACES_SHOWN);
    Some(InCommon {
        names: profile.mutual_spaces[..shown].to_vec(),
        more: total - shown as u32,
        words: format!("{total} {} in common", place_word(network, total)),
    })
}

/// One fact row: a glyph, words, softer words after, and what a click opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub glyph: &'static str,
    pub words: String,
    pub soft: String,
    pub opens: Option<protocol::Key>,
    /// Validated external URL (e.g. a streaming link) opened via `open_external_link`.
    pub url: Option<String>,
    /// Optional thumbnail artwork (e.g. Spotify album cover) shown on profile cards/panes.
    pub art: Option<protocol::MediaFile>,
}

fn elapsed_words(started: i64, now: i64) -> Option<String> {
    if started <= 0 || now <= started {
        return None;
    }
    let mins = (now - started) / 60;
    if mins < 1 {
        return None;
    }
    if mins >= 60 {
        let hours = mins / 60;
        let rem = mins % 60;
        if rem == 0 {
            Some(format!("{hours} h"))
        } else {
            Some(format!("{hours} h {rem} min"))
        }
    } else {
        Some(format!("{mins} min"))
    }
}

// CONTRACT: `gamepad-2`, `music` and `calendar` are not in the asset list either.
fn activity_fact(activity: &Activity, now: i64) -> Fact {
    let name = activity.name.clone();
    let (glyph, words) = match activity.kind {
        ActivityKind::InVoice => ("icons/volume-2.svg", if name.is_empty() { "In voice".to_owned() } else { format!("In voice · {name}") }),
        ActivityKind::Playing => ("icons/monitor-up.svg", format!("Playing {name}")),
        ActivityKind::Listening => ("icons/headphones.svg", format!("Listening to {name}")),
        ActivityKind::Watching => ("icons/monitor-up.svg", format!("Watching {name}")),
        ActivityKind::Streaming => ("icons/monitor-up.svg", format!("Streaming {name}")),
        ActivityKind::Competing => ("icons/monitor-up.svg", format!("Competing in {name}")),
        ActivityKind::InCall => ("icons/phone.svg", "In a call".to_owned()),
        ActivityKind::InMeeting => ("icons/clock.svg", if name.is_empty() { "In a meeting".to_owned() } else { format!("In a meeting · {name}") }),
        ActivityKind::Presenting => ("icons/monitor-up.svg", "Presenting".to_owned()),
        ActivityKind::Huddle => ("icons/headphones.svg", if name.is_empty() { "In a huddle".to_owned() } else { format!("In a huddle in {name}") }),
    };
    let soft = if !activity.place.is_empty() {
        format!(" · {}", activity.place)
    } else {
        let mut parts = Vec::new();
        let detail = match (activity.details.trim(), activity.state.trim()) {
            ("", "") => String::new(),
            (d, "") => d.to_owned(),
            ("", s) => s.to_owned(),
            (d, s) => format!("{d} · {s}"),
        };
        if !detail.is_empty() {
            parts.push(detail);
        }
        if let Some(elapsed) = activity.started.and_then(|start| elapsed_words(start, now)) {
            parts.push(elapsed);
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" — {}", parts.join(", "))
        }
    };
    let url = (activity.kind == ActivityKind::Streaming && !activity.url.is_empty()).then(|| activity.url.clone());
    Fact {
        glyph,
        words: words.trim().to_owned(),
        soft,
        opens: activity.conversation.clone(),
        url,
        art: activity.art.clone(),
    }
}

/// Right now: what they are doing, and their clock. At most three rows; none for an app.
/// `said` is the presence line already drawn: what it says ("In a meeting") is not said twice.
pub fn right_now(person: &Person, profile: Option<&Profile>, said: &PresenceLine, now: i64, ours: i32) -> Vec<Fact> {
    if person.bot {
        return Vec::new();
    }
    let head = format!("{} {}", said.word, said.status).to_lowercase();
    let mut facts: Vec<Fact> = person
        .activity
        .iter()
        .map(|activity| activity_fact(activity, now))
        .filter(|fact| !head.contains(&fact.words.split(" · ").next().unwrap_or("").to_lowercase()))
        .collect();
    let offset = profile.and_then(|profile| profile.utc_offset).or(person.utc_offset);
    if let Some(offset) = offset.filter(|offset| *offset != ours) {
        let (clock, apart) = crate::gui::people::card::local_time_parts(now, offset, ours);
        facts.push(Fact {
            glyph: "icons/clock.svg",
            words: format!("{clock} local"),
            soft: format!(" · {apart}"),
            opens: None,
            url: None,
            art: None,
        });
    }
    facts.truncate(RIGHT_NOW);
    facts
}

/// The faint line at the foot: since when, on the network, as friends, in the Space.
pub fn foot(person: &Person, profile: &Profile, place: Option<&str>) -> String {
    let network = person.key.network;
    let mut parts = Vec::new();
    if let Some(since) = profile.since {
        parts.push(format!("On {} since {}", network.label(), month_year(since)));
    }
    // "Friends since" only while they are a friend; an app is nobody's.
    if let Some(since) = profile.friends_since.filter(|_| person.relation == Relation::Friend && !person.bot) {
        parts.push(format!("Friends since {}", month_year(since)));
    }
    if let (Some(joined), Some(place)) = (profile.joined, place.filter(|place| !place.is_empty())) {
        parts.push(format!("In {place} since {}", month_year(joined)));
    }
    parts.join(" · ")
}

/// Which sections of the person pane have content, in the fixed order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sections {
    pub right_now: bool,
    pub role: bool,
    pub about: bool,
    pub contact: bool,
    pub in_common: bool,
    pub foot: bool,
}

pub fn sections(person: &Person, profile: &Profile, place: Option<&str>, now: i64, ours: i32) -> Sections {
    Sections {
        right_now: !right_now(person, Some(profile), &PresenceLine::default(), now, ours).is_empty(),
        role: role(person, profile, place).is_some(),
        about: !profile.bio.trim().is_empty() || !profile.note.trim().is_empty(),
        contact: !contacts(person, profile).is_empty(),
        in_common: in_common(person.key.network, profile).is_some()
            || profile.mutual_friends > 0
            || !profile.mutual_people.is_empty(),
        foot: !foot(person, profile, place).is_empty(),
    }
}

/// What the card shows below the actions: one of Role or About, Role first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardBody {
    Role(Role),
    About(String),
}

pub fn card_body(person: &Person, profile: &Profile, place: Option<&str>) -> Option<CardBody> {
    if let Some(role) = role(person, profile, place) {
        return Some(CardBody::Role(role));
    }
    let bio = profile.bio.trim();
    (!bio.is_empty()).then(|| CardBody::About(bio.to_owned()))
}

/// One item of a "…" menu, in the design's order; `Separator` between groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Mute { muted: bool },
    CopyHandle,
    CopyLink,
    /// Slack's own "Copy huddle link": where the official app opens the conversation's huddle.
    CopyHuddleLink,
    CopyId,
    OpenIn,
    CloseDirect,
    Separator,
    FriendNickname,
    RemoveFriend,
    IgnoreUser,
    UnignoreUser,
    Block,
    Unblock,
    Report,
    /// Member moderation in the Space the person is seen in.
    Timeout,
    Kick,
    Ban,
    StartVideoChat,
    Leave,
}

/// Remove friend and Block, where the network (or account capabilities) has them.
pub fn offers(person: &Person) -> (bool, bool) {
    offers_with(person, false)
}

pub fn offers_with(person: &Person, can_block: bool) -> (bool, bool) {
    let remove = person.relation == Relation::Friend && person.key.network == Network::Discord;
    let block = (matches!(person.key.network, Network::Discord | Network::Telegram | Network::Signal) || can_block)
        && person.relation != Relation::Blocked
        && !person.bot;
    (remove, block)
}

fn tidy(mut items: Vec<Item>) -> Vec<Item> {
    // No separator first, last, or twice.
    items.dedup();
    while items.first() == Some(&Item::Separator) {
        items.remove(0);
    }
    while items.last() == Some(&Item::Separator) {
        items.pop();
    }
    items
}

/// A person's "…" menu. `alt` shows Copy ID. `pane`: the menu of the profile pane, whose foot
/// already opens them in the network's app; a row's menu has no foot, so it says it here.
pub fn person_menu(person: &Person, seen: &Seen, alt: bool, pane: bool) -> Vec<Item> {
    let mut items = Vec::new();
    if let Some((_, muted)) = seen.direct.filter(|_| !seen.in_their_dm) {
        items.extend([Item::Mute { muted }, Item::Separator]);
    }
    if !person.handle.trim_start_matches('@').is_empty() {
        items.push(Item::CopyHandle);
    }
    if !person.link.is_empty() {
        items.push(Item::CopyLink);
    }
    if alt {
        items.push(Item::CopyId);
    }
    // "Open in" is the pane's foot: one place, not the menu as well.
    if !pane && !person.link.is_empty() {
        items.push(Item::OpenIn);
    }
    if seen.in_their_dm && seen.direct.is_some() && seen.close_direct {
        items.push(Item::CloseDirect);
    }
    let (remove, block) = offers_with(person, seen.can_block);
    items.push(Item::Separator);
    if person.relation == Relation::Friend && seen.can_friend_nickname && seen.online {
        items.push(Item::FriendNickname);
    }
    if remove {
        items.push(Item::RemoveFriend);
    }
    if person.key.network == Network::Discord && !person.bot && person.relation != Relation::Blocked {
        if person.relation == Relation::Ignored {
            items.push(Item::UnignoreUser);
        } else {
            items.push(Item::IgnoreUser);
        }
    }
    if block {
        items.push(Item::Block);
    } else if person.relation == Relation::Blocked
        && (matches!(person.key.network, Network::Discord | Network::Telegram | Network::Signal) || seen.can_block)
    {
        items.push(Item::Unblock);
    }
    if !person.bot && (block || matches!(person.key.network, Network::Signal | Network::Messages | Network::Teams)) {
        items.push(Item::Report);
    }
    if let Some(may) = seen.moderate.filter(|_| seen.online) {
        items.push(Item::Separator);
        if may.timeout_members && !person.bot {
            items.push(Item::Timeout);
        }
        if may.kick_members {
            items.push(Item::Kick);
        }
        if may.ban_members {
            items.push(Item::Ban);
        }
    }
    tidy(items)
}

/// A conversation whose account serves `CloseDirect` (Discord, Teams chats).
pub fn can_close_direct(conversation: &Conversation, can: &protocol::Capabilities) -> bool {
    can.close_direct
        && (conversation.kind == ConversationKind::Direct
            || (conversation.key.network == Network::Teams && conversation.space.is_none()))
}

/// A conversation whose account serves `ClearHistory` (Telegram, Teams chats, Messages) and is not
/// read-only. A Messages chat that cannot be answered, such as a short code, can still be deleted.
pub fn can_clear_history(conversation: &Conversation, can: &protocol::Capabilities) -> bool {
    can.clear_history
        && (!conversation.read_only || conversation.key.network == Network::Messages)
        && !(conversation.key.network == Network::Teams && conversation.space.is_some())
}

/// A conversation whose account lets the user pin/unpin it on the network (`Request::File`).
pub fn can_pin_on_network(conversation: &Conversation, can: &protocol::Capabilities) -> bool {
    can.pin_chats > 0 && conversation.space.is_none()
}

/// A conversation whose account lets the user archive/unarchive it on the network (`Request::File`).
pub fn can_archive(conversation: &Conversation, can: &protocol::Capabilities) -> bool {
    can.archive
        && (conversation.space.is_none()
            || (conversation.key.network == Network::Slack && conversation.kind == ConversationKind::Channel))
}

/// Archiving a Slack channel closes it for every member, where everywhere else it only files
/// the chat away for this user: the menu says so and asks first.
pub fn archives_for_everyone(conversation: &Conversation) -> bool {
    conversation.key.network == Network::Slack && conversation.kind == ConversationKind::Channel
}

/// The archive item's words on a row's menu.
pub fn archive_label(conversation: &Conversation) -> &'static str {
    match (conversation.archived, archives_for_everyone(conversation)) {
        (true, _) => "Unarchive",
        (false, true) => "Archive for everyone…",
        (false, false) => "Archive",
    }
}

/// A conversation whose account lets the user add/remove it from network folders (`Request::File`).
pub fn can_edit_folders(conversation: &Conversation, can: &protocol::Capabilities) -> bool {
    can.folders_edit && conversation.space.is_none()
}

/// Menu label for the network-side pin action, kept distinct from Inbox Star.
pub fn network_pin_label(conversation: &Conversation) -> String {
    let label = conversation.key.network.label();
    if conversation.pin.is_some() {
        format!("Unpin on {label}")
    } else {
        format!("Pin on {label}")
    }
}

/// Whether "Add people" is offered: a Tiny direct message with a person, or a Tiny group, on a
/// server that has group conversations. Absent, not disabled, everywhere else.
pub fn can_add_people(conversation: &Conversation, can: &protocol::Capabilities) -> bool {
    conversation.key.network == Network::Tiny
        && can.groups > 0
        && match conversation.kind {
            ConversationKind::Group => true,
            ConversationKind::Direct => {
                !conversation.bot && conversation.peer.as_deref().is_some_and(|peer| !peer.is_empty() && peer != conversation.key.account)
            }
            _ => false,
        }
}

/// Whether this account may add people to this group or channel.
pub fn can_add_members(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.add_members
}

/// Whether this account may make and revoke invite links for a Telegram group or channel.
/// Whoever may add members there may export a link: Telegram decides both with `invite_users`.
pub fn can_create_invite(conversation: &Conversation) -> bool {
    conversation.key.network == Network::Telegram && can_add_members(conversation)
}

/// Whether this account may revoke the chat's own invite link, the one its owner made: an admin
/// who deals with the chat's people may. A link this account made, it may always revoke.
pub fn can_revoke_chat_link(conversation: &Conversation) -> bool {
    conversation.key.network == Network::Telegram && conversation.rights.manage_members
}

/// Whether this account may remove a person from this group or channel.
pub fn can_remove_members(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.remove_members
}

/// Whether this account may rename this group or channel.
pub fn can_rename(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.rename
}

/// Whether this account may edit this conversation's topic or description.
pub fn can_edit_topic(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.edit_topic
}

/// Whether this account may change this conversation's picture.
pub fn can_edit_picture(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.edit_picture
}

/// Whether this account may delete this channel (`Request::DeleteChannel`).
pub fn can_delete_channel(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.delete_channel
}

/// Whether this account may ban, unban, or restrict members of this group or channel.
pub fn can_ban_members(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.ban_members
}

/// Whether this account may promote or demote admins in this group or channel.
pub fn can_promote_admins(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.promote_admins
}

/// Whether this account may change group/channel settings (slow mode, defaults, toggles).
pub fn can_manage_settings(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.manage_settings
}

/// Whether this account may view the recent-actions admin log.
pub fn can_view_admin_log(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.view_admin_log
}

/// Whether this account is the owner and may transfer ownership.
pub fn can_transfer_ownership(conversation: &Conversation) -> bool {
    conversation.kind != ConversationKind::Direct && conversation.rights.transfer_owner
}

/// Whether the Details pane should show the "Manage" section at all. Non-admins always get `false`.
pub fn can_manage_conversation(conversation: &Conversation) -> bool {
    can_rename(conversation)
        || can_edit_topic(conversation)
        || can_edit_picture(conversation)
        || can_add_members(conversation)
        || can_manage_settings(conversation)
        || can_view_admin_log(conversation)
        || can_transfer_ownership(conversation)
        || can_delete_channel(conversation)
}

/// Moderation actions offered in a member's menu for this conversation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemberModActions {
    pub remove: bool,
    pub ban: bool,
    pub promote: bool,
    pub transfer: bool,
}

impl MemberModActions {
    pub fn any(self) -> bool {
        self.remove || self.ban || self.promote || self.transfer
    }
}

pub fn member_mod_actions(conversation: &Conversation) -> MemberModActions {
    MemberModActions {
        remove: can_remove_members(conversation),
        ban: can_ban_members(conversation),
        promote: can_promote_admins(conversation),
        transfer: can_transfer_ownership(conversation),
    }
}

/// Confirmation sentence for removing a member; names the person explicitly.
pub fn remove_member_confirm_text(person_name: &str, group_title: &str) -> String {
    format!("Remove {person_name} from {group_title}? Others in the conversation may see this.")
}

/// A group DM, Signal group, Telegram group or channel, or Slack channel: the user can leave it from the pane.
pub fn can_leave(conversation: &Conversation) -> bool {
    // Paired Messages cannot leave a group. The item stays off until it can.
    if conversation.key.network == Network::Messages {
        return false;
    }
    conversation.kind == ConversationKind::Group
        || (matches!(conversation.key.network, Network::Telegram | Network::Slack)
            && matches!(conversation.kind, ConversationKind::Channel | ConversationKind::Announcement))
}

pub fn conversation_menu(conversation: &Conversation, link: Option<&str>, alt: bool) -> Vec<Item> {
    let mut items = Vec::new();
    if conversation.key.network == Network::Telegram
        && matches!(conversation.kind, ConversationKind::Group | ConversationKind::Channel)
        && conversation.rights.manage_call
        && conversation.occupants.as_ref().is_none_or(|o| !o.active())
    {
        items.push(Item::StartVideoChat);
        items.push(Item::Separator);
    }
    if link.is_some() {
        items.push(Item::CopyLink);
        // The foot opens it in the app where it draws one; a Telegram chat has no foot.
        if !foot_opens(conversation.key.network) {
            items.push(Item::OpenIn);
        }
    }
    // A Slack conversation's huddle has an address of its own, which Slack's app opens.
    if huddle_link(conversation).is_some() {
        items.push(Item::CopyHuddleLink);
    }
    if alt {
        items.push(Item::CopyId);
    }
    items.push(Item::Separator);
    if can_leave(conversation) {
        items.push(Item::Leave);
    }
    tidy(items)
}

/// Details' foot carries "Open in" for this network's conversations.
pub fn foot_opens(network: Network) -> bool {
    network != Network::Telegram
}

/// Where Slack's own app opens this conversation's huddle, for "Copy huddle link": a Slack
/// conversation the official app carries the huddle of, in a workspace that is known. Made from
/// the row's ids, so nothing is asked. `None` for every other row.
// CONTRACT: a Slack row's `space` is its workspace's team id, the same one `conversation_link`
// and chatd's hand-off put in the address.
pub fn huddle_link(conversation: &Conversation) -> Option<String> {
    if conversation.key.network != Network::Slack || conversation.call != CallSupport::Handoff {
        return None;
    }
    let team = conversation.space.as_deref()?;
    // A thread's huddle is its channel's.
    let channel = conversation.key.id.split(':').next().unwrap_or_default();
    Some(protocol::link::slack_huddle_link(team, channel))
}

/// Where the network's own app opens this conversation, where that can be said without asking.
// CONTRACT: `Conversation` carries no link of its own; Discord's and Slack's are built from ids,
// Telegram's is `ConversationInfo.link`, Teams has none.
pub fn conversation_link(conversation: &Conversation, info: Option<&ConversationInfo>) -> Option<String> {
    let told = info.map(|info| info.link.clone()).filter(|link| !link.is_empty());
    let id = &conversation.key.id;
    match conversation.key.network {
        Network::Discord => {
            let place = conversation.space.as_deref().unwrap_or("@me");
            Some(format!("https://discord.com/channels/{place}/{id}"))
        }
        Network::Slack => conversation.space.as_ref().map(|team| format!("slack://channel?team={team}&id={id}")),
        Network::Telegram | Network::Teams | Network::Signal => told,
        Network::Messages | Network::Tiny | Network::Mattermost => None,
    }
}

/// The invite links Details lists for a Telegram group or channel: first the chat's own
/// (`ConversationInfo::link`, when it is an invite link), then the ones this account made, and
/// none twice or revoked.
pub fn invite_links(own: &str, made: &[protocol::ChatInviteLink]) -> Vec<String> {
    let mut links: Vec<String> = Vec::new();
    if protocol::link::telegram_invite_hash(own).is_some() {
        links.push(own.to_owned());
    }
    for invite in made {
        if !invite.revoked && !invite.link.is_empty() && !links.contains(&invite.link) {
            links.push(invite.link.clone());
        }
    }
    links
}

/// The links the pane shows once chatd answered about one (`Request::CreateInvite` or
/// `Request::RevokeInvite`): the chat's own link is forgotten when it is the one revoked, a
/// new link joins the ones listed, and a revoked one leaves them.
pub fn link_answered(
    own: &mut String,
    listed: Vec<protocol::ChatInviteLink>,
    answer: &protocol::ChatInviteLink,
) -> Vec<protocol::ChatInviteLink> {
    if answer.revoked && *own == answer.link {
        own.clear();
    }
    let mut listed: Vec<protocol::ChatInviteLink> = listed.into_iter().filter(|known| known.link != answer.link).collect();
    if !answer.revoked {
        listed.push(answer.clone());
    }
    listed
}

/// What a join request's row calls the person: their name, or their id where the network gave none.
pub fn requester(request: &protocol::JoinRequest) -> &str {
    if request.name.is_empty() {
        request.user_id.as_str()
    } else {
        request.name.as_str()
    }
}

/// What Approve or Deny sends for one who asked to join a group: the same request whether the
/// network lists them among its members (Signal) or apart from them (Telegram).
pub fn join_request_answer(conversation: &protocol::Key, user_id: &str, approved: bool) -> protocol::Request {
    protocol::Request::HandleJoinRequest {
        conversation: conversation.clone(),
        user_id: Some(user_id.to_owned()),
        approved,
        link: None,
    }
}

pub fn space_link(space: &protocol::Key) -> Option<String> {
    match space.network {
        Network::Discord => Some(format!("https://discord.com/channels/{}", space.id)),
        Network::Slack => Some(format!("https://app.slack.com/client/{}", space.id)),
        Network::Telegram | Network::Teams | Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost => None,
    }
}

/// A server's boost tier and count as one quiet line ("Level 2 · 14 boosts"), omitted when
/// unboosted so ordinary servers keep a calm header.
pub fn space_boost_line(boost_level: u8, boosts: u32) -> Option<String> {
    if boost_level == 0 && boosts == 0 {
        return None;
    }
    let noun = if boosts == 1 { "boost" } else { "boosts" };
    match (boost_level, boosts) {
        (0, count) => Some(format!("{} {noun}", thousands(count))),
        (level, 0) => Some(format!("Level {level}")),
        (level, count) => Some(format!("Level {level} · {} {noun}", thousands(count))),
    }
}
/// Validates a Slack workspace subdomain or base URL and builds an exact HTTPS workspace settings URL.
/// Only allows `https://` with valid ASCII hostname labels (never arbitrary hosts or non-HTTP schemes).
pub fn slack_workspace_url(domain_or_url: &str, team_id: &str, path: &str) -> String {
    let clean_path = path.trim_start_matches('/');
    let trimmed = domain_or_url.trim().trim_end_matches('/');
    if trimmed.starts_with("https://") {
        if let Some(dest) = protocol::link::Destination::parse(trimmed) {
            if dest.host.ends_with(".slack.com") || dest.host == "slack.com" {
                return if clean_path.is_empty() {
                    trimmed.to_owned()
                } else {
                    format!("{trimmed}/{clean_path}")
                };
            }
        }
    }
    if !trimmed.is_empty()
        && trimmed.len() <= 63
        && trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !trimmed.starts_with('-')
        && !trimmed.ends_with('-')
    {
        return if clean_path.is_empty() {
            format!("https://{trimmed}.slack.com")
        } else {
            format!("https://{trimmed}.slack.com/{clean_path}")
        };
    }
    if clean_path.is_empty() {
        format!("https://app.slack.com/client/{team_id}")
    } else {
        format!("https://app.slack.com/client/{team_id}/{clean_path}")
    }
}

/// Exact Slack workspace settings browser links (label, relative path on the workspace host).
pub const SLACK_WORKSPACE_LINKS: &[(&str, &str)] = &[
    ("Invite people", "admin/invites"),
    ("Members", "admin"),
    ("Workspace settings", "admin/settings"),
    ("Manage apps", "apps/manage"),
    ("Customize emoji", "customize/emoji"),
    ("Analytics", "admin/stats"),
    ("Billing", "admin/billing"),
];

/// What the one confirm asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Block,
    RemoveFriend,
    Leave,
    Archive,
    Timeout,
    Kick,
    Ban,
}

impl Act {
    /// The request a confirmed moderation sends. `now` is Unix seconds.
    pub fn moderation(self, now: i64) -> Option<protocol::ModerateAction> {
        match self {
            Act::Timeout => Some(protocol::ModerateAction::Timeout { until: now + 3600 }),
            Act::Kick => Some(protocol::ModerateAction::Kick),
            Act::Ban => Some(protocol::ModerateAction::Ban { delete_seconds: 0 }),
            _ => None,
        }
    }
}

pub fn confirm_words(act: Act, name: &str, network: Network) -> (String, String, &'static str) {
    let net = network.label();
    match act {
        Act::Block => (
            format!("Block {name} on {net}?"),
            match network {
                Network::Discord => "They won't be able to message you, and their messages in shared servers are hidden. You can unblock them from their profile or Blocked.".to_owned(),
                Network::Teams => "They won't be able to message or call you on Teams. You can unblock them from their profile or Blocked.".to_owned(),
                Network::Tiny => "They won't be able to message or call you, and their messages in channels are hidden. You can unblock them from their profile or Blocked.".to_owned(),
                _ => format!("They won't be able to message or call you on {net}. You can unblock them in {net}."),
            },
            "Block",
        ),
        Act::RemoveFriend => (
            format!("Remove {name} as a friend on {net}?"),
            "You'll stay in the servers you share. They are not told.".to_owned(),
            "Remove friend",
        ),
        Act::Leave => (
            format!("Leave {name} on {net}?"),
            match network {
                Network::Telegram => "You'll stop getting its messages. A public one can be found and joined again. A private one needs someone in it to add you.".to_owned(),
                _ => "You'll stop getting its messages. To come back, someone in it has to add you.".to_owned(),
            },
            "Leave",
        ),
        Act::Archive => (
            format!("Archive {name} for everyone?"),
            format!("This closes the channel for every member of the workspace, not just for you: nobody can post in it until it is unarchived on {net}."),
            "Archive for everyone",
        ),
        Act::Timeout => (
            format!("Time out {name} for 1 hour?"),
            "They can't send messages, react or speak in this server until it ends. The server's audit log records who did this.".to_owned(),
            "Time out",
        ),
        Act::Kick => (
            format!("Kick {name}?"),
            "They are removed from this server and can come back with a new invite. The server's audit log records who did this.".to_owned(),
            "Kick",
        ),
        Act::Ban => (
            format!("Ban {name}?"),
            format!("They are removed from this server and can't come back until the ban is lifted in the server's settings in {net}."),
            "Ban",
        ),
    }
}

/// How the Notifications row is drawn for a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyControl {
    /// On or off: DMs, group DMs, Telegram.
    Switch,
    /// All · Mentions · Nothing: channels on Discord and Slack. Teams is All · Nothing.
    Segmented,
    /// On or off, stored locally on this device (Tiny DMs and groups).
    LocalSwitch,
    /// All · Mentions · Nothing, stored locally on this device (Tiny channels).
    LocalSegmented,
}

pub fn notify_control(conversation: &Conversation) -> NotifyControl {
    let channel = matches!(
        conversation.kind,
        ConversationKind::Channel | ConversationKind::Announcement | ConversationKind::Voice | ConversationKind::Forum
    );
    match conversation.key.network {
        // Signal keeps a chat's mute in account storage this client cannot write, so the
        // switch is this device's own. A mute set on the phone is still the default shown.
        Network::Signal => NotifyControl::LocalSwitch,
        // Messages mutes a chat on this computer; a group has the same switch as a person.
        Network::Messages => NotifyControl::Switch,
        Network::Tiny => {
            if channel {
                NotifyControl::LocalSegmented
            } else {
                NotifyControl::LocalSwitch
            }
        }
        Network::Discord if conversation.kind == ConversationKind::Thread => NotifyControl::Segmented,
        _ => {
            if channel && conversation.key.network != Network::Telegram {
                NotifyControl::Segmented
            } else {
                NotifyControl::Switch
            }
        }
    }
}

/// The line under a conversation's name in Details.
pub fn conversation_line(conversation: &Conversation, info: Option<&ConversationInfo>) -> String {
    let members = info.and_then(|info| info.members);
    let online = info.and_then(|info| info.online).filter(|online| *online > 0);
    match (conversation.key.network, conversation.kind) {
        (_, ConversationKind::Group) => match members {
            Some(count) => format!("Group · {count} people"),
            None => "Group".to_owned(),
        },
        (Network::Telegram, kind) => {
            let link = info.map(|info| info.link.as_str()).unwrap_or("");
            // A private invite (`t.me/+…`, `t.me/joinchat/…`) is not a public @username.
            let handle = link.rsplit('/').next().filter(|name| {
                !name.is_empty() && protocol::link::telegram_invite_hash(link).is_none() && link.contains("t.me/")
            }).map(|name| format!("@{name}"));
            let (noun, people) = match kind {
                ConversationKind::Announcement => ("Channel", "subscribers"),
                _ => ("Group", "members"),
            };
            let mut parts: Vec<String> = handle.into_iter().collect();
            parts.push(noun.to_owned());
            if let Some(count) = members {
                parts.push(format!("{} {people}", thousands(count)));
            }
            if let (Some(online), ConversationKind::Channel) = (online, kind) {
                parts.push(format!("{} online", thousands(online)));
            }
            parts.join(" · ")
        }
        // A Tiny server's channels sit in chatd's one "Rooms" bucket, which is not a place to name.
        (Network::Tiny, ConversationKind::Channel | ConversationKind::Voice) => {
            let noun = tiny_channel_noun(conversation).unwrap_or_default();
            match conversation.space_title.trim() {
                "" => noun.to_owned(),
                server => format!("{noun} in {server}"),
            }
        }
        _ => {
            let path: Vec<&str> =
                [conversation.space_title.as_str(), conversation.group_title.as_str()].into_iter().filter(|part| !part.is_empty()).collect();
            path.join(" › ")
        }
    }
}

/// The members part of Details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembersShown {
    /// A small group: its people as rows.
    Inline,
    /// "Members 128 · 12 online", which opens the member list.
    Row { members: u32, online: Option<u32> },
    /// A Telegram channel: its count stays in the head.
    None,
}

pub fn members_shown(conversation: &Conversation, info: Option<&ConversationInfo>) -> MembersShown {
    let members = info.and_then(|info| info.members);
    match (conversation.kind, members) {
        (_, None) => MembersShown::None,
        (ConversationKind::Announcement, _) if conversation.key.network == Network::Telegram => MembersShown::None,
        (ConversationKind::Group, Some(count)) if count <= INLINE_MEMBERS => MembersShown::Inline,
        (_, Some(members)) => MembersShown::Row { members, online: info.and_then(|info| info.online).filter(|online| *online > 0) },
    }
}

/// What a Tiny server's channel is, in words: "Text channel" or "Voice channel".
pub fn tiny_channel_noun(conversation: &Conversation) -> Option<&'static str> {
    match (conversation.key.network, conversation.kind) {
        (Network::Tiny, ConversationKind::Channel) => Some("Text channel"),
        (Network::Tiny, ConversationKind::Voice) => Some("Voice channel"),
        _ => None,
    }
}

/// Details' members row: "128 members · 12 online", "1 member".
pub fn members_words(members: u32, online: Option<u32>) -> String {
    let noun = if members == 1 { "member" } else { "members" };
    match online {
        Some(online) => format!("{} {noun} · {} online", thousands(members), thousands(online)),
        None => format!("{} {noun}", thousands(members)),
    }
}

/// A member list's own count, when it is the whole list: fewer came back than were asked.
pub fn listed_count(listed: usize, asked: u32) -> Option<u32> {
    (listed > 0 && (listed as u32) < asked).then_some(listed as u32)
}

/// "Created by Dev Patel · Mar 2024", "Created Mar 2024".
pub fn created_line(info: &ConversationInfo) -> String {
    match (info.created, info.creator.trim()) {
        (Some(created), "") => format!("Created {}", month_year(created)),
        (Some(created), creator) => format!("Created by {creator} · {}", month_year(created)),
        (None, "") => String::new(),
        (None, creator) => format!("Created by {creator}"),
    }
}

/// "Started by ", who, ", Nov 2025", for the line under a group's name, where who is drawn apart.
pub fn started_words(info: &ConversationInfo) -> Option<(String, String, String)> {
    match (info.created, info.creator.trim()) {
        (None, "") => None,
        (Some(created), "") => Some((format!("Started {}", month_year(created)), String::new(), String::new())),
        (created, creator) => Some(("Started by ".to_owned(), creator.to_owned(), created.map(|at| format!(", {}", month_year(at))).unwrap_or_default())),
    }
}

/// The line under a name in a conversation's list: only what their face's dot does not say.
/// Being online or offline is the dot's.
pub fn member_line(person: &Person, shown: Presence, network: Network) -> String {
    let owner = if person.title == "Owner" { "Owner" } else { "" };
    let status = person.status.trim();
    let said = match shown {
        _ if !status.is_empty() => status,
        Presence::Idle | Presence::Dnd | Presence::Busy => crate::gui::people::presence::word(shown, network),
        _ => "",
    };
    [owner, said].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(", ")
}

/// The tag after a conversation's name.
pub fn conversation_tag(conversation: &Conversation, info: Option<&ConversationInfo>) -> Option<String> {
    if let Some(external) = info.map(|info| info.external.trim()).filter(|external| !external.is_empty()) {
        return Some(match conversation.key.network {
            Network::Slack => format!("External · {external}"),
            Network::Teams if !external.eq_ignore_ascii_case("Shared channel") => {
                if external.eq_ignore_ascii_case("External") {
                    "External".to_owned()
                } else {
                    format!("External · {external}")
                }
            }
            _ => "Shared".to_owned(),
        });
    }
    if conversation.key.network == Network::Teams {
        match conversation.mark {
            Some(protocol::Mark::External) => return Some("External".to_owned()),
            Some(protocol::Mark::Guest) => return Some("Guest".to_owned()),
            _ => {}
        }
    }
    // Signal marks every chat private because the chat is encrypted. That is not a private channel.
    if conversation.private && conversation.key.network != Network::Signal {
        return Some("Private".to_owned());
    }
    conversation.read_only.then(|| "Read-only".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Key;

    fn person(network: Network, relation: Relation) -> Person {
        let mut person = Person::new(Key { network, account: "1".into(), id: "p".into() }, "Juno Castellane");
        person.relation = relation;
        person.handle = "juno.c".into();
        person.link = "https://example.org/u/p".into();
        person
    }

    fn row(network: Network, kind: ConversationKind) -> Conversation {
        Conversation {
            key: Key { network, account: "1".into(), id: "c1".into() },
            kind,
            title: "Mushroom run".into(),
            space: None,
            space_title: String::new(),
            group: None,
            group_title: String::new(),
            topic: String::new(),
            parent: None,
            root: None,
            position: 0,
            avatar: None,
            peer: None,
            unread: 0,
            mentions: 0,
            unread_reactions: 0,
            muted: false,
            starred: false,
            preview: String::new(),
            updated: 0,
            last_read: None,
            call: CallSupport::None,
            call_video: false,
            occupants: None,
            limit: 0,
            read_only: false,
            private: false,
            shared: false,
            encryption: protocol::Encryption::Unknown,
            draft: String::new(),
            folders: Vec::new(),
            archived: false,
            pin: None,
            hidden: false,
            followed: false,
            bot: false,
            meeting: false,
            special: Default::default(),
            mark: None,
            topic_icon: None,
            opted_out: false,
            quiet: false,
            preview_from: String::new(),
            preview_mine: false,
            seen: false,
            delivered: false,
            sending: false,
            max_file_bytes: 0,
            read_only_reason: String::new(),
            spam: false,
            rights: Default::default(),
            disappearing: None,
            moderate: false,
            can_pin: false,
            joined: true,
            slowmode_seconds: 0,
            slowmode_until: None,
            locked: false,
            age_restricted: false,
            tags: Vec::new(),
            message_count: 0,
            total_message_sent: 0,
            thumbnail: None,
            reaction: String::new(),
            owner: String::new(),
            voice_notes_forbidden: String::new(),
            pending_requests: 0,
        }
    }

    const DM: Seen = Seen { native_calls: false, in_their_dm: true, direct: Some((CallSupport::Native, false)), online: true, close_direct: true, can_block: false, can_friend_nickname: false, moderate: None };

    #[test]
    fn a_members_line_says_only_what_the_dot_does_not() {
        let mut one = person(Network::Discord, Relation::Friend);
        (one.title, one.status) = (String::new(), String::new());
        assert_eq!(member_line(&one, Presence::Online, Network::Discord), "");
        assert_eq!(member_line(&one, Presence::Offline, Network::Discord), "");
        assert_eq!(member_line(&one, Presence::Idle, Network::Discord), "Idle");
        one.title = "Owner".into();
        assert_eq!(member_line(&one, Presence::Online, Network::Discord), "Owner");
        one.status = "Out with the trail cams".into();
        assert_eq!(member_line(&one, Presence::Idle, Network::Discord), "Owner, Out with the trail cams");
    }

    #[test]
    fn a_member_menu_offers_only_the_moderation_this_account_may_do() {
        let juno = person(Network::Discord, Relation::Friend);
        let may = protocol::SpaceRights { kick_members: true, timeout_members: true, ..Default::default() };
        let menu = person_menu(&juno, &Seen { moderate: Some(may), ..DM }, false, true);
        assert!(menu.ends_with(&[Item::Separator, Item::Timeout, Item::Kick]), "{menu:?}");
        let none = person_menu(&juno, &DM, false, true);
        assert!(!none.iter().any(|item| matches!(item, Item::Timeout | Item::Kick | Item::Ban)));
        assert_eq!(Act::Ban.moderation(10), Some(protocol::ModerateAction::Ban { delete_seconds: 0 }));
        assert_eq!(Act::Timeout.moderation(10), Some(protocol::ModerateAction::Timeout { until: 3610 }));
        assert_eq!(Act::Block.moderation(10), None);
    }

    #[test]
    fn friendship_buttons_follow_discord_relationship_state() {
        use protocol::RelateAction;
        assert_eq!(friendship_action(&person(Network::Discord, Relation::None)), Some((RelateAction::Add, "Add friend")));
        assert_eq!(friendship_action(&person(Network::Discord, Relation::Outgoing)), Some((RelateAction::Cancel, "Cancel request")));
        for relation in [Relation::Friend, Relation::Incoming, Relation::Blocked, Relation::Contact] {
            assert_eq!(friendship_action(&person(Network::Discord, relation)), None);
        }
        for network in [Network::Tiny, Network::Slack, Network::Teams, Network::Telegram, Network::Signal] {
            assert_eq!(friendship_action(&person(network, Relation::None)), None);
        }
        let mut bot = person(Network::Discord, Relation::None);
        bot.bot = true;
        assert_eq!(friendship_action(&bot), None);
        bot.bot = false;
        bot.mark = Some(Mark::Deactivated);
        assert_eq!(friendship_action(&bot), None);
    }

    #[test]
    fn inside_their_dm_there_is_no_message_button_and_mute_is_the_switch() {
        let juno = person(Network::Discord, Relation::Friend);
        let pane = actions(&juno, &DM, Surface::Pane);
        assert!(!pane.message);
        // The DM's header carries Call: one place per action.
        assert_eq!(pane.call, None);
        assert!(pane.notifications && pane.more);
        assert_eq!(actions(&juno, &Seen { in_their_dm: false, ..DM }, Surface::Pane).call, Some(Call::Native));
        // From a channel, the same person offers Message, and the card never has "…".
        let elsewhere = Seen { in_their_dm: false, ..DM };
        assert!(actions(&juno, &elsewhere, Surface::Pane).message);
        let card = actions(&juno, &elsewhere, Surface::Card);
        assert!(card.message && !card.more && !card.notifications);
    }

    #[test]
    fn a_tiny_member_card_offers_a_first_call_only_on_a_capable_account() {
        let member = person(Network::Tiny, Relation::None);
        let capable = Seen { native_calls: true, ..Seen::default() };
        assert_eq!(actions(&member, &capable, Surface::Card).call, Some(Call::Native));
        assert_eq!(actions(&member, &capable, Surface::Pane).call, Some(Call::Native));
        assert_eq!(actions(&member, &Seen::default(), Surface::Card).call, None);
        let mut bot = member; bot.bot = true;
        assert_eq!(actions(&bot, &capable, Surface::Card).call, None);
    }

    #[test]
    fn calls_are_native_handed_off_or_absent_by_network_and_never_for_apps() {
        let seen = |call| Seen { native_calls: false, in_their_dm: false, direct: Some((call, false)), online: true, close_direct: false, can_block: false, can_friend_nickname: false, moderate: None };
        let tess = person(Network::Slack, Relation::Contact);
        assert_eq!(actions(&tess, &seen(CallSupport::Handoff), Surface::Pane).call, Some(Call::Handoff("Huddle in Slack".into())));
        let omar = person(Network::Teams, Relation::Contact);
        assert_eq!(actions(&omar, &seen(CallSupport::Handoff), Surface::Pane).call, Some(Call::Handoff("Call in Teams".into())));
        assert_eq!(actions(&omar, &seen(CallSupport::None), Surface::Pane).call, None);
        // No DM held: only Discord rings by itself.
        let unseen = Seen { online: true, ..Seen::default() };
        assert_eq!(actions(&tess, &unseen, Surface::Pane).call, None);
        assert_eq!(actions(&person(Network::Discord, Relation::None), &unseen, Surface::Pane).call, Some(Call::Native));
        // A Telegram person's hand-off opens the chat in Telegram, DM held or not; their service account has none.
        let nadia = person(Network::Telegram, Relation::Contact);
        assert_eq!(actions(&nadia, &unseen, Surface::Card).call, Some(Call::Handoff("Open chat in Telegram".into())));
        assert_eq!(actions(&nadia, &seen(CallSupport::Handoff), Surface::Pane).call, Some(Call::Handoff("Open chat in Telegram".into())));
        assert_eq!(actions(&nadia, &seen(CallSupport::None), Surface::Pane).call, None);
        assert_eq!(actions(&nadia, &seen(CallSupport::Restricted), Surface::Pane).call, Some(Call::Restricted));
        let mut service = nadia.clone();
        service.mark = Some(Mark::Verified);
        assert_eq!(actions(&service, &unseen, Surface::Card).call, None);
        let mut bot = person(Network::Discord, Relation::None);
        bot.bot = true;
        assert_eq!(actions(&bot, &seen(CallSupport::Native), Surface::Pane).call, None);
        // A request waiting replaces both.
        let asking = actions(&person(Network::Discord, Relation::Incoming), &unseen, Surface::Pane);
        assert!(asking.request && !asking.message && asking.call.is_none());
    }

    #[test]
    fn one_heads_up_by_severity() {
        let mut fake = person(Network::Telegram, Relation::Contact);
        fake.mark = Some(Mark::Fake);
        let mut away = Profile::of(fake.clone());
        away.away = "At a conference".into();
        assert_eq!(heads_up(&fake, Some(&away), true), Some(HeadsUp::Flagged(Warning::Fake)));
        assert_eq!(heads_up(&fake, Some(&away), false), Some(HeadsUp::Offline));
        let omar = person(Network::Teams, Relation::Contact);
        assert_eq!(heads_up(&omar, Some(&away), true), Some(HeadsUp::Away { until: None, note: "At a conference".into() }));
        assert_eq!(heads_up(&omar, None, true), None);
        assert_eq!(heads_up(&person(Network::Discord, Relation::Blocked), None, true), Some(HeadsUp::Blocked));
        assert_eq!(heads_up(&person(Network::Discord, Relation::None), None, true), Some(HeadsUp::NotFriends));
        assert_eq!(heads_up(&person(Network::Discord, Relation::Friend), None, true), None);
        let words = heads_up_words(&HeadsUp::Flagged(Warning::Scam), "x", Network::Telegram, 0);
        assert_eq!((words.line.as_str(), words.tone), ("Telegram flags this account as a scam.", Tone::Danger));
    }

    #[test]
    fn phones_are_masked_but_for_the_country_code_and_last_two_digits() {
        assert_eq!(mask("+44 7700 900142"), "+44 •••• ••••42");
        assert_eq!(mask("+385 91 234 5617"), "+385 •• ••• ••17");
        assert_eq!(mask("555-0142"), "•••-••42");
        let phone = Contact { kind: ContactKind::Phone, value: "+351 912 345 017".into(), masked: true };
        assert_eq!(contact_words(&phone, false), "+351 ••• ••• •17");
        assert_eq!(contact_words(&phone, true), "+351 912 345 017");
        let email = Contact { kind: ContactKind::Email, value: "tess@harbor.example".into(), masked: false };
        assert_eq!(contact_words(&email, false), "tess@harbor.example");
    }

    #[test]
    fn a_section_shows_only_with_content_and_contact_never_on_discord() {
        let juno = person(Network::Discord, Relation::Friend);
        let mut profile = Profile::of(juno.clone());
        assert_eq!(sections(&juno, &profile, None, 0, 0), Sections::default());
        profile.contacts = vec![Contact { kind: ContactKind::Email, value: "a@b".into(), masked: false }];
        profile.nickname = "Ju".into();
        profile.roles = (0..8).map(|n| format!("r{n}")).collect();
        let shown = sections(&juno, &profile, None, 0, 0);
        // Roles need the Space the profile was asked from; contacts are never drawn on Discord.
        assert!(!shown.role && !shown.contact);
        let Some(Role::Place { roles, more, .. }) = role(&juno, &profile, Some("Moss & Lichen")) else { panic!("a place role") };
        assert_eq!((roles.len(), more), (6, 2));
        let tess = person(Network::Slack, Relation::Contact);
        let mut slack = Profile::of(tess.clone());
        slack.title = "Staff Engineer, Payments".into();
        slack.contacts = profile.contacts.clone();
        let shown = sections(&tess, &slack, None, 0, 0);
        assert!(shown.role && shown.contact && !shown.about);
        assert_eq!(card_body(&tess, &slack, None), Some(CardBody::Role(Role::Work { title: "Staff Engineer, Payments".into(), department: String::new() })));
    }

    #[test]
    fn the_line_under_the_name_is_the_handle_or_on_teams_the_title() {
        let juno = person(Network::Discord, Relation::Friend);
        let mut profile = Profile::of(juno.clone());
        assert_eq!(handle_line(&juno, Some(&profile)), "@juno.c");
        profile.pronouns = "they/them".into();
        assert_eq!(handle_line(&juno, Some(&profile)), "@juno.c · they/them");
        let mut omar = person(Network::Teams, Relation::Contact);
        omar.handle = "omar@contoso.com".into();
        omar.title = "Product Designer".into();
        assert_eq!(handle_line(&omar, None), "Product Designer");
    }

    #[test]
    fn in_common_names_five_and_counts_what_it_cannot_name() {
        let juno = person(Network::Discord, Relation::Friend);
        let mut profile = Profile::of(juno);
        assert_eq!(in_common(Network::Discord, &profile), None);
        profile.mutual_spaces = (0..7).map(|n| format!("S{n}")).collect();
        let common = in_common(Network::Discord, &profile).expect("some");
        assert_eq!((common.names.len(), common.more, common.words.as_str()), (5, 2, "7 servers in common"));
        profile.mutual_spaces.clear();
        profile.mutual_total = 4;
        let common = in_common(Network::Telegram, &profile).expect("counted");
        assert_eq!((common.names.len(), common.words.as_str()), (0, "4 groups in common"));
    }

    #[test]
    fn menus_follow_the_designs_order_and_destructive_items_come_last() {
        let juno = person(Network::Discord, Relation::Friend);
        let from_channel = Seen { native_calls: false, in_their_dm: false, direct: Some((CallSupport::Native, true)), online: true, close_direct: true, can_block: false, can_friend_nickname: false, moderate: None };
        assert_eq!(
            person_menu(&juno, &from_channel, true, false),
            vec![Item::Mute { muted: true }, Item::Separator, Item::CopyHandle, Item::CopyLink, Item::CopyId, Item::OpenIn, Item::Separator, Item::RemoveFriend, Item::IgnoreUser, Item::Block, Item::Report]
        );
        // In their DM: no Mute (the switch has it), Close DM instead, Copy ID only with ⌥. The
        // pane's foot opens them in the app, so its menu does not.
        assert_eq!(person_menu(&juno, &DM, false, true), vec![Item::CopyHandle, Item::CopyLink, Item::CloseDirect, Item::Separator, Item::RemoveFriend, Item::IgnoreUser, Item::Block, Item::Report]);
        let nadia = person(Network::Telegram, Relation::Contact);
        let telegram_dm = Seen { in_their_dm: true, direct: Some((CallSupport::Handoff, false)), online: true, ..Seen::default() };
        assert!(!person_menu(&nadia, &telegram_dm, false, true).contains(&Item::CloseDirect), "Telegram does not serve CloseDirect");
        let tess = person(Network::Slack, Relation::Contact);
        assert_eq!(person_menu(&tess, &Seen::default(), false, false), vec![Item::CopyHandle, Item::CopyLink, Item::OpenIn]);
        assert_eq!(person_menu(&tess, &Seen::default(), false, true), vec![Item::CopyHandle, Item::CopyLink]);
        let group = row(Network::Discord, ConversationKind::Group);
        assert_eq!(conversation_menu(&group, Some("l"), false), vec![Item::CopyLink, Item::Separator, Item::Leave]);
        // A Telegram chat has no foot, so its menu opens it.
        assert_eq!(conversation_menu(&row(Network::Telegram, ConversationKind::Group), Some("l"), false), vec![Item::CopyLink, Item::OpenIn, Item::Separator, Item::Leave]);
        let mut tg_admin = row(Network::Telegram, ConversationKind::Group);
        tg_admin.rights.manage_call = true;
        assert_eq!(
            conversation_menu(&tg_admin, Some("l"), false),
            vec![Item::StartVideoChat, Item::Separator, Item::CopyLink, Item::OpenIn, Item::Separator, Item::Leave]
        );
        let channel = row(Network::Slack, ConversationKind::Channel);
        assert_eq!(conversation_menu(&channel, None, false), vec![Item::Leave]);
        assert!(can_leave(&channel));
        assert!(can_leave(&row(Network::Telegram, ConversationKind::Announcement)));
        assert!(!can_leave(&row(Network::Discord, ConversationKind::Channel)));
        assert!(can_leave(&row(Network::Teams, ConversationKind::Group)));
        assert!(!can_leave(&row(Network::Teams, ConversationKind::Channel)));
        assert!(conversation_menu(&row(Network::Slack, ConversationKind::Group), Some("l"), false).contains(&Item::Leave));
        let dm_with_close = Seen { close_direct: true, ..DM };
        let dm_without_close = Seen { close_direct: false, ..DM };
        assert!(person_menu(&tess, &dm_with_close, false, true).contains(&Item::CloseDirect));
        assert!(!person_menu(&tess, &dm_without_close, false, true).contains(&Item::CloseDirect));
        let tg_caps = protocol::Capabilities { close_direct: false, clear_history: true, ..Default::default() };
        let dc_caps = protocol::Capabilities { close_direct: true, clear_history: false, ..Default::default() };
        assert!(!can_close_direct(&row(Network::Telegram, ConversationKind::Direct), &tg_caps));
        assert!(can_close_direct(&row(Network::Discord, ConversationKind::Direct), &dc_caps));
        assert!(can_clear_history(&row(Network::Telegram, ConversationKind::Direct), &tg_caps));
        assert!(!can_clear_history(&row(Network::Discord, ConversationKind::Direct), &dc_caps));
        let mut short_code = row(Network::Messages, ConversationKind::Group);
        short_code.read_only = true;
        assert!(can_clear_history(&short_code, &tg_caps), "a Messages chat that cannot be answered can still be deleted");

        let tg_file = protocol::Capabilities { pin_chats: 5, archive: true, folders_edit: true, ..Default::default() };
        let tg_dm = row(Network::Telegram, ConversationKind::Direct);
        let mut tg_pinned = tg_dm.clone();
        tg_pinned.pin = Some(0);
        let mut dc_chan = row(Network::Discord, ConversationKind::Channel);
        dc_chan.space = Some("srv".into());
        assert!(can_pin_on_network(&tg_dm, &tg_file));
        assert!(can_archive(&tg_dm, &tg_file));
        assert!(can_edit_folders(&tg_dm, &tg_file));
        assert!(!can_pin_on_network(&tg_dm, &dc_caps));
        assert!(!can_archive(&dc_chan, &tg_file), "channel inside a space is not archived via home filing");
        let mut slack_chan = row(Network::Slack, ConversationKind::Channel);
        slack_chan.space = Some("T01".into());
        assert!(can_archive(&slack_chan, &tg_file), "Slack channel can be archived when account supports archive");
        assert!(archives_for_everyone(&slack_chan) && !archives_for_everyone(&tg_dm), "only a Slack channel's archive reaches other people");
        assert_eq!(confirm_words(Act::Archive, "#general", Network::Slack).2, "Archive for everyone");
        assert_eq!(network_pin_label(&tg_dm), "Pin on Telegram");
        assert_eq!(network_pin_label(&tg_pinned), "Unpin on Telegram");

        // "Add people": a Tiny direct with a person or a Tiny group, only where the server has groups.
        let (with_groups, without) = (protocol::Capabilities { groups: u32::MAX, ..Default::default() }, protocol::Capabilities::default());
        let mut tiny_dm = row(Network::Tiny, ConversationKind::Direct);
        tiny_dm.peer = Some("bea".into());
        let tiny_group = row(Network::Tiny, ConversationKind::Group);
        assert!(can_add_people(&tiny_dm, &with_groups) && can_add_people(&tiny_group, &with_groups));
        assert!(!can_add_people(&tiny_dm, &without) && !can_add_people(&tiny_group, &without), "nothing shows on a server without groups");
        assert!(!can_add_people(&row(Network::Tiny, ConversationKind::Channel), &with_groups) && !can_add_people(&row(Network::Tiny, ConversationKind::Voice), &with_groups));
        let mut slack_dm = row(Network::Slack, ConversationKind::Direct);
        slack_dm.peer = Some("bea".into());
        assert!(!can_add_people(&slack_dm, &with_groups) && !can_add_people(&row(Network::Discord, ConversationKind::Group), &with_groups));
        let mut with_self = tiny_dm.clone();
        with_self.peer = Some(with_self.key.account.clone());
        let mut with_bot = tiny_dm.clone();
        with_bot.bot = true;
        assert!(!can_add_people(&with_self, &with_groups) && !can_add_people(&with_bot, &with_groups) && !can_add_people(&row(Network::Tiny, ConversationKind::Direct), &with_groups));

        let mut grp = row(Network::Slack, ConversationKind::Group);
        assert!(!can_add_members(&grp) && !can_remove_members(&grp) && !can_rename(&grp) && !can_edit_topic(&grp) && !can_edit_picture(&grp));
        grp.rights = protocol::ConversationRights {
            add_members: true,
            remove_members: true,
            rename: true,
            edit_topic: true,
            edit_picture: true,
            ..Default::default()
        };
        assert!(can_add_members(&grp) && can_remove_members(&grp) && can_rename(&grp) && can_edit_topic(&grp) && can_edit_picture(&grp));
        let mut dm_with_rights = row(Network::Slack, ConversationKind::Direct);
        dm_with_rights.rights = grp.rights;
        assert!(!can_add_members(&dm_with_rights) && !can_rename(&dm_with_rights), "direct chats are not managed as groups");
        assert!(remove_member_confirm_text("Mina", "Design").contains("Mina"));

        // Non-admin in a Telegram group or channel sees no Manage section and no member mod actions.
        let non_admin = row(Network::Telegram, ConversationKind::Channel);
        assert!(!can_manage_conversation(&non_admin), "non-admin must see no Manage section");
        assert!(!can_ban_members(&non_admin));
        assert!(!can_promote_admins(&non_admin));
        assert!(!can_manage_settings(&non_admin));
        assert!(!can_view_admin_log(&non_admin));
        assert!(!can_transfer_ownership(&non_admin));
        assert!(!member_mod_actions(&non_admin).any());

        // An admin with change_info + ban_users sees only those actions, not ownership transfer.
        let mut admin = row(Network::Telegram, ConversationKind::Channel);
        admin.rights = protocol::ConversationRights {
            rename: true,
            edit_topic: true,
            edit_picture: true,
            remove_members: true,
            ban_members: true,
            manage_settings: true,
            view_admin_log: true,
            ..Default::default()
        };
        assert!(can_manage_conversation(&admin));
        assert!(can_ban_members(&admin) && can_manage_settings(&admin) && can_view_admin_log(&admin));
        assert!(!can_promote_admins(&admin) && !can_transfer_ownership(&admin));
        let acts = member_mod_actions(&admin);
        assert!(acts.remove && acts.ban && !acts.promote && !acts.transfer);

        // The creator sees ownership transfer as well.
        let mut owner = admin;
        owner.rights.promote_admins = true;
        owner.rights.transfer_owner = true;
        assert!(can_transfer_ownership(&owner));
        let owner_acts = member_mod_actions(&owner);
        assert!(owner_acts.remove && owner_acts.ban && owner_acts.promote && owner_acts.transfer);
    }

    #[test]
    fn a_channel_is_offered_for_deletion_only_where_its_right_says_so() {
        // A row with no right offers nothing: General, and a channel of a team whose members may not.
        let mut channel = row(Network::Teams, ConversationKind::Channel);
        assert!(!can_delete_channel(&channel) && !can_manage_conversation(&channel));
        channel.rights.delete_channel = true;
        assert!(can_delete_channel(&channel));
        assert!(can_manage_conversation(&channel), "the delete right alone shows the Manage section");
        // A direct chat is never deleted as a channel, whatever right it carries.
        let mut dm = row(Network::Teams, ConversationKind::Direct);
        dm.rights.delete_channel = true;
        assert!(!can_delete_channel(&dm) && !can_manage_conversation(&dm));
    }

    #[test]
    fn a_slack_row_that_hands_its_huddle_off_can_copy_the_huddle_link() {
        let mut channel = row(Network::Slack, ConversationKind::Channel);
        channel.key.id = "C0GENERIC".into();
        channel.space = Some("T01ALPHA".into());
        channel.call = CallSupport::Handoff;
        // The address Slack's own "Copy huddle link" gives, made from the row's ids: no request.
        assert_eq!(huddle_link(&channel).as_deref(), Some("https://app.slack.com/huddle/T01ALPHA/C0GENERIC"));
        assert_eq!(
            conversation_menu(&channel, Some("slack://channel?team=T01ALPHA&id=C0GENERIC"), false),
            vec![Item::CopyLink, Item::CopyHuddleLink, Item::Separator, Item::Leave]
        );
        assert_eq!(conversation_menu(&channel, None, true), vec![Item::CopyHuddleLink, Item::CopyId, Item::Separator, Item::Leave]);
        // A thread's huddle is its channel's.
        channel.key.id = "C0GENERIC:1760000200.000200".into();
        assert_eq!(huddle_link(&channel).as_deref(), Some("https://app.slack.com/huddle/T01ALPHA/C0GENERIC"));
        // No other row has one: a huddle tinyclient carries, one nobody can join, none at all,
        // and a Slack row whose workspace is not known.
        channel.key.id = "C0GENERIC".into();
        for call in [CallSupport::Native, CallSupport::Restricted, CallSupport::None] {
            channel.call = call;
            assert_eq!(huddle_link(&channel), None, "{call:?}");
        }
        assert!(!conversation_menu(&channel, Some("slack://channel?team=T01ALPHA&id=C0GENERIC"), false).contains(&Item::CopyHuddleLink));
        channel.call = CallSupport::Handoff;
        channel.space = None;
        assert_eq!(huddle_link(&channel), None);
        let mut elsewhere = row(Network::Teams, ConversationKind::Direct);
        elsewhere.space = Some("T01ALPHA".into());
        elsewhere.call = CallSupport::Handoff;
        assert_eq!(huddle_link(&elsewhere), None, "another network's hand-off is not a huddle");
    }

    #[test]
    fn details_read_by_kind_and_network() {
        let mut info = ConversationInfo {
            conversation: row(Network::Telegram, ConversationKind::Announcement),
            description: String::new(),
            members: Some(12_408),
            online: None,
            created: None,
            creator: String::new(),
            notify: Default::default(),
            pinned: None,
            external: String::new(),
            link: "https://t.me/riverbend_news".into(),
            disappearing: None,
            bookmarks: Vec::new(),
            pending_requests: 0,
            tabs: Vec::new(),
            meeting: None,
        };
        let channel = info.conversation.clone();
        assert_eq!(conversation_line(&channel, Some(&info)), "@riverbend_news · Channel · 12,408 subscribers");
        info.link = "https://t.me/+alpine_invite".into();
        assert_eq!(conversation_line(&channel, Some(&info)), "Channel · 12,408 subscribers");
        info.link = "https://t.me/riverbend_news".into();
        assert_eq!(members_shown(&channel, Some(&info)), MembersShown::None);
        assert_eq!(notify_control(&channel), NotifyControl::Switch);
        let group = row(Network::Discord, ConversationKind::Group);
        info.members = Some(4);
        assert_eq!(conversation_line(&group, Some(&info)), "Group · 4 people");
        assert_eq!(members_shown(&group, Some(&info)), MembersShown::Inline);
        let mut slack = row(Network::Slack, ConversationKind::Channel);
        slack.space_title = "Harbor Labs".into();
        slack.private = true;
        info.members = Some(128);
        info.online = Some(12);
        assert_eq!(members_shown(&slack, Some(&info)), MembersShown::Row { members: 128, online: Some(12) });
        assert_eq!(notify_control(&slack), NotifyControl::Segmented);
        assert_eq!(conversation_line(&slack, None), "Harbor Labs");
        assert_eq!(conversation_tag(&slack, None).as_deref(), Some("Private"));
        let mut signal = row(Network::Signal, ConversationKind::Direct);
        signal.private = true;
        assert_eq!(conversation_tag(&signal, None), None);
        assert_eq!(notify_control(&signal), NotifyControl::LocalSwitch);
        let signal_person = person(Network::Signal, Relation::Contact);
        let signal_seen = Seen { in_their_dm: false, direct: Some((CallSupport::None, false)), online: true, ..Seen::default() };
        let sig_menu = person_menu(&signal_person, &signal_seen, false, false);
        assert!(sig_menu.contains(&Item::Mute { muted: false }));
        assert!(sig_menu.contains(&Item::Block));
        let blocked_signal = person(Network::Signal, Relation::Blocked);
        assert!(person_menu(&blocked_signal, &signal_seen, false, false).contains(&Item::Unblock));
        assert!(can_leave(&row(Network::Signal, ConversationKind::Group)));
        assert!(!can_leave(&row(Network::Messages, ConversationKind::Group)));
        assert_eq!(notify_control(&row(Network::Messages, ConversationKind::Direct)), NotifyControl::Switch);
        assert_eq!(notify_control(&row(Network::Messages, ConversationKind::Group)), NotifyControl::Switch);
        assert_eq!(notify_control(&row(Network::Teams, ConversationKind::Channel)), NotifyControl::Segmented);
        assert_eq!(notify_control(&row(Network::Tiny, ConversationKind::Channel)), NotifyControl::LocalSegmented);
        assert_eq!(notify_control(&row(Network::Tiny, ConversationKind::Direct)), NotifyControl::LocalSwitch);
        assert_eq!(notify_control(&row(Network::Discord, ConversationKind::Thread)), NotifyControl::Segmented);
        info.external = "Northwind".into();
        assert_eq!(conversation_tag(&slack, Some(&info)).as_deref(), Some("External · Northwind"));
        let teams_dm = row(Network::Teams, ConversationKind::Direct);
        assert_eq!(conversation_tag(&teams_dm, Some(&info)).as_deref(), Some("External · Northwind"));
        info.external = "Shared channel".into();
        assert_eq!(conversation_tag(&teams_dm, Some(&info)).as_deref(), Some("Shared"));
        info.external.clear();
        let mut teams_marked = row(Network::Teams, ConversationKind::Direct);
        teams_marked.mark = Some(protocol::Mark::External);
        assert_eq!(conversation_tag(&teams_marked, None).as_deref(), Some("External"));
        info.creator = "Dev Patel".into();
        assert!(created_line(&info).is_empty() || created_line(&info) == "Created by Dev Patel");
        assert_eq!(thousands(1_204), "1,204");
        assert_eq!(thousands(999), "999");
    }

    #[test]
    fn telegram_says_last_seen_once_the_exact_time_over_its_rough_words() {
        let mut haruto = person(Network::Telegram, Relation::Contact);
        haruto.status = "last seen recently".into();
        let now = 1_760_356_800;
        let rough = presence_line(&haruto, None, Presence::Unknown, "last seen recently", false, now);
        assert_eq!((rough.word.as_str(), rough.status.as_str(), rough.glyph), ("", "last seen recently", None));
        let mut profile = Profile::of(haruto.clone());
        profile.last_seen = Some(now - 600);
        let exact = presence_line(&haruto, Some(&profile), Presence::Unknown, "last seen recently", false, now);
        assert!(exact.word.starts_with("Last seen today at "), "{}", exact.word);
        assert_eq!(exact.status, "");
        // A status of their own stays beside it.
        let own = presence_line(&haruto, Some(&profile), Presence::Unknown, "in Lisbon", false, now);
        assert_eq!(own.status, "in Lisbon");
    }

    fn act(kind: ActivityKind) -> Activity {
        Activity::new(kind, "")
    }

    #[test]
    fn activity_fact_formats_details_elapsed_time_and_streaming_url() {
        let now = 1_760_356_800;
        let mut p = person(Network::Discord, Relation::Friend);
        p.activity = Some(Box::new(Activity {
            details: "Elysium".into(),
            started: Some(now - 42 * 60),
            ..Activity::new(ActivityKind::Playing, "Hades")
        }));
        let facts = right_now(&p, None, &PresenceLine::default(), now, 0);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].words, "Playing Hades");
        assert_eq!(facts[0].soft, " — Elysium, 42 min");
        assert_eq!(facts[0].url, None);

        p.activity = Some(Box::new(Activity {
            details: "Speedrun".into(),
            url: "https://twitch.tv/streamer".into(),
            ..Activity::new(ActivityKind::Streaming, "Hades")
        }));
        let stream_facts = right_now(&p, None, &PresenceLine::default(), now, 0);
        assert_eq!(stream_facts[0].words, "Streaming Hades");
        assert_eq!(stream_facts[0].url.as_deref(), Some("https://twitch.tv/streamer"));
    }

    #[test]
    fn right_now_does_not_repeat_the_presence_line() {
        let mut omar = person(Network::Teams, Relation::Contact);
        omar.activity = Some(Box::new(act(ActivityKind::InMeeting)));
        let said = PresenceLine { glyph: Some(Presence::Busy), word: "Busy".into(), status: "In a meeting".into(), until: String::new() };
        assert!(right_now(&omar, None, &said, 0, 0).is_empty());
        let plain = PresenceLine { glyph: Some(Presence::Busy), word: "Busy".into(), ..PresenceLine::default() };
        assert_eq!(right_now(&omar, None, &plain, 0, 0).len(), 1);
        omar.activity = Some(Box::new(act(ActivityKind::Presenting)));
        let presenting = PresenceLine { word: "Presenting".into(), ..PresenceLine::default() };
        assert!(right_now(&omar, None, &presenting, 0, 0).is_empty());
    }

    #[test]
    fn friends_since_only_while_a_friend_and_never_for_an_app() {
        let mut profile = Profile::of(person(Network::Discord, Relation::Friend));
        profile.friends_since = Some(1_620_000_000);
        assert!(foot(&person(Network::Discord, Relation::Friend), &profile, None).starts_with("Friends since"));
        assert_eq!(foot(&person(Network::Discord, Relation::None), &profile, None), "");
        let mut bot = person(Network::Discord, Relation::Friend);
        bot.bot = true;
        assert_eq!(foot(&bot, &profile, None), "");
    }

    #[test]
    fn out_of_office_reads_a_short_day_and_a_full_list_counts_itself() {
        let now = 1_760_356_800;
        let words = heads_up_words(&HeadsUp::Away { until: Some(now + 6 * 86_400), note: String::new() }, "x", Network::Teams, now);
        let day = words.line.trim_start_matches("Out of office until ");
        // "Mon, Oct 19": weekday, comma, month and day.
        let parts: Vec<&str> = day.split(' ').collect();
        assert_eq!(parts.len(), 3, "{day}");
        assert!(parts[0].ends_with(',') && parts[0].len() == 4 && parts[1].len() == 3, "{day}");
        assert_eq!(listed_count(4, INLINE_MEMBERS), Some(4));
        assert_eq!(listed_count(10, INLINE_MEMBERS), None);
        assert_eq!(listed_count(0, INLINE_MEMBERS), None);
    }

    #[test]
    fn a_hand_off_beside_message_is_one_word() {
        let handoff = Call::Handoff(handoff_words(Network::Telegram));
        assert_eq!(call_label(&handoff, Network::Telegram, false), "Open chat in Telegram");
        assert_eq!(call_label(&handoff, Network::Telegram, true), "Telegram");
        assert_eq!(call_label(&Call::Handoff(handoff_words(Network::Teams)), Network::Teams, false), "Call in Teams");
        assert_eq!(call_label(&Call::Handoff(handoff_words(Network::Teams)), Network::Teams, true), "Call");
        assert_eq!(call_label(&Call::Handoff(handoff_words(Network::Slack)), Network::Slack, true), "Huddle");
        assert_eq!(call_label(&Call::Native, Network::Discord, false), "Call");
    }

    #[test]
    fn tiny_person_menu_omits_refused_actions() {
        let mut p = person(Network::Tiny, Relation::None);
        p.handle = "@bea".into();
        let seen = Seen {
            direct: Some((CallSupport::None, false)),
            in_their_dm: true,
            ..Seen::default()
        };
        let items = person_menu(&p, &seen, false, false);
        assert!(!items.contains(&Item::CloseDirect), "Tiny cannot close a DM");
        assert!(!items.iter().any(|item| matches!(item, Item::Mute { .. })), "Tiny has no mute");
        assert!(!items.contains(&Item::RemoveFriend));
        assert!(!items.contains(&Item::Block));

        // On a Tiny server with blocks capability, Block (or Unblock) is offered, except for bots.
        let with_blocks = Seen { can_block: true, ..seen };
        assert!(person_menu(&p, &with_blocks, false, false).contains(&Item::Block));
        p.relation = Relation::Blocked;
        let blocked_menu = person_menu(&p, &with_blocks, false, false);
        assert!(!blocked_menu.contains(&Item::Block) && blocked_menu.contains(&Item::Unblock));
        p.relation = Relation::None;
        p.bot = true;
        assert!(!person_menu(&p, &with_blocks, false, false).contains(&Item::Block));
    }

    #[test]
    fn space_boost_line_formats_levels_and_counts() {
        assert_eq!(space_boost_line(0, 0), None);
        assert_eq!(space_boost_line(0, 1), Some("1 boost".into()));
        assert_eq!(space_boost_line(1, 0), Some("Level 1".into()));
        assert_eq!(space_boost_line(2, 14), Some("Level 2 · 14 boosts".into()));
        assert_eq!(space_boost_line(3, 1_250), Some("Level 3 · 1,250 boosts".into()));
    }

    #[test]
    fn slack_workspace_url_validates_domains_and_rejects_non_slack_hosts() {
        assert_eq!(slack_workspace_url("acme", "T01ALPHA", "admin/invites"), "https://acme.slack.com/admin/invites");
        assert_eq!(slack_workspace_url("https://acme.slack.com/", "T01ALPHA", "/customize/emoji"), "https://acme.slack.com/customize/emoji");
        assert_eq!(slack_workspace_url("", "T01ALPHA", "apps/manage"), "https://app.slack.com/client/T01ALPHA/apps/manage");
        assert_eq!(slack_workspace_url("https://evil.example.com", "T01ALPHA", "admin"), "https://app.slack.com/client/T01ALPHA/admin");
        assert_eq!(slack_workspace_url("javascript:alert(1)", "T01ALPHA", "admin"), "https://app.slack.com/client/T01ALPHA/admin");
        assert_eq!(slack_workspace_url("-bad-", "T01ALPHA", "admin"), "https://app.slack.com/client/T01ALPHA/admin");
    }

    #[test]
    fn streamer_mode_keeps_phones_and_emails_masked_even_when_shown() {
        let phone = Contact { kind: ContactKind::Phone, value: "+44 7700 900142".into(), masked: true };
        let email = Contact { kind: ContactKind::Email, value: "alice@example.org".into(), masked: false };
        let other = Contact { kind: ContactKind::Other, value: "https://example.org".into(), masked: false };

        assert_eq!(contact_words(&phone, true), "+44 7700 900142");
        assert_eq!(contact_words(&email, false), "alice@example.org");

        // In Streamer mode, phone & email stay masked regardless of `shown`.
        let masked_phone = contact_words_for(&phone, true, true);
        assert!(masked_phone.contains('•') && masked_phone.ends_with("42"), "{masked_phone}");
        assert_eq!(contact_words_for(&email, true, true), "a•••@•••.org");
        assert_eq!(contact_words_for(&email, false, true), "a•••@•••.org");
        assert_eq!(contact_words_for(&other, false, true), "https://example.org");
        assert_eq!(mask_email("not-an-email"), "••••••");
    }

    #[test]
    fn a_tiny_channel_says_what_kind_of_channel_and_which_server_never_the_rooms_bucket() {
        let mut text = row(Network::Tiny, ConversationKind::Channel);
        text.space_title = "Premier".into();
        text.group_title = "Rooms".into();
        assert_eq!(conversation_line(&text, None), "Text channel in Premier");
        let mut voice = row(Network::Tiny, ConversationKind::Voice);
        voice.group_title = "Rooms".into();
        assert_eq!(conversation_line(&voice, None), "Voice channel");
        // Another network's channel keeps its place path.
        let mut slack = row(Network::Slack, ConversationKind::Channel);
        (slack.space_title, slack.group_title) = ("Harbor Labs".into(), "Engineering".into());
        assert_eq!(conversation_line(&slack, None), "Harbor Labs › Engineering");
    }

    #[test]
    fn the_members_row_counts_people_in_words() {
        assert_eq!(members_words(1, None), "1 member");
        assert_eq!(members_words(4, Some(3)), "4 members · 3 online");
        assert_eq!(members_words(12_408, None), "12,408 members");
    }

    #[test]
    fn whoever_may_add_members_to_a_telegram_chat_makes_its_invite_links() {
        let mut crew = row(Network::Telegram, ConversationKind::Group);
        assert!(!can_create_invite(&crew), "a member who may not invite makes none");
        crew.rights.add_members = true;
        assert!(can_create_invite(&crew));
        // Links are for a group or a channel, and Telegram alone answers `CreateInvite`.
        crew.kind = ConversationKind::Direct;
        assert!(!can_create_invite(&crew));
        let mut slack = row(Network::Slack, ConversationKind::Channel);
        slack.rights.add_members = true;
        assert!(!can_create_invite(&slack));
        // The chat's own link is its owner's: only an admin who deals with the chat's people
        // may revoke it, whatever the right to add members says.
        assert!(!can_revoke_chat_link(&crew));
        crew.rights.manage_members = true;
        assert!(can_revoke_chat_link(&crew));
        assert!(!can_revoke_chat_link(&slack));
    }

    #[test]
    fn the_chats_own_link_comes_first_and_no_link_is_listed_twice_or_revoked() {
        let made = |link: &str, revoked: bool| protocol::ChatInviteLink { link: link.to_owned(), revoked, ..protocol::ChatInviteLink::default() };
        let own = "https://t.me/+crew_primary";
        let listed = invite_links(own, &[made(own, false), made("https://t.me/+second", false), made("https://t.me/+gone", true), made("", false)]);
        assert_eq!(listed, [own, "https://t.me/+second"]);
        // A public chat's address is no invite link: only the made ones are listed.
        assert_eq!(invite_links("https://t.me/fieldnotes", &[made("https://t.me/+second", false)]), ["https://t.me/+second"]);
        assert!(invite_links("", &[]).is_empty());
    }

    #[test]
    fn a_link_chatd_answers_about_joins_the_list_or_leaves_it_once_revoked() {
        let made = |link: &str, revoked: bool| protocol::ChatInviteLink { link: link.to_owned(), revoked, ..protocol::ChatInviteLink::default() };
        let first = made("https://t.me/+first", false);
        // A new link joins the ones listed, and the chat's own link stays.
        let mut own = "https://t.me/+own".to_owned();
        assert_eq!(link_answered(&mut own, vec![first.clone()], &made("https://t.me/+second", false)), [first.clone(), made("https://t.me/+second", false)]);
        assert_eq!(own, "https://t.me/+own");
        // Revoking one takes it out, and an answer about a revoked one nobody listed adds nothing.
        assert_eq!(link_answered(&mut own, vec![first.clone()], &made("https://t.me/+first", true)), Vec::<protocol::ChatInviteLink>::new());
        assert!(link_answered(&mut own, Vec::new(), &made("https://t.me/+first", true)).is_empty());
        assert_eq!(own, "https://t.me/+own");
        // The chat's own link being the one revoked, the pane forgets it too.
        assert!(link_answered(&mut own, Vec::new(), &made("https://t.me/+own", true)).is_empty());
        assert_eq!(own, "");
        // A link made again takes its older self's place.
        let again = made("https://t.me/+first", false);
        assert_eq!(link_answered(&mut own, vec![first, again.clone()], &again), [again]);
    }

    #[test]
    fn a_join_request_is_answered_with_the_one_request_and_called_by_name_or_id() {
        let crew = row(Network::Telegram, ConversationKind::Group).key;
        assert_eq!(
            join_request_answer(&crew, "u7002", true),
            protocol::Request::HandleJoinRequest { conversation: crew.clone(), user_id: Some("u7002".into()), approved: true, link: None }
        );
        assert_eq!(
            join_request_answer(&crew, "u7002", false),
            protocol::Request::HandleJoinRequest { conversation: crew, user_id: Some("u7002".into()), approved: false, link: None }
        );
        let named = protocol::JoinRequest { user_id: "u7002".into(), name: "Odalys Brandt".into(), ..Default::default() };
        assert_eq!(requester(&named), "Odalys Brandt");
        assert_eq!(requester(&protocol::JoinRequest { user_id: "u7003".into(), ..Default::default() }), "u7003");
    }
}
