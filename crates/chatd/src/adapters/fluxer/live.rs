//! What the gateway says, into chatd: the whole state once (READY), then each change.

use super::super::discord::content::{Files, Names};
use super::super::discord::model::{seconds, Posted, Relationship, VoiceState};
use super::content::{self, person, Place};
use super::model::{self, id, read};
use super::*;
use crate::store::{ChannelCounts, ConversationRow, FolderRow, SpaceRow};
use neptunium_model::gateway::payload::outgoing::{GuildSubscriptionRequest, LazyRequest, OutgoingGatewayMessage, RequestGuildMembers};
use neptunium_model::id::{marker::{ChannelMarker, GuildMarker, UserMarker}, Id};
use protocol::{CallSupport, Conversation, ConversationKind, MediaFile, Message, Notify, Reaction, Special};
use std::collections::BTreeMap;
use std::time::Instant;

/// Rows of a member list the gateway sends at a time.
pub(super) const BLOCK: u32 = 100;
/// Messages looked at when the names of the people who wrote them come.
const RENAMED: usize = 100;
/// People the gateway is asked about at once.
const ASK: usize = 100;
/// How long somebody types for after they are said to.
const TYPING: i64 = 10;

/// One server channel's member list, as far as it was asked for.
#[derive(Debug, Default)]
pub(super) struct List {
    pub guild: String,
    pub channel: String,
    /// `online`, `offline` or a role's id, and how many are under it.
    pub groups: Vec<(String, u32)>,
    /// By row, where each group's heading is a row too.
    pub rows: BTreeMap<u32, (User, Seat, String)>,
    pub heard: bool,
    /// Blocks asked for.
    pub blocks: Vec<u32>,
}

impl List {
    /// Takes the gateway's word for a range of rows.
    fn sync(&mut self, update: &Value) {
        self.heard = true;
        self.groups = update["groups"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|group| (id(&group["id"]), group["count"].as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32))
            .collect();
        for op in update["ops"].as_array().into_iter().flatten().filter(|op| op["op"] == "SYNC") {
            let start = op["range"][0].as_u64().unwrap_or(0).min(1 << 24) as u32;
            let end = op["range"][1].as_u64().unwrap_or(0).min(1 << 24) as u32;
            self.rows.retain(|row, _| !(start..=end).contains(row));
            for (at, item) in op["items"].as_array().into_iter().flatten().take(BLOCK as usize * 2).enumerate() {
                let member = &item["member"];
                let row = start + at as u32;
                // An answer to what is no longer looked at.
                if !self.blocks.contains(&(row / BLOCK)) {
                    continue;
                }
                let Some(user) = read::<User>(&member["user"]) else { continue };
                self.rows.insert(row, (user, seat(member), member["presence"]["status"].as_str().unwrap_or_default().to_owned()));
            }
        }
    }

    /// The row the `nth` person is on: one more for each heading above them.
    pub(super) fn row(&self, nth: u32) -> Option<u32> {
        let mut people = 0;
        for (heading, (_, count)) in (1u32..).zip(&self.groups) {
            people += count;
            if nth < people {
                return Some(nth + heading);
            }
        }
        None
    }
}

fn seat(member: &Value) -> Seat {
    let roles = member["roles"].as_array().into_iter().flatten().map(|role| number(&id(role))).collect();
    Seat { nick: member["nick"].as_str().unwrap_or_default().to_owned(), roles }
}

pub(super) fn guild_id(text: &str) -> Option<Id<GuildMarker>> {
    Some(number(text)).filter(|id| *id > 0).map(Id::from)
}

pub(super) fn channel_id(text: &str) -> Option<Id<ChannelMarker>> {
    Some(number(text)).filter(|id| *id > 0).map(Id::from)
}

/// Names for the ids in a message, from what is known of the account and the message itself.
struct Lookup<'a> {
    fluxer: &'a Fluxer,
    guild: Option<&'a str>,
    mentions: &'a [User],
}

impl Names for Lookup<'_> {
    fn user(&self, id: &str) -> Option<String> {
        let state = lock(&self.fluxer.state);
        let nick = self.guild.and_then(|guild| state.seats.get(guild)?.get(id)).map(|seat| seat.nick.clone()).filter(|nick| !nick.is_empty());
        nick.or_else(|| state.users.get(id).cloned()).or_else(|| self.mentions.iter().find(|user| user.id == id).map(|user| user.name().to_owned()))
    }

    fn role(&self, id: &str) -> Option<String> {
        let state = lock(&self.fluxer.state);
        state.guilds.get(self.guild?)?.roles.get(&number(id)).map(|role| role.name.clone())
    }

    fn channel(&self, id: &str) -> Option<String> {
        self.fluxer.ctx.known(id).ok().flatten().map(|row| row.title)
    }

    fn space(&self, id: &str) -> Option<String> {
        lock(&self.fluxer.state).guilds.get(id).map(|info| info.name.clone())
    }

    /// Discord is another place.
    fn discord_links(&self) -> bool {
        false
    }
}

impl State {
    /// Keeps a name. A friend's nickname, put here with the relationships, stays.
    pub(super) fn name(&mut self, user: &User) -> String {
        if let Some(name) = self.users.get(&user.id) {
            if self.relations.contains_key(&user.id) {
                return name.clone();
            }
        }
        let name = user.name().to_owned();
        if self.users.len() < KEEP || self.users.contains_key(&user.id) {
            self.users.insert(user.id.clone(), name.clone());
        }
        name
    }

    fn sit(&mut self, guild: &str, person: &str, seat: Seat) {
        let seats = self.seats.entry(guild.to_owned()).or_default();
        if seats.len() < KEEP || seats.contains_key(person) {
            seats.insert(person.to_owned(), seat);
        }
    }

    /// The server a channel or a thread is in.
    pub(super) fn guild_of(&self, channel: &str) -> Option<String> {
        self.threads.get(channel).cloned().or_else(|| self.guilds.values().find(|info| info.channel(channel).is_some()).map(|info| info.id.clone()))
    }

    /// The colour of somebody's name in a server: their highest role that has one.
    pub(super) fn color(&self, guild: &str, roles: &[u64]) -> Option<u32> {
        let info = self.guilds.get(guild)?;
        let held = roles.iter().filter_map(|role| info.roles.get(role)).filter(|role| role.color != 0);
        held.max_by_key(|role| (role.position, std::cmp::Reverse(number(&role.id)))).map(|role| role.color)
    }

    /// Whether everything written in a conversation reaches this session as it is written.
    pub(super) fn told_all(&self, guild: Option<&str>) -> bool {
        guild.is_none_or(|guild| !self.large.contains(guild) || self.watched.as_ref().is_some_and(|(watched, _)| watched == guild))
    }
}

/// Where a channel stands: read up to where, and whether something came after.
struct Marker {
    read: u64,
    mentions: u32,
}

