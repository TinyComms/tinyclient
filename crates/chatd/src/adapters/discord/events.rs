//! The gateway's events after READY: messages, reactions, read state, people, typing.

use super::super::Failure;
use super::content::{self, Place};
use super::model::{self, number, seconds, Channel, Emoji, Member, Posted, Relationship, Role, User};
use super::{proto, Discord, Lookup};
use crate::hub::lock;
use protocol::{ConversationKind, Reaction, Relation};
use serde::Deserialize;
use serde_json::from_str;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

/// Seconds a typing line lasts with nothing more heard, as in Discord's own client.
const TYPING_SECONDS: i64 = 10;

#[derive(Deserialize)]
struct RecipientChange {
    channel_id: String,
    user: User,
}

#[derive(Deserialize)]
struct Removed {
    #[serde(default)]
    id: String,
    #[serde(default)]
    ids: Vec<String>,
    channel_id: String,
}

#[derive(Deserialize)]
struct Reacting {
    #[serde(default)]
    user_id: String,
    channel_id: String,
    message_id: String,
    #[serde(default)]
    emoji: Option<Emoji>,
    /// True for a Discord super (burst) reaction event; `type == 1` carries the same fact.
    #[serde(default)]
    burst: bool,
    #[serde(rename = "type", default)]
    kind: u8,
    #[serde(default)]
    burst_colors: Vec<String>,
    /// `MESSAGE_REACTION_ADD_MANY`: several people at once. Its shape is from the community
    /// documentation and unconfirmed against a real account.
    #[serde(default)]
    reactions: Vec<ReactingMany>,
}

#[derive(Deserialize)]
struct ReactingMany {
    #[serde(default)]
    users: Vec<String>,
    emoji: Emoji,
}

#[derive(Deserialize)]
struct Acked {
    channel_id: String,
    message_id: String,
    #[serde(default)]
    mention_count: Option<u32>,
    /// The user moved the marker on purpose, including backwards. Absent on an ordinary read.
    #[serde(default)]
    manual: bool,
}

#[derive(Deserialize)]
struct Typing {
    channel_id: String,
    user_id: String,
    #[serde(default)]
    member: Option<Member>,
}

#[derive(Deserialize)]
struct Newest {
    id: String,
    #[serde(default)]
    last_message_id: Option<String>,
}

/// `CHANNEL_UNREAD_UPDATE` and `PASSIVE_UPDATE_V2`: what moved in a server we are not subscribed
/// to, without the messages themselves.
#[derive(Deserialize)]
struct Passive {
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    channel_unread_updates: Vec<Newest>,
    #[serde(default)]
    updated_channels: Vec<Newest>,
    #[serde(default)]
    updated_voice_states: Vec<model::VoiceState>,
    #[serde(default)]
    removed_voice_states: Vec<String>,
}

#[derive(Deserialize)]
struct ThreadList {
    #[serde(default)]
    threads: Vec<Channel>,
}

#[derive(Deserialize)]
struct ThreadMemberUpdate {
    id: String,
    #[serde(default)]
    muted: bool,
    #[serde(default)]
    user_id: Option<String>,
    /// Discord thread notification flags. Absent on older events.
    #[serde(default)]
    flags: Option<u32>,
}

#[derive(Deserialize)]
struct ThreadMemberEntry {
    #[serde(default)]
    user_id: Option<String>,
}

#[derive(Deserialize)]
struct ThreadMembersUpdate {
    id: String,
    #[serde(default)]
    added_members: Vec<ThreadMemberEntry>,
    #[serde(default)]
    removed_member_ids: Vec<String>,
}

#[derive(Deserialize)]
struct SettingsProto {
    #[serde(default)]
    proto: String,
    #[serde(rename = "type", default)]
    kind: u8,
}

#[derive(Deserialize)]
struct SettingsUpdate {
    settings: SettingsProto,
    #[serde(default)]
    partial: bool,
}

#[derive(Deserialize)]
struct RoleChange {
    guild_id: String,
    #[serde(default)]
    role: Option<Role>,
    #[serde(default)]
    role_id: Option<String>,
}

