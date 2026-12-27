//! What chatd asks of the account: history, sending, and everything done to a message. What is
//! about people and servers is in `people.rs`, and calls in `voice.rs`.

use super::super::discord::content::Files;
use super::super::discord::model::{Emoji, Posted, User, SUPPRESS_EMBEDS};
use super::super::discord::send::encode_waveform;
use super::super::{CatalogPage, Download, Refusal, Reply};
use super::api::escaped;
use super::model::{self, id};
use super::*;
use crate::blobs::upload::{self, Target, Upload};
use protocol::{CatalogItem, CatalogKind, Conversation, ConversationKind, DeleteScope, Message, MessageKind, Outgoing, PollDraft, SendState};

/// A message told to nobody by sound.
const SILENT: u32 = 1 << 12;
/// The one file of the message is a voice note.
const VOICE_NOTE: u32 = 1 << 13;
/// An attachment covered until it is asked for.
const SPOILER: u32 = 1 << 3;
/// A nonce the instance takes is this long.
const NONCE: usize = 32;
/// Custom emoji and stickers in one page of the picker.
const PICKS: usize = protocol::CATALOG_LIMIT;

/// Which page of a conversation to read.
enum Stretch<'a> {
    Newest,
    Before(&'a str),
    After(&'a str),
    Around(&'a str),
}

pub(super) fn refused(why: impl std::fmt::Display) -> Refusal {
    Refusal::Refused(why.to_string())
}

pub(super) fn answer<T>(reply: Reply<T>, done: Result<T, Refusal>) {
    let _ = reply.send(done);
}

impl Fluxer {
    /// One command from chatd.
    pub(super) fn serve(&self, command: Command) {
        match command {
            Command::Backfill(id) | Command::Warm(id) => self.backfill(&id),
            Command::History { conversation_id, before } => self.report("older messages", self.read_page(&conversation_id, Stretch::Before(&before))),
            Command::HistoryAfter { conversation_id, after } => self.report("newer messages", self.read_page(&conversation_id, Stretch::After(&after))),
            Command::HistoryAround { conversation_id, around } => self.report("the messages around one", self.read_page(&conversation_id, Stretch::Around(&around))),
            Command::OpenSpace(_) => self.rewatch(false),
            Command::Watch(watching) => self.watch(&watching),
            Command::MarkRead { conversation_id, message_id } => {
                // A conversation with oneself has nothing unread in it.
                if conversation_id != self.me && safe_id(&message_id) {
                    self.report("mark read", self.call("POST", &format!("/channels/{conversation_id}/messages/{message_id}/ack"), Some(&json!({}))).map(drop));
                }
            }
            Command::MarkUnread { conversation_id, message_id, mentions } => self.report("mark unread", self.mark_unread(&conversation_id, &message_id, mentions)),
            Command::AckBulk { reads } => {
                for some in reads.chunks(100) {
                    let read: Vec<Value> = some.iter().map(|(channel, message)| json!({"channel_id": channel, "message_id": message})).collect();
                    self.report("mark read", self.call("POST", "/read-states/ack-bulk", Some(&json!({"read_states": read}))).map(drop));
                }
            }
            Command::Send { conversation_id, client_id, text, reply_to } => {
                let sent = self.send(&conversation_id, &client_id, &text, reply_to.as_deref(), &Outgoing::default());
                self.ctx.sent(&conversation_id, &client_id, sent);
            }
            Command::SendWith { conversation_id, client_id, text, reply_to, with } if with.files.is_empty() => {
                let sent = self.send(&conversation_id, &client_id, &text, reply_to.as_deref(), &with);
                self.ctx.sent(&conversation_id, &client_id, sent);
            }
            Command::SendWith { conversation_id, client_id, text, reply_to, with } => self.send_files(&conversation_id, &client_id, text, reply_to, *with),
            Command::CancelSend { client_id, .. } => upload::cancel(&self.ctx.account, &client_id),
            Command::React { conversation_id, message_id, emoji, on, reply, .. } => answer(reply, self.react(&conversation_id, &message_id, &emoji, on)),
            Command::Reactors { conversation_id, message_id, emoji, after, limit, reply, .. } => {
                answer(reply, self.reactors(&conversation_id, &message_id, &emoji, after.as_deref(), limit));
            }
            Command::ReactionRules { reply, .. } => answer(reply, Ok(reaction_rules())),
            Command::ClearReactions { conversation_id, message_id, emoji, user_id, reply } => {
                answer(reply, self.clear_reactions(&conversation_id, &message_id, emoji.as_deref(), user_id.as_deref()));
            }
            Command::Edit { conversation_id, message_id, text, suppress_embeds, keep_attachments, reply, .. } => {
                answer(reply, self.edit(&conversation_id, &message_id, &text, suppress_embeds, keep_attachments));
            }
            Command::Source { conversation_id, message_id, reply } => {
                answer(reply, self.one(&conversation_id, &message_id).map(|posted| posted.content.unwrap_or_default()));
            }
            Command::Delete { scope: DeleteScope::Me, reply, .. } | Command::DeleteMany { scope: DeleteScope::Me, reply, .. } => {
                answer(reply, Err(refused("Fluxer deletes a message for everyone, not just for you.")));
            }
            Command::Delete { conversation_id, message_id, reply, .. } => {
                let done = self.call("DELETE", &format!("/channels/{conversation_id}/messages/{message_id}"), None);
                answer(reply, self.gone(&conversation_id, &[message_id], done));
            }
            Command::DeleteMany { conversation_id, message_ids, reply, .. } => {
                let done = self.call("POST", &format!("/channels/{conversation_id}/messages/bulk-delete"), Some(&json!({"message_ids": message_ids})));
                answer(reply, self.gone(&conversation_id, &message_ids, done));
            }
            Command::Vote { conversation_id, message_id, votes, reply } => answer(reply, self.vote(&conversation_id, &message_id, votes.unwrap_or_default())),
            Command::Typing { conversation_id, .. } => self.report("typing", self.call("POST", &format!("/channels/{conversation_id}/typing"), None).map(drop)),
            Command::Pinned { conversation_id, reply } => answer(reply, self.pins(&conversation_id)),
            Command::Pin { conversation_id, message_id, pinned, reply, .. } => {
                let method = if pinned { "PUT" } else { "DELETE" };
                let done = self.call(method, &format!("/channels/{conversation_id}/pins/{message_id}"), None).map_err(Refusal::from);
                answer(reply, done.and_then(|_| self.ctx.pinned(&conversation_id, &message_id, pinned).map_err(refused)));
            }
            Command::Forward { from_conversation_id, message_ids, to_conversation_ids, note, reply } => {
                answer(reply, Ok(self.forward(&from_conversation_id, &message_ids, to_conversation_ids, note.trim())));
            }
            Command::Catalog { kind, space_id, query, cursor, reply, .. } => answer(reply, self.catalog(kind, space_id.as_deref(), &query, cursor.as_deref())),
            Command::Download { url, reply, .. } => answer(reply, self.download(url)),
            other => self.serve_people(other),
        }
    }

    /// The newest page, when what is stored does not already reach to now.
    pub(super) fn backfill(&self, channel: &str) {
        if !lock(&self.state).covered.contains(channel) {
            self.report("messages", self.read_page(channel, Stretch::Newest));
        }
    }

    /// One page of a conversation into the store.
    fn read_page(&self, channel: &str, stretch: Stretch) -> Result<(), Fault> {
        let Some(known) = self.ctx.known(channel)?.filter(|known| known.kind != ConversationKind::Forum) else { return Ok(()) };
        let which = match stretch {
            Stretch::Newest => String::new(),
            Stretch::Before(id) => format!("&before={}", escaped(id)),
            Stretch::After(id) => format!("&after={}", escaped(id)),
            Stretch::Around(id) => format!("&around={}", escaped(id)),
        };
        let guild = self.guild_of(&known);
        let whole = lock(&self.state).told_all(guild.as_deref());
        let page = self.get(&format!("/channels/{channel}/messages?limit={PAGE}{which}"))?;
        let posted: Vec<Posted> = page.as_array().into_iter().flatten().filter_map(model::posted).collect();
        let mut files = Files::default();
        let mut messages = Vec::with_capacity(posted.len());
        for one in &posted {
            let (message, referred) = self.convert(one, guild.as_deref(), known.kind)?;
            files.merge(referred);
            messages.push(message);
        }
        if let Some(guild) = &guild {
            for thread in page.as_array().into_iter().flatten().map(|message| &message["thread"]).filter(|thread| thread.is_object()) {
                self.thread_changed(guild, thread)?;
            }
        }
        if matches!(stretch, Stretch::Newest) {
            self.ctx.newest_page(channel, &messages, posted.len() >= PAGE)?;
        }
        files.register(&self.ctx)?;
        self.ctx.history(channel, &messages)?;
        self.forget_deleted(channel, &messages)?;
        // From here on what is written there is told as it happens, or says that it was.
        if matches!(stretch, Stretch::Newest) && whole {
            let mut state = lock(&self.state);
            if state.covered.len() >= KEEP {
                state.covered.clear();
            }
            state.covered.insert(channel.to_owned());
        }
        if let Some(guild) = &guild {
            // A message read this way does not say what its author is called in the server.
            let who = posted.iter().filter(|posted| posted.webhook_id.is_none()).filter_map(|posted| posted.author.as_ref()).map(|author| author.id.clone());
            self.ask_members(guild, who);
        }
        Ok(())
    }

    /// What is stored between the ends of a page, and is not in it, was deleted meanwhile. The
    /// newest page ends at now.
    fn forget_deleted(&self, channel: &str, page: &[Message]) -> rusqlite::Result<()> {
        let ids = page.iter().map(|message| number(&message.id));
        let (Some(from), Some(to)) = (ids.clone().min(), ids.max()) else { return Ok(()) };
        let there: HashSet<&str> = page.iter().map(|message| message.id.as_str()).collect();
        // One that came while the page was on its way is newer than its end, and stays.
        for id in self.ctx.stored_ids(channel, &from.to_string(), &to.to_string(), crate::store::KEEP_MESSAGES)? {
            if there.contains(id.as_str()) || !(from..=to).contains(&number(&id)) {
                continue;
            }
            // One of ours still on its way has no id of the network's.
            if self.ctx.stored_message(channel, &id)?.is_some_and(|message| message.state == SendState::Sent) {
                self.ctx.deleted(channel, &id)?;
            }
        }
        Ok(())
    }

    fn mark_unread(&self, channel: &str, last_read: &str, mentions: u32) -> Result<(), Fault> {
        let marker = if safe_id(last_read) {
            last_read.to_owned()
        } else {
            // Nothing before it counts as read: the marker goes a moment before the oldest held.
            let ids = self.ctx.stored_ids(channel, "0", &u64::MAX.to_string(), crate::store::KEEP_MESSAGES)?;
            match ids.iter().map(|id| number(id)).filter(|id| *id > 0).min() {
                Some(oldest) => oldest.saturating_sub(1 << 22).to_string(),
                None => return Ok(()),
            }
        };
        self.call("POST", &format!("/channels/{channel}/messages/{marker}/ack"), Some(&json!({"mention_count": mentions, "manual": true}))).map(drop)
    }

    fn known(&self, channel: &str) -> Result<Conversation, String> {
        self.ctx.known(channel).map_err(|err| err.to_string())?.ok_or_else(|| "This conversation is gone.".to_owned())
    }

    /// The message as the instance took it.
    fn taken(&self, known: &Conversation, answer: &Value) -> Result<Message, String> {
        let mut answer = answer.clone();
        if answer["channel_id"].is_null() {
            answer["channel_id"] = json!(known.key.id);
        }
        let posted = model::posted(&answer).ok_or("Fluxer's answer was not a message tinyclient reads.")?;
        let (message, files) = self.convert(&posted, self.guild_of(known).as_deref(), known.kind).map_err(|fault| fault.words().to_owned())?;
        files.register(&self.ctx).map_err(|err| err.to_string())?;
        Ok(message)
    }

    /// Sends what has no file.
    pub(super) fn send(&self, channel: &str, client_id: &str, text: &str, reply_to: Option<&str>, with: &Outgoing) -> Result<Message, String> {
        let known = self.known(channel)?;
        let body = self.body(client_id, text, reply_to, with)?;
        let answer = self.call("POST", &format!("/channels/{channel}/messages"), Some(&body)).map_err(|fault| fault.words().to_owned())?;
        self.taken(&known, &answer)
    }

    /// What a message is sent as, but its files.
    fn body(&self, client_id: &str, text: &str, reply_to: Option<&str>, with: &Outgoing) -> Result<Value, String> {
        if with.schedule.is_some() {
            return Err("Fluxer cannot schedule a message.".to_owned());
        }
        let home = self.home().map_err(|fault| fault.words().to_owned())?;
        let limit = if lock(&self.state).premium { home.site.premium_text_limit } else { home.site.text_limit };
        let long = text.chars().count();
        if long > limit as usize {
            return Err(format!("This message is {long} characters long. This instance takes {limit}."));
        }
        let mut flags = 0;
        for (on, flag) in [(with.silent, SILENT), (with.suppress_embeds, SUPPRESS_EMBEDS as u32), (with.voice.is_some(), VOICE_NOTE)] {
            if on {
                flags |= flag;
            }
        }
        // The shell writes a poll's question as the text; the poll says it itself.
        let bare = with.voice.is_some() || with.poll.as_ref().is_some_and(|draft| text == format!("Poll: {}", draft.question));
        let mut body = json!({
            "content": if bare { "" } else { text },
            "nonce": nonce(client_id),
            "flags": flags,
            "allowed_mentions": {"parse": ["users", "roles", "everyone"], "replied_user": with.ping},
        });
        if let Some(reply_to) = reply_to {
            body["message_reference"] = json!({"message_id": reply_to});
        }
        match &with.pick {
            Some(pick) if pick.kind == CatalogKind::Stickers => body["sticker_ids"] = json!([pick.id]),
            Some(_) => return Err("Fluxer takes only stickers from the picker.".to_owned()),
            None => {}
        }
        if let Some(draft) = &with.poll {
            body["poll"] = poll_body(draft)?;
        }
        Ok(body)
    }

    /// Sends a message with files on a thread of its own, so that commands go on.
    fn send_files(&self, channel: &str, client_id: &str, text: String, reply_to: Option<String>, with: Outgoing) {
        // The thread holds the account only as long as the upload lasts.
        let Some(sending) = self.itself.upgrade() else { return };
        let (channel_id, client) = (channel.to_owned(), client_id.to_owned());
        let files = with.files.clone();
        upload::spawn(&self.ctx, channel, client_id, &files, move |up| sending.send_form(&channel_id, &client, &text, reply_to.as_deref(), &with, up));
    }

    /// The message and its files in one request, which every instance takes.
    fn send_form(&self, channel: &str, client_id: &str, text: &str, reply_to: Option<&str>, with: &Outgoing, up: &mut Upload) -> Result<Message, String> {
        let known = self.known(channel)?;
        let home = self.home().map_err(|fault| fault.words().to_owned())?;
        let most = self.max_file(&home.site);
        if up.files().len() > home.site.max_files as usize {
            return Err(format!("This instance takes {} files in one message.", home.site.max_files));
        }
        if let Some(big) = up.files().iter().find(|file| file.bytes > most) {
            return Err(upload::size_refusal(Network::Fluxer, &big.name, most));
        }
        if with.voice.is_some() && up.files().len() != 1 {
            return Err("A voice message is exactly one recording.".to_owned());
        }
        let mut body = self.body(client_id, text, reply_to, with)?;
        let mut attachments = Vec::with_capacity(up.files().len());
        for (at, file) in up.files().iter().enumerate() {
            let mut one = json!({"id": at, "filename": file.name});
            if !file.alt.is_empty() {
                one["description"] = json!(file.alt);
            }
            if file.spoiler {
                one["flags"] = json!(SPOILER);
            }
            if let Some(voice) = &with.voice {
                one["duration"] = json!(voice.duration.div_ceil(1000).max(1));
                one["waveform"] = json!(encode_waveform(&voice.waveform));
            }
            attachments.push(one);
        }
        body["attachments"] = json!(attachments);
        let target = Target::post(format!("{}/channels/{channel}/messages", home.api.base())).header("Authorization", home.api.token());
        let sent = up.send_forms(&target.header("X-Fluxer-Features", super::api::FEATURES), &[("payload_json", &body.to_string())])?;
        let answer = super::api::judge(sent.status, &sent.body).map_err(|(fault, _)| fault.words().to_owned())?;
        self.taken(&known, &answer)
    }

    /// A reaction as a path names it: the emoji itself, or `name:id` for a custom one, which
    /// comes as the message spells it (`:name:`) or as its picture's id (`emoji:<id>`).
    fn emoji(&self, channel: &str, message: &str, emoji: &str) -> Result<String, Refusal> {
        let spelled = emoji.len() > 2 && emoji.starts_with(':') && emoji.ends_with(':');
        if !spelled && !emoji.starts_with("emoji:") {
            return Ok(escaped(emoji));
        }
        let reactions = self.ctx.stored_message(channel, message).ok().flatten().map(|stored| stored.reactions).unwrap_or_default();
        let known = reactions.iter().find(|reaction| reaction.file.as_ref().is_some_and(|file| reaction.emoji == emoji || file.id == emoji));
        let file = known.and_then(|reaction| reaction.file.as_ref()).map_or(emoji, |file| file.id.as_str());
        let Some(id) = file.strip_prefix("emoji:").filter(|id| safe_id(id)) else {
            return Err(refused("That emoji is not on the message, so tinyclient cannot tell Fluxer which one it is."));
        };
        let name = known.map(|reaction| reaction.emoji.trim_matches(':').to_owned()).or_else(|| {
            let state = lock(&self.state);
            let mut all = state.guilds.values().flat_map(|info| &info.emojis);
            all.find(|emoji| emoji.id.as_deref() == Some(id)).map(|emoji| emoji.name.clone())
        });
        Ok(escaped(&format!("{}:{id}", name.as_deref().unwrap_or("emoji"))))
    }

    fn react(&self, channel: &str, message: &str, emoji: &str, on: bool) -> Result<(), Refusal> {
        let emoji = self.emoji(channel, message, emoji)?;
        let method = if on { "PUT" } else { "DELETE" };
        self.call(method, &format!("/channels/{channel}/messages/{message}/reactions/{emoji}/@me"), None)?;
        Ok(())
    }

    fn reactors(&self, channel: &str, message: &str, emoji: &str, after: Option<&str>, limit: u32) -> Result<crate::adapters::ReactorsPage, Refusal> {
        let emoji = self.emoji(channel, message, emoji)?;
        let limit = if limit == 0 { 100 } else { limit.min(100) };
        let after = after.filter(|after| !after.is_empty()).map(|after| format!("&after={}", escaped(after))).unwrap_or_default();
        let home = self.home()?;
        let users: Vec<User> = model::list(&self.get(&format!("/channels/{channel}/messages/{message}/reactions/{emoji}?limit={limit}{after}"))?);
        let more = users.len() >= limit as usize;
        let files: Vec<_> = users.iter().filter_map(|user| home.site.avatar(user)).collect();
        self.ctx.media(&files).map_err(refused)?;
        let mut state = lock(&self.state);
        let reactors = users.iter().map(|user| protocol::Reactor { key: self.ctx.key(&user.id), name: state.name(user), avatar: home.site.avatar(user).map(|(file, _)| file) });
        Ok(crate::adapters::ReactorsPage { reactors: reactors.collect(), more })
    }

    fn clear_reactions(&self, channel: &str, message: &str, emoji: Option<&str>, who: Option<&str>) -> Result<(), Refusal> {
        let base = format!("/channels/{channel}/messages/{message}/reactions");
        let path = match (emoji, who) {
            (None, _) => base,
            (Some(emoji), None) => format!("{base}/{}", self.emoji(channel, message, emoji)?),
            (Some(emoji), Some(who)) => format!("{base}/{}/{who}", self.emoji(channel, message, emoji)?),
        };
        // The gateway says what went, to this session too.
        self.call("DELETE", &path, None)?;
        Ok(())
    }

    /// One message, as the instance has it now.
    fn one(&self, channel: &str, message: &str) -> Result<Posted, Refusal> {
        let found = self.get(&format!("/channels/{channel}/messages/{message}"))?;
        model::posted(&found).ok_or_else(|| refused("That message is gone."))
    }

    fn edit(&self, channel: &str, message: &str, text: &str, suppress: bool, keep: Option<Vec<String>>) -> Result<(), Refusal> {
        let mut body = serde_json::Map::new();
        // Hiding the previews of a message is an edit that leaves its text alone.
        if !(suppress && text.is_empty() && keep.is_none()) {
            body.insert("content".to_owned(), json!(text));
        }
        if suppress {
            // The other flags are read first: sending this one alone would clear them.
            let flags = self.one(channel, message)?.flags;
            body.insert("flags".to_owned(), json!(flags.unwrap_or(0) | SUPPRESS_EMBEDS));
        }
        if let Some(keep) = keep {
            let kept: Vec<Value> = keep.iter().map(|id| json!({"id": id.strip_prefix("att:").unwrap_or(id)})).collect();
            body.insert("attachments".to_owned(), json!(kept));
        }
        let edited = self.call("PATCH", &format!("/channels/{channel}/messages/{message}"), Some(&Value::Object(body)))?;
        self.updated(&edited).map_err(refused)
    }

    fn gone(&self, channel: &str, messages: &[String], done: Result<Value, Fault>) -> Result<(), Refusal> {
        match done {
            // Somebody else was quicker.
            Err(fault) if fault.code() == "UNKNOWN_MESSAGE" => {}
            done => drop(done?),
        }
        messages.iter().try_for_each(|message| self.ctx.deleted(channel, message)).map_err(refused)
    }

    fn vote(&self, channel: &str, message: &str, votes: Vec<u32>) -> Result<(), Refusal> {
        let poll = self.ctx.stored_message(channel, message).map_err(refused)?.and_then(|stored| stored.poll);
        let poll = poll.ok_or_else(|| refused("That poll is gone."))?;
        let answers: Option<Vec<u32>> = votes.iter().map(|at| poll.choices.get(*at as usize)?.answer_id).collect();
        let answers = answers.ok_or_else(|| refused("That poll answer is no longer available."))?;
        self.call("PUT", &format!("/channels/{channel}/polls/{message}/answers/@me"), Some(&json!({"answer_ids": answers})))?;
        // Read back: the counts are hidden on some polls until one voted.
        let now = self.one(channel, message)?;
        let known = self.known(channel).map_err(refused)?;
        let (fresh, _) = self.convert(&now, self.guild_of(&known).as_deref(), known.kind)?;
        if let Some(mut stored) = self.ctx.stored_message(channel, message).map_err(refused)? {
            stored.poll = fresh.poll.or(stored.poll);
            self.ctx.message(channel, &stored).map_err(refused)?;
        }
        Ok(())
    }

    fn pins(&self, channel: &str) -> Result<Vec<Message>, Refusal> {
        let known = self.known(channel).map_err(refused)?;
        let guild = self.guild_of(&known);
        let answer = self.get(&format!("/channels/{channel}/messages/pins?limit=50"))?;
        let mut files = Files::default();
        let mut pins = Vec::new();
        for item in answer["items"].as_array().into_iter().flatten() {
            let Some(posted) = model::posted(&item["message"]) else { continue };
            let (mut message, referred) = self.convert(&posted, guild.as_deref(), known.kind)?;
            files.merge(referred);
            message.pinned = true;
            pins.push(message);
        }
        files.register(&self.ctx).map_err(refused)?;
        Ok(pins)
    }

    fn forward(&self, from: &str, messages: &[String], targets: Vec<String>, note: &str) -> Vec<(String, Result<(), String>)> {
        let post = |target: &str, body: Value| self.call("POST", &format!("/channels/{target}/messages"), Some(&body)).map(drop).map_err(|fault| fault.words().to_owned());
        let one = |target: &str| -> Result<(), String> {
            for message in messages {
                post(target, json!({"message_reference": {"type": 1, "channel_id": from, "message_id": message}}))?;
            }
            if note.is_empty() { Ok(()) } else { post(target, json!({"content": note})) }
        };
        targets.into_iter().map(|target| { let done = one(&target); (target, done) }).collect()
    }

    /// The servers' own emoji or stickers. One of another server needs the right to go anywhere.
    fn catalog(&self, kind: CatalogKind, space: Option<&str>, query: &str, cursor: Option<&str>) -> Result<CatalogPage, Refusal> {
        let home = self.home()?;
        let query = query.trim().trim_matches(':').to_lowercase();
        let from: usize = cursor.and_then(|cursor| cursor.parse().ok()).unwrap_or(0);
        let (mut items, mut files) = (Vec::new(), Vec::new());
        {
            let state = lock(&self.state);
            let everywhere = state.premium || home.site.global_emoji;
            let mut guilds: Vec<&GuildInfo> = state.guilds.values().collect();
            // The server one is writing in first, then as the user keeps them.
            guilds.sort_by_key(|info| (space != Some(info.id.as_str()), state.order.iter().position(|id| *id == info.id)));
            for info in guilds {
                let locked = !everywhere && space != Some(info.id.as_str());
                let pictures: Vec<(String, String, bool, Option<_>)> = match kind {
                    CatalogKind::Emoji => {
                        let mine = info.emojis.iter().filter(|emoji| emoji.available && (emoji.roles.is_empty() || emoji.roles.iter().any(|role| info.my_roles.contains(&number(role)))));
                        mine.filter_map(|emoji| {
                            let one = Emoji { id: emoji.id.clone(), name: Some(emoji.name.clone()), animated: emoji.animated };
                            Some((emoji.id.clone()?, emoji.name.clone(), emoji.animated, one.spelled().1))
                        }).collect()
                    }
                    CatalogKind::Stickers => {
                        let all = info.stickers.iter().filter(|sticker| sticker.available);
                        all.map(|sticker| (sticker.id.clone(), sticker.name.clone(), false, super::super::discord::model::sticker(&sticker.id, 1))).collect()
                    }
                    CatalogKind::Gifs => return Err(Refusal::Unsupported),
                };
                for (id, name, animated, picture) in pictures.into_iter().filter(|(_, name, ..)| query.is_empty() || name.to_lowercase().contains(&query)) {
                    let picture = picture.and_then(|picture| home.site.file(picture));
                    // An emoji goes by its picture's id, as a reaction does; a sticker by its own.
                    let (id, name) = if kind == CatalogKind::Emoji { (format!("emoji:{id}"), format!(":{name}:")) } else { (id, name) };
                    items.push(CatalogItem { id, name, file: picture.as_ref().map(|(file, _)| file.clone()), pack: info.name.clone(), animated, set: info.id.clone(), locked });
                    files.extend(picture);
                }
            }
        }
        let more = items.len() > from + PICKS;
        let items: Vec<CatalogItem> = items.into_iter().skip(from).take(PICKS).collect();
        self.ctx.media(&files).map_err(refused)?;
        Ok(CatalogPage { items, cursor: more.then(|| (from + PICKS).to_string()) })
    }

    /// The session goes to the instance's own API, for one that serves its files there, and to
    /// nothing else.
    fn download(&self, url: String) -> Result<Download, Refusal> {
        let home = self.home()?;
        if !home.site.holds(&url) {
            return Err(refused("That file is on another server."));
        }
        let headers = if home.site.wants_session(&url) { vec![("Authorization".to_owned(), home.api.token().to_owned())] } else { Vec::new() };
        Ok(Download { url, headers, sealed: None })
    }

    /// Whether a message can begin a thread.
    pub(super) fn can_begin(&self, channel: &str, message: &str) -> Result<Option<String>, Refusal> {
        let stored = self.ctx.stored_message(channel, message).map_err(refused)?.ok_or_else(|| refused("That message is not here."))?;
        if stored.deleted || matches!(stored.kind, MessageKind::System) {
            return Err(refused("That message cannot start a thread."));
        }
        Ok(stored.thread.map(|thread| thread.id))
    }
}

/// A client's own id of a message as the instance takes it. The end is what differs.
fn nonce(client_id: &str) -> &str {
    let from = client_id.len().saturating_sub(NONCE);
    client_id.get(from..).unwrap_or(client_id)
}

fn poll_body(draft: &PollDraft) -> Result<Value, String> {
    let question = draft.question.trim();
    if question.is_empty() || draft.options.len() < 2 {
        return Err("A poll needs a question and two answers.".to_owned());
    }
    let hours = draft.duration_secs.unwrap_or(24 * 3600).div_ceil(3600).clamp(1, 7 * 24);
    let answers = draft.options.iter().map(|option| {
        let option = option.trim();
        let custom = option.find('>').and_then(|end| protocol::discord_emoji_token(&option[..=end]).map(|(_, id, _)| (id.to_owned(), option[end + 1..].trim())));
        match custom {
            Some((id, text)) => json!({"poll_media": {"text": text, "emoji": {"id": id}}}),
            None => json!({"poll_media": {"text": option}}),
        }
    });
    Ok(json!({"question": {"text": question}, "answers": answers.collect::<Vec<_>>(), "duration": hours, "allow_multiselect": draft.multiple, "anonymous_voting": draft.anonymous}))
}

/// The id of whatever an answer made.
pub(super) fn made(answer: &Value) -> Result<String, Refusal> {
    let id = id(&answer["id"]);
    if safe_id(&id) { Ok(id) } else { Err(refused("Fluxer's answer was not one tinyclient reads.")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_id_of_ours_is_cut_to_what_the_instance_takes() {
        assert_eq!(nonce("loc1"), "loc1");
        assert_eq!(nonce(&format!("a{}", "b".repeat(32))), "b".repeat(32));
    }

    #[test]
    fn a_poll_is_sent_in_whole_hours() {
        let draft = PollDraft { question: "Lunch?".into(), options: vec!["Soup".into(), "<:pie:12> Pie".into()], multiple: true, duration_secs: Some(5400), anonymous: true };
        let body = poll_body(&draft).unwrap();
        assert_eq!((&body["duration"], &body["anonymous_voting"]), (&json!(2), &json!(true)));
        assert_eq!(body["answers"][1]["poll_media"], json!({"text": "Pie", "emoji": {"id": "12"}}));
        assert!(poll_body(&PollDraft { options: vec!["One".into()], ..draft }).is_err());
    }
}