impl Fluxer {
    /// The first thing a new session hears: the account, whole.
    pub(super) fn ready(&self, ready: &Value) -> Result<(), Failure> {
        let home = self.home()?;
        let site = &home.site;
        let me = read::<User>(&ready["user"]).ok_or("Fluxer's first answer was not one tinyclient reads")?;
        if me.id != self.me {
            return Err(Failure::SignedOut("This session belongs to another account. Sign in again.".to_owned()));
        }
        let users: HashMap<String, User> = model::list::<User>(&ready["users"]).into_iter().map(|user| (user.id.clone(), user)).collect();
        let settings = &ready["user_settings"];
        let premium = ready["user"]["premium_type"].as_u64().unwrap_or(0) > 0;
        {
            let mut state = lock(&self.state);
            let voice = std::mem::take(&mut state.voice);
            *state = State { premium, status: settings["status"].as_str().unwrap_or("online").to_owned(), voice: voice.reconnected(), ..State::default() };
            state.users.insert(me.id.clone(), me.name().to_owned());
            for one in ready["user_guild_settings"].as_array().into_iter().flatten() {
                if one["guild_id"].is_null() || one["guild_id"] == "@me" {
                    state.quiet_directs = Quiet::read(one);
                }
            }
            state.notes = ready["notes"].as_object().into_iter().flatten().filter_map(|(id, note)| Some((id.clone(), note.as_str()?.to_owned()))).take(KEEP).collect();
        }
        lock(&self.session).id = Zeroizing::new(ready["session_id"].as_str().unwrap_or_default().to_owned());
        self.ctx.drop_ephemeral()?;
        self.ctx.media(&site.avatar(&me).into_iter().collect::<Vec<_>>())?;
        self.ctx.people(&[person(site, &me, None)])?;
        self.ctx.describe(me.name(), &me.id)?;
        let (text, file) = if premium { (site.premium_text_limit, site.premium_max_file) } else { (site.text_limit, site.max_file) };
        self.ctx.capabilities(capabilities(text, file, site.max_files, premium || site.global_emoji));

        let mut read_states: HashMap<String, Marker> = HashMap::new();
        for one in ready["read_states"].as_array().into_iter().flatten() {
            read_states.insert(id(&one["id"]), Marker { read: number(&id(&one["last_message_id"])), mentions: one["mention_count"].as_u64().unwrap_or(0) as u32 });
        }
        self.relations(&ready["relationships"], &users, site)?;
        self.directs(&ready["private_channels"], &users, &read_states, site)?;

        let settings_of: HashMap<String, Quiet> = ready["user_guild_settings"].as_array().into_iter().flatten().map(|one| (id(&one["guild_id"]), Quiet::read(one))).collect();
        self.folders(&settings["guild_folders"], ready["guilds"].as_array().map_or(&[], Vec::as_slice))?;
        for guild in ready["guilds"].as_array().into_iter().flatten() {
            if guild["unavailable"].as_bool() == Some(true) {
                continue;
            }
            let quiet = settings_of.get(&id(&guild["id"])).cloned().unwrap_or_default();
            self.guild(guild, Some(quiet), Some(&users), Some(&read_states))?;
        }
        self.spaces()?;
        self.record_folders(&settings["guild_folders"])?;
        self.levels();
        for presence in ready["presences"].as_array().into_iter().flatten() {
            self.presence(presence);
        }
        self.own_status(settings);
        Ok(())
    }

    fn relations(&self, relationships: &Value, users: &HashMap<String, User>, site: &Site) -> rusqlite::Result<()> {
        let (mut people, mut files, mut relations) = (Vec::new(), Vec::new(), Vec::new());
        for relationship in model::list::<Relationship>(relationships) {
            let id = relationship.person().to_owned();
            let Some(user) = relationship.user.as_ref().or_else(|| users.get(&id)) else { continue };
            let row = person(site, user, relationship.nickname.as_deref());
            let mut state = lock(&self.state);
            state.users.insert(id.clone(), row.name.clone());
            state.relations.insert(id.clone(), relationship.relation());
            drop(state);
            files.extend(site.avatar(user));
            people.push(row);
            relations.push((id, relationship.relation()));
        }
        self.ctx.media(&files)?;
        self.ctx.people(&people)?;
        self.ctx.relations(&relations)
    }

    fn directs(&self, channels: &Value, users: &HashMap<String, User>, read_states: &HashMap<String, Marker>, site: &Site) -> rusqlite::Result<()> {
        let now = crate::hub::now();
        if site.notes {
            let mut row = ConversationRow::new(&self.me, ConversationKind::Direct, "Personal notes");
            row.special = Special::Saved;
            row.rights.pin = true;
            row.max_file_bytes = self.max_file(site);
            self.ctx.conversation(&row)?;
        }
        for channel in channels.as_array().into_iter().flatten().filter_map(model::channel) {
            let Some(row) = self.direct(&channel, users, site)? else { continue };
            let last = channel.last_message_id.as_deref().filter(|id| !id.is_empty());
            // With no marker, what was written since the conversation began is new.
            let marker = read_states.get(&channel.id);
            let read = marker.map_or_else(|| number(&channel.id), |marker| marker.read);
            let behind = last.is_some_and(|last| number(last) > read);
            // Every message somebody writes to us counts as one that names us.
            let unread = if behind { marker.map_or(1, |marker| marker.mentions.max(1)) } else { 0 };
            if let Some(last) = last {
                self.ctx.note_newest(&row, last)?;
            }
            let read_to = marker.filter(|marker| marker.read > 0).map(|marker| marker.read.to_string());
            self.ctx.counts(&row, unread, 0, read_to.as_deref(), last.map_or(0, seconds))?;
            let muted = lock(&self.state).quiet_directs.mutes(&row, None, now);
            self.ctx.muted(&row, muted)?;
        }
        Ok(())
    }

    /// Records a direct or group conversation, and answers its id.
    pub(super) fn direct(&self, channel: &Channel, users: &HashMap<String, User>, site: &Site) -> rusqlite::Result<Option<String>> {
        use super::super::discord::model::{group_icon, DM, GROUP_DM};
        let kind = match channel.kind {
            DM => ConversationKind::Direct,
            GROUP_DM => ConversationKind::Group,
            _ => return Ok(None),
        };
        let by_id = channel.recipient_ids.iter().filter_map(|id| users.get(id));
        let people: Vec<&User> = channel.recipients.iter().chain(by_id).filter(|user| user.id != self.me && safe_id(&user.id)).collect();
        let (mut rows, mut files, mut names) = (Vec::new(), Vec::new(), Vec::new());
        for user in &people {
            let name = lock(&self.state).name(user);
            files.extend(site.avatar(user));
            rows.push(person(site, user, Some(&name)));
            names.push(name);
        }
        let mut row = ConversationRow::new(&channel.id, kind, names.join(", "));
        row.call = if site.voice { CallSupport::Native } else { CallSupport::None };
        row.rights.pin = true;
        row.max_file_bytes = self.max_file(site);
        let named = channel.name.as_deref().is_some_and(|name| !name.is_empty());
        if kind == ConversationKind::Direct {
            let Some(peer) = people.first() else { return Ok(None) };
            row.peer = Some(peer.id.clone());
            row.avatar = site.avatar(peer).map(|(file, _)| file.id);
            row.bot = peer.bot;
            if peer.system {
                row.special = Special::Service;
                row.read_only = true;
                row.rights.pin = false;
                row.call = CallSupport::None;
            }
        } else {
            if named {
                row.title = channel.name.clone().unwrap_or_default();
            } else if names.is_empty() {
                row.title = "Group".to_owned();
            }
            if let Some((file, url)) = channel.icon.as_deref().and_then(|hash| group_icon(&channel.id, hash)).and_then(|icon| site.file(icon)) {
                row.avatar = Some(file.id.clone());
                files.push((file, url));
            }
            row.rights.add_members = true;
            row.rights.rename = true;
            row.rights.remove_members = channel.owner_id.as_deref() == Some(self.me.as_str());
        }
        let private = Private { group: kind == ConversationKind::Group, owner: channel.owner_id.clone().unwrap_or_default(), people: people.iter().map(|user| user.id.clone()).collect(), named };
        lock(&self.state).privates.insert(channel.id.clone(), private);
        self.ctx.media(&files)?;
        self.ctx.people(&rows)?;
        self.ctx.conversation(&row)?;
        Ok(Some(channel.id.clone()))
    }

