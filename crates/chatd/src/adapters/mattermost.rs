//! Mattermost, over its REST API (v4) and its websocket. One account is one server and the
//! session token it gave when the user signed in with their user name and password (and an
//! authenticator code, if the account has one). There is no browser sign-in and no SSO.
//!
//! Why this and not another way in: signing in needs nothing from an administrator, which a
//! personal access token does. The session token the server returns is a bearer token, and
//! the password is never kept. The session ends when the server says so, and the account then
//! asks to sign in again. `ureq` and `tungstenite` are what Slack and Tiny already use, so
//! nothing new is linked.
//!
//! The tree is read whole when the connection comes up and again when the websocket says a
//! channel was made, joined or left. The server is one Space, with a section for each team and one
//! for the direct chats; Mattermost's own teams are not Spaces because direct chats are not in one. Messages are read a page at a time, when a conversation
//! is opened or scrolled, and arrive live over the websocket. Nothing is kept in memory but the
//! names of people seen and the kind of each channel.
//!
//! Files are uploaded to `/files` before the post that names them, and read back as attachments.
//!
//! Not yet: avatars, typing sent by us, threads in their own pane (a reply shows in the channel
//! and quotes its root), search, calls. See `docs/parity.md` for what each network offers.

mod api;
mod live;
mod markdown;
mod model;
mod names;
pub mod signin;

use super::{keep_connected, serve_commands, CatalogPage, Command, Context, Download, Failure, Refusal, Signed};
use crate::blobs::upload::{Target, Upload};
use api::{Api, Fault};
use model::{Cast, Chan, Member, Page, Post, Team, User};
use protocol::{AccountKey, Capabilities, CatalogItem, CatalogKind, EmojiScope, Group, GroupKind, Key, Link, MediaFile, MediaKind, Message, Network, Outgoing, ThreadSummary};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The one Space of an account: the server.
const SPACE: &str = "server";
/// The section of direct and group chats, and of channels whose team is not in the list.
const DIRECTS: &str = "directs";
const OTHER: &str = "other";
/// How many emoji names one page may ask the server about, when its whole list is not held.
const EMOJI_ASKS: u32 = 30;
/// Pages of 200 read of the server's emoji list: more than any server has.
const EMOJI_PAGES: u32 = 30;
/// Posts to ask for in one page.
const PAGE: &str = "60";
/// Most root posts probed in the background per silent channel page (newest first).
const THREAD_PROBE_PER_PAGE: usize = 20;
/// Maximum queued background thread probes across channels at once.
const THREAD_PROBE_QUEUE: usize = 64;
/// Most people and channels held in memory. A server with more is read as it is used.
const KEEP: usize = 5000;
/// The pause after a history fetch, to stay inside the server's rate limit.
const PACE: Duration = Duration::from_millis(150);
/// Mattermost's default `MaxPostSize`, in characters. A server can set another.
const TEXT_LIMIT: u32 = 16_383;
/// Mattermost's default `MaxFileSize`, in bytes: 100 MiB.
const FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Files one message may carry.
const FILES: u32 = protocol::ATTACHMENTS_LIMIT as u32;

/// One server and the token for it. The token is never in `Debug` or a log line.
#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    url: String,
    token: String,
    user_id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    name: String,
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Saved {{ url: {:?}, user_id: {:?}, token: .. }}", self.url, self.user_id)
    }
}

impl Saved {
    /// Stable across restarts and safe as a file name. Two servers can share a user id, so the
    /// host is part of it.
    fn account(&self) -> String {
        let host = self.url.split("://").nth(1).unwrap_or(&self.url).split('/').next().unwrap_or_default().to_lowercase();
        let host: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
        format!("{host}-{}", self.user_id)
    }

    fn host(&self) -> String {
        self.url.split("://").nth(1).unwrap_or(&self.url).trim_end_matches('/').to_owned()
    }
}

/// Whether a server-supplied id (user, channel, team, post, file, emoji) is safe to place in a
/// REST path segment, file name, or keychain account key. Matches `tiny::safe_id`.
pub(super) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether a Mattermost emoji / reaction name is safe to place in a REST path segment.
pub(super) fn safe_emoji_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
}

fn parse(session: &str) -> Result<Saved, String> {
    let mut saved: Saved = serde_json::from_str(session).map_err(|_| "the Mattermost session is unreadable".to_owned())?;
    if !(saved.url.starts_with("https://") || saved.url.starts_with("http://")) {
        return Err("the Mattermost session address is not allowed".to_owned());
    }
    let Some(url) = signin::address(&saved.url) else {
        return Err("the Mattermost session address is not allowed".to_owned());
    };
    if saved.token.is_empty() || !safe_id(&saved.user_id) {
        return Err("the Mattermost session is incomplete".to_owned());
    }
    saved.url = url;
    Ok(saved)
}

/// One saved server, or every server in an array.
fn rows(session: &str) -> Result<Vec<Saved>, String> {
    match serde_json::from_str::<Value>(session) {
        Ok(Value::Array(all)) if !all.is_empty() => all.iter().map(|row| parse(&row.to_string())).collect(),
        Ok(Value::Array(_)) => Err("the Mattermost session is incomplete".to_owned()),
        _ => Ok(vec![parse(session)?]),
    }
}

/// The shape a session is stored in: one object for one server, an array for several.
fn stored(kept: &[Saved]) -> Option<String> {
    match kept {
        [] => None,
        [one] => serde_json::to_string(one).ok(),
        many => serde_json::to_string(many).ok(),
    }
}

/// A thread is a conversation of its own: its channel, a colon, and its root post. Mattermost's ids
/// are letters and digits, so the colon is never in one. Slack and Tiny name theirs the same way.
fn thread_id(channel: &str, root: &str) -> String {
    format!("{channel}:{root}")
}

fn thread_of(conversation: &str) -> Option<(&str, &str)> {
    conversation.split_once(':')
}

/// The channel a conversation is in: itself, or the channel of a thread.
fn channel_of(conversation: &str) -> &str {
    thread_of(conversation).map_or(conversation, |(channel, _)| channel)
}

pub fn supported() -> bool {
    true
}

pub fn accounts(session: &str) -> Result<Vec<Signed>, String> {
    let mut found: Vec<Signed> = Vec::new();
    for saved in rows(session)? {
        let account = saved.account();
        if found.iter().any(|signed| signed.account == account) {
            continue;
        }
        let one = serde_json::to_string(&saved).map_err(|_| "the Mattermost session is unreadable".to_owned())?;
        found.push(Signed { account, name: saved.host(), session: one });
    }
    Ok(found)
}

/// The session with one server taken out. `None` only when that was the last. An account that is
/// not in it leaves the session as it was.
pub fn without(session: &str, account: &str) -> Option<String> {
    let Ok(all) = rows(session) else {
        return Some(session.to_owned());
    };
    let kept: Vec<Saved> = all.iter().filter(|saved| saved.account() != account).cloned().collect();
    if kept.len() == all.len() {
        return Some(session.to_owned());
    }
    stored(&kept)
}

/// Folds a server just signed in to into the ones already kept, replacing the same account.
pub(crate) fn combine(existing: &str, fresh: &str) -> Result<String, String> {
    let fresh = parse(fresh)?;
    let mut kept = rows(existing)?;
    kept.retain(|saved| saved.account() != fresh.account());
    kept.push(fresh);
    stored(&kept).ok_or_else(|| "the Mattermost session is unreadable".to_owned())
}

