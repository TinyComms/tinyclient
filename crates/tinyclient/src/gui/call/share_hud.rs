//! Always-on-top floating HUD overlay for the active screen sharer.
//!
//! Appears automatically when the user is sharing their screen (on Tiny server or Discord),
//! stays out of focus (`focus: false`) so it never interrupts presentations, and excludes
//! itself from OS screen capture so viewers never see it in the shared stream.
//! Shows live viewer count, viewer names/avatars, brief join/leave notifications,
//! and quick Mute / Focus / Collapse / Stop Sharing controls.

use super::popout::popout_window_kind;
use crate::gui::app::prefs;
use crate::gui::components::{glyph, tip, Avatar};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{
    div, point, prelude::*, px, size, App, Bounds, Context, FontWeight, MouseButton, SharedString,
    Subscription, WeakEntity, Window, WindowBounds, WindowHandle, WindowOptions,
};
use protocol::Participant;
use std::path::PathBuf;
use std::time::Instant;

/// Distinctive window title used by OS capture exclusion so only the HUD is hidden from capture.
pub const HUD_WINDOW_TITLE: &str = "tinyclient-share-hud";

/// Default expanded HUD pill dimensions.
pub const EXPANDED_SIZE: (f32, f32) = (468., 44.);
/// Compact collapsed HUD pill dimensions (room for viewer count, expand, stop, and close).
pub const COMPACT_SIZE: (f32, f32) = (220., 44.);
/// Top inset from the display's top edge when no saved position exists.
const TOP_MARGIN: f32 = 16.;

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

/// One viewer rendered in the HUD, with optional resolved avatar path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudViewer {
    pub id: String,
    pub name: String,
    pub avatar: Option<PathBuf>,
}

/// Brief highlight banner shown in the HUD when someone starts or stops viewing the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerActivity {
    pub text: String,
    pub joined: bool,
    pub until: Instant,
}

/// Snapshot of the active screen share for [`ShareHud`].
pub struct ShareHudSnapshot {
    pub source_name: String,
    pub muted: bool,
    pub viewers: Vec<HudViewer>,
    pub activity: Option<ViewerActivity>,
}

/// Computes the initial `(x, y, w, h)` for the floating HUD: restores `saved` when visible,
/// otherwise anchors centered near the top of the primary display.
pub fn hud_bounds(
    saved: Option<(f32, f32)>,
    compact: bool,
    displays: &[(f32, f32, f32, f32)],
) -> (f32, f32, f32, f32) {
    let (w, h) = if compact { COMPACT_SIZE } else { EXPANDED_SIZE };
    if let Some((x, y)) = saved {
        if x.is_finite() && y.is_finite() {
            let candidate = (x, y, w, h);
            if displays.is_empty() || prefs::frame_visible(candidate, displays) {
                return candidate;
            }
        }
    }
    if let Some(&(dx, dy, dw, _dh)) = displays.first() {
        let clamped_w = w.min(dw.max(COMPACT_SIZE.0));
        let x = dx + ((dw - clamped_w) / 2.).max(0.);
        let y = dy + TOP_MARGIN;
        return (x, y, clamped_w, h);
    }
    (120., TOP_MARGIN, w, h)
}

/// Formats the concise viewer list for the HUD bar and its full hover tooltip.
/// Returns `(short_label, tooltip_text)`.
pub fn viewer_summary(viewers: &[HudViewer]) -> (String, String) {
    if viewers.is_empty() {
        return (
            "No viewers yet".to_owned(),
            "No one is watching your screen yet.".to_owned(),
        );
    }
    let names: Vec<&str> = viewers
        .iter()
        .map(|v| if v.name.is_empty() { v.id.as_str() } else { v.name.as_str() })
        .collect();
    let short = match names.as_slice() {
        [one] => format!("1 watching · {one}"),
        [a, b] => format!("2 watching · {a}, {b}"),
        [a, b, rest @ ..] => format!("{} watching · {a}, {b} +{}", names.len(), rest.len()),
        [] => unreachable!(),
    };
    let tip_text = format!(
        "Watching your screen ({}): {}",
        names.len(),
        names.join(", ")
    );
    (short, tip_text)
}

