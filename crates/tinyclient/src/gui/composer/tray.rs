//! The chips above the field: a picture's thumbnail or a file's tile, its name and size, why it
//! is refused, the tags of what is set on it, remove, and the options it has. Thumbnails are
//! decoded off the main thread at display size; the tray holds paths, never bytes.

use super::attach::{self, Kind, Options, Staged};
use super::picker::images::{Loaded, Picture};
use super::Composer;
use crate::gui::components::place::{placed, Layer, Place};
use crate::gui::components::{glyph, menu, menu_item, tip};
use crate::gui::theme::{self, Type};
use crate::gui::anim::{self, Play};
use crate::gui::input::{InputEvent, InputKey, TextInput};
use gpui::{canvas, div, prelude::*, px, size, AnyElement, Bounds, Context, Div, Focusable, MouseButton, ObjectFit, Window};

/// Keep the first file fully visible and hint at more by showing a sliver of
/// the next one. A narrow pane stacks its two actions so names still have room.
#[derive(Clone, Copy, Debug)]
struct TrayLayout {
    action: f32,
    height: f32,
    photo: f32,
    file: f32,
    thumb: f32,
    stacked: bool,
}

impl TrayLayout {
    fn new(card: f32, phone: bool, count: usize, short: bool) -> Self {
        let inner = (card - 18.).max(164.);
        let action = if phone { crate::gui::phone::tokens::TOUCH } else { 28. };
        let peek = if count > 1 && inner >= 260. { 30. } else { 0. };
        let file = (inner - peek).min(if count > 1 { 296. } else { 350. });
        let stacked = file < if phone { 264. } else { 220. };
        let height: f32 = if short { 74. } else { 92. };
        let height = if stacked { height.max(2. * action + 4.) } else { height };
        let photo = (height * 1.22).max(2. * action + 8.);
        let thumb = if file < 230. { 48. } else { (height - 16.).min(72.) };
        Self { action, height, photo, file, thumb, stacked }
    }

    fn controls_width(self, options: bool) -> f32 {
        self.action * if options && !self.stacked { 2. } else { 1. }
    }
}

/// "Trail map…autumn.pdf": the start and the end, so the extension stays.
pub fn middle(name: &str, most: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= most {
        return name.to_owned();
    }
    let tail = (most / 3).max(4);
    let head = most.saturating_sub(tail + 1);
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{}…{end}", start.trim_end())
}

fn file_icon(kind: Kind) -> &'static str {
    // CONTRACT: the design's typed file glyphs (file-text, file-archive, …) are not among slice
    // A's assets; pictures, video and audio use the glyphs there are.
    match kind {
        Kind::Image => "icons/image.svg",
        Kind::Video => "icons/video.svg",
        Kind::Audio => "icons/volume-2.svg",
        Kind::Archive | Kind::Code | Kind::Text | Kind::Other => "icons/file.svg",
    }
}

fn corner(id: (&'static str, u64), icon: &'static str, action: f32, on_photo: bool) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .tab_index(0)
        .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
        .size(px(action))
        .flex_none()
        .rounded(px(theme::R_CONTROL))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .when(!on_photo, |button| button.hover(|style| style.bg(theme::hover())))
        .active(|style| style.bg(theme::pressed()))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .size(px(26.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .when(on_photo, |face| face.bg(theme::media_chip()))
                .child(glyph(icon, 16., if on_photo { theme::on_media() } else { theme::text_soft() })),
        )
}

fn tags(chip: &Staged) -> Vec<&'static str> {
    let mut tags = Vec::new();
    if chip.spoiler {
        tags.push("Spoiler");
    }
    if chip.as_file {
        tags.push("File");
    }
    if chip.sends_jpeg() {
        tags.push("JPEG");
    }
    if chip.downsized() {
        tags.push("Downsized");
    }
    if !chip.alt.trim().is_empty() {
        tags.push("ALT");
    }
    tags
}

mod posters {
    use super::{Kind, Staged};
    use gpui::RenderImage;
    use std::sync::Arc;

    const EDGE: u32 = 160;

    pub(super) fn eligible(chip: &Staged) -> bool {
        chip.kind == Kind::Video && chip.bytes > 0 && chip.refused.is_none() && !chip.spoiler && !chip.converting
    }

