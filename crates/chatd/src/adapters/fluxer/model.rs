//! What a Fluxer gateway and API send, as the types tinyclient already reads.
//!
//! Fluxer's objects are close to Discord's: the same field names, the same permission bits, the
//! same way to write a mention. So they are read into the Discord adapter's types, after the few
//! differences are taken out here. Nothing Fluxer sends may end a connection by its shape: what
//! does not read is left out, and said in the log without its content.

use crate::adapters::discord::model::{self, Channel, GuildEmoji, GuildSticker, Member, Overwrite, Posted, Role, User};
use crate::adapters::discord::ready::{header, kind_of, one_line, place, thread_read_only, timeout_reason};
use crate::store::ConversationRow;
use protocol::{CallSupport, ConversationKind, ConversationRights, Group, Notify, SpaceRights};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// A link to a page, listed among a server's channels. tinyclient has no row for one.
pub(super) const LINK: u64 = 998;
/// The account's own notes, a conversation with nobody else in it.
pub(super) const NOTES: u64 = 999;

/// `value` as `T`. A null field is one that is not there: Fluxer writes both for the same thing.
pub(super) fn read<T: DeserializeOwned>(value: &Value) -> Option<T> {
    let mut value = value.clone();
    strip(&mut value);
    match serde_json::from_value(value) {
        Ok(read) => Some(read),
        Err(err) => {
            // The kind of trouble, never the value it was found in.
            tracing::debug!("chatd: Fluxer: something was not read: {:?} at column {}", err.classify(), err.column());
            None
        }
    }
}

/// Every entry of a list that reads.
pub(super) fn list<T: DeserializeOwned>(value: &Value) -> Vec<T> {
    value.as_array().into_iter().flatten().filter_map(read).collect()
}

fn strip(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|_, field| !field.is_null());
            fields.values_mut().for_each(strip);
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}

/// An id as text, however it was written.
pub(super) fn id(value: &Value) -> String {
    match value {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => String::new(),
    }
}

/// A channel, unless it is one of the kinds only Fluxer has.
pub(super) fn channel(value: &Value) -> Option<Channel> {
    match value["type"].as_u64()? {
        LINK | NOTES => None,
        kind if kind > u64::from(u8::MAX) => None,
        _ => read(value).filter(|channel: &Channel| super::safe_id(&channel.id)),
    }
}

/// A message, with what Fluxer spells its own way spelled as Discord does.
pub(super) fn posted(value: &Value) -> Option<Posted> {
    let mut plain = value.clone();
    strip(&mut plain);
    respell(&mut plain, 0);
    match serde_json::from_value::<Posted>(plain) {
        Ok(posted) => Some(posted),
        // One part of a shape nobody knew of must not lose the words.
        Err(_) => {
            let part = |name: &str| value[name].clone();
            let kept = json!({"id": part("id"), "channel_id": part("channel_id"), "guild_id": part("guild_id"), "author": part("author"),
                "content": part("content"), "type": part("type"), "flags": part("flags"), "nonce": part("nonce"), "edited_timestamp": part("edited_timestamp"),
                "mentions": part("mentions"), "mention_everyone": part("mention_everyone")});
            read(&kept)
        }
    }
    .filter(|posted| super::safe_id(&posted.id))
}

/// How deep a message is looked into: a forward of a reply, and no further.
const DEPTH: u8 = 3;

fn respell(message: &mut Value, depth: u8) {
    if let Some(stickers) = message["stickers"].as_array() {
        let items: Vec<Value> = stickers.iter().map(|sticker| json!({"id": sticker["id"], "name": sticker["name"].as_str().unwrap_or_default(), "format_type": 1})).collect();
        message["sticker_items"] = Value::Array(items);
    }
    for file in message["attachments"].as_array_mut().into_iter().flatten() {
        whole_seconds(file);
    }
    for embed in message["embeds"].as_array_mut().into_iter().flatten() {
        for part in ["image", "thumbnail", "video"] {
            if embed[part].is_object() {
                whole_seconds(&mut embed[part]);
            }
        }
    }
    if depth >= DEPTH {
        if let Some(fields) = message.as_object_mut() {
            fields.remove("message_snapshots");
            fields.remove("referenced_message");
        }
        return;
    }
    for snapshot in message["message_snapshots"].as_array_mut().into_iter().flatten() {
        let mut flat = snapshot.take();
        // Ids here, people on a message of its own.
        if let Some(fields) = flat.as_object_mut() {
            fields.remove("mentions");
        }
        respell(&mut flat, depth + 1);
        *snapshot = json!({"message": flat});
    }
    if message["referenced_message"].is_object() {
        respell(&mut message["referenced_message"], depth + 1);
    }
    // Indexing a map for what it does not hold adds a null there.
    strip(message);
}