/// What a Mattermost account can do at most, for the capability table.
pub fn capability_ceiling() -> Capabilities {
    Capabilities {
        text_limit: TEXT_LIMIT,
        max_file_bytes: FILE_BYTES,
        max_files: FILES,
        // What the adapter does. The shell draws a menu item or a button only for what is said
        // here, so a thing left out is hidden, however well it works underneath.
        // A reply is a thread, opened beside the channel, as Slack's is: there is no quoted reply.
        reply: false,
        edit: true,
        delete: true,
        reactions: true,
        // The server's own emoji, beside the standard ones, in the picker and in reactions.
        custom_emoji: EmojiScope::All,
        threads: true,
        direct_threads: true,
        ..Capabilities::default()
    }
}

#[derive(Default)]
struct State {
    /// People seen, by id.
    users: HashMap<String, User>,
    /// Each channel's kind and team, for what arrives about one by id.
    channels: HashMap<String, Chan>,
    /// My own `@handle`, without the `@`.
    handle: String,
    /// The server's own emoji asked about, by name: its picture, or `None` for a name that is not
    /// one. Asked once.
    emojis: HashMap<String, Option<MediaFile>>,
    /// Every custom emoji the server has, by name to id, once read. A name not in it is not one.
    /// `None` until read, or when the server would not say, and then names are asked one by one.
    catalog: Option<HashMap<String, String>>,
    /// Replies already counted on their roots: our own arrives twice, as the answer to the post and
    /// again on the socket, and a thread read whole is counted by the server.
    counted: HashSet<String>,
    /// Root posts on a server without page reply counts already confirmed to have no replies.
    /// Invalidated when a reply arrives or a thread reloads with replies.
    empty_threads: HashSet<String>,
    /// Root posts currently queued or in-flight for background thread probing.
    probing_threads: HashSet<String>,
    /// Bounded queue of `(channel, root)` pairs waiting for background thread probing.
    probe_queue: VecDeque<(String, String)>,
    /// Whether the single background thread-probe worker is running.
    probe_running: bool,
}

struct Mattermost {
    ctx: Context,
    api: Api,
    me: String,
    host: String,
    /// The server's address as the user gave it. Files are fetched only from under it.
    url: String,
    state: Mutex<State>,
}

/// Parses the session and returns once: everything that can be slow happens on the adapter's own
/// threads.
pub fn start(ctx: Context, session: &str, inbox: Receiver<Command>) -> Result<(), String> {
    let saved = parse(session)?;
    let mm = Arc::new(Mattermost {
        ctx,
        api: Api::new(&saved.url, &saved.token),
        me: saved.user_id.clone(),
        host: saved.host(),
        url: saved.url.clone(),
        state: Mutex::new(State::default()),
    });
    let live = mm.clone();
    std::thread::Builder::new()
        .name("mattermost".into())
        .spawn(move || keep_connected(&live.ctx, || live.connect()))
        .map_err(|err| err.to_string())?;
    std::thread::Builder::new()
        .name("mattermost-commands".into())
        .spawn(move || {
            let (fetch, serve) = (mm.clone(), mm.clone());
            serve_commands(&mm.ctx, inbox, PACE, |id| fetch.backfill(id), |command| serve.serve(command));
        })
        .map_err(|err| err.to_string())?;
    Ok(())
}

impl From<Fault> for Failure {
    fn from(fault: Fault) -> Failure {
        match fault {
            Fault::SignedOut(words) | Fault::Forbidden(words) => Failure::SignedOut(words),
            Fault::Unreachable(words) | Fault::Missing(words) | Fault::Failed(words) => Failure::Dropped(words),
        }
    }
}

