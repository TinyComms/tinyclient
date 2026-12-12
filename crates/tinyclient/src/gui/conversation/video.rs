//! Inline GIFs and video previews use bounded frame packs. Ordinary video never downloads for
//! a preview until requested. Opening the tile goes to the viewer for playback with sound.
//! Muted round notes share a player, so only a visible note may start one.
//!
//! A round video message plays in the circle: mediad demuxes the MP4, decodes H.264 and hands
//! each frame over as a JPEG. A click pauses, the ring is how far along it is, and the speed is
//! the voice player's. Muted autoplay follows "Play GIFs and animated stickers".

use super::draw::{badge, play_disc};
use super::images::Picture;
use super::media;
use super::player;
use super::{Pane, Then};
use crate::gui::anim::{self, Autoplay};
use crate::gui::components::tip;
use crate::gui::playing::{self, Play};
use crate::gui::theme::{self, Type};
use gpui::{
    canvas, div, fill, img, point, prelude::*, px, size, Bounds, Context, ImageSource, MouseButton, ObjectFit,
    SharedString, Stateful, Div, Pixels, Window,
};
use protocol::{round_click, round_should_autoplay, Attachment, Message, PlayState, Playback, RoundClick, RoundPhase};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::f32::consts::{FRAC_PI_2, TAU};
use std::rc::Rc;

/// Keep the circular frame sharp on displays above 1×.
const ROUND_EDGE: u32 = 400;

fn phase(playback: Option<&Playback>, fetch_failed: bool) -> RoundPhase {
    if fetch_failed {
        return RoundPhase::Failed;
    }
    let Some(playback) = playback else {
        return RoundPhase::Idle;
    };
    match &playback.state {
        PlayState::Failed { .. } => RoundPhase::Failed,
        PlayState::Paused => RoundPhase::Paused,
        PlayState::Ended => RoundPhase::Ended,
        PlayState::Loading | PlayState::Playing if playback.muted => RoundPhase::Muted,
        PlayState::Loading | PlayState::Playing => RoundPhase::Sound,
    }
}

/// The post and slot distinguish repeats. A replacement file in an edited message must
/// never inherit the previous file's explicit permission to download or play.
pub(super) type Tile = (String, usize, String);

struct Spot {
    tile: Tile,
    bounds: Bounds<Pixels>,
    /// Only locally available round notes compete for the shared player.
    round: bool,
}

#[derive(Default)]
pub(super) struct Inline {
    drawn: Rc<RefCell<Vec<Spot>>>,
    visible: HashSet<Tile>,
    hovered: Option<Tile>,
    choices: HashMap<Tile, anim::Play>,
    round: Option<Tile>,
}

impl Inline {
    pub(super) fn begin_frame(&mut self) {
        self.drawn.borrow_mut().clear();
    }

    pub(super) fn choose(&mut self, tile: Tile, play: anim::Play) {
        self.choices.insert(tile, play);
    }

    pub(super) fn visible(&self, tile: &Tile) -> bool {
        self.visible.contains(tile)
    }

    pub(super) fn mode(&self, tile: &Tile, automatic: bool) -> anim::Play {
        self.playback(tile, automatic, anim::autoplay(), crate::gui::app::reduce_motion())
    }

    fn playback(&self, tile: &Tile, automatic: bool, setting: Autoplay, reduce: bool) -> anim::Play {
        if !self.visible.contains(tile) {
            return anim::Play::Poster;
        }
        if let Some(&play) = self.choices.get(tile) {
            return play;
        }
        let hover = self.hovered.as_ref() == Some(tile);
        if automatic && setting != Autoplay::Never && ((setting == Autoplay::Always && !reduce) || hover) {
            anim::Play::Inline
        } else {
            anim::Play::Poster
        }
    }

