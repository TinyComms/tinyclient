//! Everything chatd remembers lives here, on disk. Nothing is cached in the process.
//!
//! The database is a cache of what the networks hold. Sessions are in the keychain, so a schema
//! change drops every table and the adapters fill them again. Schema 8 and 9 only added columns.
//! Those rows stay, including messages this device already opened.
//!
//! Every table is keyed by `(network, account)`. Empty text stands for "none" in the columns that
//! name another row (`space`, `section`, `avatar`, `peer`, `last_read`).

use protocol::{
    clip, AccountKey, CallSupport, Conversation, ConversationKind, Folder, Group, InboxCounts,
    InboxFilter, Key, Mark, MediaFile, MediaKind, Message, MessageHit, MessageKind, Network, Page, Person,
    Presence, Reaction, Relation, Revision, Seal, SendState, SharedItem, SharedKind, Shelf, Space,
    Special, DRAFT_LIMIT, FOLDERS_LIMIT, FOLDERS_PER_ROW, FOLDER_MEMBERS,
};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row, Transaction};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

/// Raise this when a table changes. `open` then drops the cache and starts over.
/// 6 rebuilds caches written at 5 before `conversation.voice_limit` existed. That column
/// was added without a version change, so Win+K died with `no such column: c.voice_limit`.
/// 9 adds the expiry columns to an 8. 10 adds `message.seq` to a 9. Those two steps keep
/// the rows, because the opened text is not on the server once a chat is end-to-end encrypted.
const SCHEMA: i32 = 11;

/// Retention: the newest messages kept per conversation.
pub const KEEP_MESSAGES: u32 = 2_000;
/// Retention: older messages go, unless the conversation was opened within this many days. The
/// default of Settings › Privacy › Keep messages (P4), which may shorten it.
pub const KEEP_DAYS: i64 = 90;
/// The note, before a conversation's id, naming the message its network says it starts with.
pub const HISTORY_START: &str = "history-start:";
/// The note, before a conversation's id, that its network holds more than its newest page.
/// Empty when the network has since said it gives nothing older.
pub const HISTORY_MORE: &str = "history-more:";
/// Retention deletes only what its network serves again. Signal's servers keep no history,
/// so the rows here are this computer's only copy and stay until the user clears them.
const SERVED_AGAIN: &str = "network != 'signal'";
/// Most sizes one file is registered in.
pub const VARIANTS: usize = 6;
/// Most characters of a conversation's topic kept.
const TOPIC: usize = 300;
/// The Inbox keeps a channel this long after it mentioned me, read or not.
pub const NOTICED_SECONDS: i64 = 86_400;
/// Idle this long, a row leaves the Inbox (unless starred, unread, drafted or failed) and is
/// `quiet` in a tree.
pub const QUIET_SECONDS: i64 = 30 * 86_400;
/// "Talked to lately", for People's Recent section.
pub const RECENT_SECONDS: i64 = 14 * 86_400;
/// Most reminders one account may hold. A message can only be reminded about from its menu,
/// so this bounds a runaway picker, not a hostile peer.
pub const REMINDER_CAP: usize = 256;
/// Most due reminders one sweep hands the notification thread. The rest wait for the next wake.
const DUE_SWEEP: usize = 32;

/// What setting a reminder did, in the order the shell says why it did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemindOutcome {
    /// Stored, replacing any the message already had.
    Set,
    /// Taken back, whether or not there was one.
    Cleared,
    /// No such conversation, or no such message in it.
    Missing,
    /// The account holds [`REMINDER_CAP`] reminders already.
    Full,
}


const TABLES: &str = "
    CREATE TABLE account (
        network TEXT NOT NULL,
        id      TEXT NOT NULL,
        name    TEXT NOT NULL DEFAULT '',
        me      TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (network, id)
    ) WITHOUT ROWID;
    CREATE TABLE space (
        network  TEXT NOT NULL,
        account  TEXT NOT NULL,
        id       TEXT NOT NULL,
        name     TEXT NOT NULL,
        icon     TEXT NOT NULL DEFAULT '',
        position INTEGER NOT NULL DEFAULT 0,
        muted    INTEGER NOT NULL DEFAULT 0,
        hide_muted INTEGER NOT NULL DEFAULT 0,
        can_create_channels INTEGER NOT NULL DEFAULT 0,
        can_create_invites INTEGER NOT NULL DEFAULT 0,
        rights   INTEGER NOT NULL DEFAULT 0,
        opt_in_channels INTEGER NOT NULL DEFAULT 0,
        can_manage_webhooks INTEGER NOT NULL DEFAULT 0,
        can_manage_guild INTEGER NOT NULL DEFAULT 0,
        can_manage_expressions INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (network, account, id)
    ) WITHOUT ROWID;
    -- A folder: of chats (Telegram, membership on the conversation) or of Spaces (Discord,
    -- `spaces` as ',a,b,' in order). `pinned` is the folder's own pinned chats, in order.
    CREATE TABLE folder (
        network  TEXT NOT NULL,
        account  TEXT NOT NULL,
        id       TEXT NOT NULL,
        name     TEXT NOT NULL DEFAULT '',
        position INTEGER NOT NULL DEFAULT 0,
        color    INTEGER,
        spaces   TEXT NOT NULL DEFAULT '',
        pinned   TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (network, account, id)
    ) WITHOUT ROWID;
    -- A Group of the protocol: a category or sidebar section of one Space.
    CREATE TABLE section (
        network   TEXT NOT NULL,
        account   TEXT NOT NULL,
        space     TEXT NOT NULL,
        id        TEXT NOT NULL,
        name      TEXT NOT NULL,
        position  INTEGER NOT NULL DEFAULT 0,
        collapsed INTEGER NOT NULL DEFAULT 0,
        kind      TEXT NOT NULL DEFAULT 'section',
        muted     INTEGER NOT NULL DEFAULT 0,
        unread_only INTEGER NOT NULL DEFAULT 0,
        emoji     TEXT NOT NULL DEFAULT '',
        sort      TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (network, account, space, id)
    ) WITHOUT ROWID;
    CREATE TABLE conversation (
        network   TEXT NOT NULL,
        account   TEXT NOT NULL,
        id        TEXT NOT NULL,
        kind      TEXT NOT NULL,
        title     TEXT NOT NULL,
        space     TEXT NOT NULL DEFAULT '',
        section   TEXT NOT NULL DEFAULT '',
        position  INTEGER NOT NULL DEFAULT 0,
        avatar    TEXT NOT NULL DEFAULT '',
        peer      TEXT NOT NULL DEFAULT '',
        call      TEXT NOT NULL DEFAULT 'none',
        -- A voice channel's occupant limit, 0 when it has none.
        voice_limit INTEGER NOT NULL DEFAULT 0,
        -- The adapter wants it in the Inbox whatever its kind.
        listed    INTEGER NOT NULL DEFAULT 0,
        unread    INTEGER NOT NULL DEFAULT 0,
        mentions  INTEGER NOT NULL DEFAULT 0,
        muted     INTEGER NOT NULL DEFAULT 0,
        starred   INTEGER NOT NULL DEFAULT 0,
        -- The read marker: the newest message read here or on another device.
        last_read TEXT NOT NULL DEFAULT '',
        preview   TEXT NOT NULL DEFAULT '',
        updated   INTEGER NOT NULL DEFAULT 0,
        -- When the user last opened it, for retention.
        opened    INTEGER NOT NULL DEFAULT 0,
        -- Set while a Space's tree is being replaced; rows still set afterwards are gone.
        stale     INTEGER NOT NULL DEFAULT 0,
        topic     TEXT NOT NULL DEFAULT '',
        -- A thread's parent conversation and the message there that started it.
        parent    TEXT NOT NULL DEFAULT '',
        root      TEXT NOT NULL DEFAULT '',
        read_only INTEGER NOT NULL DEFAULT 0,
        private   INTEGER NOT NULL DEFAULT 0,
        -- What the user typed and did not send. Local.
        draft     TEXT NOT NULL DEFAULT '',
        -- How the network files it: folder ids as ',a,b,', archived, its pin order (NULL: not
        -- pinned), hidden, a followed thread. Written only when the adapter says (`Filing`).
        folders   TEXT NOT NULL DEFAULT '',
        archived  INTEGER NOT NULL DEFAULT 0,
        pin       INTEGER,
        hidden    INTEGER NOT NULL DEFAULT 0,
        followed  INTEGER NOT NULL DEFAULT 0,
        bot       INTEGER NOT NULL DEFAULT 0,
        meeting   INTEGER NOT NULL DEFAULT 0,
        special   TEXT NOT NULL DEFAULT 'none',
        mark      TEXT NOT NULL DEFAULT '',
        opted_out INTEGER NOT NULL DEFAULT 0,
        -- When it last mentioned me: the Inbox keeps a channel a day after that.
        noticed   INTEGER NOT NULL DEFAULT 0,
        -- The newest message's sender, whether it was mine, and its id.
        preview_from TEXT NOT NULL DEFAULT '',
        preview_mine INTEGER NOT NULL DEFAULT 0,
        preview_id   TEXT NOT NULL DEFAULT '',
        -- A preview may be all that was fetched of its message (a forum's dialog line).
        preview_expires INTEGER,
        -- The newest of my messages the other side has read, and has received.
        seen_to   TEXT NOT NULL DEFAULT '',
        delivered_to TEXT NOT NULL DEFAULT '',
        -- End-to-end encrypted or not, where the network says: 'unknown', 'plain', 'end_to_end'.
        encryption TEXT NOT NULL DEFAULT 'unknown',
        -- Telegram's own topic color for a forum topic row (a palette index), never absent for
        -- a topic and always empty for anything else.
        icon INTEGER,
        max_file_bytes INTEGER NOT NULL DEFAULT 0,
        read_only_reason TEXT NOT NULL DEFAULT '',
        spam INTEGER NOT NULL DEFAULT 0,
        rights INTEGER NOT NULL DEFAULT 0,
        disappearing INTEGER,
        moderate INTEGER NOT NULL DEFAULT 0,
        can_pin INTEGER NOT NULL DEFAULT 0,
        joined INTEGER NOT NULL DEFAULT 1,
        call_video INTEGER NOT NULL DEFAULT 0,
        -- A forum post's card: tag ids as ',a,b,', counts, the first message's picture, its
        -- strongest reaction, and who started it. Written by the post list, not by a thread row.
        tags TEXT NOT NULL DEFAULT '',
        message_count INTEGER NOT NULL DEFAULT 0,
        total_message_sent INTEGER NOT NULL DEFAULT 0,
        thumbnail TEXT NOT NULL DEFAULT '',
        reaction TEXT NOT NULL DEFAULT '',
        owner TEXT NOT NULL DEFAULT '',
        shared INTEGER NOT NULL DEFAULT 0,
        unread_reactions INTEGER NOT NULL DEFAULT 0,
        slowmode_seconds INTEGER NOT NULL DEFAULT 0,
        locked INTEGER NOT NULL DEFAULT 0,
        age_restricted INTEGER NOT NULL DEFAULT 0,
        voice_notes_forbidden TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (network, account, id)
    ) WITHOUT ROWID;
    CREATE INDEX conversation_threads ON conversation (network, account, parent) WHERE parent != '';
    CREATE INDEX conversation_recent ON conversation (updated DESC);
    CREATE INDEX conversation_tree ON conversation (network, account, space, position);
    CREATE INDEX conversation_preview_expires ON conversation (preview_expires) WHERE preview_expires IS NOT NULL;
    CREATE TABLE message (
        network      TEXT NOT NULL,
        account      TEXT NOT NULL,
        conversation TEXT NOT NULL,
        id           TEXT NOT NULL,
        sent         INTEGER NOT NULL,
        text         TEXT NOT NULL,
        -- 0 on the network, 1 pending, 2 failed.
        pending      INTEGER NOT NULL DEFAULT 0,
        client_id    TEXT,
        -- Unix seconds when the message's own timer (Telegram's ttl_period) makes it leave the
        -- store, whether the account is online or not. NULL: it does not run out on its own.
        expires      INTEGER,
        -- Tiny's post order. 0 where the network has none, and on a send still on its way.
        -- An encrypted message shares its minute and a plaintext message its second, so this
        -- is what keeps a burst in the order it was posted. The id is not that order.
        seq          INTEGER NOT NULL DEFAULT 0,
        -- 1 when `outgoing` is true and `reactions` is non-empty, for indexed Inbox Activity checks.
        reacted_mine INTEGER NOT NULL DEFAULT 0,
        -- The rest of the message as the protocol's JSON: sender, ranges, attachments, link
        -- previews, reactions, reply, thread summary, flags.
        body         TEXT NOT NULL,
        PRIMARY KEY (network, account, conversation, id)
    ) WITHOUT ROWID;
    CREATE INDEX message_by_time ON message (network, account, conversation, sent);
    CREATE INDEX message_unsent ON message (pending) WHERE pending != 0;
    CREATE INDEX message_expires ON message (expires) WHERE expires IS NOT NULL;
    CREATE INDEX message_client_id ON message (network, account, conversation, client_id) WHERE client_id IS NOT NULL;
    CREATE INDEX message_reacted_mine ON message (network, account, conversation) WHERE reacted_mine = 1;
    -- Earlier wordings, only where a network's own history was stored. A live edit does not write here.
    CREATE TABLE revision (
        network      TEXT NOT NULL,
        account      TEXT NOT NULL,
        conversation TEXT NOT NULL,
        message      TEXT NOT NULL,
        at           INTEGER NOT NULL,
        text         TEXT NOT NULL,
        PRIMARY KEY (network, account, conversation, message, at)
    ) WITHOUT ROWID;
    CREATE TABLE person (
        network  TEXT NOT NULL,
        account  TEXT NOT NULL,
        id       TEXT NOT NULL,
        name     TEXT NOT NULL,
        handle   TEXT NOT NULL DEFAULT '',
        avatar   TEXT NOT NULL DEFAULT '',
        bot      INTEGER NOT NULL DEFAULT 0,
        status   TEXT NOT NULL DEFAULT '',
        -- The relationship: friend, pending either way, blocked, contact. 'none' is merely seen.
        relation TEXT NOT NULL DEFAULT 'none',
        -- Opens the person in the network's own app.
        link     TEXT NOT NULL DEFAULT '',
        title    TEXT NOT NULL DEFAULT '',
        utc_offset INTEGER,
        mark     TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (network, account, id)
    ) WITHOUT ROWID;
    CREATE INDEX person_by_name ON person (name COLLATE NOCASE);
    -- A file the network can serve. `path` is set once it is on disk.
    CREATE TABLE media (
        network TEXT NOT NULL,
        account TEXT NOT NULL,
        id      TEXT NOT NULL,
        kind    TEXT NOT NULL,
        width   INTEGER NOT NULL DEFAULT 0,
        height  INTEGER NOT NULL DEFAULT 0,
        bytes   INTEGER NOT NULL DEFAULT 0,
        url     TEXT NOT NULL DEFAULT '',
        path    TEXT,
        used    INTEGER NOT NULL DEFAULT 0,
        -- Why the last fetch failed. Nothing fetches it again while this is set.
        failed  TEXT,
        -- The longest side, in pixels, of the variant `url` names. 0: the address the file was
        -- registered with, whose size is its `width` and `height`.
        size    INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (network, account, id)
    ) WITHOUT ROWID;
    CREATE INDEX media_on_disk ON media (used) WHERE path IS NOT NULL;
    -- The same picture at other sizes, for a screen that draws it larger than it was registered.
    CREATE TABLE media_variant (
        network TEXT NOT NULL,
        account TEXT NOT NULL,
        id      TEXT NOT NULL,
        size    INTEGER NOT NULL,
        url     TEXT NOT NULL,
        PRIMARY KEY (network, account, id, size)
    ) WITHOUT ROWID;
    -- Whatever an adapter looked up once and should not ask for again.
    CREATE TABLE name (
        network TEXT NOT NULL,
        account TEXT NOT NULL,
        id      TEXT NOT NULL,
        value   TEXT NOT NULL,
        PRIMARY KEY (network, account, id)
    ) WITHOUT ROWID;";

/// The number a row shows (`Conversation::badge`), as SQL over `conversation c`. A bot, an
/// archived chat count only mentions; a request, a hidden row and a muted row count nothing
/// here — muted is quiet on the rail, whatever waits inside it (`polish/03` §6). A row's live
/// waiting join requests are never stored, so they are not in it either.
const ATTENTION: &str = "CASE WHEN c.special = 'request' OR c.hidden OR c.muted THEN 0
                              WHEN c.kind IN ('direct', 'group') AND NOT c.bot AND NOT c.archived
                              THEN max(c.unread, c.mentions) ELSE c.mentions END";

/// Every column of a row, for the lists. A row's marks (`seen`, `delivered`) are about my newest
/// message, the one `preview_id` names. The receipt is for that same message; or, for an id that
/// carries its own order, for an id at or after it; or, for a UUID (Tiny), for a message the
/// store places at or after it by time and then sequence, the order of [`PLACE`], when it holds
/// both. A UUID the store does not hold cannot be placed, so it names nothing but itself.
const CONVERSATION: &str = "
    SELECT c.network, c.account, c.id, c.kind, c.title, c.space, c.section, c.position, c.peer,
           c.unread, c.mentions, c.muted, c.starred, c.preview, c.updated, c.last_read, c.call,
           m.id, m.kind, m.width, m.height, m.bytes, m.path, m.failed,
           COALESCE(s.name, ''), COALESCE(g.name, ''), c.topic, c.parent, c.root,
           c.read_only, c.private, c.draft,
           c.folders, c.archived, c.pin, c.hidden, c.followed, c.bot, c.meeting, c.special, c.mark,
           c.opted_out, c.preview_from, c.preview_mine,
           (c.preview_mine AND c.seen_to != '' AND CASE
                 WHEN c.seen_to = c.preview_id THEN 1
                 WHEN c.seen_to GLOB '????????-????-????-????-????????????' THEN EXISTS (
                     SELECT 1 FROM message r
                      WHERE r.network = c.network AND r.account = c.account AND r.conversation = c.id
                        AND r.id = c.seen_to
                        AND (r.sent, coalesce(json_extract(r.body, '$.sent_subsec_millis'), 0), (r.seq = 0), r.seq)
                         >= (SELECT p.sent, coalesce(json_extract(p.body, '$.sent_subsec_millis'), 0), (p.seq = 0), p.seq
                               FROM message p
                              WHERE p.network = c.network AND p.account = c.account AND p.conversation = c.id
                                AND p.id = c.preview_id))
                 ELSE (length(c.seen_to), c.seen_to) >= (length(c.preview_id), c.preview_id) END),
           (c.updated > 0 AND c.updated < CAST(strftime('%s', 'now') AS INTEGER) - 2592000 AND c.unread = 0 AND c.mentions = 0
            AND NOT c.starred AND c.draft = ''),
           (c.preview_mine AND c.delivered_to != '' AND CASE
                 WHEN c.delivered_to = c.preview_id THEN 1
                 WHEN c.delivered_to GLOB '????????-????-????-????-????????????' THEN EXISTS (
                     SELECT 1 FROM message r
                      WHERE r.network = c.network AND r.account = c.account AND r.conversation = c.id
                        AND r.id = c.delivered_to
                        AND (r.sent, coalesce(json_extract(r.body, '$.sent_subsec_millis'), 0), (r.seq = 0), r.seq)
                         >= (SELECT p.sent, coalesce(json_extract(p.body, '$.sent_subsec_millis'), 0), (p.seq = 0), p.seq
                               FROM message p
                              WHERE p.network = c.network AND p.account = c.account AND p.conversation = c.id
                                AND p.id = c.preview_id))
                 ELSE (length(c.delivered_to), c.delivered_to) >= (length(c.preview_id), c.preview_id) END),
           (c.preview_mine AND EXISTS (SELECT 1 FROM message f WHERE f.network = c.network AND f.account = c.account
                                         AND f.conversation = c.id AND f.id = c.preview_id AND f.pending = 1)),
           c.voice_limit, c.encryption, c.icon, c.max_file_bytes, c.read_only_reason, c.spam, c.rights, c.disappearing, c.moderate, c.can_pin, c.joined, c.call_video,
           c.tags, c.message_count, c.total_message_sent, c.reaction, c.owner, c.shared, c.unread_reactions,
           th.id, th.kind, th.width, th.height, th.bytes, th.path, th.failed, c.slowmode_seconds, c.locked, c.age_restricted, c.voice_notes_forbidden
    FROM conversation c
    LEFT JOIN media m ON m.network = c.network AND m.account = c.account AND m.id = c.avatar
    LEFT JOIN media th ON th.network = c.network AND th.account = c.account AND th.id = c.thumbnail AND c.thumbnail != ''
    LEFT JOIN space s ON s.network = c.network AND s.account = c.account AND s.id = c.space
    LEFT JOIN section g ON g.network = c.network AND g.account = c.account AND g.space = c.space
                       AND g.id = c.section";

/// Which rows the Inbox holds at all, as SQL over `conversation c` (`Request::Inbox` says it in
/// words).
const IN_INBOX: &str = "(NOT c.hidden AND c.special != 'request'
     AND (c.kind IN ('direct', 'group') OR c.starred OR c.listed OR c.mentions > 0 OR c.noticed >= CAST(strftime('%s', 'now') AS INTEGER) - 86400)
     AND (c.updated > 0 OR c.starred OR c.draft != '')
     AND (NOT c.archived OR c.mentions > 0 OR c.starred)
     AND (c.updated >= CAST(strftime('%s', 'now') AS INTEGER) - 2592000 OR c.starred OR c.unread > 0 OR c.mentions > 0 OR c.draft != ''
          OR EXISTS (SELECT 1 FROM message f WHERE f.network = c.network AND f.account = c.account
                        AND f.conversation = c.id AND f.pending = 2)))";
/// The Inbox filters. Unread and Mentions are different questions: what have I not seen, and
/// who is waiting on me. A bot's or an archived chat's plain unread is neither.
const IS_UNREAD: &str = "(((c.unread > 0 AND NOT c.bot AND NOT c.archived) OR c.mentions > 0) AND NOT c.muted)";
const IS_MENTION: &str = "(c.mentions > 0)";
const IS_APP: &str = "(c.bot AND c.unread > 0)";
/// The fallback Activity list (`InboxFilter::Activity`) shows any unmuted conversation with
/// mentions, an unread followed thread, unread reactions, or a reaction on one of my messages.
/// The Activity badge (`IS_ACTIVITY_BADGE`) counts only unread reactions so a read reaction does
/// not leave a sticky badge on networks that never populate `unread_reactions`.
const IS_ACTIVITY: &str = "(NOT c.muted AND (c.mentions > 0 OR (c.kind = 'thread' AND c.followed AND c.unread > 0) OR c.unread_reactions > 0 OR EXISTS (SELECT 1 FROM message m WHERE m.network = c.network AND m.account = c.account AND m.conversation = c.id AND m.reacted_mine = 1)))";
const IS_ACTIVITY_BADGE: &str = "(NOT c.muted AND (c.mentions > 0 OR (c.kind = 'thread' AND c.followed AND c.unread > 0) OR c.unread_reactions > 0))";

const PERSON: &str = "
    SELECT p.network, p.account, p.id, p.name, p.handle, p.bot, p.relation, p.status, p.link,
           m.id, m.kind, m.width, m.height, m.bytes, m.path, m.failed,
           p.title, p.utc_offset, p.mark
    FROM person p
    LEFT JOIN media m ON m.network = p.network AND m.account = p.account AND m.id = p.avatar";

/// One message's place. Time including private milliseconds, then whether it has no server sequence (those sit after the
/// sequenced rows at that same time), then the sequence, then id, shorter first so a numeric
/// id still sorts as a number. [`Message::rank`] is the same order.
/// Select-list form of the place. The comparison is `{PLACE} < (SELECT {PLACE_TERMS} ...)`.
/// Selecting `{PLACE}` itself is one column, and SQLite answers "row value misused".
const PLACE_TERMS: &str = "sent, coalesce(json_extract(body, '$.sent_subsec_millis'), 0), (seq = 0), seq, length(id), id";
const PLACE: &str = "(sent, coalesce(json_extract(body, '$.sent_subsec_millis'), 0), (seq = 0), seq, length(id), id)";
/// Messages in the order they are read. The newest-first form is the reverse of [`PLACE`],
/// so a page read that way and then reversed matches the oldest-first form.
const NEWEST_FIRST: &str = "ORDER BY sent DESC, coalesce(json_extract(body, '$.sent_subsec_millis'), 0) DESC, (seq = 0) DESC, seq DESC, length(id) DESC, id DESC";
const OLDEST_FIRST: &str = "ORDER BY sent, coalesce(json_extract(body, '$.sent_subsec_millis'), 0), (seq = 0), seq, length(id), id";
/// [`NEWEST_FIRST`] for a search, which aliases `message` as `m` and joins tables that have an
/// `id` of their own, so the order has to say whose column it means.
const NEWEST_FIRST_M: &str = "ORDER BY m.sent DESC, coalesce(json_extract(m.body, '$.sent_subsec_millis'), 0) DESC, (m.seq = 0) DESC, m.seq DESC, length(m.id) DESC, m.id DESC";

pub struct Store {
    db: Connection,
}

/// A channel's read state from a server snapshot. A missing newest id leaves the preview alone.
pub(crate) struct ChannelCounts {
    pub id: String,
    pub unread: u32,
    pub mentions: u32,
    pub last_read: Option<String>,
    pub updated: i64,
    pub newest: Option<String>,
}

/// What an adapter knows about a conversation. Unread state, the preview and what the user did
/// locally (starred) are not here: writing a row never disturbs them.
#[derive(Debug, Clone)]
pub struct ConversationRow {
    pub id: String,
    pub kind: ConversationKind,
    pub title: String,
    pub space: Option<String>,
    pub group: Option<String>,
    /// Orders the whole Space from top to bottom, groups included: a conversation comes after
    /// every row with a lower position whatever group either is in.
    pub position: i32,
    /// The id of a registered [`MediaFile`].
    pub avatar: Option<String>,
    pub peer: Option<String>,
    pub call: CallSupport,
    /// The other side supports video calls (Telegram's `video_calls_available`).
    pub call_video: bool,
    /// Marked age-restricted / NSFW by the network (Discord `nsfw`, inherited by threads).
    pub age_restricted: bool,
    /// The most who may be in a voice channel at once, 0 when it has none.
    pub limit: u32,
    /// Show it in the Inbox even though it is a channel nobody mentioned me in.
    pub listed: bool,
    /// One line on what it is for. Cut to 300 characters.
    pub topic: String,
    /// For a `Thread`: the conversation it hangs off and the message there that started it. A
    /// thread that names its parent stays through a tree replacement and goes when its parent
    /// goes, or when its first message has aged out and nobody opened it since.
    pub parent: Option<String>,
    pub root: Option<String>,
    /// We may read it but not post.
    pub read_only: bool,
    pub private: bool,
    /// Shared channel across teams or organizations (Teams `channelType == 2`).
    pub shared: bool,
    /// End-to-end encrypted or not, where the network says.
    pub encryption: protocol::Encryption,
    /// The other side is a bot or app.
    pub bot: bool,
    /// A meeting's chat.
    pub meeting: bool,
    pub special: Special,
    pub mark: Option<Mark>,
    /// Not opted in to (Discord's "show all channels" off).
    pub opted_out: bool,
    /// Telegram's own topic color for a forum topic row (a palette index), `None`
    /// otherwise.
    pub icon: Option<i32>,
    /// Per-conversation upload limit in bytes (0: use account default).
    pub max_file_bytes: u64,
    /// Why this conversation is read-only (empty uses the default sentence).
    pub read_only_reason: String,
    /// Flagged as spam by the network (e.g. Discord spam message request).
    pub spam: bool,
    /// Per-conversation moderation and management rights for this account.
    pub rights: protocol::ConversationRights,
    /// Disappearing-messages timer in seconds (`None` leaves stored value unchanged on upsert).
    pub disappearing: Option<u32>,
    /// This account may delete other members' messages in this conversation.
    pub moderate: bool,
    /// This account may pin and unpin messages in this conversation.
    pub can_pin: bool,
    /// Whether this account has joined the conversation (`false` for an unjoined channel preview).
    pub joined: bool,
    /// Slowmode interval in seconds (`0` when off). Exemption is `rights.slowmode_exempt`.
    pub slowmode_seconds: u32,
    /// Thread is locked by a moderator (Discord `thread_metadata.locked`).
    pub locked: bool,
    /// Why voice and round video messages are not allowed here (empty when allowed).
    pub voice_notes_forbidden: String,
    /// How the network files it. `None` leaves what is stored, so a tree that does not know
    /// (a Slack tree reload) never undoes a pin or a follow; `Some` replaces it.
    pub filing: Option<Filing>,
}

/// Where the network files a conversation: folders, archive, pin, hidden, followed. Written
/// with the row (`ConversationRow::filing`) or alone (`Context::filing`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filing {
    /// Folder ids, at most 32.
    pub folders: Vec<String>,
    pub archived: bool,
    /// Its place among the network's pins, lowest first. `None`: not pinned.
    pub pin: Option<i32>,
    pub hidden: bool,
    pub followed: bool,
}

/// What a forum post's card shows beyond the conversation row. The post list writes it. A thread
/// update that does not know these leaves them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostCard {
    pub tags: Vec<String>,
    pub message_count: u32,
    pub total_message_sent: u32,
    /// A media id already registered, or empty.
    pub thumbnail: String,
    pub reaction: String,
    pub owner: String,
}

/// One folder as an adapter reports it. chatd counts what is in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderRow {
    pub id: String,
    pub name: String,
    pub position: i32,
    pub color: Option<u32>,
    /// The Spaces it holds, in order (Discord server folders).
    pub spaces: Vec<String>,
    /// Its own pinned chats, in order (Telegram).
    pub pinned: Vec<String>,
}

/// What a person's row says beyond `PersonRow`, as the network tells it: kept with the person.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonDetails {
    pub title: String,
    pub utc_offset: Option<i32>,
    pub mark: Option<Mark>,
}

/// The newest message as a line, for a network whose list says only that (Teams' chat list).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviewLine {
    pub id: String,
    pub text: String,
    /// Who said it. Ignored when `mine`.
    pub sender: String,
    pub mine: bool,
    /// Unix seconds.
    pub sent: i64,
    /// The message's own timer, even when only its sidebar line was fetched.
    pub expires_at: Option<i64>,
}

/// As stored: folder and Space ids never hold the comma that separates them.
fn id_list(ids: &[String], limit: usize) -> String {
    let kept: Vec<String> = ids.iter().take(limit).map(|id| id.replace(',', "")).filter(|id| !id.is_empty()).collect();
    if kept.is_empty() {
        return String::new();
    }
    format!(",{},", kept.join(","))
}

fn from_id_list(stored: &str) -> Vec<String> {
    stored.split(',').filter(|id| !id.is_empty()).map(str::to_owned).collect()
}

impl ConversationRow {
    pub fn new(id: impl Into<String>, kind: ConversationKind, title: impl Into<String>) -> Self {
        ConversationRow {
            id: id.into(),
            kind,
            title: title.into(),
            space: None,
            group: None,
            position: 0,
            avatar: None,
            peer: None,
            call: CallSupport::None,
            call_video: false,
            age_restricted: false,
            limit: 0,
            listed: false,
            topic: String::new(),
            parent: None,
            root: None,
            read_only: false,
            private: false,
            shared: false,
            encryption: protocol::Encryption::Unknown,
            bot: false,
            meeting: false,
            special: Special::None,
            mark: None,
            opted_out: false,
            filing: None,
            icon: None,
            max_file_bytes: 0,
            read_only_reason: String::new(),
            spam: false,
            rights: protocol::ConversationRights::default(),
            disappearing: None,
            moderate: false,
            can_pin: false,
            joined: true,
            slowmode_seconds: 0,
            locked: false,
            voice_notes_forbidden: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpaceRow {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub position: i32,
}

#[derive(Debug, Clone, Default)]
pub struct PersonRow {
    pub id: String,
    pub name: String,
    pub handle: String,
    pub avatar: Option<String>,
    pub bot: bool,
    pub status: String,
    /// Opens the person in the network's own app. Empty when the network has no such link.
    pub link: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    pub key: AccountKey,
    pub name: String,
    pub me: String,
    pub attention: u32,
    pub unread: bool,
    /// Our own picture, once the adapter recorded us as a person.
    pub avatar: Option<MediaFile>,
}

/// What `ingest` did with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    New,
    /// It was there and is different now: an edit, a reaction, a link preview arriving.
    Updated,
    /// It was there, identical. Nothing to tell the shell.
    Same,
}

/// A Space's groups and one page of its conversations.
pub struct Tree {
    pub groups: Vec<Group>,
    pub conversations: Vec<Conversation>,
    /// How many conversations the Space holds in all.
    pub total: u32,
}

pub struct MessagePage {
    pub messages: Vec<Message>,
    pub last_read: Option<String>,
    pub older: bool,
    pub newer: bool,
}

/// A file on disk, for the media cache's eviction.
pub struct OnDisk {
    pub account: AccountKey,
    pub id: String,
    pub path: String,
    pub bytes: u64,
}

/// SQL that leaves these accounts out of a conversation query. An id has to be the same shape a
/// session account is allowed to have; anything else is skipped rather than written into SQL.
fn not_these(hidden: &[AccountKey]) -> String {
    let parts: Vec<String> = hidden
        .iter()
        .filter(|account| {
            let id = account.account.as_str();
            !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        })
        .map(|account| format!("(c.network = '{}' AND c.account = '{}')", word(&account.network), account.account))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" AND NOT ({})", parts.join(" OR "))
    }
}

/// How an enum is spelled on the wire, which is also how it is stored.
fn word<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(word)) => word,
        _ => String::new(),
    }
}

/// Discord snowflakes, Telegram integer ids and Slack timestamps of one width all sort this
/// way: a longer id is newer, and equal lengths compare as text.
pub(crate) fn id_is_ahead(newer: &str, older: &str) -> bool {
    (newer.len(), newer) > (older.len(), older)
}

/// Tiny message ids are UUIDs. They are all one length, and text order is not time order.
fn is_uuid(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && id.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// A network's stored word, or `None` for one this build does not know.
fn network_of(word: &str) -> Option<protocol::Network> {
    serde_json::from_value(serde_json::Value::String(word.to_owned())).ok()
}

fn from_word<T: DeserializeOwned>(word: String) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(word))
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))
}

/// SQL `IN (...)` list of the networks this build knows, derived from [`Network::ALL`].
/// Used in cross-network queries so rows left behind by a newer build never starve `LIMIT`s,
/// fail row mapping, inflate counts, or get deleted by retention/expiry sweeps.
fn known_networks_sql() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let words: Vec<String> = Network::ALL
            .iter()
            .map(|network| {
                let name = network.word();
                debug_assert!(name.bytes().all(|byte| byte.is_ascii_lowercase()));
                format!("'{name}'")
            })
            .collect();
        format!("({})", words.join(", "))
    })
}

/// A network this build does not know, from a row a newer build stored. The row is left out of
/// what is read, and logged once per name (up to a cap), so it cannot take the other networks down
/// with it.
fn known_network(mut word: String) -> Option<Network> {
    const LOGGED_CAP: usize = 64;
    const NAME_CAP: usize = 32;
    static LOGGED: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    let known = network_of(&word);
    if known.is_none() {
        clip(&mut word, NAME_CAP);
        let mut logged = LOGGED
            .get_or_init(|| std::sync::Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if logged.len() < LOGGED_CAP && logged.insert(word.clone()) {
            tracing::warn!("chatd: the store holds rows of a network this build does not know ({word}); they are left out");
        }
    }
    known
}

/// The files (and thumbnails, previews, transcripts, and variants) of the attachments of the
/// messages `filter` picks, as `(network, account, id)`. Asked before those messages go, for
/// [`unname_files`].
fn attachment_files(db: &Connection, filter: &str, args: impl rusqlite::Params) -> rusqlite::Result<Vec<(String, String, String)>> {
    db.prepare(&format!(
        "SELECT DISTINCT message.network, message.account, json_extract(j.value, part.path)
           FROM message, json_each(message.body, '$.attachments') j,
                (SELECT '$.file.id' AS path
                 UNION ALL SELECT '$.thumb.id'
                 UNION ALL SELECT '$.preview.id'
                 UNION ALL SELECT '$.transcript.file.id') part
          WHERE {filter} AND json_extract(j.value, part.path) IS NOT NULL
         UNION
         SELECT DISTINCT message.network, message.account, json_extract(v.value, '$.id')
           FROM message, json_each(message.body, '$.attachments') j,
                json_each(j.value, '$.variants') v
          WHERE {filter} AND json_extract(v.value, '$.id') IS NOT NULL"
    ))?
    .query_map(args, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
    .collect()
}

/// A message that is gone takes its decrypted attachments with it: of `files`, those no
/// message left in the account names lose their place on disk. Returns the paths to delete
/// once the change is written.
fn unname_files(db: &Connection, files: &[(String, String, String)]) -> rusqlite::Result<Vec<String>> {
    let mut paths = Vec::new();
    for (network, account, id) in files {
        // The body is the protocol's JSON, so a file is named in exactly this form.
        let naming = format!("\"id\":{}", serde_json::to_string(id).map_err(broken)?);
        let named: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM message WHERE network = ?1 AND account = ?2 AND instr(body, ?3) > 0)",
            params![network, account, naming],
            |row| row.get(0),
        )?;
        if named {
            continue;
        }
        let key = params![network, account, id];
        let path: Option<String> = db.query_row("SELECT path FROM media WHERE network = ?1 AND account = ?2 AND id = ?3", key, |row| row.get(0)).optional()?.flatten();
        db.execute("UPDATE media SET path = NULL WHERE network = ?1 AND account = ?2 AND id = ?3", key)?;
        paths.extend(path);
    }
    Ok(paths)
}

/// Deletes what [`unname_files`] returned. Only the media cache's own files: a file the user
/// sent from their own folder stays where it is. Also removes any hard-linked copy created by
/// the GUI under `support_dir/open/<fnv(path)>/` so opened attachments do not outlive the message.
fn delete_cached(paths: Vec<String>, cache: &Path) {
    let open_dir = protocol::support_dir().join("open");
    for path in paths.iter().filter(|path| Path::new(path).starts_with(cache)) {
        let _ = std::fs::remove_file(path);
        let hash = path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        let _ = std::fs::remove_dir_all(open_dir.join(format!("{hash:016x}")));
    }
}

fn broken(err: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(err))
}

fn some(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn text(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("")
}

/// `%` and `_` mean themselves in what the user typed.
fn like_prefix(query: &str) -> String {
    let mut pattern = String::with_capacity(query.len() + 1);
    for c in query.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

/// The text on one line, cut to a window that starts a little before the first match of
/// `query`, at most 200 characters. Nothing marks the match here; the shell draws that.
pub(crate) fn snippet(text: &str, query: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let needle = query.to_lowercase();
    // A lowercased byte index can sit off a boundary or past the end by a character or two
    // (some letters lowercase to more than one); walking back to one is close enough.
    let mut from = flat.to_lowercase().find(&needle).map_or(0, |at| at.saturating_sub(60)).min(flat.len());
    while from > 0 && !flat.is_char_boundary(from) {
        from -= 1;
    }
    let cut: String = flat[from..].chars().take(200).collect();
    let began = from > 0;
    let ended = flat[from..].chars().count() > 200;
    match (began, ended) {
        (true, true) => format!("...{cut}..."),
        (true, false) => format!("...{cut}"),
        (false, true) => format!("{cut}..."),
        (false, false) => cut,
    }
}

/// The seven `media` columns of a left join, starting at `at`.
fn file_at(row: &Row, at: usize) -> rusqlite::Result<Option<MediaFile>> {
    let Some(id) = row.get::<_, Option<String>>(at)? else {
        return Ok(None);
    };
    Ok(Some(MediaFile {
        id,
        kind: from_word(row.get(at + 1)?)?,
        width: row.get(at + 2)?,
        height: row.get(at + 3)?,
        bytes: row.get::<_, i64>(at + 4)? as u64,
        path: row.get(at + 5)?,
        failed: row.get(at + 6)?,
    }))
}

fn key_at(row: &Row) -> rusqlite::Result<Key> {
    Ok(Key {
        network: from_word(row.get(0)?)?,
        account: row.get(1)?,
        id: row.get(2)?,
    })
}

/// `key_at` for a read that spans networks: None for a row of a network this build does not know.
fn known_key_at(row: &Row) -> rusqlite::Result<Option<Key>> {
    let Some(network) = known_network(row.get(0)?) else {
        return Ok(None);
    };
    Ok(Some(Key { network, account: row.get(1)?, id: row.get(2)? }))
}

fn conversation_from(row: &Row) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        key: key_at(row)?,
        kind: from_word(row.get(3)?)?,
        title: row.get(4)?,
        space: some(row.get(5)?),
        group: some(row.get(6)?),
        position: row.get(7)?,
        peer: some(row.get(8)?),
        unread: row.get(9)?,
        mentions: row.get(10)?,
        muted: row.get(11)?,
        starred: row.get(12)?,
        preview: row.get(13)?,
        updated: row.get(14)?,
        last_read: some(row.get(15)?),
        call: from_word(row.get(16)?)?,
        avatar: file_at(row, 17)?,
        space_title: row.get(24)?,
        group_title: row.get(25)?,
        topic: row.get(26)?,
        parent: some(row.get(27)?),
        root: some(row.get(28)?),
        read_only: row.get(29)?,
        private: row.get(30)?,
        draft: row.get(31)?,
        occupants: None,
        limit: row.get(48)?,
        folders: from_id_list(&row.get::<_, String>(32)?),
        archived: row.get(33)?,
        pin: row.get(34)?,
        hidden: row.get(35)?,
        followed: row.get(36)?,
        bot: row.get(37)?,
        meeting: row.get(38)?,
        special: from_word(row.get(39)?)?,
        mark: mark_from(row.get(40)?)?,
        opted_out: row.get(41)?,
        preview_from: row.get(42)?,
        preview_mine: row.get(43)?,
        seen: row.get(44)?,
        quiet: row.get(45)?,
        delivered: row.get(46)?,
        sending: row.get(47)?,
        encryption: from_word(row.get(49)?)?,
        topic_icon: row.get(50)?,
        max_file_bytes: row.get::<_, i64>(51)? as u64,
        read_only_reason: row.get(52)?,
        spam: row.get(53)?,
        rights: protocol::ConversationRights::from_bits(row.get(54)?),
        disappearing: row.get::<_, Option<i64>>(55)?.and_then(|v| (v > 0).then_some(v as u32)),
        moderate: row.get(56)?,
        can_pin: row.get(57)?,
        joined: row.get(58)?,
        call_video: row.get(59)?,
        tags: from_id_list(&row.get::<_, String>(60)?),
        message_count: row.get(61)?,
        total_message_sent: row.get(62)?,
        reaction: row.get(63)?,
        owner: row.get(64)?,
        shared: row.get(65)?,
        unread_reactions: row.get(66)?,
        thumbnail: file_at(row, 67)?,
        slowmode_seconds: row.get(74)?,
        slowmode_until: None,
        locked: row.get(75)?,
        age_restricted: row.get(76)?,
        voice_notes_forbidden: row.get(77)?,
        pending_requests: 0,
    })
}

fn counts_from(row: &Row) -> rusqlite::Result<InboxCounts> {
    Ok(InboxCounts {
        all: row.get(0)?,
        unread: row.get(1)?,
        mentions: row.get(2)?,
        apps: row.get(3)?,
        activity: row.get(4)?,
    })
}

fn mark_from(word: String) -> rusqlite::Result<Option<Mark>> {
    match word.as_str() {
        "" => Ok(None),
        _ => from_word(word).map(Some),
    }
}

fn mark_word(mark: &Option<Mark>) -> String {
    mark.as_ref().map_or_else(String::new, word)
}

fn person_from(row: &Row) -> rusqlite::Result<Person> {
    Ok(Person {
        key: key_at(row)?,
        name: row.get(3)?,
        handle: row.get(4)?,
        bot: row.get(5)?,
        relation: from_word(row.get(6)?)?,
        status: row.get(7)?,
        link: row.get(8)?,
        presence: Presence::Unknown,
        avatar: file_at(row, 9)?,
        title: row.get(16)?,
        utc_offset: row.get(17)?,
        mark: mark_from(row.get(18)?)?,
        emoji: String::new(),
        emoji_file: None,
        activity: None,
        nickname: String::new(),
        role_color: None,
        role_icon: None,
        role_emoji: None,
    })
}

/// The message as stored: the columns hold what SQL needs, the body holds the rest.
fn message_from(row: &Row) -> rusqlite::Result<Message> {
    let body: String = row.get(2)?;
    let mut message: Message = serde_json::from_str(&body).map_err(broken)?;
    message.id = row.get(0)?;
    message.text = row.get(1)?;
    Ok(message)
}

/// The row's second line: the text, or what was attached, in words.
/// A message in a few words, as a row's preview or a notification shows it.
pub fn preview_text(message: &Message) -> String {
    preview_of(message)
}

/// The text with each spoiler range replaced by the word Spoiler, so a row or a notification
/// does not reveal it. Adjacent spoiler ranges collapse into one word.
pub fn without_spoilers(text: &str, spans: &[protocol::Span]) -> String {
    let mut hidden = vec![false; text.len()];
    for span in spans {
        if !matches!(span.style, protocol::Style::Spoiler) {
            continue;
        }
        let (Ok(start), Ok(end)) = (usize::try_from(span.start), usize::try_from(span.end)) else {
            continue;
        };
        if start < end && end <= text.len() && text.is_char_boundary(start) && text.is_char_boundary(end) {
            hidden[start..end].fill(true);
        }
    }
    if !hidden.contains(&true) {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut at = 0;
    let mut open = false;
    while at < text.len() {
        let ch = text[at..].chars().next().unwrap_or(' ');
        let width = ch.len_utf8();
        if hidden[at] {
            if !open {
                out.push_str("Spoiler");
                open = true;
            }
        } else {
            open = false;
            out.push(ch);
        }
        at += width;
    }
    out
}

/// Makes the newest stored message that still says something the row's preview, for a row whose
/// own is gone. With none left the row says nothing; `blank` is then its time, or `None` to
/// leave it where it is in the list.
fn preview_newest(db: &Connection, conversation: &Key, blank: Option<i64>) -> rusqlite::Result<()> {
    let newest = db
        .query_row(
            &format!(
                "SELECT id, text, body FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3
                    AND ifnull(json_extract(body, '$.deleted'), 0) != 1
                  {NEWEST_FIRST} LIMIT 1"
            ),
            params![word(&conversation.network), conversation.account, conversation.id],
            message_from,
        )
        .optional()?;
    let (text, sender, mine, id, sent, expires) = match newest {
        Some(message) => (
            preview_of(&message),
            if message.outgoing { String::new() } else { message.sender.name },
            message.outgoing,
            message.id,
            Some(message.sent),
            message.expires_at,
        ),
        None => (String::new(), String::new(), false, String::new(), blank, None),
    };
    db.execute(
        "UPDATE conversation SET preview = ?4, preview_from = ?5, preview_mine = ?6,
            preview_id = ?7, updated = ifnull(?8, updated), preview_expires = ?9
          WHERE network = ?1 AND account = ?2 AND id = ?3",
        params![word(&conversation.network), conversation.account, conversation.id, text, sender, mine, id, sent, expires],
    )?;
    Ok(())
}

/// The message `id` was deleted: a row that previews it shows the one before. True if it did.
fn unpreview(db: &Connection, conversation: &Key, id: &str) -> rusqlite::Result<bool> {
    let shown = db
        .prepare_cached("SELECT 1 FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3 AND preview_id = ?4")?
        .exists(params![word(&conversation.network), conversation.account, conversation.id, id])?;
    if shown {
        preview_newest(db, conversation, None)?;
    }
    Ok(shown)
}

fn preview_of(message: &Message) -> String {
    if !message.text.is_empty() {
        return without_spoilers(&message.text, &message.spans).chars().take(120).collect();
    }
    if let Some(poll) = &message.poll {
        return format!("Poll: {}", poll.question).chars().take(120).collect();
    }
    let Some(first) = message.attachments.first() else {
        if let Some(contact) = message.contacts.first() {
            let label = if contact.name.trim().is_empty() {
                "Contact".to_owned()
            } else {
                format!("Contact: {}", contact.name.trim())
            };
            return label.chars().take(120).collect();
        }
        return match &message.card {
            Some(card) if !card.title.is_empty() => card.title.chars().take(120).collect(),
            Some(card) if !card.text.is_empty() => card.text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(120).collect(),
            _ => String::new(),
        };
    };
    let count = message.attachments.len();
    let all = |kind: MediaKind| message.attachments.iter().all(|attachment| attachment.file.kind == kind);
    let words = |one: &str, many: &str| if count == 1 { one.to_owned() } else { format!("{count} {many}") };
    if first.sticker {
        "Sticker".to_owned()
    } else if !first.waveform.is_empty() {
        "Voice message".to_owned()
    } else if all(MediaKind::Image) {
        words("Photo", "photos")
    } else if all(MediaKind::Video) {
        words("Video", "videos")
    } else if all(MediaKind::Gif) {
        words("GIF", "GIFs")
    } else if count == 1 {
        first.name.chars().take(120).collect()
    } else {
        format!("{count} files")
    }
}

/// Threads go with the conversation they hang off.
fn drop_orphan_threads(tx: &Transaction, account: &AccountKey) -> rusqlite::Result<()> {
    let key = params![word(&account.network), account.account];
    let orphans = "SELECT t.id FROM conversation t
          WHERE t.network = ?1 AND t.account = ?2 AND t.parent != '' AND NOT EXISTS
                (SELECT 1 FROM conversation p
                  WHERE p.network = t.network AND p.account = t.account AND p.id = t.parent)";
    tx.execute(
        &format!("DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation IN ({orphans})"),
        key,
    )?;
    tx.execute(
        "DELETE FROM conversation AS t
          WHERE t.network = ?1 AND t.account = ?2 AND t.parent != '' AND NOT EXISTS
                (SELECT 1 FROM conversation p
                  WHERE p.network = t.network AND p.account = t.account AND p.id = t.parent)",
        key,
    )?;
    Ok(())
}

fn upsert_conversation(tx: &Transaction, account: &AccountKey, row: &ConversationRow) -> rusqlite::Result<()> {
    let mut topic = row.topic.lines().next().unwrap_or("").to_owned();
    clip(&mut topic, TOPIC);
    let filing = row.filing.clone().unwrap_or_default();
    let mut statement = tx.prepare_cached(
        "INSERT INTO conversation
             (network, account, id, kind, title, space, section, position, avatar, peer, call, listed,
              topic, parent, root, read_only, private, bot, meeting, special, mark, opted_out,
              folders, archived, pin, hidden, followed, voice_limit, encryption, icon, max_file_bytes, read_only_reason, spam, rights, disappearing, moderate, can_pin, joined, call_video, shared, slowmode_seconds, locked, age_restricted, voice_notes_forbidden)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19,
                 ?20, ?21, ?22, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40, ?41, ?42, ?43, ?44, ?45)
         ON CONFLICT (network, account, id) DO UPDATE SET
             kind = excluded.kind, title = excluded.title, space = excluded.space,
             section = excluded.section, position = excluded.position, avatar = excluded.avatar,
             peer = excluded.peer, call = excluded.call, listed = excluded.listed, stale = 0,
             topic = excluded.topic, parent = excluded.parent, root = excluded.root,
             read_only = excluded.read_only, private = excluded.private, bot = excluded.bot,
             meeting = excluded.meeting, special = excluded.special, mark = excluded.mark,
             opted_out = excluded.opted_out, voice_limit = excluded.voice_limit,
             encryption = CASE WHEN excluded.encryption = 'unknown' THEN encryption ELSE excluded.encryption END,
             icon = excluded.icon,
             max_file_bytes = excluded.max_file_bytes,
             read_only_reason = excluded.read_only_reason,
             spam = excluded.spam,
             rights = CASE WHEN excluded.rights = 0 THEN rights ELSE excluded.rights END,
             disappearing = COALESCE(excluded.disappearing, disappearing),
             moderate = excluded.moderate,
             can_pin = excluded.can_pin,
             joined = excluded.joined,
             call_video = excluded.call_video,
             shared = excluded.shared,
             slowmode_seconds = excluded.slowmode_seconds,
             locked = excluded.locked,
             age_restricted = excluded.age_restricted,
             voice_notes_forbidden = excluded.voice_notes_forbidden,
             folders = CASE WHEN ?23 THEN excluded.folders ELSE folders END,
             archived = CASE WHEN ?23 THEN excluded.archived ELSE archived END,
             pin = CASE WHEN ?23 THEN excluded.pin ELSE pin END,
             hidden = CASE WHEN ?23 THEN excluded.hidden ELSE hidden END,
             followed = CASE WHEN ?23 THEN excluded.followed ELSE followed END",
    )?;
    statement.execute(
        params![
            word(&account.network),
            account.account,
            row.id,
            word(&row.kind),
            row.title,
            text(&row.space),
            text(&row.group),
            row.position,
            text(&row.avatar),
            text(&row.peer),
            word(&row.call),
            row.listed,
            topic,
            text(&row.parent),
            text(&row.root),
            row.read_only,
            row.private,
            row.bot,
            row.meeting,
            word(&row.special),
            mark_word(&row.mark),
            row.opted_out,
            row.filing.is_some(),
            id_list(&filing.folders, FOLDERS_PER_ROW),
            filing.archived,
            filing.pin,
            filing.hidden,
            filing.followed,
            row.limit,
            word(&row.encryption),
            row.icon,
            row.max_file_bytes as i64,
            row.read_only_reason,
            row.spam,
            row.rights.to_bits(),
            row.disappearing.map(i64::from),
            row.moderate,
            row.can_pin,
            row.joined,
            row.call_video,
            row.shared,
            row.slowmode_seconds,
            row.locked,
            row.age_restricted,
            row.voice_notes_forbidden,
        ],
    )?;
    Ok(())
}

/// The user's settings (`protocol::settings`). Not part of the cache: a schema change keeps it,
/// and only sign-out and Reset all delete rows.
const SETTINGS: &str = "
    CREATE TABLE IF NOT EXISTS settings (
        scope TEXT NOT NULL,
        key   TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (scope, key)
    ) WITHOUT ROWID;
";

/// The reminders the user set on messages ("Remind me…"), like `settings` kept apart from the
/// cache: a schema change that rebuilds the tables keeps them, and the drop below names this
/// table so it survives. Created on every open, so no schema version moves for it.
const REMINDERS_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS reminder (
        network      TEXT NOT NULL,
        account      TEXT NOT NULL,
        conversation TEXT NOT NULL,
        message_id   TEXT NOT NULL,
        due          INTEGER NOT NULL,
        created      INTEGER NOT NULL,
        PRIMARY KEY (network, account, conversation, message_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS reminder_due ON reminder (due);
";

/// What an unsent message carries besides its text (`protocol::Outgoing`): the mentions, a
/// poll, silent, the sending line, a subject. The message row holds only what is drawn, so
/// the offline queue and Retry read this to send what the first try did. Created on every
/// open; a row goes with its message (`prune`).
const OUTBOX_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS outbox (
        network      TEXT NOT NULL,
        account      TEXT NOT NULL,
        conversation TEXT NOT NULL,
        client_id    TEXT NOT NULL,
        sent_with    TEXT NOT NULL,
        PRIMARY KEY (network, account, conversation, client_id)
    ) WITHOUT ROWID;
";

/// Each Tiny server's page as last read, as JSON, so it opens before the server answers. Kept
/// through a schema change like `reminder`: a page that no longer reads counts as none.
const TINY_PAGE_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS tiny_page (
        network TEXT NOT NULL,
        account TEXT NOT NULL,
        page    TEXT NOT NULL,
        PRIMARY KEY (network, account)
    ) WITHOUT ROWID;
";

/// The shape of the settings rows. A migration from an older one runs in `migrate_settings`.
const SETTINGS_VERSION: u32 = 1;

/// True when `version` was brought up to [`SCHEMA`] by adding columns. False when the
/// caller should drop the cache and create it again. A shape that is not the real 8 or 9
/// still rebuilds.
fn keep_added_columns(db: &Connection, version: i32) -> rusqlite::Result<bool> {
    if version != 8 && version != 9 && version != 10 {
        return Ok(false);
    }
    if !column(db, "message", "text")? || !column(db, "conversation", "title")? {
        return Ok(false);
    }
    if version == 8 {
        if !column(db, "conversation", "preview_expires")? {
            db.execute_batch("ALTER TABLE conversation ADD COLUMN preview_expires INTEGER")?;
        }
        if !column(db, "message", "expires")? {
            db.execute_batch("ALTER TABLE message ADD COLUMN expires INTEGER")?;
        }
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS conversation_preview_expires ON conversation (preview_expires) WHERE preview_expires IS NOT NULL;
             CREATE INDEX IF NOT EXISTS message_expires ON message (expires) WHERE expires IS NOT NULL;",
        )?;
    }
    if !column(db, "message", "seq")? {
        db.execute_batch("ALTER TABLE message ADD COLUMN seq INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "max_file_bytes")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN max_file_bytes INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "read_only_reason")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN read_only_reason TEXT NOT NULL DEFAULT ''")?;
    }
    if !column(db, "conversation", "spam")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN spam INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "rights")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN rights INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "disappearing")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN disappearing INTEGER")?;
    }
    if !column(db, "conversation", "moderate")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN moderate INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "can_pin")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN can_pin INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "joined")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN joined INTEGER NOT NULL DEFAULT 1")?;
    }
    if !column(db, "conversation", "call_video")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN call_video INTEGER NOT NULL DEFAULT 0")?;
    }
    ensure_post_columns(db)?;
    if !column(db, "conversation", "shared")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN shared INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "unread_reactions")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN unread_reactions INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "slowmode_seconds")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN slowmode_seconds INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "locked")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN locked INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "age_restricted")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN age_restricted INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "voice_notes_forbidden")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN voice_notes_forbidden TEXT NOT NULL DEFAULT ''")?;
    }
    Ok(true)
}

/// Forum-post columns on a cache that is already at [`SCHEMA`]. Adding them does not bump the
/// version: a bump would drop a schema-11 cache, and these have defaults.
fn ensure_post_columns(db: &Connection) -> rusqlite::Result<()> {
    if !column(db, "conversation", "tags")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN tags TEXT NOT NULL DEFAULT ''")?;
    }
    if !column(db, "conversation", "message_count")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN message_count INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "total_message_sent")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN total_message_sent INTEGER NOT NULL DEFAULT 0")?;
    }
    if !column(db, "conversation", "thumbnail")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN thumbnail TEXT NOT NULL DEFAULT ''")?;
    }
    if !column(db, "conversation", "reaction")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN reaction TEXT NOT NULL DEFAULT ''")?;
    }
    if !column(db, "conversation", "owner")? {
        db.execute_batch("ALTER TABLE conversation ADD COLUMN owner TEXT NOT NULL DEFAULT ''")?;
    }
    Ok(())
}

fn column(db: &Connection, table: &str, name: &str) -> rusqlite::Result<bool> {
    let mut info = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = info.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == name {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Store {
    /// Asks SQLite to release idle page-cache memory back to the allocator after bulk syncs.
    pub fn shrink_memory(&self) {
        let _ = self.db.execute_batch("PRAGMA shrink_memory;");
    }

    pub fn open(path: &Path) -> rusqlite::Result<Store> {
        // Owner-only before SQLite creates it, so it never exists with wider rights (Unix), and
        // narrowed if an older build made it wide. SQLite gives `-wal` and `-shm` the file's
        // own mode when it makes them; the ones already there are narrowed below.
        if path != Path::new(":memory:") {
            let _ = protocol::private::touch(path);
        }
        let db = Connection::open(path)?;
        // A 16 MB page cache keeps hot conversation and message B-trees resident across syncs.
        // Under WAL, NORMAL syncs at checkpoints, not at every write: a power cut can undo the
        // last writes to this cache of what the networks hold, and never corrupts it. FULL
        // flushed the disk at every write; on Windows four chatds seeding the demo at once took
        // over a minute that way, and 3 s this way.
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA cache_size = -16384;")?;
        for suffix in ["-wal", "-shm"].into_iter().filter(|_| path != Path::new(":memory:")) {
            let mut side = path.as_os_str().to_owned();
            side.push(suffix);
            protocol::private::tighten_file(Path::new(&side));
        }
        let version: i32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != SCHEMA {
            // 8 and 9 grew by columns. Dropping here blanked every encrypted chat on update,
            // and the server no longer has the opened text to fill back in.
            if !keep_added_columns(&db, version)? {
                let old: Vec<String> = db
                    .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name != 'settings' AND name != 'reminder' AND name != 'tiny_page'")?
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for table in old {
                    db.execute_batch(&format!("DROP TABLE \"{table}\";"))?;
                }
                db.execute_batch(TABLES)?;
            }
            db.execute_batch(&format!("PRAGMA user_version = {SCHEMA};"))?;
        }
        let mut store = Store { db };
        store.migrate_settings()?;
        store.migrate_reminders()?;
        store.db.execute_batch(OUTBOX_TABLE)?;
        store.db.execute_batch(TINY_PAGE_TABLE)?;
        // The revision table is new and must not wipe a cache that is already at this schema.
        store.ensure_revisions()?;
        if !column(&store.db, "conversation", "rights")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN rights INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "disappearing")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN disappearing INTEGER")?;
        }
        if !column(&store.db, "conversation", "moderate")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN moderate INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "can_pin")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN can_pin INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "joined")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN joined INTEGER NOT NULL DEFAULT 1")?;
        }
        if !column(&store.db, "conversation", "call_video")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN call_video INTEGER NOT NULL DEFAULT 0")?;
        }
        ensure_post_columns(&store.db)?;
        if !column(&store.db, "conversation", "shared")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN shared INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "unread_reactions")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN unread_reactions INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "slowmode_seconds")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN slowmode_seconds INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "locked")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN locked INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "age_restricted")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN age_restricted INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "conversation", "voice_notes_forbidden")? {
            store.db.execute_batch("ALTER TABLE conversation ADD COLUMN voice_notes_forbidden TEXT NOT NULL DEFAULT ''")?;
        }
        if !column(&store.db, "space", "can_create_channels")? {
            store.db.execute_batch("ALTER TABLE space ADD COLUMN can_create_channels INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "space", "can_create_invites")? {
            store.db.execute_batch("ALTER TABLE space ADD COLUMN can_create_invites INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "space", "opt_in_channels")? {
            store.db.execute_batch("ALTER TABLE space ADD COLUMN opt_in_channels INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "space", "rights")? {
            store.db.execute_batch("ALTER TABLE space ADD COLUMN rights INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "space", "can_manage_webhooks")? {
            store.db.execute_batch("ALTER TABLE space ADD COLUMN can_manage_webhooks INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "space", "can_manage_guild")? {
            store.db.execute_batch("ALTER TABLE space ADD COLUMN can_manage_guild INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "space", "can_manage_expressions")? {
            store.db.execute_batch("ALTER TABLE space ADD COLUMN can_manage_expressions INTEGER NOT NULL DEFAULT 0")?;
        }
        if !column(&store.db, "section", "emoji")? {
            store.db.execute_batch("ALTER TABLE section ADD COLUMN emoji TEXT NOT NULL DEFAULT ''")?;
        }
        if !column(&store.db, "section", "sort")? {
            store.db.execute_batch("ALTER TABLE section ADD COLUMN sort TEXT NOT NULL DEFAULT ''")?;
        }
        if !column(&store.db, "message", "reacted_mine")? {
            store.db.execute_batch(
                "ALTER TABLE message ADD COLUMN reacted_mine INTEGER NOT NULL DEFAULT 0;
                 UPDATE message SET reacted_mine = 1
                  WHERE json_extract(body, '$.outgoing') = 1
                    AND json_array_length(json_extract(body, '$.reactions')) > 0;",
            )?;
        }
        store.db.execute_batch(
            "CREATE INDEX IF NOT EXISTS message_client_id ON message (network, account, conversation, client_id) WHERE client_id IS NOT NULL;
             CREATE INDEX IF NOT EXISTS message_reacted_mine ON message (network, account, conversation) WHERE reacted_mine = 1;",
        )?;
        Ok(store)
    }

    /// Creates the revision table on a cache that already matches [`SCHEMA`].
    fn ensure_revisions(&self) -> rusqlite::Result<()> {
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS revision (
                network      TEXT NOT NULL,
                account      TEXT NOT NULL,
                conversation TEXT NOT NULL,
                message      TEXT NOT NULL,
                at           INTEGER NOT NULL,
                text         TEXT NOT NULL,
                PRIMARY KEY (network, account, conversation, message, at)
            ) WITHOUT ROWID;",
        )
    }

    // Settings.

    /// Creates the settings table and brings its rows to [`SETTINGS_VERSION`], in one
    /// transaction, before the socket is served. There is nothing to convert yet.
    fn migrate_settings(&mut self) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        tx.execute_batch(SETTINGS)?;
        tx.execute(
            "INSERT OR IGNORE INTO settings (scope, key, value) VALUES ('', ?1, ?2)",
            params![protocol::settings::VERSION, SETTINGS_VERSION.to_string()],
        )?;
        tx.commit()
    }

    /// Creates the reminders table, on every open, before the socket is served. Nothing to
    /// convert: the table is new.
    fn migrate_reminders(&mut self) -> rusqlite::Result<()> {
        self.db.execute_batch(REMINDERS_TABLE)
    }

    /// On-disk media attributed to a conversation through its cached messages.
    /// A chat with nothing on disk is omitted. The same file in one chat counts once.
    pub fn chat_cache(&self, limit: u32) -> rusqlite::Result<Vec<protocol::ChatCache>> {
        let known = known_networks_sql();
        let mut query = self.db.prepare(&format!(
            "SELECT network, account, conversation, MAX(title), SUM(bytes) FROM (
                SELECT DISTINCT r.network AS network, r.account AS account, r.conversation AS conversation,
                       c.title AS title, r.fid AS fid, media.bytes AS bytes
                  FROM (
                    SELECT network, account, conversation, json_extract(j.value, '$.file.id') AS fid
                      FROM message, json_each(message.body, '$.attachments') j
                     WHERE message.network IN {known} AND json_extract(j.value, '$.file.id') IS NOT NULL
                    UNION
                    SELECT network, account, conversation, json_extract(j.value, '$.thumb.id')
                      FROM message, json_each(message.body, '$.attachments') j
                     WHERE message.network IN {known} AND json_extract(j.value, '$.thumb.id') IS NOT NULL
                    UNION
                    SELECT network, account, conversation, json_extract(j.value, '$.preview.id')
                      FROM message, json_each(message.body, '$.attachments') j
                     WHERE message.network IN {known} AND json_extract(j.value, '$.preview.id') IS NOT NULL
                  ) r
                  JOIN media ON media.network = r.network AND media.account = r.account AND media.id = r.fid
                   AND media.path IS NOT NULL
                  JOIN conversation c ON c.network = r.network AND c.account = r.account AND c.id = r.conversation
             )
             GROUP BY network, account, conversation
             HAVING SUM(bytes) > 0
             ORDER BY SUM(bytes) DESC
             LIMIT ?1"
        ))?;
        let rows = query.query_map(params![limit], |row| {
            let bytes: i64 = row.get(4)?;
            let Some(network) = known_network(row.get(0)?) else {
                return Ok(None);
            };
            Ok(Some(protocol::ChatCache {
                conversation: Key { network, account: row.get(1)?, id: row.get(2)? },
                title: row.get(3)?,
                bytes: bytes.max(0) as u64,
            }))
        })?;
        rows.filter_map(Result::transpose).collect()
    }

    /// Every stored setting, the version row included.
    pub fn settings(&self) -> rusqlite::Result<Vec<protocol::settings::Setting>> {
        let mut query = self.db.prepare("SELECT scope, key, value FROM settings ORDER BY scope, key")?;
        let rows = query.query_map([], |row| {
            Ok(protocol::settings::Setting { scope: row.get(0)?, key: row.get(1)?, value: row.get(2)? })
        })?;
        rows.collect()
    }

    /// Stores one value, or deletes the row so the default applies again.
    pub fn set_setting(&mut self, scope: &str, key: &str, value: Option<&str>) -> rusqlite::Result<()> {
        match value {
            Some(value) => self.db.execute(
                "INSERT INTO settings (scope, key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT (scope, key) DO UPDATE SET value = excluded.value",
                params![scope, key, value],
            )?,
            None => self.db.execute("DELETE FROM settings WHERE scope = ?1 AND key = ?2", params![scope, key])?,
        };
        self.settle()
    }

    /// Reset all (B3): every row but the version.
    pub fn reset_settings(&mut self) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM settings WHERE NOT (scope = '' AND key = ?1)", params![protocol::settings::VERSION])?;
        self.settle()
    }

    /// Puts a settings write on the disk now. The rest of this file is a cache of what the
    /// networks hold, and may sync only at checkpoints (synchronous = NORMAL); a choice the
    /// user just made is not, and a power cut must not undo it. A checkpoint syncs the log and
    /// the file; settings change a few times a day, so its cost does not matter.
    fn settle(&self) -> rusqlite::Result<()> {
        self.db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
    }

    // Storage.

    /// Clear (D3): every message that is not the user's own unsent one, and every file's place
    /// on disk. Conversations, people, drafts and settings stay. Then the file shrinks.
    pub fn clear_cache(&mut self) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM message WHERE pending = 0", [])?;
        tx.execute("UPDATE media SET path = NULL WHERE path IS NOT NULL", [])?;
        tx.commit()?;
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")
    }

    /// What `prune` with `days` would delete by age now: messages, and about how many bytes
    /// their rows hold.
    pub fn prunable(&self, now: i64, days: u32) -> rusqlite::Result<(u64, u64)> {
        let known = known_networks_sql();
        let cutoff = now - i64::from(days) * 86_400;
        self.db.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(text) + LENGTH(body) + 64), 0) FROM message
              WHERE pending = 0 AND sent < ?1 AND {SERVED_AGAIN} AND message.network IN {known} AND NOT EXISTS
                 (SELECT 1 FROM conversation c
                   WHERE c.network = message.network AND c.account = message.account
                     AND c.id = message.conversation AND c.opened >= ?1)"
            ),
            params![cutoff],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
        )
    }

    // Accounts.

    pub fn set_account(&mut self, account: &AccountKey, name: &str, me: &str) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT INTO account (network, id, name, me) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (network, id) DO UPDATE SET
                 name = CASE WHEN excluded.name = '' THEN name ELSE excluded.name END,
                 me = CASE WHEN excluded.me = '' THEN me ELSE excluded.me END",
            params![word(&account.network), account.account, name, me],
        )?;
        Ok(())
    }

    /// Every account with rows here, with the totals its rail button shows.
    pub fn accounts(&self) -> rusqlite::Result<Vec<AccountRow>> {
        let mut query = self.db.prepare(&format!(
            "SELECT a.network, a.id, a.name, a.me,
                    (SELECT COALESCE(SUM({ATTENTION}), 0) FROM conversation c
                      WHERE c.network = a.network AND c.account = a.id),
                    EXISTS (SELECT 1 FROM conversation c
                      WHERE c.network = a.network AND c.account = a.id
                        AND c.unread > 0 AND NOT c.muted AND {ATTENTION} = 0
                        -- Threads not followed have no list of their own; Mattermost's cached
                        -- thread rows would otherwise keep the network's rail dot lit forever.
                        AND (c.kind != 'thread' OR c.followed)),
                    m.id, m.kind, m.width, m.height, m.bytes, m.path, m.failed
             FROM account a
             LEFT JOIN person p ON p.network = a.network AND p.account = a.id AND p.id = a.me
             LEFT JOIN media m ON m.network = a.network AND m.account = a.id AND m.id = p.avatar
             ORDER BY a.network, a.name, a.id"
        ))?;
        let rows = query.query_map([], |row| {
            let Some(network) = known_network(row.get(0)?) else {
                return Ok(None);
            };
            Ok(Some(AccountRow {
                key: AccountKey { network, account: row.get(1)? },
                name: row.get(2)?,
                me: row.get(3)?,
                attention: row.get(4)?,
                unread: row.get(5)?,
                avatar: file_at(row, 6)?,
            }))
        })?;
        rows.filter_map(Result::transpose).collect()
    }

    /// Places a Space's child thread rows in that Space, so its tree can list unread threads
    /// under their channels. Answers how many rows moved.
    pub fn attach_threads(&mut self, space: &Key) -> rusqlite::Result<usize> {
        self.db.execute(
            "UPDATE conversation SET space = ?3
              WHERE network = ?1 AND account = ?2 AND kind = 'thread' AND parent != ''
                AND space != ?3
                AND parent IN (SELECT id FROM conversation
                                WHERE network = ?1 AND account = ?2 AND space = ?3)",
            params![word(&space.network), space.account, space.id],
        )
    }

    /// Forgets everything stored for an account, for sign-out. The files themselves are the media
    /// cache's to delete.
    pub fn forget(&mut self, account: &AccountKey) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let key = params![word(&account.network), account.account];
        tx.execute("DELETE FROM account WHERE network = ?1 AND id = ?2", key)?;
        for table in ["message", "conversation", "section", "space", "folder", "person", "media", "media_variant", "name", "tiny_page"] {
            tx.execute(&format!("DELETE FROM {table} WHERE network = ?1 AND account = ?2"), key)?;
        }
        // No trace of a removed account stays in its settings either: its own and its
        // conversations'.
        let own = protocol::settings::account_scope(account);
        let conversations = protocol::settings::conversation_scope(&Key::new(account, ""));
        tx.execute(
            "DELETE FROM settings WHERE scope = ?1 OR substr(scope, 1, length(?2)) = ?2",
            params![own, conversations],
        )?;
        tx.commit()
    }

    /// A Tiny server's page as last read. An unchanged page writes nothing, and a read that ends
    /// after its account signed out does not bring the row back. True when it was written.
    pub fn keep_tiny_page(&mut self, account: &AccountKey, page: &str) -> rusqlite::Result<bool> {
        let written = self.db.execute(
            "INSERT INTO tiny_page (network, account, page)
             SELECT network, id, ?3 FROM account WHERE network = ?1 AND id = ?2
             ON CONFLICT (network, account) DO UPDATE SET page = excluded.page WHERE page != excluded.page",
            params![word(&account.network), account.account, page],
        )?;
        Ok(written > 0)
    }

    pub fn tiny_page(&self, account: &AccountKey) -> rusqlite::Result<Option<String>> {
        self.db
            .query_row("SELECT page FROM tiny_page WHERE network = ?1 AND account = ?2", params![word(&account.network), account.account], |row| row.get(0))
            .optional()
    }

    // Spaces and their trees.

    /// The account's Spaces, all of them. A Space that is no longer listed goes, with its tree.
    pub fn replace_spaces(&mut self, account: &AccountKey, spaces: &[SpaceRow]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let (network, id) = (word(&account.network), &account.account);
        let old: Vec<String> = tx
            .prepare("SELECT id FROM space WHERE network = ?1 AND account = ?2")?
            .query_map(params![network, id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for gone in old.iter().filter(|old| !spaces.iter().any(|space| space.id == **old)) {
            let key = params![network, id, gone];
            tx.execute(
                "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation IN
                     (SELECT id FROM conversation WHERE network = ?1 AND account = ?2 AND space = ?3)",
                key,
            )?;
            tx.execute("DELETE FROM conversation WHERE network = ?1 AND account = ?2 AND space = ?3", key)?;
            tx.execute("DELETE FROM section WHERE network = ?1 AND account = ?2 AND space = ?3", key)?;
            tx.execute("DELETE FROM space WHERE network = ?1 AND account = ?2 AND id = ?3", key)?;
        }
        for space in spaces {
            tx.execute(
                "INSERT INTO space (network, account, id, name, icon, position)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (network, account, id) DO UPDATE SET
                     name = excluded.name, icon = excluded.icon, position = excluded.position",
                params![network, id, space.id, space.name, text(&space.icon), space.position],
            )?;
        }
        tx.commit()
    }

    pub fn spaces(&self, network: Option<Network>) -> rusqlite::Result<Vec<Space>> {
        let mut query = self.db.prepare(&format!(
            "SELECT s.network, s.account, s.id, s.name, s.position,
                    (SELECT COALESCE(SUM({ATTENTION}), 0) FROM conversation c
                      WHERE c.network = s.network AND c.account = s.account AND c.space = s.id),
                    EXISTS (SELECT 1 FROM conversation c
                      WHERE c.network = s.network AND c.account = s.account AND c.space = s.id
                        AND c.unread > 0 AND NOT c.muted),
                    m.id, m.kind, m.width, m.height, m.bytes, m.path, m.failed,
                    (SELECT f.id FROM folder f
                      WHERE f.network = s.network AND f.account = s.account
                        AND instr(f.spaces, ',' || s.id || ',') > 0 LIMIT 1),
                    s.muted, s.hide_muted, s.can_create_channels, s.can_create_invites, s.opt_in_channels, s.rights,
                    s.can_manage_webhooks, s.can_manage_guild, s.can_manage_expressions
             FROM space s
             LEFT JOIN media m ON m.network = s.network AND m.account = s.account AND m.id = s.icon
             WHERE ?1 IS NULL OR s.network = ?1
             ORDER BY s.network, s.account, s.position, s.id"
        ))?;
        let rows = query.query_map(params![network.map(|network| word(&network))], |row| {
            let rights_bits: u32 = row.get(20)?;
            let Some(key) = known_key_at(row)? else {
                return Ok(None);
            };
            Ok(Some(Space {
                key,
                name: row.get(3)?,
                position: row.get(4)?,
                attention: row.get(5)?,
                unread: row.get(6)?,
                icon: file_at(row, 7)?,
                folder: row.get(14)?,
                muted: row.get(15)?,
                hide_muted: row.get(16)?,
                can_create_channels: row.get(17)?,
                can_create_invites: row.get(18)?,
                opt_in_channels: row.get(19)?,
                rights: protocol::SpaceRights::from_bits(rights_bits),
                can_manage_webhooks: row.get(21)?,
                can_manage_guild: row.get(22)?,
                can_manage_expressions: row.get(23)?,
            }))
        })?;
        rows.filter_map(Result::transpose).collect()
    }

    /// One Space's groups and conversations, all of them. What is no longer in it goes; unread
    /// state, previews, stars and collapsed groups of what stays are kept.
    pub fn replace_tree(
        &mut self,
        space: &Key,
        groups: &[Group],
        conversations: &[ConversationRow],
    ) -> rusqlite::Result<()> {
        let account = space.account();
        let tx = self.db.transaction()?;
        let key = params![word(&space.network), space.account, space.id];
        // A thread that names its parent is not the tree's to list: it stays while its parent does.
        tx.execute(
            "UPDATE conversation SET stale = 1
              WHERE network = ?1 AND account = ?2 AND space = ?3 AND parent = ''",
            key,
        )?;
        for row in conversations {
            let mut row = row.clone();
            row.space = Some(space.id.clone());
            upsert_conversation(&tx, &account, &row)?;
        }
        tx.execute(
            "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation IN
                 (SELECT id FROM conversation
                   WHERE network = ?1 AND account = ?2 AND space = ?3 AND stale = 1)",
            key,
        )?;
        tx.execute(
            "DELETE FROM conversation
              WHERE network = ?1 AND account = ?2 AND space = ?3 AND stale = 1",
            key,
        )?;
        drop_orphan_threads(&tx, &account)?;
        let existing: std::collections::HashMap<String, bool> = tx
            .prepare(
                "SELECT id, collapsed FROM section
                  WHERE network = ?1 AND account = ?2 AND space = ?3",
            )?
            .query_map(key, |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute("DELETE FROM section WHERE network = ?1 AND account = ?2 AND space = ?3", key)?;
        for group in groups {
            let is_collapsed = existing.get(&group.id).copied().unwrap_or(group.collapsed);
            tx.execute(
                "INSERT OR REPLACE INTO section
                     (network, account, space, id, name, position, collapsed, kind, muted, unread_only, emoji, sort)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    word(&space.network),
                    space.account,
                    space.id,
                    group.id,
                    group.name,
                    group.position,
                    is_collapsed,
                    word(&group.kind),
                    group.muted,
                    group.unread_only,
                    group.emoji,
                    group.sort,
                ],
            )?;
        }
        tx.commit()
    }

    /// One group created, renamed or moved, outside a tree replacement. Whether the user
    /// collapsed it is kept.
    pub fn upsert_group(&mut self, space: &Key, group: &Group) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT INTO section (network, account, space, id, name, position, kind, muted, unread_only, emoji, sort)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (network, account, space, id) DO UPDATE SET
                 name = excluded.name, position = excluded.position, kind = excluded.kind,
                 muted = excluded.muted, unread_only = excluded.unread_only,
                 emoji = excluded.emoji, sort = excluded.sort",
            params![
                word(&space.network),
                space.account,
                space.id,
                group.id,
                group.name,
                group.position,
                word(&group.kind),
                group.muted,
                group.unread_only,
                group.emoji,
                group.sort,
            ],
        )?;
        Ok(())
    }

    /// Moves one conversation into `group` (a section id in its Space).
    pub fn set_conversation_group(&mut self, key: &Key, group: &str) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE conversation SET section = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&key.network), key.account, key.id, group],
        )?;
        Ok(changed == 1)
    }

    /// Updates the positions of sections in `space` to match `section_ids` order.
    pub fn reorder_groups(&mut self, space: &Key, section_ids: &[String]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        for (pos, id) in section_ids.iter().enumerate() {
            tx.execute(
                "UPDATE section SET position = ?5
                  WHERE network = ?1 AND account = ?2 AND space = ?3 AND id = ?4",
                params![word(&space.network), space.account, space.id, id, pos as i32],
            )?;
        }
        tx.commit()
    }

    /// True if it was there. Its conversations stay, under no group.
    pub fn remove_group(&mut self, space: &Key, group: &str) -> rusqlite::Result<bool> {
        let tx = self.db.transaction()?;
        let key = params![word(&space.network), space.account, space.id, group];
        let removed = tx.execute(
            "DELETE FROM section WHERE network = ?1 AND account = ?2 AND space = ?3 AND id = ?4",
            key,
        )?;
        tx.execute(
            "UPDATE conversation SET section = ''
              WHERE network = ?1 AND account = ?2 AND space = ?3 AND section = ?4",
            key,
        )?;
        tx.commit()?;
        Ok(removed == 1)
    }

    /// A Space's groups, and one page of its conversations in the network's order. `None` when
    /// there is no such Space.
    pub fn tree(
        &self,
        space: &Key,
        offset: u32,
        limit: u32,
    ) -> rusqlite::Result<Option<Tree>> {
        let key = params![word(&space.network), space.account, space.id];
        let known: bool = self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM space WHERE network = ?1 AND account = ?2 AND id = ?3)",
            key,
            |row| row.get(0),
        )?;
        if !known {
            return Ok(None);
        }
        let groups = self
            .db
            .prepare(
                "SELECT g.id, g.name, g.position, g.collapsed, g.kind,
                        (SELECT COUNT(*) FROM conversation c
                          WHERE c.network = g.network AND c.account = g.account
                            AND c.space = g.space AND c.section = g.id),
                        g.muted, g.unread_only, g.emoji, g.sort
                   FROM section g
                  WHERE g.network = ?1 AND g.account = ?2 AND g.space = ?3 ORDER BY g.position, g.id",
            )?
            .query_map(key, |row| {
                Ok(Group {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    position: row.get(2)?,
                    collapsed: row.get(3)?,
                    kind: from_word(row.get(4)?)?,
                    count: row.get(5)?,
                    muted: row.get(6)?,
                    unread_only: row.get(7)?,
                    emoji: row.get(8)?,
                    sort: row.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let total = self.db.query_row(
            "SELECT COUNT(*) FROM conversation WHERE network = ?1 AND account = ?2 AND space = ?3",
            key,
            |row| row.get(0),
        )?;
        let conversations = self
            .db
            .prepare(&format!(
                "{CONVERSATION} WHERE c.network = ?1 AND c.account = ?2 AND c.space = ?3
                 ORDER BY c.position, c.id LIMIT ?4 OFFSET ?5"
            ))?
            .query_map(
                params![word(&space.network), space.account, space.id, limit, offset],
                conversation_from,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(Tree {
            groups,
            conversations,
            total,
        }))
    }

    // What a device transfer carries of the user's own curation (no schema change: these read
    // and write the columns that are already here).

    /// Every stored setting but the schema's version row.
    pub fn all_stored_settings(&self) -> rusqlite::Result<Vec<protocol::settings::Setting>> {
        Ok(self
            .settings()?
            .into_iter()
            .filter(|row| !(row.scope.is_empty() && row.key == protocol::settings::VERSION))
            .collect())
    }

    /// The conversations the user starred.
    pub fn starred_conversations(&self) -> rusqlite::Result<Vec<Key>> {
        let mut query = self.db.prepare("SELECT network, account, id FROM conversation WHERE starred ORDER BY network, account, id")?;
        let rows = query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))?;
        let mut keys = Vec::new();
        for row in rows {
            let (network, account, id) = row?;
            if let Some(network) = network_of(&network) {
                keys.push(Key { network, account, id });
            }
        }
        Ok(keys)
    }

    /// The groups (sections) the user collapsed: each Space with the group's id.
    pub fn collapsed_groups(&self) -> rusqlite::Result<Vec<(Key, String)>> {
        let mut query = self.db.prepare("SELECT network, account, space, id FROM section WHERE collapsed ORDER BY network, account, space, id")?;
        let rows = query.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        })?;
        let mut groups = Vec::new();
        for row in rows {
            let (network, account, space, id) = row?;
            if let Some(network) = network_of(&network) {
                groups.push((Key { network, account, id: space }, id));
            }
        }
        Ok(groups)
    }

    /// Stars each conversation that is cached. Answers how many rows changed; one not here yet
    /// is left for a later call.
    pub fn set_starred_keys(&mut self, keys: &[Key]) -> rusqlite::Result<usize> {
        let mut changed = 0;
        for key in keys {
            if self.set_starred(key, true)? {
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Collapses each group that is cached. Answers how many rows changed.
    pub fn set_collapsed_groups(&mut self, groups: &[(Key, String)]) -> rusqlite::Result<usize> {
        let mut changed = 0;
        for (space, group) in groups {
            let done = self.db.execute(
                "UPDATE section SET collapsed = 1
                  WHERE network = ?1 AND account = ?2 AND space = ?3 AND id = ?4 AND NOT collapsed",
                params![word(&space.network), space.account, space.id, group],
            )?;
            changed += done;
        }
        Ok(changed)
    }

    pub fn set_collapsed(&mut self, space: &Key, group: &str, collapsed: bool) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE section SET collapsed = ?5
              WHERE network = ?1 AND account = ?2 AND space = ?3 AND id = ?4",
            params![word(&space.network), space.account, space.id, group, collapsed],
        )?;
        Ok(changed == 1)
    }

    // Conversations.

    /// Records one conversation outside a tree replacement: a direct message, a channel the
    /// network just created.
    pub fn upsert_conversation(&mut self, account: &AccountKey, row: &ConversationRow) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        upsert_conversation(&tx, account, row)?;
        tx.commit()
    }

    pub fn remove_conversation(&mut self, conversation: &Key) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let key = params![word(&conversation.network), conversation.account, conversation.id];
        let files = attachment_files(&tx, "message.network = ?1 AND message.account = ?2 AND message.conversation = ?3", key)?;
        tx.execute("DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3", key)?;
        tx.execute("DELETE FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3", key)?;
        drop_orphan_threads(&tx, &conversation.account())?;
        let paths = unname_files(&tx, &files)?;
        tx.commit()?;
        delete_cached(paths, &protocol::support_dir().join("media"));
        Ok(())
    }

    /// Drops all cached messages sent by `sender_id` in `conversation` (and any of its forum topic
    /// child conversations) and returns the affected conversation IDs.
    pub fn clear_sender_messages(&mut self, conversation: &Key, sender_id: &str) -> rusqlite::Result<Vec<String>> {
        let tx = self.db.transaction()?;
        let net = word(&conversation.network);
        let escaped = conversation.id.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let prefix = format!("{escaped}\\_%");
        let mut stmt = tx.prepare(
            "SELECT conversation, id, text, body FROM message
              WHERE network = ?1 AND account = ?2 AND (conversation = ?3 OR conversation LIKE ?4 ESCAPE '\\')",
        )?;
        let mut to_delete: Vec<(String, String)> = Vec::new();
        for row in stmt.query_map(params![net, conversation.account, conversation.id, prefix], |row| {
            let conv: String = row.get(0)?;
            let id: String = row.get(1)?;
            let text: String = row.get(2)?;
            let body: String = row.get(3)?;
            Ok((conv, id, text, body))
        })? {
            let (conv, id, text, body) = row?;
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                let matches_sender = parsed
                    .get("sender")
                    .and_then(|s| s.get("id"))
                    .and_then(|s| s.as_str())
                    == Some(sender_id);
                let _ = text;
                if matches_sender {
                    to_delete.push((conv, id));
                }
            }
        }
        drop(stmt);
        let mut affected: Vec<String> = Vec::new();
        let mut files: Vec<(String, String, String)> = Vec::new();
        let mut shown = Vec::new();
        for (conv, id) in to_delete {
            files.extend(attachment_files(
                &tx,
                "message.network = ?1 AND message.account = ?2 AND message.conversation = ?3 AND message.id = ?4",
                params![net, conversation.account, conv, id],
            )?);
            tx.execute(
                "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                params![net, conversation.account, conv, id],
            )?;
            if !affected.contains(&conv) {
                affected.push(conv.clone());
            }
            shown.push((Key::new(&conversation.account(), conv), id));
        }
        // After the last of them went, so none stands in for another.
        for (conversation, id) in shown {
            unpreview(&tx, &conversation, &id)?;
        }
        let paths = unname_files(&tx, &files)?;
        tx.commit()?;
        delete_cached(paths, &protocol::support_dir().join("media"));
        Ok(affected)
    }

    /// Drops the stored messages of a conversation while keeping its row in the list.
    pub fn clear_messages(&mut self, conversation: &Key) -> rusqlite::Result<bool> {
        let tx = self.db.transaction()?;
        let key = params![word(&conversation.network), conversation.account, conversation.id];
        let files = attachment_files(&tx, "message.network = ?1 AND message.account = ?2 AND message.conversation = ?3", key)?;
        tx.execute("DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3", key)?;
        let changed = tx.execute(
            "UPDATE conversation SET unread = 0, mentions = 0, preview = '', preview_from = '', preview_mine = 0, preview_id = ''
              WHERE network = ?1 AND account = ?2 AND id = ?3",
            key,
        )?;
        let paths = unname_files(&tx, &files)?;
        tx.commit()?;
        delete_cached(paths, &protocol::support_dir().join("media"));
        Ok(changed > 0)
    }

    /// A newest page whose oldest message was sent at `oldest` is about to be stored, and the
    /// network holds older messages than it. `covered_to` is when the newest message of the
    /// last such page was sent; without one, the newest stored message stands in. A page that
    /// starts after that leaves a stretch between that was never fetched, so the stored
    /// messages under the page go. They go as cache, not as deletions: no tombstone is left
    /// and no reply is marked, and scrolling up asks the network. Unsent messages stay.
    /// Returns how many went.
    pub fn close_gap(&mut self, conversation: &Key, covered_to: Option<i64>, oldest: i64) -> rusqlite::Result<usize> {
        let stored: Option<i64> = self.db.query_row(
            "SELECT MAX(sent) FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0",
            params![word(&conversation.network), conversation.account, conversation.id],
            |row| row.get(0),
        )?;
        let Some(covered_to) = covered_to.or(stored) else {
            return Ok(0);
        };
        if oldest <= covered_to {
            return Ok(0);
        }
        self.db.execute(
            "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0 AND sent < ?4",
            params![word(&conversation.network), conversation.account, conversation.id, oldest],
        )
    }

    pub fn conversation(&self, conversation: &Key) -> rusqlite::Result<Option<Conversation>> {
        self.db
            .query_row(
                &format!("{CONVERSATION} WHERE c.network = ?1 AND c.account = ?2 AND c.id = ?3"),
                params![word(&conversation.network), conversation.account, conversation.id],
                conversation_from,
            )
            .optional()
    }

    /// The read marker alone. Discord checks it for every unread channel at connect.
    pub fn read_up_to(&self, conversation: &Key) -> rusqlite::Result<Option<String>> {
        self.db
            .prepare_cached("SELECT last_read FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3")?
            .query_row(
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| row.get(0),
            )
            .optional()
            .map(|marker| marker.and_then(some))
    }

    /// Known threads whose `parent` is `parent` (active or archived, in or out of the tree).
    pub fn child_threads(&self, parent: &Key) -> rusqlite::Result<Vec<Conversation>> {
        let mut stmt = self.db.prepare(&format!(
            "{CONVERSATION} WHERE c.network = ?1 AND c.account = ?2 AND c.kind = 'thread' AND c.parent = ?3"
        ))?;
        let rows = stmt.query_map(
            params![word(&parent.network), parent.account, parent.id],
            conversation_from,
        )?;
        rows.collect()
    }
    /// Unread conversations for the All Unreads view (#606): unmuted (or mentioning me), not hidden,
    /// not archived, not threads; ordered by mentions first, then newest activity.
    pub fn unread_conversations(
        &self,
        network: Option<Network>,
        space: Option<&Key>,
        account: Option<&AccountKey>,
        limit: u32,
    ) -> rusqlite::Result<Vec<Conversation>> {
        let mut clauses = vec![
            "c.unread > 0".to_owned(),
            "c.hidden = 0".to_owned(),
            "c.archived = 0".to_owned(),
            "c.kind != 'thread'".to_owned(),
            "(c.muted = 0 OR c.mentions > 0)".to_owned(),
        ];
        let mut values: Vec<Value> = Vec::new();
        if let Some(net) = network {
            values.push(Value::Text(word(&net)));
            clauses.push(format!("c.network = ?{}", values.len()));
        } else {
            clauses.push(format!("c.network IN {}", known_networks_sql()));
        }
        if let Some(sp) = space {
            values.push(Value::Text(word(&sp.network)));
            let n_idx = values.len();
            values.push(Value::Text(sp.account.clone()));
            let a_idx = values.len();
            values.push(Value::Text(sp.id.clone()));
            let s_idx = values.len();
            clauses.push(format!("c.network = ?{n_idx} AND c.account = ?{a_idx} AND c.space = ?{s_idx}"));
        }
        if let Some(acct) = account {
            values.push(Value::Text(word(&acct.network)));
            let n_idx = values.len();
            values.push(Value::Text(acct.account.clone()));
            let a_idx = values.len();
            clauses.push(format!("c.network = ?{n_idx} AND c.account = ?{a_idx}"));
        }
        values.push(Value::Integer(i64::from(limit.clamp(1, 100))));
        let limit_idx = values.len();
        let sql = format!(
            "{CONVERSATION} WHERE {} ORDER BY (c.mentions > 0) DESC, c.updated DESC, c.id LIMIT ?{limit_idx}",
            clauses.join(" AND ")
        );
        let mut stmt = self.db.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values), conversation_from)?;
        rows.collect()
    }

    /// Cached unread messages for a conversation (oldest first), used by All Unreads for networks
    /// without a live per-channel fetch or while offline (#606). When the read marker is not
    /// among the cached messages, the newest `unread` from others stand in: anything older was read.
    pub fn unread_messages(
        &self,
        conversation: &Key,
        last_read: &str,
        unread: u32,
        limit: u32,
        now: i64,
    ) -> rusqlite::Result<Vec<Message>> {
        let cap = limit.clamp(1, 100);
        let mut stmt = self.db.prepare(&format!(
            "SELECT id, text, body FROM message
              WHERE network = ?1 AND account = ?2 AND conversation = ?3
                AND (expires IS NULL OR expires > ?4)
              {NEWEST_FIRST} LIMIT ?5"
        ))?;
        let mut messages: Vec<Message> = stmt
            .query_map(
                params![word(&conversation.network), conversation.account, conversation.id, now, cap],
                message_from,
            )?
            .collect::<rusqlite::Result<_>>()?;
        messages.reverse();
        if let Some(pos) = messages.iter().position(|m| m.id == last_read) {
            messages = messages.split_off(pos + 1);
        } else if last_read.contains('.') && last_read.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            messages.retain(|m| m.id.as_str() > last_read);
        } else {
            let first = messages.iter().enumerate().rev().filter(|(_, m)| !m.outgoing).nth(unread.max(1) as usize - 1);
            if let Some((pos, _)) = first {
                messages = messages.split_off(pos);
            }
        }
        Ok(messages)
    }

    /// Lists cached conversations matching `scope` for local export. Never touches any network
    /// and never includes member lists.
    pub fn export_conversations(&self, scope: &protocol::ExportScope) -> rusqlite::Result<Vec<Conversation>> {
        match scope {
            protocol::ExportScope::Conversation { conversation } => {
                Ok(self.conversation(conversation)?.into_iter().collect())
            }
            protocol::ExportScope::Account { account } => {
                let mut stmt = self.db.prepare(&format!(
                    "{CONVERSATION} WHERE c.network = ?1 AND c.account = ?2 ORDER BY c.updated DESC, c.id"
                ))?;
                let rows = stmt.query_map(params![word(&account.network), account.account], conversation_from)?;
                rows.collect()
            }
            protocol::ExportScope::All => {
                let known = known_networks_sql();
                let mut stmt = self.db.prepare(&format!(
                    "{CONVERSATION} WHERE c.network IN {known} ORDER BY c.network, c.account, c.updated DESC, c.id"
                ))?;
                let rows = stmt.query_map([], conversation_from)?;
                rows.collect()
            }
        }
    }

    /// Reads all cached, non-expired messages of `conversation` in chronological order,
    /// filtered by optional `since` / `until` unix seconds. Never pages any network.
    pub fn export_messages(
        &self,
        conversation: &Key,
        since: Option<i64>,
        until: Option<i64>,
        now: i64,
    ) -> rusqlite::Result<Vec<Message>> {
        let mut stmt = self.db.prepare(&format!(
            "SELECT id, text, body FROM message
              WHERE network = ?1 AND account = ?2 AND conversation = ?3
                AND (expires IS NULL OR expires > ?4)
              {OLDEST_FIRST}"
        ))?;
        let mut rows: Vec<Message> = stmt
            .query_map(
                params![word(&conversation.network), conversation.account, conversation.id, now],
                message_from,
            )?
            .collect::<rusqlite::Result<_>>()?;
        rows.retain(|m| {
            if let Some(s) = since {
                if m.sent < s {
                    return false;
                }
            }
            if let Some(u) = until {
                if m.sent > u {
                    return false;
                }
            }
            if m.expires_at.is_some_and(|at| at <= now) {
                return false;
            }
            true
        });
        let account = conversation.account();
        for msg in &mut rows {
            for att in &mut msg.attachments {
                if att.file.path.is_none() {
                    att.file.path = self.cached_media_path(&account, &att.file.id)?;
                }
            }
        }
        Ok(rows)
    }

    /// On-disk path of a cached media file, if present.
    pub fn cached_media_path(&self, account: &AccountKey, id: &str) -> rusqlite::Result<Option<String>> {
        let path: Option<String> = self
            .db
            .query_row(
                "SELECT path FROM media WHERE network = ?1 AND account = ?2 AND id = ?3 AND path != ''",
                params![word(&account.network), account.account, id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(path)
    }

    /// Resolves a parsed network message/channel link against cached conversations across
    /// signed-in accounts. Never creates or joins a conversation.
    pub fn resolve_link(&self, link: &protocol::link::NetworkLink) -> rusqlite::Result<Option<Conversation>> {
        let net = word(&link.network);
        let pick = |candidates: Vec<Conversation>| -> Option<Conversation> {
            if candidates.is_empty() {
                return None;
            }
            if let Some(space) = &link.space {
                let discord = link.network == Network::Discord;
                let lower = space.to_ascii_lowercase();
                if let Some(hit) = candidates.iter().find(|c| {
                    let same_space = c.space.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(space));
                    if discord {
                        same_space
                    } else {
                        same_space
                            || c.space_title.to_ascii_lowercase().contains(&lower)
                            || c.key.account.to_ascii_lowercase().contains(&lower)
                    }
                }) {
                    return Some(hit.clone());
                }
                // A Discord guild that did not match must not fall through to another row
                // that happens to share the channel id.
                if link.network == Network::Slack || discord {
                    return None;
                }
            }
            candidates.into_iter().next()
        };
        if let Some(thread_id) = &link.thread_id {
            let threaded = format!("{}:{thread_id}", link.channel);
            let mut stmt = self.db.prepare(&format!(
                "{CONVERSATION} WHERE c.network = ?1 AND c.id = ?2 ORDER BY c.updated DESC LIMIT 16"
            ))?;
            let candidates: Vec<Conversation> = stmt
                .query_map(params![net, threaded], conversation_from)?
                .collect::<rusqlite::Result<_>>()?;
            if let Some(hit) = pick(candidates) {
                return Ok(Some(hit));
            }
        }
        let mut stmt = self.db.prepare(&format!(
            "{CONVERSATION} WHERE c.network = ?1 AND c.id = ?2 ORDER BY c.updated DESC LIMIT 16"
        ))?;
        let candidates: Vec<Conversation> = stmt
            .query_map(params![net, link.channel], conversation_from)?
            .collect::<rusqlite::Result<_>>()?;
        if let Some(hit) = pick(candidates) {
            return Ok(Some(hit));
        }
        if link.network == Network::Telegram {
            let bare = link.channel.trim_start_matches('@');
            let at = format!("@{bare}");
            if let Some(hit) = self
                .db
                .query_row(
                    &format!(
                        "{CONVERSATION}
                         LEFT JOIN person p ON p.network = c.network AND p.account = c.account AND p.id = c.peer
                         WHERE c.network = 'telegram'
                           AND (lower(p.handle) = lower(?1) OR lower(p.handle) = lower(?2) OR lower(c.title) = lower(?1))
                         ORDER BY c.updated DESC LIMIT 1"
                    ),
                    params![bare, at],
                    conversation_from,
                )
                .optional()?
            {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    /// Cached Telegram channels and supergroups still contributing unread counts. The adapter verifies
    /// membership for rows its paged dialog list did not confirm.
    pub(crate) fn unread_telegram_channels(&self, account: &AccountKey, after: &str, limit: u32) -> rusqlite::Result<Vec<String>> {
        let mut query = self.db.prepare(
            "SELECT id FROM conversation WHERE network = 'telegram' AND account = ?1
                 AND kind IN ('channel', 'group', 'forum') AND id GLOB 'c[0-9]*' AND parent = '' AND NOT hidden
                 AND (unread > 0 OR mentions > 0) AND id > ?2
             ORDER BY id LIMIT ?3",
        )?;
        let rows = query.query_map(params![account.account, after, limit], |row| row.get(0))?;
        rows.collect()
    }

    /// Whether a space already holds text channels, directs, and/or voice rooms. Directs sort
    /// after channels by position, so a paged tree read can miss them.
    pub fn space_text_kinds(&self, space: &Key) -> rusqlite::Result<(bool, bool, bool)> {
        let key = params![word(&space.network), space.account, space.id];
        let channels: bool = self.db.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM conversation
                  WHERE network = ?1 AND account = ?2 AND space = ?3 AND parent = ''
                    AND kind IN ('channel', 'announcement')
             )",
            key,
            |row| row.get(0),
        )?;
        let directs: bool = self.db.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM conversation
                  WHERE network = ?1 AND account = ?2 AND space = ?3 AND parent = ''
                    AND kind = 'direct'
             )",
            key,
            |row| row.get(0),
        )?;
        let voice: bool = self.db.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM conversation
                  WHERE network = ?1 AND account = ?2 AND space = ?3 AND parent = ''
                    AND kind = 'voice'
             )",
            key,
            |row| row.get(0),
        )?;
        Ok((channels, directs, voice))
    }

    /// Stored top-level rows of the given kinds in `space`, ordered by position and id. Used when
    /// a refresh gets an empty list for one kind and probes survivors before `replace_tree`.
    pub fn space_rows_of_kinds(
        &self,
        space: &Key,
        kinds: &[ConversationKind],
    ) -> rusqlite::Result<Vec<ConversationRow>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: Vec<String> = kinds.iter().map(|kind| word(kind).to_owned()).collect();
        let mut stmt = self.db.prepare(
            "SELECT id, kind, title, space, section, position, avatar, peer, call, voice_limit,
                    listed, topic, read_only, private, encryption, bot, meeting, special, mark,
                    opted_out, icon, max_file_bytes, read_only_reason, spam, rights, disappearing, moderate, can_pin, joined, call_video, shared, slowmode_seconds, locked, age_restricted, voice_notes_forbidden
               FROM conversation
              WHERE network = ?1 AND account = ?2 AND space = ?3 AND parent = ''
              ORDER BY position, id",
        )?;
        let rows = stmt
            .query_map(params![word(&space.network), space.account, space.id], |row| {
                let kind_word: String = row.get(1)?;
                let kind: ConversationKind = from_word(kind_word.clone())?;
                let space_id: String = row.get(3)?;
                let section: String = row.get(4)?;
                let avatar: String = row.get(6)?;
                let peer: String = row.get(7)?;
                let call: String = row.get(8)?;
                let encryption: String = row.get(14)?;
                let special: String = row.get(17)?;
                let mark: String = row.get(18)?;
                Ok((
                    kind_word,
                    ConversationRow {
                        id: row.get(0)?,
                        kind,
                        title: row.get(2)?,
                        space: (!space_id.is_empty()).then_some(space_id),
                        group: (!section.is_empty()).then_some(section),
                        position: row.get(5)?,
                        avatar: (!avatar.is_empty()).then_some(avatar),
                        peer: (!peer.is_empty()).then_some(peer),
                        call: from_word(call)?,
                        limit: row.get(9)?,
                        listed: row.get(10)?,
                        topic: row.get(11)?,
                        parent: None,
                        root: None,
                        read_only: row.get(12)?,
                        private: row.get(13)?,
                        encryption: from_word(encryption)?,
                        bot: row.get(15)?,
                        meeting: row.get(16)?,
                        special: from_word(special)?,
                        mark: (!mark.is_empty()).then(|| from_word(mark)).transpose()?,
                        opted_out: row.get(19)?,
                        icon: row.get(20)?,
                        filing: None,
                        max_file_bytes: row.get::<_, i64>(21)?.max(0) as u64,
                        read_only_reason: row.get(22)?,
                        spam: row.get(23)?,
                        rights: protocol::ConversationRights::from_bits(row.get(24)?),
                        disappearing: row.get::<_, Option<i64>>(25)?.and_then(|v| (v > 0).then_some(v as u32)),
                        moderate: row.get(26)?,
                        can_pin: row.get(27)?,
                        joined: row.get(28)?,
                        call_video: row.get(29)?,
                        shared: row.get(30)?,
                        slowmode_seconds: row.get(31)?,
                        locked: row.get(32)?,
                        age_restricted: row.get(33)?,
                        voice_notes_forbidden: row.get(34)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|(kind_word, _)| wanted.contains(kind_word))
            .map(|(_, row)| row)
            .collect())
    }

    /// Whether a conversation may appear where the user asked for what is listed: hidden
    /// conversations and message requests stay out of it, as they stay out of the cache's own
    /// search. A conversation the store does not know is not listed.
    pub fn conversation_listed(&self, conversation: &Key) -> rusqlite::Result<bool> {
        self.db
            .query_row(
                "SELECT NOT c.hidden AND c.special != 'request' \
                   FROM conversation c WHERE c.network = ?1 AND c.account = ?2 AND c.id = ?3",
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| row.get::<_, bool>(0),
            )
            .or_else(|err| if err == rusqlite::Error::QueryReturnedNoRows { Ok(false) } else { Err(err) })
    }

    /// What the Inbox holds (`IN_INBOX`, said in words on `Request::Inbox`). All: starred
    /// first, then newest first. Unread and Mentions: mentions first, then newest. Also how
    /// many rows match in all.
    pub fn inbox(
        &self,
        network: Option<Network>,
        filter: InboxFilter,
        offset: u32,
        limit: u32,
        hidden: &[AccountKey],
    ) -> rusqlite::Result<(Vec<Conversation>, u32)> {
        let narrowed = match filter {
            InboxFilter::All => "1",
            InboxFilter::Unread => IS_UNREAD,
            InboxFilter::Mentions => IS_MENTION,
            InboxFilter::Activity => IS_ACTIVITY,
            InboxFilter::Directs => "c.kind IN ('direct', 'group')",
        };
        let known = known_networks_sql();
        let belongs = format!(
            "{IN_INBOX} AND c.network IN {known} AND (?1 IS NULL OR c.network = ?1) AND {narrowed}{}",
            not_these(hidden)
        );
        let first = match filter {
            InboxFilter::Unread | InboxFilter::Mentions | InboxFilter::Activity => "c.mentions > 0",
            InboxFilter::All | InboxFilter::Directs => "c.starred",
        };
        let network = network.map(|network| word(&network));
        let total = self.db.query_row(
            &format!("SELECT COUNT(*) FROM conversation c WHERE {belongs}"),
            params![network],
            |row| row.get(0),
        )?;
        let rows = self
            .db
            .prepare(&format!(
                "{CONVERSATION} WHERE {belongs}
                 ORDER BY {first} DESC, c.updated DESC, c.network, c.account, c.id
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![network, limit, offset], conversation_from)?
            .collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    /// How many rows each Inbox filter holds, in one pass.
    pub fn inbox_counts(&self, network: Option<Network>, hidden: &[AccountKey]) -> rusqlite::Result<InboxCounts> {
        let known = known_networks_sql();
        self.db.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM({IS_UNREAD}), 0), COALESCE(SUM({IS_MENTION}), 0),
                        COALESCE(SUM({IS_APP}), 0), COALESCE(SUM({IS_ACTIVITY_BADGE}), 0)
                   FROM conversation c WHERE {IN_INBOX} AND c.network IN {known} AND (?1 IS NULL OR c.network = ?1){}",
                not_these(hidden)
            ),
            params![network.map(|network| word(&network))],
            counts_from,
        )
    }

    /// A network's own list of the conversations that belong to no Space: its pins in order,
    /// then newest first (`Request::Home`). With a folder: what is in it, its own pins first.
    /// Answers a page, how many rows match, and their counts.
    pub fn home(
        &self,
        network: Network,
        account: Option<&AccountKey>,
        folder: Option<&str>,
        shelf: Shelf,
        offset: u32,
        limit: u32,
        hidden: &[AccountKey],
    ) -> rusqlite::Result<(Vec<Conversation>, u32, InboxCounts)> {
        let shelf = match shelf {
            // A pinned chat stands on the network's own list whatever its archive holds: the pin
            // groups it above the rest, archive without a pin stays in its own drill.
            Shelf::Main => "(NOT c.archived OR c.pin IS NOT NULL) AND c.special != 'request'",
            Shelf::Archive => "c.archived AND c.special != 'request'",
            Shelf::Requests => "c.special = 'request'",
        };
        let belongs = format!(
            "c.network = ?1 AND (?2 IS NULL OR c.account = ?2) AND c.space = '' AND c.parent = ''
             AND NOT c.hidden
             AND CASE WHEN ?3 IS NULL THEN {shelf}
                      ELSE instr(c.folders, ',' || ?3 || ',') > 0 AND c.special != 'request' END{}",
            not_these(hidden)
        );
        let in_folder_pins = "(SELECT instr(f.pinned, ',' || c.id || ',') FROM folder f
                                WHERE f.network = c.network AND f.account = c.account AND f.id = ?3)";
        let order = match folder {
            // A folder is a filter: its own pins on top, in its own order.
            Some(_) => format!("coalesce(nullif({in_folder_pins}, 0), 2147483647),"),
            // The whole network's list is Telegram's own: its own pins, then recency. The
            // pins the folders hold are theirs alone, never lifted onto this list.
            None => "coalesce(c.pin, 2147483647),".to_owned(),
        };
        let key = params![word(&network), account.map(|account| account.account.as_str()), folder];
        let counts = self.db.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM({IS_UNREAD}), 0), COALESCE(SUM({IS_MENTION}), 0),
                        COALESCE(SUM({IS_APP}), 0), COALESCE(SUM({IS_ACTIVITY_BADGE}), 0)
                   FROM conversation c WHERE {belongs}"
            ),
            key,
            counts_from,
        )?;
        let mut rows = self
            .db
            .prepare(&format!(
                "{CONVERSATION} WHERE {belongs}
                 ORDER BY {order}
                          c.updated DESC, c.account, c.id
                 LIMIT ?4 OFFSET ?5"
            ))?
            .query_map(
                params![word(&network), account.map(|account| account.account.as_str()), folder, limit, offset],
                conversation_from,
            )?
            .collect::<rusqlite::Result<Vec<protocol::Conversation>>>()?;
        // A chat a folder pins is pinned on that folder's tab: its place among the folder's
        // pins is written into the answer, since the stored row keeps no folder places. A pin
        // of the chat's own stands, and the network's whole list lifts nothing.
        if let Some(folder) = folder {
            let pins = self.folder_pins(&word(&network), folder)?;
            for row in &mut rows {
                if row.pin.is_none() {
                    if let Some(place) = pins.get(&(row.key.account.clone(), row.key.id.clone())) {
                        row.pin = Some(*place);
                    }
                }
            }
        }
        Ok((rows, counts.all, counts))
    }

    /// Which chats one folder pins, by account and chat id, with the folder's place for each.
    fn folder_pins(&self, network: &str, folder: &str) -> rusqlite::Result<HashMap<(String, String), i32>> {
        let mut statement = self
            .db
            .prepare("SELECT account, pinned FROM folder WHERE network = ?1 AND id = ?2 AND pinned != ''")?;
        let held: Vec<(String, String)> = statement
            .query_map(params![network, folder], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut pins: HashMap<(String, String), i32> = HashMap::new();
        for (account, pinned) in held {
            for (at, id) in from_id_list(&pinned).into_iter().enumerate() {
                let place = at as i32 + 1;
                pins.entry((account.clone(), id)).and_modify(|kept| *kept = (*kept).min(place)).or_insert(place);
            }
        }
        Ok(pins)
    }

    /// A forum's topics: its pins in order, then newest first, and how many there are.
    pub fn topics(&self, forum: &Key, offset: u32, limit: u32) -> rusqlite::Result<(Vec<Conversation>, u32)> {
        let belongs = "c.network = ?1 AND c.account = ?2 AND c.parent = ?3 AND NOT c.hidden";
        let key = params![word(&forum.network), forum.account, forum.id];
        let total = self.db.query_row(&format!("SELECT COUNT(*) FROM conversation c WHERE {belongs}"), key, |row| row.get(0))?;
        let rows = self
            .db
            .prepare(&format!(
                "{CONVERSATION} WHERE {belongs}
                 ORDER BY coalesce(c.pin, 2147483647), c.updated DESC, c.id LIMIT ?4 OFFSET ?5"
            ))?
            .query_map(params![word(&forum.network), forum.account, forum.id, limit, offset], conversation_from)?
            .collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    /// A forum's topics whose title matches `query` (case-insensitive substring).
    pub fn topics_matching(&self, forum: &Key, query: &str, offset: u32, limit: u32) -> rusqlite::Result<(Vec<Conversation>, u32)> {
        let escaped = query
            .to_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        let belongs = "c.network = ?1 AND c.account = ?2 AND c.parent = ?3 AND NOT c.hidden AND lower(c.title) LIKE ?4 ESCAPE '\\'";
        let total = self.db.query_row(
            &format!("SELECT COUNT(*) FROM conversation c WHERE {belongs}"),
            params![word(&forum.network), forum.account, forum.id, pattern],
            |row| row.get(0),
        )?;
        let rows = self
            .db
            .prepare(&format!(
                "{CONVERSATION} WHERE {belongs}
                 ORDER BY coalesce(c.pin, 2147483647), c.updated DESC, c.id LIMIT ?5 OFFSET ?6"
            ))?
            .query_map(params![word(&forum.network), forum.account, forum.id, pattern, limit, offset], conversation_from)?
            .collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    /// The topic of a forum that opening it lands on, as a page of one. Telegram lands on the
    /// newest unread (a mention counts as unread here, as everywhere), else General, its own
    /// first topic (`polish/03` §2), once its topics were asked of the network. Discord's posts
    /// leave the rows at READY (`polish/01` §3, N14), so its landing reads them here and is the
    /// newest-activity post, read or not. Empty until those rows exist.
    pub fn landing(&self, forum: &Key) -> rusqlite::Result<(Vec<Conversation>, u32)> {
        let belongs = "c.network = ?1 AND c.account = ?2 AND c.parent = ?3 AND NOT c.hidden";
        let sql = |where_more: &str| format!("{CONVERSATION} WHERE {belongs} {where_more} LIMIT 1");
        let key = params![word(&forum.network), forum.account, forum.id];
        let topic = match forum.network {
            Network::Discord => self.db.query_row(&sql("ORDER BY c.updated DESC, c.id"), key, conversation_from).optional()?,
            _ => {
                let unread = self.db.query_row(&sql("AND (c.unread > 0 OR c.mentions > 0) ORDER BY c.updated DESC, c.id"), key, conversation_from).optional()?;
                match unread {
                    Some(topic) => Some(topic),
                    None => self.db.query_row(&sql("AND c.root = '1'"), key, conversation_from).optional()?,
                }
            }
        };
        Ok((topic.iter().cloned().collect(), u32::from(topic.is_some())))
    }

    /// The followed threads of a Space, newest first, and how many there are.
    pub fn threads(&self, space: &Key, offset: u32, limit: u32) -> rusqlite::Result<(Vec<Conversation>, u32)> {
        let belongs = "c.network = ?1 AND c.account = ?2 AND c.kind = 'thread' AND c.followed
             AND (c.space = ?3 OR c.parent IN (SELECT p.id FROM conversation p
                   WHERE p.network = ?1 AND p.account = ?2 AND p.space = ?3))";
        let key = params![word(&space.network), space.account, space.id];
        let total = self.db.query_row(&format!("SELECT COUNT(*) FROM conversation c WHERE {belongs}"), key, |row| row.get(0))?;
        let rows = self
            .db
            .prepare(&format!("{CONVERSATION} WHERE {belongs} ORDER BY c.updated DESC, c.id LIMIT ?4 OFFSET ?5"))?
            .query_map(params![word(&space.network), space.account, space.id, limit, offset], conversation_from)?
            .collect::<rusqlite::Result<_>>()?;
        Ok((rows, total))
    }

    /// The composer lock on threads and forum posts already stored under this server.
    /// A tree replacement leaves a row that names its parent, so the gate has to be written
    /// onto those rows itself. Each pair is the conversation and the space it sits in, empty
    /// when a post has no place in the tree. Only rows whose lock changed are returned.
    pub fn restamp_threads(&mut self, space: &Key, read_only: bool, reason: &str) -> rusqlite::Result<Vec<(String, String)>> {
        let belongs = "network = ?1 AND account = ?2 AND kind = 'thread' AND parent != ''
            AND (space = ?3 OR parent IN (
                SELECT parent_row.id FROM conversation AS parent_row
                 WHERE parent_row.network = ?1 AND parent_row.account = ?2 AND parent_row.space = ?3
            ))
            AND (read_only != ?4 OR read_only_reason != ?5)";
        let network = word(&space.network);
        let changed: Vec<(String, String)> = self
            .db
            .prepare(&format!("SELECT id, space FROM conversation WHERE {belongs}"))?
            .query_map(params![network, space.account, space.id, read_only, reason], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if changed.is_empty() {
            return Ok(changed);
        }
        self.db.execute(
            &format!("UPDATE conversation SET read_only = ?4, read_only_reason = ?5 WHERE {belongs}"),
            params![network, space.account, space.id, read_only, reason],
        )?;
        Ok(changed)
    }

    /// Where the network files a conversation. True if anything changed.
    pub fn set_filing(&mut self, conversation: &Key, filing: &Filing) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE conversation SET folders = ?4, archived = ?5, pin = ?6, hidden = ?7, followed = ?8
              WHERE network = ?1 AND account = ?2 AND id = ?3
                AND (folders != ?4 OR archived != ?5 OR pin IS NOT ?6 OR hidden != ?7 OR followed != ?8)",
            params![
                word(&conversation.network),
                conversation.account,
                conversation.id,
                id_list(&filing.folders, FOLDERS_PER_ROW),
                filing.archived,
                filing.pin,
                filing.hidden,
                filing.followed,
            ],
        )?;
        Ok(changed == 1)
    }

    /// A forum post's tags, counts, picture, reaction, and owner. True if a row changed.
    pub fn set_post(&mut self, conversation: &Key, card: &PostCard) -> rusqlite::Result<bool> {
        let tags = id_list(&card.tags, 20);
        let mut reaction = card.reaction.clone();
        clip(&mut reaction, 80);
        let mut owner = card.owner.clone();
        clip(&mut owner, 80);
        let thumbnail = card.thumbnail.replace(',', "");
        let changed = self.db.execute(
            "UPDATE conversation SET tags = ?4, message_count = ?5, total_message_sent = ?6,
                    thumbnail = ?7, reaction = ?8, owner = ?9
              WHERE network = ?1 AND account = ?2 AND id = ?3
                AND (tags != ?4 OR message_count != ?5 OR total_message_sent != ?6
                     OR thumbnail != ?7 OR reaction != ?8 OR owner != ?9)",
            params![
                word(&conversation.network),
                conversation.account,
                conversation.id,
                tags,
                card.message_count,
                card.total_message_sent,
                thumbnail,
                reaction,
                owner,
            ],
        )?;
        Ok(changed == 1)
    }

    /// Per-conversation moderation and management rights. True if anything changed.
    pub fn set_rights(&mut self, conversation: &Key, rights: protocol::ConversationRights) -> rusqlite::Result<bool> {
        let bits = rights.to_bits();
        let changed = self.db.execute(
            "UPDATE conversation SET rights = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND rights != ?4",
            params![word(&conversation.network), conversation.account, conversation.id, bits],
        )?;
        Ok(changed == 1)
    }

    /// Disappearing-messages timer for a conversation (seconds; `None` or `Some(0)` means off).
    pub fn set_disappearing(&mut self, conversation: &Key, seconds: Option<u32>) -> rusqlite::Result<bool> {
        let value = seconds.filter(|&s| s > 0).map(i64::from);
        let changed = self.db.execute(
            "UPDATE conversation SET disappearing = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND disappearing IS NOT ?4",
            params![word(&conversation.network), conversation.account, conversation.id, value],
        )?;
        Ok(changed == 1)
    }

    // Folders.

    /// The account's folders, all of them, in the network's order. A folder no longer listed goes.
    pub fn replace_folders(&mut self, account: &AccountKey, folders: &[FolderRow]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let key = params![word(&account.network), account.account];
        tx.execute("DELETE FROM folder WHERE network = ?1 AND account = ?2", key)?;
        for folder in folders.iter().take(FOLDERS_LIMIT) {
            let mut name = folder.name.clone();
            clip(&mut name, 100);
            tx.execute(
                "INSERT OR REPLACE INTO folder (network, account, id, name, position, color, spaces, pinned)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    word(&account.network),
                    account.account,
                    folder.id.replace(',', ""),
                    name,
                    folder.position,
                    folder.color,
                    id_list(&folder.spaces, FOLDER_MEMBERS),
                    id_list(&folder.pinned, FOLDER_MEMBERS),
                ],
            )?;
        }
        tx.commit()
    }

    /// A network's folders, or every network's, with what is unread in each.
    pub fn folders(&self, network: Option<Network>) -> rusqlite::Result<Vec<Folder>> {
        let inside = "c.network = f.network AND c.account = f.account AND NOT c.hidden
                      AND (instr(c.folders, ',' || f.id || ',') > 0
                           OR (c.space != '' AND instr(f.spaces, ',' || c.space || ',') > 0))";
        self.db
            .prepare(&format!(
                "SELECT f.network, f.account, f.id, f.name, f.position, f.color, f.spaces,
                        (SELECT COUNT(*) FROM conversation c WHERE {inside} AND NOT c.muted
                           AND (c.unread > 0 OR c.mentions > 0)),
                        (SELECT COALESCE(SUM(c.mentions), 0) FROM conversation c WHERE {inside})
                   FROM folder f WHERE ?1 IS NULL OR f.network = ?1
                  ORDER BY f.network, f.account, f.position, f.id"
            ))?
            .query_map(params![network.map(|network| word(&network))], |row| {
                let Some(key) = known_key_at(row)? else {
                    return Ok(None);
                };
                Ok(Some(Folder {
                    key,
                    name: row.get(3)?,
                    position: row.get(4)?,
                    color: row.get(5)?,
                    spaces: from_id_list(&row.get::<_, String>(6)?),
                    unread: row.get(7)?,
                    mentions: row.get(8)?,
                }))
            })?
            .filter_map(Result::transpose)
            .collect()
    }

    /// A Space's own settings: muted as a whole, and the user's "hide muted channels".
    pub fn set_space_flags(&mut self, space: &Key, muted: bool, hide_muted: bool) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE space SET muted = ?4, hide_muted = ?5
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND (muted != ?4 OR hide_muted != ?5)",
            params![word(&space.network), space.account, space.id, muted, hide_muted],
        )?;
        Ok(changed == 1)
    }

    pub fn set_space_can_create_channels(&mut self, space: &Key, can: bool) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE space SET can_create_channels = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND can_create_channels != ?4",
            params![word(&space.network), space.account, space.id, can],
        )?;
        Ok(changed == 1)
    }

    pub fn set_space_can_create_invites(&mut self, space: &Key, can: bool) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE space SET can_create_invites = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND can_create_invites != ?4",
            params![word(&space.network), space.account, space.id, can],
        )?;
        Ok(changed == 1)
    }

    pub fn set_space_opt_in(&mut self, space: &Key, opt_in: bool) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE space SET opt_in_channels = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND opt_in_channels != ?4",
            params![word(&space.network), space.account, space.id, opt_in],
        )?;
        Ok(changed == 1)
    }

    pub fn set_space_rights(&mut self, space: &Key, rights: protocol::SpaceRights) -> rusqlite::Result<bool> {
        let bits = rights.to_bits();
        let changed = self.db.execute(
            "UPDATE space SET rights = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND rights != ?4",
            params![word(&space.network), space.account, space.id, bits],
        )?;
        Ok(changed == 1)
    }

    pub fn set_space_manage(&mut self, space: &Key, webhooks: bool, guild: bool, expressions: bool) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE space SET can_manage_webhooks = ?4, can_manage_guild = ?5, can_manage_expressions = ?6
              WHERE network = ?1 AND account = ?2 AND id = ?3
                AND (can_manage_webhooks != ?4 OR can_manage_guild != ?5 OR can_manage_expressions != ?6)",
            params![word(&space.network), space.account, space.id, webhooks, guild, expressions],
        )?;
        Ok(changed == 1)
    }

    // Previews.

    /// The newest message as a line, for a network that lists only that. Kept only when it is
    /// not older than what the row already shows, or the row shows nothing.
    pub fn set_preview(&mut self, conversation: &Key, line: &PreviewLine) -> rusqlite::Result<bool> {
        let mut text = line.text.clone();
        clip(&mut text, 120);
        let mut sender = if line.mine { String::new() } else { line.sender.clone() };
        clip(&mut sender, 80);
        let changed = self.db.execute(
            "UPDATE conversation SET preview = ?4, preview_from = ?5, preview_mine = ?6, preview_id = ?7,
                    updated = max(updated, ?8), preview_expires = ?9
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND (?8 >= updated OR preview_id = '')
                AND (preview != ?4 OR preview_from != ?5 OR preview_mine != ?6 OR preview_id != ?7 OR updated < ?8
                     OR preview_expires IS NOT ?9)",
            params![
                word(&conversation.network),
                conversation.account,
                conversation.id,
                text,
                sender,
                line.mine,
                line.id,
                line.sent,
                line.expires_at
            ],
        )?;
        Ok(changed == 1)
    }

    /// The other side has read my messages up to `message_id`. True if the row changed.
    pub fn set_seen(&mut self, conversation: &Key, message_id: &str) -> rusqlite::Result<bool> {
        self.set_receipt(conversation, "seen_to", message_id)
    }

    /// My messages up to `message_id` reached the other side's device. True if the row changed.
    pub fn set_delivered(&mut self, conversation: &Key, message_id: &str) -> rusqlite::Result<bool> {
        self.set_receipt(conversation, "delivered_to", message_id)
    }

    /// Files a receipt: the mark `column` (`seen_to` or `delivered_to`) names the last of my
    /// messages it covers, and only moves forward. An id that carries its own order says which
    /// of two messages is later, so a receipt for an earlier one is dropped. A UUID (Tiny) says
    /// nothing: there the receipt heard last stands, unless the store holds both messages and
    /// places this one first, as when a list fetched before a live read arrives after it.
    fn set_receipt(&mut self, conversation: &Key, column: &str, message_id: &str) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            &format!(
                "UPDATE conversation SET {column} = ?4
                  WHERE network = ?1 AND account = ?2 AND id = ?3 AND {column} != ?4
                    AND ({column} = ''
                         OR (NOT ?5 AND (length({column}), {column}) < (length(?4), ?4))
                         OR (?5 AND NOT {older}))",
                older = Self::before_marker(column)
            ),
            params![word(&conversation.network), conversation.account, conversation.id, message_id, is_uuid(message_id)],
        )?;
        Ok(changed == 1)
    }

    /// SQL that is true when the store holds the message `?4` of the conversation `?1`, `?2`,
    /// `?3`, holds the message its `marker` column names, and places `?4` before that one, in
    /// the order the messages are read ([`PLACE`]). False when it does not hold both, or when
    /// `?4` is not earlier.
    fn before_marker(marker: &str) -> String {
        format!(
            "EXISTS (SELECT 1 FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4
                        AND {PLACE} < (SELECT {PLACE_TERMS} FROM message
                                        WHERE network = ?1 AND account = ?2 AND conversation = ?3
                                          AND id = conversation.{marker}))"
        )
    }

    /// Of these rows, the ones with no preview line yet.
    pub fn previewless(&self, rows: &[Key]) -> rusqlite::Result<Vec<Key>> {
        let mut query = self.db.prepare(
            "SELECT 1 FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3 AND preview = ''",
        )?;
        let mut missing = Vec::new();
        for row in rows {
            if query.exists(params![word(&row.network), row.account, row.id])? {
                missing.push(row.clone());
            }
        }
        Ok(missing)
    }

    /// Conversations whose title contains `query`, most recently active first.
    pub fn find(&self, network: Option<Network>, query: &str, limit: u32) -> rusqlite::Result<Vec<Conversation>> {
        let known = known_networks_sql();
        let pattern = format!("%{}", like_prefix(query));
        self.db
            .prepare(&format!(
                "{CONVERSATION} WHERE c.network IN {known} AND (?1 IS NULL OR c.network = ?1) AND c.title LIKE ?2 ESCAPE '\\'
                 ORDER BY c.updated DESC, c.network, c.account, c.id LIMIT ?3"
            ))?
            .query_map(params![network.map(|network| word(&network)), pattern, limit], conversation_from)?
            .collect()
    }

    /// Filtered search within one account's cached messages, used by the Demo adapter and
    /// filtered network search. Applies `from`, `has` (Files/Links/Images), `before`, `after`,
    /// and `mentions_me`.
    pub fn search_account_filtered(
        &self,
        account: &AccountKey,
        conversation: Option<&str>,
        space: Option<&str>,
        query: &str,
        filters: &protocol::SearchFilters,
        limit: u32,
    ) -> rusqlite::Result<Vec<MessageHit>> {
        let pattern = format!("%{}%", like_prefix(query));
        let mut stmt = self.db.prepare(&format!(
            "SELECT m.network, m.account, m.conversation, m.id, m.sent, m.text, m.body, c.title,
                    COALESCE(s.name, ''), c.age_restricted
               FROM message m
               JOIN conversation c ON c.network = m.network AND c.account = m.account
                  AND c.id = m.conversation
               LEFT JOIN space s ON s.network = c.network AND s.account = c.account AND s.id = c.space
               WHERE m.pending = 0
                 AND m.network = ?1 AND m.account = ?2
                 AND (?3 = '' OR m.text LIKE ?3 ESCAPE '\\')
                 AND (?4 IS NULL OR m.conversation = ?4)
                 AND (?5 IS NULL OR c.space = ?5)
                 AND (?6 IS NULL OR m.sent < ?6)
                 AND (?7 IS NULL OR m.sent > ?7)
                 AND (m.expires IS NULL OR m.expires > ?8)
                 AND IFNULL(json_extract(m.body, '$.ephemeral'), 0) != 1
                 AND NOT c.hidden AND c.special != 'request'
                 {NEWEST_FIRST_M}"
        ))?;
        let rows = stmt.query_map(
            params![
                word(&account.network),
                account.account,
                if query.is_empty() { "" } else { pattern.as_str() },
                conversation,
                space,
                filters.before,
                filters.after,
                crate::hub::now(),
            ],
            |row| {
                let text: String = row.get(5)?;
                let body: String = row.get(6)?;
                let message: Message = serde_json::from_str(&body).map_err(broken)?;
                Ok((
                    MessageHit {
                        conversation: key_at(row)?,
                        message_id: row.get(3)?,
                        sent: row.get(4)?,
                        sender: message.sender.name.clone(),
                        snippet: snippet(&text, query),
                        title: row.get(7)?,
                        space_title: row.get(8)?,
                        outgoing: message.outgoing,
                        age_restricted: row.get(9)?,
                    },
                    message,
                ))
            },
        )?;
        let mut out = Vec::new();
        for item in rows {
            let (hit, msg) = item?;
            if let Some(from) = &filters.from {
                if msg.sender.id != from.id {
                    continue;
                }
            }
            if filters.mentions_me && !msg.mentions_me {
                continue;
            }
            if let Some(in_ch) = &filters.in_channel {
                if hit.conversation.id != in_ch.id {
                    continue;
                }
            }
            if let Some(pinned) = filters.pinned {
                if msg.pinned != pinned {
                    continue;
                }
            }
            if let Some(has) = filters.has {
                let ok = match has {
                    protocol::SearchHas::Files => !msg.attachments.is_empty(),
                    protocol::SearchHas::Images => msg
                        .attachments
                        .iter()
                        .any(|a| matches!(a.file.kind, protocol::MediaKind::Image | protocol::MediaKind::Gif)),
                    protocol::SearchHas::Videos => msg
                        .attachments
                        .iter()
                        .any(|a| matches!(a.file.kind, protocol::MediaKind::Video)),
                    protocol::SearchHas::Sounds => msg
                        .attachments
                        .iter()
                        .any(|a| matches!(a.file.kind, protocol::MediaKind::Audio)),
                    protocol::SearchHas::Stickers => msg.attachments.iter().any(|a| a.sticker),
                    protocol::SearchHas::Embeds => !msg.previews.is_empty(),
                    protocol::SearchHas::Polls => msg.poll.is_some(),
                    protocol::SearchHas::Links => {
                        !msg.previews.is_empty()
                            || msg.text.contains("http://")
                            || msg.text.contains("https://")
                            || msg.spans.iter().any(|s| matches!(s.style, protocol::Style::Link { .. }))
                    }
                };
                if !ok {
                    continue;
                }
            }
            out.push(hit);
            if out.len() >= limit as usize {
                break;
            }
        }
        Ok(out)
    }

    /// Cached messages whose text contains `query`, newest first. Hidden conversations and
    /// message requests are not in it, and nor are messages that never went: both are kept out
    /// of everything that counts, and a search does not get around that. The cache alone: what
    /// a network itself finds lands when it answers, which is the shell's own later ask.
    pub fn search_messages(
        &self,
        conversation: Option<&Key>,
        network: Option<Network>,
        space: Option<&Key>,
        query: &str,
        limit: u32,
    ) -> rusqlite::Result<Vec<MessageHit>> {
        self.search_scoped(conversation, network, space, None, query, limit)
    }

    pub fn search_scoped(
        &self,
        conversation: Option<&Key>,
        network: Option<Network>,
        space: Option<&Key>,
        home: Option<&AccountKey>,
        query: &str,
        limit: u32,
    ) -> rusqlite::Result<Vec<MessageHit>> {
        let known = known_networks_sql();
        let pattern = format!("%{}%", like_prefix(query));
        self.db
            .prepare(&format!(
                "SELECT m.network, m.account, m.conversation, m.id, m.sent, m.text, m.body, c.title,
                        COALESCE(s.name, ''), c.age_restricted
                   FROM message m
                   JOIN conversation c ON c.network = m.network AND c.account = m.account
                      AND c.id = m.conversation
                   LEFT JOIN space s ON s.network = c.network AND s.account = c.account AND s.id = c.space
                   WHERE m.pending = 0 AND m.network IN {known} AND m.text LIKE ?8 ESCAPE '\\'
                     AND (?1 IS NULL OR m.network = ?1)
                     AND (?2 IS NULL OR (m.network = ?2 AND m.account = ?3 AND m.conversation = ?4))
                     AND (?5 IS NULL OR (c.network = ?5 AND c.account = ?6 AND c.space = ?7))
                     AND (m.expires IS NULL OR m.expires > ?10)
                     AND (?11 IS NULL OR (c.network = ?11 AND c.account = ?12 AND c.kind IN ('direct', 'group')))
                     AND IFNULL(json_extract(m.body, '$.ephemeral'), 0) != 1
                     AND NOT c.hidden AND c.special != 'request'
                   {NEWEST_FIRST_M} LIMIT ?9",
            ))?
            .query_map(
                params![
                    network.map(|network| word(&network)),
                    conversation.map(|key| word(&key.network)),
                    conversation.map(|key| key.account.as_str()),
                    conversation.map(|key| key.id.as_str()),
                    space.map(|key| word(&key.network)),
                    space.map(|key| key.account.as_str()),
                    space.map(|key| key.id.as_str()),
                    pattern,
                    limit,
                    crate::hub::now(),
                    home.map(|key| word(&key.network)),
                    home.map(|key| key.account.as_str()),
                ],
                |row| {
                    let text: String = row.get(5)?;
                    let body: String = row.get(6)?;
                    let message: Message = serde_json::from_str(&body).map_err(broken)?;
                    Ok(MessageHit {
                        conversation: key_at(row)?,
                        message_id: row.get(3)?,
                        sent: row.get(4)?,
                        sender: message.sender.name,
                        snippet: snippet(&text, query),
                        title: row.get(7)?,
                        space_title: row.get(8)?,
                        outgoing: message.outgoing,
                        age_restricted: row.get(9)?,
                    })
                },
            )?
            .collect()
    }

    /// What the user typed and did not send. False when there is no such conversation.
    pub fn set_draft(&mut self, conversation: &Key, draft: &str) -> rusqlite::Result<bool> {
        let mut draft = draft.to_owned();
        clip(&mut draft, DRAFT_LIMIT);
        let changed = self.db.execute(
            "UPDATE conversation SET draft = ?4 WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&conversation.network), conversation.account, conversation.id, draft],
        )?;
        Ok(changed == 1)
    }

    /// The encryption label of one conversation, after a live upgrade. The rest of the row stays.
    /// False when there is no such conversation, or the label was already this.
    pub fn set_encryption(
        &mut self,
        conversation: &Key,
        encryption: protocol::Encryption,
    ) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE conversation SET encryption = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND encryption != ?4",
            params![
                word(&conversation.network),
                conversation.account,
                conversation.id,
                word(&encryption)
            ],
        )?;
        Ok(changed == 1)
    }

    fn message_place(&self, conversation: &Key, id: &str) -> Option<(i64, u32, i64)> {
        self.db
            .query_row(
                "SELECT sent, coalesce(json_extract(body, '$.sent_subsec_millis'), 0), seq FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                params![word(&conversation.network), conversation.account, conversation.id, id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Whether `newer` is a later message than `older`. Private sender time wins, then the
    /// server sequence when both rows have one. Otherwise snowflakes, Telegram ids and Slack
    /// timestamps use [`id_is_ahead`]. UUID text order is not a clock.
    fn cursor_ahead(&self, conversation: &Key, newer: &str, older: &str) -> bool {
        if newer.is_empty() || older.is_empty() || newer == older {
            return false;
        }
        if let (Some((left, left_millis, left_seq)), Some((right, right_millis, right_seq))) =
            (self.message_place(conversation, newer), self.message_place(conversation, older))
        {
            if (left, left_millis) != (right, right_millis) {
                return (left, left_millis) > (right, right_millis);
            }
            if left_seq > 0 && right_seq > 0 && left_seq != right_seq {
                return left_seq > right_seq;
            }
        }
        if is_uuid(newer) || is_uuid(older) {
            return false;
        }
        id_is_ahead(newer, older)
    }

    /// True when a UUID is involved and neither timestamp nor sequence orders the ids.
    fn ids_incomparable(&self, conversation: &Key, left: &str, right: &str) -> bool {
        if left.is_empty() || right.is_empty() || left == right || (!is_uuid(left) && !is_uuid(right)) {
            return false;
        }
        !self.cursor_ahead(conversation, left, right) && !self.cursor_ahead(conversation, right, left)
    }

    /// The unread state the network reported: at connect, or when another device read it. The
    /// preview is left alone; it comes from messages. Mentions going up are noticed: the Inbox
    /// keeps a channel a day after it mentioned me.
    ///
    /// A count older than what this install already marked read is a lost tell (ack still in
    /// flight, or a Tiny channel list with unread and no cursor at the same `updated`), not the
    /// truth: the badge stays cleared and `last_read` never moves backwards. That same list must
    /// not clear a badge a live message already raised: Tiny channels have no cursor, and their
    /// ids are UUIDs, so text order cannot say the preview was already read. A newer `updated`
    /// with no cursor is real activity (Discord's unread push) and may raise the badge again.
    pub fn set_unread_reactions(&mut self, conversation: &Key, unread_reactions: u32) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE conversation SET unread_reactions = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND unread_reactions != ?4",
            params![word(&conversation.network), conversation.account, conversation.id, unread_reactions],
        )?;
        Ok(changed > 0)
    }

    pub fn set_mentions_count(&mut self, conversation: &Key, mentions: u32) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE conversation SET mentions = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND mentions != ?4",
            params![word(&conversation.network), conversation.account, conversation.id, mentions],
        )?;
        Ok(changed > 0)
    }

    pub fn set_counts(
        &self,
        conversation: &Key,
        unread: u32,
        mentions: u32,
        last_read: Option<&str>,
        updated: i64,
    ) -> rusqlite::Result<bool> {
        let current: Option<(u32, u32, String, String, i64)> = self
            .db
            .prepare_cached(
                "SELECT unread, mentions, last_read, preview_id, updated FROM conversation
                  WHERE network = ?1 AND account = ?2 AND id = ?3",
            )?
            .query_row(
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?;
        let Some((have_unread, have_mentions, have_read, preview, have_updated)) = current else {
            return Ok(false);
        };
        let net_read = last_read.filter(|id| !id.is_empty());
        // Local marker newer than the network's: keep ours, ignore its badge.
        let local_ahead = !have_read.is_empty() && net_read.is_some_and(|net| self.cursor_ahead(conversation, &have_read, net));
        // A cursor this store cannot order, on a list that is not newer, must not rewind.
        let cursor_unordered = net_read.is_some_and(|net| {
            !have_read.is_empty()
                && have_read != net
                && !self.cursor_ahead(conversation, &have_read, net)
                && !self.cursor_ahead(conversation, net, &have_read)
        });
        let local_ahead = local_ahead || (cursor_unordered && updated <= have_updated);
        // Caught up when nothing still unread sits past the marker. A different UUID preview
        // with a live badge is not caught up: text order would say the older id was newer.
        let preview_ahead = have_unread > 0
            && !preview.is_empty()
            && preview != have_read
            && (self.cursor_ahead(conversation, &preview, &have_read) || self.ids_incomparable(conversation, &preview, &have_read));
        let caught_up = !have_read.is_empty() && !preview_ahead;
        let stale_list = net_read.is_none() && updated <= have_updated;

        let (unread, mentions, marker) = if local_ahead {
            (have_unread, have_mentions, None)
        } else if stale_list && caught_up {
            (unread.min(have_unread), mentions.min(have_mentions), None)
        } else if stale_list {
            (unread.max(have_unread), mentions.max(have_mentions), None)
        } else {
            (unread, mentions, net_read)
        };

        let mut statement = self.db.prepare_cached(
            "UPDATE conversation SET
                 noticed = CASE WHEN ?5 > mentions THEN CAST(strftime('%s', 'now') AS INTEGER) ELSE noticed END,
                 unread = ?4, mentions = ?5, updated = max(updated, ?7),
                 last_read = CASE WHEN ?6 IS NULL THEN last_read ELSE ?6 END
              WHERE network = ?1 AND account = ?2 AND id = ?3
                AND (unread != ?4 OR mentions != ?5 OR updated < ?7
                     OR (?6 IS NOT NULL AND last_read != ?6))",
        )?;
        let changed = statement.execute(
            params![
                word(&conversation.network),
                conversation.account,
                conversation.id,
                unread,
                mentions,
                marker,
                updated
            ],
        )?;
        Ok(changed == 1)
    }

    fn set_flag(&self, conversation: &Key, column: &str, on: bool) -> rusqlite::Result<bool> {
        let mut statement = self.db.prepare_cached(&format!(
            "UPDATE conversation SET {column} = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND {column} != ?4"
        ))?;
        let changed = statement.execute(
            params![word(&conversation.network), conversation.account, conversation.id, on],
        )?;
        Ok(changed == 1)
    }

    pub fn set_muted(&mut self, conversation: &Key, muted: bool) -> rusqlite::Result<bool> {
        self.set_flag(conversation, "muted", muted)
    }

    /// Commit one server at a time. Forum posts can have counts without a mute,
    /// and a voice channel can have a mute without unread state.
    pub(crate) fn set_tree_state(
        &mut self,
        account: &AccountKey,
        counts: &[ChannelCounts],
        mutes: &[(&str, bool)],
    ) -> rusqlite::Result<Vec<Key>> {
        // The row helpers use this same connection. Keep the outer exclusive borrow
        // while sharing the connection with them, and roll back on any row error.
        let tx = self.db.unchecked_transaction()?;
        let mut changes = Vec::new();
        let mut counted = std::collections::HashSet::new();
        for row in counts {
            let key = Key::new(account, &row.id);
            if let Some(id) = &row.newest {
                self.note_newest(&key, id)?;
            }
            if self.set_counts(&key, row.unread, row.mentions, row.last_read.as_deref(), row.updated)? {
                counted.insert(row.id.as_str());
                changes.push(key);
            }
        }
        for &(id, muted) in mutes {
            let key = Key::new(account, id);
            if self.set_flag(&key, "muted", muted)? && !counted.contains(id) {
                changes.push(key);
            }
        }
        tx.commit()?;
        Ok(changes)
    }

    pub fn set_starred(&mut self, conversation: &Key, starred: bool) -> rusqlite::Result<bool> {
        self.set_flag(conversation, "starred", starred)
    }

    // Reminders.

    /// Puts a reminder on a message, or takes it back with `None`. Only a message the cache
    /// holds can be reminded about, so the id cannot name something else. Setting on a message
    /// that has one replaces its time; taking one back that is not there is fine. An account at
    /// [`REMINDER_CAP`] takes no new one, but always replaces what it has.
    pub fn remind(&mut self, conversation: &Key, message_id: &str, due: Option<i64>) -> rusqlite::Result<RemindOutcome> {
        let network = word(&conversation.network);
        if let Some(due) = due {
            let known = self
                .db
                .query_row(
                    "SELECT 1 FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                    params![network, conversation.account, conversation.id, message_id],
                    |row| Ok(()),
                )
                .optional()?
                .is_some();
            if !known {
                return Ok(RemindOutcome::Missing);
            }
            let had = self
                .db
                .query_row(
                    "SELECT 1 FROM reminder WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND message_id = ?4",
                    params![network, conversation.account, conversation.id, message_id],
                    |row| Ok(()),
                )
                .optional()?
                .is_some();
            if !had {
                let held: u32 = self.db.query_row(
                    "SELECT count(*) FROM reminder WHERE network = ?1 AND account = ?2",
                    params![network, conversation.account],
                    |row| row.get(0),
                )?;
                if held as usize >= REMINDER_CAP {
                    return Ok(RemindOutcome::Full);
                }
            }
            self.db.execute(
                "INSERT OR REPLACE INTO reminder (network, account, conversation, message_id, due, created)
                  VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![network, conversation.account, conversation.id, message_id, due, crate::hub::now()],
            )?;
            return Ok(RemindOutcome::Set);
        }
        self.db.execute(
            "DELETE FROM reminder WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND message_id = ?4",
            params![network, conversation.account, conversation.id, message_id],
        )?;
        Ok(RemindOutcome::Cleared)
    }

    /// The reminders still waiting in one conversation, due first.
    pub fn reminders(&self, conversation: &Key) -> rusqlite::Result<Vec<protocol::MessageReminder>> {
        let mut query = self.db.prepare(
            "SELECT message_id, due FROM reminder
              WHERE network = ?1 AND account = ?2 AND conversation = ?3 ORDER BY due",
        )?;
        let rows = query.query_map(
            params![word(&conversation.network), conversation.account, conversation.id],
            |row| Ok(protocol::MessageReminder { message_id: row.get(0)?, due: row.get(1)? }),
        )?;
        rows.collect()
    }

    /// What is due now, oldest first, with the words each message had. A conversation that has
    /// left the cache (signed out) holds nothing back here: its reminders wait until it is
    /// back. At most [`DUE_SWEEP`] at once; the rest come with the next wake.
    pub fn due_reminders(&self, now: i64) -> rusqlite::Result<Vec<(Key, String, String)>> {
        let known = known_networks_sql();
        let mut query = self.db.prepare(&format!(
            "SELECT r.network, r.account, r.conversation, r.message_id, COALESCE(m.text, '')
              FROM reminder r
              JOIN conversation c ON c.network = r.network AND c.account = r.account AND c.id = r.conversation
              LEFT JOIN message m ON m.network = r.network AND m.account = r.account AND m.conversation = r.conversation AND m.id = r.message_id
              WHERE r.network IN {known} AND r.due <= ?1 ORDER BY r.due LIMIT ?2"
        ))?;
        let rows = query.query_map(params![now, DUE_SWEEP as i64], |row| {
            let Some(network) = known_network(row.get(0)?) else {
                return Ok(None);
            };
            let account = AccountKey { network, account: row.get(1)? };
            Ok(Some((Key::new(&account, row.get::<_, String>(2)?), row.get(3)?, row.get(4)?)))
        })?;
        rows.filter_map(Result::transpose).collect()
    }

    /// When the next reminder still waiting is due, if one is.
    pub fn next_reminder_due(&self) -> rusqlite::Result<Option<i64>> {
        let known = known_networks_sql();
        self.db.query_row(
            &format!("SELECT min(due) FROM reminder WHERE network IN {known}"),
            [],
            |row| row.get::<_, Option<i64>>(0),
        )
    }

    /// The user read the conversation up to `message_id`. An empty id means the newest message
    /// this store knows (`preview_id`), which is how "mark as read" works before history has
    /// loaded. A marker older than the one already stored is ignored, so seeing an earlier
    /// message on screen cannot undo a catch-up. True when the row changed.
    pub fn mark_read(&mut self, conversation: &Key, message_id: &str) -> rusqlite::Result<bool> {
        let target = if message_id.is_empty() { self.preview_id(conversation)? } else { message_id.to_owned() };
        let current: Option<(u32, u32, String)> = self
            .db
            .query_row(
                "SELECT unread, mentions, last_read FROM conversation
                  WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((unread, mentions, last_read)) = current else {
            return Ok(false);
        };
        // Never move the marker backwards. An empty target still clears a badge. UUID text
        // order is not time, so a later Tiny message that sorts first still becomes the cursor.
        let marker = if !target.is_empty() && (last_read.is_empty() || self.cursor_ahead(conversation, &target, &last_read)) {
            target
        } else {
            last_read.clone()
        };
        if unread == 0 && mentions == 0 && marker == last_read {
            return Ok(false);
        }
        let changed = self.db.execute(
            "UPDATE conversation SET unread = 0, mentions = 0, last_read = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&conversation.network), conversation.account, conversation.id, marker],
        )?;
        Ok(changed == 1)
    }

    /// `message_id` is the first message that counts as unread. Empty means the newest message
    /// stored. The marker becomes the newest stored id strictly before that, in the order the
    /// messages are read: the one the window shows above it. That is time, then the server's
    /// sequence, since a Tiny id is a UUID whose text says nothing about time. The marker may
    /// be older than the one already held, and the badge is counted from what is stored. When
    /// no messages are stored yet, the badge still becomes at least one and the ack target is empty
    /// (for networks with a dialog-level unread mark). `None` when the conversation is missing.
    /// The pair is the ack target (empty when the first stored message is the one marked or no
    /// messages are stored) and how many of the unread messages mention me.
    pub fn mark_unread(&mut self, conversation: &Key, message_id: &str) -> rusqlite::Result<Option<(String, u32)>> {
        let have = self.conversation_row_exists(conversation)?;
        if !have {
            return Ok(None);
        }
        let target = if message_id.is_empty() { self.newest(conversation)?.unwrap_or_default() } else { message_id.to_owned() };
        if target.is_empty() {
            self.mark_unread_badge(conversation)?;
            return Ok(Some((String::new(), 0)));
        }
        let marker = self.message_before(conversation, &target)?;
        let (unread, mentions) = self.unread_from(conversation, &target, true)?;
        self.db.execute(
            "UPDATE conversation SET unread = ?4, mentions = ?5, last_read = ?6
              WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&conversation.network), conversation.account, conversation.id, unread, mentions, marker],
        )?;
        Ok(Some((marker, mentions)))
    }

    /// Takes a read back: the marker returns to `last_read` and the badge to what it was, plus
    /// what came since. The messages in between may not be stored, so they are not counted here.
    /// Answers as [`Self::mark_unread`] does.
    pub fn restore_unread(&mut self, conversation: &Key, last_read: &str, unread: u32, mentions: u32) -> rusqlite::Result<Option<(String, u32)>> {
        self.db
            .query_row(
                "UPDATE conversation SET unread = unread + ?4, mentions = mentions + ?5, last_read = ?6
                  WHERE network = ?1 AND account = ?2 AND id = ?3 RETURNING mentions",
                params![word(&conversation.network), conversation.account, conversation.id, unread, mentions, last_read],
                |row| Ok((last_read.to_owned(), row.get(0)?)),
            )
            .optional()
    }

    /// The user marked the conversation unread on another device via a dialog-level flag.
    /// The badge becomes at least one and the read marker stays, so a later read can still say
    /// how far it had been seen. True when the badge changed.
    pub fn mark_unread_badge(&mut self, conversation: &Key) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE conversation SET unread = 1
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND unread < 1",
            params![word(&conversation.network), conversation.account, conversation.id],
        )?;
        Ok(changed == 1)
    }

    /// A deliberate rewind from another device: `last_read` is the last message that still
    /// counts as read. Messages stored after it become unread. `mention_count` is the network's
    /// figure when it sent one. This is allowed to move the marker backwards; [`Self::set_counts`]
    /// is not.
    pub fn apply_manual_ack(
        &mut self,
        conversation: &Key,
        last_read: &str,
        mention_count: Option<u32>,
    ) -> rusqlite::Result<bool> {
        let current: Option<(String, String, u32, u32)> = self
            .db
            .query_row(
                "SELECT preview_id, last_read, unread, mentions FROM conversation
                  WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((preview, had, had_unread, had_mentions)) = current else {
            return Ok(false);
        };
        let (counted, counted_mentions) = if last_read.is_empty() {
            self.unread_from(conversation, "", false)?
        } else {
            self.unread_from(conversation, last_read, false)?
        };
        let ahead = !preview.is_empty()
            && preview != last_read
            && (last_read.is_empty() || self.cursor_ahead(conversation, &preview, last_read));
        let unread = if counted > 0 { counted } else if ahead { 1 } else { 0 };
        let mentions = mention_count.unwrap_or(counted_mentions);
        if had == last_read && had_unread == unread && had_mentions == mentions {
            return Ok(false);
        }
        let changed = self.db.execute(
            "UPDATE conversation SET unread = ?4, mentions = ?5, last_read = ?6
              WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&conversation.network), conversation.account, conversation.id, unread, mentions, last_read],
        )?;
        Ok(changed == 1)
    }

    fn conversation_row_exists(&self, conversation: &Key) -> rusqlite::Result<bool> {
        let found: Option<i64> = self
            .db
            .query_row(
                "SELECT 1 FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// The newest stored id strictly before `target`, in the order the messages are read.
    /// Empty when nothing is.
    fn message_before(&self, conversation: &Key, target: &str) -> rusqlite::Result<String> {
        let before = self.beside_target(conversation, target, "<")?;
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT id FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
                        AND {before}
                      {NEWEST_FIRST} LIMIT 1"
                ),
                params![word(&conversation.network), conversation.account, conversation.id, target],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default())
    }

    /// SQL that is true for a stored message of `conversation` on the `side` of `target`
    /// (`<`, `>` or `>=`), in the order the messages are read ([`PLACE`]): time, then the
    /// server's sequence, and the id only where both tie. A stored UUID is placed by that
    /// order, since its text is no clock. A target the store does not hold has no place: its
    /// id is then compared as text, which is the order of an id that carries its own.
    fn beside_target(&self, conversation: &Key, target: &str, side: &str) -> rusqlite::Result<String> {
        if self.message_place(conversation, target).is_some() {
            return Ok(format!(
                "{PLACE} {side} (SELECT {PLACE_TERMS} FROM message
                    WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4)"
            ));
        }
        Ok(format!("(length(id), id) {side} (length(?4), ?4)"))
    }

    /// How many stored messages are unread from `anchor`, and how many of those mention me,
    /// counted in the order the messages are read. `inclusive` counts `anchor` itself (it is
    /// the first unread). Otherwise `anchor` is the last message still read, and an empty
    /// anchor counts every stored message.
    fn unread_from(&self, conversation: &Key, anchor: &str, inclusive: bool) -> rusqlite::Result<(u32, u32)> {
        let (count, mentions): (i64, i64) = if anchor.is_empty() {
            self.db.query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN json_extract(body, '$.mentions_me') IN (1, 'true') THEN 1 ELSE 0 END), 0)
                   FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0",
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
        } else {
            let from = self.beside_target(conversation, anchor, if inclusive { ">=" } else { ">" })?;
            self.db.query_row(
                &format!(
                    "SELECT COUNT(*),
                            COALESCE(SUM(CASE WHEN json_extract(body, '$.mentions_me') IN (1, 'true') THEN 1 ELSE 0 END), 0)
                       FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
                        AND {from}"
                ),
                params![word(&conversation.network), conversation.account, conversation.id, anchor],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
        };
        let unread = u32::try_from(count).unwrap_or(u32::MAX);
        let mentions = u32::try_from(mentions).unwrap_or(u32::MAX);
        // A target the store has not seen yet still turns the badge on.
        let unread = if inclusive && unread == 0 { 1 } else { unread };
        Ok((unread, mentions))
    }

    /// The newest message id the network named, without touching the preview text. Moves only
    /// forward, so a later history page cannot replace a newer id with an older one.
    pub fn note_newest(&self, conversation: &Key, message_id: &str) -> rusqlite::Result<bool> {
        if message_id.is_empty() {
            return Ok(false);
        }
        let mut statement = self.db.prepare_cached(
            "UPDATE conversation SET preview_id = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3
                AND (preview_id = '' OR (length(preview_id), preview_id) < (length(?4), ?4))",
        )?;
        let changed = statement.execute(
            params![word(&conversation.network), conversation.account, conversation.id, message_id],
        )?;
        Ok(changed == 1)
    }

    fn preview_id(&self, conversation: &Key) -> rusqlite::Result<String> {
        Ok(self
            .db
            .query_row(
                "SELECT preview_id FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default())
    }

    /// Gives the senders of stored messages new names: `names` is a person's id to the name they
    /// go by now. A message that quotes one of them, and a conversation whose preview says who
    /// spoke last, follow. Returns the conversations that changed.
    pub fn rename_senders(&mut self, account: &AccountKey, names: &HashMap<String, String>) -> rusqlite::Result<Vec<String>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        const BATCH: i64 = 500;
        let clipped: HashMap<&str, String> = names
            .iter()
            .map(|(id, name)| {
                let mut value = name.clone();
                protocol::clip(&mut value, 200);
                (id.as_str(), value)
            })
            .collect();
        let tx = self.db.transaction()?;
        let mut read_first = tx.prepare(
            "SELECT conversation, id, body FROM message
              WHERE network = ?1 AND account = ?2
              ORDER BY conversation ASC, id ASC
              LIMIT ?3",
        )?;
        let mut read_next = tx.prepare(
            "SELECT conversation, id, body FROM message
              WHERE network = ?1 AND account = ?2
                AND (conversation, id) > (?3, ?4)
              ORDER BY conversation ASC, id ASC
              LIMIT ?5",
        )?;
        let mut update = tx.prepare(
            "UPDATE message SET body = ?5
              WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
        )?;
        let mut cursor: Option<(String, String)> = None;
        let mut rewritten: Vec<(String, String, String)> = Vec::new();
        let mut touched: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let net = word(&account.network);
        loop {
            rewritten.clear();
            let mut scanned: i64 = 0;
            let mut next_cursor: Option<(String, String)> = None;
            {
                let mut rows = match &cursor {
                    None => read_first.query(params![net, account.account, BATCH])?,
                    Some((last_conv, last_id)) => read_next.query(params![net, account.account, last_conv, last_id, BATCH])?,
                };
                while let Some(row) = rows.next()? {
                    scanned += 1;
                    let (conversation, id, body): (String, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
                    next_cursor = Some((conversation.clone(), id.clone()));
                    let Ok(mut message) = serde_json::from_str::<serde_json::Value>(&body) else { continue };
                    // Only a field that is there is written: indexing a missing one would make it, and
                    // an empty quote is no quote.
                    let mut changed = false;
                    for (who, owner, field) in [("/sender/id", "sender", "name"), ("/reply_to/person/id", "reply_to", "sender")] {
                        let Some(name) = message.pointer(who).and_then(|id| id.as_str()).and_then(|id| clipped.get(id)) else { continue };
                        let Some(object) = message.get_mut(owner).and_then(|owner| owner.as_object_mut()) else { continue };
                        if object.get(field).and_then(|current| current.as_str()) != Some(name.as_str()) {
                            object.insert(field.to_owned(), serde_json::Value::String(name.clone()));
                            changed = true;
                        }
                    }
                    if changed {
                        rewritten.push((conversation, id, message.to_string()));
                    }
                }
            }
            for (conversation, id, body) in &rewritten {
                update.execute(params![net, account.account, conversation, id, body])?;
                if seen.insert(conversation.clone()) {
                    touched.push(conversation.clone());
                }
            }
            if scanned < BATCH {
                break;
            }
            cursor = next_cursor;
        }
        drop(read_first);
        drop(read_next);
        drop(update);
        // The list row says who spoke last, from the message it previews.
        tx.execute(
            "UPDATE conversation SET preview_from = coalesce((SELECT json_extract(m.body, '$.sender.name') FROM message m
                  WHERE m.network = conversation.network AND m.account = conversation.account
                    AND m.conversation = conversation.id AND m.id = conversation.preview_id), preview_from)
              WHERE network = ?1 AND account = ?2 AND preview_from != '' AND preview_id != ''",
            params![net, account.account],
        )?;
        tx.commit()?;
        Ok(touched)
    }

    /// Drops the cached messages and the badge. A direct or group conversation is also hidden,
    /// so it leaves the Inbox until a newer live message arrives. The other person's copy on
    /// the network is left alone. True when the row was there.
    pub fn forget_conversation(&mut self, conversation: &Key) -> rusqlite::Result<bool> {
        let tx = self.db.transaction()?;
        let have: Option<(String, String, String)> = tx
            .query_row(
                "SELECT preview_id, last_read, kind FROM conversation
                  WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((preview, last_read, kind)) = have else {
            return Ok(false);
        };
        let key = params![word(&conversation.network), conversation.account, conversation.id];
        let files = attachment_files(&tx, "message.network = ?1 AND message.account = ?2 AND message.conversation = ?3", key)?;
        tx.execute(
            "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3",
            key,
        )?;
        let marker = if last_read.is_empty() || is_uuid(&preview) || id_is_ahead(&preview, &last_read) { preview } else { last_read };
        let hide = kind == "direct" || kind == "group";
        tx.execute(
            "UPDATE conversation SET unread = 0, mentions = 0, preview = '', preview_from = '', preview_mine = 0,
                 last_read = CASE WHEN ?4 = '' THEN last_read ELSE ?4 END,
                 hidden = CASE WHEN ?5 THEN 1 ELSE hidden END
              WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&conversation.network), conversation.account, conversation.id, marker, hide],
        )?;
        let paths = unname_files(&tx, &files)?;
        tx.commit()?;
        delete_cached(paths, &protocol::support_dir().join("media"));
        Ok(true)
    }

    /// Every conversation with a badge. The message id is the newest known, for the ack.
    /// The bool is a message request: read here, and not told to the network. `network` limits
    /// it to one network; `space` to one Space's conversations, which are that Space's account's.
    pub fn unread_marks(
        &self,
        network: Option<Network>,
        space: Option<&Key>,
        folder: Option<&Key>,
    ) -> rusqlite::Result<Vec<(Key, String, bool)>> {
        let mut stmt = self.db.prepare(
            "SELECT c.network, c.account, c.id, c.preview_id, c.last_read, c.special FROM conversation c
              WHERE (c.unread > 0 OR c.mentions > 0)
                AND (?1 IS NULL OR c.network = ?1)
                AND (?2 IS NULL OR (c.network = ?3 AND c.account = ?4
                     AND (c.space = ?2
                          OR (c.parent != '' AND EXISTS (
                              SELECT 1 FROM conversation p
                               WHERE p.network = ?3 AND p.account = ?4 AND p.id = c.parent AND p.space = ?2
                          )))))
                AND (?5 IS NULL OR EXISTS (
                    SELECT 1 FROM folder f
                     WHERE f.network = ?6 AND f.account = ?7 AND f.id = ?5
                       AND c.network = f.network AND c.account = f.account AND NOT c.hidden
                       AND (instr(c.folders, ',' || f.id || ',') > 0
                            OR (c.space != '' AND instr(f.spaces, ',' || c.space || ',') > 0)
                            OR (c.parent != '' AND EXISTS (
                                SELECT 1 FROM conversation p
                                 WHERE p.network = f.network AND p.account = f.account AND p.id = c.parent
                                   AND p.space != '' AND instr(f.spaces, ',' || p.space || ',') > 0
                            )))
                ))",
        )?;
        let network = network.map(|network| word(&network));
        let (space_id, space_network, space_account) = match space {
            Some(space) => (Some(space.id.as_str()), Some(word(&space.network)), Some(space.account.as_str())),
            None => (None, None, None),
        };
        let (folder_id, folder_network, folder_account) = match folder {
            Some(folder) => (Some(folder.id.as_str()), Some(word(&folder.network)), Some(folder.account.as_str())),
            None => (None, None, None),
        };
        let rows = stmt.query_map(
            params![network, space_id, space_network, space_account, folder_id, folder_network, folder_account],
            |row| {
                let Some(network) = known_network(row.get(0)?) else {
                    return Ok(None);
                };
                let key = Key { network, account: row.get(1)?, id: row.get(2)? };
                Ok(Some((key, row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)? == "request")))
            },
        )?;
        let rows: Vec<_> = rows.filter_map(Result::transpose).collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        // The statement has to finish before cursor checks read message times.
        Ok(rows
            .into_iter()
            .map(|(key, preview, last_read, request)| {
                let marker = if !preview.is_empty() && (last_read.is_empty() || self.cursor_ahead(&key, &preview, &last_read)) {
                    preview
                } else {
                    last_read
                };
                (key, marker, request)
            })
            .collect())
    }

    // Messages.

    /// Records a message: new, or the newer form of one already stored (an edit, a reaction, a
    /// link preview arriving). The conversation must exist.
    ///
    /// `unread` says whether a new incoming message counts: live ones do, history does not,
    /// because the network already said how much of it is unread. A live outgoing message that is
    /// the newest clears the count: replying now (pending or echoed) means it was read. History of
    /// our own past posts must not: the network still owns how far we have read (Slack threads,
    /// Tiny lists). A message that carries the `client_id` of one still pending here replaces it.
    pub fn ingest(&mut self, conversation: &Key, message: &Message, unread: bool) -> rusqlite::Result<Stored> {
        let tx = self.db.transaction()?;
        let outcome = Self::ingest_in_tx(&tx, conversation, message, unread)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Records a batch of messages in a single SQLite transaction.
    pub fn ingest_batch(
        &mut self,
        conversation: &Key,
        messages: &[Message],
        unread: bool,
    ) -> rusqlite::Result<Vec<Stored>> {
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.db.transaction()?;
        let mut outcomes = Vec::with_capacity(messages.len());
        for message in messages {
            outcomes.push(Self::ingest_in_tx(&tx, conversation, message, unread)?);
        }
        tx.commit()?;
        Ok(outcomes)
    }

    fn ingest_in_tx(
        tx: &Transaction,
        conversation: &Key,
        message: &Message,
        unread: bool,
    ) -> rusqlite::Result<Stored> {
        let (network, account, id) = (word(&conversation.network), &conversation.account, &conversation.id);
        let mut incoming = message.clone();
        // The echo of a send we are still showing replaces that row. If the list was previewing
        // it, the preview has to follow, even when the server's stamp is coarser than the clock
        // we used while it was on its way.
        let mut replaced_preview = false;
        if let Some(client_id) = incoming.client_id.as_deref().filter(|client_id| *client_id != incoming.id) {
            let preview: Option<String> = tx
                .query_row(
                    "SELECT preview_id FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3",
                    params![network, account, id],
                    |row| row.get(0),
                )
                .optional()?;
            replaced_preview = preview.as_deref() == Some(client_id);
            tx.execute(
                "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3
                    AND id = ?4 AND pending != 0",
                params![network, account, id, client_id],
            )?;
        }
        // An edit that does not repeat the sequence keeps the one this row already has.
        if incoming.seq == 0 {
            if let Some(kept) = tx
                .query_row(
                    "SELECT seq FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                    params![network, account, id, incoming.id],
                    |row| row.get(0),
                )
                .optional()?
            {
                incoming.seq = kept;
            }
        }
        let before: Option<(String, String)> = tx
            .query_row(
                "SELECT text, body FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                params![network, account, id, incoming.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        // What the shell called a send of ours stays when a fetched page repeats the message:
        // no network carries it, and the shell still finds its send by it.
        if incoming.outgoing && incoming.client_id.is_none() {
            if let Some((_, old)) = &before {
                incoming.client_id = serde_json::from_str::<Message>(old).ok().and_then(|had| had.client_id);
            }
        }
        // A sealed conversation's wire rows never carry reactions — they are folded ciphertexts
        // of their own, on a route of theirs — so what this store folded stays when a fetched
        // page replaces the row.
        if incoming.seal == Seal::Encrypted && incoming.reactions.is_empty() {
            if let Some((_, old)) = &before {
                if let Ok(had) = serde_json::from_str::<Message>(old) {
                    if !had.reactions.is_empty() {
                        incoming.reactions = had.reactions;
                    }
                }
            }
        }
        let mut stored = incoming.clone();
        stored.bound();
        stored.id.clear();
        stored.text.clear();
        let mut body = serde_json::to_string(&stored).map_err(broken)?;
        let pending = match incoming.state {
            SendState::Sent => 0,
            SendState::Pending => 1,
            SendState::Failed { .. } => 2,
        };
        let outcome = match &before {
            Some((text, old)) if *text == incoming.text && *old == body => Stored::Same,
            // A later fetch that cannot open must not replace what this device already opened.
            Some((text, old))
                if incoming.seal == Seal::Undecryptable
                    && serde_json::from_str::<Message>(old)
                        .is_ok_and(|had| had.seal == Seal::Encrypted
                            && (!text.trim().is_empty() || !had.attachments.is_empty())) =>
            {
                Stored::Same
            }
            Some(_) => Stored::Updated,
            None => Stored::New,
        };
        // An edit replaces the row whole, which would forget both the time of the edit and
        // what the words were before. Keep what this update does not repeat, and keep one
        // capped prior text: the words this update replaces. A row being deleted keeps
        // nothing.
        if outcome == Stored::Updated && !incoming.deleted {
            if let Some((text, old)) = &before {
                let had = serde_json::from_str::<Message>(old).ok();
                if stored.edited_at.is_none() {
                    stored.edited_at = had.as_ref().and_then(|had| had.edited_at);
                }
                if had.as_ref().is_some_and(|had| had.edited) {
                    stored.edited = true;
                }
                if stored.prior_text.is_none() {
                    let mut prior = had.as_ref().and_then(|had| had.prior_text.clone());
                    if *text != incoming.text && !text.is_empty() {
                        prior = Some(text.clone());
                    }
                    if let Some(mut prior) = prior {
                        protocol::clip(&mut prior, protocol::PRIOR_LIMIT);
                        stored.prior_text = Some(prior);
                    }
                }
                body = serde_json::to_string(&stored).map_err(broken)?;
            }
        }
        if outcome != Stored::Same {
            let reacted_mine = i64::from(incoming.outgoing && !incoming.reactions.is_empty());
            tx.execute(
                "INSERT OR REPLACE INTO message
                     (network, account, conversation, id, sent, text, pending, client_id, expires, body, seq, reacted_mine)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    network,
                    account,
                    id,
                    incoming.id,
                    incoming.sent,
                    incoming.text,
                    pending,
                    incoming.client_id,
                    incoming.expires_at,
                    body,
                    incoming.seq,
                    reacted_mine,
                ],
            )?;
        }
        let counts = unread && !incoming.outgoing;
        // A live send clears the badge: pending from the shell, or the network's echo (`unread`).
        // History of a past post of ours must not.
        let clear_read = incoming.outgoing && (unread || matches!(incoming.state, SendState::Pending));
        // Compare private sender milliseconds before the server sequence. With equal time,
        // one with no sequence does not displace a sequenced row, and does not lose to another
        // unsequenced one.
        let (updated, preview_millis, preview_seq): (i64, u32, i64) = tx
            .query_row(
                "SELECT c.updated,
                        COALESCE((SELECT json_extract(m.body, '$.sent_subsec_millis') FROM message m
                                    WHERE m.network = c.network AND m.account = c.account
                                      AND m.conversation = c.id AND m.id = c.preview_id), 0),
                        COALESCE((SELECT m.seq FROM message m
                                    WHERE m.network = c.network AND m.account = c.account
                                      AND m.conversation = c.id AND m.id = c.preview_id), 0)
                   FROM conversation c
                  WHERE c.network = ?1 AND c.account = ?2 AND c.id = ?3",
                params![network, account, id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .unwrap_or((0, 0, 0));
        let incoming_time = (incoming.sent, incoming.sent_subsec_millis);
        let preview_time = (updated, preview_millis);
        let replace_preview = replaced_preview
            || incoming_time > preview_time
            || (incoming_time == preview_time && if incoming.seq > 0 { incoming.seq > preview_seq } else { preview_seq == 0 });
        match outcome {
            Stored::New => {
                tx.execute(
                    "UPDATE conversation SET
                         unread = CASE WHEN ?7 AND ?5 >= updated THEN 0 ELSE unread + ?8 END,
                         mentions = CASE WHEN ?7 AND ?5 >= updated THEN 0 ELSE mentions + ?9 END,
                         last_read = CASE WHEN ?7 AND ?5 >= updated AND ?10 = 0 THEN ?6 ELSE last_read END,
                         noticed = CASE WHEN ?9 > 0 THEN max(noticed, ?5) ELSE noticed END,
                         preview_from = CASE WHEN ?15 THEN ?11 ELSE preview_from END,
                         preview_mine = CASE WHEN ?15 THEN ?13 ELSE preview_mine END,
                         preview_id = CASE WHEN ?15 THEN ?6 ELSE preview_id END,
                         preview = CASE WHEN ?15 THEN ?4 ELSE preview END,
                         preview_expires = CASE WHEN ?15 THEN ?14 ELSE preview_expires END,
                         updated = max(updated, ?5),
                         hidden = CASE WHEN ?12 AND (?16 OR last_read = ''
                             OR (length(last_read), last_read) < (length(?6), ?6)) THEN 0 ELSE hidden END
                      WHERE network = ?1 AND account = ?2 AND id = ?3",
                    params![
                        network,
                        account,
                        id,
                        preview_of(&incoming),
                        incoming.sent,
                        incoming.id,
                        clear_read,
                        u32::from(counts),
                        u32::from(counts && incoming.mentions_me),
                        pending,
                        if incoming.outgoing { "" } else { incoming.sender.name.as_str() },
                        unread,
                        incoming.outgoing,
                        incoming.expires_at,
                        replace_preview,
                        // A UUID says nothing about time: any live message brings the row back.
                        // So does a row with no marker, whatever the network: a chat forgotten
                        // before anything marked where it was read has nothing to be newer than,
                        // and its empty marker compared as text kept it hidden for good.
                        is_uuid(&incoming.id),
                    ],
                )?;
            }
            // An edit of the message already previewed. Another from the same minute must not
            // take its place: they share a stamp.
            Stored::Updated => {
                tx.execute(
                    "UPDATE conversation SET preview = ?4, preview_mine = ?7, preview_from = ?8,
                         preview_expires = ?9
                      WHERE network = ?1 AND account = ?2 AND id = ?3 AND preview_id = ?6",
                    params![
                        network,
                        account,
                        id,
                        preview_of(&incoming),
                        incoming.sent,
                        incoming.id,
                        incoming.outgoing,
                        if incoming.outgoing { "" } else { incoming.sender.name.as_str() },
                        incoming.expires_at,
                    ],
                )?;
            }
            Stored::Same => {}
        }
        Ok(outcome)
    }

    /// A transcription line that is not a message. The conversation must already exist. A row
    /// with this id is left alone, so a replay does not count twice. `bump_unread` adds one
    /// to the unread count and changes nothing else on the conversation: not the preview,
    /// not when it was updated, not whether it is hidden.
    pub fn insert_line(
        &mut self,
        conversation: &Key,
        message: &Message,
        bump_unread: bool,
    ) -> rusqlite::Result<bool> {
        let tx = self.db.transaction()?;
        let (network, account, id) = (
            word(&conversation.network),
            &conversation.account,
            &conversation.id,
        );
        let here: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM conversation WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![network, account, id],
                |row| row.get(0),
            )
            .optional()?;
        if here.is_none() {
            return Ok(false);
        }
        let already: Option<Message> = tx
            .query_row(
                "SELECT id, text, body FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                params![network, account, id, message.id],
                message_from,
            )
            .optional()?;
        if let Some(existing) = &already {
            if existing.text == message.text && existing.call == message.call {
                return Ok(false);
            }
        }
        let mut stored = message.clone();
        stored.bound();
        stored.id.clear();
        stored.text.clear();
        let body = serde_json::to_string(&stored).map_err(broken)?;
        let pending = match message.state {
            SendState::Sent => 0,
            SendState::Pending => 1,
            SendState::Failed { .. } => 2,
        };
        let reacted_mine = i64::from(message.outgoing && !message.reactions.is_empty());
        tx.execute(
            "INSERT OR REPLACE INTO message
                 (network, account, conversation, id, sent, text, pending, client_id, expires, body, seq, reacted_mine)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                network,
                account,
                id,
                message.id,
                message.sent,
                message.text,
                pending,
                message.client_id,
                message.expires_at,
                body,
                message.seq,
                reacted_mine,
            ],
        )?;
        if already.is_none() && bump_unread && !message.outgoing {
            tx.execute(
                "UPDATE conversation SET unread = unread + 1 WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![network, account, id],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// The newest stored message as a list line. Does not mark the conversation opened.
    pub fn newest_line(&self, conversation: &Key) -> rusqlite::Result<Option<PreviewLine>> {
        let message = self
            .db
            .query_row(
                &format!(
                    "SELECT id, text, body FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
                        AND (expires IS NULL OR expires > ?4)
                      {NEWEST_FIRST} LIMIT 1"
                ),
                params![word(&conversation.network), conversation.account, conversation.id, crate::hub::now()],
                message_from,
            )
            .optional()?;
        Ok(message.map(|message| {
            let text = preview_of(&message);
            let mine = message.outgoing;
            PreviewLine {
                id: message.id,
                text,
                sender: if mine { String::new() } else { message.sender.name },
                mine,
                sent: message.sent,
                expires_at: message.expires_at,
            }
        }))
    }

    /// The newest settled message of ours in this conversation that already names us: a guild
    /// nick, display name and avatar as that chat last showed. Does not mark it opened.
    pub fn recent_own_sender(&self, conversation: &Key, me: &str) -> rusqlite::Result<Option<protocol::Sender>> {
        if me.is_empty() {
            return Ok(None);
        }
        let mut query = self.db.prepare(&format!(
            "SELECT id, text, body FROM message
              WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
                AND (expires IS NULL OR expires > ?4)
              {NEWEST_FIRST} LIMIT 40"
        ))?;
        let rows = query.query_map(
            params![word(&conversation.network), conversation.account, conversation.id, crate::hub::now()],
            message_from,
        )?;
        for row in rows {
            let message = row?;
            if message.outgoing
                && message.sender.id == me
                && !message.sender.name.is_empty()
                && message.sender.name != "You"
            {
                let mut sender = message.sender;
                if let Some(avatar) = sender.avatar.as_mut() {
                    if let Some((known, _)) = self.media(&conversation.account(), &[avatar.id.clone()])?.into_iter().next() {
                        // Like messages(), hydrate from this account's current media row:
                        // the serialized sender predates a completed avatar download.
                        if let Some(path) = known.path {
                            avatar.path = Some(path);
                            avatar.bytes = known.bytes;
                        } else {
                            avatar.failed = known.failed;
                        }
                    }
                }
                return Ok(Some(sender));
            }
        }
        Ok(None)
    }

    /// Stores one earlier wording. Callers are networks that show their own history.
    /// Ingest does not call this: a live edit must not keep words the sender replaced.
    pub fn note_revision(&mut self, conversation: &Key, message_id: &str, text: &str, at: i64) -> rusqlite::Result<()> {
        let mut text = text.to_owned();
        clip(&mut text, 4_000);
        self.db.execute(
            "INSERT INTO revision (network, account, conversation, message, at, text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (network, account, conversation, message, at) DO UPDATE SET text = excluded.text",
            params![word(&conversation.network), conversation.account, conversation.id, message_id, at, text],
        )?;
        Ok(())
    }

    /// Earlier wordings of one message, oldest first, at most 50.
    pub fn revisions(&self, conversation: &Key, message_id: &str) -> rusqlite::Result<Vec<Revision>> {
        let mut query = self.db.prepare(
            "SELECT text, at FROM revision
              WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND message = ?4
              ORDER BY at ASC LIMIT 50",
        )?;
        let rows = query.query_map(
            params![word(&conversation.network), conversation.account, conversation.id, message_id],
            |row| Ok(Revision { text: row.get(0)?, at: row.get(1)? }),
        )?;
        rows.collect()
    }

    fn forget_revisions(&self, conversation: &Key, id: &str) -> rusqlite::Result<()> {
        self.db.execute(
            "DELETE FROM revision WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND message = ?4",
            params![word(&conversation.network), conversation.account, conversation.id, id],
        )?;
        Ok(())
    }

    /// One message, while its own timer still runs; one that ran out is gone, as if it were
    /// never stored.
    pub fn message(&self, conversation: &Key, id: &str) -> rusqlite::Result<Option<Message>> {
        self.db
            .query_row(
                &format!(
                    "SELECT id, text, body FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4
                        AND (expires IS NULL OR expires > ?5)"
                ),
                params![word(&conversation.network), conversation.account, conversation.id, id, crate::hub::now()],
                message_from,
            )
            .optional()
    }

    /// The conversation a stored message is in, when a receipt names the message and not the
    /// chat. `None` when this account has no such message.
    pub fn conversation_of_message(&self, account: &AccountKey, id: &str) -> rusqlite::Result<Option<String>> {
        self.db
            .query_row(
                "SELECT conversation FROM message WHERE network = ?1 AND account = ?2 AND id = ?3 LIMIT 1",
                params![word(&account.network), &account.account, id],
                |row| row.get(0),
            )
            .optional()
    }

    /// Starred messages for an account (or one conversation when set), newest first.
    pub fn starred_messages(
        &self,
        account: &AccountKey,
        conversation: Option<&str>,
        limit: u32,
    ) -> rusqlite::Result<Vec<Message>> {
        let cap = limit.clamp(1, 200) as i64;
        let now = crate::hub::now();
        let mut out = Vec::new();
        if let Some(conv) = conversation {
            let mut stmt = self.db.prepare(
                "SELECT id, text, body FROM message
                 WHERE network = ?1 AND account = ?2 AND conversation = ?3
                   AND body LIKE '%\"starred\":true%'
                   AND (expires IS NULL OR expires > ?4)
                 ORDER BY sent DESC, id DESC
                 LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![word(&account.network), &account.account, conv, now, cap],
                message_from,
            )?;
            for row in rows {
                let msg = row?;
                if msg.starred && !msg.deleted {
                    out.push(msg);
                }
            }
        } else {
            let mut stmt = self.db.prepare(
                "SELECT id, text, body FROM message
                 WHERE network = ?1 AND account = ?2
                   AND body LIKE '%\"starred\":true%'
                   AND (expires IS NULL OR expires > ?3)
                 ORDER BY sent DESC, id DESC
                 LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                params![word(&account.network), &account.account, now, cap],
                message_from,
            )?;
            for row in rows {
                let msg = row?;
                if msg.starred && !msg.deleted {
                    out.push(msg);
                }
            }
        }
        Ok(out)
    }

    /// Updates a stored message's `pinned` flag in place. Returns true if the message existed
    /// and its flag changed.
    pub fn set_pinned(&mut self, conversation: &Key, id: &str, pinned: bool) -> rusqlite::Result<bool> {
        let Some(mut message) = self.message(conversation, id)? else {
            return Ok(false);
        };
        if message.pinned == pinned {
            return Ok(false);
        }
        message.pinned = pinned;
        self.ingest(conversation, &message, false)?;
        Ok(true)
    }

    /// Writes a stored post's view and share counts. True if the message existed and one changed.
    pub fn set_post_counts(&mut self, conversation: &Key, id: &str, views: Option<u32>, shares: Option<u32>) -> rusqlite::Result<bool> {
        let Some(mut message) = self.message(conversation, id)? else {
            return Ok(false);
        };
        let before = (message.views, message.shares);
        message.views = views.or(message.views);
        message.shares = shares.or(message.shares);
        if before == (message.views, message.shares) {
            return Ok(false);
        }
        self.ingest(conversation, &message, false)?;
        Ok(true)
    }

    /// Clears the pin on every stored message of a conversation. True when one was pinned.
    pub fn unpin_all(&mut self, conversation: &Key) -> rusqlite::Result<bool> {
        let ids: Vec<String> = self
            .db
            .prepare(
                "SELECT id FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND json_extract(body, '$.pinned') = 1",
            )?
            .query_map(params![word(&conversation.network), conversation.account.as_str(), conversation.id.as_str()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &ids {
            self.set_pinned(conversation, id, false)?;
        }
        Ok(!ids.is_empty())
    }

    /// Ephemeral rows do not outlive the session. Returns the conversations that lost one.
    pub fn drop_ephemeral(&mut self, account: &AccountKey) -> rusqlite::Result<Vec<String>> {
        let network = word(&account.network);
        let rows: Vec<(String, String)> = self
            .db
            .prepare(
                "SELECT conversation, id FROM message
                  WHERE network = ?1 AND account = ?2 AND json_extract(body, '$.ephemeral') = 1",
            )?
            .query_map(params![network, account.account.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut conversations = Vec::new();
        for (conversation, id) in rows {
            self.db.execute(
                "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                params![network, account.account.as_str(), conversation, id],
            )?;
            if !conversations.contains(&conversation) {
                conversations.push(conversation);
            }
        }
        Ok(conversations)
    }
    /// Clears a stored message's `media_unread` flag in place. Returns true if the message existed
    /// and its flag changed from true to false.
    pub fn clear_media_unread(&mut self, conversation: &Key, id: &str) -> rusqlite::Result<bool> {
        let Some(mut message) = self.message(conversation, id)? else {
            return Ok(false);
        };
        if !message.media_unread {
            return Ok(false);
        }
        message.media_unread = false;
        self.ingest(conversation, &message, false)?;
        Ok(true)
    }

    /// Decrements a conversation's unread mention count by one when an individual message's
    /// mention is consumed (e.g., Telegram's `readMessageContents`).
    pub fn consume_mention(&mut self, conversation: &Key) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE conversation SET mentions = max(0, mentions - 1)
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND mentions > 0",
            params![word(&conversation.network), conversation.account, conversation.id],
        )?;
        Ok(changed == 1)
    }

    /// True if it was there. A message with a thread hanging off it stays as a tombstone, and
    /// every stored reply to the message says its original is gone. A row that previewed it
    /// shows the one before, even when only the preview was ever stored.
    pub fn delete_message(&mut self, conversation: &Key, id: &str) -> rusqlite::Result<bool> {
        let Some(mut message) = self.message(conversation, id)? else {
            return unpreview(&self.db, conversation, id);
        };
        // A deleted message takes its earlier wordings with it.
        self.forget_revisions(conversation, id)?;
        let one = "message.network = ?1 AND message.account = ?2 AND message.conversation = ?3 AND message.id = ?4";
        let files = attachment_files(&self.db, one, params![word(&conversation.network), conversation.account, conversation.id, id])?;
        if message.thread.is_some() && message.state == SendState::Sent {
            if message.deleted {
                return Ok(false);
            }
            message.tombstone();
            self.ingest(conversation, &message, false)?;
        } else {
            self.db.execute(
                "DELETE FROM message WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                params![word(&conversation.network), conversation.account, conversation.id, id],
            )?;
        }
        unpreview(&self.db, conversation, id)?;
        delete_cached(unname_files(&self.db, &files)?, &protocol::support_dir().join("media"));
        // The body is the protocol's JSON, so a reply names its original in exactly this form.
        let naming = format!("\"reply_to\":{{\"id\":{}", serde_json::to_string(id).map_err(broken)?);
        let replies: Vec<String> = self
            .db
            .prepare(
                "SELECT id FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND instr(body, ?4) > 0",
            )?
            .query_map(params![word(&conversation.network), conversation.account, conversation.id, naming], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for reply in replies {
            let Some(mut reply) = self.message(conversation, &reply)? else {
                continue;
            };
            if let Some(quoted) = reply.reply_to.as_mut().filter(|quoted| quoted.id == id) {
                quoted.deleted = true;
                quoted.snippet.clear();
                self.ingest(conversation, &reply, false)?;
            }
        }
        Ok(true)
    }

    /// Marks a message as removed by a moderator: keeps a tombstone with `moderated = true`
    /// and clears its text, attachments, reactions, and earlier revisions. The row's preview
    /// follows as in [`Store::delete_message`].
    pub fn delete_message_moderated(&mut self, conversation: &Key, id: &str) -> rusqlite::Result<bool> {
        let Some(mut message) = self.message(conversation, id)? else {
            return unpreview(&self.db, conversation, id);
        };
        self.forget_revisions(conversation, id)?;
        if message.deleted && message.moderated {
            return Ok(false);
        }
        let one = "message.network = ?1 AND message.account = ?2 AND message.conversation = ?3 AND message.id = ?4";
        let files = attachment_files(&self.db, one, params![word(&conversation.network), conversation.account, conversation.id, id])?;
        message.tombstone();
        message.moderated = true;
        self.ingest(conversation, &message, false)?;
        unpreview(&self.db, conversation, id)?;
        delete_cached(unname_files(&self.db, &files)?, &protocol::support_dir().join("media"));
        let naming = format!("\"reply_to\":{{\"id\":{}", serde_json::to_string(id).map_err(broken)?);
        let replies: Vec<String> = self
            .db
            .prepare(
                "SELECT id FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND instr(body, ?4) > 0",
            )?
            .query_map(params![word(&conversation.network), conversation.account, conversation.id, naming], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for reply in replies {
            let Some(mut reply) = self.message(conversation, &reply)? else {
                continue;
            };
            if let Some(quoted) = reply.reply_to.as_mut().filter(|quoted| quoted.id == id) {
                quoted.deleted = true;
                quoted.snippet.clear();
                self.ingest(conversation, &reply, false)?;
            }
        }
        Ok(true)
    }

    /// One person adding or removing one reaction. `mine` is set when that person is us, and
    /// ours counts once however often it is reported: the shell's own toggle and the network's
    /// word of it are the same reaction. `emoji` may also be the id of a custom emoji's file.
    pub fn react(
        &mut self,
        conversation: &Key,
        message_id: &str,
        reaction: &Reaction,
        added: bool,
    ) -> rusqlite::Result<bool> {
        let Some(mut message) = self.message(conversation, message_id)? else {
            return Ok(false);
        };
        let same = |have: &Reaction| {
            have.emoji == reaction.emoji || have.file.as_ref().is_some_and(|file| file.id == reaction.emoji)
        };
        let at = message.reactions.iter().position(same);
        let is_burst = reaction.burst > 0 || reaction.mine_burst;
        if is_burst {
            match (at, added) {
                (Some(at), true) if reaction.mine_burst && message.reactions[at].mine_burst => return Ok(false),
                (Some(at), false) if reaction.mine_burst && !message.reactions[at].mine_burst => return Ok(false),
                (Some(at), true) => {
                    message.reactions[at].burst += 1;
                    message.reactions[at].mine_burst |= reaction.mine_burst;
                    if message.reactions[at].burst_colors.is_empty() && !reaction.burst_colors.is_empty() {
                        message.reactions[at].burst_colors = reaction.burst_colors.clone();
                    }
                }
                (None, true) => message.reactions.push(Reaction {
                    count: 0,
                    mine: false,
                    burst: 1,
                    mine_burst: reaction.mine_burst,
                    ..reaction.clone()
                }),
                (Some(at), false) => {
                    let have = &mut message.reactions[at];
                    have.burst = have.burst.saturating_sub(1);
                    have.mine_burst &= !reaction.mine_burst;
                    if have.count == 0 && have.burst == 0 {
                        message.reactions.remove(at);
                    }
                }
                (None, false) => return Ok(false),
            }
        } else {
            match (at, added) {
                (Some(at), true) if reaction.mine && message.reactions[at].mine => return Ok(false),
                (Some(at), false) if reaction.mine && !message.reactions[at].mine => return Ok(false),
                (Some(at), true) => {
                    message.reactions[at].count += 1;
                    message.reactions[at].mine |= reaction.mine;
                    // Events arrive one person at a time; the list keeps who it was told of,
                    // newest last, and stays within the cap a payload is held to.
                    for id in &reaction.who {
                        if !message.reactions[at].who.contains(id) {
                            message.reactions[at].who.push(id.clone());
                        }
                    }
                    message.reactions[at].who.truncate(protocol::REACTION_REACTORS);
                }
                (None, true) => message.reactions.push(Reaction {
                    count: 1,
                    burst: 0,
                    mine_burst: false,
                    ..reaction.clone()
                }),
                (Some(at), false) => {
                    let have = &mut message.reactions[at];
                    have.count = have.count.saturating_sub(1);
                    have.mine &= !reaction.mine;
                    // The one who took theirs back leaves the list; a removal that names nobody
                    // (ours, before the network's word) leaves it as it was.
                    if !reaction.who.is_empty() {
                        have.who.retain(|id| !reaction.who.contains(id));
                    }
                    if have.count == 0 && have.burst == 0 {
                        message.reactions.remove(at);
                    }
                }
                (None, false) => return Ok(false),
            }
        }
        Ok(self.ingest(conversation, &message, false)? != Stored::Same)
    }

    /// The ids stored between two message ids, both included, oldest first: what an adapter
    /// compares a page from the network against to find what was deleted while it was away.
    /// Ids are compared as the numbers they are written as (shorter first, then by text).
    pub fn ids_between(&self, conversation: &Key, oldest: &str, newest: &str, limit: u32) -> rusqlite::Result<Vec<String>> {
        self.db
            .prepare(&format!(
                "SELECT id FROM message
                  WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
                    AND (length(id), id) >= (length(?4), ?4) AND (length(id), id) <= (length(?5), ?5)
                  {OLDEST_FIRST} LIMIT ?6"
            ))?
            .query_map(
                params![word(&conversation.network), conversation.account, conversation.id, oldest, newest, limit],
                |row| row.get(0),
            )?
            .collect()
    }

    /// What was shared in a conversation, newest first: its pictures and videos, its other
    /// files, or its links. From the cache alone. Looks at no more than [`KEEP_MESSAGES`]
    /// messages below `before`, and says whether older ones were left unlooked at. `None` when
    /// there is no such conversation.
    pub fn shared(
        &self,
        conversation: &Key,
        kind: SharedKind,
        before: Option<&str>,
        limit: u32,
    ) -> rusqlite::Result<Option<(Vec<SharedItem>, bool)>> {
        if self.conversation(conversation)?.is_none() {
            return Ok(None);
        }
        // The body is the protocol's JSON, so a message that holds one says so in these words.
        let holds = match kind {
            SharedKind::Media | SharedKind::Files | SharedKind::Music | SharedKind::Voice | SharedKind::Gifs => {
                "instr(body, '\"attachments\"') > 0"
            }
            SharedKind::Links => "(instr(body, '\"previews\"') > 0 OR instr(body, '\"style\":\"link\"') > 0)",
        };
        let below = match before {
            Some(_) => format!(
                "AND {PLACE} < (SELECT {PLACE_TERMS} FROM message
                    WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4)"
            ),
            None => "AND ?4 IS NULL".to_owned(),
        };
        let mut query = self.db.prepare(&format!(
            "SELECT id, text, body FROM message
              WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0 {below} AND {holds}
                AND (expires IS NULL OR expires > ?6)
              {NEWEST_FIRST} LIMIT ?5"
        ))?;
        let key = params![word(&conversation.network), conversation.account, conversation.id, before, KEEP_MESSAGES, crate::hub::now()];
        let mut items: Vec<SharedItem> = Vec::new();
        let mut more = false;
        for message in query.query_map(key, message_from)? {
            let message = message?;
            if items.len() >= limit as usize {
                more = true;
                break;
            }
            let item = |attachment, url: &str, title: &str| SharedItem {
                message_id: message.id.clone(),
                sent: message.sent,
                sender: message.sender.name.clone(),
                attachment,
                url: url.to_owned(),
                title: title.to_owned(),
            };
            let pictured = |kind: protocol::MediaKind| {
                matches!(kind, protocol::MediaKind::Image | protocol::MediaKind::Video | protocol::MediaKind::Gif)
            };
            match kind {
                SharedKind::Media | SharedKind::Files => {
                    let wanted = message.attachments.iter().filter(|attachment| {
                        !attachment.sticker && pictured(attachment.file.kind) == (kind == SharedKind::Media)
                    });
                    items.extend(wanted.map(|attachment| item(Some(attachment.clone()), "", "")));
                }
                SharedKind::Music => {
                    let wanted = message.attachments.iter().filter(|attachment| {
                        !attachment.sticker
                            && attachment.file.kind == protocol::MediaKind::Audio
                            && attachment.waveform.is_empty()
                            && !attachment.round
                    });
                    items.extend(wanted.map(|attachment| item(Some(attachment.clone()), "", "")));
                }
                SharedKind::Voice => {
                    let wanted = message.attachments.iter().filter(|attachment| {
                        attachment.round || !attachment.waveform.is_empty()
                    });
                    items.extend(wanted.map(|attachment| item(Some(attachment.clone()), "", "")));
                }
                SharedKind::Gifs => {
                    let wanted = message
                        .attachments
                        .iter()
                        .filter(|attachment| !attachment.sticker && attachment.file.kind == protocol::MediaKind::Gif);
                    items.extend(wanted.map(|attachment| item(Some(attachment.clone()), "", "")));
                }
                SharedKind::Links => {
                    let mut seen: Vec<&str> = Vec::new();
                    for preview in &message.previews {
                        seen.push(&preview.url);
                        items.push(item(None, &preview.url, &preview.title));
                    }
                    for span in &message.spans {
                        if let protocol::Style::Link { url } = &span.style {
                            if !seen.contains(&url.as_str()) {
                                seen.push(url);
                                items.push(item(None, url, ""));
                            }
                        }
                    }
                }
            }
        }
        let mut path = self.db.prepare(
            "SELECT path, bytes, failed FROM media WHERE network = ?1 AND account = ?2 AND id = ?3",
        )?;
        let files = items.iter_mut().filter_map(|item| item.attachment.as_mut());
        for file in files.flat_map(|attachment| std::iter::once(&mut attachment.file).chain(&mut attachment.thumb).chain(&mut attachment.preview)) {
            let known: Option<(Option<String>, i64, Option<String>)> = path
                .query_row(params![word(&conversation.network), conversation.account, file.id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?;
            match known {
                Some((Some(on_disk), bytes, _)) => {
                    file.path = Some(on_disk);
                    file.bytes = bytes as u64;
                }
                Some((None, _, failed)) => file.failed = failed,
                None => {}
            }
        }
        Ok(Some((items, more)))
    }

    /// The id of the newest message the network holds for a conversation.
    pub fn newest(&self, conversation: &Key) -> rusqlite::Result<Option<String>> {
        self.db
            .query_row(
                &format!(
                    "SELECT id FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
                      {NEWEST_FIRST} LIMIT 1"
                ),
                params![word(&conversation.network), conversation.account, conversation.id],
                |row| row.get(0),
            )
            .optional()
    }

    /// The id of the newest settled message in a conversation that can take a reaction: not a
    /// system line, not deleted, and not expired. Pending and failed rows are not on the network,
    /// nor is the row that stands for a scheduled message.
    pub fn newest_reactable(&self, conversation: &Key, now: i64) -> rusqlite::Result<Option<String>> {
        let mut query = self.db.prepare(&format!(
            "SELECT id, text, body FROM message
              WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
              {NEWEST_FIRST}"
        ))?;
        let rows = query.query_map(
            params![word(&conversation.network), conversation.account, conversation.id],
            message_from,
        )?;
        for row in rows {
            let message = row?;
            let live = message.expires_at.is_none_or(|at| at > now);
            let reacts = message.state == SendState::Sent
                && !message.deleted
                && !message.id.starts_with("scheduled:")
                && matches!(message.kind, MessageKind::Normal | MessageKind::Unsupported { .. });
            if live && reacts {
                return Ok(Some(message.id));
            }
        }
        Ok(None)
    }

    /// One page of a conversation, oldest first, with file paths filled in. Notes that the
    /// conversation was opened, which retention reads. `None` when it does not exist.
    pub fn messages(
        &mut self,
        conversation: &Key,
        page: &Page,
        limit: u32,
        now: i64,
    ) -> rusqlite::Result<Option<MessagePage>> {
        let key = [
            Value::Text(word(&conversation.network)),
            Value::Text(conversation.account.clone()),
            Value::Text(conversation.id.clone()),
        ];
        let last_read: Option<String> = self
            .db
            .query_row(
                "UPDATE conversation SET opened = ?4
                  WHERE network = ?1 AND account = ?2 AND id = ?3 RETURNING last_read",
                params![key[0], key[1], key[2], now],
                |row| row.get(0),
            )
            .optional()?;
        let Some(last_read) = last_read else {
            return Ok(None);
        };
        // If an anchor was a pending row replaced by its server id, resolve it via `client_id`.
        let resolve_anchor = |anchor: &str| -> rusqlite::Result<(String, bool)> {
            let direct: Option<String> = self
                .db
                .query_row(
                    "SELECT id FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4",
                    params![key[0], key[1], key[2], anchor],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = direct {
                return Ok((id, false));
            }
            let by_col: Option<String> = self
                .db
                .query_row(
                    "SELECT id FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND client_id = ?4
                      LIMIT 1",
                    params![key[0], key[1], key[2], anchor],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = by_col {
                return Ok((id, true));
            }
            let by_json: Option<String> = self
                .db
                .query_row(
                    "SELECT id FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3
                        AND json_extract(body, '$.client_id') = ?4
                      LIMIT 1",
                    params![key[0], key[1], key[2], anchor],
                    |row| row.get(0),
                )
                .optional()?;
            match by_json {
                Some(id) => Ok((id, true)),
                None => Ok((anchor.to_owned(), false)),
            }
        };
        // One more than asked for says whether there is more in that direction.
        let run = |side: &str, order: &str, anchor: Option<&str>, limit: u32| -> rusqlite::Result<(Vec<Message>, bool)> {
            let mut values = key.to_vec();
            let place = match anchor {
                Some(anchor) => {
                    values.push(Value::Text(anchor.to_owned()));
                    format!(
                        "AND {PLACE} {side} (SELECT {PLACE_TERMS} FROM message
                           WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND id = ?4)"
                    )
                }
                None => String::new(),
            };
            // The read's own moment hides what ran out, even before the minute comes for it:
            // a message with its own timer is gone at its time, online or not.
            values.push(Value::Integer(now));
            let mut found: Vec<Message> = self
                .db
                .prepare(&format!(
                    "SELECT id, text, body FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 {place}
                        AND (expires IS NULL OR expires > ?{}) {order} LIMIT {}",
                    values.len(),
                    limit + 1
                ))?
                .query_map(params_from_iter(values), message_from)?
                .collect::<rusqlite::Result<_>>()?;
            let more = found.len() > limit as usize;
            found.truncate(limit as usize);
            Ok((found, more))
        };
        let (mut messages, older, newer) = match page {
            Page::Newest => {
                let (mut found, older) = run("<", NEWEST_FIRST, None, limit)?;
                found.reverse();
                (found, older, false)
            }
            Page::Before { id } => {
                let (resolved, _) = resolve_anchor(id)?;
                let (mut found, older) = run("<", NEWEST_FIRST, Some(&resolved), limit)?;
                found.reverse();
                (found, older, true)
            }
            Page::After { id } => {
                let (resolved, via_client_id) = resolve_anchor(id)?;
                let side = if via_client_id { ">=" } else { ">" };
                let (found, newer) = run(side, OLDEST_FIRST, Some(&resolved), limit)?;
                (found, true, newer)
            }
            Page::Around { id } => {
                let (resolved, _) = resolve_anchor(id)?;
                let (mut found, older) = run("<=", NEWEST_FIRST, Some(&resolved), limit / 2 + 1)?;
                found.reverse();
                let (after, newer) = run(">", OLDEST_FIRST, Some(&resolved), limit / 2)?;
                found.extend(after);
                (found, older, newer)
            }
        };
        let mut path = self.db.prepare(
            "SELECT path, bytes, failed FROM media WHERE network = ?1 AND account = ?2 AND id = ?3",
        )?;
        for file in messages.iter_mut().flat_map(Message::files_mut) {
            let known: Option<(Option<String>, i64, Option<String>)> = path
                .query_row(params![key[0], key[1], file.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()?;
            match known {
                Some((Some(on_disk), bytes, _)) => {
                    file.path = Some(on_disk);
                    file.bytes = bytes as u64;
                }
                Some((None, _, failed)) => file.failed = failed,
                None => {}
            }
        }
        drop(path);
        Ok(Some(MessagePage {
            messages,
            last_read: some(last_read),
            older,
            newer,
        }))
    }

    /// Pending messages older than `before` did not go: the adapter never answered, or chatd was
    /// restarted. They become `Failed` and wait for the user; nothing is ever sent late on its
    /// own. A row queued while the account was offline (`waiting`) is left for [`Self::fail_queued`].
    /// Returns the conversations touched.
    pub fn fail_pending(&mut self, before: i64, reason: &str) -> rusqlite::Result<Vec<Key>> {
        self.fail_pending_excluding(before, reason, |_, _| false)
    }

    /// Like [`Self::fail_pending`], skipping any row for which `active(account, client_id)` is true
    /// (for instance, a large file upload still actively streaming past `SEND_SECONDS`).
    pub fn fail_pending_excluding(
        &mut self,
        before: i64,
        reason: &str,
        active: impl Fn(&AccountKey, &str) -> bool,
    ) -> rusqlite::Result<Vec<Key>> {
        let stuck: Vec<(Key, String, Option<String>)> = self
            .db
            .prepare(
                "SELECT network, account, conversation, id, client_id FROM message
                  WHERE pending = 1 AND sent < ?1
                    AND coalesce(json_extract(body, '$.waiting'), 0) = 0",
            )?
            .query_map(params![before], |row| {
                let Some(key) = known_key_at(row)? else {
                    return Ok(None);
                };
                Ok(Some((key, row.get(3)?, row.get(4)?)))
            })?
            .filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()?;
        let mut touched = Vec::new();
        for (conversation, id, client_id) in stuck {
            let account = conversation.account();
            let check_id = client_id.as_deref().unwrap_or(id.as_str());
            if active(&account, check_id) || (check_id != id && active(&account, &id)) {
                continue;
            }
            if let Some(mut message) = self.message(&conversation, &id)? {
                message.state = SendState::Failed {
                    reason: reason.to_owned(),
                };
                self.ingest(&conversation, &message, false)?;
            }
            if !touched.contains(&conversation) {
                touched.push(conversation);
            }
        }
        Ok(touched)
    }

    /// Offline-queue rows older than `before` waited too long to send themselves when the link
    /// returns. They become `Failed` with `waiting` cleared, so a later connect does not hand
    /// them off. Returns the conversations touched.
    pub fn fail_queued(&mut self, before: i64, reason: &str) -> rusqlite::Result<Vec<Key>> {
        let stuck: Vec<(Key, String)> = self
            .db
            .prepare(
                "SELECT network, account, conversation, id FROM message
                  WHERE pending = 1 AND sent < ?1 AND json_extract(body, '$.waiting') = 1",
            )?
            .query_map(params![before], |row| {
                let Some(key) = known_key_at(row)? else {
                    return Ok(None);
                };
                Ok(Some((key, row.get(3)?)))
            })?
            .filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()?;
        let mut touched = Vec::new();
        for (conversation, id) in stuck {
            if let Some(mut message) = self.message(&conversation, &id)? {
                message.state = SendState::Failed { reason: reason.to_owned() };
                message.waiting = false;
                self.ingest(&conversation, &message, false)?;
            }
            if !touched.contains(&conversation) {
                touched.push(conversation);
            }
        }
        Ok(touched)
    }

    /// Text this account wrote while it was offline, oldest first.
    /// A row dated in the future is a scheduled send, held by its adapter or by the phone until
    /// then. It is not waiting for a connection, so it is not listed.
    pub fn queued(&self, account: &AccountKey) -> rusqlite::Result<Vec<(Key, Message)>> {
        let rows: Vec<(Key, String)> = self
            .db
            .prepare(
                "SELECT network, account, conversation, id FROM message
                  WHERE pending = 1 AND network = ?1 AND account = ?2
                    AND json_extract(body, '$.waiting') = 1
                    AND sent <= CAST(strftime('%s', 'now') AS INTEGER)
                  ORDER BY sent, id",
            )?
            .query_map(params![word(&account.network), account.account], |row| Ok((key_at(row)?, row.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut queued = Vec::with_capacity(rows.len());
        for (conversation, id) in rows {
            if let Some(message) = self.message(&conversation, &id)? {
                queued.push((conversation, message));
            }
        }
        Ok(queued)
    }

    /// Keeps what the unsent message `client_id` carries besides its text. Plain text keeps
    /// nothing, and takes back what an earlier try of the same id kept.
    pub fn keep_options(&self, conversation: &Key, client_id: &str, with: &protocol::Outgoing) -> rusqlite::Result<()> {
        if with.is_plain() {
            self.db.execute(
                "DELETE FROM outbox WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND client_id = ?4",
                params![word(&conversation.network), conversation.account, conversation.id, client_id],
            )?;
            return Ok(());
        }
        let json = serde_json::to_string(with).map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        self.db.execute(
            "INSERT OR REPLACE INTO outbox (network, account, conversation, client_id, sent_with) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![word(&conversation.network), conversation.account, conversation.id, client_id, json],
        )?;
        Ok(())
    }

    /// What the unsent message `client_id` was first sent with. Plain text when nothing was kept.
    pub fn options(&self, conversation: &Key, client_id: &str) -> protocol::Outgoing {
        let kept: rusqlite::Result<String> = self.db.query_row(
            "SELECT sent_with FROM outbox WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND client_id = ?4",
            params![word(&conversation.network), conversation.account, conversation.id, client_id],
            |row| row.get(0),
        );
        kept.ok().and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default()
    }

    /// How many offline-queue rows this account has, aside from one the shell is sending again.
    pub fn queued_count(&self, account: &AccountKey, except: &str) -> rusqlite::Result<usize> {
        let count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM message
              WHERE pending = 1 AND network = ?1 AND account = ?2
                AND json_extract(body, '$.waiting') = 1
                AND id != ?3 AND coalesce(client_id, '') != ?3",
            params![word(&account.network), account.account, except],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    // People.

    /// People seen: authors, friends, search results. A person's relationship is left alone.
    pub fn upsert_people(&mut self, account: &AccountKey, people: &[PersonRow]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        for person in people {
            tx.prepare_cached(
                "INSERT INTO person (network, account, id, name, handle, avatar, bot, status, link)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (network, account, id) DO UPDATE SET
                     name = excluded.name, handle = excluded.handle, avatar = excluded.avatar,
                     bot = excluded.bot, status = excluded.status,
                     link = CASE WHEN excluded.link = '' THEN link ELSE excluded.link END",
            )?.execute(
                params![
                    word(&account.network),
                    account.account,
                    person.id,
                    person.name,
                    person.handle,
                    text(&person.avatar),
                    person.bot,
                    person.status,
                    person.link,
                ],
            )?;
        }
        tx.commit()
    }

    /// One relationship changing. The person must have been recorded.
    pub fn set_relation(&mut self, person: &Key, relation: Relation) -> rusqlite::Result<bool> {
        let changed = self.db.execute(
            "UPDATE person SET relation = ?4
              WHERE network = ?1 AND account = ?2 AND id = ?3 AND relation != ?4",
            params![word(&person.network), person.account, person.id, word(&relation)],
        )?;
        Ok(changed == 1)
    }

    /// The account's whole owned list, as the network sent it at connect. Anyone not in it is no
    /// longer a friend or contact.
    pub fn replace_relations(&mut self, account: &AccountKey, relations: &[(String, Relation)]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let (network, id) = (word(&account.network), &account.account);
        tx.execute(
            "UPDATE person SET relation = 'none' WHERE network = ?1 AND account = ?2 AND relation != 'none'",
            params![network, id],
        )?;
        for (person, relation) in relations {
            tx.prepare_cached(
                "UPDATE person SET relation = ?4 WHERE network = ?1 AND account = ?2 AND id = ?3",
            )?.execute(
                params![network, id, person, word(relation)],
            )?;
        }
        tx.commit()
    }

    pub fn person(&self, person: &Key) -> rusqlite::Result<Option<Person>> {
        self.db
            .query_row(
                &format!("{PERSON} WHERE p.network = ?1 AND p.account = ?2 AND p.id = ?3"),
                params![word(&person.network), person.account, person.id],
                person_from,
            )
            .optional()
    }

    /// The owned lists, A to Z. With a query: everyone cached whose name or handle starts with it.
    pub fn people(
        &self,
        network: Option<Network>,
        relation: Option<Relation>,
        query: Option<&str>,
        offset: u32,
        limit: u32,
    ) -> rusqlite::Result<(Vec<Person>, u32)> {
        let known = known_networks_sql();
        let matching = format!(
            "p.network IN {known} AND (?1 IS NULL OR p.network = ?1) AND NOT p.bot
             AND CASE WHEN ?2 IS NOT NULL THEN p.relation = ?2
                      WHEN ?3 IS NULL THEN p.relation NOT IN ('none', 'blocked')
                      ELSE 1 END
             AND (?3 IS NULL OR p.name LIKE ?3 ESCAPE '\\' OR p.handle LIKE ?3 ESCAPE '\\'
                  OR LTRIM(p.handle, '@') LIKE ?3 ESCAPE '\\')"
        );
        let network = network.map(|network| word(&network));
        let relation = relation.map(|relation| word(&relation));
        let pattern = query.map(like_prefix);
        let total = self.db.query_row(
            &format!("SELECT COUNT(*) FROM person p WHERE {matching}"),
            params![network, relation, pattern],
            |row| row.get(0),
        )?;
        let people = self
            .db
            .prepare(&format!(
                "{PERSON} WHERE {matching}
                 ORDER BY p.name COLLATE NOCASE, p.network, p.account, p.id LIMIT ?4 OFFSET ?5"
            ))?
            .query_map(params![network, relation, pattern, limit, offset], person_from)?
            .collect::<rusqlite::Result<_>>()?;
        Ok((people, total))
    }

    /// What a person's row says beyond `PersonRow`: their title, time zone and tag.
    pub fn set_details(&mut self, account: &AccountKey, people: &[(String, PersonDetails)]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        for (id, details) in people {
            let mut title = details.title.clone();
            clip(&mut title, 120);
            tx.execute(
                "UPDATE person SET title = ?4, utc_offset = ?5, mark = ?6
                  WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![word(&account.network), account.account, id, title, details.utc_offset, mark_word(&details.mark)],
            )?;
        }
        tx.commit()
    }

    /// People on the lists the user owns (friends, contacts), bots never, A to Z, at most
    /// `limit`: who could be around.
    pub fn owned(&self, network: Option<Network>, limit: u32) -> rusqlite::Result<Vec<Person>> {
        let known = known_networks_sql();
        self.db
            .prepare(&format!(
                "{PERSON} WHERE p.network IN {known} AND (?1 IS NULL OR p.network = ?1) AND NOT p.bot AND p.relation IN ('friend', 'contact')
                 ORDER BY p.name COLLATE NOCASE, p.network, p.account, p.id LIMIT ?2"
            ))?
            .query_map(params![network.map(|network| word(&network)), limit], person_from)?
            .collect()
    }

    /// The people of direct conversations with a message since `since`, bots never, A to Z.
    pub fn talked_to(&self, network: Option<Network>, since: i64, limit: u32) -> rusqlite::Result<Vec<Person>> {
        let known = known_networks_sql();
        self.db
            .prepare(&format!(
                "{PERSON} WHERE p.network IN {known} AND (?1 IS NULL OR p.network = ?1) AND NOT p.bot AND EXISTS
                     (SELECT 1 FROM conversation c
                       WHERE c.network = p.network AND c.account = p.account AND c.peer = p.id
                         AND c.kind = 'direct' AND c.updated >= ?2 AND NOT c.bot)
                 ORDER BY p.name COLLATE NOCASE, p.network, p.account, p.id LIMIT ?3"
            ))?
            .query_map(params![network.map(|network| word(&network)), since, limit], person_from)?
            .collect()
    }

    /// Requests from others waiting on me.
    pub fn incoming(&self, network: Option<Network>) -> rusqlite::Result<u32> {
        let known = known_networks_sql();
        self.db.query_row(
            &format!("SELECT COUNT(*) FROM person p WHERE p.network IN {known} AND (?1 IS NULL OR p.network = ?1) AND p.relation = 'incoming'"),
            params![network.map(|network| word(&network))],
            |row| row.get(0),
        )
    }

    /// A picture the adapter fetched itself is the row's and the person's of this id, whichever
    /// are recorded; nothing else of either changes. Answers (row, person): which were.
    pub fn set_avatar(&mut self, account: &AccountKey, id: &str, avatar: &str) -> rusqlite::Result<(bool, bool)> {
        let at = params![word(&account.network), account.account, id, avatar];
        let row = self.db.execute(
            "UPDATE conversation SET avatar = ?4 WHERE network = ?1 AND account = ?2 AND id = ?3 AND avatar != ?4",
            at,
        )?;
        let person = self.db.execute(
            "UPDATE person SET avatar = ?4 WHERE network = ?1 AND account = ?2 AND id = ?3 AND avatar != ?4",
            at,
        )?;
        Ok((row > 0, person > 0))
    }

    // Media.

    /// Files the network can serve and where from. A file already on disk stays there; a fresh
    /// address replaces an expired one, and is worth one more try after a failure.
    pub fn register_media(&mut self, account: &AccountKey, files: &[(MediaFile, String)]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        for (file, url) in files {
            tx.prepare_cached(
                "INSERT INTO media (network, account, id, kind, width, height, bytes, url)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (network, account, id) DO UPDATE SET
                     failed = CASE WHEN url != excluded.url AND size = 0 THEN NULL ELSE failed END,
                     url = CASE WHEN size = 0 THEN excluded.url ELSE url END,
                     width = max(width, excluded.width), height = max(height, excluded.height),
                     bytes = CASE WHEN path IS NULL THEN excluded.bytes ELSE bytes END",
            )?.execute(
                params![word(&account.network), account.account, file.id, word(&file.kind), file.width, file.height, file.bytes as i64, url],
            )?;
        }
        tx.commit()
    }

    /// The watched chat is a hint. A detached player or delayed batch may need documents
    /// from several chats. Search the rest of the account once for unresolved documents,
    /// avoiding account-wide scans for ordinary avatar and thumbnail requests.
    pub(crate) fn media_owners(
        &self,
        account: &AccountKey,
        watch: Option<&str>,
        ids: &[String],
    ) -> rusqlite::Result<HashMap<String, Vec<String>>> {
        let mut wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut owners: HashMap<String, Vec<String>> = HashMap::new();
        for local in [true, false] {
            if local && watch.is_none() {
                continue;
            }
            if !local {
                wanted.retain(|id| id.strip_prefix('d').is_some_and(|number| number.parse::<i64>().is_ok()));
            }
            if wanted.is_empty() {
                break;
            }
            let scope = if local { "conversation = ?4" } else { "(?4 IS NULL OR conversation != ?4)" };
            let mut query = self.db.prepare(&format!(
                "SELECT id, text, body, conversation FROM message
                 WHERE network = ?1 AND account = ?2 AND pending = 0
                   AND (expires IS NULL OR expires > ?3) AND {scope}
                   AND instr(body, '\"attachments\"') > 0"
            ))?;
            let mut rows = query.query(params![word(&account.network), account.account, crate::hub::now(), watch])?;
            while let Some(row) = rows.next()? {
                let message = message_from(row)?;
                let before = wanted.len();
                for attachment in &message.attachments {
                    for file in std::iter::once(&attachment.file)
                        .chain(&attachment.thumb)
                        .chain(&attachment.preview)
                        .chain(&attachment.variants)
                    {
                        wanted.remove(file.id.as_str());
                    }
                }
                if wanted.len() < before {
                    owners.entry(row.get(3)?).or_default().push(message.id);
                }
                if wanted.is_empty() {
                    break;
                }
            }
        }
        Ok(owners)
    }

    /// What is known about these files, and where each is fetched from. Unknown ids are left out.
    pub fn media(&self, account: &AccountKey, ids: &[String]) -> rusqlite::Result<Vec<(MediaFile, String)>> {
        let mut query = self.db.prepare(
            "SELECT id, kind, width, height, bytes, path, failed, url FROM media
              WHERE network = ?1 AND account = ?2 AND id = ?3",
        )?;
        let mut files = Vec::with_capacity(ids.len());
        for id in ids {
            let found = query
                .query_row(params![word(&account.network), account.account, id], |row| {
                    Ok((file_at(row, 0)?, row.get(7)?))
                })
                .optional()?;
            if let Some((Some(file), url)) = found {
                files.push((file, url));
            }
        }
        Ok(files)
    }

    /// The file is on disk at `path`. `None` when no such file was registered.
    pub fn media_landed(
        &mut self,
        account: &AccountKey,
        id: &str,
        path: &str,
        bytes: u64,
        now: i64,
    ) -> rusqlite::Result<Option<MediaFile>> {
        self.db.execute(
            "UPDATE media SET path = ?4, bytes = ?5, used = ?6, failed = NULL
              WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&account.network), account.account, id, path, bytes as i64, now],
        )?;
        Ok(self.media(account, &[id.to_owned()])?.pop().map(|(file, _)| file))
    }

    /// The fetch failed because of the file, and why in plain words. Until `media_retry`, or a
    /// fresh address from the adapter, the file is answered with this reason and not fetched.
    /// `None` when no such file was registered. A failure of the line is not recorded here.
    pub fn media_failed(&mut self, account: &AccountKey, id: &str, reason: &str) -> rusqlite::Result<Option<MediaFile>> {
        self.db.execute(
            "UPDATE media SET failed = ?4 WHERE network = ?1 AND account = ?2 AND id = ?3 AND path IS NULL",
            params![word(&account.network), account.account, id, reason],
        )?;
        Ok(self.media(account, &[id.to_owned()])?.pop().map(|(file, _)| file))
    }

    /// The user asked for these again: their failures are forgotten. Answers how many had one.
    pub fn media_retry(&mut self, account: &AccountKey, ids: &[String]) -> rusqlite::Result<usize> {
        let tx = self.db.transaction()?;
        let mut cleared = 0;
        for id in ids {
            cleared += tx.execute(
                "UPDATE media SET failed = NULL
                  WHERE network = ?1 AND account = ?2 AND id = ?3 AND failed IS NOT NULL",
                params![word(&account.network), account.account, id],
            )?;
        }
        tx.commit()?;
        Ok(cleared)
    }

    /// Forgets every recorded failure that `passing` says, from its reason and the file's
    /// address, was not the file's own: a moment's trouble, which an older chatd recorded too,
    /// or a try at an address only the adapter can fetch. A file is not left unfetched for
    /// them. Answers how many were forgotten.
    pub fn media_forgive(&mut self, passing: impl Fn(&str, &str) -> bool) -> rusqlite::Result<usize> {
        let known = known_networks_sql();
        let tx = self.db.transaction()?;
        let failed: Vec<(String, String, String, String, String)> = tx
            .prepare(&format!(
                "SELECT network, account, id, failed, url FROM media WHERE network IN {known} AND failed IS NOT NULL"
            ))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut forgiven = 0;
        // Older builds refused generic Tiny responses before inspecting the
        // image bytes. The new signature check has a different failure reason.
        let tiny = word(&Network::Tiny);
        for (network, account, id, why, _) in failed.iter().filter(|(network, _, _, why, url)| {
            passing(why, url) || (network == &tiny && why == "The server sent \"application/octet-stream\", not the file.")
        }) {
            forgiven += tx.execute(
                "UPDATE media SET failed = NULL WHERE network = ?1 AND account = ?2 AND id = ?3 AND failed = ?4",
                params![network, account, id, why],
            )?;
        }
        tx.commit()?;
        Ok(forgiven)
    }

    /// The adapter exchanged an expired address for a fresh one (`Command::Download`): keep it,
    /// so the next fetch does not have to ask again.
    pub fn media_refreshed(&mut self, account: &AccountKey, id: &str, url: &str) -> rusqlite::Result<()> {
        self.db.execute(
            "UPDATE media SET url = ?4 WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&account.network), account.account, id, url],
        )?;
        Ok(())
    }

    /// The same file at other sizes: the longest side in pixels and where that size is fetched
    /// from, at most [`VARIANTS`]. Replaces what was registered for the file before. The file
    /// itself must have been registered; its own address is the size its `width` and `height`
    /// say.
    pub fn register_variants(&mut self, account: &AccountKey, id: &str, variants: &[(u32, String)]) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let key = params![word(&account.network), account.account, id];
        tx.execute("DELETE FROM media_variant WHERE network = ?1 AND account = ?2 AND id = ?3", key)?;
        for (size, url) in variants.iter().take(VARIANTS) {
            tx.execute(
                "INSERT OR REPLACE INTO media_variant (network, account, id, size, url) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![word(&account.network), account.account, id, size, url],
            )?;
            // The size already chosen keeps its place and takes the fresh address.
            tx.execute(
                "UPDATE media SET url = ?5 WHERE network = ?1 AND account = ?2 AND id = ?3 AND size = ?4",
                params![word(&account.network), account.account, id, size, url],
            )?;
        }
        tx.commit()
    }

    /// The shell will draw these files `size` pixels on their longest side. Each one that has a
    /// registered variant better than what it now points at is pointed at the smallest variant
    /// that is large enough (the largest there is, failing that) and loses its path, so the
    /// next fetch brings the larger one. A file never goes back to a smaller size. Answers the
    /// ids that changed.
    pub fn media_sized(&mut self, account: &AccountKey, ids: &[String], size: u32) -> rusqlite::Result<Vec<String>> {
        let tx = self.db.transaction()?;
        let mut changed = Vec::new();
        for id in ids {
            let key = params![word(&account.network), account.account, id];
            let held: Option<u32> = tx
                .query_row(
                    "SELECT CASE WHEN size > 0 THEN size ELSE max(width, height) END FROM media
                      WHERE network = ?1 AND account = ?2 AND id = ?3",
                    key,
                    |row| row.get(0),
                )
                .optional()?;
            let Some(held) = held.filter(|held| *held < size) else {
                continue;
            };
            let better: Option<(u32, String)> = tx
                .query_row(
                    "SELECT size, url FROM media_variant
                      WHERE network = ?1 AND account = ?2 AND id = ?3 AND size > ?4
                      ORDER BY size < ?5, abs(size - ?5) LIMIT 1",
                    params![word(&account.network), account.account, id, held, size],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((better, url)) = better {
                tx.execute(
                    "UPDATE media SET url = ?4, size = ?5, path = NULL, failed = NULL
                      WHERE network = ?1 AND account = ?2 AND id = ?3",
                    params![word(&account.network), account.account, id, url, better],
                )?;
                changed.push(id.clone());
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// The files were asked for again, so they are the last to be evicted.
    pub fn media_used(&mut self, account: &AccountKey, ids: &[String], now: i64) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE media SET used = ?4
                  WHERE network = ?1 AND account = ?2 AND id = ?3 AND path IS NOT NULL",
                params![word(&account.network), account.account, id, now],
            )?;
        }
        tx.commit()
    }

    /// Bytes on disk across every account.
    pub fn media_bytes(&self) -> rusqlite::Result<u64> {
        let bytes: i64 = self.db.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM media WHERE path IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(bytes as u64)
    }

    /// Files on disk, least recently used first. With an account: that account's only.
    pub fn media_on_disk(&self, account: Option<&AccountKey>, limit: u32) -> rusqlite::Result<Vec<OnDisk>> {
        let known = known_networks_sql();
        let network = account.map(|account| word(&account.network));
        let id = account.map(|account| account.account.as_str());
        let mut query = self.db.prepare(&format!(
            "SELECT network, account, id, path, bytes FROM media
              WHERE path IS NOT NULL AND network IN {known} AND (?1 IS NULL OR (network = ?1 AND account = ?2))
              ORDER BY used LIMIT ?3"
        ))?;
        let rows = query.query_map(params![network, id, limit], |row| {
            let Some(network) = known_network(row.get(0)?) else {
                return Ok(None);
            };
            Ok(Some(OnDisk {
                account: AccountKey { network, account: row.get(1)? },
                id: row.get(2)?,
                path: row.get(3)?,
                bytes: row.get::<_, i64>(4)? as u64,
            }))
        })?;
        rows.filter_map(Result::transpose).collect()
    }

    /// The file was deleted from disk. The row stays so it can be fetched again.
    pub fn media_evicted(&mut self, account: &AccountKey, id: &str) -> rusqlite::Result<()> {
        self.db.execute(
            "UPDATE media SET path = NULL WHERE network = ?1 AND account = ?2 AND id = ?3",
            params![word(&account.network), account.account, id],
        )?;
        Ok(())
    }

    // Adapter notes.

    /// A user or channel name an adapter looked up once and should not ask for again.
    pub fn name(&self, account: &AccountKey, id: &str) -> rusqlite::Result<Option<String>> {
        self.db
            .query_row(
                "SELECT value FROM name WHERE network = ?1 AND account = ?2 AND id = ?3",
                params![word(&account.network), account.account, id],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn set_name(&mut self, account: &AccountKey, id: &str, value: &str) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO name (network, account, id, value) VALUES (?1, ?2, ?3, ?4)",
            params![word(&account.network), account.account, id, value],
        )?;
        Ok(())
    }

    // Retention.

    /// Keeps the newest [`KEEP_MESSAGES`] of every conversation, and nothing older than `days`
    /// (P4, [`KEEP_DAYS`] by default) unless the conversation was opened in that time. Signal keeps
    /// everything: no request brings one of its messages back. Runs
    /// shortly after the boot, never inside it (the sign-in has the store busy), then daily,
    /// and when P4 changes. Unsent messages are the user's and are never pruned.
    /// Returns how many rows went.
    pub fn prune(&mut self, now: i64, days: u32) -> rusqlite::Result<usize> {
        let known = known_networks_sql();
        let cutoff = now - i64::from(days) * 86_400;
        let tx = self.db.transaction()?;
        let mut gone = tx.execute(
            &format!(
                "DELETE FROM message WHERE pending = 0 AND sent < ?1 AND {SERVED_AGAIN} AND message.network IN {known} AND NOT EXISTS
                 (SELECT 1 FROM conversation c
                   WHERE c.network = message.network AND c.account = message.account
                     AND c.id = message.conversation AND c.opened >= ?1)"
            ),
            params![cutoff],
        )?;
        let crowded: Vec<Key> = tx
            .prepare(&format!(
                "SELECT network, account, conversation FROM message WHERE {SERVED_AGAIN} AND network IN {known}
                  GROUP BY network, account, conversation HAVING COUNT(*) > ?1"
            ))?
            .query_map(params![KEEP_MESSAGES], key_at)?
            .collect::<rusqlite::Result<_>>()?;
        for conversation in crowded {
            gone += tx.execute(
                &format!(
                    "DELETE FROM message
                      WHERE network = ?1 AND account = ?2 AND conversation = ?3 AND pending = 0
                        AND id NOT IN (SELECT id FROM message
                              WHERE network = ?1 AND account = ?2 AND conversation = ?3
                              {NEWEST_FIRST} LIMIT ?4)"
                ),
                params![word(&conversation.network), conversation.account, conversation.id, KEEP_MESSAGES],
            )?;
        }
        // A thread goes with its first message, unless the user opened it lately.
        let aged = format!(
            "t.network IN {known} AND t.parent != '' AND t.root != '' AND t.opened < ?1 AND NOT EXISTS
                (SELECT 1 FROM message r
                  WHERE r.network = t.network AND r.account = t.account
                    AND r.conversation = t.parent AND r.id = t.root)"
        );
        gone += tx.execute(
            &format!(
                "DELETE FROM message WHERE EXISTS
                     (SELECT 1 FROM conversation t
                       WHERE t.network = message.network AND t.account = message.account
                         AND t.id = message.conversation AND {aged})"
            ),
            params![cutoff],
        )?;
        tx.execute(&format!("DELETE FROM conversation AS t WHERE {aged}"), params![cutoff])?;
        // And one whose parent is gone altogether goes whatever its age.
        let orphaned = format!(
            "t.network IN {known} AND t.parent != '' AND NOT EXISTS
                (SELECT 1 FROM conversation p
                  WHERE p.network = t.network AND p.account = t.account AND p.id = t.parent)"
        );
        gone += tx.execute(
            &format!(
                "DELETE FROM message WHERE EXISTS
                     (SELECT 1 FROM conversation t
                       WHERE t.network = message.network AND t.account = message.account
                         AND t.id = message.conversation AND {orphaned})"
            ),
            [],
        )?;
        tx.execute(&format!("DELETE FROM conversation AS t WHERE {orphaned}"), [])?;
        // What a send carried is kept only while its message is unsent.
        tx.execute(
            &format!(
                "DELETE FROM outbox WHERE network IN {known} AND NOT EXISTS
                     (SELECT 1 FROM message m
                       WHERE m.network = outbox.network AND m.account = outbox.account
                         AND m.conversation = outbox.conversation AND m.id = outbox.client_id AND m.pending != 0)"
            ),
            [],
        )?;
        tx.commit()?;
        Ok(gone)
    }

    /// How long until the next message's own timer runs out, when one is running: the retention
    /// thread sleeps no longer than that, so a message leaves at its moment even offline.
    pub fn until_expiry(&self, now: i64) -> rusqlite::Result<Option<Duration>> {
        let known = known_networks_sql();
        // MIN answers one row even when nothing matches: NULL when no timer is running.
        let at: Option<i64> = self
            .db
            .query_row(
                &format!(
                    "SELECT MIN(at) FROM (
                        SELECT MIN(expires) AS at FROM message WHERE network IN {known} AND expires IS NOT NULL
                        UNION ALL
                        SELECT MIN(preview_expires) AS at FROM conversation WHERE network IN {known} AND preview_expires IS NOT NULL)"
                ),
                [],
                |row| row.get::<_, Option<i64>>(0),
            )?;
        Ok(at.map(|at| Duration::from_secs((at - now).max(0) as u64)))
    }

    /// Drops what ran out, whether the network is up or not — the store's own minute, behind
    /// the socket, waking sooner when a message with a timer arrived. Returns the conversations
    /// something went from, to be read again.
    pub fn expire(&mut self, now: i64) -> rusqlite::Result<Vec<Key>> {
        let known = known_networks_sql();
        let tx = self.db.transaction()?;
        let gone: Vec<Key> = tx
            .prepare(&format!(
                "SELECT network, account, conversation FROM message WHERE network IN {known} AND expires IS NOT NULL AND expires <= ?1
                 UNION SELECT network, account, id FROM conversation WHERE network IN {known} AND preview_expires IS NOT NULL AND preview_expires <= ?1"
            ))?
            .query_map(params![now], key_at)?
            .collect::<rusqlite::Result<_>>()?;
        // Nothing to expire: no write at all, for the pass runs every minute.
        if gone.is_empty() {
            drop(tx);
            return Ok(gone);
        }
        // The sidebar keeps its own copy and timer, even when its message belongs to a
        // different topic or was never fetched. IDs alone cannot identify those messages.
        let previews: Vec<Key> = tx
            .prepare(&format!(
                "SELECT network, account, id FROM conversation WHERE network IN {known} AND preview_expires IS NOT NULL AND preview_expires <= ?1"
            ))?
            .query_map(params![now], key_at)?
            .collect::<rusqlite::Result<_>>()?;
        let filter = format!("message.network IN {known} AND message.expires IS NOT NULL AND message.expires <= ?1");
        let files = attachment_files(&tx, &filter, params![now])?;
        tx.execute(
            &format!("DELETE FROM message WHERE network IN {known} AND expires IS NOT NULL AND expires <= ?1"),
            params![now],
        )?;
        let paths = unname_files(&tx, &files)?;
        for conversation in previews {
            preview_newest(&tx, &conversation, Some(0))?;
        }
        tx.commit()?;
        delete_cached(paths, &protocol::support_dir().join("media"));
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{Badge, Receipt};

    const NOW: i64 = 1_800_000_000;

    fn store() -> (Store, Key) {
        let mut store = Store { db: Connection::open_in_memory().unwrap() };
        store.db.execute_batch(TABLES).unwrap();
        store.db.execute_batch(SETTINGS).unwrap();
        store.db.execute_batch(REMINDERS_TABLE).unwrap();
        store.db.execute_batch(OUTBOX_TABLE).unwrap();
        store.db.execute_batch(TINY_PAGE_TABLE).unwrap();
        let account = AccountKey { network: Network::Discord, account: "me".into() };
        let row = ConversationRow::new("general", ConversationKind::Channel, "#general");
        store.upsert_conversation(&account, &row).unwrap();
        (store, Key::new(&account, "general"))
    }

    fn said(id: &str, text: &str, sent: i64) -> Message {
        Message::plain(id, "mara", text, sent, false)
    }

    /// Whether chatd would announce a just-arrived `message`, by the conversation's row as the
    /// store keeps it: a hidden row announces nothing.
    fn announced(store: &Store, key: &Key, message: &Message) -> bool {
        let row = store.conversation(key).unwrap().expect("the conversation is there");
        let moment = crate::notify::Moment { now: message.sent, ..Default::default() };
        crate::notify::decide(&protocol::settings::Values::default(), &row, message, &moment).is_some()
    }

    fn ids(page: &MessagePage) -> Vec<&str> {
        page.messages.iter().map(|message| message.id.as_str()).collect()
    }

    fn hit_ids(hits: &[MessageHit]) -> Vec<&str> {
        hits.iter().map(|hit| hit.message_id.as_str()).collect()
    }

    #[test]
    fn an_edit_keeps_its_time_and_does_not_keep_the_words_it_replaced() {
        let (mut store, key) = store();
        let mut message = said("1", "first", NOW);
        message.edited = true;
        message.edited_at = Some(NOW);
        store.ingest(&key, &message, false).unwrap();
        message.text = "second".into();
        message.edited_at = Some(NOW + 60);
        store.ingest(&key, &message, false).unwrap();
        let kept = store.message(&key, "1").unwrap().unwrap();
        assert_eq!(kept.text, "second");
        assert!(kept.edited);
        assert_eq!(kept.edited_at, Some(NOW + 60));
        assert!(store.revisions(&key, "1").unwrap().is_empty(), "a live edit stored text the sender replaced");
        store.note_revision(&key, "1", "first", NOW).unwrap();
        let earlier = store.revisions(&key, "1").unwrap();
        assert_eq!(earlier.len(), 1);
        assert_eq!(earlier[0].text, "first");
        assert_eq!(earlier[0].at, NOW);
    }

    #[test]
    fn a_blank_encrypted_placeholder_can_be_replaced_by_a_decrypt_failure() {
        let (mut store, key) = store();
        let mut message = said("sealed", "", NOW);
        message.seal = Seal::Encrypted;
        store.ingest(&key, &message, false).unwrap();
        message.seal = Seal::Undecryptable;
        message.text = protocol::UNDECRYPTABLE.to_owned();
        store.ingest(&key, &message, false).unwrap();
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(page.messages[0].seal, Seal::Undecryptable);
    }

    #[test]
    fn deleting_a_captionless_encrypted_attachment_still_removes_it() {
        let (mut store, key) = store();
        let mut message = said("sealed", "", NOW);
        message.seal = Seal::Encrypted;
        message.attachments.push(protocol::Attachment::new(
            "picture.png", MediaFile::new("picture", protocol::MediaKind::Image),
        ));
        store.ingest(&key, &message, false).unwrap();
        message.deleted = true;
        message.attachments.clear();
        store.ingest(&key, &message, false).unwrap();
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert!(page.messages[0].deleted);
        assert!(page.messages[0].attachments.is_empty());
    }

    #[test]
    fn chat_cache_counts_only_files_on_disk_and_only_the_chat_that_shows_them() {
        let (mut store, key) = store();
        let mut message = said("1", "ridge", NOW);
        let mut file = MediaFile::new("ridge-full", protocol::MediaKind::Image);
        file.bytes = 9_000;
        message.attachments.push(protocol::Attachment::new("ridge.jpg", file));
        store.ingest(&key, &message, false).unwrap();
        store.db.execute(
            "INSERT INTO media (network, account, id, kind, bytes, path, used) VALUES ('discord', 'me', 'ridge-full', 'image', 4096, 'ridge.jpg', 1)",
            [],
        ).unwrap();
        store.db.execute(
            "INSERT INTO media (network, account, id, kind, bytes, used) VALUES ('discord', 'me', 'missing', 'image', 100, 1)",
            [],
        ).unwrap();
        let mut other = said("2", "not on disk", NOW + 1);
        other.attachments.push(protocol::Attachment::new("gone.jpg", MediaFile::new("missing", protocol::MediaKind::Image)));
        store.ingest(&key, &other, false).unwrap();
        let rows = store.chat_cache(40).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].conversation, key);
        assert_eq!(rows[0].title, "#general");
        assert_eq!(rows[0].bytes, 4096);
    }

    #[test]
    fn a_reminder_is_set_on_a_stored_message_and_answers_what_is_due() {
        let (mut store, key) = store();
        store.ingest(&key, &said("m1", "read this later", NOW), false).unwrap();
        // Nothing can be reminded about that the cache does not hold.
        assert_eq!(store.remind(&key, "no-such", Some(NOW + 60)).unwrap(), RemindOutcome::Missing);
        assert_eq!(store.remind(&key, "m1", Some(NOW + 60)).unwrap(), RemindOutcome::Set);
        assert_eq!(store.reminders(&key).unwrap(), [protocol::MessageReminder { message_id: "m1".into(), due: NOW + 60 }]);
        // Not yet: the future one waits.
        assert!(store.due_reminders(NOW).unwrap().is_empty());
        assert_eq!(store.next_reminder_due().unwrap(), Some(NOW + 60));
        // Due: the row answers with the message's own words.
        assert_eq!(store.due_reminders(NOW + 60).unwrap(), [(key.clone(), "m1".into(), "read this later".into())]);
        // A message the cache let go of is still reminded about, without its words.
        store.db.execute("DELETE FROM message WHERE id = 'm1'", []).unwrap();
        assert_eq!(store.due_reminders(NOW + 60).unwrap(), [(key.clone(), "m1".into(), String::new())]);
    }

    #[test]
    fn replacing_a_reminder_moves_its_time_and_cancelling_removes_it() {
        let (mut store, key) = store();
        store.ingest(&key, &said("m1", "one", NOW), false).unwrap();
        store.ingest(&key, &said("m2", "two", NOW), false).unwrap();
        store.remind(&key, "m1", Some(NOW + 60)).unwrap();
        store.remind(&key, "m1", Some(NOW + 120)).unwrap();
        assert_eq!(store.reminders(&key).unwrap(), [protocol::MessageReminder { message_id: "m1".into(), due: NOW + 120 }]);
        // Cancelling a message that has none is fine, and changes nothing else.
        assert_eq!(store.remind(&key, "m2", None).unwrap(), RemindOutcome::Cleared);
        assert_eq!(store.reminders(&key).unwrap().len(), 1);
        store.remind(&key, "m1", None).unwrap();
        assert!(store.reminders(&key).unwrap().is_empty());
        assert_eq!(store.next_reminder_due().unwrap(), None);
    }

    #[test]
    fn a_reminder_survives_a_restart_and_a_cache_rebuild() {
        let path = scratch("remind");
        let mut store = Store::open(&path).unwrap();
        let account = AccountKey { network: Network::Slack, account: "T1".into() };
        let row = ConversationRow::new("later", ConversationKind::Channel, "#later");
        store.upsert_conversation(&account, &row).unwrap();
        let key = Key::new(&account, "later");
        store.ingest(&key, &said("m1", "tomorrow", NOW), false).unwrap();
        store.remind(&key, "m1", Some(NOW + 3_600)).unwrap();
        drop(store);
        // A restart keeps it, and answers it like any other open.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.reminders(&key).unwrap().len(), 1);
        assert_eq!(store.next_reminder_due().unwrap(), Some(NOW + 3_600));
        // A schema change that drops the cache keeps the user's reminders, like the settings.
        store.db.execute_batch("PRAGMA user_version = 1;").unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert!(store.conversation(&key).unwrap().is_none(), "the cache was rebuilt");
        assert_eq!(store.reminders(&key).unwrap().len(), 1);
    }

    #[test]
    fn an_account_at_the_reminder_cap_takes_no_new_one_but_replaces_what_it_has() {
        let (mut store, key) = store();
        let account = key.account();
        let other = Key::new(&account, "other");
        store.upsert_conversation(&account, &ConversationRow::new("other", ConversationKind::Direct, "Other")).unwrap();
        for slot in 0..REMINDER_CAP {
            store.ingest(&key, &said(&format!("m{slot}"), "hold", NOW), false).unwrap();
            store.ingest(&other, &said(&format!("o{slot}"), "hold", NOW), false).unwrap();
        }
        for slot in 0..REMINDER_CAP {
            let message = if slot % 2 == 0 { key.clone() } else { other.clone() };
            let id = if slot % 2 == 0 { format!("m{slot}") } else { format!("o{slot}") };
            assert_eq!(store.remind(&message, &id, Some(NOW + slot as i64 + 1)).unwrap(), RemindOutcome::Set);
        }
        // One more, in either conversation: refused. The count is per account.
        store.ingest(&key, &said("extra", "one too many", NOW), false).unwrap();
        assert_eq!(store.remind(&key, "extra", Some(NOW + 999)).unwrap(), RemindOutcome::Full);
        // Replacing a reminder the account already holds is not a new one.
        assert_eq!(store.remind(&key, "m0", Some(NOW + 5)).unwrap(), RemindOutcome::Set);
    }

    #[test]
    fn a_message_that_runs_out_takes_its_cached_files_unless_another_names_them() {
        let (mut store, key) = store();
        let account = key.account();
        let dir = std::env::temp_dir().join(format!("tinyclient-store-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (id, file, expires) in [("1", "only", Some(NOW + 1)), ("2", "shared", Some(NOW + 1)), ("3", "shared", None)] {
            let mut message = Message::plain(id, "mara", "look", NOW, false);
            message.expires_at = expires;
            message.attachments.push(protocol::Attachment::new("a.jpg", MediaFile::new(file, protocol::MediaKind::Image)));
            store.ingest(&key, &message, false).unwrap();
        }
        for file in ["only", "shared"] {
            let path = dir.join(file);
            std::fs::write(&path, b"x").unwrap();
            store.register_media(&account, &[(MediaFile::new(file, protocol::MediaKind::Image), String::new())]).unwrap();
            store.media_landed(&account, file, &path.to_string_lossy(), 1, NOW).unwrap().unwrap();
        }
        let files = attachment_files(&store.db, "message.expires <= ?1", params![NOW + 1]).unwrap();
        assert_eq!(files.len(), 2);
        store.db.execute("DELETE FROM message WHERE expires <= ?1", params![NOW + 1]).unwrap();
        let paths = unname_files(&store.db, &files).unwrap();
        assert_eq!(paths, [dir.join("only").to_string_lossy().into_owned()]);
        // A path outside the cache is not the store's to delete.
        delete_cached(paths.clone(), &dir.join("elsewhere"));
        assert!(dir.join("only").exists());
        delete_cached(paths, &dir);
        assert!(!dir.join("only").exists() && dir.join("shared").exists());
        let on_disk = store.media_on_disk(Some(&account), 10).unwrap();
        assert_eq!(on_disk.iter().map(|file| file.id.as_str()).collect::<Vec<_>>(), ["shared"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_preview_without_a_stored_message_expires_on_its_own_timer() {
        let (mut store, key) = store();
        let line = PreviewLine {
            id: "41".into(), text: "temporary forum secret".into(), sender: "mara".into(),
            mine: false, sent: NOW, expires_at: Some(NOW + 10),
        };
        store.set_preview(&key, &line).unwrap();
        assert_eq!(store.until_expiry(NOW).unwrap(), Some(Duration::from_secs(10)));
        assert!(store.expire(NOW + 9).unwrap().is_empty());
        assert_eq!(store.expire(NOW + 10).unwrap(), [key.clone()]);
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.preview.as_str(), row.preview_from.as_str(), row.updated), ("", "", 0));
        assert_eq!(store.preview_id(&key).unwrap(), "");
        assert_eq!(store.until_expiry(NOW + 10).unwrap(), None);
    }

    #[test]
    fn replacing_a_timed_preview_clears_its_timer_and_rescheduling_the_same_line_is_a_change() {
        let (mut store, key) = store();
        let mut line = PreviewLine { id: "41".into(), text: "same words".into(), sent: NOW, ..PreviewLine::default() };
        assert!(store.set_preview(&key, &line).unwrap());
        line.expires_at = Some(NOW + 10);
        assert!(store.set_preview(&key, &line).unwrap(), "adding only a timer changes the stored preview");
        assert_eq!(store.until_expiry(NOW).unwrap(), Some(Duration::from_secs(10)));
        line.id = "42".into();
        line.text = "permanent replacement".into();
        line.sent += 1;
        line.expires_at = None;
        assert!(store.set_preview(&key, &line).unwrap());
        assert_eq!(store.until_expiry(NOW).unwrap(), None);
        assert!(store.expire(NOW + 10).unwrap().is_empty());
        assert_eq!(store.conversation(&key).unwrap().unwrap().preview, "permanent replacement");
    }

    #[test]
    fn preview_timers_are_scoped_to_their_conversation_and_overdue_timers_wake_at_once() {
        let (mut store, key) = store();
        let other = Key::new(&key.account(), "other");
        store.upsert_conversation(&key.account(), &ConversationRow::new("other", ConversationKind::Channel, "Other")).unwrap();
        let mut line = PreviewLine { id: "41".into(), text: "temporary".into(), sent: NOW, expires_at: Some(NOW + 10), ..PreviewLine::default() };
        store.set_preview(&key, &line).unwrap();
        line.text = "permanent in another conversation".into();
        line.expires_at = None;
        store.set_preview(&other, &line).unwrap();
        assert_eq!(store.until_expiry(NOW + 11).unwrap(), Some(Duration::ZERO));
        assert_eq!(store.expire(NOW + 11).unwrap(), [key]);
        assert_eq!(store.conversation(&other).unwrap().unwrap().preview, "permanent in another conversation");
    }

    #[test]
    fn an_edited_message_replaces_its_preview_timer_too() {
        let (mut store, key) = store();
        let mut message = said("41", "temporary", NOW);
        message.expires_at = Some(NOW + 10);
        store.ingest(&key, &message, false).unwrap();
        assert_eq!(store.newest_line(&key).unwrap().unwrap().expires_at, Some(NOW + 10));
        message.text = "permanent edit".into();
        message.expires_at = None;
        store.ingest(&key, &message, false).unwrap();
        assert_eq!(store.until_expiry(NOW).unwrap(), None);
        assert!(store.expire(NOW + 10).unwrap().is_empty());
        assert_eq!(store.conversation(&key).unwrap().unwrap().preview, "permanent edit");
    }

    #[test]
    fn an_edit_keeps_when_it_happened_and_what_it_said_before() {
        let (mut store, key) = store();
        let mut message = said("41", "first words", NOW);
        store.ingest(&key, &message, false).unwrap();
        message.text = "second words".into();
        message.edited = true;
        message.edited_at = Some(NOW + 5);
        store.ingest(&key, &message, false).unwrap();
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(page.messages[0].edited_at, Some(NOW + 5));
        assert_eq!(page.messages[0].prior_text.as_deref(), Some("first words"));

        // An update that repeats neither keeps both: a reaction must not drop the badge.
        message.edited = false;
        message.edited_at = None;
        store.ingest(&key, &message, false).unwrap();
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert!(page.messages[0].edited);
        assert_eq!(page.messages[0].edited_at, Some(NOW + 5));
        assert_eq!(page.messages[0].prior_text.as_deref(), Some("first words"));

        // A second edit makes the words it just replaced the prior text.
        message.text = "third words".into();
        message.edited = true;
        message.edited_at = Some(NOW + 10);
        store.ingest(&key, &message, false).unwrap();
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(page.messages[0].prior_text.as_deref(), Some("second words"));
        assert_eq!(page.messages[0].edited_at, Some(NOW + 10));
    }

    #[test]
    fn a_deleted_row_keeps_no_prior_text_and_a_kept_prior_is_capped() {
        let (mut store, key) = store();
        let mut message = said("42", "gone soon", NOW);
        store.ingest(&key, &message, false).unwrap();
        message.deleted = true;
        message.text = String::new();
        message.tombstone();
        store.ingest(&key, &message, false).unwrap();
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(page.messages[0].prior_text, None);

        // The page lists oldest first, so the kept edit sits before the deleted row.
        let mut long = said("43", "x".repeat(protocol::PRIOR_LIMIT + 100).as_str(), NOW - 1);
        store.ingest(&key, &long, false).unwrap();
        long.text = "short".into();
        long.edited = true;
        long.edited_at = Some(NOW + 1);
        store.ingest(&key, &long, false).unwrap();
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        let prior = page.messages[0].prior_text.as_deref().unwrap();
        assert_eq!(prior.chars().count(), protocol::PRIOR_LIMIT);
        assert!(prior.starts_with('x'));
    }

    #[test]
    fn a_shared_stamp_follows_the_sequence_and_a_page_does_too() {
        let (mut store, key) = store();
        let mut earlier_minute = said("z-earlier", "before", 90);
        earlier_minute.seq = 9;
        let mut first = said("ffffffff-ffff-ffff-ffff-ffffffffffff", "first", 100);
        first.seq = 1;
        let mut second = said("00000000-0000-0000-0000-000000000002", "second", 100);
        second.seq = 2;
        let mut third = said("00000000-0000-0000-0000-000000000001", "third", 100);
        third.seq = 3;
        // Arrival order is not the sequence, and the ids sort the other way.
        for message in [&third, &first, &earlier_minute, &second] {
            store.ingest(&key, message, false).unwrap();
        }
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(
            ids(&page),
            ["z-earlier", "ffffffff-ffff-ffff-ffff-ffffffffffff", "00000000-0000-0000-0000-000000000002", "00000000-0000-0000-0000-000000000001"]
        );
        let older = store.messages(&key, &Page::Before { id: third.id.clone() }, 2, NOW).unwrap().unwrap();
        assert_eq!(ids(&older), ["ffffffff-ffff-ffff-ffff-ffffffffffff", "00000000-0000-0000-0000-000000000002"]);

        let mut waiting = said("50", "on its way", 100);
        waiting.state = protocol::SendState::Pending;
        store.ingest(&key, &waiting, false).unwrap();
        let with_pending = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(with_pending.messages.last().map(|message| message.id.as_str()), Some("50"));

        let mut edited = first.clone();
        edited.seq = 0;
        edited.text = "first, edited".to_owned();
        store.ingest(&key, &edited, false).unwrap();
        let after = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(after.messages[1].text, "first, edited");
        assert_eq!(after.messages[1].seq, 1);
        assert_eq!(after.messages[1].id, first.id);
    }

    #[test]
    fn deleting_the_previewed_message_previews_the_one_before_it() {
        let (mut store, key) = store();
        let shown = |store: &Store| {
            let row = store.conversation(&key).unwrap().unwrap();
            (row.preview, row.preview_from, row.preview_mine, row.updated)
        };
        for (id, text, sent, mine) in [("1", "still here", NOW - 30, false), ("2", "mine too", NOW - 20, true), ("3", "a slip", NOW - 10, false)] {
            store.ingest(&key, &Message::plain(id, "mara", text, sent, mine), false).unwrap();
        }
        // One that is not on the row leaves it alone.
        assert!(store.delete_message(&key, "1").unwrap());
        assert_eq!(shown(&store), ("a slip".into(), "mara".into(), false, NOW - 10));
        assert!(store.delete_message(&key, "3").unwrap());
        assert_eq!(shown(&store), ("mine too".into(), "".into(), true, NOW - 20));
        // The last one leaves no words, and the chat stays where it was in the list.
        assert!(store.delete_message(&key, "2").unwrap());
        assert_eq!(shown(&store), ("".into(), "".into(), false, NOW - 20));
        assert_eq!(store.preview_id(&key).unwrap(), "");
        // The network's own word of its newest message fills the row, though it is older.
        let line = PreviewLine { id: "0".into(), text: "older".into(), sender: "mara".into(), mine: false, sent: NOW - 40, expires_at: None };
        assert!(store.set_preview(&key, &line).unwrap());
        assert_eq!(shown(&store).0, "older");
        // Its message was never fetched, and is deleted all the same.
        assert!(store.delete_message(&key, "0").unwrap());
        assert_eq!(shown(&store).0, "");
        assert!(!store.delete_message(&key, "0").unwrap());
    }

    #[test]
    fn a_message_that_leaves_a_tombstone_leaves_the_preview() {
        let (mut store, key) = store();
        store.ingest(&key, &said("1", "still here", NOW - 20), false).unwrap();
        store.ingest(&key, &said("2", "against the rules", NOW - 10), false).unwrap();
        assert!(store.delete_message_moderated(&key, "2").unwrap());
        assert!(store.message(&key, "2").unwrap().unwrap().deleted);
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.preview.as_str(), row.preview_from.as_str()), ("still here", "mara"));
    }

    #[test]
    fn expiring_the_preview_restores_a_surviving_message_then_clears_the_last_copy() {
        let (mut store, key) = store();
        let mut older = said("1", "still here", NOW - 20);
        older.expires_at = Some(NOW + 2);
        store.ingest(&key, &older, false).unwrap();
        let mut newest = Message::plain("2", "me", "temporary secret", NOW - 10, true);
        newest.expires_at = Some(NOW + 1);
        store.ingest(&key, &newest, false).unwrap();
        assert_eq!(store.conversation(&key).unwrap().unwrap().preview, "temporary secret");

        assert_eq!(store.expire(NOW + 1).unwrap(), [key.clone()]);
        assert!(store.message(&key, "2").unwrap().is_none());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.preview.as_str(), row.preview_from.as_str(), row.preview_mine, row.updated),
            ("still here", "mara", false, NOW - 20));
        assert_eq!(store.preview_id(&key).unwrap(), "1");

        assert_eq!(store.expire(NOW + 2).unwrap(), [key.clone()]);
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.preview.as_str(), row.preview_from.as_str(), row.preview_mine, row.updated),
            ("", "", false, 0));
        assert_eq!(store.preview_id(&key).unwrap(), "");
        assert!(store.expire(NOW + 3).unwrap().is_empty());
    }

    #[test]
    fn a_message_search_finds_the_words_said_newest_first_and_skips_what_never_went_or_went_hidden() {
        let (mut store, key) = store();
        let account = key.account();
        let hidden = Key::new(&account, "secret");
        store
            .upsert_conversation(&account, &ConversationRow {
                filing: Some(Filing { hidden: true, ..Filing::default() }),
                ..ConversationRow::new("secret", ConversationKind::Direct, "Hidden")
            })
            .unwrap();
        store.ingest(&key, &said("1", "hello world", 10), false).unwrap();
        store.ingest(&key, &said("2", "WORLD peace", 20), true).unwrap();
        let never = Message { state: SendState::Pending, ..said("3", "world in waiting", 30) };
        store.ingest(&key, &never, false).unwrap();
        store.ingest(&hidden, &said("4", "world of secrets", 40), true).unwrap();
        // A hidden row with no read marker comes back on the next live message, so this one is
        // hidden after its message arrived: what it hides behind keeps it hidden now.
        store.forget_conversation(&hidden).unwrap();
        let request = Key::new(&account, "stranger");
        store
            .upsert_conversation(&account, &ConversationRow {
                special: Special::Request,
                ..ConversationRow::new("stranger", ConversationKind::Direct, "Stranger")
            })
            .unwrap();
        store.ingest(&request, &said("5", "world of tickets", 50), true).unwrap();

        let hits = store.search_messages(None, None, None, "world", 10).unwrap();
        assert_eq!(hits.iter().map(|hit| hit.message_id.as_str()).collect::<Vec<_>>(), ["2", "1"]);
        assert_eq!((hits[0].sender.as_str(), hits[0].snippet.as_str()), ("mara", "WORLD peace"));
        assert!(!hits[0].outgoing && hits[0].title == "#general");
        assert_eq!(hits[0].conversation, key);

        // Named conversation and network narrow; a hidden conversation answers nothing at all.
        assert_eq!(store.search_messages(Some(&key), None, None, "world", 10).unwrap().len(), 2);
        assert!(store.search_messages(Some(&hidden), None, None, "world", 10).unwrap().is_empty());
        assert_eq!(store.search_messages(None, Some(Network::Slack), None, "world", 10).unwrap().len(), 0);
        assert_eq!(store.search_messages(None, Some(Network::Discord), None, "world", 10).unwrap().len(), 2);

        // Case goes for nothing, a longer cut carries the marker, and an empty query finds none.
        let cut = store.search_messages(None, None, None, "peace", 1).unwrap();
        assert_eq!(cut.len(), 1);
        assert!(store.search_messages(None, None, None, "  ", 10).unwrap().is_empty());

        // What the user typed means itself: a percent is not a wildcard.
        store.ingest(&key, &said("5", "we matched 50% there", 50), false).unwrap();
        assert_eq!(store.search_messages(None, None, None, "50%", 10).unwrap().len(), 1);
        assert_eq!(store.search_messages(None, None, None, "0%_t", 10).unwrap().len(), 0);

        // A match far into a long message is still the hit's window, marked on both ends.
        let long = format!("{} the needle turns up here {}", "filler ".repeat(60), "and the text goes on".repeat(20));
        store.ingest(&key, &said("6", &long, 60), false).unwrap();
        let far = store.search_messages(None, None, None, "needle", 1).unwrap();
        assert_eq!(far.len(), 1);
        assert!(far[0].snippet.starts_with("...") && far[0].snippet.ends_with("..."), "{}", far[0].snippet);
        assert!(far[0].snippet.contains("needle turns up"), "{}", far[0].snippet);
    }

    /// Search lists what it finds the way the timeline reads it: by time, then the server's
    /// sequence. Tiny's ids are UUIDs and its messages share a second, so a burst ordered by id
    /// came out at random.
    #[test]
    fn search_lists_uuid_messages_of_one_second_in_the_order_they_were_sent() {
        let (mut store, key) = store();
        let burst = [
            ("ffffffff-ffff-4fff-8fff-ffffffffffff", 1, "lunch one"),
            ("00000000-0000-4000-8000-000000000000", 2, "lunch two"),
            ("77777777-7777-4777-8777-777777777777", 3, "lunch three"),
        ];
        for (id, seq, text) in burst {
            let mut message = said(id, text, NOW);
            message.seq = seq;
            store.ingest(&key, &message, false).unwrap();
        }
        let hits = store.search_messages(Some(&key), None, None, "lunch", 10).unwrap();
        assert_eq!(hit_ids(&hits), [burst[2].0, burst[1].0, burst[0].0], "newest first, as the timeline shows the burst");
        let account = key.account();
        let hits = store
            .search_account_filtered(&account, Some(key.id.as_str()), None, "lunch", &protocol::SearchFilters::default(), 10)
            .unwrap();
        assert_eq!(hit_ids(&hits), [burst[2].0, burst[1].0, burst[0].0], "the account's own search reads the same order");
    }

    #[test]
    fn home_search_scopes_before_limiting_results() {
        let (mut store, key) = store();
        let account = key.account();
        let mut channel = ConversationRow::new("guilded", ConversationKind::Channel, "guild");
        channel.space = Some("guild".to_owned());
        store.upsert_conversation(&account, &channel).unwrap();
        store.upsert_conversation(&account, &ConversationRow::new("private", ConversationKind::Direct, "dm")).unwrap();
        store.ingest(&Key::new(&account, "guilded"), &said("2", "needle", 20), false).unwrap();
        store.ingest(&Key::new(&account, "private"), &said("1", "needle", 10), false).unwrap();
        let hits = store.search_scoped(None, None, None, Some(&account), "needle", 1).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].conversation.id, "private");
    }

    #[test]
    fn a_message_search_narrows_to_one_space() {
        let (mut store, key) = store();
        let account = key.account();
        for (id, title, space) in [("guilded", "#in the space", Some("guild")), ("loose", "#no space", None)] {
            let mut row = ConversationRow::new(id, ConversationKind::Channel, title);
            row.space = space.map(|space| space.to_owned());
            store.upsert_conversation(&account, &row).unwrap();
        }
        store.ingest(&Key::new(&account, "guilded"), &said("1", "world of the guild", 10), false).unwrap();
        store.ingest(&Key::new(&account, "loose"), &said("2", "world outside", 20), false).unwrap();

        store
            .replace_spaces(&account, &[SpaceRow { id: "guild".into(), name: "Moss & Lichen".into(), icon: None, position: 0 }])
            .unwrap();
        let space = Key::new(&account, "guild");
        let hits = store.search_messages(None, None, Some(&space), "world", 10).unwrap();
        assert_eq!(hits.iter().map(|hit| hit.message_id.as_str()).collect::<Vec<_>>(), ["1"]);
        assert_eq!(hits[0].title, "#in the space");
        assert_eq!(hits[0].space_title, "Moss & Lichen");
        // The same space id on another network or account holds other rows: nothing answers.
        let elsewhere = Key::new(&AccountKey { network: Network::Slack, account: "me".into() }, "guild");
        assert!(store.search_messages(None, None, Some(&elsewhere), "world", 10).unwrap().is_empty());
        // With no space named, the cache answers as a whole.
        assert_eq!(store.search_messages(None, None, None, "world", 10).unwrap().len(), 2);
    }

    #[test]
    fn pages_preserve_subsecond_order_with_random_message_ids() {
        let (mut store, key) = store();
        for (id, millis) in [("z-first", 100), ("a-middle", 500), ("b-last", 900)] {
            let mut value = serde_json::to_value(said(id, id, 20)).unwrap();
            value["sent_subsec_millis"] = serde_json::json!(millis);
            store.ingest(&key, &serde_json::from_value(value).unwrap(), false).unwrap();
        }
        let newest = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&newest), ["z-first", "a-middle", "b-last"]);
        let before = store.messages(&key, &Page::Before { id: "a-middle".into() }, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&before), ["z-first"]);
        let after = store.messages(&key, &Page::After { id: "a-middle".into() }, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&after), ["b-last"]);
    }

    #[test]
    fn merged_order_pages_prefer_precise_time_then_sequence() {
        let (mut store, key) = store();
        let mut messages = Vec::new();
        for (id, millis, seq) in [
            ("ffffffff-ffff-4fff-8fff-ffffffffffff", 100, 30),
            ("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee", 500, 20),
            ("dddddddd-dddd-4ddd-8ddd-dddddddddddd", 500, 21),
            ("00000000-0000-4000-8000-000000000001", 900, 1),
        ] {
            let mut message = said(id, id, 20);
            message.sent_subsec_millis = millis;
            message.seq = seq;
            message.previews.push(protocol::Preview {
                url: format!("https://example.com/{id}"),
                site: String::new(), title: id.into(), description: String::new(), image: None, duration: 0, opens_in_browser: false,
            });
            messages.push(message);
        }
        // Sender time, post sequence, UUID text and arrival order all differ.
        for index in [3, 1, 0, 2] {
            store.ingest(&key, &messages[index], false).unwrap();
        }
        let expected: Vec<_> = messages.iter().map(|message| message.id.as_str()).collect();
        let newest = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&newest), expected);
        let mut ranked = newest.messages.clone();
        ranked.sort_by_key(Message::rank);
        assert_eq!(ranked, newest.messages, "the shell and SQL use one order");
        let before = store.messages(&key, &Page::Before { id: messages[2].id.clone() }, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&before), expected[..2]);
        let after = store.messages(&key, &Page::After { id: messages[1].id.clone() }, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&after), expected[2..]);
        let around = store.messages(&key, &Page::Around { id: messages[1].id.clone() }, 2, NOW).unwrap().unwrap();
        assert_eq!(ids(&around), expected[..3]);
        let (shared, more) = store.shared(&key, SharedKind::Links, Some(&messages[2].id), 10).unwrap().unwrap();
        assert!(!more);
        assert_eq!(shared.iter().map(|item| item.message_id.as_str()).collect::<Vec<_>>(), [expected[1], expected[0]]);

        let mut edited = messages[0].clone();
        edited.seq = 0;
        edited.text = "edited older message".into();
        store.ingest(&key, &edited, false).unwrap();
        let after_edit = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&after_edit), expected);
        assert_eq!((after_edit.messages[0].sent_subsec_millis, after_edit.messages[0].seq), (100, 30));
        assert_eq!(store.preview_id(&key).unwrap(), messages[3].id);
    }

    #[test]
    fn merged_order_preview_follows_private_time_despite_sequence_and_arrival() {
        for newest_arrives_first in [true, false] {
            let (mut store, key) = store();
            let mut earlier = said("ffffffff-ffff-4fff-8fff-ffffffffffff", "earlier", 20);
            earlier.sent_subsec_millis = 100;
            earlier.seq = 9;
            let mut later = said("00000000-0000-4000-8000-000000000001", "later", 20);
            later.sent_subsec_millis = 900;
            later.seq = 1;
            let arrivals = if newest_arrives_first { [&later, &earlier] } else { [&earlier, &later] };
            for message in arrivals {
                store.ingest(&key, message, false).unwrap();
            }
            assert_eq!(store.preview_id(&key).unwrap(), later.id);
            assert_eq!(store.conversation(&key).unwrap().unwrap().preview, "later");
        }
    }

    #[test]
    fn merged_order_read_cursor_uses_private_time_and_equal_time_sequence() {
        for (earlier_millis, later_millis, earlier_seq, later_seq) in [(100, 900, 9, 1), (0, 0, 1, 2)] {
            let (mut store, key) = store();
            let mut earlier = said("ffffffff-ffff-4fff-8fff-ffffffffffff", "earlier", 20);
            earlier.sent_subsec_millis = earlier_millis;
            earlier.seq = earlier_seq;
            let mut later = said("00000000-0000-4000-8000-000000000001", "later", 20);
            later.sent_subsec_millis = later_millis;
            later.seq = later_seq;
            store.ingest(&key, &earlier, true).unwrap();
            assert!(store.mark_read(&key, &earlier.id).unwrap());
            store.ingest(&key, &later, true).unwrap();
            let marks = store.unread_marks(Some(Network::Discord), None, None).unwrap();
            assert!(marks.iter().any(|(found, marker, _)| found == &key && marker == &later.id));
            store.set_counts(&key, 0, 0, None, 20).unwrap();
            assert_eq!(store.conversation(&key).unwrap().unwrap().unread, 1);
            assert!(store.mark_read(&key, &later.id).unwrap());
            let row = store.conversation(&key).unwrap().unwrap();
            assert_eq!((row.unread, row.last_read.as_deref()), (0, Some(later.id.as_str())));
            store.set_counts(&key, 4, 0, Some(&earlier.id), 20).unwrap();
            let row = store.conversation(&key).unwrap().unwrap();
            assert_eq!((row.unread, row.last_read.as_deref()), (0, Some(later.id.as_str())));
        }
    }

    #[test]
    fn pages_walk_a_conversation_both_ways_and_say_when_there_is_more() {
        let (mut store, key) = store();
        // Ids of two lengths in one second: they must still read in numeric order.
        for (id, sent) in [("8", 10), ("9", 20), ("10", 20), ("11", 20), ("12", 30)] {
            store.ingest(&key, &said(id, id, sent), false).unwrap();
        }
        let page = |store: &mut Store, page: Page, limit| store.messages(&key, &page, limit, NOW).unwrap().unwrap();

        let newest = page(&mut store, Page::Newest, 2);
        assert_eq!((ids(&newest), newest.older, newest.newer), (vec!["11", "12"], true, false));

        let before = page(&mut store, Page::Before { id: "11".into() }, 2);
        assert_eq!((ids(&before), before.older, before.newer), (vec!["9", "10"], true, true));
        let first = page(&mut store, Page::Before { id: "9".into() }, 2);
        assert_eq!((ids(&first), first.older), (vec!["8"], false));

        let after = page(&mut store, Page::After { id: "9".into() }, 5);
        assert_eq!((ids(&after), after.older, after.newer), (vec!["10", "11", "12"], true, false));

        let around = page(&mut store, Page::Around { id: "10".into() }, 2);
        assert_eq!((ids(&around), around.older, around.newer), (vec!["9", "10", "11"], true, true));

        let missing = Key { id: "nowhere".into(), ..key.clone() };
        assert!(store.messages(&missing, &Page::Newest, 2, NOW).unwrap().is_none());
    }

    #[test]
    fn an_unfollowed_thread_does_not_leave_a_rail_dot() {
        let (mut store, _) = store();
        let account = AccountKey { network: Network::Mattermost, account: "mm".into() };
        store.set_account(&account, "Mattermost", "me").unwrap();
        let thread = Key::new(&account, "general:root");
        let mut row = ConversationRow::new("general:root", ConversationKind::Thread, "Thread in #general");
        row.parent = Some("general".into());
        row.root = Some("root".into());
        store.upsert_conversation(&account, &row).unwrap();
        store.ingest(&thread, &said("reply", "hello", NOW), true).unwrap();
        let rail = &store.accounts().unwrap()[0];
        assert_eq!((rail.attention, rail.unread), (0, false), "an unfollowed thread raises no dot");

        // A followed thread, and a plain unread channel, still do.
        store.set_filing(&thread, &Filing { followed: true, ..Filing::default() }).unwrap();
        let rail = &store.accounts().unwrap()[0];
        assert_eq!((rail.attention, rail.unread), (0, true), "a followed thread does");
        store.set_filing(&thread, &Filing::default()).unwrap();
        let channel = Key::new(&account, "general");
        let mut row = ConversationRow::new("general", ConversationKind::Channel, "#general");
        row.listed = true;
        store.upsert_conversation(&account, &row).unwrap();
        store.ingest(&channel, &said("chan", "hello", NOW), true).unwrap();
        let rail = &store.accounts().unwrap()[0];
        assert_eq!((rail.attention, rail.unread), (0, true), "a plain unread channel does");
        store.mark_read(&channel, "chan").unwrap();
        let rail = &store.accounts().unwrap()[0];
        assert_eq!((rail.attention, rail.unread), (0, false), "reading it clears the dot");
    }

    #[test]
    fn attaching_a_space_places_its_child_threads_in_its_tree() {
        let (mut store, _) = store();
        let account = AccountKey { network: Network::Mattermost, account: "mm".into() };
        store.replace_spaces(&account, &[SpaceRow { id: "server".into(), name: "Mattermost".into(), icon: None, position: 0 }]).unwrap();
        let mut channel = ConversationRow::new("general", ConversationKind::Channel, "General");
        channel.space = Some("server".into());
        store.upsert_conversation(&account, &channel).unwrap();
        let mut thread = ConversationRow::new("general:root", ConversationKind::Thread, "Thread in General");
        thread.parent = Some("general".into());
        thread.root = Some("root".into());
        store.upsert_conversation(&account, &thread).unwrap();
        let space = Key::new(&account, "server");
        assert_eq!(store.attach_threads(&space).unwrap(), 1);
        let tree = store.tree(&space, 0, 20).unwrap().unwrap();
        assert!(tree.conversations.iter().any(|row| row.key.id == "general:root"), "the thread is in the tree");
        assert_eq!(store.attach_threads(&space).unwrap(), 0, "a second pass changes nothing");
    }

    #[test]
    fn live_messages_count_and_mentions_count_apart_and_reading_clears_both() {
        let (mut store, key) = store();
        let mut mention = said("2", "@you look", 20);
        mention.mentions_me = true;
        store.ingest(&key, &said("1", "hello", 10), true).unwrap();
        store.ingest(&key, &mention, true).unwrap();
        // History does not count, and neither does hearing the same message twice.
        store.ingest(&key, &said("0", "earlier", 5), false).unwrap();
        assert_eq!(store.ingest(&key, &mention, true).unwrap(), Stored::Same);

        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.mentions, row.preview.as_str()), (2, 1, "@you look"));
        assert_eq!(row.badge(), Badge::Count(1));
        assert_eq!(store.accounts().unwrap(), []);

        store.set_account(&key.account(), "me", "42").unwrap();
        let account = &store.accounts().unwrap()[0];
        assert_eq!((account.attention, account.unread), (1, false));

        assert!(store.mark_read(&key, "2").unwrap());
        assert!(!store.mark_read(&key, "2").unwrap(), "reading twice is not a change");
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.mentions, row.last_read.as_deref()), (0, 0, Some("2")));
    }

    /// History of a reply we already sent must not pretend we just read the chat: Slack's thread
    /// unread and Tiny's list still own that. A live send still clears.
    #[test]
    fn history_of_our_own_messages_does_not_clear_unread() {
        let (mut store, key) = store();
        store.ingest(&key, &said("1", "hello", 10), true).unwrap();
        assert_eq!(store.conversation(&key).unwrap().unwrap().unread, 1);

        let mut mine = said("2", "mine", 20);
        mine.outgoing = true;
        store.ingest(&key, &mine, false).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!(row.unread, 1, "loading our past reply is not reading");
        assert_eq!(row.last_read.as_deref(), None);
        assert_eq!(row.preview.as_str(), "mine");

        let mut pending = said("3", "sending now", 30);
        pending.outgoing = true;
        pending.state = SendState::Pending;
        store.ingest(&key, &pending, false).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!(row.unread, 0, "a pending send still reads the chat");
        assert_eq!(row.last_read.as_deref(), None, "the marker waits for the network's id");

        let mut echoed = said("3", "sending now", 30);
        echoed.outgoing = true;
        echoed.client_id = Some("3".into());
        echoed.id = "99".into();
        store.ingest(&key, &echoed, true).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (0, Some("99")));
    }

    #[test]
    fn tree_state_publishes_each_changed_row_once_and_preserves_a_local_read() {
        let (mut store, key) = store();
        let account = key.account();
        let voice = Key::new(&account, "lounge");
        store.upsert_conversation(&account, &ConversationRow::new("lounge", ConversationKind::Voice, "Lounge")).unwrap();
        let counts = [ChannelCounts {
            id: key.id.clone(),
            unread: 1,
            mentions: 1,
            last_read: Some("41".into()),
            updated: 12,
            newest: Some("42".into()),
        }];
        let mutes = [("general", true), ("lounge", true)];
        let changed = store.set_tree_state(&account, &counts, &mutes).unwrap();
        assert_eq!(changed, [key.clone(), voice.clone()]);
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.mentions, row.muted), (1, 1, true));
        assert_eq!(store.preview_id(&key).unwrap(), "42");
        assert!(store.conversation(&voice).unwrap().unwrap().muted);
        assert!(store.set_tree_state(&account, &counts, &mutes).unwrap().is_empty());

        store.mark_read(&key, "42").unwrap();
        assert!(store.set_tree_state(&account, &counts, &[]).unwrap().is_empty());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.mentions, row.last_read.as_deref()), (0, 0, Some("42")));
    }

    #[test]
    fn tree_state_rolls_back_the_read_and_preview_if_the_mute_fails() {
        let (mut store, key) = store();
        store.db.execute_batch(
            "CREATE TRIGGER fail_mute BEFORE UPDATE OF muted ON conversation
             BEGIN SELECT RAISE(ABORT, 'failed mute'); END;",
        ).unwrap();
        let counts = [ChannelCounts {
            id: key.id.clone(),
            unread: 1,
            mentions: 0,
            last_read: Some("41".into()),
            updated: 12,
            newest: Some("42".into()),
        }];
        assert!(store.set_tree_state(&key.account(), &counts, &[("general", true)]).is_err());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read, row.muted), (0, None, false));
        assert_eq!(store.preview_id(&key).unwrap(), "");
    }

    #[test]
    fn read_markers_follow_the_conversation_and_account_across_cached_queries() {
        let (mut store, key) = store();
        let mut other = key.clone();
        other.account = "other".into();
        assert_eq!(store.read_up_to(&key).unwrap(), None);
        assert_eq!(store.read_up_to(&other).unwrap(), None);
        store.set_counts(&key, 1, 0, Some("42"), 10).unwrap();
        assert_eq!(store.read_up_to(&key).unwrap().as_deref(), Some("42"));
        assert_eq!(store.read_up_to(&other).unwrap(), None);
        store.set_counts(&key, 0, 0, Some("45"), 12).unwrap();
        assert_eq!(store.read_up_to(&key).unwrap(), store.conversation(&key).unwrap().unwrap().last_read);
        assert_eq!(store.read_up_to(&key).unwrap().as_deref(), Some("45"));
    }

    /// Tiny OpenSpace refresh (and any late network count) must not put the badge back after
    /// this install already marked the chat read further than the network still reports.
    #[test]
    fn a_stale_network_count_does_not_undo_a_local_read() {
        let (mut store, key) = store();
        store.ingest(&key, &said("1", "hello", 10), true).unwrap();
        store.ingest(&key, &said("2", "there", 20), true).unwrap();
        assert!(store.mark_read(&key, "2").unwrap());
        assert_eq!(store.conversation(&key).unwrap().unwrap().unread, 0);

        // Channel-style list: unread only, no last_read, same updated — the Tiny refresh path.
        assert!(!store.set_counts(&key, 2, 0, None, 20).unwrap());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (0, Some("2")));

        // Newer activity with no cursor still raises the badge (Discord's unread push).
        assert!(store.set_counts(&key, 1, 0, None, 30).unwrap());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (1, Some("2")));
        assert!(store.mark_read(&key, "2").unwrap());

        // Direct-style list: an older cursor and a badge must not rewind what we already read.
        assert!(!store.set_counts(&key, 1, 0, Some("1"), 20).unwrap());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (0, Some("2")));

        // A network that read further than we did is still the truth.
        store.ingest(&key, &said("3", "later", 30), true).unwrap();
        assert!(store.set_counts(&key, 0, 0, Some("3"), 30).unwrap());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (0, Some("3")));
    }

    /// Opening a Tiny server refetches every channel. That list has an unread count and no
    /// cursor. A fetch that started before a live message, or that repeats the message we
    /// already counted, must not wipe the badge.
    #[test]
    fn a_channel_list_without_a_cursor_does_not_clear_a_live_unread() {
        let (mut store, key) = store();
        let later = "00000000-0000-4000-8000-000000000001";
        store.ingest(&key, &said(later, "hello", 20), true).unwrap();
        assert_eq!(store.conversation(&key).unwrap().unwrap().unread, 1);

        store.set_counts(&key, 0, 0, None, 10).unwrap();
        assert_eq!(store.conversation(&key).unwrap().unwrap().unread, 1, "an older list is not a read");
        store.set_counts(&key, 0, 0, None, 20).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!(row.unread, 1, "a list that has not moved past the live message must not clear it");
        assert_eq!(row.last_read.as_deref(), None);
    }

    /// Tiny message ids are UUIDs. Lexicographic order is not time order, so a newer message
    /// can sort behind the cursor this install already stored. A channel refresh still has no
    /// cursor and must not treat that as caught up.
    #[test]
    fn a_newer_tiny_message_that_sorts_behind_the_cursor_stays_unread() {
        let (mut store, key) = store();
        let earlier = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        let later = "00000000-0000-4000-8000-000000000001";
        assert!(earlier > later, "the fixture is the UUID case: the newer id sorts first");

        store.ingest(&key, &said(earlier, "old", 10), true).unwrap();
        assert!(store.mark_read(&key, earlier).unwrap());
        store.ingest(&key, &said(later, "new", 20), true).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (1, Some(earlier)));
        assert_eq!(store.preview_id(&key).unwrap(), later);
        let marks = store.unread_marks(Some(Network::Discord), None, None).unwrap();
        assert!(
            marks.iter().any(|(found, marker, request)| found == &key && marker == later && !request),
            "the ack is the newer message, not the uuid that sorts first"
        );

        store.set_counts(&key, 0, 0, None, 20).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!(row.unread, 1, "caught up is not 'the preview uuid sorts first'");
        assert_eq!(row.last_read.as_deref(), Some(earlier));

        assert!(store.mark_read(&key, later).unwrap());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (0, Some(later)));
        assert!(!store.set_counts(&key, 4, 0, None, 20).unwrap(), "a stale count must not bring the badge back");
        assert_eq!(store.conversation(&key).unwrap().unwrap().unread, 0);
    }

    #[test]
    fn a_read_does_not_rewind_and_forgetting_a_direct_hides_it_until_a_newer_message() {
        let (mut store, key) = store();
        let account = key.account();
        let dm = Key::new(&account, "dm");
        store.upsert_conversation(&account, &ConversationRow::new("dm", ConversationKind::Direct, "Mara")).unwrap();
        store.ingest(&dm, &said("10", "hello", 10), true).unwrap();
        assert!(store.note_newest(&dm, "20").unwrap());
        assert!(!store.note_newest(&dm, "5").unwrap(), "an older id does not replace the newest");
        assert!(store.mark_read(&dm, "").unwrap(), "an empty id catches up to the newest known");
        let row = store.conversation(&dm).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (0, Some("20")));
        assert!(!store.mark_read(&dm, "10").unwrap(), "an older marker does not rewind a caught-up chat");
        assert_eq!(store.conversation(&dm).unwrap().unwrap().last_read.as_deref(), Some("20"));

        // A newer live message is unread again; a stale network count must not invent that.
        store.ingest(&dm, &said("30", "again", 30), true).unwrap();
        let marks = store.unread_marks(Some(Network::Discord), None, None).unwrap();
        assert!(marks.iter().any(|(found, marker, request)| found == &dm && marker == "30" && !request));
        assert!(store.forget_conversation(&dm).unwrap());
        let row = store.conversation(&dm).unwrap().unwrap();
        assert!(row.hidden);
        assert_eq!((row.unread, row.preview.as_str(), row.last_read.as_deref()), (0, "", Some("30")));
        assert!(store.messages(&dm, &Page::Newest, 10, NOW).unwrap().unwrap().messages.is_empty());
        // A message that is not newer leaves it hidden, as a history fill of what was deleted would.
        store.ingest(&dm, &said("20", "hello", 20), false).unwrap();
        assert!(store.conversation(&dm).unwrap().unwrap().hidden);
        store.ingest(&dm, &said("40", "again", 40), true).unwrap();
        let row = store.conversation(&dm).unwrap().unwrap();
        assert!(!row.hidden);
        assert_eq!(row.unread, 1);
        let _ = key;
    }

    #[test]
    fn a_forgotten_direct_with_uuid_ids_comes_back_and_its_read_tick_follows_the_last_receipt() {
        let (mut store, key) = store();
        let account = key.account();
        let dm = Key::new(&account, "dm");
        store.upsert_conversation(&account, &ConversationRow::new("dm", ConversationKind::Direct, "Mara")).unwrap();
        let (high, low) = ("ffffffff-ffff-4fff-8fff-ffffffffffff", "00000000-0000-4000-8000-000000000000");
        store.ingest(&dm, &said(high, "hello", 10), true).unwrap();
        assert!(store.mark_read(&dm, "").unwrap());
        assert!(store.forget_conversation(&dm).unwrap());
        assert!(store.conversation(&dm).unwrap().unwrap().hidden);
        // The later message has the smaller id.
        let later = said(low, "are you there?", 20);
        store.ingest(&dm, &later, true).unwrap();
        assert!(!store.conversation(&dm).unwrap().unwrap().hidden);
        assert!(announced(&store, &dm, &later), "back in the Inbox, the message that brought it notifies");

        assert!(store.set_seen(&dm, high).unwrap());
        assert!(store.set_seen(&dm, low).unwrap(), "the newer receipt names the smaller id");
        assert!(!store.set_seen(&dm, low).unwrap());
    }

    /// Tiny message ids are UUIDs, so their text says nothing about which message is later. The
    /// other side reads the later of two of my messages, and then a list fetched before that
    /// read says they read only up to the earlier one. The mark must not go back with it.
    #[test]
    fn a_receipt_for_an_earlier_uuid_message_does_not_take_the_mark_back() {
        let (mut store, key) = store();
        let (early, late) = ("ffffffff-ffff-4fff-8fff-ffffffffffff", "00000000-0000-4000-8000-000000000000");
        assert!(early > late, "the fixture is the UUID case: the later message has the smaller id");
        let mine = |id: &str, text: &str, sent: i64| Message::plain(id, "me", text, sent, true);
        store.ingest(&key, &mine(early, "first", NOW), false).unwrap();
        store.ingest(&key, &mine(late, "second", NOW + 10), false).unwrap();
        let receipt = |store: &Store| store.conversation(&key).unwrap().unwrap().receipt();
        assert_eq!(receipt(&store), Some(Receipt::Sent));

        assert!(store.set_delivered(&key, late).unwrap());
        assert_eq!(receipt(&store), Some(Receipt::Delivered));
        let stale = store.set_delivered(&key, early).unwrap();
        assert_eq!(receipt(&store), Some(Receipt::Delivered), "a delivered receipt for the earlier message took the mark back");
        assert!(!stale, "the store holds both messages, and places the earlier one first");

        assert!(store.set_seen(&key, late).unwrap());
        assert_eq!(receipt(&store), Some(Receipt::Read));
        let stale = store.set_seen(&key, early).unwrap();
        assert_eq!(receipt(&store), Some(Receipt::Read), "a read receipt for the earlier message took Seen away");
        assert!(!stale, "the store holds both messages, and places the earlier one first");
    }

    /// The row previews the first of two of my messages sent in one second: the second came
    /// without a sequence, so it did not take the preview, and the timeline shows it after the
    /// first. A receipt for that second one is a receipt for my newest message.
    #[test]
    fn a_receipt_for_a_uuid_message_after_the_previewed_one_still_shows_the_mark() {
        let (mut store, key) = store();
        let (first, second) = ("ffffffff-ffff-4fff-8fff-ffffffffffff", "00000000-0000-4000-8000-000000000000");
        let mut one = Message::plain(first, "me", "one", NOW, true);
        one.seq = 1;
        let two = Message::plain(second, "me", "two", NOW, true);
        store.ingest(&key, &one, false).unwrap();
        store.ingest(&key, &two, false).unwrap();
        assert_eq!(store.preview_id(&key).unwrap(), first, "the fixture: the row still previews the first");
        assert_eq!(store.newest(&key).unwrap().as_deref(), Some(second), "and the timeline ends with the second");

        assert!(store.set_delivered(&key, second).unwrap());
        assert!(store.conversation(&key).unwrap().unwrap().delivered, "my newest message reached the other side, whichever one the row previews");
        assert!(store.set_seen(&key, second).unwrap());
        assert!(store.conversation(&key).unwrap().unwrap().seen, "and they read it");
    }

    /// A chat forgotten before anything marked where it was read keeps no marker, so the next
    /// live message has nothing to be newer than. On a network whose ids carry their order the
    /// empty marker, compared as text, kept the chat hidden for good: no Inbox row, and the
    /// message was never announced.
    #[test]
    fn a_forgotten_direct_without_a_marker_comes_back_on_the_next_live_message() {
        let (mut store, key) = store();
        let account = key.account();
        let dm = Key::new(&account, "dm");
        store.upsert_conversation(&account, &ConversationRow::new("dm", ConversationKind::Direct, "Mara")).unwrap();
        // The network listed the chat with nothing previewed and nothing read.
        store.set_counts(&dm, 0, 0, None, NOW).unwrap();
        assert!(store.forget_conversation(&dm).unwrap());
        let row = store.conversation(&dm).unwrap().unwrap();
        assert!(row.hidden && row.last_read.is_none(), "forgotten with no marker");

        let live = said("20", "are you there?", NOW + 10);
        store.ingest(&dm, &live, true).unwrap();
        let row = store.conversation(&dm).unwrap().unwrap();
        assert!(!row.hidden, "the next live message brings the chat back");
        assert_eq!(row.unread, 1);
        assert!(announced(&store, &dm, &live), "back in the Inbox, the message notifies like any other direct message");
    }

    /// Tiny message ids are UUIDs, so their text is no clock. "Mark unread from here" on the
    /// middle of three messages counts it and the newer one, and puts the marker on the oldest:
    /// the order the window lists them in. By text the middle one has the smallest id, which
    /// left nothing before it and put all three after it.
    #[test]
    fn a_read_taken_back_restores_the_marker_and_the_count_when_little_is_stored() {
        let (mut store, key) = store();
        // Nine wait after "40", and only the newest two are stored.
        for id in ["48", "49"] {
            store.ingest(&key, &said(id, "said", 10), false).unwrap();
        }
        store.set_counts(&key, 9, 1, Some("40"), 10).unwrap();
        let before = store.conversation(&key).unwrap().unwrap();
        assert_eq!((before.unread, before.mentions, before.last_read.as_deref()), (9, 1, Some("40")));
        assert!(store.mark_read(&key, "").unwrap());
        // One more comes between the two.
        store.ingest(&key, &said("50", "late", 20), true).unwrap();

        let told = store.restore_unread(&key, "40", 9, 1).unwrap();
        assert_eq!(told, Some(("40".to_owned(), 1)));
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.mentions, row.last_read.as_deref()), (10, 1, Some("40")));
    }

    #[test]
    fn unread_messages_without_a_cached_marker_are_the_newest_unread_and_nothing_older() {
        let (mut store, key) = store();
        for (at, (id, outgoing)) in [("a", false), ("b", false), ("c", true), ("d", false), ("e", false)].into_iter().enumerate() {
            store.ingest(&key, &Message { outgoing, ..said(id, "said", 10 + at as i64) }, false).unwrap();
        }
        let ids = |last_read: &str, unread: u32| -> Vec<String> {
            store.unread_messages(&key, last_read, unread, 50, 100).unwrap().into_iter().map(|m| m.id).collect()
        };
        assert_eq!(ids("d", 1), ["e"]);
        assert_eq!(ids("long-gone", 2), ["d", "e"]);
        assert_eq!(ids("", 1), ["e"]);
        assert_eq!(ids("", 9), ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn marking_unread_from_a_uuid_message_goes_by_time_not_by_the_ids_text() {
        let (mut store, key) = store();
        let first = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        let middle = "00000000-0000-4000-8000-000000000000";
        let last = "55555555-5555-4555-8555-555555555555";
        store.ingest(&key, &said(first, "one", 10), true).unwrap();
        store.ingest(&key, &said(middle, "two", 20), true).unwrap();
        store.ingest(&key, &said(last, "three", 30), true).unwrap();
        assert!(store.mark_read(&key, "").unwrap(), "read up to the newest message");

        let (marker, mentions) = store.mark_unread(&key, middle).unwrap().expect("the conversation is there");
        assert_eq!((marker.as_str(), mentions), (first, 0), "the marker is the message shown above the one marked");
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (2, Some(first)), "the marked message and the newer one are unread");

        // From the newest message, as the sidebar's "Mark unread" asks: one unread, and the
        // marker on the message shown above it.
        let (marker, _) = store.mark_unread(&key, "").unwrap().unwrap();
        assert_eq!(marker, middle);
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (1, Some(middle)));
    }

    /// Tiny stamps a plaintext message to the second and an encrypted one to the minute, and
    /// numbers each post. Inside one stamp that sequence is the order the window shows.
    #[test]
    fn marking_unread_inside_one_stamp_goes_by_the_post_sequence() {
        let (mut store, key) = store();
        let post = |id: &str, text: &str, seq: i64| Message { seq, ..said(id, text, NOW) };
        let first = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        let middle = "00000000-0000-4000-8000-000000000000";
        let last = "55555555-5555-4555-8555-555555555555";
        store.ingest(&key, &post(first, "one", 1), true).unwrap();
        store.ingest(&key, &post(middle, "two", 2), true).unwrap();
        store.ingest(&key, &post(last, "three", 3), true).unwrap();
        assert!(store.mark_read(&key, "").unwrap(), "read up to the newest message");

        let (marker, mentions) = store.mark_unread(&key, middle).unwrap().expect("the conversation is there");
        assert_eq!((marker.as_str(), mentions), (first, 0), "the marker is the first post of the stamp");
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (2, Some(first)), "the marked post and the one after it are unread");
    }

    /// A marker that names a message the store has not got has no place among the stored ones.
    /// Its id is still compared as text, which is the order of an id that carries its own.
    #[test]
    fn a_marker_for_a_message_the_store_has_not_got_still_compares_ids_as_text() {
        let (mut store, key) = store();
        store.ingest(&key, &said("8", "one", 10), true).unwrap();
        store.ingest(&key, &said("9", "two", 20), true).unwrap();
        assert!(store.mark_read(&key, "").unwrap());

        let (marker, mentions) = store.mark_unread(&key, "10").unwrap().unwrap();
        let unread = store.conversation(&key).unwrap().unwrap().unread;
        assert_eq!((marker.as_str(), mentions, unread), ("9", 0, 1), "the newest stored message is before it, and the badge turns on for the one not stored");

        assert!(store.apply_manual_ack(&key, "5", None).unwrap(), "another device read up to a message that is not stored");
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.mentions, row.last_read.as_deref()), (2, 0, Some("5")), "both stored messages are after it");
    }

    #[test]
    fn unread_marks_of_one_space_do_not_name_another_spaces_rows() {
        let (mut store, key) = store();
        let account = key.account();
        let mut channel = ConversationRow::new("announcements", ConversationKind::Channel, "#announcements");
        channel.space = Some("4000".into());
        store.upsert_conversation(&account, &channel).unwrap();
        let in_space = Key::new(&account, "announcements");
        store.ingest(&in_space, &said("8", "hello", 10), true).unwrap();
        store.ingest(&key, &said("9", "dm hello", 20), true).unwrap();

        let space = Key::new(&account, "4000");
        let marks = store.unread_marks(None, Some(&space), None).unwrap();
        assert_eq!(marks.len(), 1, "only the space's conversations are named");
        assert_eq!(marks[0].0, in_space);
        // Without a space everything with a badge is named, as before.
        let all = store.unread_marks(None, None, None).unwrap();
        assert!(all.iter().any(|(found, _, _)| found == &in_space));
        assert!(all.iter().any(|(found, _, _)| found == &key));
        let discord = store.unread_marks(Some(Network::Discord), None, None).unwrap();
        assert_eq!(discord.len(), 2);

        // Forum posts (parent in space, space = None) and Discord server folders are included.
        let mut forum = ConversationRow::new("forum1", ConversationKind::Forum, "#forum");
        forum.space = Some("4000".into());
        store.upsert_conversation(&account, &forum).unwrap();
        let mut post = ConversationRow::new("post1", ConversationKind::Thread, "Post 1");
        post.parent = Some("forum1".into());
        store.upsert_conversation(&account, &post).unwrap();
        let post_key = Key::new(&account, "post1");
        store.ingest(&post_key, &said("10", "forum post", 30), true).unwrap();

        let mut other_space_ch = ConversationRow::new("other_ch", ConversationKind::Channel, "#other");
        other_space_ch.space = Some("5000".into());
        store.upsert_conversation(&account, &other_space_ch).unwrap();
        let other_key = Key::new(&account, "other_ch");
        store.ingest(&other_key, &said("11", "other", 40), true).unwrap();

        let space_marks = store.unread_marks(None, Some(&space), None).unwrap();
        assert_eq!(space_marks.len(), 2, "space includes both channel and forum post");
        assert!(space_marks.iter().any(|(k, _, _)| k == &post_key));

        store
            .replace_folders(
                &account,
                &[FolderRow {
                    id: "f1".into(),
                    name: "Work".into(),
                    position: 0,
                    color: None,
                    spaces: vec!["4000".into(), "5000".into()],
                    pinned: Vec::new(),
                }],
            )
            .unwrap();
        let folder = Key::new(&account, "f1");
        let folder_marks = store.unread_marks(None, None, Some(&folder)).unwrap();
        assert_eq!(folder_marks.len(), 3, "folder covers both spaces and forum post, excluding DM");
        assert!(folder_marks.iter().any(|(k, _, _)| k == &in_space));
        assert!(folder_marks.iter().any(|(k, _, _)| k == &post_key));
        assert!(folder_marks.iter().any(|(k, _, _)| k == &other_key));
        assert!(!folder_marks.iter().any(|(k, _, _)| k == &key));
    }

    #[test]
    fn a_local_unread_survives_a_stale_count_and_yields_to_a_newer_read() {
        let (mut store, key) = store();
        store.ingest(&key, &said("8", "one", 10), true).unwrap();
        store.ingest(&key, &said("9", "two", 20), true).unwrap();
        assert_eq!(
            store.mark_unread(&key, "9").unwrap().map(|(marker, _)| marker),
            Some("8".to_owned()),
            "the marker moves to the message before the one marked"
        );
        assert_eq!(store.conversation(&key).unwrap().unwrap().unread, 1);
        // A network word that is not newer than what is stored cannot undo the mark: nothing
        // read it, the list is just stale.
        store.set_counts(&key, 0, 0, None, 20).unwrap();
        assert!(store.conversation(&key).unwrap().unwrap().unread >= 1, "a stale count cleared a local unread");
        // Another device read past the mark for real: the badge goes and the marker follows it.
        store.set_counts(&key, 0, 0, Some("9"), 30).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.unread, row.last_read.as_deref()), (0, Some("9")));
    }

    #[test]
    fn the_activity_count_wants_an_unread_reaction_not_one_seen_long_ago() {
        let (mut store, key) = store();
        let account = key.account();
        let direct = ConversationRow::new("dm", ConversationKind::Direct, "Mara");
        store.upsert_conversation(&account, &direct).unwrap();
        let dm = Key::new(&account, "dm");

        // My own message, with a reaction on it that I have long since seen.
        let mut mine = Message::plain("1", "me", "see you at six", crate::hub::now(), true);
        mine.reactions.push(Reaction { emoji: "👍".into(), file: None, count: 1, mine: false, who: Vec::new(), ..Reaction::default() });
        store.ingest(&dm, &mine, true).unwrap();
        let activity = |store: &Store| store.inbox_counts(None, &[]).unwrap().activity;
        let listed = |store: &Store| store.inbox(None, InboxFilter::Activity, 0, 10, &[]).unwrap().0;
        assert_eq!(activity(&store), 0, "a reaction nobody has to read is not badge activity");
        assert_eq!(listed(&store).len(), 1, "the fallback Activity list still shows reactions on my messages");
        assert_eq!(listed(&store)[0].key, dm);

        // The network says one is new, and the count follows it both ways.
        store.set_unread_reactions(&dm, 1).unwrap();
        assert_eq!(activity(&store), 1);
        assert_eq!(listed(&store).len(), 1);
        store.set_unread_reactions(&dm, 0).unwrap();
        assert_eq!(activity(&store), 0);
        assert_eq!(listed(&store).len(), 1);

        // A muted conversation counts for nothing and leaves the list.
        store.set_unread_reactions(&dm, 1).unwrap();
        store.set_muted(&dm, true).unwrap();
        assert_eq!(activity(&store), 0);
        assert!(listed(&store).is_empty());
    }

    #[test]
    fn the_inbox_holds_what_needs_me_and_leaves_plain_channels_to_their_space() {
        let (mut store, key) = store();
        let account = key.account();
        let direct = ConversationRow::new("dm", ConversationKind::Direct, "Mara");
        let quiet = ConversationRow::new("quiet", ConversationKind::Channel, "#quiet");
        store.upsert_conversation(&account, &direct).unwrap();
        store.upsert_conversation(&account, &quiet).unwrap();
        store.ingest(&Key::new(&account, "dm"), &said("1", "hi", 10), true).unwrap();
        store.ingest(&Key::new(&account, "quiet"), &said("1", "noise", 30), true).unwrap();
        let mut mention = said("1", "@you", 20);
        mention.mentions_me = true;
        store.ingest(&key, &mention, true).unwrap();

        let titles = |store: &Store, filter| -> Vec<String> {
            let (rows, total) = store.inbox(None, filter, 0, 10, &[]).unwrap();
            assert_eq!(rows.len() as u32, total);
            rows.into_iter().map(|row| row.title).collect()
        };
        assert_eq!(titles(&store, InboxFilter::All), ["#general", "Mara"]);

        store.set_starred(&Key::new(&account, "quiet"), true).unwrap();
        assert_eq!(titles(&store, InboxFilter::All), ["#quiet", "#general", "Mara"]);
        // A direct message nobody mentioned me in is unread, not a mention.
        assert_eq!(titles(&store, InboxFilter::Mentions), ["#general"]);
        // Unread is a triage list: mentions first, then newest.
        assert_eq!(titles(&store, InboxFilter::Unread), ["#general", "#quiet", "Mara"]);
        assert_eq!(titles(&store, InboxFilter::Directs), ["Mara"]);

        store.set_muted(&Key::new(&account, "dm"), true).unwrap();
        assert_eq!(titles(&store, InboxFilter::Unread), ["#general", "#quiet"]);
        let counts = store.inbox_counts(None, &[]).unwrap();
        assert_eq!((counts.all, counts.unread, counts.mentions), (3, 2, 1));
        assert_eq!(store.inbox(Some(Network::Slack), InboxFilter::All, 0, 10, &[]).unwrap().1, 0);
    }

    #[test]
    fn a_row_of_a_network_this_build_does_not_know_leaves_the_others_readable() {
        let (mut store, key) = store();
        store.set_account(&key.account(), "me", "42").unwrap();
        // What a newer build left behind: an account and its media of a network added since.
        store.db.execute("INSERT INTO account (network, id, name, me) VALUES ('newchat', 'a', 'Elsewhere', 'x')", []).unwrap();
        store
            .db
            .execute("INSERT INTO media (network, account, id, kind, path, bytes, used) VALUES ('newchat', 'a', 'f', 'image', '/tmp/f', 5, 1)", [])
            .unwrap();
        let accounts = store.accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].key, key.account());
        assert!(store.media_on_disk(None, 10).unwrap().is_empty());
        assert!(store.chat_cache(10).unwrap().is_empty());
        assert!(store.due_reminders(i64::MAX).unwrap().is_empty());
        store.db.execute("INSERT INTO space (network, account, id, name) VALUES ('newchat', 'a', 's', 'Server')", []).unwrap();
        assert!(store.spaces(None).unwrap().is_empty());
        assert!(store.folders(None).unwrap().is_empty());

        // A send a newer build left pending or queued for that network must not stop the sweeps
        // marking this build's own stuck sends failed. The unknown one stays pending for next time.
        let mut stuck = said("m-stuck", "dropped", NOW - 120);
        stuck.outgoing = true;
        stuck.state = SendState::Pending;
        stuck.client_id = Some("m-stuck".into());
        store.ingest(&key, &stuck, true).unwrap();
        let mut queued = said("m-queued", "waiting", NOW - 120);
        queued.outgoing = true;
        queued.state = SendState::Pending;
        queued.waiting = true;
        store.ingest(&key, &queued, true).unwrap();
        for (id, body) in [("n-stuck", "{}"), ("n-queued", "{\"waiting\":1}")] {
            store
                .db
                .execute(
                    "INSERT INTO message (network, account, conversation, id, sent, text, pending, body) VALUES ('newchat', 'a', 'c', ?1, ?2, '', 1, ?3)",
                    params![id, NOW - 120, body],
                )
                .unwrap();
        }
        assert_eq!(store.fail_pending_excluding(NOW - 60, "no answer", |_, _| false).unwrap(), vec![key.clone()]);
        assert_eq!(store.fail_queued(NOW - 60, "no answer").unwrap(), vec![key.clone()]);
        assert!(matches!(store.message(&key, "m-stuck").unwrap().unwrap().state, SendState::Failed { .. }));
        assert!(matches!(store.message(&key, "m-queued").unwrap().unwrap().state, SendState::Failed { .. }));
        let left: i64 = store.db.query_row("SELECT COUNT(*) FROM message WHERE network = 'newchat' AND pending = 1", [], |row| row.get(0)).unwrap();
        assert_eq!(left, 2);
    }

    #[test]
    fn known_networks_sql_matches_network_serde() {
        let sql = known_networks_sql();
        for net in Network::ALL {
            assert_eq!(net.word(), word(&net));
            assert_eq!(network_of(net.word()), Some(net));
            assert_eq!(known_network(net.word().to_owned()), Some(net));
            assert!(sql.contains(&format!("'{}'", net.word())));
        }
        assert_eq!(known_network("🚀".repeat(40)), None);
    }

    #[test]
    fn unknown_network_rows_do_not_starve_limit_queries_or_reminders() {
        let (mut store, key) = store();
        let account = key.account();

        // media_on_disk: older unknown-network files must not crowd out known files under LIMIT.
        for i in 1..=5 {
            store
                .db
                .execute(
                    "INSERT INTO media (network, account, id, kind, path, bytes, used) VALUES ('newchat', 'a', ?1, 'image', ?2, 100, ?3)",
                    params![format!("u{i}"), format!("/tmp/u{i}"), i],
                )
                .unwrap();
        }
        store
            .db
            .execute(
                "INSERT INTO media (network, account, id, kind, path, bytes, used) VALUES ('discord', 'me', 'k1', 'image', '/tmp/k1', 50, 10)",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO media (network, account, id, kind, path, bytes, used) VALUES ('discord', 'me', 'k2', 'image', '/tmp/k2', 60, 11)",
                [],
            )
            .unwrap();
        let on_disk = store.media_on_disk(None, 2).unwrap();
        let disk_ids: Vec<&str> = on_disk.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(disk_ids, ["k1", "k2"]);

        // chat_cache: a larger unknown-network chat must not truncate known chats under LIMIT.
        store
            .db
            .execute(
                "INSERT INTO conversation (network, account, id, kind, title, updated) VALUES ('newchat', 'a', 'c1', 'direct', 'Big Unknown', ?1)",
                params![NOW],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO message (network, account, conversation, id, sent, text, body) VALUES ('newchat', 'a', 'c1', 'm1', ?1, '', ?2)",
                params![NOW, r#"{"attachments":[{"file":{"id":"u1"}}]}"#],
            )
            .unwrap();
        let mut with_att = said("m-att", "pic", NOW);
        with_att.attachments.push(protocol::Attachment::new("k1.png", MediaFile::new("k1", MediaKind::Image)));
        store.ingest(&key, &with_att, false).unwrap();
        let cached = store.chat_cache(1).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].conversation, key);
        assert_eq!(cached[0].bytes, 50);

        // due_reminders & next_reminder_due: > DUE_SWEEP overdue unknown-network reminders must not
        // starve known-network reminders or hijack next_reminder_due().
        for i in 1..=(DUE_SWEEP as i64 + 5) {
            store
                .db
                .execute(
                    "INSERT INTO reminder (network, account, conversation, message_id, due, created) VALUES ('newchat', 'a', 'c1', ?1, ?2, 1)",
                    params![format!("um{i}"), i],
                )
                .unwrap();
        }
        store.ingest(&key, &said("r-due", "remember now", NOW), false).unwrap();
        store.ingest(&key, &said("r-later", "remember later", NOW + 1), false).unwrap();
        assert_eq!(store.remind(&key, "r-due", Some(100)).unwrap(), RemindOutcome::Set);
        assert_eq!(store.remind(&key, "r-later", Some(500)).unwrap(), RemindOutcome::Set);
        let due = store.due_reminders(200).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, key);
        assert_eq!(due[0].1, "r-due");
        assert_eq!(store.next_reminder_due().unwrap(), Some(100));
        assert_eq!(store.remind(&key, "r-due", None).unwrap(), RemindOutcome::Cleared);
        assert_eq!(store.next_reminder_due().unwrap(), Some(500));
        let _ = account;
    }

    #[test]
    fn unknown_network_rows_do_not_break_expire_inbox_prune_search_or_people() {
        let (mut store, key) = store();
        let account = key.account();
        let now = crate::hub::now();

        // Unknown-network expired message and preview must not fail expire() or spin until_expiry(),
        // and must stay untouched in the database.
        store
            .db
            .execute(
                "INSERT INTO conversation (network, account, id, kind, title, unread, mentions, updated, preview_expires)
                 VALUES ('newchat', 'a', 'c-exp', 'direct', 'Alpha Unknown', 5, 2, ?1, ?2)",
                params![now, now - 100],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO message (network, account, conversation, id, sent, text, body, expires)
                 VALUES ('newchat', 'a', 'c-exp', 'm-exp', ?1, 'needle', '{}', ?2)",
                params![now - 365 * 86_400, now - 100],
            )
            .unwrap();

        let dm = Key::new(&account, "dm-known");
        store.upsert_conversation(&account, &ConversationRow::new("dm-known", ConversationKind::Direct, "Alpha Known")).unwrap();
        let mut expiring = said("k-exp", "gone soon", now - 20);
        expiring.expires_at = Some(now - 10);
        store.ingest(&dm, &expiring, false).unwrap();
        let mut future = said("k-fut", "needle later", now - 5);
        future.expires_at = Some(now + 60);
        store.ingest(&dm, &future, true).unwrap();

        assert_eq!(store.expire(now).unwrap(), vec![dm.clone()]);
        assert!(store.message(&dm, "k-exp").unwrap().is_none());
        assert!(store.message(&dm, "k-fut").unwrap().is_some());
        assert_eq!(store.until_expiry(now).unwrap(), Some(Duration::from_secs(60)));
        let unknown_exp: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM message WHERE network = 'newchat' AND id = 'm-exp'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(unknown_exp, 1);

        // inbox(None, ...) and inbox_counts(None, ...) ignore unknown-network rows.
        let (inbox_rows, inbox_total) = store.inbox(None, InboxFilter::All, 0, 10, &[]).unwrap();
        assert_eq!(inbox_total, 1);
        assert_eq!(inbox_rows.len(), 1);
        assert_eq!(inbox_rows[0].key, dm);
        let counts = store.inbox_counts(None, &[]).unwrap();
        assert_eq!((counts.all, counts.unread, counts.mentions), (1, 1, 0));

        // unread_conversations, export_conversations(All), find, search_messages ignore unknown rows.
        let unreads = store.unread_conversations(None, None, None, 10).unwrap();
        assert_eq!(unreads.len(), 1);
        assert_eq!(unreads[0].key, dm);
        let exported = store.export_conversations(&protocol::ExportScope::All).unwrap();
        assert!(exported.iter().any(|c| c.key == dm));
        assert!(exported.iter().all(|c| Network::ALL.contains(&c.key.network)));
        let found = store.find(None, "Alpha", 1).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, dm);
        let hits = store.search_messages(None, None, None, "needle", 1).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].conversation, dm);

        // people, owned, talked_to, incoming ignore unknown-network rows even when they sort first.
        store
            .db
            .execute(
                "INSERT INTO person (network, account, id, name, relation) VALUES ('newchat', 'a', 'p1', 'AAA Friend', 'friend')",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO person (network, account, id, name, relation) VALUES ('newchat', 'a', 'p2', 'AAA Incoming', 'incoming')",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE conversation SET peer = 'p1' WHERE network = 'newchat' AND account = 'a' AND id = 'c-exp'",
                [],
            )
            .unwrap();
        store
            .upsert_people(
                &account,
                &[
                    PersonRow { id: "z1".into(), name: "Zoe Friend".into(), handle: "@zoe".into(), avatar: None, bot: false, status: String::new(), link: String::new() },
                    PersonRow { id: "z2".into(), name: "Zed Incoming".into(), handle: "@zed".into(), avatar: None, bot: false, status: String::new(), link: String::new() },
                ],
            )
            .unwrap();
        store.set_relation(&Key::new(&account, "z1"), Relation::Friend).unwrap();
        store.set_relation(&Key::new(&account, "z2"), Relation::Incoming).unwrap();
        store
            .db
            .execute(
                "UPDATE conversation SET peer = 'z1' WHERE network = 'discord' AND account = 'me' AND id = 'dm-known'",
                [],
            )
            .unwrap();
        let (people_rows, people_total) = store.people(None, None, None, 0, 10).unwrap();
        assert_eq!(people_total, 2);
        assert_eq!(people_rows.len(), 2);
        let owned = store.owned(None, 1).unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].key, Key::new(&account, "z1"));
        let talked = store.talked_to(None, now - 60, 1).unwrap();
        assert_eq!(talked.len(), 1);
        assert_eq!(talked[0].key, Key::new(&account, "z1"));
        assert_eq!(store.incoming(None).unwrap(), 1);

        // prune and prunable ignore unknown-network rows and leave them untouched.
        store.ingest(&key, &said("k-old", "ancient", now - 365 * 86_400), false).unwrap();
        assert_eq!(store.prunable(now, 90).unwrap().0, 1);
        assert_eq!(store.prune(now, 90).unwrap(), 1);
        assert!(store.message(&key, "k-old").unwrap().is_none());
        let unknown_still: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM message WHERE network = 'newchat' AND id = 'm-exp'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(unknown_still, 1);
    }

    #[test]
    fn the_inbox_leaves_out_an_account_that_is_signed_out() {
        let (mut store, key) = store();
        let other = AccountKey { network: Network::Telegram, account: "123".into() };
        store.upsert_conversation(&other, &ConversationRow::new("elyse", ConversationKind::Direct, "Elyse")).unwrap();
        store.ingest(&Key::new(&other, "elyse"), &said("1", "hi", 10), true).unwrap();
        // The seeded channel has no message, so the only inbox row is the signed-out chat.
        assert_eq!(store.inbox(None, InboxFilter::All, 0, 10, &[]).unwrap().0.len(), 1);
        let (rows, total) = store.inbox(None, InboxFilter::All, 0, 10, &[other.clone()]).unwrap();
        assert!(rows.is_empty() && total == 0);
        assert_eq!(store.inbox_counts(None, &[other]).unwrap().all, 0);
        let _ = key;
    }

    #[test]
    fn the_inbox_leaves_out_the_old_the_empty_the_archived_and_requests_and_folds_apps() {
        let (mut store, key) = store();
        let account = key.account();
        let now = crate::hub::now();
        let day = 86_400;
        let row = |id: &str, kind, title: &str| ConversationRow::new(id, kind, title);
        let rows = [
            row("old", ConversationKind::Direct, "Old friend"),
            ConversationRow { filing: Some(Filing { pin: Some(0), ..Filing::default() }), ..row("starred-old", ConversationKind::Direct, "Starred old") },
            row("empty", ConversationKind::Direct, "Never spoke"),
            ConversationRow { bot: true, ..row("app", ConversationKind::Direct, "GitHub") },
            ConversationRow { filing: Some(Filing { archived: true, ..Filing::default() }), ..row("archived", ConversationKind::Group, "Archived") },
            ConversationRow { special: Special::Request, ..row("stranger", ConversationKind::Direct, "Stranger") },
            ConversationRow { filing: Some(Filing { hidden: true, ..Filing::default() }), ..row("hidden", ConversationKind::Group, "Hidden") },
            row("recent", ConversationKind::Direct, "Recent"),
        ];
        for row in &rows {
            store.upsert_conversation(&account, row).unwrap();
        }
        let at = |id: &str| Key::new(&account, id);
        for (id, days) in [("old", 40), ("starred-old", 40), ("app", 1), ("archived", 1), ("stranger", 1), ("hidden", 1), ("recent", 2)] {
            store.ingest(&at(id), &said(&format!("{id}-1"), "hello", now - days * day), true).unwrap();
        }
        // A hidden row with no read marker comes back on the next live message, so this one is
        // hidden again after the one above; the marker that leaves keeps it hidden.
        store.forget_conversation(&at("hidden")).unwrap();
        store.set_starred(&at("starred-old"), true).unwrap();
        store.mark_read(&at("old"), "old-1").unwrap();
        let titles = |store: &Store, filter| -> Vec<String> {
            store.inbox(None, filter, 0, 20, &[]).unwrap().0.into_iter().map(|row| row.title).collect()
        };
        // Old, empty, archived, hidden and request rows are out; a starred old one stays; the
        // app is in, flagged, for the shell to fold.
        assert_eq!(titles(&store, InboxFilter::All), ["Starred old", "GitHub", "Recent"]);
        let counts = store.inbox_counts(None, &[]).unwrap();
        // The app's unread raises no count but its own dot; the archived one and the request
        // count for nothing.
        assert_eq!((counts.all, counts.unread, counts.apps), (3, 2, 1), "{counts:?}");
        store.set_account(&account, "Robin", "").unwrap();
        let attention: u32 = store.accounts().unwrap().iter().map(|row| row.attention).sum();
        assert_eq!(attention, 2, "the starred and the recent direct message, nothing else");

        // A mention brings the archived chat in; a channel that mentioned me stays a day after
        // it was read.
        let mut mention = said("archived-2", "@you", now);
        mention.mentions_me = true;
        store.ingest(&at("archived"), &mention, true).unwrap();
        let mut ping = said("ping", "@you", now);
        ping.mentions_me = true;
        store.ingest(&key, &ping, true).unwrap();
        store.mark_read(&key, "ping").unwrap();
        assert_eq!(titles(&store, InboxFilter::All), ["Starred old", "Archived", "#general", "GitHub", "Recent"]);
        // Kept a day only: the channel's mention is a day and a minute old.
        store.db.execute("UPDATE conversation SET noticed = ?1 WHERE id = 'general'", params![now - day - 60]).unwrap();
        assert!(!titles(&store, InboxFilter::All).contains(&"#general".to_owned()));
    }

    #[test]
    fn a_network_home_lists_its_pins_then_recency_and_a_folder_is_a_filter() {
        let (mut store, key) = store();
        let account = key.account();
        let now = crate::hub::now();
        let chat = |id: &str, folders: &[&str], pin: Option<i32>, archived: bool| ConversationRow {
            filing: Some(Filing { folders: folders.iter().map(|id| (*id).to_owned()).collect(), pin, archived, ..Filing::default() }),
            ..ConversationRow::new(id, ConversationKind::Direct, id)
        };
        for row in [
            chat("ana", &["work", "family"], None, false),
            chat("ben", &["work"], Some(1), false),
            chat("cy", &[], Some(0), false),
            chat("dee", &["family"], None, true),
            chat("fin", &["work"], None, false),
            // A pin stands whatever its archive says: Telegram keeps such chats on the list.
            chat("jay", &[], Some(0), true),
            ConversationRow { special: Special::Request, ..ConversationRow::new("eve", ConversationKind::Direct, "eve") },
        ] {
            store.upsert_conversation(&account, &row).unwrap();
        }
        // The fixture's channel belongs to a Space, as every channel of a Space does.
        store.db.execute("UPDATE conversation SET space = 'guild' WHERE id = 'general'", []).unwrap();
        for (at, id) in ["dee", "cy", "ben", "ana", "eve"].iter().enumerate() {
            store.ingest(&Key::new(&account, *id), &said(&format!("{id}-1"), "hi", now - 100 + at as i64), true).unwrap();
        }
        store
            .replace_folders(&account, &[
                FolderRow { id: "work".into(), name: "Work".into(), position: 0, pinned: vec!["ben".into(), "fin".into()], ..FolderRow::default() },
                FolderRow { id: "family".into(), name: "Family".into(), position: 1, pinned: vec!["dee".into()], ..FolderRow::default() },
            ])
            .unwrap();
        let ids = |store: &Store, folder: Option<&str>, shelf| -> Vec<String> {
            let (rows, total, _) = store.home(Network::Discord, None, folder, shelf, 0, 20, &[]).unwrap();
            assert_eq!(rows.len() as u32, total);
            rows.into_iter().map(|row| row.key.id).collect()
        };
        // The rows carry where they are pinned: its own pin where one stands, else the
        // folder's place, so the shell keeps the pinned chats in one group and draws the pin.
        let pins = |store: &Store, folder: Option<&str>| -> Vec<(String, Option<i32>)> {
            store
                .home(Network::Discord, None, folder, Shelf::Main, 0, 20, &[])
                .unwrap()
                .0
                .into_iter()
                .map(|row| (row.key.id, row.pin))
                .collect()
        };
        // Pins in their order, then newest first; the channel of the Space is not in it. The pins
        // a folder holds never lift onto the network's own list: `fin` stays by recency, and its
        // place is on the folder's own tab alone.
        assert_eq!(ids(&store, None, Shelf::Main), ["cy", "jay", "ben", "ana", "fin"]);
        assert_eq!(
            pins(&store, None),
            [("cy".to_owned(), Some(0)), ("jay".to_owned(), Some(0)), ("ben".to_owned(), Some(1)), ("ana".to_owned(), None), ("fin".to_owned(), None)]
        );
        assert_eq!(ids(&store, None, Shelf::Archive), ["jay", "dee"]);
        assert_eq!(ids(&store, None, Shelf::Requests), ["eve"]);
        // A chat in two folders is in both; a folder's own pins come first, archived or not.
        assert_eq!(ids(&store, Some("work"), Shelf::Main), ["ben", "fin", "ana"]);
        assert_eq!(pins(&store, Some("work")), [("ben".to_owned(), Some(1)), ("fin".to_owned(), Some(2)), ("ana".to_owned(), None)]);
        assert_eq!(ids(&store, Some("family"), Shelf::Main), ["dee", "ana"]);
        let folders = store.folders(Some(Network::Discord)).unwrap();
        let counted: Vec<(String, u32)> = folders.into_iter().map(|folder| (folder.name, folder.unread)).collect();
        assert_eq!(counted, [("Work".to_owned(), 2), ("Family".to_owned(), 2)]);

        // A tree reload that does not know the filing leaves it; one that does replaces it.
        store.upsert_conversation(&account, &ConversationRow::new("ben", ConversationKind::Direct, "ben")).unwrap();
        assert_eq!(ids(&store, Some("work"), Shelf::Main), ["ben", "fin", "ana"]);
        assert!(store.set_filing(&Key::new(&account, "ben"), &Filing::default()).unwrap());
        assert_eq!(ids(&store, Some("work"), Shelf::Main), ["fin", "ana"]);
    }

    #[test]
    fn my_newest_message_goes_from_sending_to_sent_delivered_and_read_and_never_back() {
        let (mut store, key) = store();
        let receipt = |store: &Store| store.conversation(&key).unwrap().unwrap().receipt();
        let mut going = Message::plain("c-1", "me", "on its way", 100, true);
        going.state = SendState::Pending;
        store.ingest(&key, &going, false).unwrap();
        assert_eq!(receipt(&store), Some(Receipt::Sending));

        store.ingest(&key, &Message::plain("12", "me", "there", 200, true), false).unwrap();
        assert_eq!(receipt(&store), Some(Receipt::Sent));
        // Received up to an older one of mine says nothing of this one.
        assert!(store.set_delivered(&key, "9").unwrap());
        assert_eq!(receipt(&store), Some(Receipt::Sent));
        assert!(store.set_delivered(&key, "12").unwrap());
        assert_eq!(receipt(&store), Some(Receipt::Delivered));
        // A receipt that arrives late never moves the mark back.
        assert!(!store.set_delivered(&key, "10").unwrap());
        assert_eq!(receipt(&store), Some(Receipt::Delivered));
        assert!(store.set_seen(&key, "12").unwrap());
        assert_eq!(receipt(&store), Some(Receipt::Read));
        // Read before the delivery receipt came: read it stays.
        store.ingest(&key, &Message::plain("13", "me", "again", 300, true), false).unwrap();
        assert!(store.set_seen(&key, "13").unwrap());
        assert!(!store.set_delivered(&key, "12").unwrap());
        assert_eq!(receipt(&store), Some(Receipt::Read));

        // Someone else's newest has no mark.
        store.ingest(&key, &said("14", "ok", 400), true).unwrap();
        assert_eq!(receipt(&store), None);
    }

    #[test]
    fn a_row_says_who_spoke_last_and_whether_they_read_mine() {
        let (mut store, key) = store();
        store.ingest(&key, &said("10", "ok", 100), true).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.preview.as_str(), row.preview_from.as_str(), row.preview_mine), ("ok", "mara", false));

        let mut mine = Message::plain("11", "me", "", 200, true);
        mine.attachments = (0..2).map(|at| protocol::Attachment::new(format!("p{at}.png"), MediaFile::new(format!("p{at}"), MediaKind::Image))).collect();
        store.ingest(&key, &mine, false).unwrap();
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.preview.as_str(), row.preview_from.as_str(), row.preview_mine, row.seen), ("2 photos", "", true, false));
        // Read up to an older message of mine is not read up to this one.
        assert!(store.set_seen(&key, "9").unwrap());
        assert!(!store.conversation(&key).unwrap().unwrap().seen);
        assert!(store.set_seen(&key, "11").unwrap());
        assert!(store.conversation(&key).unwrap().unwrap().seen);

        // A line from a list that carries only that, never older than what is shown.
        let line = |id: &str, sent| PreviewLine { id: id.into(), text: "from the list".into(), sender: "Ana".into(), mine: false, sent, expires_at: None };
        assert!(!store.set_preview(&key, &line("5", 150)).unwrap());
        assert!(store.set_preview(&key, &line("12", 300)).unwrap());
        let row = store.conversation(&key).unwrap().unwrap();
        assert_eq!((row.preview.as_str(), row.preview_from.as_str(), row.updated), ("from the list", "Ana", 300));
        assert_eq!(store.previewless(std::slice::from_ref(&key)).unwrap(), Vec::<Key>::new());
    }

    #[test]
    fn the_network_s_copy_replaces_the_pending_one_and_a_stuck_one_fails() {
        let (mut store, key) = store();
        let mut pending = Message::plain("c-1", "me", "on it", 100, true);
        pending.state = SendState::Pending;
        pending.client_id = Some("c-1".into());
        store.ingest(&key, &pending, false).unwrap();
        assert_eq!(store.newest(&key).unwrap(), None, "a pending message is not on the network");

        let mut echoed = Message::plain("777", "me", "on it", 101, true);
        echoed.client_id = Some("c-1".into());
        assert_eq!(store.ingest(&key, &echoed, true).unwrap(), Stored::New);
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        assert_eq!(ids(&page), ["777"]);
        assert_eq!(page.messages[0].state, SendState::Sent);

        let mut stuck = pending.clone();
        stuck.id = "c-2".into();
        stuck.client_id = Some("c-2".into());
        store.ingest(&key, &stuck, false).unwrap();
        assert_eq!(store.fail_pending(100, "no answer").unwrap(), [], "not old enough yet");
        assert_eq!(store.fail_pending(101, "no answer").unwrap(), std::slice::from_ref(&key));
        let failed = store.message(&key, "c-2").unwrap().unwrap();
        assert_eq!(failed.state, SendState::Failed { reason: "no answer".into() });
        assert_eq!(store.fail_pending(i64::MAX, "no answer").unwrap(), []);
    }

    #[test]
    fn the_newest_reactable_message_skips_system_deleted_pending_and_expired_rows() {
        let (mut store, key) = store();
        store.ingest(&key, &said("1", "old", 100), false).unwrap();
        assert_eq!(store.newest_reactable(&key, 1000).unwrap().as_deref(), Some("1"));

        let mut system = said("2", "Mara joined", 200);
        system.kind = MessageKind::System;
        store.ingest(&key, &system, false).unwrap();
        let mut deleted = said("3", "gone", 300);
        deleted.deleted = true;
        store.ingest(&key, &deleted, false).unwrap();
        let mut pending = said("4", "on its way", 400);
        pending.state = SendState::Pending;
        store.ingest(&key, &pending, true).unwrap();
        let mut expired = said("5", "ran out", 500);
        expired.expires_at = Some(400);
        store.ingest(&key, &expired, false).unwrap();
        store.ingest(&key, &said("scheduled:9", "tomorrow", 900), false).unwrap();
        assert_eq!(store.newest_reactable(&key, 400).unwrap().as_deref(), Some("1"));

        let mut live = said("6", "back", 600);
        live.expires_at = Some(1000);
        store.ingest(&key, &live, false).unwrap();
        live.id = "7".into();
        live.sent = 700;
        live.expires_at = Some(800);
        store.ingest(&key, &live, false).unwrap();
        assert_eq!(store.newest_reactable(&key, 900).unwrap().as_deref(), Some("6"));
        assert_eq!(store.newest_reactable(&key, 1000).unwrap().as_deref(), Some("1"));
    }

    #[test]
    fn a_fetched_page_keeps_what_the_shell_called_a_sent_message() {
        let (mut store, key) = store();
        let mut echoed = Message::plain("777", "me", "on it", 101, true);
        echoed.client_id = Some("c-1".into());
        store.ingest(&key, &echoed, true).unwrap();
        // History read after the send repeats the message. The network never carries the client id.
        let fetched = Message::plain("777", "me", "on it", 101, true);
        store.ingest(&key, &fetched, false).unwrap();
        assert_eq!(store.message(&key, "777").unwrap().unwrap().client_id.as_deref(), Some("c-1"));
        // Somebody else's message has none to keep.
        let theirs = Message::plain("778", "Ana", "ok", 102, false);
        store.ingest(&key, &theirs, true).unwrap();
        assert_eq!(store.message(&key, "778").unwrap().unwrap().client_id, None);
    }

    #[test]
    fn a_replaced_tree_drops_what_left_and_keeps_what_the_user_did() {
        let (mut store, key) = store();
        let account = key.account();
        let space = Key::new(&account, "guild");
        let spaces = [SpaceRow { id: "guild".into(), name: "Rust".into(), icon: None, position: 0 }];
        store.replace_spaces(&account, &spaces).unwrap();
        let group = |id: &str| Group::new(id, id, 0);
        let channel = |id: &str, position| ConversationRow {
            position,
            group: Some("text".into()),
            ..ConversationRow::new(id, ConversationKind::Channel, format!("#{id}"))
        };
        store.replace_tree(&space, &[group("text")], &[channel("b", 2), channel("a", 1)]).unwrap();
        store.ingest(&Key::new(&account, "a"), &said("1", "hi", 10), true).unwrap();
        store.ingest(&Key::new(&account, "b"), &said("1", "yo", 10), true).unwrap();
        assert!(store.set_collapsed(&space, "text", true).unwrap());

        store.replace_tree(&space, &[group("text"), group("voice")], &[channel("a", 1), channel("c", 3)]).unwrap();
        let Tree { groups, conversations: rows, total } = store.tree(&space, 0, 10).unwrap().unwrap();
        let listed: Vec<_> = rows.iter().map(|row| (row.key.id.as_str(), row.unread)).collect();
        assert_eq!((listed, total), (vec![("a", 1), ("c", 0)], 2));
        assert_eq!(groups.iter().map(|g| (g.id.as_str(), g.collapsed)).collect::<Vec<_>>(), [("text", true), ("voice", false)]);
        assert!(store.messages(&Key::new(&account, "b"), &Page::Newest, 10, NOW).unwrap().is_none());
        // The conversation outside the Space was not the tree's to remove.
        assert!(store.conversation(&key).unwrap().is_some());
        let space_row = &store.spaces(Some(Network::Discord)).unwrap()[0];
        assert_eq!((space_row.attention, space_row.unread), (0, true));
        assert!(store.tree(&Key::new(&account, "elsewhere"), 0, 10).unwrap().is_none());
    }

    #[test]
    fn media_owners_include_video_variants_and_stay_in_the_account() {
        let (mut store, key) = store();
        let mut message = said("71", "movie", 10);
        let mut video = protocol::Attachment::new("clip", MediaFile::new("d1", protocol::MediaKind::Video));
        video.variants.push(MediaFile::new("d2", protocol::MediaKind::Video));
        message.attachments.push(video);
        store.ingest(&key, &message, false).unwrap();
        let account = key.account();
        let second = Key::new(&account, "second");
        store.upsert_conversation(&account, &ConversationRow::new("second", ConversationKind::Channel, "Other")).unwrap();
        let mut other = said("72", "clip", 20);
        other.attachments.push(protocol::Attachment::new("movie", MediaFile::new("d3", protocol::MediaKind::Video)));
        store.ingest(&second, &other, false).unwrap();
        let ids = ["d1".to_owned(), "d2".to_owned(), "d3".to_owned(), "d4".to_owned()];
        for watch in [Some(key.id.as_str()), Some("not-watching-this-chat"), None] {
            let owners = store.media_owners(&account, watch, &ids).unwrap();
            assert_eq!(owners.len(), 2);
            assert_eq!(owners[&key.id], ["71"]);
            assert_eq!(owners[&second.id], ["72"]);
        }
        let mut unrelated = account;
        unrelated.account.push('x');
        assert!(store.media_owners(&unrelated, None, &ids).unwrap().is_empty());
    }

    #[test]
    fn reactions_are_counted_per_emoji_and_a_file_gains_its_path_when_it_lands() {
        let (mut store, key) = store();
        let account = key.account();
        let mut message = said("1", "look", 10);
        let thumb = MediaFile { width: 800, height: 600, ..MediaFile::new("att-1", protocol::MediaKind::Image) };
        message.attachments.push(protocol::Attachment {
            thumb: Some(thumb.clone()),
            mime: "image/png".into(),
            ..protocol::Attachment::new("shot.png", MediaFile::new("att-1-full", protocol::MediaKind::Image))
        });
        store.register_media(&account, &[(thumb, "https://cdn.example/att-1".into())]).unwrap();
        store.ingest(&key, &message, false).unwrap();

        let thumbs_up = |mine| Reaction { emoji: "👍".into(), file: None, count: 1, mine, who: Vec::new(), ..Reaction::default() };
        assert!(store.react(&key, "1", &thumbs_up(false), true).unwrap());
        assert!(store.react(&key, "1", &thumbs_up(true), true).unwrap());
        assert!(store.react(&key, "1", &thumbs_up(false), false).unwrap());
        assert!(!store.react(&key, "1", &Reaction { emoji: "🎉".into(), ..thumbs_up(false) }, false).unwrap());

        assert_eq!(store.media_bytes().unwrap(), 0);
        let landed = store.media_landed(&account, "att-1", "/tmp/media/att-1", 4_096, NOW).unwrap().unwrap();
        assert_eq!((landed.width, landed.bytes), (800, 4_096));
        let page = store.messages(&key, &Page::Newest, 10, NOW).unwrap().unwrap();
        let shown = &page.messages[0];
        assert_eq!(shown.reactions, [thumbs_up(true)]);
        let attachment = &shown.attachments[0];
        assert_eq!(attachment.thumb.as_ref().unwrap().path.as_deref(), Some("/tmp/media/att-1"));
        assert_eq!(attachment.file.path, None, "the full file was never fetched");
        assert_eq!(store.media_on_disk(Some(&account), 10).unwrap().len(), 1);

        store.forget(&account).unwrap();
        assert!(store.conversation(&key).unwrap().is_none());
        assert_eq!(store.media_bytes().unwrap(), 0);
    }

    #[test]
    fn a_reaction_keeps_who_the_network_named_and_lets_them_go() {
        let (mut store, key) = store();
        store.ingest(&key, &said("1", "look", 10), false).unwrap();
        let by = |id: &str| Reaction { emoji: "👍".into(), file: None, count: 1, mine: false, who: vec![id.into()], ..Reaction::default() };
        // One event at a time, as an event that names its one person arrives.
        assert!(store.react(&key, "1", &by("u-ana"), true).unwrap());
        assert!(store.react(&key, "1", &by("u-bea"), true).unwrap());
        // A payload naming everyone replaces the list wholesale.
        let mut stored = store.message(&key, "1").unwrap().unwrap();
        stored.reactions[0].count = 3;
        stored.reactions[0].who = vec!["u-ana".into(), "u-bea".into(), "u-cy".into()];
        store.ingest(&key, &stored, false).unwrap();
        let shown = store.message(&key, "1").unwrap().unwrap();
        assert_eq!(shown.reactions[0].who, ["u-ana", "u-bea", "u-cy"]);
        // Taking one back names the one who went.
        assert!(store.react(&key, "1", &by("u-ana"), false).unwrap());
        let shown = store.message(&key, "1").unwrap().unwrap();
        assert_eq!((shown.reactions[0].count, shown.reactions[0].who.as_slice()), (2u32, &["u-bea".to_owned(), "u-cy".to_owned()][..]));
        // Ours goes before the network says who: the count moves, the list stands.
        let ours = |on| Reaction { emoji: "👍".into(), file: None, count: 1, mine: true, who: Vec::new(), ..Reaction::default() };
        assert!(store.react(&key, "1", &ours(true), true).unwrap());
        assert!(store.react(&key, "1", &ours(false), false).unwrap());
        let shown = store.message(&key, "1").unwrap().unwrap();
        assert_eq!((shown.reactions[0].count, shown.reactions[0].who.as_slice()), (2u32, &["u-bea".to_owned(), "u-cy".to_owned()][..]));
        // Nobody left: the reaction goes, list and all.
        assert!(store.react(&key, "1", &by("u-bea"), false).unwrap());
        assert!(store.react(&key, "1", &by("u-cy"), false).unwrap());
        let shown = store.message(&key, "1").unwrap().unwrap();
        assert!(shown.reactions.is_empty());
    }

    #[test]
    fn retry_old_tiny_binary_images_once_without_resetting_other_networks() {
        let (mut store, key) = store();
        for network in [Network::Slack, Network::Tiny] {
            let account = AccountKey { network, ..key.account() };
            let file = MediaFile::new("picture", protocol::MediaKind::Image);
            store.register_media(&account, &[(file, "https://cdn.example/image".to_owned())]).unwrap();
            store.media_failed(&account, "picture", "The server sent \"application/octet-stream\", not the file.").unwrap();
        }
        assert_eq!(store.media_forgive(|_, _| false).unwrap(), 1);
        assert_eq!(store.media_forgive(|_, _| false).unwrap(), 0);
    }

    #[test]
    fn a_failure_of_the_line_is_forgiven_and_one_about_the_file_stands() {
        let (mut store, key) = store();
        let account = key.account();
        let avatar = |id: &str| (MediaFile::new(id, protocol::MediaKind::Avatar), format!("https://cdn.example/{id}.png"));
        store.register_media(&account, &[avatar("a"), avatar("b"), avatar("c")]).unwrap();
        store.media_failed(&account, "a", "The download failed: tls: invalid peer certificate.").unwrap();
        store.media_failed(&account, "b", "The file is no longer there (404).").unwrap();
        // Registered again at the same address, a failure stands: only a fresh address clears it.
        store.register_media(&account, &[avatar("a"), avatar("b")]).unwrap();
        let failed = |store: &Store, id: &str| store.media(&account, &[id.to_owned()]).unwrap().pop().unwrap().0.failed;
        assert!(failed(&store, "a").is_some());

        let passing = |why: &str, _: &str| why.starts_with("The download failed:");
        assert_eq!(store.media_forgive(passing).unwrap(), 1);
        assert_eq!(failed(&store, "a"), None);
        assert_eq!(failed(&store, "b").as_deref(), Some("The file is no longer there (404)."));
        assert_eq!(failed(&store, "c"), None);
        assert_eq!(store.media_forgive(passing).unwrap(), 0);

        // A file an adapter kept itself, which an older chatd then tried to fetch on its own.
        let kept = (MediaFile::new("p1m", protocol::MediaKind::Image), "tg://file/p1m".to_owned());
        store.register_media(&account, &[kept]).unwrap();
        store.media_failed(&account, "p1m", "Telegram does not serve files from that address.").unwrap();
        let theirs = |why: &str, url: &str| passing(why, url) || url.starts_with("tg://");
        assert_eq!(store.media_forgive(theirs).unwrap(), 1);
        assert_eq!(failed(&store, "p1m"), None);
        assert_eq!(failed(&store, "b").as_deref(), Some("The file is no longer there (404)."));
    }

    #[test]
    fn pruning_keeps_the_newest_and_what_was_opened_lately() {
        let (mut store, key) = store();
        let account = key.account();
        let old = NOW - (KEEP_DAYS + 1) * 86_400;
        let opened = Key::new(&account, "opened");
        store.upsert_conversation(&account, &ConversationRow::new("opened", ConversationKind::Direct, "Mara")).unwrap();
        store.ingest(&key, &said("1", "ancient", old), false).unwrap();
        store.ingest(&key, &said("2", "recent", NOW - 60), false).unwrap();
        store.ingest(&opened, &said("1", "ancient but read lately", old), false).unwrap();
        store.messages(&opened, &Page::Newest, 1, NOW - 3_600).unwrap();

        assert_eq!(store.prune(NOW, KEEP_DAYS as u32).unwrap(), 1);
        assert!(store.message(&key, "1").unwrap().is_none());
        assert!(store.message(&key, "2").unwrap().is_some());
        assert!(store.message(&opened, "1").unwrap().is_some());
    }

    #[test]
    fn a_newest_page_that_does_not_reach_the_cache_drops_what_is_under_it() {
        let (mut store, key) = store();
        for id in 1..=10 {
            store.ingest(&key, &said(&id.to_string(), "old", NOW + id), false).unwrap();
        }
        // The last newest page ended at 10. A page that starts there loses nothing.
        assert_eq!(store.close_gap(&key, Some(NOW + 10), NOW + 10).unwrap(), 0);
        // A live message stored since does not hide the hole between 10 and a page from 151.
        let mut root = said("5", "has a thread", NOW + 5);
        root.thread = Some(protocol::ThreadSummary { id: "5".into(), replies: 1, last: 0, participants: Vec::new(), unread: 0 });
        store.ingest(&key, &root, false).unwrap();
        store.ingest(&key, &said("200", "live", NOW + 200), false).unwrap();
        assert_eq!(store.close_gap(&key, Some(NOW + 10), NOW + 151).unwrap(), 10);
        // Gone, with no tombstone left for the message that had a thread; the live one stays.
        assert!(store.message(&key, "5").unwrap().is_none());
        assert!(store.message(&key, "200").unwrap().is_some());
        // With nothing recorded yet, the newest stored message stands in.
        assert_eq!(store.close_gap(&key, None, NOW + 150).unwrap(), 0);
        assert_eq!(store.close_gap(&key, None, NOW + 300).unwrap(), 1);
    }

    #[test]
    fn pruning_leaves_history_only_this_computer_holds() {
        let (mut store, _) = store();
        assert_eq!(word(&Network::Signal), "signal");
        let account = AccountKey { network: Network::Signal, account: "me".into() };
        let key = Key::new(&account, "mara");
        store.upsert_conversation(&account, &ConversationRow::new("mara", ConversationKind::Direct, "Mara")).unwrap();
        store.ingest(&key, &said("1", "a year old", NOW - 365 * 86_400), false).unwrap();
        assert_eq!(store.prunable(NOW, 7).unwrap().0, 0);
        assert_eq!(store.prune(NOW, 7).unwrap(), 0);
        assert!(store.message(&key, "1").unwrap().is_some());
    }

    #[test]
    fn pruning_trims_a_crowded_discord_conversation_and_leaves_a_crowded_signal_one_whole() {
        // 2,100 each, all newer than the age rule: only the cap can delete them.
        let (mut store, discord) = store();
        let account = AccountKey { network: Network::Signal, account: "me".into() };
        let signal = Key::new(&account, "mara");
        store.upsert_conversation(&account, &ConversationRow::new("mara", ConversationKind::Direct, "Mara")).unwrap();
        let stored = KEEP_MESSAGES + 100;
        for n in 0..stored {
            let sent = NOW - i64::from(stored - n);
            store.ingest(&discord, &said(&n.to_string(), "line", sent), false).unwrap();
            store.ingest(&signal, &said(&n.to_string(), "line", sent), false).unwrap();
        }

        // Discord serves its messages again, so its oldest 100 went. Signal's all stay: no
        // request brings one of them back.
        assert_eq!(store.prune(NOW, KEEP_DAYS as u32).unwrap(), 100);
        for n in 0..stored {
            assert_eq!(store.message(&discord, &n.to_string()).unwrap().is_some(), n >= stored - KEEP_MESSAGES, "Discord message {n}");
            assert!(store.message(&signal, &n.to_string()).unwrap().is_some(), "Signal message {n} went");
        }
    }

    #[test]
    fn what_a_send_carried_is_kept_while_it_is_unsent() {
        let (mut store, key) = store();
        let with = protocol::Outgoing { silent: true, send_as: Some("sim2".into()), ..protocol::Outgoing::default() };
        let mut pending = said("c1", "hello", NOW);
        pending.state = SendState::Pending;
        store.ingest(&key, &pending, true).unwrap();
        store.keep_options(&key, "c1", &with).unwrap();
        assert_eq!(store.options(&key, "c1"), with);
        // Nothing kept reads as plain text, and a row goes once its message is no longer unsent.
        assert!(store.options(&key, "other").is_plain());
        store.prune(NOW, 90).unwrap();
        assert_eq!(store.options(&key, "c1"), with);
        pending.state = SendState::Sent;
        store.ingest(&key, &pending, false).unwrap();
        store.prune(NOW, 90).unwrap();
        assert!(store.options(&key, "c1").is_plain());
    }

    #[test]
    fn a_shorter_retention_is_counted_first_and_then_deletes_just_that() {
        let (mut store, key) = store();
        store.ingest(&key, &said("1", "five weeks old", NOW - 35 * 86_400), false).unwrap();
        store.ingest(&key, &said("2", "ten days old", NOW - 10 * 86_400), false).unwrap();
        store.ingest(&key, &said("3", "today", NOW - 60), false).unwrap();
        assert_eq!(store.prunable(NOW, 90).unwrap().0, 0);
        let (messages, bytes) = store.prunable(NOW, 7).unwrap();
        assert_eq!(messages, 2);
        assert!(bytes > 0);
        assert_eq!(store.prunable(NOW, 30).unwrap().0, 1);
        assert_eq!(store.prune(NOW, 30).unwrap(), 1);
        assert_eq!(store.prune(NOW, 7).unwrap(), 1);
        assert!(store.message(&key, "3").unwrap().is_some());
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tc-store-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("chat.sqlite")
    }

    #[test]
    fn settings_outlive_a_schema_change_and_sign_out_takes_only_that_accounts() {
        use protocol::settings::{account_scope, conversation_scope, VERSION};
        let path = scratch("settings");
        let mut store = Store::open(&path).unwrap();
        let (slack, discord) = (
            AccountKey { network: Network::Slack, account: "T1".into() },
            AccountKey { network: Network::Discord, account: "D1".into() },
        );
        store.set_setting("", "keep_days", Some("30")).unwrap();
        store.set_setting(&account_scope(&slack), "typing", Some("off")).unwrap();
        store.set_setting(&conversation_scope(&Key::new(&slack, "C1")), "sound", Some("chime")).unwrap();
        store.set_setting(&account_scope(&discord), "typing", Some("on")).unwrap();
        store.set_setting("", "keep_days", Some("7")).unwrap();
        let read = |store: &Store| -> Vec<(String, String, String)> {
            store.settings().unwrap().into_iter().map(|s| (s.scope, s.key, s.value)).collect()
        };
        assert!(read(&store).contains(&(String::new(), "keep_days".into(), "7".into())), "a second write replaces the first");
        assert!(read(&store).contains(&(String::new(), VERSION.into(), "1".into())));

        // A schema change drops the cache and keeps the user's choices.
        store.db.execute_batch("PRAGMA user_version = 1;").unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(read(&store).len(), 5);

        store.forget(&slack).unwrap();
        let left = read(&store);
        assert!(left.iter().all(|(scope, _, _)| !scope.contains(":slack:")), "{left:?}");
        assert!(left.iter().any(|(scope, _, _)| *scope == account_scope(&discord)));

        store.set_setting("", "keep_days", None).unwrap();
        assert!(!read(&store).iter().any(|(_, key, _)| key == "keep_days"), "reset to the default is no row");
        store.reset_settings().unwrap();
        assert_eq!(read(&store), [(String::new(), VERSION.to_owned(), "1".to_owned())]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_tiny_page_is_written_only_when_it_changed_outlives_a_schema_change_and_goes_at_sign_out() {
        let path = scratch("tiny-page");
        let mut store = Store::open(&path).unwrap();
        let (ours, other) = (
            AccountKey { network: Network::Tiny, account: "ada".into() },
            AccountKey { network: Network::Tiny, account: "bea".into() },
        );
        store.set_account(&ours, "one", "ada").unwrap();
        store.set_account(&other, "two", "bea").unwrap();
        assert_eq!(store.tiny_page(&ours).unwrap(), None);
        assert!(store.keep_tiny_page(&ours, "first").unwrap());
        assert!(!store.keep_tiny_page(&ours, "first").unwrap(), "an unchanged page is not written again");
        assert!(store.keep_tiny_page(&ours, "second").unwrap());
        assert!(store.keep_tiny_page(&other, "theirs").unwrap());

        store.db.execute_batch("PRAGMA user_version = 1;").unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.tiny_page(&ours).unwrap().as_deref(), Some("second"));

        store.forget(&ours).unwrap();
        assert_eq!(store.tiny_page(&ours).unwrap(), None);
        assert!(!store.keep_tiny_page(&ours, "late").unwrap(), "a read that ends after sign-out keeps nothing");
        assert_eq!(store.tiny_page(&ours).unwrap(), None);
        assert_eq!(store.tiny_page(&other).unwrap().as_deref(), Some("theirs"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_stored_notification_preview_survives_a_restart_unchanged() {
        let path = scratch("preview");
        {
            let mut store = Store::open(&path).unwrap();
            store.set_setting("", "preview", Some("full")).unwrap();
        }
        let store = Store::open(&path).unwrap();
        let rows: Vec<_> = store.settings().unwrap().into_iter().filter(|s| s.key == "preview").map(|s| s.value).collect();
        assert_eq!(rows, ["full"], "opening the store does not rewrite a choice");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_database_and_its_side_files_are_for_their_owner_alone() {
        let path = scratch("modes");
        let _ = Store::open(&path).unwrap();
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            let side = |suffix: &str| {
                let mut side = path.as_os_str().to_owned();
                side.push(suffix);
                std::path::PathBuf::from(side)
            };
            assert_eq!(mode(&path), 0o600);
            // A database an older build made wide is narrowed on the next start, with its logs.
            for file in [path.clone(), side("-wal"), side("-shm")] {
                if file.exists() {
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
                }
            }
            let store = Store::open(&path).unwrap();
            for file in [path.clone(), side("-wal"), side("-shm")] {
                if file.exists() {
                    assert_eq!(mode(&file), 0o600, "{}", file.display());
                }
            }
            // The log and the index SQLite makes while it runs follow the file.
            store.db.execute_batch("CREATE TABLE IF NOT EXISTS probe (x); INSERT INTO probe VALUES (1);").unwrap();
            for suffix in ["-wal", "-shm"] {
                assert!(side(suffix).exists(), "{suffix} exists while the store is open");
                assert_eq!(mode(&side(suffix)), 0o600, "{suffix}");
            }
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
    #[test]
    fn a_cache_from_before_the_voice_limit_column_is_rebuilt() {
        let path = scratch("voice-limit");
        let mut store = Store::open(&path).unwrap();
        store.set_setting("", "keep_days", Some("14")).unwrap();
        store
            .db
            .execute_batch(
                "DROP TABLE conversation;
                 CREATE TABLE conversation (
                     network TEXT NOT NULL,
                     account TEXT NOT NULL,
                     id TEXT NOT NULL,
                     PRIMARY KEY (network, account, id)
                 ) WITHOUT ROWID;
                 PRAGMA user_version = 5;",
            )
            .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let version: i32 = store.db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, SCHEMA);
        let mut info = store.db.prepare("PRAGMA table_info(conversation)").unwrap();
        let names: Vec<String> = info.query_map([], |row| row.get::<_, String>(1)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert!(names.iter().any(|name| name == "voice_limit"), "{names:?}");
        assert!(store.settings().unwrap().iter().any(|setting| setting.key == "keep_days" && setting.value == "14"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_installed_schema_8_cache_is_rebuilt_with_independent_preview_timers_and_keeps_settings() {
        let path = scratch("preview-expiry-shape");
        let mut store = Store::open(&path).unwrap();
        store.set_setting("", "keep_days", Some("14")).unwrap();
        store.db.execute_batch(
            "DROP INDEX conversation_preview_expires;
             ALTER TABLE conversation DROP COLUMN preview_expires;
             DROP INDEX message_expires;
             ALTER TABLE message DROP COLUMN expires;
             PRAGMA user_version = 8;"
        ).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert!(store.settings().unwrap().iter().any(|setting| setting.key == "keep_days" && setting.value == "14"));
        let account = AccountKey { network: Network::Telegram, account: "me".into() };
        let key = Key::new(&account, "forum");
        store.upsert_conversation(&account, &ConversationRow::new("forum", ConversationKind::Group, "Forum")).unwrap();
        store.set_preview(&key, &PreviewLine { id: "41".into(), text: "temporary".into(), sent: NOW, expires_at: Some(NOW + 10), ..PreviewLine::default() }).unwrap();
        assert_eq!(store.until_expiry(NOW).unwrap(), Some(Duration::from_secs(10)));
        assert_eq!(store.expire(NOW + 10).unwrap(), [key]);
        drop(store);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// v0.2.56 wrote schema 8. The steps to 9 and 10 only added columns, and the opened
    /// text lives in this file. A later client has to keep those rows.
    #[test]
    fn opening_a_schema_8_cache_keeps_messages_already_opened() {
        let path = scratch("keep-schema-8");
        let account = AccountKey { network: Network::Telegram, account: "me".into() };
        let key = Key::new(&account, "dm");
        {
            let mut store = Store::open(&path).unwrap();
            store.upsert_conversation(&account, &ConversationRow::new("dm", ConversationKind::Direct, "Ada")).unwrap();
            store.ingest(&key, &said("m1", "still here", NOW), false).unwrap();
            store
                .db
                .execute_batch(
                    "DROP INDEX IF EXISTS conversation_preview_expires;
                     ALTER TABLE conversation DROP COLUMN preview_expires;
                     DROP INDEX IF EXISTS message_expires;
                     ALTER TABLE message DROP COLUMN expires;
                     ALTER TABLE message DROP COLUMN seq;
                     PRAGMA user_version = 8;",
                )
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let text = store.message(&key, "m1").unwrap().map(|message| message.text);
        assert_eq!(text.as_deref(), Some("still here"), "a client update must not blank a chat it already opened");
        let version: i32 = store.db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, SCHEMA);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// v0.2.57 wrote schema 9. Schema 10 only adds the post order. The words stay.
    #[test]
    fn opening_a_schema_9_cache_keeps_messages_already_opened() {
        let path = scratch("keep-schema-9");
        let account = AccountKey { network: Network::Telegram, account: "me".into() };
        let key = Key::new(&account, "dm");
        {
            let mut store = Store::open(&path).unwrap();
            store.upsert_conversation(&account, &ConversationRow::new("dm", ConversationKind::Direct, "Ada")).unwrap();
            store.ingest(&key, &said("m1", "still here", NOW), false).unwrap();
            store.db.execute_batch("ALTER TABLE message DROP COLUMN seq; PRAGMA user_version = 9;").unwrap();
        }
        let store = Store::open(&path).unwrap();
        let text = store.message(&key, "m1").unwrap().map(|message| message.text);
        assert_eq!(text.as_deref(), Some("still here"), "adding the sequence column must not blank a chat");
        let version: i32 = store.db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, SCHEMA);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_cache_shaped_for_another_version_7_is_rebuilt() {
        // Two builds both called their layout version 7: main's (with `encryption`, without
        // `icon`) and the forum-topics pass's (with `icon`, without `encryption`). A cache from
        // either opens empty here and is refilled by the networks, with today's shape.
        let path = scratch("topic-icon-shape");
        let mut store = Store::open(&path).unwrap();
        store.set_setting("", "keep_days", Some("14")).unwrap();
        store
            .db
            .execute_batch(
                "DROP TABLE conversation;
                 CREATE TABLE conversation (
                     network TEXT NOT NULL,
                     account TEXT NOT NULL,
                     id TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     title TEXT NOT NULL,
                     space TEXT NOT NULL DEFAULT '',
                     position INTEGER NOT NULL DEFAULT 0,
                     avatar TEXT NOT NULL DEFAULT '',
                     peer TEXT NOT NULL DEFAULT '',
                     archived INTEGER NOT NULL DEFAULT 0,
                     icon INTEGER,
                     PRIMARY KEY (network, account, id)
                 ) WITHOUT ROWID;
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let version: i32 = store.db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, SCHEMA);
        let names: Vec<String> = {
            let mut info = store.db.prepare("PRAGMA table_info(conversation)").unwrap();
            info.query_map([], |row| row.get::<_, String>(1)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        assert!(names.iter().any(|name| name == "icon"), "{names:?}");
        assert!(names.iter().any(|name| name == "encryption"), "{names:?}");
        assert!(store.settings().unwrap().iter().any(|setting| setting.key == "keep_days" && setting.value == "14"));
        // Reads on the rebuilt shape answer, and a row lands whole.
        let account = AccountKey { network: Network::Telegram, account: "me".into() };
        let key = Key::new(&account, "c1");
        store.upsert_conversation(&account, &ConversationRow::new("c1", ConversationKind::Group, "Test")).unwrap();
        let row = store.conversation(&key).unwrap().expect("the row reads back");
        assert_eq!(row.title, "Test");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn clearing_the_cache_takes_messages_and_files_and_leaves_drafts_and_rows() {
        let path = scratch("clear");
        let mut store = Store::open(&path).unwrap();
        let account = AccountKey { network: Network::Discord, account: "me".into() };
        store.upsert_conversation(&account, &ConversationRow::new("general", ConversationKind::Channel, "#general")).unwrap();
        let key = Key::new(&account, "general");
        store.ingest(&key, &said("1", "hello", NOW), false).unwrap();
        store.set_draft(&key, "half a thought").unwrap();
        store.clear_cache().unwrap();
        assert!(store.message(&key, "1").unwrap().is_none());
        let row = store.conversation(&key).unwrap().expect("the conversation stays");
        assert_eq!(row.draft, "half a thought");
        assert_eq!(store.media_bytes().unwrap(), 0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn page_after_resolves_replaced_pending_client_id_anchor() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let account = AccountKey { network: Network::Discord, account: "me".into() };
        store.upsert_conversation(&account, &ConversationRow::new("c1", ConversationKind::Direct, "Ada")).unwrap();
        let key = Key::new(&account, "c1");

        store.ingest(&key, &said("m1", "earlier", NOW - 20), false).unwrap();
        let mut pending = said("cid-99", "my reply", NOW - 10);
        pending.outgoing = true;
        pending.state = SendState::Pending;
        pending.client_id = Some("cid-99".into());
        store.ingest(&key, &pending, true).unwrap();

        // Server echoes the message under its real id, replacing the pending row.
        let mut settled = said("srv-100", "my reply", NOW - 9);
        settled.outgoing = true;
        settled.state = SendState::Sent;
        settled.client_id = Some("cid-99".into());
        store.ingest(&key, &settled, true).unwrap();
        store.ingest(&key, &said("srv-101", "afterwards", NOW - 5), false).unwrap();

        // A scrolled-up pane polling Page::After using the old pending id must receive the
        // replacement row inclusive plus newer messages instead of an empty page.
        let page = store
            .messages(&key, &Page::After { id: "cid-99".into() }, 20, NOW)
            .unwrap()
            .expect("conversation exists");
        let ids: Vec<&str> = page.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["srv-100", "srv-101"]);
    }

    #[test]
    fn fail_pending_excluding_skips_active_uploads_and_fails_inactive_rows() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let account = AccountKey { network: Network::Slack, account: "T1".into() };
        store.upsert_conversation(&account, &ConversationRow::new("c1", ConversationKind::Direct, "Ada")).unwrap();
        let key = Key::new(&account, "c1");

        let mut active_upload = said("up-1", "big video", NOW - 120);
        active_upload.outgoing = true;
        active_upload.state = SendState::Pending;
        active_upload.client_id = Some("up-1".into());
        store.ingest(&key, &active_upload, true).unwrap();

        let mut stuck_send = said("msg-2", "dropped text", NOW - 120);
        stuck_send.outgoing = true;
        stuck_send.state = SendState::Pending;
        stuck_send.client_id = Some("msg-2".into());
        store.ingest(&key, &stuck_send, true).unwrap();

        let touched = store
            .fail_pending_excluding(NOW - 60, "The network did not answer.", |acct, cid| {
                acct == &account && cid == "up-1"
            })
            .unwrap();
        assert_eq!(touched, vec![key.clone()]);

        let still_pending = store.message(&key, "up-1").unwrap().unwrap();
        assert_eq!(still_pending.state, SendState::Pending);

        let failed = store.message(&key, "msg-2").unwrap().unwrap();
        assert!(matches!(failed.state, SendState::Failed { .. }));
    }

    #[test]
    fn a_send_dated_in_the_future_is_scheduled_and_is_not_handed_off_on_connect() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let account = AccountKey { network: Network::Messages, account: "phone".into() };
        store.upsert_conversation(&account, &ConversationRow::new("c1", ConversationKind::Direct, "Ada")).unwrap();
        let key = Key::new(&account, "c1");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        for (id, sent) in [("offline", now - 30), ("tomorrow", now + 86_400)] {
            let mut waiting = said(id, "text", sent);
            waiting.outgoing = true;
            waiting.state = SendState::Pending;
            waiting.waiting = true;
            waiting.client_id = Some(id.into());
            store.ingest(&key, &waiting, true).unwrap();
        }
        let queued: Vec<String> = store.queued(&account).unwrap().into_iter().map(|(_, message)| message.id).collect();
        assert_eq!(queued, ["offline"]);
    }

    #[test]
    fn rename_senders_clips_names_and_rewrites_across_batches() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let account = AccountKey { network: Network::Mattermost, account: "mm.test-u1".into() };
        store.upsert_conversation(&account, &ConversationRow::new("c1", ConversationKind::Channel, "Town")).unwrap();
        let key = Key::new(&account, "c1");
        // Insert > 500 rows so keyset batching runs at least two batches.
        for i in 0..520 {
            let mut msg = said(&format!("m{i:04}"), "hi", NOW - 1000 + i);
            msg.sender.id = "u2".into();
            msg.sender.name = "Old Name".into();
            store.ingest(&key, &msg, false).unwrap();
        }
        let long_name = "A".repeat(300);
        let names = HashMap::from([("u2".to_owned(), long_name)]);
        let touched = store.rename_senders(&account, &names).unwrap();
        assert_eq!(touched, vec!["c1".to_owned()]);
        let first = store.message(&key, "m0000").unwrap().unwrap();
        let last = store.message(&key, "m0519").unwrap().unwrap();
        assert_eq!(first.sender.name.chars().count(), 200);
        assert_eq!(last.sender.name.chars().count(), 200);
        assert_eq!(first.sender.name, last.sender.name);
    }
}
