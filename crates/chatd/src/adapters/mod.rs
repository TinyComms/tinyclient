//! One adapter per account. Each speaks its network's own protocol and nothing else.
//!
//! This file is the whole surface between an adapter and the rest of chatd:
//!
//! - [`Command`] is everything chatd asks of an adapter. An adapter serves the ones it can and
//!   hands the rest to [`Command::unsupported`], so a new command never breaks an adapter.
//! - [`Context`] is everything an adapter tells chatd. Each call writes the store and announces
//!   the right change; an adapter never touches the store's tables or the change list itself.
//! - An adapter's module exports `start`, `accounts` and `without` (see the functions of those
//!   names at the bottom), and reads its addresses through [`net::address`] so a test can point
//!   it at a local fake.
//!
//! Adapters hold bounded state: trees, people and messages go to the store as they arrive.
//!
//! Nothing here acts for the user unasked. A friend request is answered, a presence set, a
//! message edited, deleted or reacted to only by the command the shell's request became.

pub(crate) mod discord;
pub mod parity;

/// `TINYCLIENT_PROVE=discord-nitro-length`. Nitro's 4,000-character limit, shared by every send path.
pub fn prove_discord_nitro_length() -> Result<(), String> {
    discord::prove_nitro_length()
}

/// `TINYCLIENT_PROVE=discord-voice-bitrate`. A voice channel is encoded at its own bitrate.
pub fn prove_discord_voice_bitrate() -> Result<(), String> {
    discord::prove_voice_bitrate()
}

/// `TINYCLIENT_PROVE=discord-group-members`. A group DM's list is its other people plus us.
pub fn prove_discord_group_dm() -> Result<(), String> {
    discord::prove_group_dm()
}

/// `TINYCLIENT_PROVE=discord-mark-unread`. A deliberate unread ack is manual, and an older
/// ack only moves the marker when it says so.
pub fn prove_discord_mark_unread() -> Result<(), String> {
    discord::prove_mark_unread()
}

/// `TINYCLIENT_PROVE=discord-forward-report`. A forward is a type-1 reference, and a report
/// uses one captured message-menu path.
pub fn prove_discord_forward_report() -> Result<(), String> {
    discord::prove_forward_report()
}

/// `TINYCLIENT_PROVE=discord-voice-move`. A move to another voice channel in the same server is followed.
pub fn prove_discord_voice_move() -> Result<(), String> {
    discord::prove_voice_move()
}

/// `TINYCLIENT_PROVE=discord-wave17b`. Stages, activities, and the soundboard are in this build.
pub fn prove_discord_wave17b() -> Result<(), String> {
    discord::prove_wave17b()
}

/// `TINYCLIENT_PROVE=discord-wave15-share`. A preview is a jpeg, a named viewer is kept, and
/// the identity post is the public key.
pub fn prove_discord_wave15_share() -> Result<(), String> {
    discord::prove_wave15_share()
}

/// `TINYCLIENT_PROVE=discord-wave15a3`. Multi-stream Go Live watch map keeps multiple streams
/// concurrently and unwatching one preserves the others.
pub fn prove_discord_wave15a3() -> Result<(), String> {
    discord::prove_wave15a3()
}
mod recovery;
pub mod net;
mod script;
pub mod messages;
pub mod signal;
pub(crate) mod slack;
pub(crate) mod teams;
pub mod telegram;
pub mod mattermost;
pub mod tiny;
pub mod tiny_bots;

use crate::hub::{lock, now, Hub};
use crate::session;
use crate::store::{
    ConversationRow, Filing, FolderRow, PersonDetails, PersonRow, PostCard, PreviewLine, SpaceRow, Stored,
    KEEP_MESSAGES,
};
use protocol::{
    AccountKey, Activity, CallFailure, CallState, Capabilities, CatalogItem, CatalogKind, Change,
    Contact, Group, Key, Link, MediaFile, MemberSection, Message, MessageHit, Network, Notify,
    Occupant, Occupants, Outgoing, Participant, Person, Presence, Reaction, RelateAction, Relation,
    SendState, SharedItem, SharedKind, Compose, TranslatedMessage, Typist, VoiceJoin, Warning, Watching,
};
use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Why an adapter did not do what a command asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// This adapter does not do this (yet).
    Unsupported,
    /// The network said no, in words the user can read: "Slow mode: 8 s".
    Refused(String),
}

/// Where the answer to a command goes. Send exactly one.
pub type Reply<T> = Sender<Result<T, Refusal>>;

/// How to fetch a file: the address to ask now, and the headers the session adds.
#[derive(Debug, Clone)]
pub struct Download {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// The file is a sealed (end-to-end encrypted) blob: what opens it. The cache opens it after
    /// the download and keeps only the opened file.
    pub sealed: Option<SealedFile>,
}

/// How to open a sealed attachment (`e2ee::attachment`), from the message that named it. Not
/// `Debug`: it holds the file's key.
#[derive(Clone)]
pub struct SealedFile {
    pub key: [u8; 32],
    /// SHA-256 of the sealed blob, checked before anything is decrypted.
    pub sha256: [u8; 32],
    /// The plaintext's length, as the message says.
    pub plain_len: u64,
    /// The first chunk's associated data besides its header.
    pub context: Vec<u8>,
    /// What the sender says it is. Checked against the opened bytes, never trusted.
    pub mime: String,
    pub name: String,
}

impl std::fmt::Debug for SealedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealedFile").field("plain_len", &self.plain_len).finish_non_exhaustive()
    }
}

/// What the search's ask names: a Space's own search, one conversation's, the whole account,
/// or one account's direct messages (`Home`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchScope {
    Space(String),
    Conversation(String),
    Account,
    /// Every direct message on this account. Not a search of every server.
    Home,
}

/// One page of recent calls across all chats on an account (`Command::CallHistory`).
#[derive(Debug, Clone, Default)]
pub struct CallHistoryPage {
    pub entries: Vec<protocol::CallLogEntry>,
    pub next: Option<String>,
    pub more: bool,
}

/// One window of a member list.
#[derive(Debug, Clone)]
pub struct Members {
    pub pending: bool,
    pub sections: Vec<MemberSection>,
    pub members: Vec<Person>,
}

/// What a person's card shows beyond their row, as the network tells it.
#[derive(Debug, Clone, Default)]
pub struct About {
    pub bio: String,
    /// Titles of the Spaces we share.
    pub mutual_spaces: Vec<String>,
    /// Structured mutual spaces (key, name, nickname) for clickable navigation.
    pub mutual_space_items: Vec<protocol::MutualSpace>,
    /// Mutual friends (capped).
    pub mutual_people: Vec<Person>,
    /// As the network names it: `Europe/Lisbon`.
    pub time_zone: String,
    /// Seconds east of UTC now.
    pub utc_offset: Option<i32>,
    /// Whatever else the network says of them, label and value, in its own order: Phone,
    /// Username, Email, Title, Pronouns. At most twelve are kept.
    pub fields: Vec<(String, String)>,
    /// Unix seconds they joined the network.
    pub since: Option<i64>,
    pub mutual_friends: u32,
    /// Their banner's colour, `0xRRGGBB`, and its picture as a registered file.
    pub accent: Option<u32>,
    pub banner: Option<protocol::MediaFile>,
    // Typed. Fill these rather than `fields`: chatd moves a `fields` line labelled Pronouns,
    // Title, Department, Email, Phone or Roles into its place, and keeps the rest as leftovers.
    /// Their nickname in the Space asked about (`Command::ProfileIn`).
    pub nickname: String,
    pub pronouns: String,
    pub title: String,
    pub department: String,
    pub office: String,
    pub manager: Option<protocol::ProfilePerson>,
    pub reports: Vec<protocol::ProfilePerson>,
    /// Role names in that Space, colours left out.
    pub roles: Vec<String>,
    /// Role ids in that Space. The card uses these to give or take roles; names stay in `roles`.
    pub role_ids: Vec<String>,
    /// Email and phone; chatd masks phone numbers.
    pub contacts: Vec<Contact>,
    /// Mutual Spaces in all, when more than `mutual_spaces` lists.
    pub mutual_total: u32,
    /// Unix seconds: joined that Space, became friends, last seen.
    pub joined: Option<i64>,
    pub friends_since: Option<i64>,
    pub last_seen: Option<i64>,
    pub status_until: Option<i64>,
    /// Out of office, in the network's words, and until when.
    pub away: String,
    pub away_until: Option<i64>,
    pub note: String,
    pub warning: Option<Warning>,
    pub badges: Vec<protocol::ProfileBadge>,
    pub connections: Vec<protocol::ProfileConnection>,
    pub server_tag: String,
    /// Space-scoped avatar override (e.g. Discord server avatar), kept out of global People storage.
    pub avatar: Option<protocol::MediaFile>,
    /// True when this profile carries per-Space overrides (server avatar, banner, bio, pronouns).
    pub server_profile: bool,
}

/// What a conversation's info pane says beyond its row, as the network tells it.
#[derive(Debug, Clone, Default)]
pub struct ConversationAbout {
    pub description: String,
    pub members: Option<u32>,
    pub online: Option<u32>,
    pub created: Option<i64>,
    pub creator: String,
    pub notify: Notify,
    pub pinned: Option<u32>,
    pub external: String,
    pub link: String,
    pub disappearing: Option<u32>,
    pub bookmarks: Vec<protocol::Bookmark>,
    pub pending_requests: u32,
    pub tabs: Vec<protocol::ConversationTab>,
    /// The meeting this chat is for, when the network gave a start time.
    pub meeting: Option<protocol::MeetingEvent>,
}

/// What a Space's info says, as the network tells it.
#[derive(Debug, Clone)]
pub struct SpaceAbout {
    pub description: String,
    pub members: Option<u32>,
    pub online: Option<u32>,
    pub nickname: String,
    pub roles: Vec<String>,
    pub notify: Notify,
    pub tags: Vec<protocol::TeamTag>,
    pub link: String,
    pub domain: String,
    pub url: String,
    pub banner: Option<MediaFile>,
    pub boost_level: u8,
    pub boosts: u32,
    pub mark: Option<protocol::Mark>,
    pub system_channel_id: Option<String>,
    pub afk_channel_id: Option<String>,
    pub afk_timeout: u32,
    pub default_notify: Option<Notify>,
    pub vanity_url: Option<String>,
    pub invites_disabled: bool,
    pub can_change_nickname: bool,
    pub suppress_everyone: bool,
    pub suppress_roles: bool,
    pub highlights: bool,
    pub events: bool,
    pub mobile_push: bool,
    pub channel_overrides: Vec<protocol::SpaceChannelOverride>,
    pub privacy: Option<protocol::SpacePrivacy>,
}

impl Default for SpaceAbout {
    fn default() -> SpaceAbout {
        SpaceAbout {
            description: String::new(),
            members: None,
            online: None,
            nickname: String::new(),
            roles: Vec::new(),
            notify: Notify::default(),
            domain: String::new(),
            link: String::new(),
            url: String::new(),
            tags: Vec::new(),
            banner: None,
            boost_level: 0,
            boosts: 0,
            mark: None,
            system_channel_id: None,
            afk_channel_id: None,
            afk_timeout: 0,
            default_notify: None,
            vanity_url: None,
            invites_disabled: false,
            can_change_nickname: false,
            suppress_everyone: false,
            suppress_roles: false,
            highlights: true,
            events: true,
            mobile_push: true,
            channel_overrides: Vec::new(),
            privacy: None,
        }
    }
}

/// A page of what was shared, from the network's own search.
#[derive(Debug, Clone, Default)]
pub struct SharedPage {
    pub items: Vec<SharedItem>,
    /// The network has more below the last one.
    pub more: bool,
    /// The exact total, where the network counted.
    pub total: Option<u32>,
}

/// One page of workspace/account-wide files (`Command::AccountFiles`).
#[derive(Debug, Clone, Default)]
pub struct AccountFilesPage {
    pub items: Vec<SharedItem>,
    pub cursor: Option<String>,
    pub more: bool,
}

/// A page of a picker's catalog, and where the next one starts.
#[derive(Debug, Clone, Default)]
pub struct CatalogPage {
    pub items: Vec<CatalogItem>,
    pub cursor: Option<String>,
}

/// A page of an account's activity feed, and where the next one starts.
#[derive(Debug, Clone, Default)]
pub struct ActivityPage {
    pub items: Vec<protocol::ActivityItem>,
    pub cursor: Option<String>,
}

/// A page of public channels from `BrowseChannels`.
#[derive(Debug, Clone, Default)]
pub struct BrowsedPage {
    pub channels: Vec<protocol::BrowsedChannel>,
    pub cursor: Option<String>,
}

/// A page of people who reacted to a message (`Command::Reactors`).
#[derive(Debug, Clone, Default)]
pub struct ReactorsPage {
    pub reactors: Vec<protocol::Reactor>,
    pub more: bool,
}

/// A page of a server's audit log (`Command::AuditLog`).
#[derive(Debug, Clone, Default)]
pub struct AuditPage {
    pub entries: Vec<protocol::AuditEntry>,
    pub more: bool,
}

/// A server's AutoMod rules and safety setup (`Command::AutomodRules`).
#[derive(Debug, Clone, Default)]
pub struct AutomodPage {
    pub rules: Vec<protocol::AutomodRule>,
    pub safety: protocol::SpaceSafety,
}
/// One page of network message search results (`Command::Search`).
#[derive(Debug, Clone, Default)]
pub struct SearchPage {
    pub hits: Vec<MessageHit>,
    pub cursor: Option<String>,
    pub total: Option<u32>,
}

impl From<Vec<MessageHit>> for SearchPage {
    fn from(hits: Vec<MessageHit>) -> Self {
        Self { hits, cursor: None, total: None }
    }
}

/// A picture on the call the user is in. Discord is the network that acts on it.
pub enum Picture {
    /// Our camera, on or off.
    Camera(bool),
    /// Our screen, on or off. `preview` sends Discord a small picture outside the encrypted stream.
    Share { on: bool, preview: bool },
    /// Whose share to watch. `None` stops watching all shares.
    Watch(Option<String>),
    /// Full multi-stream watch list: Discord opens/closes individual Go Live watch legs to match
    /// the `PictureKind::Share` entries while keeping every other watched stream open.
    WatchList(Vec<protocol::WatchSource>),
}

/// One page of a forum's posts, in the network's order. `None` from [`Command::OpenForum`] means
/// the cache still answers an unfiltered first page.
pub struct ForumPosts {
    pub ids: Vec<String>,
    pub total: u32,
}
/// A Telegram link opened inside the app. `None` when the chat is not one this account can show.
#[derive(Debug, Clone)]
pub struct OpenedLink {
    pub conversation_id: String,
    pub message_id: Option<String>,
    pub title: String,
}

