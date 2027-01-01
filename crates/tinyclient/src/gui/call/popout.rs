//! Always-on-top picture-in-picture windows for an active call (`#267`).
//!
//! Each open window is keyed by [`PopoutTarget`] — one person's screen or camera, remote or my
//! own — so a share and a webcam can float side by side. It draws directly from `Shell`'s
//! existing `call::State` feeds without starting a second decoder or `Feed`. While a stream is
//! popped out, only that exact stream's place in the main window shows a placeholder ("Playing
//! in a separate window · Bring back") so the same frame is never drawn twice.

use super::PopoutSnapshot;
use crate::gui::app::prefs;
use crate::gui::components::{glyph, tip, Avatar};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{
    div, point, prelude::*, px, size, AnyElement, App, Bounds, Context, FocusHandle, FontWeight,
    KeyDownEvent, MouseButton, ObjectFit, Subscription, WeakEntity, Window, WindowBounds,
    WindowHandle, WindowKind, WindowOptions,
};
use protocol::{Call, CallState, Content, Direction, MediaRequest, PictureKind, Request};

/// Which stream a pop-out window belongs to: a person's screen or camera, remote or my own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::gui) struct PopoutTarget {
    pub user_id: String,
    pub kind: PictureKind,
    pub mine: bool,
}

impl PopoutTarget {
    pub(in crate::gui) fn remote(user_id: impl Into<String>, kind: PictureKind) -> Self {
        Self { user_id: user_id.into(), kind, mine: false }
    }

    pub(in crate::gui) fn local(kind: PictureKind) -> Self {
        Self { user_id: String::new(), kind, mine: true }
    }

    fn rank(&self) -> u8 {
        match self.kind {
            PictureKind::Share => 0,
            PictureKind::Camera => 1,
        }
    }
}

impl PartialOrd for PopoutTarget {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PopoutTarget {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.mine, &self.user_id, self.rank()).cmp(&(other.mine, &other.user_id, other.rank()))
    }
}

/// Default 16:9 pop-out window size.
pub const DEFAULT_SIZE: (f32, f32) = (368., 207.);
/// Minimum 16:9 pop-out window size (resizable from 240 px wide).
pub const MIN_SIZE: (f32, f32) = (240., 135.);
/// Inset from the bottom-right corner of the primary display when no saved frame is available.
const EDGE_MARGIN: f32 = 24.;

/// Window kind for the call pop-out.
///
/// Windows, macOS, and X11 support always-on-top via `WindowKind::PopUp`. On Wayland a client
/// cannot request always-on-top, so we fall back to an ordinary small `WindowKind::Normal` window.
pub fn popout_window_kind(is_wayland: bool) -> WindowKind {
    if is_wayland {
        WindowKind::Normal
    } else {
        WindowKind::PopUp
    }
}

fn running_on_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Computes the initial `(x, y, width, height)` for the pop-out window: restores `saved` when it
/// is finite and at least half visible on one of `displays`, otherwise anchors in the bottom-right
/// corner of the primary display at [`DEFAULT_SIZE`].
pub fn popout_bounds(
    saved: Option<(f32, f32, f32, f32)>,
    displays: &[(f32, f32, f32, f32)],
) -> (f32, f32, f32, f32) {
    if let Some((x, y, w, h)) = saved {
        if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() {
            let clamped = (x, y, w.max(MIN_SIZE.0), h.max(MIN_SIZE.1));
            if displays.is_empty() || prefs::frame_visible(clamped, displays) {
                return clamped;
            }
        }
    }
    if let Some(&(dx, dy, dw, dh)) = displays.first() {
        let w = DEFAULT_SIZE.0.min(dw.max(MIN_SIZE.0));
        let h = DEFAULT_SIZE.1.min(dh.max(MIN_SIZE.1));
        let x = (dx + dw - w - EDGE_MARGIN).max(dx);
        let y = (dy + dh - h - EDGE_MARGIN).max(dy);
        return (x, y, w, h);
    }
    (100., 100., DEFAULT_SIZE.0, DEFAULT_SIZE.1)
}

