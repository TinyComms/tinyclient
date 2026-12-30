//! The stage of the phone's call screen: one person large (a voice call, a ring), one picture
//! full-bleed (a video call with one person), a grid that adapts to how many are in the call,
//! or a screen share with everyone in a strip under it. My own camera, when others have
//! pictures, is a tile in a corner that a finger can move to another corner.
//!
//! Camera and screen are different feeds, even when they belong to the same person. A pin
//! follows the selected feed across roster changes. The filmstrip always shows cameras.

use super::{first, in_call, sending, Corner, Drag, Shell, HEADER};
use crate::gui::call::{stage::Focus, video_frame, Subject};
use crate::gui::components::{glyph, tint_of, Avatar};
use crate::gui::phone::tokens::{self, PhoneType};
use crate::gui::theme;
use gpui::{div, img, prelude::*, px, AnyElement, Context, Div, MouseButton, ObjectFit, SharedString, Stateful};
use protocol::{Call, CallState, Content, ConversationKind, Key, Network, Participant, PictureKind};
use std::path::PathBuf;
use std::sync::Arc;

pub(super) const GAP: f32 = 8.;
const RADIUS: f32 = 18.;
/// My camera's corner tile.
const PIP_W: f32 = 100.;
const PIP_H: f32 = 144.;
const PIP_INSET: f32 = 16.;
/// A person in the strip under a screen share.
const STRIP_W: f32 = 88.;
const STRIP_H: f32 = 112.;

/// How the stage is laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::gui) enum Layout {
    /// One face large: a voice call with one person, or a call that is not up yet.
    Hero,
    /// One person's picture fills the stage.
    Solo,
    /// Everyone as tiles.
    Grid,
    /// The participant index is resolved from the id for this render only.
    Focus(usize, PictureKind),
}

/// Live frames use the same bounded, asynchronous renderer as desktop. Platform camera
/// previews and shot fixtures still arrive as ordinary image files.
#[derive(Clone)]
enum Frame {
    Live(Arc<gpui::RenderImage>),
    File(PathBuf),
}

fn display_name(who: &Participant) -> &str {
    if who.name.trim().is_empty() { &who.id } else { &who.name }
}

/// Never let the participant strip force the shared image beyond the edge of a short stage.
fn strip_geometry(wide: f32, tall: f32) -> (bool, bool) {
    let side = wide >= 440. && wide > tall;
    (side, if side { tall >= 100. } else { tall >= STRIP_H + GAP + 152. })
}

/// In landscape keep Grid and Stop beside the title to free a row for the picture.
pub(super) fn inline_tools(call: &Call, layout: Layout, wide: f32, tall: f32) -> bool {
    matches!(layout, Layout::Focus(_, PictureKind::Share))
        && call.conversation.network == Network::Tiny && wide >= 530. && wide > tall
}

/// One person on the stage.
struct Tile {
    id: String,
    name: String,
    key: Key,
    face: Option<PathBuf>,
    speaking: bool,
    muted: bool,
    deafened: bool,
    camera: bool,
    sharing: bool,
    me: bool,
    frame: Option<Frame>,
}

fn video_layout(
    people: &[Participant],
    direct: bool,
    focus: Option<&Focus>,
    grid: bool,
    selected: impl Fn(&str) -> bool,
    ready: impl Fn(&str, PictureKind) -> bool,
) -> Layout {
    let available = |p: &Participant| p.sharing && !p.ringing && selected(&p.id);
    match focus {
        Some(Focus::Stream(id)) => {
            if let Some(i) = people.iter().position(|p| p.id == *id && available(p)) {
                return Layout::Focus(i, PictureKind::Share);
            }
        }
        Some(Focus::Person(id)) => {
            if let Some(i) = people.iter().position(|p| p.id == *id && p.camera && !p.ringing) {
                return Layout::Focus(i, PictureKind::Camera);
            }
        }
        None => {}
    }
    if grid {
        return Layout::Grid;
    }
    if let Some(i) = people.iter().position(|p| available(p) && ready(&p.id, PictureKind::Share)) {
        return Layout::Focus(i, PictureKind::Share);
    }
    if direct && people.len() <= 1 {
        return match people.first() {
            Some(p) if !p.ringing && ready(&p.id, PictureKind::Camera) => Layout::Solo,
            _ => Layout::Hero,
        };
    }
    Layout::Grid
}

/// How many columns and rows `n` tiles take on a phone held upright.
pub(super) fn grid(n: usize) -> (usize, usize) {
    match n {
        0 | 1 => (1, 1),
        2 => (1, 2),
        3 | 4 => (2, 2),
        5 | 6 => (2, 3),
        7 | 8 => (2, 4),
        n => (3, n.div_ceil(3)),
    }
}

