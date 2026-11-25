//! The websocket: what Mattermost says as it happens. The socket is only read, and answered with
//! a ping now and then, so an idle account costs one wakeup every [`TICK`].

use super::model::{Member, Post, Reacted};
use super::Mattermost;
use crate::adapters::net::{redact, Socket};
use crate::adapters::Failure;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// How long a read waits before the loop looks at the clock.
const TICK: Duration = Duration::from_secs(20);
/// Say something if the server has said nothing for this long: its answer proves the line is up.
const PING: Duration = Duration::from_secs(30);
/// Nothing heard, not even an answer to a ping: the line is dead, and the sleep or the router ate it.
const DEAD: Duration = Duration::from_secs(90);
/// How long someone is shown as typing after the server says they started.
const TYPING: i64 = 6;

impl Mattermost {
    pub(super) fn listen(&self) -> Result<std::convert::Infallible, Failure> {
        let mut socket = Socket::connect(&self.api.socket_url(), &[("Authorization", self.api.bearer())], TICK)
            .map_err(|err| Failure::Dropped(format!("The live connection failed ({}).", redact(&err.to_string()))))?;
        let (mut heard, mut asked, mut seq) = (Instant::now(), Instant::now(), 0u64);
        loop {
            if self.ctx.stopped() {
                return Err(Failure::Dropped("stopped".to_owned()));
            }
            match socket.read().map_err(|err| Failure::Dropped(redact(&err.to_string())))? {
                Some(frame) => {
                    heard = Instant::now();
                    self.event(&frame)?;
                }
                None if heard.elapsed() > DEAD => return Err(Failure::Dropped("The connection to Mattermost went quiet.".to_owned())),
                None if asked.elapsed() > PING => {
                    seq += 1;
                    asked = Instant::now();
                    socket.send(json!({"action": "ping", "seq": seq}).to_string()).map_err(|err| Failure::Dropped(redact(&err.to_string())))?;
                }
                None => {}
            }
        }
    }

    /// One frame. A kind this does not know is left alone: Mattermost has many, and adds more.
    pub(super) fn event(&self, frame: &str) -> Result<(), Failure> {
        let Ok(frame) = serde_json::from_str::<Value>(frame) else {
            return Ok(());
        };
        let data = &frame["data"];
        let channel = frame["broadcast"]["channel_id"].as_str().unwrap_or_default();
        match frame["event"].as_str().unwrap_or_default() {
            "posted" | "post_edited" => {
                let Some(post) = inner::<Post>(data, "post") else { return Ok(()) };
                self.heard(&post, data["mentions"].as_str().is_some_and(|ids| ids.contains(&self.me)))
            }
            "post_deleted" => match inner::<Post>(data, "post") {
                Some(post) => Ok(self.ctx.deleted(&post.channel_id, &post.id)?),
                None => Ok(()),
            },
            event @ ("reaction_added" | "reaction_removed") => {
                let Some(reacted) = inner::<Reacted>(data, "reaction") else { return Ok(()) };
                if let Err(fault) = self.learn(std::iter::once(reacted.user_id.as_str())) {
                    tracing::debug!("chatd: Mattermost: {}", fault.words());
                }
                let who = self.name_of(&reacted.user_id);
                let budget = std::cell::Cell::new(1);
                let custom = |name: &str| self.emoji_file(name, &budget);
                let reaction = super::model::reactions(std::slice::from_ref(&reacted), &self.me, &custom).remove(0);
                Ok(self.ctx.reacted_by(channel, &reacted.post_id, &reaction, event == "reaction_added", Some(&who))?)
            }
            "emoji_added" => {
                if let Some(emoji) = inner::<Value>(data, "emoji") {
                    if let (Some(name), Some(id)) = (emoji["name"].as_str(), emoji["id"].as_str()) {
                        self.emoji_added(name, id);
                    }
                }
                Ok(())
            }
            "typing" => {
                let user = data["user_id"].as_str().unwrap_or_default();
                if !user.is_empty() && user != self.me {
                    if let Err(fault) = self.learn(std::iter::once(user)) {
                        tracing::debug!("chatd: Mattermost: {}", fault.words());
                    }
                    self.ctx.typing(channel, user, &self.name_of(user), TYPING);
                }
                Ok(())
            }
            "channel_viewed" => self.viewed(data["channel_id"].as_str().unwrap_or_default()),
            // The tree changed under us: a channel made, joined, left or renamed, a chat opened.
            "channel_created" | "channel_updated" | "channel_deleted" | "channel_converted" | "direct_added" | "group_added" | "user_added"
            | "user_removed" | "channel_member_updated" => self.sync_chats(),
            _ => Ok(()),
        }
    }

    fn heard(&self, post: &Post, mentioned: bool) -> Result<(), Failure> {
        if !self.state().channels.contains_key(&post.channel_id) {
            self.sync_chats()?;
        }
        let mut message = self.messages(&post.channel_id, &[post], &Default::default()).remove(0);
        message.mentions_me |= mentioned && !message.outgoing;
        Ok(self.ctx.message(&post.channel_id, &message)?)
    }

    /// The user read a channel, here or somewhere else: its counts are what the server now says.
    fn viewed(&self, channel: &str) -> Result<(), Failure> {
        let Some(mut chan) = self.state().channels.get(channel).cloned() else { return Ok(()) };
        let member: Member = self.get(&format!("/channels/{channel}/members/me"), &[])?;
        // Read up to here means nothing in it is unread, whatever total this copy of the row has.
        chan.total_msg_count = chan.total_msg_count.max(member.msg_count);
        let total = chan.total_msg_count;
        let caught_up = member.msg_count >= total;
        self.counts(&chan, &Member { msg_count: total, ..member })?;
        // `counts` never lowers a badge that has no read marker. Reading elsewhere moved the
        // marker, so say so: up to the newest message here.
        if caught_up {
            if let Some(newest) = self.ctx.newest(channel)? {
                self.ctx.manual_ack(channel, &newest, Some(0))?;
            }
        }
        Ok(())
    }
}

/// A frame carries its post, reaction and the like as JSON inside a string.
fn inner<T: for<'de> serde::Deserialize<'de>>(data: &Value, key: &str) -> Option<T> {
    serde_json::from_str(data[key].as_str()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_arrives_as_json_inside_a_string() {
        let data = json!({"post": "{\"id\":\"p1\",\"channel_id\":\"c1\",\"message\":\"hi\",\"user_id\":\"u2\"}"});
        let post = inner::<Post>(&data, "post").unwrap();
        assert_eq!((post.id.as_str(), post.channel_id.as_str(), post.message.as_str()), ("p1", "c1", "hi"));
        assert!(inner::<Post>(&json!({"post": "not json"}), "post").is_none());
        assert!(inner::<Post>(&json!({}), "post").is_none());
    }
}
