//! Calls: voice channels and direct calls. The gateway says who is where and hands out a seat
//! in a LiveKit room; `mediad` carries the sound (`crates/mediad/src/livekit.rs`).
//!
//! One person can be in from several devices, so a voice state is known by its connection, not
//! by whose it is. Stage channels are not joined.

use super::live::{channel_id, guild_id};
use super::model::id;
use super::serve::refused;
use super::*;
use crate::adapters::Refusal;
use neptunium_model::gateway::payload::outgoing::{OutgoingGatewayMessage, VoiceStateUpdateOutgoing};
use neptunium_model::misc::MissingOrNull;
use protocol::{CallFailure, CallSupport, ConversationKind, LiveKitJoin, MediaFile, Occupant, Participant};
use std::collections::BTreeSet;
use std::time::Instant;

/// How long the gateway may take to hand out a seat.
const PATIENCE: Duration = Duration::from_secs(15);
/// Seats remembered as given back.
const LEFT: usize = 64;
/// The most connections held in memory.
const HEARD: usize = 5000;
const REMOVED: &str = "You were removed from the call.";
const NO_ANSWER: &str = "No answer.";
const SILENT: &str = "The instance did not answer the call.";
const NO_ROOM: &str = "This instance uses a kind of call tinyclient cannot join yet.";

/// Somebody in a call, from one of their devices.
#[derive(Debug, Clone)]
struct Heard {
    user: String,
    guild: Option<String>,
    channel: String,
    name: String,
    avatar: Option<MediaFile>,
    muted: bool,
    deafened: bool,
    server_muted: bool,
    server_deafened: bool,
    suppressed: bool,
    camera: bool,
    sharing: bool,
}

/// The call we are in, or on the way into.
struct Joining {
    /// Tells this call from the next one, for a thread that outlives it.
    attempt: u64,
    conversation: String,
    guild: Option<String>,
    /// Ours on the gateway. Empty until it gave one.
    connection: String,
    since: Instant,
    /// The seat reached `mediad`.
    seated: bool,
    muted: bool,
    deafened: bool,
    /// We started it, so the others are rung.
    ring: bool,
    /// The ring was asked for, which is done once we are in the call.
    asked: bool,
    saw_ringing: bool,
    answered: bool,
}

#[derive(Default)]
pub(super) struct Voice {
    heard: HashMap<String, Heard>,
    call: Option<Joining>,
    attempts: u64,
    /// Joins given up before the gateway named their connection: the channel, and when. The next
    /// connection of ours there belongs to one of these, not to a call begun since.
    owed: Vec<(String, Instant)>,
    /// Connections given back, and their server, until the gateway says that they are gone. Said
    /// again after a resumed session, which may not have heard it.
    left: HashMap<String, Option<String>>,
    /// Direct calls going on.
    calls: HashSet<String>,
    /// Direct calls ringing us.
    ringing: HashSet<String>,
    /// Whom each direct call still rings.
    rung: HashMap<String, Vec<String>>,
    /// Channels whose people chatd holds.
    told: HashSet<String>,
    /// The server on screen.
    shown: Option<String>,
}

impl Voice {
    /// What outlives a new session: the call we are in is asked for again, all else is told.
    pub(super) fn reconnected(self) -> Voice {
        let call = self.call.map(|call| Joining { connection: String::new(), seated: false, since: Instant::now(), ..call });
        Voice { call, attempts: self.attempts, told: self.told, shown: self.shown, ..Voice::default() }
    }

    /// Whether one of our connections is of a join that was given up, and if so whether the
    /// gateway has yet to be told.
    fn stale(&mut self, guild: Option<&str>, channel: &str, connection: &str) -> Option<bool> {
        if self.left.contains_key(connection) {
            return Some(false);
        }
        self.owed.retain(|(_, since)| since.elapsed() < PATIENCE);
        let at = self.owed.iter().position(|(owed, _)| owed == channel)?;
        self.owed.remove(at);
        self.give_back(guild, connection);
        Some(true)
    }

    fn give_back(&mut self, guild: Option<&str>, connection: &str) {
        if self.left.len() >= LEFT {
            self.left.clear();
        }
        self.left.insert(connection.to_owned(), guild.map(str::to_owned));
    }