impl Mattermost {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        crate::hub::lock(&self.state)
    }

    fn get<T: for<'de> Deserialize<'de>>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, Fault> {
        let body = self.api.get(path, query)?;
        serde_json::from_value(body).map_err(|_| Fault::Failed("Mattermost answered something tinyclient does not read.".to_owned()))
    }

    /// Whether people go by their user names, as the user chose in Settings.
    fn usernames(&self) -> bool {
        self.ctx.hub.settings().word(protocol::settings::GLOBAL, protocol::settings::MATTERMOST_NAMES) == "username"
    }

    fn name_of(&self, id: &str) -> String {
        let usernames = self.usernames();
        self.state().users.get(id).map(|user| user.label(usernames)).filter(|name| !name.is_empty()).unwrap_or_else(|| id.to_owned())
    }

    /// The setting changed: everyone goes by the other name now. What is derived from names is made
    /// again (people, chat titles), and the senders of stored messages take them, so what was
    /// already on screen agrees with what comes next. Only people seen this session are renamed in
    /// the messages: anyone else keeps the name they had until their messages are read again.
    fn rename(&self) {
        let usernames = self.usernames();
        let users: Vec<User> = self.state().users.values().cloned().collect();
        let rows: Vec<_> = users.iter().map(|user| user.person(usernames)).collect();
        for chunk in rows.chunks(500) {
            if let Err(err) = self.ctx.people(chunk) {
                tracing::warn!("chatd: Mattermost: people could not be renamed: {err}");
            }
        }
        let names: HashMap<String, String> = users.iter().map(|user| (user.id.clone(), user.label(usernames))).collect();
        if let Err(err) = self.ctx.rename_senders(&names) {
            tracing::warn!("chatd: Mattermost: stored messages could not be renamed: {err}");
        }
        if self.sync_chats().is_err() {
            tracing::warn!("chatd: Mattermost: chats could not be renamed");
        }
    }

    /// One connection, from the first request to the day it drops.
    fn connect(&self) -> Failure {
        match self.run() {
            Ok(never) => match never {},
            Err(failure) => failure,
        }
    }

    fn run(&self) -> Result<std::convert::Infallible, Failure> {
        let me: User = self.get("/users/me", &[])?;
        if !safe_id(&me.id) {
            return Err(Failure::Dropped("Mattermost answered an unreadable user id.".to_owned()));
        }
        {
            let mut state = self.state();
            state.handle = me.username.clone();
            state.users.insert(me.id.clone(), me.clone());
        }
        self.pictures(std::slice::from_ref(&me));
        if let Err(fault) = self.load_emoji() {
            tracing::warn!("chatd: Mattermost: the server's emoji could not be listed: {}", fault.words());
        }
        self.ctx.describe(&me.label(self.usernames()), &me.id)?;
        self.ctx.people(&[me.person(self.usernames())])?;
        self.sync_chats()?;
        self.ctx.capabilities(capability_ceiling());
        self.ctx.link(Link::Connected);
        self.listen()
    }

    /// The server as one workspace, as Slack's is: a section for each team with its channels, then
    /// the direct and group chats, which belong to no team. With how much of each is unread.
    fn sync_chats(&self) -> Result<(), Failure> {
        let mut teams: Vec<Team> = self.get("/users/me/teams", &[])?;
        teams.retain(|team| team.delete_at == 0 && safe_id(&team.id));
        teams.sort_by_key(|team| team.title().to_lowercase());
        teams.truncate(KEEP);
        self.ctx.spaces(&[crate::store::SpaceRow { id: SPACE.to_owned(), name: self.host.clone(), icon: None, position: 0 }])?;

        let mut channels: Vec<Chan> = self.get("/users/me/channels", &[("include_deleted", "false")])?;
        channels.retain(|chan| chan.delete_at == 0 && safe_id(&chan.id));
        channels.truncate(KEEP);
        let mut members: HashMap<String, Member> = HashMap::new();
        for team in &teams {
            let all: Vec<Member> = self.get(&format!("/users/me/teams/{}/channels/members", team.id), &[])?;
            members.extend(all.into_iter().map(|member| (member.channel_id.clone(), member)));
        }
        // Direct chats are named for the other person.
        let peers: Vec<String> = channels.iter().filter_map(|chan| chan.peer(&self.me)).collect();
        self.learn(peers.iter().map(String::as_str))?;
        channels.sort_by_key(|chan| self.channel_title(chan).to_lowercase());

        // A channel whose team is gone from the list (a team left, or archived) still shows, apart.
        let section_of = |chan: &Chan| -> String {
            if chan.kind == "D" || chan.kind == "G" {
                DIRECTS.to_owned()
            } else if teams.iter().any(|team| team.id == chan.team_id) {
                chan.team_id.clone()
            } else {
                OTHER.to_owned()
            }
        };
        let mut groups: Vec<Group> = teams.iter().enumerate().map(|(at, team)| Group::new(team.id.clone(), team.title(), at as i32)).collect();
        groups.push(Group::new(OTHER, "Other channels", teams.len() as i32));
        groups.push(Group { kind: GroupKind::Directs, ..Group::new(DIRECTS, "Direct messages", teams.len() as i32 + 1) });
        // A section nobody is in is not drawn.
        groups.retain(|group| channels.iter().any(|chan| section_of(chan) == group.id));
        let rows: Vec<crate::store::ConversationRow> = {
            let name_of = |id: &str| self.name_of(id);
            channels
                .iter()
                .enumerate()
                .map(|(position, chan)| {
                    let mut row = model::row(chan, &self.me, &name_of, SPACE, &section_of(chan), position as i32);
                    // A chat wears the other person's picture.
                    row.avatar = chan.peer(&self.me).and_then(|peer| self.state().users.get(&peer).map(|user| user.avatar().id));
                    row
                })
                .collect()
        };
        self.ctx.tree(SPACE, &groups, &rows)?;
        // Threads already stored (from before they were placed in the tree) join it too.
        self.ctx.attach_threads(SPACE)?;
        for chan in &channels {
            if let Some(member) = members.get(&chan.id) {
                self.counts(chan, member)?;
            }
        }
        let mut state = self.state();
        state.channels = channels.into_iter().map(|chan| (chan.id.clone(), chan)).collect();
        Ok(())
    }

    fn channel_title(&self, chan: &Chan) -> String {
        match chan.peer(&self.me) {
            Some(peer) => self.name_of(&peer),
            None if chan.display_name.is_empty() => chan.name.clone(),
            None => chan.display_name.clone(),
        }
    }

    fn counts(&self, chan: &Chan, member: &Member) -> Result<(), Failure> {
        let unread = chan.unread(member).clamp(0, i64::from(u32::MAX)) as u32;
        let mentions = member.mention_count.clamp(0, i64::from(u32::MAX)) as u32;
        let last_post = chan.last_post_at.div_euclid(1000).max(0);
        self.ctx.counts(&chan.id, unread, mentions, None, last_post)?;
        self.ctx.muted(&chan.id, member.muted())?;
        Ok(())
    }

    /// Reads and stores the people in `ids` that are not yet known.
    fn learn<'a>(&self, ids: impl Iterator<Item = &'a str>) -> Result<(), Fault> {
        let missing: Vec<&str> = {
            let state = self.state();
            let mut seen = std::collections::HashSet::new();
            ids.filter(|id| safe_id(id) && !state.users.contains_key(*id) && seen.insert(*id)).collect()
        };
        for batch in missing.chunks(100) {
            let mut users: Vec<User> = serde_json::from_value(self.api.post("/users/ids", &json!(batch))?).unwrap_or_default();
            users.retain(|user| safe_id(&user.id));
            let usernames = self.usernames();
            let rows: Vec<_> = users.iter().map(|user| user.person(usernames)).collect();
            self.pictures(&users);
            {
                let mut state = self.state();
                if state.users.len() > KEEP {
                    state.users.clear();
                }
                state.users.extend(users.into_iter().map(|user| (user.id.clone(), user)));
            }
            if let Err(err) = self.ctx.people(&rows) {
                tracing::warn!("chatd: Mattermost: the people could not be stored: {err}");
            }
        }
        Ok(())
    }

    /// Whether the conversation is a direct or group chat, where every message names the user.
    fn direct(&self, conversation: &str) -> bool {
        self.state().channels.get(channel_of(conversation)).is_some_and(|chan| chan.kind == "D" || chan.kind == "G")
    }

    /// Turns a page of posts into messages, reading the people they name first.
    fn messages(&self, conversation: &str, posts: &[&Post]) -> Vec<Message> {
        // The authors and everyone who reacted: a reaction names
        // people by id, and the shell can only say who once chatd holds them.
        let reactors = posts.iter().flat_map(|post| post.metadata.reactions.iter().map(|reacted| reacted.user_id.as_str()));
        let ids = posts.iter().map(|post| post.user_id.as_str()).chain(reactors);
        if let Err(fault) = self.learn(ids) {
            tracing::warn!("chatd: Mattermost: people could not be read: {}", fault.words());
        }
        let direct = self.direct(conversation);
        let handle = self.state().handle.clone();
        let name_of = |id: &str| self.name_of(id);
        // A page asks the server about at most this many names it has not met.
        let budget = Cell::new(EMOJI_ASKS);
        let emoji = |name: &str| self.emoji_file(name, &budget);
        let avatar = |id: &str| self.state().users.get(id).map(User::avatar);
        let cast = Cast { me: &self.me, my_handle: &handle, name_of: &name_of, api: self.api.base(), emoji: &emoji, avatar: &avatar };
        let mut found = model::Files::default();
        let made = posts.iter().map(|post| model::message(post, &cast, direct, &mut found)).collect();
        // Before anything refers to them.
        if let Err(err) = self.ctx.media(&found.files) {
            tracing::warn!("chatd: Mattermost: the files of a page could not be recorded: {err}");
        }
        made
    }

    /// Records where people's pictures are, so the shell can fetch them when it draws them.
    fn pictures(&self, users: &[User]) {
        let base = self.api.base();
        let files: Vec<(MediaFile, String)> = users
            .iter()
            .filter(|user| safe_id(&user.id))
            .map(|user| (user.avatar(), format!("{base}/users/{}/image?_={}", user.id, user.last_picture_update.max(0))))
            .collect();
        if let Err(err) = self.ctx.media(&files) {
            tracing::warn!("chatd: Mattermost: pictures could not be recorded: {err}");
        }
    }

    /// Reads the server's whole list of custom emoji. Asking about each name as it turned up left
    /// a page with many of them short: the asking is capped, and what was left drew as text. With
    /// the list a name is a lookup, and a name that is not in it is plain text.
    fn load_emoji(&self) -> Result<(), Fault> {
        let mut found: HashMap<String, String> = HashMap::new();
        for page in 0..EMOJI_PAGES {
            let rows: Vec<Value> = self.get("/emoji", &[("page", &page.to_string()), ("per_page", "200"), ("sort", "name")])?;
            // An empty page ends it, not a short one: a server may give fewer than asked.
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                if let (Some(name), Some(id)) = (row["name"].as_str(), row["id"].as_str()) {
                    if row["delete_at"].as_i64().unwrap_or(0) == 0 && safe_emoji_name(name) && safe_id(id) && found.len() < KEEP {
                        found.insert(name.to_owned(), id.to_owned());
                    }
                }
            }
        }
        let mut state = self.state();
        state.emojis.clear();
        state.catalog = Some(found);
        Ok(())
    }

    /// The picker's list of the server's emoji, by name, matching `query`, a page at a time.
    /// `refresh` on the first page (`cursor.is_none()`) drops the kept list so it is asked of the
    /// server once; later pages paginate the refreshed snapshot.
    fn emoji_catalog(&self, query: &str, cursor: Option<&str>, refresh: bool) -> Result<CatalogPage, Fault> {
        if refresh && cursor.is_none() {
            self.state().catalog = None;
        }
        if self.state().catalog.is_none() {
            self.load_emoji()?;
        }
        let query = query.trim().trim_matches(':').to_lowercase();
        let mut named: Vec<(String, String)> = {
            let state = self.state();
            let Some(catalog) = state.catalog.as_ref() else { return Ok(CatalogPage::default()) };
            catalog.iter().filter(|(name, id)| safe_emoji_name(name) && safe_id(id) && (query.is_empty() || name.to_lowercase().contains(&query))).map(|(name, id)| (name.clone(), id.clone())).collect()
        };
        named.sort();
        let from: usize = cursor.and_then(|cursor| cursor.parse().ok()).unwrap_or(0);
        let page: Vec<&(String, String)> = named.iter().skip(from).take(protocol::CATALOG_LIMIT).collect();
        let (mut items, mut files) = (Vec::new(), Vec::new());
        for (name, id) in &page {
            let file = MediaFile::new(format!("emoji:{name}:{id}"), MediaKind::Emoji);
            files.push((file.clone(), format!("{}/emoji/{id}/image", self.api.base())));
            items.push(CatalogItem { id: file.id.clone(), name: format!(":{name}:"), file: Some(file), pack: String::new(), animated: false, set: String::new(), locked: false });
        }
        self.ctx.media(&files).map_err(|err| Fault::Failed(err.to_string()))?;
        let next = from + page.len();
        Ok(CatalogPage { items, cursor: (next < named.len()).then(|| next.to_string()) })
    }

    /// The server announced a new emoji.
    pub(super) fn emoji_added(&self, name: &str, id: &str) {
        if !safe_emoji_name(name) || !safe_id(id) {
            return;
        }
        let mut state = self.state();
        if let Some(catalog) = state.catalog.as_mut() {
            if catalog.len() < KEEP || catalog.contains_key(name) {
                catalog.insert(name.to_owned(), id.to_owned());
            }
        }
        state.emojis.remove(name);
    }

    /// The picture of the server's own emoji `name`, or `None` for a name that is not one. Read
    /// from the list of them when it is held; otherwise the server is asked, once for each name,
    /// and `budget` caps the asking for one page.
    fn emoji_file(&self, name: &str, budget: &Cell<u32>) -> Option<MediaFile> {
        if !safe_emoji_name(name) {
            return None;
        }
        if let Some(known) = self.state().emojis.get(name) {
            return known.clone();
        }
        let listed = self.state().catalog.as_ref().map(|catalog| catalog.get(name).cloned());
        let id = match listed {
            Some(id) => id.filter(|id| safe_id(id)),
            None => {
                if budget.get() == 0 {
                    return None;
                }
                budget.set(budget.get() - 1);
                match self.api.get(&format!("/emoji/name/{name}"), &[]) {
                    Ok(body) => body["id"].as_str().filter(|id| safe_id(id)).map(str::to_owned),
                    // Not one, and will not be: remembered. Any other failure may pass, so it is not.
                    Err(Fault::Missing(_)) => None,
                    Err(_) => return None,
                }
            }
        };
        let url = id.as_ref().map(|id| format!("{}/emoji/{id}/image", self.api.base()));
        let file = id.as_ref().map(|id| MediaFile::new(format!("emoji:{name}:{id}"), MediaKind::Emoji));
        if let (Some(file), Some(url)) = (&file, &url) {
            if let Err(err) = self.ctx.media(&[(file.clone(), url.clone())]) {
                tracing::warn!("chatd: Mattermost: an emoji could not be recorded: {err}");
            }
        }
        let mut state = self.state();
        if state.emojis.len() > KEEP {
            state.emojis.clear();
        }
        state.emojis.insert(name.to_owned(), file.clone());
        file
    }

    /// A page of history for `conversation`, stored as it arrives.
    fn page(self: &Arc<Self>, conversation: &str, query: &[(&str, &str)]) -> Result<usize, Fault> {
        if !safe_id(conversation) {
            return Err(Fault::Failed("That channel id is not valid.".to_owned()));
        }
        // Mattermost fills a root's `reply_count` only when the client asks for collapsed threads
        // or to skip fetching them; a plain channel page says every post has none. Ask for
        // collapsed threads (only roots, with their counts), and to skip fetching them as well
        // for a server that does not know collapsed threads, so it counts the replies instead.
        let mut asked = vec![("per_page", PAGE), ("collapsedThreads", "true"), ("skipFetchThreads", "true")];
        asked.extend_from_slice(query);
        let page: Page = self.get(&format!("/channels/{conversation}/posts"), &asked)?;
        // Replies are in their threads, not in the channel's list.
        let posts: Vec<&Post> = page.oldest_first().into_iter().filter(|post| !post.is_reply()).collect();
        let mut messages = self.messages(conversation, &posts);
        let silent = posts.iter().all(|post| post.reply_count == 0);
        // A server that does not count replies on its page keeps what the store knows right away
        // and queues a bounded background probe for the rest so history returns without blocking.
        let to_probe = if silent {
            self.preserve_stored_threads(conversation, &mut messages)
        } else {
            let mut state = self.state();
            for post in &posts {
                if post.reply_count > 0 {
                    state.empty_threads.remove(&post.id);
                }
            }
            drop(state);
            self.thread_faces(conversation, &posts, &mut messages);
            Vec::new()
        };
        let full = PAGE.parse().is_ok_and(|asked: usize| page.order.len() >= asked);
        if query.is_empty() && full {
            self.ctx.history_goes_on(conversation);
        }
        self.ctx.history(conversation, &messages).map_err(|err| Fault::Failed(err.to_string()))?;
        let before = query.iter().find(|(name, _)| *name == "before").map(|(_, id)| *id);
        if (query.is_empty() || before.is_some()) && !full {
            self.ctx.history_starts(conversation, &messages, before);
        }
        if !to_probe.is_empty() {
            self.enqueue_thread_probes(conversation, to_probe);
        }
        Ok(messages.len())
    }

    /// The faces of the threads a page counts: the people the page names, newest first, or the
    /// ones the store has when it names none.
    fn thread_faces(&self, conversation: &str, posts: &[&Post], messages: &mut [Message]) {
        for message in messages {
            let Some(thread) = message.thread.as_mut() else { continue };
            let people = posts.iter().find(|post| post.id == message.id).map_or(&[][..], |post| &post.participants);
            thread.participants = people.iter().rev().filter(|person| safe_id(&person.id)).take(protocol::THREAD_FACES).map(|person| self.ctx.key(&person.id)).collect();
            if thread.participants.is_empty() {
                if let Ok(Some(stored)) = self.ctx.stored_message(conversation, &message.id) {
                    thread.participants = stored.thread.map_or_else(Vec::new, |thread| thread.participants);
                }
            }
        }
    }

    /// Preserves any thread summary already kept in the store for a silent page, and returns up to
    /// [`THREAD_PROBE_PER_PAGE`] newest uncached root ids that still need background probing.
    fn preserve_stored_threads(&self, conversation: &str, messages: &mut [Message]) -> Vec<String> {
        let mut candidates = Vec::new();
        for message in messages.iter_mut() {
            if message.thread.is_some() {
                continue;
            }
            if let Ok(Some(stored)) = self.ctx.stored_message(conversation, &message.id) {
                message.thread = stored.thread;
            }
        }
        // Probe newest roots first, capped per page, skipping roots already confirmed empty or in flight.
        let state = self.state();
        for message in messages.iter().rev() {
            if candidates.len() >= THREAD_PROBE_PER_PAGE {
                break;
            }
            if message.thread.is_some()
                || !safe_id(&message.id)
                || state.empty_threads.contains(&message.id)
                || state.probing_threads.contains(&message.id)
            {
                continue;
            }
            candidates.push(message.id.clone());
        }
        candidates
    }

    /// Enqueues bounded background `/posts/{root}/thread` probes for a silent server, running at
    /// most one worker thread at a time so history never blocks on N+1 serial thread requests.
    fn enqueue_thread_probes(self: &Arc<Self>, conversation: &str, roots: Vec<String>) {
        let start_worker = {
            let mut state = self.state();
            for root in roots {
                if state.probe_queue.len() >= THREAD_PROBE_QUEUE {
                    break;
                }
                if state.empty_threads.contains(&root) || state.probing_threads.contains(&root) {
                    continue;
                }
                state.probing_threads.insert(root.clone());
                state.probe_queue.push_back((conversation.to_owned(), root));
            }
            if !state.probe_running && !state.probe_queue.is_empty() {
                state.probe_running = true;
                true
            } else {
                false
            }
        };
        if !start_worker {
            return;
        }
        let mm = self.clone();
        if let Err(err) = std::thread::Builder::new().name("mattermost-threads".into()).spawn(move || mm.run_thread_probes()) {
            tracing::warn!("chatd: Mattermost: could not start thread probe worker: {err}");
            let mut state = self.state();
            state.probe_running = false;
            state.probe_queue.clear();
            state.probing_threads.clear();
        }
    }

    fn run_thread_probes(self: Arc<Self>) {
        loop {
            if self.ctx.stopped() {
                let mut state = self.state();
                state.probe_running = false;
                state.probe_queue.clear();
                state.probing_threads.clear();
                return;
            }
            let next = {
                let mut state = self.state();
                match state.probe_queue.pop_front() {
                    Some(item) => item,
                    None => {
                        state.probe_running = false;
                        return;
                    }
                }
            };
            let (channel, root) = next;
            let already_has_thread = self.ctx.stored_message(&channel, &root).ok().flatten().is_some_and(|m| m.thread.is_some());
            if !already_has_thread {
                if let Ok(page) = self.get::<Page>(&format!("/posts/{root}/thread"), &[]) {
                    let replies: Vec<&Post> = page.posts.values().filter(|post| post.delete_at == 0 && post.is_reply()).collect();
                    let summary = replies_thread(&self.ctx.account, &channel, &root, &replies);
                    if let Some(thread) = summary {
                        self.state().empty_threads.remove(&root);
                        if let Ok(Some(mut stored)) = self.ctx.stored_message(&channel, &root) {
                            if stored.thread.as_ref().is_none_or(|had| had.replies < thread.replies) {
                                stored.thread = Some(thread.clone());
                                if let Err(err) = self.ctx.message(&channel, &stored) {
                                    tracing::warn!("chatd: Mattermost: a probed thread could not be kept: {err}");
                                }
                            }
                        }
                        tracing::info!("chatd: Mattermost: a thread the page did not count: {} holds {} replies", thread.id, thread.replies);
                    } else {
                        let mut state = self.state();
                        if state.empty_threads.len() >= KEEP {
                            state.empty_threads.clear();
                        }
                        state.empty_threads.insert(root.clone());
                    }
                }
            }
            self.state().probing_threads.remove(&root);
        }
    }

    /// A thread, whole: its root and every reply, stored as the conversation `{channel}:{root}`.
    /// The channel's copy of the root is made again from it, so its count of replies is the server's.
    fn thread(&self, channel: &str, root: &str) -> Result<usize, Fault> {
        if !safe_id(channel) || !safe_id(root) {
            return Err(Fault::Failed("That thread id is not valid.".to_owned()));
        }
        let page: Page = self.get(&format!("/posts/{root}/thread"), &[])?;
        let mut posts: Vec<&Post> = page.posts.values().filter(|post| post.delete_at == 0 && safe_id(&post.id)).collect();
        posts.sort_by(|a, b| a.create_at.cmp(&b.create_at).then_with(|| a.id.cmp(&b.id)));
        posts.truncate(KEEP);
        let id = thread_id(channel, root);
        self.thread_known(channel, root).map_err(|err| Fault::Failed(err.to_string()))?;
        let mut messages = self.messages(&id, &posts);
        self.ctx.history(&id, &messages).map_err(|err| Fault::Failed(err.to_string()))?;
        // The root's own count is the server's, and includes these.
        {
            let mut state = self.state();
            let replies: Vec<String> = posts.iter().filter(|post| post.is_reply()).map(|post| post.id.clone()).collect();
            if state.counted.len().saturating_add(replies.len()) > KEEP {
                state.counted.clear();
            }
            state.counted.extend(replies.into_iter().take(KEEP));
        }
        if let Some(copy) = messages.iter_mut().find(|message| message.id == root) {
            let replies: Vec<&Post> = posts.iter().copied().filter(|post| post.is_reply()).collect();
            copy.thread = replies_thread(&self.ctx.account, channel, root, &replies);
            {
                let mut state = self.state();
                if copy.thread.is_some() {
                    state.empty_threads.remove(root);
                } else {
                    if state.empty_threads.len() >= KEEP {
                        state.empty_threads.clear();
                    }
                    state.empty_threads.insert(root.to_owned());
                }
            }
            self.ctx.history(channel, std::slice::from_ref(copy)).map_err(|err| Fault::Failed(err.to_string()))?;
        }
        Ok(messages.len())
    }

    /// The row of a thread, so it can be opened and holds messages. It belongs to no Space: the
    /// shell reaches it from its root, and lists those with news under Threads.
    fn thread_known(&self, channel: &str, root: &str) -> rusqlite::Result<()> {
        let id = thread_id(channel, root);
        if self.ctx.known(&id)?.is_some() {
            return Ok(());
        }
        let parent = self.ctx.known(channel)?;
        let title = match &parent {
            Some(parent) if parent.kind.is_direct() => format!("Thread with {}", parent.title),
            Some(parent) => format!("Thread in {}", parent.title),
            None => "Thread".to_owned(),
        };
        let mut row = crate::store::ConversationRow::new(id, protocol::ConversationKind::Thread, title);
        row.space = Some(SPACE.to_owned());
        row.parent = Some(channel.to_owned());
        row.root = Some(root.to_owned());
        if let Some(parent) = parent {
            row.private = parent.private;
        }
        self.ctx.conversation(&row)
    }

    /// A reply is new: counted once, however many times it is heard of.
    pub(super) fn reply_arrived(&self, post: &Post, sent: i64) {
        let fresh = {
            let mut state = self.state();
            state.empty_threads.remove(&post.root_id);
            if state.counted.len() > KEEP {
                state.counted.clear();
            }
            state.counted.insert(post.id.clone())
        };
        if fresh {
            self.recount(&post.channel_id, &post.root_id, 1, sent);
        }
    }

    /// A reply came or went: the root in the channel says how many there are now.
    pub(super) fn recount(&self, channel: &str, root: &str, change: i32, last: i64) {
        let Ok(Some(mut stored)) = self.ctx.stored_message(channel, root) else { return };
        let was = stored.thread.as_ref().map_or(0, |thread| thread.replies);
        let replies = (i64::from(was) + i64::from(change)).max(0) as u32;
        {
            let mut state = self.state();
            if replies > 0 {
                state.empty_threads.remove(root);
            } else {
                if state.empty_threads.len() >= KEEP {
                    state.empty_threads.clear();
                }
                state.empty_threads.insert(root.to_owned());
            }
        }
        stored.thread = (replies > 0).then(|| protocol::ThreadSummary {
            id: thread_id(channel, root),
            replies,
            last: if last > 0 { last } else { stored.thread.as_ref().map_or(0, |thread| thread.last) },
            participants: stored.thread.as_ref().map_or_else(Vec::new, |thread| thread.participants.clone()),
            unread: 0,
        });
        if let Err(err) = self.ctx.message(channel, &stored) {
            tracing::warn!("chatd: Mattermost: a thread's reply count could not be kept: {err}");
        }
    }

    fn backfill(self: &Arc<Self>, conversation: &str) -> bool {
        let done = match thread_of(conversation) {
            Some((channel, root)) => self.thread(channel, root),
            None => self.page(conversation, &[]),
        };
        match done {
            Ok(_) => true,
            Err(fault) => {
                tracing::warn!("chatd: Mattermost: history of a conversation could not be read: {}", fault.words());
                false
            }
        }
    }

    fn serve(self: &Arc<Self>, command: Command) {
        match command {
            // A thread is read whole, so there is nothing before or after it to ask for.
            Command::History { conversation_id, .. } | Command::HistoryAfter { conversation_id, .. } | Command::HistoryAround { conversation_id, .. }
                if thread_of(&conversation_id).is_some() =>
            {
                self.backfill(&conversation_id);
            }
            Command::History { conversation_id, before } => {
                self.report("older messages", self.page(&conversation_id, &[("before", &before)]));
            }
            Command::HistoryAfter { conversation_id, after } => {
                self.report("newer messages", self.page(&conversation_id, &[("after", &after)]));
            }
            Command::HistoryAround { conversation_id, around } => {
                self.report("the messages around one", self.around(&conversation_id, &around));
            }
            Command::Send { conversation_id, client_id, text, reply_to } => self.send(&conversation_id, &client_id, &text, reply_to.as_deref()),
            Command::SendWith { conversation_id, client_id, text, reply_to, with } => {
                let mm = self.clone();
                let (channel, client) = (conversation_id.clone(), client_id.clone());
                crate::blobs::upload::spawn(&self.ctx, &conversation_id, &client_id, &with.files.clone(), move |up| {
                    crate::sendtime::run(&client, || mm.send_with(&channel, &client, &text, reply_to.as_deref(), &with, up))
                });
            }
            Command::CancelSend { client_id, .. } => crate::blobs::upload::cancel(&self.ctx.account, &client_id),
            Command::Edit { conversation_id, message_id, text, reply, .. } => {
                let done = self.edit(&conversation_id, &message_id, &text);
                answer(reply, done);
            }
            Command::Delete { conversation_id, message_id, scope, reply } => {
                let done = match scope {
                    protocol::DeleteScope::Me => Err(Refusal::Refused("Mattermost deletes a message for everyone, not just for you.".to_owned())),
                    protocol::DeleteScope::Everyone => self.delete(&conversation_id, &message_id).map_err(refused),
                };
                answer(reply, done);
            }
            Command::React { conversation_id, message_id, emoji, on, reply, .. } => {
                let done = self.react(&conversation_id, &message_id, &emoji, on);
                answer(reply, done);
            }
            Command::Download { url, reply, .. } => {
                // The session goes to the server the user signed in to, and to nothing else.
                let done = if same_server(&self.url, &url) {
                    Ok(Download { url, headers: vec![("Authorization".to_owned(), self.api.bearer().to_owned())], sealed: None })
                } else {
                    Err(Refusal::Refused("That file is on another server.".to_owned()))
                };
                let _ = reply.send(done);
            }
            Command::Catalog { kind: CatalogKind::Emoji, query, cursor, refresh, reply, .. } => {
                let _ = reply.send(self.emoji_catalog(&query, cursor.as_deref(), refresh).map_err(refused));
            }
            Command::ReactionRules { reply, .. } => {
                let _ = reply.send(Ok(reaction_rules()));
            }
            Command::NamesChanged => self.rename(),
            // A thread has no read marker of its own on a server without collapsed threads.
            Command::MarkRead { conversation_id, .. } if thread_of(&conversation_id).is_some() => {}
            Command::MarkRead { conversation_id, .. } => {
                if !safe_id(&conversation_id) {
                    return;
                }
                let body = json!({"channel_id": conversation_id});
                self.report("the channel as read", self.api.post(&format!("/channels/members/{}/view", self.me), &body).map(drop));
            }
            other => other.unsupported(&self.ctx),
        }
    }

    /// A failure with nowhere to be shown is still noted.
    fn report<T>(&self, what: &str, done: Result<T, Fault>) {
        if let Err(fault) = done {
            tracing::warn!("chatd: Mattermost: could not read {what}: {}", fault.words());
        }
    }

    /// The page before a post, the post itself and the page after it.
    fn around(self: &Arc<Self>, conversation: &str, around: &str) -> Result<usize, Fault> {
        if !safe_id(conversation) || !safe_id(around) {
            return Err(Fault::Failed("That message id is not valid.".to_owned()));
        }
        let post: Post = self.get(&format!("/posts/{around}"), &[])?;
        let mut count = self.page(conversation, &[("before", around)])?;
        let at: Vec<&Post> = vec![&post];
        let messages = self.messages(conversation, &at);
        self.ctx.history(conversation, &messages).map_err(|err| Fault::Failed(err.to_string()))?;
        count += self.page(conversation, &[("after", around)])? + 1;
        Ok(count)
    }

    fn send(&self, conversation: &str, client_id: &str, text: &str, reply_to: Option<&str>) {
        let outcome = self.post(conversation, client_id, text, reply_to, &[]).map_err(|fault| fault.words().to_owned());
        self.ctx.sent(conversation, client_id, outcome);
    }

    /// A send with files or options, run by the upload helper on a thread of its own. Each file is
    /// uploaded to `/files` first, and one post names them all.
    fn send_with(&self, conversation: &str, client_id: &str, text: &str, reply_to: Option<&str>, with: &Outgoing, up: &mut Upload) -> Result<Message, String> {
        if with.schedule.is_some() {
            return Err("Mattermost cannot schedule a message.".to_owned());
        }
        if up.files().is_empty() {
            return self.post(conversation, client_id, text, reply_to, &[]).map_err(|fault| fault.words().to_owned());
        }
        let (channel, root) = match thread_of(conversation) {
            Some((channel, root)) => (channel, root),
            None => (conversation, ""),
        };
        if !safe_id(channel) || (!root.is_empty() && !safe_id(root)) {
            return Err("That channel id is not valid.".to_owned());
        }
        let ids = self.upload_files(channel, up)?;
        crate::sendtime::stage("upload");
        up.check()?;
        let message = self.post(conversation, client_id, text, reply_to, &ids).map_err(|fault| fault.words().to_owned())?;
        crate::sendtime::stage("post");
        Ok(message)
    }

    /// Uploads each file of `up` to the server's `/files` endpoint, in order, and answers the ids
    /// the server gave them.
    fn upload_files(&self, channel: &str, up: &mut Upload) -> Result<Vec<String>, String> {
        if up.files().len() > FILES as usize {
            return Err(format!("Mattermost takes {FILES} files in one message."));
        }
        let target = Target::post(format!("{}/files", self.api.base())).header("Authorization", self.api.bearer());
        let mut ids = Vec::with_capacity(up.files().len());
        for at in 0..up.files().len() {
            up.check()?;
            let name = up.files()[at].name.clone();
            let answer = up.send_form(at, &target, "files", &[("channel_id", channel)])?;
            let found = uploaded_ids(&answer.body);
            if found.is_empty() {
                return Err(format!("{name} could not be sent: Mattermost did not name the file it took."));
            }
            ids.extend(found);
        }
        Ok(ids)
    }

    fn post(&self, conversation: &str, client_id: &str, text: &str, reply_to: Option<&str>, file_ids: &[String]) -> Result<Message, Fault> {
        // Into a thread, the post goes under its root. In a channel it is a new post: a reply there is
        // a thread, opened beside it, and this account says it has no quoted reply.
        let (channel, root) = match thread_of(conversation) {
            Some((channel, root)) => (channel, root),
            None => (conversation, ""),
        };
        let _ = reply_to;
        let mut body = json!({
            "channel_id": channel,
            "message": text,
            "root_id": root,
            // The server answers a repeated nonce with the first post, so a retry cannot double it.
            "pending_post_id": format!("{}:{client_id}", self.me),
        });
        if !file_ids.is_empty() {
            body["file_ids"] = json!(file_ids);
        }
        let post: Post = serde_json::from_value(self.api.post("/posts", &body)?).map_err(|_| Fault::Failed("Mattermost answered something tinyclient does not read.".to_owned()))?;
        let message = self.messages(conversation, &[&post]).remove(0);
        if post.is_reply() {
            self.reply_arrived(&post, message.sent);
        }
        Ok(message)
    }

    fn edit(&self, conversation: &str, message: &str, text: &str) -> Result<(), Refusal> {
        if !safe_id(message) {
            return Err(Refusal::Refused("That message id is not valid.".to_owned()));
        }
        let done = self.api.put(&format!("/posts/{message}/patch"), &json!({"message": text})).map_err(refused)?;
        let post: Post = serde_json::from_value(done).map_err(|_| Refusal::Refused("Mattermost answered something tinyclient does not read.".to_owned()))?;
        let edited = self.messages(conversation, &[&post]).remove(0);
        self.ctx.message(conversation, &edited).map_err(|err| Refusal::Refused(err.to_string()))?;
        // A root is in its channel and in its thread, and both are told.
        if !post.is_reply() {
            let thread = thread_id(channel_of(conversation), &post.id);
            let other = if conversation == thread { channel_of(conversation).to_owned() } else { thread };
            if self.ctx.known(&other).ok().flatten().is_some() {
                self.ctx.message(&other, &edited).map_err(|err| Refusal::Refused(err.to_string()))?;
            }
        }
        Ok(())
    }

    fn delete(&self, conversation: &str, message: &str) -> Result<(), Fault> {
        if !safe_id(message) {
            return Err(Fault::Failed("That message id is not valid.".to_owned()));
        }
        self.api.delete(&format!("/posts/{message}"))?;
        self.ctx.deleted(conversation, message).map_err(|err| Fault::Failed(err.to_string()))
    }

    /// `emoji` is the character the picker gave, or `:name:` for one that has no character.
    fn react(&self, conversation: &str, message: &str, emoji: &str, on: bool) -> Result<(), Refusal> {
        if !safe_id(message) {
            return Err(Refusal::Refused("That message id is not valid.".to_owned()));
        }
        // A custom one comes as its registered file's id (`emoji:name:id`) or as `:name:`.
        let name = match emoji.strip_prefix("emoji:") {
            Some(file) => file.split(':').next().unwrap_or_default().to_owned(),
            None if emoji.is_ascii() => emoji.trim_matches(':').to_owned(),
            // A standard emoji goes by a name: Slack's table first, which also does skin tones, then
            // the full Unicode list. Mattermost knows them by the same GitHub-style names.
            None => match super::slack::emoji::name(emoji).or_else(|| standard_name(emoji)) {
                Some(name) => name,
                None => return Err(Refusal::Refused("tinyclient does not know the name of that emoji yet.".to_owned())),
            },
        };
        if !safe_emoji_name(&name) {
            return Err(Refusal::Refused("That emoji name is not valid.".to_owned()));
        }
        if on {
            let body = json!({"user_id": self.me, "post_id": message, "emoji_name": name});
            self.api.post("/reactions", &body).map_err(|fault| match fault {
                // The server checks the name against its own emoji, and one added after its release is
                // not there: a newer standard emoji on an older server. Not a fault in the post.
                Fault::Missing(_) => Refusal::Refused("This Mattermost server does not have that emoji.".to_owned()),
                other => refused(other),
            })?;
        } else {
            self.api.delete(&format!("/users/{}/posts/{message}/reactions/{name}", self.me)).map_err(refused)?;
        }
        let budget = Cell::new(1);
        let custom = |name: &str| self.emoji_file(name, &budget);
        let Some(reaction) = model::reactions(&[model::Reacted { user_id: self.me.clone(), post_id: message.to_owned(), emoji_name: name }], &self.me, &custom).into_iter().next() else {
            return Err(Refusal::Refused("That emoji name is not valid.".to_owned()));
        };
        self.ctx.reacted(conversation, message, &reaction, on).map_err(|err| Refusal::Refused(err.to_string()))
    }
}