fn whole_seconds(media: &mut Value) {
    if let Some(duration) = media["duration"].as_f64() {
        media["duration_secs"] = json!(duration);
    }
}

/// What the user chose to be told of, in one server or in the direct conversations.
#[derive(Debug, Clone, Default)]
pub(super) struct Quiet {
    /// When the mute ends: `i64::MAX` for one that does not.
    pub muted: Option<i64>,
    /// 0 everything, 1 mentions, 2 nothing, 3 whatever the server chose.
    pub level: u8,
    pub suppress_everyone: bool,
    pub suppress_roles: bool,
    pub hide_muted: bool,
    pub channels: HashMap<String, Override>,
    /// The overrides as Fluxer wrote them. A change sends them all again, and what is left out
    /// is lost, so nothing is dropped for being unknown here.
    pub raw: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Override {
    pub muted: Option<i64>,
    pub level: u8,
    pub collapsed: bool,
}

const INHERIT: u8 = 3;

fn muted(settings: &Value) -> Option<i64> {
    let on = settings["muted"].as_bool().unwrap_or(false);
    on.then(|| settings["mute_config"]["end_time"].as_str().and_then(model::iso_seconds).unwrap_or(i64::MAX))
}

fn level(settings: &Value) -> u8 {
    settings["message_notifications"].as_u64().and_then(|level| u8::try_from(level).ok()).filter(|level| *level <= INHERIT).unwrap_or(INHERIT)
}

impl Quiet {
    pub(super) fn read(settings: &Value) -> Quiet {
        let on = |name: &str| settings[name].as_bool().unwrap_or(false);
        let raw = settings["channel_overrides"].as_object().cloned().unwrap_or_default();
        let channels = raw
            .iter()
            .map(|(id, one)| (id.clone(), Override { muted: muted(one), level: level(one), collapsed: one["collapsed"].as_bool().unwrap_or(false) }))
            .collect();
        Quiet {
            muted: muted(settings),
            level: level(settings),
            suppress_everyone: on("suppress_everyone"),
            suppress_roles: on("suppress_roles"),
            hide_muted: on("hide_muted_channels"),
            channels,
            raw,
        }
    }

    pub(super) fn server_muted(&self, now: i64) -> bool {
        self.muted.is_some_and(|until| until > now)
    }

    /// Whether a channel is quiet by its own mute, its category's, or its server's.
    pub(super) fn mutes(&self, channel: &str, parent: Option<&str>, now: i64) -> bool {
        let own = |id: &str| self.channels.get(id).and_then(|one| one.muted).is_some_and(|until| until > now);
        self.server_muted(now) || own(channel) || parent.is_some_and(own)
    }

    /// What one channel tells of, after the mutes and what it inherits.
    pub(super) fn notify(&self, channel: &str, parent: Option<&str>, default: u8, now: i64) -> Notify {
        if self.mutes(channel, parent, now) {
            return Notify::Nothing;
        }
        let own = |id: &str| self.channels.get(id).map(|one| one.level).filter(|level| *level != INHERIT);
        let level = own(channel).or_else(|| parent.and_then(own)).or((self.level != INHERIT).then_some(self.level)).unwrap_or(default);
        match level {
            1 => Notify::Mentions,
            2 => Notify::Nothing,
            _ => Notify::All,
        }
    }