/// `frame` moved up and left until it does not lie over a pop-out at one of `taken`.
fn clear_of(mut frame: (f32, f32, f32, f32), taken: &[(f32, f32)]) -> (f32, f32, f32, f32) {
    const STEP: f32 = 32.;
    while taken.iter().any(|(x, y)| (x - frame.0).abs() < STEP / 2. && (y - frame.1).abs() < STEP / 2.) {
        frame.0 -= STEP;
        frame.1 -= STEP;
    }
    frame
}

/// The stream that losing focus on the main window should float: only a screen share being
/// watched. Cameras never auto-pop out.
pub fn auto_popout_target(
    call: Option<&Call>,
    tiny_watched_share: Option<&str>,
    focus: Option<&str>,
) -> Option<PopoutTarget> {
    let call = call.filter(|c| c.state == CallState::Joined)?;
    if call.conversation.network == protocol::Network::Tiny {
        if call.deafened {
            return None;
        }
        let id = tiny_watched_share?;
        return super::watching(call, id)
            .then(|| PopoutTarget::remote(id.to_owned(), PictureKind::Share));
    }
    let has_share = |user_id: &str| {
        call.pictures
            .iter()
            .chain(&call.picture)
            .any(|p| !p.path.is_empty() && p.kind == PictureKind::Share && p.user_id == user_id)
            || call.video.iter().any(|v| {
                v.direction == Direction::Decode
                    && v.content == Content::Share
                    && v.source == user_id
            })
    };
    if let Some(id) = focus.filter(|id| has_share(id)) {
        return Some(PopoutTarget::remote(id, PictureKind::Share));
    }
    if let Some(picture) = call
        .pictures
        .iter()
        .chain(&call.picture)
        .find(|p| !p.path.is_empty() && p.kind == PictureKind::Share)
    {
        return Some(PopoutTarget::remote(picture.user_id.clone(), PictureKind::Share));
    }
    call.video
        .iter()
        .find(|v| v.direction == Direction::Decode && v.content == Content::Share)
        .map(|v| PopoutTarget::remote(v.source.clone(), PictureKind::Share))
}

/// ⌘W on a pop-out: what its close button does, then the window goes.
pub(in crate::gui) fn close_popout(handle: gpui::AnyWindowHandle, cx: &mut gpui::App) -> bool {
    let Some(window) = handle.downcast::<CallPopout>() else {
        return false;
    };
    let _ = window.update(cx, |this, window, cx| {
        let target = this.target.clone();
        let _ = this.shell.update(cx, |shell, cx| {
            shell.call_state.popouts.remove(&target);
            shell.call_sync_watch_now(cx);
            cx.notify();
        });
        window.remove_window();
    });
    true
}

pub struct CallPopout {
    shell: WeakEntity<Shell>,
    target: PopoutTarget,
    hovered: bool,
    focus: FocusHandle,
    _bounds: Subscription,
}