/// Whether `url` is on the server whose address is `base`: the same scheme, host and port, then a
/// slash, with no path traversal (`..`), backslashes, fragments, control chars, or arbitrary query
/// strings. Not a lookalike (`host.evil.net`), and not an address that hides another host behind
/// a user part (`host@evil.net`).
fn same_server(base: &str, url: &str) -> bool {
    let base = base.trim_end_matches('/');
    if base.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '#')) {
        return false;
    }
    if url == base {
        return true;
    }
    let Some(rest) = url.strip_prefix(base).and_then(|rest| rest.strip_prefix('/')) else {
        return false;
    };
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    if let Some(query) = query {
        // Only the avatar cache-buster `?_=<timestamp>` may carry a query string.
        let ok = query
            .strip_prefix("_=")
            .is_some_and(|ts| !ts.is_empty() && ts.len() <= 24 && ts.bytes().all(|b| b.is_ascii_digit()));
        if !ok {
            return false;
        }
    }
    !path.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        seg == "." || seg == ".." || lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c")
    })
}

/// The name of a standard emoji from the full Unicode list, ignoring a variation selector.
fn standard_name(emoji: &str) -> Option<String> {
    let plain = |text: &str| text.replace('\u{fe0f}', "");
    let wanted = plain(emoji);
    names::NAMES.iter().find(|(glyph, _)| plain(glyph) == wanted).map(|(_, name)| (*name).to_owned())
}