/// What chatd asks of an adapter. Ids are the network's own; the account is the adapter's.
pub enum Command {
    /// Fetch the recent history of a conversation the user opened, and correct what is cached
    /// (edits and deletes made while offline).
    Backfill(String),
    /// The same fetch for a conversation nobody is waiting on. Runs after everything else.
    Warm(String),
    /// The user scrolled past the oldest cached message: fetch the page before it.
    History { conversation_id: String, before: String },
    /// The user is reading forward from `after` through history that is not the newest page:
    /// fetch the page after it if the cache has a gap there. Sent for every such page, so check
    /// what is stored first (`Context::stored_ids`) and ask the network only for what is missing.
    HistoryAfter { conversation_id: String, after: String },
    /// The user jumped to a message (a reply's original, a search hit, a link): fetch the page
    /// around it. Sent when the cache does not hold the message or runs out on either side.
    HistoryAround { conversation_id: String, around: String },
    /// The user opened a Space: bring its tree up to date if the network needs asking.
    OpenSpace(String),
    /// The user collapsed or expanded a Space group (Discord category sync).
    Collapse { space_id: String, group_id: String, collapsed: bool },
    /// Tell the network the conversation has been read up to this message.
    MarkRead { conversation_id: String, message_id: String },
    /// Tell the network the marker moved back. `message_id` is the last message that still
    /// counts as read (possibly empty). `mentions` is how many unread messages name the user.
    MarkUnread { conversation_id: String, message_id: String, mentions: u32 },
    /// Tell the network the user played/viewed a voice message or story (`Viewed` receipt on Signal).
    Viewed { conversation_id: String, message_id: String },
    /// Tell Discord several conversations are read, in one request. Other networks ignore it.
    AckBulk { reads: Vec<(String, String)> },
    /// Send, with `client_id` as the network's nonce. Always answer through [`Context::sent`].
    Send {
        conversation_id: String,
        client_id: String,
        text: String,
        reply_to: Option<String>,
    },
    /// The same with files or options (`Outgoing`): stream each file from its path in parts,
    /// never the whole file in memory, telling [`Context::upload`] as it goes. Always answer
    /// through [`Context::sent`]; a failure names the file.
    SendWith {
        conversation_id: String,
        client_id: String,
        text: String,
        reply_to: Option<String>,
        with: Box<Outgoing>,
    },
    /// Stop uploading a `SendWith` and answer it through [`Context::sent`] as failed
    /// ("Cancelled"). Nothing, if it already went.
    CancelSend { conversation_id: String, client_id: String },
    /// Add (`on`) or take back our reaction. `emoji` is the emoji itself, or the id of a custom
    /// emoji's registered file. The store already shows it; answer `Err` and it is taken back.
    /// The network's own event for it is reported as usual and counts once.
    React {
        conversation_id: String,
        message_id: String,
        emoji: String,
        on: bool,
        burst: bool,
        reply: Reply<()>,
    },
    /// What reactions a conversation takes from this account, from what the network says of
    /// it: the chat's own set, our permissions and plan. One request at most, because the user
    /// opened it; chatd keeps the answer five minutes. `Unsupported` leaves every reaction to the
    /// network to judge.
    ReactionRules { conversation_id: String, reply: Reply<protocol::ReactionRules> },
    /// Current Telegram Stars balance (`payments.getStarsStatus`).
    StarsBalance { reply: Reply<(i64, i32)> },
    /// Send a confirmed paid Star reaction (`messages.sendPaidReaction`).
    SendPaidReaction {
        conversation_id: String,
        message_id: String,
        count: u32,
        anonymous: bool,
        reply: Reply<()>,
    },
    /// Toggle privacy of our paid Star reaction (`messages.togglePaidReactionPrivacy`).
    TogglePaidReactionPrivacy {
        conversation_id: String,
        message_id: String,
        anonymous: bool,
        reply: Reply<()>,
    },
    /// Change the account's default quick reaction (`messages.setDefaultReaction`).
    SetDefaultReaction {
        emoji: String,
        reply: Reply<()>,
    },
    /// Per-conversation send permissions, slow mode, timed mute, and paid-message star price.
    SendRules { conversation_id: String, reply: Reply<protocol::SendRules> },
    /// Who reacted to a message with `emoji`, paged.
    Reactors {
        conversation_id: String,
        message_id: String,
        emoji: String,
        burst: bool,
        after: Option<String>,
        limit: u32,
        reply: Reply<ReactorsPage>,
    },
    /// Moderator reaction removal: all reactions (`emoji: None`), one emoji (`user_id: None`),
    /// or one person's reaction (`emoji: Some`, `user_id: Some`).
    ClearReactions {
        conversation_id: String,
        message_id: String,
        emoji: Option<String>,
        user_id: Option<String>,
        reply: Reply<()>,
    },
    /// Replace the text of one of our messages, suppress embeds, or keep a subset of attachments.
    /// Report the edited message through [`Context::message`] before answering: nothing was
    /// changed locally. `spans` are the styled ranges of `text`; an adapter that cannot send them
    /// leaves them unused.
    Edit {
        conversation_id: String,
        message_id: String,
        text: String,
        spans: Vec<protocol::Span>,
        suppress_embeds: bool,
        keep_attachments: Option<Vec<String>>,
        reply: Reply<()>,
    },
    /// Replace the media (photo/file) on one of our messages, optionally updating its caption.
    /// Report the edited message through [`Context::message`] before answering.
    EditMedia {
        conversation_id: String,
        message_id: String,
        file: protocol::OutgoingFile,
        text: String,
        spans: Vec<protocol::Span>,
        invert_media: bool,
        reply: Reply<()>,
    },
    /// Fetch the raw source text of a message for lossless editing.
    Source {
        conversation_id: String,
        message_id: String,
        reply: Reply<String>,
    },
    /// Delete a message (`Everyone` or `Me`). Report it through [`Context::deleted`] before answering.
    Delete {
        conversation_id: String,
        message_id: String,
        scope: protocol::DeleteScope,
        reply: Reply<()>,
    },
    /// Delete several messages in one conversation in one batch (`messages.deleteMessages` / `channels.deleteMessages`).
    DeleteMany {
        conversation_id: String,
        message_ids: Vec<String>,
        scope: protocol::DeleteScope,
        reply: Reply<()>,
    },
    /// Delete all messages from one participant in a supergroup/channel (`channels.deleteParticipantHistory`).
    DeleteParticipantHistory {
        conversation_id: String,
        person_id: String,
        reply: Reply<()>,
    },
    /// Report specific messages from one participant in a supergroup/channel as spam (`channels.reportSpam`).
    ReportSpamMessages {
        conversation_id: String,
        person_id: String,
        message_ids: Vec<String>,
        reply: Reply<()>,
    },
    /// Vote on a poll, retract a vote (`Some(vec![])`), or end a poll (`None`). Report the
    /// updated message through [`Context::message`] before answering.
    Vote {
        conversation_id: String,
        message_id: String,
        votes: Option<Vec<u32>>,
        reply: Reply<()>,
    },
    /// The user's draft is changing. Pace it: at most one typing signal per 8 s per
    /// conversation. `activity` is what they are doing; an adapter that only has typing ignores it.
    Typing { conversation_id: String, activity: Compose },
    /// The user followed a link out of this message (the shell is opening it). Telegram's terms
    /// want a sponsored message's follow told; nothing waits on it.
    FollowLink { conversation_id: String, message_id: String },
    /// The user started playing a voice or round video message; tell the network its contents
    /// were listened to (Telegram `readMessageContents`).
    MarkPlayed { conversation_id: String, message_id: String },
    /// A conversation's cloud draft here changed to `text` (empty clears it). The shell has
    /// already waited out the pauses between the keys, so this is one settled draft and there
    /// is nothing to answer.
    Draft { conversation_id: String, text: String },
    /// What the shell has on screen changed. Subscribe to presence, typing and member ranges for
    /// exactly this, and drop what is no longer in it.
    Watch(Arc<Watching>),
    /// Search the network's directory. Results go to [`Context::people`]; at most 25.
    SearchPeople(String),
    /// Resolve a public `@username` on click (cached on the adapter; never joins a chat).
    /// Answers `Some((conversation_id, title))` when found.
    ResolveUsername { username: String, reply: Reply<Option<(String, String)>> },
    Members {
        conversation_id: String,
        offset: u32,
        limit: u32,
        reply: Reply<Members>,
    },
    /// Add or invite people to a group or channel.
    MembersAdd {
        conversation_id: String,
        people: Vec<String>,
        share_history: Option<protocol::HistoryShare>,
        reply: Reply<()>,
    },
    /// Remove one person from a group or channel.
    MembersRemove {
        conversation_id: String,
        person: String,
        reply: Reply<()>,
    },
    /// Rename a conversation or update its topic or description.
    ConversationUpdate {
        conversation_id: String,
        title: Option<String>,
        topic: Option<String>,
        description: Option<String>,
        reply: Reply<()>,
    },
    /// Set or clear a conversation's picture from a local file path.
    ConversationPicture {
        conversation_id: String,
        path: String,
        reply: Reply<()>,
    },
    /// Kick, ban, unban, or restrict a member of a group or channel.
    ModerateMember {
        conversation_id: String,
        person: String,
        action: protocol::MemberModeration,
        reply: Reply<()>,
    },
    /// Promote or demote an admin with specific rights and optional custom title.
    SetAdmin {
        conversation_id: String,
        person: String,
        rights: protocol::AdminRights,
        reply: Reply<()>,
    },
    /// Transfer group/channel ownership using the account's 2FA password.
    TransferOwnership {
        conversation_id: String,
        person: String,
        password: String,
        reply: Reply<()>,
    },
    /// Update group/channel default send permissions, slow mode, and feature toggles.
    UpdateChatSettings {
        conversation_id: String,
        settings: protocol::ChatSettings,
        reply: Reply<()>,
    },
    /// Read recent admin log events for a supergroup or channel.
    AdminLog {
        conversation_id: String,
        limit: u32,
        reply: Reply<Vec<protocol::AdminLogEntry>>,
    },
    /// List selectable send-as peers for a conversation and the current default peer id.
    SendAsOptions {
        conversation_id: String,
        reply: Reply<(Vec<protocol::SendAs>, Option<String>)>,
    },
    /// Save the default send-as peer for a conversation.
    SetDefaultSendAs {
        conversation_id: String,
        peer: String,
        reply: Reply<()>,
    },
    /// The id of the direct conversation with a person, created if there is none.
    StartDirect { person_id: String, reply: Reply<String> },
    /// Tiny call setup can create encrypted text history without enrolling a text device.
    StartDirectCall { person_id: String, reply: Reply<String> },
    /// Start a group conversation with several people; record it and answer with its id.
    StartGroup {
        people: Vec<String>,
        title: Option<String>,
        reply: Reply<String>,
    },
    /// What a new group of these members (person ids or phone numbers) will be sent over, from
    /// the chats the adapter has read with each of them. Nothing is created.
    GroupTransport {
        members: Vec<String>,
        reply: Reply<protocol::GroupTransport>,
    },
    /// Create a channel in a Space; record it and answer with its id.
    CreateChannel {
        space_id: String,
        name: String,
        kind: protocol::ConversationKind,
        private: bool,
        group: Option<String>,
        description: Option<String>,
        username: Option<String>,
        reply: Reply<String>,
    },
    /// Create a category in a Space; record it and answer with its group header.
    CreateCategory {
        space_id: String,
        name: String,
        reply: Reply<Group>,
    },
    /// Edit a channel's or category's properties (name, topic, slow mode, NSFW, user limit, parent).
    EditChannel {
        conversation_id: String,
        name: Option<String>,
        topic: Option<String>,
        rate_limit_per_user: Option<u32>,
        nsfw: Option<bool>,
        user_limit: Option<u32>,
        parent_id: Option<Option<String>>,
        reply: Reply<()>,
    },
    /// Bulk-reorder channels/categories in a Space in one request.
    MoveChannels {
        space_id: String,
        order: Vec<protocol::ChannelPosition>,
        reply: Reply<()>,
    },
    /// Permanently delete a channel or category.
    DeleteChannel {
        conversation_id: String,
        reply: Reply<()>,
    },
    /// Read a channel's or category's permission overwrites and roles.
    ChannelPermissions {
        conversation_id: String,
        reply: Reply<protocol::ChannelPermissionsInfo>,
    },
    /// Set a role or member permission overwrite on a channel or category.
    SetOverwrite {
        conversation_id: String,
        target_id: String,
        target_kind: protocol::OverwriteTargetKind,
        allow: u64,
        deny: u64,
        reply: Reply<()>,
    },
    /// Delete a role or member permission overwrite from a channel or category.
    DeleteOverwrite {
        conversation_id: String,
        target_id: String,
        reply: Reply<()>,
    },
    /// Sync a channel's permission overwrites with its parent category.
    SyncChannelPermissions {
        conversation_id: String,
        reply: Reply<()>,
    },
    /// Read one page of a Space's audit log.
    AuditLog {
        space_id: String,
        person: Option<String>,
        action: Option<u32>,
        before: Option<String>,
        limit: u32,
        reply: Reply<AuditPage>,
    },
    /// Read a server's AutoMod rules and safety setup.
    AutomodRules {
        space_id: String,
        reply: Reply<AutomodPage>,
    },
    /// Create or replace one AutoMod rule.
    SaveAutomodRule {
        space_id: String,
        rule: protocol::AutomodRule,
        reply: Reply<protocol::AutomodRule>,
    },
    /// Delete one AutoMod rule.
    DeleteAutomodRule {
        space_id: String,
        rule_id: String,
        reply: Reply<()>,
    },
    /// Save verification, the explicit-content filter, and raid pauses.
    SaveSpaceSafety {
        space_id: String,
        safety: protocol::SpaceSafety,
        reply: Reply<()>,
    },
    /// Create a group conversation with two or more members (person ids or phone numbers) and an optional name.
    CreateGroup {
        members: Vec<String>,
        name: Option<String>,
        reply: Reply<String>,
    },
    /// Creates a Discord thread, attached to `message_id` when `Some` or standalone when `None`,
    /// records it, and answers with its id. `name` is already one line, at most 100 characters.
    StartThread {
        conversation_id: String,
        message_id: Option<String>,
        name: String,
        private: bool,
        auto_archive_minutes: Option<u32>,
        first_message: String,
        reply: Reply<String>,
    },
    /// Guidelines, tags, and posting rules of a forum or media channel, from what is already kept.
    ForumInfo {
        conversation_id: String,
        reply: Reply<protocol::ForumInfo>,
    },
    /// The id of a new post in a forum or media channel. One create, then the thread is recorded.
    ForumPost {
        conversation_id: String,
        title: String,
        text: String,
        tags: Vec<String>,
        with: Box<Outgoing>,
        reply: Reply<String>,
    },
    /// One person's card. One request to the network, and only because the user opened it.
    Profile { person_id: String, reply: Reply<About> },
    /// The same, opened from inside a Space: add the nickname, roles and join date there. An
    /// adapter that answers `Unsupported` is asked `Profile` instead.
    ProfileIn { person_id: String, space_id: String, reply: Reply<About> },
    /// A conversation's info pane: one request, because the user opened it.
    ConversationInfo { conversation_id: String, reply: Reply<ConversationAbout> },
    /// Paged activity feed (mentions, thread replies, reactions, apps) for this account.
    ActivityFeed {
        kind: Option<protocol::ActivityItemKind>,
        cursor: Option<String>,
        limit: u32,
        reply: Reply<ActivityPage>,
    },
    /// Mark one activity feed item (`Some(id)`) or all items (`None`) read.
    ActivityMarkRead {
        item_id: Option<String>,
        reply: Reply<()>,
    },
    /// Fetch recent mentions from the network (e.g. Discord `GET /users/@me/mentions`).
    Mentions {
        before: Option<String>,
        everyone: bool,
        roles: bool,
        space_id: Option<String>,
        limit: u32,
        reply: Reply<(Vec<protocol::MentionHit>, bool, Option<String>)>,
    },
    /// Dismiss a recent mention on the network (`DELETE /users/@me/mentions/{id}`).
    DismissMention {
        message_id: String,
        reply: Reply<()>,
    },
    /// Reorder a Space, move it into/out of a folder, or create a folder with another Space.
    MoveSpace {
        space_id: String,
        before: Option<String>,
        folder: Option<String>,
        into_space: Option<String>,
        reply: Reply<()>,
    },
    /// Rename or recolour a Space folder.
    SetFolder {
        folder_id: String,
        name: Option<String>,
        color: Option<Option<u32>>,
        reply: Reply<()>,
    },
    /// Members who have read a given message (`Request::ReadBy`).
    ReadBy {
        conversation_id: String,
        message_id: String,
        reply: Reply<Vec<protocol::ReadBy>>,
    },
    /// Add a bookmark to a channel.
    BookmarkAdd {
        conversation_id: String,
        title: String,
        link: String,
        emoji: String,
        reply: Reply<protocol::Bookmark>,
    },
    /// Edit an existing channel bookmark.
    BookmarkEdit {
        conversation_id: String,
        bookmark_id: String,
        title: Option<String>,
        link: Option<String>,
        emoji: Option<String>,
        reply: Reply<protocol::Bookmark>,
    },
    /// Remove a channel bookmark.
    BookmarkRemove {
        conversation_id: String,
        bookmark_id: String,
        reply: Reply<()>,
    },
    /// Browse public channels in a Space (paged, never fetched whole).
    BrowseChannels {
        space_id: String,
        query: String,
        cursor: Option<String>,
        limit: u32,
        reply: Reply<BrowsedPage>,
    },
    /// Preview an unjoined public channel (stores as `joined: false`, `read_only: true`, outside the sidebar).
    PreviewChannel {
        conversation_id: String,
        reply: Reply<()>,
    },
    /// Join a public channel (`conversations.join`).
    Join {
        conversation_id: String,
        reply: Reply<()>,
    },
    /// Paged workspace/account-wide file list (Slack `files.list` without a channel).
    AccountFiles {
        query: String,
        kind: Option<String>,
        cursor: Option<String>,
        limit: u32,
        reply: Reply<AccountFilesPage>,
    },
    /// Delete a file on the network (Slack `files.delete`).
    DeleteFile {
        file_id: String,
        reply: Reply<()>,
    },
    /// A Space's info, opened from its name.
    SpaceInfo { space_id: String, reply: Reply<SpaceAbout> },
    /// Updates a Space's notification level, switches, or resets one channel override.
    SetSpaceOptions {
        space_id: String,
        notify: Option<Notify>,
        suppress_everyone: Option<bool>,
        suppress_roles: Option<bool>,
        highlights: Option<bool>,
        events: Option<bool>,
        mobile_push: Option<bool>,
        reset_channel: Option<String>,
        reply: Reply<()>,
    },
    /// Preview a Space invite link or code.
    InvitePreview {
        code: String,
        event_id: Option<String>,
        reply: Reply<protocol::InvitePreview>,
    },
    /// Join a Space from an invite link or code; returns `(space_id, channel_id)`.
    InviteJoin {
        code: String,
        /// `(space_id, conversation_id, pending_approval)`.
        reply: Reply<(Option<String>, Option<String>, bool)>,
    },
    /// Lists exported invite links for a group or channel.
    ChatInvites {
        conversation_id: String,
        revoked: bool,
        reply: Reply<Vec<protocol::ChatInviteLink>>,
    },
    /// Creates a new invite link for a group or channel.
    CreateInvite {
        conversation_id: String,
        title: Option<String>,
        expire_date: Option<i64>,
        usage_limit: Option<u32>,
        request_needed: bool,
        reply: Reply<protocol::ChatInviteLink>,
    },
    /// Revokes an exported invite link.
    RevokeInvite {
        conversation_id: String,
        link: String,
        reply: Reply<protocol::ChatInviteLink>,
    },
    /// Lists pending join requests for a group or channel.
    JoinRequests {
        conversation_id: String,
        link: Option<String>,
        limit: u32,
        reply: Reply<Vec<protocol::JoinRequest>>,
    },
    /// Approves or declines one (`user_id: Some`) or all (`user_id: None`) pending join requests.
    HandleJoinRequest {
        conversation_id: String,
        user_id: Option<String>,
        approved: bool,
        link: Option<String>,
        reply: Reply<()>,
    },
    /// Preview a scheduled event by guild/space id and event id.
    EventPreview {
        space_id: String,
        event_id: String,
        reply: Reply<protocol::ScheduledEvent>,
    },
    /// Mark or unmark ourselves as interested in a scheduled event.
    EventLinkInterest {
        space_id: String,
        event_id: String,
        interested: bool,
        reply: Reply<()>,
    },
    /// Moderate a member in a Space (kick, ban, timeout, untimeout, nickname).
    Moderate {
        space_id: String,
        person_id: String,
        action: protocol::ModerateAction,
        reason: String,
        reply: Reply<()>,
    },
    /// Lift a member ban in a Space.
    Unban {
        space_id: String,
        person_id: String,
        reason: String,
        reply: Reply<()>,
    },
    /// Create an invite link for a channel (`conversation_id`), Space (`space_id`), or friend invite (both `None`).
    CreateInviteLink {
        conversation_id: Option<String>,
        space_id: Option<String>,
        max_age: u32,
        max_uses: u32,
        temporary: bool,
        reply: Reply<String>,
    },
    /// Create a new Space; returns `(space_id, landing_channel_id)`.
    CreateSpace {
        name: String,
        icon: Option<String>,
        template: Option<String>,
        reply: Reply<(String, Option<String>)>,
    },
    /// Lists scheduled and active events for a Space.
    Events {
        space_id: String,
        reply: Reply<Vec<protocol::SpaceEvent>>,
    },
    /// Marks or unmarks the signed-in user as interested in a scheduled event.
    EventInterest {
        space_id: String,
        event_id: String,
        on: bool,
        reply: Reply<()>,
    },
    /// Edit a Space's overview settings (`PATCH /guilds/{id}`).
    EditSpace {
        space_id: String,
        edit: protocol::SpaceEdit,
        reply: Reply<()>,
    },
    /// Delete an owned Space (`POST /guilds/{id}/delete`).
    DeleteSpace {
        space_id: String,
        mfa_code: Option<String>,
        reply: Reply<()>,
    },
    /// Transfer ownership of an owned Space (`PATCH /guilds/{id}`).
    TransferSpace {
        space_id: String,
        new_owner_id: String,
        mfa_code: Option<String>,
        reply: Reply<()>,
    },
    /// Create a scheduled event in a Space.
    CreateEvent {
        space_id: String,
        event: protocol::SpaceEventEdit,
        reply: Reply<protocol::SpaceEvent>,
    },
    /// Edit a scheduled event in a Space.
    EditEvent {
        space_id: String,
        event_id: String,
        event: protocol::SpaceEventEdit,
        reply: Reply<protocol::SpaceEvent>,
    },
    /// Delete / cancel a scheduled event in a Space.
    DeleteEvent {
        space_id: String,
        event_id: String,
        reply: Reply<()>,
    },
    /// List active invite links for a Space; returns `(invites, paused)`.
    SpaceInvites {
        space_id: String,
        reply: Reply<(Vec<protocol::SpaceInvite>, bool)>,
    },
    /// Revoke one invite link in a Space.
    RevokeSpaceInvite {
        space_id: String,
        code: String,
        reply: Reply<()>,
    },
    /// Pause or resume invites for a Space (`INVITES_DISABLED`).
    SetInvitesPaused {
        space_id: String,
        paused: bool,
        reply: Reply<()>,
    },
    /// A Space's roles, from what the adapter already knows.
    Roles {
        space_id: String,
        reply: Reply<Vec<protocol::SpaceRole>>,
    },
    /// Create a role.
    CreateRole {
        space_id: String,
        edit: protocol::RoleEdit,
        reply: Reply<protocol::SpaceRole>,
    },
    /// Edit a role.
    EditRole {
        space_id: String,
        role_id: String,
        edit: protocol::RoleEdit,
        reply: Reply<protocol::SpaceRole>,
    },
    /// Reorder roles.
    MoveRoles {
        space_id: String,
        roles: Vec<protocol::RoleMove>,
        reply: Reply<()>,
    },
    /// Delete a role.
    DeleteRole {
        space_id: String,
        role_id: String,
        reply: Reply<()>,
    },
    /// Give or take a member's roles.
    SetMemberRoles {
        space_id: String,
        person_id: String,
        roles: Vec<String>,
        reply: Reply<()>,
    },
    /// Discord's public-server listing or search.
    Discover {
        query: String,
        category: u32,
        offset: u32,
        limit: u32,
        reply: Reply<(Vec<protocol::DiscoveredGuild>, u32)>,
    },
    /// Join one server from that listing by its id. Returns `(space_id, channel_id)`.
    JoinDiscovered {
        guild_id: String,
        reply: Reply<(Option<String>, Option<String>)>,
    },
    /// A server's rules form and onboarding questions.
    SpaceGate {
        space_id: String,
        reply: Reply<protocol::SpaceGate>,
    },
    /// Accept that server's rules. Answers follow the form fields, in order.
    AcceptRules {
        space_id: String,
        answers: Vec<String>,
        reply: Reply<protocol::SpaceGate>,
    },
    /// Finish that server's onboarding with option ids from its questions.
    SubmitOnboarding {
        space_id: String,
        options: Vec<String>,
        reply: Reply<()>,
    },
    /// Set the network's notification setting. `until` is when a mute ends, as Unix seconds.
    /// Absent means muted until it is turned off, or not muted. An adapter with no timed mute
    /// ignores it. Report the new mute through [`Context::muted`] before answering.
    SetMute {
        conversation_id: String,
        notify: Notify,
        until: Option<i64>,
        reply: Reply<()>,
    },
    /// Set the network's notification setting for a whole Space, or one category inside it.
    SetSpaceNotify {
        space_id: String,
        notify: Notify,
        until: Option<i64>,
        category: Option<String>,
        reply: Reply<()>,
    },
    /// Set or clear a conversation's disappearing-messages timer (`seconds == 0` turns it off).
    /// Report the new timer through [`Context::disappearing`] before answering.
    SetDisappearing {
        conversation_id: String,
        seconds: u32,
        reply: Reply<()>,
    },
    /// Read the account's default disappearing-messages timer for new chats (seconds, 0 = off).
    GetDefaultDisappearing {
        reply: Reply<u32>,
    },
    /// Set the account's default disappearing-messages timer for new chats (seconds, 0 = off).
    SetDefaultDisappearing {
        seconds: u32,
        reply: Reply<()>,
    },
    /// Create or edit a chat folder on the network (Telegram `messages.updateDialogFilter`).
    FolderSave {
        folder: protocol::FolderSpec,
        reply: Reply<protocol::Folder>,
    },
    /// Delete a chat folder on the network.
    FolderDelete {
        folder_id: String,
        reply: Reply<()>,
    },
    /// Reorder chat folders on the network.
    FoldersReorder {
        order: Vec<String>,
        reply: Reply<()>,
    },
    /// Fetch additional or searched topics for a forum (Telegram `messages.getForumTopics`).
    /// Answers with the network's total topic count for the query/forum.
    LoadTopics {
        conversation_id: String,
        query: Option<String>,
        offset: u32,
        limit: u32,
        reply: Reply<u32>,
    },
    /// Create a topic in a forum; answers with the new topic's conversation id.
    TopicCreate {
        conversation_id: String,
        title: String,
        icon_color: Option<i32>,
        icon_emoji_id: Option<String>,
        reply: Reply<String>,
    },
    /// Edit a forum topic (rename, icon, close/reopen, hide, pin/unpin).
    TopicUpdate {
        conversation_id: String,
        title: Option<String>,
        icon_emoji_id: Option<String>,
        closed: Option<bool>,
        hidden: Option<bool>,
        pinned: Option<bool>,
        reply: Reply<()>,
    },
    /// Delete a forum topic and its history.
    TopicDelete {
        conversation_id: String,
        reply: Reply<()>,
    },
    /// Fetch default forum topic icons.
    TopicIcons {
        reply: Reply<CatalogPage>,
    },
    /// The message effects the account can send.
    MessageEffects {
        reply: Reply<CatalogPage>,
    },
    /// Rates a finished call on Telegram (`phone.setCallRating`).
    CallRate {
        call_id: String,
        rating: u8,
        reasons: Vec<String>,
        comment: String,
        user_initiative: bool,
        reply: Reply<()>,
    },
    /// Fetch network-suggested chat folders.
    SuggestedFolders {
        reply: Reply<Vec<protocol::SuggestedFolder>>,
    },
    /// Star or unstar a conversation on the network. Report the flag through [`Context::starred`]
    /// before answering, and only after the network has it. Answer `Err` to leave the local flag
    /// as it was. Networks that do not serve this never receive it: their star stays local.
    Star { conversation_id: String, starred: bool, reply: Reply<()> },
    /// File a conversation on the network: pin/unpin, archive/unarchive, or add/remove a folder.
    /// Report the new filing through [`Context::filing`] before answering.
    File {
        conversation_id: String,
        pinned: Option<bool>,
        archived: Option<bool>,
        folder_add: Option<String>,
        folder_remove: Option<String>,
        reply: Reply<()>,
    },
    /// Reorders pinned conversations in the main list (`None`), archive (`Some("1")`), or a folder.
    ReorderPinned {
        folder: Option<String>,
        conversation_ids: Vec<String>,
        reply: Reply<()>,
    },
    /// Star or unstar one message on the network (Google Messages, Slack Later).
    StarMessage {
        conversation_id: String,
        message_id: String,
        starred: bool,
        reply: Reply<()>,
    },
    /// Saved / starred messages across the account (or one conversation when set), newest first.
    StarredMessages {
        conversation_id: Option<String>,
        limit: u32,
        reply: Reply<Vec<Message>>,
    },
    /// Set or cancel a network reminder on one message (Slack `reminders.add` / `reminders.delete`).
    Remind {
        conversation_id: String,
        message_id: String,
        remind_at: Option<i64>,
        reply: Reply<()>,
    },
    /// Lists pending scheduled messages for one conversation (Slack `chat.scheduledMessages.list`).
    ScheduledList {
        conversation_id: String,
        reply: Reply<Vec<protocol::ScheduledMessage>>,
    },
    /// Cancels a pending scheduled message (Slack `chat.deleteScheduledMessage` / Telegram `messages.deleteScheduledMessages`).
    CancelScheduled {
        conversation_id: String,
        scheduled_id: String,
        reply: Reply<()>,
    },
    /// Sends a pending scheduled message immediately (Telegram `messages.sendScheduledMessages`).
    SendScheduledNow {
        conversation_id: String,
        scheduled_id: String,
        reply: Reply<()>,
    },
    /// Edits/reschedules a pending scheduled message (Slack delete + `chat.scheduleMessage`).
    Reschedule {
        conversation_id: String,
        scheduled_id: String,
        text: Option<String>,
        post_at: i64,
        reply: Reply<protocol::ScheduledMessage>,
    },
    /// Follow (`on: true`) or unfollow (`on: false`) a thread (Slack `subscriptions.thread.add` / `remove`, Discord thread-members/@me).
    FollowThread {
        conversation_id: String,
        on: bool,
        reply: Reply<()>,
    },
    /// Lists active or archived threads of one channel (Discord).
    ChannelThreads {
        conversation_id: String,
        archived: bool,
        query: String,
        cursor: Option<String>,
        reply: Reply<ChannelThreadsPage>,
    },
    /// Rename, archive/reopen, lock/unlock, or update auto-archive/slowmode on a thread (Discord).
    ThreadUpdate {
        conversation_id: String,
        name: Option<String>,
        archived: Option<bool>,
        locked: Option<bool>,
        auto_archive_minutes: Option<u32>,
        slowmode_seconds: Option<u32>,
        reply: Reply<()>,
    },
    /// Delete a thread channel (Discord `DELETE /channels/{thread}`).
    DeleteThread {
        conversation_id: String,
        reply: Reply<()>,
    },
    /// Follow (`on: true`) or unfollow (`on: false`) a channel or category (Discord opt-in bit 12).
    FollowChannel {
        conversation_id: String,
        on: bool,
        reply: Reply<()>,
    },
    /// Toggle Space channel-list view settings (Discord Show All Channels / Hide Muted Channels).
    SetSpaceView {
        space_id: String,
        show_all: Option<bool>,
        hide_muted: Option<bool>,
        reply: Reply<()>,
    },
    /// Accept or decline/ignore a message request (Discord).
    AnswerMessageRequest { conversation_id: String, accept: bool, reply: Reply<()> },
    /// Leave a group conversation. Report it gone through [`Context::conversation_gone`].
    Leave { conversation_id: String, silent: bool, reply: Reply<()> },
    /// Transfer group conversation ownership to another member (`person` id).
    TransferOwner { conversation_id: String, person: String, reply: Reply<()> },
    /// Leave a Space (e.g. Discord server `DELETE /users/@me/guilds/{id}`).
    LeaveSpace { space_id: String, reply: Reply<()> },
    /// Read a Space's webhooks, followed channels, and installed bots/integrations.
    SpaceIntegrations { space_id: String, reply: Reply<protocol::SpaceIntegrations> },
    /// Create an incoming webhook in a channel.
    CreateWebhook { conversation_id: String, name: String, reply: Reply<protocol::SpaceWebhook> },
    /// Rename or move an existing webhook in a Space.
    EditWebhook {
        space_id: String,
        webhook_id: String,
        name: Option<String>,
        channel_id: Option<String>,
        reply: Reply<protocol::SpaceWebhook>,
    },
    /// Delete a webhook or unfollow a followed channel in a Space.
    DeleteWebhook { space_id: String, webhook_id: String, reply: Reply<()> },
    /// Remove an installed bot or integration from a Space.
    RemoveIntegration { space_id: String, integration_id: String, reply: Reply<()> },
    /// Read a Space's custom emoji, stickers, slot limits, and roles.
    SpaceExpressions { space_id: String, reply: Reply<protocol::SpaceExpressions> },
    /// Upload a new custom emoji to a Space.
    CreateEmoji { space_id: String, name: String, path: String, reply: Reply<protocol::SpaceEmoji> },
    /// Rename or edit role restrictions on an existing custom emoji.
    EditEmoji {
        space_id: String,
        emoji_id: String,
        name: Option<String>,
        roles: Option<Vec<String>>,
        reply: Reply<protocol::SpaceEmoji>,
    },
    /// Delete a custom emoji from a Space.
    DeleteEmoji { space_id: String, emoji_id: String, reply: Reply<()> },
    /// Upload, rename or delete one of a Space's soundboard sounds.
    ChangeSound { space_id: String, change: protocol::SoundChange, reply: Reply<()> },
    /// Upload a new custom sticker to a Space.
    CreateSticker {
        space_id: String,
        name: String,
        tags: String,
        description: String,
        path: String,
        reply: Reply<protocol::SpaceSticker>,
    },
    /// Rename or edit tags/description on an existing custom sticker.
    EditSticker {
        space_id: String,
        sticker_id: String,
        name: Option<String>,
        tags: Option<String>,
        description: Option<String>,
        reply: Reply<protocol::SpaceSticker>,
    },
    /// Delete a custom sticker from a Space.
    DeleteSticker { space_id: String, sticker_id: String, reply: Reply<()> },
    /// Close a direct conversation as the network's own × does. Report it through
    /// [`Context::filing`] (hidden) or [`Context::conversation_gone`].
    CloseDirect { conversation_id: String, reply: Reply<()> },
    ClearHistory { conversation_id: String, delete_chat: bool, revoke: bool, reply: Reply<()> },
    /// The messages pinned in a conversation, newest first, at most 50.
    Pinned { conversation_id: String, reply: Reply<Vec<Message>> },
    /// Pins or unpins a message on the network.
    Pin {
        conversation_id: String,
        message_id: String,
        pinned: bool,
        notify: bool,
        me_only: bool,
        reply: Reply<()>,
    },
    /// Unpins every message of a conversation on the network.
    UnpinAll { conversation_id: String, reply: Reply<()> },
    /// Executes an interactive control on a message (Slack `blocks.actions`, Telegram giveaways / games / callbacks).
    MessageAction {
        conversation_id: String,
        message_id: String,
        block_id: String,
        action_id: String,
        element_type: String,
        value: String,
        values: Vec<String>,
        reply: Reply<Option<protocol::ActionResult>>,
    },
    /// Presses an inline callback button under a bot message (Telegram `messages.getBotCallbackAnswer`).
    PressButton {
        conversation_id: String,
        message_id: String,
        data: String,
        reply: Reply<protocol::ButtonAnswer>,
    },
    /// Reads account-wide notification defaults and per-chat exceptions.
    GetNotifyDefaults {
        reply: Reply<protocol::NotifyDefaults>,
    },
    /// Updates an account-wide notification default for private chats, groups, or channels.
    SetNotifyDefault {
        scope: protocol::NotifyDefaultScope,
        muted: bool,
        reply: Reply<protocol::NotifyDefaults>,
    },
    /// Resets all account-wide notification defaults and exceptions.
    ResetNotifyDefaults {
        reply: Reply<protocol::NotifyDefaults>,
    },
    /// Lists Saved Messages grouped by source peer plus reaction tags (Telegram).
    SavedDialogs {
        reply: Reply<(Vec<protocol::SavedDialog>, Vec<protocol::SavedTag>)>,
    },
    /// Fetches Saved Messages filtered by source peer and/or reaction tag (Telegram).
    SavedHistory {
        peer_id: Option<String>,
        tag: Option<String>,
        limit: u32,
        reply: Reply<Vec<protocol::Message>>,
    },
    /// Lists active signed-in devices/sessions for this account.
    ActiveSessions {
        reply: Reply<Vec<protocol::ActiveSession>>,
    },
    /// Terminates another active session by id.
    EndSession {
        session_id: String,
        reply: Reply<()>,
    },
    EndOtherDiscordSessions { reply: Reply<()> },
    DiscordAccountEntries { list: protocol::DiscordAccountList, reply: Reply<Vec<protocol::DiscordAccountEntry>> },
    RemoveDiscordAccountEntry { target: protocol::DiscordAccountEntryId, reply: Reply<()> },
    /// Fetches unread mention or reaction message IDs in a conversation.
    UnreadItems {
        conversation_id: String,
        kind: protocol::UnreadItemKind,
        limit: u32,
        reply: Reply<Vec<String>>,
    },
    /// Marks unread mentions or reactions read in a conversation.
    MarkUnreadItemsRead {
        conversation_id: String,
        kind: protocol::UnreadItemKind,
        message_ids: Vec<String>,
        reply: Reply<()>,
    },
    /// Forwards one or more messages to target conversations on the same account.
    /// Answers with `(target_conversation_id, Ok(()) | Err(reason))` per target.
    Forward {
        from_conversation_id: String,
        message_ids: Vec<String>,
        to_conversation_ids: Vec<String>,
        note: String,
        reply: Reply<Vec<(String, Result<(), String>)>>,
    },
    /// Save or remove a GIF in the user's saved GIFs collection (`messages.saveGif`).
    SaveGif {
        id: String,
        unsave: bool,
        reply: Reply<()>,
    },
    /// Install or remove a sticker pack, or restack the installed packs.
    StickerSet {
        set: String,
        install: Option<bool>,
        order: Vec<i64>,
        reply: Reply<()>,
    },
    /// Star or unstar one sticker (`messages.faveSticker`).
    FaveSticker {
        id: String,
        unfave: bool,
        reply: Reply<()>,
    },
    /// Favourite or unfavourite an emoji or sticker on the account (Discord settings-proto/2).
    /// Frecency scores are not written.
    Favourite {
        kind: CatalogKind,
        id: String,
        on: bool,
        reply: Reply<()>,
    },
    /// Transcribe a voice or round video message on the network (`messages.transcribeAudio`).
    Transcribe {
        conversation_id: String,
        message_id: String,
        reply: Reply<protocol::Transcription>,
    },
    /// Rate a completed transcription (`messages.rateTranscribedAudio`).
    RateTranscript {
        conversation_id: String,
        message_id: String,
        transcription_id: i64,
        good: bool,
        reply: Reply<()>,
    },
    /// List active story rings (`peer_id: None`) or one peer's stories (`peer_id: Some`).
    /// Never marks any story as read.
    Stories {
        peer_id: Option<String>,
        reply: Reply<(Vec<protocol::PeerStoryRing>, Vec<protocol::Story>)>,
    },
    /// Explicitly mark a peer's stories read up to `story_id` (`stories.readStories`).
    ReadStory {
        peer_id: String,
        story_id: String,
        reply: Reply<()>,
    },
    /// React to a story (`stories.sendReaction`) or clear reaction when `emoji` is `None`.
    ReactStory {
        peer_id: String,
        story_id: String,
        emoji: Option<String>,
        reply: Reply<()>,
    },
    /// Reply privately to a story (`inputReplyToStory`). Returns `(conversation_id, message)`.
    ReplyStory {
        peer_id: String,
        story_id: String,
        client_id: String,
        text: String,
        reply: Reply<(String, protocol::Message)>,
    },
    /// Send a one-time location (`inputMediaGeoPoint`).
    SendLocation {
        conversation_id: String,
        client_id: String,
        point: protocol::GeoPoint,
        reply_to: Option<String>,
        reply: Reply<protocol::Message>,
    },
    /// Start sharing a live location (`inputMediaGeoLive`).
    StartLiveLocation {
        conversation_id: String,
        client_id: String,
        point: protocol::GeoPoint,
        period_secs: u32,
        proximity_alert_radius: Option<u32>,
        reply_to: Option<String>,
        reply: Reply<protocol::LiveLocationShare>,
    },
    /// Update coordinates of an active live location share (`messages.editMessage`).
    UpdateLiveLocation {
        conversation_id: String,
        message_id: String,
        point: protocol::GeoPoint,
        proximity_alert_radius: Option<u32>,
        reply: Reply<protocol::LiveLocationShare>,
    },
    /// Stop one active live location share (`messages.editMessage` with `stopped: true`).
    StopLiveLocation {
        conversation_id: String,
        message_id: String,
        reply: Reply<()>,
    },
    /// Stop all active live location shares on this account.
    StopAllLiveLocations {
        reply: Reply<()>,
    },
    /// List active live location shares on this account.
    ActiveLiveLocations {
        reply: Reply<Vec<protocol::LiveLocationShare>>,
    },
    /// Translate one message on demand into `to` (normalized ISO 639-1 language tag).
    /// Never called for end-to-end encrypted conversations.
    Translate {
        conversation_id: String,
        message_id: String,
        to: String,
        reply: Reply<protocol::Translation>,
    },
    /// What was shared in a conversation, from the network's own search, because the user
    /// clicked "Search all". `before` continues below an item already listed.
    SearchShared {
        conversation_id: String,
        kind: SharedKind,
        before: Option<String>,
        limit: u32,
        reply: Reply<SharedPage>,
    },
    /// Recent calls across all chats on an account, newest first.
    CallHistory {
        missed: bool,
        before: Option<String>,
        limit: u32,
        reply: Reply<CallHistoryPage>,
    },
    Voicemails { before: Option<String>, reply: Reply<(Vec<protocol::Voicemail>, Option<String>)> },
    VoicemailAudio { id: String, attachment: String, reply: Reply<MediaFile> },
    ChangeVoicemail { id: String, action: protocol::VoicemailAction, reply: Reply<()> },
    /// Delete one or more call log entries by message id (`revoke` for both sides).
    DeleteCallEntries {
        message_ids: Vec<String>,
        revoke: bool,
        reply: Reply<()>,
    },
    /// Read an account's network privacy policy for `key`.
    GetPrivacy {
        key: protocol::PrivacyKey,
        reply: Reply<protocol::PrivacyPolicy>,
    },
    /// Write an account's network privacy policy for `key`.
    SetPrivacy {
        key: protocol::PrivacyKey,
        policy: protocol::PrivacyPolicy,
        reply: Reply<protocol::PrivacyPolicy>,
    },
    /// Read an account's out-of-office / automatic replies settings.
    GetOutOfOffice {
        reply: Reply<protocol::OutOfOffice>,
    },
    /// Write an account's out-of-office / automatic replies settings.
    SetOutOfOffice {
        ooo: protocol::OutOfOffice,
        reply: Reply<protocol::OutOfOffice>,
    },
    /// List mentionable tags in a Space (e.g. Teams team tags).
    SpaceTags {
        space_id: String,
        reply: Reply<Vec<protocol::TeamTag>>,
    },
    /// Read an account's Privacy & Safety settings (Discord).
    GetNetworkPrivacy {
        reply: Reply<protocol::NetworkPrivacy>,
    },
    /// Write an account's Privacy & Safety settings (Discord).
    SetNetworkPrivacy {
        privacy: protocol::NetworkPrivacy,
        reply: Reply<protocol::NetworkPrivacy>,
    },
    /// Update a Space's per-server privacy switches (Discord).
    SetSpacePrivacy {
        space_id: String,
        privacy: protocol::SpacePrivacy,
        reply: Reply<()>,
    },
    /// Telegram auto-download presets and the local chat-kind gates.
    GetAutoDownload {
        reply: Reply<protocol::AutoDownload>,
    },
    SetAutoDownload {
        settings: protocol::AutoDownload,
        reply: Reply<protocol::AutoDownload>,
    },
    /// A channel's boost level.
    GetBoosts {
        conversation_id: String,
        reply: Reply<protocol::ChannelBoosts>,
    },
    /// Gives a free Premium boost to that channel.
    ApplyBoost {
        conversation_id: String,
        reply: Reply<protocol::ChannelBoosts>,
    },
    /// A bot's commands and menu button.
    GetBotMenu {
        conversation_id: String,
        reply: Reply<protocol::BotMenu>,
    },
    /// Starts a bot, with the deep-link payload when there is one.
    StartBot {
        conversation_id: String,
        start_param: String,
        reply: Reply<()>,
    },
    /// Shares this account's phone number with a bot.
    SharePhone {
        conversation_id: String,
        reply: Reply<()>,
    },
    /// A picker's catalog: custom emoji (of one Space when `space_id` is set), stickers, or GIFs
    /// for `query`. Register every preview through [`Context::media`]. Only on a key press:
    /// never ahead. `refresh` asks the network again instead of an adapter's kept list.
    Catalog {
        kind: CatalogKind,
        space_id: Option<String>,
        query: String,
        cursor: Option<String>,
        refresh: bool,
        reply: Reply<CatalogPage>,
    },
    /// These rows are on screen with no preview line. Fetch each one's newest message, at most
    /// one request a second, and record it ([`Context::history`] or [`Context::preview`]).
    /// Never sent to Discord, where a fetch per DM is the burst that flags accounts.
    Previews(Vec<String>),
    /// The user opened the network's home list (`Request::Home`): bring the conversations that
    /// belong to no Space up to date if the network needs asking.
    OpenHome,
    /// The user opened a Space's Threads list: fetch the network's list of followed threads
    /// once, and record them with `Filing::followed`.
    OpenThreads(String),
    /// The user opened a forum, or asked for another page of its posts. Discord answers with
    /// the page (`Some`); a cache-only network answers `None`. `offset` is the existing cursor.
    OpenForum {
        conversation_id: String,
        sort: protocol::TopicSort,
        tag: Option<String>,
        query: Option<String>,
        offset: u32,
        reply: Reply<Option<ForumPosts>>,
    },
    /// The user answered, withdrew or ended a friendship, or blocked someone. Report the new
    /// relationship through [`Context::relation`] before answering.
    Relate {
        person_id: String,
        action: RelateAction,
        reply: Reply<()>,
    },
    /// Publish (crosspost) a message in an announcement channel (Discord).
    Publish {
        conversation_id: String,
        message_id: String,
        reply: Reply<()>,
    },
    /// Follow an announcement channel into `into_channel_id` (Discord).
    Follow {
        conversation_id: String,
        into_channel_id: String,
        reply: Reply<()>,
    },
    /// Send a friend request by username (e.g. Discord `POST /users/@me/relationships`).
    AddFriend {
        username: String,
        reply: Reply<()>,
    },
    /// Report a message, person, or conversation to the network.
    Report {
        target: protocol::ReportTarget,
        reason: protocol::ReportReason,
        note: String,
        block: bool,
        reply: Reply<()>,
    },
    /// Ask the network's supported report reasons for `target`.
    ReportReasons {
        target: protocol::ReportTarget,
        reply: Reply<Vec<protocol::ReportReason>>,
    },
    /// The user set their own presence, and their status text unless it is `None` (empty clears
    /// it). The hub already shows it; answer `Err` and it is put back.
    SetPresence {
        presence: Presence,
        status: Option<String>,
        status_emoji: Option<String>,
        clear_at: Option<i64>,
        reply: Reply<()>,
    },
    /// This session's "Playing" name. Empty clears it. Not another member's text.
    SetActivity {
        name: String,
        reply: Reply<()>,
    },
    /// Edit our own profile fields on the network. `None` leaves a field unchanged.
    SetProfile {
        name: Option<String>,
        about: Option<String>,
        pronouns: Option<String>,
        accent: Option<u32>,
        banner: Option<String>,
        space_id: Option<String>,
        username: Option<String>,
        emoji: Option<String>,
        birthday: Option<String>,
        reply: Reply<()>,
    },
    /// Set (or clear, when `path` is empty) our own profile picture from a local file path.
    SetAvatar {
        path: String,
        reply: Reply<()>,
    },
    /// Set (or clear, when `None` or empty) our per-space nickname.
    SetNickname {
        space_id: String,
        nickname: Option<String>,
        reply: Reply<()>,
    },
    /// Set or clear the user's private note on a person (Discord `PUT /users/@me/notes/{id}`).
    SetNote {
        person_id: String,
        text: String,
        reply: Reply<()>,
    },
    /// Set (or clear, when `None` or empty) a private nickname for a friend.
    SetFriendNickname {
        person_id: String,
        nickname: Option<String>,
        reply: Reply<()>,
    },
    /// A registered file is wanted: answer with where and how to fetch it now.
    Download { id: String, url: String, reply: Reply<Download> },
    /// The pane's search asked the network itself: a Space's own search, or one conversation's.
    /// Answer with the hits, mapped like the cache's, or why not. `at` is when the shell
    /// asked: one queued past the shell's patience does not ask the network at all.
    Search {
        query: String,
        scope: SearchScope,
        filters: protocol::SearchFilters,
        cursor: Option<String>,
        at: Instant,
        reply: Reply<SearchPage>,
    },
    /// Jump to the message closest to `date` (Unix seconds) in a conversation; answers with the message id.
    JumpToDate {
        conversation_id: String,
        date: i64,
        reply: Reply<Option<String>>,
    },
    /// Calendar days with matching messages in a conversation (Telegram `messages.getSearchResultsCalendar`).
    SearchCalendar {
        conversation_id: String,
        kind: Option<SharedKind>,
        offset_date: i64,
        reply: Reply<Vec<protocol::SearchCalendarDay>>,
    },
    /// Search files on the network (e.g. Slack `search.files`).
    SearchFiles {
        query: String,
        scope: SearchScope,
        sort: protocol::SearchSort,
        cursor: Option<String>,
        reply: Reply<AccountFilesPage>,
    },
    /// The shell asked for these files and the media cache knows none of them, or knows them
    /// only by Telegram's name for a file it kept, since gone from disk. An adapter that fetches
    /// files over its own session (Telegram, Messages) fetches those that are its own, such as
    /// the original a picture's viewer opened, and records each as the cache would. Telegram
    /// also takes it as what is on screen: a picture a message shows goes ahead of those that
    /// are not, even one no page has named yet. Others ignore it.
    Wanted { ids: Vec<String>, retry: bool, conversation: Option<Key> },
    /// A byte range `[start, end)` of files the player asked for (`Fetch { span }`), for
    /// progressive/ranged playback without downloading the entire file first.
    WantedSpan {
        ids: Vec<String>,
        span: (u64, u64),
        conversation: Option<Key>,
    },
    /// The user stopped the download of this file (`Request::CancelDownload`). An adapter that
    /// fetches files over its own session stops at the piece on its way and keeps nothing of
    /// the file on disk; a file already on disk stays, and nothing is announced. The player's
    /// byte windows are not downloads. Others ignore it.
    CancelDownload { id: String },
    /// The link that opens this conversation's call in the official app.
    Handoff { conversation_id: String, reply: Reply<String> },
    /// A stage hand, an accepted invite, or a moderator moving someone.
    StageVoice {
        conversation_id: String,
        action: protocol::StageVoiceAction,
        person_id: Option<String>,
        reply: Reply<()>,
    },
    /// Default and guild soundboard sounds for a voice channel.
    Soundboard { conversation_id: String, reply: Reply<Vec<protocol::SoundboardSound>> },
    /// Play one soundboard sound in the joined channel.
    PlaySoundboard {
        conversation_id: String,
        sound_id: String,
        guild_id: Option<String>,
        reply: Reply<()>,
    },
    /// Today's meetings, soonest first. A calendar the account cannot read answers with what
    /// the chat list already remembered.
    Meetings { reply: Reply<Vec<protocol::MeetingEvent>> },
    MeetingTranscript { conversation_id: String, message_id: String, reply: Reply<String> },
    MeetingInvitees { conversation_id: String, reply: Reply<Vec<String>> },
    CreateMeeting { conversation_id: String, draft: protocol::MeetingDraft, reply: Reply<(protocol::MeetingEvent, bool)> },
    /// Accept, decline, or tentatively accept one meeting. `propose` is a new start.
    MeetingRsvp {
        id: String,
        response: protocol::MeetingResponse,
        propose: Option<i64>,
        reply: Reply<()>,
    },
    SetVoiceChannelStatus { conversation_id: String, status: Option<String>, reply: Reply<()> },
    PollVoters { conversation_id: String, message_id: String, choice: u32, after: Option<String>, reply: Reply<ReactorsPage> },
    DiscordVoiceSettings { conversation_id: String, reply: Reply<protocol::DiscordVoiceSettings> },
    EditDiscordVoiceChannel { conversation_id: String, edit: protocol::DiscordChannelVoice, reply: Reply<()> },
    SetDiscordCallRegion { conversation_id: String, region: String, reply: Reply<()> },
    CallModerate {
        conversation_id: String,
        person_id: String,
        server_muted: Option<bool>,
        server_deafened: Option<bool>,
        reply: Reply<()>,
    },
    CallMove { conversation_id: String, person_id: String, to: Option<String>, reply: Reply<()> },
    /// mediad is up: join or ring on the network, then report through [`Context::voice`].
    CallJoin(String),
    /// Place a 1:1 video call (`video: true` on `phone.requestCall`).
    CallJoinVideo(String),
    /// Leave, cancel or decline on the network. Also sent when the call failed here (mediad
    /// died, a deadline passed), so the network stops showing us in the channel or ringing the
    /// other side. May arrive for a call the adapter already left: then it is nothing.
    CallLeave(String),
    /// Our mute and deafen changed; the network shows them to others.
    CallAudio { muted: bool, deafened: bool },
    /// A camera, a screen share, or whose share to watch. Nothing answers: the call's own
    /// events say what the network did.
    CallPicture(Picture),
    /// A local ICE candidate gathered by `mediad` for a Signal call, to send in `IceUpdate`.
    CallIce { conversation_id: String, candidate: String },
    /// Rings everyone (`None`) or specific people (`Some`) in the current direct/group call.
    CallRing { conversation_id: String, people: Option<Vec<String>>, reply: Reply<()> },
    /// Stops ringing everyone (`None`) or specific people (`Some`) in the current direct/group call.
    CallStopRinging { conversation_id: String, people: Option<Vec<String>>, reply: Reply<()> },
    /// Adds friends to the current direct or group call, returning the resulting conversation id.
    CallAddPeople { conversation_id: String, people: Vec<String>, reply: Reply<String> },
    /// Schedules a Telegram group/channel video chat (`phone.createGroupCall` with `schedule_date`).
    GroupCallSchedule { conversation_id: String, schedule_date: i64, title: Option<String>, reply: Reply<()> },
    /// Starts a scheduled Telegram group/channel video chat now (`phone.startScheduledGroupCall`).
    GroupCallStart { conversation_id: String, reply: Reply<()> },
    /// Toggles the reminder subscription on a scheduled Telegram video chat.
    GroupCallSubscribe { conversation_id: String, subscribed: bool, reply: Reply<()> },
    /// Queries allowed `join_as` peers and remembered default for a Telegram video chat (#460).
    GroupCallJoinAs { conversation_id: String, reply: Reply<protocol::GroupCallJoinAs> },
    /// Joins or switches identity in a Telegram video chat with optional `join_as` / `invite_hash` (#460, #459).
    GroupCallJoin {
        conversation_id: String,
        join_as: Option<String>,
        invite_hash: Option<String>,
        save_default: bool,
        reply: Reply<()>,
    },
    /// Saves the default join-as peer for a chat (`phone.saveDefaultGroupCallJoinAs`) (#460).
    GroupCallSaveDefaultJoinAs { conversation_id: String, peer_id: String, reply: Reply<()> },
    /// Creates a live Telegram video chat (`phone.createGroupCall`), following migration if needed, and optionally joins (#466).
    GroupCallCreate {
        conversation_id: String,
        title: Option<String>,
        rtmp_stream: bool,
        join: bool,
        reply: Reply<String>,
    },
    /// Renames a live or scheduled Telegram video chat (`phone.editGroupCallTitle`) (#466).
    GroupCallEditTitle { conversation_id: String, title: String, reply: Reply<()> },
    /// Ends a Telegram video chat for everyone (`phone.discardGroupCall`) (#466).
    GroupCallDiscard { conversation_id: String, reply: Reply<()> },
    /// Invites selected users into a Telegram video chat (`phone.inviteToGroupCall`) (#459).
    GroupCallInvite {
        conversation_id: String,
        users: Vec<String>,
        reply: Reply<protocol::GroupCallInviteResult>,
    },
    /// Exports a listener or speaker invite link (`phone.exportGroupCallInvite`) (#459).
    GroupCallExportInvite { conversation_id: String, can_self_unmute: bool, reply: Reply<String> },
    /// Updates admin group call settings (`phone.toggleGroupCallSettings`) (#459, #464).
    GroupCallSettings {
        conversation_id: String,
        join_muted: Option<bool>,
        reset_invite_hash: bool,
        reply: Reply<()>,
    },
    /// Raises or lowers our own hand in a Telegram video chat (`phone.editGroupCallParticipant`) (#464).
    GroupCallRaiseHand { conversation_id: String, raised: bool, reply: Reply<()> },
    /// Moderates a participant in a Telegram video chat: mute, allow to speak, or remove/ban from group (#464).
    GroupCallModerate {
        conversation_id: String,
        participant_id: String,
        muted: Option<bool>,
        remove: bool,
        reply: Reply<()>,
    },
    /// Starts or stops server-side recording (`phone.toggleGroupCallRecord`, requires `manage_call`) (#463).
    GroupCallRecord {
        conversation_id: String,
        start: bool,
        video: bool,
        video_portrait: Option<bool>,
        title: Option<String>,
        reply: Reply<(bool, Option<String>)>,
    },
    /// Syncs a local participant volume/mute-for-me change to Telegram (debounced `editGroupCallParticipant`) (#468).
    GroupCallParticipantGain {
        conversation_id: String,
        participant_id: String,
        percent: u16,
        muted: bool,
    },
    /// Queries or revokes the RTMP server URL & stream key (`phone.getGroupCallStreamRtmpUrl`, requires `manage_call`) (#454).
    GroupCallRtmpUrl {
        conversation_id: String,
        revoke: bool,
        reply: Reply<protocol::GroupCallRtmpUrl>,
    },
    /// Switches the requested quality tier (0..=2) on a watched RTMP live stream (#454).
    GroupCallRtmpQuality {
        conversation_id: String,
        quality: u8,
        reply: Reply<()>,
    },
    /// Resolves a Telegram encrypted conference link (`t.me/call/<slug>`) without joining.
    ConferenceResolve { slug: String, reply: Reply<protocol::ConferenceCallInfo> },
    /// Creates an encrypted Telegram conference call (`phone.createConferenceCall`).
    ConferenceCreate { video: bool, join: bool, reply: Reply<protocol::ConferenceCallInfo> },
    /// Joins an encrypted Telegram conference call by slug, call_id, or invite msg_id.
    ConferenceJoin {
        slug: Option<String>,
        call_id: Option<String>,
        msg_id: Option<i32>,
        video: bool,
        reply: Reply<()>,
    },
    /// Removes participants from an active Telegram encrypted conference call.
    ConferenceRemove { conversation_id: String, people: Vec<String>, kick: bool, reply: Reply<()> },
    /// In-call signalling bytes from mediad for Telegram `phone.sendSignalingData` (base64).
    TelegramCallSignal { conversation_id: String, data: String },
    /// A device transfer: another device's login token (`auth.exportLoginToken` there), accepted
    /// on this account's own session (`auth.acceptLoginToken`), so the other device gets a
    /// session of its own. Answers whether the account has a two-step password, which the other
    /// device must then be given before its sign-in finishes. Telegram only.
    TelegramAcceptLoginToken { token: Vec<u8>, reply: Reply<bool> },
    /// Local speaking state changed in a Telegram group call (`speakingInGroupCallAction`).
    TelegramCallSpeaking { conversation_id: String, speaking: bool },
    /// Raises or lowers our hand in the active group call.
    CallRaiseHand { conversation_id: String, raised: bool, reply: Reply<()> },
    /// Sends a transient emoji reaction in the active group call.
    CallReact { conversation_id: String, emoji: String, reply: Reply<()> },
    /// A Tiny server's live socket: take or leave a seat in a room's call, remove someone from
    /// one, or hear that the user opened the server.
    Tiny(tiny::live::Ask),
    /// The user signed out: end the session on the network, best effort, then answer. chatd
    /// waits five seconds for the answer and forgets the account either way.
    SignOut(Reply<()>),
    /// List slash or context-menu commands usable in `conversation_id`.
    Commands {
        conversation_id: String,
        query: String,
        kind: Option<protocol::CommandKind>,
        reply: Reply<Vec<protocol::AppCommand>>,
    },
    /// Ask the network for live autocomplete choices on `focused` option.
    CommandAutocomplete {
        conversation_id: String,
        command_id: String,
        application_id: String,
        version: String,
        name: String,
        options: Vec<protocol::CommandArg>,
        focused: String,
        reply: Reply<Vec<protocol::CommandChoice>>,
    },
    /// Execute a slash command or context-menu command (`kind`, `target_id`).
    RunCommand {
        conversation_id: String,
        command_id: String,
        application_id: String,
        version: String,
        kind: protocol::CommandKind,
        name: String,
        arguments: Vec<protocol::CommandArg>,
        target_id: Option<String>,
        files: Vec<protocol::OutgoingFile>,
        reply: Reply<()>,
    },
    /// Submit an interaction modal form.
    ModalSubmit {
        conversation_id: String,
        modal_id: String,
        application_id: String,
        custom_id: String,
        values: Vec<(String, String)>,
        reply: Reply<()>,
    },
    /// A round video message started playing. Telegram tells the network it was listened to
    /// (`readMessageContents`). Nothing answers, and every other network ignores it.
    Played { conversation_id: String, message_id: String },
    /// Invite a member by email to a workspace (`users.admin.invite`).
    InviteMember {
        email: String,
        channels: Vec<String>,
        real_name: String,
        reply: Reply<()>,
    },
    /// Upload a custom emoji (`emoji.add`).
    AddCustomEmoji {
        name: String,
        path: String,
        reply: Reply<()>,
    },
    /// List active workspace user groups (`usergroups.list`).
    UserGroups {
        reply: Reply<Vec<protocol::UserGroup>>,
    },
    /// Create a workspace user group (`usergroups.create`).
    UserGroupCreate {
        name: String,
        handle: String,
        description: String,
        reply: Reply<protocol::UserGroup>,
    },
    /// Update a workspace user group (`usergroups.update`).
    UserGroupUpdate {
        group_id: String,
        name: Option<String>,
        handle: Option<String>,
        description: Option<String>,
        reply: Reply<protocol::UserGroup>,
    },
    /// Update members of a workspace user group (`usergroups.users.update`).
    UserGroupMembers {
        group_id: String,
        users: Vec<String>,
        reply: Reply<protocol::UserGroup>,
    },
    /// Fetch a Slack app's About profile and optional published Home tab on open.
    AppView {
        conversation_id: String,
        include_home: bool,
        reply: Reply<protocol::AppView>,
    },
    /// Create a custom sidebar section (`users.channelSections.create`).
    SectionCreate {
        space_id: String,
        name: String,
        emoji: String,
        reply: Reply<Group>,
    },
    /// Rename or update a custom sidebar section (`users.channelSections.update`).
    SectionRename {
        space_id: String,
        section_id: String,
        name: String,
        emoji: Option<String>,
        reply: Reply<()>,
    },
    /// Delete a custom sidebar section (`users.channelSections.delete`).
    SectionDelete {
        space_id: String,
        section_id: String,
        reply: Reply<()>,
    },
    /// Reorder sidebar sections (`users.channelSections.order`).
    SectionReorder {
        space_id: String,
        section_ids: Vec<String>,
        reply: Reply<()>,
    },
    /// Move a conversation between sidebar sections (`users.channelSections.channels.bulkUpdate`).
    SectionMoveChannel {
        space_id: String,
        conversation_id: String,
        from_section: Option<String>,
        to_section: String,
        reply: Reply<()>,
    },
    /// List available slash commands for the account (`commands.list` + built-ins).
    SlashCommands {
        reply: Reply<Vec<protocol::SlashCommand>>,
    },
    /// Fetch unread messages across unread conversations for the All Unreads view (#606).
    AllUnreads {
        limit: u32,
        reply: Reply<Vec<protocol::UnreadGroup>>,
    },
    /// The adapter is being dropped. `serve_commands` returns on it; an adapter never sees it.
    Stop,
    /// The setting for how people are named changed (`MATTERMOST_NAMES`): name them again.
    NamesChanged,
    /// Open a `t.me` or `telegram.me` link as a chat this account already has, or a preview of a
    /// public username. Never joins. Other adapters refuse it.
    OpenLink { url: String, reply: Reply<Option<OpenedLink>> },
    /// Translate these messages. The adapter returns the words; it does not replace what is stored.
    TranslateMessages {
        conversation_id: String,
        message_ids: Vec<String>,
        to: String,
        reply: Reply<Vec<TranslatedMessage>>,
    },
}