    fn in_channel<'a>(&'a self, channel: &'a str) -> impl Iterator<Item = &'a Heard> {
        self.heard.values().filter(move |heard| heard.channel == channel)
    }
}

/// Where we are, for the gateway. `channel` is `None` to leave.
fn place(guild: Option<&str>, channel: Option<&str>, connection: &str, muted: bool, deafened: bool) -> OutgoingGatewayMessage {
    OutgoingGatewayMessage::VoiceStateUpdate(VoiceStateUpdateOutgoing {
        guild_id: guild.and_then(guild_id).map_or(MissingOrNull::Null, MissingOrNull::Some),
        channel_id: channel.and_then(channel_id).map_or(MissingOrNull::Null, MissingOrNull::Some),
        connection_id: (!connection.is_empty()).then(|| connection.to_owned()),
        self_mute: Some(muted),
        self_deaf: Some(deafened),
        self_video: Some(false),
        self_stream: Some(false),
        is_mobile: Some(false),
        viewer_stream_keys: MissingOrNull::Missing,
        latitude: None,
        longitude: None,
        // Not named: the instance then gives a LiveKit room, the kind `mediad` speaks.
        p2p: None,
    })
}

/// Why the gateway would not have us, in words.
fn why_not(code: &str, message: &str) -> String {
    match code {
        "VOICE_CHANNEL_FULL" => "This channel is full.",
        "VOICE_PERMISSION_DENIED" => "You don't have permission to connect to this voice channel.",
        "VOICE_E2EE_REQUIRED" => "This channel takes only encrypted calls, which this instance did not offer.",
        "VOICE_NOT_CONFIGURED" => "This instance has no voice server.",
        "VOICE_P2P_CONSENT_REQUIRED" => NO_ROOM,
        code if code.starts_with("STAGE_") => "tinyclient cannot join stage channels yet.",
        _ if !message.is_empty() => return protocol::redact(message),
        _ => "Fluxer did not let you into the call.",
    }
    .to_owned()
}

impl Fluxer {
    /// A server's voice states, whole: what is not among them is over.
    pub(super) fn voice_states(&self, guild: &str, states: &[Value]) {
        let mut changed: BTreeSet<String> = BTreeSet::new();
        {
            let mut state = lock(&self.state);
            let ours = state.voice.call.as_ref().map(|call| call.connection.clone()).unwrap_or_default();
            let there: HashSet<String> = states.iter().map(|one| id(&one["connection_id"])).collect();
            state.voice.heard.retain(|connection, heard| {
                let stays = heard.guild.as_deref() != Some(guild) || there.contains(connection) || (!ours.is_empty() && *connection == ours);
                if !stays {
                    changed.insert(heard.channel.clone());
                }
                stays
            });
        }
        for one in states {
            changed.extend(self.hear(Some(guild), one));
        }
        self.roster();
        self.occupancy(changed);
    }

    /// Takes one voice state, and answers the channels it touched.
    fn hear(&self, guild: Option<&str>, value: &Value) -> Vec<String> {
        let Some((connection, voice)) = super::live::voice_state(value).filter(|(connection, voice)| !connection.is_empty() && safe_id(&voice.user_id)) else { return Vec::new() };
        let home = self.home().ok();
        let mut picture = None;
        let touched = {
            let mut state = lock(&self.state);
            let before = state.voice.heard.remove(&connection);
            let mut touched: Vec<String> = before.iter().map(|heard| heard.channel.clone()).collect();
            if let Some(channel) = voice.channel_id.clone().filter(|channel| safe_id(channel)) {
                let guild = guild.map(str::to_owned).or(voice.guild_id.clone());
                if state.voice.heard.len() >= HEARD && before.is_none() && voice.user_id != self.me {
                    return touched;
                }
                let member = voice.member.as_ref();
                if let Some(user) = member.and_then(|member| member.user.as_ref()) {
                    state.name(user);
                }
                let nick = guild.as_ref().and_then(|guild| state.seats.get(guild)?.get(&voice.user_id)).map(|seat| seat.nick.clone());
                let name = member.map(|member| member.name().to_owned()).or(nick).filter(|name| !name.is_empty());
                let name = name.or_else(|| state.users.get(&voice.user_id).cloned()).or_else(|| before.as_ref().map(|before| before.name.clone()));
                picture = member.and_then(|member| home.as_ref()?.site.avatar(member.user.as_ref()?));
                let avatar = picture.as_ref().map(|(file, _)| file.clone()).or(before.and_then(|before| before.avatar));
                let heard = Heard {
                    user: voice.user_id.clone(),
                    guild,
                    channel: channel.clone(),
                    name: name.unwrap_or_else(|| "Somebody".to_owned()),
                    avatar,
                    muted: voice.self_mute,
                    deafened: voice.self_deaf,
                    server_muted: voice.mute,
                    server_deafened: voice.deaf,
                    suppressed: voice.suppress,
                    camera: voice.self_video,
                    sharing: voice.self_stream,
                };
                state.voice.heard.insert(connection, heard);
                touched.push(channel);
            }
            touched
        };
        if let Some(picture) = picture {
            let _ = self.ctx.media(&[picture]);
        }
        touched
    }