/// Computes a concise join/leave activity message when `next` differs from `prev`.
/// Returns `Some((text, joined))` or `None` when the viewer set did not change.
pub fn viewer_activity_diff(prev: &[Participant], next: &[Participant]) -> Option<(String, bool)> {
    let joined: Vec<&str> = next
        .iter()
        .filter(|n| !prev.iter().any(|p| p.id == n.id))
        .map(|v| if v.name.is_empty() { "Someone" } else { v.name.as_str() })
        .collect();
    if !joined.is_empty() {
        let text = match joined.as_slice() {
            [one] => format!("{one} is watching"),
            [a, b] => format!("{a} & {b} are watching"),
            [a, rest @ ..] => format!("{a} +{} are watching", rest.len()),
            [] => unreachable!(),
        };
        return Some((text, true));
    }
    let left: Vec<&str> = prev
        .iter()
        .filter(|p| !next.iter().any(|n| n.id == p.id))
        .map(|v| if v.name.is_empty() { "Someone" } else { v.name.as_str() })
        .collect();
    if !left.is_empty() {
        let text = match left.as_slice() {
            [one] => format!("{one} stopped watching"),
            [a, rest @ ..] => format!("{a} +{} stopped watching", rest.len()),
            [] => unreachable!(),
        };
        return Some((text, false));
    }
    None
}

pub struct ShareHud {
    shell: WeakEntity<Shell>,
    compact: bool,
    _bounds: Subscription,
}

impl ShareHud {
    fn new(shell: WeakEntity<Shell>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_window_title(HUD_WINDOW_TITLE);
        crate::gui::streamer::exclude_window_by_title(HUD_WINDOW_TITLE);
        let save_shell = shell.clone();
        let bounds = cx.observe_window_bounds(window, move |_, window, cx| {
            let b = window.bounds();
            let pos = (f32::from(b.origin.x), f32::from(b.origin.y));
            let _ = save_shell.update(cx, |shell, _| {
                shell.call_state.share_hud_pos = Some(pos);
            });
        });
        Self {
            shell,
            compact: false,
            _bounds: bounds,
        }
    }

    fn toggle_compact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compact = !self.compact;
        let (w, h) = if self.compact { COMPACT_SIZE } else { EXPANDED_SIZE };
        window.resize(size(px(w), px(h)));
        cx.notify();
    }

    fn hide_hud(&self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.shell.update(cx, |shell, cx| {
            shell.call_state.share_hud = None;
            shell.call_state.share_hud_dismissed = true;
            cx.notify();
        });
        window.remove_window();
    }
}

/// ⌘W on the floating share HUD: what its close button does, then the window goes.
pub(in crate::gui) fn close_hud(handle: gpui::AnyWindowHandle, cx: &mut App) -> bool {
    let Some(window) = handle.downcast::<ShareHud>() else {
        return false;
    };
    let _ = window.update(cx, |this, window, cx| {
        this.hide_hud(window, cx);
    });
    true
}

/// Opens the floating screen-share viewer HUD without stealing focus.
pub fn open(
    shell: WeakEntity<Shell>,
    saved: Option<(f32, f32)>,
    cx: &mut App,
) -> Option<WindowHandle<ShareHud>> {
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
    let (x, y, w, h) = hud_bounds(saved, false, &displays);
    let bounds = Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    };
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(COMPACT_SIZE.0), px(COMPACT_SIZE.1))),
        titlebar: None,
        kind: popout_window_kind(running_on_wayland()),
        is_resizable: true,
        is_minimizable: false,
        is_movable: true,
        focus: false,
        show: true,
        app_id: Some(crate::gui::APP_ID.into()),
        ..Default::default()
    };
    let close_shell = shell.clone();
    match cx.open_window(options, move |window, cx| {
        window.on_window_should_close(cx, move |_, cx| {
            let _ = close_shell.update(cx, |shell, cx| {
                shell.call_state.share_hud = None;
                shell.call_state.share_hud_dismissed = true;
                cx.notify();
            });
            true
        });
        cx.new(|cx| ShareHud::new(shell, window, cx))
    }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::warn!("tinyclient: share HUD window could not open: {err}");
            None
        }
    }
}

fn hud_icon_button(
    id: &'static str,
    icon: &'static str,
    bg: gpui::Rgba,
    fg: gpui::Rgba,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .size(px(26.))
        .rounded_full()
        .bg(bg)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tab_index(0)
        .hover(|s| s.opacity(0.86))
        .tooltip(tip(label, None))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(glyph(icon, 13., fg))
}