    /// A server, whole: from READY, or because it was joined or came back. With no `quiet` what
    /// was known of its settings stays, and with no `read_states` so does what is unread.
    fn guild(&self, value: &Value, quiet: Option<Quiet>, users: Option<&HashMap<String, User>>, read_states: Option<&HashMap<String, Marker>>) -> rusqlite::Result<()> {
        let Some(mut info) = GuildInfo::read(value, &self.me) else { return Ok(()) };
        let guild = info.id.clone();
        {
            let mut state = lock(&self.state);
            info.quiet = quiet.or_else(|| state.guilds.get(&guild).map(|known| known.quiet.clone())).unwrap_or_default();
            if value["member_count"].as_u64().unwrap_or(0) > 250 {
                state.large.insert(guild.clone());
            } else {
                state.large.remove(&guild);
            }
            for member in value["members"].as_array().into_iter().flatten() {
                let who = id(&member["user"]["id"]);
                let user = users.and_then(|users| users.get(&who).cloned()).or_else(|| read::<User>(&member["user"]).filter(|user| !user.username.is_empty()));
                if let Some(user) = user {
                    state.name(&user);
                }
                state.sit(&guild, &who, seat(member));
            }
            if !state.order.contains(&guild) {
                state.order.insert(0, guild.clone());
            }
            state.guilds.insert(guild.clone(), info);
        }
        self.plant(&guild, read_states)?;
        let states: Vec<Value> = value["voice_states"].as_array().cloned().unwrap_or_default();
        self.voice_states(&guild, &states);
        Ok(())
    }

    /// Writes a server's tree as it is now. With `read_states`, where each channel stands too.
    fn plant(&self, guild: &str, read_states: Option<&HashMap<String, Marker>>) -> rusqlite::Result<()> {
        let now = crate::hub::now();
        let Ok(home) = self.home() else { return Ok(()) };
        let max_file = self.max_file(&home.site);
        let (groups, rows, mutes, counts, rights, quiet, gone) = {
            let mut state = lock(&self.state);
            let Some(info) = state.guilds.get(guild) else { return Ok(()) };
            let (groups, rows) = info.tree(&self.me, max_file, home.site.voice, now);
            let mutes: Vec<(String, bool)> = rows.iter().map(|row| (row.id.clone(), info.quiet.mutes(&row.id, row.group.as_deref(), now))).collect();
            let counts: Vec<ChannelCounts> = read_states.map_or_else(Vec::new, |read_states| {
                let written = rows.iter().filter(|row| !matches!(row.kind, ConversationKind::Voice));
                written.filter_map(|row| Some(standing(info.channel(&row.id)?, read_states.get(&row.id), info.joined, info.visiting))).collect()
            });
            let rights = info.space_rights(&self.me, now);
            let quiet = (info.quiet.server_muted(now), info.quiet.hide_muted);
            let invites = rows.iter().any(|row| row.rights.create_invite);
            // Threads we no longer follow leave the tree by name: a parent's tree keeps them.
            let listed: HashSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
            let gone: Vec<String> = info.channels.iter().filter(|channel| channel.is_thread() && !listed.contains(channel.id.as_str())).map(|channel| channel.id.clone()).collect();
            for thread in &gone {
                state.threads.insert(thread.clone(), guild.to_owned());
            }
            (groups, rows, mutes, counts, (rights, invites), quiet, gone)
        };
        self.ctx.tree(guild, &groups, &rows)?;
        for group in &groups {
            self.ctx.set_collapsed(guild, &group.id, group.collapsed)?;
        }
        for thread in gone {
            if let Some(row) = self.ctx.known(&thread)?.filter(|row| row.space.is_some()) {
                self.ctx.conversation(&ConversationRow { parent: row.parent, root: row.root, ..ConversationRow::new(&thread, ConversationKind::Thread, row.title) })?;
            }
        }
        let mutes: Vec<(&str, bool)> = mutes.iter().map(|(id, muted)| (id.as_str(), *muted)).collect();
        self.ctx.tree_state(&counts, &mutes)?;
        for row in rows.iter().filter(|row| row.slowmode_seconds == 0 || row.rights.slowmode_exempt) {
            self.ctx.slowmode_until(&row.id, 0);
        }
        // The Space exists once `spaces` was written, which on a first READY is after this.
        self.ctx.space_flags(guild, quiet.0, quiet.1)?;
        self.ctx.space_rights(guild, rights.0)?;
        self.ctx.set_space_can_create_invites(guild, rights.1)
    }

    /// The servers themselves, in the user's order.
    fn spaces(&self) -> rusqlite::Result<()> {
        let Ok(home) = self.home() else { return Ok(()) };
        let now = crate::hub::now();
        let (rows, files, flags) = {
            let state = lock(&self.state);
            let (mut rows, mut files, mut flags) = (Vec::new(), Vec::new(), Vec::new());
            for info in state.guilds.values() {
                let icon = info.icon.as_deref().and_then(|hash| super::super::discord::model::guild_icon(&info.id, hash)).and_then(|icon| home.site.file(icon));
                let position = state.order.iter().position(|id| *id == info.id).unwrap_or(state.order.len());
                rows.push(SpaceRow { id: info.id.clone(), name: info.name.clone(), icon: icon.as_ref().map(|(file, _)| file.id.clone()), position: position as i32 });
                files.extend(icon);
                let invites = info.tree(&self.me, 0, false, now).1.iter().any(|row| row.rights.create_invite);
                flags.push((info.id.clone(), info.quiet.server_muted(now), info.quiet.hide_muted, info.space_rights(&self.me, now), invites));
            }
            (rows, files, flags)
        };
        self.ctx.media(&files)?;
        self.ctx.spaces(&rows)?;
        for (id, muted, hide, rights, invites) in flags {
            self.ctx.space_flags(&id, muted, hide)?;
            self.ctx.space_rights(&id, rights)?;
            self.ctx.set_space_can_create_invites(&id, invites)?;
        }
        Ok(())
    }

    /// The order the user keeps their servers in. One no folder names is new, and goes on top.
    fn folders(&self, folders: &Value, guilds: &[Value]) -> rusqlite::Result<()> {
        let named: Vec<String> = folders.as_array().into_iter().flatten().flat_map(|folder| folder["guild_ids"].as_array().into_iter().flatten().map(id)).collect();
        let new = guilds.iter().map(|guild| id(&guild["id"])).filter(|id| !named.contains(id));
        lock(&self.state).order = new.chain(named.iter().cloned()).collect();
        Ok(())
    }

    fn record_folders(&self, folders: &Value) -> rusqlite::Result<()> {
        // The one with the id -1 holds the servers that are in no folder.
        let kept = folders.as_array().into_iter().flatten().enumerate().filter(|(_, folder)| folder["id"].as_i64().is_some_and(|id| id >= 0));
        let rows: Vec<FolderRow> = kept
            .map(|(at, folder)| FolderRow {
                id: id(&folder["id"]),
                name: folder["name"].as_str().unwrap_or_default().to_owned(),
                position: at as i32,
                color: folder["color"].as_u64().map(|color| (color & 0x00FF_FFFF) as u32),
                spaces: folder["guild_ids"].as_array().into_iter().flatten().map(id).collect(),
                pinned: Vec::new(),
            })
            .collect();
        self.ctx.folders(&rows)
    }

    /// What the user chose to hear of on Fluxer, for notifications here.
    pub(super) fn levels(&self) {
        let now = crate::hub::now();
        let levels: Vec<(String, Notify)> = {
            let state = lock(&self.state);
            let of = |info: &GuildInfo| -> Vec<(String, Notify)> {
                let channels = info.channels.iter().filter(|channel| channel.kind != super::super::discord::model::CATEGORY);
                channels
                    .map(|channel| (channel.id.clone(), info.quiet.notify(&channel.id, channel.parent_id.as_deref(), info.default_level, now)))
                    // The instance's own default, which nobody chose, is left to this device.
                    .filter(|(_, level)| *level != Notify::All || info.quiet.level == 0)
                    .collect()
            };
            state.guilds.values().flat_map(of).collect()
        };
        self.ctx.network_levels(levels, true);
    }

    fn own_status(&self, settings: &Value) {
        let status = settings["status"].as_str().unwrap_or("online");
        lock(&self.state).status = status.to_owned();
        self.show_presence(&self.me, status, &settings["custom_status"], true);
    }