    /// List overscan also lays out rows. Only tiles intersecting the actual viewport can
    /// start a decode, and a round note stays current while its own circle is visible.
    fn settle(&mut self, viewport: Bounds<Pixels>, active: bool, setting: Autoplay, reduce: bool) -> (bool, Option<Tile>) {
        let mut visible = HashSet::new();
        let mut round = None;
        for spot in self.drawn.borrow_mut().drain(..) {
            if !active || !spot.bounds.intersects(&viewport) {
                continue;
            }
            if spot.round && (round.is_none() || self.round.as_ref() == Some(&spot.tile)) &&
                round_should_autoplay(setting == Autoplay::Always, setting == Autoplay::Hover,
                    self.hovered.as_ref() == Some(&spot.tile), reduce, active, RoundPhase::Idle) {
                round = Some(spot.tile.clone());
            }
            visible.insert(spot.tile);
        }
        let changed = self.visible != visible;
        if changed {
            self.visible = visible;
            if self.hovered.as_ref().is_some_and(|tile| !self.visible.contains(tile)) {
                self.hovered = None;
            }
        }
        (changed, round)
    }
}

impl Pane {
    pub(super) fn track_media(&self, tile: Stateful<Div>, key: Tile, round: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let drawn = self.inline.drawn.clone();
        let mark = key.clone();
        let tile = tile.child(canvas(move |bounds, _, _| {
            drawn.borrow_mut().push(Spot { tile: mark.clone(), bounds, round });
        }, |_, (), _, _| {}).absolute().inset_0());
        if !anim::badged(anim::Play::Inline) || anim::autoplay() == Autoplay::Never {
            return tile;
        }
        tile.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
            if *hovered {
                if this.inline.hovered.as_ref() == Some(&key) {
                    return;
                }
                this.inline.hovered = Some(key.clone());
            } else if this.inline.hovered.as_ref() == Some(&key) {
                this.inline.hovered = None;
            } else {
                return;
            }
            cx.notify();
        }))
    }

    /// Stopping a muted loop must never interrupt a user's audio or viewer playback.
    fn stop_round(&mut self, cx: &mut Context<Self>) {
        let (Some((message, _, file)), Some(key)) = (self.inline.round.take(), self.key().cloned()) else { return };
        let shell = self.shell.clone();
        cx.defer(move |cx| {
            let _ = shell.update(cx, |shell, cx| {
                if shell.playing_state.playback.as_ref().is_some_and(|p| {
                    p.conversation == key && p.message == message && p.file == file && p.muted && p.video && matches!(p.state, PlayState::Playing | PlayState::Loading)
                }) {
                    shell.play_stop(cx);
                }
            });
        });
    }

    pub(super) fn reset_inline(&mut self, cx: &mut Context<Self>) {
        self.stop_round(cx);
        self.inline = Inline::default();
    }

    pub(super) fn settle_inline(&mut self, window: &Window, cx: &mut Context<Self>) {
        let active = (window.is_window_active() || anim::shot_frames()) && self.viewer.is_none() && self.text_viewer.is_none();
        let (changed, candidate) = self.inline.settle(self.list.viewport_bounds(), active, anim::autoplay(), crate::gui::app::reduce_motion());
        if changed {
            cx.notify();
        }
        if self.inline.round == candidate {
            return;
        }
        if self.inline.round.is_some() {
            self.stop_round(cx);
            cx.notify();
            return;
        }
        let Some(tile) = candidate else { return };
        let Some(shell) = self.shell.upgrade() else { return };
        if self.play_after.is_some() || shell.read(cx).playing_state.playback.as_ref().is_some_and(|p| p.state != PlayState::Ended) {
            return;
        }
        if let Some(play) = self.round_request(&tile, true, Some(0)) {
            self.inline.round = Some(tile);
            cx.defer(move |cx| {
                shell.update(cx, |shell, cx| {
                    if shell.playing_state.playback.as_ref().is_none_or(|p| p.state == PlayState::Ended) {
                        shell.play(play, cx);
                    }
                });
            });
        }
    }

    /// Only ordinary videos carry a central play disc. A preview leaves the whole tile
    /// clickable for the viewer, where sound, scrubbing and full playback are available.
    pub(super) fn moving(&mut self, message: &Message, index: usize, tile: Stateful<Div>, preview: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let attachment = &message.attachments[index];
        if attachment.round {
            let unplayed_dot = message.media_unread.then(|| div().absolute().bottom(px(8.)).left(px(8.)).size(px(8.)).rounded_full().bg(theme::accent()));
            return self.round_note((message.id.clone(), index, attachment.file.id.clone()), attachment, tile, cx).children(unplayed_dot);
        }
        let words = (attachment.duration > 0).then(|| media::duration_label(attachment.duration));
        let mut tile = tile.when(!preview, |tile| tile.child(play_disc())).children(words.map(|words| badge(words).right(px(6.))));
        if let Some(tr) = attachment.transcript.as_ref().filter(|t| !t.is_empty()) {
            let captions_active = self.captions_on.contains(&attachment.file.id);
            let (cc_id, cc_vtt) = (attachment.file.id.clone(), tr.file.clone());
            let label = if captions_active { "Hide captions" } else { "Show captions" };
            let hit = if crate::gui::phone::active() { crate::gui::phone::tokens::TOUCH } else { 28. };
            let cc = div()
                .id(SharedString::from(format!("cc-{}", attachment.file.id)))
                .role(gpui::Role::Button)
                .tab_index(0)
                .aria_label(label)
                .absolute()
                .bottom(px(6.))
                .left(px(6.))
                .min_w(px(hit))
                .h(px(hit))
                .px(px(6.))
                .rounded(px(4.))
                .bg(if captions_active { theme::accent() } else { theme::media_dim() })
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .type_micro()
                .font_weight(theme::SEMIBOLD)
                .text_color(if captions_active { theme::on_accent() } else { theme::on_media() })
                .tooltip(tip(label, None))
                .child("CC")
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_captions(cc_id.clone(), cc_vtt.clone(), cx);
                }));
            if captions_active {
                let lines = self.transcript_lines(tr);
                let caption = if !lines.is_empty() {
                    let at = self
                        .playback_of(&attachment.file.id, cx)
                        .0
                        .as_ref()
                        .map(|p| p.position(crate::gui::playing::now_ms()));
                    at.and_then(|ms| protocol::active_caption(lines, ms))
                        .or_else(|| lines.first())
                        .map(|l| l.text.clone())
                } else if !tr.preview.is_empty() {
                    Some(tr.preview.clone())
                } else if tr.file.is_some() {
                    Some("Loading captions…".to_owned())
                } else {
                    None
                };
                if let Some(caption) = caption {
                    tile = tile.child(
                        div()
                            .absolute()
                            .bottom(px(hit + 10.))
                            .left(px(8.))
                            .right(px(8.))
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .bg(theme::media_dim())
                            .type_small()
                            .text_color(theme::on_media())
                            .child(caption),
                    );
                }
            }
            tile = tile.child(cc);
        }
        let id = message.id.clone();
        tile.aria_label(if preview { "Open video with sound" } else { "Play video" }).on_click(cx.listener(move |this, _, window, cx| {
            this.open_viewer(&id, index, window, cx);
        }))
    }

    fn round_note(&mut self, key: Tile, attachment: &Attachment, mut tile: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        let file_id = attachment.file.id.clone();
        let account = self.key().map(protocol::Key::account);
        let (playback, rate, live_frame) = self.shell.upgrade().map_or((None, 100, None), |shell| {
            let state = &shell.read(cx).playing_state;
            let playback = account.as_ref().and_then(|account| state.of(account, &file_id).cloned());
            let rate = playback.as_ref().map_or(state.rate(), |playback| playback.rate);
            let frame = account.as_ref().and_then(|account| state.video_frame(account, &file_id));
            (playback, rate, frame)
        });
        let fetching = self.play_after.as_ref().is_some_and(|(wanted, ..)| *wanted == file_id) || self.then.contains_key(&file_id);
        let now = playing::now_ms();
        let shown = player::shown(playback.as_ref(), fetching, attachment.file.failed.as_deref(), attachment.duration, now);
        let here = phase(playback.as_ref(), attachment.file.failed.is_some());
        if let Some(image) = live_frame {
            tile = tile.child(
                div()
                    .absolute()
                    .inset_0()
                    .overflow_hidden()
                    .rounded_full()
                    .child(img(ImageSource::Render(image)).size_full().object_fit(ObjectFit::Cover)),
            );
        } else if let Some(picture) = playback.as_ref().and_then(|playback| playback.picture.as_ref()) {
            if self.round_frame.as_ref().is_some_and(|(file, path)| file == &file_id && path != &picture.path) {
                self.let_go.push((self.round_frame.as_ref().map(|(_, path)| path.clone()).unwrap_or_default(), ROUND_EDGE));
            }
            self.round_frame = Some((file_id.clone(), picture.path.clone()));
            if let Picture::Ready(image) = self.picture(&picture.path, ROUND_EDGE, None, cx) {
                tile = tile.child(
                    div()
                        .absolute()
                        .inset_0()
                        .overflow_hidden()
                        .rounded_full()
                        .child(img(ImageSource::Render(image)).size_full().object_fit(ObjectFit::Cover)),
                );
            }
        }
        let fraction = shown.fraction();
        if matches!(here, RoundPhase::Sound | RoundPhase::Muted | RoundPhase::Paused) {
            tile = tile.child(progress_ring(fraction));
        }
        let active = matches!(here, RoundPhase::Sound | RoundPhase::Muted);
        let badge_words = match (fetching, here) {
            (true, _) => Some("Loading…".to_owned()),
            (_, RoundPhase::Failed) => Some("Open".to_owned()),
            (_, RoundPhase::Sound | RoundPhase::Muted | RoundPhase::Paused) => Some(playing::clock(shown.at)),
            _ => (attachment.duration > 0).then(|| media::duration_label(attachment.duration)),
        };
        if !active {
            tile = tile.child(play_disc());
        }
        let show_speed = matches!(here, RoundPhase::Sound | RoundPhase::Muted | RoundPhase::Paused | RoundPhase::Ended);
        if badge_words.is_some() || show_speed {
            let speed_file = file_id.clone();
            let mut pills = div()
                .absolute()
                .bottom(px(10.))
                .left_0()
                .right_0()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(4.));
            if let Some(words) = badge_words {
                pills = pills.child(
                    div()
                        .h(px(18.))
                        .px(px(6.))
                        .rounded_full()
                        .bg(super::tokens::badge())
                        .flex()
                        .items_center()
                        .type_micro()
                        .text_color(theme::on_accent())
                        .child(words),
                );
            }
            if show_speed {
                pills = pills.child(
                    div()
                        .id("round-speed")
                        .px(px(6.))
                        .h(px(18.))
                        .rounded_full()
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::hairline())
                        .flex()
                        .items_center()
                        .type_micro()
                        .font_weight(theme::SEMIBOLD)
                        .text_color(theme::accent_text())
                        .cursor_pointer()
                        .child(playing::rate_label(rate))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let Some(account) = this.key().map(protocol::Key::account) else {
                                return;
                            };
                            let file = speed_file.clone();
                            let _ = this.shell.update(cx, |shell, cx| shell.play_faster(&account, &file, cx));
                        })),
                );
            }
            tile = tile.child(pills);
        }
        let attached = attachment.clone();
        let tip_words = match here {
            RoundPhase::Failed => "Play in your video player",
            RoundPhase::Muted => "Play with sound",
            RoundPhase::Sound => "Pause",
            _ => "Play",
        };
        tile.rounded_full()
            .overflow_hidden()
            .tooltip(tip(tip_words, None))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                match round_click(here) {
                    RoundClick::System => this.fetch_then(&attached, Then::Open, cx),
                    RoundClick::Pause => {
                        let _ = this.shell.update(cx, |shell, cx| shell.play_pause(cx));
                    }
                    RoundClick::Sound { at } => {
                        this.inline.round = None;
                        if let Some(play) = this.round_request(&key, false, at) {
                            let _ = this.shell.update(cx, |shell, cx| shell.play(play, cx));
                            return;
                        }
                        this.round_after = true;
                        this.play_after = Some((attached.file.id.clone(), key.0.clone(), key.1, at));
                        this.fetch(vec![attached.file.id.clone()], None, attached.file.failed.is_some(), cx);
                    }
                }
            }))
    }

    /// What to ask chatd, once the round note is on disk.
    fn round_request(&self, tile: &Tile, muted: bool, at: Option<u32>) -> Option<Play> {
        let message = self.find(&tile.0)?;
        let attachment = message.attachments.get(tile.1).filter(|a| a.round && a.file.id == tile.2)?;
        let file = &attachment.file.id;
        let key = self.key()?;
        let path = attachment.file.path.clone().or_else(|| self.known.get(file).cloned())?;
        let title = if message.sender.name.is_empty() { "Video message".to_owned() } else { message.sender.name.clone() };
        Some(Play {
            account: key.account(),
            file: file.to_owned(),
            path,
            conversation: key.clone(),
            message: message.id.clone(),
            title,
            at,
            round: true,
            video: true,
            muted,
            volume: if muted { 0 } else { 100 },
            looped: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anim::Play as Mode;

    fn area(top: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(top)), size(px(180.), px(180.)))
    }

    #[test]
    fn inline_choices_are_per_post_and_never_decode_in_overscan() {
        let mut inline = Inline::default();
        let one = ("post-a".to_owned(), 0, "shared".to_owned());
        let two = ("post-b".to_owned(), 0, "shared".to_owned());
        let clip = ("post-b".to_owned(), 1, "clip".to_owned());
        let edited = ("post-b".to_owned(), 1, "replacement".to_owned());
        inline.visible.extend([one.clone(), two.clone(), clip.clone(), edited.clone()]);
        assert_eq!(inline.playback(&one, true, Autoplay::Always, true), Mode::Poster);
        assert_eq!(inline.playback(&clip, false, Autoplay::Always, false), Mode::Poster);
        inline.hovered = Some(one.clone());
        assert_eq!(inline.playback(&one, true, Autoplay::Always, true), Mode::Inline);
        assert_eq!(inline.playback(&one, true, Autoplay::Hover, false), Mode::Inline);
        assert_eq!(inline.playback(&one, true, Autoplay::Never, false), Mode::Poster);
        inline.choose(one.clone(), Mode::Paused(3));
        inline.choose(clip.clone(), Mode::Asked);
        assert_eq!(inline.playback(&one, true, Autoplay::Always, false), Mode::Paused(3));
        assert_eq!(inline.playback(&two, true, Autoplay::Always, false), Mode::Inline);
        assert_eq!(inline.playback(&clip, false, Autoplay::Never, true), Mode::Asked);
        assert_eq!(inline.playback(&edited, false, Autoplay::Never, true), Mode::Poster);
        inline.drawn.borrow_mut().push(Spot { tile: clip.clone(), bounds: area(240.), round: false });
        assert_eq!(inline.settle(area(0.), true, Autoplay::Always, false), (true, None));
        assert_eq!(inline.playback(&clip, false, Autoplay::Never, true), Mode::Poster);
    }

    #[test]
    fn only_one_visible_round_note_can_autoplay_and_it_keeps_priority() {
        let mut inline = Inline::default();
        let first = ("a".to_owned(), 0, "file-a".to_owned());
        let current = ("b".to_owned(), 0, "file-b".to_owned());
        inline.round = Some(current.clone());
        let draw = |inline: &Inline, top| {
            inline.drawn.borrow_mut().extend([
                Spot { tile: first.clone(), bounds: area(-90.), round: true },
                Spot { tile: current.clone(), bounds: area(top), round: true },
            ]);
        };
        draw(&inline, 90.);
        assert_eq!(inline.settle(area(0.), true, Autoplay::Always, false).1, Some(current.clone()));
        draw(&inline, 260.);
        assert_eq!(inline.settle(area(0.), true, Autoplay::Always, false).1, Some(first.clone()));
        for (active, setting, reduced) in [
            (false, Autoplay::Always, false),
            (true, Autoplay::Always, true),
            (true, Autoplay::Never, false),
            (true, Autoplay::Hover, false),
        ] {
            draw(&inline, 90.);
            assert_eq!(inline.settle(area(0.), active, setting, reduced).1, None);
        }
    }
}

/// Dots around the circle, lit for `fraction` of the way from the top.
fn progress_ring(fraction: f32) -> impl IntoElement {
    let fraction = fraction.clamp(0., 1.);
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let steps = 48i32;
            let lit = (fraction * steps as f32).round() as i32;
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let center_x = f32::from(bounds.origin.x) + width / 2.;
            let center_y = f32::from(bounds.origin.y) + height / 2.;
            let radius = width.min(height) / 2. - 3.;
            if radius <= 0. {
                return;
            }
            for step in 0..steps {
                let angle = -FRAC_PI_2 + (step as f32 / steps as f32) * TAU;
                let color = if step < lit { theme::accent() } else { theme::hairline() };
                let at = point(px(center_x + radius * angle.cos() - 1.5), px(center_y + radius * angle.sin() - 1.5));
                window.paint_quad(fill(Bounds::new(at, size(px(3.), px(3.))), color));
            }
        },
    )
    .absolute()
    .inset_0()
}