impl Render for ShareHud {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if super::super::lock::held() {
            return div().size_full().child(super::super::layout::locked_window(window)).into_any_element();
        }
        let data: Option<ShareHudSnapshot> = self
            .shell
            .upgrade()
            .and_then(|shell| shell.read(cx).call_share_hud_snapshot());

        let Some(data) = data else {
            window.remove_window();
            return div().size_full().bg(theme::overlay()).into_any_element();
        };

        let now = Instant::now();
        let active_flash = data.activity.filter(|act| now < act.until);
        let viewer_count = data.viewers.len();
        let (summary, tooltip_text) = viewer_summary(&data.viewers);
        let live_dot_color = if viewer_count > 0 {
            theme::positive()
        } else {
            theme::accent()
        };

        let shell_mute = self.shell.clone();
        let shell_stop = self.shell.clone();
        let shell_focus = self.shell.clone();
        let muted = data.muted;

        let mute_btn = hud_icon_button(
            "share-hud-mute",
            if muted { "icons/mic-off.svg" } else { "icons/mic.svg" },
            if muted { theme::danger_soft() } else { theme::hover() },
            if muted { theme::danger() } else { theme::text() },
            if muted { "Unmute" } else { "Mute" },
        )
        .on_click(move |_, _, cx| {
            let _ = shell_mute.update(cx, |shell, cx| shell.call_mute(cx));
        });

