//! Sharing and watching in a Tiny call. Share opens a picker of every screen and window, each with
//! a small picture of it (`mediad --screens`, read off the main thread), and shares the one picked;
//! a phone's share has the system's own picker, so it shares at once. A click on someone's stream
//! watches it and fills the stage with it, and the stage can have the whole window, until Escape.

use super::Modal;
use crate::gui::app::prefs;
use crate::gui::components::{button, button_disabled, glyph, modal, segment, segmented, ButtonKind};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{div, img, prelude::*, px, Context, Div, ObjectFit, SharedString, Window};
use protocol::settings::{GLOBAL, SHARE_FPS, SHARE_QUALITY, SHARE_RESOLUTION};
use protocol::{Content, MediaRequest, Request, ScreenSource, ShareQuality, ShareResolution, SCREENS_LIMIT};
use protocol::Network;

/// A picture in the picker, 16:9.
const THUMB_W: f32 = 184.;
const THUMB_H: f32 = 104.;

/// Tiny has no screen-audio track. Never offer a control that can't affect the call.
fn share_sound_offered(network: Option<Network>) -> bool {
    matches!(network, Some(Network::Discord | Network::Telegram))
        && cfg!(any(windows, target_os = "macos", target_os = "linux"))
        && !crate::gui::phone::HANDHELD
}

/// A missing window must never silently turn into a full desktop share. Keep the selected
/// tab if possible and require a fresh selection when changing a source that disappeared.
fn initial_source(screens: &[ScreenSource], previous: Option<&str>, was_window: bool) -> (bool, Option<String>) {
    let windows = screens.iter().any(|s| s.window)
        && (was_window || screens.iter().all(|s| s.window));
    let visible = screens.iter().filter(|s| s.window == windows);
    let pick = match previous {
        Some(id) => visible.into_iter().find(|s| s.id == id && s.window == was_window),
        None if !windows && !was_window => visible.clone().find(|s| s.primary).or_else(|| visible.into_iter().next()),
        None => None,
    };
    (windows, pick.map(|s| s.id.clone()))
}

fn selected_source<'a>(screens: &'a [ScreenSource], id: Option<&str>, window: bool) -> Option<&'a ScreenSource> {
    screens.iter().find(|s| Some(s.id.as_str()) == id && s.window == window)
}

/// The picker is where a preview can be switched off. A phone shares at once and sends none.
pub(in crate::gui) fn share_preview_offered() -> bool {
    !crate::gui::phone::HANDHELD
}

/// `Some` only where the picker is shown. Off is `Some(false)`, so Discord is not posted a preview.
pub(in crate::gui) fn share_preview_flag(on: bool) -> Option<bool> {
    share_preview_offered().then_some(on)
}

/// The labels describe what people are showing. Advanced controls can override any one value.
const PRESETS: [(&str, ShareQuality, ShareResolution, u32); 3] = [
    ("Slides & code", ShareQuality::Balanced, ShareResolution::P1440, 15),
    ("Everyday", ShareQuality::Balanced, ShareResolution::P1080, 30),
    ("Motion", ShareQuality::Best, ShareResolution::P1440, 60),
];

/// The picker's bitrate tiers, with what each costs in words.
const QUALITIES: [(ShareQuality, &str, &str); 3] = [
    (ShareQuality::Low, "Low", "About 1.5 Mb/s, for a slow connection."),
    (ShareQuality::Balanced, "Balanced", "About 4 Mb/s."),
    (ShareQuality::Best, "Best", "About 8 Mb/s, crisp text and motion."),
];

const RESOLUTIONS: [(ShareResolution, &str, &str); 4] = [
    (ShareResolution::P720, "720p", "Up to 1280×720."),
    (ShareResolution::P1080, "1080p", "Up to 1920×1080."),
    (ShareResolution::P1440, "1440p", "Up to 2560×1440."),
    (ShareResolution::Source, "Source", "Native screen resolution, up to 4K."),
];

const FPS_CHOICES: [(u32, &str, &str); 3] = [
    (15, "15 fps", "Low CPU and bandwidth; good for slides and code."),
    (30, "30 fps", "Smooth desktop motion."),
    (60, "60 fps", "High frame rate for video and games (capped to monitor refresh rate)."),
];

