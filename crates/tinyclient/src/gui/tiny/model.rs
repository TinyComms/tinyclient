//! What the server page shows, worked out from the community chatd read, with nothing drawn:
//! what this account may do, the channel list as rows, the member list in its groups, and the
//! person menu's items. Every rule that hides a control is here, so it is tested here.
//!
//! On a server that says nothing of its capabilities (an older tinyserver), every check falls
//! back to the saved role, as the page always did (`TinyCommunity::allowed` and `outranks`), and
//! nothing that needs a newer server is offered.

use protocol::{
    AccountKey, Call, TinyChannel, TinyCommunity, TinyLayoutGroup, TinyLayoutItem, TinyLayoutItemKind,
    TinyMember, TinyOverride, TinyRole, TinyRoom, TinySeat, TINY_DEAFEN_MEMBERS, TINY_DISCONNECT_MEMBERS,
    TINY_FEATURE_BANS, TINY_FEATURE_CATEGORIES, TINY_FEATURE_CHANNEL_LAYOUT,
    TINY_FEATURE_DIRECT_CALLS, TINY_FEATURE_INVITE_OPTIONS, TINY_FEATURE_ROLES, TINY_FEATURE_SERVER,
    TINY_FEATURE_TIMEOUTS, TINY_FEATURE_VOICE_MODERATION, TINY_MOVE_MEMBERS, TINY_MUTE_MEMBERS,
    TINY_VIEW_CHANNEL,
};
use std::collections::HashSet;

/// What this account may do on the server, as a whole.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct May {
    pub invite: bool,
    /// An invite can carry roles, a label, a use limit and an expiry.
    pub invite_options: bool,
    /// Roles may be put on an invite.
    pub invite_roles: bool,
    /// Never-expiring invites: owners and manage_server only.
    pub invite_forever: bool,
    pub read_invites: bool,
    pub make_room: bool,
    pub edit_room: bool,
    pub delete_room: bool,
    pub categories: bool,
    /// Rooms and categories can be dragged into a new order.
    pub layout: bool,
    pub edit_server: bool,
    pub manage_roles: bool,
    pub read_audit: bool,
    pub read_bans: bool,
    /// Email addresses are shown: what the server sends to those who manage people.
    pub see_email: bool,
    pub owner: bool,
}

pub fn may(community: &TinyCommunity) -> May {
    let can = |id: &str| community.allowed(id);
    let has = |feature: &str| community.has(feature);
    let owner = community.access.as_ref().map_or(community.role.eq_ignore_ascii_case("owner"), |access| access.owner);
    let manage_server = community.access.as_ref().is_some_and(|access| access.has(protocol::TINY_MANAGE_SERVER));
    May {
        invite: can("community.invites.create"),
        invite_options: can("community.invites.create") && has(TINY_FEATURE_INVITE_OPTIONS),
        invite_roles: can("community.invites.roles") && has(TINY_FEATURE_INVITE_OPTIONS) && has(TINY_FEATURE_ROLES),
        invite_forever: has(TINY_FEATURE_INVITE_OPTIONS) && (owner || manage_server),
        read_invites: can("community.invites.read"),
        make_room: can("community.rooms.create"),
        edit_room: can("community.rooms.rename"),
        delete_room: can("community.rooms.delete"),
        categories: has(TINY_FEATURE_CATEGORIES) && can("community.categories.manage"),
        layout: has(TINY_FEATURE_CATEGORIES) && can("community.categories.manage"),
        edit_server: has(TINY_FEATURE_SERVER) && can("community.server.edit"),
        manage_roles: can("community.members.role"),
        read_audit: can("community.audit.read"),
        read_bans: has(TINY_FEATURE_BANS) && can("community.bans.read"),
        see_email: can("community.members.remove") || can("community.members.role"),
        owner,
    }
}

/// How much of the server this account runs, worked out from what it may do and never from a role's
/// name: a custom "Wardens" role with kick and ban rights is a Moderator here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RoleTier {
    Member,
    Moderator,
    Admin,
    Owner,
}

impl RoleTier {
    pub fn label(self) -> &'static str {
        match self {
            RoleTier::Member => "Member",
            RoleTier::Moderator => "Moderator",
            RoleTier::Admin => "Admin",
            RoleTier::Owner => "Owner",
        }
    }
}

/// Owner; else Admin with any of the server, role, channel or bot powers; else Moderator with any
/// of kick, ban, timeout, voice moderation, reports or the audit log; else Member. A server from
/// before roles has only the saved role.
pub fn role_tier(community: &TinyCommunity) -> RoleTier {
    let Some(access) = community.access.as_ref() else {
        return match community.role.to_ascii_lowercase().as_str() {
            "owner" => RoleTier::Owner,
            "admin" => RoleTier::Admin,
            _ => RoleTier::Member,
        };
    };
    if access.owner {
        return RoleTier::Owner;
    }
    let any = |mask: u64| access.bits() & mask != 0;
    // Bots are managed with the server's own settings, so they ride on the server bit.
    if any(protocol::TINY_MANAGE_SERVER | protocol::TINY_MANAGE_ROLES | protocol::TINY_MANAGE_CHANNELS) {
        return RoleTier::Admin;
    }
    let moderation = protocol::TINY_KICK_MEMBERS
        | protocol::TINY_BAN_MEMBERS
        | protocol::TINY_TIMEOUT_MEMBERS
        | TINY_MUTE_MEMBERS
        | TINY_DEAFEN_MEMBERS
        | TINY_MOVE_MEMBERS
        | TINY_DISCONNECT_MEMBERS
        | protocol::TINY_MANAGE_REPORTS
        | protocol::TINY_VIEW_AUDIT_LOG;
    if any(moderation) {
        return RoleTier::Moderator;
    }
    RoleTier::Member
}

/// A name to show for someone, and their email when that is all there is to go by.
pub fn name_of(member: &TinyMember) -> String {
    if !member.display_name.trim().is_empty() {
        member.display_name.clone()
    } else if !member.email.is_empty() {
        member.email.clone()
    } else {
        "Someone".to_owned()
    }
}

pub fn name_by_id(community: &TinyCommunity, user_id: &str) -> String {
    community.member(user_id).map_or_else(|| "Someone".to_owned(), name_of)
}

/// The server's name: its own when it has one, else the host it is on.
pub fn server_name(community: &TinyCommunity, account_name: &str) -> String {
    community
        .server
        .as_ref()
        .map(|server| server.name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .or_else(|| Some(account_name.trim().to_owned()).filter(|name| !name.is_empty()))
        .unwrap_or_else(|| {
            let host = protocol::join_host(&community.origin);
            if host.is_empty() { "Tiny server".to_owned() } else { host }
        })
}

/// A member's roles, most senior first, `@everyone` left out.
pub fn roles_of<'a>(community: &'a TinyCommunity, member: &TinyMember) -> Vec<&'a TinyRole> {
    let mut roles: Vec<&TinyRole> = community.roles.iter().filter(|role| !role.default && member.roles.contains(&role.id)).collect();
    roles.sort_by_key(|role| std::cmp::Reverse(role.position));
    roles
}

/// The colour a member's name is drawn in: their most senior role that has one.
pub fn color_of(community: &TinyCommunity, member: &TinyMember) -> Option<u32> {
    roles_of(community, member).into_iter().find_map(|role| role.color.as_deref().and_then(hex))
}

/// `#RRGGBB` as a number, for `gpui::rgb`.
pub fn hex(color: &str) -> Option<u32> {
    let digits = color.trim().strip_prefix('#')?;
    (digits.len() == 6).then(|| u32::from_str_radix(digits, 16).ok()).flatten()
}

/// What a legacy server calls a role, in words.
pub fn role_word(role: &str) -> &'static str {
    match role.to_ascii_lowercase().as_str() {
        "owner" => "Owner",
        "admin" => "Admin",
        _ => "Member",
    }
}

pub fn is_owner(member: &TinyMember) -> bool {
    member.owner || member.role.eq_ignore_ascii_case("owner")
}