    /// When the next mute runs out, if one does.
    pub(super) fn next_end(&self, now: i64) -> Option<i64> {
        let ends = self.channels.values().filter_map(|one| one.muted).chain(self.muted);
        ends.filter(|until| *until > now && *until < i64::MAX).min()
    }
}

/// One server, as much of it as rows are made from.
#[derive(Debug, Clone, Default)]
pub(super) struct GuildInfo {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub owner: String,
    pub joined: i64,
    /// What a channel nobody chose a level for tells of.
    pub default_level: u8,
    pub roles: HashMap<u64, Role>,
    pub my_roles: Vec<u64>,
    pub nick: String,
    /// Until when we may not speak here.
    pub timed_out: Option<i64>,
    /// Categories and channels, and the threads we follow.
    pub channels: Vec<Channel>,
    pub emojis: Vec<GuildEmoji>,
    pub stickers: Vec<GuildSticker>,
    pub quiet: Quiet,
    /// Looked at without having joined it: nothing in it is unread.
    pub visiting: bool,
}

fn stickers(value: &Value) -> Vec<GuildSticker> {
    list(value)
}

impl GuildInfo {
    /// A server from READY or GUILD_CREATE, where its own fields are under `properties`.
    pub(super) fn read(value: &Value, me: &str) -> Option<GuildInfo> {
        let id = id(&value["id"]);
        if !super::safe_id(&id) {
            return None;
        }
        let mut info = GuildInfo { id, default_level: 0, ..GuildInfo::default() };
        info.describe(if value["properties"].is_object() { &value["properties"] } else { value });
        info.joined = value["joined_at"].as_str().and_then(model::iso_seconds).unwrap_or(0);
        info.visiting = value["visiting"].as_bool().unwrap_or(false);
        for role in list::<Role>(&value["roles"]) {
            info.roles.insert(model::number(&role.id), role);
        }
        let threads = value["threads"].as_array().into_iter().flatten().filter_map(channel);
        info.channels = value["channels"].as_array().into_iter().flatten().filter_map(channel).chain(threads).collect();
        info.emojis = list(&value["emojis"]);
        info.stickers = stickers(&value["stickers"]);
        if let Some(mine) = value["members"].as_array().into_iter().flatten().find(|member| member["user"]["id"] == me) {
            info.mine(mine);
        }
        Some(info)
    }

    /// The fields a GUILD_UPDATE carries. One it does not name stays as it was.
    pub(super) fn describe(&mut self, value: &Value) {
        if let Some(name) = value["name"].as_str() {
            self.name = name.to_owned();
        }
        if let Some(icon) = value.get("icon") {
            self.icon = icon.as_str().map(str::to_owned);
        }
        if let Some(owner) = value["owner_id"].as_str() {
            self.owner = owner.to_owned();
        }
        if let Some(level) = value["default_message_notifications"].as_u64() {
            self.default_level = u8::try_from(level).unwrap_or(0).min(2);
        }
    }

    /// Our own membership.
    pub(super) fn mine(&mut self, value: &Value) {
        let Some(member) = read::<Member>(value) else { return };
        self.my_roles = member.roles.iter().map(|role| model::number(role)).collect();
        self.nick = member.nick.unwrap_or_default();
        self.timed_out = member.communication_disabled_until.as_deref().and_then(model::iso_seconds);
    }

    pub(super) fn emojis_from(&mut self, value: &Value) {
        self.emojis = list(value);
    }

    pub(super) fn stickers_from(&mut self, value: &Value) {
        self.stickers = stickers(value);
    }

    pub(super) fn channel(&self, id: &str) -> Option<&Channel> {
        self.channels.iter().find(|channel| channel.id == id)
    }

    /// Puts a channel in, or in the place of the one with its id. True when it was not here.
    pub(super) fn put(&mut self, channel: Channel) -> bool {
        match self.channels.iter_mut().find(|known| known.id == channel.id) {
            Some(known) => {
                // An update can leave out who we are in a thread; that did not change.
                let member = known.member.take();
                *known = channel;
                known.member = known.member.take().or(member);
                false
            }
            None => {
                self.channels.push(channel);
                true
            }
        }
    }