impl Shell {
    pub(in crate::gui) fn reset_share_picker(&mut self, cx: &mut Context<Self>) {
        self.tiny_state.screen_request = self.tiny_state.screen_request.wrapping_add(1);
        self.tiny_state.shared = None;
        self.tiny_state.screen_pick = None;
        self.tiny_state.screens = None;
        if matches!(self.tiny_state.modal, Some(Modal::Share)) {
            self.close_modal(cx);
        }
    }

    fn sharing_now(&self) -> bool {
        self.snapshot
            .as_ref()
            .and_then(|s| s.call.as_ref())
            .is_some_and(|call| call.video.iter().any(|v| v.content == Content::Share && v.direction == protocol::Direction::Encode))
    }

    /// Share pressed: opens the picker (or live settings picker if already sharing).
    pub(in crate::gui) fn tiny_share(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let values = prefs::values();
        let quality = values.share_quality();
        let resolution = values.share_resolution();
        let fps = values.share_fps();
        // A narrow desktop uses the phone layout too. Only a native handheld will
        // show an OS picker when no source is specified. Desktop would share everything.
        if crate::gui::phone::HANDHELD {
            self.call_ask(
                Request::Media(MediaRequest::ShareSend {
                    on: true,
                    screen: None,
                    quality: Some(quality),
                    show_cursor: None,
                    sound: None,
                    preview: None,
                    resolution: Some(resolution),
                    fps: Some(fps),
                }),
                cx,
            );
            return;
        }
        self.tiny_state.share_quality = quality;
        self.tiny_state.share_resolution = resolution;
        self.tiny_state.share_fps = fps;
        self.tiny_state.share_advanced = false;
        let current = self.tiny_state.shared.as_ref().filter(|_| self.sharing_now());
        let current_pick = current.map(|s| s.id.clone());
        let current_window = current.is_some_and(|s| s.window);
        self.tiny_state.screens = None;
        self.tiny_state.screen_pick = current_pick;
        self.tiny_state.screen_windows = current_window;
        self.tiny_open_modal(Modal::Share, window, cx);
        self.refresh_share_sources(cx);
    }

    /// Re-scan after a display change or opening a new app, keeping the quality draft.
    fn refresh_share_sources(&mut self, cx: &mut Context<Self>) {
        self.tiny_state.screen_request = self.tiny_state.screen_request.wrapping_add(1);
        let request = self.tiny_state.screen_request;
        let current_pick = self.tiny_state.screen_pick.clone();
        let current_window = self.tiny_state.screen_windows;
        let refreshing = self.tiny_state.screens.take().is_some();
        cx.notify();
        self.off_thread(cx, read_screens, move |this, screens, cx| {
            if this.tiny_state.screen_request != request || !matches!(this.tiny_state.modal, Some(Modal::Share)) {
                return;
            }
            let (windows, pick) = initial_source(&screens, current_pick.as_deref(), current_window);
            this.tiny_state.screen_windows = windows;
            // If a prior scan lost the requested window, re-scanning must not select
            // the primary display on the user's behalf.
            this.tiny_state.screen_pick = if refreshing && current_pick.is_none() { None } else { pick };
            this.tiny_state.screens = Some(screens);
            cx.notify();
        });
    }