/// The role a direct conversation's header says. The most senior named role, else Owner, else
/// the legacy word on a server that has no roles of its own. `@everyone` is not said, and the
/// header never carries the member's email.
pub struct HeaderRole {
    pub name: String,
    pub color: Option<u32>,
}

pub fn header_role(community: &TinyCommunity, member: &TinyMember) -> Option<HeaderRole> {
    if let Some(role) = roles_of(community, member).into_iter().next() {
        return Some(HeaderRole { name: role.name.clone(), color: role.color.as_deref().and_then(hex) });
    }
    if is_owner(member) {
        return Some(HeaderRole { name: "Owner".to_owned(), color: None });
    }
    if community.roles.is_empty() {
        return Some(HeaderRole { name: role_word(&member.role).to_owned(), color: None });
    }
    None
}

/// The room someone's seat is in, and the seat.
pub fn seat_of<'a>(community: &'a TinyCommunity, user_id: &str) -> Option<(&'a TinyRoom, &'a TinySeat)> {
    community.rooms.iter().find_map(|room| room.participants.iter().find(|seat| seat.user_id == user_id).map(|seat| (room, seat)))
}

/// `3 of 12`, or `3` where the room has no limit of its own.
pub fn occupancy(room: &TinyRoom) -> String {
    match room.user_limit {
        0 => room.participants.len().to_string(),
        limit => format!("{} of {limit}", room.participants.len()),
    }
}

/// The chip after a voice channel's name: `"Empty"` (or `"Empty · up to 12"`), else `"3 in call"`
/// (or `"3 of 12"`).
pub fn channel_occupancy(room: &TinyRoom) -> String {
    match (room.participants.len(), room.user_limit) {
        (0, 0) => "Empty".to_owned(),
        (0, limit) => format!("Empty · up to {limit}"),
        (count, 0) => format!("{count} in call"),
        (count, limit) => format!("{count} of {limit}"),
    }
}

pub fn full(room: &TinyRoom) -> bool {
    room.user_limit > 0 && room.participants.len() >= room.user_limit as usize
}

/// Words for what is true of a seat beyond speaking, most serious first.
pub fn seat_states(seat: &TinySeat) -> Vec<&'static str> {
    let mut states = Vec::new();
    if seat.server_deafened {
        states.push("Server deafened");
    } else if seat.deafened {
        states.push("Deafened");
    }
    if seat.server_muted {
        states.push("Server muted");
    } else if seat.suppressed {
        states.push("Can't speak here");
    } else if seat.muted && !seat.deafened {
        states.push("Muted");
    }
    if seat.priority {
        states.push("Priority speaker");
    }
    states
}

/// Icon and words for a voice item. Both name the action the click will take, so a second look
/// shows the opposite of what is true now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceWords {
    pub icon: &'static str,
    pub label: &'static str,
}

pub fn local_mute_words(muted: bool) -> VoiceWords {
    if muted {
        VoiceWords { icon: "icons/volume-2.svg", label: "Unmute for me" }
    } else {
        VoiceWords { icon: "icons/volume-x.svg", label: "Mute for me" }
    }
}

pub fn server_mute_words(on: bool) -> VoiceWords {
    if on {
        VoiceWords { icon: "icons/mic.svg", label: "Server unmute" }
    } else {
        VoiceWords { icon: "icons/mic-off.svg", label: "Server mute" }
    }
}

pub fn server_deafen_words(on: bool) -> VoiceWords {
    if on {
        VoiceWords { icon: "icons/headphones.svg", label: "Server undeafen" }
    } else {
        VoiceWords { icon: "icons/headphone-off.svg", label: "Server deafen" }
    }
}

/// Draw a server mute or deafen on the seat before the page read that confirms it. A `None`
/// leaves that flag as it was.
pub fn draw_moderation(seat: &mut TinySeat, muted: Option<bool>, deafened: Option<bool>) {
    if let Some(muted) = muted {
        seat.server_muted = muted;
    }
    if let Some(deafened) = deafened {
        seat.server_deafened = deafened;
    }
}

/// Add `role_id` to the list, or take it off when it is already there.
pub fn draw_role(roles: &mut Vec<String>, role_id: &str) {
    if let Some(at) = roles.iter().position(|id| id == role_id) {
        roles.remove(at);
    } else {
        roles.push(role_id.to_owned());
    }
}

/// How many seats a voice channel lists in the sidebar before collapsing the rest under "+N more".
pub const SIDEBAR_SEAT_CAP: usize = 8;

/// One row of the channel list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// A category's header. `None` is the channels in no category, headed only when there are
    /// categories too. `key` is what folding remembers.
    Category { id: Option<String>, name: String, folded: bool, key: String, channels: usize },
    Channel { id: String },
    Room { id: String },
    Seat { room: String, user: String },
    /// Collapsible overflow row under a voice channel with more than [`SIDEBAR_SEAT_CAP`] seats.
    MoreSeats { room: String, hidden: usize, expanded: bool },
}

/// The key under which an uncategorized group folds.
pub const LOOSE: &str = "";
// Local folding keys on a phone. Never sent as category ids to the server.
const PHONE_TEXT: &str = "phone:text";
pub(super) const PHONE_VOICE: &str = "phone:voice";

