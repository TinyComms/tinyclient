//! The voice message or audio file playing, wherever the user has gone since: what chatd said
//! about it (`Change::Playback`), the speed the next one starts at, the clock that moves the
//! players on screen while it plays, and the small now-playing bar above the call dock.
//!
//! Nothing here decodes or plays: chatd runs `mediad --play`. Its position moves with the clock
//! (`Playback::position`), so no tick crosses the socket; the shell redraws on a timer of its
//! own, and only while something plays.

use super::components::{glyph, tip};
use super::state::Shell;
use super::theme::{self, Type};
use crate::client::ask;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, RenderImage, SharedString, Window};
use protocol::{AccountKey, Key, PlayRequest, PlayState, Playback, Request, Response, RATES};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often a playing file's players are drawn again: a waveform bar of a short message
/// passes in about this long.
const TICK: Duration = Duration::from_millis(200);

/// The first four bytes of a slot of mediad's raw picture ring (`TCBG`).
const BGRA_MAGIC: [u8; 4] = *b"TCBG";
/// A slot's header: magic, width, height and byte length (`u32`, little-endian), a sequence
/// number (`u64`) and eight reserved bytes. The BGRA8 pixels follow.
const BGRA_HEADER: usize = 32;
/// The most pixel bytes a slot may claim: a 4K picture, the largest mediad writes.
const BGRA_MAX: usize = 3840 * 2160 * 4;

/// `(width, height, sequence)` from a slot's header, when it is a whole one.
fn bgra_header(head: &[u8; BGRA_HEADER]) -> Option<(u32, u32, u64)> {
    if head[..4] != BGRA_MAGIC {
        return None;
    }
    let word = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    let (width, height, len) = (word(4), word(8), word(12));
    let bytes = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    (width > 0 && height > 0 && bytes <= BGRA_MAX && bytes == len as usize).then(|| (width, height, u64::from_le_bytes(head[16..24].try_into().unwrap_or_default())))
}

/// One picture from a slot named `bgra://<ring file>#<offset>:<width>x<height>`: straight from
/// the page cache, no JPEG to decode. `None` for a slot that was being rewritten while it was
/// read (the header, cleared before the pixels change and written again after, differs between
/// the two reads) or a file that is gone.
fn read_bgra_slot(descriptor: &str) -> Option<(u32, u32, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let (file, slot) = descriptor.strip_prefix("bgra://")?.rsplit_once('#')?;
    let (offset, size) = slot.split_once(':')?;
    let (want_w, want_h) = size.split_once('x')?;
    let offset: u64 = offset.parse().ok()?;
    let mut file = std::fs::File::open(file).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut head = [0u8; BGRA_HEADER];
    file.read_exact(&mut head).ok()?;
    let (width, height, _) = bgra_header(&head)?;
    if width.to_string() != want_w || height.to_string() != want_h {
        return None;
    }
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    file.read_exact(&mut pixels).ok()?;
    let mut after = [0u8; BGRA_HEADER];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut after).ok()?;
    (after == head).then_some((width, height, pixels))
}