    /// A member's name came after their voice state did.
    pub(super) fn voice_named(&self, guild: &str, who: &str, name: &str) {
        let changed: BTreeSet<String> = {
            let mut state = lock(&self.state);
            let theirs = state.voice.heard.values_mut().filter(|heard| heard.user == who && heard.guild.as_deref() == Some(guild) && heard.name != name);
            theirs.map(|heard| { heard.name = name.to_owned(); heard.channel.clone() }).collect()
        };
        if !changed.is_empty() {
            self.roster();
            self.occupancy(changed);
        }
    }

    /// Everyone in our call but us; and, for a call we started, the first of them is the answer.
    fn roster(&self) {
        let (conversation, participants, answered) = {
            let mut state = lock(&self.state);
            let state = &mut *state;
            let Some(call) = &state.voice.call else { return };
            let conversation = call.conversation.clone();
            let mut people: std::collections::BTreeMap<&str, &Heard> = Default::default();
            for heard in state.voice.in_channel(&conversation).filter(|heard| heard.user != self.me) {
                people.insert(&heard.user, heard);
            }
            let mut participants: Vec<Participant> = people
                .values()
                .map(|heard| Participant {
                    id: heard.user.clone(),
                    name: heard.name.clone(),
                    avatar: heard.avatar.clone(),
                    muted: heard.muted,
                    deafened: heard.deafened,
                    server_muted: heard.server_muted,
                    server_deafened: heard.server_deafened,
                    suppressed: heard.suppressed,
                    camera: heard.camera,
                    sharing: heard.sharing,
                    ..Participant::default()
                })
                .collect();
            let joined = !participants.is_empty();
            for who in state.voice.rung.get(&conversation).into_iter().flatten().filter(|who| **who != self.me && !people.contains_key(who.as_str())) {
                let name = state.users.get(who).cloned().unwrap_or_else(|| who.clone());
                participants.push(Participant { id: who.clone(), name, ringing: true, ..Participant::default() });
            }
            let answered = state.voice.call.as_mut().is_some_and(|call| {
                let first = call.ring && !call.answered && joined;
                call.answered |= first;
                first
            });
            (conversation, participants, answered)
        };
        self.ctx.participants(&conversation, participants);
        if answered {
            self.ctx.answered(&conversation);
        }
    }

    /// Who is in each of these channels, for the server on screen and the call we are in. One
    /// that emptied, or that is no longer looked at, is told once.
    fn occupancy(&self, channels: BTreeSet<String>) {
        let mut reports = Vec::new();
        {
            let mut state = lock(&self.state);
            let state = &mut *state;
            for channel in channels {
                let ours = state.voice.call.as_ref().is_some_and(|call| call.conversation == channel);
                let mut there: Vec<&Heard> = state.voice.in_channel(&channel).filter(|heard| heard.guild.is_some()).collect();
                let friend = |heard: &Heard| state.relations.get(&heard.user) == Some(&Relation::Friend);
                let looked = ours || there.iter().any(|heard| heard.guild == state.voice.shown || friend(heard));
                if there.is_empty() || !looked {
                    if state.voice.told.remove(&channel) {
                        reports.push((channel, Vec::new(), 0));
                    }
                    continue;
                }
                // Friends first, so a crowd never hides one.
                there.sort_by_cached_key(|heard| (!friend(heard), heard.name.to_lowercase(), heard.user.clone()));
                there.dedup_by(|a, b| a.user == b.user);
                let total = there.len() as u32;
                let people = there.into_iter().take(protocol::OCCUPANTS_LIMIT).map(|heard| Occupant {
                    person: self.ctx.key(&heard.user),
                    name: heard.name.clone(),
                    avatar: heard.avatar.clone(),
                    muted: heard.muted,
                    deafened: heard.deafened,
                    server_muted: heard.server_muted,
                    server_deafened: heard.server_deafened,
                    suppressed: heard.suppressed,
                    streaming: heard.sharing,
                    camera: heard.camera,
                    speaking: false,
                    hand_raised: false,
                    is_channel: false,
                });
                let people: Vec<Occupant> = people.collect();
                state.voice.told.insert(channel.clone());
                reports.push((channel, people, total));
            }
        }
        for (channel, people, total) in reports {
            self.ctx.occupants(&channel, people, total);
        }
    }

