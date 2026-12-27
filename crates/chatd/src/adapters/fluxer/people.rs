//! What chatd asks about people, servers and conversations as a whole: members, profiles,
//! friends, invites, mutes, threads and search.

use super::super::discord::model::{iso_seconds, iso_timestamp, seconds, snowflake_from_unix, user_banner, Channel, NEWS_THREAD, PRIVATE_THREAD, PUBLIC_THREAD};
use super::super::discord::model::{guild_icon, member_avatar};
use super::super::{About, ChannelThreadsPage, ConversationAbout, Members, Refusal, SearchPage, SearchScope};
use super::api::escaped;
use super::live::BLOCK;
use super::model::{self, id, read};
use super::serve::{answer, made, refused};
use super::*;
use protocol::{ConversationKind, InvitePreview, MemberSection, MentionHit, MessageHit, ModerateAction, Notify, Person, RelateAction, SearchFilters, SearchHas, SearchSort, Watching};

/// The right to see who is in a channel, which only Fluxer has.
const VIEW_MEMBERS: u64 = 1 << 54;
/// People named on a profile card.
const MUTUAL: usize = 25;
const HITS: u32 = 25;

impl Fluxer {
    pub(super) fn serve_people(&self, command: Command) {
        match command {
            Command::SearchPeople(query) => self.find_members(query.trim()),
            Command::Members { conversation_id, offset, limit, reply } => answer(reply, self.members(&conversation_id, offset, limit)),
            Command::MembersAdd { conversation_id, people, reply, .. } => {
                let add = |who: &String| self.call("PUT", &format!("/channels/{conversation_id}/recipients/{who}"), None).map(drop);
                answer(reply, people.iter().try_for_each(add).map_err(Refusal::from));
            }
            Command::MembersRemove { conversation_id, person, reply } => answer(reply, self.done("DELETE", &format!("/channels/{conversation_id}/recipients/{person}"), None)),
            Command::ConversationUpdate { conversation_id, title, topic, reply, .. } => {
                let mut body = serde_json::Map::new();
                body.extend(title.map(|title| ("name".to_owned(), json!(title))));
                body.extend(topic.map(|topic| ("topic".to_owned(), json!(topic))));
                answer(reply, self.done("PATCH", &format!("/channels/{conversation_id}"), Some(Value::Object(body))));
            }
            Command::StartDirect { person_id, reply } => {
                let open = lock(&self.state).privates.iter().find(|(_, private)| !private.group && private.people == [person_id.clone()]).map(|(id, _)| id.clone());
                answer(reply, open.map_or_else(|| self.open_private(&json!({"recipient_id": person_id})), Ok));
            }
            Command::StartGroup { people, title: name, reply } | Command::CreateGroup { members: people, name, reply } => answer(reply, self.group(&people, name)),
            Command::StartThread { conversation_id, message_id, name, private, auto_archive_minutes, first_message, reply } => {
                answer(reply, self.start_thread(&conversation_id, message_id.as_deref(), &name, private, auto_archive_minutes, first_message.trim()));
            }
            Command::ChannelThreads { conversation_id, archived, query, cursor, reply } => {
                answer(reply, self.channel_threads(&conversation_id, archived, query.trim(), cursor.as_deref()));
            }
            Command::ThreadUpdate { conversation_id, name, archived, locked, auto_archive_minutes, slowmode_seconds, reply } => {
                let mut body = serde_json::Map::new();
                body.extend(name.map(|name| ("name".to_owned(), json!(name.trim().chars().take(100).collect::<String>()))));
                body.extend(archived.map(|archived| ("archived".to_owned(), json!(archived))));
                body.extend(locked.map(|locked| ("locked".to_owned(), json!(locked))));
                body.extend(auto_archive_minutes.map(|minutes| ("auto_archive_duration".to_owned(), json!(minutes))));
                body.extend(slowmode_seconds.map(|seconds| ("rate_limit_per_user".to_owned(), json!(seconds))));
                // The gateway says what became of it.
                answer(reply, self.done("PATCH", &format!("/channels/{conversation_id}"), Some(Value::Object(body))));
            }
            Command::DeleteThread { conversation_id, reply } => answer(reply, self.done("DELETE", &format!("/channels/{conversation_id}"), None)),
            Command::FollowThread { conversation_id, on, reply } => {
                let method = if on { "PUT" } else { "DELETE" };
                answer(reply, self.done(method, &format!("/channels/{conversation_id}/thread-members/@me"), None));
            }
            Command::Profile { person_id, reply } => answer(reply, self.profile(&person_id, None)),
            Command::ProfileIn { person_id, space_id, reply } => answer(reply, self.profile(&person_id, Some(&space_id))),
            Command::ConversationInfo { conversation_id, reply } => answer(reply, self.info(&conversation_id)),
            Command::Mentions { before, everyone, roles, space_id, limit, reply } => {
                answer(reply, self.mentions(before.as_deref(), everyone, roles, space_id.as_deref(), limit));
            }
            Command::Moderate { space_id, person_id, action, reason, reply } => answer(reply, self.moderate(&space_id, &person_id, action, reason.trim())),
            Command::InvitePreview { code, reply, .. } => answer(reply, self.invite(&code)),
            Command::InviteJoin { code, reply } => answer(reply, self.join(&code)),
            Command::CreateInviteLink { conversation_id, space_id, max_age, max_uses, temporary, reply } => {
                answer(reply, self.make_invite(conversation_id, space_id, max_age, max_uses, temporary));
            }
            Command::SetMute { conversation_id, notify, until, reply } => answer(reply, self.mute(&conversation_id, notify, until)),
            Command::SetSpaceNotify { space_id, notify, until, category, reply } => answer(reply, self.mute_space(&space_id, category, notify, until)),
            Command::Leave { conversation_id, silent, reply } => {
                let done = self.done("DELETE", &format!("/channels/{conversation_id}?silent={silent}"), None);
                answer(reply, done.and_then(|()| self.ctx.conversation_gone(&conversation_id).map_err(refused)));
            }
            Command::CloseDirect { conversation_id, reply } => {
                let done = self.done("DELETE", &format!("/channels/{conversation_id}"), None);
                answer(reply, done.and_then(|()| self.ctx.conversation_gone(&conversation_id).map_err(refused)));
            }
            Command::LeaveSpace { space_id, reply } => answer(reply, self.done("DELETE", &format!("/users/@me/guilds/{space_id}"), None)),
            Command::Relate { person_id, action, reply } => answer(reply, self.relate(&person_id, action)),
            Command::AddFriend { username, reply } => answer(reply, self.add_friend(&username)),
            Command::SetPresence { presence, status, status_emoji, clear_at, reply } => answer(reply, self.set_presence(presence, status, status_emoji, clear_at)),
            Command::SetNickname { space_id, nickname, reply } => answer(reply, self.done("PATCH", &format!("/guilds/{space_id}/members/@me"), Some(json!({"nick": nickname})))),
            Command::SetNote { person_id, text, reply } => {
                let note = Some(&text).filter(|text| !text.is_empty());
                answer(reply, self.done("PUT", &format!("/users/@me/notes/{person_id}"), Some(json!({"note": note}))));
            }
            Command::SetFriendNickname { person_id, nickname, reply } => {
                answer(reply, self.done("PATCH", &format!("/users/@me/relationships/{person_id}"), Some(json!({"nickname": nickname}))));
            }
            Command::Search { query, scope, filters, cursor, reply, .. } => answer(reply, self.search(query.trim(), &scope, &filters, cursor.as_deref())),
            Command::CallJoin(id) | Command::CallJoinVideo(id) => self.call_join(&id),
            Command::CallLeave(id) => self.call_leave(&id),
            Command::CallAudio { muted, deafened } => self.call_audio(muted, deafened),
            Command::CallRing { conversation_id, people, reply } => answer(reply, self.call_ring(&conversation_id, people, true)),
            Command::CallStopRinging { conversation_id, people, reply } => answer(reply, self.call_ring(&conversation_id, people, false)),
            Command::CallModerate { conversation_id, person_id, server_muted, server_deafened, reply } => {
                let mut change = serde_json::Map::new();
                change.extend(server_muted.map(|on| ("mute".to_owned(), json!(on))));
                change.extend(server_deafened.map(|on| ("deaf".to_owned(), json!(on))));
                answer(reply, self.voice_moderate(&conversation_id, &person_id, Value::Object(change)));
            }
            Command::CallMove { conversation_id, person_id, to, reply } => answer(reply, self.voice_moderate(&conversation_id, &person_id, json!({"channel_id": to}))),
            Command::SignOut(reply) => answer(reply, self.done("POST", "/auth/logout", None)),
            other => other.unsupported(&self.ctx),
        }
    }

