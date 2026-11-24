//! What Mattermost's JSON says, read tolerantly (a missing or null field is empty), and turned
//! into the rows and messages chatd stores.

use crate::store::{ConversationRow, PersonRow};
use protocol::{ConversationKind, Message, MessageKind, Reaction, ReplyTo};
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
        Some(if a == me { b } else { a }.to_owned())
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
pub(super) struct Member {
    pub channel_id: String,
    #[serde(default)]
    pub msg_count: i64,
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
}

impl User {
    /// The name people go by: the full name, else the nickname, else the handle.
    pub(super) fn display(&self) -> String {
        let full = format!("{} {}", self.first_name, self.last_name).trim().to_owned();
        [full, self.nickname.clone(), self.username.clone()].into_iter().find(|name| !name.is_empty()).unwrap_or_default()
    }

    pub(super) fn person(&self) -> PersonRow {
        PersonRow {
            id: self.id.clone(),
            name: self.display(),
            handle: format!("@{}", self.username),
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
    pub name: String,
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
    #[serde(default)]
    pub metadata: Meta,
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
        self.order.iter().rev().filter_map(|id| self.posts.get(id)).filter(|post| post.delete_at == 0).collect()
    }
}

/// Who is who, as the messages need it.
pub(super) struct Cast<'a> {
    pub me: &'a str,
    pub my_handle: &'a str,
    pub name_of: &'a dyn Fn(&str) -> String,
}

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

pub(super) fn message(post: &Post, cast: &Cast, roots: &HashMap<String, Post>, direct: bool) -> Message {
    let outgoing = post.user_id == cast.me;
    let (mut text, spans) = super::markdown::read(&post.message);
    // Files are not fetched yet: they are named, so a post of only a picture is not blank.
    for file in &post.metadata.files {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("\u{1F4CE} {}", file.name));
    }
    let name = (cast.name_of)(&post.user_id);
    let mut message = Message::plain(post.id.clone(), name, text, post.create_at / 1000, outgoing);
    message.sender.id = post.user_id.clone();
    message.sent_subsec_millis = (post.create_at % 1000) as u32;
    message.spans = spans;
    message.edited = post.edit_at > 0;
    message.edited_at = (post.edit_at > 0).then_some(post.edit_at / 1000);
    message.mentions_me = !outgoing && (direct || names_me(&post.message, cast.my_handle));
    if post.kind.starts_with("system_") {
        message.kind = MessageKind::System;
    }
    // The nonce we posted with comes back on the post and on its echo: it names the pending row.
    if let Some(client) = post.pending_post_id.strip_prefix(&format!("{}:", cast.me)).filter(|_| outgoing) {
        message.client_id = Some(client.to_owned());
    }
    if !post.root_id.is_empty() {
        message.reply_to = Some(match roots.get(&post.root_id) {
            Some(root) => ReplyTo {
                id: root.id.clone(),
                sender: (cast.name_of)(&root.user_id),
                snippet: super::markdown::read(&root.message).0.chars().take(120).collect(),
                ..ReplyTo::default()
            },
            None => ReplyTo { id: post.root_id.clone(), ..ReplyTo::default() },
        });
    }
    message.reactions = reactions(&post.metadata.reactions, cast.me);
    message
}