/// A picture filling its box, cut to fit or shown whole.
fn picture(frame: Frame, radius: f32, whole: bool) -> Div {
    let fit = if whole { ObjectFit::Contain } else { ObjectFit::Cover };
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .rounded(px(radius))
        .overflow_hidden()
        .child(match frame {
            Frame::Live(image) => video_frame(image, fit),
            Frame::File(path) => img(path).size_full().rounded(px(radius)).object_fit(fit).into_any_element(),
        })
}

/// A dark chip over a picture or a tile: a name, a state.
fn chip() -> Div {
    div()
        .flex_none()
        .h(px(26.))
        .px(px(8.))
        .rounded(px(9.))
        .bg(theme::media_chip())
        .flex()
        .items_center()
        .gap(px(5.))
}

fn centered_stage() -> Div {
    div().min_h_full().w_full().flex().flex_col().justify_center().items_center()
}

fn stage_scroll(id: &'static str, body: Div) -> Stateful<Div> {
    div().id(id).flex_1().size_full().min_h_0().overflow_y_scroll().child(body)
}

/// The person's color, faint, as a tile's ground: each tile reads as its person.
fn wash(name: &str) -> gpui::Hsla {
    let (fill, _) = theme::tint(tint_of(name));
    gpui::Hsla { alpha: 0.22, ..fill }
}

/// A large face in its speaking ring: a 3 pt ring that glows while they speak.
pub(super) fn halo(avatar: Div, size: f32, speaking: bool) -> Div {
    let ring = if speaking { theme::positive() } else { gpui::Rgba { alpha: 0., ..theme::positive() } };
    div().relative().size(px(size)).flex_none().child(avatar).child(
        div()
            .absolute()
            .top(px(-7.))
            .left(px(-7.))
            .size(px(size + 14.))
            .rounded_full()
            .border_3()
            .border_color(ring)
            .when(speaking, |ring| {
                ring.shadow(vec![gpui::BoxShadow {
                    color: gpui::Rgba { alpha: 0.35, ..theme::positive() }.into(),
                    offset: gpui::point(px(0.), px(0.)),
                    blur_radius: px(18.),
                    spread_radius: px(0.),
                    inset: false,
                }])
            }),
    )
}

impl Shell {
    /// Who is on the stage: everyone else, then me.
    fn call_phone_tiles(&self, call: &Call, subject: &Subject, cx: &mut Context<Self>) -> Vec<Tile> {
        let mut tiles: Vec<Tile> = call
            .participants
            .iter()
            .map(|who| {
                let key = Key { id: who.id.clone(), ..call.conversation.clone() };
                Tile {
                    id: who.id.clone(),
                    name: display_name(who).to_owned(),
                    face: self.call_phone_face(call, subject, &who.id, cx),
                    key,
                    speaking: who.speaking && !who.server_muted && !who.suppressed,
                    muted: who.muted || who.server_muted,
                    deafened: who.deafened || who.server_deafened,
                    camera: who.camera && !who.ringing,
                    sharing: who.sharing && !who.ringing,
                    me: false,
                    frame: self.call_phone_frame(call, &who.id, PictureKind::Camera),
                }
            })
            .collect();
        let (name, face) = self.call_phone_me();
        let camera = sending(call, Content::Camera);
        tiles.push(Tile {
            id: String::new(),
            key: Key { id: "me".into(), ..call.conversation.clone() },
            name,
            face,
            speaking: call.speaking && !call.muted && !call.deafened,
            muted: call.muted || call.deafened,
            deafened: call.deafened,
            camera,
            sharing: sending(call, Content::Share),
            me: true,
            frame: camera.then(|| self.call_phone_self_frame(call)).flatten(),
        });
        tiles
    }

    fn call_phone_frame(&self, call: &Call, id: &str, kind: PictureKind) -> Option<Frame> {
        if let Some(frame) = self.call_frame(Some(call), id, kind) {
            return Some(Frame::Live(frame));
        }
        #[cfg(feature = "gui-shot")]
        if let Some(frame) = crate::gui::call::shot::phone_frame(id, kind == PictureKind::Share) {
            return Some(Frame::File(frame));
        }
        None
    }

    /// My own camera's picture, as the platform last wrote it (`hooks::self_frame`); without
    /// one the tile says the camera is on instead.
    fn call_phone_self_frame(&self, call: &Call) -> Option<Frame> {
        #[cfg(feature = "gui-shot")]
        if let Some(frame) = crate::gui::call::shot::phone_frame("", false) {
            return Some(Frame::File(frame));
        }
        if let Some(frame) = self.call_self_frame(Some(call), false) {
            return Some(Frame::Live(frame));
        }
        if let Some(frame) = super::hooks::self_frame() {
            return Some(Frame::File(frame));
        }
        #[cfg(any(feature = "gui-shot", feature = "demo"))]
        if crate::gui::shot_demo::on() {
            return crate::gui::shot_demo::live::self_frame().map(PathBuf::from).map(Frame::File);
        }
        None
    }