/// One video picture, played or received in a call, as a GPUI `RenderImage` (BGRA), off the main thread. A raw ring
/// slot (`bgra://…`) is the pixels as they are: `RenderImage` takes BGRA in an `RgbaImage`'s
/// buffer, so nothing is decoded or swapped. A JPEG (my own preview in a call, and a phone's) is decoded.
/// `None` for one mediad has since replaced: the newer one is on its way.
pub(in crate::gui) fn decode_video_frame(path: &str) -> Option<Arc<RenderImage>> {
    if path.starts_with("bgra://") {
        let (width, height, pixels) = read_bgra_slot(path)?;
        let image = image::RgbaImage::from_raw(width, height, pixels)?;
        return Some(Arc::new(RenderImage::new(vec![image::Frame::new(image)])));
    }
    let jpeg = std::fs::read(Path::new(path)).ok()?;
    let mut pixels = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
        .ok()?
        .into_rgba8();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

/// What the user asked to play, and where it was posted.
#[derive(Clone, Debug, PartialEq)]
pub struct Play {
    pub account: AccountKey,
    pub file: String,
    pub path: String,
    pub conversation: Key,
    pub message: String,
    pub title: String,
    pub at: Option<u32>,
    /// A round video message. A voice message leaves these false.
    pub round: bool,
    /// A video or MP4 GIF played in the viewer or story stage.
    pub video: bool,
    pub muted: bool,
    /// Playback volume percent (`0..=100`).
    pub volume: u8,
    pub looped: bool,
}

#[derive(Default)]
pub struct State {
    /// What chatd last said. Ended files stay here until the next one, so their player shows
    /// the end.
    pub playback: Option<Playback>,
    /// The speed picked last, which the next file starts at. 0 before any pick: normal speed.
    rate: u16,
    /// What chatd refused, in its words, for the file it was about.
    pub refused: Option<(String, String)>,
    /// Where the file last played is on disk, to play it again from the now-playing bar.
    path: Option<String>,
    /// True when the active playback is a full-screen viewer/story video (controlled by its own bar).
    viewer_video: bool,
    ticking: bool,
    /// Live decoded video frame for the currently playing (or paused) video / round video.
    video_key: Option<(AccountKey, String)>,
    video_frame: Option<Arc<RenderImage>>,
    video_newest: Option<(u64, String)>,
    video_reading: Option<u64>,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The speed after `rate` in the order a speed button steps through.
pub fn next_rate(rate: u16) -> u16 {
    let at = RATES
        .iter()
        .position(|known| *known == rate)
        .unwrap_or_else(|| RATES.iter().position(|known| *known == 100).unwrap_or(0));
    RATES[(at + 1) % RATES.len()]
}

/// `0.5×`, `1×`, `1.5×`, `2×`.
pub fn rate_label(rate: u16) -> String {
    match rate % 100 {
        0 => format!("{}×", rate / 100),
        rest => format!("{}.{}×", rate / 100, rest / 10),
    }
}

/// `0:07`, from milliseconds.
pub fn clock(ms: u32) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

impl State {
    pub fn rate(&self) -> u16 {
        if self.rate == 0 {
            100
        } else {
            self.rate
        }
    }

    /// The playback of this file, if it is the one chatd is playing or last played.
    pub fn of(&self, account: &AccountKey, file: &str) -> Option<&Playback> {
        self.playback.as_ref().filter(|playback| playback.is(account, file))
    }

    /// The newest decoded video frame for `(account, file)`, kept across pause so the paused
    /// frame stays crisp on screen until playback stops or switches files.
    pub fn video_frame(&self, account: &AccountKey, file: &str) -> Option<Arc<RenderImage>> {
        self.video_key
            .as_ref()
            .filter(|(a, f)| a == account && f == file)
            .and_then(|_| self.video_frame.clone())
    }
}

impl Shell {
    fn clear_video_frame(&mut self, cx: &mut Context<Self>) {
        self.playing_state.video_key = None;
        self.playing_state.video_newest = None;
        self.playing_state.video_reading = None;
        if let Some(gone) = self.playing_state.video_frame.take() {
            cx.drop_image(gone, None);
        }
    }

    fn follow_video_frame(&mut self, playback: Option<&Playback>, cx: &mut Context<Self>) {
        let Some(playback) = playback else {
            self.clear_video_frame(cx);
            return;
        };
        let key = (playback.account.clone(), playback.file.clone());
        if self.playing_state.video_key.as_ref() != Some(&key) {
            self.clear_video_frame(cx);
            self.playing_state.video_key = Some(key.clone());
        }
        let Some(picture) = playback.picture.as_ref().filter(|p| !p.path.is_empty()) else {
            return;
        };
        if self
            .playing_state
            .video_newest
            .as_ref()
            .is_some_and(|(gen, path)| picture.generation <= *gen && path == &picture.path)
        {
            return;
        }
        self.playing_state.video_newest = Some((picture.generation, picture.path.clone()));
        if self.playing_state.video_reading.is_some() {
            return;
        }
        self.read_next_video_frame(key, cx);
    }

    fn read_next_video_frame(&mut self, key: (AccountKey, String), cx: &mut Context<Self>) {
        if self.playing_state.video_reading.is_some() || self.playing_state.video_key.as_ref() != Some(&key) {
            return;
        }
        let Some((generation, path)) = self.playing_state.video_newest.clone() else {
            return;
        };
        self.playing_state.video_reading = Some(generation);
        let read_path = path.clone();
        cx.spawn(async move |this, cx| {
            let decoded = cx
                .background_executor()
                .spawn(async move { decode_video_frame(&read_path) })
                .await;
            let _ = this.update(cx, |shell, cx| {
                shell.playing_state.video_reading = None;
                let still_same = shell.playing_state.video_key.as_ref() == Some(&key);
                if let Some(image) = decoded {
                    if still_same {
                        if let Some(old) = shell.playing_state.video_frame.replace(image) {
                            cx.drop_image(old, None);
                        }
                        shell.conversation_redraw(cx);
                        cx.notify();
                    } else {
                        cx.drop_image(image, None);
                    }
                }
                if still_same
                    && shell
                        .playing_state
                        .video_newest
                        .as_ref()
                        .is_some_and(|(newest, newest_path)| *newest != generation || newest_path != &path)
                {
                    shell.read_next_video_frame(key, cx);
                }
            });
        })
        .detach();
    }

    /// `Change::Playback`. A file that plays starts the clock the players are drawn by.
    pub(super) fn playback_changed(&mut self, playback: Option<Playback>, cx: &mut Context<Self>) {
        let playing = playback.as_ref().is_some_and(|playback| playback.state == PlayState::Playing);
        self.follow_video_frame(playback.as_ref(), cx);
        self.playing_state.playback = playback;
        self.conversation_redraw(cx);
        cx.notify();
        if playing && !self.playing_state.ticking {
            self.playing_state.ticking = true;
            cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(TICK).await;
                let going = this.update(cx, |shell, cx| {
                    let playing = shell.playing_state.playback.as_ref().is_some_and(|playback| playback.state == PlayState::Playing);
                    if !playing {
                        shell.playing_state.ticking = false;
                        return false;
                    }
                    shell.conversation_redraw(cx);
                    cx.notify();
                    true
                });
                if !matches!(going, Ok(true)) {
                    return;
                }
            })
            .detach();
        }
    }

    fn play_ask(&mut self, request: PlayRequest, file: Option<String>, cx: &mut Context<Self>) {
        // A failed Start has no following Playback event. Match the optimistic
        // player, so a delayed rejection cannot stop another clip or a retry.
        let starting = file.as_ref().and_then(|_| self.playing_state.playback.as_ref())
            .map(|p| (p.account.clone(), p.since));
        let request = Request::Play(request);
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let refused = match answer {
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => None,
                Err(err) => Some(crate::client::trouble_words("play", &err)),
            };
            let _ = this.update(cx, |this, cx| {
                if let (Some((account, since)), Some(file), Some(detail)) = (&starting, &file, &refused) {
                    let Some(current) = this.playing_state.playback.as_mut().filter(|p| {
                        &p.account == account && &p.file == file && p.since == *since && p.state == PlayState::Loading
                    }) else { return };
                    current.state = PlayState::Failed { detail: detail.clone() };
                    this.conversation_redraw(cx);
                }
                this.playing_state.refused = refused.map(|words| (file.unwrap_or_default(), words));
                cx.notify();
            });
        })
        .detach();
    }

    /// Plays a file that is on disk, from `at` or from where it was paused.
    pub(super) fn play(&mut self, play: Play, cx: &mut Context<Self>) {
        let rate = self.playing_state.of(&play.account, &play.file).map_or(self.playing_state.rate(), |shown| shown.rate);
        let file = play.file.clone();
        // Shown as starting at once; chatd's word replaces it.
        let at = play.at.unwrap_or_else(|| match self.playing_state.of(&play.account, &play.file) {
            Some(shown) if shown.state != PlayState::Ended => shown.at,
            _ => 0,
        });
        let duration = self.playing_state.of(&play.account, &play.file).map_or(0, |shown| shown.duration);
        let volume = if play.muted { 0 } else { play.volume.min(100) };
        let same_key = self
            .playing_state
            .video_key
            .as_ref()
            .is_some_and(|(a, f)| a == &play.account && f == &play.file);
        if !same_key {
            self.clear_video_frame(cx);
            self.playing_state.video_key = Some((play.account.clone(), play.file.clone()));
        }
        self.playing_state.playback = Some(Playback {
            account: play.account.clone(),
            file: play.file.clone(),
            conversation: play.conversation.clone(),
            message: play.message.clone(),
            title: play.title.clone(),
            state: PlayState::Loading,
            at,
            since: now_ms(),
            duration,
            rate,
            has_next: false,
            has_previous: false,
            muted: play.muted || volume == 0,
            video: play.video || play.round,
            volume,
            picture: None,
        });
        self.playing_state.refused = None;
        self.playing_state.path = Some(play.path.clone());
        self.playing_state.viewer_video = play.video && !play.round;
        let request = PlayRequest::Start {
            account: play.account,
            file: play.file,
            path: play.path,
            conversation: play.conversation,
            message: play.message,
            title: play.title,
            at: Some(at),
            rate,
            output: self.chosen_output(),
            round: play.round,
            video: play.video,
            muted: play.muted,
            volume,
            looped: play.looped,
        };
        self.play_ask(request, Some(file), cx);
        self.conversation_redraw(cx);
        cx.notify();
    }

    pub(super) fn play_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(shown) = &mut self.playing_state.playback {
            if matches!(shown.state, PlayState::Playing | PlayState::Loading) {
                shown.at = shown.position(now_ms());
                shown.state = PlayState::Paused;
            }
        }
        self.play_ask(PlayRequest::Pause, None, cx);
        self.conversation_redraw(cx);
        cx.notify();
    }

    /// Moves the file playing, or paused, to `at` milliseconds.
    pub(super) fn play_seek(&mut self, at: u32, cx: &mut Context<Self>) {
        if let Some(shown) = &mut self.playing_state.playback {
            shown.at = at;
            shown.since = now_ms();
            if shown.state == PlayState::Ended {
                shown.state = PlayState::Paused;
            }
        }
        self.play_ask(PlayRequest::Seek { at }, None, cx);
        self.conversation_redraw(cx);
        cx.notify();
    }

    /// Steps the speed: of the file playing when it is `file`, and of the next one either way.
    pub(super) fn play_faster(&mut self, account: &AccountKey, file: &str, cx: &mut Context<Self>) {
        let current = self.playing_state.of(account, file).map_or(self.playing_state.rate(), |shown| shown.rate);
        let rate = next_rate(current);
        self.playing_state.rate = rate;
        if let Some(shown) = self.playing_state.playback.as_mut().filter(|shown| shown.is(account, file)) {
            let now = now_ms();
            shown.at = shown.position(now);
            shown.since = now;
            shown.rate = rate;
            self.play_ask(PlayRequest::Rate { rate }, None, cx);
        }
        self.conversation_redraw(cx);
        cx.notify();
    }

    /// Jumps to the previous consecutive voice/round message in the same conversation.
    pub(super) fn play_previous(&mut self, cx: &mut Context<Self>) {
        self.play_ask(PlayRequest::Previous, None, cx);
    }

    /// Jumps to the next consecutive voice/round message in the same conversation.
    pub(super) fn play_next(&mut self, cx: &mut Context<Self>) {
        self.play_ask(PlayRequest::Next, None, cx);
    }

    /// Sets playback volume (`0..=100`, where `0` mutes) live on the active player.
    pub(super) fn play_volume(&mut self, volume: u8, cx: &mut Context<Self>) {
        let clamped = volume.min(100);
        if let Some(shown) = &mut self.playing_state.playback {
            shown.volume = clamped;
            shown.muted = clamped == 0;
        }
        self.play_ask(PlayRequest::Volume { volume: clamped }, None, cx);
        self.conversation_redraw(cx);
        cx.notify();
    }

    /// The now-playing bar's ✕: stops, and the bar goes.
    pub(super) fn play_stop(&mut self, cx: &mut Context<Self>) {
        self.clear_video_frame(cx);
        self.playing_state.playback = None;
        self.playing_state.viewer_video = false;
        self.play_ask(PlayRequest::Stop, None, cx);
        self.conversation_redraw(cx);
        cx.notify();
    }

    /// Above the call dock, in every sidebar mode: what is playing, or paused, with previous/next,
    /// play and pause, the time, and a ✕. A click on the words goes back to the conversation.
    pub(super) fn now_playing(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.playing_state.viewer_video {
            return None;
        }
        let shown = self.playing_state.playback.as_ref()?;
        let failed = match &shown.state {
            PlayState::Ended => return None,
            PlayState::Failed { detail } => Some(detail.clone()),
            _ => None,
        };
        let playing = matches!(shown.state, PlayState::Playing | PlayState::Loading);
        let title = if shown.title.is_empty() { "Voice message".to_owned() } else { shown.title.clone() };
        let at = shown.position(now_ms());
        let time = match (&failed, shown.duration) {
            (Some(detail), _) => detail.clone(),
            (None, 0) => clock(at),
            // The length to the nearest second, as the message says it.
            (None, duration) => format!("{} / {}", clock(at), clock(duration.saturating_add(500))),
        };
        let (key, name) = (shown.conversation.clone(), title.clone());
        let show_steps = shown.has_previous || shown.has_next;
        let has_prev = shown.has_previous;
        let has_next = shown.has_next;
        let prev = show_steps.then(|| {
            div()
                .id("now-playing-prev")
                .flex_none()
                .size(px(22.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .when(has_prev, |el| {
                    el.cursor_pointer()
                        .hover(|style| style.bg(theme::hover()))
                        .tooltip(tip("Previous voice message", None))
                        .on_click(cx.listener(|this, _, _, cx| this.play_previous(cx)))
                })
                .child(glyph(
                    "icons/chevron-left.svg",
                    13.,
                    if has_prev { theme::text_soft() } else { theme::text_faint() },
                ))
        });
        let next = show_steps.then(|| {
            div()
                .id("now-playing-next")
                .flex_none()
                .size(px(22.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .when(has_next, |el| {
                    el.cursor_pointer()
                        .hover(|style| style.bg(theme::hover()))
                        .tooltip(tip("Next voice message", None))
                        .on_click(cx.listener(|this, _, _, cx| this.play_next(cx)))
                })
                .child(glyph(
                    "icons/chevron-right.svg",
                    13.,
                    if has_next { theme::text_soft() } else { theme::text_faint() },
                ))
        });
        let button = div()
            .id("now-playing-toggle")
            .role(gpui::Role::Button)
            .aria_label(if playing { "Pause" } else { "Play" })
            .tab_index(0)
            .flex_none()
            .size(px(28.))
            .rounded_full()
            .bg(theme::accent_soft())
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(theme::accent_halo()))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .tooltip(tip(if playing { "Pause" } else { "Play" }, None))
            .child(super::conversation::player_glyph(playing, 12., theme::accent_text()))
            .on_click(cx.listener(|this, _, _, cx| {
                let Some(shown) = this.playing_state.playback.clone() else {
                    return;
                };
                if matches!(shown.state, PlayState::Playing | PlayState::Loading) {
                    this.play_pause(cx);
                } else {
                    this.play_again(cx);
                }
            }));
        let words = div()
            .id("now-playing-words")
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(title.clone()))
            .tab_index(0)
            .flex_1()
            .min_w_0()
            .px(px(4.))
            .py(px(2.))
            .rounded(px(theme::R_CONTROL))
            .flex()
            .flex_col()
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
            .child(div().truncate().type_small().font_weight(theme::MEDIUM).text_color(theme::text()).child(SharedString::from(title)))
            .child(
                div()
                    .truncate()
                    .type_micro()
                    .text_color(if failed.is_some() { theme::danger() } else { theme::text_soft() })
                    .child(time),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.select(key.clone(), &name, cx)));
        let close = div()
            .id("now-playing-stop")
            .role(gpui::Role::Button)
            .aria_label("Stop")
            .tab_index(0)
            .flex_none()
            .size(px(24.))
            .rounded(px(theme::R_CONTROL))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .tooltip(tip("Stop", None))
            .child(glyph("icons/x.svg", 14., theme::text_soft()))
            .on_click(cx.listener(|this, _, _, cx| this.play_stop(cx)));
        Some(
            div()
                .w_full()
                .flex_none()
                .px(px(8.))
                .pt(px(7.))
                .pb(px(8.))
                .border_t_1()
                .border_color(theme::hairline())
                .child(
                    div()
                        .min_h(px(40.))
                        .px(px(6.))
                        .py(px(4.))
                        .rounded(px(theme::R_CONTROL))
                        .bg(theme::raised())
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .children(prev)
                        .child(button)
                        .children(next)
                        .child(words)
                        .child(close),
                ),
        )
    }

    /// Play on the now-playing bar of a paused or failed file: the file is still on disk.
    fn play_again(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = self.playing_state.playback.clone() else {
            return;
        };
        let Some(path) = self.playing_state.path.clone() else {
            return;
        };
        self.play(
            Play {
                account: shown.account,
                file: shown.file,
                path,
                conversation: shown.conversation,
                message: shown.message,
                title: shown.title,
                at: None,
                round: false,
                video: shown.video,
                muted: shown.muted,
                volume: shown.volume,
                looped: false,
            },
            cx,
        );
    }
}