    /// Another server is on screen: its voice channels are told, and those of the one left go.
    pub(super) fn voice_watch(&self, space: Option<String>) {
        let touched: BTreeSet<String> = {
            let mut state = lock(&self.state);
            if state.voice.shown == space {
                return;
            }
            state.voice.shown.clone_from(&space);
            let entered = state.voice.heard.values().filter(|heard| space.is_some() && heard.guild == space).map(|heard| heard.channel.clone());
            entered.chain(state.voice.told.iter().cloned()).collect()
        };
        self.occupancy(touched);
    }

    pub(super) fn voice_state(&self, value: &Value) {
        let touched: BTreeSet<String> = self.hear(None, value).into_iter().collect();
        self.roster();
        self.occupancy(touched);
        let Some((connection, voice)) = super::live::voice_state(value).filter(|(_, voice)| voice.user_id == self.me) else { return };
        enum Ours {
            Here(String),
            Moved(String, String),
            Out(String),
            Stale,
            Other,
        }
        // Another of our devices is not this call, wherever it is.
        let here = {
            let session = lock(&self.session).id.clone();
            voice.session_id.as_ref().is_none_or(|theirs| *theirs == *session)
        };
        let ours = {
            let mut state = lock(&self.state);
            let state = &mut *state;
            let bound = state.voice.call.as_ref().is_some_and(|call| call.connection == connection);
            let stale = match voice.channel_id.as_deref() {
                Some(channel) if here && !bound => state.voice.stale(voice.guild_id.as_deref(), channel, &connection),
                Some(_) => None,
                None => {
                    state.voice.left.remove(&connection);
                    None
                }
            };
            match &mut state.voice.call {
                _ if stale == Some(true) => Ours::Stale,
                _ if stale == Some(false) => Ours::Other,
                // Before the seat came, the first of ours in that channel is this one.
                Some(call) if bound || (here && call.connection.is_empty() && voice.channel_id.as_deref() == Some(call.conversation.as_str())) => {
                    call.connection.clone_from(&connection);
                    match voice.channel_id.clone() {
                        Some(channel) if channel == call.conversation => Ours::Here(channel),
                        Some(channel) => Ours::Moved(std::mem::replace(&mut call.conversation, channel.clone()), channel),
                        None => {
                            let out = call.conversation.clone();
                            state.voice.call = None;
                            Ours::Out(out)
                        }
                    }
                }
                _ => Ours::Other,
            }
        };
        match ours {
            Ours::Here(channel) => {
                self.ctx.self_moderation(&channel, voice.mute, voice.deaf, voice.suppress);
                self.ring_once_in();
            }
            Ours::Moved(from, to) => {
                self.ctx.tiny_moved(&from, &to);
                self.ctx.self_moderation(&to, voice.mute, voice.deaf, voice.suppress);
                self.roster();
                self.occupancy(BTreeSet::from([from, to]));
            }
            Ours::Out(channel) => self.ctx.call_failed(&channel, CallFailure::Refused, REMOVED),
            Ours::Stale => self.tell(&place(voice.guild_id.as_deref(), None, &connection, false, false)),
            Ours::Other => {}
        }
    }