/// What a reaction here may be: any standard emoji, and any of the server's own.
pub(crate) fn reaction_rules() -> protocol::ReactionRules {
    protocol::ReactionRules { custom: EmojiScope::All, ..protocol::ReactionRules::default() }
}

fn refused(fault: Fault) -> Refusal {
    Refusal::Refused(fault.words().to_owned())
}

/// The ids of the files an upload answer names, from `file_infos` (or a bare array on an old
/// server). Unsafe ids are left out, as anywhere else a file id is put in a path.
fn uploaded_ids(body: &str) -> Vec<String> {
    let answer: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let rows = answer.get("file_infos").and_then(Value::as_array).or_else(|| answer.as_array());
    rows.into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_str())
        .filter(|id| safe_id(id))
        .map(str::to_owned)
        .collect()
}

fn answer(reply: super::Reply<()>, done: Result<(), Refusal>) {
    let _ = reply.send(done);
}

/// The lab's mattermost-network driver. A Mattermost session is read back as one account named
/// by its server, a post turns into a message that names who sent it and strips its markdown, a
/// reply opens a thread, and a file is never fetched with the session from another host. A build
/// without this stays up, so the driver fails there.
pub fn prove_network() -> Result<(), String> {
    let session = json!({"url": "https://chat.example.test", "token": "tokenfortheproof", "user_id": "u1", "username": "sam", "name": "Sam Rivers"}).to_string();
    let accounts = accounts(&session)?;
    if accounts.len() != 1 || accounts[0].name != "chat.example.test" {
        return Err("a saved session is not one account named by its server".to_owned());
    }
    if without(&session, &accounts[0].account).is_some() {
        return Err("signing out the only server keeps a session".to_owned());
    }
    let name_of = |id: &str| if id == "u2" { "Robin Vale".to_owned() } else { id.to_owned() };
    let none = |_: &str| None;
    let cast = Cast { me: "u1", my_handle: "sam", name_of: &name_of, api: "https://chat.example.test/api/v4", emoji: &none, avatar: &none };
    let post = Post { id: "r".into(), channel_id: "c".into(), user_id: "u2".into(), message: "ping @sam, **now**".into(), reply_count: 2, ..Post::default() };
    let message = model::message(&post, &cast, false, &mut model::Files::default());
    if message.text != "ping @sam, now" || message.sender.name != "Robin Vale" || !message.mentions_me {
        return Err(format!("a post read as {:?} from {:?}", message.text, message.sender.name));
    }
    if message.thread.as_ref().map(|thread| thread.id.as_str()) != Some("c:r") {
        return Err("a post with replies does not open a thread".to_owned());
    }
    if !same_server("https://chat.example.test", "https://chat.example.test/api/v4/files/f1") || same_server("https://chat.example.test", "https://chat.example.test.evil.test/f") {
        return Err("a file may be fetched with the session from another host".to_owned());
    }
    Ok(())
}