enum Entry<'a> {
    Channel(&'a TinyChannel),
    Room(&'a TinyRoom),
}

impl<'a> Entry<'a> {
    fn position(&self) -> i32 {
        match self {
            Entry::Channel(ch) => ch.position,
            Entry::Room(room) => room.position,
        }
    }

    fn is_room(&self) -> bool {
        matches!(self, Entry::Room(_))
    }

    fn name(&self) -> &str {
        match self {
            Entry::Channel(ch) => &ch.name,
            Entry::Room(room) => &room.name,
        }
    }

    fn category_id(&self) -> &Option<String> {
        match self {
            Entry::Channel(ch) => &ch.category_id,
            Entry::Room(room) => &room.category_id,
        }
    }
}

/// The channel list in order: channels in no category first, then each category by its place.
/// On a server with `channel_layout`, text and voice channels share one position order (text
/// first on a tie, then name); without it, text channels sit above voice channels in each
/// category. A folded category keeps a voice room we sit in and any text channel with unread
/// messages visible.
pub fn lines(community: &TinyCommunity, folded: &HashSet<String>, mine: Option<&str>, unread: &HashSet<String>) -> Vec<Line> {
    lines_with_expanded(community, folded, &HashSet::new(), mine, unread)
}

/// Like [`lines`], with `expanded` rooms showing all seats instead of collapsing past
/// [`SIDEBAR_SEAT_CAP`].
pub fn lines_with_expanded(
    community: &TinyCommunity,
    folded: &HashSet<String>,
    expanded: &HashSet<String>,
    mine: Option<&str>,
    unread: &HashSet<String>,
) -> Vec<Line> {
    directory_lines(community, folded, expanded, mine, unread, false)
}

/// A room, then who is in it.
fn room_lines(room: &TinyRoom, expanded: &HashSet<String>, mine: Option<&str>, out: &mut Vec<Line>) {
    out.push(Line::Room { id: room.id.clone() });
    if room.participants.len() <= SIDEBAR_SEAT_CAP {
        for seat in &room.participants {
            out.push(Line::Seat { room: room.id.clone(), user: seat.user_id.clone() });
        }
    } else if expanded.contains(&room.id) {
        for seat in &room.participants {
            out.push(Line::Seat { room: room.id.clone(), user: seat.user_id.clone() });
        }
        out.push(Line::MoreSeats {
            room: room.id.clone(),
            hidden: room.participants.len() - SIDEBAR_SEAT_CAP,
            expanded: true,
        });
    } else {
        // Prioritize `mine` and active speakers in the collapsed preview.
        let mut priority: Vec<&TinySeat> = Vec::new();
        let mut others: Vec<&TinySeat> = Vec::new();
        for seat in &room.participants {
            if mine == Some(seat.user_id.as_str()) || seat.speaking {
                priority.push(seat);
            } else {
                others.push(seat);
            }
        }
        for seat in priority.into_iter().chain(others).take(SIDEBAR_SEAT_CAP) {
            out.push(Line::Seat { room: room.id.clone(), user: seat.user_id.clone() });
        }
        out.push(Line::MoreSeats {
            room: room.id.clone(),
            hidden: room.participants.len() - SIDEBAR_SEAT_CAP,
            expanded: false,
        });
    }
}

pub(super) fn directory_lines(
    community: &TinyCommunity,
    folded: &HashSet<String>,
    expanded: &HashSet<String>,
    mine: Option<&str>,
    unread: &HashSet<String>,
    phone: bool,
) -> Vec<Line> {
    let mixed = community.has(TINY_FEATURE_CHANNEL_LAYOUT);
    // On a phone the rooms with someone in them stand first, over every section: a list that
    // scrolls would keep them under the screen's edge.
    let lifted = |room: &TinyRoom| phone && !room.participants.is_empty();
    let mut entries: Vec<Entry<'_>> = community
        .channels
        .iter()
        .map(Entry::Channel)
        .chain(community.rooms.iter().filter(|room| !lifted(room)).map(Entry::Room))
        .collect();
    entries.sort_by(|a, b| {
        if mixed {
            a.position()
                .cmp(&b.position())
                .then_with(|| a.is_room().cmp(&b.is_room()))
                .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
        } else {
            a.is_room()
                .cmp(&b.is_room())
                .then_with(|| a.position().cmp(&b.position()))
                .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
        }
    });
    let mut categories: Vec<_> = community.categories.iter().collect();
    categories.sort_by_key(|category| category.position);
    let known = |id: &Option<String>| id.as_ref().is_some_and(|id| categories.iter().any(|category| &category.id == id));
    let mut out = Vec::new();
    for room in community.rooms.iter().filter(|room| lifted(room)) {
        room_lines(room, expanded, mine, &mut out);
    }
    let mut group = |id: Option<String>, name: String, members: &[&Entry<'_>], local: Option<&str>| {
        let key = id.clone().unwrap_or_else(|| local.unwrap_or(LOOSE).to_owned());
        let is_folded = folded.contains(&key);
        if id.is_some() || local.is_some() {
            out.push(Line::Category { id: id.clone(), name, folded: is_folded, key, channels: members.len() });
        }
        for &entry in members {
            match entry {
                Entry::Channel(ch) => {
                    if is_folded && !unread.contains(&ch.id) {
                        continue;
                    }
                    out.push(Line::Channel { id: ch.id.clone() });
                }
                Entry::Room(room) => {
                    let ours = mine.is_some_and(|me| room.participants.iter().any(|seat| seat.user_id == me));
                    if is_folded && !ours {
                        continue;
                    }
                    room_lines(room, expanded, mine, &mut out);
                }
            }
        }
    };
    let loose: Vec<&Entry<'_>> = entries.iter().filter(|entry| !known(entry.category_id())).collect();
    if categories.is_empty() {
        // Servers without custom placement already sort text before voice. Name
        // both sections on the phone, where the tab above is itself "Channels".
        if phone && !mixed && !loose.is_empty() {
            let (text, voice) = loose.split_at(loose.partition_point(|entry| !entry.is_room()));
            if !text.is_empty() {
                group(None, "Text channels".into(), text, Some(PHONE_TEXT));
            }
            if !voice.is_empty() {
                group(None, "Voice channels".into(), voice, Some(PHONE_VOICE));
            }
            return out;
        }
        // A server with no categories: one header over everything.
        group(None, "Channels".to_owned(), &loose, Some(LOOSE));
        return out;
    }
    if !loose.is_empty() {
        group(None, String::new(), &loose, None);
    }
    for category in categories {
        let inside: Vec<&Entry<'_>> = entries.iter().filter(|entry| entry.category_id().as_deref() == Some(category.id.as_str())).collect();
        // All of it stands above: its name over nothing would read as an empty section.
        if inside.is_empty() && community.rooms.iter().any(|room| lifted(room) && room.category_id.as_deref() == Some(category.id.as_str())) {
            continue;
        }
        group(Some(category.id.clone()), category.name.clone(), &inside, None);
    }
    out
}

/// The channel list's order as the server keeps it: the channels in no category, then each
/// category's, top first. What `TinyLayout` sends, whole.
pub fn layout_of(community: &TinyCommunity) -> Vec<TinyLayoutGroup> {
    let empty = HashSet::new();
    let order: Vec<TinyLayoutItem> = lines(community, &empty, None, &empty)
        .into_iter()
        .filter_map(|line| match line {
            Line::Channel { id } => Some(TinyLayoutItem { kind: TinyLayoutItemKind::Channel, id }),
            Line::Room { id } => Some(TinyLayoutItem { kind: TinyLayoutItemKind::Room, id }),
            _ => None,
        })
        .collect();
    let mut categories: Vec<_> = community.categories.iter().collect();
    categories.sort_by_key(|category| category.position);
    let known = |id: &Option<String>| id.as_ref().is_some_and(|id| categories.iter().any(|category| &category.id == id));
    let matches_group = |cat_id: &Option<String>, category: Option<&str>| match category {
        None => !known(cat_id),
        Some(category) => cat_id.as_deref() == Some(category),
    };
    let in_group = |category: Option<&str>| -> (Vec<String>, Vec<TinyLayoutItem>) {
        let items: Vec<TinyLayoutItem> = order
            .iter()
            .filter(|item| match item.kind {
                TinyLayoutItemKind::Channel => community.channels.iter().find(|ch| ch.id == item.id).is_some_and(|ch| matches_group(&ch.category_id, category)),
                TinyLayoutItemKind::Room => community.rooms.iter().find(|room| room.id == item.id).is_some_and(|room| matches_group(&room.category_id, category)),
            })
            .cloned()
            .collect();
        let room_ids = items
            .iter()
            .filter(|item| item.kind == TinyLayoutItemKind::Room)
            .map(|item| item.id.clone())
            .collect();
        (room_ids, items)
    };
    let (loose_rooms, loose_items) = in_group(None);
    let mut groups = vec![TinyLayoutGroup { category_id: None, room_ids: loose_rooms, items: loose_items }];
    groups.extend(categories.iter().map(|category| {
        let (room_ids, items) = in_group(Some(&category.id));
        TinyLayoutGroup { category_id: Some(category.id.clone()), room_ids, items }
    }));
    groups
}

/// Where a dragged text channel or voice room lands: just above `before`, or at the end of
/// `category` (`None` is the channels in no category).
pub fn move_item(
    mut groups: Vec<TinyLayoutGroup>,
    item: &TinyLayoutItem,
    category: Option<&str>,
    before: Option<&TinyLayoutItem>,
) -> Vec<TinyLayoutGroup> {
    for group in &mut groups {
        group.items.retain(|existing| existing != item);
        if item.kind == TinyLayoutItemKind::Room {
            group.room_ids.retain(|id| id != &item.id);
        }
    }
    if let Some(group) = groups.iter_mut().find(|group| group.category_id.as_deref() == category) {
        let at = before.and_then(|before| group.items.iter().position(|existing| existing == before)).unwrap_or(group.items.len());
        group.items.insert(at, item.clone());
        group.room_ids = group
            .items
            .iter()
            .filter(|entry| entry.kind == TinyLayoutItemKind::Room)
            .map(|entry| entry.id.clone())
            .collect();
    }
    groups
}

/// Where a dragged room lands: just above `before`, or at the end of `category` (`None` is the
/// rooms in no category).
pub fn move_room(groups: Vec<TinyLayoutGroup>, room: &str, category: Option<&str>, before: Option<&str>) -> Vec<TinyLayoutGroup> {
    let item = TinyLayoutItem { kind: TinyLayoutItemKind::Room, id: room.to_owned() };
    let before = before.map(|id| TinyLayoutItem { kind: TinyLayoutItemKind::Room, id: id.to_owned() });
    move_item(groups, &item, category, before.as_ref())
}

/// A dragged category lands just above `before`. The rooms in no category stay first.
pub fn move_category(mut groups: Vec<TinyLayoutGroup>, category: &str, before: &str) -> Vec<TinyLayoutGroup> {
    let Some(from) = groups.iter().position(|group| group.category_id.as_deref() == Some(category)) else {
        return groups;
    };
    let moved = groups.remove(from);
    let at = groups.iter().position(|group| group.category_id.as_deref() == Some(before)).unwrap_or(groups.len()).max(1);
    groups.insert(at, moved);
    groups
}

/// The page in a new order, before the server confirms it.
pub fn apply_layout(community: &mut TinyCommunity, groups: &[TinyLayoutGroup]) {
    for group in groups {
        if !group.items.is_empty() {
            for (position, item) in group.items.iter().enumerate() {
                match item.kind {
                    TinyLayoutItemKind::Channel => {
                        if let Some(ch) = community.channels.iter_mut().find(|ch| ch.id == item.id) {
                            ch.category_id = group.category_id.clone();
                            ch.position = position as i32;
                        }
                    }
                    TinyLayoutItemKind::Room => {
                        if let Some(room) = community.rooms.iter_mut().find(|room| room.id == item.id) {
                            room.category_id = group.category_id.clone();
                            room.position = position as i32;
                        }
                    }
                }
            }
        } else {
            for (position, id) in group.room_ids.iter().enumerate() {
                if let Some(room) = community.rooms.iter_mut().find(|room| &room.id == id) {
                    room.category_id = group.category_id.clone();
                    room.position = position as i32;
                }
            }
        }
    }
    for (position, id) in groups.iter().filter_map(|group| group.category_id.as_ref()).enumerate() {
        if let Some(category) = community.categories.iter_mut().find(|category| &category.id == id) {
            category.position = position as i32;
        }
    }
}

/// One group of the member list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub title: String,
    pub color: Option<u32>,
    pub people: Vec<String>,
    pub offline: bool,
}