    /// A seat: where the room is and what lets us in. It comes again when the room moves.
    pub(super) fn voice_server(&self, data: &Value) {
        let channel = id(&data["channel_id"]);
        let another = data["fluxer_voice"].as_bool() == Some(true) || data["p2p"].as_bool() == Some(true);
        let connection = id(&data["connection_id"]);
        // Moved to another channel: the seat there can come before the word that we moved.
        let moved = {
            let mut state = lock(&self.state);
            let call = state.voice.call.as_mut().filter(|call| !connection.is_empty() && call.connection == connection && call.conversation != channel && safe_id(&channel));
            call.map(|call| std::mem::replace(&mut call.conversation, channel.clone()))
        };
        if let Some(from) = moved {
            self.ctx.tiny_moved(&from, &channel);
            self.roster();
            self.occupancy(BTreeSet::from([from, channel.clone()]));
        }
        let seat = {
            let mut state = lock(&self.state);
            let guild = data["guild_id"].as_str();
            let bound = !connection.is_empty() && state.voice.call.as_ref().is_some_and(|call| call.connection == connection);
            let stale = if bound || connection.is_empty() { None } else { state.voice.stale(guild, &channel, &connection) };
            let ours = |call: &&mut Joining| stale.is_none() && channel == call.conversation && (call.connection.is_empty() || connection.is_empty() || bound);
            let voice = &mut state.voice;
            let Some(call) = voice.call.as_mut().filter(ours) else {
                // Seats go to the session that asked. This one came after we had left, and only
                // now is there a connection to leave by.
                if stale.is_none() && !connection.is_empty() {
                    voice.give_back(guild, &connection);
                }
                drop(state);
                if stale != Some(false) && !connection.is_empty() {
                    self.tell(&place(guild, None, &connection, false, false));
                }
                return;
            };
            if !connection.is_empty() {
                call.connection = connection;
            }
            call.seated = true;
            (call.muted, call.deafened)
        };
        let (Some(endpoint), Some(token)) = (data["endpoint"].as_str().filter(|endpoint| !endpoint.is_empty()), data["token"].as_str()) else {
            // Null while the room moves: the next one has it.
            if let Some(call) = lock(&self.state).voice.call.as_mut() {
                (call.seated, call.since) = (false, Instant::now());
            }
            return;
        };
        if another {
            return self.give_up(CallFailure::Refused, NO_ROOM);
        }
        let private = self.home().is_ok_and(|home| home.site.api.starts_with("http://"));
        let Some(url) = room(endpoint, private) else {
            return self.give_up(CallFailure::Refused, "The instance's voice server has an address tinyclient does not trust.");
        };
        let join = LiveKitJoin {
            url,
            token: token.to_owned(),
            user_id: self.me.clone(),
            e2ee_key: data["e2ee_key"].as_str().unwrap_or_default().to_owned(),
            muted: seat.0,
            deafened: seat.1,
            kbps: 0,
        };
        self.ctx.livekit_voice(&channel, join);
        self.ring_once_in();
    }

    /// Gives a seat back. One that was not given yet is given back when it comes.
    fn leave(&self, call: &Joining) {
        {
            let mut state = lock(&self.state);
            if call.connection.is_empty() {
                state.voice.owed.push((call.conversation.clone(), Instant::now()));
                return;
            }
            state.voice.give_back(call.guild.as_deref(), &call.connection);
        }
        self.tell(&place(call.guild.as_deref(), None, &call.connection, false, false));
    }

    /// The account is over, and its call with it. There is nobody to tell but the person.
    pub(super) fn call_over(&self, why: &str) {
        let call = lock(&self.state).voice.call.take();
        if let Some(call) = call {
            self.ctx.call_failed(&call.conversation, CallFailure::Lost, why);
        }
    }

    /// Leaves the call we are in and says why.
    fn give_up(&self, reason: CallFailure, why: &str) {
        let Some(call) = lock(&self.state).voice.call.take() else { return };
        self.given_up(call, reason, why);
    }

    fn given_up(&self, call: Joining, reason: CallFailure, why: &str) {
        self.leave(&call);
        self.occupancy(BTreeSet::from([call.conversation.clone()]));
        self.ctx.call_failed(&call.conversation, reason, why);
    }