    fn poster(width: u32, height: u32, pixels: Vec<u8>) -> Option<Arc<RenderImage>> {
        if !(1..=EDGE).contains(&width) || !(1..=EDGE).contains(&height) || pixels.len() != (width * height * 4) as usize {
            return None;
        }
        // FrameStrip and GPUI both use BGRA, including inside this RgbaImage buffer.
        let frame = image::Frame::new(image::RgbaImage::from_raw(width, height, pixels)?);
        Some(Arc::new(RenderImage::new(vec![frame])))
    }

    pub(super) fn decode(path: &std::path::Path, bytes: u64) -> Option<Arc<RenderImage>> {
        let metadata = path.metadata().ok()?;
        if !metadata.is_file() || metadata.len() != bytes {
            return None;
        }
        first_frame(path)
    }

    #[cfg(all(feature = "mobile", any(target_os = "android", target_os = "ios")))]
    fn first_frame(path: &std::path::Path) -> Option<Arc<RenderImage>> {
        let strip = mediad::reel::collect_frames(path, EDGE, 1).ok()?;
        let (_, pixels) = strip.frames.into_iter().next()?;
        poster(strip.width, strip.height, pixels)
    }

    #[cfg(all(not(feature = "mobile"), any(target_os = "android", target_os = "ios")))]
    fn first_frame(_: &std::path::Path) -> Option<Arc<RenderImage>> {
        None
    }

