//! The image viewer: one picture over the whole window, at fit or at its own size, with the
//! rest of the conversation's pictures a key away.

use super::draw::open_file;
use super::icons::{icon, Icon};
use super::images::Picture;
use super::media::{self, Shape};
use super::tokens;
use super::Pane;
use crate::gui::anim::{self, Play};
use crate::gui::components::place::{placed, Layer, Place};
use crate::gui::components::{glyph, menu, menu_item, menu_separator, tip, Avatar, NO_GLYPH};
use crate::gui::chrome;
use crate::gui::layout::{drags_window, TOP_BAR};
use crate::gui::playing;
use crate::gui::theme::{self, Type};
use crate::gui::time;
use crate::view::now;
use gpui::{
    anchored, canvas, deferred, div, img, point, prelude::*, px, relative, AnyElement, Bounds, ClipboardItem, Context, Div, ElementId,
    Image, ImageFormat, ImageSource, KeyDownEvent, MouseButton, ObjectFit, Pixels, Point, Stateful, Window,
};
use std::cell::Cell;
use protocol::{Attachment, MediaFile, Message, PlayState};
use std::path::PathBuf;
use std::rc::Rc;

/// The longest side the original is ever decoded to, however far it is zoomed: 64 MB.
const MOST_EDGE: u32 = 4096;
const FOOTER: f32 = 72.;
const SIDE: f32 = 64.;
/// The stops the zoom buttons and keys move between.
const STOPS: [f32; 11] = [0.1, 0.25, 0.5, 0.75, 1., 1.5, 2., 3., 4., 6., 8.];

/// The zoom that fits a picture of `natural` pixels in `room` points at `scale`, in screen
/// pixels a picture pixel. Never past one point a pixel, as its row draws it: a small picture
/// opens no larger than it was shown.
pub fn fit_zoom(natural: (f32, f32), room: (f32, f32), scale: f32) -> f32 {
    let (wide, tall) = (natural.0.max(1.), natural.1.max(1.));
    (room.0 / wide).min(room.1 / tall).min(1.) * scale
}

/// The next stop up or down from `zoom`. Fit is rarely on a stop, so it moves to the nearest
/// one in that direction.
pub fn step_zoom(zoom: f32, closer: bool) -> f32 {
    let near = |stop: f32| (stop - zoom).abs() < 0.005;
    if closer {
        STOPS.iter().copied().find(|stop| *stop > zoom && !near(*stop)).unwrap_or(STOPS[STOPS.len() - 1])
    } else {
        STOPS.iter().rev().copied().find(|stop| *stop < zoom && !near(*stop)).unwrap_or(STOPS[0])
    }
}

/// The longest side to decode the original to: what it covers on screen at this zoom, in
/// device pixels, and never more than it has or than [`MOST_EDGE`]. Fitted in a small window, a
/// large photo costs the window's pixels, not its own.
pub fn viewer_edge(natural: (u32, u32), zoom: f32) -> u32 {
    let longest = natural.0.max(natural.1);
    if longest == 0 {
        return MOST_EDGE;
    }
    let shown = (longest as f32 * zoom).ceil() as u32;
    shown.clamp(1, longest.min(MOST_EDGE))
}

/// Keeps a pan within what there is to see: a side that fits the room stays centered, and one
/// that does not can be dragged until its edge reaches the room's.
pub fn clamp_pan(pan: (f32, f32), drawn: (f32, f32), room: (f32, f32)) -> (f32, f32) {
    let most = |drawn: f32, room: f32| ((drawn - room) / 2.).max(0.);
    let (x, y) = (most(drawn.0, room.0), most(drawn.1, room.1));
    (pan.0.clamp(-x, x), pan.1.clamp(-y, y))
}

/// What the clipboard is told a file is, from how it starts.
fn clipboard_format(head: &[u8]) -> Option<ImageFormat> {
    match head {
        [0x89, b'P', b'N', b'G', ..] => Some(ImageFormat::Png),
        [0xff, 0xd8, ..] => Some(ImageFormat::Jpeg),
        [b'G', b'I', b'F', ..] => Some(ImageFormat::Gif),
        [b'B', b'M', ..] => Some(ImageFormat::Bmp),
        [b'I', b'I', ..] | [b'M', b'M', ..] => Some(ImageFormat::Tiff),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some(ImageFormat::Webp),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct ResumeVideo {
    at: u32,
    paused: bool,
    volume: u8,
}

impl ResumeVideo {
    fn from_playback(state: &PlayState, at: u32, muted: bool, volume: u8) -> Self {
        Self {
            at: if matches!(state, PlayState::Ended) { 0 } else { at },
            paused: matches!(state, PlayState::Paused | PlayState::Ended),
            volume: if muted { 0 } else { volume },
        }
    }
}

pub struct Viewer {
    message: String,
    attachment: usize,
    /// Screen pixels a picture pixel, so 100% is the picture's own pixels whatever the screen's
    /// scale. `None` is fitted to the window.
    zoom: Option<f32>,
    /// How far the picture is dragged from the middle, in points.
    pan: (f32, f32),
    /// The pointer and the pan when a drag began.
    grab: Option<(Point<Pixels>, (f32, f32))>,
    /// The drag moved, so the release is not a click.
    dragged: bool,
    /// What the last save or copy said.
    note: Option<String>,
    /// The file the last save wrote, so the note can show it in its folder.
    saved: Option<PathBuf>,
    /// The sizes the original was asked to be decoded at, as `(path, edge)`: each goes once a
    /// larger or smaller one shows, and all of them when the viewer moves on or closes.
    decoded: Vec<(String, u32)>,
    /// File id of the video already requested for full download.
    fetched_video: Option<String>,
    /// Cancels the previous stall timer on retry, step, quality change or close.
    download_watch: Option<gpui::Task<()>>,
    /// Position and intent while the newly chosen rendition is still downloading.
    resume: Option<ResumeVideo>,
    /// File id of the video already started in `mediad --play`.
    started_video: Option<String>,
    /// Volume percent (`0..=100`) remembered for the viewed video.
    volume: u8,
    /// Selected alternative quality file id (`Attachment::variants`), or `None` for the original.
    quality: Option<String>,
    /// Overflow `…` menu open on narrow desktop viewports.
    menu: bool,
    menu_anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// Full-screen text/code viewer opened from "Expand" on an inline text attachment preview (#385).
pub struct TextViewer {
    pub attachment: Attachment,
    pub file_id: String,
    pub language: &'static str,
    pub text: String,
    pub loading_full: bool,
    pub truncated: bool,
    pub copied: bool,
    download: bool,
}

impl TextViewer {
    fn meeting(message_id: &str, title: String) -> Self {
        let file_id = format!("meeting-transcript:{message_id}");
        Self {
            attachment: Attachment::new(title, protocol::MediaFile::new(&file_id, protocol::MediaKind::File)),
            file_id,
            language: "",
            text: String::new(),
            loading_full: true,
            truncated: false,
            copied: false,
            download: false,
        }
    }
}

/// What is kept around the picture: the sides, the bar above it, the caption below. A phone
/// shows the picture edge to edge, under the status bar's band and its own strip, over the home
/// indicator's.
fn margins() -> (f32, f32, f32) {
    if crate::gui::phone::active() {
        use crate::gui::phone::tokens;
        (0., tokens::safe_top() + tokens::NAV, FOOTER + tokens::safe_bottom())
    } else {
        (SIDE, TOP_BAR, FOOTER)
    }
}

/// The space the picture is fitted into, for a window this size.
fn room_in(wide: f32, tall: f32) -> (f32, f32) {
    let (side, top, bottom) = margins();
    ((wide - 2. * side).max(1.), (tall - top - bottom).max(1.))
}

fn bar_button(id: impl Into<ElementId>, which: Icon) -> Stateful<Div> {
    bar_control(id).child(icon(which, 16., theme::on_media()))
}

fn bar_control(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(32.))
        .flex_none()
        .rounded(px(theme::R_CONTROL))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(theme::media_hover()))
        .active(|style| style.bg(theme::media_pressed()))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

fn side_button(id: impl Into<ElementId>, which: Icon) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .size(px(40.))
        .rounded_full()
        .bg(theme::overlay())
        .border_1()
        .border_color(theme::overlay_edge())
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(tokens::float_hover()))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(icon(which, 20., theme::text()))
}

impl Pane {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn share_viewed(&mut self, cx: &mut Context<Self>) {
        if self.viewed_protected(cx) {
            return;
        }
        let Some((_, attachment)) = self.viewed() else { return };
        let path = attachment.file.path.as_ref().or_else(|| self.known.get(&attachment.file.id));
        if let Some(path) = path {
            crate::mobile_share::share_file(path, &media::disk_name(&attachment));
        } else {
            self.say("Wait for the attachment to finish downloading.".into(), cx);
        }
    }