/// For the sidebar's slot: the bar, when something is playing or paused.
pub(super) fn draw(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> Option<AnyElement> {
    shell.now_playing(cx).map(IntoElement::into_any_element)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speed_button_steps_through_the_speeds_and_says_them_plainly() {
        assert_eq!(next_rate(100), 150);
        assert_eq!(next_rate(150), 200);
        assert_eq!(next_rate(200), 50);
        assert_eq!(next_rate(50), 100);
        assert_eq!(next_rate(130), 150, "an unknown speed starts over from normal");
        assert_eq!([50, 100, 150, 200].map(rate_label), ["0.5×", "1×", "1.5×", "2×"]);
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(6_999), "0:06");
        assert_eq!(clock(83_000), "1:23");
    }

    /// A slot as `mediad` writes it: the header, then the pixels.
    fn slot(width: u32, height: u32, seq: u64, pixels: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; BGRA_HEADER];
        bytes[..4].copy_from_slice(&BGRA_MAGIC);
        bytes[4..8].copy_from_slice(&width.to_le_bytes());
        bytes[8..12].copy_from_slice(&height.to_le_bytes());
        bytes[12..16].copy_from_slice(&(width * height * 4).to_le_bytes());
        bytes[16..24].copy_from_slice(&seq.to_le_bytes());
        bytes.extend_from_slice(pixels);
        bytes
    }

    #[test]
    fn a_raw_ring_slot_is_read_as_it_lies_and_a_cleared_or_wrong_one_is_not() {
        let dir = std::env::temp_dir().join(format!("tinyclient-playing-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ring.bgra");
        let first = slot(2, 1, 7, &[1, 2, 3, 255, 4, 5, 6, 255]);
        let second = slot(1, 1, 8, &[9, 8, 7, 255]);
        let cleared = vec![0u8; BGRA_HEADER + 4];
        let offset = first.len();
        std::fs::write(&file, [first, second, cleared.clone()].concat()).unwrap();
        let path = file.display().to_string();
        assert_eq!(read_bgra_slot(&format!("bgra://{path}#0:2x1")), Some((2, 1, vec![1, 2, 3, 255, 4, 5, 6, 255])));
        assert_eq!(read_bgra_slot(&format!("bgra://{path}#{offset}:1x1")), Some((1, 1, vec![9, 8, 7, 255])));
        assert_eq!(read_bgra_slot(&format!("bgra://{path}#0:3x1")), None, "the size the event named is not the slot's");
        assert_eq!(read_bgra_slot(&format!("bgra://{path}#{}:1x1", offset + 36)), None, "a slot mid-rewrite has no header");
        assert_eq!(read_bgra_slot(&format!("bgra://{path}#999999:2x1")), None, "past the end");
        assert_eq!(read_bgra_slot("bgra://no-such-ring.bgra#0:2x1"), None);
        assert_eq!(read_bgra_slot("round.jpg"), None);
        let image = decode_video_frame(&format!("bgra://{path}#0:2x1")).expect("a RenderImage");
        assert_eq!((image.size(0).width.0, image.size(0).height.0), (2, 1));
        assert!(decode_video_frame("round.jpg").is_none(), "a JPEG that is not there is no frame");
        let _ = std::fs::remove_dir_all(dir);
    }
}