    /// Something we asked of the gateway was refused. Only a call is asked for that way in words
    /// somebody waits for.
    pub(super) fn gateway_refused(&self, code: &str, message: &str) {
        tracing::warn!("chatd: Fluxer: the gateway refused: {}", protocol::redact(code));
        // Those two answer a leave of what was gone already.
        let voice = (code.starts_with("VOICE_") || code.starts_with("STAGE_")) && !matches!(code, "VOICE_CONNECTION_NOT_FOUND" | "VOICE_USER_NOT_IN_VOICE");
        let refused = {
            let mut state = lock(&self.state);
            if voice && !state.voice.owed.is_empty() {
                // Answers come in the order asked: this is for the join given up first.
                state.voice.owed.remove(0);
                return;
            }
            if voice && state.voice.call.as_ref().is_some_and(|call| !call.seated) { state.voice.call.take() } else { None }
        };
        if let Some(call) = refused {
            // That was the answer: no seat comes that would have to be given back.
            if !call.connection.is_empty() {
                self.leave(&call);
            }
            self.occupancy(BTreeSet::from([call.conversation.clone()]));
            self.ctx.call_failed(&call.conversation, CallFailure::Refused, &why_not(code, message));
        }
    }

    /// Gives up on a seat that does not come. Answers when to look again.
    pub(super) fn voice_tick(&self) -> Option<Instant> {
        let due = {
            let state = lock(&self.state);
            state.voice.call.as_ref().filter(|call| !call.seated).map(|call| call.since + PATIENCE)
        }?;
        if Instant::now() < due {
            return Some(due);
        }
        self.give_up(CallFailure::Lost, SILENT);
        None
    }

    /// A new session knows nothing of the call we are in, and a resumed one may have missed the
    /// last thing said about it: that we are there, how, or that we left.
    pub(super) fn rejoin(&self) {
        let again: Vec<OutgoingGatewayMessage> = {
            let state = lock(&self.state);
            let left = state.voice.left.iter().map(|(connection, guild)| place(guild.as_deref(), None, connection, false, false));
            let call = state.voice.call.as_ref().filter(|call| !call.seated || !call.connection.is_empty());
            left.chain(call.map(|call| place(call.guild.as_deref(), Some(&call.conversation), &call.connection, call.muted, call.deafened))).collect()
        };
        for again in &again {
            self.tell(again);
        }
    }

    pub(super) fn call_join(&self, channel: &str) {
        let refuse = |why: &str| self.ctx.call_failed(channel, CallFailure::Refused, why);
        let Ok(Some(known)) = self.ctx.known(channel) else { return refuse("This conversation is gone.") };
        let direct = known.kind.is_direct();
        if known.call != CallSupport::Native || (!direct && known.kind != ConversationKind::Voice) {
            return refuse("tinyclient cannot join a call here.");
        }
        let guild = known.space.clone();
        let (before, ring) = {
            let mut state = lock(&self.state);
            if let Some(info) = guild.as_ref().and_then(|guild| state.guilds.get(guild)) {
                use super::super::discord::model::CONNECT;
                let may = info.channel(channel).map_or(0, |channel| info.permissions(&self.me, channel));
                if may & CONNECT == 0 {
                    return refuse("You don't have permission to connect to this voice channel.");
                }
            }
            let ring = direct && !state.voice.calls.contains(channel);
            state.voice.ringing.remove(channel);
            state.voice.attempts += 1;
            let call = Joining { attempt: state.voice.attempts, conversation: channel.to_owned(), guild: guild.clone(), connection: String::new(), since: Instant::now(), seated: false, muted: false, deafened: false, ring, asked: false, saw_ringing: false, answered: false };
            (state.voice.call.replace(call), ring)
        };
        if let Some(before) = before {
            self.leave(&before);
        }
        // Said before anything can come back: until somebody answers, this is not a call yet.
        if ring {
            self.ctx.ringing_out(channel);
        }
        self.tell(&place(guild.as_deref(), Some(channel), "", false, false));
        self.roster();
        self.occupancy(BTreeSet::from([channel.to_owned()]));
    }