    /// How the stage is laid out for this call now.
    pub(super) fn call_phone_layout(&self, call: &Call, subject: &Subject) -> Layout {
        if !in_call(call) {
            return Layout::Hero;
        }
        let tiny = call.conversation.network == Network::Tiny;
        #[cfg(feature = "gui-shot")]
        let fixture = crate::gui::call::shot::phone_view().is_some();
        #[cfg(not(feature = "gui-shot"))]
        let fixture = false;
        video_layout(
            &call.participants,
            subject.kind == ConversationKind::Direct,
            self.call_state.focus.as_ref().filter(|_| tiny),
            tiny && self.call_state.grid_choice_for.as_ref() == Some(&call.conversation),
            |id| !tiny || fixture || self.call_state.tiny_watched_share.as_deref() == Some(id),
            |id, kind| self.call_phone_frame(call, id, kind).is_some(),
        )
    }

    /// My camera sits in a corner instead of in the grid: it is on, and someone else's picture
    /// or face is the stage.
    fn call_phone_pip_shown(&self, call: &Call, layout: Layout) -> bool {
        if !sending(call, Content::Camera) || !in_call(call) {
            return false;
        }
        match layout {
            Layout::Hero | Layout::Solo => true,
            Layout::Focus(..) => false,
            Layout::Grid => call.conversation.network != Network::Tiny
                && call.participants.iter().any(|who| self.call_phone_frame(call, &who.id, PictureKind::Camera).is_some()),
        }
    }

    pub(super) fn call_phone_stage(&self, call: &Call, subject: &Subject, layout: Layout, wide: f32, tall: f32, cx: &mut Context<Self>) -> AnyElement {
        match layout {
            Layout::Hero => self.call_phone_hero(call, subject, cx).into_any_element(),
            Layout::Solo => {
                let tiles = self.call_phone_tiles(call, subject, cx);
                match tiles.into_iter().find(|tile| !tile.me) {
                    Some(peer) => self.call_phone_tile(&peer, wide, tall, cx).into_any_element(),
                    None => self.call_phone_hero(call, subject, cx).into_any_element(),
                }
            }
            Layout::Grid => self.call_phone_grid(call, subject, layout, wide, tall, cx),
            Layout::Focus(index, kind) => self.call_phone_focus(call, subject, (index, kind), wide, tall, cx).into_any_element(),
        }
    }

    /// A landscape presentation can use the full screen without losing the exit or mute controls.
    pub(super) fn call_phone_expanded(&self, call: &Call, layout: Layout, cx: &mut Context<Self>) -> Option<Div> {
        let (id, kind) = self.call_state.phone.expanded.as_ref()?;
        let Layout::Focus(index, shown) = layout else { return None };
        let who = &call.participants[index];
        if *kind != shown || who.id != *id {
            return None;
        }
        let frame = self.call_phone_frame(call, id, shown);
        let muted = call.muted || call.deafened || call.server_muted || call.suppressed;
        let source = if shown == PictureKind::Share { "screen" } else { "camera" };
        let heading = format!("{}’s {source}", display_name(who));
        let close = super::strip_button("call-phone-restore-video", "icons/minimize.svg")
            .role(gpui::Role::Button).aria_label("Exit full screen").tab_index(0)
            .on_click(cx.listener(|this, _, _, cx| {
                this.call_state.phone.expanded = None;
                cx.notify();
            }));
        let mute = super::strip_button("call-phone-expanded-mute", if muted { "icons/mic-off.svg" } else { "icons/mic.svg" })
            .role(gpui::Role::Button)
            .aria_label(if muted { "Unmute" } else { "Mute" })
            .tab_index(0)
            .when(!call.server_muted && !call.suppressed, |button| button.on_click(cx.listener(|this, _, _, cx| this.call_mute(cx))));
        let stop = sending(call, Content::Share).then(|| {
            super::strip_button("call-phone-expanded-stop", "icons/monitor-off.svg")
                .role(gpui::Role::Button).aria_label("Stop sharing your screen").tab_index(0)
                .bg(theme::danger_soft())
                .on_click(cx.listener(|this, _, _, cx| this.tiny_stop_share(cx)))
        });
        Some(
            div().size_full().flex().flex_col().bg(theme::media_stage())
                .pt(px(tokens::safe_top())).pb(px(tokens::safe_bottom()))
                .pl(px(tokens::safe_left())).pr(px(tokens::safe_right()))
                .child(
                    div().flex_none().flex().items_center().gap(px(8.)).px(px(4.)).bg(theme::canvas())
                        .child(close)
                        .child(div().flex_1().min_w_0().truncate().phone_stamp().child(heading))
                        .children(stop).child(mute),
                )
                .child(div().flex_1().min_h_0().relative().flex().items_center().justify_center()
                    .when(frame.is_none(), |body| body.child(div().phone_stamp().text_color(theme::on_media()).child("Waiting for video…")))
                    .children(frame.map(|f| picture(f, 0., true)))),
        )
    }