/// The role overrides of a text or voice channel. `None`: `id` is neither, as a direct
/// conversation is, or the server has no roles to go by.
pub fn overrides_of<'a>(community: &'a TinyCommunity, id: &str) -> Option<&'a [TinyOverride]> {
    if community.roles.is_empty() {
        return None;
    }
    let text = community.channels.iter().find(|channel| channel.id == id).map(|channel| channel.overrides.as_slice());
    text.or_else(|| community.rooms.iter().find(|room| room.id == id).map(|room| room.overrides.as_slice()))
}

/// The member list: online people under their most senior role shown separately (in its
/// colour), owners first, then everyone else online as Members, then Offline. Without a live
/// socket nobody's presence is known, so everyone is listed as online would be. `query`
/// narrows by name or email. `channel`, a channel's [`overrides_of`], leaves only who can see it.
pub fn groups(community: &TinyCommunity, live: bool, query: &str, channel: Option<&[TinyOverride]>) -> Vec<Group> {
    let query = query.trim().to_lowercase();
    let online: HashSet<&str> = community.online.iter().map(String::as_str).collect();
    let mut hoisted: Vec<&TinyRole> = community.roles.iter().filter(|role| role.hoist && !role.default).collect();
    hoisted.sort_by_key(|role| std::cmp::Reverse(role.position));
    let legacy = community.roles.is_empty();
    let mut owners = Vec::new();
    let mut by_role: Vec<Vec<String>> = vec![Vec::new(); hoisted.len()];
    let mut admins = Vec::new();
    let mut rest = Vec::new();
    let mut offline = Vec::new();
    let mut members: Vec<&TinyMember> = community.members.iter().collect();
    members.sort_by_key(|member| name_of(member).to_lowercase());
    for member in members {
        if !query.is_empty() && !name_of(member).to_lowercase().contains(&query) && !member.email.to_lowercase().contains(&query) {
            continue;
        }
        if channel.is_some_and(|overrides| protocol::tiny_room_permissions(&community.roles, &member.roles, is_owner(member), overrides) & TINY_VIEW_CHANNEL == 0) {
            continue;
        }
        let id = member.user_id.clone();
        if live && !online.contains(member.user_id.as_str()) {
            offline.push(id);
            continue;
        }
        if is_owner(member) {
            owners.push(id);
        } else if legacy && member.role.eq_ignore_ascii_case("admin") {
            admins.push(id);
        } else if let Some(at) = hoisted.iter().position(|role| member.roles.contains(&role.id)) {
            by_role[at].push(id);
        } else {
            rest.push(id);
        }
    }
    let mut out = Vec::new();
    let mut push = |title: String, color: Option<u32>, people: Vec<String>, offline: bool| {
        if !people.is_empty() {
            out.push(Group { title, color, people, offline });
        }
    };
    push("Owner".to_owned(), None, owners, false);
    push("Admin".to_owned(), None, admins, false);
    for (role, people) in hoisted.iter().zip(by_role) {
        push(role.name.clone(), role.color.as_deref().and_then(hex), people, false);
    }
    push(if live { "Online".to_owned() } else { "Members".to_owned() }, None, rest, false);
    push("Offline".to_owned(), None, offline, true);
    out
}

/// A role in the person menu's Roles checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChoice {
    pub id: String,
    pub name: String,
    pub color: Option<u32>,
    pub on: bool,
}

/// What the person menu offers for one person. Items absent here are absent from the menu.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonMenu {
    pub me: bool,
    /// Direct call from the person menu: server advertises `direct_calls`, not me, not a bot.
    pub call: bool,
    /// Volume and Mute for me: anyone but ourselves.
    pub local: bool,
    /// Where they sit, if they do.
    pub room: Option<String>,
    pub server_mute: Option<bool>,
    pub server_deafen: Option<bool>,
    /// Rooms they can be moved to.
    pub move_to: Vec<(String, String)>,
    pub disconnect: bool,
    pub timeout: bool,
    pub timed_out: bool,
    /// Roles on a server with roles.
    pub roles: Vec<RoleChoice>,
    /// Owner, Admin, Member on an older server: the one to change to, with whether it is theirs.
    pub legacy_roles: Vec<(&'static str, bool)>,
    pub kick: bool,
    pub ban: bool,
}

impl PersonMenu {
    pub fn moderates(&self) -> bool {
        self.server_mute.is_some() || self.server_deafen.is_some() || !self.move_to.is_empty() || self.disconnect || self.timeout
    }

    pub fn manages(&self) -> bool {
        !self.roles.is_empty() || !self.legacy_roles.is_empty() || self.kick || self.ban
    }
}

fn legacy_role_change(caller: &str, target: &str, next: &str, owners: usize) -> bool {
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    if same(target, next) {
        return false;
    }
    if same(target, "owner") && owners <= 1 {
        return false;
    }
    if same(target, "owner") || same(next, "owner") {
        return same(caller, "owner");
    }
    if same(caller, "owner") {
        return true;
    }
    same(caller, "admin") && same(target, "member") && same(next, "admin")
}

/// True while this account is already in a call with `user_id`.
pub fn in_call_with(call: Option<&Call>, account: &AccountKey, user_id: &str) -> bool {
    call.is_some_and(|call| {
        call.conversation.account() == *account
            && call.participants.iter().any(|who| who.id == user_id)
    })
}