    /// Takes a channel out, and the threads under it, which Fluxer does not name. All their ids.
    pub(super) fn remove(&mut self, id: &str) -> Vec<String> {
        let gone: Vec<String> = self
            .channels
            .iter()
            .filter(|channel| channel.id == id || (channel.is_thread() && channel.parent_id.as_deref() == Some(id)))
            .map(|channel| channel.id.clone())
            .collect();
        self.channels.retain(|channel| !gone.contains(&channel.id));
        gone
    }

    fn silenced(&self, now: i64) -> Option<i64> {
        self.timed_out.filter(|until| *until > now)
    }

    /// What we may do in the server as a whole.
    pub(super) fn base(&self, me: &str) -> u64 {
        if self.owner == me {
            return u64::MAX;
        }
        let everyone = model::number(&self.id);
        let held = self.roles.iter().filter(|(id, _)| **id == everyone || self.my_roles.contains(id));
        let bits = held.fold(0, |bits, (_, role)| bits | role.permissions);
        if bits & model::ADMINISTRATOR != 0 { u64::MAX } else { bits }
    }

    /// What we may do in one channel. A thread has its parent's.
    pub(super) fn permissions(&self, me: &str, channel: &Channel) -> u64 {
        let parent = channel.is_thread().then(|| channel.parent_id.as_deref().and_then(|parent| self.channel(parent))).flatten();
        let mine: Vec<String> = self.my_roles.iter().map(u64::to_string).collect();
        protocol::discord_perms::effective_permissions(self.owner == me, self.base(me), me, &self.id, &mine, &overwrites(&parent.unwrap_or(channel).permission_overwrites))
    }

    pub(super) fn can_view(&self, me: &str, channel: &Channel) -> bool {
        self.permissions(me, channel) & model::VIEW_CHANNEL != 0
    }

    fn private(&self, channel: &Channel) -> bool {
        let everyone = self.roles.get(&model::number(&self.id)).map_or(0, |role| role.permissions);
        let allowed = protocol::discord_perms::effective_permissions(false, everyone, "", &self.id, &[], &overwrites(&channel.permission_overwrites));
        allowed & model::VIEW_CHANNEL == 0
    }

    pub(super) fn space_rights(&self, me: &str, now: i64) -> SpaceRights {
        let perms = self.base(me);
        let may = |bits: u64| self.silenced(now).is_none() && perms & bits != 0;
        // Only what the adapter serves: a button is drawn for what is said here.
        SpaceRights {
            owner: self.owner == me,
            kick_members: may(model::KICK_MEMBERS),
            ban_members: may(model::BAN_MEMBERS),
            timeout_members: may(model::MODERATE_MEMBERS),
            ..SpaceRights::default()
        }
    }

    /// The server's rows and headers, in the order the tree draws them.
    pub(super) fn tree(&self, me: &str, max_file: u64, voice: bool, now: i64) -> (Vec<Group>, Vec<ConversationRow>) {
        let categories: HashMap<&str, &Channel> = self.channels.iter().filter(|channel| channel.kind == model::CATEGORY).map(|channel| (channel.id.as_str(), channel)).collect();
        let mut rows: Vec<ConversationRow> = Vec::new();
        for channel in self.channels.iter().filter(|channel| channel.kind != model::CATEGORY && !channel.is_thread()) {
            if self.can_view(me, channel) {
                rows.extend(self.row(me, channel, &categories, max_file, voice, now));
            }
        }
        let parents: HashMap<String, (Option<String>, i32, ConversationRights, bool, bool)> =
            rows.iter().map(|row| (row.id.clone(), (row.group.clone(), row.position, row.rights, row.age_restricted, row.kind == ConversationKind::Forum))).collect();
        let mut under: HashMap<&str, i32> = HashMap::new();
        for thread in self.channels.iter().filter(|channel| channel.is_thread() && channel.member.is_some()) {
            let Some((parent, (group, position, _, _, forum))) = thread.parent_id.as_deref().and_then(|parent| parents.get_key_value(parent)) else { continue };
            // A forum's posts are read in the forum, and an archived thread has left the tree.
            if *forum || thread.thread_metadata.as_ref().is_some_and(|thread| thread.archived) {
                continue;
            }
            let Some(row) = self.thread(me, thread, &parents[parent], now) else { continue };
            let nth = under.entry(parent).or_insert(0);
            *nth = (*nth + 1).min(99);
            rows.push(ConversationRow { group: group.clone(), position: position + *nth, ..row });
        }
        let used: HashSet<&str> = rows.iter().filter_map(|row| row.group.as_deref()).collect();
        let groups = categories.values().filter(|category| used.contains(category.id.as_str())).map(|category| {
            let quiet = self.quiet.channels.get(&category.id).copied().unwrap_or_default();
            Group { collapsed: quiet.collapsed, muted: quiet.muted.is_some_and(|until| until > now), ..header(&category.id, category.name.as_deref().unwrap_or(""), category.position) }
        });
        (groups.collect(), rows)
    }