    fn show_presence(&self, who: &str, status: &str, custom: &Value, owned: bool) {
        self.ctx.presence(who, presence_of(status), custom["text"].as_str().unwrap_or_default(), owned);
        let emoji = custom["emoji_name"].as_str().filter(|_| custom["emoji_id"].is_null()).unwrap_or_default();
        self.ctx.activity(who, emoji, None, owned);
    }

    fn presence(&self, presence: &Value) {
        let who = id(&presence["user"]["id"]);
        if !safe_id(&who) {
            return;
        }
        let owned = {
            let state = lock(&self.state);
            who == self.me || state.relations.contains_key(&who) || state.privates.values().any(|private| private.people.contains(&who))
        };
        self.show_presence(&who, presence["status"].as_str().unwrap_or_default(), &presence["custom_status"], owned);
    }

    /// One thing that happened.
    pub(super) fn event(&self, name: &str, data: &Value) -> rusqlite::Result<()> {
        let guild = id(&data["guild_id"]);
        let channel = id(&data["channel_id"]);
        match name {
            "MESSAGE_CREATE" => return self.created(data),
            "MESSAGE_UPDATE" => return self.updated(data),
            "MESSAGE_DELETE" => return self.ctx.deleted(&channel, &id(&data["id"])),
            "MESSAGE_DELETE_BULK" => {
                for message in data["ids"].as_array().into_iter().flatten() {
                    self.ctx.deleted(&channel, &id(message))?;
                }
            }
            "MESSAGE_ACK" => return self.acked(&channel, data),
            "MESSAGE_REACTION_ADD" => return self.reaction(&channel, data, data, true),
            "MESSAGE_REACTION_REMOVE" => return self.reaction(&channel, data, data, false),
            "MESSAGE_REACTION_ADD_MANY" => {
                for one in data["reactions"].as_array().into_iter().flatten() {
                    self.reaction(&channel, data, one, true)?;
                }
            }
            "MESSAGE_REACTION_REMOVE_ALL" | "MESSAGE_REACTION_REMOVE_EMOJI" => {
                if let Some(mut message) = self.ctx.stored_message(&channel, &id(&data["message_id"]))? {
                    let emoji = reacted(&data["emoji"]);
                    message.reactions.retain(|reaction| name == "MESSAGE_REACTION_REMOVE_EMOJI" && !emoji.as_ref().is_some_and(|(emoji, _)| emoji.emoji == reaction.emoji));
                    return self.ctx.message(&channel, &message);
                }
            }
            "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE" => return self.voted(&channel, data, std::slice::from_ref(data), name.ends_with("ADD")),
            "MESSAGE_POLL_VOTE_ADD_MANY" | "MESSAGE_POLL_VOTE_REMOVE_MANY" => {
                return self.voted(&channel, data, data["votes"].as_array().map_or(&[], Vec::as_slice), name.contains("ADD"));
            }
            "TYPING_START" => {
                let who = id(&data["user_id"]);
                if who != self.me {
                    let names = Lookup { fluxer: self, guild: (!guild.is_empty()).then_some(guild.as_str()), mentions: &[] };
                    let said = read::<Member>(&data["member"]).map(|member| member.name().to_owned()).filter(|name| !name.is_empty());
                    if let Some(name) = said.or_else(|| names.user(&who)) {
                        self.ctx.typing(&channel, &who, &name, TYPING);
                    }
                }
            }
            "PRESENCE_UPDATE" => self.presence(data),
            "PASSIVE_UPDATES" => {
                for (channel, last) in data["channels"].as_object().into_iter().flatten() {
                    self.behind(channel, &id(last))?;
                }
                // Only what changed, one that left with no channel: the rest stays as it was.
                for state in data["voice_states"].as_array().into_iter().flatten() {
                    let mut state = state.clone();
                    if state["guild_id"].is_null() {
                        state["guild_id"] = json!(guild);
                    }
                    self.voice_state(&state);
                }
            }
            "USER_UPDATE" => {
                if let (Some(user), Ok(home)) = (read::<User>(data).filter(|user| user.id == self.me), self.home()) {
                    lock(&self.state).users.insert(user.id.clone(), user.name().to_owned());
                    self.ctx.media(&home.site.avatar(&user).into_iter().collect::<Vec<_>>())?;
                    self.ctx.people(&[person(&home.site, &user, None)])?;
                    self.ctx.describe(user.name(), &user.id)?;
                }
            }
            "USER_SETTINGS_UPDATE" => {
                self.own_status(data);
                if data["guild_folders"].is_array() {
                    let known: Vec<Value> = lock(&self.state).guilds.keys().map(|id| json!({"id": id})).collect();
                    self.folders(&data["guild_folders"], &known)?;
                    self.spaces()?;
                    self.record_folders(&data["guild_folders"])?;
                }
            }
            "USER_GUILD_SETTINGS_UPDATE" => return self.settings_changed(data),
            "USER_NOTE_UPDATE" => {
                let (who, note) = (id(&data["id"]), data["note"].as_str().unwrap_or_default());
                lock(&self.state).notes.insert(who.clone(), note.to_owned());
                self.ctx.patch_profile_note(&who, note);
            }
            "RELATIONSHIP_ADD" | "RELATIONSHIP_UPDATE" => {
                if let Ok(home) = self.home() {
                    let (Some(one), Some(mut user)) = (read::<Relationship>(data), read::<User>(&data["user"])) else { return Ok(()) };
                    user.id = one.person().to_owned();
                    let row = person(&home.site, &user, one.nickname.as_deref());
                    {
                        let mut state = lock(&self.state);
                        state.users.insert(user.id.clone(), row.name.clone());
                        state.relations.insert(user.id.clone(), one.relation());
                    }
                    self.ctx.media(&home.site.avatar(&user).into_iter().collect::<Vec<_>>())?;
                    self.ctx.people(&[row])?;
                    self.ctx.relation(&user.id, one.relation())?;
                }
            }
            "RELATIONSHIP_REMOVE" => {
                let who = id(&data["id"]);
                lock(&self.state).relations.remove(&who);
                self.ctx.relation(&who, Relation::None)?;
            }
            "GUILD_CREATE" | "GUILD_SYNC" => {
                self.guild(data, None, None, None)?;
                self.spaces()?;
                self.levels();
            }
            "GUILD_UPDATE" => {
                let guild = if guild.is_empty() { id(&data["id"]) } else { guild };
                if let Some(info) = lock(&self.state).guilds.get_mut(&guild) {
                    info.describe(data);
                }
                self.plant(&guild, None)?;
                self.spaces()?;
            }
            "GUILD_DELETE" => {
                // An outage takes nothing away: the server comes back with a GUILD_CREATE.
                if data["unavailable"].as_bool() != Some(true) {
                    let guild = id(&data["id"]);
                    {
                        let mut state = lock(&self.state);
                        state.guilds.remove(&guild);
                        state.seats.remove(&guild);
                        state.order.retain(|id| *id != guild);
                    }
                    self.spaces()?;
                }
            }
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" | "GUILD_ROLE_UPDATE_BULK" | "GUILD_ROLE_DELETE" => {
                if let Some(info) = lock(&self.state).guilds.get_mut(&guild) {
                    let one = std::slice::from_ref(&data["role"]);
                    for role in data["roles"].as_array().map_or(one, Vec::as_slice).iter().filter_map(read::<super::super::discord::model::Role>) {
                        info.roles.insert(number(&role.id), role);
                    }
                    if name == "GUILD_ROLE_DELETE" {
                        info.roles.remove(&number(&id(&data["role_id"])));
                    }
                }
                self.plant(&guild, None)?;
            }
            "GUILD_EMOJIS_UPDATE" => {
                if let Some(info) = lock(&self.state).guilds.get_mut(&guild) {
                    info.emojis_from(&data["emojis"]);
                }
            }
            "GUILD_STICKERS_UPDATE" => {
                if let Some(info) = lock(&self.state).guilds.get_mut(&guild) {
                    info.stickers_from(&data["stickers"]);
                }
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" => return self.channel_changed(&guild, data),
            "CHANNEL_UPDATE_BULK" => {
                {
                    let mut state = lock(&self.state);
                    if let Some(info) = state.guilds.get_mut(&guild) {
                        for channel in data["channels"].as_array().into_iter().flatten().filter_map(model::channel) {
                            info.put(channel);
                        }
                    }
                }
                self.plant(&guild, None)?;
                self.levels();
            }
            "CHANNEL_DELETE" => {
                let gone_id = id(&data["id"]);
                if guild.is_empty() {
                    lock(&self.state).privates.remove(&gone_id);
                    return self.ctx.conversation_gone(&gone_id);
                }
                let gone = lock(&self.state).guilds.get_mut(&guild).map(|info| info.remove(&gone_id)).unwrap_or_default();
                for one in &gone {
                    self.ctx.conversation_gone(one)?;
                }
                self.plant(&guild, None)?;
            }
            "CHANNEL_RECIPIENT_ADD" | "CHANNEL_RECIPIENT_REMOVE" => return self.recipient(&channel, &data["user"], name.ends_with("ADD")),
            "GUILD_MEMBER_ADD" | "GUILD_MEMBER_UPDATE" => {
                let who = id(&data["user"]["id"]);
                let named = {
                    let mut state = lock(&self.state);
                    let seat = seat(data);
                    let user = read::<User>(&data["user"]).filter(|user| !user.username.is_empty());
                    let name = user.map(|user| state.name(&user));
                    let name = if seat.nick.is_empty() { name } else { Some(seat.nick.clone()) };
                    state.sit(&guild, &who, seat);
                    if let (true, Some(info)) = (who == self.me, state.guilds.get_mut(&guild)) {
                        info.mine(data);
                    }
                    name
                };
                if who == self.me {
                    self.plant(&guild, None)?;
                    self.spaces()?;
                } else if let Some(name) = named {
                    self.voice_named(&guild, &who, &name);
                }
            }
            "GUILD_MEMBERS_CHUNK" => return self.members_came(&guild, data),
            "GUILD_MEMBER_LIST_UPDATE" => {
                {
                    // Let go of before the presences, which take the state themselves.
                    let mut state = lock(&self.state);
                    let Some(list) = state.list.as_mut().filter(|list| list.guild == guild && list.channel == channel) else { return Ok(()) };
                    list.sync(data);
                }
                for item in data["ops"].as_array().into_iter().flatten().flat_map(|op| op["items"].as_array().into_iter().flatten()) {
                    if item["member"]["presence"].is_object() {
                        let mut presence = item["member"]["presence"].clone();
                        presence["user"] = json!({"id": item["member"]["user"]["id"]});
                        self.presence(&presence);
                    }
                }
                self.ctx.members_changed(&channel);
            }
            "CHANNEL_PINS_UPDATE" => self.ctx.pins_changed(&channel),
            "THREAD_CREATE" | "THREAD_UPDATE" => return self.thread_changed(&guild, data),
            "THREAD_DELETE" => {
                let thread = id(&data["id"]);
                if let Some(info) = lock(&self.state).guilds.get_mut(&guild) {
                    info.remove(&thread);
                }
                self.ctx.conversation_gone(&thread)?;
            }
            "THREAD_LIST_SYNC" => {
                for thread in data["threads"].as_array().into_iter().flatten() {
                    let mut thread = thread.clone();
                    let member = data["members"].as_array().into_iter().flatten().find(|member| member["id"] == thread["id"]);
                    if let (Some(member), true) = (member, thread["member"].is_null()) {
                        thread["member"] = member.clone();
                    }
                    self.thread_changed(&guild, &thread)?;
                }
            }
            "THREAD_MEMBERS_UPDATE" => {
                let left = data["removed_member_ids"].as_array().into_iter().flatten().any(|who| id(who) == self.me);
                let joined = data["added_members"].as_array().into_iter().flatten().find(|member| id(&member["user_id"]) == self.me);
                if left || joined.is_some() {
                    let thread = id(&data["id"]);
                    if let Some(info) = lock(&self.state).guilds.get_mut(&guild) {
                        if let Some(known) = info.channels.iter_mut().find(|channel| channel.id == thread) {
                            known.member = joined.and_then(read);
                        }
                    }
                    self.plant(&guild, None)?;
                }
            }
            "VOICE_STATE_UPDATE" => self.voice_state(data),
            "VOICE_SERVER_UPDATE" => self.voice_server(data),
            "CALL_CREATE" | "CALL_UPDATE" => self.call_changed(data),
            "CALL_DELETE" => self.call_gone(&channel),
            _ => {}
        }
        Ok(())
    }