    /// Asks for something whose answer is only that it was done.
    fn done(&self, method: &str, path: &str, body: Option<Value>) -> Result<(), Refusal> {
        self.call(method, path, body.as_ref())?;
        Ok(())
    }

    /// What is on screen changed.
    pub(super) fn watch(&self, watching: &Watching) {
        self.rewatch(false);
        let shown = watching.space.as_ref().filter(|space| space.account() == self.ctx.account).map(|space| space.id.clone());
        self.voice_watch(shown);
        let open = watching.conversation.as_ref().filter(|key| key.account() == self.ctx.account);
        if let (Some(open), Some((first, count))) = (open, watching.members) {
            let guild = lock(&self.state).guilds.values().find(|info| info.channel(&open.id).is_some_and(|channel| !channel.is_thread())).map(|info| info.id.clone());
            if let Some(guild) = guild {
                // Headings are rows too, so the last row is a little further down.
                self.watch_members(&guild, &open.id, first, first + count.min(BLOCK * 2));
            }
        }
    }

    fn members(&self, channel: &str, offset: u32, limit: u32) -> Result<Members, Refusal> {
        let private = lock(&self.state).privates.get(channel).cloned();
        if let Some(private) = private {
            let ids = std::iter::once(self.me.clone()).chain(private.people);
            return Ok(self.listed(ids, &private.owner, offset, limit));
        }
        let known = self.ctx.known(channel).map_err(refused)?.ok_or_else(|| refused("This conversation is gone."))?;
        if known.kind == ConversationKind::Thread {
            let answer = self.get(&format!("/channels/{channel}/thread-members"))?;
            let ids: Vec<String> = answer.as_array().into_iter().flatten().map(|member| id(&member["user_id"])).filter(|id| safe_id(id)).collect();
            if let Some(guild) = self.guild_of(&known) {
                self.ask_members(&guild, ids.iter().cloned());
            }
            return Ok(self.listed(ids.into_iter(), &known.owner, offset, limit));
        }
        let guild = self.guild_of(&known).ok_or(Refusal::Unsupported)?;
        let may = {
            let state = lock(&self.state);
            state.guilds.get(&guild).and_then(|info| Some(info.permissions(&self.me, info.channel(channel)?))).unwrap_or(0)
        };
        if may & VIEW_MEMBERS == 0 {
            return Err(refused("This server does not show who is in this channel."));
        }
        self.watch_members(&guild, channel, offset, offset + limit);
        let home = self.home()?;
        let mut files = Vec::new();
        let found = {
            let state = lock(&self.state);
            let Some((list, info)) = state.list.as_ref().filter(|list| list.channel == channel && list.heard).zip(state.guilds.get(&guild)) else {
                return Ok(Members { pending: true, sections: Vec::new(), members: Vec::new() });
            };
            let sections = list.groups.iter().map(|(id, count)| MemberSection {
                name: match id.as_str() {
                    "online" => "Online".to_owned(),
                    "offline" => "Offline".to_owned(),
                    role => info.roles.get(&number(role)).map_or_else(|| "Members".to_owned(), |role| role.name.clone()),
                },
                count: *count,
            });
            let total: u32 = list.groups.iter().map(|(_, count)| count).sum();
            let mut pending = false;
            let mut members = Vec::new();
            for nth in offset..offset.saturating_add(limit).min(total) {
                let Some((user, seat, status)) = list.row(nth).and_then(|row| list.rows.get(&row)) else {
                    // Rows are handed over from `offset` on without a hole.
                    pending = true;
                    break;
                };
                let picture = home.site.avatar(user);
                let mut person = Person::new(self.ctx.key(&user.id), user.name());
                person.handle = model::handle(user, home.site.tags);
                person.avatar = picture.as_ref().map(|(file, _)| file.clone());
                person.bot = user.bot;
                person.nickname.clone_from(&seat.nick);
                person.relation = state.relations.get(&user.id).copied().unwrap_or_default();
                person.presence = presence_of(if status.is_empty() { "offline" } else { status });
                person.role_color = state.color(&guild, &seat.roles);
                files.extend(picture);
                members.push(person);
            }
            Members { pending, sections: sections.collect(), members }
        };
        self.ctx.media(&files).map_err(refused)?;
        Ok(found)
    }