    /// Shares the selected source from the visible tab (or updates the active share live).
    fn tiny_share_picked(&mut self, cx: &mut Context<Self>) {
        let state = &self.tiny_state;
        let Some(picked) = selected_source(state.screens.as_deref().unwrap_or_default(),
            state.screen_pick.as_deref(), state.screen_windows).cloned() else {
            return;
        };
        let screen = Some(picked.id.clone());
        let window = picked.window;
        self.tiny_state.shared = Some(picked);
        self.close_modal(cx);
        let quality = self.tiny_state.share_quality;
        let resolution = self.tiny_state.share_resolution;
        let fps = self.tiny_state.share_fps;
        let show_cursor = Some(self.tiny_state.share_cursor);
        let network = self.snapshot.as_ref().and_then(|s| s.call.as_ref()).map(|c| c.conversation.network);
        let sound = share_sound_offered(network).then_some(self.tiny_state.share_sound && !(window && cfg!(target_os = "linux")));
        let preview = (network == Some(Network::Discord)).then(|| share_preview_flag(self.tiny_state.share_preview)).flatten();
        let mut values = prefs::values();
        values.set(GLOBAL, SHARE_QUALITY, Some(quality.as_str().to_owned()));
        values.set(GLOBAL, SHARE_RESOLUTION, Some(resolution.as_str().to_owned()));
        values.set(GLOBAL, SHARE_FPS, Some(fps.to_string()));
        prefs::set_values(values);
        crate::gui::settings::redraw(cx);
        for (key, value) in [
            (SHARE_QUALITY, quality.as_str().to_owned()),
            (SHARE_RESOLUTION, resolution.as_str().to_owned()),
            (SHARE_FPS, fps.to_string()),
        ] {
            self.call_ask(Request::Set { scope: GLOBAL.to_owned(), key: key.to_owned(), value: Some(value) }, cx);
        }
        self.call_ask(
            Request::Media(MediaRequest::ShareSend {
                on: true,
                screen,
                quality: Some(quality),
                show_cursor,
                sound,
                preview,
                resolution: Some(resolution),
                fps: Some(fps),
            }),
            cx,
        );
    }

    pub(in crate::gui) fn tiny_stop_share(&mut self, cx: &mut Context<Self>) {
        self.reset_share_picker(cx);
        self.call_ask(
            Request::Media(MediaRequest::ShareSend {
                on: false,
                screen: None,
                quality: None,
                show_cursor: None,
                sound: None,
                preview: None,
                resolution: None,
                fps: None,
            }),
            cx,
        );
    }