    fn channel_changed(&self, guild: &str, data: &Value) -> rusqlite::Result<()> {
        let Some(channel) = model::channel(data) else { return Ok(()) };
        if guild.is_empty() {
            if let Ok(home) = self.home() {
                self.direct(&channel, &HashMap::new(), &home.site)?;
            }
            return Ok(());
        }
        let known = {
            let mut state = lock(&self.state);
            match state.guilds.get_mut(guild) {
                Some(info) => {
                    info.put(channel);
                    true
                }
                None => false,
            }
        };
        if known {
            self.plant(guild, None)?;
            self.levels();
        }
        Ok(())
    }

    fn recipient(&self, channel: &str, who: &Value, joined: bool) -> rusqlite::Result<()> {
        let Some(user) = read::<User>(who).filter(|user| safe_id(&user.id) && user.id != self.me) else { return Ok(()) };
        let Ok(home) = self.home() else { return Ok(()) };
        let title = {
            let mut state = lock(&self.state);
            if joined {
                state.name(&user);
            }
            let names = state.users.clone();
            let Some(private) = state.privates.get_mut(channel) else { return Ok(()) };
            private.people.retain(|id| *id != user.id);
            if joined {
                private.people.push(user.id.clone());
            }
            (!private.named).then(|| private.people.iter().filter_map(|id| names.get(id).map(String::as_str)).collect::<Vec<_>>().join(", "))
        };
        if joined {
            self.ctx.media(&home.site.avatar(&user).into_iter().collect::<Vec<_>>())?;
            self.ctx.people(&[person(&home.site, &user, None)])?;
        }
        if let (Some(title), Some(known)) = (title, self.ctx.known(channel)?) {
            self.ctx.conversation(&super::super::discord::renamed(&known, &title))?;
        }
        self.ctx.info_stale(channel);
        self.ctx.members_changed(channel);
        Ok(())
    }

    /// A thread was made, changed, or is one we joined. One nobody follows is kept with its
    /// parent, so that opening it from its message works.
    pub(super) fn thread_changed(&self, guild: &str, data: &Value) -> rusqlite::Result<()> {
        let Some(thread) = model::channel(data).filter(Channel::is_thread) else { return Ok(()) };
        let guild = if guild.is_empty() { id(&data["guild_id"]) } else { guild.to_owned() };
        let Some(parent) = thread.parent_id.as_deref().map(|parent| self.ctx.known(parent)).transpose()?.flatten() else { return Ok(()) };
        let followed = thread.member.is_some();
        let (row, listed) = {
            let mut state = lock(&self.state);
            let Some(info) = state.guilds.get_mut(&guild) else { return Ok(()) };
            let listed = followed || info.channel(&thread.id).is_some();
            let row = info.thread_row(&self.me, &thread, &parent, crate::hub::now());
            if listed {
                info.put(thread.clone());
            } else {
                if state.threads.len() >= KEEP {
                    state.threads.clear();
                }
                state.threads.insert(thread.id.clone(), guild.clone());
            }
            (row, listed)
        };
        if listed && parent.kind != ConversationKind::Forum {
            return self.plant(&guild, None);
        }
        // Kept outside the tree, where the server it is in is in a note of its own.
        self.ctx.set_note(&format!("guild:{}", thread.id), &guild);
        row.map_or(Ok(()), |row| self.ctx.conversation(&row))
    }