/// Each emoji once, in the order first used, with who used it.
pub(super) fn reactions(all: &[Reacted], me: &str) -> Vec<Reaction> {
    let mut out: Vec<Reaction> = Vec::new();
    for reacted in all {
        let emoji = super::super::slack::emoji::standard(&reacted.emoji_name).unwrap_or_else(|| format!(":{}:", reacted.emoji_name));
        let at = match out.iter().position(|reaction| reaction.emoji == emoji) {
            Some(at) => at,
            None => {
                out.push(Reaction { emoji, ..Reaction::default() });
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

    fn cast() -> Cast<'static> {
        Cast { me: "u1", my_handle: "sam", name_of: &name_of }
    }

    #[test]
    fn a_post_with_null_lists_and_missing_fields_still_reads() {
        let post: Post = serde_json::from_value(json!({
            "id": "p1", "create_at": 1_700_000_000_123_i64, "user_id": "u2", "channel_id": "c1",
            "message": "hi **all**", "metadata": {"reactions": null}
        }))
        .unwrap();
        let message = message(&post, &cast(), &HashMap::new(), false);
        assert_eq!((message.sent, message.sent_subsec_millis), (1_700_000_000, 123));
        assert_eq!((message.text.as_str(), message.sender.name.as_str()), ("hi all", "Robin Vale"));
        assert!(!message.outgoing && !message.edited && message.reactions.is_empty());
    }

    #[test]
    fn mentions_are_words_and_broadcasts_count() {
        assert!(names_me("hey @sam, look", "sam") && names_me("@here now", "sam") && names_me("@channel", ""));
        assert!(!names_me("email sam@example.test", "sam") && !names_me("@samantha", "sam"));
        let post = Post { id: "p".into(), user_id: "u2".into(), message: "ping @sam".into(), ..Post::default() };
        assert!(message(&post, &cast(), &HashMap::new(), false).mentions_me);
        let mine = Post { user_id: "u1".into(), ..post.clone() };
        assert!(!message(&mine, &cast(), &HashMap::new(), false).mentions_me, "never my own");
        let plain = Post { message: "no".into(), ..post };
        assert!(message(&plain, &cast(), &HashMap::new(), true).mentions_me, "everything in a direct chat names me");
    }

    #[test]
    fn our_own_nonce_comes_back_as_the_client_id() {
        let post = Post { id: "p".into(), user_id: "u1".into(), pending_post_id: "u1:client-7".into(), ..Post::default() };
        assert_eq!(message(&post, &cast(), &HashMap::new(), false).client_id.as_deref(), Some("client-7"));
        let theirs = Post { user_id: "u2".into(), ..post };
        assert_eq!(message(&theirs, &cast(), &HashMap::new(), false).client_id, None);
    }

    #[test]
    fn reactions_group_by_emoji_and_know_which_are_mine() {
        let used = |who: &str, emoji: &str| Reacted { user_id: who.into(), post_id: "p".into(), emoji_name: emoji.into() };
        let all = [used("u2", "+1"), used("u1", "+1"), used("u2", "my_custom")];
        let grouped = reactions(&all, "u1");
        assert_eq!(grouped.len(), 2);
        assert_eq!((grouped[0].count, grouped[0].mine, grouped[0].who.len()), (2, true, 2));
        assert_eq!((grouped[1].emoji.as_str(), grouped[1].mine), (":my_custom:", false));
    }

    #[test]
    fn a_reply_quotes_its_root_and_files_are_named() {
        let root = Post { id: "r".into(), user_id: "u2".into(), message: "**start** here".into(), ..Post::default() };
        let roots = HashMap::from([("r".to_owned(), root)]);
        let reply = Post {
            id: "p".into(), user_id: "u1".into(), root_id: "r".into(), message: "ok".into(),
            metadata: Meta { files: vec![File { name: "trail.jpg".into() }], ..Meta::default() },
            ..Post::default()
        };
        let message = message(&reply, &cast(), &roots, false);
        let quoted = message.reply_to.unwrap();
        assert_eq!((quoted.sender.as_str(), quoted.snippet.as_str()), ("Robin Vale", "start here"));
        assert_eq!(message.text, "ok\n\u{1F4CE} trail.jpg");
    }

    #[test]
    fn a_direct_channel_is_titled_by_the_other_person_and_a_channel_by_its_name() {
        let direct = Chan { id: "d".into(), kind: "D".into(), name: "u1__u2".into(), ..Chan::default() };
        let chat = row(&direct, "u1", &name_of, "t", "g", 0);
        assert_eq!((chat.title.as_str(), chat.kind, chat.peer.as_deref()), ("Robin Vale", ConversationKind::Direct, Some("u2")));
        let private = Chan { id: "c".into(), kind: "P".into(), name: "ops".into(), display_name: "Ops".into(), purpose: "Run it".into(), ..Chan::default() };
        let channel = row(&private, "u1", &name_of, "t", "g", 3);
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
}