    /// The picker: screens or windows, a picture and a name each, Cancel and Share.
    pub(super) fn tiny_share_modal(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.tiny_state;
        let has_windows = state.screens.iter().flatten().any(|screen| screen.window);
        let windows = state.screen_windows && has_windows;
        let has_displays = state.screens.iter().flatten().any(|screen| !screen.window);
        let tabs = (has_windows && has_displays).then(|| {
            segmented()
                .child(segment("tiny-share-screens", "Screens", !windows).on_click(cx.listener(|this, _, _, cx| {
                    if this.tiny_state.screen_windows {
                        this.tiny_state.screen_windows = false;
                        let displays = this.tiny_state.screens.iter().flatten().filter(|screen| !screen.window);
                        this.tiny_state.screen_pick = displays.clone().find(|screen| screen.primary).or_else(|| displays.into_iter().next()).map(|screen| screen.id.clone());
                        cx.notify();
                    }
                })))
                .child(segment("tiny-share-windows", "Windows", windows).on_click(cx.listener(|this, _, _, cx| {
                    if !this.tiny_state.screen_windows {
                        this.tiny_state.screen_windows = true;
                        this.tiny_state.screen_pick = None;
                        cx.notify();
                    }
                })))
        });
        let body = match &state.screens {
            None => div().h(px(THUMB_H + 40.)).flex().items_center().justify_center().type_ui().text_color(theme::text_soft()).child("Looking for screens and windows…").into_any_element(),
            Some(screens) if screens.is_empty() => {
                div().mt(px(12.)).whitespace_normal().type_ui().text_color(theme::text_soft()).child("No screens or windows are available to share.").into_any_element()
            }
            Some(screens) => div()
                .id("tiny-share-list")
                .mt(px(12.))
                .max_h(px(if state.share_advanced { THUMB_H + 54. } else { 2. * (THUMB_H + 48.) + 12. }))
                .overflow_y_scroll()
                .flex()
                .flex_wrap()
                .gap(px(12.))
                .children(screens.iter().filter(|screen| screen.window == windows).map(|screen| self.tiny_share_card(screen, cx)))
                .into_any_element(),
        };
        // Resolution, frame rate, bitrate/quality, and pointer controls.
        let (draft_res, draft_fps) = (state.share_resolution, state.share_fps);
        let resolution = RESOLUTIONS.iter().find(|(r, _, _)| *r == draft_res).map_or("Source", |r| r.1);
        let summary = format!("{resolution} · {draft_fps} fps · {:.1} Mb/s", state.share_quality.bps() as f32 / 1_000_000.);
        let presets = div().mt(px(14.)).flex().flex_wrap().items_center().gap(px(8.))
            .child(segmented().children(PRESETS.iter().map(|&(label, quality, res, fps)| {
                let active = (state.share_quality, draft_res, draft_fps) == (quality, res, fps);
                segment(SharedString::from(format!("tiny-share-preset-{label}")), label, active)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_state.share_quality = quality;
                        this.tiny_state.share_resolution = res;
                        this.tiny_state.share_fps = fps;
                        cx.notify();
                    }))
            })))
            .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(summary))
            .child(button("tiny-share-advanced", ButtonKind::Ghost, if state.share_advanced { "Less" } else { "Advanced" })
                .h(px(28.)).on_click(cx.listener(|this, _, _, cx| {
                    this.tiny_state.share_advanced = !this.tiny_state.share_advanced;
                    cx.notify();
                })));
        let resolution_row = div()
            .mt(px(14.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.))
            .child(div().w(px(76.)).flex_none().type_ui().text_color(theme::text_soft()).child("Resolution"))
            .child(segmented().children(RESOLUTIONS.iter().map(|&(res, label, hint)| {
                segment(SharedString::from(format!("tiny-share-res-{label}")), label, draft_res == res)
                    .tooltip(crate::gui::components::tip(hint, None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_state.share_resolution = res;
                        cx.notify();
                    }))
            })));
        let fps_row = div()
            .mt(px(8.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.))
            .child(div().w(px(76.)).flex_none().type_ui().text_color(theme::text_soft()).child("Frame rate"))
            .child(segmented().children(FPS_CHOICES.iter().map(|&(fps, label, hint)| {
                segment(SharedString::from(format!("tiny-share-fps-{fps}")), label, draft_fps == fps)
                    .tooltip(crate::gui::components::tip(hint, None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_state.share_fps = fps;
                        cx.notify();
                    }))
            })));
        let quality_row = div()
            .mt(px(8.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.))
            .child(div().w(px(76.)).flex_none().type_ui().text_color(theme::text_soft()).child("Bitrate"))
            .child(segmented().children(QUALITIES.iter().map(|&(quality, label, hint)| {
                segment(SharedString::from(format!("tiny-share-quality-{label}")), label, state.share_quality == quality)
                    .tooltip(crate::gui::components::tip(hint, None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_state.share_quality = quality;
                        cx.notify();
                    }))
            })));
        // Whether viewers see my pointer, so they can follow what I point at. Shown unless they
        // are told otherwise; a platform that cannot draw it just keeps drawing none.
        let pointer = div()
            .mt(px(8.))
            .flex()
            .items_center()
            .gap(px(10.))
            .child(div().w(px(76.)).flex_none().type_ui().text_color(theme::text_soft()).child("Pointer"))
            .child(segmented()
                .child(segment("tiny-share-pointer-shown", "Shown", state.share_cursor).on_click(cx.listener(|this, _, _, cx| {
                    this.tiny_state.share_cursor = true;
                    cx.notify();
                })))
                .child(segment("tiny-share-pointer-hidden", "Hidden", !state.share_cursor).on_click(cx.listener(|this, _, _, cx| {
                    this.tiny_state.share_cursor = false;
                    cx.notify();
                }))));
        // The screen's own sound. Hidden where there is no loopback. The call is left out of it.
        let network = self.snapshot.as_ref().and_then(|s| s.call.as_ref()).map(|c| c.conversation.network);
        let sound = share_sound_offered(network).then(|| {
            if windows && cfg!(target_os = "linux") {
                return div().mt(px(10.)).type_ui().text_color(theme::text_soft()).child("Window sharing is silent on Linux.");
            }
            let (label, hint) = if windows {
                ("Share app sound", "Includes other windows from the same app.")
            } else {
                ("Share system sound", "Includes audio from other apps, even if you choose a window in the system picker.")
            };
            div()
                .mt(px(10.))
                .flex()
                .items_center()
                .gap(px(10.))
                .child(div().type_ui().text_color(theme::text_soft()).child(label))
                .child(segmented()
                    .child(segment("tiny-share-sound-on", "On", state.share_sound).tooltip(crate::gui::components::tip(hint, None)).on_click(cx.listener(|this, _, _, cx| {
                        this.tiny_state.share_sound = true;
                        cx.notify();
                    })))
                    .child(segment("tiny-share-sound-off", "Off", !state.share_sound).on_click(cx.listener(|this, _, _, cx| {
                        this.tiny_state.share_sound = false;
                        cx.notify();
                    }))))
        });
        // A small picture of the share, posted to Discord outside the encrypted stream.
        let preview = (share_preview_offered() && network == Some(Network::Discord)).then(|| {
            div()
                .mt(px(10.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().type_ui().text_color(theme::text_soft()).child("Preview"))
                    .child(segmented()
                        .child(segment("tiny-share-preview-on", "On", state.share_preview).on_click(cx.listener(|this, _, _, cx| {
                            this.tiny_state.share_preview = true;
                            cx.notify();
                        })))
                        .child(segment("tiny-share-preview-off", "Off", !state.share_preview).on_click(cx.listener(|this, _, _, cx| {
                            this.tiny_state.share_preview = false;
                            cx.notify();
                        })))))
                .child(div().whitespace_normal().type_small().text_color(theme::text_faint()).child("A small picture of this share, sent to Discord outside the encrypted stream."))
        });
        let updating = self.sharing_now();
        let selected = selected_source(state.screens.as_deref().unwrap_or_default(), state.screen_pick.as_deref(), windows);
        let verb = if updating { "Apply changes" } else if windows { "Share window" } else { "Share screen" };
        let ready = selected.is_some();
        let notice = match selected {
            Some(source) if source.window => format!("Only this window will be visible · {}", source.name),
            Some(source) => format!("Everything on {} will be visible, including notifications.", source.name),
            None if windows => "Choose a window to share.".into(),
            None => "Choose a display to share.".into(),
        };
        let go = if ready && !self.tiny_state.busy {
            button("tiny-share-go", ButtonKind::Primary, verb).h(px(32.)).on_click(cx.listener(|this, _, _, cx| this.tiny_share_picked(cx))).into_any_element()
        } else {
            button_disabled(verb).h(px(32.)).into_any_element()
        };
        modal(if updating { "Screen share settings" } else { "Share your screen" })
            // Three cards a row, with room for the list's scroll bar.
            .w(px(3. * (THUMB_W + 16.) + 2. * 12. + 40. + 16.))
            .child(div().mt(px(6.)).whitespace_normal().type_ui().text_color(theme::text_soft())
                .child(if updating { "Your current share stays live until you apply changes." }
                    else { "Choose a window for privacy, or a whole screen to switch between apps." }))
            .when(state.screens.is_some(), |panel| panel.child(
                div().mt(px(12.)).flex().flex_wrap().items_center().justify_between().gap(px(6.))
                    .children(tabs)
                    .child(button("tiny-share-refresh", ButtonKind::Ghost, "Refresh")
                        .h(px(28.)).on_click(cx.listener(|this, _, _, cx| this.refresh_share_sources(cx)))),
            ))
            .child(body)
            .when(state.screens.as_ref().is_some_and(|s| !s.is_empty()), |picker| {
                picker.child(div().mt(px(10.)).min_w_0().flex().items_center().gap(px(6.))
                    .child(glyph(if windows { "icons/square.svg" } else { "icons/monitor-up.svg" }, 14., theme::text_soft()))
                    .child(div().min_w_0().whitespace_normal().type_small().text_color(theme::text_soft()).child(notice)))
            })
            .child(presets)
            .when(state.share_advanced, |picker| picker.child(resolution_row).child(fps_row).child(quality_row))
            .child(pointer)
            .children(sound)
            .children(preview)
            .child(
                div()
                    .mt(px(20.))
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(button("tiny-share-cancel", ButtonKind::Secondary, "Cancel").h(px(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))))
                    .child(go),
            )
    }

    fn tiny_share_card(&self, screen: &ScreenSource, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let picked = self.tiny_state.screen_pick.as_deref() == Some(screen.id.as_str());
        let id = screen.id.clone();
        let picture = if screen.thumbnail.is_empty() {
            glyph(if screen.window { "icons/square.svg" } else { "icons/monitor-up.svg" }, 28., theme::text_faint()).into_any_element()
        } else {
            img(std::path::PathBuf::from(&screen.thumbnail)).size_full().object_fit(ObjectFit::Contain).into_any_element()
        };
        div()
            .id(SharedString::from(format!("tiny-share-{}", screen.id)))
            .role(gpui::Role::Button)
            .aria_label(format!("{}{}", screen.name, if picked { ", selected" } else { "" }))
            .tooltip(crate::gui::components::tip(screen.name.clone(), None))
            .w(px(THUMB_W + 16.))
            .p(px(6.))
            .rounded(px(10.))
            .border_2()
            .border_color(if picked { theme::accent() } else { theme::hairline() })
            .when(picked, |card| card.bg(theme::accent_wash()))
            .flex()
            .flex_col()
            .gap(px(6.))
            .cursor_pointer()
            .tab_index(0)
            .hover(|style| style.bg(theme::hover()))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                this.tiny_state.screen_pick = Some(id.clone());
                // A double click shares at once.
                if event.click_count() > 1 {
                    this.tiny_share_picked(cx);
                }
                cx.notify();
            }))
            .child(div().w(px(THUMB_W)).h(px(THUMB_H)).rounded(px(6.)).bg(gpui::rgb(0x000000)).overflow_hidden().flex().items_center().justify_center().child(picture))
            .child(div().min_w_0().truncate().type_small().text_color(if picked { theme::text() } else { theme::text_soft() }).child(screen.name.clone()))
    }
}