impl CallPopout {
    fn new(
        shell: WeakEntity<Shell>,
        target: PopoutTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let save_shell = shell.clone();
        let kind = target.kind;
        let bounds = cx.observe_window_bounds(window, move |_, window, cx| {
            // Full screen uses the display's bounds; coming back out restores the floating frame.
            if window.is_fullscreen() {
                return;
            }
            let b = window.bounds();
            let frame = (
                f32::from(b.origin.x),
                f32::from(b.origin.y),
                f32::from(b.size.width).max(MIN_SIZE.0),
                f32::from(b.size.height).max(MIN_SIZE.1),
            );
            let _ = save_shell.update(cx, |shell, cx| {
                shell.call_state.popout_frames.insert(kind, frame);
                shell.save_prefs(cx);
            });
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            shell,
            target,
            hovered: false,
            focus,
            _bounds: bounds,
        }
    }

    fn forget(&self, cx: &mut Context<Self>) {
        let target = self.target.clone();
        let _ = self.shell.update(cx, |shell, cx| {
            shell.call_state.popouts.remove(&target);
            shell.call_sync_watch_now(cx);
            cx.notify();
        });
    }

    fn close_back(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.forget(cx);
        crate::gui::activate_main_window(cx);
        window.remove_window();
    }

    fn close_only(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.forget(cx);
        window.remove_window();
    }
}

/// Opens the pop-out window for one stream. Returns `None` if the platform could not open it.
pub fn open(
    shell: WeakEntity<Shell>,
    target: PopoutTarget,
    saved: Option<(f32, f32, f32, f32)>,
    taken: &[(f32, f32)],
    cx: &mut App,
) -> Option<WindowHandle<CallPopout>> {
    let displays: Vec<(f32, f32, f32, f32)> = cx
        .displays()
        .iter()
        .map(|display| {
            let b = display.bounds();
            (
                f32::from(b.origin.x),
                f32::from(b.origin.y),
                f32::from(b.size.width),
                f32::from(b.size.height),
            )
        })
        .collect();
    let (x, y, w, h) = clear_of(popout_bounds(saved, &displays), taken);
    let bounds = Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    };
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(MIN_SIZE.0), px(MIN_SIZE.1))),
        titlebar: None,
        kind: popout_window_kind(running_on_wayland()),
        is_resizable: true,
        is_minimizable: false,
        is_movable: true,
        focus: true,
        show: true,
        app_id: Some(crate::gui::APP_ID.into()),
        ..Default::default()
    };
    let close_shell = shell.clone();
    let close_target = target.clone();
    match cx.open_window(options, move |window, cx| {
        window.on_window_should_close(cx, move |_, cx| {
            let target = close_target.clone();
            let _ = close_shell.update(cx, |shell, cx| {
                shell.call_state.popouts.remove(&target);
                shell.call_sync_watch_now(cx);
                cx.notify();
            });
            true
        });
        cx.new(|cx| CallPopout::new(shell, target, window, cx))
    }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::warn!("tinyclient: call pop-out window could not open: {err}");
            None
        }
    }
}

fn control_pill(
    id: &'static str,
    icon: &'static str,
    fill: gpui::Rgba,
    color: gpui::Rgba,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .size(px(30.))
        .rounded_full()
        .bg(fill)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(|s| s.shadow(theme::focus_ring()))
        .hover(|s| s.opacity(0.88))
        .tooltip(tip(label, None))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(glyph(icon, 14., color))
}

impl Render for CallPopout {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if super::super::lock::held() {
            return div().size_full().child(super::super::layout::locked_window(window)).into_any_element();
        }
        let data: Option<PopoutSnapshot> = self
            .shell
            .upgrade()
            .and_then(|shell| shell.read(cx).call_popout_snapshot(&self.target));

        let Some(data) = data else {
            // The stream ended (or the call did) while the pop-out was still alive; dismiss cleanly.
            self.forget(cx);
            window.remove_window();
            return div().size_full().bg(theme::media_stage()).into_any_element();
        };