    /// Rings the others for the call we started, once we are in it, which is when it exists. Off
    /// the gateway's thread, which does not wait for an answer.
    fn ring_once_in(&self) {
        let (channel, attempt) = {
            let mut state = lock(&self.state);
            let Some(call) = state.voice.call.as_mut().filter(|call| call.ring && !call.asked && !call.connection.is_empty()) else { return };
            call.asked = true;
            (call.conversation.clone(), call.attempt)
        };
        let Some(fluxer) = self.itself.upgrade() else { return };
        let _ = std::thread::Builder::new().name("fluxer-ring".into()).spawn(move || {
            let current = |state: &State| state.voice.call.as_ref().is_some_and(|call| call.attempt == attempt);
            if !current(&lock(&fluxer.state)) {
                return;
            }
            let Err(fault) = fluxer.call("POST", &format!("/channels/{channel}/call/ring"), Some(&json!({}))) else { return };
            // Another call may have begun since: only the one that rang ends.
            let call = {
                let mut state = lock(&fluxer.state);
                if current(&state) { state.voice.call.take() } else { None }
            };
            if let Some(call) = call {
                fluxer.given_up(call, CallFailure::Refused, fault.words());
            }
        });
    }

    /// Leaves the call we are in, or declines the one that rings.
    pub(super) fn call_leave(&self, channel: &str) {
        let (was, rang) = {
            let mut state = lock(&self.state);
            let ours = state.voice.call.as_ref().is_some_and(|call| call.conversation == channel);
            (if ours { state.voice.call.take() } else { None }, state.voice.ringing.remove(channel))
        };
        if let Some(call) = was {
            self.leave(&call);
            self.occupancy(BTreeSet::from([channel.to_owned()]));
        } else if rang {
            self.report("decline", self.call("POST", &format!("/channels/{channel}/call/stop-ringing"), Some(&json!({}))).map(drop));
        }
    }

    pub(super) fn call_audio(&self, muted: bool, deafened: bool) {
        let told = {
            let mut state = lock(&self.state);
            let Some(call) = &mut state.voice.call else { return };
            (call.muted, call.deafened) = (muted, deafened);
            // Without the connection it would be a second one. The first voice state brings it.
            if call.connection.is_empty() {
                return;
            }
            place(call.guild.as_deref(), Some(&call.conversation), &call.connection, muted, deafened)
        };
        self.tell(&told);
    }

    pub(super) fn call_ring(&self, channel: &str, people: Option<Vec<String>>, on: bool) -> Result<(), Refusal> {
        if !lock(&self.state).voice.call.as_ref().is_some_and(|call| call.conversation == channel && call.guild.is_none()) {
            return Err(refused("You are not in this call."));
        }
        let what = if on { "ring" } else { "stop-ringing" };
        let body = people.map_or_else(|| json!({}), |people| json!({"recipients": people}));
        self.call("POST", &format!("/channels/{channel}/call/{what}"), Some(&body))?;
        Ok(())
    }

    /// Mutes, deafens, moves or takes out somebody, where the server lets us.
    pub(super) fn voice_moderate(&self, channel: &str, who: &str, change: Value) -> Result<(), Refusal> {
        let guild = lock(&self.state).guild_of(channel).ok_or(Refusal::Unsupported)?;
        self.call("PATCH", &format!("/guilds/{guild}/members/{who}"), Some(&change))?;
        Ok(())
    }

    /// A direct call began, or whom it rings changed.
    pub(super) fn call_changed(&self, data: &Value) {
        let channel = id(&data["channel_id"]);
        let ringing: Vec<String> = data["ringing"].as_array().into_iter().flatten().map(id).collect();
        let states = data["voice_states"].as_array().cloned().unwrap_or_default();
        {
            let mut state = lock(&self.state);
            state.voice.calls.insert(channel.clone());
            if ringing.is_empty() {
                state.voice.rung.remove(&channel);
            } else {
                state.voice.rung.insert(channel.clone(), ringing.clone());
            }
        }
        for one in &states {
            let mut one = one.clone();
            if one["channel_id"].is_null() {
                one["channel_id"] = json!(channel);
            }
            self.hear(None, &one);
        }
        self.roster();
        let rings_me = ringing.contains(&self.me);
        let (from, unanswered) = {
            let mut state = lock(&self.state);
            let state = &mut *state;
            let others = state.voice.in_channel(&channel).any(|heard| heard.user != self.me);
            match state.voice.call.as_mut().filter(|call| call.conversation == channel) {
                Some(call) => {
                    call.saw_ringing |= !ringing.is_empty();
                    (None, call.ring && call.saw_ringing && ringing.is_empty() && !others && !call.answered)
                }
                None if rings_me => {
                    state.voice.ringing.insert(channel.clone());
                    let caller = state.voice.in_channel(&channel).map(|heard| heard.name.clone()).next();
                    (Some(caller.unwrap_or_default()), false)
                }
                None => {
                    state.voice.ringing.remove(&channel);
                    (None, false)
                }
            }
        };
        if unanswered {
            return self.give_up(CallFailure::NoAnswer, NO_ANSWER);
        }
        match from {
            Some(from) => {
                let from = if from.is_empty() { self.ctx.known(&channel).ok().flatten().map(|row| row.title).unwrap_or_default() } else { from };
                self.ctx.ring(&channel, &from);
            }
            None if !rings_me => self.ctx.ring_stopped(&channel),
            None => {}
        }
    }