/// `mediad --screens`, with its pictures in the support folder.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_requires_a_supported_network_and_desktop_capture() {
        assert!(!share_sound_offered(Some(Network::Tiny)));
        assert!(!share_sound_offered(None));
        let desktop = cfg!(any(windows, target_os = "macos", target_os = "linux"));
        assert_eq!(share_sound_offered(Some(Network::Discord)), desktop);
        assert_eq!(share_sound_offered(Some(Network::Telegram)), desktop);
    }

    #[test]
    fn a_missing_window_never_falls_back_to_the_desktop() {
        let screen = ScreenSource { id: "display:1".into(), primary: true, ..Default::default() };
        let window = ScreenSource { id: "window:7".into(), window: true, ..Default::default() };
        let all = [screen, window];
        assert_eq!(initial_source(&all, None, false), (false, Some("display:1".into())));
        assert_eq!(initial_source(&all, Some("window:7"), true), (true, Some("window:7".into())));
        assert_eq!(initial_source(&all, Some("window:3"), true), (true, None));
        assert_eq!(initial_source(&all[..1], Some("window:7"), true), (false, None));
        assert_eq!(initial_source(&all[..1], None, true), (false, None));
        assert_eq!(initial_source(&all[1..], None, false), (true, None));
        assert!(selected_source(&all, Some("display:1"), true).is_none());
    }

    #[test]
    fn share_preview_is_sent_only_where_the_picker_is_shown() {
        let offered = !crate::gui::phone::HANDHELD;
        assert_eq!(share_preview_offered(), offered);
        if offered {
            assert_eq!(share_preview_flag(true), Some(true));
            assert_eq!(share_preview_flag(false), Some(false));
        } else {
            assert_eq!(share_preview_flag(true), None);
        }
    }
}

fn read_screens() -> Vec<ScreenSource> {
    let folder = protocol::support_dir().join("screens");
    let stdout = protocol::media_host::output(protocol::launch::no_console(&mut std::process::Command::new(crate::gui::settings::mediad_path())).arg("--screens").arg(&folder).env("TINYCLIENT_SHARE_PICKER_PID", std::process::id().to_string()).stderr(std::process::Stdio::null())).unwrap_or_default();
    serde_json::from_slice::<Vec<ScreenSource>>(&stdout).unwrap_or_default().into_iter().take(SCREENS_LIMIT).collect()
}