    /// Every picture held, oldest first: single pictures, grid tiles, GIFs and videos. The
    /// viewer is where an MP4 plays. A spoiler nobody opened stays closed.
    fn pictures(&self) -> Vec<(Rc<Message>, usize)> {
        let root = self.open.as_ref().and_then(|open| open.root.as_ref()).map(|(root, _)| root);
        root.into_iter()
            .chain(&self.window.messages)
            .flat_map(|message| {
                message.attachments.iter().enumerate().filter_map(move |(ix, attachment)| {
                    let shown = match media::shape(attachment) {
                        Shape::Image | Shape::Gif | Shape::Video => true,
                        _ => false,
                    };
                    let open = !media::is_spoiler(attachment) || self.shown.contains(&attachment.file.id);
                    (shown && open).then(|| (message.clone(), ix))
                })
            })
            .collect()
    }

    pub(super) fn open_viewer(&mut self, message: &str, attachment: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_viewed_video(cx);
        self.let_go_originals();
        self.viewer = Some(Viewer {
            message: message.to_owned(),
            attachment,
            zoom: None,
            pan: (0., 0.),
            grab: None,
            dragged: false,
            note: None,
            saved: None,
            decoded: Vec::new(),
            fetched_video: None,
            download_watch: None,
            resume: None,
            started_video: None,
            volume: 100,
            quality: None,
            menu: false,
            menu_anchor: Rc::new(Cell::new(None)),
        });
        self.hover = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn close_viewer(&mut self, cx: &mut Context<Self>) {
        self.stop_viewed_video(cx);
        self.let_go_originals();
        self.viewer = None;
        cx.notify();
    }

    /// Stops any video playback started by the viewer so audio/video never leaks past close or step.
    fn stop_viewed_video(&mut self, cx: &mut Context<Self>) {
        let Some(file_id) = self.viewer.as_mut().and_then(|viewer| viewer.started_video.take()) else {
            return;
        };
        let Some(account) = self.key().map(protocol::Key::account) else {
            return;
        };
        // Android Back enters through Shell -> panes_back -> close_viewer.
        // Finish that update before touching Shell again. Check ownership at
        // execution time so switching files can't stop unrelated playback.
        let shell = self.shell.clone();
        cx.defer(move |cx| {
            let _ = shell.update(cx, |shell, cx| {
                if shell.playing_state.of(&account, &file_id).is_some() {
                    shell.play_stop(cx);
                }
            });
        });
    }

    fn change_video_quality(&mut self, quality: Option<String>, cx: &mut Context<Self>) {
        let Some(viewer) = &self.viewer else { return };
        if viewer.quality == quality {
            return;
        }
        let resume = viewer.started_video.as_ref()
            .and_then(|id| self.playback_of(id, cx).0)
            .map(|p| ResumeVideo::from_playback(&p.state, p.position(playing::now_ms()), p.muted, p.volume))
            .or(viewer.resume);
        self.stop_viewed_video(cx);
        if let Some(viewer) = self.viewer.as_mut() {
            viewer.resume = resume;
            if let Some(saved) = resume {
                viewer.volume = saved.volume;
            }
            viewer.quality = quality;
            viewer.fetched_video = None;
            viewer.download_watch = None;
        }
        cx.notify();
    }

    /// Active media file for the viewed attachment, honoring the selected quality variant.
    fn active_viewed_file(&self, attachment: &Attachment) -> MediaFile {
        let chosen = self.viewer.as_ref().and_then(|v| v.quality.as_deref());
        attachment
            .variants
            .iter()
            .find(|v| Some(v.id.as_str()) == chosen)
            .cloned()
            .unwrap_or_else(|| attachment.file.clone())
    }

    fn viewed_file_path(&self, file: &MediaFile) -> Option<String> {
        file.path.clone().or_else(|| self.known.get(&file.id).cloned())
    }

    /// Builds a `playing::Play` request for the currently viewed video once its file is on disk.
    fn viewed_video_play(&self, at: Option<u32>, volume: u8) -> Option<playing::Play> {
        let (message, attachment) = self.viewed()?;
        if !media::is_video(&attachment) {
            return None;
        }
        let key = self.key()?;
        let active = self.active_viewed_file(&attachment);
        let path = self.viewed_file_path(&active)?;
        let gif = media::shape(&attachment) == Shape::Gif;
        let title = if !attachment.name.is_empty() {
            attachment.name.clone()
        } else if !message.sender.name.is_empty() {
            message.sender.name.clone()
        } else {
            "Video".to_owned()
        };
        Some(playing::Play {
            account: key.account(),
            file: active.id,
            path,
            conversation: key.clone(),
            message: message.id.clone(),
            title,
            at,
            round: false,
            video: true,
            muted: volume == 0,
            volume,
            looped: gif,
        })
    }

    fn fetch_viewed_video(&mut self, file: &MediaFile, retry: bool, cx: &mut Context<Self>) {
        if retry {
            let mut cleared = file.clone();
            cleared.failed = None;
            self.landed(&cleared, false, cx);
            self.stream_progress.remove(&file.id);
        }
        let Some(viewer) = self.viewer.as_mut() else { return };
        let id = file.id.clone();
        viewer.fetched_video = Some(id.clone());
        viewer.started_video = None;
        // The daemon acknowledges a queued download before it finishes. An interrupted
        // adapter may never send the final change. Allow slow transfers while bytes advance.
        viewer.download_watch = Some(cx.spawn(async move |this, cx| {
            let mut seen = 0;
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(90)).await;
                let progressing = this.update(cx, |this, cx| {
                    if !this.fetching.contains(&id) || this.known.contains_key(&id) {
                        return false;
                    }
                    let loaded = this.stream_progress.get(&id).map_or(0, |progress| progress.1);
                    if loaded > seen {
                        seen = loaded;
                        return true;
                    }
                    this.download_failed(&id, "The download stopped responding. Try again.", cx);
                    false
                });
                if !matches!(progressing, Ok(true)) {
                    break;
                }
            }
        }));
        self.fetch(vec![file.id.clone()], None, retry, cx);
    }

    /// Starts or toggles playback for the video currently open in the viewer.
    fn toggle_viewed_video(&mut self, cx: &mut Context<Self>) {
        let Some((_, attachment)) = self.viewed() else {
            return;
        };
        if !media::is_video(&attachment) {
            return;
        }
        let active = self.active_viewed_file(&attachment);
        let (playback, _) = self.playback_of(&active.id, cx);
        let is_active = playback
            .as_ref()
            .is_some_and(|p| matches!(p.state, PlayState::Playing | PlayState::Loading));
        if is_active {
            let _ = self.shell.update(cx, |shell, cx| shell.play_pause(cx));
            return;
        }
        let at = match playback.as_ref().map(|p| &p.state) {
            Some(PlayState::Paused) => None,
            _ => Some(self.viewer.as_ref().and_then(|v| v.resume).map_or(0, |saved| saved.at)),
        };
        let vol = self.viewer.as_ref().map_or(100, |v| v.volume);
        if let Some(play) = self.viewed_video_play(at, vol) {
            if let Some(viewer) = self.viewer.as_mut() {
                viewer.resume = None;
                viewer.started_video = Some(play.file.clone());
            }
            let _ = self.shell.update(cx, |shell, cx| shell.play(play, cx));
        } else {
            if let Some(saved) = self.viewer.as_mut().and_then(|v| v.resume.as_mut()) {
                saved.paused = false;
            }
            self.fetch_viewed_video(&active, active.failed.is_some(), cx);
            cx.notify();
        }
    }

    /// Seeks the viewed video to `at_ms`, starting playback there if it is not yet loaded.
    fn seek_viewed_video(&mut self, at_ms: u32, cx: &mut Context<Self>) {
        let Some((_, attachment)) = self.viewed() else {
            return;
        };
        if !media::is_video(&attachment) {
            return;
        }
        let active = self.active_viewed_file(&attachment);
        let (playback, _) = self.playback_of(&active.id, cx);
        if playback
            .as_ref()
            .is_some_and(|p| matches!(p.state, PlayState::Playing | PlayState::Loading | PlayState::Paused))
        {
            let _ = self.shell.update(cx, |shell, cx| shell.play_seek(at_ms, cx));
            return;
        }
        let vol = self.viewer.as_ref().map_or(100, |v| v.volume);
        if let Some(saved) = self.viewer.as_mut().and_then(|v| v.resume.as_mut()) {
            saved.at = at_ms;
            if saved.paused {
                cx.notify();
                return;
            }
        }
        if let Some(play) = self.viewed_video_play(Some(at_ms), vol) {
            if let Some(viewer) = self.viewer.as_mut() {
                viewer.resume = None;
                viewer.started_video = Some(play.file.clone());
            }
            let _ = self.shell.update(cx, |shell, cx| shell.play(play, cx));
        }
    }

    /// Cycles volume (`100% -> 50% -> Muted -> 100%`) live on the viewed video.
    fn cycle_viewed_volume(&mut self, cx: &mut Context<Self>) {
        let Some(viewer) = self.viewer.as_mut() else {
            return;
        };
        let next = if viewer.volume == 0 {
            100
        } else if viewer.volume > 50 {
            50
        } else {
            0
        };
        viewer.volume = next;
        if let Some(saved) = viewer.resume.as_mut() {
            saved.volume = next;
        }
        let started = viewer.started_video.clone();
        if started.is_some_and(|id| self.playback_of(&id, cx).0.is_some()) {
            let _ = self.shell.update(cx, |shell, cx| shell.play_volume(next, cx));
        }
        cx.notify();
    }

    /// A full-screen original is the largest thing a pane decodes: it goes as soon as the
    /// viewer stops showing it, not when the budget next needs the room.
    fn let_go_originals(&mut self) {
        if let Some(viewer) = self.viewer.as_mut() {
            self.let_go.append(&mut viewer.decoded);
        }
    }

    fn viewed(&self) -> Option<(Rc<Message>, Attachment)> {
        let viewer = self.viewer.as_ref()?;
        let message = self.find(&viewer.message)?;
        let attachment = message.attachments.get(viewer.attachment)?.clone();
        Some((message, attachment))
    }

    /// The next picture, or the one before.
    pub(super) fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let pictures = self.pictures();
        let next = {
            let Some(viewer) = self.viewer.as_ref() else {
                return;
            };
            let at = pictures.iter().position(|(message, ix)| message.id == viewer.message && *ix == viewer.attachment);
            let Some(next) = at.and_then(|at| at.checked_add_signed(by)).and_then(|at| pictures.get(at)) else {
                return;
            };
            (next.0.id.clone(), next.1)
        };
        self.stop_viewed_video(cx);
        let Some(viewer) = self.viewer.as_mut() else {
            return;
        };
        self.let_go.append(&mut viewer.decoded);
        viewer.message = next.0;
        viewer.attachment = next.1;
        viewer.zoom = None;
        viewer.pan = (0., 0.);
        viewer.note = None;
        viewer.saved = None;
        viewer.fetched_video = None;
        viewer.started_video = None;
        viewer.download_watch = None;
        viewer.resume = None;
        viewer.volume = 100;
        viewer.quality = None;
        cx.notify();
    }

    /// Fit (`None`) or so many screen pixels a picture pixel.
    pub(super) fn zoom(&mut self, zoom: Option<f32>, cx: &mut Context<Self>) {
        if let Some(viewer) = self.viewer.as_mut() {
            viewer.zoom = zoom.map(|zoom| zoom.clamp(STOPS[0], STOPS[STOPS.len() - 1]));
            if zoom.is_none() {
                viewer.pan = (0., 0.);
            }
            cx.notify();
        }
    }

    /// One stop in or out from where it is. `fit` is what fitted comes to now.
    fn zoom_step(&mut self, closer: bool, fit: f32, cx: &mut Context<Self>) {
        let now = self.viewer.as_ref().and_then(|viewer| viewer.zoom).unwrap_or(fit);
        self.zoom(Some(step_zoom(now, closer)), cx);
    }

    /// What fitted comes to for the picture on show, from its size and the window's.
    fn fit_now(&self, window: &Window) -> f32 {
        let Some((_, attachment)) = self.viewed() else {
            return 1.;
        };
        let size = window.viewport_size();
        let room = room_in(f32::from(size.width), f32::from(size.height));
        fit_zoom((attachment.file.width as f32, attachment.file.height as f32), room, window.scale_factor())
    }

    /// The picture on show rides a protected message: says so, and nothing is copied or saved.
    fn viewed_protected(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.viewed().is_some_and(|(message, _)| message.protected) {
            return false;
        }
        if let Some(viewer) = self.viewer.as_mut() {
            viewer.note = Some("The sender does not allow copying or saving this.".to_owned());
            viewer.saved = None;
            cx.notify();
        }
        true
    }

    /// Puts the original on the clipboard as the picture it is, not as a path.
    fn copy_viewed(&mut self, cx: &mut Context<Self>) {
        if self.viewed_protected(cx) {
            return;
        }
        let Some(path) = self.viewed().and_then(|(_, attachment)| attachment.file.path) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    let bytes = std::fs::read(path).ok()?;
                    Some(Image::from_bytes(clipboard_format(&bytes)?, bytes))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(image) = &read {
                    cx.write_to_clipboard(ClipboardItem::new_image(image));
                }
                if let Some(viewer) = this.viewer.as_mut() {
                    viewer.note = Some(if read.is_some() { "Copied".to_owned() } else { "Couldn't copy this picture".to_owned() });
                    viewer.saved = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Copies the original into Downloads, under a name that is not taken.
    fn save_viewed(&mut self, cx: &mut Context<Self>) {
        if self.viewed_protected(cx) {
            return;
        }
        let Some((_, attachment)) = self.viewed() else {
            return;
        };
        let active = self.active_viewed_file(&attachment);
        let Some(from) = self.viewed_file_path(&active) else {
            return;
        };
        let name = media::disk_name(&attachment);
        // Resolved here, on a thread that can ask the system. The copy itself is off this thread.
        let Some(folder) = crate::host::downloads_dir() else {
            self.note_save(None, cx);
            return;
        };
        cx.spawn(async move |this, cx| {
            let saved = cx.background_executor().spawn(async move { crate::host::save_into(&folder, &name, std::path::Path::new(&from)) }).await;
            let _ = this.update(cx, |this, cx| this.note_save(saved, cx));
        })
        .detach();
    }

    /// Asks where to put the original, then copies it there.
    fn save_viewed_as(&mut self, cx: &mut Context<Self>) {
        if self.viewed_protected(cx) {
            return;
        }
        let Some((_, attachment)) = self.viewed() else {
            return;
        };
        let active = self.active_viewed_file(&attachment);
        let Some(from) = self.viewed_file_path(&active) else {
            return;
        };
        self.save_attachment_as(from, media::disk_name(&attachment), cx);
    }

    /// "Save as…" for a file already on disk: the viewer, or a file attachment's menu.
    pub(super) fn save_attachment_as(&mut self, from: String, name: String, cx: &mut Context<Self>) {
        let start = crate::host::downloads_or_home();
        let asked = cx.prompt_for_new_path(&start, Some(&name));
        cx.spawn(async move |this, cx| {
            let selected = asked.await;
            let Ok(Ok(Some(path))) = selected else {
                return;
            };
            let saved = cx.background_executor().spawn(async move { crate::host::copy_downloaded(std::path::Path::new(&from), &path).ok() }).await;
            let _ = this.update(cx, |this, cx| this.note_save(saved, cx));
        })
        .detach();
    }

    /// The viewer's note after a save. With no viewer open, the window's toast offers the folder.
    fn note_save(&mut self, saved: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.viewer.is_none() {
            let _ = self.shell.update(cx, |shell, cx| match saved {
                Some(path) => shell.toast_reveal(path, cx),
                None => shell.toast(Some(("icons/circle-alert.svg", theme::danger())), crate::host::COULD_NOT_SAVE, cx),
            });
            return;
        }
        if let Some(viewer) = self.viewer.as_mut() {
            match saved {
                Some(path) => {
                    viewer.note = Some(crate::host::SAVED_DOWNLOADS.to_owned());
                    viewer.saved = Some(path);
                }
                None => {
                    viewer.note = Some(crate::host::COULD_NOT_SAVE.to_owned());
                    viewer.saved = None;
                }
            }
        }
        cx.notify();
    }

    fn open_viewed(&mut self, preview: bool, cx: &mut Context<Self>) {
        let Some((_, attachment)) = self.viewed() else {
            return;
        };
        let name = media::disk_name(&attachment);
        let active = self.active_viewed_file(&attachment);
        let Some(path) = self.viewed_file_path(&active) else {
            let mut target = attachment;
            target.file = active;
            self.fetch_then(&target, if preview { super::Then::Open } else { super::Then::QuickLook }, cx);
            return;
        };
        if preview && media::is_video(&attachment) {
            open_file(&path, &name, super::Then::Open, cx);
            return;
        }
        if preview && crate::gui::links_through_gpui() {
            // A phone has no `xdg-open` or `open -a Preview`: GPUI opens the file's URL here.
            cx.open_url(&format!("file://{path}"));
        } else if preview {
            // Windows opens it through the shell, never through a command line.
            #[cfg(windows)]
            std::thread::spawn(move || drop(crate::gui::call::open_path(std::path::Path::new(&path))));
            #[cfg(not(windows))]
            std::thread::spawn(move || {
                let _ = {
                    #[cfg(target_os = "macos")]
                    {
                        std::process::Command::new("/usr/bin/open").args(["-a", "Preview"]).arg(&path)
                    }
                    #[cfg(target_os = "linux")]
                    {
                        std::process::Command::new("xdg-open").arg(&path)
                    }
                    // Other targets (phones) take the GPUI branch above; this keeps them compiling.
                    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                    {
                        std::process::Command::new("true")
                    }
                }
                .status();
            });
        } else {
            open_file(&path, &name, super::Then::QuickLook, cx);
        }
    }

    /// True when the key was the viewer's.
    pub(super) fn viewer_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        let command = crate::gui::shortcuts::primary(keys.modifiers);
        let fit = self.fit_now(window);
        match (keys.key.as_str(), command) {
            ("escape", _) => self.close_viewer(cx),
            ("left", false) => self.step(-1, cx),
            ("right", false) => self.step(1, cx),
            ("0", true) => self.zoom(None, cx),
            ("1", true) => self.zoom(Some(1.), cx),
            ("=" | "+", _) => self.zoom_step(true, fit, cx),
            ("-", _) => self.zoom_step(false, fit, cx),
            ("c", true) => self.copy_viewed(cx),
            ("s", true) if keys.modifiers.shift => self.save_viewed_as(cx),
            ("s", true) => self.save_viewed(cx),
            ("space", false) => {
                if self.viewed().is_some_and(|(_, attachment)| media::is_video(&attachment)) {
                    self.toggle_viewed_video(cx);
                } else {
                    self.open_viewed(false, cx);
                }
            }
            ("y", true) => {
                if !self.viewed().is_some_and(|(_, attachment)| media::is_video(&attachment)) {
                    self.open_viewed(false, cx);
                }
            }
            _ => return false,
        }
        true
    }

    /// Play/pause, scrub, volume, playback speed, and quality selector for a video or MP4 GIF.
    /// Driven by real `chatd` / `mediad --play` playback state.
    fn player(&mut self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let phone = crate::gui::phone::active();
        let compact = phone || width < 540.;
        let hit = if phone { crate::gui::phone::tokens::TOUCH } else { 32. };
        let Some((_, attachment)) = self.viewed() else {
            return div().into_any_element();
        };
        let active = self.active_viewed_file(&attachment);
        let on_disk = self.viewed_file_path(&active).is_some();
        let (playback, rate) = self.playback_of(&active.id, cx);
        let now = playing::now_ms();
        let is_playing = playback
            .as_ref()
            .is_some_and(|p| matches!(p.state, PlayState::Playing | PlayState::Loading));
        let play_failed = playback.as_ref().and_then(|p| match &p.state {
            PlayState::Failed { detail } => Some(detail.clone()),
            _ => None,
        });
        let refused = self.shell.upgrade().and_then(|shell| {
            let state = &shell.read(cx).playing_state;
            state.refused.as_ref().filter(|(about, _)| *about == active.id).map(|(_, words)| words.clone())
        });
        let decode_failed = play_failed.or(refused);
        let duration_ms = playback
            .as_ref()
            .map(|p| p.duration)
            .filter(|&d| d > 0)
            .unwrap_or_else(|| attachment.duration.saturating_mul(1_000));
        let at_ms = match playback.as_ref() {
            Some(p) if p.state == PlayState::Ended => duration_ms,
            Some(p) => p.position(now).min(if duration_ms > 0 { duration_ms } else { u32::MAX }),
            None => self.viewer.as_ref().and_then(|v| v.resume).map_or(0, |saved| saved.at),
        };
        let at_label = playing::clock(at_ms);
        let length_label = playing::clock(duration_ms.saturating_add(500));
        let vol = playback
            .as_ref()
            .map(|p| if p.muted { 0 } else { p.volume })
            .unwrap_or_else(|| self.viewer.as_ref().map_or(100, |v| v.volume));
        let volume_label = if vol == 0 { "Muted".to_owned() } else { format!("{vol}%") };
        let fraction = if duration_ms == 0 {
            0.
        } else {
            (at_ms as f32 / duration_ms as f32).clamp(0., 1.)
        };
        let track = Rc::new(Cell::new((0f32, 1f32)));
        let remembered = Rc::clone(&track);
        // This control sits on the themed player surface, unlike the white
        // icons in the dark title bar.
        let play = bar_control("viewer-play")
            .child(icon(if is_playing { Icon::Pause } else { Icon::Play }, 17., theme::text()))
            .size(px(hit))
            .role(gpui::Role::Button)
            .aria_label(if is_playing { "Pause" } else { "Play" })
            .tab_index(0)
            .when(!phone, |b| b.tooltip(tip("Play or pause", Some("Space"))))
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_viewed_video(cx);
            }));
        let sound = div().id("viewer-volume")
            .role(gpui::Role::Button).tab_index(0)
            .aria_label(format!("Volume {volume_label}. Change volume"))
            .h(px(hit)).min_w(px(hit)).px(px(6.)).flex_none()
            .rounded(px(theme::R_CONTROL)).flex().items_center().justify_center().gap(px(5.))
            .cursor_pointer().hover(|s| s.bg(theme::hover())).active(|s| s.bg(theme::pressed()))
            .child(glyph(if vol == 0 { "icons/volume-x.svg" } else { "icons/volume-2.svg" }, 17., theme::text()))
            .when(width >= 360., |b| b.child(div().whitespace_nowrap().type_micro().text_color(theme::text_soft()).child(volume_label)))
            .when(!phone, |b| b.tooltip(tip("Cycle full, half and muted volume", None)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.cycle_viewed_volume(cx);
            }));
        let speed_file = active.id.clone();
        let speed = div()
            .id("viewer-speed")
            .role(gpui::Role::Button).tab_index(0)
            .aria_label(format!("Playback speed {}", playing::rate_label(rate)))
            .h(px(hit)).min_w(px(hit)).flex_none()
            .px(px(6.))
            .rounded(px(4.))
            .bg(theme::hover())
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .type_micro()
            .font_weight(theme::SEMIBOLD)
            .text_color(if rate == 100 { theme::text_soft() } else { theme::accent_text() })
            .when(!phone, |b| b.tooltip(tip("Playback speed", None)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if let Some(account) = this.key().map(protocol::Key::account) {
                    let file = speed_file.clone();
                    let _ = this.shell.update(cx, |shell, cx| shell.play_faster(&account, &file, cx));
                }
            }))
            .child(playing::rate_label(rate));
        let progress = self.stream_progress.get(&active.id).cloned();
        let buffered_fraction = if on_disk {
            1.
        } else {
            progress
                .as_ref()
                .and_then(|(_, loaded, total, _)| (*total > 0).then(|| (*loaded as f32 / *total as f32).clamp(0., 1.)))
                .unwrap_or(0.)
        };
        let chosen_quality = self.viewer.as_ref().and_then(|v| v.quality.clone());
        let quality_row = (!attachment.variants.is_empty()).then(|| {
            let mut row = div().flex().flex_wrap().items_center().gap(px(4.));
            let orig_label = if attachment.file.height > 0 {
                format!("{}p", attachment.file.height)
            } else {
                "Original".to_owned()
            };
            let orig_active = chosen_quality.is_none();
            row = row.child(
                div()
                    .id("viewer-quality-orig")
                    .min_h(px(hit)).min_w(px(hit)).flex().items_center().justify_center()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(if orig_active { theme::accent_soft() } else { theme::hover() })
                    .type_micro()
                    .text_color(if orig_active { theme::accent_text() } else { theme::text_soft() })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.change_video_quality(None, cx);
                    }))
                    .child(orig_label),
            );
            for variant in &attachment.variants {
                let vid = variant.id.clone();
                let label = if variant.height > 0 {
                    format!("{}p", variant.height)
                } else {
                    media::size_label(variant.bytes)
                };
                let active_q = chosen_quality.as_deref() == Some(vid.as_str());
                row = row.child(
                    div()
                        .id(gpui::SharedString::from(format!("viewer-quality-{vid}")))
                        .min_h(px(hit)).min_w(px(hit)).flex().items_center().justify_center()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(if active_q { theme::accent_soft() } else { theme::hover() })
                        .type_micro()
                        .text_color(if active_q { theme::accent_text() } else { theme::text_soft() })
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.change_video_quality(Some(vid.clone()), cx);
                        }))
                        .child(label),
                );
            }
            row
        });
        let status_row: Option<AnyElement> = if let Some(detail) = decode_failed {
            Some(
                div()
                    .flex()
                    .w_full()
                    .when(compact, |row| row.flex_col().items_start())
                    .when(!compact, |row| row.items_center().justify_between())
                    .gap(px(6.))
                    .child(div().min_w_0().max_w_full().line_clamp(3).type_micro().text_color(theme::danger()).child(detail))
                    .child(
                        div()
                            .id("viewer-open-system")
                            .min_h(px(hit)).flex().items_center().flex_none()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(theme::accent_soft())
                            .type_micro()
                            .font_weight(theme::MEDIUM)
                            .text_color(theme::accent_text())
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_viewed(true, cx);
                            }))
                            .child(if compact { "Open externally" } else { "Open in system player" }),
                    )
                    .into_any_element(),
            )
        } else if let Some(reason) = active.failed.clone() {
            let retry_file = active.clone();
            Some(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().line_clamp(3).type_micro().text_color(theme::danger()).child(reason))
                    .child(
                        div()
                            .id("viewer-retry-download")
                            .min_h(px(hit)).min_w(px(hit)).flex().items_center().justify_center().flex_none()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(theme::hover())
                            .type_micro()
                            .font_weight(theme::MEDIUM)
                            .text_color(theme::text())
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.fetch_viewed_video(&retry_file, true, cx);
                                cx.notify();
                            }))
                            .child("Retry"),
                    )
                    .into_any_element(),
            )
        } else if !on_disk {
            let msg = match progress {
                Some((_, loaded, total, false)) if loaded > 0 && total > 0 => {
                    format!("Downloading video… {} / {}", media::size_label(loaded), media::size_label(total))
                }
                _ if active.bytes > 0 => format!("Downloading video ({})…", media::size_label(active.bytes)),
                _ => "Downloading video…".to_owned(),
            };
            Some(div().type_micro().text_color(theme::text_faint()).child(msg).into_any_element())
        } else if playback.as_ref().is_some_and(|p| p.state == PlayState::Loading) {
            Some(div().type_micro().text_color(theme::text_faint()).child("Starting video…").into_any_element())
        } else {
            None
        };
        let scrub = div()
            .id("viewer-scrub")
            .when(compact, |b| b.w_full().flex_none())
            .when(!compact, |b| b.flex_1())
            .min_w(px(60.))
            .h(px(if phone { 38. } else { 28. }))
            .flex()
            .items_center()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                cx.stop_propagation();
                let (left, wide) = track.get();
                let x = f32::from(event.position().x);
                let fraction = ((x - left) / wide).clamp(0., 1.);
                let target = (duration_ms as f32 * fraction) as u32;
                this.seek_viewed_video(target, cx);
            }))
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(4.))
                    .rounded_full()
                    .bg(theme::hover())
                    .when(buffered_fraction > 0., |bar| {
                        bar.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .h(px(4.))
                                .w(relative(buffered_fraction.clamp(0., 1.)))
                                .rounded_full()
                                .bg(theme::accent_soft()),
                        )
                    })
                    .child(div().absolute().left_0().top_0().h(px(4.)).w(relative(fraction)).rounded_full().bg(theme::accent()))
                    .child(div().absolute().left(relative(fraction)).ml(px(-5.)).top(px(-3.)).size(px(10.)).rounded_full().bg(theme::accent()))
                    .child(canvas(
                        move |bounds, _, _| remembered.set((f32::from(bounds.origin.x), f32::from(bounds.size.width).max(1.))),
                        |_, _, _, _| {},
                    ).absolute().inset_0()),
            );
        let elapsed = div().flex_none().whitespace_nowrap().type_micro().text_color(theme::text())
            .child(format!("{at_label} / {length_label}"));
        let row = div().flex().items_center().gap(px(if compact { 4. } else { 8. })).child(play).child(elapsed);
        // Put seeking in its own row before it would compete with the call to play.
        let (track, row) = if compact {
            (Some(scrub), row.child(div().flex_1()))
        } else {
            (None, row.child(scrub))
        };
        div()
            .id("viewer-video-bar")
            .absolute()
            .bottom(px(8.))
            .left(px(12.))
            .right(px(12.))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::overlay())
            .flex()
            .flex_col()
            .gap(px(4.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .children(track)
            .child(row.child(sound).child(speed))
            .children(quality_row)
            .children(status_row)
            .into_any_element()
    }

    pub(super) fn viewer_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (message, attachment) = self.viewed()?;
        let (asked, pan, note, saved) = self.viewer.as_ref().map(|viewer| (viewer.zoom, viewer.pan, viewer.note.clone(), viewer.saved.clone()))?;
        let pictures = self.pictures();
        let at = pictures.iter().position(|(held, ix)| held.id == message.id && Some(*ix) == self.viewer.as_ref().map(|v| v.attachment));
        let size = window.viewport_size();
        let (wide, tall) = (f32::from(size.width), f32::from(size.height));
        let room = room_in(wide, tall);
        let scale = window.scale_factor();
        let phone = crate::gui::phone::active();

        // A video or MP4 GIF fetches the full file into the media cache and plays through
        // `chatd` / `mediad --play`, rendering live decoded frames over the poster. The whole
        // file, not a `span`: `Reel` reads a finished container (it seeks to `moov`, `Cues` and
        // keyframes), and a half-written `.stream` would make it hang on a short read. A fetch
        // that fails says so (`failed`), with a Retry, rather than waiting on bytes that will
        // not come.
        let moving = media::is_video(&attachment);
        let active_video = moving.then(|| self.active_viewed_file(&attachment));
        let mut live_video_frame = None;
        if let Some(ref active) = active_video {
            let gif = media::shape(&attachment) == Shape::Gif;
            let on_disk = self.viewed_file_path(active);
            if on_disk.is_none() && active.failed.is_none() {
                let need_fetch = self
                    .viewer
                    .as_ref()
                    .is_some_and(|v| v.fetched_video.as_deref() != Some(active.id.as_str()));
                if need_fetch {
                    self.fetch_viewed_video(active, false, cx);
                }
            } else if on_disk.is_some() {
                let viewer = self.viewer.as_mut()?;
                viewer.download_watch = None;
                let resume = viewer.resume;
                let need_start = self
                    .viewer
                    .as_ref()
                    .is_some_and(|v| v.started_video.as_deref() != Some(active.id.as_str()));
                let should_auto = !gif || anim::autoplay() != anim::Autoplay::Never;
                if need_start && should_auto && !resume.is_some_and(|saved| saved.paused) {
                    let initial_vol = if gif { 0 } else { self.viewer.as_ref()?.volume };
                    if let Some(viewer) = self.viewer.as_mut() {
                        viewer.started_video = Some(active.id.clone());
                        viewer.volume = initial_vol;
                        viewer.resume = None;
                    }
                    if let Some(play) = self.viewed_video_play(Some(resume.map_or(0, |saved| saved.at)), initial_vol) {
                        let shell = self.shell.clone();
                        cx.defer(move |cx| drop(shell.update(cx, |shell, cx| shell.play(play, cx))));
                    }
                }
            }
            if let Some(account) = self.key().map(protocol::Key::account) {
                live_video_frame = self
                    .shell
                    .upgrade()
                    .and_then(|shell| shell.read(cx).playing_state.video_frame(&account, &active.id));
            }
        }

        // The original, once it is here; the still from the row stands in until then.
        let full = active_video.as_ref().unwrap_or(&attachment.file);
        let still = attachment.thumb.as_ref().unwrap_or(full);
        let fit_to = |wide: u32, tall: u32| fit_zoom((wide as f32, tall as f32), room, scale);
        let edge = viewer_edge((full.width, full.height), asked.unwrap_or_else(|| fit_to(full.width, full.height)));
        let original = if moving {
            Picture::Loading
        } else {
            match &full.path {
            Some(path) => {
                let picture = self.images.get_to(path, edge, None, Play::Asked, cx, Self::decoded);
                if let Some(viewer) = self.viewer.as_mut() {
                    let now = (path.clone(), edge);
                    if !viewer.decoded.contains(&now) {
                        viewer.decoded.push(now.clone());
                    }
                    // Once this size shows, the sizes asked for before it are not needed.
                    if matches!(picture, Picture::Ready(_)) && viewer.decoded.len() > 1 {
                        let before = viewer.decoded.iter().filter(|held| **held != now).cloned();
                        self.let_go.extend(before);
                        viewer.decoded = vec![now];
                    }
                }
                match picture {
                    // Zoomed to a new size: the size before stands in until this one is read.
                    Picture::Loading => self.images.largest(path).map_or(Picture::Loading, Picture::Ready),
                    other => other,
                }
            }
            None if full.failed.is_some() => Picture::Failed,
            None => {
                // The whole file, whatever size its still was asked for at.
                self.want(full, full.width.max(full.height).max(1));
                Picture::Loading
            }
        }
        };
        let (shown, loading, failed) = if moving {
            if let Some(frame) = live_video_frame {
                (Some(frame), false, false)
            } else {
                let poster = attachment.thumb.as_ref();
                if let Some(poster) = poster.filter(|poster| poster.failed.is_none() && poster.path.is_none()) {
                    self.want(poster, poster.width.max(poster.height).max(1));
                }
                let edge = media::decode_edge((still.width, still.height), room.0, room.1, media::Fit::Contain, scale);
                let stand_in = poster.and_then(|poster| poster.path.as_deref()).and_then(|path| {
                    match self.picture(path, edge, None, cx) {
                        Picture::Ready(image) => Some(image),
                        _ => self.images.largest(path),
                    }
                });
                let downloading = active_video
                    .as_ref()
                    .is_some_and(|f| self.viewed_file_path(f).is_none() && f.failed.is_none());
                let missing = active_video.as_ref().is_some_and(|f| f.failed.is_some()) && stand_in.is_none();
                (stand_in, downloading, missing)
            }
        } else {
            match original {
            Picture::Ready(image) => (Some(image), false, false),
            other => {
                let edge = media::decode_edge((still.width, still.height), room.0, room.1, media::Fit::Contain, scale);
                let stand_in = still.path.as_deref().filter(|_| still.id != full.id).and_then(|path| {
                    match self.picture(path, edge, None, cx) {
                        Picture::Ready(image) => Some(image),
                        // The row's decode, whatever its size, until this one is read.
                        _ => self.images.largest(path),
                    }
                });
                (stand_in, matches!(other, Picture::Loading), matches!(other, Picture::Failed))
            }
            }
        };
        // Its size as decoded when playing live video, else as the network gave it.
        let natural = match (moving, full.width, full.height, &shown) {
            (true, _, _, Some(image)) => (image.size(0).width.0 as f32, image.size(0).height.0 as f32),
            (_, w, h, _) if w > 0 && h > 0 => (w as f32, h as f32),
            (_, _, _, Some(image)) => (image.size(0).width.0 as f32, image.size(0).height.0 as f32),
            _ => (room.0, room.1),
        };
        let fit = fit_zoom(natural, room, scale);
        let zoom = asked.unwrap_or(fit);
        // In points: `zoom` is screen pixels a picture pixel.
        let drawn = ((natural.0 * zoom / scale).round(), (natural.1 * zoom / scale).round());
        let pan = clamp_pan(pan, drawn, room);
        let pannable = drawn.0 > room.0 || drawn.1 > room.1;

        let sender = message.shown_sender().to_owned();
        let place = self.open.as_ref().map(|open| open.title.clone()).unwrap_or_default();
        let mut facts = vec![place, attachment.name.clone()];
        if full.width > 0 && full.height > 0 {
            facts.push(format!("{} × {}", full.width, full.height));
        }
        facts.push(attachment.alt.clone());
        facts.retain(|fact| !fact.is_empty());

        let bar = if phone {
            self.phone_bar(&message, &sender, &facts, cx)
        } else {
            self.desktop_bar(&message, &sender, &facts, asked, zoom, fit, window, cx)
        };

        let picture = match shown {
            Some(image) => div()
                .id("picture")
                .absolute()
                .left(px(((wide - drawn.0) / 2. + pan.0).round()))
                .top(px(((room.1 - drawn.1) / 2. + pan.1).round()))
                .w(px(drawn.0))
                .h(px(drawn.1))
                .cursor(if pannable { gpui::CursorStyle::OpenHand } else { gpui::CursorStyle::PointingHand })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if let Some(viewer) = this.viewer.as_mut() {
                            viewer.grab = Some((event.position, pan));
                            viewer.dragged = false;
                        }
                    }),
                )
                // A click on a video toggles playback; a click on a still toggles fit / 1:1.
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let dragged = this.viewer.as_ref().is_some_and(|viewer| viewer.dragged);
                    if !dragged {
                        if moving {
                            this.toggle_viewed_video(cx);
                        } else {
                            this.zoom(if asked.is_some() { None } else { Some(1.) }, cx);
                        }
                    }
                }))
                .child(if moving {
                    img(ImageSource::Render(image)).size_full().object_fit(ObjectFit::Contain).into_any_element()
                } else {
                    anim::picture(image, ObjectFit::Fill, 0., Play::Asked).into_any_element()
                })
                .into_any_element(),
            None => div()
                .type_ui()
                .text_color(theme::on_media_soft())
                .child(if moving && failed {
                    "Couldn't load the video"
                } else if moving {
                    "Loading video…"
                } else if failed {
                    "Couldn't load the full image"
                } else {
                    "Loading…"
                })
                .into_any_element(),
        };
        let stage = div()
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            // The original is on its way: the bar moves only when a file lands, never on a timer.
            .children(loading.then(|| div().absolute().top_0().left_0().w(px(wide * 0.3)).h(px(2.)).bg(theme::accent())))
            .child(picture)
            .children(moving.then(|| self.player(wide, cx)))
            .on_scroll_wheel(cx.listener(move |this, event: &gpui::ScrollWheelEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(20.));
                if crate::gui::shortcuts::primary(event.modifiers) {
                    // A notch at a time, however far the wheel says it turned.
                    if delta.y != px(0.) {
                        this.zoom_step(delta.y > px(0.), fit, cx);
                    }
                } else if let Some(viewer) = this.viewer.as_mut().filter(|_| pannable) {
                    viewer.pan = clamp_pan((pan.0 + f32::from(delta.x), pan.1 + f32::from(delta.y)), drawn, room);
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .children(at.filter(|at| *at > 0).map(|_| {
                side_button("previous", Icon::ChevronLeft)
                    .left(px(12.))
                    .top(px((room.1 - 40.) / 2.))
                    .on_click(cx.listener(|this, _, _, cx| this.step(-1, cx)))
            }))
            .children(at.filter(|at| at + 1 < pictures.len()).map(|_| {
                side_button("next", Icon::ChevronRight)
                    .right(px(12.))
                    .top(px((room.1 - 40.) / 2.))
                    .on_click(cx.listener(|this, _, _, cx| this.step(1, cx)))
            }));
        // A phone's narrow caption says "1 of 1" for no one: only a run of pictures is counted.
        let count = at.filter(|_| !phone || pictures.len() > 1).map(|at| format!("{} of {}", at + 1, pictures.len()));
        // Who sent it and when, then what they said with it.
        let caption = [count, Some(sender), Some(format!("{} {}", time::day(now(), message.sent), time::clock(message.sent)))];
        let caption = caption.into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let said = message.text.lines().next().filter(|line| !line.trim().is_empty()).map(str::to_owned);
        let footer = div()
            .h(px(FOOTER))
            .flex_none()
            // A phone's caption may take more lines than the desktop's one: it grows, over the
            // home indicator's band.
            .when(phone, |footer| footer.h_auto().min_h(px(margins().2)).pt(px(8.)).pb(px(8. + crate::gui::phone::tokens::safe_bottom())).px(px(16.)).text_center())
            .px(px(SIDE))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .type_small()
            .text_color(theme::on_media_soft())
            .child(div().max_w_full().child(caption))
            // A phone has the width for two lines of what was said, and no wider window to read it in.
            .children(said.map(|said| {
                div().max_w_full().when(!phone, |line| line.truncate()).when(phone, |line| line.line_clamp(2).text_center()).text_color(theme::on_media()).child(said)
            }))
            .children(note.map(|note| {
                let line = div().id("viewer-note").text_color(theme::accent_on_media());
                match saved.clone() {
                    Some(path) => line
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.reveal_path(&path);
                        }))
                        .child(crate::host::offer_reveal(&note))
                        .into_any_element(),
                    None => line.child(note).into_any_element(),
                }
            }));

        let layer = div()
            .id("viewer")
            .w(size.width)
            .h(size.height)
            .flex()
            .flex_col()
            // A phone's viewer is the whole screen, black, as its own photos are.
            .bg(if phone { theme::media_stage() } else { tokens::scrim() })
            .font_family(theme::FONT)
            .text_color(theme::on_media())
            .occlude()
            // A drag that began on the picture goes on wherever the pointer is.
            .on_mouse_move(cx.listener(move |this, event: &gpui::MouseMoveEvent, _, cx| {
                let Some(viewer) = this.viewer.as_mut() else {
                    return;
                };
                let Some((from, start)) = viewer.grab.filter(|_| event.pressed_button == Some(MouseButton::Left)) else {
                    viewer.grab = None;
                    return;
                };
                let moved = (f32::from(event.position.x - from.x), f32::from(event.position.y - from.y));
                if moved.0.abs() + moved.1.abs() > 3. {
                    viewer.dragged = true;
                }
                if pannable && viewer.dragged {
                    viewer.pan = clamp_pan((start.0 + moved.0, start.1 + moved.1), drawn, room);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|this, _, _, cx| {
                // The release of a drag that ran off the picture is not a click on the scrim.
                if this.viewer.as_mut().is_some_and(|viewer| std::mem::take(&mut viewer.dragged)) {
                    return;
                }
                this.close_viewer(cx);
            }))
            .child(bar)
            .child(stage)
            .child(footer)
            .children(self.viewer_more_menu(fit, window, cx));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(layer)).priority(Layer::Viewer as usize).into_any_element())
    }

    fn viewer_more_menu(&self, fit: f32, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let viewer = self.viewer.as_ref().filter(|v| v.menu)?;
        let anchor = viewer.menu_anchor.get()?;
        let max_w = (f32::from(window.viewport_size().width) - 16.).max(180.);
        let items = menu()
            .w(px(220.0_f32.min(max_w)))
            .child(menu_item("viewer-menu-zoom-out", Some("icons/minus.svg"), "Zoom out", Some("−")).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some(v) = this.viewer.as_mut() {
                        v.menu = false;
                    }
                    this.zoom_step(false, fit, cx);
                },
            )))
            .child(menu_item("viewer-menu-fit", Some("icons/maximize.svg"), "Fit to window", Some("⌘0")).on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some(v) = this.viewer.as_mut() {
                        v.menu = false;
                    }
                    this.zoom(None, cx);
                },
            )))
            .child(menu_item("viewer-menu-actual", Some(NO_GLYPH), "Actual size (1:1)", Some("⌘1")).on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some(v) = this.viewer.as_mut() {
                        v.menu = false;
                    }
                    this.zoom(Some(1.), cx);
                },
            )))
            .child(menu_separator())
            .child(menu_item("viewer-menu-save-as", Some("icons/download.svg"), "Save as…", Some("⇧⌘S")).on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some(v) = this.viewer.as_mut() {
                        v.menu = false;
                    }
                    this.save_viewed_as(cx);
                },
            )))
            .child(menu_item("viewer-menu-look", Some("icons/image.svg"), crate::host::QUICK_LOOK, Some("Space")).on_click(
                cx.listener(|this, _, _, cx| {
                    if let Some(v) = this.viewer.as_mut() {
                        v.menu = false;
                    }
                    this.open_viewed(false, cx);
                }),
            ))
            .child(menu_item("viewer-menu-preview", Some("icons/external-link.svg"), crate::host::OPEN_PICTURE, None).on_click(
                cx.listener(|this, _, _, cx| {
                    if let Some(v) = this.viewer.as_mut() {
                        v.menu = false;
                    }
                    this.open_viewed(true, cx);
                }),
            ))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if let Some(v) = this.viewer.as_mut() {
                    v.menu = false;
                    cx.notify();
                }
            }));
        Some(placed("viewer-more-menu", Place::Below(anchor), Layer::Menu, window, items))
    }

    /// The desktop's bar: who sent it, then zoom, copy, save, Quick Look, Preview and close.
    #[allow(clippy::too_many_arguments)]
    fn desktop_bar(&self, message: &Rc<Message>, sender: &str, facts: &[String], asked: Option<f32>, zoom: f32, fit: f32, window: &Window, cx: &mut Context<Self>) -> Div {
        let sender = sender.to_owned();
        let corner = chrome::corner_pad(window, 12.);
        let wide = f32::from(window.viewport_size().width);
        let compact = wide - corner < 600.;
        let menu_anchor = self.viewer.as_ref().map(|v| v.menu_anchor.clone());
        let menu_open = self.viewer.as_ref().is_some_and(|v| v.menu);
        div()
            .h(px(TOP_BAR))
            .flex_none()
            .overflow_hidden()
            // Clear of the traffic lights on macOS; standard edge padding on Windows/Linux.
            .pl(px(if cfg!(target_os = "macos") { 84. } else { 16. }))
            .pr(px(corner))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(Avatar::named(&message.sender.name, 24.).image(message.sender.avatar.as_ref()).build())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().type_ui().font_weight(theme::SEMIBOLD).text_color(theme::on_media()).child(sender.clone()))
                    .child(div().truncate().type_micro().font_weight(theme::REGULAR).text_color(theme::on_media_soft()).child(facts.join(" · "))),
            )
            .when(!compact, |bar| {
                bar.child(
                    bar_button("zoom-out", Icon::ZoomOut)
                        .tooltip(tip("Zoom out", Some("−")))
                        .on_click(cx.listener(move |this, _, _, cx| this.zoom_step(false, fit, cx))),
                )
            })
            .child(
                div()
                    .id("zoom")
                    .h(px(32.))
                    .w(px(56.))
                    .flex_none()
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .justify_center()
                    .type_ui()
                    .text_color(theme::on_media())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::media_hover()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .tooltip(tip(if asked.is_some() { "Fit to window" } else { "Actual size" }, Some(if asked.is_some() { "⌘0" } else { "⌘1" })))
                    .on_click(cx.listener(move |this, _, _, cx| this.zoom(if asked.is_some() { None } else { Some(1.) }, cx)))
                    .child(if asked.is_none() { "Fit".to_owned() } else { format!("{:.0}%", zoom * 100.) }),
            )
            .child(
                bar_button("zoom-in", Icon::ZoomIn)
                    .tooltip(tip("Zoom in", Some("+")))
                    .on_click(cx.listener(move |this, _, _, cx| this.zoom_step(true, fit, cx))),
            )
            .when(!compact, |bar| {
                bar.child(
                    bar_button("fit", Icon::Fit)
                        .tooltip(tip("Fit to window", Some("⌘0")))
                        .on_click(cx.listener(|this, _, _, cx| this.zoom(None, cx))),
                )
                .child(
                    div()
                        .id("actual")
                        .h(px(32.))
                        .px(px(8.))
                        .flex_none()
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .type_small()
                        .font_weight(theme::MEDIUM)
                        .text_color(theme::on_media())
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::media_hover()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .tooltip(tip("Actual size", Some("⌘1")))
                        .on_click(cx.listener(|this, _, _, cx| this.zoom(Some(1.), cx)))
                        .child("1:1"),
                )
                .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).flex_none().bg(theme::media_hairline()))
            })
            .child(
                bar_button("copy", Icon::Copy)
                    .tooltip(tip("Copy image", Some("⌘C")))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_viewed(cx))),
            )
            .child(
                bar_button("save", Icon::Download)
                    .tooltip(tip("Save to Downloads", Some("⌘S")))
                    .on_click(cx.listener(|this, _, _, cx| this.save_viewed(cx))),
            )
            .when(!compact, |bar| {
                bar.child(
                    bar_button("save-as", Icon::Folder)
                        .tooltip(tip("Save as…", Some("⇧⌘S")))
                        .on_click(cx.listener(|this, _, _, cx| this.save_viewed_as(cx))),
                )
                .child(
                    bar_button("look", Icon::Eye)
                        .tooltip(tip(crate::host::QUICK_LOOK, Some("Space")))
                        .on_click(cx.listener(|this, _, _, cx| this.open_viewed(false, cx))),
                )
                .child(
                    bar_button("preview", Icon::External)
                        .tooltip(tip(crate::host::OPEN_PICTURE, None))
                        .on_click(cx.listener(|this, _, _, cx| this.open_viewed(true, cx))),
                )
            })
            .when(compact, |bar| {
                let more = bar_button("viewer-more", Icon::More)
                    .relative()
                    .when(menu_open, |b| b.bg(theme::media_pressed()))
                    .tooltip(tip("More options", None))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(v) = this.viewer.as_mut() {
                            v.menu = !v.menu;
                            cx.notify();
                        }
                    }))
                    .children(menu_anchor.map(|anchor| {
                        canvas(move |bounds, _, _| anchor.set(Some(bounds)), |_, _, _, _| {})
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                    }));
                bar.child(more)
            })
            .child(
                bar_button("close", Icon::Close)
                    .tooltip(tip("Close", Some("esc")))
                    .on_click(cx.listener(|this, _, _, cx| this.close_viewer(cx))),
            )
    }

    /// A phone's bar, under the status bar: close on the left as every pushed page has back,
    /// who sent it, then copy and save. A tap on the picture goes between fitted and its own
    /// size; a phone has no keys to zoom by and no Preview to open it in.
    fn phone_bar(&self, message: &Rc<Message>, sender: &str, facts: &[String], cx: &mut Context<Self>) -> Div {
        use crate::gui::phone::tokens::{self as phone, PhoneType};
        let action = |id: &'static str, which: Icon| bar_button(id, which).size(px(phone::TOUCH));
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let trailing = action("share-file", Icon::External).aria_label("Share attachment")
            .on_click(cx.listener(|this, _, _, cx| this.share_viewed(cx)));
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let trailing = action("save", Icon::Download).on_click(cx.listener(|this, _, _, cx| this.save_viewed(cx)));
        div()
            .flex_none()
            .pt(px(phone::safe_top()))
            .child(
                div()
                    .h(px(phone::NAV))
                    .pl(px(2.))
                    .pr(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(action("close", Icon::Close).on_click(cx.listener(|this, _, _, cx| this.close_viewer(cx))))
                    .child(Avatar::named(&message.sender.name, 28.).image(message.sender.avatar.as_ref()).build())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().truncate().phone_row().font_weight(theme::SEMIBOLD).text_color(theme::on_media()).child(sender.to_owned()))
                            .child(div().truncate().phone_stamp().font_weight(theme::REGULAR).text_color(theme::on_media_soft()).child(facts.join(" · "))),
                    )
                    .child(action("copy", Icon::Copy).on_click(cx.listener(|this, _, _, cx| this.copy_viewed(cx))))
                    .child(trailing),
            )
    }

    // Full-screen text/code attachment viewer (#385).

    /// Opens an expanded full-screen text viewer for a previewed text/code attachment. Starts
    /// with `initial_text` immediately and fetches the full file if `truncated` or not on disk.
    pub(super) fn open_text_viewer(
        &mut self,
        attachment: Attachment,
        language: &'static str,
        initial_text: String,
        truncated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file_id = attachment.file.id.clone();
        let full_path = attachment.file.path.clone().or_else(|| self.known.get(&file_id).cloned());
        let needs_fetch = truncated && full_path.is_none();
        self.text_viewer = Some(TextViewer {
            attachment: attachment.clone(),
            file_id: file_id.clone(),
            language,
            text: initial_text,
            loading_full: needs_fetch,
            truncated,
            copied: false,
            download: true,
        });
        window.focus(&self.focus, cx);
        if let Some(path) = full_path {
            self.text_viewer_landed(&path, cx);
        } else if needs_fetch {
            self.fetch(vec![file_id], None, attachment.file.failed.is_some(), cx);
        }
        cx.notify();
    }

    /// Loads the full downloaded text file into the open text viewer off the UI thread.
    pub(super) fn text_viewer_landed(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(file_id) = self.text_viewer.as_ref().map(|v| v.file_id.clone()) else {
            return;
        };
        let path = PathBuf::from(path);
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { super::text_preview::read_full_text(&path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(viewer) = this.text_viewer.as_mut().filter(|v| v.file_id == file_id) {
                    viewer.loading_full = false;
                    if let Some((full_text, truncated)) = loaded {
                        viewer.text = full_text;
                        viewer.truncated = truncated;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn open_meeting_transcript(&mut self, message_id: String, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation) = self.open.as_ref().map(|open| open.key.clone()) else { return };
        let viewer = TextViewer::meeting(&message_id, title);
        let file_id = viewer.file_id.clone();
        self.text_viewer = Some(viewer);
        window.focus(&self.focus, cx);
        cx.notify();
        let request = protocol::Request::MeetingTranscript { conversation: conversation.clone(), message_id };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { crate::client::ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.open.as_ref().is_some_and(|open| open.key == conversation) {
                    if let Some(viewer) = this.text_viewer.as_mut().filter(|viewer| viewer.file_id == file_id) {
                        viewer.loading_full = false;
                        viewer.text = match answer {
                            Ok(protocol::Response::MeetingTranscript { text }) => text,
                            Ok(protocol::Response::Error { detail, .. }) => detail,
                            _ => "The transcript could not be loaded.".to_owned(),
                        };
                        cx.notify();
                    }
                }
            });
        }).detach();
    }

    pub(super) fn close_text_viewer(&mut self, cx: &mut Context<Self>) {
        if self.text_viewer.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn text_viewer_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        let command = crate::gui::shortcuts::primary(keys.modifiers);
        match (keys.key.as_str(), command) {
            ("escape", _) => self.close_text_viewer(cx),
            ("c", true) => {
                if self.text_viewer.as_ref().is_some_and(|viewer| self.protected_file(&viewer.file_id)) {
                    return true;
                }
                if let Some(viewer) = self.text_viewer.as_mut() {
                    cx.write_to_clipboard(ClipboardItem::new_string(viewer.text.clone()));
                    viewer.copied = true;
                    cx.notify();
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn text_viewer_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let viewer = self.text_viewer.as_ref()?;
        let size = window.viewport_size();
        let name = if viewer.attachment.name.is_empty() {
            "attachment.txt".to_owned()
        } else {
            viewer.attachment.name.clone()
        };
        let mut subtitle_parts = Vec::new();
        if !viewer.language.is_empty() {
            subtitle_parts.push(viewer.language.to_owned());
        }
        if viewer.attachment.file.bytes > 0 {
            subtitle_parts.push(media::size_label(viewer.attachment.file.bytes));
        }
        if viewer.loading_full {
            subtitle_parts.push("Loading full file…".to_owned());
        } else if viewer.truncated {
            subtitle_parts.push("Showing first 4 MB".to_owned());
        }
        let subtitle = subtitle_parts.join(" · ");
        let copy_text = viewer.text.clone();
        let copied = viewer.copied;
        let download_att = viewer.attachment.clone();
        let text_body = viewer.text.clone();
        let bar = drags_window(
            div()
                .flex_none()
                .h(px(TOP_BAR))
                .overflow_hidden()
                .pl(px(if cfg!(target_os = "macos") { 84. } else { 16. }))
                .pr(px(chrome::corner_pad(window, 12.)))
                .border_b_1()
                .border_color(theme::hairline())
                .bg(theme::canvas())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon(media::file_icon(&viewer.attachment), 16., theme::text_soft()))
                        .child(div().min_w_0().truncate().type_ui().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(name))
                        .when(!subtitle.is_empty(), |row| {
                            row.child(div().flex_none().type_micro().text_color(theme::text_faint()).child(subtitle))
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            bar_button("tv-copy", if copied { Icon::Check } else { Icon::Copy })
                                .tooltip(tip(if copied { "Copied" } else { "Copy text" }, Some("⌘C")))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.text_viewer.as_ref().is_some_and(|v| this.protected_file(&v.file_id)) {
                                        return;
                                    }
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                    if let Some(v) = this.text_viewer.as_mut() {
                                        v.copied = true;
                                    }
                                    cx.notify();
                                })),
                        )
                        .children(viewer.download.then(|| {
                            bar_button("tv-download", Icon::Download)
                                .tooltip(tip("Download", None))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.fetch_then(&download_att, super::Then::Open, cx);
                                }))
                        }))
                        .child(
                            bar_button("tv-close", Icon::Close)
                                .tooltip(tip("Close", Some("Esc")))
                                .on_click(cx.listener(|this, _, _, cx| this.close_text_viewer(cx))),
                        ),
                ),
        );
        let body = div()
            .id("text-viewer-body")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .bg(tokens::code_bg())
            .p(px(16.))
            .child(
                div()
                    .type_code()
                    .text_color(theme::text())
                    .when(viewer.download, |body| body.whitespace_nowrap())
                    .when(!viewer.download, |body| body.whitespace_normal())
                    .child(text_body),
            );
        let panel = div()
            .w(size.width)
            .h(size.height)
            .bg(theme::canvas())
            .occlude()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(bar)
            .child(body);
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(panel)).priority(Layer::Viewer as usize).into_any_element())
    }
}