    fn settings_changed(&self, data: &Value) -> rusqlite::Result<()> {
        let quiet = Quiet::read(data);
        let now = crate::hub::now();
        if data["guild_id"].is_null() || data["guild_id"] == "@me" {
            let mutes: Vec<(String, bool)> = {
                let mut state = lock(&self.state);
                state.quiet_directs = quiet;
                state.privates.keys().map(|id| (id.clone(), state.quiet_directs.mutes(id, None, now))).collect()
            };
            for (id, muted) in mutes {
                self.ctx.muted(&id, muted)?;
            }
        } else {
            let guild = id(&data["guild_id"]);
            if let Some(info) = lock(&self.state).guilds.get_mut(&guild) {
                info.quiet = quiet;
            }
            self.plant(&guild, None)?;
        }
        self.levels();
        self.outbox.wake();
        Ok(())
    }

    /// A server's own mute, or a channel's, that has just run out.
    pub(super) fn unmute(&self) -> rusqlite::Result<()> {
        let now = crate::hub::now();
        let guilds: Vec<String> = lock(&self.state).guilds.keys().cloned().collect();
        for guild in guilds {
            self.plant(&guild, None)?;
        }
        let mutes: Vec<(String, bool)> = {
            let state = lock(&self.state);
            state.privates.keys().map(|id| (id.clone(), state.quiet_directs.mutes(id, None, now))).collect()
        };
        for (id, muted) in mutes {
            self.ctx.muted(&id, muted)?;
        }
        self.levels();
        Ok(())
    }

    /// The server a conversation is in.
    pub(super) fn guild_of(&self, conversation: &Conversation) -> Option<String> {
        match (&conversation.space, conversation.kind) {
            (Some(space), _) => Some(space.clone()),
            (None, ConversationKind::Thread) => {
                let known = lock(&self.state).guild_of(&conversation.key.id);
                known.or_else(|| self.ctx.note(&format!("guild:{}", conversation.key.id)))
            }
            _ => None,
        }
    }

    /// A message as chatd keeps it, and its files.
    pub(super) fn convert(&self, posted: &Posted, guild: Option<&str>, kind: ConversationKind) -> Result<(Message, Files), Fault> {
        let home = self.home()?;
        let author = posted.author.as_ref().filter(|_| posted.webhook_id.is_none());
        let (name, roles) = {
            let mut state = lock(&self.state);
            if let (Some(guild), Some(author), Some(member)) = (guild, author, posted.member.as_ref()) {
                let seat = Seat { nick: member.nick.clone().unwrap_or_default(), roles: member.roles.iter().map(|role| number(role)).collect() };
                state.sit(guild, &author.id, seat);
            }
            let seat = guild.zip(author).and_then(|(guild, author)| state.seats.get(guild)?.get(&author.id)).cloned().unwrap_or_default();
            let name = match author {
                Some(author) => {
                    let known = state.name(author);
                    if guild.is_none() { Some(known) } else { Some(seat.nick.clone()).filter(|nick| !nick.is_empty()) }
                }
                None => None,
            };
            (name, seat.roles)
        };
        let names = Lookup { fluxer: self, guild, mentions: &posted.mentions };
        let place = Place { account: &self.ctx.account, me: &self.me, guild, names: &names, author: name, site: &home.site };
        let (mut message, files) = content::message(posted, &place);
        if let Some(guild) = guild {
            message.sender.role_color = lock(&self.state).color(guild, &roles);
        }
        message.mentions_me = self.names_me(posted, guild, kind);
        Ok((message, files))
    }

    fn names_me(&self, posted: &Posted, guild: Option<&str>, kind: ConversationKind) -> bool {
        if kind == ConversationKind::Direct || posted.author.as_ref().is_some_and(|author| author.id == self.me) {
            return false;
        }
        let named = posted.mentions.iter().any(|user| user.id == self.me);
        let state = lock(&self.state);
        let Some(info) = guild.and_then(|guild| state.guilds.get(guild)) else {
            return named || posted.mention_everyone;
        };
        let role = posted.mention_roles.iter().any(|role| info.my_roles.contains(&number(role)));
        named || (posted.mention_everyone && !info.quiet.suppress_everyone) || (role && !info.quiet.suppress_roles)
    }

    /// A new message. A direct one, one in a thread and one that names us is always kept. A
    /// server channel's are kept once it was opened; until then only its unread mark moves, so
    /// busy servers do not fill the store.
    fn created(&self, data: &Value) -> rusqlite::Result<()> {
        let Some(posted) = model::posted(data) else { return Ok(()) };
        let channel = posted.channel_id.clone();
        let known = match self.ctx.known(&channel)? {
            Some(known) => known,
            None if posted.guild_id.is_some() => return Ok(()),
            // Somebody wrote for the first time.
            None => {
                let (Some(author), Ok(home)) = (posted.author.clone().filter(|author| author.id != self.me), self.home()) else { return Ok(()) };
                if data["channel_type"].as_u64() != Some(1) {
                    return Ok(());
                }
                let started = Channel { id: channel.clone(), kind: super::super::discord::model::DM, recipients: vec![author], ..Channel::default() };
                self.direct(&started, &HashMap::new(), &home.site)?;
                match self.ctx.known(&channel)? {
                    Some(known) => known,
                    None => return Ok(()),
                }
            }
        };
        let guild = posted.guild_id.clone().or_else(|| self.guild_of(&known));
        let Ok((message, files)) = self.convert(&posted, guild.as_deref(), known.kind) else { return Ok(()) };
        let always = known.kind.is_direct() || known.kind == ConversationKind::Thread;
        let covered = lock(&self.state).covered.contains(&channel);
        if always || message.mentions_me || message.outgoing || covered || self.ctx.newest(&channel)?.is_some() {
            files.register(&self.ctx)?;
            self.ctx.message(&channel, &message)
        } else {
            self.ctx.counts(&channel, known.unread.max(1), known.mentions, None, message.sent)?;
            self.ctx.typing_stopped(&channel, &message.sender.id);
            Ok(())
        }
    }

    /// An edit, a link's preview, a pin, a thread begun on it. Fluxer sends the message whole.
    /// Only one that is stored is touched: an update never appears as a new message.
    pub(super) fn updated(&self, data: &Value) -> rusqlite::Result<()> {
        let Some(posted) = model::posted(data) else { return Ok(()) };
        let channel = &posted.channel_id;
        let (Some(stored), Some(known)) = (self.ctx.stored_message(channel, &posted.id)?, self.ctx.known(channel)?) else { return Ok(()) };
        let guild = posted.guild_id.clone().or_else(|| self.guild_of(&known));
        if let (Some(guild), true) = (&guild, data["thread"].is_object()) {
            self.thread_changed(guild, &data["thread"])?;
        }
        let Ok((mut message, files)) = self.convert(&posted, guild.as_deref(), known.kind) else { return Ok(()) };
        message.mentions_me = stored.mentions_me;
        message.client_id = stored.client_id;
        if posted.reactions.is_none() {
            message.reactions = stored.reactions;
        }
        if message.poll.is_none() {
            message.poll = stored.poll;
        }
        if message.thread.is_none() {
            message.thread = stored.thread;
        }
        files.register(&self.ctx)?;
        self.ctx.message(channel, &message)
    }