    /// Keep the actions outside the picture so even the corners of a presentation remain legible.
    /// Each live screen gets its own target, including when its owner also has a camera on.
    pub(super) fn call_phone_video_tools(&self, call: &Call, layout: Layout, cx: &mut Context<Self>) -> Option<Div> {
        if !in_call(call) {
            return None;
        }
        let tiny = call.conversation.network == Network::Tiny;
        let share = match layout {
            Layout::Focus(i, PictureKind::Share) => Some(&call.participants[i]),
            _ => None,
        };
        let grid = tiny && matches!(layout, Layout::Solo | Layout::Focus(..));
        let choices = call.participants.iter().filter(|p| {
            tiny && p.sharing && !p.ringing && share.is_none_or(|shown| shown.id != p.id)
        });
        if !grid && share.is_none() && choices.clone().next().is_none() {
            return None;
        }
        let action = |id: SharedString, icon: &'static str, label: String| {
            div()
                .id(id)
                .role(gpui::Role::Button)
                .aria_label(label.clone())
                .tab_index(0)
                .flex_none()
                .h(px(tokens::TOUCH))
                .px(px(12.))
                .max_w(px(208.))
                .rounded_full()
                .bg(theme::raised())
                .border_1()
                .border_color(theme::hairline())
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .active(|style| style.bg(theme::pressed()))
                .focus_visible(|style| style.shadow(theme::focus_ring()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(glyph(icon, 16., theme::text()))
                .child(div().min_w_0().truncate().phone_stamp().child(label))
        };
        let mut row = div().id("call-phone-video-tools").flex_1().min_w_0().overflow_x_scroll().flex().items_center().gap(px(GAP));
        if grid {
            row = row.child(action("call-phone-grid-view".into(), "icons/users.svg", "Grid".into())
                .on_click(cx.listener(|this, _, _, cx| this.call_show_grid(cx))));
        }
        if share.is_some() {
            row = row.child(action("call-phone-stop-watching".into(), "icons/x.svg", "Stop watching".into())
                .on_click(cx.listener(|this, _, _, cx| this.call_stop_watch_user(cx))));
        }
        for who in choices {
            let id = who.id.clone();
            let watching = self.call_state.tiny_watched_share.as_deref() == Some(&id);
            let verb = if watching { "Show" } else { "Watch" };
            let label = format!("{verb} {}’s screen", display_name(who));
            let thumbnail = watching.then(|| self.call_phone_frame(call, &id, PictureKind::Share)).flatten();
            row = row.child(
                action(format!("call-phone-watch-{id}").into(), "icons/monitor-up.svg", label)
                    .bg(theme::accent_wash())
                    .children(thumbnail.map(|frame| div().relative().flex_none().w(px(44.)).h(px(26.)).child(picture(frame, 4., true))))
                    .on_click(cx.listener(move |this, _, _, cx| this.call_watch_user(id.clone(), cx))),
            );
            if watching {
                row = row.child(action("call-phone-stop-watching".into(), "icons/x.svg", "Stop watching".into())
                    .on_click(cx.listener(|this, _, _, cx| this.call_stop_watch_user(cx))));
            }
        }
        Some(div().flex_none().h(px(tokens::TOUCH + GAP)).pt(px(GAP)).w_full().flex().child(row))
    }

    /// One face large in the middle: who is rung, who it is with, a voice channel's plate.
    fn call_phone_hero(&self, call: &Call, subject: &Subject, cx: &mut Context<Self>) -> Stateful<Div> {
        let peer = call.participants.first().filter(|_| subject.kind == ConversationKind::Direct);
        let live = in_call(call);
        let speaking = live && peer.is_some_and(|peer| peer.speaking);
        let face = peer.and_then(|peer| self.call_phone_face(call, subject, &peer.id, cx));
        let size = 128.;
        let lead = self.call_phone_lead(&call.conversation, subject, face, size, false);
        let peer_muted = live && peer.is_some_and(|peer| peer.muted);
        let lead = halo(lead, size, speaking).when(peer_muted, |lead| {
            lead.child(
                div()
                    .absolute()
                    .bottom(px(-2.))
                    .right(px(-2.))
                    .size(px(36.))
                    .rounded_full()
                    .bg(theme::canvas())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(px(30.)).rounded_full().bg(theme::danger_soft()).flex().items_center().justify_center().child(glyph("icons/mic-off.svg", 16., theme::danger()))),
            )
        });
        let alone = self.call_left_alone(call);
        let line: Option<(String, gpui::Rgba)> = match (&call.state, peer) {
            (CallState::RingingOut, _) => Some(("Ringing…".into(), theme::text_soft())),
            (CallState::Connecting, _) => Some(("Connecting…".into(), theme::text_soft())),
            (CallState::Reconnecting, _) => Some(("Reconnecting…".into(), theme::warning())),
            _ if alone.is_some() => alone.map(|name| (format!("{} left the call", first(&name)), theme::text_soft())),
            (_, Some(peer)) if peer.muted => Some((format!("{} is muted", first(&peer.name)), theme::text_soft())),
            (_, Some(peer)) if peer.speaking => Some(("Speaking".into(), theme::positive())),
            (_, Some(_)) => None,
            _ if subject.kind != ConversationKind::Direct => Some((
                match call.participants.len() {
                    0 => "Only you are here".to_owned(),
                    1 => "1 other person".to_owned(),
                    n => format!("{n} other people"),
                },
                theme::text_soft(),
            )),
            _ => None,
        };
        let body = centered_stage()
            .gap(px(20.))
            .py(px(12.))
            .child(lead)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.))
                    .px(px(24.))
                    .child(
                        div()
                            .max_w_full()
                            .text_center()
                            .whitespace_normal()
                            .line_clamp(2)
                            .text_size(px(tokens::scaled(26.)))
                            .line_height(px(tokens::scaled(32.)))
                            .font_weight(theme::SEMIBOLD)
                            .child(subject.title.clone()),
                    )
                    .children(line.map(|(words, color)| {
                        // A ring and a reconnect count how long, beside what they are.
                        let counting = matches!(call.state, CallState::RingingOut | CallState::Reconnecting);
                        let clock = counting.then(|| self.call_phone_clock(call, cx)).flatten();
                        div().flex().gap(px(8.)).phone_row().text_color(color).child(words).children(clock)
                    })),
            );
        stage_scroll("call-phone-hero-scroll", body)
    }

    /// Everyone as tiles, in as many columns and rows as their number asks for. Past eight the
    /// grid scrolls.
    fn call_phone_grid(&self, call: &Call, subject: &Subject, layout: Layout, wide: f32, tall: f32, cx: &mut Context<Self>) -> AnyElement {
        let pip = self.call_phone_pip_shown(call, layout);
        let tiles: Vec<Tile> = self.call_phone_tiles(call, subject, cx).into_iter().filter(|tile| !(pip && tile.me)).collect();
        let (cols, rows) = if wide > tall && wide >= 480. {
            let cols = tiles.len().clamp(1, 4);
            (cols, tiles.len().div_ceil(cols))
        } else {
            grid(tiles.len())
        };
        let tile_w = (wide - (cols as f32 - 1.) * GAP) / cols as f32;
        let fit = (tall - (rows as f32 - 1.) * GAP) / rows as f32;
        let tile_h = fit.max(100.);
        let mut column = centered_stage().gap(px(GAP));
        for row in tiles.chunks(cols) {
            column = column.child(
                div()
                    .flex_none()
                    .w_full()
                    .flex()
                    .justify_center()
                    .gap(px(GAP))
                    .children(row.iter().map(|tile| self.call_phone_tile(tile, tile_w, tile_h, cx))),
            );
        }
        stage_scroll("call-phone-grid", column).into_any_element()
    }

    /// A person's tile: their picture, or their face on their color; their name and their mic
    /// at the bottom; what else they are doing at the top. The speaking ring is always laid
    /// out and only lit, so a tile that starts speaking moves nothing.
    fn call_phone_tile(&self, tile: &Tile, wide: f32, tall: f32, cx: &mut Context<Self>) -> Div {
        let small = wide.min(tall);
        let avatar = (small * 0.42).clamp(40., 120.).round();
        let ring = if tile.speaking { theme::positive() } else { gpui::Rgba { alpha: 0., ..theme::positive() } };
        // A narrow tile (the strip under a share) names the person by their first name.
        let narrow = wide < 140.;
        let name = match (tile.me, narrow) {
            (true, _) => "You".to_owned(),
            (false, true) => first(&tile.name).to_owned(),
            (false, false) => tile.name.clone(),
        };
        let avatar = if narrow { avatar.min(44.) } else { avatar };
        let label = chip()
            .max_w(px(wide - 20.))
            .children(tile.muted.then(|| glyph("icons/mic-off.svg", 13., theme::danger())))
            .child(div().min_w_0().truncate().text_size(px(tokens::scaled(13.))).font_weight(theme::MEDIUM).text_color(theme::on_media()).child(name));
        let marks = div()
            .absolute()
            .top(px(8.))
            .right(px(8.))
            .flex()
            .gap(px(4.))
            .children(tile.deafened.then(|| chip().px(px(6.)).child(glyph("icons/headphone-off.svg", 13., theme::on_media()))))
            .children(tile.sharing.then(|| chip().px(px(6.)).child(glyph("icons/monitor-up.svg", 13., theme::on_media()))));
        let tiny = tile.key.network == Network::Tiny;
        let pin = tiny && tile.camera && !tile.me;
        let watch = (!tiny && (tile.camera || tile.sharing) && tile.frame.is_none() && !tile.me).then(|| {
            let source = tile.id.clone();
            let icon = if tile.sharing && !tile.camera { "icons/monitor-up.svg" } else { "icons/video.svg" };
            div()
                .id(SharedString::from(format!("call-phone-watch-{}", tile.id)))
                .h(px(30.))
                .px(px(12.))
                .rounded_full()
                .bg(theme::overlay())
                .border_1()
                .border_color(theme::overlay_edge())
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .active(|style| style.bg(theme::pressed()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| this.call_watch_user(source.clone(), cx)))
                .child(glyph(icon, 14., theme::text()))
                .child(div().phone_stamp().child("Watch"))
        });
        let body = match &tile.frame {
            Some(frame) => div().relative().size_full().child(picture(frame.clone(), RADIUS - 2., false)),
            None => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                // Keep the face clear of the name at the bottom of a short tile.
                .when(tall < 160., |body| body.pb(px(30.)))
                .child(super::super::ringed(Avatar::new(&tile.key, &tile.name, avatar).image_at(tile.face.clone()).build(), avatar, false))
                .children(watch),
        };
        let tile_id = tile.id.clone();
        div()
            .relative()
            .flex_none()
            .w(px(wide))
            .h(px(tall))
            .rounded(px(RADIUS))
            .bg(theme::raised())
            .child(div().absolute().top_0().left_0().size_full().rounded(px(RADIUS)).bg(wash(&tile.name)))
            .child(div().absolute().top_0().left_0().size_full().p(px(2.)).child(div().relative().size_full().child(body)))
            .child(div().absolute().left(px(10.)).bottom(px(10.)).child(label))
            .child(marks)
            .when(pin, |body| {
                body.child(
                    div().id(SharedString::from(format!("call-phone-pin-{tile_id}")))
                        .absolute().top_0().left_0().size_full().rounded(px(RADIUS))
                        .tab_index(0)
                        .role(gpui::Role::Button)
                        .aria_label(format!("Pin {}’s camera", tile.name))
                        .cursor_pointer()
                        .focus_visible(|style| style.shadow(theme::focus_ring()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| this.call_toggle_focus(&tile_id, window, cx)))
                        .child(chip().absolute().left(px(8.)).top(px(8.)).child(glyph("icons/pin.svg", 14., theme::on_media()))),
                )
            })
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .rounded(px(RADIUS))
                    .border_2()
                    .border_color(ring)
                    .when(!tile.speaking, |edge| edge.border_1().border_color(theme::hairline())),
            )
    }

    /// A screen or pinned camera is always shown whole. In landscape the other cameras
    /// move to the side, so their strip does not consume the height of the presentation.
    fn call_phone_focus(
        &self, call: &Call, subject: &Subject, source: (usize, PictureKind), wide: f32, tall: f32, cx: &mut Context<Self>,
    ) -> Div {
        let (index, kind) = source;
        let who = &call.participants[index];
        let share = kind == PictureKind::Share;
        let frame = self.call_phone_frame(call, &who.id, kind);
        let name = display_name(who);
        let caption = if share { format!("{name}’s screen") } else { format!("{name} · Pinned") };
        let icon = if share { "icons/monitor-up.svg" } else { "icons/pin.svg" };
        let (side, show_strip) = strip_geometry(wide, tall);
        let inline = inline_tools(call, Layout::Focus(index, kind), wide, tall);
        let tools = inline.then(|| self.call_phone_video_tools(call, Layout::Focus(index, kind), cx))
            .flatten().map(|row| row.w(px(214.)).pt(px(0.)).h(px(tokens::TOUCH)));
        let expand = (frame.is_some() && call.conversation.network == Network::Tiny).then(|| {
            let id = who.id.clone();
            div().id("call-phone-expand-video")
                .role(gpui::Role::Button).aria_label("Full screen").tab_index(0)
                .flex_none().size(px(tokens::TOUCH)).rounded_full().flex().items_center().justify_center()
                .cursor_pointer().active(|style| style.bg(theme::media_pressed()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.call_state.phone.expanded = Some((id.clone(), kind));
                    cx.notify();
                }))
                .child(glyph("icons/maximize.svg", 18., theme::on_media()))
        });
        let waiting = frame.is_none().then(|| {
            let blocked = call.deafened || call.server_deafened;
            let refused = call.watch_refused.iter().any(|(id, k)| id == &who.id && *k == kind);
            let message = if blocked {
                "Undeafen to watch"
            } else if refused {
                "Too many videos open"
            } else if call.state == CallState::Reconnecting {
                "Reconnecting…"
            } else if share {
                "Connecting to screen…"
            } else {
                "Connecting to camera…"
            };
            let retry = share && !blocked && !refused && call.state == CallState::Joined;
            let id = who.id.clone();
            div()
                .flex_1().min_h_0().flex().flex_col().gap(px(6.)).items_center().justify_center()
                .child(div().phone_stamp().text_color(theme::on_media_soft()).child(message))
                .when(retry, |body| body.child(
                    div().id("call-phone-share-retry").role(gpui::Role::Button).aria_label("Retry screen share").tab_index(0)
                        .h(px(tokens::TOUCH)).px(px(14.)).rounded_full().bg(theme::media_chip())
                        .flex().items_center().gap(px(6.)).cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| this.call_retry_watch(id.clone(), cx)))
                        .child(glyph("icons/refresh-cw.svg", 15., theme::on_media()))
                        .child(div().phone_stamp().child("Retry")),
                ))
        });
        let screen = div()
            .relative().flex_1().min_w_0().min_h_0().rounded(px(RADIUS)).overflow_hidden()
            .bg(theme::media_stage()).border_1().border_color(theme::hairline())
            .flex().flex_col()
            .child(
                div().flex_none().h(px(if inline || expand.is_some() { tokens::TOUCH } else { 30. })).pl(px(12.)).pr(px(4.)).flex().items_center().gap(px(6.))
                    .child(glyph(icon, 14., theme::on_media()))
                    .child(div().flex_1().min_w_0().truncate().phone_stamp().text_color(theme::on_media()).child(caption))
                    .children(tools)
                    .children(expand),
            )
            .children(waiting)
            .children(frame.map(|f| div().flex_1().relative().min_h_0().child(picture(f, 0., true))))
            .children(self.call_stream_volume(call, &who.id, cx).map(|card| card.absolute().bottom(px(10.)).left(px(10.))));
        let mut body = div().size_full().flex().gap(px(GAP)).when(!side, |body| body.flex_col()).child(screen);
        if show_strip {
            let mut tiles = self.call_phone_tiles(call, subject, cx);
            tiles.sort_by_key(|tile| !tile.camera);
            let tile_h = if side { ((tall - GAP) / 2.).floor().clamp(74., STRIP_H) } else { STRIP_H };
            let strip = div()
                .id("call-phone-strip")
                .flex_none()
                .when(side, |strip| strip.w(px(STRIP_W)).h_full().overflow_y_scroll().flex_col())
                .when(!side, |strip| strip.h(px(STRIP_H)).w_full().overflow_x_scroll())
                .flex()
                .gap(px(GAP))
                .children(tiles.iter()
                    .filter(|tile| share || tile.id != who.id)
                    .map(|tile| self.call_phone_tile(tile, STRIP_W, tile_h, cx)));
            body = body.child(strip);
        }
        body
    }

    /// Where my camera's tile sits: a corner, moved by the finger while it is dragged.
    fn call_phone_pip_at(&self, wide: f32, tall: f32, controls_h: f32) -> (f32, f32) {
        let top = tokens::safe_top() + HEADER + PIP_INSET;
        let bottom = tall - controls_h - PIP_INSET - PIP_H;
        let (left, right) = (tokens::safe_left() + PIP_INSET + 4., wide - tokens::safe_right() - PIP_INSET - 4. - PIP_W);
        let (x, y) = match self.call_state.phone.corner {
            Corner::TopLeft => (left, top),
            Corner::TopRight => (right, top),
            Corner::BottomLeft => (left, bottom),
            Corner::BottomRight => (right, bottom),
        };
        let by = self.call_state.phone.drag.map_or((0., 0.), |drag| drag.by);
        (x + by.0, y + by.1)
    }

    /// My camera, in a corner: its picture, or my face and "Camera on"; the camera's flip on it.
    pub(super) fn call_phone_pip(&self, call: &Call, layout: Layout, wide: f32, tall: f32, controls_h: f32, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.call_phone_pip_shown(call, layout) {
            return None;
        }
        let (x, y) = self.call_phone_pip_at(wide, tall, controls_h);
        let (name, face) = self.call_phone_me();
        let key = Key { id: "me".into(), ..call.conversation.clone() };
        let body = match self.call_phone_self_frame(call) {
            Some(frame) => div().size_full().relative().child(picture(frame, 14., false)),
            None => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .bg(wash(&name))
                .child(Avatar::new(&key, &name, 48.).image_at(face).build())
                .child(div().phone_stamp().text_color(theme::text_soft()).child("Camera on")),
        };
        let front = !self.call_state.phone.back_camera;
        let flip = div()
            .id("call-phone-pip-flip")
            .absolute()
            .right(px(6.))
            .bottom(px(6.))
            .size(px(tokens::TOUCH))
            .rounded_full()
            .bg(theme::media_chip())
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.call_state.phone.back_camera = front;
                super::hooks::flip_camera(!front);
                cx.notify();
            }))
            .child(glyph("icons/switch-camera.svg", 15., theme::on_media()));
        let size = (wide, tall, controls_h);
        Some(
            div()
                .id("call-phone-pip")
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(PIP_W))
                .h(px(PIP_H))
                .rounded(px(16.))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::border_strong())
                .shadow(theme::shadow_popover())
                .p(px(1.))
                .child(crate::gui::phone::touch_drag(cx.listener(move |this, event: &gpui::TouchDragEvent, _, cx| match event.phase {
                    gpui::TouchPhase::Started => {
                        this.call_state.phone.drag = Some(Drag { from: crate::gui::phone::at(event.start_position), by: (0., 0.) });
                    }
                    gpui::TouchPhase::Moved => {
                        if let Some(drag) = this.call_state.phone.drag.as_mut() {
                            let at = crate::gui::phone::at(event.position);
                            drag.by = (at.0 - drag.from.0, at.1 - drag.from.1);
                            cx.notify();
                        }
                    }
                    gpui::TouchPhase::Ended | gpui::TouchPhase::Cancelled => this.call_phone_pip_drop(size, cx),
                })))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.call_state.phone.drag = Some(Drag { from: crate::gui::phone::at(event.position), by: (0., 0.) });
                    }),
                )
                .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                    if let Some(drag) = this.call_state.phone.drag.as_mut().filter(|_| event.pressed_button == Some(MouseButton::Left)) {
                        let at = crate::gui::phone::at(event.position);
                        drag.by = (at.0 - drag.from.0, at.1 - drag.from.1);
                        cx.notify();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |this, _: &gpui::MouseUpEvent, _, cx| this.call_phone_pip_drop(size, cx)),
                )
                .child(div().size_full().rounded(px(15.)).overflow_hidden().child(body))
                .child(flip)
                .into_any_element(),
        )
    }

    /// The finger lifted off my camera's tile: it goes to the corner nearest where it was let go.
    fn call_phone_pip_drop(&mut self, (wide, tall, controls_h): (f32, f32, f32), cx: &mut Context<Self>) {
        if self.call_state.phone.drag.is_none() {
            return;
        }
        let (x, y) = self.call_phone_pip_at(wide, tall, controls_h);
        let (cx_, cy) = (x + PIP_W / 2., y + PIP_H / 2.);
        let middle = (tokens::safe_top() + HEADER + tall - controls_h) / 2.;
        self.call_state.phone.corner = match (cx_ < wide / 2., cy < middle) {
            (true, true) => Corner::TopLeft,
            (false, true) => Corner::TopRight,
            (true, false) => Corner::BottomLeft,
            (false, false) => Corner::BottomRight,
        };
        self.call_state.phone.drag = None;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presenter(id: &str) -> Participant {
        Participant { id: id.into(), camera: true, sharing: true, ..Default::default() }
    }

    #[test]
    fn share_selection_follows_the_owner_not_the_first_camera_or_sharer() {
        let mut peers = [presenter("ada"), presenter("bea")];
        let selected = |id: &str| id == "bea";
        let share = Focus::Stream("bea".into());
        let camera = Focus::Person("bea".into());
        let layout = |people: &[Participant], focus: Option<&Focus>, grid| {
            video_layout(people, false, focus, grid, selected, |_, _| true)
        };
        assert_eq!(layout(&peers, None, false), Layout::Focus(1, PictureKind::Share));
        assert_eq!(layout(&peers, Some(&camera), false), Layout::Focus(1, PictureKind::Camera));
        assert_eq!(layout(&peers, None, true), Layout::Grid);
        peers.swap(0, 1);
        assert_eq!(layout(&peers, Some(&share), true), Layout::Focus(0, PictureKind::Share));
        peers[0].sharing = false;
        assert_eq!(layout(&peers, Some(&share), false), Layout::Grid);
    }

    #[test]
    fn direct_call_stop_ignores_late_share_frames_and_retains_the_camera() {
        let peer = [presenter("ada")];
        let screen = Focus::Stream("ada".into());
        let stopped = video_layout(&peer, true, Some(&screen), false, |_| false, |_, _| true);
        assert_eq!(stopped, Layout::Solo);
        let pending = video_layout(&peer, true, Some(&screen), false, |_| true, |_, _| false);
        assert_eq!(pending, Layout::Focus(0, PictureKind::Share));
        let grid = video_layout(&peer, true, None, true, |_| false, |_, _| true);
        assert_eq!(grid, Layout::Grid);
    }

    #[test]
    fn filmstrip_fits_beside_landscape_video_or_below_portrait_video() {
        assert_eq!(strip_geometry(360., 440.), (false, true));
        assert_eq!(strip_geometry(360., 190.), (false, false));
        assert_eq!(strip_geometry(660., 150.), (true, true));
        assert_eq!(strip_geometry(660., 90.), (true, false));
    }

    #[test]
    fn the_grid_adapts_to_how_many_are_in_the_call() {
        assert_eq!(grid(1), (1, 1));
        assert_eq!(grid(2), (1, 2), "two people stack");
        assert_eq!(grid(3), (2, 2));
        assert_eq!(grid(4), (2, 2));
        assert_eq!(grid(6), (2, 3));
        assert_eq!(grid(7), (2, 4));
        assert_eq!(grid(12), (3, 4), "past eight, three columns");
        for n in 1..30 {
            let (cols, rows) = grid(n);
            assert!(cols * rows >= n, "{n} fits");
        }
    }
}