#[derive(Deserialize)]
struct MemberChange {
    guild_id: String,
    #[serde(flatten)]
    member: Member,
}

#[derive(Deserialize)]
struct RequiredAction {
    #[serde(default)]
    required_action: Option<String>,
    /// Set when this event names the account. A bare challenge leaves it out.
    #[serde(default)]
    user: Option<User>,
}

#[derive(Deserialize)]
struct NoteUpdate {
    #[serde(default)]
    id: String,
    #[serde(default)]
    note: Option<String>,
}

impl Discord {
    pub(super) fn dispatch(&self, event: &str, data: &str) -> Result<(), Failure> {
        match event {
            "READY_SUPPLEMENTAL" => self.supplemental(from_str(data)?),
            "AUTH_SESSION_CHANGE" => {
                let change: serde_json::Value = from_str(data)?;
                lock(&self.state).auth_session_id_hash =
                    change["auth_session_id_hash"].as_str().map(str::to_owned);
            }
            "MESSAGE_CREATE" => self.created(from_str(data)?)?,
            "MESSAGE_UPDATE" => self.updated(from_str(data)?)?,
            "MESSAGE_POLL_VOTE_ADD" | "MESSAGE_POLL_VOTE_REMOVE" => {
                self.poll_vote_event(from_str(data)?, event == "MESSAGE_POLL_VOTE_ADD")?;
            }
            "MESSAGE_DELETE" | "MESSAGE_DELETE_BULK" => {
                let removed: Removed = from_str(data)?;
                for id in removed.ids.iter().chain(Some(&removed.id)).filter(|id| !id.is_empty()) {
                    self.ctx.deleted(&removed.channel_id, id)?;
                }
            }
            "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_ADD_MANY" => self.reacted(from_str(data)?, true)?,
            "MESSAGE_REACTION_REMOVE" => self.reacted(from_str(data)?, false)?,
            "MESSAGE_REACTION_REMOVE_ALL" | "MESSAGE_REACTION_REMOVE_EMOJI" => self.unreacted(from_str(data)?)?,
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" => self.channel_changed(from_str(data)?)?,
            "CHANNEL_RECIPIENT_ADD" => self.recipient(from_str(data)?, true)?,
            "CHANNEL_RECIPIENT_REMOVE" => self.recipient(from_str(data)?, false)?,
            "CHANNEL_DELETE" | "THREAD_DELETE" => self.channel_deleted(from_str(data)?)?,
            "THREAD_CREATE" | "THREAD_UPDATE" => self.thread_changed(from_str(data)?, false)?,
            "THREAD_LIST_SYNC" => {
                let list: ThreadList = from_str(data)?;
                for thread in list.threads {
                    self.thread_changed(thread, true)?;
                }
            }
            "THREAD_MEMBER_UPDATE" => {
                let update: ThreadMemberUpdate = from_str(data)?;
                let me = self.me();
                if update.user_id.as_deref().is_none_or(|id| id.is_empty() || id == me) {
                    self.set_thread_membership(&update.id, true)?;
                    if let Some(word) = update.flags.and_then(super::info::thread_notify_word) {
                        self.note_thread_notify(&update.id, word);
                    }
                    self.thread_member_updated(update)?;
                }
            }
            "THREAD_MEMBERS_UPDATE" => {
                let update: ThreadMembersUpdate = from_str(data)?;
                let me = self.me();
                if update.added_members.iter().any(|m| m.user_id.as_deref() == Some(me.as_str())) {
                    self.set_thread_membership(&update.id, true)?;
                } else if update.removed_member_ids.iter().any(|id| id == &me) {
                    self.set_thread_membership(&update.id, false)?;
                }
                self.ctx.members_changed(&update.id);
                self.ctx.info_stale(&update.id);
            }
            "GUILD_CREATE" => self.guild_created(from_str(data)?)?,
            "GUILD_UPDATE" => self.guild_updated(from_str(data)?)?,
            "GUILD_DELETE" => self.guild_deleted(from_str(data)?)?,
            "MESSAGE_ACK" => self.acked(from_str(data)?)?,
            "USER_GUILD_SETTINGS_UPDATE" => self.settings_changed(from_str(data)?)?,
            "RELATIONSHIP_ADD" | "RELATIONSHIP_UPDATE" => self.related(from_str(data)?)?,
            "RELATIONSHIP_REMOVE" => {
                let gone: Relationship = from_str(data)?;
                let mut state = lock(&self.state);
                state.relations.remove(&gone.id);
                state.rows.remove(&gone.id);
                state.presence.remove(&gone.id);
                drop(state);
                self.ctx.relation(&gone.id, Relation::None)?;
            }
            "PRESENCE_UPDATE" => self.presence(&from_str(data)?),
            "TYPING_START" => self.typing_started(from_str(data)?),
            // Says only that the channel's pins changed, never which: an open pins list asks again.
            "CHANNEL_PINS_UPDATE" => {
                let pins: serde_json::Value = from_str(data)?;
                if let Some(channel) = pins["channel_id"].as_str() {
                    self.ctx.pins_changed(channel);
                }
            }
            "CHANNEL_UNREAD_UPDATE" | "PASSIVE_UPDATE_V2" => self.passive(from_str(data)?)?,
            "USER_UPDATE" => {
                let user: User = from_str(data)?;
                // Ours: a new name or picture, and a phone or email that just became verified.
                if user.id == self.me() {
                    self.myself(&user)?;
                    if user.nsfw_allowed.is_some() {
                        self.capabilities(user.premium_type, user.nsfw_allowed == Some(false));
                    }
                    self.note_verified(&user)?;
                }
            }
            "USER_SETTINGS_PROTO_UPDATE" => self.settings_proto(from_str(data)?)?,
            "USER_NOTE_UPDATE" => {
                let update: NoteUpdate = from_str(data)?;
                if !update.id.is_empty() {
                    lock(&self.state)
                        .notes
                        .insert(update.id.clone(), update.note.unwrap_or_default());
                    self.ctx.profile_stale(&update.id);
                }
            }
            // Discord wants a phone number, an email check or a captcha: nothing more is asked of
            // it until the user has dealt with that in Discord's own app. Clearing that flag does
            // not say the phone or email is verified. A user on this payload does.
            "USER_REQUIRED_ACTION_UPDATE" => {
                let action: RequiredAction = from_str(data)?;
                if let Some(user) = action.user.as_ref().filter(|user| user.id == self.me()) {
                    self.note_verified(user)?;
                } else if let Some(user) = from_str::<User>(data).ok().filter(|user| user.id == self.me()) {
                    self.note_verified(&user)?;
                }
                match action.required_action.as_deref() {
                    Some(action) => {
                        let what = match action {
                            action if action.contains("PHONE") => "add or verify a phone number",
                            action if action.contains("EMAIL") => "verify your e-mail address",
                            action if action.contains("CAPTCHA") => "pass a captcha",
                            _ => "verify your account",
                        };
                        self.rest.challenge(&format!("Discord wants you to {what}. Do that in Discord; tinyclient asks nothing more until then."));
                    }
                    None => {
                        self.rest.challenged.store(false, Ordering::Relaxed);
                        self.ctx.attention("");
                    }
                }
            }
            // Who may see which channel follows the roles and our own membership.
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" | "GUILD_ROLE_DELETE" => {
                let change: RoleChange = from_str(data)?;
                self.role_changed(&change.guild_id, change.role, change.role_id.as_deref())?;
            }
            "GUILD_MEMBER_UPDATE" => {
                let change: MemberChange = from_str(data)?;
                self.member_changed(&change.guild_id, &change.member)?;
            }
            "GUILD_MEMBER_LIST_UPDATE" => self.member_list(from_str(data)?),
            "GUILD_MEMBERS_CHUNK" => self.members_chunk(from_str(data)?)?,
            "VOICE_STATE_UPDATE" => self.voice_state(from_str(data)?),
            "VOICE_CHANNEL_STATUS_UPDATE" => {
                let update: super::voice::ChannelStatus = from_str(data)?;
                self.voice_channel_status(update);
            }
            "CHANNEL_STATUSES" => self.voice_channel_statuses(from_str(data)?),
            "GUILD_EMOJIS_UPDATE" | "GUILD_STICKERS_UPDATE" => self.pickables_changed(from_str(data)?),
            "VOICE_SERVER_UPDATE" => self.voice_server(from_str(data)?),
            "EMBEDDED_ACTIVITY_UPDATE" | "EMBEDDED_ACTIVITY_UPDATE_V2" => self.activity_updated(data),
            "STAGE_INSTANCE_CREATE" | "STAGE_INSTANCE_UPDATE" => self.stage_updated(data, false),
            "STAGE_INSTANCE_DELETE" => self.stage_updated(data, true),
            "VOICE_CHANNEL_EFFECT_SEND" => self.voice_effect(data),
            "SOUNDBOARD_SOUNDS" | "GUILD_SOUNDBOARD_SOUND_CREATE" | "GUILD_SOUNDBOARD_SOUND_UPDATE" => self.soundboard_listed(data),
            "GUILD_SOUNDBOARD_SOUND_DELETE" => self.soundboard_removed(data),
            "STREAM_CREATE" => self.stream_created(data)?,
            "STREAM_UPDATE" => self.stream_updated(data)?,
            "STREAM_SERVER_UPDATE" => self.stream_server(data)?,
            "STREAM_DELETE" => self.stream_deleted(data)?,
            "CALL_CREATE" | "CALL_UPDATE" => self.call_changed(from_str(data)?),
            "CALL_DELETE" => self.call_deleted(from_str(data)?),
            "GUILD_SCHEDULED_EVENT_CREATE" | "GUILD_SCHEDULED_EVENT_UPDATE" => {
                self.scheduled_event_changed(from_str(data)?)?;
            }
            "GUILD_SCHEDULED_EVENT_DELETE" => self.scheduled_event_deleted(from_str(data)?),
            "GUILD_SCHEDULED_EVENT_USER_ADD" => self.scheduled_event_user(from_str(data)?, true),
            "GUILD_SCHEDULED_EVENT_USER_REMOVE" => self.scheduled_event_user(from_str(data)?, false),
            // Live audit log entries arrive when the user has VIEW_AUDIT_LOG; parse leniently
            // so unknown fields or future action types never disrupt the gateway session.
            "GUILD_AUDIT_LOG_ENTRY_CREATE" => {
                let _ = from_str::<super::audit::RawAuditEntry>(data);
            }
            "INTERACTION_CREATE" | "INTERACTION_SUCCESS" => self.interaction_settled(from_str(data)?),
            "INTERACTION_FAILURE" => self.interaction_failed(from_str(data)?),
            "INTERACTION_MODAL_CREATE" => self.interaction_modal_create(from_str(data)?),
            "APPLICATION_COMMAND_AUTOCOMPLETE_RESPONSE" => self.autocomplete_response(data),
            _ => {}
        }
        Ok(())
    }

    fn scheduled_event_changed(&self, mut ev: model::ScheduledEvent) -> Result<(), Failure> {
        let guild = ev.guild_id.clone();
        if guild.is_empty() || ev.id.is_empty() {
            return Ok(());
        }
        let cover = ev
            .image
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(|h| model::event_cover(&ev.id, h));
        let mut notify_info: Option<(String, String, String, String)> = None;
        {
            let mut state = lock(&self.state);
            let Some(info) = state.guilds.get_mut(&guild) else {
                return Ok(());
            };
            let prev = info.events.get(&ev.id);
            let was_status = prev.map_or(0, |s| s.event.status);
            let interested = prev.is_some_and(|s| s.interested);
            // The socket leaves the count out.
            ev.user_count = ev.user_count.or(prev.and_then(|s| s.event.user_count));
            if matches!(ev.status, 3 | 4) {
                info.events.remove(&ev.id);
            } else {
                if super::should_notify_scheduled_event(
                    was_status,
                    ev.status,
                    interested,
                    info.quiet.mute_scheduled_events,
                    info.quiet.server_muted(crate::hub::now()),
                ) {
                    let place = ev
                        .entity_metadata
                        .as_ref()
                        .and_then(|m| m.location.clone())
                        .unwrap_or_default();
                    notify_info = Some((info.name.clone(), ev.id.clone(), ev.name.clone(), place));
                }
                info.events.insert(
                    ev.id.clone(),
                    super::StoredEvent {
                        event: ev,
                        interested,
                    },
                );
            }
        }
        if let Some((file, url)) = cover {
            let _ = self.ctx.media(&[(file, url)]);
        }
        if let Some((space_name, event_id, name, mut place)) = notify_info {
            if place.is_empty() {
                if let Some(ch) = lock(&self.state)
                    .guilds
                    .get(&guild)
                    .and_then(|g| g.events.get(&event_id))
                    .and_then(|s| s.event.channel_id.clone())
                {
                    if let Ok(Some(row)) = self.ctx.known(&ch) {
                        place = row.title;
                    }
                }
            }
            self.ctx.scheduled_event_started(&guild, &space_name, &event_id, &name, &place);
        }
        self.ctx.events_changed(&guild);
        Ok(())
    }

    fn scheduled_event_deleted(&self, ev: model::ScheduledEvent) {
        if ev.guild_id.is_empty() || ev.id.is_empty() {
            return;
        }
        let removed = {
            let mut state = lock(&self.state);
            state
                .guilds
                .get_mut(&ev.guild_id)
                .is_some_and(|info| info.events.remove(&ev.id).is_some())
        };
        if removed {
            self.ctx.events_changed(&ev.guild_id);
        }
    }

    fn scheduled_event_user(&self, change: model::ScheduledEventUser, added: bool) {
        let changed = {
            let mut state = lock(&self.state);
            let me = state.me.clone();
            if let Some(stored) = state
                .guilds
                .get_mut(&change.guild_id)
                .and_then(|info| info.events.get_mut(&change.guild_scheduled_event_id))
            {
                // Our own click was counted when Discord took it (`event_interest`).
                let counted = change.user_id == me && stored.interested == added;
                if change.user_id == me {
                    stored.interested = added;
                }
                if !counted {
                    let count = stored.event.user_count.unwrap_or(0);
                    stored.event.user_count = Some(if added { count.saturating_add(1) } else { count.saturating_sub(1) });
                }
                !counted
            } else {
                false
            }
        };
        if changed {
            self.ctx.events_changed(&change.guild_id);
        }
    }
    /// Our own thread-member notification settings changed on another device.
    fn thread_member_updated(&self, update: ThreadMemberUpdate) -> Result<(), Failure> {
        let member = model::ThreadMember { flags: update.flags.unwrap_or(0), muted: update.muted };
        let muted = member.notify() == Some(protocol::Notify::Nothing);
        lock(&self.state).thread_members.insert(update.id.clone(), member);
        self.ctx.muted(&update.id, muted)?;
        self.ctx.info_stale(&update.id);
        Ok(())
    }

    /// Someone joined or left a group DM. The list and an unnamed title follow. A named group keeps its name.
    fn recipient(&self, change: RecipientChange, add: bool) -> Result<(), Failure> {
        let id = change.user.id.clone();
        if id.is_empty() {
            return Ok(());
        }
        let (channel, title) = {
            let mut state = lock(&self.state);
            if add {
                state.users.insert(id.clone(), change.user.name().to_owned());
            }
            let me = state.me.clone();
            let (named, recipients) = {
                let Some(group) = state.groups.get_mut(&change.channel_id) else {
                    return Ok(());
                };
                if id != me {
                    if add && !group.recipients.iter().any(|have| have == &id) {
                        group.recipients.push(id.clone());
                    }
                    if !add {
                        group.recipients.retain(|have| have != &id);
                    }
                }
                (group.named, group.recipients.clone())
            };
            let title = (!named).then(|| {
                let names = recipients.iter().filter_map(|id| state.users.get(id).map(String::as_str));
                names.collect::<Vec<_>>().join(", ")
            });
            (change.channel_id.clone(), title)
        };
        if add {
            self.ctx.people(&[change.user.person(None)])?;
        }
        if let Some(title) = title {
            if let Some(known) = self.ctx.known(&channel)? {
                self.ctx.conversation(&super::renamed(&known, &title))?;
            }
        }
        self.ctx.info_stale(&channel);
        self.ctx.members_changed(&channel);
        Ok(())
    }

    /// A new message. Direct conversations, threads and anything that names us are always kept.
    /// A server channel's messages are kept once the channel has been opened; until then only
    /// its unread state moves, so busy servers do not fill the store.
    fn created(&self, posted: Posted) -> Result<(), Failure> {
        let channel = posted.channel_id.clone();
        let conversation = match self.ctx.known(&channel)? {
            Some(conversation) => conversation,
            // A hidden channel, or one of a server whose tree we do not have.
            None if posted.guild_id.is_some() => return Ok(()),
            // Someone we have no conversation with yet wrote first.
            None => {
                let me = self.me();
                let Some(author) = posted.author.clone().filter(|author| author.id != me) else {
                    return Ok(());
                };
                let started = Channel {
                    id: channel.clone(),
                    kind: model::DM,
                    recipients: vec![author],
                    ..Channel::default()
                };
                self.direct(&started, &HashMap::new())?;
                match self.ctx.known(&channel)? {
                    Some(conversation) => conversation,
                    None => return Ok(()),
                }
            }
        };
        let guild = posted.guild_id.clone().or_else(|| self.guild_of(&conversation));
        let (message, files) = self.convert(&posted, guild.as_deref(), conversation.kind);
        let always = conversation.kind.is_direct() || conversation.kind == ConversationKind::Thread;
        let opened = crate::hub::lock(&self.state).opened.contains(&channel);
        if always || message.mentions_me || message.outgoing || opened || self.ctx.newest(&channel)?.is_some() {
            files.register(&self.ctx)?;
            self.thread_of(&posted, &conversation)?;
            self.ctx.message(&channel, &message)?;
            if conversation.kind == ConversationKind::Thread {
                self.ctx.forum_badge(&channel)?;
            }
        } else {
            self.ctx.counts(&channel, conversation.unread.max(1), conversation.mentions, None, message.sent)?;
            self.ctx.typing_stopped(&channel, &message.sender.id);
        }
        Ok(())
    }

    /// An edit, a link preview arriving, a pin. Only a message that is stored is touched: an
    /// update must never appear as a new unread message.
    pub(super) fn updated(&self, posted: Posted) -> Result<(), Failure> {
        let channel = &posted.channel_id;
        let Some(mut stored) = self.ctx.stored_message(channel, &posted.id)? else {
            return Ok(());
        };
        let Some(conversation) = self.ctx.known(channel)? else {
            return Ok(());
        };
        let guild = posted.guild_id.clone().or_else(|| self.guild_of(&conversation));
        let files = if posted.author.is_some() {
            // Whole: translate it again, keeping what only the first arrival knew.
            let (mut message, mut files) = self.convert(&posted, guild.as_deref(), conversation.kind);
            message.mentions_me = stored.mentions_me;
            message.client_id = stored.client_id.take();
            if posted.reactions.is_none() {
                message.reactions = std::mem::take(&mut stored.reactions);
            }
            if let Some(raw) = &posted.poll {
                let (poll, added) = super::polls::convert(raw, stored.poll.as_deref());
                message.poll = poll.map(Box::new);
                files.files.extend(added);
            } else if stored.poll.is_some() {
                message.poll = stored.poll.take();
            }
            if message.thread.is_none() {
                message.thread = stored.thread.take();
            }
            stored = message;
            files
        } else {
            let me = self.me();
            let lookup = Lookup {
                discord: self,
                guild: guild.as_deref(),
                mentions: &posted.mentions,
            };
            let blur_explicit = !crate::hub::lock(&self.state).show_explicit_media;
            let place = Place {
                account: &self.ctx.account,
                me: &me,
                guild: guild.as_deref(),
                names: &lookup,
                author: None,
                blur_explicit,
            };
            content::patch(&mut stored, &posted, &place)
        };
        files.register(&self.ctx)?;
        self.ctx.message(channel, &stored)?;
        Ok(())
    }

    fn reacted(&self, reacting: Reacting, added: bool) -> Result<(), Failure> {
        let me = self.me();
        let is_burst = reacting.burst || reacting.kind == 1;
        let single = reacting.emoji.iter().map(|emoji| (emoji, std::slice::from_ref(&reacting.user_id)));
        let many = reacting.reactions.iter().map(|many| (&many.emoji, many.users.as_slice()));
        for (emoji, users) in single.chain(many) {
            let (spelled, file) = emoji.spelled();
            if let Some(file) = &file {
                self.ctx.media(std::slice::from_ref(file))?;
            }
            for user in users {
                let reaction = Reaction {
                    emoji: spelled.clone(),
                    file: file.as_ref().map(|(file, _)| file.clone()),
                    count: if is_burst { 0 } else { 1 },
                    mine: !is_burst && *user == me,
                    // An event names one id, but a message read from history carries counts
                    // only, so the store keeps no list for Discord.
                    who: Vec::new(),
                    burst: if is_burst { 1 } else { 0 },
                    mine_burst: is_burst && *user == me,
                    burst_colors: if is_burst { reacting.burst_colors.clone() } else { Vec::new() },
                };
                self.ctx.reacted(&reacting.channel_id, &reacting.message_id, &reaction, added)?;
            }
        }
        Ok(())
    }

    /// Every reaction removed, or every one of a single emoji.
    fn unreacted(&self, removed: Reacting) -> Result<(), Failure> {
        let Some(mut stored) = self.ctx.stored_message(&removed.channel_id, &removed.message_id)? else {
            return Ok(());
        };
        match removed.emoji.as_ref().map(|emoji| emoji.spelled().0) {
            Some(emoji) => stored.reactions.retain(|reaction| reaction.emoji != emoji),
            None => stored.reactions.clear(),
        }
        Ok(self.ctx.message(&removed.channel_id, &stored)?)
    }

    /// Read on another device (or acknowledged from here): the count goes, and the marker moves.
    fn acked(&self, acked: Acked) -> Result<(), Failure> {
        // A manual ack is the user moving the marker, including back to an older message.
        // The forward-only guard below stays for every other ack: a refused ack on a blocked
        // DM must not put the badge back.
        if super::older_ack_applies(acked.manual) {
            {
                let mut state = crate::hub::lock(&self.state);
                if let Some(ack) = state.acks.get_mut(&acked.channel_id) {
                    ack.held = None;
                }
            }
            self.ctx.manual_ack(&acked.channel_id, &acked.message_id, acked.mention_count)?;
            self.ctx.forum_badge(&acked.channel_id)?;
            return Ok(());
        }
        let Some(conversation) = self.ctx.known(&acked.channel_id)? else {
            return Ok(());
        };
        // An ack of a marker we have already passed is Discord repeating the old one. Applying
        // it would unread a blocked DM whose ack Discord refused.
        if let Some(last) = conversation.last_read.as_deref().filter(|id| !id.is_empty()) {
            let ack_n = number(&acked.message_id);
            let last_n = number(last);
            let already = conversation.unread == 0 && conversation.mentions == 0;
            if last_n > ack_n || (last_n >= ack_n && already) {
                return Ok(());
            }
        }
        let caught_up = seconds(&acked.message_id) >= conversation.updated;
        let mentions = acked.mention_count.unwrap_or(0);
        let (unread, mentions) = match (caught_up, conversation.kind.is_direct()) {
            (true, _) => (0, 0),
            (false, true) => (mentions.max(1), 0),
            (false, false) => (1, mentions),
        };
        self.ctx.counts(&acked.channel_id, unread, mentions, Some(&acked.message_id), conversation.updated)?;
        if conversation.kind == ConversationKind::Thread {
            self.ctx.forum_badge(&acked.channel_id)?;
        }
        Ok(())
    }

    fn related(&self, relationship: Relationship) -> Result<(), Failure> {
        let Some(user) = &relationship.user else {
            return Ok(());
        };
        let row = user.person(relationship.nickname.as_deref());
        {
            let mut state = lock(&self.state);
            state.users.insert(user.id.clone(), row.name.clone());
            state.rows.insert(user.id.clone(), row.clone());
            state.relations.insert(user.id.clone(), relationship.relation());
        }
        self.ctx.media(&[user.avatar()])?;
        self.ctx.people(&[row])?;
        self.ctx.relation(&user.id, relationship.relation())?;
        Ok(())
    }

    fn typing_started(&self, typing: Typing) {
        if typing.user_id == self.me() {
            return;
        }
        let named = typing.member.as_ref().map(|member| member.name().to_owned()).filter(|name| !name.is_empty());
        let named = named.or_else(|| lock(&self.state).users.get(&typing.user_id).cloned());
        let name = named.unwrap_or_else(|| "Someone".to_owned());
        self.ctx.typing(&typing.channel_id, &typing.user_id, &name, TYPING_SECONDS);
    }

    /// Channels of a server we hold no subscription for got newer messages: their rows turn
    /// unread without the messages being fetched.
    fn passive(&self, passive: Passive) -> Result<(), Failure> {
        for newest in passive.channel_unread_updates.iter().chain(&passive.updated_channels) {
            let (Some(last), Some(conversation)) = (&newest.last_message_id, self.ctx.known(&newest.id)?) else {
                continue;
            };
            let listed = matches!(
                conversation.kind,
                ConversationKind::Channel | ConversationKind::Announcement | ConversationKind::Thread
            );
            let read = conversation.last_read.as_deref().is_some_and(|read| number(read) >= number(last));
            if listed && !read && seconds(last) > conversation.updated {
                self.ctx.counts(&newest.id, conversation.unread.max(1), conversation.mentions, None, seconds(last))?;
                if conversation.kind == ConversationKind::Thread {
                    self.ctx.forum_badge(&newest.id)?;
                }
            }
        }
        if !passive.updated_voice_states.is_empty() || !passive.removed_voice_states.is_empty() {
            self.voice_states(passive.guild_id.as_deref(), &passive.updated_voice_states);
            self.voice_left(&passive.removed_voice_states);
        }
        Ok(())
    }

    /// The user changed their status or reordered their servers, on any device. A partial
    /// update carries only what changed, so the status is read from either kind and the order
    /// only from a whole one.
    fn settings_proto(&self, update: SettingsUpdate) -> Result<(), Failure> {
        // Type 2 is `FrecencyUserSettings`: favourites and frecency for the picker. A partial
        // update still carries the whole proto Discord sent, so the blob is replaced whole.
        if update.settings.kind == 2 {
            if let Some(bytes) = proto::decode_settings(&update.settings.proto) {
                let mut state = lock(&self.state);
                state.frecency = bytes;
                state.frecency_loaded = true;
            }
            self.forget_gif_pages();
            return Ok(());
        }
        if update.settings.kind != 1 {
            return Ok(());
        }
        if let Some(status) = proto::status_settings(&update.settings.proto) {
            self.own_status(status);
        }
        if let Some(privacy) = proto::privacy_settings(&update.settings.proto) {
            lock(&self.state).privacy_settings = privacy;
        }
        if let Some(text) = proto::text_and_images_settings(&update.settings.proto) {
            lock(&self.state).text_and_images = text;
        }
        if update.partial {
            return Ok(());
        }
        lock(&self.state).show_explicit_media = !proto::blur_explicit_media(&update.settings.proto);
        if let Some(raw_block) = proto::guild_folders_settings(&update.settings.proto) {
            lock(&self.state).guild_folders_settings = raw_block;
        }
        if let Some(folders) = proto::guild_folders(&update.settings.proto) {
            lock(&self.state).folders = folders.clone();
            self.record_folders(&folders)?;
        }
        let Some(order) = proto::guild_order(&update.settings.proto) else {
            return Ok(());
        };
        {
            let mut state = lock(&self.state);
            for (id, info) in &mut state.guilds {
                if let Some(position) = order.iter().position(|placed| placed == id) {
                    info.position = position as i32;
                }
            }
        }
        Ok(self.spaces()?)
    }
}