    pub(super) fn call_gone(&self, channel: &str) {
        {
            let mut state = lock(&self.state);
            state.voice.calls.remove(channel);
            state.voice.ringing.remove(channel);
            state.voice.rung.remove(channel);
            state.voice.heard.retain(|_, heard| heard.channel != channel);
        }
        self.ctx.ring_stopped(channel);
        self.roster();
    }
}

/// The room's address. The gateway may leave out the scheme; the token goes only over TLS, or
/// to this machine, and to a private address when the instance itself was reached on one.
fn room(endpoint: &str, private: bool) -> Option<String> {
    let url = if endpoint.contains("://") { endpoint.to_owned() } else { format!("wss://{endpoint}") };
    let host = url.split_once("://").map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default())?;
    let here = match protocol::reach(&format!("http://{host}")) {
        protocol::Reach::Loopback => true,
        protocol::Reach::PrivateNetwork => private,
        _ => false,
    };
    let safe = !host.is_empty() && !host.contains('@') && (url.starts_with("wss://") || url.starts_with("https://") || (here && (url.starts_with("ws://") || url.starts_with("http://"))));
    safe.then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_names_the_connection_and_joining_begins_a_new_one() {
        let join = serde_json::to_value(place(Some("9"), Some("21"), "", true, false)).unwrap();
        assert_eq!(join["op"], 4);
        assert_eq!((&join["d"]["guild_id"], &join["d"]["channel_id"], &join["d"]["self_mute"]), (&json!("9"), &json!("21"), &json!(true)));
        assert!(join["d"].get("connection_id").is_none());
        assert!(join["d"].get("p2p").is_none(), "asks for a LiveKit room");
        let leave = serde_json::to_value(place(None, None, "c1", false, false)).unwrap();
        assert_eq!((&leave["d"]["guild_id"], &leave["d"]["channel_id"], &leave["d"]["connection_id"]), (&Value::Null, &Value::Null, &json!("c1")));
    }

    #[test]
    fn the_token_goes_only_over_tls_or_to_this_machine() {
        assert_eq!(room("voice.example.com", false).as_deref(), Some("wss://voice.example.com"));
        assert_eq!(room("ws://127.0.0.1:7880", false).as_deref(), Some("ws://127.0.0.1:7880"));
        assert_eq!(room("ws://voice.example.com", true), None);
        assert_eq!(room("wss://ann@voice.example.com", true), None);
        assert_eq!(room("ws://127.0.0.1.example.com", true), None);
        assert_eq!((room("ws://192.168.1.20:7880", false), room("ws://192.168.1.20:7880", true).is_some()), (None, true));
    }

    #[test]
    fn a_seat_that_comes_late_is_of_the_join_given_up_and_not_of_the_next() {
        let mut voice = Voice::default();
        assert_eq!(voice.stale(None, "21", "c1"), None);
        voice.owed.push(("21".to_owned(), Instant::now()));
        assert_eq!(voice.stale(None, "22", "c1"), None, "another channel's");
        assert_eq!(voice.stale(None, "21", "c1"), Some(true));
        assert_eq!(voice.stale(None, "21", "c1"), Some(false), "told once");
        assert_eq!(voice.stale(None, "21", "c2"), None, "the next one is the new call's");
    }

    #[test]
    fn a_refusal_is_said_in_words() {
        assert_eq!(why_not("VOICE_CHANNEL_FULL", ""), "This channel is full.");
        assert_eq!(why_not("STAGE_REQUEST_DENIED", ""), "tinyclient cannot join stage channels yet.");
        assert_eq!(why_not("NEW_CODE", "Not today."), "Not today.");
    }
}
