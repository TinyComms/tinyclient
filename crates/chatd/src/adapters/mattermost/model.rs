//! What Mattermost's JSON says, read tolerantly (a missing or null field is empty), and turned
//! into the rows and messages chatd stores.

use crate::store::{ConversationRow, PersonRow};
use protocol::{Attachment, ConversationKind, MediaFile, MediaKind, Message, MessageKind, Reaction, ThreadSummary};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::HashMap;

/// Mattermost sends `null` where a list is empty.
fn list<'de, D: Deserializer<'de>, T: Deserialize<'de>>(from: D) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(from)?.unwrap_or_default())
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Team {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub delete_at: i64,
}

impl Team {
    pub(super) fn title(&self) -> &str {
        if self.display_name.is_empty() { &self.name } else { &self.display_name }
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Chan {
    pub id: String,
    #[serde(default)]
    pub team_id: String,
    /// `O` public, `P` private, `D` direct, `G` group.
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub delete_at: i64,
    #[serde(default)]
    pub total_msg_count: i64,
    /// Posts that are roots, without thread replies (Collapsed Reply Threads servers).
    #[serde(default)]
    pub total_msg_count_root: Option<i64>,
    #[serde(default)]
    pub last_post_at: i64,
}

impl Chan {
    /// The other person of a direct channel, whose name is `idA__idB`.
    pub(super) fn peer(&self, me: &str) -> Option<String> {
        if self.kind != "D" {
            return None;
        }
        let (a, b) = self.name.split_once("__")?;
        let other = if a == me { b } else { a };
        super::safe_id(other).then(|| other.to_owned())
    }

    /// Unread posts in the channel. With Collapsed Reply Threads, replies live in their own
    /// threads and are not channel unread: use the root counters so a thread reply does not leave
    /// a dot on a channel with no way to open the thread it came from.
    pub(super) fn unread(&self, member: &Member) -> i64 {
        match (self.total_msg_count_root, member.msg_count_root) {
            (Some(total), Some(read)) => total.saturating_sub(read),
            _ => self.total_msg_count.saturating_sub(member.msg_count),
        }
    }

    /// Whether the member has read every root post in the channel.
    pub(super) fn caught_up(&self, member: &Member) -> bool {
        match (self.total_msg_count_root, member.msg_count_root) {
            (Some(total), Some(read)) => read >= total,
            _ => member.msg_count >= self.total_msg_count,
        }
    }

    /// The channel and member brought up to the latest copy either holds, as a view of it lands.
    pub(super) fn viewed(&mut self, member: &mut Member) {
        match (self.total_msg_count_root, member.msg_count_root) {
            (Some(total), Some(read)) => {
                let total = total.max(read);
                self.total_msg_count_root = Some(total);
                member.msg_count_root = Some(total);
            }
            _ => {
                self.total_msg_count = self.total_msg_count.max(member.msg_count);
                member.msg_count = self.total_msg_count;
            }
        }
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Member {
    pub channel_id: String,
    #[serde(default)]
    pub msg_count: i64,
    /// Root posts this member has viewed (Collapsed Reply Threads servers).
    #[serde(default)]
    pub msg_count_root: Option<i64>,
    #[serde(default)]
    pub mention_count: i64,
    #[serde(default)]
    pub notify_props: Value,
}

impl Member {
    /// "Mention only" is how Mattermost mutes a channel's unread dot.
    pub(super) fn muted(&self) -> bool {
        self.notify_props["mark_unread"] == "mention"
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct User {
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub last_name: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub is_bot: bool,
    /// When the picture last changed, in milliseconds. It is in the file's id, so a new one is
    /// fetched.
    #[serde(default)]
    pub last_picture_update: i64,
}

impl User {
    /// The picture. Mattermost makes one with the first letter for someone who set none.
    pub(super) fn avatar(&self) -> MediaFile {
        MediaFile { width: 128, height: 128, ..MediaFile::new(format!("avatar:{}:{}", self.id, self.last_picture_update), MediaKind::Avatar) }
    }

    /// The name people go by: the full name, else the nickname, else the handle.
    pub(super) fn display(&self) -> String {
        let full = format!("{} {}", self.first_name, self.last_name).trim().to_owned();
        [full, self.nickname.clone(), self.username.clone()].into_iter().find(|name| !name.is_empty()).unwrap_or_default()
    }

    /// What the user chose to call people: the user name, or the full name.
    pub(super) fn label(&self, usernames: bool) -> String {
        if usernames && !self.username.is_empty() {
            self.username.clone()
        } else {
            self.display()
        }
    }

    pub(super) fn person(&self, usernames: bool) -> PersonRow {
        PersonRow {
            id: self.id.clone(),
            name: self.label(usernames),
            handle: format!("@{}", self.username),
            avatar: Some(self.avatar().id),
            bot: self.is_bot,
            ..PersonRow::default()
        }
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Reacted {
    pub user_id: String,
    pub post_id: String,
    pub emoji_name: String,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct File {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// The server made a smaller picture (`/preview`).
    #[serde(default)]
    pub has_preview_image: bool,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Meta {
    #[serde(default, deserialize_with = "list")]
    pub reactions: Vec<Reacted>,
    #[serde(default, deserialize_with = "list")]
    pub files: Vec<File>,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Post {
    pub id: String,
    #[serde(default)]
    pub create_at: i64,
    #[serde(default)]
    pub edit_at: i64,
    #[serde(default)]
    pub delete_at: i64,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub root_id: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub pending_post_id: String,
    /// How many replies a root post has. A reply has none.
    #[serde(default)]
    pub reply_count: u32,
    /// When the last reply came, in milliseconds. Only servers with collapsed threads say.
    #[serde(default)]
    pub last_reply_at: i64,
    /// Who wrote in the thread, the last to speak at the end. Only with collapsed threads.
    #[serde(default, deserialize_with = "list")]
    pub participants: Vec<Participant>,
    #[serde(default)]
    pub metadata: Meta,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Participant {
    #[serde(default)]
    pub id: String,
}

impl Post {
    /// A reply, which lives in its thread and not in the channel's list.
    pub(super) fn is_reply(&self) -> bool {
        !self.root_id.is_empty()
    }

    /// The conversation this post is shown in: its channel, or its thread.
    pub(super) fn home(&self) -> String {
        if self.is_reply() { super::thread_id(&self.channel_id, &self.root_id) } else { self.channel_id.clone() }
    }
}

/// One page of posts: newest first, with the roots of replies it holds.
#[derive(Deserialize, Default, Debug)]
pub(super) struct Page {
    #[serde(default, deserialize_with = "list")]
    pub order: Vec<String>,
    #[serde(default)]
    pub posts: HashMap<String, Post>,
}

impl Page {
    /// The page's posts, oldest first.
    pub(super) fn oldest_first(&self) -> Vec<&Post> {
        self.order
            .iter()
            .rev()
            .filter_map(|id| self.posts.get(id))
            .filter(|post| post.delete_at == 0 && super::safe_id(&post.id))
            .collect()
    }
}

/// Who is who, as the messages need it.
pub(super) struct Cast<'a> {
    pub me: &'a str,
    pub my_handle: &'a str,
    pub name_of: &'a dyn Fn(&str) -> String,
    /// `https://host/api/v4`, where the files are.
    pub api: &'a str,
    /// The picture of a custom emoji by its name, or `None` for a name that is not one.
    pub emoji: &'a dyn Fn(&str) -> Option<MediaFile>,
    /// A person's picture, for a person already known.
    pub avatar: &'a dyn Fn(&str) -> Option<MediaFile>,
}

/// What a post's files and pictures came to: each with the address it is fetched from.
#[derive(Default)]
pub(super) struct Files {
    pub files: Vec<(MediaFile, String)>,
}

/// A post's file as an attachment. Every address is on the server and is fetched with the session.
fn attachment(file: &File, api: &str, found: &mut Files) -> Attachment {
    let kind = match file.mime_type.as_str() {
        "image/gif" => MediaKind::Gif,
        mime if mime.starts_with("image/") => MediaKind::Image,
        mime if mime.starts_with("video/") => MediaKind::Video,
        mime if mime.starts_with("audio/") => MediaKind::Audio,
        _ => MediaKind::File,
    };
    let whole = MediaFile { width: file.width, height: file.height, bytes: file.size, ..MediaFile::new(format!("file:{}", file.id), kind) };
    found.files.push((whole.clone(), format!("{api}/files/{}", file.id)));
    let longest = file.width.max(file.height);
    // A picture is drawn in the row from a smaller copy when the server made one: the preview is
    // 1024 wide at most. A small one, or a GIF that has to move, is drawn from itself.
    let thumb = match kind {
        MediaKind::Image if file.has_preview_image && longest > PREVIEW => {
            let (width, height) = if file.width >= file.height {
                (PREVIEW, (u64::from(file.height) * u64::from(PREVIEW) / u64::from(file.width.max(1))) as u32)
            } else {
                ((u64::from(file.width) * u64::from(PREVIEW) / u64::from(file.height.max(1))) as u32, PREVIEW)
            };
            let preview = MediaFile { width, height, ..MediaFile::new(format!("preview:{}", file.id), MediaKind::Image) };
            found.files.push((preview.clone(), format!("{api}/files/{}/preview", file.id)));
            Some(preview)
        }
        MediaKind::Image | MediaKind::Gif => Some(whole.clone()),
        _ => None,
    };
    let mut attached = Attachment::new(if file.name.is_empty() { "untitled" } else { &file.name }, whole);
    attached.thumb = thumb;
    attached.mime = file.mime_type.clone();
    attached
}

/// The longest side of the server's preview of a picture.
const PREVIEW: u32 = 1024;

/// `@handle` as a word, or a broadcast, in `text`.
fn names_me(text: &str, handle: &str) -> bool {
    let mention = |word: &str| {
        text.match_indices(&format!("@{word}")).any(|(at, found)| {
            let before = text[..at].chars().next_back();
            let after = text[at + found.len()..].chars().next();
            !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(|c| c.is_alphanumeric() || "_.-".contains(c))
        })
    };
    (!handle.is_empty() && mention(handle)) || ["all", "channel", "here"].into_iter().any(mention)
}

pub(super) fn message(post: &Post, cast: &Cast, direct: bool, found: &mut Files) -> Message {
    let outgoing = post.user_id == cast.me;
    let (text, spans) = super::markdown::read(&post.message, cast.emoji);
    let name = (cast.name_of)(&post.user_id);
    let sent = post.create_at.div_euclid(1000);
    let mut message = Message::plain(post.id.clone(), name, text, sent, outgoing);
    message.sender.id = post.user_id.clone();
    message.sender.avatar = (cast.avatar)(&post.user_id);
    message.attachments = post.metadata.files.iter().filter(|file| super::safe_id(&file.id)).map(|file| attachment(file, cast.api, found)).collect();
    message.sent_subsec_millis = post.create_at.rem_euclid(1000) as u32;
    message.spans = spans;
    message.edited = post.edit_at > 0;
    message.edited_at = (post.edit_at > 0).then_some(post.edit_at.div_euclid(1000));
    message.mentions_me = !outgoing && (direct || names_me(&post.message, cast.my_handle));
    if post.kind.starts_with("system_") {
        message.kind = MessageKind::System;
    }
    // The nonce we posted with comes back on the post and on its echo: it names the pending row.
    if let Some(client) = post.pending_post_id.strip_prefix(&format!("{}:", cast.me)).filter(|_| outgoing) {
        message.client_id = Some(client.to_owned());
    }
    // A root with replies says how many, and opens them in the pane beside the channel.
    if !post.is_reply() && post.reply_count > 0 {
        let last = if post.last_reply_at > 0 { post.last_reply_at.div_euclid(1000) } else { sent };
        message.thread = Some(ThreadSummary { id: super::thread_id(&post.channel_id, &post.id), replies: post.reply_count, last, participants: Vec::new(), unread: 0 });
    }
    message.reactions = reactions(&post.metadata.reactions, cast.me, cast.emoji);
    message
}

/// Each emoji once, in the order first used, with who used it.
pub(super) fn reactions(all: &[Reacted], me: &str, custom: &dyn Fn(&str) -> Option<MediaFile>) -> Vec<Reaction> {
    let mut out: Vec<Reaction> = Vec::new();
    for reacted in all {
        if !super::safe_emoji_name(&reacted.emoji_name) {
            continue;
        }
        let standard = super::super::slack::emoji::standard(&reacted.emoji_name);
        let file = if standard.is_none() { custom(&reacted.emoji_name) } else { None };
        let emoji = standard.unwrap_or_else(|| format!(":{}:", reacted.emoji_name));
        let at = match out.iter().position(|reaction| reaction.emoji == emoji) {
            Some(at) => at,
            None => {
                out.push(Reaction { emoji, file, ..Reaction::default() });
                out.len() - 1
            }
        };
        out[at].count += 1;
        out[at].mine |= reacted.user_id == me;
        out[at].who.push(reacted.user_id.clone());
    }
    out
}

/// A conversation's row. `space` and `group` say where it sits in the tree.
pub(super) fn row(chan: &Chan, me: &str, name_of: &dyn Fn(&str) -> String, space: &str, group: &str, position: i32) -> ConversationRow {
    let kind = match chan.kind.as_str() {
        "D" => ConversationKind::Direct,
        "G" => ConversationKind::Group,
        _ => ConversationKind::Channel,
    };
    let peer = chan.peer(me);
    let title = match &peer {
        Some(peer) => name_of(peer),
        None if chan.display_name.is_empty() => chan.name.clone(),
        None => chan.display_name.clone(),
    };
    let mut row = ConversationRow::new(chan.id.clone(), kind, title);
    row.space = Some(space.to_owned());
    row.group = Some(group.to_owned());
    row.position = position;
    row.peer = peer;
    row.private = chan.kind == "P";
    row.topic = [&chan.header, &chan.purpose].into_iter().find(|words| !words.is_empty()).map(|words| words.chars().take(300).collect()).unwrap_or_default();
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn name_of(id: &str) -> String {
        match id {
            "u1" => "Sam Rivers".to_owned(),
            "u2" => "Robin Vale".to_owned(),
            other => other.to_owned(),
        }
    }

    fn no_emoji(_: &str) -> Option<MediaFile> {
        None
    }

    fn cast() -> Cast<'static> {
        Cast { me: "u1", my_handle: "sam", name_of: &name_of, api: "https://mm.example/api/v4", emoji: &no_emoji, avatar: &no_emoji }
    }

    fn make(post: &Post, direct: bool) -> Message {
        message(post, &cast(), direct, &mut Files::default())
    }

    #[test]
    fn a_post_with_null_lists_and_missing_fields_still_reads() {
        let post: Post = serde_json::from_value(json!({
            "id": "p1", "create_at": 1_700_000_000_123_i64, "user_id": "u2", "channel_id": "c1",
            "message": "hi **all**", "metadata": {"reactions": null}
        }))
        .unwrap();
        let message = make(&post, false);
        assert_eq!((message.sent, message.sent_subsec_millis), (1_700_000_000, 123));
        assert_eq!((message.text.as_str(), message.sender.name.as_str()), ("hi all", "Robin Vale"));
        assert!(!message.outgoing && !message.edited && message.reactions.is_empty());
    }

    #[test]
    fn mentions_are_words_and_broadcasts_count() {
        assert!(names_me("hey @sam, look", "sam") && names_me("@here now", "sam") && names_me("@channel", ""));
        assert!(!names_me("email sam@example.test", "sam") && !names_me("@samantha", "sam"));
        let post = Post { id: "p".into(), user_id: "u2".into(), message: "ping @sam".into(), ..Post::default() };
        assert!(make(&post, false).mentions_me);
        let mine = Post { user_id: "u1".into(), ..post.clone() };
        assert!(!make(&mine, false).mentions_me, "never my own");
        let plain = Post { message: "no".into(), ..post };
        assert!(make(&plain, true).mentions_me, "everything in a direct chat names me");
    }

    #[test]
    fn our_own_nonce_comes_back_as_the_client_id() {
        let post = Post { id: "p".into(), user_id: "u1".into(), pending_post_id: "u1:client-7".into(), ..Post::default() };
        assert_eq!(make(&post, false).client_id.as_deref(), Some("client-7"));
        let theirs = Post { user_id: "u2".into(), ..post };
        assert_eq!(make(&theirs, false).client_id, None);
    }

    #[test]
    fn reactions_group_by_emoji_and_know_which_are_mine() {
        let used = |who: &str, emoji: &str| Reacted { user_id: who.into(), post_id: "p".into(), emoji_name: emoji.into() };
        let all = [used("u2", "+1"), used("u1", "+1"), used("u2", "my_custom")];
        let grouped = reactions(&all, "u1", &|name: &str| (name == "my_custom").then(|| MediaFile::new("emoji:my_custom:e9", MediaKind::Emoji)));
        assert_eq!(grouped.len(), 2);
        assert_eq!((grouped[0].count, grouped[0].mine, grouped[0].who.len()), (2, true, 2));
        assert_eq!((grouped[1].emoji.as_str(), grouped[1].mine), (":my_custom:", false));
    }

    #[test]
    fn a_root_says_how_many_replies_it_has_and_a_reply_is_in_its_thread() {
        let root = Post { id: "r".into(), channel_id: "c".into(), user_id: "u2".into(), message: "start".into(), reply_count: 3, last_reply_at: 1_760_000_900_000, ..Post::default() };
        let thread = make(&root, false).thread.expect("a root with replies opens a thread");
        assert_eq!((thread.id.as_str(), thread.replies, thread.last), ("c:r", 3, 1_760_000_900));
        assert_eq!(root.home(), "c");
        let alone = Post { reply_count: 0, ..root.clone() };
        assert!(make(&alone, false).thread.is_none(), "no replies, no thread chip");
        let reply = Post { id: "p".into(), channel_id: "c".into(), root_id: "r".into(), user_id: "u1".into(), message: "ok".into(), ..Post::default() };
        let message = make(&reply, false);
        assert!(reply.is_reply() && message.thread.is_none() && message.reply_to.is_none());
        assert_eq!(reply.home(), "c:r", "a reply is shown in its thread, not in the channel");
    }

    #[test]
    fn a_thread_reply_does_not_make_its_channel_unread() {
        let mut chan: Chan = serde_json::from_value(json!({
            "id": "c", "total_msg_count": 9, "total_msg_count_root": 7
        }))
        .unwrap();
        let mut member: Member = serde_json::from_value(json!({
            "channel_id": "c", "msg_count": 9, "msg_count_root": 7
        }))
        .unwrap();
        assert_eq!(chan.unread(&member), 0, "both thread replies are read; the channel has nothing unread");
        assert!(chan.caught_up(&member));

        // A new root post is channel unread; a new thread reply is not.
        let mut member_behind: Member = serde_json::from_value(json!({
            "channel_id": "c", "msg_count": 9, "msg_count_root": 6
        }))
        .unwrap();
        assert_eq!(chan.unread(&member_behind), 1);
        assert!(!chan.caught_up(&member_behind));

        // A server without Collapsed Reply Threads still reports all posts.
        let old_chan: Chan = serde_json::from_value(json!({"id": "c", "total_msg_count": 5})).unwrap();
        let old_member: Member = serde_json::from_value(json!({"channel_id": "c", "msg_count": 4})).unwrap();
        assert_eq!(old_chan.unread(&old_member), 1);

        // Viewing catches the member's root counter up.
        chan.viewed(&mut member_behind);
        assert_eq!((member_behind.msg_count_root, chan.unread(&member_behind)), (Some(7), 0));
    }

    fn with_file(file: File) -> Post {
        Post { id: "p".into(), user_id: "u2".into(), metadata: Meta { files: vec![file], ..Meta::default() }, ..Post::default() }
    }

    #[test]
    fn a_big_picture_is_drawn_from_the_servers_preview_and_opens_whole() {
        let file = File { id: "f1".into(), name: "trail.jpg".into(), size: 3_000_000, mime_type: "image/jpeg".into(), width: 4000, height: 3000, has_preview_image: true };
        let mut found = Files::default();
        let message = message(&with_file(file), &cast(), false, &mut found);
        let shown = &message.attachments[0];
        assert_eq!((shown.name.as_str(), shown.mime.as_str(), shown.file.id.as_str(), shown.file.kind), ("trail.jpg", "image/jpeg", "file:f1", MediaKind::Image));
        assert_eq!((shown.file.width, shown.file.height, shown.file.bytes), (4000, 3000, 3_000_000));
        let thumb = shown.thumb.as_ref().expect("a preview to draw from");
        assert_eq!((thumb.id.as_str(), thumb.width, thumb.height), ("preview:f1", 1024, 768));
        let addresses: Vec<&str> = found.files.iter().map(|(_, url)| url.as_str()).collect();
        assert_eq!(addresses, ["https://mm.example/api/v4/files/f1", "https://mm.example/api/v4/files/f1/preview"]);
    }

    #[test]
    fn a_small_picture_a_gif_and_a_plain_file_each_come_as_what_they_are() {
        let make_file = |id: &str, mime: &str, width: u32, preview: bool| File { id: id.into(), name: format!("{id}.x"), size: 10, mime_type: mime.into(), width, height: width, has_preview_image: preview };
        let small = make(&with_file(make_file("a", "image/png", 300, true)), false);
        assert_eq!(small.attachments[0].thumb.as_ref().unwrap().id, "file:a", "small enough to draw from itself");
        let gif = make(&with_file(make_file("b", "image/gif", 2000, true)), false);
        assert_eq!((gif.attachments[0].file.kind, gif.attachments[0].thumb.as_ref().unwrap().id.as_str()), (MediaKind::Gif, "file:b"));
        let pdf = make(&with_file(make_file("c", "application/pdf", 0, false)), false);
        assert_eq!((pdf.attachments[0].file.kind, pdf.attachments[0].thumb.is_none()), (MediaKind::File, true));
        let none = Post { id: "p".into(), metadata: Meta { files: vec![File::default()], ..Meta::default() }, ..Post::default() };
        assert!(make(&none, false).attachments.is_empty(), "a file with no id is not one");
    }

    #[test]
    fn a_custom_emoji_reaction_carries_its_picture_and_a_standard_one_does_not() {
        let used = |emoji: &str| Reacted { user_id: "u2".into(), post_id: "p".into(), emoji_name: emoji.into() };
        let custom = |name: &str| (name == "my_custom").then(|| MediaFile::new("emoji:my_custom:e9", MediaKind::Emoji));
        let both = reactions(&[used("+1"), used("my_custom")], "u1", &custom);
        assert!(both[0].file.is_none());
        assert_eq!((both[1].emoji.as_str(), both[1].file.as_ref().map(|f| f.id.as_str())), (":my_custom:", Some("emoji:my_custom:e9")));
    }

    #[test]
    fn the_sender_wears_their_picture_when_one_is_known() {
        let wears = |id: &str| (id == "u2").then(|| MediaFile::new("avatar:u2:5", MediaKind::Avatar));
        let cast = Cast { avatar: &wears, ..cast() };
        let post = Post { id: "p".into(), user_id: "u2".into(), ..Post::default() };
        let message = message(&post, &cast, false, &mut Files::default());
        assert_eq!(message.sender.avatar.map(|file| file.id), Some("avatar:u2:5".to_owned()));
    }

    #[test]
    fn a_direct_channel_is_titled_by_the_other_person_and_a_channel_by_its_name() {
        let direct = Chan { id: "d".into(), kind: "D".into(), name: "u1__u2".into(), ..Chan::default() };
        let chat = row(&direct, "u1", &name_of, "s", "g", 0);
        assert_eq!((chat.title.as_str(), chat.kind, chat.peer.as_deref()), ("Robin Vale", ConversationKind::Direct, Some("u2")));
        let private = Chan { id: "c".into(), kind: "P".into(), name: "ops".into(), display_name: "Ops".into(), purpose: "Run it".into(), ..Chan::default() };
        let channel = row(&private, "u1", &name_of, "s", "g", 3);
        assert_eq!((channel.title.as_str(), channel.private, channel.topic.as_str(), channel.position), ("Ops", true, "Run it", 3));
    }

    #[test]
    fn a_page_reads_oldest_first_and_leaves_out_deleted_posts() {
        let page: Page = serde_json::from_value(json!({
            "order": ["c", "b", "a"],
            "posts": {"a": {"id": "a"}, "b": {"id": "b", "delete_at": 5}, "c": {"id": "c"}}
        }))
        .unwrap();
        let ids: Vec<&str> = page.oldest_first().iter().map(|post| post.id.as_str()).collect();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn unsafe_file_ids_emoji_names_and_negative_timestamps_are_handled_safely() {
        let bad_file = File { id: "../secret".into(), name: "x.png".into(), mime_type: "image/png".into(), ..File::default() };
        let mut found = Files::default();
        let post = Post {
            id: "p1".into(),
            user_id: "u2".into(),
            create_at: -1,
            metadata: Meta {
                files: vec![bad_file],
                reactions: vec![
                    Reacted { user_id: "u2".into(), post_id: "p1".into(), emoji_name: "../evil".into() },
                    Reacted { user_id: "u2".into(), post_id: "p1".into(), emoji_name: "+1".into() },
                ],
            },
            ..Post::default()
        };
        let msg = message(&post, &cast(), false, &mut found);
        assert!(msg.attachments.is_empty(), "unsafe file id must be dropped");
        assert!(found.files.is_empty(), "unsafe file url must not be recorded");
        assert_eq!(msg.reactions.len(), 1, "unsafe reaction emoji name must be dropped");
        assert_eq!((msg.sent, msg.sent_subsec_millis), (-1, 999), "negative create_at must not wrap subsec millis");
    }
}