    /// Something was written in a channel this session is not told about in full.
    fn behind(&self, channel: &str, last: &str) -> rusqlite::Result<()> {
        let Some(known) = self.ctx.known(channel)?.filter(|known| known.kind != ConversationKind::Voice) else { return Ok(()) };
        let read = self.ctx.read_up_to(channel).map_or(0, |read| number(&read));
        let held = self.ctx.newest(channel)?.map_or(0, |newest| number(&newest));
        // Ids tell two messages of one second apart. The time is only for one not held here.
        if number(last) <= read.max(held) || seconds(last) < known.updated {
            return Ok(());
        }
        lock(&self.state).covered.remove(channel);
        self.ctx.note_newest(channel, last)?;
        self.ctx.counts(channel, known.unread.max(1), known.mentions, None, seconds(last))
    }

    /// Another device read a conversation, or marked it unread.
    fn acked(&self, channel: &str, data: &Value) -> rusqlite::Result<()> {
        let message = id(&data["message_id"]);
        let mentions = data["mention_count"].as_u64().unwrap_or(0) as u32;
        if data["manual"].as_bool() == Some(true) {
            return self.ctx.manual_ack(channel, &message, Some(mentions));
        }
        let Some(known) = self.ctx.known(channel)? else { return Ok(()) };
        let newest = self.ctx.newest(channel)?.map_or(0, |newest| number(&newest));
        let behind = newest > number(&message);
        // A channel not told in full counts no messages, only that there are some: the mentions
        // are the server's to count, and there are at least as many messages.
        let (unread, mentions) = if behind { (known.unread.max(mentions), mentions) } else { (0, 0) };
        self.ctx.counts(channel, unread, mentions, Some(&message), known.updated)
    }

    fn reaction(&self, channel: &str, of: &Value, one: &Value, added: bool) -> rusqlite::Result<()> {
        let message = id(&of["message_id"]);
        let who = id(&one["user_id"]);
        let Some((mut reaction, file)) = reacted(&one["emoji"]) else { return Ok(()) };
        reaction.mine = who == self.me;
        if let (Some(file), Ok(home)) = (file, self.home()) {
            self.ctx.media(&home.site.file(file).into_iter().collect::<Vec<_>>())?;
        }
        let guild = id(&of["guild_id"]);
        let name = Lookup { fluxer: self, guild: (!guild.is_empty()).then_some(guild.as_str()), mentions: &[] }.user(&who);
        self.ctx.reacted_by(channel, &message, &reaction, added, name.as_deref())
    }

    fn voted(&self, channel: &str, of: &Value, votes: &[Value], added: bool) -> rusqlite::Result<()> {
        let Some(mut message) = self.ctx.stored_message(channel, &id(&of["message_id"]))? else { return Ok(()) };
        let Some(poll) = message.poll.as_mut() else { return Ok(()) };
        for vote in votes {
            let Some(answer) = vote["answer_id"].as_u64() else { continue };
            let Some(at) = poll.choices.iter().position(|choice| choice.answer_id.map(u64::from) == Some(answer)) else { continue };
            let count = &mut poll.choices[at].count;
            *count = if added { count.saturating_add(1) } else { count.saturating_sub(1) };
            if id(&vote["user_id"]) == self.me {
                poll.mine.retain(|mine| *mine != at as u32);
                if added {
                    poll.mine.push(at as u32);
                }
            }
        }
        self.ctx.message(channel, &message)
    }

    /// Members asked for because a page of messages named them: how they are called here.
    fn members_came(&self, guild: &str, data: &Value) -> rusqlite::Result<()> {
        let Ok(home) = self.home() else { return Ok(()) };
        let (mut people, mut files) = (Vec::new(), Vec::new());
        {
            let mut state = lock(&self.state);
            for member in data["members"].as_array().into_iter().flatten().take(1000) {
                let Some(user) = read::<User>(&member["user"]).filter(|user| safe_id(&user.id)) else { continue };
                let name = state.name(&user);
                let seat = seat(member);
                state.sit(guild, &user.id, seat);
                files.extend(home.site.avatar(&user));
                people.push(person(&home.site, &user, Some(&name)));
            }
        }
        self.ctx.media(&files)?;
        self.ctx.people(&people)?;
        for presence in data["presences"].as_array().into_iter().flatten() {
            self.presence(presence);
        }
        let found: Option<u64> = data["nonce"].as_str().and_then(|nonce| nonce.strip_prefix("find:")?.parse().ok());
        let query = found.and_then(|found| Some(lock(&self.state).finding.clone()).filter(|(number, _)| *number == found));
        if let Some((_, query)) = query {
            self.ctx.searched(&query);
        }
        self.rename(guild, &people)
    }

    /// The names and colours these people have in a server, on what they wrote in the channel on
    /// screen: its page came with their account's names only.
    fn rename(&self, guild: &str, people: &[crate::store::PersonRow]) -> rusqlite::Result<()> {
        let open = self.ctx.watching().conversation.as_ref().filter(|key| key.account() == self.ctx.account).map(|key| key.id.clone());
        let names: HashMap<&str, (String, Option<u32>)> = {
            let state = lock(&self.state);
            if open.as_deref().and_then(|open| state.guild_of(open)).as_deref() != Some(guild) {
                return Ok(());
            }
            let seats = state.seats.get(guild);
            let named = people.iter().filter_map(|person| {
                let seat = seats?.get(&person.id)?;
                let name = if seat.nick.is_empty() { state.users.get(&person.id)?.clone() } else { seat.nick.clone() };
                Some((person.id.as_str(), (name, state.color(guild, &seat.roles))))
            });
            named.collect()
        };
        let Some(open) = open else { return Ok(()) };
        let ids = self.ctx.stored_ids(&open, "0", "99999999999999999999", u32::MAX)?;
        let mut renamed = Vec::new();
        for id in ids.iter().rev().take(RENAMED) {
            let Some(mut message) = self.ctx.stored_message(&open, id)? else { continue };
            let Some((name, color)) = names.get(message.sender.id.as_str()) else { continue };
            if message.sender.name != *name || message.sender.role_color != *color {
                (message.sender.name, message.sender.role_color) = (name.clone(), *color);
                renamed.push(message);
            }
        }
        if renamed.is_empty() { Ok(()) } else { self.ctx.history(&open, &renamed) }
    }

    /// Asks who some people are in a server, when it has not said yet.
    pub(super) fn ask_members(&self, guild: &str, who: impl Iterator<Item = String>) {
        let unknown: Vec<Id<UserMarker>> = {
            let state = lock(&self.state);
            let seats = state.seats.get(guild);
            let mut unknown: Vec<u64> = who.filter(|id| !seats.is_some_and(|seats| seats.contains_key(id))).map(|id| number(&id)).filter(|id| *id > 0).collect();
            unknown.sort_unstable();
            unknown.dedup();
            unknown.into_iter().take(ASK).map(Id::from).collect()
        };
        if let (Some(guild), false) = (guild_id(guild), unknown.is_empty()) {
            self.tell(&OutgoingGatewayMessage::RequestGuildMembers(RequestGuildMembers::builder().guild_ids(vec![guild]).query(unknown).build()));
        }
    }

    /// Asks the server on screen for the people whose names begin with `query`.
    pub(super) fn find_members(&self, query: &str) {
        let (watched, number) = {
            let mut state = lock(&self.state);
            state.finding = (state.finding.0 + 1, query.to_owned());
            (state.watched.clone(), state.finding.0)
        };
        if let Some(guild) = watched.and_then(|(guild, _)| guild_id(&guild)) {
            let request = RequestGuildMembers::builder().guild_ids(vec![guild]).query(query).limit(50).presences(true).nonce(format!("find:{number}")).build();
            self.tell(&OutgoingGatewayMessage::RequestGuildMembers(request));
        }
    }