    /// People known by their ids alone.
    fn listed(&self, ids: impl Iterator<Item = String>, owner: &str, offset: u32, limit: u32) -> Members {
        let ids: Vec<String> = ids.collect();
        let count = ids.len() as u32;
        let state = lock(&self.state);
        let members = ids.into_iter().skip(offset as usize).take(limit as usize).map(|id| {
            let mut person = Person::new(self.ctx.key(&id), state.users.get(&id).cloned().unwrap_or_default());
            person.relation = state.relations.get(&id).copied().unwrap_or_default();
            person.presence = self.ctx.presence_of(&id);
            if !owner.is_empty() && id == owner {
                person.title = "Owner".to_owned();
            }
            person
        });
        Members { pending: false, sections: vec![MemberSection { name: "Members".to_owned(), count }], members: members.collect() }
    }

    fn open_private(&self, body: &Value) -> Result<String, Refusal> {
        let answer = self.call("POST", "/users/@me/channels", Some(body))?;
        let channel = model::channel(&answer).ok_or_else(|| refused("Fluxer's answer was not one tinyclient reads."))?;
        let home = self.home()?;
        self.direct(&channel, &HashMap::new(), &home.site).map_err(refused)?.ok_or_else(|| refused("Fluxer did not open that conversation."))
    }