    /// A thread outside the tree: one somebody made, or one of a forum's posts.
    pub(super) fn thread_row(&self, me: &str, thread: &Channel, parent: &protocol::Conversation, now: i64) -> Option<ConversationRow> {
        self.thread(me, thread, &(None, 0, parent.rights, parent.age_restricted, false), now)
    }

    fn thread(&self, me: &str, thread: &Channel, parent: &(Option<String>, i32, ConversationRights, bool, bool), now: i64) -> Option<ConversationRow> {
        let mut rights = parent.2;
        let silenced = self.silenced(now);
        rights.add_members = silenced.is_none() && (rights.send_in_threads || rights.manage_threads);
        rights.rename = silenced.is_none() && (rights.manage_threads || thread.owner_id.as_deref() == Some(me));
        rights.slowmode_exempt = self.permissions(me, thread) & BYPASS_SLOWMODE != 0;
        let state = thread.thread_metadata.clone().unwrap_or_default();
        let (read_only, read_only_reason) = thread_read_only(silenced, now, state.locked, &rights);
        Some(ConversationRow {
            parent: Some(thread.parent_id.clone()?),
            // A thread started from a message has that message's id.
            root: Some(thread.id.clone()),
            private: thread.kind == model::PRIVATE_THREAD,
            read_only,
            read_only_reason,
            rights,
            slowmode_seconds: thread.rate_limit_per_user,
            locked: state.locked,
            age_restricted: thread.nsfw || parent.3,
            filing: Some(crate::store::Filing { followed: thread.member.is_some(), archived: state.archived, ..crate::store::Filing::default() }),
            ..ConversationRow::new(&thread.id, ConversationKind::Thread, thread.name.clone().unwrap_or_else(|| "Thread".to_owned()))
        })
    }