    /// Tells the gateway what is on screen, so that a large server is heard in full while it is
    /// looked at, and only then. `again` is for a new connection, which knows nothing of it.
    pub(super) fn rewatch(&self, again: bool) {
        let watching = self.ctx.watching();
        let ours = |key: &protocol::Key| key.account() == self.ctx.account;
        let space = watching.space.as_ref().filter(|key| ours(key)).map(|key| key.id.clone());
        let open = watching.conversation.as_ref().filter(|key| ours(key)).map(|key| key.id.clone());
        let mut wanted: HashMap<Id<GuildMarker>, GuildSubscriptionRequest> = HashMap::new();
        {
            let mut state = lock(&self.state);
            let space = space.or_else(|| open.as_deref().and_then(|open| state.guild_of(open)));
            let next = space.map(|space| {
                let open = open.filter(|open| state.guilds.get(&space).is_some_and(|info| info.channel(open).is_some()));
                (space, open)
            });
            let before = state.watched.clone();
            if before == next && !again {
                return;
            }
            let left = before.map(|(guild, _)| guild).filter(|guild| next.as_ref().is_none_or(|(space, _)| space != guild));
            if let Some(left) = left {
                if state.large.contains(&left) {
                    // From here on this server says only that something was written.
                    let gone: Vec<String> = state.guilds.get(&left).into_iter().flat_map(|info| info.channels.iter().map(|channel| channel.id.clone())).collect();
                    state.covered.retain(|channel| !gone.contains(channel));
                    if let Some(id) = guild_id(&left) {
                        wanted.insert(id, GuildSubscriptionRequest::builder().active(false).typing(false).build());
                    }
                }
            }
            if let Some((guild, _)) = &next {
                if let Some(id) = guild_id(guild) {
                    let mut request = GuildSubscriptionRequest::builder().active(true).typing(true).build();
                    if let Some(list) = state.list.as_ref().filter(|list| list.guild == *guild) {
                        request.member_list_channels = channel_id(&list.channel).map(|channel| HashMap::from([(channel, ranges(&list.blocks))]));
                    }
                    wanted.insert(id, request);
                }
            }
            state.watched = next;
        }
        if !wanted.is_empty() {
            self.tell(&OutgoingGatewayMessage::LazyRequest(LazyRequest { subscriptions: wanted }));
        }
    }

    /// Asks for the part of a channel's member list that is on screen.
    pub(super) fn watch_members(&self, guild: &str, channel: &str, first: u32, last: u32) {
        let blocks = {
            let mut state = lock(&self.state);
            if !state.list.as_ref().is_some_and(|list| list.channel == channel) {
                state.list = Some(List { guild: guild.to_owned(), channel: channel.to_owned(), ..List::default() });
            }
            let Some(list) = state.list.as_mut() else { return };
            // The first block is always there: a list is opened at its top.
            let mut blocks: Vec<u32> = std::iter::once(0).chain(first / BLOCK..=(last / BLOCK).min(first / BLOCK + 3)).collect();
            blocks.dedup();
            if list.blocks == blocks {
                return;
            }
            list.blocks.clone_from(&blocks);
            list.rows.retain(|row, _| blocks.contains(&(row / BLOCK)));
            blocks
        };
        if let (Some(guild), Some(channel)) = (guild_id(guild), channel_id(channel)) {
            let request = GuildSubscriptionRequest::builder().active(true).typing(true).member_list_channels(HashMap::from([(channel, ranges(&blocks))])).build();
            self.tell(&OutgoingGatewayMessage::LazyRequest(LazyRequest { subscriptions: HashMap::from([(guild, request)]) }));
        }
    }

    /// What is due now, and when something is next.
    pub(super) fn tick(&self) -> Option<Instant> {
        let voice = self.voice_tick();
        let now = crate::hub::now();
        let (due, next) = {
            let mut state = lock(&self.state);
            let ends = state.guilds.values().filter_map(|info| info.quiet.next_end(now)).chain(state.quiet_directs.next_end(now));
            let next = ends.min();
            let due = state.unmute_at.is_some_and(|at| at <= now);
            state.unmute_at = next;
            (due, next)
        };
        if due {
            if let Err(err) = self.unmute() {
                tracing::warn!("chatd: Fluxer: a mute that ended: {err}");
            }
        }
        let next = next.map(|at| Instant::now() + Duration::from_secs(at.saturating_sub(now).clamp(1, 24 * 3600) as u64));
        [voice, next].into_iter().flatten().min()
    }
}

fn ranges(blocks: &[u32]) -> Vec<(u32, u32)> {
    blocks.iter().map(|block| (block * BLOCK, block * BLOCK + BLOCK - 1)).collect()
}

/// A reaction from an event's emoji, and the picture of a custom one.
fn reacted(emoji: &Value) -> Option<(Reaction, Option<(MediaFile, String)>)> {
    let emoji: super::super::discord::model::Emoji = read(emoji)?;
    emoji.name.as_ref()?;
    let (spelled, file) = emoji.spelled();
    let reaction = Reaction { emoji: spelled, file: file.as_ref().map(|(file, _)| file.clone()), count: 1, ..Reaction::default() };
    Some((reaction, file))
}

fn standing(channel: &Channel, marker: Option<&Marker>, joined: i64, visiting: bool) -> ChannelCounts {
    let last = channel.last_message_id.as_deref().filter(|id| !id.is_empty());
    let unread = !visiting
        && last.is_some_and(|last| match marker {
            Some(marker) => number(last) > marker.read,
            // Never read: only what came after we joined is new.
            None => seconds(last) > joined,
        });
    let mentions = marker.map_or(0, |marker| marker.mentions);
    ChannelCounts {
        id: channel.id.clone(),
        unread: u32::from(unread || mentions > 0),
        mentions,
        last_read: marker.filter(|marker| marker.read > 0).map(|marker| marker.read.to_string()),
        updated: last.map_or(0, seconds),
        newest: last.filter(|_| unread || mentions > 0).map(str::to_owned),
    }
}

/// Voice states as the Discord types read them, each with its connection.
pub(super) fn voice_state(value: &Value) -> Option<(String, VoiceState)> {
    Some((id(&value["connection_id"]), read(value)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_is_found_past_the_headings_above_them() {
        let mut list = List { blocks: vec![0], ..List::default() };
        list.sync(&json!({"groups": [{"id": "7", "count": 2}, {"id": "online", "count": 1}], "ops": [{"op": "SYNC", "range": [0, 99], "items": [
            {"group": {"id": "7", "count": 2}}, {"member": {"user": {"id": "1", "username": "a"}, "presence": {"status": "online"}}}, {"member": {"user": {"id": "2", "username": "b"}}},
            {"group": {"id": "online", "count": 1}}, {"member": {"user": {"id": "3", "username": "c"}, "nick": "Cee"}}]}]}));
        let name = |nth| list.row(nth).and_then(|row| list.rows.get(&row)).map(|(user, ..)| user.username.as_str());
        assert_eq!((name(0), name(1), name(2), name(3)), (Some("a"), Some("b"), Some("c"), None));
        list.sync(&json!({"groups": [], "ops": [{"op": "SYNC", "range": [0, 99], "items": []}]}));
        assert!(list.rows.is_empty(), "a range is told whole");
    }

    #[test]
    fn a_channel_nobody_read_is_unread_only_since_we_joined() {
        // The ids are times: this one is 2026-01-01T00:00:00Z.
        let sent = "1456028416000000000";
        let channel = Channel { id: "1".into(), last_message_id: Some(sent.into()), ..Channel::default() };
        let at = seconds(sent);
        assert_eq!(standing(&channel, None, at - 10, false).unread, 1);
        assert_eq!(standing(&channel, None, at + 10, false).unread, 0);
        assert_eq!(standing(&channel, None, at - 10, true).unread, 0, "a server only looked at");
        let read = Marker { read: number(sent), mentions: 0 };
        assert_eq!(standing(&channel, Some(&read), 0, false).unread, 0);
        let named = Marker { read: 5, mentions: 3 };
        assert_eq!((standing(&channel, Some(&named), 0, false).mentions, standing(&channel, Some(&named), 0, false).unread), (3, 1));
    }
}