    fn group(&self, people: &[String], name: Option<String>) -> Result<String, Refusal> {
        let id = self.open_private(&json!({"recipients": people}))?;
        if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
            self.done("PATCH", &format!("/channels/{id}"), Some(json!({"name": name.trim()})))?;
        }
        Ok(id)
    }

    /// The threads of a channel, running or archived, a page at a time.
    fn channel_threads(&self, channel: &str, archived: bool, query: &str, cursor: Option<&str>) -> Result<ChannelThreadsPage, Refusal> {
        let parent = self.ctx.known(channel).map_err(refused)?.ok_or_else(|| refused("This conversation is gone."))?;
        if !matches!(parent.kind, ConversationKind::Channel | ConversationKind::Announcement | ConversationKind::Forum) {
            return Err(refused("Only channels and forums have threads."));
        }
        let offset: usize = cursor.and_then(|cursor| cursor.parse().ok()).unwrap_or(0);
        let name: String = query.chars().take(100).collect();
        let name = if name.is_empty() { String::new() } else { format!("&name={}", escaped(&name)) };
        let page = self.call("GET", &format!("/channels/{channel}/threads/search?archived={archived}&limit=25&offset={offset}{name}"), None)?;
        if page["code"] == "SEARCH_INDEX_NOT_READY" {
            return Err(refused("The server is still putting its threads in order. Try again in a moment."));
        }
        let guild = parent.space.as_deref().unwrap_or_default();
        let found = page["threads"].as_array().map_or(0, Vec::len);
        let mut threads = Vec::new();
        for thread in page["threads"].as_array().into_iter().flatten().take(25) {
            let mut thread = thread.clone();
            let member = page["members"].as_array().into_iter().flatten().find(|member| member["id"] == thread["id"]);
            if let (Some(member), true) = (member, thread["member"].is_null()) {
                thread["member"] = member.clone();
            }
            let Some(listed) = model::channel(&thread).filter(Channel::is_thread) else { continue };
            if self.ctx.known(&listed.id).map_err(refused)?.is_none() {
                self.thread_changed(guild, &thread).map_err(refused)?;
            }
            let Some(conversation) = self.ctx.known(&listed.id).map_err(refused)? else { continue };
            let state = listed.thread_metadata.clone().unwrap_or_default();
            let ended = state.archive_timestamp.as_deref().and_then(iso_seconds);
            let last_activity = listed.last_message_id.as_deref().filter(|id| !id.is_empty()).map(seconds).or(ended).unwrap_or(conversation.updated);
            let replies = thread["message_count"].as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32;
            threads.push(protocol::ChannelThread { conversation, replies, last_activity, locked: state.locked });
        }
        let more = page["has_more"].as_bool() == Some(true) && found > 0;
        Ok(ChannelThreadsPage { threads, cursor: more.then(|| (offset + found).to_string()), more })
    }

    fn start_thread(&self, channel: &str, message: Option<&str>, name: &str, private: bool, minutes: Option<u32>, first: &str) -> Result<String, Refusal> {
        let parent = self.ctx.known(channel).map_err(refused)?.ok_or_else(|| refused("This conversation is gone."))?;
        if !matches!(parent.kind, ConversationKind::Channel | ConversationKind::Announcement) {
            return Err(refused("A thread can only be started in a channel."));
        }
        let name: String = name.trim().chars().take(100).collect();
        let mut body = json!({"name": if name.is_empty() { "Thread" } else { &name }});
        if let Some(minutes) = minutes {
            body["auto_archive_duration"] = json!(minutes);
        }
        let path = match message {
            Some(_) if private => return Err(refused("A thread started from a message cannot be private.")),
            Some(message) => {
                if let Some(there) = self.can_begin(channel, message)? {
                    return Ok(there);
                }
                format!("/channels/{channel}/messages/{message}/threads")
            }
            None => {
                body["type"] = json!(match parent.kind {
                    ConversationKind::Announcement => NEWS_THREAD,
                    _ if private => PRIVATE_THREAD,
                    _ => PUBLIC_THREAD,
                });
                format!("/channels/{channel}/threads")
            }
        };
        let mut answer = self.call("POST", &path, Some(&body))?;
        let thread = made(&answer)?;
        if answer["member"].is_null() {
            // Whoever starts a thread is in it.
            answer["member"] = json!({"id": thread, "user_id": self.me, "flags": 0});
        }
        self.thread_changed(parent.space.as_deref().unwrap_or_default(), &answer).map_err(refused)?;
        if !first.is_empty() {
            // The thread stands even when its first message does not go.
            let sent = self.call("POST", &format!("/channels/{thread}/messages"), Some(&json!({"content": first})));
            self.report("a thread's first message", sent.map(drop));
        }
        Ok(thread)
    }

    fn profile(&self, who: &str, space: Option<&str>) -> Result<About, Refusal> {
        let home = self.home()?;
        let here = space.map(|space| format!("&guild_id={space}")).unwrap_or_default();
        let answer = self.get(&format!("/users/{who}/profile?with_mutual_friends=true&with_mutual_guilds=true{here}"))?;
        let (own, member) = (&answer["user_profile"], &answer["guild_member_profile"]);
        // What the person wrote for this server goes before what they wrote for all.
        let said = |field: &str| [&member[field], &own[field]].into_iter().find_map(|text| text.as_str().filter(|text| !text.is_empty())).unwrap_or_default().to_owned();
        let mut files = Vec::new();
        let mut keep = |picture: Option<(protocol::MediaFile, String)>| picture.and_then(|picture| home.site.file(picture)).map(|picture| { files.push(picture.clone()); picture.0 });
        let banner = keep(own["banner"].as_str().and_then(|hash| user_banner(who, hash)));
        let avatar = keep(space.zip(answer["guild_member"]["avatar"].as_str()).and_then(|(space, hash)| member_avatar(space, who, hash)));
        let friends: Vec<User> = model::list(&answer["mutual_friends"]);
        let mut about = About {
            bio: said("bio"),
            pronouns: said("pronouns"),
            accent: [&member["accent_color"], &own["accent_color"]].into_iter().find_map(Value::as_u64).map(|color| (color & 0x00FF_FFFF) as u32),
            server_profile: avatar.is_some() || member["bio"].as_str().is_some_and(|bio| !bio.is_empty()),
            banner,
            avatar,
            since: Some(seconds(who)).filter(|since| *since > 0),
            utc_offset: answer["timezone_offset"].as_i64().and_then(|minutes| i32::try_from(minutes * 60).ok()),
            mutual_friends: friends.len() as u32,
            ..About::default()
        };
        let state = lock(&self.state);
        about.note = state.notes.get(who).cloned().unwrap_or_default();
        for friend in friends.iter().take(MUTUAL) {
            let mut person = Person::new(self.ctx.key(&friend.id), state.users.get(&friend.id).cloned().unwrap_or_else(|| friend.name().to_owned()));
            person.handle = model::handle(friend, home.site.tags);
            person.relation = Relation::Friend;
            let picture = home.site.avatar(friend);
            person.avatar = picture.as_ref().map(|(file, _)| file.clone());
            files.extend(picture);
            about.mutual_people.push(person);
        }
        let shared: Vec<protocol::MutualSpace> = answer["mutual_guilds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|guild| {
                let info = state.guilds.get(&id(&guild["id"]))?;
                Some(protocol::MutualSpace { key: self.ctx.key(&info.id), name: info.name.clone(), nickname: guild["nick"].as_str().unwrap_or_default().to_owned() })
            })
            .collect();
        about.mutual_total = shared.len() as u32;
        about.mutual_space_items = shared.into_iter().take(protocol::MUTUAL_SPACES).collect();
        about.mutual_spaces = about.mutual_space_items.iter().map(|space| space.name.clone()).collect();
        if let (Some(info), Some(member)) = (space.and_then(|space| state.guilds.get(space)), read::<Member>(&answer["guild_member"])) {
            about.nickname = member.nick.clone().unwrap_or_default();
            about.role_ids = member.roles.iter().filter(|role| **role != info.id).take(100).cloned().collect();
            about.roles = about.role_ids.iter().filter_map(|role| info.roles.get(&number(role))).map(|role| role.name.clone()).take(protocol::PROFILE_ROLES).collect();
            about.joined = answer["guild_member"]["joined_at"].as_str().and_then(iso_seconds);
        }
        drop(state);
        self.ctx.media(&files).map_err(refused)?;
        Ok(about)
    }

    fn info(&self, channel: &str) -> Result<ConversationAbout, Refusal> {
        let known = self.ctx.known(channel).map_err(refused)?.ok_or_else(|| refused("This conversation is gone."))?;
        let home = self.home()?;
        let guild = self.guild_of(&known);
        let now = crate::hub::now();
        let state = lock(&self.state);
        let info = guild.as_ref().and_then(|guild| state.guilds.get(guild));
        let notify = match info {
            Some(info) => info.quiet.notify(channel, known.group.as_deref().or(known.parent.as_deref()), info.default_level, now),
            None => state.quiet_directs.notify(channel, None, 0, now),
        };
        let list = state.list.as_ref().filter(|list| list.channel == channel && list.heard);
        let count = |offline: bool| list.map(|list| list.groups.iter().filter(|(id, _)| offline || id != "offline").map(|(_, count)| count).sum());
        Ok(ConversationAbout {
            description: known.topic.clone(),
            members: state.privates.get(channel).map(|private| private.people.len() as u32 + 1).or_else(|| count(true)),
            online: count(false),
            created: Some(seconds(channel)).filter(|_| channel != self.me),
            notify,
            link: format!("{}/channels/{}/{channel}", home.site.webapp, guild.as_deref().unwrap_or("@me")),
            ..ConversationAbout::default()
        })
    }

    /// Messages that are not in the conversation on screen, each with where it is.
    fn hits(&self, answer: &Value) -> Result<Vec<(protocol::Conversation, protocol::Message, bool, bool)>, Refusal> {
        let mut found = Vec::new();
        for message in answer.as_array().into_iter().flatten() {
            let Some(posted) = model::posted(message) else { continue };
            // One in a conversation that is not shown has nowhere to be opened.
            let Some(known) = self.ctx.known(&posted.channel_id).map_err(refused)?.filter(|_| self.ctx.listable(&posted.channel_id)) else { continue };
            let guild = self.guild_of(&known);
            let (message, files) = self.convert(&posted, guild.as_deref(), known.kind)?;
            files.register(&self.ctx).map_err(refused)?;
            found.push((known, message, posted.mention_everyone, !posted.mention_roles.is_empty()));
        }
        Ok(found)
    }

    fn mentions(&self, before: Option<&str>, everyone: bool, roles: bool, space: Option<&str>, limit: u32) -> Result<(Vec<MentionHit>, bool, Option<String>), Refusal> {
        let limit = limit.clamp(1, 50);
        let mut path = format!("/users/@me/mentions?limit={limit}&roles={roles}&everyone={everyone}");
        for (name, value) in [("before", before), ("guild_id", space)] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                path.push_str(&format!("&{name}={}", escaped(value)));
            }
        }
        let answer = self.get(&path)?;
        let page = answer.as_array().map_or(&[][..], Vec::as_slice);
        let more = page.len() >= limit as usize;
        // The next page begins at the last message of this one, shown or not.
        let cursor = page.last().filter(|_| more).map(|last| id(&last["id"]));
        let hits = self.hits(&answer)?.into_iter().map(|(known, message, everyone, role)| MentionHit {
            conversation: known.key,
            sent: message.sent,
            text: crate::store::preview_text(&message),
            sender: message.sender.name,
            sender_avatar: message.sender.avatar,
            message_id: message.id,
            title: known.title,
            space_title: known.space_title,
            mentions_everyone: everyone,
            mentions_role: role,
        });
        Ok((hits.collect(), more, cursor))
    }

    fn search(&self, query: &str, scope: &SearchScope, filters: &SearchFilters, cursor: Option<&str>) -> Result<SearchPage, Refusal> {
        let page: u32 = cursor.and_then(|cursor| cursor.parse().ok()).unwrap_or(1).max(1);
        let mut body = json!({"hits_per_page": HITS, "page": page});
        if !query.is_empty() {
            body["content"] = json!(query);
        }
        match scope {
            SearchScope::Space(space) => (body["scope"], body["context_guild_id"]) = (json!("current"), json!(space)),
            SearchScope::Conversation(channel) => {
                (body["scope"], body["context_channel_id"], body["channel_ids"]) = (json!("current"), json!(channel), json!([channel]));
                if let Some(guild) = lock(&self.state).guild_of(channel) {
                    body["context_guild_id"] = json!(guild);
                }
            }
            SearchScope::Account => body["scope"] = json!("open_dms_and_all_guilds"),
            SearchScope::Home => body["scope"] = json!("all_dms"),
        }
        if let Some(channel) = &filters.in_channel {
            body["channel_ids"] = json!([channel.id]);
        }
        if let Some(from) = &filters.from {
            body["author_id"] = json!([from.id]);
        }
        let named: Vec<&str> = filters.mentions.iter().map(|key| key.id.as_str()).chain(filters.mentions_me.then_some(self.me.as_str())).collect();
        if !named.is_empty() {
            body["mentions"] = json!(named);
        }
        if let Some(has) = filters.has {
            body["has"] = json!([match has {
                SearchHas::Files => "file",
                SearchHas::Links => "link",
                SearchHas::Images => "image",
                SearchHas::Videos => "video",
                SearchHas::Embeds => "embed",
                SearchHas::Sounds => "sound",
                SearchHas::Stickers => "sticker",
                SearchHas::Polls => "poll",
            }]);
        }
        if let Some(pinned) = filters.pinned {
            body["pinned"] = json!(pinned);
        }
        // A moment is the lowest id a message of it can have.
        if let Some(before) = filters.before {
            body["max_id"] = json!(snowflake_from_unix(before).to_string());
        }
        if let Some(after) = filters.after {
            body["min_id"] = json!(snowflake_from_unix(after).to_string());
        }
        (body["sort_by"], body["sort_order"]) = match filters.sort {
            SearchSort::Newest => (json!("timestamp"), json!("desc")),
            SearchSort::Oldest => (json!("timestamp"), json!("asc")),
            SearchSort::Relevance => (json!("relevance"), json!("desc")),
        };
        let answer = self.call("POST", "/search/messages", Some(&body))?;
        if answer["indexing"].as_bool() == Some(true) {
            return Err(refused("Fluxer is still indexing these messages. Try again in a moment."));
        }
        let total = answer["total"].as_u64().map(|total| u32::try_from(total).unwrap_or(u32::MAX));
        let more = answer["messages"].as_array().is_some_and(|page| !page.is_empty()) && total.is_some_and(|total| page.saturating_mul(HITS) < total);
        let hits = self.hits(&answer["messages"])?.into_iter().map(|(known, message, ..)| MessageHit {
            conversation: known.key,
            sent: message.sent,
            snippet: crate::store::snippet(&crate::store::preview_text(&message), query),
            outgoing: message.outgoing,
            sender: message.sender.name,
            message_id: message.id,
            title: known.title,
            space_title: known.space_title,
            age_restricted: known.age_restricted,
        });
        Ok(SearchPage { hits: hits.collect(), cursor: more.then(|| (page + 1).to_string()), total })
    }

    fn moderate(&self, space: &str, who: &str, action: ModerateAction, reason: &str) -> Result<(), Refusal> {
        let member = format!("/guilds/{space}/members/{who}");
        let (method, path, mut body) = match action {
            ModerateAction::Kick => ("DELETE", member, json!({})),
            ModerateAction::Ban { delete_seconds } => ("PUT", format!("/guilds/{space}/bans/{who}"), json!({"delete_message_seconds": delete_seconds.min(604_800)})),
            ModerateAction::Timeout { until } => ("PATCH", member, json!({"communication_disabled_until": iso_timestamp(until)})),
            ModerateAction::Untimeout => ("PATCH", member, json!({"communication_disabled_until": null})),
            ModerateAction::Nick { nick } => ("PATCH", member, json!({"nick": Some(nick.trim()).filter(|nick| !nick.is_empty())})),
        };
        if method == "PUT" && !reason.is_empty() {
            body["reason"] = json!(reason);
        }
        self.done(method, &path, (method != "DELETE").then_some(body))
    }

    /// An invite's code, out of the link it may have come as.
    fn code(&self, code: &str) -> Result<String, Refusal> {
        let home = self.home()?;
        let code = home.site.invited(code).unwrap_or(code);
        if code.is_empty() || code.len() > 64 || !code.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) {
            return Err(refused("That is not an invite of this instance."));
        }
        Ok(code.to_owned())
    }

    fn invite(&self, code: &str) -> Result<InvitePreview, Refusal> {
        let code = self.code(code)?;
        let answer = self.get(&format!("/invites/{code}"))?;
        let guild = &answer["guild"];
        let (space, channel) = (id(&guild["id"]), id(&answer["channel"]["id"]));
        let group = guild.is_null();
        let home = self.home()?;
        let icon = guild["icon"].as_str().and_then(|hash| guild_icon(&space, hash)).and_then(|icon| home.site.file(icon));
        self.ctx.media(icon.as_slice()).map_err(refused)?;
        let joined = {
            let state = lock(&self.state);
            if group { state.privates.contains_key(&channel) } else { state.guilds.contains_key(&space) }
        };
        let count = |field: &str| answer[field].as_u64().and_then(|count| u32::try_from(count).ok());
        Ok(InvitePreview {
            code,
            name: guild["name"].as_str().or(answer["channel"]["name"].as_str()).unwrap_or("Group").to_owned(),
            description: guild["description"].as_str().unwrap_or_default().to_owned(),
            icon: icon.map(|(file, _)| file),
            members: count("member_count"),
            online: count("presence_count"),
            space_id: (!group).then_some(space),
            channel_id: safe_id(&channel).then_some(channel),
            joined,
            event: None,
            request_needed: false,
        })
    }

    fn join(&self, code: &str) -> Result<(Option<String>, Option<String>, bool), Refusal> {
        let code = self.code(code)?;
        let answer = self.call("POST", &format!("/invites/{code}"), Some(&json!({})))?;
        let some = |value: &Value| Some(id(value)).filter(|id| safe_id(id));
        Ok((some(&answer["guild"]["id"]), some(&answer["channel"]["id"]), false))
    }

    fn make_invite(&self, channel: Option<String>, space: Option<String>, max_age: u32, max_uses: u32, temporary: bool) -> Result<String, Refusal> {
        use super::super::discord::model::{CREATE_INSTANT_INVITE, TEXT};
        let home = self.home()?;
        let channel = channel.or_else(|| {
            let state = lock(&self.state);
            let info = state.guilds.get(space.as_deref()?)?;
            let may = |channel: &&Channel| channel.kind == TEXT && info.can_view(&self.me, channel) && info.permissions(&self.me, channel) & CREATE_INSTANT_INVITE != 0;
            info.channels.iter().filter(may).min_by_key(|channel| channel.position).map(|channel| channel.id.clone())
        });
        let channel = channel.ok_or_else(|| refused("You cannot invite people here."))?;
        let answer = self.call("POST", &format!("/channels/{channel}/invites"), Some(&json!({"max_age": max_age, "max_uses": max_uses, "unique": true, "temporary": temporary})))?;
        let code = answer["code"].as_str().ok_or_else(|| refused("Fluxer's answer was not one tinyclient reads."))?;
        let base = if home.site.invite.is_empty() { format!("{}/invite", home.site.webapp) } else { home.site.invite.clone() };
        Ok(format!("{base}/{code}"))
    }

    fn mute(&self, channel: &str, notify: Notify, until: Option<i64>) -> Result<(), Refusal> {
        let known = self.ctx.known(channel).map_err(refused)?.ok_or_else(|| refused("This conversation is gone."))?;
        if known.kind == ConversationKind::Thread {
            // The flags are what a thread tells of: everything, mentions or nothing.
            let flags = match notify { Notify::All => 1 << 1, Notify::Mentions => 1 << 2, Notify::Nothing => 1 << 3 };
            let muted = notify == Notify::Nothing;
            self.done("PATCH", &format!("/channels/{channel}/thread-members/@me/settings"), Some(json!({"flags": flags, "muted": muted, "mute_config": quiet_until(until)})))?;
            return self.ctx.muted(channel, muted).map_err(refused);
        }
        self.override_one(known.space.as_deref(), channel, notify, until)
    }

    /// Sets one conversation's or category's own rule. The instance takes the whole list of them
    /// in the place of the one it has, so the others go along as they are.
    fn override_one(&self, space: Option<&str>, channel: &str, notify: Notify, until: Option<i64>) -> Result<(), Refusal> {
        let overrides = {
            let state = lock(&self.state);
            let quiet = match space {
                Some(space) => &state.guilds.get(space).ok_or_else(|| refused("This server is gone."))?.quiet,
                None => &state.quiet_directs,
            };
            let mut all = quiet.raw.clone();
            let before = all.get(channel).cloned().unwrap_or(Value::Null);
            all.insert(channel.to_owned(), rule(&before, notify, until));
            all
        };
        self.settings(space, json!({"channel_overrides": overrides}))
    }

    fn mute_space(&self, space: &str, category: Option<String>, notify: Notify, until: Option<i64>) -> Result<(), Refusal> {
        if let Some(category) = category {
            return self.override_one(Some(space), &category, notify, until);
        }
        let mut body = json!({"muted": notify == Notify::Nothing, "mute_config": quiet_until(until.filter(|_| notify == Notify::Nothing))});
        if let Some(level) = level(notify) {
            body["message_notifications"] = json!(level);
        }
        self.settings(Some(space), body)
    }

    fn settings(&self, space: Option<&str>, body: Value) -> Result<(), Refusal> {
        let answer = self.call("PATCH", &format!("/users/@me/guilds/{}/settings", space.unwrap_or("@me")), Some(&body))?;
        if answer.get("channel_overrides").is_some() {
            self.event("USER_GUILD_SETTINGS_UPDATE", &answer).map_err(refused)?;
        }
        Ok(())
    }

    fn relate(&self, who: &str, action: RelateAction) -> Result<(), Refusal> {
        let path = format!("/users/@me/relationships/{who}");
        let (method, body) = match action {
            RelateAction::Add => ("POST", Some(json!({}))),
            RelateAction::Accept => ("PUT", Some(json!({}))),
            RelateAction::Block => ("PUT", Some(json!({"type": 2}))),
            RelateAction::Ignore | RelateAction::Cancel | RelateAction::Remove | RelateAction::Unblock => ("DELETE", None),
            RelateAction::IgnoreUser | RelateAction::UnignoreUser => return Err(Refusal::Unsupported),
        };
        self.done(method, &path, body)
    }

    fn add_friend(&self, typed: &str) -> Result<(), Refusal> {
        let typed = typed.trim().trim_start_matches('@');
        let tags = self.home()?.site.tags;
        let (name, tag) = match typed.rsplit_once('#') {
            Some((name, tag)) if tag.len() == 4 && tag.bytes().all(|byte| byte.is_ascii_digit()) => (name, tag),
            // Where names carry a tag, one name is many people.
            _ if tags => return Err(refused("Enter the name with its tag, like name#1234.")),
            _ => (typed, "0000"),
        };
        if name.is_empty() {
            return Err(refused("Enter a Fluxer username."));
        }
        self.done("POST", "/users/@me/relationships", Some(json!({"username": name, "discriminator": tag})))
    }

    fn set_presence(&self, presence: Presence, status: Option<String>, emoji: Option<String>, clear_at: Option<i64>) -> Result<(), Refusal> {
        let word = match presence {
            Presence::Online => "online",
            Presence::Idle => "idle",
            Presence::Dnd | Presence::Busy => "dnd",
            Presence::Offline => "invisible",
            Presence::Unknown => return Err(Refusal::Unsupported),
        };
        let mut body = json!({"status": word});
        // Neither named: the words beside the name stay as they are.
        if status.is_some() || emoji.is_some() {
            let (text, emoji) = (status.unwrap_or_default(), emoji.unwrap_or_default());
            body["custom_status"] = if text.is_empty() && emoji.is_empty() {
                Value::Null
            } else {
                json!({"text": Some(text).filter(|text| !text.is_empty()), "emoji_name": Some(emoji).filter(|emoji| !emoji.is_empty()), "expires_at": clear_at.map(iso_timestamp)})
            };
        }
        self.done("PATCH", "/users/@me/settings", Some(body))?;
        lock(&self.state).status = word.to_owned();
        Ok(())
    }
}

