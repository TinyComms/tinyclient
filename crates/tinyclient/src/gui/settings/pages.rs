//! What each section draws (`docs/design/09-settings.md` §4), the search results (§7), the
//! modals and the device menus. Every row is built by `control_row` from its id, so a search
//! result is the same live row its section shows.

use super::accounts::network_name;
use super::controls::{self, caption, card, group_label, reset_button, reset_slot, row, rule, slider_track, slider_value, switch, wide_row};
use super::rows::{self, Row};
use super::{modal_panel, Confirm, Picker, Section, SettingsWindow};
use crate::gui::anim::{self, Autoplay};
use crate::gui::app::prefs::{self, Choices};
use crate::gui::components::{button, glyph, keycap, menu, menu_item, menu_item_check, menu_separator, network_icon, placed, segment, segmented, ButtonKind, Layer, Place};
use crate::gui::layout::NETWORK_ORDER;
use crate::gui::phone::{self, tokens::PhoneType};
use crate::gui::theme::{self, Type};
use gpui::{canvas, div, img, prelude::*, px, AnyElement, ClipboardItem, Context, Div, MouseButton, ObjectFit, SharedString, Window};
use crate::gui::hotkeys::{self, Action, Reach};
use protocol::settings::{
    self as keys, account_scope, DeviceChoice, Values, AUTO_GAIN, AUTO_WATCH_SHARE, CACHE_MB, CAMERA, CAMERA_BLUR, CAMERA_MIRROR, CAMERA_QUALITY, CAMERA_QUALITY_CHOICES,
    CACHE_MB_CHOICES, CUE_CONNECTION, CUE_JOINS, CUE_MINE, CUE_VOLUME, ECHO_CANCELLATION, GLOBAL, INPUT, INPUT_VOLUME, JOIN_MUTED, KEEP_DAYS,
    KEEP_DAYS_CHOICES, KEEP_RUNNING, NOISE_CHOICES, NOISE_SUPPRESSION, OUTPUT, PTT_RELEASE_CHOICES, PTT_RELEASE_MS, PUSH_TO_TALK, PRESENCE_ACTIVITY, QUALITY_CHOICES,
    RECEIPTS, REQUIRE_CALL_E2EE, SENSITIVITY, SHARE_FPS, SHARE_FPS_CHOICES, SHARE_QUALITY, SHARE_QUALITY_CHOICES, SHARE_RESOLUTION, SHARE_RESOLUTION_CHOICES, SIGNAL_ALWAYS_RELAY, SOUNDS, SOUNDBOARD_VOLUME,
    STREAMER_DETECT_OBS, STREAMER_HIDE_WINDOW, STREAMER_MODE, STREAMER_MODE_CHOICES, MATTERMOST_NAMES, MATTERMOST_NAMES_CHOICES, TRANSLATE_TO, TRANSLATE_TO_CHOICES, TYPING, VIDEO_QUALITY, VIDEO_QUALITY_CHOICES, VOICE_QUALITY, VOICE_VOLUME,
};
use protocol::{AccountStatus, Link, Network, Request, Response};
use std::rc::Rc;

/// Labels for [`TRANSLATE_TO_CHOICES`], in the same order. `"auto"` is the system language.
const TRANSLATE_LABELS: [&str; 13] = [
    "System default", "English", "Spanish", "French", "German", "Italian", "Portuguese", "Russian", "Japanese", "Korean", "Chinese", "Arabic", "Hindi",
];

/// Choice sets whose pills do not fit beside their label. Short pairs stay pills.
pub(in crate::gui) fn menu_choice(id: &str) -> bool {
    matches!(id, "S2" | "S3" | "S4" | "N2" | "N4" | "NL" | "N6" | "NR" | "M5" | "M8" | "LK" | "P4" | "PS1" | "D2" | "V8" | "V11" | "V21" | "V23" | "V29" | "V30" | "V31" | "V32")
}

/// `--settings-choice` names one of these.
pub(in crate::gui) fn choice_id(name: &str) -> Option<&'static str> {
    Some(match name {
        "S2" => "S2",
        "S3" => "S3",
        "S4" => "S4",
        "N2" => "N2",
        "N4" => "N4",
        "NL" => "NL",
        "N6" => "N6",
        "N7" => "N7",
        "NR" => "NR",
        "M5" => "M5",
        "M8" => "M8",
        "LK" => "LK",
        "P4" => "P4",
        "PS1" => "PS1",
        "D2" => "D2",
        "V8" => "V8",
        "V11" => "V11",
        "V21" => "V21",
        "V23" => "V23",
        "V29" => "V29",
        "V30" => "V30",
        "V31" => "V31",
        "V32" => "V32",
        _ => return None,
    })
}

/// A stable number for a row id, so a menu's element id can be `(&str, usize)`.
fn choice_slot(id: &str) -> usize {
    match id {
        "S2" => 2,
        "S3" => 3,
        "S4" => 4,
        "N2" => 12,
        "N4" => 14,
        "NL" => 21,
        "N6" => 16,
        "N7" => 17,
        "NR" => 59,
        "M5" => 25,
        "M8" => 52,
        "LK" => 58,
        "P4" => 34,
        "PS1" => 51,
        "D2" => 42,
        "V8" => 48,
        "V11" => 49,
        "V21" => 50,
        "V23" => 53,
        "V32" => 54,
        "V29" => 55,
        "V30" => 56,
        "V31" => 57,
        _ => 0,
    }
}

/// The words a menu shows, which one is current, and which is the default: the word stored
/// with its label, so a sound's name ("Rain on the roof") and its word (`custom:ab12…`) can
/// differ.
fn choice_list(id: &str) -> Option<(Vec<(String, String)>, usize, usize)> {
    if let Some(sounds) = sound_choice_list(id) {
        return Some(sounds);
    }
    if let Some((key, words, labels)) = super::notify::choices(id) {
        let values = prefs::values();
        let defaults = Values::default();
        let current_word = values.word(GLOBAL, key).to_owned();
        let default_word = defaults.word(GLOBAL, key).to_owned();
        let current = words.iter().position(|word| *word == current_word.as_str()).unwrap_or(0);
        let default = words.iter().position(|word| *word == default_word.as_str()).unwrap_or(0);
        return Some((words.iter().zip(labels).map(|(word, label)| ((*word).to_owned(), (*label).to_owned())).collect(), current, default));
    }
    let values = prefs::values();
    let pairs = |labels: &[&str]| labels.iter().map(|label| ((*label).to_owned(), (*label).to_owned())).collect::<Vec<_>>();
    Some(match id {
        "M5" => (pairs(&["Automatically", "On hover", "Never"]), anim::autoplay() as usize, 0),
        "LK" => {
            let at = match crate::gui::lock::policy().away {
                crate::gui::lock::Away::Off => 0,
                crate::gui::lock::Away::Minute => 1,
                crate::gui::lock::Away::Five => 2,
                crate::gui::lock::Away::Hour => 3,
            };
            (pairs(&["Off", "After 1 minute", "After 5 minutes", "After 1 hour"]), at, 0)
        }
        "P4" => {
            let days = values.number(KEEP_DAYS);
            let at = KEEP_DAYS_CHOICES.iter().position(|d| *d == days).unwrap_or(2);
            (pairs(&["7 days", "30 days", "90 days"]), at, 2)
        }
        "PS1" => {
            let at = STREAMER_MODE_CHOICES
                .iter()
                .position(|w| *w == values.word(GLOBAL, STREAMER_MODE))
                .unwrap_or(2);
            (
                STREAMER_MODE_CHOICES
                    .iter()
                    .zip(["Off", "On", "While sharing"])
                    .map(|(w, l)| ((*w).to_owned(), (*l).to_owned()))
                    .collect(),
                at,
                2,
            )
        }
        "D2" => {
            let cap = values.number(CACHE_MB);
            let at = CACHE_MB_CHOICES.iter().position(|mb| *mb == cap).unwrap_or(1);
            (pairs(&["250 MB", "500 MB", "1 GB", "2 GB"]), at, 1)
        }
        "V8" => (pairs(&["Voice activation", "Push to talk"]), usize::from(values.on(PUSH_TO_TALK)), 0),
        "V11" => {
            let at = NOISE_CHOICES.iter().position(|w| *w == values.word(GLOBAL, NOISE_SUPPRESSION)).unwrap_or(3);
            (NOISE_CHOICES.iter().zip(["Off", "Standard", "High", "Enhanced"]).map(|(w, l)| ((*w).to_owned(), (*l).to_owned())).collect(), at, 3)
        }
        "V21" => {
            let at = QUALITY_CHOICES.iter().position(|w| *w == values.word(GLOBAL, VOICE_QUALITY)).unwrap_or(1);
            (QUALITY_CHOICES.iter().zip(["Data saver", "Standard", "High"]).map(|(w, l)| ((*w).to_owned(), (*l).to_owned())).collect(), at, 1)
        }
        "V23" => {
            let at = CAMERA_QUALITY_CHOICES.iter().position(|w| *w == values.word(GLOBAL, CAMERA_QUALITY)).unwrap_or(0);
            (CAMERA_QUALITY_CHOICES.iter().zip(["Auto", "HD (720p)", "Standard (360p)", "Data saver"]).map(|(w, l)| ((*w).to_owned(), (*l).to_owned())).collect(), at, 0)
        }
        "V32" => {
            let at = SHARE_RESOLUTION_CHOICES.iter().position(|w| *w == values.word(GLOBAL, SHARE_RESOLUTION)).unwrap_or(2);
            (SHARE_RESOLUTION_CHOICES.iter().zip(["720p", "1080p", "1440p", "Source"]).map(|(w, l)| ((*w).to_owned(), (*l).to_owned())).collect(), at, 2)
        }
        "V29" => {
            let fps = values.share_fps();
            let at = SHARE_FPS_CHOICES.iter().position(|f| *f == fps).unwrap_or(2);
            (SHARE_FPS_CHOICES.iter().zip(["15 fps", "30 fps", "60 fps"]).map(|(f, l)| (f.to_string(), (*l).to_owned())).collect(), at, 2)
        }
        "V30" => {
            let at = SHARE_QUALITY_CHOICES.iter().position(|w| *w == values.word(GLOBAL, SHARE_QUALITY)).unwrap_or(0);
            (SHARE_QUALITY_CHOICES.iter().zip(["Best (8 Mb/s)", "Balanced (4 Mb/s)", "Low (1.5 Mb/s)"]).map(|(w, l)| ((*w).to_owned(), (*l).to_owned())).collect(), at, 0)
        }
        "V31" => {
            let at = VIDEO_QUALITY_CHOICES.iter().position(|w| *w == values.video_quality()).unwrap_or(0);
            (VIDEO_QUALITY_CHOICES.iter().zip(["High", "Low", "Off"]).map(|(w, l)| ((*w).to_owned(), (*l).to_owned())).collect(), at, 0)
        }
        "M8" => {
            let at = TRANSLATE_TO_CHOICES.iter().position(|w| *w == values.word(GLOBAL, TRANSLATE_TO)).unwrap_or(0);
            (TRANSLATE_TO_CHOICES.iter().zip(TRANSLATE_LABELS).map(|(w, l)| ((*w).to_owned(), (*l).to_owned())).collect(), at, 0)
        }
        "N7" => (pairs(&["1 hour", "Until tomorrow", "Until I resume"]), 0, 0),
        _ => return None,
    })
}

/// S2, S3 and S4: the bundled sounds, then the files the user added, then None. A chosen file
/// that was removed stays on the list as "Missing sound" rather than the row quietly changing.
pub(super) fn sound_choice_list(id: &str) -> Option<(Vec<(String, String)>, usize, usize)> {
    let values = prefs::values();
    if !matches!(id, "S2" | "S3" | "S4") {
        return None;
    }
    let (key, words, labels) = super::notify::choices(id)?;
    let mut choices: Vec<(String, String)> = words.iter().zip(labels).map(|(word, label)| ((*word).to_owned(), (*label).to_owned())).collect();
    let customs = values.custom_sounds();
    if !customs.is_empty() {
        // Your own sounds sit above None, where people look for them.
        let none = choices.pop();
        choices.extend(customs.into_iter().map(|sound| (sound.word(), sound.name)));
        choices.extend(none);
    }
    let current_word = values.word(GLOBAL, key).to_owned();
    let defaults = Values::default();
    let default_word = defaults.word(GLOBAL, key).to_owned();
    let mut current = choices.iter().position(|(word, _)| word == &current_word);
    let default = choices.iter().position(|(word, _)| word == &default_word).unwrap_or(0);
    if current.is_none() {
        choices.push((current_word.to_owned(), "Missing sound".to_owned()));
        current = Some(choices.len() - 1);
    }
    Some((choices, current.unwrap_or(0), default))
}

/// How a slider reads, stores and labels its value.
pub struct Slider {
    pub range: (u32, u32),
    pub default: u32,
    pub read: fn() -> u32,
    pub stops: Option<u32>,
    pub width: f32,
    pub words: fn(u32) -> String,
}

pub fn slider(id: &str) -> Slider {
    let percent = |value: u32| format!("{value} %");
    match id {
        // Text size: five stops, −1 to +3, stored as 0 to 4. Narrower than the other tracks
        // so the two A glyphs and the point size stay inside the column.
        "A2" => Slider { range: (0, 4), default: 1, read: || (theme::text_step() + 1) as u32, stops: Some(5), width: controls::TRACK - 32., words: |v| format!("{} pt", 13 + v) },
        "SV" => Slider { range: (0, 100), default: 70, read: || prefs::values().number(keys::ALERT_VOLUME), stops: None, width: controls::TRACK, words: percent },
        // Narrower than the others: its row also carries the test sound's button.
        "S10" => Slider { range: (0, 100), default: 50, read: || prefs::values().number(CUE_VOLUME), stops: None, width: 160., words: percent },
        "V5" => Slider { range: (0, 100), default: 100, read: || prefs::values().number(VOICE_VOLUME), stops: None, width: controls::TRACK, words: percent },
        "V28" => Slider { range: (0, 100), default: 100, read: || prefs::values().number(SOUNDBOARD_VOLUME), stops: None, width: controls::TRACK, words: percent },
        "V20" => Slider { range: (0, 100), default: 100, read: || prefs::values().number(INPUT_VOLUME), stops: None, width: controls::TRACK, words: percent },
        // Release delay: one stop for each of the six choices.
        "V14" => Slider { range: (0, 5), default: 2, read: release_stop, stops: Some(6), width: controls::TRACK, words: release_words },
        _ => Slider { range: (0, 100), default: 25, read: || prefs::values().number(SENSITIVITY), stops: None, width: controls::METER, words: |v| v.to_string() },
    }
}

pub fn store_slider(window: &mut SettingsWindow, id: &'static str, value: u32, cx: &mut Context<SettingsWindow>) {
    let key = match id {
        "A2" => return window.set_text_step(value as i32 - 1, cx),
        "S10" => CUE_VOLUME,
        "SV" => keys::ALERT_VOLUME,
        "V5" => VOICE_VOLUME,
        "V28" => SOUNDBOARD_VOLUME,
        "V20" => INPUT_VOLUME,
        "V14" => {
            let ms = PTT_RELEASE_CHOICES[(value as usize).min(PTT_RELEASE_CHOICES.len() - 1)];
            let stored = (ms != Values::default_number(PTT_RELEASE_MS)).then(|| ms.to_string());
            return window.set(id, GLOBAL.into(), PTT_RELEASE_MS, stored, cx);
        }
        _ => SENSITIVITY,
    };
    // Only what differs from the default is stored.
    let stored = (value != Values::default_number(key)).then(|| value.to_string());
    window.set(id, GLOBAL.into(), key, stored, cx);
}

/// V14's stop for the release delay stored.
fn release_stop() -> u32 {
    let ms = prefs::values().number(PTT_RELEASE_MS);
    PTT_RELEASE_CHOICES.iter().position(|choice| *choice == ms).unwrap_or(2) as u32
}

fn release_words(stop: u32) -> String {
    match PTT_RELEASE_CHOICES.get(stop as usize) {
        Some(1000) => "1 s".to_owned(),
        Some(ms) => format!("{ms} ms"),
        None => String::new(),
    }
}

/// The key action a key row records.
pub fn key_action(id: &str) -> Option<Action> {
    Some(match id {
        "V13" => Action::Talk,
        "V15" => Action::Priority,
        "V16" => Action::Mute,
        "V17" => Action::Deafen,
        _ => return None,
    })
}

/// What the Keys group says the keys can reach on this system.
fn keys_caption() -> &'static str {
    match hotkeys::reach() {
        Reach::Everywhere => "These keys work in any app, even with tinyclient in the background.",
        #[cfg(target_os = "linux")]
        Reach::Portal => "Shortcuts approved by the desktop work in any app. The active keys appear below.",
        Reach::Permission => "To work in other apps, these keys need Input Monitoring in System Settings › Privacy & Security.",
        Reach::Window if hotkeys::wayland_session() => "Approve shortcuts in the desktop portal to use them in other apps. Without approval or portal support, mute and deafen work only in tinyclient.",
        Reach::Window => "Mute and deafen work only while tinyclient is in front. Push to talk needs system shortcut support.",
    }
}

/// The length of the test sound (`Cue::Test`), for its button's playing state.
const TEST_CUE: std::time::Duration = std::time::Duration::from_millis(180);

/// What the line under a row says when what it asked did not happen.
fn failure_words(row: &str, reachable: bool) -> &'static str {
    match (row, reachable) {
        ("S12", false) => "Couldn't play: tinyclient's background service is not answering.",
        ("S12", true) => "Couldn't play the test sound. Try again.",
        ("V3", _) => "Couldn't start the test. Try again.",
        ("D1", _) => "Couldn't export. Try again.",
        ("D3", _) => "Couldn't clear. Try again.",
        ("B3", _) => "Couldn't reset every setting. Try again.",
        ("G1", _) => "Couldn't change the sign-in entry. Try again.",
        _ => "Couldn't save. Try again.",
    }
}

pub(super) fn label_of(id: &str) -> &'static str {
    // The one label that names the machine names the phone on a phone.
    if id == "P4" {
        return crate::host::keep_messages();
    }
    rows::find(id).map_or("", |row| row.label)
}

/// Whether `choice` names this camera: by the system's id first, then by name.
fn camera_is(choice: &DeviceChoice, camera: &protocol::CameraSource) -> bool {
    match choice {
        DeviceChoice::Device { name, id } => id.as_deref().is_some_and(|id| id == camera.id) || name == &camera.name,
        _ => false,
    }
}

/// The camera `choice` means now: the one it names, else the first listed.
fn camera_means<'a>(choice: &DeviceChoice, listed: &'a [protocol::CameraSource]) -> Option<&'a protocol::CameraSource> {
    match choice {
        DeviceChoice::Device { .. } => listed.iter().find(|camera| camera_is(choice, camera)),
        _ => listed.first(),
    }
}