        let body: AnyElement = if let Some(frame) = data.main_frame {
            super::video_frame(frame, ObjectFit::Contain)
        } else {
            let ring = if data.speaker_speaking {
                theme::positive()
            } else {
                gpui::Rgba { alpha: 0.25, ..theme::on_media() }
            };
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(
                    div()
                        .p(px(3.))
                        .rounded_full()
                        .border_2()
                        .border_color(ring)
                        .child(
                            Avatar::named(&data.speaker_name, 52.)
                                .image_at(data.speaker_avatar.clone())
                                .build(),
                        ),
                )
                .child(
                    div()
                        .type_small()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::on_media())
                        .child(data.speaker_name.clone()),
                )
                .into_any_element()
        };

        let show_chrome = self.hovered;
        let is_full = window.is_fullscreen();
        let show_back_label = f32::from(window.viewport_size().width) >= 300.;
        let shell_mute = self.shell.clone();
        let shell_cam = self.shell.clone();
        let shell_share = self.shell.clone();
        let shell_leave = self.shell.clone();
        let camera_on = data.camera_on;
        let share_on = data.share_on;
        let muted = data.muted;

        let close_btn = div()
            .id("call-popout-close")
            .role(gpui::Role::Button)
            .aria_label("Close mini player")
            .flex_none()
            .size(px(26.))
            .rounded(px(6.))
            .bg(theme::overlay())
            .opacity(if show_chrome { 1. } else { 0.78 })
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .tab_index(0)
            .focus_visible(|s| s.shadow(theme::focus_ring()))
            .hover(|s| s.opacity(1.).bg(theme::danger_soft()))
            .tooltip(tip("Close mini player", None))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| this.close_only(window, cx)))
            .child(glyph("icons/x.svg", 13., theme::text()));

        let full_btn = div()
            .id("call-popout-fullscreen")
            .role(gpui::Role::Button)
            .aria_label(if is_full { "Exit full screen" } else { "Full screen" })
            .flex_none()
            .size(px(26.))
            .rounded(px(6.))
            .bg(theme::overlay())
            .opacity(if show_chrome { 1. } else { 0.78 })
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .tab_index(0)
            .focus_visible(|s| s.shadow(theme::focus_ring()))
            .hover(|s| s.opacity(1.).bg(theme::pressed()))
            .tooltip(tip(
                if is_full { "Exit full screen (Esc)" } else { "Full screen" },
                None,
            ))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| {
                window.toggle_fullscreen();
                this.hovered = false;
                cx.notify();
            }))
            .child(glyph(
                if is_full { "icons/minimize.svg" } else { "icons/maximize.svg" },
                13.,
                theme::text(),
            ));

        let title_badge = show_chrome.then(|| {
            div()
                .min_w_0()
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .bg(theme::overlay())
                .flex()
                .items_center()
                .gap(px(6.))
                .children(data.live_badge.then(|| {
                    div()
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(theme::danger())
                        .text_color(theme::on_accent())
                        .type_micro()
                        .font_weight(FontWeight::BOLD)
                        .child("Live")
                }))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .type_micro()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(data.title.clone()),
                )
        });

        let back_btn = show_chrome.then(|| {
            div()
                .id("call-popout-back")
                .role(gpui::Role::Button)
                .aria_label("Back to window")
                .flex_none()
                .h(px(26.))
                .px(px(8.))
                .rounded(px(6.))
                .bg(theme::overlay())
                .text_color(theme::text())
                .flex()
                .items_center()
                .gap(px(5.))
                .cursor_pointer()
                .tab_index(0)
                .focus_visible(|s| s.shadow(theme::focus_ring()))
                .hover(|s| s.bg(theme::pressed()))
                .type_micro()
                .font_weight(FontWeight::MEDIUM)
                .tooltip(tip("Back to window", Some("⇧⌘O")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| this.close_back(window, cx)))
                .child(glyph("icons/picture-in-picture-2.svg", 13., theme::text()))
                .when(show_back_label, |btn| btn.child("Back to window"))
        });

        let top_bar = div()
            .absolute()
            .top(px(8.))
            .left(px(8.))
            .right(px(8.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .child(div().min_w_0().flex().items_center().children(title_badge))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .children(back_btn)
                    // A floating panel on macOS cannot take the system's full screen.
                    .children((!cfg!(target_os = "macos")).then_some(full_btn))
                    .child(close_btn),
            );

        let resize_grip = (show_chrome && !is_full).then(|| {
            div()
                .absolute()
                .bottom(px(3.))
                .right(px(3.))
                .size(px(10.))
                .flex()
                .items_end()
                .justify_end()
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .border_r_2()
                        .border_b_2()
                        .border_color(theme::text_faint()),
                )
        });

        let controls = show_chrome.then(|| {
            let mute_btn = control_pill(
                "call-popout-mute",
                if muted { "icons/mic-off.svg" } else { "icons/mic.svg" },
                if muted { theme::danger_soft() } else { theme::overlay() },
                if muted { theme::danger() } else { theme::text() },
                if muted { "Unmute" } else { "Mute" },
            )
            .on_click(move |_, _, cx| {
                let _ = shell_mute.update(cx, |shell, cx| shell.call_mute(cx));
            });

            let cam_btn = data.can_pictures.then(|| {
                control_pill(
                    "call-popout-camera",
                    if camera_on { "icons/video.svg" } else { "icons/video-off.svg" },
                    if camera_on { theme::accent_soft() } else { theme::overlay() },
                    if camera_on { theme::accent() } else { theme::text() },
                    if camera_on { "Turn camera off" } else { "Turn camera on" },
                )
                .on_click(move |_, _, cx| {
                    if !camera_on {
                        crate::gui::activate_main_window(cx);
                    }
                    let _ = shell_cam.update(cx, |shell, cx| {
                        if camera_on {
                            shell.call_ask(Request::Media(MediaRequest::Camera { on: false }), cx);
                        } else if let Some(call) = shell.call_now().cloned() {
                            shell.call_camera_clicked(&call, false, cx);
                        }
                    });
                })
            });

            let share_btn = data.can_pictures.then(|| {
                control_pill(
                    "call-popout-share",
                    if share_on { "icons/monitor-off.svg" } else { "icons/monitor-up.svg" },
                    if share_on { theme::accent_soft() } else { theme::overlay() },
                    if share_on { theme::accent() } else { theme::text() },
                    if share_on { "Stop sharing" } else { "Share screen" },
                )
                .on_click(move |_, _, cx| {
                    if share_on {
                        let _ = shell_share.update(cx, |shell, cx| shell.tiny_stop_share(cx));
                    } else {
                        // A mini-player must never start broadcasting the default monitor.
                        crate::gui::activate_main_window(cx);
                        if let Some(main) = cx.default_global::<crate::gui::MainWindowHost>().window {
                            let _ = main.update(cx, |shell, window, cx| shell.tiny_share(window, cx));
                        }
                    }
                })
            });

            let leave_btn = control_pill(
                "call-popout-leave",
                "icons/phone-off.svg",
                theme::danger_fill(),
                theme::on_accent(),
                "Leave call",
            )
            .on_click(move |_, _, cx| {
                let _ = shell_leave.update(cx, |shell, cx| shell.telegram_leave_or_end(cx));
            });

            div()
                .absolute()
                .bottom(px(8.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .px(px(8.))
                        .py(px(5.))
                        .rounded_full()
                        .bg(theme::overlay())
                        .border_1()
                        .border_color(theme::hairline())
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(mute_btn)
                        .children(cam_btn)
                        .children(share_btn)
                        .child(leave_btn),
                )
        });

        div()
            .id("call-popout-root")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                cx.stop_propagation();
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                    cx.notify();
                } else {
                    this.close_only(window, cx);
                }
            }))
            .relative()
            .size_full()
            .bg(theme::media_stage())
            .border_1()
            .border_color(theme::hairline())
            .overflow_hidden()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.hovered != *hovered {
                    this.hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| {
                window.focus(&this.focus, cx);
                window.start_window_move();
            }))
            .child(body)
            .child(top_bar)
            .children(controls)
            .children(resize_grip)
            .when(!is_full, |el| el.children(crate::gui::chrome::borderless_resize_edges(window)))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{CallPicture, Participant, VideoStream};

    fn sample_call() -> Call {
        let mut call: Call = serde_json::from_value(serde_json::json!({
            "conversation": { "network": "tiny", "account": "srv", "id": "dm-1" },
            "state": "joined", "participants": [], "muted": false, "deafened": false,
            "joined": 100, "engine_linked": true, "video": []
        }))
        .unwrap();
        call.participants = vec![
            Participant { id: "u1".into(), name: "Mara".into(), camera: true, sharing: true, ..Participant::default() },
            Participant { id: "u2".into(), name: "Dev".into(), speaking: true, ..Participant::default() },
        ];
        call
    }

    fn picture(user_id: &str, kind: PictureKind) -> CallPicture {
        CallPicture {
            path: format!("/tmp/{user_id}-{kind:?}.jpg"),
            width: 1280,
            height: 720,
            generation: 1,
            user_id: user_id.into(),
            kind,
        }
    }

    #[test]
    fn popout_bounds_restores_visible_frame_and_clamps_minimum_size() {
        let displays = [(0., 0., 1920., 1080.)];
        assert_eq!(popout_bounds(Some((100., 120., 400., 225.)), &displays), (100., 120., 400., 225.));
        assert_eq!(popout_bounds(Some((100., 120., 100., 60.)), &displays), (100., 120., MIN_SIZE.0, MIN_SIZE.1));
        // Off-screen saved position falls back to primary display bottom-right.
        let fallback = popout_bounds(Some((5000., 5000., 368., 207.)), &displays);
        assert_eq!(fallback, (1920. - DEFAULT_SIZE.0 - EDGE_MARGIN, 1080. - DEFAULT_SIZE.1 - EDGE_MARGIN, DEFAULT_SIZE.0, DEFAULT_SIZE.1));
    }

    #[test]
    fn a_second_popout_does_not_open_over_the_first() {
        let frame = (100., 120., 368., 207.);
        assert_eq!(clear_of(frame, &[]), frame);
        assert_eq!(clear_of(frame, &[(600., 120.)]), frame, "another one elsewhere moves nothing");
        assert_eq!(clear_of(frame, &[(100., 120.), (68., 88.)]), (36., 56., 368., 207.));
    }

    #[test]
    fn wayland_falls_back_to_normal_window_while_others_use_always_on_top_popup() {
        assert_eq!(popout_window_kind(true), WindowKind::Normal);
        assert_eq!(popout_window_kind(false), WindowKind::PopUp);
    }

    #[test]
    fn targets_distinguish_every_person_and_kind_and_normalize_local() {
        let share = PopoutTarget::remote("u1", PictureKind::Share);
        let camera = PopoutTarget::remote("u1", PictureKind::Camera);
        let other = PopoutTarget::remote("u2", PictureKind::Share);
        let local_share = PopoutTarget::local(PictureKind::Share);
        let local_camera = PopoutTarget::local(PictureKind::Camera);
        assert_ne!(share, camera, "screen and camera are separate windows");
        assert_ne!(share, other, "each person is a separate window");
        assert_ne!(local_share, local_camera);
        assert_eq!(PopoutTarget::local(PictureKind::Share).user_id, "");
        let mut all = vec![camera.clone(), other.clone(), local_camera.clone(), share.clone(), local_share.clone()];
        all.sort();
        assert_eq!(
            all,
            vec![share, camera, other, local_share, local_camera],
            "remote targets order by user and share before camera, local targets last"
        );
    }

    #[test]
    fn auto_popout_target_is_only_a_watched_share() {
        let mut call = sample_call();
        assert_eq!(auto_popout_target(Some(&call), None, None), None);
        assert_eq!(auto_popout_target(Some(&call), Some("u1"), None), None, "not watching yet");
        assert_eq!(
            auto_popout_target(Some(&call), Some("u1"), None),
            None,
            "camera alone never auto-pops out"
        );

        call.video.push(VideoStream { direction: Direction::Decode, content: Content::Share, source: "u1".into() });
        assert_eq!(
            auto_popout_target(Some(&call), Some("u1"), None),
            Some(PopoutTarget::remote("u1", PictureKind::Share))
        );
        assert_eq!(auto_popout_target(Some(&call), Some("u2"), None), None, "old subscription");
        call.deafened = true;
        assert_eq!(auto_popout_target(Some(&call), Some("u1"), None), None, "deafened Tiny call is not watching");
        call.deafened = false;

        // Discord / legacy calls pick the focused share, then a listed share, then decoding video.
        call.conversation.network = protocol::Network::Discord;
        assert_eq!(
            auto_popout_target(Some(&call), None, None),
            Some(PopoutTarget::remote("u1", PictureKind::Share))
        );
        call.video.clear();
        call.pictures = vec![picture("u1", PictureKind::Camera), picture("u2", PictureKind::Share)];
        assert_eq!(
            auto_popout_target(Some(&call), None, None),
            Some(PopoutTarget::remote("u2", PictureKind::Share))
        );
        assert_eq!(
            auto_popout_target(Some(&call), None, Some("u2")),
            Some(PopoutTarget::remote("u2", PictureKind::Share))
        );
        // A camera-only call never auto-pops out.
        call.pictures = vec![picture("u1", PictureKind::Camera)];
        assert_eq!(auto_popout_target(Some(&call), None, Some("u1")), None);
    }
}