    fn row(&self, me: &str, channel: &Channel, categories: &HashMap<&str, &Channel>, max_file: u64, voice: bool, now: i64) -> Option<ConversationRow> {
        let kind = kind_of(channel)?;
        let category = channel.parent_id.as_deref().and_then(|parent| categories.get(parent));
        let perms = self.permissions(me, channel);
        let silenced = self.silenced(now);
        let written = matches!(kind, ConversationKind::Channel | ConversationKind::Announcement | ConversationKind::Forum);
        let may = |bits: u64| silenced.is_none() && perms & bits != 0;
        let rights = ConversationRights {
            voice_mute: channel.is_voice() && may(model::MUTE_MEMBERS),
            voice_deafen: channel.is_voice() && may(model::DEAFEN_MEMBERS),
            voice_move: channel.is_voice() && may(model::MOVE_MEMBERS),
            pin: may(model::PIN_MESSAGES),
            delete_others: may(model::MANAGE_MESSAGES),
            create_public_threads: written && may(model::CREATE_PUBLIC_THREADS),
            create_private_threads: kind == ConversationKind::Channel && may(model::CREATE_PRIVATE_THREADS),
            send_in_threads: may(model::SEND_MESSAGES_IN_THREADS),
            manage_threads: may(model::MANAGE_THREADS),
            slowmode_exempt: perms & BYPASS_SLOWMODE != 0,
            create_invite: may(model::CREATE_INSTANT_INVITE),
            ..ConversationRights::default()
        };
        let room = channel.is_voice();
        // A stage has speakers and an audience, which the voice engine does not know yet.
        let call = room && channel.kind == model::VOICE && voice && may(model::CONNECT);
        Some(ConversationRow {
            group: category.map(|category| category.id.clone()),
            position: place(category.map(|category| category.position), room, channel.position),
            call: if call { CallSupport::Native } else { CallSupport::None },
            limit: if room { channel.user_limit } else { 0 },
            topic: one_line(channel.topic.as_deref()),
            read_only: silenced.is_some() || (written && perms & model::SEND_MESSAGES == 0),
            read_only_reason: silenced.map(|until| timeout_reason(until, now)).unwrap_or_default(),
            rights,
            private: self.private(channel) || (room && perms & model::CONNECT == 0),
            max_file_bytes: max_file,
            slowmode_seconds: channel.rate_limit_per_user,
            age_restricted: channel.nsfw,
            ..ConversationRow::new(&channel.id, kind, channel.name.clone().unwrap_or_else(|| "channel".to_owned()))
        })
    }
}

/// Fluxer's own: may write at any pace in slow mode. Managing the channel is not enough there.
const BYPASS_SLOWMODE: u64 = 1 << 52;

fn overwrites(all: &[Overwrite]) -> Vec<protocol::ChannelOverwrite> {
    all.iter()
        .map(|one| protocol::ChannelOverwrite {
            id: one.id.clone(),
            kind: if one.member { protocol::OverwriteTargetKind::Member } else { protocol::OverwriteTargetKind::Role },
            name: String::new(),
            allow: one.allow,
            deny: one.deny,
            ..protocol::ChannelOverwrite::default()
        })
        .collect()
}

/// `name#1234`, or the name alone where the instance does not tell people apart by a number.
pub(super) fn handle(user: &User, tags: bool) -> String {
    if tags && !user.discriminator.is_empty() && user.discriminator.bytes().any(|digit| digit != b'0') {
        format!("{}#{}", user.username, user.discriminator)
    } else {
        user.username.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Value {
        json!({"id": "9", "properties": {"id": "9", "name": "Workshop", "icon": null, "owner_id": "1", "default_message_notifications": 1},
            "roles": [{"id": "9", "name": "@everyone", "permissions": "3148800", "position": 0}, {"id": "7", "name": "Staff", "permissions": "8192", "position": 1}],
            "channels": [
                {"id": "20", "type": 4, "name": "Work", "position": 0},
                {"id": "21", "type": 0, "name": "plans", "position": 1, "parent_id": "20", "last_message_id": null, "topic": null},
                {"id": "22", "type": 0, "name": "staff", "position": 0, "parent_id": "20", "permission_overwrites": [{"id": "9", "type": 0, "allow": "0", "deny": "1024"}, {"id": "7", "type": 0, "allow": "1024", "deny": "0"}]},
                {"id": "23", "type": 2, "name": "Talk", "position": 0, "parent_id": "20", "user_limit": 5},
                {"id": "24", "type": 998, "name": "Site", "url": "https://example.com"},
                {"id": "25", "type": 4, "name": "Hidden", "position": 1},
                {"id": "26", "type": 0, "name": "secret", "parent_id": "25", "permission_overwrites": [{"id": "9", "type": 0, "allow": "0", "deny": "1024"}]}],
            "members": [{"user": {"id": "2"}, "nick": null, "roles": []}], "joined_at": "2026-01-01T00:00:00.000Z"})
    }

    #[test]
    fn a_servers_tree_holds_what_this_account_may_see() {
        let mut info = GuildInfo::read(&server(), "2").unwrap();
        assert_eq!((info.name.as_str(), info.owner.as_str()), ("Workshop", "1"));
        let (groups, rows) = info.tree("2", 5, true, 0);
        assert_eq!(groups.iter().map(|group| group.name.as_str()).collect::<Vec<_>>(), ["Work"], "a category with nothing to see is not drawn");
        let titles: Vec<&str> = rows.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(titles, ["plans", "Talk"], "a link is no conversation, and a hidden channel is not listed");
        let talk = &rows[1];
        assert_eq!((talk.call, talk.limit, talk.kind), (CallSupport::Native, 5, ConversationKind::Voice));
        info.my_roles = vec![7];
        let (_, rows) = info.tree("2", 5, false, 0);
        let staff = rows.iter().find(|row| row.title == "staff").expect("a role opens it");
        assert!(staff.private && staff.rights.delete_others);
        assert_eq!(rows.iter().find(|row| row.title == "Talk").unwrap().call, CallSupport::None, "an instance with no voice offers no call");
    }

    #[test]
    fn a_time_out_locks_the_server_and_says_for_how_long() {
        let mut info = GuildInfo::read(&server(), "2").unwrap();
        info.timed_out = Some(7200);
        let (_, rows) = info.tree("2", 5, true, 0);
        assert!(rows[0].read_only && rows[0].read_only_reason.contains("2 hours"));
        assert_eq!(rows[1].call, CallSupport::None);
    }

    #[test]
    fn a_channel_that_goes_takes_its_threads() {
        let mut info = GuildInfo::read(&server(), "2").unwrap();
        info.put(channel(&json!({"id": "30", "type": 11, "parent_id": "21", "name": "aside", "member": {"flags": 0}})).unwrap());
        assert!(info.tree("2", 5, true, 0).1.iter().any(|row| row.title == "aside" && row.parent.as_deref() == Some("21")));
        assert!(!info.put(channel(&json!({"id": "30", "type": 11, "parent_id": "21", "name": "renamed"})).unwrap()));
        assert!(info.channel("30").unwrap().member.is_some(), "an update that does not say it keeps that we follow it");
        assert_eq!(info.remove("21"), ["21", "30"]);
    }

    #[test]
    fn mutes_and_levels_come_from_a_map_that_is_kept_whole() {
        let quiet = Quiet::read(&json!({"muted": false, "message_notifications": 1, "channel_overrides": {
            "21": {"muted": true, "mute_config": {"end_time": "1970-01-01T01:00:00.000Z"}, "message_notifications": 3, "collapsed": false},
            "22": {"muted": false, "message_notifications": 0, "collapsed": false, "later": "kept"}}}));
        assert!(quiet.mutes("21", None, 0) && !quiet.mutes("21", None, 3601));
        assert!(quiet.mutes("29", Some("21"), 0), "a category's mute holds its channels");
        assert_eq!(quiet.next_end(0), Some(3600));
        assert_eq!((quiet.notify("22", None, 0, 0), quiet.notify("23", None, 0, 0)), (Notify::All, Notify::Mentions));
        assert_eq!(quiet.raw["22"]["later"], "kept");
    }

    #[test]
    fn a_message_is_read_with_fluxers_spelling() {
        let message = posted(&json!({"id": "100", "channel_id": "21", "type": 0, "flags": 0, "content": "", "author": {"id": "3", "username": "ana", "global_name": null, "discriminator": "0420"},
            "stickers": [{"id": "5", "name": "wave", "animated": true}], "attachments": [{"id": "7", "filename": "a.ogg", "url": null, "size": 3, "duration": 12}],
            "message_reference": {"type": 1, "channel_id": "1", "message_id": "99"}, "message_snapshots": [{"type": 0, "content": "first", "mentions": ["2"], "timestamp": "x"}]}))
        .unwrap();
        assert_eq!(message.sticker_items[0].name, "wave");
        assert_eq!(message.attachments.as_ref().unwrap()[0].duration_secs, 12.);
        assert_eq!(message.message_snapshots[0].message.content.as_deref(), Some("first"));
    }

    #[test]
    fn a_part_of_an_unknown_shape_does_not_lose_the_words() {
        let message = posted(&json!({"id": "100", "channel_id": "21", "content": "still here", "author": {"id": "3", "username": "ana"}, "embeds": "surprise"})).unwrap();
        assert_eq!(message.content.as_deref(), Some("still here"));
        assert!(posted(&json!({"id": "../x", "channel_id": "21"})).is_none());
        assert!(posted(&json!(null)).is_none());
    }
}