/// One page of a channel's active or archived threads (`Command::ChannelThreads`).
#[derive(Debug, Clone, Default)]
pub struct ChannelThreadsPage {
    pub threads: Vec<protocol::ChannelThread>,
    pub cursor: Option<String>,
    pub more: bool,
}

impl Command {
    /// Answers a command this adapter does not serve, so nothing waits for it.
    pub fn unsupported(self, ctx: &Context) {
        match self {
            Command::Members { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GroupTransport { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ResolveUsername { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::MembersAdd { reply, .. }
            | Command::MembersRemove { reply, .. }
            | Command::ConversationUpdate { reply, .. }
            | Command::ConversationPicture { reply, .. }
            | Command::ModerateMember { reply, .. }
            | Command::SetAdmin { reply, .. }
            | Command::TransferOwnership { reply, .. }
            | Command::UpdateChatSettings { reply, .. }
            | Command::SetDefaultSendAs { reply, .. }
            | Command::EditChannel { reply, .. }
            | Command::SetVoiceChannelStatus { reply, .. }
            | Command::EditDiscordVoiceChannel { reply, .. }
            | Command::SetDiscordCallRegion { reply, .. }
            | Command::CallModerate { reply, .. }
            | Command::StageVoice { reply, .. }
            | Command::PlaySoundboard { reply, .. }
            | Command::CallMove { reply, .. }
            | Command::MoveChannels { reply, .. }
            | Command::DeleteChannel { reply, .. }
            | Command::SetOverwrite { reply, .. }
            | Command::DeleteOverwrite { reply, .. }
            | Command::SyncChannelPermissions { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ChannelPermissions { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::DiscordVoiceSettings { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::AuditLog { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::AutomodRules { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SaveAutomodRule { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::DeleteAutomodRule { reply, .. } | Command::SaveSpaceSafety { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::CreateCategory { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::AdminLog { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SendAsOptions { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StartDirect { reply, .. }
            | Command::StartDirectCall { reply, .. }
            | Command::StartGroup { reply, .. }
            | Command::CreateChannel { reply, .. }
            | Command::CreateGroup { reply, .. }
            | Command::StartThread { reply, .. }
            | Command::ForumPost { reply, .. }
            | Command::Handoff { reply, .. }
            | Command::CallAddPeople { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::Soundboard { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CallRing { reply, .. }
            | Command::CallStopRinging { reply, .. }
            | Command::GroupCallSchedule { reply, .. }
            | Command::GroupCallStart { reply, .. }
            | Command::GroupCallSubscribe { reply, .. }
            | Command::GroupCallJoin { reply, .. }
            | Command::GroupCallSaveDefaultJoinAs { reply, .. }
            | Command::GroupCallEditTitle { reply, .. }
            | Command::GroupCallDiscard { reply, .. }
            | Command::GroupCallSettings { reply, .. }
            | Command::GroupCallRaiseHand { reply, .. }
            | Command::GroupCallModerate { reply, .. }
            | Command::ConferenceJoin { reply, .. }
            | Command::ConferenceRemove { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::ConferenceResolve { reply, .. } | Command::ConferenceCreate { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::GroupCallJoinAs { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GroupCallCreate { reply, .. }
            | Command::GroupCallExportInvite { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::GroupCallInvite { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Profile { reply, .. } | Command::ProfileIn { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ConversationInfo { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SpaceInfo { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ForumInfo { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetSpaceOptions { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SpaceIntegrations { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateWebhook { reply, .. } | Command::EditWebhook { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::SpaceExpressions { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateEmoji { reply, .. } | Command::EditEmoji { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::CreateSticker { reply, .. } | Command::EditSticker { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::InvitePreview { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::InviteJoin { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateInviteLink { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateSpace { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Events { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::EventInterest { reply, .. }
            | Command::EditSpace { reply, .. }
            | Command::DeleteSpace { reply, .. }
            | Command::TransferSpace { reply, .. }
            | Command::DeleteEvent { reply, .. }
            | Command::RevokeSpaceInvite { reply, .. }
            | Command::SetInvitesPaused { reply, .. }
            | Command::MoveRoles { reply, .. }
            | Command::DeleteRole { reply, .. }
            | Command::SetMemberRoles { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SpaceInvites { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Roles { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateRole { reply, .. } | Command::EditRole { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateEvent { reply, .. } | Command::EditEvent { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::EventPreview { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::EventLinkInterest { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Discover { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::JoinDiscovered { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SpaceGate { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::AcceptRules { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SubmitOnboarding { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ChatInvites { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateInvite { reply, .. }
            | Command::RevokeInvite { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::JoinRequests { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::HandleJoinRequest { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetMute { reply, .. }
            | Command::Moderate { reply, .. }
            | Command::Unban { reply, .. }
            | Command::SetSpaceNotify { reply, .. }
            | Command::SetDisappearing { reply, .. }
            | Command::SetDefaultDisappearing { reply, .. }
            | Command::FolderDelete { reply, .. }
            | Command::FoldersReorder { reply, .. }
            | Command::TopicUpdate { reply, .. }
            | Command::TopicDelete { reply, .. }
            | Command::Leave { reply, .. }
            | Command::TransferOwner { reply, .. }
            | Command::LeaveSpace { reply, .. }
            | Command::DeleteWebhook { reply, .. }
            | Command::RemoveIntegration { reply, .. }
            | Command::DeleteEmoji { reply, .. }
            | Command::ChangeSound { reply, .. }
            | Command::DeleteSticker { reply, .. }
            | Command::CloseDirect { reply, .. }
            | Command::ClearHistory { reply, .. }
            | Command::Star { reply, .. }
            | Command::File { reply, .. }
            | Command::ReorderPinned { reply, .. }
            | Command::StarMessage { reply, .. }
            | Command::Remind { reply, .. }
            | Command::CancelScheduled { reply, .. }
            | Command::SendScheduledNow { reply, .. }
            | Command::FollowThread { reply, .. }
            | Command::ThreadUpdate { reply, .. }
            | Command::DeleteThread { reply, .. }
            | Command::Publish { reply, .. }
            | Command::Follow { reply, .. }
            | Command::FollowChannel { reply, .. }
            | Command::SetSpaceView { reply, .. } => {
                drop(reply.send(Err(Refusal::Unsupported)))
            }
            Command::ChannelThreads { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::TelegramAcceptLoginToken { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetDefaultDisappearing { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::FolderSave { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::LoadTopics { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::TopicCreate { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::TopicIcons { reply } | Command::MessageEffects { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CallRate { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SuggestedFolders { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ScheduledList { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Reschedule { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StarredMessages { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Pinned { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Pin { reply, .. } | Command::UnpinAll { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::MessageAction { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::PressButton { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetNotifyDefaults { reply }
            | Command::SetNotifyDefault { reply, .. }
            | Command::ResetNotifyDefaults { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SavedDialogs { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SavedHistory { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ActiveSessions { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::EndSession { reply, .. }
            | Command::EndOtherDiscordSessions { reply }
            | Command::RemoveDiscordAccountEntry { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::DiscordAccountEntries { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::UnreadItems { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::MarkUnreadItemsRead { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Commands { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CommandAutocomplete { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::RunCommand { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ModalSubmit { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Forward { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SaveGif { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StickerSet { reply, .. } | Command::FaveSticker { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Favourite { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Transcribe { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::RateTranscript { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Stories { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ReadStory { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ReactStory { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ReplyStory { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SendLocation { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StartLiveLocation { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::UpdateLiveLocation { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StopLiveLocation { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StopAllLiveLocations { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ActiveLiveLocations { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SearchShared { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CallHistory { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Voicemails { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::VoicemailAudio { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ChangeVoicemail { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::DeleteCallEntries { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetPrivacy { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetPrivacy { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetOutOfOffice { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetOutOfOffice { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SpaceTags { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetNetworkPrivacy { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetNetworkPrivacy { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetSpacePrivacy { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetAutoDownload { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetAutoDownload { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetBoosts { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ApplyBoost { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GetBotMenu { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StartBot { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SharePhone { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Catalog { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ActivityFeed { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ActivityMarkRead { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Mentions { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::DismissMention { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::MoveSpace { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SetFolder { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ReadBy { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::BookmarkAdd { reply, .. }
            | Command::BookmarkEdit { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::BookmarkRemove { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::BrowseChannels { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::PreviewChannel { reply, .. }
            | Command::Join { reply, .. }
            | Command::DeleteFile { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::AccountFiles { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ReactionRules { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::StarsBalance { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SendPaidReaction { reply, .. }
            | Command::TogglePaidReactionPrivacy { reply, .. }
            | Command::SetDefaultReaction { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SendRules { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Reactors { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::PollVoters { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ClearReactions { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SendWith { conversation_id, client_id, .. } => {
                let why = format!("Sending files and options is not built for {} yet.", ctx.account.network.label());
                ctx.sent(&conversation_id, &client_id, Err(why));
            }
            Command::React { reply, .. }
            | Command::Edit { reply, .. }
            | Command::EditMedia { reply, .. }
            | Command::Delete { reply, .. }
            | Command::DeleteMany { reply, .. }
            | Command::DeleteParticipantHistory { reply, .. }
            | Command::ReportSpamMessages { reply, .. }
            | Command::Vote { reply, .. }
            | Command::Relate { reply, .. }
            | Command::AddFriend { reply, .. }
            | Command::Report { reply, .. }
            | Command::SetPresence { reply, .. }
            | Command::SetActivity { reply, .. }
            | Command::SetProfile { reply, .. }
            | Command::SetAvatar { reply, .. }
            | Command::SetNickname { reply, .. }
            | Command::SetNote { reply, .. }
            | Command::SetFriendNickname { reply, .. }
            | Command::AnswerMessageRequest { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::OpenForum { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Source { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::OpenLink { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::TranslateMessages { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::ReportReasons { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Translate { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Meetings { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::MeetingTranscript { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::MeetingInvitees { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::CreateMeeting { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::MeetingRsvp { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            // Nothing to end on the network: the session is simply forgotten.
            Command::SignOut(reply) => drop(reply.send(Ok(()))),
            Command::InviteMember { reply, .. }
            | Command::AddCustomEmoji { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::UserGroups { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::UserGroupCreate { reply, .. }
            | Command::UserGroupUpdate { reply, .. }
            | Command::UserGroupMembers { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::AppView { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SectionCreate { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SectionRename { reply, .. }
            | Command::SectionDelete { reply, .. }
            | Command::SectionReorder { reply, .. }
            | Command::SectionMoveChannel { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SlashCommands { reply } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::AllUnreads { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Download { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Search { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::JumpToDate { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SearchCalendar { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::SearchFiles { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::Send { conversation_id, client_id, .. } => {
                ctx.sent(&conversation_id, &client_id, Err("Sending is not built for this network.".to_owned()));
            }
            Command::Tiny(ask) => ask.unsupported(),
            Command::CallJoin(conversation_id) => {
                let detail = format!("{} calls are not built yet.", ctx.account.network.label());
                ctx.call_failed(&conversation_id, CallFailure::Refused, &detail);
            }
            Command::CallRaiseHand { reply, .. } | Command::CallReact { reply, .. } => {
                let _ = reply.send(Err(Refusal::Unsupported));
            }
            Command::GroupCallRecord { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GroupCallRtmpUrl { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            Command::GroupCallRtmpQuality { reply, .. } => drop(reply.send(Err(Refusal::Unsupported))),
            _ => {}
        }
    }
}

/// Why a connection ended.
pub enum Failure {
    /// The network rejected the session. Retrying cannot help; the user has to sign in again.
    SignedOut(String),
    /// Anything else. Reconnect after a pause.
    Dropped(String),
}

impl<E: std::fmt::Display> From<E> for Failure {
    fn from(err: E) -> Failure {
        Failure::Dropped(err.to_string())
    }
}

/// Tells an adapter's threads to stop, and wakes the ones that are waiting.
#[derive(Default)]
struct Halt {
    stopped: AtomicBool,
    recovery: AtomicU64,
    /// Panics caught on this adapter's threads. The first is recovered from; the second stops
    /// the adapter and the account says why.
    panics: AtomicU32,
    waiting: Mutex<()>,
    wake: Condvar,
}

/// What every adapter thread holds, and every call an adapter makes back into chatd.
#[derive(Clone)]
pub struct Context {
    pub account: AccountKey,
    hub: Arc<Hub>,
    /// The adapter's own inbox, so its socket thread can queue work for its command thread.
    pub commands: Sender<Command>,
    stop: Arc<Halt>,
    /// Conversations whose `history-top:<id>` note was set on the current uninterrupted
    /// connection, so live messages can advance the watermark instead of causing `close_gap`
    /// to wipe contiguous cached history on reopen.
    contiguous: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// The adapter said the network ended its session within a minute of the sign-in that made
    /// it (#1121). Read when the link becomes `Expired`; every adapter that was not started by
    /// a sign-in leaves it alone.
    ended_soon: Arc<AtomicBool>,
}

type Stores = rusqlite::Result<()>;

impl Context {
    pub fn stopped(&self) -> bool {
        self.stop.stopped.load(Ordering::Relaxed)
    }

    /// Writes to the store unless the adapter was stopped, and says whether it wrote. A
    /// sign-out stops the adapter and then deletes the account's rows; a thread that wakes
    /// afterwards with something in hand must not put the account, a chat or a message back.
    /// Looked at with the store held, so the two cannot interleave.
    fn write_while_running(&self, write: impl FnOnce(&mut crate::store::Store) -> Stores) -> rusqlite::Result<bool> {
        let mut store = self.hub.store();
        if self.stopped() {
            return Ok(false);
        }
        write(&mut store).map(|()| true)
    }

    /// Waits for `time`, or less if the adapter is stopped meanwhile. True if it was stopped.
    /// One wakeup however long the wait: use this, not a loop of short sleeps.
    pub fn pause(&self, time: Duration) -> bool {
        let waiting = lock(&self.stop.waiting);
        drop(self.stop.wake.wait_timeout_while(waiting, time, |_| !self.stopped()));
        self.stopped()
    }

    fn reconnect_pause(&self, time: Duration, generation: u64) -> ReconnectWait {
        let (wall, mono) = (std::time::SystemTime::now(), Instant::now());
        let waiting = lock(&self.stop.waiting);
        drop(self.stop.wake.wait_timeout_while(waiting, time, |_| {
            !self.stopped() && self.stop.recovery.load(Ordering::Relaxed) == generation
        }));
        if self.stopped() { ReconnectWait::Stopped }
        else if self.stop.recovery.load(Ordering::Relaxed) != generation { ReconnectWait::Recovered }
        // The wall clock was set meanwhile (time sync fixed a wrong clock): what it refused may work now.
        else if clock_jumped(wall.elapsed().ok(), mono.elapsed()) { ReconnectWait::Recovered }
        else { ReconnectWait::Elapsed }
    }

    pub fn key(&self, id: &str) -> Key {
        Key::new(&self.account, id)
    }

    /// A stored on/off setting for this account. Absent is off.
    pub fn account_switch(&self, key: &str) -> bool {
        let scope = protocol::settings::account_scope(&self.account);
        self.hub.store().settings().ok().is_some_and(|rows| rows.iter().any(|row| row.scope == scope && row.key == key && row.value == "on"))
    }

    /// Stores an on/off setting for this account.
    pub fn set_account_switch(&self, key: &str, on: bool) {
        let scope = protocol::settings::account_scope(&self.account);
        let _ = self.hub.store().set_setting(&scope, key, Some(if on { "on" } else { "off" }));
    }

    /// Whether a conversation may appear where the user asked for what is listed: hidden
    /// conversations and message requests stay out of it, as they stay out of the cache's own
    /// search. A conversation the store does not know is not listed.
    pub fn listable(&self, conversation_id: &str) -> bool {
        self.hub.store().conversation_listed(&self.key(conversation_id)).unwrap_or_default()
    }

    // The account.

    /// The socket is up (`Connected`) or down (`Offline`).
    pub fn link(&self, link: Link) {
        if link != Link::Connected {
            self.contiguous.lock().unwrap_or_else(|p| p.into_inner()).clear();
            self.hub.forget_live(&self.account);
        }
        self.hub.set_link(&self.account, link, "");
    }

    /// Something only the network's own app can do stands in the way: a captcha, a phone or
    /// e-mail verification. Say what in words the user can act on; empty once it is done. Shown
    /// on the account whatever its link is.
    pub fn attention(&self, required: &str) {
        self.hub.set_required(&self.account, required);
    }

    /// The network ended this session within a minute of the sign-in that made it (#1121).
    /// Said before the `SignedOut` failure, so the link says so when it is set.
    pub fn ended_soon_after_sign_in(&self) {
        self.ended_soon.store(true, Ordering::Relaxed);
    }

    /// The network reissued part of the session (Slack's rotated `d` cookie). `rewrite` is given
    /// the network's whole stored session, which may hold other accounts, and answers it with
    /// the new part in place; `None` leaves it. True once the keychain holds it.
    pub fn save_session(&self, rewrite: impl FnOnce(&str) -> Option<String>) -> bool {
        match session::rewrite(self.account.network, rewrite) {
            Ok(saved) => saved,
            Err(why) => {
                tracing::warn!("chatd: {}: the session was not saved: {}", self.account.network.label(), net::redact(&why));
                false
            }
        }
    }

    /// The account's name (a workspace's, or the user's own) and our person id on it.
    pub fn describe(&self, name: &str, me: &str) -> Stores {
        if !self.write_while_running(|store| store.set_account(&self.account, name, me))? {
            return Ok(());
        }
        self.hub.changed(Change::Status);
        Ok(())
    }

    // Spaces, trees and rows.

    /// Every Space of the account, as the network lists them at connect.
    pub fn spaces(&self, spaces: &[SpaceRow]) -> Stores {
        self.hub.store().replace_spaces(&self.account, spaces)?;
        self.hub.changed(Change::Spaces { account: self.account.clone() });
        Ok(())
    }

    /// Sets whether the user can create channels in `space_id`.
    pub fn set_space_can_create_channels(&self, space_id: &str, can: bool) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_space_can_create_channels(&space, can)? {
            self.hub.changed(Change::Spaces { account: self.account.clone() });
        }
        Ok(())
    }

    /// Sets whether the user can create invite links in `space_id`.
    pub fn set_space_can_create_invites(&self, space_id: &str, can: bool) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_space_can_create_invites(&space, can)? {
            self.hub.changed(Change::Spaces { account: self.account.clone() });
        }
        Ok(())
    }
    /// Sets whether the Space's opt-in channel filter ("Show all channels" off) is active.
    pub fn set_space_opt_in(&self, space_id: &str, opt_in: bool) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_space_opt_in(&space, opt_in)? {
            self.hub.changed(Change::Spaces { account: self.account.clone() });
        }
        Ok(())
    }

    /// Sets server-level management rights for this account in `space_id`.
    pub fn set_space_rights(&self, space_id: &str, rights: protocol::SpaceRights) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_space_rights(&space, rights)? {
            self.hub.changed(Change::Spaces { account: self.account.clone() });
        }
        Ok(())
    }
    /// Sets whether the user can manage webhooks, guild integrations, or expressions in `space_id`.
    pub fn set_space_manage(&self, space_id: &str, webhooks: bool, guild: bool, expressions: bool) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_space_manage(&space, webhooks, guild, expressions)? {
            self.hub.changed(Change::Spaces { account: self.account.clone() });
        }
        Ok(())
    }

    /// One Space's whole tree: only what the user may see, in the network's order. Rows go
    /// straight to the store; keep none of them.
    pub fn tree(&self, space_id: &str, groups: &[Group], conversations: &[ConversationRow]) -> Stores {
        let space = self.key(space_id);
        self.hub.store().replace_tree(&space, groups, conversations)?;
        self.hub.changed(Change::Tree { space });
        Ok(())
    }

    /// Deliver each affected conversation once, after all its badges and mutes are visible.
    fn tree_state(&self, counts: &[crate::store::ChannelCounts], mutes: &[(&str, bool)]) -> Stores {
        let changed = self.hub.store().set_tree_state(&self.account, counts, mutes)?;
        if !changed.is_empty() {
            for conversation in changed {
                self.hub.changed(Change::Conversation { conversation });
            }
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// Writes this server's composer lock onto threads and forum posts already stored.
    /// A tree replacement does not touch a row that names its parent.
    pub fn restamp_threads(&self, space_id: &str, read_only: bool, reason: &str) -> Stores {
        let space = self.key(space_id);
        let changed = self.hub.store().restamp_threads(&space, read_only, reason)?;
        for (id, stored_space) in &changed {
            let place = (!stored_space.is_empty()).then_some(stored_space.as_str());
            self.row_changed(id, place);
        }
        Ok(())
    }

    /// One group of a Space created, renamed or moved, without sending the whole tree again.
    pub fn group(&self, space_id: &str, group: &Group) -> Stores {
        let space = self.key(space_id);
        self.hub.store().upsert_group(&space, group)?;
        self.hub.changed(Change::Tree { space });
        Ok(())
    }

    /// Updates a group's collapsed state from the network (e.g. Discord category settings).
    pub fn set_collapsed(&self, space_id: &str, group_id: &str, collapsed: bool) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_collapsed(&space, group_id, collapsed)? {
            self.hub.changed(Change::Tree { space });
        }
        Ok(())
    }

    /// A group was removed. Its conversations stay, under no group, until the network moves them.
    pub fn group_gone(&self, space_id: &str, group_id: &str) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().remove_group(&space, group_id)? {
            self.hub.changed(Change::Tree { space });
        }
        Ok(())
    }

    /// Moves a conversation into `group_id` within `space_id` and announces the tree change.
    pub fn move_conversation_group(&self, space_id: &str, conversation_id: &str, group_id: &str) -> Stores {
        let key = self.key(conversation_id);
        let space = self.key(space_id);
        if self.hub.store().set_conversation_group(&key, group_id)? {
            self.hub.changed(Change::Tree { space });
            self.hub.changed(Change::Conversation { conversation: key });
        }
        Ok(())
    }

    /// Updates section ordering within `space_id` and announces the tree change.
    pub fn reorder_groups(&self, space_id: &str, section_ids: &[String]) -> Stores {
        let space = self.key(space_id);
        self.hub.store().reorder_groups(&space, section_ids)?;
        self.hub.changed(Change::Tree { space });
        Ok(())
    }

    /// Everyone in a voice channel, as the network lists them, us included when we are in it,
    /// and how many there are in all. Report it for every voice channel of a Space on screen
    /// whenever it changes; an empty list when the channel empties. Never stored, and the tree
    /// is not announced: the row is told alone.
    pub fn occupants(&self, conversation_id: &str, people: Vec<Occupant>, total: u32) {
        self.hub.set_occupants(self.key(conversation_id), Occupants { people, total, ..Default::default() });
    }

    /// Occupants plus a stage topic, an activity, and raised hands. An empty stage with a topic
    /// or an activity is kept, so the row can show it before anyone sits down.
    pub fn occupants_meta(
        &self,
        conversation_id: &str,
        people: Vec<Occupant>,
        total: u32,
        stage: bool,
        stage_topic: String,
        activity: Option<protocol::VoiceActivity>,
        raised: Vec<String>,
    ) {
        self.hub.set_occupants(self.key(conversation_id), Occupants { people, total, stage, stage_topic, activity, raised, ..Occupants::default() });
    }

    pub fn set_voice_face(&self, conversation_id: &str, face: protocol::VoiceFace) {
        self.hub.calls.set_voice_face(&self.hub, &self.key(conversation_id), face);
    }

    pub fn set_effect(&self, conversation_id: &str, effect: Option<protocol::SoundEffect>) {
        self.hub.calls.set_effect(&self.hub, &self.key(conversation_id), effect);
    }

    /// Soundboard volume, 0 to 100. 0 plays nothing.
    pub fn soundboard_gain(&self) -> u8 {
        self.hub.settings().number(protocol::settings::SOUNDBOARD_VOLUME).min(100) as u8
    }

    /// Our speaker is closed, so a soundboard sound is not played.
    pub fn ear_closed(&self) -> bool {
        self.hub.calls.describe().0.is_some_and(|call| call.deafened || call.server_deafened)
    }

    /// Mix a cached sound file into the call. Gain 0 is nothing.
    pub fn play_file(&self, path: &str, gain: u8) {
        if gain == 0 || path.is_empty() {
            return;
        }
        let _ = self.hub.calls.request(&self.hub, &protocol::MediaRequest::PlayFile { path: path.to_owned(), gain });
    }

    /// Live or scheduled group call presence (Telegram video chat / live stream).
    pub fn group_call_occupants(&self, conversation_id: &str, occupants: Occupants) {
        self.hub.set_occupants(self.key(conversation_id), occupants);
    }

    pub fn voice_status(&self, conversation_id: &str, status: Option<String>) {
        self.hub.set_voice_status(self.key(conversation_id), status);
    }

    pub fn voice_status_channels(&self, guild_id: &str) -> Vec<Key> {
        self.hub.voice_status_channels(&self.account, guild_id)
    }

    /// Records when this account may send again in a slowmode conversation (Unix seconds).
    pub fn slowmode_until(&self, conversation_id: &str, until: i64) {
        self.hub.set_slowmode_until(self.key(conversation_id), until);
    }

    /// How many join requests wait for this account in a conversation, as the network last said
    /// (`updatePendingJoinRequests`). Never stored: it rides on the row when the shell reads it.
    pub fn set_pending_requests(&self, conversation_id: &str, count: u32) {
        self.hub.set_pending_requests(self.key(conversation_id), count);
    }

    /// The last count [`Context::set_pending_requests`] was told, or 0 when it was told none.
    pub fn pending_requests(&self, conversation_id: &str) -> u32 {
        self.hub.pending_requests(&self.key(conversation_id))
    }

    /// One conversation: a direct message, or a channel created, renamed or moved.
    pub fn conversation(&self, row: &ConversationRow) -> Stores {
        if !self.write_while_running(|store| store.upsert_conversation(&self.account, row))? {
            return Ok(());
        }
        self.row_changed(&row.id, row.space.as_deref());
        if row.filing.is_some() {
            self.hub.changed(Change::Folders { account: self.account.clone() });
        }
        Ok(())
    }

    pub fn conversation_gone(&self, conversation_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        let space = self.hub.store().conversation(&conversation)?.and_then(|row| row.space);
        self.hub.store().remove_conversation(&conversation)?;
        self.row_changed(conversation_id, space.as_deref());
        self.hub.changed(Change::Status);
        Ok(())
    }

    /// The unread state as the network has it: at connect, and whenever another device reads.
    /// `unread` for a channel may be just 1 for "some". `updated` is the newest message's time.
    pub fn counts(
        &self,
        conversation_id: &str,
        unread: u32,
        mentions: u32,
        last_read: Option<&str>,
        updated: i64,
    ) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_counts(&conversation, unread, mentions, last_read, updated)? {
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// A Discord forum's badge follows its posts: recompute the forum after a post's read state
    /// changed (a message landed, an acknowledgement arrived, or the last post was read here).
    pub fn forum_badge(&self, post_id: &str) -> Stores {
        let post = self.key(post_id);
        if let Some(forum) = self.hub.store().refresh_forum_badge(&post)? {
            self.hub.changed(Change::Conversation { conversation: forum });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    pub fn unread_reactions(&self, conversation_id: &str, count: u32) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_unread_reactions(&conversation, count)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    pub fn mentions_count(&self, conversation_id: &str, count: u32) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_mentions_count(&conversation, count)? {
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// Another device deliberately moved the read marker, including backwards. [`Self::counts`]
    /// refuses that move, so a manual acknowledgement uses this instead.
    pub fn manual_ack(&self, conversation_id: &str, last_read: &str, mentions: Option<u32>) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().apply_manual_ack(&conversation, last_read, mentions)? {
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// The user marked the conversation unread. The badge becomes at least one; a higher count
    /// stays. The read marker is left where it is.
    pub fn mark_unread(&self, conversation_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().mark_unread_badge(&conversation)? {
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// A conversation this client already has was upgraded to end-to-end encryption. Only the
    /// label changes; the row is not rebuilt.
    pub fn mark_encryption(
        &self,
        conversation_id: &str,
        encryption: protocol::Encryption,
    ) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_encryption(&conversation, encryption)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// How far this user has read one conversation here, as far as the store says. It stays what
    /// they did, and a network count older than it is a lost tell of it, not the truth.
    pub fn read_up_to(&self, conversation_id: &str) -> Option<String> {
        self.hub.store().read_up_to(&self.key(conversation_id)).ok().flatten()
    }

    /// The network's own mute setting, after its rules (overrides, suppress flags) are applied.
    pub fn muted(&self, conversation_id: &str, muted: bool) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_muted(&conversation, muted)? {
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// The network's star on one conversation. On a network that serves stars, this is that
    /// star; a row that is not on the network is left as it was.
    pub fn starred(&self, conversation_id: &str, starred: bool) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_starred(&conversation, starred)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// Per-conversation moderation and management rights for this account.
    pub fn rights(&self, conversation_id: &str, rights: protocol::ConversationRights) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_rights(&conversation, rights)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// The network's disappearing-messages timer for a conversation (seconds; `None` or `Some(0)` means off).
    pub fn disappearing(&self, conversation_id: &str, seconds: Option<u32>) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_disappearing(&conversation, seconds)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// Where the network files one conversation: its folders, archive, pin, hidden, followed.
    /// One call for one change; never a re-read of every row.
    pub fn filing(&self, conversation_id: &str, filing: &Filing) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_filing(&conversation, filing)? {
            let space = self.hub.store().conversation(&conversation)?.and_then(|row| row.space);
            self.row_changed(conversation_id, space.as_deref());
            self.hub.changed(Change::Status);
            self.hub.changed(Change::Folders { account: self.account.clone() });
        }
        Ok(())
    }

    /// Every folder of the account, in the network's order: Telegram's chat folders, Discord's
    /// server folders. Membership of chats is on their rows (`Filing::folders`).
    pub fn folders(&self, folders: &[FolderRow]) -> Stores {
        self.hub.store().replace_folders(&self.account, folders)?;
        self.hub.changed(Change::Folders { account: self.account.clone() });
        self.hub.changed(Change::Spaces { account: self.account.clone() });
        Ok(())
    }

    /// A Space's own settings: muted as a whole, and the user's "hide muted channels".
    pub fn space_flags(&self, space_id: &str, muted: bool, hide_muted: bool) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_space_flags(&space, muted, hide_muted)? {
            self.hub.changed(Change::Spaces { account: self.account.clone() });
            self.hub.changed(Change::Tree { space });
        }
        Ok(())
    }

    /// Management permissions held by the signed-in user in a Space.
    pub fn space_rights(&self, space_id: &str, rights: protocol::SpaceRights) -> Stores {
        let space = self.key(space_id);
        if self.hub.store().set_space_rights(&space, rights)? {
            self.hub.changed(Change::Spaces { account: self.account.clone() });
        }
        Ok(())
    }

    /// The newest message as a line, where the network's list gives only that (Teams'
    /// `lastMessage`). Where a whole message is at hand, record it with [`Context::history`].
    pub fn preview(&self, conversation_id: &str, line: &PreviewLine) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_preview(&conversation, line)? {
            self.hub.changed(Change::Conversation { conversation });
            if line.expires_at.is_some() {
                self.hub.expiring();
            }
        }
        Ok(())
    }

    /// Tags, counts, picture, reaction, and owner of one forum post.
    pub fn post_card(&self, conversation_id: &str, card: &PostCard) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_post(&conversation, card)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// The other side has read my messages up to this one (Telegram's ✓✓, Teams' "Seen").
    pub fn seen(&self, conversation_id: &str, message_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_seen(&conversation, message_id)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// A cloud draft the network gives one conversation, replacing the row's: the text another
    /// device left, or nothing, for one the other side cleared. Written only where it differs,
    /// so the echo of a draft this client told costs nothing.
    pub fn draft(&self, conversation_id: &str, text: &str) -> Stores {
        let conversation = self.key(conversation_id);
        let stored = self.hub.store().conversation(&conversation).ok().flatten();
        let newer = stored.as_ref().is_some_and(|row| row.draft != text).then_some(text);
        match newer {
            Some(text) => self.hub.store().set_draft(&conversation, text)?,
            None => return Ok(()),
        };
        self.hub.changed(Change::Conversation { conversation: conversation.clone() });
        // A draft holds an otherwise idle row in the Inbox, as typing nothing does.
        self.hub.changed(Change::Status);
        Ok(())
    }

    /// My messages up to this one reached the other side's device (Signal's and Google
    /// Messages' second tick).
    pub fn delivered(&self, conversation_id: &str, message_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_delivered(&conversation, message_id)? {
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    fn row_changed(&self, conversation_id: &str, space: Option<&str>) {
        self.hub.changed(Change::Conversation { conversation: self.key(conversation_id) });
        if let Some(space) = space {
            self.hub.changed(Change::Tree { space: self.key(space) });
        }
    }

    // Messages.

    /// Announces what recording messages did. `live` ones may also have changed the totals.
    fn stored(&self, conversation: &Key, stored: &[Stored], live: bool) {
        if stored.iter().any(|stored| *stored != Stored::Same) {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
        }
        if stored.contains(&Stored::New) {
            // A new message moves the row and changes its preview.
            self.hub.changed(Change::Conversation { conversation: conversation.clone() });
            if live {
                self.hub.changed(Change::Status);
            }
        }
    }

    /// A message heard on the socket: new, or the newer form of a stored one (an edit, a link
    /// preview). Its conversation must have been recorded. A new incoming one counts as unread;
    /// set `mentions_me` by the network's own rules, mute and suppress settings included. If it
    /// carries the `client_id` of a message we are sending, it replaces that one.
    pub fn message(&self, conversation_id: &str, message: &Message) -> Stores {
        self.live_message(conversation_id, message, true)
    }

    /// A message heard on the socket that the network's own unread count already includes,
    /// because its counts were read after the message arrived. It is stored without counting
    /// again, and announced as `message` announces a new one.
    pub fn counted_message(&self, conversation_id: &str, message: &Message) -> Stores {
        self.live_message(conversation_id, message, false)
    }

    fn live_message(&self, conversation_id: &str, message: &Message, count: bool) -> Stores {
        let conversation = self.key(conversation_id);
        let mut stored = Stored::Same;
        if !self.write_while_running(|store| store.ingest(&conversation, message, count).map(|how| stored = how))? {
            return Ok(());
        }
        if stored == Stored::New && !message.outgoing {
            self.typing_stopped(conversation_id, &message.sender.id);
            // After the row counted it, so a notification's read check sees it unread.
            self.hub.notify(crate::notify::Event::Message { conversation: conversation.clone(), message: Box::new(message.clone()) });
        }
        self.stored(&conversation, &[stored], true);
        self.carries_timer(message);
        if message.state != protocol::SendState::Pending
            && message.sent > 0
            && self.contiguous.lock().unwrap_or_else(|p| p.into_inner()).contains(conversation_id)
        {
            let note = format!("history-top:{conversation_id}");
            let current = self.note(&note).and_then(|at| at.parse::<i64>().ok()).unwrap_or(0);
            if message.sent > current {
                self.set_note(&note, &message.sent.to_string());
            }
        }
        Ok(())
    }

    /// A direct-call line. It is not a message: the list preview stays, and nothing is
    /// announced as a new conversation. `bump_unread` is a missed call we did not place.
    pub fn quiet_line(
        &self,
        conversation_id: &str,
        message: &Message,
        bump_unread: bool,
    ) -> Stores {
        let conversation = self.key(conversation_id);
        if self
            .hub
            .store()
            .insert_line(&conversation, message, bump_unread)?
        {
            self.hub.changed(Change::Messages { conversation });
        }
        Ok(())
    }

    /// A page of history, in any order. Does not count as unread: the network already said how
    /// much is. Messages already stored and unchanged cost nothing.
    pub fn history(&self, conversation_id: &str, messages: &[Message]) -> Stores {
        let conversation = self.key(conversation_id);
        let stored = self.hub.store().ingest_batch(&conversation, messages, false)?;
        self.stored(&conversation, &stored, false);
        if let Some(message) = messages.iter().find(|message| message.expires_at.is_some()) {
            self.carries_timer(message);
        }
        Ok(())
    }

    /// A message with its own timer joins the retention thread's wait, so it leaves the store
    /// at its moment rather than up to a minute late.
    fn carries_timer(&self, message: &Message) {
        if message.expires_at.is_some() {
            self.hub.expiring();
        }
    }

    /// The message as stored, for networks whose updates are partial and must be merged.
    pub fn stored_message(&self, conversation_id: &str, message_id: &str) -> rusqlite::Result<Option<Message>> {
        self.hub.store().message(&self.key(conversation_id), message_id)
    }

    pub fn stored_conversation(&self, conversation_id: &str) -> rusqlite::Result<Option<protocol::Conversation>> {
        self.hub.store().conversation(&self.key(conversation_id))
    }

    /// The conversation a stored message is in. `None` when this account has no such message,
    /// so a receipt for it is not filed onto some other chat.
    pub fn conversation_of_message(&self, message_id: &str) -> rusqlite::Result<Option<String>> {
        self.hub.store().conversation_of_message(&self.account, message_id)
    }

    /// The ids stored between two message ids, both included, oldest first, at most `limit`: a
    /// page from the network is compared against this to find what was deleted while away.
    pub fn stored_ids(&self, conversation_id: &str, oldest: &str, newest: &str, limit: u32) -> rusqlite::Result<Vec<String>> {
        self.hub.store().ids_between(&self.key(conversation_id), oldest, newest, limit.min(KEEP_MESSAGES))
    }

    /// A message was pinned or unpinned on the network.
    pub fn pinned(&self, conversation_id: &str, message_id: &str, pinned: bool) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_pinned(&conversation, message_id, pinned)? {
            self.hub.changed(Change::Messages { conversation });
        }
        Ok(())
    }

    /// A channel post's views and shares as the network now counts them. `None` leaves one as it is.
    pub fn post_counts(&self, conversation_id: &str, message_id: &str, views: Option<u32>, shares: Option<u32>) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().set_post_counts(&conversation, message_id, views, shares)? {
            self.hub.changed(Change::Messages { conversation });
        }
        Ok(())
    }

    /// Clears the pin on every stored message of a conversation.
    pub fn unpin_all(&self, conversation_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().unpin_all(&conversation)? {
            self.hub.changed(Change::Messages { conversation });
        }
        Ok(())
    }

    /// Drops every ephemeral message of this account and tells the shell which chats changed.
    pub fn drop_ephemeral(&self) -> rusqlite::Result<Vec<String>> {
        let conversations = self.hub.store().drop_ephemeral(&self.account)?;
        for id in &conversations {
            self.hub.changed(Change::Messages { conversation: self.key(id) });
        }
        Ok(conversations)
    }

    /// Releases idle SQLite page cache and glibc arena slack after large sync payloads.
    pub fn shrink_memory(&self) {
        self.hub.store().shrink_memory();
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0);
        }
    }
    /// Clears `media_unread` on a stored message after it is listened to / played.
    /// Returns true when the flag changed from true to false.
    pub fn mark_media_played(&self, conversation_id: &str, message_id: &str) -> rusqlite::Result<bool> {
        let conversation = self.key(conversation_id);
        let changed = self.hub.store().clear_media_unread(&conversation, message_id)?;
        if changed {
            self.hub.changed(Change::Messages { conversation });
        }
        Ok(changed)
    }

    /// Consumes one unread mention in a conversation when a message's contents are marked read.
    pub fn consume_mention(&self, conversation_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().consume_mention(&conversation)? {
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// The newest page of a conversation, as the network just gave it. `more` says the network
    /// holds older messages than the page. When the page does not reach down to where the last
    /// newest page ended, the stretch between was never fetched: the stored messages under the
    /// page go (`Store::close_gap`), so the cache never shows two stretches as one. Where the
    /// last page ended is kept in the store, so this holds across a restart.
    pub fn newest_page(&self, conversation_id: &str, page: &[Message], more: bool) -> Stores {
        let Some(oldest) = page.iter().map(|message| message.sent).min() else {
            return Ok(());
        };
        if more {
            let covered_to = self.note(&format!("history-top:{conversation_id}")).and_then(|at| at.parse().ok());
            let conversation = self.key(conversation_id);
            if self.hub.store().close_gap(&conversation, covered_to, oldest)? > 0 {
                self.hub.changed(Change::Messages { conversation });
            }
            self.history_goes_on(conversation_id);
        }
        self.newest_page_ends(conversation_id, page);
        if !more {
            self.history_starts(conversation_id, page, None);
        }
        Ok(())
    }

    /// Keeps where a newest page ended, for the next one to be measured against.
    pub fn newest_page_ends(&self, conversation_id: &str, page: &[Message]) {
        let Some(newest) = page.iter().map(|message| message.sent).max() else {
            return;
        };
        self.set_note(&format!("history-top:{conversation_id}"), &newest.to_string());
        self.contiguous
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(conversation_id.to_owned());
    }

    /// The network holds more than the newest page it gave. Said before that page is stored, so
    /// the shell's first read of it knows there is more to scroll to.
    pub fn history_goes_on(&self, conversation_id: &str) {
        let note = format!("{}{conversation_id}", crate::store::HISTORY_MORE);
        if self.note(&note).is_none_or(|more| more.is_empty()) {
            self.set_note(&note, "1");
            // A page the cache already holds changes nothing, and nothing else would ask again.
            self.hub.changed(Change::Messages { conversation: self.key(conversation_id) });
        }
    }

    /// The network holds older messages and will not give them (a free Slack workspace): there
    /// is nothing to scroll to, and the oldest message it gave is not the first there was.
    pub fn history_withheld(&self, conversation_id: &str) {
        let note = format!("{}{conversation_id}", crate::store::HISTORY_MORE);
        if self.note(&note).is_some_and(|more| !more.is_empty()) {
            self.set_note(&note, "");
        }
    }

    /// The network holds nothing older than `page`: the conversation starts with its oldest
    /// message, or with `before`, the message an empty page was asked to end at.
    pub fn history_starts(&self, conversation_id: &str, page: &[Message], before: Option<&str>) {
        let Some(first) = page.iter().min_by_key(|message| message.rank()).map(|message| message.id.as_str()).or(before) else {
            return;
        };
        let note = format!("{}{conversation_id}", crate::store::HISTORY_START);
        if self.note(&note).as_deref() != Some(first) {
            self.set_note(&note, first);
            // The page on screen may already hold it, and nothing else would ask again.
            self.hub.changed(Change::Messages { conversation: self.key(conversation_id) });
        }
    }

    /// A message is gone. One with a thread hanging off it stays as a tombstone, and replies to
    /// it say their original was deleted.
    pub fn deleted(&self, conversation_id: &str, message_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().delete_message(&conversation, message_id)? {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// A moderator removed another member's message. Kept as a tombstone with `moderated = true`
    /// and its text, attachments, and reactions cleared.
    pub fn deleted_by_moderator(&self, conversation_id: &str, message_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().delete_message_moderated(&conversation, message_id)? {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
            self.hub.changed(Change::Conversation { conversation });
        }
        Ok(())
    }

    /// One person added or removed one reaction. Set `reaction.mine` when it was us.
    pub fn reacted(&self, conversation_id: &str, message_id: &str, reaction: &Reaction, added: bool) -> Stores {
        self.reacted_by(conversation_id, message_id, reaction, added, None)
    }

    /// Like [`reacted`], with the reactor's display name when the network reports who reacted.
    pub fn reacted_by(
        &self,
        conversation_id: &str,
        message_id: &str,
        reaction: &Reaction,
        added: bool,
        reactor: Option<&str>,
    ) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().react(&conversation, message_id, reaction, added)? {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
            if added && !reaction.mine && !reaction.mine_burst {
                if let Ok(Some(target)) = self.hub.store().message(&conversation, message_id) {
                    if target.outgoing {
                        let snippet = crate::store::preview_text(&target);
                        self.hub.notify(crate::notify::Event::Reaction {
                            conversation,
                            emoji: reaction.emoji.clone(),
                            reactor: reactor.map(str::to_owned),
                            snippet,
                            outgoing_target: true,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// The outcome of a `Send`: the message as the network accepted it, or why it did not go.
    pub fn sent(&self, conversation_id: &str, client_id: &str, outcome: Result<Message, String>) {
        let conversation = self.key(conversation_id);
        // A message with its own timer joins the retention thread's wait, so it leaves the
        // store at its moment rather than up to a minute late.
        let timer = matches!(&outcome, Ok(message) if message.expires_at.is_some());
        let stored = match outcome {
            Ok(mut message) => {
                message.client_id = Some(client_id.to_owned());
                self.hub.store().ingest(&conversation, &message, false)
            }
            Err(reason) => {
                let pending = self.hub.store().message(&conversation, client_id);
                match pending {
                    Ok(Some(mut message)) => {
                        message.state = SendState::Failed { reason };
                        self.hub.store().ingest(&conversation, &message, false)
                    }
                    // Discarded while it was on its way.
                    Ok(None) => Ok(Stored::Same),
                    Err(err) => Err(err),
                }
            }
        };
        match stored {
            Ok(stored) => self.stored(&conversation, &[stored], true),
            Err(err) => tracing::warn!("chatd: {}: {}", self.account.network.label(), net::redact(&err.to_string())),
        }
        if timer {
            self.hub.expiring();
        }
    }

    /// The id of the newest message stored for a conversation.
    pub fn newest(&self, conversation_id: &str) -> rusqlite::Result<Option<String>> {
        self.hub.store().newest(&self.key(conversation_id))
    }

    /// The row as stored, or `None` for a conversation never recorded.
    pub fn known(&self, conversation_id: &str) -> rusqlite::Result<Option<protocol::Conversation>> {
        self.hub.store().conversation(&self.key(conversation_id))
    }

    /// Known threads whose parent conversation is `parent_id`.
    pub fn child_threads(&self, parent_id: &str) -> rusqlite::Result<Vec<protocol::Conversation>> {
        self.hub.store().child_threads(&self.key(parent_id))
    }

    pub(crate) fn unread_telegram_channels(&self, after: &str, limit: u32) -> rusqlite::Result<Vec<String>> {
        self.hub.store().unread_telegram_channels(&self.account, after, limit)
    }

    /// Remembers the newest message id the network named, without a preview. "Mark as read"
    /// before history has loaded acks this id.
    pub fn note_newest(&self, conversation_id: &str, message_id: &str) -> Stores {
        self.hub.store().note_newest(&self.key(conversation_id), message_id)?;
        Ok(())
    }

    /// Drops cached messages sent by `sender_id` in `conversation_id` (and its child forum topics).
    pub fn clear_sender_messages(&self, conversation_id: &str, sender_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        let affected = self.hub.store().clear_sender_messages(&conversation, sender_id)?;
        for conv_id in affected {
            let key = self.key(&conv_id);
            self.hub.changed(Change::Messages { conversation: key.clone() });
            self.hub.changed(Change::Conversation { conversation: key });
        }
        Ok(())
    }

    /// Cached pinned topics of a forum conversation.
    pub fn pinned_topics(&self, forum_id: &str) -> rusqlite::Result<Vec<protocol::Conversation>> {
        let (rows, _) = self.hub.store().topics(&self.key(forum_id), 0, 200)?;
        Ok(rows.into_iter().filter(|c| c.pin.is_some()).collect())
    }

    /// Drops the cached messages of a conversation while keeping its row.
    pub fn clear_messages(&self, conversation_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().clear_messages(&conversation)? {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    /// Unread conversations on this account for the All Unreads view (#606).
    pub fn unread_conversations(&self, limit: u32) -> rusqlite::Result<Vec<protocol::Conversation>> {
        self.hub.store().unread_conversations(None, None, Some(&self.account), limit)
    }

    /// Delivers an ephemeral message (only visible to this user) without ever writing it to SQLite.
    pub fn ephemeral(&self, conversation_id: &str, mut message: Message) {
        message.ephemeral = true;
        message.bound();
        self.hub.changed(Change::Ephemeral {
            conversation: self.key(conversation_id),
            message: Box::new(message),
        });
    }

    /// Completes a local slash command that produced no persistent channel message: removes the
    /// temporary pending send row from SQLite and optionally emits an ephemeral notice.
    pub fn command_done(&self, conversation_id: &str, client_id: &str, notice: Option<Message>) {
        let conversation = self.key(conversation_id);
        let _ = self.hub.store().delete_message(&conversation, client_id);
        self.hub.changed(Change::Messages { conversation: conversation.clone() });
        self.hub.changed(Change::Conversation { conversation });
        if let Some(msg) = notice {
            self.ephemeral(conversation_id, msg);
        }
    }

    /// People were named again, by their user names or their full names. The senders of messages
    /// already stored take the new names too, so what is on screen and what arrives agree.
    /// `names` is each person's id to the name they now go by.
    pub fn rename_senders(&self, names: &HashMap<String, String>) -> Stores {
        let changed = self.hub.store().rename_senders(&self.account, names)?;
        for conversation in changed {
            self.hub.changed(Change::Messages { conversation: self.key(&conversation) });
            self.hub.changed(Change::Conversation { conversation: self.key(&conversation) });
        }
        Ok(())
    }

    /// Drops the cached messages and hides a direct or group conversation. The network is not
    /// told. A newer live message brings the row back.
    pub fn forget_conversation(&self, conversation_id: &str) -> Stores {
        let conversation = self.key(conversation_id);
        if self.hub.store().forget_conversation(&conversation)? {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
            self.hub.changed(Change::Conversation { conversation });
            self.hub.changed(Change::Status);
        }
        Ok(())
    }

    // People.

    /// People seen: friends, direct partners, authors, search results. Never a whole directory.
    pub fn people(&self, people: &[PersonRow]) -> Stores {
        self.hub.store().upsert_people(&self.account, people)?;
        self.hub.changed(Change::People { account: self.account.clone(), person: None });
        Ok(())
    }

    /// The whole list the user owns, by person id, as sent at connect. Record the people first.
    pub fn relations(&self, relations: &[(String, Relation)]) -> Stores {
        self.hub.store().replace_relations(&self.account, relations)?;
        self.hub.changed(Change::People { account: self.account.clone(), person: None });
        Ok(())
    }

    pub fn relation(&self, person_id: &str, relation: Relation) -> Stores {
        if self.hub.store().set_relation(&self.key(person_id), relation)? {
            self.hub.changed(Change::People { account: self.account.clone(), person: None });
        }
        Ok(())
    }

    /// What people's rows say beyond `PersonRow`: title, time zone, tag. Record the people
    /// first.
    pub fn details(&self, people: &[(String, PersonDetails)]) -> Stores {
        self.hub.store().set_details(&self.account, people)?;
        self.hub.changed(Change::People { account: self.account.clone(), person: None });
        Ok(())
    }

    /// Their status emoji and what they are doing (playing, in voice, in a meeting), kept like
    /// presence: never stored, and only for owned lists and people the shell watches.
    pub fn activity(&self, person_id: &str, emoji: &str, activity: Option<Activity>, owned: bool) {
        self.hub.set_activity(self.key(person_id), emoji, activity, owned);
    }

    /// When our own custom status automatically clears (`None` = never).
    pub fn status_until(&self, person_id: &str, until: Option<i64>, owned: bool) {
        self.hub.set_status_until(self.key(person_id), until, owned);
    }

    /// What this account may send: file limits, pickers, options. Say it once the session
    /// tells (the plan, the workspace's settings); until then nothing is offered.
    pub fn capabilities(&self, can: Capabilities) {
        self.hub.set_capabilities(&self.account, can);
    }

    /// Selectable sending identities or lines on this account (e.g. dual-SIM cards).
    pub fn send_as(&self, options: Vec<protocol::SendAs>) {
        self.hub.set_send_as(&self.account, options);
    }

    /// How far a `SendWith`'s files have gone, in bytes of all of them. Call as often as is
    /// convenient: the shell is told at most four times a second.
    pub fn upload(&self, conversation_id: &str, client_id: &str, sent: u64, total: u64) {
        self.hub.set_upload(self.key(conversation_id), client_id, sent, total);
    }

    /// How the network check for a conversation's newest messages stands. Does nothing for
    /// networks that do not report it.
    pub fn history_check(&self, conversation_id: &str, check: protocol::HistoryCheck) {
        if reports_history(self.account.network) {
            self.hub.changed(Change::History { conversation: self.key(conversation_id), check });
        }
    }

    /// The network finished a `SearchPeople`, whether or not it found anyone. Record what it
    /// found through [`Context::people`] first.
    pub fn searched(&self, query: &str) {
        self.hub.changed(Change::Searched {
            account: self.account.clone(),
            query: query.to_owned(),
        });
    }

    /// A Tiny server's people, roles, invites or rooms changed: the shell reads them again.
    pub fn community_changed(&self) {
        self.hub.changed(Change::Tiny { account: self.account.clone() });
    }

    /// Something was pinned or unpinned in a conversation.
    pub fn pins_changed(&self, conversation_id: &str) {
        self.hub.changed(Change::Pins { conversation: self.key(conversation_id) });
    }

    /// Rows of a conversation's member list were added, removed or moved.
    pub fn members_changed(&self, conversation_id: &str) {
        self.hub.changed(Change::Members { conversation: self.key(conversation_id) });
    }

    /// The notification levels chosen on the network itself, which notifications then follow:
    /// each conversation that has its own and, under an empty id, the account's default. With
    /// `whole` they replace everything told for this account before.
    pub fn network_levels(&self, levels: impl IntoIterator<Item = (String, protocol::Notify)>, whole: bool) {
        let levels = levels.into_iter().map(|(id, level)| (self.key(&id), level)).collect();
        self.hub.set_network_levels(&self.account, levels, whole);
    }

    /// The info pane's cached count is no longer true.
    pub fn info_stale(&self, conversation_id: &str) {
        self.hub.infos.forget(&self.key(conversation_id));
    }

    /// Cached profiles for `person_id` are no longer current (e.g. a note from another device).
    /// Only that person's open card refetches.
    pub fn profile_stale(&self, person_id: &str) {
        let person = self.key(person_id);
        self.hub.profiles.forget_where(|(key, _)| *key == person);
        self.hub.changed(Change::People { account: self.account.clone(), person: Some(person) });
    }

    /// Writes `note` into every cached profile for `person_id` without dropping the cache.
    pub fn patch_profile_note(&self, person_id: &str, note: &str) {
        let person = self.key(person_id);
        let note = note.to_owned();
        self.hub.profiles.update_where(|(key, _)| *key == person, |profile| profile.note = note.clone());
    }
    /// A Space's cached info is no longer current (e.g. `GUILD_UPDATE` or overview edit).
    pub fn space_info_stale(&self, space_id: &str) {
        self.hub.space_infos.forget(&self.key(space_id));
    }

    /// A Space's scheduled events changed: tells open shells to refresh them.
    pub fn events_changed(&self, space_id: &str) {
        self.hub.changed(Change::Events { space: self.key(space_id) });
    }

    /// A scheduled event the user is interested in just went live.
    pub fn scheduled_event_started(&self, space_id: &str, space_name: &str, event_id: &str, name: &str, place: &str) {
        self.hub.notify(crate::notify::Event::ScheduledEvent {
            space: self.key(space_id),
            space_name: space_name.to_owned(),
            event_id: event_id.to_owned(),
            name: name.to_owned(),
            place: place.to_owned(),
        });
    }

    /// What is held about a person's presence now, for a member row built here.
    pub fn presence_of(&self, person_id: &str) -> Presence {
        self.hub.presence(&self.key(person_id))
    }

    /// Never stored. `owned` marks someone on a list the user owns; anyone else is kept only
    /// while the shell is watching them, so pass on whatever the network sends. Our own presence
    /// is reported the same way, under our own id and `owned`.
    pub fn presence(&self, person_id: &str, presence: Presence, status: &str, owned: bool) {
        self.hub.set_presence(self.key(person_id), presence, status, owned);
    }

    /// Someone is typing, for `seconds` unless more is heard (the network's own timeout).
    pub fn typing(&self, conversation_id: &str, person_id: &str, name: &str, seconds: i64) {
        self.typing_as(conversation_id, person_id, name, seconds, Compose::Typing);
    }

    /// The same, naming what they are doing. [`Compose::Typing`] is the only kind most networks have.
    pub fn typing_as(&self, conversation_id: &str, person_id: &str, name: &str, seconds: i64, activity: Compose) {
        let typist = Typist {
            id: person_id.to_owned(),
            name: name.to_owned(),
            until: now() + seconds,
            activity,
        };
        self.hub.set_typing(self.key(conversation_id), typist, true);
    }

    pub fn typing_stopped(&self, conversation_id: &str, person_id: &str) {
        let typist = Typist {
            id: person_id.to_owned(),
            name: String::new(),
            until: 0,
            activity: Compose::Typing,
        };
        self.hub.set_typing(self.key(conversation_id), typist, false);
    }

    /// A bot/app opened a modal form in response to a control or command.
    pub fn interaction_modal(&self, conversation_id: &str, modal: protocol::InteractionModal) {
        self.hub.changed(Change::InteractionModal {
            conversation: self.key(conversation_id),
            modal,
        });
    }

    /// An asynchronous interaction failed (button, select, slash command, or modal).
    pub fn interaction_failed(&self, conversation_id: &str, message_id: &str, action_id: &str, reason: &str) {
        self.hub.changed(Change::InteractionFailed {
            conversation: self.key(conversation_id),
            message_id: message_id.to_owned(),
            action_id: action_id.to_owned(),
            reason: reason.to_owned(),
        });
    }

    /// Publishes updated active story rings for this account (never marks anything seen).
    pub fn stories(&self, rings: Vec<protocol::PeerStoryRing>) {
        self.hub.changed(Change::Stories {
            account: self.account.clone(),
            rings,
        });
    }

    /// Publishes the authoritative list of active live location shares for this account.
    pub fn live_locations(&self, shares: Vec<protocol::LiveLocationShare>) {
        self.hub.changed(Change::LiveLocations {
            account: self.account.clone(),
            shares,
        });
    }

    /// What the shell has on screen, across every account. Also arrives as `Command::Watch`.
    pub fn watching(&self) -> Arc<Watching> {
        self.hub.watching()
    }

    // Media.

    /// Files the messages, rows and people recorded here refer to, each with the address it is
    /// fetched from. Register before recording what refers to them. Nothing is fetched until the
    /// shell asks.
    pub fn media(&self, files: &[(MediaFile, String)]) -> Stores {
        self.hub.store().register_media(&self.account, files)
    }

    /// The same picture at other sizes: the longest side in pixels, and where that size is
    /// fetched from. Register the file first, with the address and the `width` and `height` of
    /// the size a row normally shows; then the sizes the network can also serve, at most six
    /// (for a 2x screen at least twice the normal one). `Fetch` names the size the shell draws
    /// at and chatd fetches the smallest that is large enough.
    pub fn media_variants(&self, id: &str, variants: &[(u32, String)]) -> Stores {
        self.hub.store().register_variants(&self.account, id, variants)
    }

    /// A registered file's address ran out and was exchanged for this one (while serving
    /// `Command::Download`): keep it, so the next fetch need not ask again.
    pub fn media_refreshed(&self, id: &str, url: &str) -> Stores {
        self.hub.store().media_refreshed(&self.account, id, url)
    }

    /// A file the adapter fetched over its own session, where the cache could not (Signal's
    /// and Messages' pictures), kept as the cache keeps what it fetched: written under the
    /// account's directory, registered, recorded as landed, and announced. `address` only names
    /// where it came from; nothing fetches it. Answers the file with its path.
    pub fn landed(&self, file: &MediaFile, address: &str, bytes: &[u8]) -> Option<MediaFile> {
        let media = protocol::support_dir().join("media");
        let path = crate::blobs::path_of(&media, &self.account, &file.id);
        let part = path.with_extension("part");
        std::fs::create_dir_all(crate::blobs::dir_under(&media, &self.account)).ok()?;
        std::fs::write(&part, bytes).ok()?;
        if std::fs::rename(&part, &path).is_err() {
            let _ = std::fs::remove_file(&part);
            return None;
        }
        let landed = {
            let mut store = self.hub.store();
            store.register_media(&self.account, &[(file.clone(), address.to_owned())]).ok()?;
            store.media_landed(&self.account, &file.id, &path.to_string_lossy(), bytes.len() as u64, now()).ok()??
        };
        self.hub.changed(Change::Media { account: self.account.clone(), file: landed.clone() });
        Some(landed)
    }

    /// Commits a file the adapter already streamed and decrypted onto disk at `part` (never
    /// holding large payloads in memory), moving it into the account's media directory,
    /// recording it as landed in the store, and announcing `Change::Media`.
    pub fn landed_from_part(&self, file: &MediaFile, address: &str, part: &std::path::Path, bytes: u64) -> Option<MediaFile> {
        let media = protocol::support_dir().join("media");
        let path = crate::blobs::path_of(&media, &self.account, &file.id);
        std::fs::create_dir_all(crate::blobs::dir_under(&media, &self.account)).ok()?;
        if std::fs::rename(part, &path).is_err() {
            if std::fs::copy(part, &path).is_err() {
                let _ = std::fs::remove_file(part);
                return None;
            }
            let _ = std::fs::remove_file(part);
        }
        let landed = {
            let mut store = self.hub.store();
            store.register_media(&self.account, &[(file.clone(), address.to_owned())]).ok()?;
            store.media_landed(&self.account, &file.id, &path.to_string_lossy(), bytes, now()).ok()??
        };
        self.hub.changed(Change::Media { account: self.account.clone(), file: landed.clone() });
        Some(landed)
    }

    /// Records a permanent fetch failure for an adapter-managed file (such as an expired Signal
    /// CDN attachment) and announces `Change::Media` so the shell shows the reason.
    pub fn media_failed(&self, id: &str, reason: &str) {
        let failed = self.hub.store().media_failed(&self.account, id, reason).ok().flatten();
        if let Some(file) = failed {
            self.hub.changed(Change::Media { account: self.account.clone(), file });
        }
    }

    /// A picture kept with [`Context::landed`] is the avatar of the row and of the person this
    /// id names, whichever are recorded. Rows and people the adapter records later should name
    /// it too, or they take it away again.
    pub fn avatar(&self, id: &str, avatar: &str) -> Stores {
        let (row, person) = self.hub.store().set_avatar(&self.account, id, avatar)?;
        if row {
            self.row_changed(id, None);
        }
        if person {
            self.hub.changed(Change::People { account: self.account.clone(), person: None });
        }
        Ok(())
    }

    /// The avatar the row or the person of this id names now, so a row recorded again keeps it.
    pub fn avatar_of(&self, id: &str) -> Option<String> {
        let store = self.hub.store();
        let row = store.conversation(&self.key(id)).ok().flatten().and_then(|row| row.avatar);
        row.or_else(|| store.person(&self.key(id)).ok().flatten().and_then(|person| person.avatar)).map(|file| file.id)
    }

    // Calls. Signalling only; mediad carries the media.

    /// Someone is calling us in a conversation.
    pub fn ring(&self, conversation_id: &str, from: &str) {
        self.hub.calls.ring(&self.hub, self.key(conversation_id), from);
    }

    /// Someone is calling us with audio or video (`phoneCallRequested.video`).
    pub fn ring_video(&self, conversation_id: &str, from: &str, video: bool) {
        self.hub.calls.ring_video(&self.hub, self.key(conversation_id), from, video);
    }

    /// True when any call is currently active on chatd (used for Telegram busy auto-discard).
    pub fn any_call_active(&self) -> bool {
        self.hub.calls.any_active()
    }

    /// Hands a confirmed Telegram 1:1 voice call to mediad.
    pub fn telegram_call(&self, conversation_id: &str, join: protocol::TelegramCallJoin) {
        self.hub.calls.telegram_call(&self.hub, &self.key(conversation_id), join);
    }

    /// Asks mediad to build the join params JSON + SSRC + optional E2EE public key for a Telegram group/conference call.
    pub fn telegram_group_offer(
        &self,
        conversation_id: &str,
        offer: protocol::TelegramGroupOffer,
    ) -> Result<(String, u32, Option<String>), String> {
        self.hub.calls.telegram_group_offer(&self.hub, &self.key(conversation_id), offer)
    }

    /// Feeds Telegram encrypted conference chain blocks to mediad for verification.
    pub fn telegram_conference_blocks(
        &self,
        conversation_id: &str,
        sub_chain_id: i32,
        blocks: Vec<String>,
    ) -> Result<(), String> {
        self.hub.calls.telegram_conference_blocks(&self.hub, &self.key(conversation_id), sub_chain_id, blocks)
    }

    /// Sets or clears the shareable invite link (`https://t.me/call/<slug>`) on the active call.
    pub fn call_invite_link(&self, conversation_id: &str, invite_link: Option<String>) {
        self.hub.calls.set_invite_link(&self.hub, &self.key(conversation_id), invite_link);
    }

    /// Applies Telegram's server transport JSON (`updateGroupCallConnection`) to mediad.
    pub fn telegram_group_answer(&self, conversation_id: &str, params: String) {
        self.hub.calls.telegram_group_answer(&self.hub, &self.key(conversation_id), params);
    }

    /// Updates SSRC -> participant id mapping for a Telegram group video chat.
    pub fn telegram_group_sources(&self, conversation_id: &str, sources: Vec<protocol::TelegramGroupSource>) {
        self.hub.calls.telegram_group_sources(&self.hub, &self.key(conversation_id), sources);
    }

    /// Asks mediad for a Telegram presentation offer (`phone.joinGroupCallPresentation`) (#467).
    pub fn telegram_group_presentation_offer(&self, conversation_id: &str) -> Result<(String, u32), String> {
        self.hub.calls.telegram_group_presentation_offer(&self.hub, &self.key(conversation_id))
    }

    /// Passes Telegram presentation answer JSON to mediad (#467).
    pub fn telegram_group_presentation_answer(&self, conversation_id: &str, params: String) {
        self.hub.calls.telegram_group_presentation_answer(&self.hub, &self.key(conversation_id), params);
    }

    /// Tears down Telegram presentation transport in mediad (#467).
    pub fn telegram_group_presentation_leave(&self, conversation_id: &str) {
        self.hub.calls.telegram_group_presentation_leave(&self.hub, &self.key(conversation_id));
    }

    /// Updates remote video & presentation sources in mediad (#467).
    pub fn telegram_group_video_sources(
        &self,
        conversation_id: &str,
        sources: Vec<protocol::TelegramGroupVideoSource>,
    ) {
        self.hub.calls.telegram_group_video_sources(&self.hub, &self.key(conversation_id), sources);
    }

    /// Starts receive-only RTMP live stream playback in mediad (#454).
    pub fn telegram_rtmp_start(&self, conversation_id: &str) -> Result<(), String> {
        self.hub.calls.telegram_rtmp_start(&self.hub, &self.key(conversation_id))
    }

    /// Delivers one fetched RTMP segment to mediad (#454).
    pub fn telegram_rtmp_segment(
        &self,
        conversation_id: &str,
        time_ms: i64,
        scale: i32,
        video_channel: Option<i32>,
        video_quality: Option<u8>,
        data: String,
    ) {
        self.hub.calls.telegram_rtmp_segment(
            &self.hub,
            &self.key(conversation_id),
            time_ms,
            scale,
            video_channel,
            video_quality,
            data,
        );
    }

    /// Updates RTMP live stream playback state in mediad (#454).
    pub fn telegram_rtmp_state(&self, conversation_id: &str, state: protocol::RtmpStreamState) {
        self.hub.calls.telegram_rtmp_state(&self.hub, &self.key(conversation_id), state);
    }

    /// Applies one participant's local gain/mute in mediad (#468).
    pub fn call_gain(&self, user_id: String, percent: u16, muted: bool) {
        self.hub.calls.gain(&self.hub, &self.account, user_id, percent, muted);
    }

    /// Plays one notice cue on the active call (e.g. `Cue::RecordingStarted` #463).
    pub fn call_cue(&self, conversation_id: &str, cue: protocol::Cue) {
        self.hub.calls.play_cue(&self.hub, &self.key(conversation_id), cue);
    }

    /// The caller gave up, or another device answered.
    pub fn ring_stopped(&self, conversation_id: &str) {
        self.hub.calls.ring_stopped(&self.hub, &self.key(conversation_id));
    }

    /// Someone is calling on a network whose calls are answered on the phone (a Signal call):
    /// one notification with one action, no call here. The same silence rules as other rings.
    pub fn phone_ring(&self, conversation_id: &str, from: &str) {
        self.hub.notify(crate::notify::Event::PhoneRing { conversation: self.key(conversation_id), from: from.to_owned() });
    }

    /// That call is over; its notification and its sound go.
    pub fn phone_ring_stopped(&self, conversation_id: &str) {
        self.hub.notify(crate::notify::Event::PhoneRingStopped(self.key(conversation_id)));
    }

    /// We are ringing the other side of a direct call and nobody has answered yet.
    pub fn ringing_out(&self, conversation_id: &str) {
        self.hub.calls.set_state(&self.hub, &self.key(conversation_id), CallState::RingingOut);
    }

    /// The other side of a call we rang picked up. Until this, a ring we placed is never shown
    /// as a call, whatever our own media is doing.
    pub fn answered(&self, conversation_id: &str) {
        self.hub.calls.answered(&self.hub, &self.key(conversation_id));
    }

    /// The network handed out the voice session for the call the user started, or a new one for
    /// a call that is already up (the voice server moved): mediad is told to join, or to rejoin.
    pub fn voice(&self, conversation_id: &str, voice: VoiceJoin) {
        self.hub.calls.join(&self.hub, &self.key(conversation_id), voice);
    }

    /// Everyone in the call but us, with their mute and deafen as the network shows them.
    pub fn participants(&self, conversation_id: &str, participants: Vec<Participant>) {
        self.hub.calls.set_participants(&self.hub, &self.key(conversation_id), participants);
    }

    /// People rung into this call who have not joined.
    pub fn set_ringing(&self, conversation_id: &str, ringing: Vec<protocol::CallRing>) {
        self.hub.calls.set_ringing(&self.hub, &self.key(conversation_id), ringing);
    }

    /// The direct conversation a group call is moving out of.
    pub fn set_moved_from(&self, conversation_id: &str, moved_from: Option<protocol::Key>) {
        self.hub.calls.set_moved_from(&self.hub, &self.key(conversation_id), moved_from);
    }

    /// One sentence about a move into a group call, or why that move came back.
    pub fn set_move_notice(&self, conversation_id: &str, notice: Option<String>) {
        self.hub.calls.set_move_notice(&self.hub, &self.key(conversation_id), notice);
    }

    /// People watching our own share.
    pub fn set_viewers(&self, conversation_id: &str, viewers: Vec<Participant>) {
        self.hub.calls.set_viewers(&self.hub, &self.key(conversation_id), viewers);
    }

    /// The stream we are watching stopped sending, or started again.
    pub fn set_stream_paused(&self, conversation_id: &str, paused: bool) {
        self.hub.calls.set_stream_paused(&self.hub, &self.key(conversation_id), paused);
    }

    /// The jpeg mediad painted of our share, when one is on disk. Empty otherwise.
    pub fn share_frame(&self) -> Option<String> {
        let (call, _) = self.hub.calls.describe();
        let call = call?;
        if call.conversation.account() != self.account {
            return None;
        }
        let path = call.share_view.as_ref()?.path.clone();
        let lower = path.to_ascii_lowercase();
        (lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png")).then_some(path)
    }

    /// Server-side moderation on our own voice state (server mute, server deafen, suppressed).
    pub fn self_moderation(&self, conversation_id: &str, server_muted: bool, server_deafened: bool, suppressed: bool) {
        self.hub.calls.set_self_moderation(&self.hub, &self.key(conversation_id), server_muted, server_deafened, suppressed);
    }

    /// Updates Telegram group call metadata on the active call snapshot.
    pub fn group_call_meta(&self, conversation_id: &str, meta: crate::media::GroupCallMeta) {
        self.hub.calls.set_group_call_meta(&self.hub, &self.key(conversation_id), meta);
    }

    /// A Tiny server call: mediad's offer for this room, with mediad started for it first. A
    /// rejoin of the room the call is in keeps the call.
    pub fn tiny_offer(&self, conversation_id: &str, offer: protocol::TinyOffer) -> Result<String, String> {
        self.hub.calls.tiny_offer(&self.hub, &self.key(conversation_id), offer)
    }

    pub fn tiny_direct_offer(&self, conversation_id: &str, offer: protocol::TinyOffer, intent: u64) -> Result<String, String> {
        self.hub.calls.tiny_direct_offer(&self.hub, &self.key(conversation_id), offer, intent)
    }

    /// The server's answer to that offer: mediad connects with it.
    pub fn tiny_answer(&self, conversation_id: &str, sdp: String) {
        self.hub.calls.tiny_answer(&self.hub, &self.key(conversation_id), sdp);
    }

    /// Whose voice each receive slot carries.
    pub fn tiny_slots(&self, conversation_id: &str, audio: Vec<protocol::TinySlot>) {
        self.hub.calls.tiny_slots(&self.hub, &self.key(conversation_id), audio);
    }

    /// Signal call: ask mediad to build a pure-Rust `str0m` WebRTC SDP offer.
    pub fn signal_offer(&self, conversation_id: &str, offer: protocol::SignalOffer) -> Result<String, String> {
        self.hub.calls.signal_offer(&self.hub, &self.key(conversation_id), offer)
    }

    /// Signal call: ask mediad to accept an incoming SDP offer and return our SDP answer.
    pub fn signal_accept(&self, conversation_id: &str, accept: protocol::SignalAccept) -> Result<String, String> {
        self.hub.calls.signal_accept(&self.hub, &self.key(conversation_id), accept)
    }

    /// Signal call: deliver the remote peer's SDP answer to mediad.
    pub fn signal_answer(&self, conversation_id: &str, sdp: String) -> Result<(), String> {
        self.hub.calls.signal_answer(&self.hub, &self.key(conversation_id), sdp)
    }

    /// Signal call: deliver one remote ICE candidate to mediad.
    pub fn signal_ice(&self, conversation_id: &str, candidate: String) {
        self.hub.calls.signal_ice(&self.hub, &self.key(conversation_id), candidate);
    }

    /// Sets the call's end-to-end encryption indicator (`CallSecurity`) for the shell.
    pub fn call_security(&self, conversation_id: &str, security: Option<protocol::CallSecurity>) {
        self.hub.calls.set_security(&self.hub, &self.key(conversation_id), security);
    }

    /// Updates the call's state directly (e.g., transitioning to `Joined` once a call is established).
    pub fn call_state(&self, conversation_id: &str, state: CallState) {
        self.hub.calls.set_state(&self.hub, &self.key(conversation_id), state);
    }

    /// Updates our own raised-hand state in the active group call.
    pub fn call_hand_raised(&self, conversation_id: &str, raised: bool) {
        self.hub.calls.set_hand_raised(&self.hub, &self.key(conversation_id), raised);
    }

    /// Updates our own active transient emoji reaction in the active group call.
    pub fn call_reaction(&self, conversation_id: &str, emoji: Option<String>) {
        self.hub.calls.set_reaction(&self.hub, &self.key(conversation_id), emoji);
    }

    /// The call in this room is over and the network already knows. A joined call plays the
    /// leave chime, then mediad goes.
    pub fn call_over(&self, conversation_id: &str) -> bool {
        self.hub.calls.end_if(&self.hub, &self.key(conversation_id))
    }

    /// A Tiny server moved us from one room to another: the call there, its mediad, devices,
    /// mute and deafen, now belong to the new room. False when no call was in `from`.
    pub fn tiny_moved(&self, from: &str, to: &str) -> bool {
        self.hub.calls.retarget(&self.hub, &self.key(from), self.key(to))
    }

    /// A Tiny room's bitrate and whether it requires push-to-talk, for the call in it.
    pub fn tiny_room(&self, conversation_id: &str, kbps: u32, push_to_talk: bool) {
        if self.in_call(conversation_id) {
            self.hub.calls.tiny_room(&self.hub, &self.key(conversation_id), kbps, push_to_talk);
        }
    }

    /// Whether the call allows camera and screen share (`video_enabled` on a Tiny room).
    pub fn tiny_video_allowed(&self, conversation_id: &str, allowed: bool) {
        if self.in_call(conversation_id) {
            self.hub.calls.set_video_allowed(&self.hub, &self.key(conversation_id), allowed);
        }
    }

    /// Tells the call's mediad, if there is one: who holds priority speech.
    pub fn tell_media(&self, conversation_id: &str, request: protocol::MediaRequest) {
        if self.in_call(conversation_id) {
            match &request {
                protocol::MediaRequest::TinyPicture { picture } => {
                    let source = picture.as_ref().map(|p| (p.user_id.clone(), p.kind));
                    self.hub.calls.set_picture_source(&self.hub, &self.key(conversation_id), source);
                }
                protocol::MediaRequest::TinyPictures { pictures } => {
                    let source = pictures.first().map(|p| (p.user_id.clone(), p.kind));
                    self.hub.calls.set_picture_source(&self.hub, &self.key(conversation_id), source);
                }
                _ => {}
            }
            let _ = self.hub.calls.request(&self.hub, &request);
        }
    }

    /// The call is up for this conversation, with its mediad.
    pub fn in_call(&self, conversation_id: &str) -> bool {
        let (call, running) = self.hub.calls.describe();
        running && call.is_some_and(|call| call.conversation == self.key(conversation_id))
    }

    pub fn call_failed(&self, conversation_id: &str, reason: CallFailure, detail: &str) {
        let failed = CallState::Failed {
            reason,
            detail: detail.to_owned(),
        };
        self.hub.calls.set_state(&self.hub, &self.key(conversation_id), failed);
    }

    // Notes.

    /// Something small the adapter looked up once and should not ask the network for again.
    pub fn note(&self, key: &str) -> Option<String> {
        self.hub.store().name(&self.account, key).ok().flatten()
    }

    pub fn set_note(&self, key: &str, value: &str) {
        let _ = self.hub.store().set_name(&self.account, key, value);
    }

    /// Marks a cached media file as evicted so the next fetch downloads a fresh copy (e.g. a
    /// Teams profile picture whose URL never changes when the photo is updated).
    pub fn media_evict(&self, id: &str) {
        let _ = self.hub.store().media_evicted(&self.account, id);
    }
}

/// A running adapter. Dropping it disconnects.
pub struct Adapter {
    commands: Sender<Command>,
    stop: Arc<Halt>,
}

impl Adapter {
    pub fn command(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// The user asked to try now: a reconnect wait ends as a network change ends it.
    pub fn retry_now(&self) {
        recovery::hint(&self.stop);
    }

    /// The adapter's inbox, for a thread that asks on its own (the media cache).
    pub fn sender(&self) -> Sender<Command> {
        self.commands.clone()
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.stop.stopped.store(true, Ordering::Relaxed);
        drop(self.stop.waiting.lock());
        self.stop.wake.notify_all();
        let _ = self.commands.send(Command::Stop);
    }
}

/// What the account says when tinyclient itself failed on it, and stopped trying.
pub const BROKEN: &str = "Something went wrong in tinyclient with this account. Quit and reopen tinyclient to try again.";
/// What the account says while it recovers from tinyclient's own failure.
pub const RECOVERING: &str = "Something went wrong in tinyclient with this account. Trying again.";
/// The pause before an adapter thread that panicked runs again.
const PANIC_PAUSE: Duration = if cfg!(test) { Duration::from_millis(20) } else { Duration::from_secs(30) };
const PANIC_PAUSE_COMMANDS: Duration = if cfg!(test) { Duration::from_millis(20) } else { Duration::from_secs(5) };

impl Context {
    /// A panic was caught on one of this adapter's threads. Answers true when it is the first
    /// and the thread should run again after its pause; the second stops the adapter, and the
    /// account is offline with [`BROKEN`] until the user restarts tinyclient.
    fn panicked(&self, thread: &str) -> bool {
        let count = self.stop.panics.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::warn!("chatd: {}: the {thread} thread panicked ({count})", self.account.network.label());
        self.hub.forget_live(&self.account);
        if count > 1 {
            self.stop.stopped.store(true, Ordering::Relaxed);
            drop(self.stop.waiting.lock());
            self.stop.wake.notify_all();
            let _ = self.commands.send(Command::Stop);
            self.hub.set_link(&self.account, Link::Offline, BROKEN);
            return false;
        }
        true
    }
}

/// Counts recent drops of connections that had held, so a link that drops every minute backs
/// off as one that never held does, rather than signing on again every minute for ever. The
/// count halves every [`DROPS_HALF_LIFE`].
#[derive(Debug, Default)]
struct Drops {
    count: f64,
    last: Option<Instant>,
}

const DROPS_HALF_LIFE: Duration = Duration::from_secs(600);

impl Drops {
    /// One more drop at `now`: the pause before the next attempt. `held` says the connection
    /// was up longer than a minute; `pause` is the last pause, which a connection that never
    /// held doubles.
    fn next(&mut self, now: Instant, held: bool, pause: Duration) -> Duration {
        let since = self.last.map_or(Duration::MAX, |last| now.saturating_duration_since(last));
        let decay = 0.5f64.powf(since.as_secs_f64() / DROPS_HALF_LIFE.as_secs_f64());
        self.count = self.count * decay + 1.;
        self.last = Some(now);
        if !held {
            return (pause * 2).min(RETRY_CEILING);
        }
        // The first drop in a while retries in a second; each recent one doubles it.
        let doublings = (self.count.floor() as u32).saturating_sub(1).min(16);
        Duration::from_secs(1u64 << doublings).min(RETRY_CEILING)
    }
}

/// Keeps one connection up: reconnects with a growing pause, and gives up only when the network
/// says the session is no longer valid. Then the account is `Expired`: its session and cache
/// stay, so what was read stays readable and signing in again replaces the session.
///
/// A panic inside `connect` is caught here, at the thread's edge: the account goes offline
/// with [`RECOVERING`] and connects again after [`PANIC_PAUSE`]; a second panic on this
/// adapter stops it with [`BROKEN`].
fn keep_connected(ctx: &Context, connect: impl FnMut() -> Failure) {
    keep_connected_with_backoff(ctx, connect, Duration::from_secs(1));
}

fn keep_connected_with_backoff(ctx: &Context, mut connect: impl FnMut() -> Failure, mut pause: Duration) {
    let mut drops = Drops::default();
    let mut attempt = 0u64;
    let mut unheld = 0u32;
    let mut reason = String::new();
    while !ctx.stopped() {
        let generation = ctx.stop.recovery.load(Ordering::Relaxed);
        let began = Instant::now();
        let failure = match catch_unwind(AssertUnwindSafe(&mut connect)) {
            Ok(failure) => failure,
            Err(_) => {
                if !ctx.panicked("connection") {
                    return;
                }
                ctx.hub.set_link(&ctx.account, Link::Offline, RECOVERING);
                if ctx.pause(PANIC_PAUSE) {
                    return;
                }
                continue;
            }
        };
        if ctx.stopped() {
            return;
        }
        match failure {
            Failure::SignedOut(why) => {
                tracing::warn!("chatd: {}: signed out: {}", ctx.account.network.label(), net::redact(&why));
                ctx.hub.forget_all_live(&ctx.account);
                // Soon after a sign-in (#1121): the window says so, and why not to try again at once.
                if ctx.ended_soon.load(Ordering::Relaxed) {
                    ctx.hub.set_ended_soon_after_sign_in(&ctx.account, &why);
                } else {
                    ctx.hub.set_link(&ctx.account, Link::Expired, &why);
                }
                return;
            }
            Failure::Dropped(why) => {
                tracing::warn!("chatd: {}: {}", ctx.account.network.label(), net::redact(&why));
                let held = began.elapsed() > Duration::from_secs(60);
                unheld = if held { 0 } else { unheld.saturating_add(1) };
                // A few tries that never held: say why, rather than "reconnecting" for hours.
                if unheld >= STILL_FAILING {
                    reason = still_failing(ctx.account.network.label(), &why);
                } else {
                    reason.clear();
                }
            }
        }
        // A connection that held for a while earns a quick retry, unless it has been dropping
        // often. One that never holds backs off to a quarter of an hour: unattended, that is
        // under a hundred sign-ons a day, not 1,400.
        pause = drops.next(Instant::now(), began.elapsed() > Duration::from_secs(60), pause);
        attempt = attempt.saturating_add(1);
        tracing::info!(
            network = ctx.account.network.label(),
            attempt,
            pause_ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX),
            "reconnect scheduled"
        );
        ctx.hub.forget_live(&ctx.account);
        ctx.hub.set_offline(&ctx.account, pause <= RECONNECTING, &reason);
        // Not on the second: many clients retrying in step is what a network watches for.
        let jitter = pause.mul_f64(0.25 * f64::from(now().unsigned_abs() as u32 % 1000) / 1000.);
        match ctx.reconnect_pause(pause + jitter, generation) {
            ReconnectWait::Stopped => return,
            ReconnectWait::Elapsed => {},
            ReconnectWait::Recovered => {
                // A changed route or resume is a reason to try, not proof that
                // the remote service is reachable. Failures still back off.
                drops = Drops::default();
                pause = Duration::from_secs(1);
                ctx.hub.set_offline(&ctx.account, true, &reason);
                tracing::warn!("chatd: {}: network changed or system resumed; retrying connection", ctx.account.network.label());
                // Consume bursts on the next iteration and never attempt more
                // often than once per second, even if hints keep arriving.
                if ctx.pause(Duration::from_secs(1).saturating_sub(began.elapsed())) { return; }
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReconnectWait { Elapsed, Recovered, Stopped }

/// The wall clock moved more than a minute against the monotonic one, or went backwards.
fn clock_jumped(wall: Option<Duration>, mono: Duration) -> bool {
    wall.is_none_or(|wall| wall.abs_diff(mono) > Duration::from_secs(60))
}

/// Attempts in a row that never held before the window is told why.
const STILL_FAILING: u32 = 4;

/// Plain words for a connection that keeps failing. A request that times out is most often a
/// wrong clock (a dual-boot PC hours off): Telegram drops requests stamped too far from its time.
fn still_failing(network: &str, why: &str) -> String {
    if why.to_ascii_lowercase().contains("timed out") {
        format!("{network} isn't answering. Check this computer's date and time, and its connection.")
    } else {
        format!("Can't reach {network}: {}", net::redact(why))
    }
}

/// A retry this close is "reconnecting"; one further off is plain offline.
const RECONNECTING: Duration = Duration::from_secs(30);

/// The longest pause between attempts to connect.
const RETRY_CEILING: Duration = Duration::from_secs(900);

/// How long a fetched history is trusted. The socket keeps it current in between.
const FRESH: Duration = Duration::from_secs(60);

/// The wait after a failed history fetch before asking again.
const BACKOFF_START: Duration = Duration::from_secs(2);

fn backoff_wait(previous: Option<Duration>) -> Duration {
    match previous {
        None => BACKOFF_START,
        Some(wait) => wait.saturating_mul(2).min(FRESH),
    }
}

fn note_history_fetch(refused: &mut HashMap<String, (Instant, Duration)>, id: &str, read: bool, at: Instant) {
    if read {
        refused.remove(id);
    } else {
        let wait = backoff_wait(refused.get(id).map(|(_, wait)| *wait));
        refused.insert(id.to_owned(), (at, wait));
    }
}

/// Networks whose adapters report how the check for a conversation's newest messages stands.
/// Other networks keep their existing behaviour of not reporting it at all.
pub(crate) fn reports_history(network: Network) -> bool {
    matches!(network, Network::Slack | Network::Discord | Network::Mattermost)
}

/// Runs an adapter's commands until it is stopped. What the user is waiting on goes first.
/// `pace` is the pause after a history fetch, to stay inside the network's rate limit.
///
/// With nothing queued this waits on the inbox and nothing else: no timer, so an idle account
/// costs no wakeups. Dropping the [`Adapter`] sends `Command::Stop`, which ends it.
///
/// A panic while serving one command is caught: that command's reply is dropped (its asker
/// hears it failed), and the thread serves on after a short pause. A second panic on this
/// adapter stops it, and the account says why ([`Context::panicked`]).
pub(crate) fn serve_commands(
    ctx: &Context,
    inbox: Receiver<Command>,
    pace: Duration,
    mut backfill: impl FnMut(&str) -> bool,
    mut other: impl FnMut(Command),
) {
    let mut immediate = VecDeque::new();
    let mut urgent = VecDeque::new();
    let mut background_previews = VecDeque::new();
    let mut background_warm = VecDeque::new();
    let mut fetched: HashMap<String, Instant> = HashMap::new();
    let mut refused: HashMap<String, (Instant, Duration)> = HashMap::new();
    let mut last_fetch: Option<Instant> = None;

    let enqueue = |command: Command,
                   immediate: &mut VecDeque<Command>,
                   urgent: &mut VecDeque<Command>,
                   background_previews: &mut VecDeque<Command>,
                   background_warm: &mut VecDeque<Command>|
     -> bool {
        match command {
            Command::Stop => return true,
            Command::Send { .. } | Command::SendWith { .. } | Command::CancelSend { .. } => {
                immediate.push_back(command);
            }
            Command::Previews(_) => {
                background_previews.push_back(command);
            }
            Command::Warm(_) => {
                background_warm.push_back(command);
            }
            command => urgent.push_back(command),
        }
        false
    };

    while !ctx.stopped() {
        if immediate.is_empty()
            && urgent.is_empty()
            && background_previews.is_empty()
            && background_warm.is_empty()
        {
            match inbox.recv() {
                Ok(command) => {
                    if enqueue(
                        command,
                        &mut immediate,
                        &mut urgent,
                        &mut background_previews,
                        &mut background_warm,
                    ) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        for command in inbox.try_iter() {
            if enqueue(
                command,
                &mut immediate,
                &mut urgent,
                &mut background_previews,
                &mut background_warm,
            ) {
                return;
            }
        }
        let next = immediate
            .pop_front()
            .or_else(|| urgent.pop_front())
            .or_else(|| background_previews.pop_front())
            .or_else(|| background_warm.pop_front());
        let (id, is_warm) = match next {
            Some(Command::Backfill(id)) => (id, false),
            Some(Command::Warm(id)) => (id, true),
            Some(command) => {
                if catch_unwind(AssertUnwindSafe(|| other(command))).is_err()
                    && (!ctx.panicked("command") || ctx.pause(PANIC_PAUSE_COMMANDS))
                {
                    return;
                }
                continue;
            }
            None => continue,
        };
        if fetched.get(&id).is_some_and(|at| at.elapsed() < FRESH) {
            if !is_warm {
                ctx.history_check(&id, protocol::HistoryCheck::Current);
            }
            continue;
        }
        if refused.get(&id).is_some_and(|(at, wait)| at.elapsed() < *wait) {
            if !is_warm {
                ctx.history_check(&id, protocol::HistoryCheck::Failed);
            }
            continue;
        }
        if !pace.is_zero() {
            if let Some(at) = last_fetch {
                let deadline = at + pace;
                let mut preempted = false;
                while !ctx.stopped() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let slice = remaining.min(Duration::from_millis(100));
                    match inbox.recv_timeout(slice) {
                        Ok(command) => {
                            if enqueue(
                                command,
                                &mut immediate,
                                &mut urgent,
                                &mut background_previews,
                                &mut background_warm,
                            ) {
                                return;
                            }
                            for more in inbox.try_iter() {
                                if enqueue(
                                    more,
                                    &mut immediate,
                                    &mut urgent,
                                    &mut background_previews,
                                    &mut background_warm,
                                ) {
                                    return;
                                }
                            }
                            let urgent_non_backfill = urgent
                                .iter()
                                .any(|cmd| !matches!(cmd, Command::Backfill(_)));
                            let settled = |cid: &str| {
                                fetched.get(cid).is_some_and(|t| t.elapsed() < FRESH)
                                    || refused.get(cid).is_some_and(|(at, wait)| at.elapsed() < *wait)
                            };
                            let urgent_fresh_preempt =
                                is_warm && !urgent.is_empty() && !urgent.iter().all(|cmd| matches!(cmd, Command::Backfill(cid) if settled(cid)));
                            if !immediate.is_empty()
                                || urgent_non_backfill
                                || urgent_fresh_preempt
                                || (is_warm && !background_previews.is_empty())
                            {
                                preempted = true;
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                if ctx.stopped() {
                    return;
                }
                if preempted {
                    if is_warm {
                        background_warm.push_front(Command::Warm(id));
                    } else {
                        urgent.push_front(Command::Backfill(id));
                    }
                    continue;
                }
            }
        }
        let read = match catch_unwind(AssertUnwindSafe(|| backfill(&id))) {
            Ok(read) => read,
            Err(_) => {
                if !ctx.panicked("command") || ctx.pause(PANIC_PAUSE_COMMANDS) {
                    if !is_warm {
                        ctx.history_check(&id, protocol::HistoryCheck::Failed);
                    }
                    return;
                }
                false
            }
        };
        let done = Instant::now();
        if read {
            fetched.insert(id.clone(), done);
        }
        note_history_fetch(&mut refused, &id, read, done);
        last_fetch = Some(done);
        if !is_warm {
            ctx.history_check(&id, if read { protocol::HistoryCheck::Current } else { protocol::HistoryCheck::Failed });
        }
    }
}

/// One account found in what a sign-in produced.
pub struct Signed {
    /// Stable across restarts and safe as a file name: letters, digits, `.`, `_` and `-`.
    pub account: String,
    /// Shown until the adapter connects and calls [`Context::describe`].
    pub name: String,
    /// What `start` is given for this account.
    pub session: String,
}

/// True for the networks `start` can run.
pub fn supported(network: Network) -> bool {
    match network {
        Network::Slack | Network::Discord | Network::Teams => true,
        Network::Telegram => telegram::supported(),
        Network::Signal => signal::supported(),
        Network::Messages => messages::supported(),
        Network::Tiny => tiny::supported(),
        Network::Mattermost => mattermost::supported(),
    }
}

/// An account id names a directory of the media cache, so it must be one plain file name:
/// letters, digits, `.`, `_` and `-`, and neither of the two names that mean a directory.
fn safe(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// The accounts inside one network's stored session. One Slack sign-in holds a workspace each.
pub fn accounts(network: Network, session: &str) -> Result<Vec<Signed>, String> {
    let found = match network {
        Network::Slack => slack::accounts(session)?,
        Network::Discord => discord::accounts(session)?,
        Network::Telegram => telegram::accounts(session)?,
        Network::Teams => teams::accounts(session)?,
        Network::Signal => signal::accounts(session)?,
        Network::Messages => messages::accounts(session)?,
        Network::Tiny => tiny::accounts(session)?,
        Network::Mattermost => mattermost::accounts(session)?,
    };
    match found.iter().find(|signed| !safe(&signed.account)) {
        Some(bad) => Err(format!("{}: unusable account id {:?}", network.label(), bad.account)),
        None => Ok(found),
    }
}

/// Two stored sessions of one network as one, for a device transfer that brings them one by one.
/// `Err` when the network keeps one account per item (Signal, Google Messages, Telegram).
pub fn fold(network: Network, existing: &str, fresh: &str) -> Result<String, String> {
    match network {
        Network::Slack => slack::combine(existing, fresh),
        Network::Discord => discord::combine(existing, fresh),
        Network::Teams => teams::combine(existing, fresh),
        Network::Mattermost => mattermost::combine(existing, fresh),
        Network::Tiny => tiny::combine(existing, fresh),
        Network::Signal | Network::Messages | Network::Telegram => Err(format!("{} keeps one account per device.", network.label())),
    }
}

/// The stored session with one account taken out, for signing out of that account alone. `None`
/// when nothing would be left, and the keychain item goes.
pub fn without(network: Network, session: &str, account: &str) -> Option<String> {
    match network {
        Network::Slack => slack::without(session, account),
        Network::Discord => discord::without(session, account),
        Network::Telegram => telegram::without(session, account),
        Network::Teams => teams::without(session, account),
        Network::Signal => signal::without(session, account),
        Network::Messages => messages::without(session, account),
        Network::Tiny => tiny::without(session, account),
        Network::Mattermost => mattermost::without(session, account),
    }
}

/// What an adapter's start follows: chatd finding the session stored, or the person's sign-in.
/// Discord is told, so it can say when Discord ends a session soon after the sign-in that made
/// it (#1121); the other networks do not look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follows {
    /// The session was stored: chatd started, or read its sessions again.
    Stored,
    /// The person has just signed in.
    SignIn,
}

/// Starts the adapter for an account from its part of the session. `follows` says whether the
/// person has just signed in.
pub fn start(account: AccountKey, session: &str, hub: Arc<Hub>, follows: Follows) -> Result<Adapter, String> {
    let stop = Arc::new(Halt::default());
    recovery::watch(&stop);
    let (commands, inbox): (Sender<Command>, Receiver<Command>) = channel();
    let ctx = Context {
        account: account.clone(),
        hub,
        commands: commands.clone(),
        stop: stop.clone(),
        contiguous: Arc::default(),
        ended_soon: Arc::default(),
    };
    // Offline until the adapter says more, and said before its threads start: one that connects
    // at once (the scripted wires do) would otherwise have its Connected overwritten for good.
    ctx.link(Link::Offline);
    let started = match account.network {
        Network::Slack => slack::start(ctx.clone(), session, inbox),
        Network::Discord => discord::start(ctx.clone(), session, inbox, follows),
        Network::Telegram => telegram::start(ctx.clone(), session, inbox),
        Network::Teams => teams::start(ctx.clone(), session, inbox),
        Network::Signal => signal::start(ctx.clone(), session, inbox),
        Network::Messages => messages::start(ctx.clone(), session, inbox),
        Network::Tiny => tiny::start(ctx.clone(), session, inbox),
        Network::Mattermost => mattermost::start(ctx.clone(), session, inbox),
    };
    if let Err(why) = started {
        // Never SignedOut: that made shows() false, so messages() answered an empty page and the
        // open pane cleared even though the cache was still on disk.
        let (link, said) = if why == tiny::PLAIN_HTTP_REFUSED {
            (Link::Expired, tiny::PLAIN_HTTP_REFUSED)
        } else {
            let usable = accounts(ctx.account.network, session).is_ok_and(|found| found.iter().any(|signed| signed.account == ctx.account.account));
            if usable { (Link::Offline, why.as_str()) } else { (Link::Expired, UNUSABLE) }
        };
        ctx.hub.set_link(&ctx.account, link, said);
        return Err(why);
    }
    Ok(Adapter { commands, stop })
}

/// Said for a stored session that cannot be read, or is not this account's: waiting never brings
/// it back, so the link is `Expired`, which offers the sign-in, and not `Offline`.
pub const UNUSABLE: &str = "The saved sign-in can't be used. Sign in again.";

/// `TINYCLIENT_PROVE=accounts-wave13`. Two Discord accounts stay apart, and a personal Teams
/// account uses the consumer host.
pub fn prove_accounts_wave13() -> Result<(), String> {
    let first = r#"{"token":"MTAwMA.Gabcde.signature"}"#;
    let second = r#"{"token":"MjAwMA.Gabcde.signature"}"#;
    let both = discord::combine(first, second)?;
    let ids: Vec<String> = discord::accounts(&both)?.into_iter().map(|signed| signed.account).collect();
    if ids != ["1000", "2000"] {
        return Err(format!("discord accounts {ids:?}"));
    }
    let left = discord::without(&both, "1000").ok_or("signing out dropped the other Discord account")?;
    let kept = discord::accounts(&left)?;
    if kept.len() != 1 || kept[0].account != "2000" {
        return Err("signing out dropped the other Discord account".to_owned());
    }
    let personal = teams::cloud::TeamsCloud::parse("personal");
    let hosts = personal.endpoints();
    if personal.as_str() != "personal" || hosts.teams != "https://teams.live.com" || hosts.presence != "https://presence.teams.live.com" {
        return Err("personal Teams hosts".to_owned());
    }
    if hosts.ours.iter().any(|host| *host == "teams.microsoft.com") {
        return Err("a personal account allow-list includes work Teams".to_owned());
    }
    if teams::consumer_authz(hosts.teams) != "https://teams.live.com/api/auth/v1.0/authz/consumer" {
        return Err("consumer authz".to_owned());
    }
    let scope = teams::personal_scope();
    if !scope.starts_with("https://mtsvc.fl.teams.microsoft.com/teams.mt.readwrite ") {
        return Err(format!("personal scope {scope}"));
    }
    Ok(())
}

/// The lab's teams-markdown driver. See `teams::prove_teams_markdown`.
pub fn prove_teams_markdown() -> Result<(), String> {
    teams::prove_teams_markdown()
}

/// The lab's mattermost-network driver. A saved Mattermost session is one account, a post reads as a
/// message with its sender and thread, and the session goes only to the server's own address.
pub fn prove_mattermost_network() -> Result<(), String> {
    mattermost::prove_network()
}

/// The lab's slack-custom-emoji driver. A custom emoji is a picture, and renaming it keeps
/// that picture under the new name.
pub fn prove_slack_custom_emoji() -> Result<(), String> {
    slack::prove_custom_emoji()
}

/// The lab's slack-profile-fields driver. A labelled profile keeps both names, the department,
/// two custom fields and a manager link.
pub fn prove_slack_profile_fields() -> Result<(), String> {
    slack::prove_profile_fields()
}

/// The lab's slack-activity-feed driver. Slack's Activity feed is asked the way its web client asks,
/// and its items are read where Slack puts them.
pub fn prove_slack_activity_feed() -> Result<(), String> {
    slack::prove_activity_feed()
}

/// The lab's slack-star-channel driver. Starring a Slack conversation is `stars.add` on the
/// channel, a `star_removed` event clears it, and a message star is not the channel's.
pub fn prove_slack_channel_star() -> Result<(), String> {
    slack::prove_channel_star()
}

/// The lab's slack-call-cards driver. A Zoom, Meet, Teams or Webex call block is a card
/// with a Join link, and an old Slack call says that it happened.
pub fn prove_slack_call_cards() -> Result<(), String> {
    slack::prove_call_cards()
}

/// The lab's slack-reactors driver. See `slack::prove_reactors`.
pub fn prove_slack_reactors() -> Result<(), String> {
    slack::prove_reactors()
}

/// The lab's discord-thread-chip driver. A thread chip counts new replies and keeps the
/// newest faces. A build without this returns to the server and stays up.
pub fn prove_discord_thread_chip() -> Result<(), String> {
    discord::prove_thread_chip()
}

/// The lab's discord-code-colors driver. A fenced block is coloured from its language.
/// A build without this returns to the server and stays up.
pub fn prove_discord_code_colors() -> Result<(), String> {
    discord::prove_code_colors()
}

/// The lab's teams-chain-paging driver. See `teams::prove_chain_paging`.
pub fn prove_chain_paging() -> Result<(), String> {
    teams::prove_chain_paging()
}

/// The lab's teams-copy-link driver. See `teams::prove_share_links`.
pub fn prove_share_links() -> Result<(), String> {
    teams::prove_share_links()
}

/// The lab's failed-start-offline driver. A start that fails on an unreadable session keeps the
/// account, so messages() still answers from the cache instead of an empty signed-out page, and
/// asks for a new sign-in.
pub fn prove_failed_start_offline() -> Result<(), String> {
    let hub = Arc::new(crate::hub::Hub::new(
        crate::store::Store::open(std::path::Path::new(":memory:")).map_err(|err| err.to_string())?,
    ));
    let account = AccountKey {
        network: Network::Tiny,
        account: "11111111-1111-1111-1111-111111111111".into(),
    };
    if start(account.clone(), "not-json", hub.clone(), Follows::Stored).is_ok() {
        return Err("a broken session started".to_owned());
    }
    match hub.link(&account) {
        Link::Expired => Ok(()),
        other => Err(format!("link was {other:?}, not Expired")),
    }
}

/// The lab's teams-reactions driver. See `teams::prove_reactions`.
pub fn prove_teams_reactions() -> Result<(), String> {
    teams::prove_reactions()
}

/// The lab's reaction-reactors driver. A reaction keeps who the network named with it: events
/// fold into the list one person at a time, and a taking-back lets that person go. Telegram's
/// half is in `telegram::prove_telegram_reactors`.
pub fn prove_reactors() -> Result<(), String> {
    let mut store = crate::store::Store::open(std::path::Path::new(":memory:")).map_err(|err| err.to_string())?;
    let account = AccountKey { network: Network::Slack, account: "T1".to_owned() };
    let conversation = Key::new(&account, "c1");
    let said = Message::plain("m1", "Ada", "hello", 1_700_000_000, false);
    store.ingest(&conversation, &said, false).map_err(|err| err.to_string())?;
    let by = |id: &str| protocol::Reaction { emoji: "👍".into(), file: None, count: 1, mine: false, who: vec![id.to_owned()], ..protocol::Reaction::default() };
    store.react(&conversation, "m1", &by("u-ana"), true).map_err(|err| err.to_string())?;
    store.react(&conversation, "m1", &by("u-bea"), true).map_err(|err| err.to_string())?;
    let who = |store: &crate::store::Store| -> Result<Vec<String>, String> {
        Ok(store
            .message(&conversation, "m1")
            .map_err(|err| err.to_string())?
            .ok_or("the message is gone")?
            .reactions
            .into_iter()
            .next()
            .ok_or("the reaction is gone")?
            .who)
    };
    if who(&store)? != ["u-ana", "u-bea"] {
        return Err(format!("the reactions the events named were not kept: {:?}", who(&store)?));
    }
    store.react(&conversation, "m1", &by("u-ana"), false).map_err(|err| err.to_string())?;
    if who(&store)? != ["u-bea"] {
        return Err(format!("taking a reaction back did not let its person go: {:?}", who(&store)?));
    }
    telegram::prove_telegram_reactors()
}

/// The lab's teams-file-download driver. See `teams::prove_shared_file`.
pub fn prove_teams_shared_file() -> Result<(), String> {
    teams::prove_shared_file()
}

/// The lab's teams-loop-component driver. See `teams::prove_loop_component`.
pub fn prove_teams_loop_component() -> Result<(), String> {
    teams::prove_loop_component()
}

/// The lab's slack-connect-org driver. See `slack::prove_connect_names`.
pub fn prove_slack_connect_org() -> Result<(), String> {
    slack::prove_connect_names()
}

/// The lab's slack-rich-text driver. See `slack::prove_rich_text`.
pub fn prove_slack_rich_text() -> Result<(), String> {
    slack::prove_rich_text()
}

/// The lab's teams-team-info driver. See `teams::prove_team_info`.
pub fn prove_teams_team_info() -> Result<(), String> {
    teams::prove_team_info()
}

/// The lab's fast-send-pipeline driver (`TINYCLIENT_PROVE=fast-send-pipeline`).
/// Verifies end-to-end:
/// 1. Real Slack adapter completes `Command::Send` in < 1.5s while `Backfill` stalls 4s.
/// 2. `serve_commands` wakes out of a 2s pace sleep and runs `Command::Send` ahead of `Warm`/`Previews` in < 200ms.
/// 3. `Store::messages(Page::After { id: pending_client_id })` resolves the replacement settled message after `ctx.sent`.
/// 4. `Store::fail_pending_excluding` keeps an active upload `Pending` past 60s while failing inactive rows.
pub fn prove_fast_send_pipeline() -> Result<(), String> {
    use crate::store::Store;

    // 1. Real Slack adapter non-blocking send while Backfill stalls on conversations.history.
    slack::prove_fast_send_non_blocking()?;

    // 2. serve_commands wakes out of a 2s pace sleep and prioritizes Send over Warm/Previews in < 200ms.
    {
        let hub = Arc::new(Hub::new(
            Store::open(std::path::Path::new(":memory:")).map_err(|e| format!("open store: {e}"))?,
        ));
        let account = AccountKey { network: Network::Slack, account: "prove-pace".into() };
        let (adapter, ctx, inbox) = local(account, hub);
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let order_bg = order.clone();
        let order_other = order.clone();
        let (in_pace, pace_started) = channel();
        let (sent_done, sent_wait) = channel();
        let thread_ctx = ctx.clone();
        let thread = std::thread::spawn(move || {
            serve_commands(
                &thread_ctx,
                inbox,
                Duration::from_secs(2),
                move |id| {
                    lock(&order_bg).push(format!("backfill:{id}"));
                    if id == "first" {
                        let _ = in_pace.send(());
                    }
                    true
                },
                move |cmd| match cmd {
                    Command::Send { client_id, .. } => {
                        lock(&order_other).push(format!("send:{client_id}"));
                        let _ = sent_done.send(Instant::now());
                    }
                    Command::Previews(ids) => {
                        lock(&order_other).push(format!("previews:{}", ids.join(",")));
                    }
                    _ => {}
                },
            );
        });

        adapter.command(Command::Warm("first".into()));
        adapter.command(Command::Warm("second".into()));
        pace_started
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "first warm did not execute".to_owned())?;
        std::thread::sleep(Duration::from_millis(25));

        let sent_at = Instant::now();
        adapter.command(Command::Previews(vec!["p1".into()]));
        adapter.command(Command::Warm("third".into()));
        adapter.command(Command::Send {
            conversation_id: "c1".into(),
            client_id: "cid-pace".into(),
            text: "hi".into(),
            reply_to: None,
        });

        let finished_at = sent_wait
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "Command::Send did not wake serve_commands".to_owned())?;
        let wake = finished_at.duration_since(sent_at);

        drop(adapter);
        let _ = thread.join();

        if wake >= Duration::from_millis(200) {
            return Err(format!("serve_commands wake took {wake:?}, expected < 200ms"));
        }
        let recorded = lock(&order).clone();
        if recorded.len() < 2 || recorded[0] != "backfill:first" || recorded[1] != "send:cid-pace" {
            return Err(format!("Command::Send did not run ahead of Warm/Previews: {recorded:?}"));
        }
    }

    // 3. Store::messages(Page::After { id: pending_client_id }) resolves replacement settled row after ctx.sent.
    {
        let hub = Arc::new(Hub::new(
            Store::open(std::path::Path::new(":memory:")).map_err(|e| format!("open store: {e}"))?,
        ));
        let account = AccountKey { network: Network::Discord, account: "prove-after".into() };
        let key = Key::new(&account, "c1");
        let ts = now();
        hub.store()
            .upsert_conversation(&account, &ConversationRow::new("c1", protocol::ConversationKind::Direct, "Ada"))
            .map_err(|e| format!("upsert c1: {e}"))?;
        let (_adapter, ctx, _inbox) = local(account, hub.clone());

        let mk = |id: &str, text: &str, sent: i64, outgoing: bool| {
            Message::plain(id, if outgoing { "Me" } else { "Ada" }, text, sent, outgoing)
        };
        hub.store()
            .ingest(&key, &mk("m1", "earlier", ts - 20, false), false)
            .map_err(|e| format!("ingest m1: {e}"))?;
        let mut pending = mk("cid-99", "my reply", ts - 10, true);
        pending.state = SendState::Pending;
        pending.client_id = Some("cid-99".into());
        hub.store()
            .ingest(&key, &pending, true)
            .map_err(|e| format!("ingest pending: {e}"))?;

        let mut settled = mk("srv-100", "my reply", ts - 9, true);
        settled.state = SendState::Sent;
        ctx.sent("c1", "cid-99", Ok(settled));

        hub.store()
            .ingest(&key, &mk("srv-101", "afterwards", ts - 5, false), false)
            .map_err(|e| format!("ingest srv-101: {e}"))?;

        let page = hub
            .store()
            .messages(&key, &protocol::Page::After { id: "cid-99".into() }, 20, ts)
            .map_err(|e| format!("messages Page::After: {e}"))?
            .ok_or_else(|| "conversation c1 missing".to_owned())?;
        let ids: Vec<&str> = page.messages.iter().map(|m| m.id.as_str()).collect();
        if ids != ["srv-100", "srv-101"] {
            return Err(format!("Page::After returned {ids:?}, expected [\"srv-100\", \"srv-101\"]"));
        }
    }

    // 4. Store::fail_pending_excluding preserves an active upload past 60s and fails inactive >60s rows.
    {
        let mut store = Store::open(std::path::Path::new(":memory:"))
            .map_err(|e| format!("open store: {e}"))?;
        let account = AccountKey { network: Network::Slack, account: "T-upload".into() };
        let key = Key::new(&account, "c1");
        let ts = now();
        store
            .upsert_conversation(&account, &ConversationRow::new("c1", protocol::ConversationKind::Direct, "Ada"))
            .map_err(|e| format!("upsert c1: {e}"))?;

        let mut active_upload = Message::plain("up-1", "Me", "big video", ts - 120, true);
        active_upload.state = SendState::Pending;
        active_upload.client_id = Some("up-1".into());
        store.ingest(&key, &active_upload, true).map_err(|e| format!("ingest active: {e}"))?;
        active_upload.id = "msg-2".into();
        active_upload.text = "dropped text".into();
        active_upload.client_id = Some("msg-2".into());
        store.ingest(&key, &active_upload, true).map_err(|e| format!("ingest stuck: {e}"))?;

        let touched = store
            .fail_pending_excluding(ts - 60, "The network did not answer.", |acct, cid| {
                acct == &account && cid == "up-1"
            })
            .map_err(|e| format!("fail_pending_excluding: {e}"))?;
        if touched != [key.clone()] {
            return Err(format!("unexpected touched keys: {touched:?}"));
        }
        let kept = store
            .message(&key, "up-1")
            .map_err(|e| format!("read up-1: {e}"))?
            .ok_or_else(|| "up-1 missing".to_owned())?;
        if kept.state != SendState::Pending {
            return Err(format!("active upload should stay Pending, got {:?}", kept.state));
        }
        let failed = store
            .message(&key, "msg-2")
            .map_err(|e| format!("read msg-2: {e}"))?
            .ok_or_else(|| "msg-2 missing".to_owned())?;
        if !matches!(failed.state, SendState::Failed { .. }) {
            return Err(format!("inactive row should be Failed, got {:?}", failed.state));
        }
    }

    Ok(())
}

/// An adapter with no network behind it, for whatever serves an account inside chatd (the
/// demo). The caller runs `serve_commands` on the inbox with the context.
pub(crate) fn local(account: AccountKey, hub: Arc<Hub>) -> (Adapter, Context, Receiver<Command>) {
    let stop = Arc::new(Halt::default());
    let (commands, inbox) = channel();
    let ctx = Context {
        account,
        hub,
        commands: commands.clone(),
        stop: stop.clone(),
        contiguous: Arc::default(),
        ended_soon: Arc::default(),
    };
    (Adapter { commands, stop }, ctx, inbox)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn a_clock_set_hours_back_counts_as_a_reason_to_retry_and_a_steady_one_does_not() {
        let ten = Duration::from_secs(10);
        assert!(!clock_jumped(Some(ten), ten));
        assert!(!clock_jumped(Some(Duration::from_secs(40)), ten), "drift and sleep slop are not a jump");
        assert!(clock_jumped(None, ten), "the wall clock went backwards (5 h fast, then fixed)");
        assert!(clock_jumped(Some(Duration::from_secs(5 * 3600)), ten), "set forward");
    }

    #[test]
    fn a_connection_that_keeps_timing_out_points_at_the_clock_and_others_say_what_failed() {
        let timeout = still_failing("Telegram", "Telegram request timed out");
        assert!(timeout.starts_with("Telegram isn't answering") && timeout.contains("date and time"), "{timeout}");
        assert!(still_failing("Slack", "connection refused").starts_with("Can't reach Slack: connection refused"));
    }

    #[test]
    fn recovery_interrupts_a_fifteen_minute_reconnect_wait_without_rapid_attempts() {
        let hub = hub();
        let account = AccountKey { network: Network::Signal, account: "recovery".into() };
        let (_adapter, ctx, _inbox) = local(account.clone(), hub.clone());
        ctx.link(Link::Connected);
        let (attempted, attempts) = channel();
        let thread_ctx = ctx.clone();
        let thread = std::thread::spawn(move || {
            let mut count = 0;
            keep_connected_with_backoff(&thread_ctx, || {
                count += 1;
                attempted.send(Instant::now()).unwrap();
                if count == 1 { Failure::Dropped("offline".into()) }
                else { Failure::SignedOut("test finished".into()) }
            }, Duration::from_secs(900));
        });
        let first = attempts.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while linked(&hub, &account).0 != Link::Offline {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..100 { recovery::hint(&ctx.stop); }
        let next = attempts.recv_timeout(Duration::from_secs(2)).expect("recovery must not wait out the 900 s delay");
        assert!(next.duration_since(first) >= Duration::from_secs(1), "hints cannot create a rapid retry loop");
        thread.join().unwrap();
        assert_eq!(linked(&hub, &account).0, Link::Expired);
        recovery::hint(&ctx.stop);
        assert!(attempts.try_recv().is_err(), "an expired session is never retried by a hint");
    }

    #[test]
    fn recovery_during_a_failed_connect_is_not_lost_before_the_wait() {
        let (_adapter, ctx, _inbox) = local(AccountKey { network: Network::Signal, account: "during".into() }, hub());
        let generation = ctx.stop.recovery.load(Ordering::Relaxed);
        recovery::hint(&ctx.stop);
        assert_eq!(ctx.reconnect_pause(Duration::from_secs(900), generation), ReconnectWait::Recovered);
        let generation = ctx.stop.recovery.load(Ordering::Relaxed);
        assert_eq!(ctx.reconnect_pause(Duration::ZERO, generation), ReconnectWait::Elapsed, "a consumed hint does not wake every later wait");
    }

    #[test]
    fn stopping_an_adapter_interrupts_its_reconnect_wait() {
        let (adapter, ctx, _inbox) = local(AccountKey { network: Network::Signal, account: "stop".into() }, hub());
        let thread = std::thread::spawn(move || ctx.reconnect_pause(Duration::from_secs(900), 0));
        drop(adapter);
        assert_eq!(thread.join().unwrap(), ReconnectWait::Stopped);
    }

    #[test]
    fn recovery_hints_do_not_bypass_http_or_command_pacing() {
        let (_adapter, ctx, _inbox) = local(AccountKey { network: Network::Signal, account: "pacing".into() }, hub());
        let thread_ctx = ctx.clone();
        let (started, waiting) = channel();
        let thread = std::thread::spawn(move || {
            let start = Instant::now();
            started.send(()).unwrap();
            assert!(!thread_ctx.pause(Duration::from_millis(150)));
            start.elapsed()
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        recovery::hint(&ctx.stop);
        // Timed inside the pause, so a slow runner cannot make it look early.
        assert!(thread.join().unwrap() >= Duration::from_millis(150), "a hint does not cut a pacing pause short");
    }

    fn hub() -> Arc<Hub> {
        Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("a store in memory")))
    }

    fn linked(hub: &Hub, account: &AccountKey) -> (Link, String) {
        let links = hub.links();
        let linked = links.iter().find(|linked| linked.account == *account).expect("the account is linked");
        (linked.link, linked.detail.clone())
    }

    #[test]
    fn a_start_with_an_unreadable_session_keeps_the_account_and_asks_for_a_sign_in() {
        let hub = hub();
        let account = AccountKey {
            network: Network::Tiny,
            account: "11111111-1111-1111-1111-111111111111".into(),
        };
        let err = super::start(account.clone(), "not-json", hub.clone(), Follows::Stored);
        assert!(err.is_err(), "a broken session must not start");
        let (link, detail) = linked(&hub, &account);
        assert_eq!(link, Link::Expired, "Offline offers no sign-in, and SignedOut would hide the cache");
        assert_eq!(detail, super::UNUSABLE);
        let open = r#"{"base_url":"http://chat.example","token":"t","user_id":"11111111-1111-1111-1111-111111111111","display_name":"Ada","role":"member"}"#;
        assert!(super::start(account.clone(), open, hub.clone(), Follows::Stored).is_err());
        assert_eq!(linked(&hub, &account), (Link::Expired, super::tiny::PLAIN_HTTP_REFUSED.to_owned()));
        assert_eq!(super::prove_failed_start_offline(), Ok(()));
    }

    #[test]
    fn a_link_that_drops_every_minute_backs_off_and_one_drop_after_a_quiet_hour_does_not() {
        let t0 = Instant::now();
        let minute = Duration::from_secs(60);
        let mut drops = Drops::default();
        let mut pause = Duration::from_secs(1);
        let mut pauses = Vec::new();
        for n in 0..12 {
            pause = drops.next(t0 + minute * n, true, pause);
            pauses.push(pause.as_secs());
        }
        assert_eq!(pauses[..2], [1, 1], "the first drops retry at once");
        assert!(pauses.windows(2).all(|pair| pair[1] >= pair[0]), "{pauses:?}");
        assert!(pauses[11] >= 120, "after twelve drops in twelve minutes it waits minutes: {pauses:?}");
        // An hour of quiet: the count has decayed, and a drop retries in a second again.
        let quiet = drops.next(t0 + minute * 80, true, pause);
        assert!(quiet <= Duration::from_secs(2), "{quiet:?}");
        // One that never held doubles, up to the ceiling, whatever the count.
        assert_eq!(drops.next(t0 + minute * 81, false, Duration::from_secs(8)), Duration::from_secs(16));
        assert_eq!(drops.next(t0 + minute * 82, false, RETRY_CEILING), RETRY_CEILING);
    }

    #[test]
    fn a_panicking_command_is_recovered_from_once_and_the_second_stops_the_account_with_words() {
        let hub = hub();
        let account = AccountKey { network: Network::Slack, account: "T1".into() };
        let (adapter, ctx, inbox) = local(account.clone(), hub.clone());
        ctx.link(Link::Connected);
        let served = Arc::new(Mutex::new(Vec::new()));
        let seen = served.clone();
        let thread_ctx = ctx.clone();
        let thread = std::thread::spawn(move || {
            serve_commands(&thread_ctx, inbox, Duration::ZERO, |id| {
                if id.starts_with("bad") {
                    panic!("a bug in the adapter");
                }
                lock(&seen).push(id.to_owned());
                true
            }, |_| {})
        });
        adapter.command(Command::Backfill("bad1".into()));
        adapter.command(Command::Backfill("good".into()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&served).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*lock(&served), ["good"], "the thread served on after the first panic");
        assert_eq!(linked(&hub, &account), (Link::Connected, String::new()), "one recovered panic leaves the link alone");
        adapter.command(Command::Backfill("bad2".into()));
        thread.join().expect("the panic was caught, not carried out of the thread");
        assert!(ctx.stopped());
        assert_eq!(linked(&hub, &account), (Link::Offline, BROKEN.to_owned()));
    }

    #[test]
    fn a_panicking_connection_says_why_and_is_connected_again_once() {
        let hub = hub();
        let account = AccountKey { network: Network::Discord, account: "1".into() };
        let (_adapter, ctx, _inbox) = local(account.clone(), hub.clone());
        let mut attempts = 0;
        let mut said = None;
        let watch = (hub.clone(), account.clone());
        keep_connected(&ctx, || {
            attempts += 1;
            if attempts == 1 {
                panic!("a bug in the socket thread");
            }
            said = Some(linked(&watch.0, &watch.1));
            Failure::SignedOut("done".into())
        });
        assert_eq!(attempts, 2, "restarted once");
        assert_eq!(said, Some((Link::Offline, RECOVERING.to_owned())), "while it recovered the account said why");
        assert_eq!(linked(&hub, &account).0, Link::Expired);
    }

    /// Whether the account's link says the session ended soon after a sign-in, as `Status` carries it.
    fn ended_soon(hub: &Hub, account: &AccountKey) -> bool {
        hub.links().iter().find(|linked| linked.account == *account).expect("the account is linked").ended_soon_after_sign_in
    }

    #[test]
    fn a_session_the_adapter_says_ended_soon_after_a_sign_in_is_said_so_on_its_expired_link() {
        let hub = hub();
        let account = AccountKey { network: Network::Discord, account: "1000".into() };
        let (_adapter, ctx, _inbox) = local(account.clone(), hub.clone());
        ctx.ended_soon_after_sign_in();
        keep_connected(&ctx, || Failure::SignedOut("Discord ended the session.".into()));
        assert_eq!(linked(&hub, &account), (Link::Expired, "Discord ended the session.".to_owned()), "the reason is the one it always was");
        assert!(ended_soon(&hub, &account), "the window is told the session ended soon after the sign-in");
        // Any later link, as the next sign-in sets, says it no more.
        ctx.link(Link::Offline);
        assert!(!ended_soon(&hub, &account), "a new link drops it");
    }

    #[test]
    fn a_session_ended_by_an_adapter_that_no_sign_in_started_says_nothing_of_a_sign_in() {
        let hub = hub();
        let account = AccountKey { network: Network::Discord, account: "1000".into() };
        let (_adapter, ctx, _inbox) = local(account.clone(), hub.clone());
        keep_connected(&ctx, || Failure::SignedOut("Discord ended the session.".into()));
        assert_eq!(linked(&hub, &account), (Link::Expired, "Discord ended the session.".into()));
        assert!(!ended_soon(&hub, &account), "no sign-in was said, so none is told of");
    }

    #[test]
    fn serve_commands_runs_send_ahead_of_background_and_wakes_from_pace_quickly() {
        let hub = hub();
        let account = AccountKey { network: Network::Slack, account: "priority".into() };
        let (adapter, ctx, inbox) = local(account, hub);
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let order_bg = order.clone();
        let order_other = order.clone();
        let (in_pace, pace_started) = channel();
        let (sent_done, sent_wait) = channel();
        let thread_ctx = ctx.clone();
        let thread = std::thread::spawn(move || {
            serve_commands(
                &thread_ctx,
                inbox,
                Duration::from_secs(5),
                move |id| {
                    lock(&order_bg).push(format!("backfill:{id}"));
                    if id == "first" {
                        let _ = in_pace.send(());
                    }
                    true
                },
                move |cmd| match cmd {
                    Command::Send { client_id, .. } => {
                        lock(&order_other).push(format!("send:{client_id}"));
                        let _ = sent_done.send(Instant::now());
                    }
                    Command::Previews(ids) => {
                        lock(&order_other).push(format!("previews:{}", ids.join(",")));
                    }
                    _ => {}
                },
            );
        });

        // Queue two warms so the thread enters the 5s pace sleep waiting before the second
        // warm; Send must interrupt that pace wait in <100ms and run ahead of Backfill/Warm/Previews.
        adapter.command(Command::Warm("first".into()));
        adapter.command(Command::Warm("second".into()));
        pace_started.recv_timeout(Duration::from_secs(2)).expect("first backfill ran");
        std::thread::sleep(Duration::from_millis(20));

        let sent_at = Instant::now();
        adapter.command(Command::Previews(vec!["p1".into()]));
        adapter.command(Command::Backfill("b1".into()));
        adapter.command(Command::Send {
            conversation_id: "c1".into(),
            client_id: "cid-1".into(),
            text: "hi".into(),
            reply_to: None,
        });

        let finished_at = sent_wait.recv_timeout(Duration::from_secs(2)).expect("send ran");
        let wake_ms = finished_at.duration_since(sent_at).as_millis();
        assert!(wake_ms < 100, "Send must wake from pace wait in <100ms, took {wake_ms}ms");

        drop(adapter);
        thread.join().unwrap();

        let recorded = lock(&order).clone();
        assert!(recorded.len() >= 2, "recorded={recorded:?}");
        assert_eq!(recorded[0], "backfill:first");
        assert_eq!(recorded[1], "send:cid-1", "Send must run ahead of Backfill/Warm/Previews: {recorded:?}");
    }

    #[test]
    fn history_failures_back_off_from_two_seconds_doubling_to_sixty() {
        assert_eq!(backoff_wait(None), Duration::from_secs(2));
        let mut waits = Vec::new();
        let mut previous = None;
        for _ in 0..8 {
            let wait = backoff_wait(previous);
            waits.push(wait.as_secs());
            previous = Some(wait);
        }
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60, 60]);

        let mut refused = HashMap::new();
        let at = Instant::now();
        note_history_fetch(&mut refused, "c", false, at);
        assert_eq!(refused.get("c").map(|(_, wait)| *wait), Some(Duration::from_secs(2)));
        note_history_fetch(&mut refused, "c", false, at + Duration::from_secs(10));
        assert_eq!(refused.get("c").map(|(_, wait)| *wait), Some(Duration::from_secs(4)));
        note_history_fetch(&mut refused, "c", true, at + Duration::from_secs(20));
        assert!(refused.is_empty(), "a success clears the backoff");
    }

    fn history_changes(hub: &Hub, since: u64) -> (u64, Vec<Change>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (seq, _, changes) = hub.wait(since, Duration::from_millis(50));
            if !changes.is_empty() {
                return (seq, changes);
            }
            assert!(Instant::now() < deadline, "timed out waiting for a change");
        }
    }

    fn history_check(account: &AccountKey, id: &str, check: protocol::HistoryCheck) -> Change {
        Change::History { conversation: Key::new(account, id), check }
    }

    #[test]
    fn serve_commands_reports_history_current_and_failed_and_refetches_only_failures() {
        let hub = hub();
        let account = AccountKey { network: Network::Slack, account: "history".into() };
        let (adapter, ctx, inbox) = local(account.clone(), hub.clone());
        let calls = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let calls_in = calls.clone();
        let (ran, ran_rx) = channel();
        let thread_ctx = ctx.clone();
        let thread = std::thread::spawn(move || {
            serve_commands(
                &thread_ctx,
                inbox,
                Duration::ZERO,
                move |id| {
                    *lock(&calls_in).entry(id.to_owned()).or_default() += 1;
                    let _ = ran.send(id.to_owned());
                    id != "bad"
                },
                |_| {},
            );
        });

        let seq = hub.seq();
        adapter.command(Command::Backfill("good".into()));
        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "good");
        let (seq, changes) = history_changes(&hub, seq);
        assert_eq!(changes, vec![history_check(&account, "good", protocol::HistoryCheck::Current)]);

        adapter.command(Command::Backfill("bad".into()));
        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "bad");
        let (seq, changes) = history_changes(&hub, seq);
        assert_eq!(changes, vec![history_check(&account, "bad", protocol::HistoryCheck::Failed)]);
        assert_eq!(lock(&calls).get("bad"), Some(&1));

        // A failure backs off: an immediate retry does not fetch again and reports Failed.
        adapter.command(Command::Backfill("bad".into()));
        let (seq, changes) = history_changes(&hub, seq);
        assert_eq!(changes, vec![history_check(&account, "bad", protocol::HistoryCheck::Failed)]);
        assert_eq!(lock(&calls).get("bad"), Some(&1), "the backed-off retry did not fetch");

        // A warm ask during the backoff is skipped silently: no fetch and no change.
        adapter.command(Command::Warm("bad".into()));
        adapter.command(Command::Backfill("good".into()));
        let (seq, changes) = history_changes(&hub, seq);
        assert_eq!(changes, vec![history_check(&account, "good", protocol::HistoryCheck::Current)]);
        assert_eq!(lock(&calls).get("bad"), Some(&1), "the warmed ask was skipped");

        // After the wait it fetches again.
        std::thread::sleep(Duration::from_millis(2_100));
        adapter.command(Command::Backfill("bad".into()));
        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "bad");
        let (seq, changes) = history_changes(&hub, seq);
        assert_eq!(changes, vec![history_check(&account, "bad", protocol::HistoryCheck::Failed)]);
        assert_eq!(lock(&calls).get("bad"), Some(&2));

        // A success is fresh: a second open skips the fetch but still reports Current.
        // (The success above also cleared any backoff for "good".)
        adapter.command(Command::Backfill("good".into()));
        let (seq, changes) = history_changes(&hub, seq);
        assert_eq!(changes, vec![history_check(&account, "good", protocol::HistoryCheck::Current)]);
        assert_eq!(lock(&calls).get("good"), Some(&1));
        assert!(ran_rx.try_recv().is_err(), "the fresh backfill was not run");

        // Warm never reports a history check.
        adapter.command(Command::Warm("warm".into()));
        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "warm");
        let (_, _, changes) = hub.wait(seq, Duration::from_millis(150));
        assert!(changes.is_empty(), "{changes:?}");
        drop(adapter);
        thread.join().unwrap();
    }

    #[test]
    fn serve_commands_reports_history_only_for_networks_that_report_it_and_after_a_panic() {
        let quiet_hub = hub();
        let quiet = AccountKey { network: Network::Telegram, account: "quiet".into() };
        let (adapter, ctx, inbox) = local(quiet.clone(), quiet_hub.clone());
        let (ran, ran_rx) = channel();
        let thread_ctx = ctx.clone();
        let thread = std::thread::spawn(move || {
            serve_commands(
                &thread_ctx,
                inbox,
                Duration::ZERO,
                move |id| {
                    let _ = ran.send(id.to_owned());
                    true
                },
                |_| {},
            );
        });
        let seq = quiet_hub.seq();
        adapter.command(Command::Backfill("x".into()));
        assert_eq!(ran_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "x");
        let (_, _, changes) = quiet_hub.wait(seq, Duration::from_millis(150));
        assert!(changes.is_empty(), "a non-reporting network emits nothing: {changes:?}");
        drop(adapter);
        thread.join().unwrap();

        let hub2 = hub();
        let account = AccountKey { network: Network::Discord, account: "panic".into() };
        let (adapter, ctx, inbox) = local(account.clone(), hub2.clone());
        let thread_ctx = ctx.clone();
        let thread = std::thread::spawn(move || {
            serve_commands(
                &thread_ctx,
                inbox,
                Duration::ZERO,
                |id| {
                    if id == "boom" {
                        panic!("a bug in the adapter");
                    }
                    true
                },
                |_| {},
            );
        });
        let seq = hub2.seq();
        adapter.command(Command::Backfill("boom".into()));
        let (seq, changes) = history_changes(&hub2, seq);
        assert_eq!(changes, vec![history_check(&account, "boom", protocol::HistoryCheck::Failed)]);
        // A recovered panic leaves the thread serving: a fresh state is reported.
        adapter.command(Command::Backfill("ok".into()));
        let (_, changes) = history_changes(&hub2, seq);
        assert_eq!(changes, vec![history_check(&account, "ok", protocol::HistoryCheck::Current)]);
        drop(adapter);
        thread.join().unwrap();
    }
}