/// The accounts that have rows of their own, in the rail's order.
fn accounts(window: &SettingsWindow, cx: &gpui::App) -> Vec<AccountStatus> {
    let Some(shell) = window.shell.upgrade() else {
        return Vec::new();
    };
    let held = shell.read(cx).snapshot.as_ref().map(|s| s.accounts.clone()).unwrap_or_default();
    let mut accounts: Vec<AccountStatus> = held.into_iter().filter(|a| a.link != Link::SignedOut).collect();
    accounts.sort_by_key(|a| NETWORK_ORDER.iter().position(|n| *n == a.key.network));
    accounts
}

fn megabytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024. * 1024.);
    if mb >= 1024. {
        format!("{:.1} GB", mb / 1024.)
    } else if mb >= 10. {
        format!("{mb:.0} MB")
    } else {
        format!("{mb:.1} MB")
    }
}

/// D1's numbers, messages, files and the total, all at the total's precision, with the total
/// the sum of the two parts as shown: the legend adds up to the heading. A part too small to
/// show at that precision says so rather than reading as nothing.
pub fn usage_words(messages: u64, files: u64) -> (String, String, String) {
    let mb = |bytes: u64| bytes as f64 / (1024. * 1024.);
    let total = mb(messages + files);
    let (unit, per, decimals) = if total >= 1024. { ("GB", 1024., 1) } else if total >= 10. { ("MB", 1., 0) } else { ("MB", 1., 1) };
    let step = 10f64.powi(-decimals);
    let round = |bytes: u64| (mb(bytes) / per / step).round() * step;
    let show = |value: f64| format!("{value:.prec$} {unit}", prec = decimals as usize);
    let part = |bytes: u64| if bytes > 0 && round(bytes) == 0. { format!("under {}", show(step)) } else { show(round(bytes)) };
    (part(messages), part(files), show(round(messages) + round(files)))
}

/// Rows a phone does not draw: Send with (its keyboard's own key sends) and Density (its rows
/// keep a thumb's height).
const PHONE_LESS: [&str; 2] = ["M1", "A3"];

/// The P4 modal's sentence.
pub fn retention_words(prunable: Option<(u64, u64)>) -> String {
    let rest = crate::host::removed_from_here();
    match prunable {
        Some((0, _)) => crate::host::retention_none_yet(),
        Some((messages, bytes)) => {
            let count = messages.to_string();
            // Thousands get a comma, as everywhere else in the app.
            let mut grouped = String::new();
            for (ix, digit) in count.chars().enumerate() {
                if ix > 0 && (count.len() - ix).is_multiple_of(3) {
                    grouped.push(',');
                }
                grouped.push(digit);
            }
            let noun = if messages == 1 { "message" } else { "messages" };
            let verb = if messages == 1 { "is removed" } else { "are removed" };
            let rest = rest.replacen("are removed", verb, 1);
            let rest = if messages == 1 { rest.replacen("They stay", "It stays", 1) } else { rest };
            // A size under a tenth of a megabyte says nothing worth reading.
            if bytes < 100 * 1024 {
                format!("{grouped} {noun} {rest}")
            } else {
                format!("{grouped} {noun}, about {}, {rest}", megabytes(bytes))
            }
        }
        None => format!("Older messages {rest}"),
    }
}