fn quiet_until(until: Option<i64>) -> Value {
    match until.filter(|until| *until > crate::hub::now()) {
        Some(until) => json!({"end_time": iso_timestamp(until), "selected_time_window": until - crate::hub::now()}),
        None => Value::Null,
    }
}

fn level(notify: Notify) -> Option<u8> {
    match notify {
        Notify::All => Some(0),
        Notify::Mentions => Some(1),
        Notify::Nothing => None,
    }
}

/// One conversation's rule, with what the change does not name kept from the one before.
fn rule(before: &Value, notify: Notify, until: Option<i64>) -> Value {
    let muted = notify == Notify::Nothing;
    json!({
        "collapsed": before["collapsed"].as_bool().unwrap_or(false),
        // 3 is "as the server says".
        "message_notifications": level(notify).map_or_else(|| before["message_notifications"].as_u64().unwrap_or(3), u64::from),
        "muted": muted,
        "mute_config": if muted { quiet_until(until) } else { Value::Null },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mute_keeps_what_it_does_not_name() {
        let before = json!({"collapsed": true, "message_notifications": 1, "muted": false});
        assert_eq!(rule(&before, Notify::Nothing, None), json!({"collapsed": true, "message_notifications": 1, "muted": true, "mute_config": null}));
        assert_eq!(rule(&Value::Null, Notify::All, None), json!({"collapsed": false, "message_notifications": 0, "muted": false, "mute_config": null}));
        let until = crate::hub::now() + 3600;
        assert_eq!(rule(&before, Notify::Nothing, Some(until))["mute_config"]["end_time"], iso_timestamp(until));
    }
}
