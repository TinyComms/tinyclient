//! A message with files or options: files through Slack's external upload, a link preview
//! left off, a message Slack itself sends later.
//!
//! Files go the way Slack documents for apps, which session clients are reported to use too
//! (unverified against a real workspace with this kind of session): `files.getUploadURLExternal`
//! names each file and its size and answers an address; the bytes are posted there straight
//! from the path; one `files.completeUploadExternal` shares them all in the conversation with
//! the text as their comment. Slack names the message only on the socket, so the send ends when
//! the socket shows a message holding the first file.

use super::{escape, thread_of, Slack};
use crate::blobs::upload::{Target, Upload};
use protocol::{Message, Outgoing};
use serde_json::{json, Value};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

/// Slack's limit on one file.
pub(super) const LARGEST: u64 = 1 << 30;
/// Files one message carries.
pub(super) const FILES: usize = 10;
/// How long the socket is given to show the shared files before the send ends without it,
/// when `files.completeUploadExternal` did not include a share timestamp.
const SHOWN_WITHIN: Duration = Duration::from_secs(4);
/// Slack schedules no further ahead than this.
const SCHEDULE_AHEAD: i64 = 120 * 86_400;
/// Slack clips (audio or video) are capped at five minutes.
pub(super) const MAX_CLIP_MS: u32 = 5 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipKind {
    Audio,
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClipSpec {
    kind: ClipKind,
    duration_ms: u32,
    waveform: Vec<u8>,
}

impl ClipSpec {
    fn subtype(&self) -> &'static str {
        match self.kind {
            ClipKind::Audio => "slack_audio",
            ClipKind::Video => "slack_video",
        }
    }
}

/// Resolves whether a single-file send is a Slack audio or video clip and checks the 5-minute cap.
/// A voice note is a clip only for `audio/*` or `video/*`. Anything else is refused and not uploaded.
fn clip_spec(with: &Outgoing, up: &Upload) -> Result<Option<ClipSpec>, String> {
    if up.files().len() != 1 || with.snippet_type.is_some() {
        return Ok(None);
    }
    let file = &up.files()[0];
    if let Some(voice) = &with.voice {
        if voice.duration > MAX_CLIP_MS {
            return Err("Slack clips can be at most 5 minutes long.".to_owned());
        }
        let kind = if file.mime.starts_with("video/") {
            ClipKind::Video
        } else if file.mime.starts_with("audio/") {
            ClipKind::Audio
        } else {
            return Err("Slack refused this clip. Only audio and video can be clips.".to_owned());
        };
        return Ok(Some(ClipSpec {
            kind,
            duration_ms: voice.duration,
            waveform: voice.waveform.clone(),
        }));
    }
    if !file.as_file && file.mime.starts_with("video/") {
        if let Some(duration_ms) = file.media.as_ref().and_then(|m| m.duration_ms).filter(|&d| d > 0) {
            if duration_ms <= MAX_CLIP_MS {
                return Ok(Some(ClipSpec {
                    kind: ClipKind::Video,
                    duration_ms,
                    waveform: Vec::new(),
                }));
            }
        }
    }
    Ok(None)
}

/// Maps `.opus` Ogg Opus voice recordings to `.ogg` so Slack recognizes `audio/ogg` for clips.
fn clip_filename(name: &str, kind: ClipKind) -> String {
    if kind == ClipKind::Audio {
        if let Some((stem, ext)) = name.rsplit_once('.') {
            if ext.eq_ignore_ascii_case("opus") && !stem.is_empty() {
                return format!("{stem}.ogg");
            }
        }
    }
    name.to_owned()
}

/// Rescales tinyclient's 0..=255 waveform bars into Slack's 0..=100 `audio_wave_samples` scale.
fn slack_wave_samples(waveform: &[u8]) -> Vec<u8> {
    waveform
        .iter()
        .take(protocol::WAVEFORM_LIMIT)
        .map(|&bar| ((u16::from(bar) * 100 + 127) / 255).min(100) as u8)
        .collect()
}

/// Extracts the shared message timestamp for `channel` from a `files.completeUploadExternal`
/// response when Slack includes it under `files[0].shares.{public,private}[channel][0].ts`.
fn shared_ts<'a>(completed: &'a Value, channel: &str) -> Option<&'a str> {
    let shares = &completed["files"][0]["shares"];
    ["public", "private"]
        .iter()
        .find_map(|access| shares[*access][channel][0]["ts"].as_str())
        .filter(|ts| !ts.is_empty())
}