impl SettingsWindow {
    pub(super) fn page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let column = controls::column().flex().flex_col();
        let groups: Vec<Div> = match self.section {
            Section::Accounts => return column.child(self.accounts(window, cx)),
            Section::General => {
                let mut groups = Vec::new();
                groups.push(self.group(&["G1"], None, window, cx).child(caption(self.login_caption())));
                if cfg!(target_os = "macos") {
                    groups.push(self.group(&["G2"], None, window, cx).child(caption(self.keep_running_caption())));
                }
                // The tray, on the systems with an icon (Windows so far): closing the window
                // can hide it there, and the icon is the way back in.
                if cfg!(windows) {
                    groups.push(self.group(&["G3"], None, window, cx).child(caption(self.tray_caption())));
                }
                groups.push(self.group(&["G4"], None, window, cx).child(caption(self.updates_caption())));
                let proxy_rows: &[&str] = if prefs::values().word(GLOBAL, keys::PROXY_MODE) == "custom" {
                    &["GN1", "GN2"]
                } else {
                    &["GN1"]
                };
                groups.push(self.group(proxy_rows, Some("Network"), window, cx).child(caption(
                    "Applies to network requests and gateways. Voice calls use UDP, which does not cross an HTTP proxy (Tiny falls back to ICE-TCP; Discord voice has no TCP mode). Sign-in windows follow the system proxy.",
                )));
                groups
            }
            Section::Notifications => self.notifications_page(window, cx),
            Section::Sounds => {
                let mut groups = vec![self.group(&["S1"], None, window, cx)
                    .when(!phone::active(), |group| group.child(caption("Choose call sounds and their volume in Voice.")))];
                groups.extend(self.sound_groups(window, cx));
                groups
            }
            Section::Appearance => vec![
                self.group(&["A1", "AT", "AC"], None, window, cx),
                // A phone's rows keep a thumb's height whatever the density: it has no Density.
                self.group(if phone::active() { &["A2", "A4", "A5"] } else { &["A2", "A3", "A4", "A5"] }, None, window, cx)
                    // The caption is about keyboard shortcuts, which a phone has none of.
                    .when(!phone::active(), |group| group.child(caption(crate::host::APPEARANCE_CAPTION))),
            ],
            // A phone has no Return key to choose: its keyboard's own key sends.
            Section::Messages => {
                let mut writing = if phone::active() { vec!["M3", "M4", "M6", "RN"] } else { vec!["M1", "M3", "M4", "M6", "RN"] };
                // Only for someone with a Mattermost server: it names people, and no other network lets you choose.
                let mattermost = self.shell.upgrade().is_some_and(|shell| shell.read(cx).snapshot.as_ref().is_some_and(|snapshot| snapshot.accounts.iter().any(|account| account.key.network == Network::Mattermost)));
                if mattermost {
                    writing.push("M10");
                }
                vec![
                    self.group(&["M2", "M8"], Some("Reading"), window, cx),
                    self.group(&writing, Some("Writing"), window, cx),
                    self.group(&["M5", "M7", "M11"], Some("Media and links"), window, cx),
                ]
            }
            Section::Privacy => {
                let lock_rows: &[&str] = if cfg!(target_os = "linux") { &["LK", "LS", "LP"] } else { &["LK", "LS"] };
                let mut groups = vec![self.group(lock_rows, Some("Lock"), window, cx).child(caption(crate::gui::lock::CAPTION))];
                groups.extend(self.per_account(window, cx));
                groups.push(self.group(&["P3", "P3T"], None, window, cx));
                let trusted = prefs::trusted_links();
                let link_rows: &[&str] = if trusted.is_empty() { &["PL", "PS"] } else { &["PL", "PS", "PF"] };
                groups.push(self.group(link_rows, Some("Links"), window, cx).child(caption(
                    "Before a link opens, you see the site it really goes to. Tracking parameters are the bits (utm_source, fbclid) that only tell the site where you clicked from.",
                )));
                groups.push(
                    self.group(&["P4"], None, window, cx)
                        .child(caption("Older messages are deleted here, never on the networks. Each conversation also keeps at most its newest 2,000. Signal messages are kept until you clear them: Signal does not send them again.")),
                );
                groups.push(
                    self.group(&["PE", "P7"], Some("Calls"), window, cx).child(caption(
                        "When a server turns a call's encryption off, the call stops until you choose to carry on unencrypted. Always relay Signal calls routes Signal call media through TURN servers to hide your IP address (calls with non-contacts are always relayed).",
                    )),
                );
                groups.push(
                    self.group(&["PS1", "PS2", "PS3"], Some("Streamer mode"), window, cx).child(caption(
                        "While it is on, notification banners and their sounds stay quiet, phone numbers and emails stay hidden, and invite links and sign-in codes in messages stay hidden until you reveal them. Unread counts stay.",
                    )),
                );
                groups
            }
            Section::Audio => vec![
                self.group(&["V1"], Some("Microphone"), window, cx).child(caption("How your microphone opens, its level and its processing are in Voice.")),
                self.group(&["V2", "V5", "V28"], Some("Speaker"), window, cx)
                    .child(caption("Picking a device in a call's menu changes that call only. These are the defaults.")),
                self.group(&["V22", "V23", "V24", "V25"], Some("Camera"), window, cx).child(self.camera_preview(cx)),
                self.group(&["V4", "V26"], Some("Joining"), window, cx),
                self.group(&["V27", "V32", "V29", "V30", "V31"], Some("Screen sharing"), window, cx)
                    .child(caption("Defaults for new screen shares and incoming video. You can also adjust resolution, frame rate, and bitrate live from the Share picker.")),
            ],
            Section::Voice => {
                let values = prefs::values();
                let push = values.on(PUSH_TO_TALK);
                let mut input = vec!["V8", "V3", "V20"];
                let mode = if push {
                    input.push("V14");
                    if values.hotkey(keys::PTT_KEY).is_none() {
                        "Pick a push-to-talk key below: until then your microphone never opens."
                    } else {
                        "Your microphone opens while the key is held. A room that requires push to talk uses it, whatever you pick here."
                    }
                } else {
                    "A room that requires push to talk uses it, whatever you pick here."
                };
                input.push("V19");
                vec![
                    self.group(&input, Some("Microphone"), window, cx).child(caption(mode)),
                    self.group(&["V21", "V18"], Some("Quality and monitoring"), window, cx),
                    self.group(&["V13", "V15", "V16", "V17"], Some("Keys"), window, cx).child(caption(keys_caption())),
                    self.group(&["V10", "V11", "V12"], Some("Processing"), window, cx)
                        .child(caption("Echo cancellation takes out what your speakers play. Noise, on Enhanced, turns down other voices and cries as well as fans. Standard and High are lighter filters and leave other voices in.")),
                    self.group(&["S7", "S8", "S9", "S10"], Some("Call sounds"), window, cx)
                        .child(caption("Call sounds play on your call speaker, quieter than voices. Voice volume is in Audio & video.")),
                ]
            }
            Section::Storage => vec![self.group(&["D1", "D2", "D3"], None, window, cx).child(caption("Sign-ins, drafts and settings are not part of this."))],
            Section::Shortcuts => return column.child(self.shortcuts("", cx)),
            Section::About => return column.child(self.about(window, cx)),
        };
        let banner = self.banner(cx);
        column.children(banner).children(groups.into_iter().enumerate().map(|(ix, group)| group.when(ix > 0, |group| group.pt(px(20.)))))
    }

    /// A banner over sections whose rows chatd keeps, when chatd does not answer.
    fn banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let chatd = matches!(self.section, Section::General | Section::Notifications | Section::Sounds | Section::Privacy | Section::Audio | Section::Voice | Section::Storage);
        let denied = self.section == Section::Audio && self.devices.as_ref().is_some_and(|d| d.microphone == "denied");
        let unwatched = self.section == Section::Voice && hotkeys::reach() == Reach::Permission;
        let (icon, words, action): (&'static str, &'static str, Option<(&'static str, &'static str)>) = if chatd && !self.reachable(cx) {
            ("icons/wifi-off.svg", "Can't reach tinyclient's background service. These settings return when it does.", None)
        } else if denied {
            let (words, action) = Self::microphone_denied();
            ("icons/mic-off.svg", words, action)
        } else if unwatched {
            (
                "icons/key.svg",
                "Your voice keys work only in tinyclient until you allow Input Monitoring for it.",
                Some(("Open System Settings", "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent")),
            )
        } else {
            return None;
        };
        Some(
            div().pb(px(16.)).child(
                div()
                    .min_h(px(40.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(theme::R_CONTROL))
                    .bg(theme::raised())
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(glyph(icon, 16., theme::warning()))
                    .child(div().flex_1().type_ui().text_color(theme::text()).child(words))
                    .children(action.map(|(label, url)| {
                        button("banner-action", ButtonKind::Secondary, label).h(px(24.)).on_click(cx.listener(move |_, _, _, cx| cx.open_url(url)))
                    })),
            ),
        )
    }

    fn updates_caption(&self) -> &'static str {
        if prefs::choices().updates {
            "A newer version is downloaded while tinyclient is open and installed when you quit."
        } else {
            "tinyclient tells you when a newer version is published. Nothing is downloaded until you ask."
        }
    }

    fn login_caption(&self) -> String {
        if prefs::choices().open_at_login {
            format!("tinyclient starts when you sign in to {}.", crate::host::HERE)
        } else {
            "tinyclient opens only when you start it yourself.".to_owned()
        }
    }

    fn set_open_at_login(&mut self, on: bool, cx: &mut Context<Self>) {
        self.choose(|choices| choices.open_at_login = on, cx);
        self.off_thread(cx, move || crate::gui::autostart::apply(on), move |this, answer, cx| {
            if answer.is_err() {
                // The entry did not change: the switch goes back, and the row says so.
                this.choose(|choices| choices.open_at_login = !on, cx);
                this.failed = Some("G1");
            }
            cx.notify();
        });
    }

    fn tray_caption(&self) -> &'static str {
        if prefs::choices().tray {
            "Closing the window keeps tinyclient running in the tray. Quit tinyclient ends it."
        } else {
            "Off: closing the window quits tinyclient, as it does now."
        }
    }

    fn set_tray(&mut self, on: bool, cx: &mut Context<Self>) {
        self.choose(|choices| choices.tray = on, cx);
        // The icon is the way back in, so it exists exactly while the switch is on. Never in a
        // screenshot build: that window exists to be pictured, and the shot must not keep it.
        #[cfg(all(windows, not(feature = "gui-shot")))]
        notifier::tray::set(on);
    }

    fn set_updates(&mut self, on: bool, cx: &mut Context<Self>) {
        self.choose(|choices| choices.updates = on, cx);
        if on {
            self.off_thread(
                cx,
                || crate::update::pursue(crate::update::Policy::Now { automatic: true }),
                |this, _, cx| {
                    let _ = this.shell.update(cx, |shell, cx| {
                        if crate::update::announced() {
                            shell.layout_state.update_alert = true;
                        }
                        cx.notify();
                    });
                    cx.notify();
                },
            );
        } else {
            crate::update::discard_download();
        }
    }

    fn microphone_denied() -> (&'static str, Option<(&'static str, &'static str)>) {
        if cfg!(target_os = "macos") {
            (
                "tinyclient can't use the microphone. Allow it in System Settings › Privacy & Security › Microphone.",
                Some(("Open System Settings", "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")),
            )
        } else if cfg!(windows) {
            (
                "tinyclient can't use the microphone. Allow it in Settings › Privacy & security › Microphone.",
                Some(("Open Settings", "ms-settings:privacy-microphone")),
            )
        } else {
            ("tinyclient can't use the microphone. Allow it for tinyclient in your system's privacy settings.", None)
        }
    }

    fn keep_running_caption(&self) -> &'static str {
        if prefs::values().on(KEEP_RUNNING) {
            "Closing the window leaves tinyclient running. Quit with ⌘Q to stop it."
        } else {
            "Closing the window quits tinyclient. Nothing arrives until you open it again."
        }
    }

    /// A card of rows, with its label above.
    fn group(&mut self, ids: &[&'static str], label: Option<&'static str>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut card = card();
        for (ix, id) in ids.iter().enumerate() {
            card = card.when(ix > 0, |card| card.child(rule())).child(self.control_row(id, window, cx));
        }
        div().flex().flex_col().children(label.map(group_label)).child(card)
    }

    /// One row by its id, live: the same in its section and in search results.
    pub(super) fn control_row(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let values = prefs::values();
        let choices = prefs::choices();
        let label = label_of(id);
        let built = match id {
            "G1" => {
                let on = choices.open_at_login;
                self.switch_row(id, on, false, None, move |this, on, cx| this.set_open_at_login(on, cx), cx)
            }
            "G2" => {
                let on = values.on(KEEP_RUNNING);
                self.switch_row(id, on, true, None, move |this, on, cx| this.set_switch(id, KEEP_RUNNING, on, true, cx), cx)
            }
            "G3" => {
                let on = choices.tray;
                self.switch_row(id, on, false, None, move |this, on, cx| this.set_tray(on, cx), cx)
            }
            "G4" => {
                let on = choices.updates;
                self.switch_row(id, on, true, None, move |this, on, cx| this.set_updates(on, cx), cx)
            }
            "GN1" => {
                let current_word = values.word(GLOBAL, keys::PROXY_MODE);
                let current = keys::PROXY_MODE_CHOICES.iter().position(|w| *w == current_word).unwrap_or(0);
                self.segmented_row(
                    id,
                    &["System", "None", "Custom"],
                    current,
                    0,
                    None,
                    |this, ix, cx| {
                        let word = keys::PROXY_MODE_CHOICES[ix];
                        let stored = (word != "system").then(|| word.to_owned());
                        this.set("GN1", GLOBAL.into(), keys::PROXY_MODE, stored, cx);
                    },
                    cx,
                )
            }
            "GN2" => {
                let scheme_word = values.word(GLOBAL, keys::PROXY_SCHEME);
                let is_socks = scheme_word == "socks5";
                let scheme_btn = button(
                    "gn2-scheme",
                    ButtonKind::Secondary,
                    if is_socks { "SOCKS5" } else { "HTTP" },
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let next = if is_socks { None } else { Some("socks5".to_owned()) };
                    this.set("GN2", GLOBAL.into(), keys::PROXY_SCHEME, next, cx);
                }));
                let host_focused = gpui::Focusable::focus_handle(self.proxy_host.read(cx), cx).is_focused(window);
                let port_focused = gpui::Focusable::focus_handle(self.proxy_port.read(cx), cx).is_focused(window);
                let host_field = crate::gui::components::field(host_focused)
                    .flex_1()
                    .min_w(px(140.))
                    .child(div().flex_1().min_w_0().child(self.proxy_host.clone()));
                let port_field = crate::gui::components::field(port_focused)
                    .w(px(72.))
                    .child(div().flex_1().min_w_0().child(self.proxy_port.clone()));
                let save = button("gn2-save", ButtonKind::Secondary, "Save").on_click(cx.listener(|this, _, _, cx| {
                    let host = this.proxy_host.read(cx).text().trim().to_owned();
                    let port = this.proxy_port.read(cx).text().trim().to_owned();
                    this.set("GN2", GLOBAL.into(), keys::PROXY_HOST, (!host.is_empty()).then_some(host), cx);
                    this.set("GN2", GLOBAL.into(), keys::PROXY_PORT, (!port.is_empty()).then_some(port), cx);
                }));
                div()
                    .px(px(12.))
                    .py(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().type_ui().text_color(theme::text()).child(label))
                            .child(div().type_small().text_color(theme::text_soft()).child("Fails closed if host or port is missing.")),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .child(scheme_btn)
                            .child(host_field)
                            .child(port_field)
                            .child(save),
                    )
            }
            "S1" => {
                let on = values.on(SOUNDS);
                let second = (!on).then(|| "Notifications arrive silently and calls make no sounds. Your choices below are kept.".to_owned());
                self.switch_row(id, on, true, second, move |this, on, cx| this.set_switch(id, SOUNDS, on, true, cx), cx)
            }
            "S7" | "S8" | "S9" => {
                let key = match id {
                    "S7" => CUE_JOINS,
                    "S8" => CUE_MINE,
                    _ => CUE_CONNECTION,
                };
                let on = values.on(key);
                self.switch_row(id, on, true, None, move |this, on, cx| this.set_switch(id, key, on, true, cx), cx)
            }
            "S10" => {
                let choice = values.device_choice(OUTPUT);
                let listed = self.devices.as_ref().and_then(|d| d.means(&choice, Picker::Output)).map(|d| d.name.clone());
                let device = listed.or_else(|| choice.name().map(str::to_owned)).unwrap_or_default();
                let playing = self.playing.is_some();
                let tip = match (playing, device.is_empty()) {
                    (true, _) => "Playing test sound".to_owned(),
                    (false, true) => "Play test sound".to_owned(),
                    (false, false) => format!("Play test sound on {device}"),
                };
                let play = div()
                    .id("S12")
                    .ml(px(4.))
                    .size(px(28.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .tab_index(0)
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(tip.clone()))
                    .tooltip(crate::gui::components::tip(tip, None))
                    .hover(|style| style.bg(theme::hover()))
                    .focus_visible(|style| style.shadow(theme::focus_ring()))
                    // The square while the cue plays, so a click that is heard as nothing can
                    // be told from one that did nothing.
                    .child(glyph(if playing { "icons/square.svg" } else { "icons/play.svg" }, 16., if playing { theme::accent() } else { theme::text_soft() }))
                    .on_click(cx.listener(|this, _, _, cx| this.play_test_sound(cx)));
                wide_row(label, None, div().flex().items_center().child(self.slider_control(id, cx)).child(play))
            }
            "A1" => {
                let at = match choices.appearance {
                    theme::Appearance::System => 0,
                    theme::Appearance::Light => 1,
                    theme::Appearance::Dark => 2,
                };
                let second = (choices.appearance == theme::Appearance::System
                    && (choices.dark_theme != theme::ThemeId::Graphite || choices.light_theme != theme::ThemeId::Paper))
                    .then(|| format!("Uses {} in Light and {} in Dark.", choices.light_theme.name(), choices.dark_theme.name()));
                self.segmented_row(id, &["System", "Light", "Dark"], at, 0, second, |this, ix, cx| {
                    let choice = match ix {
                        1 => theme::Appearance::Light,
                        2 => theme::Appearance::Dark,
                        _ => theme::Appearance::System,
                    };
                    this.choose(|c| c.appearance = choice, cx);
                }, cx)
            }
            "AT" => self.theme_picker_row(choices, cx),
            "AC" => self.accent_picker_row(choices, cx),
            "A2" => wide_row(label, None, self.slider_control(id, cx)),
            "A3" => {
                let second = choices.compact.then(|| "List rows are 40 instead of 48.".to_owned());
                self.segmented_row(id, &["Comfortable", "Compact"], usize::from(choices.compact), 0, second, |this, ix, cx| this.choose(|c| c.compact = ix == 1, cx), cx)
            }
            "A4" => {
                let second = (!choices.previews).then(|| "Rows show names and times only.".to_owned());
                self.switch_row(id, choices.previews, true, second, |this, on, cx| this.choose(|c| c.previews = on, cx), cx)
            }
            "A5" => {
                let second = theme::system_high_contrast()
                    .then(|| "System Increase Contrast is on, so high contrast is active.".to_owned());
                self.switch_row(id, choices.high_contrast, false, second, |this, on, cx| this.choose(|c| c.high_contrast = on, cx), cx)
            }
            "M1" => {
                let second = crate::gui::shortcuts::label(if choices.command_return { "Return adds a line." } else { "⇧Return adds a line." });
                self.segmented_row(id, &["Return", "⌘Return"], usize::from(choices.command_return), 0, Some(second), |this, ix, cx| this.choose(|c| c.command_return = ix == 1, cx), cx)
            }
            "M10" => {
                let at = MATTERMOST_NAMES_CHOICES.iter().position(|word| *word == values.word(GLOBAL, MATTERMOST_NAMES)).unwrap_or(0);
                let second = Some("How people are named in messages, chats and the people list.".to_owned());
                self.segmented_row(id, &["Full names", "Usernames"], at, 0, second, |this, ix, cx| {
                    let word = MATTERMOST_NAMES_CHOICES[ix.min(MATTERMOST_NAMES_CHOICES.len() - 1)];
                    let stored = (word != Values::default().word(GLOBAL, MATTERMOST_NAMES)).then(|| word.to_owned());
                    this.set("M10", GLOBAL.into(), MATTERMOST_NAMES, stored, cx);
                }, cx)
            }
            "M2" => self.segmented_row(id, &["First unread", "Newest message"], usize::from(choices.newest), 0, None, |this, ix, cx| this.choose(|c| c.newest = ix == 1, cx), cx),
            "M3" => self.switch_row(id, choices.typing, true, None, |this, on, cx| this.choose(|c| c.typing = on, cx), cx),
            "M4" => {
                let second = "When you send, :) :( :D ;) <3 become 🙂 🙁 😀 😉 ❤️. Never inside code.".to_owned();
                self.switch_row(id, choices.emoticons, false, Some(second), |this, on, cx| this.choose(|c| c.emoticons = on, cx), cx)
            }
            "M6" => {
                let second = "Checked by the spelling service on this machine. Nothing is sent to a network.".to_owned();
                self.switch_row(id, choices.spell, true, Some(second), |this, on, cx| this.choose(|c| c.spell = on, cx), cx)
            }
            "M7" => {
                let second = "Tiny fetches the page from this device before sending.".to_owned();
                self.switch_row(id, choices.send_link_previews, true, Some(second), |this, on, cx| this.choose(|c| c.send_link_previews = on, cx), cx)
            }
            "M11" => {
                let second = "Images whose longest side is over 1600 pixels are scaled down to 1600 before upload. Smaller images and animations stay as they are.".to_owned();
                self.switch_row(id, choices.downsize_images, false, Some(second), |this, on, cx| this.choose(|c| c.downsize_images = on, cx), cx)
            }
            "M8" => {
                let at = TRANSLATE_TO_CHOICES.iter().position(|w| *w == values.word(GLOBAL, TRANSLATE_TO)).unwrap_or(0);
                let second = Some("On demand, for one message. End-to-end encrypted chats are never sent out to be translated.".to_owned());
                self.menu_choice_row(id, &TRANSLATE_LABELS, at, 0, second, None, cx)
            }
            "RN" => {
                let second = (!choices.reaction_icons).then(|| "Reactions show a count only, without the small pictures of who reacted.".to_owned());
                self.switch_row(id, choices.reaction_icons, true, second, |this, on, cx| this.choose(|c| c.reaction_icons = on, cx), cx)
            }
            // A finger never hovers: a phone plays them or it does not.
            "M5" if phone::active() => {
                let at = usize::from(anim::autoplay() != Autoplay::Always);
                let second = (at == 1).then(|| "Tap one to play it.".to_owned());
                self.segmented_row(id, &["Automatically", "Never"], at, 0, second, |this, ix, cx| {
                    this.set_autoplay([Autoplay::Always, Autoplay::Never][ix], cx)
                }, cx)
            }
            "M5" => {
                let at = anim::autoplay() as usize;
                let second = match (anim::autoplay(), crate::gui::app::reduce_motion()) {
                    (Autoplay::Never, _) => Some("Click one to play it.".to_owned()),
                    (Autoplay::Always, true) => Some("Reduce Motion is on, so they play under the pointer.".to_owned()),
                    _ => None,
                };
                self.menu_choice_row(id, &["Automatically", "On hover", "Never"], at, 0, second, None, cx)
            }
            "LK" => {
                let policy = crate::gui::lock::policy();
                let at = match policy.away {
                    crate::gui::lock::Away::Off => 0,
                    crate::gui::lock::Away::Minute => 1,
                    crate::gui::lock::Away::Five => 2,
                    crate::gui::lock::Away::Hour => 3,
                };
                let second = (cfg!(target_os = "linux") && policy.hash.is_empty()).then(|| "Set a passphrase below. Until then the lock stays off.".to_owned());
                self.menu_choice_row(id, &["Off", "After 1 minute", "After 5 minutes", "After 1 hour"], at, 0, second, None, cx)
            }
            "LS" => {
                let on = crate::gui::lock::policy().on_screen_lock;
                self.switch_row(id, on, false, None, |this, on, cx| this.set_lock(|policy| policy.on_screen_lock = on, cx), cx)
            }
            #[cfg(target_os = "linux")]
            "LP" => {
                let set = !crate::gui::lock::policy().hash.is_empty();
                let second = if set { "Set. The lock can use it.".to_owned() } else { "None set. The lock stays off until there is one.".to_owned() };
                let phrase = self.lock_phrase.clone();
                let phrase_focused = gpui::Focusable::focus_handle(phrase.read(cx), cx).is_focused(window);
                wide_row(
                    label,
                    Some(second.into()),
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .w(px(280.))
                        .child(
                            crate::gui::components::field(phrase_focused)
                                .flex_1()
                                .min_w_0()
                                .child(div().flex_1().min_w_0().child(phrase)),
                        )
                        .child(
                            button("LP", ButtonKind::Secondary, if set { "Remove" } else { "Save" }).on_click(cx.listener(move |this, _, _, cx| {
                            if set {
                                this.set_lock(|policy| policy.set_passphrase(""), cx);
                            } else {
                                let words = this.lock_phrase.read(cx).text().to_owned();
                                this.lock_phrase.update(cx, |input, cx| input.clear(cx));
                                this.set_lock(|policy| policy.set_passphrase(&words), cx);
                            }
                        })),
                    ),
                )
            }
            "P3" => {
                let second = (!choices.images).then(|| "Nothing is fetched until you click it.".to_owned());
                self.switch_row(id, choices.images, true, second, |this, on, cx| this.choose(|c| c.images = on, cx), cx)
            }
            "P3T" => {
                let second = (!choices.text_previews).then(|| "Text attachments stay as file rows until you download them.".to_owned());
                self.switch_row(id, choices.text_previews, true, second, |this, on, cx| this.choose(|c| c.text_previews = on, cx), cx)
            }
            "PL" => self.switch_row(id, choices.confirm_links, true, None, |this, on, cx| this.choose(|c| c.confirm_links = on, cx), cx),
            "PS" => self.switch_row(id, choices.strip_tracking, false, None, |this, on, cx| this.choose(|c| c.strip_tracking = on, cx), cx),
            "PF" => {
                let count = prefs::trusted_links().len();
                let second = format!("{count} {}", if count == 1 { "site" } else { "sites" });
                row(
                    label,
                    Some(second.into()),
                    controls::touch(button("PF", ButtonKind::Secondary, "Forget all")).on_click(cx.listener(|this, _, _, cx| {
                        prefs::set_trusted_links(Default::default());
                        let _ = this.shell.update(cx, |shell, cx| {
                            shell.save_prefs(cx);
                            cx.notify();
                        });
                        cx.notify();
                        cx.refresh_windows();
                    })),
                )
            }
            "PE" => {
                let on = values.on(REQUIRE_CALL_E2EE);
                self.switch_row(id, on, false, None, move |this, on, cx| this.set_switch(id, REQUIRE_CALL_E2EE, on, false, cx), cx)
            }
            "P7" => {
                let on = values.on(SIGNAL_ALWAYS_RELAY);
                self.switch_row(id, on, false, None, move |this, on, cx| this.set_switch(id, SIGNAL_ALWAYS_RELAY, on, false, cx), cx)
            }
            "PS1" => {
                let at = STREAMER_MODE_CHOICES.iter().position(|word| *word == values.word(GLOBAL, STREAMER_MODE)).unwrap_or(2);
                let second = Some(match values.word(GLOBAL, STREAMER_MODE) {
                    "on" => "Notifications stay quiet, and private details stay hidden.".to_owned(),
                    "off" => "Notifications and private details show as usual.".to_owned(),
                    _ => "On while you share your screen. Also while OBS or Streamlabs is running, when that switch is on.".to_owned(),
                });
                self.menu_choice_row(id, &["Off", "On", "While sharing"], at, 2, second, None, cx)
            }
            "PS2" => {
                let on = values.on(STREAMER_HIDE_WINDOW);
                let second = Some("The window is black in other apps' captures, including a share of the whole screen.".to_owned());
                self.switch_row(id, on, false, second, move |this, on, cx| this.set_switch(id, STREAMER_HIDE_WINDOW, on, false, cx), cx)
            }
            "PS3" => {
                let on = values.on(STREAMER_DETECT_OBS);
                self.switch_row(id, on, false, None, move |this, on, cx| this.set_switch(id, STREAMER_DETECT_OBS, on, false, cx), cx)
            }
            "P4" => {
                let days = values.number(KEEP_DAYS);
                let at = KEEP_DAYS_CHOICES.iter().position(|d| *d == days).unwrap_or(2);
                self.menu_choice_row(id, &["7 days", "30 days", "90 days"], at, 2, None, None, cx)
            }
            "P1" | "P2" => return self.per_account_rows(id, cx).unwrap_or_else(div),
            "V1" | "V2" => self.device_row(id, cx),
            "V22" => self.camera_row(cx),
            "V23" => {
                let at = CAMERA_QUALITY_CHOICES.iter().position(|w| *w == values.word(GLOBAL, CAMERA_QUALITY)).unwrap_or(0);
                let second = Some("Auto sends 720p at 30 fps with a hardware encoder and adapts down on busy links. Data saver caps at 360p / 350 kb/s.".to_owned());
                self.menu_choice_row(id, &["Auto", "HD (720p)", "Standard (360p)", "Data saver"], at, 0, second, None, cx)
            }
            "V24" => {
                let on = values.on(CAMERA_MIRROR);
                let second = Some("Flips your own camera preview only. Others always see you unmirrored.".to_owned());
                self.switch_row(id, on, true, second, move |this, on, cx| this.set_switch(id, CAMERA_MIRROR, on, true, cx), cx)
            }
            "V25" => {
                let on = values.on(CAMERA_BLUR);
                let second = Some("Softens your background on this device before sending. No model is downloaded.".to_owned());
                self.switch_row(id, on, false, second, move |this, on, cx| this.set_switch(id, CAMERA_BLUR, on, false, cx), cx)
            }
            "V3" => self.meter_row(cx),
            "V8" => {
                let push = values.on(PUSH_TO_TALK);
                self.menu_choice_row(id, &["Voice activation", "Push to talk"], usize::from(push), 0, None, None, cx)
            }
            "V14" => wide_row(label, None, self.slider_control(id, cx)),
            "V19" => {
                let on = values.on(keys::MUTED_TALK);
                let second = Some("Your microphone listens while you're muted, only to say so. Nothing is sent.".to_owned());
                self.switch_row(id, on, true, second, move |this, on, cx| this.set_switch(id, keys::MUTED_TALK, on, true, cx), cx)
            }
            "V18" => {
                let second = Some("Plays your microphone back as others would hear it. Not during a call.".to_owned());
                self.switch_row(id, self.loopback, false, second, |this, on, cx| this.set_loopback(on, cx), cx)
            }
            "V10" | "V12" => {
                let key = match id {
                    "V10" => ECHO_CANCELLATION,
                    _ => AUTO_GAIN,
                };
                let on = values.on(key);
                let second = match (id, on) {
                    ("V10", false) => Some("Wear headphones, or others hear themselves when you talk."),
                    ("V12", false) => Some("Your voice is sent at the level your microphone gives. Use Mic volume to raise or lower it."),
                    _ => None,
                };
                self.switch_row(id, on, true, second.map(str::to_owned), move |this, on, cx| this.set_switch(id, key, on, true, cx), cx)
            }
            "V11" => {
                let at = NOISE_CHOICES.iter().position(|w| *w == values.word(GLOBAL, NOISE_SUPPRESSION)).unwrap_or(3);
                let second = Some(match NOISE_CHOICES.get(at).copied().unwrap_or("enhanced") {
                    "off" => "Fans, typing, traffic and other voices go through as they are.".to_owned(),
                    "enhanced" => "Turns down other voices and cries, and steady noise. Your voice stays.".to_owned(),
                    "high" => "A strong filter for fans and steady noise. Other voices still come through.".to_owned(),
                    _ => "A lighter filter for fans and steady noise. Other voices still come through.".to_owned(),
                });
                self.menu_choice_row(id, &["Off", "Standard", "High", "Enhanced"], at, 3, second, None, cx)
            }
            "V21" => {
                let at = QUALITY_CHOICES.iter().position(|w| *w == values.word(GLOBAL, VOICE_QUALITY)).unwrap_or(1);
                let second = Some("On Tiny calls only. High prefers a clearer Opus mode; Data saver caps around 32 kb/s. The room's bitrate is still the ceiling.".to_owned());
                self.menu_choice_row(id, &["Data saver", "Standard", "High"], at, 1, second, None, cx)
            }
            "V13" | "V15" | "V16" | "V17" => return self.key_row(id, cx),
            "V6" => wide_row(label, None, self.slider_control(id, cx)),
            "V5" | "V20" | "V28" => wide_row(label, None, self.slider_control(id, cx)),
            "V4" => {
                let on = values.on(JOIN_MUTED);
                self.switch_row(id, on, false, None, move |this, on, cx| this.set_switch(id, JOIN_MUTED, on, false, cx), cx)
            }
            "V27" => {
                let on = values.on(AUTO_WATCH_SHARE);
                self.switch_row(id, on, false, None, move |this, on, cx| this.set_switch(id, AUTO_WATCH_SHARE, on, false, cx), cx)
            }
            "V32" => {
                let at = SHARE_RESOLUTION_CHOICES.iter().position(|w| *w == values.word(GLOBAL, SHARE_RESOLUTION)).unwrap_or(2);
                let second = Some("Maximum resolution sent when you share your screen or a window.".to_owned());
                self.menu_choice_row(id, &["720p", "1080p", "1440p", "Source"], at, 2, second, None, cx)
            }
            "V29" => {
                let fps = values.share_fps();
                let at = SHARE_FPS_CHOICES.iter().position(|f| *f == fps).unwrap_or(2);
                let second = Some("Target capture frame rate for screen sharing, capped to the monitor's refresh rate.".to_owned());
                self.menu_choice_row(id, &["15 fps", "30 fps", "60 fps"], at, 2, second, None, cx)
            }
            "V30" => {
                let at = SHARE_QUALITY_CHOICES.iter().position(|w| *w == values.word(GLOBAL, SHARE_QUALITY)).unwrap_or(0);
                let second = Some("Target video bitrate for screen shares. Best is sharpest; Low saves uplink bandwidth.".to_owned());
                self.menu_choice_row(id, &["Best (8 Mb/s)", "Balanced (4 Mb/s)", "Low (1.5 Mb/s)"], at, 0, second, None, cx)
            }
            "V31" => {
                let at = VIDEO_QUALITY_CHOICES.iter().position(|w| *w == values.video_quality()).unwrap_or(0);
                let second = Some("Video layer requested on Tiny calls. Low saves download bandwidth; Off pauses incoming video.".to_owned());
                self.menu_choice_row(id, &["High", "Low", "Off"], at, 0, second, None, cx)
            }
            "V26" => {
                let second = Some("Automatically opens the always-on-top call video window when you switch to another app while watching a screen share.".to_owned());
                self.switch_row(id, choices.auto_popout_call, false, second, |this, on, cx| this.choose(|c| c.auto_popout_call = on, cx), cx)
            }
            "D1" => self.usage(cx),
            "D2" => {
                let cap = values.number(CACHE_MB);
                let at = CACHE_MB_CHOICES.iter().position(|mb| *mb == cap).unwrap_or(1);
                let second = Some("The oldest unused go first.".to_owned());
                self.menu_choice_row(id, &["250 MB", "500 MB", "1 GB", "2 GB"], at, 1, second, None, cx)
            }
            "D3" => row(
                label,
                None,
                controls::touch(button("D3", ButtonKind::Danger, "Clear…")).on_click(cx.listener(|this, _, _, cx| {
                    this.confirm = Some(Confirm::Clear);
                    cx.notify();
                })),
            ),
            "B1" => row(
                label,
                None,
                controls::touch(button("B1", ButtonKind::Secondary, "Copy"))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_diagnostics(cx))),
            ),
            "B2" => row(
                label,
                None,
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap(px(6.))
                    .child(controls::touch(button("B2-view", ButtonKind::Secondary, "View logs")).on_click(cx.listener(|_, _, _, cx| crate::gui::logs::open(cx))))
                    .child(controls::touch(button("B1-log", ButtonKind::Secondary, "Save debug log")).on_click(cx.listener(|this, _, _, cx| this.save_debug_log(cx))))
                    .child(controls::touch(button("B2", ButtonKind::Secondary, crate::host::REVEAL)).on_click(cx.listener(
                        |_, _, _, cx| {
                            let logs = protocol::log_policy::logs_dir();
                            if logs.is_dir() {
                                cx.reveal_path(&logs);
                            } else {
                                cx.open_with_system(&protocol::support_dir());
                            }
                        },
                    ))),
            ),
            "B4" => self.switch_row(id, crate::gui::logs::verbose(), false, None, |this, on, cx| {
                this.set("B4", GLOBAL.into(), protocol::settings::LOG_LEVEL, crate::gui::logs::verbose_value(on), cx)
            }, cx),
            "B3" => row(
                label,
                None,
                controls::touch(button("B3", ButtonKind::Danger, "Reset…")).on_click(cx.listener(|this, _, _, cx| {
                    this.confirm = Some(Confirm::Reset);
                    cx.notify();
                })),
            ),
            _ => self.notify_row(id, window, cx).unwrap_or_else(div),
        };
        let _ = window;
        let lit = self.highlight == Some(id);
        let failed = self.failed.filter(|row| *row == id || (id == "S10" && *row == "S12")).map(|row| failure_words(row, self.reachable(cx))).map(|words| div().px(px(12.)).pb(px(8.)).type_small().text_color(theme::danger()).child(words));
        // Disabled while chatd cannot be reached: `set` takes no change then, and the banner
        // over the section says why.
        let waiting = self.waits_on_chatd(id, cx);
        div().flex().flex_col().rounded(px(theme::R_CARD)).when(lit, |row| row.bg(theme::selected())).when(waiting, |row| row.opacity(0.4)).child(built).children(failed)
    }

    /// S12: the join cue at the volume set, on the call speaker. Says so if it cannot be asked.
    fn play_test_sound(&mut self, cx: &mut Context<Self>) {
        if !self.reachable(cx) {
            self.failed = Some("S12");
            cx.notify();
            return;
        }
        self.failed = None;
        let started = std::time::Instant::now();
        self.playing = Some(started);
        cx.notify();
        self.off_thread(cx, || crate::client::ask(&Request::TestSound), move |this, answer, cx| {
            if !matches!(answer, Ok(Response::Ok)) {
                this.playing = None;
                this.failed = Some("S12");
                cx.notify();
                return;
            }
            // The cue is 180 ms from when mediad was asked.
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TEST_CUE).await;
                let _ = this.update(cx, |this, cx| {
                    if this.playing == Some(started) {
                        this.playing = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        });
    }

    pub(super) fn set_switch(&mut self, row: &'static str, key: &'static str, on: bool, default: bool, cx: &mut Context<Self>) {
        let stored = (on != default).then(|| if on { "on" } else { "off" }.to_owned());
        self.set(row, GLOBAL.into(), key, stored, cx);
    }

    /// A row whose whole width toggles its switch, with the reset slot before it.
    pub(super) fn switch_row(
        &mut self,
        id: &'static str,
        on: bool,
        default: bool,
        second: Option<String>,
        toggle: impl Fn(&mut SettingsWindow, bool, &mut Context<SettingsWindow>) + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let label = label_of(id);
        let toggle = Rc::new(toggle);
        let (by_row, by_switch, by_reset) = (toggle.clone(), toggle.clone(), toggle);
        let reset = (on != default).then(|| {
            reset_button(SharedString::from(format!("{id}-reset")), format!("Reset {label} to {}", if default { "on" } else { "off" }).into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    by_reset(this, default, cx);
                }))
        });
        let control = div().flex().items_center().child(reset_slot(reset)).child(switch(SharedString::from(format!("{id}-switch")), label, on).on_click(
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                by_switch(this, !on, cx);
            }),
        ));
        div().child(
            div()
                .id(SharedString::from(format!("{id}-row")))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| by_row(this, !on, cx)))
                .child(row(label, second.map(SharedString::from), control)),
        )
    }

    /// Two to four choices, ← → moving between them when it has the keys.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn segmented_row(
        &mut self,
        id: &'static str,
        choices: &[&'static str],
        current: usize,
        default: usize,
        second: Option<String>,
        pick: impl Fn(&mut SettingsWindow, usize, &mut Context<SettingsWindow>) + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let label = label_of(id);
        let pick = Rc::new(pick);
        let count = choices.len();
        let mut control = segmented()
            .id(SharedString::from(format!("{id}-choices")))
            .tab_index(0)
            .role(gpui::Role::RadioGroup)
            .aria_label(label)
            .focus_visible(|style| style.shadow(theme::focus_ring()));
        let keys = pick.clone();
        control = control.on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
            let next = match event.keystroke.key.as_str() {
                "left" if current > 0 => current - 1,
                "right" if current + 1 < count => current + 1,
                _ => return,
            };
            cx.stop_propagation();
            keys(this, next, cx);
        }));
        let touch = phone::active();
        if touch {
            control = control.flex_1().h(px(40.)).p(px(3.)).rounded(px(10.));
        }
        for (ix, choice) in choices.iter().enumerate() {
            let pick = pick.clone();
            control = control.child(
                segment(SharedString::from(format!("{id}-{ix}")), *choice, ix == current)
                    .when(touch, |segment| segment.flex_1().h(px(34.)).px(px(6.)).justify_center().rounded(px(8.)).text_size(px(crate::gui::phone::tokens::scaled(14.))))
                    .role(gpui::Role::RadioButton)
                    .aria_label(crate::gui::shortcuts::label(choice))
                    .aria_selected(ix == current)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if ix != current {
                            pick(this, ix, cx);
                        }
                    })),
            );
        }
        let reset_to = pick.clone();
        let reset = (current != default).then(|| {
            reset_button(SharedString::from(format!("{id}-reset")), format!("Reset {label} to {}", choices[default]).into())
                .on_click(cx.listener(move |this, _, _, cx| reset_to(this, default, cx)))
        });
        wide_row(label, second.map(SharedString::from), div().when(touch, |line| line.flex_1()).flex().items_center().child(reset_slot(reset)).child(control))
    }

    /// A choice set drawn as a menu: the pills would run past the column. Every menu button is
    /// the same width, so the column lines up whichever name is showing. A longer name ellipsizes;
    /// the menu and the tooltip say it in full.
    pub(super) fn menu_choice_row(
        &mut self,
        id: &'static str,
        labels: &[&str],
        current: usize,
        default: usize,
        second: Option<String>,
        trailing: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Div {
        let label = label_of(id);
        let count = labels.len();
        let shown = labels.get(current).copied().unwrap_or("").to_owned();
        let reset_name = labels.get(default).copied().unwrap_or("").to_owned();
        let anchors = self.anchors.clone();
        let open = self.choice == Some(id);
        let button = div()
            .id(SharedString::from(format!("{id}-popup")))
            .relative()
            .when(phone::active(), |b| b.flex_1().min_w_0().h(px(phone::tokens::TOUCH)))
            .when(!phone::active(), |b| b.w(px(controls::POPUP_WIDTH)).h(px(32.)).flex_none())
            .pl(px(10.))
            .pr(px(8.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::hover())
            .border_1()
            .border_color(theme::border())
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .tab_index(0)
            .role(gpui::Role::ComboBox)
            .aria_expanded(open)
            .when(open, |b| b.border_color(theme::accent()))
            .aria_label(label)
            .aria_value(shown.clone())
            .tooltip(crate::gui::components::tip(shown.clone(), None))
            .hover(|style| style.bg(theme::selected()).border_color(theme::border_strong()))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                let next = match event.keystroke.key.as_str() {
                    "left" if current > 0 => current - 1,
                    "right" if current + 1 < count => current + 1,
                    "down" | "enter" | "space" => {
                        cx.stop_propagation();
                        if open {
                            this.close_choice(window, cx);
                        } else {
                            this.open_choice(id, current, window, cx);
                        }
                        return;
                    }
                    _ => return,
                };
                cx.stop_propagation();
                this.apply_choice(id, next, window, cx);
            }))
            .child(div().flex_1().min_w_0().truncate().type_ui().font_weight(theme::MEDIUM).text_color(theme::text()).child(shown))
            .child(glyph("icons/chevron-down.svg", 14., theme::text_soft()))
            .child(canvas(move |bounds, _, _| { anchors.borrow_mut().insert(id, bounds); }, |_, _, _, _| {}).absolute().top_0().left_0().size_full())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                if this.choice == Some(id) {
                    this.close_choice(window, cx);
                } else {
                    this.open_choice(id, current, window, cx);
                }
            }));
        let reset = (current != default).then(|| {
            reset_button(SharedString::from(format!("{id}-reset")), format!("Reset {label} to {reset_name}").into()).on_click(cx.listener(
                move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.apply_choice(id, default, window, cx);
                },
            ))
        });
        let control = div()
            .when(phone::active(), |line| line.flex_1().min_w_0())
            .flex()
            .items_center()
            .child(reset_slot(reset))
            .child(button)
            .children(trailing.map(|trailing| div().flex_none().ml(px(4.)).child(trailing)));
        wide_row(label, second.map(SharedString::from), control)
    }

    /// Stores choice `ix` of row `id` and closes its menu.
    pub(super) fn apply_choice(&mut self, id: &'static str, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_choice(window, cx);
        if let Some((choices, _, _)) = sound_choice_list(id) {
            let Some((word, _)) = choices.get(ix) else { return };
            let key = match id {
                "S2" => keys::MESSAGE_SOUND,
                "S3" => keys::MENTION_SOUND,
                _ => keys::RING_SOUND,
            };
            let defaults = Values::default();
            let default = defaults.word(GLOBAL, key);
            let stored = (word != default).then(|| word.clone());
            self.set(id, GLOBAL.into(), key, stored, cx);
            self.preview_sound(id, cx);
            return;
        }
        if let Some((key, words, _)) = super::notify::choices(id) {
            let Some(word) = words.get(ix).copied() else { return };
            let defaults = Values::default();
            let default = defaults.word(GLOBAL, key);
            let stored = (word != default).then(|| word.to_owned());
            self.set(id, GLOBAL.into(), key, stored, cx);
            if matches!(id, "S2" | "S3" | "S4") {
                self.preview_sound(id, cx);
            }
            return;
        }
        match id {
            "M5" => self.set_autoplay([Autoplay::Always, Autoplay::Hover, Autoplay::Never][ix], cx),
            "LK" => {
                let away = [crate::gui::lock::Away::Off, crate::gui::lock::Away::Minute, crate::gui::lock::Away::Five, crate::gui::lock::Away::Hour][ix.min(3)];
                self.set_lock(|policy| policy.away = away, cx);
            }
            "P4" => self.pick_retention(KEEP_DAYS_CHOICES[ix], cx),
            "PS1" => {
                let word = STREAMER_MODE_CHOICES[ix.min(STREAMER_MODE_CHOICES.len() - 1)];
                let defaults = Values::default();
                let default = defaults.word(GLOBAL, STREAMER_MODE);
                let stored = (word != default).then(|| word.to_owned());
                self.set(id, GLOBAL.into(), STREAMER_MODE, stored, cx);
            }
            "D2" => {
                let mb = CACHE_MB_CHOICES[ix];
                let stored = (mb != Values::default_number(CACHE_MB)).then(|| mb.to_string());
                self.set("D2", GLOBAL.into(), CACHE_MB, stored, cx);
            }
            "V8" => self.set_switch(id, PUSH_TO_TALK, ix == 1, false, cx),
            "V11" => {
                let word = NOISE_CHOICES[ix.min(NOISE_CHOICES.len() - 1)];
                // Values has to outlive the borrow from word(); a temporary is dropped
                // before the comparison, which stable rustc rejects (E0716).
                let defaults = Values::default();
                let default = defaults.word(GLOBAL, NOISE_SUPPRESSION);
                let stored = (word != default).then(|| word.to_owned());
                self.set(id, GLOBAL.into(), NOISE_SUPPRESSION, stored, cx);
            }
            "V21" => {
                let word = QUALITY_CHOICES[ix.min(QUALITY_CHOICES.len() - 1)];
                let stored = (word != "standard").then(|| word.to_owned());
                self.set(id, GLOBAL.into(), VOICE_QUALITY, stored, cx);
            }
            "V23" => {
                let word = CAMERA_QUALITY_CHOICES[ix.min(CAMERA_QUALITY_CHOICES.len() - 1)];
                let stored = (word != "auto").then(|| word.to_owned());
                self.set(id, GLOBAL.into(), CAMERA_QUALITY, stored, cx);
            }
            "V32" => {
                let word = SHARE_RESOLUTION_CHOICES[ix.min(SHARE_RESOLUTION_CHOICES.len() - 1)];
                let stored = (word != "1440").then(|| word.to_owned());
                self.set(id, GLOBAL.into(), SHARE_RESOLUTION, stored, cx);
            }
            "V29" => {
                let fps = SHARE_FPS_CHOICES[ix.min(SHARE_FPS_CHOICES.len() - 1)];
                let stored = (fps != 60).then(|| fps.to_string());
                self.set(id, GLOBAL.into(), SHARE_FPS, stored, cx);
            }
            "V30" => {
                let word = SHARE_QUALITY_CHOICES[ix.min(SHARE_QUALITY_CHOICES.len() - 1)];
                let stored = (word != "best").then(|| word.to_owned());
                self.set(id, GLOBAL.into(), SHARE_QUALITY, stored, cx);
            }
            "V31" => {
                let word = VIDEO_QUALITY_CHOICES[ix.min(VIDEO_QUALITY_CHOICES.len() - 1)];
                let stored = (word != "high").then(|| word.to_owned());
                self.set(id, GLOBAL.into(), VIDEO_QUALITY, stored, cx);
                if let Some(account) = self.shell.upgrade().and_then(|shell| {
                    shell
                        .read(cx)
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.call.as_ref())
                        .filter(|call| call.conversation.network == Network::Tiny)
                        .map(|call| call.conversation.account())
                }) {
                    let quality = word.to_owned();
                    cx.background_executor()
                        .spawn(async move {
                            let _ = crate::client::ask(&Request::TinyCallQuality { account, quality });
                        })
                        .detach();
                }
            }
            "M8" => {
                let word = TRANSLATE_TO_CHOICES[ix.min(TRANSLATE_TO_CHOICES.len() - 1)];
                let stored = (word != "auto").then(|| word.to_owned());
                self.set(id, GLOBAL.into(), TRANSLATE_TO, stored, cx);
            }
            "N7" => {
                let now = crate::view::now();
                let until = match ix {
                    0 => Some((now + 3_600).to_string()),
                    1 => Some(super::notify::tomorrow_morning(now).to_string()),
                    _ => Some("resume".to_owned()),
                };
                self.set("N7", GLOBAL.into(), keys::PAUSED_UNTIL, until, cx);
            }
            _ => {}
        }
    }

    /// The open choice menu, under its button.
    pub(super) fn choice_menu(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bounds = self.anchors.borrow().get(id).copied()?;
        let (choices, current, _) = choice_list(id)?;
        let labels: Vec<String> = choices.iter().map(|(_, label)| label.clone()).collect();
        let cursor = self.menu_cursor.min(labels.len().saturating_sub(1));
        let hinted = matches!(id, "S2" | "S3" | "S4");
        let min = f32::from(bounds.size.width).max(if hinted { 260. } else { 0. });
        let mut items = if phone::active() {
            div().flex().flex_col().child(phone::sheet_title(label_of(id)))
        } else {
            menu().min_w(px(min)).max_w(px(400.))
        };
        for (ix, label) in labels.iter().enumerate() {
            let hint = if hinted && !choices[ix].0.starts_with("custom:") { super::notify::sound_hint(label) } else { None };
            let item = if id == "N7" {
                menu_item((id, ix), None, label.clone(), None)
            } else if let (true, Some(hint)) = (phone::active(), hint) {
                // Phones hide the trailing shortcut slot where desktop shows the description.
                menu_item_check((id, ix), ix == current, format!("{label} · {hint}"), None)
            } else {
                menu_item_check((id, ix), ix == current, label.clone(), hint)
            };
            let item = item.when(ix == cursor, |item| item.bg(theme::selected())).on_click(cx.listener(move |this, _, window, cx| {
                this.apply_choice(id, ix, window, cx);
            }));
            items = items.child(item);
        }
        if matches!(id, "S2" | "S3" | "S4") {
            items = items.child(menu_separator()).child(
                menu_item(("choice-add", choice_slot(id)), Some("icons/plus.svg"), "Add a sound…", None)
                    .on_click(cx.listener(|this, _, window, cx| this.add_sound(window, cx))),
            );
        }
        if phone::active() {
            return Some(phone::sheet("settings-choices", window.viewport_size().height.into(), items,
                cx.listener(|this, _, window, cx| this.close_choice(window, cx))).into_any_element());
        }
        let room = crate::gui::components::place::max_height(Place::Below(bounds), (window.viewport_size().width.into(), window.viewport_size().height.into()));
        let items = items.id("settings-choice-items").max_h(px(room)).overflow_y_scroll().track_scroll(&self.menu_scroll);
        let menu = div()
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                if this.choice_key(id, &event.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_choice(window, cx)))
            .child(items);
        Some(placed(("choice-menu", choice_slot(id)), Place::Below(bounds), Layer::Menu, window, menu))
    }

    /// ↑ ↓ move, Return and Space pick, a letter jumps. Esc is the window's.
    fn choice_key(&mut self, id: &'static str, keystroke: &gpui::Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((choices, _, _)) = choice_list(id) else { return false };
        let labels: Vec<String> = choices.into_iter().map(|(_, label)| label).collect();
        let last = labels.len().saturating_sub(1);
        let modified = keystroke.modifiers.platform || keystroke.modifiers.control || keystroke.modifiers.alt;
        match keystroke.key.as_str() {
            "up" => self.menu_cursor = self.menu_cursor.saturating_sub(1),
            "down" => self.menu_cursor = (self.menu_cursor + 1).min(last),
            "home" => self.menu_cursor = 0,
            "end" => self.menu_cursor = last,
            "enter" | "space" => {
                self.apply_choice(id, self.menu_cursor, window, cx);
                return true;
            }
            key if !modified && key.chars().count() == 1 => {
                let letter = key.to_lowercase();
                let next = (1..=labels.len()).map(|step| (self.menu_cursor + step) % labels.len()).find(|ix| labels[*ix].to_lowercase().starts_with(&letter));
                match next {
                    Some(ix) => self.menu_cursor = ix,
                    None => return false,
                }
            }
            _ => return false,
        }
        self.menu_scroll.scroll_to_item(self.menu_cursor);
        cx.notify();
        true
    }

    /// The track, its value and its reset, for slider `id`.
    pub(super) fn slider_control(&mut self, id: &'static str, cx: &mut Context<Self>) -> Div {
        let spec = slider(id);
        let stored = (spec.read)();
        let value = self.pending.get(id).copied().unwrap_or(stored);
        let anchors = self.anchors.clone();
        let label = label_of(id);
        let reset = (stored != spec.default).then(|| {
            reset_button(SharedString::from(format!("{id}-reset")), format!("Reset {label} to {}", (spec.words)(spec.default)).into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pending.remove(id);
                    let default = slider(id).default;
                    store_slider(this, id, default, cx);
                }))
        });
        let track = div()
            .id(SharedString::from(format!("{id}-slider")))
            .relative()
            .cursor_pointer()
            .tab_index(0)
            .role(gpui::Role::Slider)
            .aria_label(label)
            .aria_numeric_value(f64::from(value))
            .aria_min_numeric_value(f64::from(spec.range.0))
            .aria_max_numeric_value(f64::from(spec.range.1))
            .aria_numeric_value_step(1.)
            .aria_value((spec.words)(value))
            .rounded(px(theme::R_CONTROL))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.drag = Some(id);
                    this.slide_to(id, event.position.x, cx);
                }),
            )
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if this.slider_key(id, event.keystroke.key.as_str(), event.keystroke.modifiers.alt, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(slider_track(value, spec.range, spec.stops, Some(spec.default), self.track_width(id, spec.width, stored != spec.default)))
            .child(canvas(move |bounds, _, _| { anchors.borrow_mut().insert(id, bounds); }, |_, _, _, _| {}).absolute().top_0().left_0().size_full());
        let ends = |size: f32| div().w(px(16.)).flex().justify_center().type_ui().text_size(px(size)).text_color(theme::text_soft()).child("A");
        // 8 outside the track, as the spec: a wider gap plus the full track ran past the column.
        let track = if id == "A2" { div().flex().items_center().gap(px(8.)).child(ends(11.)).child(track).child(ends(16.)) } else { div().child(track) };
        div().flex().items_center().child(reset_slot(reset)).child(track).child(div().w(px(controls::VALUE_GAP))).child(slider_value((spec.words)(value)))
    }

    /// A slider's track: its own width on the desktop; on a phone what the row under its label
    /// leaves after the reset, the value and, for text size and the call cue, what flanks it.
    fn track_width(&self, id: &str, width: f32, reset: bool) -> f32 {
        if !phone::active() {
            return width;
        }
        let flanks = match id {
            "A2" => 16. * 2. + controls::VALUE_GAP * 2.,
            "S10" => 32.,
            _ => 0.,
        };
        // The page's and the row's gutters, the reset's room, the gap and the value.
        let reset = if reset { phone::tokens::TOUCH + 4. } else { 0. };
        let room = self.width - 4. * crate::gui::phone::tokens::GUTTER - reset - controls::VALUE_GAP - controls::VALUE_BOX - flanks;
        room.clamp(72., 400.)
    }

    /// P1 and P2: a card per setting, one row per account, fixed rows where the network decides.
    fn per_account(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<Div> {
        let accounts = accounts(self, cx);
        if accounts.is_empty() {
            return vec![div().flex().flex_col().child(group_label("Let others see")).child(caption("Sign in to an account to choose what it shares.").pt(px(0.)))];
        }
        let _ = window;
        let mut groups = Vec::new();
        if let Some(rows) = self.per_account_rows("P1", cx) {
            groups.push(div().flex().flex_col().child(group_label(label_of("P1"))).child(rows));
        }
        let receipts = self.per_account_rows("P2", cx);
        let gap = if groups.is_empty() { 0. } else { 20. };
        match receipts {
            Some(rows) => groups.push(
                div()
                    .pt(px(gap))
                    .flex()
                    .flex_col()
                    .child(group_label(label_of("P2")))
                    .child(rows)
                    .child(caption("Discord and Slack have no read receipts.")),
            ),
            None if accounts.iter().any(|account| matches!(account.key.network, Network::Discord | Network::Slack)) => {
                groups.push(div().pt(px(gap)).flex().flex_col().child(group_label(label_of("P2"))).child(caption("Discord and Slack have no read receipts.")));
            }
            None => {}
        }
        let teams_accounts: Vec<_> = accounts.iter().filter(|a| a.key.network == Network::Teams).cloned().collect();
        if !teams_accounts.is_empty() {
            let values = prefs::values();
            let mut active_card = card();
            for (ix, account) in teams_accounts.iter().enumerate() {
                let name = if account.name.is_empty() {
                    network_name(Network::Teams).to_owned()
                } else {
                    account.name.clone()
                };
                let scope = account_scope(&account.key);
                let on = values.presence_activity(&account.key);
                let reset = (!on).then(|| {
                    let scope = scope.clone();
                    reset_button(SharedString::from(format!("teams-active-{ix}-reset")), format!("Reset {name} to on").into())
                        .on_click(cx.listener(move |this, _, _, cx| this.set("P3", scope.clone(), PRESENCE_ACTIVITY, None, cx)))
                });
                let lead = div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(network_icon(Network::Teams, 16.))
                    .child(div().type_ui().text_color(theme::text()).child(name.clone()));
                let line = div()
                    .min_h(px(52.))
                    .px(px(controls::side()))
                    .py(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(lead)
                            .child(div().pl(px(24.)).type_small().text_color(theme::text_soft()).child(
                                "Sends active presence while tinyclient is focused and you are using it.",
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(reset_slot(reset))
                            .child(switch(SharedString::from(format!("teams-active-{ix}")), &name, on).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    let next = !on;
                                    let stored = (!next).then(|| "off".to_owned());
                                    this.set("P3", scope.clone(), PRESENCE_ACTIVITY, stored, cx);
                                }),
                            )),
                    );
                active_card = active_card.when(ix > 0, |c| c.child(rule())).child(line);
            }
            let gap = if groups.is_empty() { 0. } else { 20. };
            groups.push(
                div()
                    .pt(px(gap))
                    .flex()
                    .flex_col()
                    .child(group_label("Share active presence"))
                    .child(active_card)
                    .child(caption("Turn off if you prefer Teams mobile notifications not to be held back while tinyclient is open.")),
            );
        }
        groups
    }

    fn per_account_rows(&mut self, id: &'static str, cx: &mut Context<Self>) -> Option<Div> {
        let values = prefs::values();
        let accounts = accounts(self, cx);
        let several = |network: Network| accounts.iter().filter(|a| a.key.network == network).count() > 1;
        let mut card = card();
        let mut drawn = 0;
        for (ix, account) in accounts.iter().enumerate() {
            let network = account.key.network;
            // Fixed rows say what the network decides; Discord and Slack have no receipts.
            let (fixed, reason): (Option<&str>, Option<&str>) = match (id, network) {
                ("P1", Network::Telegram) => (Some("Always on"), Some("Telegram always shares typing and recording status and does not let an app turn this off.")),
                ("P2", Network::Telegram) => (Some("Always on"), Some("Telegram does not let an app turn this off.")),
                ("P1", Network::Messages) => (Some("Sent to the phone"), Some("Messages shows typing on your other devices.")),
                ("P2", Network::Messages) => (Some("On your devices"), Some("Messages does not let tinyclient change read receipts.")),
                ("P2", Network::Discord | Network::Slack) => continue,
                _ => (None, None),
            };
            let name = if account.name.is_empty() { network_name(network).to_owned() } else { account.name.clone() };
            let second = if let Some(reason) = reason {
                Some(reason.to_owned())
            } else if id == "P2" {
                Some(if network == Network::Signal {
                    "Off also leaves chats unread on your other devices. Your phone's setting decides too.".to_owned()
                } else {
                    "Off also leaves chats unread on your other devices.".to_owned()
                })
            } else if network == Network::Signal {
                // Signal's switches are a local stop on top of the account: on here never
                // loosens what the phone keeps off, and nothing is written to the phone.
                Some("Your phone's setting decides too; this stops only tinyclient.".to_owned())
            } else if several(network) {
                Some(network_name(network).to_owned())
            } else {
                None
            };
            let lead = div()
                .flex()
                .items_center()
                .gap(px(8.))
                .when(account.link == Link::Expired, |lead| lead.opacity(0.4))
                .child(network_icon(network, 16.))
                .child(div().type_ui().when(phone::active(), |name| name.phone_row()).text_color(theme::text()).child(name.clone()));
            let control: AnyElement = match fixed {
                Some(words) => div().type_ui().text_color(theme::text_soft()).child(words).into_any_element(),
                None => {
                    let scope = account_scope(&account.key);
                    let (key, on, default) = if id == "P1" {
                        (TYPING, values.typing(&account.key), keys::typing_default(network))
                    } else {
                        (RECEIPTS, values.receipts(&account.key), true)
                    };
                    let reset = (on != default).then(|| {
                        let scope = scope.clone();
                        reset_button(SharedString::from(format!("{id}-{ix}-reset")), format!("Reset {name} to {}", if default { "on" } else { "off" }).into())
                            .on_click(cx.listener(move |this, _, _, cx| this.set(id, scope.clone(), key, None, cx)))
                    });
                    let toggle = move |this: &mut SettingsWindow, on: bool, scope: String, cx: &mut Context<SettingsWindow>| {
                        let stored = (on != default).then(|| if on { "on" } else { "off" }.to_owned());
                        this.set(id, scope, key, stored, cx);
                    };
                    div()
                        .flex()
                        .items_center()
                        .child(reset_slot(reset))
                        .child(switch(SharedString::from(format!("{id}-{ix}")), &name, on).on_click(cx.listener(move |this, _, _, cx| toggle(this, !on, scope.clone(), cx))))
                        .into_any_element()
                }
            };
            let step = theme::text_step().max(0) as f32 * 2.;
            let tall = if phone::active() { 12. } else { 0. };
            let line = div()
                .min_h(px(if second.is_some() { 52. } else { 40. } + step + tall))
                .px(px(controls::side()))
                .py(px(if second.is_some() { 8. } else { 6. }))
                .flex()
                .items_center()
                .gap(px(16.))
                .child(div().flex_1().min_w_0().flex().flex_col().gap(px(2.)).child(lead).children(second.map(|line| div().pl(px(24.)).type_small().text_color(theme::text_soft()).child(line))))
                .child(control);
            card = card.when(drawn > 0, |card| card.child(rule())).child(line);
            drawn += 1;
        }
        if drawn == 0 {
            return None;
        }
        let failed = (self.failed == Some(id)).then(|| div().px(px(12.)).pb(px(8.)).type_small().text_color(theme::danger()).child(failure_words(id, true)));
        Some(card.when(self.waits_on_chatd(id, cx), |card| card.opacity(0.4)).children(failed))
    }

    /// The menu button of a device picker (V1, V2). The same width as every other menu; the
    /// whole name is in its tooltip and in the menu.
    fn device_row(&mut self, id: &'static str, cx: &mut Context<Self>) -> Div {
        let (key, picker, noun) = if id == "V1" { (INPUT, Picker::Input, "microphone") } else { (OUTPUT, Picker::Output, "speaker") };
        let choice = prefs::values().device_choice(key);
        let stored = (choice != DeviceChoice::Auto).then_some(());
        let devices = self.devices.clone().unwrap_or_default();
        let listed = devices.listed(picker);
        let means = devices.means(&choice, picker).map(|d| d.name.clone());
        let gone = matches!(choice, DeviceChoice::Device { .. }) && self.devices.is_some() && means.is_none();
        let virtual_picked = devices.means(&choice, picker).is_some_and(|d| d.is_virtual);
        let (shown, whole) = match &choice {
            DeviceChoice::Device { name, .. } if gone => (format!("{name} (not connected)"), format!("{name} (not connected)")),
            DeviceChoice::Device { name, .. } => {
                let name = means.clone().unwrap_or_else(|| name.clone());
                (name.clone(), if virtual_picked { format!("{name} (virtual)") } else { name })
            }
            _ if listed.is_empty() && self.devices.is_some() => (format!("No {noun} found"), format!("No {noun} found")),
            // The device it means now is the menu's to say: here it only crowds the name.
            DeviceChoice::System => ("System default".to_owned(), means.map_or("System default".to_owned(), |name| format!("System default: {name}"))),
            DeviceChoice::Auto => ("Automatic".to_owned(), means.map_or("Automatic".to_owned(), |name| format!("Automatic: {name}"))),
        };
        let stand_in = devices.means(&DeviceChoice::Auto, picker).map_or("another device".to_owned(), |d| d.name.clone());
        let second = if gone {
            Some(format!("Calls use {stand_in} until it is back, then switch back by themselves.").into())
        } else if choice == DeviceChoice::Auto && listed.iter().any(|d| d.default && d.is_virtual) {
            Some("The system default is a virtual device, so calls use your hardware. Pick it to use it.".into())
        } else {
            None
        };
        let anchors = self.anchors.clone();
        let anchor: &'static str = if id == "V1" { "V1-menu" } else { "V2-menu" };
        let label = label_of(id);
        let picker_button = div()
            .id(SharedString::from(format!("{id}-picker")))
            .track_focus(&self.picker_focus[picker as usize])
            .w(px(controls::POPUP_WIDTH))
            .h(px(theme::CONTROL))
            .pl(px(10.))
            .pr(px(8.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::hover())
            .border_1()
            .border_color(theme::border())
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .role(gpui::Role::ComboBox)
            .aria_label(label)
            .aria_value(SharedString::from(whole.clone()))
            .tooltip(crate::gui::components::tip(whole, None))
            .hover(|style| style.bg(theme::selected()).border_color(theme::border_strong()))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .child(div().flex_1().min_w_0().truncate().type_ui().font_weight(theme::MEDIUM).text_color(if stored.is_some() && !gone { theme::text() } else { theme::text_soft() }).child(shown))
            .child(glyph("icons/chevron-down.svg", 14., theme::text_soft()))
            .child(canvas(move |bounds, _, _| { anchors.borrow_mut().insert(anchor, bounds); }, |_, _, _, _| {}).absolute().top_0().left_0().size_full())
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.picker == Some(picker) {
                    this.close_picker(window, cx);
                } else {
                    this.open_picker(picker, window, cx);
                }
            }));
        let reset = stored.as_ref().map(|_| {
            reset_button(SharedString::from(format!("{id}-reset")), format!("Reset {label} to automatic").into())
                .on_click(cx.listener(move |this, _, _, cx| this.set(id, GLOBAL.into(), key, None, cx)))
        });
        row(label, second, div().flex().items_center().child(reset_slot(reset)).child(picker_button))
    }

    /// The camera picker (V22): the same menu button as the microphone's, over
    /// `mediad --cameras`. Nothing chosen is the first camera the system lists.
    fn camera_row(&mut self, cx: &mut Context<Self>) -> Div {
        let id = "V22";
        let picker = Picker::Camera;
        let choice = prefs::values().device_choice(CAMERA);
        let stored = (choice != DeviceChoice::Auto).then_some(());
        let listed = self.cameras.clone().unwrap_or_default();
        let means = camera_means(&choice, &listed).map(|camera| camera.name.clone());
        let gone = matches!(choice, DeviceChoice::Device { .. }) && self.cameras.is_some() && means.is_none();
        let (shown, whole) = match &choice {
            DeviceChoice::Device { name, .. } if gone => (format!("{name} (not connected)"), format!("{name} (not connected)")),
            DeviceChoice::Device { name, .. } => {
                let name = means.clone().unwrap_or_else(|| name.clone());
                (name.clone(), name)
            }
            _ if listed.is_empty() && self.cameras.is_some() => ("No camera found".to_owned(), "No camera found".to_owned()),
            _ if self.cameras.is_none() => ("Automatic".to_owned(), "Automatic: looking for cameras".to_owned()),
            _ => ("Automatic".to_owned(), means.map_or("Automatic".to_owned(), |name| format!("Automatic: {name}"))),
        };
        let second = gone.then(|| "Calls use the first camera found until it is back.".into());
        if self.cameras.is_none() {
            self.list_cameras(cx);
        }
        let anchors = self.anchors.clone();
        let anchor: &'static str = "V22-menu";
        let label = label_of(id);
        let picker_button = div()
            .id(SharedString::from(format!("{id}-picker")))
            .track_focus(&self.picker_focus[picker as usize])
            .w(px(controls::POPUP_WIDTH))
            .h(px(theme::CONTROL))
            .pl(px(10.))
            .pr(px(8.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::hover())
            .border_1()
            .border_color(theme::border())
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .role(gpui::Role::ComboBox)
            .aria_label(label)
            .aria_value(SharedString::from(whole.clone()))
            .tooltip(crate::gui::components::tip(whole, None))
            .hover(|style| style.bg(theme::selected()).border_color(theme::border_strong()))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .child(div().flex_1().min_w_0().truncate().type_ui().font_weight(theme::MEDIUM).text_color(if stored.is_some() && !gone { theme::text() } else { theme::text_soft() }).child(shown))
            .child(glyph("icons/chevron-down.svg", 14., theme::text_soft()))
            .child(canvas(move |bounds, _, _| { anchors.borrow_mut().insert(anchor, bounds); }, |_, _, _, _| {}).absolute().top_0().left_0().size_full())
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.picker == Some(picker) {
                    this.close_picker(window, cx);
                } else {
                    this.open_picker(picker, window, cx);
                }
            }));
        let reset = stored.as_ref().map(|_| {
            reset_button(SharedString::from(format!("{id}-reset")), format!("Reset {label} to automatic").into())
                .on_click(cx.listener(move |this, _, _, cx| this.set(id, GLOBAL.into(), CAMERA, None, cx)))
        });
        row(label, second, div().flex().items_center().child(reset_slot(reset)).child(picker_button))
    }

    /// Under the camera row: what the chosen camera sees, as `mediad --cameras` last saw it,
    /// and a button to look again. A still, not a stream: the picture is one frame.
    fn camera_preview(&mut self, cx: &mut Context<Self>) -> Div {
        let choice = prefs::values().device_choice(CAMERA);
        let listed = self.cameras.clone().unwrap_or_default();
        let picture = camera_means(&choice, &listed).map(|camera| camera.thumbnail.clone()).filter(|path| !path.is_empty());
        let words = match (&self.cameras, &picture) {
            (None, _) => "Looking at your cameras…",
            (Some(listed), _) if listed.is_empty() => "No camera was found.",
            (_, None) => "This camera gave no picture.",
            (_, Some(_)) => "What this camera sees, as of a moment ago. Everyone in a call sees it this way.",
        };
        let stacked = self.width < 530.;
        let frame = div()
            .flex_none()
            .w(px(320.))
            .h(px(180.))
            .rounded(px(8.))
            .bg(gpui::rgb(0x000000))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .child(match picture {
                Some(path) => img(std::path::PathBuf::from(path)).size_full().object_fit(ObjectFit::Contain).into_any_element(),
                None => glyph("icons/video.svg", 28., theme::text_faint()).into_any_element(),
            });
        let again = button("V22-again", ButtonKind::Secondary, if self.cameras_reading { "Looking…" } else { "Look again" })
            .h(px(28.))
            .on_click(cx.listener(|this, _, _, cx| this.list_cameras(cx)));
        div()
            .px(px(12.))
            .py(px(10.))
            .flex()
            .gap(px(14.))
            .items_start()
            .when(stacked, |layout| layout.flex_col())
            .child(frame)
            .child(div().when(!stacked, |info| info.flex_1()).min_w_0().flex().flex_col().items_start().gap(px(10.)).child(caption(words).px_0()).child(again))
    }

    /// A picker's choices in menu order, by the value stored and the words shown: Automatic,
    /// System default, the hardware, the virtual devices, then the chosen one if it is not
    /// connected. A camera's: Automatic, then each camera.
    pub(super) fn picker_choices(&self, picker: Picker) -> Vec<(Option<String>, String)> {
        if picker == Picker::Camera {
            let listed = self.cameras.clone().unwrap_or_default();
            let first = listed.first().map_or("Automatic".to_owned(), |camera| format!("Automatic ({})", camera.name));
            let mut choices = vec![(None, first)];
            choices.extend(listed.iter().map(|camera| (DeviceChoice::device(&camera.name, &camera.id).value(), camera.name.clone())));
            let choice = prefs::values().device_choice(CAMERA);
            if let DeviceChoice::Device { name, .. } = &choice {
                if camera_means(&choice, &listed).is_none() {
                    choices.push((choice.value(), format!("{name} (not connected)")));
                }
            }
            return choices;
        }
        let devices = self.devices.clone().unwrap_or_default();
        let listed = devices.listed(picker);
        let key = if picker == Picker::Input { INPUT } else { OUTPUT };
        let now = |choice: DeviceChoice, words: &str| match devices.means(&choice, picker) {
            Some(device) => format!("{words} ({})", device.name),
            None => words.to_owned(),
        };
        let mut choices = vec![(None, now(DeviceChoice::Auto, "Automatic")), (DeviceChoice::System.value(), now(DeviceChoice::System, "System default"))];
        let device = |d: &protocol::AudioDevice| {
            let words = if d.is_virtual { format!("{} (virtual)", d.name) } else { d.name.clone() };
            (DeviceChoice::device(&d.name, &d.id).value(), words)
        };
        choices.extend(listed.iter().filter(|d| !d.is_virtual).map(device));
        choices.extend(listed.iter().filter(|d| d.is_virtual).map(device));
        let choice = prefs::values().device_choice(key);
        if let DeviceChoice::Device { name, .. } = &choice {
            if devices.means(&choice, picker).is_none() {
                choices.push((choice.value(), format!("{name} (not connected)")));
            }
        }
        choices
    }

    /// Which of [`Self::picker_choices`] is the one chosen.
    pub(super) fn picker_checked(&self, picker: Picker) -> usize {
        if picker == Picker::Camera {
            let choice = prefs::values().device_choice(CAMERA);
            let listed = self.cameras.clone().unwrap_or_default();
            return match &choice {
                DeviceChoice::Device { .. } => 1 + listed.iter().position(|camera| camera_is(&choice, camera)).unwrap_or(listed.len()),
                _ => 0,
            };
        }
        let key = if picker == Picker::Input { INPUT } else { OUTPUT };
        let choice = prefs::values().device_choice(key);
        let devices = self.devices.clone().unwrap_or_default();
        let listed = devices.listed(picker);
        match &choice {
            DeviceChoice::Auto => 0,
            DeviceChoice::System => 1,
            DeviceChoice::Device { .. } => {
                let ordered = listed.iter().filter(|d| !d.is_virtual).chain(listed.iter().filter(|d| d.is_virtual));
                let found = ordered.clone().position(|d| choice.is(d, listed));
                2 + found.unwrap_or(ordered.count())
            }
        }
    }

    pub(super) fn device_menu(&mut self, picker: Picker, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let anchor = match picker {
            Picker::Input => "V1-menu",
            Picker::Output => "V2-menu",
            Picker::Camera => "V22-menu",
        };
        let bounds = self.anchors.borrow().get(anchor).copied()?;
        let checked = self.picker_checked(picker);
        let choices = self.picker_choices(picker);
        let cursor = self.menu_cursor.min(choices.len().saturating_sub(1));
        // As wide as the system's names, up to 440, so two devices that differ only at the end
        // can be told apart; never narrower than the button.
        let mut items = menu().min_w(px(bounds.size.width.into())).max_w(px(440.));
        for (ix, (value, words)) in choices.into_iter().enumerate() {
            if ix == 1 {
                items = items.child(menu_separator());
            }
            let item = menu_item_check(("device", ix), ix == checked, words, None)
                .when(ix == cursor, |item| item.bg(theme::selected()))
                .on_click(cx.listener(move |this, _, window, cx| this.pick_device(picker, value.clone(), window, cx)));
            items = items.child(item);
        }
        let room = crate::gui::components::place::max_height(Place::Below(bounds), (window.viewport_size().width.into(), window.viewport_size().height.into()));
        let items = items.id("settings-device-items").max_h(px(room)).overflow_y_scroll().track_scroll(&self.menu_scroll);
        let menu = div()
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                if this.menu_key(picker, &event.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.picker = None;
                cx.notify();
            }))
            .child(items);
        Some(placed("device-menu", Place::Below(bounds), Layer::Menu, window, menu))
    }

    /// V3 and V6 on one row: the live meter with its Test button, and under it the
    /// sensitivity slider whose thumb sits under the meter's line.
    fn meter_row(&mut self, cx: &mut Context<Self>) -> Div {
        let gate = self.pending.get("V6").copied().unwrap_or_else(|| prefs::values().number(SENSITIVITY));
        let in_call = self.shell.upgrade().and_then(|shell| shell.read(cx).snapshot.as_ref()?.call.clone());
        let level = match (&in_call, self.testing) {
            (Some(call), Some(_)) => call.level,
            (None, Some(_)) => self.level,
            _ => None,
        };
        let testing = self.testing.is_some();
        let test = button("V3", ButtonKind::Secondary, if testing { "Stop" } else { "Test" })
            .w(px(controls::VALUE_BOX + controls::VALUE_GAP - 8.))
            .on_click(cx.listener(|this, _, _, cx| {
                if this.reachable(cx) {
                    this.toggle_test(cx);
                }
            }));
        let push = prefs::values().on(PUSH_TO_TALK);
        let second = match (testing, push) {
            (true, false) => "Yellow is below your sensitivity. Green is what others would hear. Red means you're clipping.",
            (true, true) => "Speak normally. In push to talk the key opens your microphone, not the line. Red means you're clipping.",
            (false, false) => "Yellow is below the line (nothing sent). Green would open the mic. Red is clipping.",
            (false, true) => "In push to talk the line does nothing; it is used when you go back to voice activation.",
        };
        let label = |words: &'static str| div().flex_none().type_ui().text_color(theme::text()).child(words);
        let meter = div()
            .id("V3-meter")
            .role(gpui::Role::Meter)
            .aria_label("Input level")
            .aria_numeric_value(f64::from(level.unwrap_or(0)))
            .child(controls::meter(level, gate));
        div()
            .px(px(12.))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(div().h(px(28.)).flex().items_center().child(label("Input level")).child(div().flex_1()).child(div().w(px(controls::RESET_SLOT))).child(meter).child(div().w(px(8.))).child(test))
            // The value box and its gap are as wide as the Test button and its gap: the track
            // sits under the meter and the value ends where every other value does.
            .child(div().flex().items_center().child(label("Sensitivity")).child(div().flex_1()).child(self.slider_control("V6", cx)))
            .child(div().pt(px(2.)).type_small().text_color(theme::text_soft()).child(second))
    }

    /// V13, V15 to V17: a key recorder (design 3.8). Click, then press a key, a key with
    /// modifiers, a modifier alone, or the middle or a side mouse button; Esc cancels and ⌫
    /// clears. A key another action has is refused in words and the old one stays.
    fn key_row(&mut self, id: &'static str, cx: &mut Context<Self>) -> Div {
        let label = label_of(id);
        let Some(action) = key_action(id) else {
            return div();
        };
        let bound = prefs::values().hotkey(action.key());
        let recording = self.recording == Some(id);
        let shown: AnyElement = match (recording, bound) {
            (true, _) => div().type_ui().text_color(theme::text()).child("Press a key…").into_any_element(),
            (false, Some(binding)) => keycap(binding.label()).into_any_element(),
            (false, None) => div().type_ui().text_color(theme::text_faint()).child("Click to record").into_any_element(),
        };
        let mut field = div()
            .id(SharedString::from(format!("{id}-key")))
            .w(px(140.))
            .h(px(28.))
            .px(px(8.))
            .rounded(px(theme::R_CONTROL))
            .border_1()
            .border_color(if recording { theme::accent() } else { theme::border() })
            .flex()
            .items_center()
            .cursor_pointer()
            .tab_index(0)
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!("{label}: {}", bound.map_or("none".to_owned(), |b| b.label()))))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .child(shown)
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.recording == Some(id) {
                    this.stop_recording(cx);
                } else {
                    this.start_recording(id, window, cx);
                }
            }));
        if recording {
            field = field
                .track_focus(&self.recorder_focus)
                .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                    if this.recording != Some(id) {
                        return;
                    }
                    cx.stop_propagation();
                    match event.keystroke.key.as_str() {
                        "escape" => this.stop_recording(cx),
                        "backspace" if !event.keystroke.modifiers.modified() => this.recorded(None, cx),
                        _ => {
                            if let Some(binding) = hotkeys::binding_of(&event.keystroke) {
                                this.recorded(Some(binding), cx);
                            }
                        }
                    }
                }))
                .on_modifiers_changed(cx.listener(move |this, event: &gpui::ModifiersChangedEvent, _, cx| {
                    if this.recording != Some(id) {
                        return;
                    }
                    let now = event.modifiers;
                    if now.modified() {
                        let held = &mut this.held_modifiers;
                        held.control |= now.control;
                        held.alt |= now.alt;
                        held.shift |= now.shift;
                        held.platform |= now.platform;
                    } else {
                        // Let go with no other key: the modifier alone is the key.
                        let alone = hotkeys::modifier_binding(std::mem::take(&mut this.held_modifiers));
                        if alone.is_some() {
                            this.recorded(alone, cx);
                        }
                    }
                }));
        }
        let reset = bound.map(|_| {
            reset_button(SharedString::from(format!("{id}-reset")), format!("Clear {label}").into()).on_click(cx.listener(move |this, _, _, cx| {
                this.stop_recording(cx);
                this.set(id, GLOBAL.into(), action.key(), None, cx);
            }))
        });
        let side = bound.is_some_and(|b| matches!(b.key, protocol::hotkey::Key::Mouse4 | protocol::hotkey::Key::Mouse5)) && !hotkeys::side_buttons();
        let second = match action {
            Action::Priority => Some("Push to talk that also asks to be heard over everyone, where you hold priority speech."),
            _ if side && !hotkeys::wayland_session() => Some("This system doesn't show the mouse's side buttons to apps. Pick a key."),
            _ => None,
        };
        let portal = hotkeys::portal_trigger(action).map(|trigger| format!("Desktop shortcut: {trigger}")).or_else(|| {
            (hotkeys::wayland_session() && bound.is_some()).then(|| {
                if bound.is_some_and(|binding| binding.key.is_mouse()) {
                    "The Wayland shortcut portal has no standard mouse-button binding. Pick a keyboard key.".to_owned()
                } else {
                    "No desktop shortcut is active for this action.".to_owned()
                }
            })
        });
        let clash = self.clash.as_ref().filter(|(row, _)| *row == id).map(|(_, words)| div().px(px(12.)).pb(px(8.)).type_small().text_color(theme::danger()).child(words.clone()));
        let failed = self.failed.filter(|row| *row == id).map(|row| div().px(px(12.)).pb(px(8.)).type_small().text_color(theme::danger()).child(failure_words(row, self.reachable(cx))));
        let waiting = self.waits_on_chatd(id, cx);
        let lit = self.highlight == Some(id);
        div()
            .flex()
            .flex_col()
            .rounded(px(theme::R_CARD))
            .when(lit, |row| row.bg(theme::selected()))
            .when(waiting, |row| row.opacity(0.4))
            .child(row(label, second.map(SharedString::from), div().flex().items_center().child(reset_slot(reset)).child(field)))
            .children(portal.map(|words| div().px(px(12.)).pb(px(8.)).type_small().text_color(theme::text_soft()).child(words)))
            .children(clash)
            .children(failed)
    }

    /// D1: what tinyclient keeps on this Mac, as a two-part bar.
    fn usage(&mut self, cx: &mut Context<Self>) -> Div {
        let Some((messages, files, chats)) = self.storage.clone() else {
            return row("Storage used", None, div().type_ui().text_color(theme::text_soft()).child("Counting…"));
        };
        let (message_words, file_words, total_words) = usage_words(messages, files);
        let total = (messages + files).max(1);
        let share = messages as f32 / total as f32;
        let legend = |color: gpui::Rgba, words: String| div().flex().items_center().gap(px(6.)).child(div().size(px(8.)).rounded(px(2.)).bg(color)).child(words);
        div()
            .px(px(controls::side()))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1().type_ui().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(crate::host::on_here(&total_words)))
                    .when(!phone::active(), |line| {
                        line.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(button("D1-export", ButtonKind::Secondary, "Export all…").on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm = Some(Confirm::ExportAll);
                                    cx.notify();
                                })))
                                .child(button("D1", ButtonKind::Ghost, crate::host::REVEAL).on_click(cx.listener(|_, _, _, cx| cx.open_with_system(&protocol::support_dir())))),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .h(px(8.))
                    .rounded(px(4.))
                    .overflow_hidden()
                    .flex()
                    .bg(theme::raised())
                    .child(div().w(gpui::relative(share)).h_full().bg(theme::accent()))
                    .when(files > 0, |bar| bar.child(div().flex_1().h_full().bg(theme::positive()))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x(px(16.))
                    .gap_y(px(4.))
                    .type_small()
                    .text_color(theme::text_soft())
                    .child(legend(theme::accent(), format!("Messages {message_words}")))
                    .child(legend(theme::positive(), format!("Images and files {file_words}"))),
            )
            .children((!chats.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .pt(px(4.))
                    .child(div().type_small().text_color(theme::text_faint()).child("By chat"))
                    .children(chats.iter().take(12).map(|chat| {
                        let name = if chat.title.is_empty() { chat.conversation.id.clone() } else { chat.title.clone() };
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .type_small()
                            .text_color(theme::text_soft())
                            .child(div().flex_1().min_w_0().child(name))
                            .child(megabytes(chat.bytes))
                    }))
            }))
    }

    /// P4: a longer time applies at once; a shorter one asks first, with what it deletes.
    fn pick_retention(&mut self, days: u32, cx: &mut Context<Self>) {
        if !self.reachable(cx) {
            return;
        }
        if days >= prefs::values().number(KEEP_DAYS) {
            let stored = (days != Values::default_number(KEEP_DAYS)).then(|| days.to_string());
            self.set("P4", GLOBAL.into(), KEEP_DAYS, stored, cx);
            return;
        }
        self.confirm = Some(Confirm::Retention { days, prunable: None });
        self.off_thread(cx, move || crate::client::ask(&Request::Prunable { days }), move |this, answer, cx| {
            if let (Some(Confirm::Retention { days: asked, prunable }), Ok(Response::Prunable { messages, bytes })) = (&mut this.confirm, answer) {
                if *asked == days {
                    *prunable = Some((messages, bytes));
                    cx.notify();
                }
            }
        });
        cx.notify();
    }

    pub(super) fn modal(&mut self, confirm: &Confirm, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        match confirm.clone() {
            Confirm::SignOut(account) => self.sign_out_modal(&account, cx),
            Confirm::EditProfile(account) => self.edit_profile_modal(&account, window, cx),
            Confirm::TinyEverywhere(account) => self.tiny_everywhere_modal(&account, cx),
            Confirm::TinyDeleteAccount(account) => self.tiny_delete_account_modal(&account, cx),
            Confirm::Retention { days, prunable } => modal_panel(
                format!("Delete messages older than {days} days?"),
                vec![retention_words(prunable)],
                button("retention-confirm", ButtonKind::Danger, "Delete").on_click(cx.listener(move |this, _, _, cx| {
                    this.confirm = None;
                    this.set("P4", GLOBAL.into(), KEEP_DAYS, Some(days.to_string()), cx);
                })),
                cx,
            ),
            Confirm::ExportAll => modal_panel(
                "Export everything cached on this device?",
                vec![
                    "Saves each account's cached conversations as messages.json, index.html, and on-disk media files. Only messages already cached on this device are included; member lists are omitted.".to_owned(),
                    "Warning: the export is written as unencrypted files on disk, including messages that were end-to-end encrypted in transit.".to_owned(),
                ],
                button("export-all-confirm", ButtonKind::Primary, "Export unencrypted").on_click(cx.listener(|this, _, _, cx| {
                    this.confirm = None;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    let dest = protocol::support_dir().join("exports").join(format!("all-{now}"));
                    let dest_str = dest.to_string_lossy().into_owned();
                    let req = Request::Export {
                        scope: protocol::ExportScope::All,
                        destination: dest_str,
                        since: None,
                        until: None,
                        include_files: true,
                    };
                    this.off_thread(cx, move || crate::client::ask(&req), move |this, answer, cx| match answer {
                        Ok(Response::Exported { path, .. }) => cx.open_with_system(std::path::Path::new(&path)),
                        // A long export outlasts the wait for its answer and goes on in the
                        // background: the folder it is filling is shown.
                        Err(_) if dest.is_dir() => cx.open_with_system(&dest),
                        _ => {
                            this.failed = Some("D1");
                            cx.notify();
                        }
                    });
                    cx.notify();
                })),
                cx,
            ),
            Confirm::Clear => modal_panel(
                "Clear saved messages and files?",
                vec![crate::host::clear_saved()],
                button("clear-confirm", ButtonKind::Danger, "Clear").on_click(cx.listener(|this, _, _, cx| {
                    this.confirm = None;
                    this.off_thread(cx, || crate::client::ask(&Request::Clear), |this, answer, cx| {
                        if !matches!(answer, Ok(Response::Ok)) {
                            this.failed = Some("D3");
                        }
                        this.read_storage(cx);
                        cx.notify();
                    });
                    cx.notify();
                })),
                cx,
            ),
            Confirm::Reset => modal_panel(
                "Reset every setting to its default?",
                vec!["Accounts, messages and files are not touched.".to_owned()],
                button("reset-confirm", ButtonKind::Danger, "Reset").on_click(cx.listener(|this, _, _, cx| {
                    this.confirm = None;
                    this.reset_all(cx);
                })),
                cx,
            ),
        }
    }

    fn set_lock(&mut self, change: impl FnOnce(&mut crate::gui::lock::Policy), cx: &mut Context<Self>) {
        let mut policy = crate::gui::lock::policy();
        change(&mut policy);
        crate::gui::lock::set_policy(policy);
        let _ = self.shell.update(cx, |shell, cx| {
            shell.save_prefs(cx);
            cx.notify();
        });
        cx.refresh_windows();
    }

    /// B3: chatd's settings, the window's own, and the text size, all to their defaults.
    fn reset_all(&mut self, cx: &mut Context<Self>) {
        let section = prefs::choices().section;
        prefs::set_choices(Choices { section, ..Choices::default() });
        prefs::set_trusted_links(Default::default());
        crate::gui::lock::set_policy(crate::gui::lock::Policy::default());
        theme::set_text_step(0);
        anim::set_autoplay(Autoplay::default());
        self.pending.clear();
        let _ = self.shell.update(cx, |shell, cx| {
            shell.save_prefs(cx);
            cx.notify();
        });
        cx.refresh_windows();
        self.off_thread(cx, || crate::client::ask(&Request::ResetSettings), |this, answer, cx| {
            if !matches!(answer, Ok(Response::Ok)) {
                this.failed = Some("B3");
            }
            let _ = this.shell.update(cx, |shell, cx| shell.load_settings(cx));
            cx.notify();
        });
    }

    fn save_debug_log(&mut self, cx: &mut Context<Self>) {
        self.off_thread(cx, crate::gui::logs::save_bundles, |this, paths, cx| {
            this.log_note = Some((std::time::Instant::now(), crate::gui::logs::saved_note(&paths)));
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(std::time::Duration::from_secs(4)).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        });
    }

    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let text = shell.read(cx).diagnostics();
        self.off_thread(cx, move || super::super::app::with_memory(text), |this, text, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            this.copied = Some(std::time::Instant::now());
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(std::time::Duration::from_secs(4)).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        });
    }

    /// Leaves a shortcut with no key.
    fn clear_chord(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let _ = crate::gui::keymap::live_unbind(id);
        self.chord = None;
        self.chord_clash = None;
        crate::gui::rebind_keys(cx);
        cx.notify();
    }

    fn take_chord(&mut self, id: &'static str, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.is_ime_in_progress() {
            return;
        }
        let bare = !event.keystroke.modifiers.modified();
        if event.keystroke.key == "escape" && bare {
            self.chord = None;
            cx.notify();
            return;
        }
        if event.keystroke.key == "backspace" && bare {
            crate::gui::keymap::live_reset_one(id);
            self.chord = None;
            self.chord_clash = None;
            crate::gui::rebind_keys(cx);
            cx.notify();
            return;
        }
        if event.keystroke.key == "delete" && bare {
            self.clear_chord(id, cx);
            return;
        }
        match crate::gui::keymap::live_rebind(id, &event.keystroke.unparse()) {
            Ok(()) => {
                self.chord = None;
                self.chord_clash = None;
                crate::gui::rebind_keys(cx);
            }
            Err(err) => self.chord_clash = Some(err.words()),
        }
        cx.notify();
    }

    /// One shortcut line. A command with an id takes a click, then the next key.
    fn shortcut_row(&mut self, command: &str, fallback: &str, id: Option<&'static str>, cx: &mut Context<Self>) -> AnyElement {
        let capturing = id.is_some_and(|id| self.chord == Some(id));
        let unbound = id.is_some_and(crate::gui::keymap::is_unbound);
        let glyph = id.map(crate::gui::keymap::glyph_for).filter(|glyph| !glyph.is_empty()).unwrap_or_else(|| fallback.to_owned());
        let keys = |capturing: bool, glyph: String| -> AnyElement {
            if capturing {
                div().type_small().text_color(theme::accent_text()).child("Press a key…").into_any_element()
            } else if unbound {
                div().type_small().text_color(theme::text_faint()).child("None").into_any_element()
            } else {
                div().flex().gap(px(2.)).child(keycap(glyph)).into_any_element()
            }
        };
        let label = |command: &str| div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text()).child(command.to_owned());
        let Some(id) = id else {
            return div().h(px(32.)).px(px(12.)).flex().items_center().child(label(command)).child(keys(false, glyph)).into_any_element();
        };
        let mut row = div()
            .id(SharedString::from(format!("shortcut-{id}")))
            .h(px(32.))
            .px(px(12.))
            .flex()
            .items_center()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.chord = Some(id);
                this.chord_clash = None;
                window.focus(&this.chord_focus, cx);
                cx.notify();
            }))
            .child(label(command))
            .child(keys(capturing, glyph));
        if capturing {
            row = row.child(
                div()
                    .id(SharedString::from(format!("shortcut-{id}-none")))
                    .ml(px(8.))
                    .px(px(6.))
                    .rounded(px(theme::R_CONTROL))
                    .type_small()
                    .text_color(theme::text_soft())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::hover()))
                    .tooltip(crate::gui::components::tip("Leave with no key", Some("Delete")))
                    .child("None")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.clear_chord(id, cx);
                    })),
            );
            row = row.track_focus(&self.chord_focus).on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if this.chord != Some(id) {
                    return;
                }
                cx.stop_propagation();
                this.take_chord(id, event, cx);
            }));
        }
        row.into_any_element()
    }

    /// The Shortcuts section, or its lines that match `query`.
    pub(super) fn shortcuts(&mut self, query: &str, cx: &mut Context<Self>) -> Div {
        let mut column = div().flex().flex_col();
        if query.is_empty() {
            column = column.child(caption(crate::host::SHORTCUTS_CAPTION).pt(px(0.)).pb(px(14.)));
            if crate::gui::keymap::dirty() {
                column = column.child(
                    button("reset-shortcuts", ButtonKind::Ghost, "Reset shortcuts")
                        .mb(px(12.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            crate::gui::keymap::live_reset();
                            this.chord = None;
                            this.chord_clash = None;
                            crate::gui::rebind_keys(cx);
                            cx.notify();
                        })),
                );
            }
        }
        if let Some(words) = self.chord_clash.clone() {
            column = column.child(div().pb(px(8.)).type_small().text_color(theme::danger()).child(words));
        }
        let (open_in, places) = self.shell.upgrade().map(|shell| {
            let shell = shell.read(cx);
            let open_in = shell.open.as_ref().map(|key| format!("Open in {}", key.network.label()));
            let modes = shell.places();
            let names = modes
                .into_iter()
                .skip(2)
                .take(7)
                .map(|mode| match mode {
                    crate::gui::sidebar::Mode::Network(network) => network.label().to_owned(),
                    crate::gui::sidebar::Mode::Space(key) => shell.spaces.iter().find(|space| space.key == key).map(|space| space.name.clone()).unwrap_or(key.id),
                    crate::gui::sidebar::Mode::Inbox => "Inbox".to_owned(),
                    crate::gui::sidebar::Mode::People => "People".to_owned(),
                })
                .collect::<Vec<_>>();
            (open_in, rows::place_keys(&names))
        }).unwrap_or_else(|| (None, Vec::new()));
        let found = rows::shortcuts(query);
        let mut menus: Vec<&str> = Vec::new();
        for shortcut in &found {
            if !menus.contains(&shortcut.menu) {
                menus.push(shortcut.menu);
            }
        }
        let query_folded = query.trim().to_lowercase();
        let place_hits: Vec<(usize, &rows::PlaceKey)> = places.iter().enumerate().filter(|(_, place)| !query_folded.is_empty() && place.command.to_lowercase().contains(&query_folded)).collect();
        for (ix, name) in menus.iter().enumerate() {
            let mut card = card();
            let mut n = 0;
            for shortcut in found.iter().filter(|s| s.menu == *name) {
                if *name == "View" && shortcut.command == "Quick Switcher" {
                    for (pix, place) in places.iter().enumerate().filter(|(_, place)| query_folded.is_empty() || place.command.to_lowercase().contains(&query_folded)) {
                        card = card.when(n > 0, |card| card.child(rule())).child(self.shortcut_row(&place.command, place.keys, crate::gui::keymap::place_id(pix + 2), cx));
                        n += 1;
                    }
                }
                let command = if shortcut.command == "Open in App" { open_in.clone().unwrap_or_else(|| shortcut.command.to_owned()) } else { shortcut.command.to_owned() };
                // Undo, Redo, Cut, Copy, Paste and Select All stay the platform's own keys.
                let id = crate::gui::keymap::id_for(shortcut.command);
                card = card.when(n > 0, |card| card.child(rule())).child(self.shortcut_row(&command, shortcut.keys, id, cx));
                n += 1;
            }
            // In search results each group says where it is, as every other result does.
            let label = if query.is_empty() {
                group_label(*name)
            } else {
                div().pl(px(12.)).pb(px(4.)).type_small().text_color(theme::text_faint()).child(format!("Shortcuts › {name}"))
            };
            let gap = if query.is_empty() { 20. } else { 12. };
            column = column.child(div().when(ix > 0, |group| group.pt(px(gap))).flex().flex_col().child(label).child(card));
        }
        // A rail place is not a static shortcut row. A search for its name still lists it.
        if !place_hits.is_empty() && !found.iter().any(|shortcut| shortcut.menu == "View" && shortcut.command == "Quick Switcher") {
            let mut card = card();
            for (n, (pix, place)) in place_hits.iter().enumerate() {
                card = card.when(n > 0, |card| card.child(rule())).child(self.shortcut_row(&place.command, place.keys, crate::gui::keymap::place_id(pix + 2), cx));
            }
            let label = div().pl(px(12.)).pb(px(4.)).type_small().text_color(theme::text_faint()).child("Shortcuts › View");
            column = column.child(div().flex().flex_col().child(label).child(card));
        }
        let messages: Vec<_> = crate::gui::keymap::message_rows().into_iter().filter(|row| query_folded.is_empty() || row.title.to_lowercase().contains(&query_folded)).collect();
        if !messages.is_empty() {
            let mut card = card();
            for (n, row) in messages.iter().enumerate() {
                let glyph = row.glyph.clone();
                card = card.when(n > 0, |card| card.child(rule())).child(self.shortcut_row(row.title, &glyph, Some(row.id), cx));
            }
            let label = if query.is_empty() {
                group_label("Messages")
            } else {
                div().pl(px(12.)).pb(px(4.)).type_small().text_color(theme::text_faint()).child("Shortcuts › Messages")
            };
            column = column.child(div().pt(px(if query.is_empty() { 20. } else { 12. })).flex().flex_col().child(label).child(card));
        }
        column
    }

    fn update_status(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let (words, label) = match crate::update::shown() {
            crate::update::Shown::Ready { version } => (format!("Version {version} is ready. Restart to install it."), Some("Restart now")),
            crate::update::Shown::Available { version, .. } => {
                let label = if crate::update::install_into().is_some() { "Install" } else { "Download" };
                (format!("Version {version} is available."), Some(label))
            }
            crate::update::Shown::Failed { version } => (format!("Couldn't install {version}. Will try again tomorrow."), None),
            crate::update::Shown::Quiet => return None,
        };
        let action = label.map(|label| {
            button("about-update", ButtonKind::Ghost, label).h(px(24.)).on_click(cx.listener(|this, _, _, cx| this.install_shown(cx)))
        });
        Some(
            div()
                .pt(px(4.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().type_small().text_color(theme::text_soft()).child(words))
                .children(action),
        )
    }

    fn install_shown(&mut self, cx: &mut Context<Self>) {
        match crate::update::shown() {
            crate::update::Shown::Ready { .. } => {
                crate::update::reopen_after_quit();
                cx.quit();
            }
            crate::update::Shown::Available { page, .. } => {
                if crate::update::install_into().is_some() {
                    self.off_thread(cx, || crate::update::pursue(crate::update::Policy::Install), |this, _, cx| {
                        let _ = this.shell.update(cx, |shell, cx| {
                            shell.layout_state.update_alert = true;
                            cx.notify();
                        });
                        cx.notify();
                    });
                } else {
                    cx.open_url(&page);
                }
            }
            _ => {}
        }
    }

    fn about(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        // The commit tells two builds of the same version apart.
        let version = match crate::update::short_commit() {
            Some(commit) => format!("Version {} ({commit})", env!("CARGO_PKG_VERSION")),
            None => format!("Version {}", env!("CARGO_PKG_VERSION")),
        };
        let status = self.update_status(cx);
        let header = if phone::active() {
            div()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(4.))
                .pb(px(12.))
                .child(crate::gui::components::brand_mark(64.))
                .child(div().pt(px(2.)).type_headline().text_color(theme::text()).child("tinyclient"))
                .child(div().type_small().text_color(theme::text_faint()).child(version))
                .children(status)
        } else {
            div()
                .w_full()
                .pt(px(8.))
                .pb(px(12.))
                .px(px(controls::side()))
                .flex()
                .items_center()
                .gap(px(14.))
                .child(crate::gui::components::brand_mark(48.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().type_headline().text_color(theme::text()).child("tinyclient"))
                        .child(div().type_small().text_color(theme::text_faint()).child(version))
                        .children(status),
                )
        };
        // A phone has no folder to show, nor a debug log to save into one (B2).
        let tools = if phone::active() { self.group(&["B1", "B3"], None, window, cx) } else { self.group(&["B1", "B2", "B4", "B3"], None, window, cx) };
        let credits = div()
            .w_full()
            .pt(px(10.))
            .px(px(controls::side()))
            .when(phone::active(), |line| line.text_center())
            .type_micro()
            .text_color(theme::text_faint())
            .child("Icons: Dashboard Icons (Apache-2.0) · Lucide (ISC)");
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().w_full().child(tools))
            .child(credits)
    }

    /// Search results: each a breadcrumb and its live row, best first; or the honest line.
    pub(super) fn results(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let query = self.query.clone();
        let sections = self.section_matches();
        let mut found: Vec<&'static Row> = rows::search(&query).into_iter().filter(|row| !self.phone || (super::on_phone(row.section) && !PHONE_LESS.contains(&row.id))).collect();
        // Input level already contains the live sensitivity control. A second copy
        // would share its focus and slider anchor in the same result list.
        if found.iter().any(|row| row.id == "V3") {
            found.retain(|row| row.id != "V6");
        }
        // A phone has no keyboard shortcuts to find.
        let keys = if phone::active() { Vec::new() } else { rows::shortcuts(&query) };
        let folded = query.trim().to_lowercase();
        let place_hit = !self.phone && folded.len() >= 2 && self.shell.upgrade().is_some_and(|shell| {
            let shell = shell.read(cx);
            shell.places().into_iter().skip(2).take(7).any(|mode| {
                let name = match mode {
                    crate::gui::sidebar::Mode::Network(network) => network.label().to_owned(),
                    crate::gui::sidebar::Mode::Space(key) => shell.spaces.iter().find(|space| space.key == key).map(|space| space.name.clone()).unwrap_or(key.id),
                    crate::gui::sidebar::Mode::Inbox => "Inbox".to_owned(),
                    crate::gui::sidebar::Mode::People => "People".to_owned(),
                };
                name.to_lowercase().contains(&folded)
            })
        });
        let mut column = controls::column().flex().flex_col().gap(px(12.));
        if !sections.is_empty() {
            let mut links = card();
            for (ix, section) in sections.into_iter().enumerate() {
                links = links.when(ix > 0, |list| list.child(rule())).child(self.section_result(section, cx));
            }
            column = column.child(links);
        } else if found.is_empty() && !place_hit && (keys.is_empty() || query.trim().len() < 2) {
            let honest = rows::not_yet(&query);
            return column.child(
                div()
                    .pt(px(80.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .child(glyph("icons/search.svg", 24., theme::text_faint()))
                    .child(div().type_title().text_color(theme::text()).child(format!("No settings match “{}”.", query.trim())))
                    .children(honest.map(|line| div().type_ui().text_color(theme::text_soft()).child(line))),
            );
        }
        let honest = (!found.is_empty()).then(|| rows::not_yet(&query)).flatten();
        for row in found {
            let breadcrumb = div()
                .id(SharedString::from(format!("crumb-{}", row.id)))
                .role(gpui::Role::Button)
                .aria_label(format!("Open {}", rows::crumb(row)))
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                .min_h(px(if self.phone { phone::tokens::TOUCH } else { 28. }))
                .flex().items_center().gap(px(6.)).px(px(4.))
                .cursor_pointer()
                .type_small()
                .text_color(theme::text_faint())
                .hover(|style| style.text_color(theme::text_soft()))
                .child(rows::crumb(row))
                .child(glyph("icons/chevron-right.svg", 12., theme::text_faint()))
                .on_click(cx.listener(move |this, _, window, cx| this.reveal(row, window, cx)));
            // P1 and P2 are their own card of accounts; every other row sits in one.
            let live = if rows::draws_label(row.id) { card().child(self.control_row(row.id, window, cx)) } else { self.control_row(row.id, window, cx) };
            column = column.child(div().flex().flex_col().gap(px(4.)).child(breadcrumb).child(live));
        }
        if place_hit || (!keys.is_empty() && query.trim().len() >= 2) {
            column = column.child(self.shortcuts(&query, cx));
        }
        column.children(honest.map(|line| div().px(px(12.)).type_ui().text_color(theme::text_soft()).child(line)))
    }
}

/// Zero-surprise click semantics for Settings › Appearance › Theme (AT):
/// picking a Dark theme updates `dark_theme` and switches `appearance` to Dark if the current
/// active polarity is Light; picking a Light theme updates `light_theme` and switches `appearance`
/// to Light if the current active polarity is Dark. Switching A1 back to System keeps both pairs.
pub(in crate::gui) fn pick_theme_choice(choices: &mut Choices, id: theme::ThemeId, system_dark: bool) {
    if id.is_dark() {
        choices.dark_theme = id;
        if choices.appearance == theme::Appearance::Light
            || (choices.appearance == theme::Appearance::System && !system_dark)
        {
            choices.appearance = theme::Appearance::Dark;
        }
    } else {
        choices.light_theme = id;
        if choices.appearance == theme::Appearance::Dark
            || (choices.appearance == theme::Appearance::System && system_dark)
        {
            choices.appearance = theme::Appearance::Light;
        }
    }
}

impl SettingsWindow {
    /// AT: visual Theme Picker (`4×2` desktop at `108 × 86 pt` each, `2×4` phone) with miniature
    /// window previews drawn directly from each theme's `ThemeBase` and resolved accent.
    fn theme_picker_row(&mut self, choices: Choices, cx: &mut Context<Self>) -> Div {
        let touch = phone::active();
        let active = theme::active_theme();
        let hc = theme::is_high_contrast();
        let customized = choices.dark_theme != theme::ThemeId::Graphite || choices.light_theme != theme::ThemeId::Paper;
        let reset = customized.then(|| {
            reset_button("AT-reset", "Reset Theme to Graphite and Paper".into()).on_click(cx.listener(|this, _, _, cx| {
                this.choose(
                    |c| {
                        c.dark_theme = theme::ThemeId::Graphite;
                        c.light_theme = theme::ThemeId::Paper;
                    },
                    cx,
                );
            }))
        });
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .when(touch, |t| t.phone_row())
                    .when(!touch, |t| t.type_ui())
                    .text_color(theme::text())
                    .child("Theme"),
            )
            .child(reset_slot(reset));
        let cols = if touch { 2 } else { 4 };
        let mut grid = div()
            .id("AT-grid")
            .flex()
            .flex_col()
            .gap(px(8.))
            .role(gpui::Role::RadioGroup)
            .aria_label("Theme");
        for (row_ix, chunk) in theme::ThemeId::PICKER_ORDER.chunks(cols).enumerate() {
            let mut line = div().flex().gap(px(8.));
            for (col_ix, &id) in chunk.iter().enumerate() {
                let order_ix = row_ix * cols + col_ix;
                let is_active = id == active;
                let paired_opposite = choices.appearance == theme::Appearance::System
                    && !is_active
                    && ((id.is_light() && id == choices.light_theme) || (id.is_dark() && id == choices.dark_theme));
                let p = theme::base_for(id, hc);
                let preview_acc = if choices.accent == theme::Accent::Auto {
                    id.default_accent()
                } else {
                    choices.accent
                };
                let acc_rgb = theme::accent_ramp_for(preview_acc, id.is_light(), hc).accent;
                let aria: SharedString = if paired_opposite {
                    let mode_word = if id.is_light() { "Light" } else { "Dark" };
                    format!("{}, paired for {} mode", id.name(), mode_word).into()
                } else {
                    id.name().into()
                };
                let preview = div()
                    .flex_1()
                    .w_full()
                    .relative()
                    .flex()
                    .overflow_hidden()
                    // Left 26 pt miniature sidebar strip.
                    .child(
                        div()
                            .w(px(26.))
                            .h_full()
                            .flex_none()
                            .bg(gpui::rgb(p.sidebar))
                            .border_r_1()
                            .border_color(gpui::rgba(p.hairline))
                            .p(px(5.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(div().w(px(14.)).h(px(3.)).rounded(px(1.5)).bg(gpui::rgba(p.selected)))
                            .child(div().w(px(14.)).h(px(3.)).rounded(px(1.5)).bg(gpui::rgb(p.text_soft)))
                            .child(div().w(px(11.)).h(px(3.)).rounded(px(1.5)).bg(gpui::rgb(p.text_faint))),
                    )
                    // Right miniature canvas with strip, message row, and accent chip.
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .bg(gpui::rgb(p.canvas))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .h(px(12.))
                                    .w_full()
                                    .flex_none()
                                    .px(px(6.))
                                    .flex()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(gpui::rgba(p.hairline))
                                    .child(div().w(px(26.)).h(px(3.)).rounded(px(1.5)).bg(gpui::rgb(p.text))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .px(px(6.))
                                    .py(px(5.))
                                    .flex()
                                    .flex_col()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .child(div().size(px(10.)).flex_none().rounded_full().bg(gpui::rgb(p.raised)))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(2.))
                                                    .child(div().w(px(36.)).h(px(3.)).rounded(px(1.5)).bg(gpui::rgb(p.text)))
                                                    .child(div().w(px(26.)).h(px(3.)).rounded(px(1.5)).bg(gpui::rgb(p.text_faint))),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(div().w(px(20.)).h(px(3.)).rounded(px(1.5)).bg(gpui::rgb(p.text_soft)))
                                            .child(div().w(px(16.)).h(px(6.)).rounded(px(3.)).bg(gpui::rgb(acc_rgb))),
                                    ),
                            ),
                    )
                    .when(is_active, |area| {
                        area.child(
                            div()
                                .absolute()
                                .top(px(4.))
                                .right(px(4.))
                                .size(px(16.))
                                .rounded_full()
                                .bg(theme::accent())
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(glyph("icons/check.svg", 10., theme::on_accent())),
                        )
                    });
                let pair_badge = paired_opposite.then(|| {
                    let tip_words = if id.is_light() { "Paired for Light mode" } else { "Paired for Dark mode" };
                    div()
                        .id(("AT-pair", id as usize))
                        .flex_none()
                        .flex()
                        .items_center()
                        .tooltip(crate::gui::components::tip(tip_words, None))
                        .child(glyph("icons/sun-moon.svg", 12., theme::text_faint()))
                });
                let footer = div()
                    .h(px(26.))
                    .flex_none()
                    .px(px(8.))
                    .bg(theme::raised())
                    .border_t_1()
                    .border_color(theme::hairline())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .type_small()
                            .font_weight(theme::MEDIUM)
                            .text_color(if is_active { theme::text() } else { theme::text_soft() })
                            .child(id.name()),
                    )
                    .children(pair_badge);
                let card = div()
                    .id(("AT-theme", id as usize))
                    .when(touch, |c| c.flex_1())
                    .when(!touch, |c| c.w(px(108.)).flex_none())
                    .h(px(86.))
                    .rounded(px(theme::R_CARD))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .cursor_pointer()
                    .border_2()
                    .border_color(if is_active { theme::accent() } else { theme::border() })
                    .when(!is_active, |c| c.hover(|s| s.border_color(theme::border_strong())))
                    .tab_index(0)
                    .role(gpui::Role::RadioButton)
                    .aria_label(aria)
                    .aria_selected(is_active)
                    .focus_visible(|s| s.shadow(theme::focus_ring_gap(theme::raised())))
                    .child(preview)
                    .child(footer)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose(|c| pick_theme_choice(c, id, theme::system_is_dark()), cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                        let count = theme::ThemeId::PICKER_ORDER.len();
                        let next_id = match event.keystroke.key.as_str() {
                            "enter" | "space" => id,
                            "left" if order_ix > 0 => theme::ThemeId::PICKER_ORDER[order_ix - 1],
                            "right" if order_ix + 1 < count => theme::ThemeId::PICKER_ORDER[order_ix + 1],
                            "up" if order_ix >= cols => theme::ThemeId::PICKER_ORDER[order_ix - cols],
                            "down" if order_ix + cols < count => theme::ThemeId::PICKER_ORDER[order_ix + cols],
                            _ => return,
                        };
                        cx.stop_propagation();
                        this.choose(|c| pick_theme_choice(c, next_id, theme::system_is_dark()), cx);
                    }));
                line = line.child(card);
            }
            grid = grid.child(line);
        }
        div()
            .px(px(controls::side()))
            .py(px(10.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(header)
            .child(grid)
    }

    /// AC: Accent color circular swatch strip (`Auto` + 8 curated accents) with keyboard radio group.
    fn accent_picker_row(&mut self, choices: Choices, cx: &mut Context<Self>) -> Div {
        let touch = phone::active();
        let current = choices.accent;
        let current_ix = theme::Accent::ALL.iter().position(|&a| a == current).unwrap_or(0);
        let reset = (current != theme::Accent::Auto).then(|| {
            reset_button("AC-reset", "Reset Accent color to Theme default".into()).on_click(cx.listener(|this, _, _, cx| {
                this.choose(|c| c.accent = theme::Accent::Auto, cx);
            }))
        });
        let hit = if touch { 36. } else { 28. };
        let mut swatches = div()
            .id("AC-swatches")
            .flex()
            .items_center()
            .when(touch, |s| s.flex_wrap().gap(px(4.)))
            .when(!touch, |s| s.gap(px(2.)))
            .tab_index(0)
            .role(gpui::Role::RadioGroup)
            .aria_label("Accent color")
            .focus_visible(|s| s.shadow(theme::focus_ring()))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                let count = theme::Accent::ALL.len();
                let next_ix = match event.keystroke.key.as_str() {
                    "left" if current_ix > 0 => current_ix - 1,
                    "right" if current_ix + 1 < count => current_ix + 1,
                    "home" => 0,
                    "end" => count - 1,
                    _ => return,
                };
                cx.stop_propagation();
                let next = theme::Accent::ALL[next_ix];
                this.choose(|c| c.accent = next, cx);
            }));
        for &acc in &theme::Accent::ALL {
            let selected = acc == current;
            let fill = acc.swatch();
            let ink = acc.swatch_ink();
            let tip_words: SharedString = if acc == theme::Accent::Auto {
                format!("Theme default ({})", theme::active_theme().default_accent().name()).into()
            } else {
                acc.name().into()
            };
            let dot = div()
                .size(px(22.))
                .rounded_full()
                .bg(fill)
                .flex()
                .items_center()
                .justify_center()
                .when(selected, |d| d.shadow(theme::swatch_ring(theme::raised())))
                .when(selected, |d| d.child(glyph("icons/check.svg", 12., ink)))
                .when(!selected && acc == theme::Accent::Auto, |d| {
                    d.child(div().size(px(6.)).rounded_full().border_1().border_color(ink))
                });
            swatches = swatches.child(
                div()
                    .id(("AC-dot", acc as usize))
                    .size(px(hit))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .role(gpui::Role::RadioButton)
                    .aria_label(tip_words.clone())
                    .aria_selected(selected)
                    .tooltip(crate::gui::components::tip(tip_words, None))
                    .child(dot)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose(|c| c.accent = acc, cx);
                    })),
            );
        }
        wide_row(
            label_of("AC"),
            None,
            div()
                .when(touch, |line| line.flex_1())
                .flex()
                .items_center()
                .child(reset_slot(reset))
                .child(swatches),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row with no arm in `control_row` is drawn as nothing, with no error: it is listed, searched
    /// and counted, and simply not there. Every row of the Messages page needs its own arm.
    #[test]
    fn every_row_of_the_messages_page_is_drawn() {
        let source = include_str!("pages.rs");
        for row in super::rows::ROWS.iter().filter(|row| row.section == Section::Messages) {
            let arm = |tail: &str| source.contains(&format!("\"{}\" {tail}", row.id));
            assert!(arm("=>") || arm("if") || arm("|"), "{} ({}) has no arm in control_row, so it draws as nothing", row.id, row.label);
        }
    }

    #[test]
    fn theme_picker_zero_surprise_click_semantics_preserve_day_night_pairing() {
        let mut c = Choices::default();
        // System is Dark: clicking a Dark theme keeps System and updates dark_theme.
        pick_theme_choice(&mut c, theme::ThemeId::Mocha, true);
        assert_eq!((c.appearance, c.dark_theme, c.light_theme), (theme::Appearance::System, theme::ThemeId::Mocha, theme::ThemeId::Paper));
        // System is Dark: clicking a Light theme updates light_theme and switches to Light for immediate preview.
        pick_theme_choice(&mut c, theme::ThemeId::Stone, true);
        assert_eq!((c.appearance, c.dark_theme, c.light_theme), (theme::Appearance::Light, theme::ThemeId::Mocha, theme::ThemeId::Stone));
        // Switching back to System keeps both pairs.
        c.appearance = theme::Appearance::System;
        assert_eq!((c.dark_theme, c.light_theme), (theme::ThemeId::Mocha, theme::ThemeId::Stone));
        // System is Light: clicking a Dark theme switches to Dark and updates dark_theme.
        pick_theme_choice(&mut c, theme::ThemeId::Nord, false);
        assert_eq!((c.appearance, c.dark_theme, c.light_theme), (theme::Appearance::Dark, theme::ThemeId::Nord, theme::ThemeId::Stone));
    }

    #[test]
    fn the_retention_question_says_how_much_goes_and_drops_what_it_does_not_know() {
        let here = crate::host::HERE;
        assert_eq!(
            retention_words(Some((41_210, 12 * 1024 * 1024))),
            format!("41,210 messages, about 12 MB, are removed from {here}. They stay on Slack, Discord and the others.")
        );
        assert_eq!(retention_words(Some((1, 300))), format!("1 message is removed from {here}. It stays on Slack, Discord and the others."));
        assert_eq!(retention_words(None), format!("Older messages are removed from {here}. They stay on Slack, Discord and the others."));
    }

    #[test]
    fn the_storage_legend_adds_up_to_the_heading() {
        let mb = |tenths: u64| tenths * 1024 * 1024 / 10;
        // 5.24 MB and 2.34 MB were shown as 5.2 + 2.3 under a heading of 7.6.
        assert_eq!(usage_words(mb(52) + 40_000, mb(23) + 40_000), ("5.2 MB".into(), "2.3 MB".into(), "7.5 MB".into()));
        assert_eq!(usage_words(mb(52), mb(73)), ("5 MB".into(), "7 MB".into(), "12 MB".into()));
        assert_eq!(usage_words(1_000, mb(30)), ("under 0.1 MB".into(), "3.0 MB".into(), "3.0 MB".into()));
        assert_eq!(usage_words(mb(3_000), mb(20_000)), ("0.3 GB".into(), "2.0 GB".into(), "2.3 GB".into()));
        assert_eq!(usage_words(0, 0).2, "0.0 MB");
    }

    #[test]
    fn every_slider_stores_only_what_differs_from_its_default() {
        for id in ["S10", "V5", "V6"] {
            let spec = slider(id);
            assert!(spec.range.0 <= spec.default && spec.default <= spec.range.1, "{id}");
        }
        assert_eq!(slider("A2").default, 1, "text size 14 pt is the second stop");
        assert_eq!(slider("V6").default, Values::default_number(SENSITIVITY));
        assert_eq!(slider("S10").default, Values::default_number(CUE_VOLUME));
        assert_eq!(slider("V5").default, Values::default_number(VOICE_VOLUME));
        assert_eq!(slider("V28").default, Values::default_number(SOUNDBOARD_VOLUME));
    }

    #[test]
    fn long_choice_sets_are_menus_and_the_button_stays_in_the_column() {
        for id in ["S2", "S3", "S4", "N2", "N4", "NL", "N6", "NR", "M5", "M8", "LK", "P4", "PS1", "D2", "V8", "V11", "V21", "V23", "V29", "V30", "V31", "V32"] {
            assert!(menu_choice(id), "{id}");
        }
        assert_eq!(TRANSLATE_LABELS.len(), TRANSLATE_TO_CHOICES.len());
        for id in ["A3", "M1", "M2", "N5", "N7"] {
            assert!(!menu_choice(id), "{id}");
        }
        // One width for every menu: wide enough for the longest name, narrow enough that the
        // longest row label still has a line of its own.
        assert_eq!(controls::POPUP_WIDTH, 220.);
        let name = "Direct messages and mentions".chars().count() as f32 * 6.2 + 38.;
        assert!(controls::POPUP_WIDTH >= name, "{name}");
        let room = controls::COLUMN - 24. - 16. - controls::RESET_SLOT - controls::POPUP_WIDTH;
        let label = "Play GIFs and animated stickers".chars().count() as f32 * 6.2;
        assert!(room + 8. >= label, "{room} for {label}");
    }

    #[test]
    fn about_desktop_layout_fits_settings_window_without_scrolling() {
        // Desktop Settings window is 720x560 with a 52pt title strip -> 508pt pane viewport.
        let viewport_h = 560. - theme::STRIP;
        let header_h = 8. + 48. + 12.; // pt(8) + 48pt mark + pb(12)
        let header_with_update_h = header_h + 24.; // update_status row when an update is shown
        let tools_h = 4. * 40. + 3. * 1.; // B1, B2, B4, B3 single-line rows + hairline rules
        let credits_h = 10. + 16.; // pt(10) + 1pt micro line
        let pane_pb = 28.;
        let total_h = header_with_update_h + tools_h + credits_h + pane_pb;
        assert!(
            total_h < viewport_h,
            "About page ({total_h}pt) must fit inside Settings viewport ({viewport_h}pt) with zero scroll"
        );
    }
}