/// The thread a page of replies says: how many there are, when the newest came, and who
/// spoke last, newest first. A server that counts on its page and one that does not both
/// answer this from the thread itself.
fn replies_thread(account: &AccountKey, conversation: &str, root: &str, replies: &[&Post]) -> Option<ThreadSummary> {
    if replies.is_empty() {
        return None;
    }
    let mut newest: Vec<&Post> = replies.to_vec();
    newest.sort_by(|a, b| b.create_at.cmp(&a.create_at).then_with(|| b.id.cmp(&a.id)));
    let mut people: Vec<Key> = Vec::new();
    for post in &newest {
        if !people.iter().any(|person| person.id == post.user_id) {
            people.push(Key { network: Network::Mattermost, account: account.account.clone(), id: post.user_id.clone() });
        }
    }
    people.truncate(protocol::THREAD_FACES);
    Some(ThreadSummary {
        id: thread_id(conversation, root),
        replies: newest.len() as u32,
        last: newest[0].create_at.div_euclid(1000),
        participants: people,
        unread: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_says_its_own_count_when_the_page_does_not() {
        let account = AccountKey { network: Network::Mattermost, account: "a".into() };
        let post = |id: &str, user: &str, at: i64| Post {
            id: id.into(),
            user_id: user.into(),
            root_id: "r".into(),
            create_at: at,
            ..Post::default()
        };
        let p2 = post("p2", "u2", 3_000);
        let p1 = post("p1", "u1", 1_000);
        let p3 = post("p3", "u2", 2_000);
        let replies: Vec<&Post> = vec![&p2, &p1, &p3];
        let thread = replies_thread(&account, "c", "r", &replies).expect("a thread with replies");
        assert_eq!(thread.replies, 3);
        assert_eq!(thread.last, 3);
        assert_eq!(thread.participants.iter().map(|person| person.id.as_str()).collect::<Vec<_>>(), ["u2", "u1"]);
        assert!(replies_thread(&account, "c", "r", &[]).is_none());
    }

    #[test]
    fn the_account_says_what_the_adapter_does_and_nothing_it_does_not() {
        let can = capability_ceiling();
        assert!(can.edit && can.delete && can.reactions && can.threads && can.direct_threads);
        assert!(can.max_file_bytes > 0 && can.max_files > 0, "files can be sent");
        assert!(!can.reply, "a reply is a thread");
        // Not built yet: each would draw a control that does nothing.
        assert!(!can.reactors && !can.pins && !can.forward && !can.search);
    }

    #[test]
    fn a_file_is_fetched_with_the_session_only_from_under_the_servers_address() {
        let base = "https://mm.example.com";
        assert!(same_server(base, "https://mm.example.com/api/v4/files/x"));
        assert!(same_server(base, "https://mm.example.com"));
        assert!(same_server("https://mm.example.com/", "https://mm.example.com/api/v4/users/u/image?_=7"));
        // Not another host that starts the same, not one hidden behind a user part, not another scheme.
        assert!(!same_server(base, "https://mm.example.com.evil.net/api/v4/files/x"));
        assert!(!same_server(base, "https://mm.example.com@evil.net/api/v4/files/x"));
        assert!(!same_server(base, "http://mm.example.com/api/v4/files/x"));
        assert!(!same_server(base, "https://evil.net/https://mm.example.com/"));
        assert!(!same_server(base, "https://MM.example.com/api"), "a different spelling is not trusted");
        assert!(!same_server("", "https://mm.example.com/x"));
        // A server under a path keeps to it.
        assert!(same_server("https://host/chat", "https://host/chat/api/v4/files/x"));
        assert!(!same_server("https://host/chat", "https://host/chatter/x"));
        assert!(!same_server("https://host/chat", "https://host/other"));
        // Traversal, backslashes, fragments, control chars, and arbitrary queries are refused.
        assert!(!same_server("https://host/chat", "https://host/chat/../other"));
        assert!(!same_server("https://host/chat", "https://host/chat/api/v4/%2e%2e/other"));
        assert!(!same_server("https://host/chat", "https://host/chat\\..\\other"));
        assert!(!same_server("https://host/chat", "https://host/chat/api/v4/files/x#frag"));
        assert!(!same_server("https://host/chat", "https://host/chat/api/v4/files/x?evil=1"));
        assert!(!same_server("https://host/chat", "https://host/chat?_=7"));
        assert!(!same_server("https://host/chat", "https://host/chat/api/v4/files/x\r\n"));
    }

    #[test]
    fn parse_rejects_cleartext_open_url_and_unsafe_user_id() {
        let bad_http = json!({"url": "http://public.example.com", "token": "t", "user_id": "u1"}).to_string();
        assert!(parse(&bad_http).is_err(), "cleartext open-internet URL must be rejected");
        let bad_scheme = json!({"url": "chat.example.com", "token": "t", "user_id": "u1"}).to_string();
        assert!(parse(&bad_scheme).is_err(), "scheme-less URL must be rejected");
        for bad_id in ["", ".", "..", "../x", "a/b", "a?b=1", "a#b", "a\\b", "u 1"] {
            let bad = json!({"url": "https://chat.example.com", "token": "t", "user_id": bad_id}).to_string();
            assert!(parse(&bad).is_err(), "unsafe user_id {bad_id:?} must be rejected");
        }
        let ok_local = json!({"url": "http://127.0.0.1:8065", "token": "t", "user_id": "u1"}).to_string();
        assert!(parse(&ok_local).is_ok());
        assert!(safe_emoji_name("+1") && safe_emoji_name("my_emoji-1"));
        for bad_emoji in ["", "../x", "a/b", "a?b", "a#b", "a b"] {
            assert!(!safe_emoji_name(bad_emoji), "{bad_emoji:?}");
        }
    }

    #[test]
    fn http_403_maps_to_signed_out_not_infinite_retry() {
        assert!(matches!(Failure::from(Fault::Forbidden("no".into())), Failure::SignedOut(_)));
    }

    #[test]
    fn an_upload_answer_names_the_files_and_unsafe_ids_are_left_out() {
        let modern = json!({"file_infos": [{"id": "f1", "name": "a.png"}, {"id": "../bad"}, {"id": "f2"}]}).to_string();
        assert_eq!(uploaded_ids(&modern), ["f1", "f2"]);
        let old = json!([{"id": "f3"}]).to_string();
        assert_eq!(uploaded_ids(&old), ["f3"]);
        assert!(uploaded_ids("not json").is_empty());
        assert!(uploaded_ids(&json!({"file_infos": []}).to_string()).is_empty());
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn every_standard_emoji_has_a_name_not_only_those_slack_lists() {
        // In both tables, and the same.
        assert_eq!(standard_name("\u{1F389}").as_deref(), Some("tada"));
        // With or without the variation selector a keyboard may add.
        assert_eq!(standard_name("\u{2764}\u{fe0f}"), standard_name("\u{2764}"));
        // One the full list has and Slack's does not: a beetle, Emoji 13.
        assert!(super::super::slack::emoji::name("\u{1FAB2}").is_none());
        assert_eq!(standard_name("\u{1FAB2}").as_deref(), Some("beetle"));
        // The whole set is there, and a name is a word, never empty or spaced.
        assert!(names::NAMES.len() > 1_850);
        assert!(names::NAMES.iter().all(|(glyph, name)| !glyph.is_empty() && !name.is_empty() && !name.contains(' ')));
        assert_eq!(standard_name("not an emoji"), None);
    }
}