impl Slack {
    /// The work of one `SendWith`, run by the upload helper on a thread of its own, which reads
    /// the files and ends the send through `Context::sent`.
    pub(super) fn send_with(&self, conversation: &str, client_id: &str, text: &str, reply_to: Option<&str>, with: &Outgoing, up: &mut Upload) -> Result<Message, String> {
        crate::sendtime::run(client_id, || self.send_with_inner(conversation, client_id, text, reply_to, with, up))
    }

    fn send_with_inner(&self, conversation: &str, client_id: &str, text: &str, reply_to: Option<&str>, with: &Outgoing, up: &mut Upload) -> Result<Message, String> {
        if let Some(pick) = &with.pick {
            if pick.kind == protocol::CatalogKind::Gifs {
                let url = pick.id.trim();
                if !url.starts_with("https://") && !url.starts_with("http://") {
                    return Err("That GIF has no link to share.".to_owned());
                }
                let body = if text.trim().is_empty() {
                    url.to_owned()
                } else {
                    format!("{text}\n{url}")
                };
                // Keep unfurling enabled so Slack renders and animates the picked GIF.
                return self.post(conversation, client_id, &body, reply_to, false, &with.spans, with.broadcast);
            }
            return Err("Slack has no stickers to pick from. Attach an image or GIF instead.".to_owned());
        }
        if let Some(at) = with.schedule {
            if !up.files().is_empty() {
                return Err("Slack schedules text only, not files.".to_owned());
            }
            return self.schedule(conversation, text, at, with.suppress_embeds, &with.spans, with.broadcast);
        }
        if up.files().is_empty() {
            return self.post(conversation, client_id, text, reply_to, with.suppress_embeds, &with.spans, with.broadcast);
        }
        if up.files().len() > FILES {
            return Err(format!("Slack takes {FILES} files in one message."));
        }
        if let Some(big) = up.files().iter().find(|file| file.bytes > LARGEST) {
            return Err(format!("{} is too big for Slack (limit 1 GB).", big.name));
        }
        let (channel, thread) = match thread_of(conversation) {
            Some((channel, root)) => (channel, Some(root)),
            None => (conversation, reply_to),
        };
        let broadcast_thread = with.broadcast && thread_of(conversation).is_some();
        let clip = clip_spec(with, up)?;
        let ids = self.upload(up, with.snippet_type.as_deref(), clip.as_ref())?;
        crate::sendtime::stage("upload");
        up.check()?;
        let files: Vec<Value> = ids
            .iter()
            .zip(up.files())
            .enumerate()
            .map(|(at, (id, file))| match clip.as_ref().filter(|_| at == 0) {
                Some(spec) => {
                    let mut entry = json!({
                        "id": id,
                        "title": clip_filename(&file.name, spec.kind),
                        "subtype": spec.subtype(),
                    });
                    if spec.duration_ms > 0 {
                        entry["duration_ms"] = spec.duration_ms.into();
                    }
                    if spec.kind == ClipKind::Audio && !spec.waveform.is_empty() {
                        entry["audio_wave_samples"] = json!(slack_wave_samples(&spec.waveform));
                    }
                    entry
                }
                None => json!({"id": id, "title": file.name}),
            })
            .collect();
        self.complete_and_settle(conversation, channel, thread, broadcast_thread, text, with, clip.as_ref(), &ids, files)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn complete_and_settle(
        &self,
        conversation: &str,
        channel: &str,
        thread: Option<&str>,
        broadcast_thread: bool,
        text: &str,
        with: &Outgoing,
        clip: Option<&ClipSpec>,
        ids: &[String],
        files: Vec<Value>,
    ) -> Result<Message, String> {
        // The socket names the message that holds the files when Slack omits `shares`: watch
        // before completing so an immediate echo cannot pass unseen.
        let (shown, seen) = std::sync::mpsc::channel();
        self.state().shares.insert(ids[0].clone(), shown);
        let files = json!(files).to_string();
        let comment = escape(text);
        let blocks = super::Slack::blocks_json(text, &with.spans);
        let mut asked = vec![("files", files.as_str()), ("channel_id", channel), ("initial_comment", comment.as_str())];
        if let Some(blocks) = blocks.as_deref() {
            asked.push(("blocks", blocks));
        }
        if let Some(root) = thread {
            asked.push(("thread_ts", root));
        }
        if broadcast_thread {
            asked.push(("reply_broadcast", "true"));
        }
        let completed = match self.api_with("files.completeUploadExternal", &asked, super::SEND_PATIENCE) {
            Ok(completed) => completed,
            Err(fault) => {
                self.state().shares.remove(&ids[0]);
                return Err(super::reason(fault));
            }
        };
        crate::sendtime::stage("complete");

        // Inspect `completed["files"][0]["shares"]` first: if Slack already returned the share
        // `ts` for this channel, settle immediately (0 ms wait) instead of waiting on the socket.
        let immediate_ts = shared_ts(&completed, channel).map(str::to_owned);
        let message = if immediate_ts.is_some() {
            self.state().shares.remove(&ids[0]);
            seen.try_recv().ok()
        } else {
            let deadline = Instant::now() + SHOWN_WITHIN;
            let echoed = loop {
                match seen.recv_timeout(Duration::from_millis(500)) {
                    Ok(message) => break Some(message),
                    Err(RecvTimeoutError::Timeout) if Instant::now() < deadline && !self.ctx.stopped() => {}
                    Err(_) => break None,
                }
            };
            self.state().shares.remove(&ids[0]);
            crate::sendtime::stage("echo");
            echoed
        };
        let message = if let Some(message) = message {
            message
        } else {
            // Either `files.completeUploadExternal` already gave the share's `ts` or the socket
            // did not echo in time. Slack took the files, so settle from the response directly.
            let ts = immediate_ts.unwrap_or_else(|| format!("{}.000000", crate::hub::now()));
            let me = self.me.get().cloned().unwrap_or_default();
            let mut completed_files = completed["files"].clone();
            if let (Some(spec), Some(first)) = (clip, completed_files.get_mut(0)) {
                if first["subtype"].is_null() {
                    first["subtype"] = spec.subtype().into();
                }
                if first["mimetype"].is_null() {
                    first["mimetype"] = match spec.kind {
                        ClipKind::Audio => "audio/ogg",
                        ClipKind::Video => "video/mp4",
                    }
                    .into();
                }
                if first["duration_ms"].is_null() && spec.duration_ms > 0 {
                    first["duration_ms"] = spec.duration_ms.into();
                }
                if first["audio_wave_samples"].is_null()
                    && spec.kind == ClipKind::Audio
                    && !spec.waveform.is_empty()
                {
                    first["audio_wave_samples"] = json!(slack_wave_samples(&spec.waveform));
                }
            }
            let event = super::Slack::with_blocks(
                json!({"type": "message", "ts": ts, "user": me, "text": comment, "files": completed_files}),
                text,
                &with.spans,
            );
            self.settled_message(channel, &event)
                .ok_or_else(|| "Slack took the files but described no message.".to_owned())?
        };
        crate::sendtime::stage("parse");
        if let Some(root) = thread {
            self.report(self.bump(channel, root, &message));
            if broadcast_thread {
                let mut in_channel = message.clone();
                in_channel.reply_to = self.quote(channel, root);
                self.report(self.ctx.message(channel, &in_channel).map_err(Into::into));
            }
        }
        {
            let mut state = self.state();
            state.drafts.remove(conversation);
            state.local_draft_at.remove(conversation);
        }
        Ok(message)
    }

    /// Asks for an address per file and posts each file's bytes there from its path. Answers
    /// the file ids, in order. When `snippet_type` is given, asks Slack to create a code/text snippet.
    /// When `clip` is given, marks the uploaded file with Slack's clip `subtype` (`slack_audio` / `slack_video`).
    fn upload(&self, up: &mut Upload, snippet_type: Option<&str>, clip: Option<&ClipSpec>) -> Result<Vec<String>, String> {
        let mut ids = Vec::with_capacity(up.files().len());
        let snippet = snippet_type.map(str::trim).filter(|s| !s.is_empty());
        for at in 0..up.files().len() {
            up.check()?;
            let clip_here = clip.filter(|_| at == 0);
            let (name, length, content_type) = match clip_here {
                Some(spec) => (
                    clip_filename(&up.files()[at].name, spec.kind),
                    up.files()[at].bytes.to_string(),
                    up.files()[at].mime,
                ),
                None => (
                    up.files()[at].name.clone(),
                    up.files()[at].bytes.to_string(),
                    "application/octet-stream",
                ),
            };
            let mut params = vec![("filename", name.as_str()), ("length", length.as_str())];
            if let Some(lang) = snippet {
                params.push(("snippet_type", lang));
            }
            if let Some(spec) = clip_here {
                params.push(("subtype", spec.subtype()));
            }
            let address = self.api_with("files.getUploadURLExternal", &params, super::SEND_PATIENCE);
            let address = address.map_err(|fault| format!("{name} could not be sent: {}", super::reason(fault)))?;
            let (Some(url), Some(id)) = (address["upload_url"].as_str(), address["file_id"].as_str()) else {
                return Err(format!("{name} could not be sent: Slack gave no address for it."));
            };
            // As the session's own browser, with its cookie: the address is on Slack's host.
            let target = Target::post(url)
                .header("Content-Type", content_type)
                .header("User-Agent", &self.session.user_agent)
                .header("Cookie", &self.cookie());
            up.send(at, &target)?;
            ids.push(id.to_owned());
        }
        Ok(ids)
    }

    /// Hands Slack a message to send at `at` (unix seconds). Nothing here runs a timer.
    ///
    /// CONTRACT: there is no state for a scheduled message, so it ends as sent, dated when it
    /// will go, under Slack's id for the schedule. Deleting that row cancels the schedule. When
    /// Slack posts it, the socket brings it under its own timestamp and the row goes
    /// (`scheduled_posted`).
    fn schedule(&self, conversation: &str, text: &str, at: i64, suppress: bool, spans: &[protocol::Span], broadcast: bool) -> Result<Message, String> {
        let now = crate::hub::now();
        if at <= now || at > now + SCHEDULE_AHEAD {
            return Err("Slack schedules a message up to 120 days ahead.".to_owned());
        }
        let (channel, thread) = match thread_of(conversation) {
            Some((channel, root)) => (channel, Some(root)),
            None => (conversation, None),
        };
        let (escaped, post_at) = (escape(text), at.to_string());
        let blocks = super::Slack::blocks_json(text, spans);
        let mut asked = vec![("channel", channel), ("text", escaped.as_str()), ("post_at", post_at.as_str())];
        if let Some(blocks) = blocks.as_deref() {
            asked.push(("blocks", blocks));
        }
        if let Some(root) = thread {
            asked.push(("thread_ts", root));
            if broadcast {
                asked.push(("reply_broadcast", "true"));
            }
        }
        if suppress {
            asked.extend([("unfurl_links", "false"), ("unfurl_media", "false")]);
        }
        let scheduled = self.api_with("chat.scheduleMessage", &asked, super::SEND_PATIENCE).map_err(super::reason)?;
        crate::sendtime::stage("schedule");
        let id = scheduled["scheduled_message_id"].as_str().ok_or("Slack did not say it was scheduled.")?;
        let me = self.me.get().cloned().unwrap_or_default();
        let event = super::Slack::with_blocks(
            json!({"type": "message", "user": me, "text": escaped, "ts": format!("{at}.000000")}),
            text,
            spans,
        );
        let mut message = self.settled_message(channel, &event).ok_or("Slack did not say it was scheduled.")?;
        message.id = format!("scheduled:{id}");
        message.sent = scheduled["post_at"].as_i64().unwrap_or(at);
        crate::sendtime::stage("parse");
        Ok(message)
    }

    /// Lists pending scheduled messages for a channel or thread (`chat.scheduledMessages.list`).
    pub(super) fn scheduled_messages(&self, conversation: &str) -> Result<Vec<protocol::ScheduledMessage>, super::Fault> {
        let (channel, thread) = match thread_of(conversation) {
            Some((channel, root)) => (channel, Some(root)),
            None => (conversation, None),
        };
        let listed = self.api("chat.scheduledMessages.list", &[("channel", channel), ("limit", "50")])?;
        let mut out = Vec::new();
        for item in listed["scheduled_messages"].as_array().into_iter().flatten() {
            let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let item_thread = item["thread_ts"].as_str().filter(|s| !s.is_empty());
            if thread.is_some() && item_thread != thread {
                continue;
            }
            let conv_id = match item_thread {
                Some(root) => super::thread_id(channel, root),
                None => channel.to_owned(),
            };
            out.push(protocol::ScheduledMessage {
                id: id.to_owned(),
                conversation: self.ctx.key(&conv_id),
                text: item["text"].as_str().unwrap_or("").to_owned(),
                post_at: item["post_at"].as_i64().unwrap_or(0),
                created: item["date_created"].as_i64().unwrap_or(0),
            });
        }
        out.sort_by_key(|m| m.post_at);
        Ok(out)
    }

    /// Cancels a pending scheduled message (`chat.deleteScheduledMessage`) and drops its local placeholder if any.
    pub(super) fn cancel_scheduled(&self, conversation: &str, scheduled_id: &str) -> Result<(), super::Fault> {
        let channel = thread_of(conversation).map_or(conversation, |(c, _)| c);
        let raw_id = scheduled_id.strip_prefix("scheduled:").unwrap_or(scheduled_id);
        match self.api("chat.deleteScheduledMessage", &[("channel", channel), ("scheduled_message_id", raw_id)]) {
            // Slack no longer holds it (it was posted, or cancelled elsewhere): only the row is left to drop.
            Ok(_) => {}
            Err(super::Fault::Slack(error)) if error == "invalid_scheduled_message_id" => {}
            Err(fault) => return Err(fault),
        }
        let placeholder = format!("scheduled:{raw_id}");
        let _ = self.ctx.deleted(conversation, &placeholder);
        if conversation != channel {
            let _ = self.ctx.deleted(channel, &placeholder);
        }
        Ok(())
    }

    /// Edits and/or reschedules a pending scheduled message: Slack has no update endpoint, so this
    /// deletes the old scheduled message (`chat.deleteScheduledMessage`) and schedules the replacement
    /// (`chat.scheduleMessage`).
    pub(super) fn reschedule_message(
        &self,
        conversation: &str,
        scheduled_id: &str,
        text: Option<&str>,
        post_at: i64,
    ) -> Result<protocol::ScheduledMessage, super::Fault> {
        let now = crate::hub::now();
        if post_at <= now || post_at > now + SCHEDULE_AHEAD {
            return Err(super::Fault::Slack("time_in_past".to_owned()));
        }
        let raw_id = scheduled_id.strip_prefix("scheduled:").unwrap_or(scheduled_id);
        let resolved_text = match text {
            Some(t) => t.to_owned(),
            None => self
                .scheduled_messages(conversation)?
                .into_iter()
                .find(|m| m.id == raw_id)
                .map(|m| m.text)
                .ok_or_else(|| super::Fault::Slack("invalid_scheduled_message_id".to_owned()))?,
        };
        if resolved_text.trim().is_empty() {
            return Err(super::Fault::Slack("no_text".to_owned()));
        }
        self.cancel_scheduled(conversation, raw_id)?;
        let (channel, thread) = match thread_of(conversation) {
            Some((channel, root)) => (channel, Some(root)),
            None => (conversation, None),
        };
        let escaped = escape(&resolved_text);
        let post_at_str = post_at.to_string();
        let mut asked = vec![
            ("channel", channel),
            ("text", escaped.as_str()),
            ("post_at", post_at_str.as_str()),
        ];
        if let Some(root) = thread {
            asked.push(("thread_ts", root));
        }
        let scheduled = self.api_with("chat.scheduleMessage", &asked, super::SEND_PATIENCE)?;
        let new_id = scheduled["scheduled_message_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| super::Fault::Slack("invalid_scheduled_message_id".to_owned()))?;
        Ok(protocol::ScheduledMessage {
            id: new_id.to_owned(),
            conversation: self.ctx.key(conversation),
            text: resolved_text,
            post_at: scheduled["post_at"].as_i64().unwrap_or(post_at),
            created: now,
        })
    }

    /// A message on the socket that holds a file a send of ours is waiting to see shared.
    /// True when it was handed to that send, which records it as its own.
    pub(super) fn shared_here(&self, event: &Value, message: &Message) -> bool {
        let files = event["files"].as_array().into_iter().flatten().filter_map(|file| file["id"].as_str());
        let mut state = self.state();
        for id in files {
            if let Some(waiting) = state.shares.remove(id) {
                return waiting.send(message.clone()).is_ok();
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_filename_maps_opus_to_ogg_for_audio_only() {
        assert_eq!(clip_filename("voice-123.opus", ClipKind::Audio), "voice-123.ogg");
        assert_eq!(clip_filename("VOICE.OPUS", ClipKind::Audio), "VOICE.ogg");
        assert_eq!(clip_filename("memo.m4a", ClipKind::Audio), "memo.m4a");
        assert_eq!(clip_filename("demo.mp4", ClipKind::Video), "demo.mp4");
        assert_eq!(clip_filename(".opus", ClipKind::Audio), ".opus");
    }

    #[test]
    fn slack_wave_samples_scales_to_hundred_and_caps_length() {
        assert_eq!(slack_wave_samples(&[0, 128, 255]), vec![0, 50, 100]);
        let long = vec![255u8; protocol::WAVEFORM_LIMIT + 32];
        let scaled = slack_wave_samples(&long);
        assert_eq!(scaled.len(), protocol::WAVEFORM_LIMIT);
        assert!(scaled.iter().all(|&s| s == 100));
    }
}