        let stop_btn = div()
            .id("share-hud-stop")
            .role(gpui::Role::Button)
            .aria_label("Stop sharing")
            .h(px(26.))
            .px(px(9.))
            .rounded_full()
            .bg(theme::danger_fill())
            .text_color(theme::on_accent())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .tab_index(0)
            .type_micro()
            .font_weight(FontWeight::SEMIBOLD)
            .hover(|s| s.opacity(0.88))
            .tooltip(tip("Stop sharing your screen", None))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                let _ = shell_stop.update(cx, |shell, cx| shell.tiny_stop_share(cx));
            })
            .child(glyph("icons/monitor-off.svg", 12., theme::on_accent()))
            .child("Stop");

        let compact_btn = hud_icon_button(
            "share-hud-compact",
            if self.compact { "icons/maximize.svg" } else { "icons/minimize.svg" },
            theme::hover(),
            theme::text_soft(),
            if self.compact { "Expand overlay" } else { "Compact overlay" },
        )
        .on_click(cx.listener(|this, _, window, cx| this.toggle_compact(window, cx)));

        let focus_btn = hud_icon_button(
            "share-hud-focus",
            "icons/external-link.svg",
            theme::hover(),
            theme::text_soft(),
            "Back to tinyclient",
        )
        .on_click(move |_, _, cx| {
            crate::gui::activate_main_window(cx);
            let _ = shell_focus.update(cx, |_, cx| cx.notify());
        });

        let close_btn = hud_icon_button(
            "share-hud-close",
            "icons/x.svg",
            theme::hover(),
            theme::text_soft(),
            "Hide overlay",
        )
        .on_click(cx.listener(|this, _, window, cx| this.hide_hud(window, cx)));

        if self.compact {
            return div()
                .id("share-hud-root")
                .relative()
                .size_full()
                .px(px(10.))
                .bg(theme::overlay())
                .border_1()
                .border_color(theme::border_strong())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .cursor_grab()
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.start_window_move();
                })
                .child(
                    div()
                        .id("share-hud-compact-viewers")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .tooltip(tip(tooltip_text, None))
                        .child(div().size(px(8.)).rounded_full().bg(live_dot_color))
                        .child(glyph("icons/users.svg", 13., theme::text_soft()))
                        .child(
                            div()
                                .type_small()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(SharedString::from(viewer_count.to_string())),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(compact_btn)
                        .child(stop_btn)
                        .child(close_btn),
                )
                .children(crate::gui::chrome::borderless_resize_edges(window))
                .into_any_element();
        }

        // Expanded HUD: live indicator + viewer avatars/list (or live join/leave flash) + controls.
        let center = if let Some(flash) = active_flash {
            let (bg, fg) = if flash.joined {
                (theme::positive_soft(), theme::positive())
            } else {
                (theme::hover(), theme::text_soft())
            };
            div()
                .id("share-hud-activity-wrap")
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .child(
                    div()
                        .id("share-hud-activity-pill")
                        .max_w_full()
                        .h(px(24.))
                        .px(px(8.))
                        .rounded_full()
                        .bg(bg)
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .tooltip(tip(tooltip_text, None))
                        .child(glyph("icons/users.svg", 12., fg))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .type_micro()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .child(flash.text),
                        ),
                )
        } else {
            let avatars = data.viewers.iter().take(3).map(|v| {
                Avatar::named(&v.name, 18.)
                    .image_at(v.avatar.clone())
                    .build()
            });
            div()
                .id("share-hud-viewer-list")
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .tooltip(tip(tooltip_text, None))
                .when(viewer_count > 0, |row| {
                    row.child(div().flex().items_center().gap(px(2.)).children(avatars))
                })
                .when(viewer_count == 0, |row| {
                    row.child(glyph("icons/users.svg", 13., theme::text_faint()))
                })
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .type_micro()
                        .font_weight(if viewer_count > 0 { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                        .text_color(if viewer_count > 0 { theme::text() } else { theme::text_soft() })
                        .child(summary),
                )
        };

        let label = if data.source_name.is_empty() {
            "LIVE".to_owned()
        } else {
            data.source_name
        };

        div()
            .id("share-hud-root")
            .relative()
            .size_full()
            .px(px(10.))
            .bg(theme::overlay())
            .border_1()
            .border_color(theme::border_strong())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .cursor_grab()
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.start_window_move();
            })
            .child(
                div()
                    .flex_none()
                    .max_w(px(106.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().size(px(8.)).flex_none().rounded_full().bg(live_dot_color))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .type_micro()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(label),
                    ),
            )
            .child(div().w(px(1.)).h(px(18.)).flex_none().bg(theme::hairline()))
            .child(center)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(mute_btn)
                    .child(focus_btn)
                    .child(compact_btn)
                    .child(stop_btn)
                    .child(close_btn),
            )
            .children(crate::gui::chrome::borderless_resize_edges(window))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(id: &str, name: &str) -> HudViewer {
        HudViewer { id: id.into(), name: name.into(), avatar: None }
    }

    fn participant(id: &str, name: &str) -> Participant {
        Participant { id: id.into(), name: name.into(), ..Participant::default() }
    }

    #[test]
    fn hud_bounds_centers_top_of_primary_display_or_restores_saved() {
        let displays = [(0., 0., 1920., 1080.)];
        let (x, y, w, h) = hud_bounds(None, false, &displays);
        assert_eq!((w, h), EXPANDED_SIZE);
        assert_eq!(y, TOP_MARGIN);
        assert!((x - (1920. - EXPANDED_SIZE.0) / 2.).abs() < 1.);

        let (sx, sy, sw, sh) = hud_bounds(Some((300., 80.)), true, &displays);
        assert_eq!((sx, sy, sw, sh), (300., 80., COMPACT_SIZE.0, COMPACT_SIZE.1));
    }

    #[test]
    fn viewer_summary_handles_zero_one_two_and_many_viewers() {
        assert_eq!(viewer_summary(&[]).0, "No viewers yet");
        assert_eq!(viewer_summary(&[viewer("1", "Alex")]).0, "1 watching · Alex");
        assert_eq!(
            viewer_summary(&[viewer("1", "Alex"), viewer("2", "Maya")]).0,
            "2 watching · Alex, Maya"
        );
        let (short, tip) = viewer_summary(&[
            viewer("1", "Alex"),
            viewer("2", "Maya"),
            viewer("3", "Sam"),
            viewer("4", "Jo"),
        ]);
        assert_eq!(short, "4 watching · Alex, Maya +2");
        assert!(tip.contains("Alex, Maya, Sam, Jo"));
    }

    #[test]
    fn viewer_activity_diff_detects_join_leave_and_unchanged() {
        let alex = participant("1", "Alex");
        let maya = participant("2", "Maya");
        assert_eq!(viewer_activity_diff(&[], &[alex.clone()]), Some(("Alex is watching".into(), true)));
        assert_eq!(
            viewer_activity_diff(&[alex.clone()], &[alex.clone(), maya.clone()]),
            Some(("Maya is watching".into(), true))
        );
        assert_eq!(
            viewer_activity_diff(&[alex.clone(), maya.clone()], &[alex.clone()]),
            Some(("Maya stopped watching".into(), false))
        );
        assert_eq!(viewer_activity_diff(&[alex.clone()], &[alex]), None);
    }
}