    /// The desktop helper's TCFR header includes a frame count, then a delay
    /// for each frame. Read one small still, even if the helper is mismatched.
    #[cfg(any(test, not(any(target_os = "android", target_os = "ios"))))]
    fn read_poster(mut input: impl std::io::Read) -> Option<Arc<RenderImage>> {
        let mut head = [0u8; 20];
        input.read_exact(&mut head).ok()?;
        let word = |n: usize| u32::from_le_bytes([head[n], head[n + 1], head[n + 2], head[n + 3]]);
        let (width, height) = (word(4), word(8));
        if &head[..4] != b"TCFR" || word(12) != 1 || !(1..=EDGE).contains(&width) || !(1..=EDGE).contains(&height) {
            return None;
        }
        let mut pixels = vec![0; (width * height * 4) as usize];
        input.read_exact(&mut pixels).ok()?;
        if input.read(&mut [0]).ok()? != 0 {
            return None;
        }
        poster(width, height, pixels)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn first_frame(path: &std::path::Path) -> Option<Arc<RenderImage>> {
        use std::process::{Command, Stdio};
        let mut command = Command::new(crate::gui::settings::mediad_path());
        command.arg("--frames").arg(path).arg(EDGE.to_string()).arg("1")
            .env("TINYCLIENT_MEDIAD_LOCAL_CODECS_ONLY", "1")
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = protocol::launch::no_console(&mut command).spawn().ok()?;
        // Drain the pipe while mediad writes. A stalled codec must not block
        // previews for the rest of the tray or leave a child running.
        let image = child.stdout.take().and_then(|stdout| {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new().name("video-poster".into()).spawn(move || {
                let _ = tx.send(read_poster(stdout));
            }).ok()?;
            rx.recv_timeout(std::time::Duration::from_secs(6)).ok().flatten()
        });
        if image.is_none() {
            let _ = child.kill();
        }
        if child.wait().ok()?.success() { image } else { None }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::gui::composer::attach::Found;
        use protocol::{Capabilities, Network};

        #[test]
        fn only_sendable_visible_video_chips_request_a_poster() {
            let can = Capabilities { max_file_bytes: 1_000, ..Capabilities::default() };
            let chip = |name: &str, bytes| Staged::new(1, name.into(), Found::File(bytes), &can, Network::Discord);
            assert!(eligible(&chip("clip.mp4", 512)));
            assert!(!eligible(&chip("clip.mp4", 1_001)));
            assert!(!eligible(&chip("picture.jpg", 512)));
            let mut private = chip("clip.webm", 512);
            private.spoiler = true;
            assert!(!eligible(&private));
        }

        #[test]
        fn a_single_small_bgra_frame_is_a_still_not_a_new_animation() {
            let pixels = vec![0, 10, 255, 255, 200, 20, 0, 255];
            let image = poster(2, 1, pixels.clone()).unwrap();
            assert_eq!(image.frame_count(), 1);
            assert_eq!(image.as_bytes(0), Some(pixels.as_slice()));
            assert!(poster(0, 0, vec![]).is_none());
            assert!(poster(1, 1, vec![0; 3]).is_none());
            assert!(poster(EDGE + 1, 1, vec![0; (EDGE as usize + 1) * 4]).is_none());
        }

        #[test]
        fn desktop_posters_require_one_complete_bounded_tcfr_frame() {
            let pack = |width: u32, height: u32, count: u32| {
                let mut bytes = b"TCFR".to_vec();
                for word in [width, height, count, 33] {
                    bytes.extend_from_slice(&word.to_le_bytes());
                }
                bytes.extend_from_slice(&[10, 20, 30, 255]);
                bytes
            };
            let mut valid = pack(1, 1, 1);
            let still = read_poster(valid.as_slice()).expect("one BGRA pixel");
            assert_eq!(still.as_bytes(0), Some(&[10, 20, 30, 255][..]));
            for end in 0..valid.len() {
                assert!(read_poster(&valid[..end]).is_none(), "truncated at {end}");
            }
            for bad in [pack(0, 1, 1), pack(1, EDGE + 1, 1), pack(u32::MAX, u32::MAX, 1), pack(1, 1, 2), pack(1, 1, 0)] {
                let mut stream = bad.as_slice();
                assert!(read_poster(&mut stream).is_none());
                assert_eq!(stream.len(), 4, "an invalid header must not trigger a pixel read");
            }
            valid.push(0);
            assert!(read_poster(valid.as_slice()).is_none(), "unexpected trailing bytes");
            valid.pop();
            valid[0] = 0;
            assert!(read_poster(valid.as_slice()).is_none(), "bad magic");
        }
    }
}

#[derive(Default)]
pub(super) struct VideoPosters {
    decoding: bool,
    // IDs are unique for the lifetime of the composer. Cache failures too so
    // an unsupported clip isn't decoded on every keystroke.
    held: std::collections::HashMap<u64, Option<std::sync::Arc<gpui::RenderImage>>>,
}

impl Composer {
    /// At most one decoder per composer, with no media playback or audio
    /// session. Keep only the visible tray's frames and ignore late results.
    pub(super) fn update_video_posters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tray = &self.tray;
        self.video_posters.held.retain(|id, image| {
            if tray.iter().any(|chip| chip.id == *id && posters::eligible(chip)) {
                return true;
            }
            if let Some(image) = image.take() {
                cx.drop_image(image, Some(&mut *window));
            }
            false
        });
        if self.video_posters.decoding {
            return;
        }
        let Some(chip) = tray.iter().find(|chip| {
            posters::eligible(chip) && !self.video_posters.held.contains_key(&chip.id) && !super::rec::holds_the_note(&self.note, chip)
        }) else {
            return;
        };
        let (id, path, bytes) = (chip.id, chip.path.clone(), chip.bytes);
        self.video_posters.decoding = true;
        cx.spawn(async move |this, cx| {
            let image = cx.background_executor().spawn(async move { posters::decode(&path, bytes) }).await;
            let _ = this.update(cx, |this, cx| {
                this.video_posters.decoding = false;
                if this.tray.iter().any(|chip| chip.id == id && posters::eligible(chip)) {
                    this.video_posters.held.insert(id, image);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn thumb_decoded(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        if self.thumbs.store(loaded) {
            cx.notify();
        }
        self.thumbs.pump(cx, Self::thumb_decoded);
    }

    /// The row of chips, inside the card above the field.
    pub(super) fn tray(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        if self.tray.is_empty() {
            return None;
        }
        self.thumbs.begin_frame();
        let (can, network) = self.target.as_ref().map(|target| (target.can, target.key.network))?;
        let viewport = window.viewport_size();
        let card = self.anchors.card.get().map(|b| f32::from(b.size.width)).unwrap_or_else(|| f32::from(viewport.width).min(340.));
        let phone = crate::gui::phone::active();
        let short = f32::from(viewport.height) < 520. || (phone && crate::gui::phone::tokens::keyboard() > 0.);
        let layout = TrayLayout::new(card, phone, self.tray.len(), short);
        let mut row = div()
            .id("tray")
            .role(gpui::Role::Group)
            .aria_label(format!("Attachments, {}", self.tray.len()))
            .px(px(8.))
            .py(px(8.))
            .flex()
            .gap(px(8.))
            .overflow_x_scroll();
        for chip in &self.tray {
            let options = attach::options(chip, &can, network);
            let gallery = chip.pictured() && self.tray.len() > 1 && !chip.converting;
            let path = if chip.spoiler || chip.refused.is_some() || chip.converting {
                None
            } else if chip.pictured() {
                Some(chip.converted.as_ref().unwrap_or(&chip.path).to_string_lossy())
            } else if super::rec::holds_the_note(&self.note, chip) {
                self.note.as_ref().filter(|note| note.video).and_then(|note| note.frame.as_deref()).map(std::borrow::Cow::Borrowed)
            } else {
                None
            };
            let edge = if gallery { layout.photo } else { layout.thumb };
            let aspect = if gallery { layout.photo / layout.height } else { 1. };
            let picture = path.map(|path| self.thumbs.get(&path, (edge * window.scale_factor()).ceil() as u32, Some(aspect), cx, Self::thumb_decoded));
            let picture = picture.or_else(|| self.video_posters.held.get(&chip.id)?.clone().map(Picture::Ready));
            let element = if gallery {
                self.picture_chip(chip, picture, options, layout, cx)
            } else {
                self.file_chip(chip, picture, options, layout, cx)
            };
            row = row.child(element);
        }
        Some(
            div()
                .flex_none()
                .min_w_0()
                .border_b_1()
                .border_color(theme::hairline())
                .child(crate::gui::components::scroll::scroll_content("tray-scroll-frame", row))
                .children(self.alt_row(window, cx)),
        )
    }

    fn chip_controls(&self, chip: &Staged, options: Options, layout: TrayLayout, gallery: bool, cx: &mut Context<Self>) -> Div {
        let id = chip.id;
        let anchors = self.anchors.clone();
        let is_open = self.chip_menu == Some(id);
        let action = layout.action;
        let remove = corner(("chip-remove", id), "icons/x.svg", action, gallery)
            .aria_label(format!("Remove {}", chip.name))
            .tooltip(tip(format!("Remove {}", chip.name), None))
            .on_click(cx.listener(move |this, _, _, cx| this.remove_chip(id, cx)));
        div()
            .flex_none()
            .flex()
            .when(gallery, |controls| controls.absolute().top(px(2.)).right(px(2.)))
            .when(!gallery, |controls| controls.w(px(layout.controls_width(options.any()))).when(layout.stacked, |el| el.flex_col()))
            .when(options.any(), |controls| {
                controls.child(
                    corner(("chip-options", id), "icons/ellipsis.svg", action, gallery)
                        .relative()
                        .aria_label(format!("Options for {}", chip.name))
                        .tooltip(tip("Attachment options", None))
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                            if this.chip_menu == Some(id) {
                                this.chip_menu = None;
                            } else {
                                this.chip_menu = Some(id);
                                this.anchors.chip.set(Some(Bounds {
                                    origin: event.position(),
                                    size: size(px(action), px(action)),
                                }));
                            }
                            cx.notify();
                        }))
                        .when(is_open, |btn| {
                            btn.child(
                                canvas(move |bounds, _, _| anchors.chip.set(Some(bounds)), |_, _, _, _| {})
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .size_full(),
                            )
                        }),
                )
            })
            .child(remove)
    }

    /// The action hit areas are independent of the small visual circles. Keep
    /// descriptions and formats in a single clipped line below those controls.
    fn picture_chip(&self, chip: &Staged, picture: Option<Picture>, options: Options, layout: TrayLayout, cx: &mut Context<Self>) -> AnyElement {
        let failed = matches!(picture, Some(Picture::Failed));
        let tags = tags(chip).join(" · ");
        let footer = if failed { middle(&chip.name, 14) } else { tags.clone() };
        let title = if chip.sends_jpeg() { format!("{} · {tags}", chip.name) } else { format!("{} · {} {}", chip.name, attach::size(chip.bytes), tags) };
        div()
            .id(("chip", chip.id))
            .role(gpui::Role::Group)
            .aria_label(format!("Attachment: {title}"))
            .relative()
            .flex_none()
            .w(px(layout.photo))
            .h(px(layout.height))
            .rounded(px(theme::R_CARD))
            .overflow_hidden()
            .border_1()
            .border_color(theme::hairline())
            .bg(theme::raised())
            .tooltip(tip(title, None))
            .map(|tile| match picture {
                Some(Picture::Ready(image)) => tile.child(anim::picture(image, ObjectFit::Cover, 0., Play::Inline)),
                _ => tile.flex().items_center().justify_center().child(glyph(
                    if chip.spoiler { "icons/eye-off.svg" } else { "icons/image.svg" },
                    20., theme::text_soft(),
                )),
            })
            .when(!footer.is_empty(), |tile| {
                tile.child(
                    div().absolute().left_0().right_0().bottom_0().px(px(6.)).py(px(3.))
                        .bg(theme::media_dim()).truncate().type_micro().text_color(theme::on_media()).child(footer),
                )
            })
            .child(self.chip_controls(chip, options, layout, true, cx))
            .into_any_element()
    }

    /// A single photo, a video or a document keeps its name and size visible.
    /// Only a recorded note offers local playback. Ordinary videos can show
    /// a local still without creating a player or an audio session.
    fn file_chip(&self, chip: &Staged, picture: Option<Picture>, options: Options, layout: TrayLayout, cx: &mut Context<Self>) -> AnyElement {
        let refused = chip.refused.is_some();
        let preview = super::rec::preview(&self.note, chip);
        let playback = preview.as_ref().and_then(|play| {
            self.shell.upgrade().and_then(|shell| shell.read(cx).playing_state.of(&play.account, &play.file).cloned())
        });
        let playing = playback.as_ref().is_some_and(|shown| matches!(shown.state, protocol::PlayState::Playing | protocol::PlayState::Loading));
        let video = self.note.as_ref().is_some_and(|note| note.video) && preview.is_some();
        let name = if preview.is_some() {
            if video { "Video message".to_owned() } else { "Voice message".to_owned() }
        } else {
            middle(&chip.name, if layout.file < 275. { 14 } else { 21 })
        };
        let second = if preview.is_some() {
            let duration = match self.note.as_ref().map(|note| &note.state) {
                Some(protocol::RecordState::Recorded { duration, .. }) => *duration,
                _ => 0,
            };
            super::rec::preview_caption(duration, playback.as_ref(), crate::gui::playing::now_ms(), video)
        } else if let Some(why) = &chip.refused {
            why.clone()
        } else if chip.converting {
            if Kind::is_heic(&chip.name) { "Preparing JPEG…".to_owned() } else { "Resizing…".to_owned() }
        } else {
            let kind = if chip.sends_jpeg() { "JPEG".to_owned() } else { Kind::word(&chip.name) };
            // The staged byte count refers to the HEIC, not its converted JPEG.
            if chip.bytes > 0 && !chip.sends_jpeg() { format!("{kind} · {}", attach::size(chip.bytes)) } else { kind }
        };
        let icon = if refused { "icons/circle-alert.svg" } else if chip.spoiler { "icons/eye-off.svg" } else { file_icon(chip.kind) };
        let mut tile = div()
            .id(("voice-preview", chip.id))
            .relative()
            .size(px(layout.thumb))
            .flex_none()
            .rounded(px(theme::R_CONTROL))
            .overflow_hidden()
            .bg(if refused { theme::danger_soft() } else { theme::accent_soft() })
            .flex()
            .items_center()
            .justify_center();
        if let Some(Picture::Ready(image)) = picture {
            tile = tile.child(anim::picture(image, ObjectFit::Cover, 0., Play::Inline));
            if chip.kind == Kind::Video && preview.is_none() {
                tile = tile.child(
                    div()
                        .absolute()
                        .bottom(px(3.))
                        .left(px(3.))
                        .p(px(3.))
                        .rounded(px(theme::R_CHIP))
                        .bg(theme::media_dim())
                        .child(glyph("icons/video.svg", 12., theme::on_media())),
                );
            }
        } else if preview.is_none() {
            tile = tile.child(glyph(icon, 22., if refused { theme::danger() } else { theme::accent_text() }));
        }
        if preview.is_some() {
            let id = chip.id;
            let words = if playing { "Pause preview" } else if video { "Play video message" } else { "Play voice message" };
            tile = tile.role(gpui::Role::Button)
                .aria_label(words)
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                .cursor_pointer()
                .tooltip(tip(words, None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| this.preview_pressed(id, cx)))
                .child(
                    div().absolute().inset_0().flex().items_center().justify_center()
                        .when(video, |face| face.bg(theme::media_chip()))
                        .child(crate::gui::conversation::player_glyph(playing, 18., if video { theme::on_media() } else { theme::accent_text() })),
                );
        }
        let tags = tags(chip).into_iter().filter(|tag| *tag != "JPEG").collect::<Vec<_>>().join(" · ");
        let title = format!("{} · {} {}", chip.name, second, tags);
        div()
            .id(("chip", chip.id))
            .role(gpui::Role::Group)
            .aria_label(format!("Attachment: {title}"))
            .flex_none()
            .h(px(layout.height))
            .w(px(layout.file))
            .pl(px(7.))
            .pr(px(2.))
            .rounded(px(theme::R_CARD))
            .border_1()
            .bg(theme::field())
            .border_color(if refused { theme::danger() } else { theme::border() })
            .flex()
            .items_center()
            .gap(px(6.))
            .child(tile)
            .child(
                div()
                    .id(("chip-info", chip.id))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .tooltip(tip(title, None))
                    .child(div().truncate().type_ui().font_weight(theme::MEDIUM).text_color(theme::text()).child(name))
                    .child(
                        div().min_w_0().type_small()
                            .map(|line| if refused { line.line_clamp(2).text_color(theme::danger()) } else { line.truncate().text_color(theme::text_soft()) })
                            .child(second),
                    )
                    .when(!tags.is_empty(), |info| info.child(div().truncate().type_micro().text_color(theme::accent_text()).child(tags))),
            )
            .child(self.chip_controls(chip, options, layout, false, cx))
            .into_any_element()
    }

    fn preview_pressed(&mut self, id: u64, cx: &mut Context<Self>) {
        if !super::live() {
            return;
        }
        let Some(play) = self.tray.iter().find(|chip| chip.id == id).and_then(|chip| super::rec::preview(&self.note, chip)) else { return };
        self.shell_later(cx, move |shell, cx| {
            let playing = shell.playing_state.of(&play.account, &play.file)
                .is_some_and(|shown| matches!(shown.state, protocol::PlayState::Playing | protocol::PlayState::Loading));
            if playing {
                shell.play_pause(cx);
            } else {
                shell.play(play, cx);
            }
        });
    }

    /// The ⋯ menu: Mark as spoiler, Send as file, Send original, each where it applies, a
    /// check on what is set. Rendered at top level via `placed(..., Layer::Menu)` so it is never
    /// clipped by the card's `overflow_hidden` or painted beneath window buttons.
    pub(super) fn chip_menu_layer(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.chip_menu?;
        let chip = self.tray.iter().find(|chip| chip.id == id)?;
        let (can, network) = self.target.as_ref().map(|target| (target.can, target.key.network))?;
        let options = attach::options(chip, &can, network);
        if !options.any() {
            return None;
        }
        let anchor = self.anchors.chip.get().or_else(|| self.anchors.dock.get())?;
        // A check on what is set; the slot stays empty otherwise, so the labels line up.
        let check = |on: bool| on.then_some("icons/check.svg");
        let slot = |item: gpui::Stateful<Div>, on: bool| if on { item } else { item.pl(px(32.)) };
        let max_w = (f32::from(window.viewport_size().width) - 16.).max(160.);
        let mut items = menu().w(px(220.0_f32.min(max_w)));
        if options.spoiler {
            items = items.child(slot(menu_item(("opt-spoiler", id), check(chip.spoiler), "Mark as spoiler", None), chip.spoiler).on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_chip(id, |chip| chip.spoiler = !chip.spoiler, cx);
            })));
        }
        if options.alt_text {
            let described = !chip.alt.trim().is_empty();
            items = items.child(slot(menu_item(("opt-alt", id), check(described), "Add description", None), described).on_click(cx.listener(move |this, _, window, cx| {
                this.begin_alt(id, window, cx);
            })));
        }
        if options.as_file {
            items = items.child(slot(menu_item(("opt-file", id), check(chip.as_file), "Send as file", None), chip.as_file).on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_chip(id, |chip| chip.as_file = !chip.as_file, cx);
            })));
        }
        if options.original {
            items = items.child(slot(menu_item(("opt-original", id), check(chip.original), "Send original (HEIC)", None), chip.original).on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_chip(id, |chip| chip.original = !chip.original, cx);
            })));
        }
        let items = items
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.chip_menu = None;
                cx.notify();
            }));
        Some(placed("composer-chip-menu", Place::Above(anchor), Layer::Menu, window, items))
    }

    /// The description field under the chips, while one picture is being described.
    fn alt_row(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let (id, field) = self.alt_for.clone()?;
        if !self.tray.iter().any(|chip| chip.id == id) {
            return None;
        }
        let focused = field.focus_handle(cx).is_focused(window);
        Some(
            div()
                .px(px(8.))
                .pb(px(8.))
                .flex()
                .items_center()
                .gap(px(4.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    crate::gui::components::field(focused)
                        .flex_1()
                        .min_w_0()
                        .h(px(super::card_control()))
                        .child(div().flex_1().min_w_0().child(field)),
                )
                .child(
                    crate::gui::components::icon_button("chip-alt-done", "icons/check.svg", false)
                        .size(px(super::card_control()))
                        .aria_label("Save image description")
                        .tooltip(tip("Save image description", None))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.keep_alt(true, cx);
                            this.alt_for = None;
                            this.focus_next = true;
                            cx.notify();
                        })),
                ),
        )
    }

    /// Opens the description field for one chip. Return keeps it, Escape puts back what it was.
    fn begin_alt(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.chip_menu = None;
        let previous = self.tray.iter().find(|chip| chip.id == id).map(|chip| chip.alt.clone()).unwrap_or_default();
        let field = cx.new(|cx| TextInput::new("Describe this picture", cx));
        field.update(cx, |field, cx| field.set_text(&previous, cx));
        cx.subscribe(&field, |this, _, event: &InputEvent, cx| {
            let finish = matches!(event, InputEvent::Submit);
            if finish || matches!(event, InputEvent::Changed) {
                this.keep_alt(finish, cx);
            }
            if finish {
                this.alt_for = None;
                this.focus_next = true;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&field, move |this, _, event: &InputKey, cx| {
            if *event == InputKey::Escape {
                if let Some(chip) = this.tray.iter_mut().find(|chip| chip.id == id) {
                    chip.alt = previous.clone();
                }
                this.alt_for = None;
                this.focus_next = true;
                cx.notify();
            }
        })
        .detach();
        window.focus(&field.focus_handle(cx), cx);
        self.alt_for = Some((id, field));
        cx.notify();
    }

    /// Copies the field onto the chip. `finish` trims it; while typing only the length is cut,
    /// so a space between words stays until Return.
    fn keep_alt(&mut self, finish: bool, cx: &mut Context<Self>) {
        let Some((id, field)) = self.alt_for.clone() else { return };
        let typed = field.read(cx).text().to_owned();
        let limited: String = typed.chars().take(protocol::ALT_LIMIT).collect();
        if limited != typed {
            field.update(cx, |field, cx| field.set_text(&limited, cx));
        }
        if let Some(chip) = self.tray.iter_mut().find(|chip| chip.id == id) {
            chip.alt = if finish { protocol::clip_alt(&limited) } else { limited };
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{middle, TrayLayout};

    #[test]
    fn attachment_actions_fit_on_phones_and_in_narrow_thread_panes() {
        for (width, phone) in [(224., false), (268., true), (320., true), (390., true), (460., false), (1150., false)] {
            for count in [1, 4, 10] {
                let layout = TrayLayout::new(width, phone, count, false);
                assert!(layout.file + 18. <= width);
                assert!(layout.photo + 18. <= width);
                assert!(layout.action >= if phone { 44. } else { 28. });
                assert!(layout.photo >= layout.action * 2. + 8.);
                assert!(layout.height >= layout.action + 8.);
                assert!(layout.file - layout.thumb - layout.controls_width(true) - 24. >= 64., "{layout:?}");
                if layout.stacked {
                    assert!(layout.height >= layout.action * 2. + 4.);
                }
            }
        }
        let wide = TrayLayout::new(1300., false, 4, false);
        assert!(wide.file * 4. + 3. * 8. + 18. <= 1300.);
        assert!(TrayLayout::new(400., true, 1, true).height < TrayLayout::new(400., true, 1, false).height);
    }

    #[test]
    fn a_long_name_keeps_its_start_and_its_extension() {
        assert_eq!(middle("trail.pdf", 24), "trail.pdf");
        let cut = middle("Trail map for the autumn foray (final).pdf", 24);
        assert!(cut.starts_with("Trail map") && cut.ends_with(").pdf") && cut.contains('…'), "{cut}");
        assert!(cut.chars().count() <= 24);
        assert_eq!(middle("ééééééééééééééééééééééééééééé.txt", 10).chars().count(), 10);
    }
}