/// The person menu for `user_id`, from where this account stands.
pub fn person_menu(community: &TinyCommunity, user_id: &str) -> PersonMenu {
    let Some(target) = community.member(user_id) else {
        return PersonMenu::default();
    };
    let me = user_id == community.me;
    let above = community.outranks(target);
    let can = |id: &str| community.allowed(id);
    let seated = seat_of(community, user_id);
    let moderation = community.has(TINY_FEATURE_VOICE_MODERATION);
    let in_room = |room: &TinyRoom, bits: u64| community.access.as_ref().is_some_and(|access| access.has_in(room, bits));
    let call = !me && !target.role.eq_ignore_ascii_case("bot") && community.has(TINY_FEATURE_DIRECT_CALLS);
    let mut menu = PersonMenu { me, call, local: !me, room: seated.map(|(room, _)| room.id.clone()), ..PersonMenu::default() };
    if let Some((room, seat)) = seated.filter(|_| above) {
        if moderation && in_room(room, TINY_MUTE_MEMBERS) {
            menu.server_mute = Some(seat.server_muted);
        }
        if moderation && in_room(room, TINY_DEAFEN_MEMBERS) {
            menu.server_deafen = Some(seat.server_deafened);
        }
        if moderation && in_room(room, TINY_MOVE_MEMBERS) {
            menu.move_to = community
                .rooms
                .iter()
                .filter(|other| other.id != room.id && in_room(other, TINY_MOVE_MEMBERS))
                .map(|other| (other.id.clone(), other.name.clone()))
                .collect();
        }
        menu.disconnect = match &community.access {
            Some(_) => in_room(room, TINY_DISCONNECT_MEMBERS),
            None => can("community.calls.kick"),
        };
    }
    if above {
        menu.timeout = community.has(TINY_FEATURE_TIMEOUTS) && can("community.members.timeout");
        menu.timed_out = target.timeout_until.as_deref().and_then(protocol::tiny_unix).is_some_and(|until| until > crate::view::now());
        menu.kick = can("community.members.remove");
        menu.ban = community.has(TINY_FEATURE_BANS) && can("community.members.ban");
        if community.has(TINY_FEATURE_ROLES) && can("community.members.role") {
            let mut roles: Vec<&TinyRole> = community.roles.iter().filter(|role| !role.default).collect();
            roles.sort_by_key(|role| std::cmp::Reverse(role.position));
            menu.roles = roles
                .into_iter()
                .filter(|role| community.access.as_ref().is_some_and(|access| access.may_assign(role)))
                .map(|role| RoleChoice { id: role.id.clone(), name: role.name.clone(), color: role.color.as_deref().and_then(hex), on: target.roles.contains(&role.id) })
                .collect();
        }
    }
    if community.access.is_none() && can("community.members.role") && !me {
        let owners = community.members.iter().filter(|member| is_owner(member)).count();
        menu.legacy_roles = ["owner", "admin", "member"]
            .into_iter()
            .filter(|next| legacy_role_change(&community.role, &target.role, next, owners) || target.role.eq_ignore_ascii_case(next))
            .map(|next| (next, target.role.eq_ignore_ascii_case(next)))
            .collect();
        if menu.legacy_roles.iter().all(|(_, on)| *on) {
            menu.legacy_roles.clear();
        }
        // The only owner stays, whoever asks.
        if is_owner(target) && owners <= 1 {
            menu.kick = false;
        }
    }
    menu
}

/// The timeouts the menu offers, in seconds.
pub const TIMEOUTS: [(&str, i64); 6] = [("60 seconds", 60), ("5 minutes", 300), ("10 minutes", 600), ("1 hour", 3_600), ("1 day", 86_400), ("1 week", 604_800)];

/// Invite use limits: `None` is no limit.
pub const USES: [(&str, Option<u32>); 5] = [("1", Some(1)), ("5", Some(5)), ("10", Some(10)), ("25", Some(25)), ("No limit", None)];

/// Invite expiries in seconds: `None` is never.
pub const EXPIRIES: [(&str, Option<u32>); 5] = [("30 min", Some(1_800)), ("1 hour", Some(3_600)), ("1 day", Some(86_400)), ("7 days", Some(604_800)), ("Never", None)];

/// Ban lengths in days: `None` is for good.
pub const BANS: [(&str, Option<u32>); 4] = [("1 day", Some(1)), ("7 days", Some(7)), ("30 days", Some(30)), ("For good", None)];

/// What an invite does, in words, for the page that shows its code.
pub fn invite_terms(uses: Option<u32>, expiry: Option<u32>) -> String {
    let uses = match uses {
        Some(1) => "once".to_owned(),
        Some(n) => format!("{n} times"),
        None => "any number of times".to_owned(),
    };
    let expiry = match expiry {
        None => "never expires".to_owned(),
        Some(secs) => format!("for {}", span_words(i64::from(secs))),
    };
    format!("It works {uses}, {expiry}, and will not be shown again.")
}

/// `30 minutes`, `1 hour`, `7 days`.
pub fn span_words(secs: i64) -> String {
    let plural = |n: i64, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };
    match secs {
        s if s % 86_400 == 0 => plural(s / 86_400, "day"),
        s if s % 3_600 == 0 => plural(s / 3_600, "hour"),
        s if s % 60 == 0 => plural(s / 60, "minute"),
        s => plural(s, "second"),
    }
}

/// How long ago, or how far ahead, in a few words: `just now`, `5 min ago`, `in 3 days`.
pub fn relative(now: i64, then: i64) -> String {
    let delta = now - then;
    let (ahead, gap) = (delta < 0, delta.abs());
    let words = match gap {
        0..=59 => return if ahead { "in a moment".to_owned() } else { "just now".to_owned() },
        60..=3_599 => format!("{} min", gap / 60),
        3_600..=86_399 => format!("{} h", gap / 3_600),
        _ => {
            let days = gap / 86_400;
            if days == 1 { "1 day".to_owned() } else { format!("{days} days") }
        }
    };
    if ahead { format!("in {words}") } else { format!("{words} ago") }
}