#[cfg(test)]
#[test]
fn meeting_transcript_opens_a_text_viewer_with_its_own_identity() {
    let viewer = TextViewer::meeting("42", "Design review".into());
    assert_eq!(viewer.attachment.name, "Design review");
    assert_eq!(viewer.file_id, "meeting-transcript:42");
    assert!(viewer.loading_full);
    assert!(!viewer.download);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_quality_preserves_pause_position_and_mute() {
        let state = ResumeVideo::from_playback(&PlayState::Paused, 12_345, true, 100);
        assert_eq!((state.at, state.paused, state.volume), (12_345, true, 0));
        let playing = ResumeVideo::from_playback(&PlayState::Playing, 777, false, 50);
        assert_eq!((playing.at, playing.paused, playing.volume), (777, false, 50));
    }

    #[test]
    fn zoom_moves_a_stop_at_a_time_and_stays_between_a_tenth_and_eight() {
        // From a fit of 37%: in to 50, out to 25.
        assert_eq!(step_zoom(0.37, true), 0.5);
        assert_eq!(step_zoom(0.37, false), 0.25);
        // On a stop, the next one; not the same one again.
        assert_eq!(step_zoom(1., true), 1.5);
        assert_eq!(step_zoom(1., false), 0.75);
        assert_eq!(step_zoom(8., true), 8.);
        assert_eq!(step_zoom(0.1, false), 0.1);
    }

    #[test]
    fn the_original_is_decoded_to_what_the_window_shows_of_it() {
        // 2400 x 1800 fitted at 41% on a 2x screen: 1968 px across, not 2400.
        assert_eq!(viewer_edge((2400, 1800), 0.82), 1968);
        // At its own size and beyond, all it has; a huge one stops at the limit.
        assert_eq!(viewer_edge((2400, 1800), 1.), 2400);
        assert_eq!(viewer_edge((2400, 1800), 4.), 2400);
        assert_eq!(viewer_edge((12000, 9000), 1.), MOST_EDGE);
        assert_eq!(viewer_edge((0, 0), 1.), MOST_EDGE);
    }

    #[test]
    fn fitted_is_in_screen_pixels_and_never_past_a_point_a_pixel() {
        // A 2400 x 1800 photo in a 1000 x 600 point room: a third of a point a pixel, which on
        // a 2x screen is two thirds of a screen pixel each, 1600 across.
        let fit = fit_zoom((2400., 1800.), (1000., 600.), 2.);
        assert!((fit - 2. / 3.).abs() < 1e-6, "{fit}");
        assert_eq!(viewer_edge((2400, 1800), fit), 1600);
        // The same at 1x: half as many screen pixels, so half the decode.
        assert_eq!(viewer_edge((2400, 1800), fit_zoom((2400., 1800.), (1000., 600.), 1.)), 800);
        // A small picture is drawn at a point a pixel, as in its row: 200% on a 2x screen.
        assert_eq!(fit_zoom((640., 480.), (1000., 600.), 2.), 2.);
        assert_eq!(fit_zoom((640., 480.), (1000., 600.), 1.), 1.);
    }

    #[test]
    fn a_picture_can_be_dragged_to_its_edges_and_no_further() {
        // 2000 x 600 in a room of 1000 x 800: sideways by 500 either way, never up or down.
        assert_eq!(clamp_pan((900., 40.), (2000., 600.), (1000., 800.)), (500., 0.));
        assert_eq!(clamp_pan((-900., -40.), (2000., 600.), (1000., 800.)), (-500., 0.));
        assert_eq!(clamp_pan((120., 0.), (2000., 600.), (1000., 800.)), (120., 0.));
        // Fitted: nowhere to go.
        assert_eq!(clamp_pan((50., 50.), (500., 400.), (1000., 800.)), (0., 0.));
    }

    #[test]
    fn a_copied_picture_is_put_on_the_clipboard_as_what_it_is() {
        assert_eq!(clipboard_format(b"\x89PNG\r\n\x1a\n...."), Some(ImageFormat::Png));
        assert_eq!(clipboard_format(b"\xff\xd8\xff\xe0"), Some(ImageFormat::Jpeg));
        assert_eq!(clipboard_format(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::Webp));
        assert_eq!(clipboard_format(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(clipboard_format(b"plain text"), None);
    }
}