/// A community with nothing in it, for the tests of the panes that read one.
#[cfg(test)]
pub(super) fn blank_community() -> TinyCommunity {
    TinyCommunity {
        role: "member".into(),
        members: vec![],
        invites: vec![],
        audit: vec![],
        origin: "https://tiny.example".into(),
        rooms: vec![],
        channels: vec![],
        online: vec![],
        media: "up".into(),
        capabilities: protocol::TinyCapabilities::default(),
        access: None,
        me: "me".into(),
        server: None,
        roles: vec![],
        categories: vec![],
        bans: vec![],
        provider: String::new(),
        new_devices: vec![],
        unavailable: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_sections_fold_independently_and_keep_the_servers_custom_order() {
        let mut server = legacy("member");
        server.channels.push(protocol::TinyChannel::new("chat", "lobby"));
        server.rooms = vec![TinyRoom::new("room", "games")];
        let rows = |server: &TinyCommunity, folded: &HashSet<String>| {
            directory_lines(server, folded, &HashSet::new(), None, &HashSet::new(), true)
        };
        assert!(matches!(&rows(&server, &HashSet::new())[..], [
            Line::Category { name: first, .. }, Line::Channel { .. },
            Line::Category { name: second, .. }, Line::Room { .. }
        ] if first == "Text channels" && second == "Voice channels"));
        let folded = HashSet::from([PHONE_VOICE.to_owned()]);
        assert!(matches!(&rows(&server, &folded)[..], [
            Line::Category { .. }, Line::Channel { .. }, Line::Category { folded: true, .. }
        ]));
        server.capabilities.features.push(TINY_FEATURE_CHANNEL_LAYOUT.into());
        server.channels[0].position = 2;
        assert!(matches!(&rows(&server, &folded)[..], [
            Line::Category { .. }, Line::Room { .. }, Line::Channel { .. }
        ]));
    }
    use protocol::{TinyAccess, TinyCapabilities, TinyCategory, TINY_ALL, TINY_EVERYONE_DEFAULT};

    #[test]
    fn a_phone_lists_the_live_rooms_first_and_only_there() {
        let mut server = legacy("member");
        let within = |room: TinyRoom, category: &str| TinyRoom { category_id: Some(category.into()), ..room };
        server.categories = vec![TinyCategory { id: "a".into(), name: "A".into(), position: 0 }, TinyCategory { id: "b".into(), name: "B".into(), position: 1 }];
        server.rooms = vec![within(TinyRoom::new("quiet", "quiet"), "a"), within(seated("live", &["u"]), "a"), within(seated("alone", &["v"]), "b")];
        let shown = |phone| {
            let lines = directory_lines(&server, &HashSet::from(["a".to_owned()]), &HashSet::new(), None, &HashSet::new(), phone);
            lines.into_iter().map(|line| match line { Line::Category { name, .. } => name, Line::Room { id } => id, Line::Seat { user, .. } => user, _ => "?".into() }).collect::<Vec<_>>()
        };
        assert_eq!(shown(true), ["live", "u", "alone", "v", "A"], "also out of a folded section, and a section left with nothing goes");
        assert_eq!(shown(false), ["A", "B", "alone", "v"]);
    }

    fn member(id: &str, name: &str, role: &str, roles: &[&str]) -> TinyMember {
        TinyMember {
            user_id: id.into(),
            display_name: name.into(),
            role: role.into(),
            owner: role == "owner",
            roles: roles.iter().map(|role| (*role).to_owned()).collect(),
            ..TinyMember::default()
        }
    }

    fn role(id: &str, name: &str, position: i32, hoist: bool) -> TinyRole {
        TinyRole { id: id.into(), name: name.into(), color: Some("#3FBF7A".into()), position, permissions: TINY_ALL, hoist, mentionable: false, default: position == 0, member_count: 0 }
    }

    fn seated(room: &str, people: &[&str]) -> TinyRoom {
        TinyRoom { participants: people.iter().map(|id| TinySeat { user_id: (*id).into(), ..TinySeat::default() }).collect(), ..TinyRoom::new(room, room) }
    }

    fn legacy(role: &str) -> TinyCommunity {
        TinyCommunity {
            role: role.into(),
            members: vec![member("own", "Olive", "owner", &[]), member("me", "Robin", role, &[]), member("adm", "Ada", "admin", &[]), member("mem", "Mo", "member", &[])],
            invites: vec![],
            audit: vec![],
            origin: "https://tiny.example".into(),
            rooms: vec![seated("lounge", &["mem", "me"]), seated("games", &[])],
            channels: Vec::new(),
            online: vec![],
            media: "up".into(),
            capabilities: TinyCapabilities::default(),
            access: None,
            me: "me".into(),
            server: None,
            roles: vec![],
            categories: vec![],
            bans: vec![],
            provider: String::new(),
            new_devices: Vec::new(),
            unavailable: Vec::new(),
        }
    }

    fn modern() -> TinyCommunity {
        let mut community = legacy("admin");
        community.capabilities = TinyCapabilities {
            version: "1".into(),
            features: ["server", "roles", "categories", "bans", "timeouts", "invite_options", "audit_query", "voice_moderation"].into_iter().map(str::to_owned).collect(),
            multi_video: None,
        };
        community.roles = vec![role("admin", "Admin", 3, true), role("mod", "Moderator", 2, true), role("crew", "Crew", 1, false), role("every", "@everyone", 0, false)];
        community.members = vec![
            member("own", "Olive", "owner", &[]),
            member("me", "Robin", "admin", &["admin"]),
            member("peer", "Pat", "admin", &["admin"]),
            member("mod", "Max", "member", &["mod", "crew"]),
            member("mem", "Mo", "member", &[]),
        ];
        community.access = Some(TinyAccess { owner: false, roles: vec!["admin".into()], permissions: TINY_ALL, rank: 3 });
        community.categories = vec![TinyCategory { id: "talk".into(), name: "Talk".into(), position: 1 }, TinyCategory { id: "play".into(), name: "Play".into(), position: 0 }];
        community.rooms = vec![
            TinyRoom { category_id: Some("talk".into()), position: 1, ..seated("lounge", &["mem", "me"]) },
            TinyRoom { category_id: Some("talk".into()), position: 0, ..seated("quiet", &[]) },
            TinyRoom { category_id: Some("play".into()), ..seated("games", &["mod"]) },
            seated("loose", &[]),
        ];
        community.online = vec!["own".into(), "me".into(), "mod".into(), "mem".into()];
        community
    }

    #[test]
    fn the_header_names_the_senior_role_and_leaves_everyone_and_the_email_out() {
        let community = modern();
        let role = header_role(&community, community.member("mod").unwrap()).unwrap();
        assert_eq!(role.name, "Moderator");
        assert_eq!(role.color, Some(0x3FBF7A));
        assert!(header_role(&community, community.member("mem").unwrap()).is_none());
        let owner = header_role(&community, community.member("own").unwrap()).unwrap();
        assert_eq!(owner.name, "Owner");
        let old = legacy("member");
        assert_eq!(header_role(&old, old.member("mem").unwrap()).unwrap().name, "Member");
        assert_eq!(header_role(&old, old.member("adm").unwrap()).unwrap().name, "Admin");
    }

    #[test]
    fn dragging_a_room_or_a_category_makes_the_whole_new_order() {
        let mut community = modern();
        let groups = layout_of(&community);
        let shape = |groups: &[TinyLayoutGroup]| groups.iter().map(|group| format!("{}:{}", group.category_id.as_deref().unwrap_or("-"), group.room_ids.join(","))).collect::<Vec<_>>();
        assert_eq!(shape(&groups), ["-:loose", "play:games", "talk:quiet,lounge"]);
        let moved = move_room(groups.clone(), "lounge", Some("play"), Some("games"));
        assert_eq!(shape(&moved), ["-:loose", "play:lounge,games", "talk:quiet"]);
        let moved = move_room(groups.clone(), "loose", Some("talk"), None);
        assert_eq!(shape(&moved), ["-:", "play:games", "talk:quiet,lounge,loose"]);
        let moved = move_category(groups, "talk", "play");
        assert_eq!(shape(&moved), ["-:loose", "talk:quiet,lounge", "play:games"]);
        apply_layout(&mut community, &moved);
        assert_eq!(shape(&layout_of(&community)), ["-:loose", "talk:quiet,lounge", "play:games"]);
    }

    #[test]
    fn the_channel_list_puts_loose_rooms_first_then_categories_in_order_and_seats_under_rooms() {
        let community = modern();
        let empty = HashSet::new();
        let lines = lines(&community, &empty, Some("me"), &empty);
        let shape: Vec<String> = lines
            .iter()
            .map(|line| match line {
                Line::Category { name, .. } => format!("# {name}"),
                Line::Channel { id } => format!("#{id}"),
                Line::Room { id } => id.clone(),
                Line::Seat { user, .. } => format!("  {user}"),
                Line::MoreSeats { hidden, .. } => format!("  +{hidden} more"),
            })
            .collect();
        assert_eq!(shape, ["loose", "# Play", "games", "  mod", "# Talk", "quiet", "lounge", "  mem", "  me"]);
        // Folded, a category keeps only the room we sit in.
        let folded = HashSet::from(["talk".to_owned(), "play".to_owned()]);
        let lines = super::lines(&community, &folded, Some("me"), &empty);
        assert!(lines.iter().any(|line| *line == Line::Room { id: "lounge".into() }));
        assert!(!lines.iter().any(|line| *line == Line::Room { id: "games".into() }));
        assert!(!lines.iter().any(|line| *line == Line::Room { id: "quiet".into() }));
    }

    #[test]
    fn an_older_server_has_one_header_over_every_room() {
        let community = legacy("member");
        let empty = HashSet::new();
        let lines = lines(&community, &empty, None, &empty);
        assert!(matches!(&lines[0], Line::Category { id: None, name, .. } if name == "Channels"));
        assert_eq!(lines.iter().filter(|line| matches!(line, Line::Room { .. })).count(), 2);
    }

    #[test]
    fn text_and_voice_channels_merge_under_categories_respecting_tie_rule_and_folding() {
        let mut community = modern();
        community.capabilities.features.push(TINY_FEATURE_CHANNEL_LAYOUT.into());
        community.channels = vec![
            TinyChannel { category_id: None, position: 0, ..TinyChannel::new("ch-loose", "announcements") },
            TinyChannel { category_id: Some("talk".into()), position: 1, ..TinyChannel::new("ch-tie", "general") },
            TinyChannel { category_id: Some("talk".into()), position: 2, ..TinyChannel::new("ch-after", "notes") },
            TinyChannel { category_id: Some("unknown-cat".into()), position: 5, ..TinyChannel::new("ch-orphan", "orphan") },
        ];
        let empty = HashSet::new();
        let out = lines(&community, &empty, Some("me"), &empty);
        let shape: Vec<String> = out
            .iter()
            .filter_map(|line| match line {
                Line::Category { name, channels, .. } => Some(format!("[{name}:{channels}]")),
                Line::Channel { id } => Some(format!("#{id}")),
                Line::Room { id } => Some(id.clone()),
                Line::Seat { .. } | Line::MoreSeats { .. } => None,
            })
            .collect();
        // Loose: ch-loose (pos 0, text) before loose (pos 0, room), then ch-orphan (pos 5, unknown cat).
        // Talk: quiet (pos 0, room), ch-tie (pos 1, text) before lounge (pos 1, room), ch-after (pos 2, text).
        assert_eq!(shape, ["#ch-loose", "loose", "#ch-orphan", "[Play:1]", "games", "[Talk:4]", "quiet", "#ch-tie", "lounge", "#ch-after"]);

        // Without channel_layout, text channels sit above voice channels in each category.
        let mut legacy_layout = community.clone();
        legacy_layout.capabilities.features.retain(|f| f != TINY_FEATURE_CHANNEL_LAYOUT);
        let out_legacy = lines(&legacy_layout, &empty, Some("me"), &empty);
        let talk_only: Vec<String> = out_legacy
            .iter()
            .skip_while(|line| !matches!(line, Line::Category { name, .. } if name == "Talk"))
            .skip(1)
            .filter_map(|line| match line {
                Line::Channel { id } => Some(format!("#{id}")),
                Line::Room { id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(talk_only, ["#ch-tie", "#ch-after", "quiet", "lounge"]);

        // Folded category keeps joined room ("lounge") AND unread text channel ("ch-after"), hiding read "ch-tie" and empty "quiet".
        let folded = HashSet::from(["talk".to_owned()]);
        let unread = HashSet::from(["ch-after".to_owned()]);
        let out_folded = lines(&community, &folded, Some("me"), &unread);
        assert!(out_folded.contains(&Line::Room { id: "lounge".into() }));
        assert!(out_folded.contains(&Line::Channel { id: "ch-after".into() }));
        assert!(!out_folded.contains(&Line::Channel { id: "ch-tie".into() }));
        assert!(!out_folded.contains(&Line::Room { id: "quiet".into() }));

        // Mixed layout_of, move_item, and apply_layout.
        let groups = layout_of(&community);
        let ch = TinyLayoutItem { kind: TinyLayoutItemKind::Channel, id: "ch-after".into() };
        let before = TinyLayoutItem { kind: TinyLayoutItemKind::Room, id: "games".into() };
        let moved = move_item(groups, &ch, Some("play"), Some(&before));
        let play = moved.iter().find(|g| g.category_id.as_deref() == Some("play")).unwrap();
        assert_eq!(play.items, vec![ch.clone(), before.clone()]);
        assert_eq!(play.room_ids, vec!["games".to_owned()]);
        apply_layout(&mut community, &moved);
        let updated = community.channels.iter().find(|c| c.id == "ch-after").unwrap();
        assert_eq!(updated.category_id.as_deref(), Some("play"));
        assert_eq!(updated.position, 0);
    }

    #[test]
    fn members_group_under_hoisted_roles_then_online_then_offline() {
        let mut community = modern();
        let groups = groups(&community, true, "", None);
        let titles: Vec<&str> = groups.iter().map(|group| group.title.as_str()).collect();
        assert_eq!(titles, ["Owner", "Admin", "Moderator", "Online", "Offline"]);
        assert_eq!(groups[2].people, ["mod"]);
        assert_eq!(groups[4].people, ["peer"]);
        assert!(groups[4].offline);
        // Without presence, nobody is offline.
        let titles: Vec<String> = super::groups(&community, false, "", None).into_iter().map(|group| group.title).collect();
        assert_eq!(titles, ["Owner", "Admin", "Moderator", "Members"]);
        // Searching keeps only who matches.
        community.members[4].email = "mo@example.com".into();
        let found = super::groups(&community, true, "EXAMPLE", None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].people, ["mem"]);
    }

    #[test]
    fn a_channels_members_are_the_ones_who_can_see_it() {
        let mut community = modern();
        let over = |role: &str, allow, deny| TinyOverride { role_id: role.into(), allow, deny };
        let secret = vec![over("every", 0, TINY_VIEW_CHANNEL), over("crew", TINY_VIEW_CHANNEL, 0)];
        community.channels = vec![TinyChannel { overrides: secret.clone(), ..TinyChannel::new("plans", "plans") }, TinyChannel::new("open", "open")];
        community.rooms[0].overrides = secret;
        // Offline, and allowed in: listed all the same.
        community.members[2].roles.push("crew".into());
        let seen = |id: &str| groups(&community, true, "", overrides_of(&community, id)).into_iter().flat_map(|group| group.people).collect::<Vec<_>>();
        assert_eq!(seen("plans"), ["own", "mod", "peer"], "the owner and the crew");
        assert_eq!(seen("lounge"), ["own", "mod", "peer"], "a voice channel too");
        assert_eq!(seen("open").len(), 5);
        assert_eq!(seen("a-direct").len(), 5, "no channel: the whole server");
        // A server from before roles says nothing of who sees what.
        community.roles.clear();
        assert!(overrides_of(&community, "plans").is_none());
    }

    #[test]
    fn the_person_menu_offers_only_what_rank_and_permission_allow() {
        let community = modern();
        let mo = person_menu(&community, "mem");
        assert!(mo.local);
        assert_eq!(mo.server_mute, Some(false));
        assert_eq!(mo.server_deafen, Some(false));
        assert_eq!(mo.move_to.len(), 3);
        assert!(mo.disconnect && mo.timeout && mo.kick && mo.ban);
        // Roles we may hand out are below our rank: not Admin.
        let names: Vec<&str> = mo.roles.iter().map(|role| role.name.as_str()).collect();
        assert_eq!(names, ["Moderator", "Crew"]);
        // Someone of our own rank, and the owner, are out of reach: no moderation at all.
        for peer in ["peer", "own"] {
            let menu = person_menu(&community, peer);
            assert!(!menu.moderates() && !menu.manages(), "{peer}");
            assert!(menu.local);
        }
        // Ourselves: no volume, no moderation.
        let me = person_menu(&community, "me");
        assert!(me.me && !me.local && !me.moderates() && !me.manages());
        // Without voice moderation on the server, mute, deafen and move are gone; disconnect stays.
        let mut older = community.clone();
        older.capabilities.features.retain(|feature| feature != "voice_moderation");
        let mo = person_menu(&older, "mem");
        assert!(mo.server_mute.is_none() && mo.server_deafen.is_none() && mo.move_to.is_empty());
        assert!(mo.disconnect);
        // A member with the default bits moderates nobody.
        let mut member = community.clone();
        member.access = Some(TinyAccess { owner: false, roles: vec![], permissions: TINY_EVERYONE_DEFAULT, rank: 0 });
        let mo = person_menu(&member, "mem");
        assert!(!mo.moderates() && !mo.manages());
    }

    #[test]
    fn an_older_server_offers_its_three_roles_kick_and_disconnect_by_the_saved_role() {
        let owner = legacy("owner");
        let mo = person_menu(&owner, "mem");
        assert!(mo.disconnect && mo.kick);
        assert!(!mo.ban && !mo.timeout && mo.server_mute.is_none());
        assert_eq!(mo.legacy_roles, [("owner", false), ("admin", false), ("member", true)]);
        let admin = legacy("admin");
        assert_eq!(person_menu(&admin, "mem").legacy_roles, [("admin", false), ("member", true)]);
        assert!(!person_menu(&admin, "adm").kick, "an admin does not remove another admin");
        assert!(!person_menu(&admin, "own").manages());
        let member = legacy("member");
        assert!(!person_menu(&member, "mem").manages());
        assert!(!person_menu(&member, "mem").disconnect);
    }

    #[test]
    fn what_may_be_done_follows_permissions_and_the_servers_features() {
        let modern = may(&modern());
        assert!(modern.invite && modern.invite_options && modern.invite_roles && modern.layout && modern.edit_server && modern.read_bans);
        assert!(modern.invite_forever && !modern.owner);
        let old = may(&legacy("owner"));
        assert!(old.invite && !old.invite_options && !old.layout && !old.edit_server && !old.read_bans && old.owner);
        let member = may(&legacy("member"));
        assert!(!member.invite && !member.make_room && !member.see_email);
    }

    #[test]
    fn rooms_seats_and_words() {
        let mut room = seated("r", &["a", "b", "c"]);
        assert_eq!(occupancy(&room), "3");
        room.user_limit = 3;
        assert_eq!(occupancy(&room), "3 of 3");
        assert!(full(&room));
        let seat = TinySeat { muted: true, server_muted: true, priority: true, ..TinySeat::default() };
        assert_eq!(seat_states(&seat), ["Server muted", "Priority speaker"]);
        let seat = TinySeat { muted: true, deafened: true, ..TinySeat::default() };
        assert_eq!(seat_states(&seat), ["Deafened"]);
        assert_eq!(hex("#3FBF7A"), Some(0x3fbf7a));
        assert_eq!(hex("green"), None);
        assert_eq!(invite_terms(Some(1), Some(604_800)), "It works once, for 7 days, and will not be shown again.");
        assert_eq!(invite_terms(None, None), "It works any number of times, never expires, and will not be shown again.");
        assert_eq!(relative(1_000, 1_000 - 300), "5 min ago");
        assert_eq!(relative(0, 3 * 86_400), "in 3 days");
        assert_eq!(server_name(&legacy("member"), ""), "tiny.example");
    }

    #[test]
    fn voice_menu_words_name_the_action_the_click_will_take() {
        assert_eq!(local_mute_words(false), VoiceWords { icon: "icons/volume-x.svg", label: "Mute for me" });
        assert_eq!(local_mute_words(true), VoiceWords { icon: "icons/volume-2.svg", label: "Unmute for me" });
        assert_eq!(server_mute_words(false), VoiceWords { icon: "icons/mic-off.svg", label: "Server mute" });
        assert_eq!(server_mute_words(true), VoiceWords { icon: "icons/mic.svg", label: "Server unmute" });
        assert_eq!(server_deafen_words(false), VoiceWords { icon: "icons/headphone-off.svg", label: "Server deafen" });
        assert_eq!(server_deafen_words(true), VoiceWords { icon: "icons/headphones.svg", label: "Server undeafen" });
    }

    #[test]
    fn a_moderation_click_is_drawn_before_the_server_confirms_it() {
        let mut seat = TinySeat { server_muted: false, server_deafened: true, ..TinySeat::default() };
        draw_moderation(&mut seat, Some(true), None);
        assert!(seat.server_muted && seat.server_deafened, "a mute leaves deafen as it was");
        draw_moderation(&mut seat, None, Some(false));
        assert!(seat.server_muted && !seat.server_deafened);
        let mut roles = vec!["mod".to_owned()];
        draw_role(&mut roles, "crew");
        draw_role(&mut roles, "mod");
        assert_eq!(roles, ["crew"]);
    }

    #[test]
    fn channel_header_says_empty_instead_of_zero_in_call() {
        let mut empty = seated("r", &[]);
        assert_eq!(channel_occupancy(&empty), "Empty");
        empty.user_limit = 12;
        assert_eq!(channel_occupancy(&empty), "Empty · up to 12");

        let mut busy = seated("r", &["a", "b", "c"]);
        assert_eq!(channel_occupancy(&busy), "3 in call");
        busy.user_limit = 12;
        assert_eq!(channel_occupancy(&busy), "3 of 12");
    }

    #[test]
    fn person_menu_offers_call_only_with_direct_calls_for_non_bot_others() {
        let mut c = modern();
        assert!(!person_menu(&c, "mem").call, "no direct_calls feature yet");
        c.capabilities.features.push(TINY_FEATURE_DIRECT_CALLS.into());
        assert!(person_menu(&c, "mem").call, "other member on capable server");
        assert!(!person_menu(&c, "me").call, "never self");
        c.members.push(member("bot1", "Helper", "bot", &[]));
        assert!(!person_menu(&c, "bot1").call, "never a bot");

        let account = AccountKey { network: protocol::Network::Tiny, account: "srv".into() };
        let call: Call = serde_json::from_value(serde_json::json!({
            "conversation": protocol::Key::new(&account, "d1"),
            "state": "joined",
            "participants": [{"id": "mem", "name": "Member", "muted": false, "deafened": false, "speaking": false}],
            "muted": false,
            "deafened": false,
            "joined": 0,
            "engine_linked": false,
            "video": []
        }))
        .expect("call");
        assert!(in_call_with(Some(&call), &account, "mem"));
        assert!(!in_call_with(Some(&call), &account, "other"));
        assert!(!in_call_with(None, &account, "mem"));
    }

    #[test]
    fn sidebar_collapses_large_voice_rooms_and_expands_on_demand() {
        let mut community: TinyCommunity = serde_json::from_value(serde_json::json!({
            "role": "member",
            "members": [],
            "invites": [],
            "audit": [],
            "me": "u39"
        }))
        .unwrap();
        let mut room = TinyRoom::new("big", "Town Hall");
        for i in 0..40 {
            room.participants.push(TinySeat {
                user_id: format!("u{i}"),
                speaking: i == 30,
                ..TinySeat::default()
            });
        }
        community.rooms.push(room);

        let collapsed = lines_with_expanded(&community, &HashSet::new(), &HashSet::new(), Some("u39"), &HashSet::new());
        let seat_lines: Vec<&str> = collapsed
            .iter()
            .filter_map(|line| match line {
                Line::Seat { user, .. } => Some(user.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(seat_lines.len(), SIDEBAR_SEAT_CAP);
        assert!(seat_lines.contains(&"u30"), "speaking seat prioritized in collapsed sidebar");
        assert!(seat_lines.contains(&"u39"), "own seat prioritized in collapsed sidebar");
        assert!(collapsed.contains(&Line::MoreSeats {
            room: "big".into(),
            hidden: 40 - SIDEBAR_SEAT_CAP,
            expanded: false,
        }));

        let mut expanded_set = HashSet::new();
        expanded_set.insert("big".to_owned());
        let expanded = lines_with_expanded(&community, &HashSet::new(), &expanded_set, Some("u39"), &HashSet::new());
        let expanded_seats = expanded.iter().filter(|line| matches!(line, Line::Seat { .. })).count();
        assert_eq!(expanded_seats, 40);
        assert!(expanded.contains(&Line::MoreSeats {
            room: "big".into(),
            hidden: 40 - SIDEBAR_SEAT_CAP,
            expanded: true,
        }));
    }

    #[test]
    fn role_tier_comes_from_what_is_allowed() {
        let mut community = modern();
        assert_eq!(role_tier(&community), RoleTier::Admin);
        community.access = Some(TinyAccess { owner: true, roles: vec![], permissions: 0, rank: 9 });
        assert_eq!(role_tier(&community), RoleTier::Owner);
        // A custom role named anything, holding only kick and timeout, is a moderator.
        community.access = Some(TinyAccess { owner: false, roles: vec!["wardens".into()], permissions: TINY_EVERYONE_DEFAULT | protocol::TINY_KICK_MEMBERS | protocol::TINY_TIMEOUT_MEMBERS, rank: 1 });
        assert_eq!(role_tier(&community), RoleTier::Moderator);
        community.access = Some(TinyAccess { owner: false, roles: vec!["admin".into()], permissions: TINY_EVERYONE_DEFAULT | protocol::TINY_VIEW_AUDIT_LOG, rank: 1 });
        assert_eq!(role_tier(&community), RoleTier::Moderator);
        community.access = Some(TinyAccess { owner: false, roles: vec!["crew".into()], permissions: TINY_EVERYONE_DEFAULT, rank: 0 });
        assert_eq!(role_tier(&community), RoleTier::Member);
        // The role called "Admin" does not make an admin; its permissions do.
        community.access = Some(TinyAccess { owner: false, roles: vec!["admin".into()], permissions: TINY_EVERYONE_DEFAULT | protocol::TINY_MANAGE_ROLES, rank: 3 });
        assert_eq!(role_tier(&community), RoleTier::Admin);
        assert!(RoleTier::Owner > RoleTier::Admin && RoleTier::Admin > RoleTier::Moderator && RoleTier::Moderator > RoleTier::Member);
        assert_eq!(RoleTier::Moderator.label(), "Moderator");
    }

    #[test]
    fn role_tier_on_a_legacy_server_is_the_saved_role() {
        assert_eq!(role_tier(&legacy("owner")), RoleTier::Owner);
        assert_eq!(role_tier(&legacy("admin")), RoleTier::Admin);
        assert_eq!(role_tier(&legacy("member")), RoleTier::Member);
    }
}
