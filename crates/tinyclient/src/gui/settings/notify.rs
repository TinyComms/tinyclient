//! Settings › Notifications and the notification sounds in Settings › Sounds
//! (`docs/design/09-settings.md` §4, N1 to N13 and S2 to S4). chatd keeps every value and acts
//! on it (`chatd/src/notify.rs`); this draws them and stores what is picked.

use super::controls::{caption, card, group_label, reset_slot, row, rule, touch, wide_row};
use super::{rows, SettingsWindow};
use crate::gui::app::prefs;
use crate::gui::components::{button, glyph, ButtonKind};
use crate::gui::phone::{self, tokens};
use crate::gui::theme::{self, Type};
use gpui::{canvas, div, prelude::*, px, Context, Div, SharedString, Window};
use protocol::settings::{self as keys, Values, GLOBAL};
use protocol::{Request, Response};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::time::{Duration, Instant};

/// How long the test's answer stays under its button.
const TESTED_SHOWN: Duration = Duration::from_secs(8);
/// Quiet hours move by this much a press.
const QUIET_STEP: u32 = 30;

struct Preview {
    sound: String,
    report: Option<(gpui::WeakEntity<SettingsWindow>, &'static str)>,
}

/// Settings and conversation details share one player. Keep one request in flight and
/// only the latest selection behind it, so a late request cannot restart a stopped sample.
#[derive(Default)]
struct Previews {
    sending: bool,
    latest: Option<String>,
    waiting: Option<Preview>,
    revision: u64,
}

impl gpui::Global for Previews {}

impl Previews {
    fn select(&mut self, request: Preview) -> Option<Preview> {
        self.revision += 1;
        self.latest = Some(request.sound.clone());
        self.waiting = Some(request);
        if self.sending { None } else { self.advance() }
    }

    fn advance(&mut self) -> Option<Preview> {
        let next = self.waiting.take();
        self.sending = next.is_some();
        next
    }

    fn begin_import(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    fn current_import(&self, revision: u64) -> bool {
        self.revision == revision
    }

    fn cancel(&mut self, removed: Option<&str>) -> Option<Preview> {
        if removed.is_some() && removed != self.latest.as_deref() {
            return None;
        }
        // Muting must also cancel an import that has not yet completed.
        self.revision += 1;
        if matches!(self.latest.as_deref(), None | Some("none")) {
            return None;
        }
        self.select(Preview { sound: "none".to_owned(), report: None })
    }
}

fn send_preview(next: Option<Preview>, cx: &mut gpui::App) {
    let Some(Preview { sound, report }) = next else { return };
    crate::gui::people::ask_later(cx, Request::PlaySound { sound }, move |answer, cx| {
        let next = cx.default_global::<Previews>().advance();
        if next.is_some() {
            send_preview(next, cx);
        } else if !matches!(answer, Ok(Response::Ok)) {
            if let Some((window, id)) = report {
                let _ = window.update(cx, |this, cx| {
                    this.failed = Some(id);
                    cx.notify();
                });
            }
        }
    });
}

pub(in crate::gui) fn preview_conversation(sound: String, cx: &mut gpui::App) {
    let next = cx.default_global::<Previews>().select(Preview { sound, report: None });
    send_preview(next, cx);
}

pub(super) fn stop_preview(removed: Option<&str>, cx: &mut gpui::App) {
    let next = cx.default_global::<Previews>().cancel(removed);
    send_preview(next, cx);
}

/// Keep 290 pt for gutters, the keyword label and Save on the desktop.
fn keyword_width(column: f32) -> f32 {
    (column - 290.).clamp(152., 260.)
}

/// The words a word-valued setting takes, and how each is shown.
pub fn choices(id: &str) -> Option<(&'static str, &'static [&'static str], &'static [&'static str])> {
    Some(match id {
        "N2" => (keys::NOTIFY_ABOUT, &keys::ABOUT_CHOICES, &["Direct messages and mentions", "All messages"]),
        "NR" => (keys::NOTIFY_REACTIONS, &keys::REACTION_NOTIFY_CHOICES, &["Off", "In direct messages", "Everywhere"]),
        "N4" => (keys::PREVIEW, &keys::PREVIEW_CHOICES, &["Sender and message", "Sender only", "Nothing"]),
        "NL" => (keys::PREVIEW_LOCKED, &keys::PREVIEW_CHOICES, &["Sender and message", "Sender only", "Nothing"]),
        "N5" => (keys::CALLS, &keys::CALLS_CHOICES, &["Ring", "Silently", "Don't notify"]),
        "N6" => (keys::IN_CALL, &keys::IN_CALL_CHOICES, &["Banners only", "Banners and sounds", "Nothing"]),
        "S2" => (keys::MESSAGE_SOUND, &keys::SOUND_CHOICES, rows::find(id)?.values),
        "S3" => (keys::MENTION_SOUND, &keys::MENTION_SOUND_CHOICES, rows::find(id)?.values),
        "S4" => (keys::RING_SOUND, &keys::RING_CHOICES, rows::find(id)?.values),
        _ => return None,
    })
}

/// The switches, by row: the key and its default.
fn switch_of(id: &str) -> Option<(&'static str, bool)> {
    Some(match id {
        "N1" => (keys::NOTIFY, true),
        "ND" => (keys::NOTIFY_DIRECT, true),
        "NG" => (keys::NOTIFY_GROUPS, true),
        "NM" => (keys::NOTIFY_MENTIONS, true),
        "NT" => (keys::NOTIFY_TINY, true),
        "NF" => (keys::NOTIFY_THREADS, true),
        "N8" => (keys::QUIET_HOURS, false),
        "N9" => (keys::CALLS_THROUGH, true),
        "N10" => (keys::FLASH, true),
        "N11" => (keys::BADGE, true),
        "S14" => (keys::RINGBACK, true),
        _ => return None,
    })
}

/// The short character a sound menu shows beside the name. None has none.
pub fn sound_hint(label: &str) -> Option<&'static str> {
    Some(match label {
        "Pebble" => "soft, low",
        "Drop" => "round, falling",
        "Tap" => "dry, short",
        "Chime" => "bright, two notes",
        "Glass" => "clear, high",
        "Marimba" => "warm, wooden",
        "Bell" => "deep, ringing",
        "Felt" => "gentle felt piano",
        "Grove" => "two bamboo notes",
        "Mist" => "airy bell shimmer",
        "Soft ring" => "two gentle rises",
        "Classic ring" => "a phone, quieter",
        "Ripple" => "three soft drops",
        _ => return None,
    })
}

/// Resolve the inherited selection before checking for silence or a removed custom file.
fn preview_choice<'a>(values: &'a Values, id: &str) -> Option<&'a str> {
    let word = match id {
        "S2" => values.word(GLOBAL, keys::MESSAGE_SOUND),
        "S3" => match values.word(GLOBAL, keys::MENTION_SOUND) {
            "same" => values.word(GLOBAL, keys::MESSAGE_SOUND),
            word => word,
        },
        "S4" => values.word(GLOBAL, keys::RING_SOUND),
        _ => return None,
    };
    if let Some(custom) = word.strip_prefix("custom:") {
        values.stored(&keys::sound_of(custom), keys::CUSTOM_SOUND)?;
    }
    (word != "none").then_some(word)
}

fn sound_description(values: &Values, id: &str) -> Option<String> {
    match id {
        "N5" => Some(match values.word(GLOBAL, keys::CALLS) {
            "off" => "Calls still show in the window, and missed calls are listed.".to_owned(),
            "silent" => "Posted without a sound.".to_owned(),
            _ if !values.on(keys::SOUNDS) => "Play sounds is off.".to_owned(),
            _ => match values.word(GLOBAL, keys::RING_SOUND) {
                "none" => "No ring sound selected.".to_owned(),
                word => values.sound_name(word).map_or_else(|| "Ring sound unavailable.".to_owned(), |name| format!("Plays {name}.")),
            },
        }),
        "S3" if values.word(GLOBAL, keys::MENTION_SOUND) == "same" => Some(match values.word(GLOBAL, keys::MESSAGE_SOUND) {
            "none" => "Messages are silent.".to_owned(),
            word => values.sound_name(word).map_or_else(|| "Message sound unavailable.".to_owned(), |name| format!("Plays {name}.")),
        }),
        _ => None,
    }
}

/// "22:00", from minutes after midnight.
pub fn time_words(minute: u32) -> String {
    format!("{:02}:{:02}", minute / 60 % 24, minute % 60)
}

/// The next 08:00 local after `now`, for "Until tomorrow".
pub fn tomorrow_morning(now: i64) -> i64 {
    let local = crate::gui::time::local(now);
    let minutes = (local.hour * 60 + local.minute) as i64;
    let until = (8 * 60 - minutes).rem_euclid(24 * 60);
    let until = if until == 0 { 24 * 60 } else { until };
    now - now.rem_euclid(60) + until * 60
}

/// N7's second line: until when, or nothing when not paused.
pub fn paused_words(values: &Values, now: i64) -> Option<String> {
    match values.paused(now)? {
        None => Some("Paused until you resume".to_owned()),
        Some(until) => Some(format!("Paused until {}", crate::gui::time::clock(until))),
    }
}

/// N8's second line.
pub fn quiet_words(from: u32, to: u32) -> String {
    if from > to {
        "Every day. Crosses midnight.".to_owned()
    } else {
        "Every day.".to_owned()
    }
}

impl SettingsWindow {
    /// The Notifications section's groups.
    pub(super) fn notifications_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<Div> {
        let values = prefs::values();
        let on = values.on(keys::NOTIFY);
        let mut groups = vec![self.group_of(&["N1", "N2"], None, window, cx).child(caption("Muted conversations stay silent. tinyclient follows Do Not Disturb in Slack and Discord."))];
        if on {
            groups.push(self.group_of(&["ND", "NG", "NM", "NT", "NR", "NF", "NK"], Some("Notify for"), window, cx));
            groups.push(self.group_of(&["N4", "NL"], Some("Privacy"), window, cx));
        }
        groups.push(self.group_of(&["N5", "N6"], Some("Calls"), window, cx).child(caption("Ringing follows Incoming calls even when notifications are off.")));
        groups.push(self.group_of(&["N7", "N8"], Some("Quiet time"), window, cx));
        groups.push(self.group_of(&["N9"], None, window, cx).child(caption(crate::host::FOCUS_CAPTION)));
        groups.push(self.group_of(&["N10", "N11"], Some("Attention"), window, cx));
        groups.push(self.group_of(&["N13"], Some("Test"), window, cx));
        groups
    }

    /// The sound pickers under Play sounds.
    pub(super) fn sound_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<Div> {
        let mut ids = vec!["S2", "S3", "S4"];
        if !rows::absent("SV") {
            ids.push("SV");
        }
        let words = if notifier::SYSTEM_PLAYS_SOUND {
            "Notification sounds use the alert volume in System Settings › Sound."
        } else {
            "tinyclient plays these sounds on your default speaker. System notification sounds stay off for this app."
        };
        let pickers = self.group_of(&ids, Some("Notification sounds"), window, cx).child(caption(words));
        let calls = self
            .group_of(&["S14"], Some("Calls"), window, cx)
            .child(caption("A quiet ring plays until the other person answers or you cancel."));
        vec![pickers, calls, self.your_sounds(window, cx)]
    }

    /// S13: the files the user added, each with a way to remove it, and the row that adds one.
    fn your_sounds(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let values = prefs::values();
        let customs = values.custom_sounds();
        let mut drawn = card();
        for (ix, sound) in customs.iter().enumerate() {
            if ix > 0 {
                drawn = drawn.child(rule());
            }
            let id = sound.id.clone();
            let remove = div()
                .id(SharedString::from(format!("sound-remove-{}", sound.id)))
                .size(px(if phone::active() { tokens::TOUCH } else { 32. }))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .tab_index(0)
                .role(gpui::Role::Button)
                .aria_label(SharedString::from(format!("Remove {}", sound.name)))
                .tooltip(crate::gui::components::tip(format!("Remove {}", sound.name), None))
                .hover(|style| style.bg(theme::danger_soft()))
                .focus_visible(|style| style.shadow(theme::focus_ring()))
                .child(glyph("icons/trash-2.svg", 15., theme::text_soft()))
                .on_click(cx.listener(move |this, _, _, cx| this.remove_sound(id.clone(), cx)));
            let play = self.play_button("S13", &values, Some(&sound.word()), cx);
            let actions = div().flex().flex_none().items_center().gap(px(4.)).child(play).child(remove);
            drawn = drawn.child(row(sound.name.clone(), None, actions));
        }
        if !customs.is_empty() {
            drawn = drawn.child(rule());
        }
        drawn = drawn.child(self.control_row("S13", window, cx));
        div().flex().flex_col().child(group_label("Your sounds")).child(drawn)
    }

    /// A card of rows, leaving out those this system cannot honour.
    fn group_of(&mut self, ids: &[&'static str], label: Option<&'static str>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let ids: Vec<&'static str> = ids.iter().copied().filter(|id| !rows::absent(id)).collect();
        let mut drawn = card();
        for (ix, id) in ids.iter().enumerate() {
            drawn = drawn.when(ix > 0, |card| card.child(rule())).child(self.control_row(id, window, cx));
            if *id == "N8" && prefs::values().on(keys::QUIET_HOURS) {
                drawn = drawn.child(rule()).child(self.quiet_hours_row(cx));
            }
        }
        div().flex().flex_col().children(label.map(group_label)).child(drawn)
    }

    /// The rows of this module, by id; `None` for anyone else's.
    pub(super) fn notify_row(&mut self, id: &'static str, window: &gpui::Window, cx: &mut Context<Self>) -> Option<Div> {
        let values = prefs::values();
        if let Some((key, default)) = switch_of(id) {
            let on = values.on(key);
            let second = match (id, on) {
                ("N1", false) => Some("Counts and the badge keep working. Calls follow Incoming calls.".to_owned()),
                ("N8", true) => Some(quiet_words(values.minute(keys::QUIET_FROM), values.minute(keys::QUIET_TO))),
                _ => None,
            };
            return Some(self.switch_row(id, on, default, second, move |this, on, cx| this.set_switch(id, key, on, default, cx), cx));
        }
        if matches!(id, "S2" | "S3" | "S4") {
            let Some((choices, current, default)) = super::pages::sound_choice_list(id) else { return None };
            let labels: Vec<&str> = choices.iter().map(|(_, label)| label.as_str()).collect();
            let second = self.word_second(id, &values);
            let trailing = Some(self.play_button(id, &values, preview_choice(&values, id), cx).into_any_element());
            return Some(self.menu_choice_row(id, &labels, current, default, second, trailing, cx));
        }
        if id == "S13" {
            let second = self.sound_error.clone().unwrap_or_else(|| "WAV, MP3, M4A, OGG, FLAC or AIFF, up to 30 seconds.".to_owned());
            let add = touch(button("S13-add", ButtonKind::Secondary, "Choose File…").h(px(32.)))
                .on_click(cx.listener(|this, _, window, cx| this.add_sound(window, cx)));
            return Some(wide_row(rows::find(id).map_or("", |row| row.label), Some(second.into()), add));
        }
        if let Some((key, words, labels)) = choices(id) {
            let current_word = values.word(GLOBAL, key).to_owned();
            let default_word = Values::default().word(GLOBAL, key).to_owned();
            let current = words.iter().position(|word| *word == current_word).unwrap_or(0);
            let default = words.iter().position(|word| *word == default_word).unwrap_or(0);
            let second = self.word_second(id, &values);
            if super::pages::menu_choice(id) {
                return Some(self.menu_choice_row(id, labels, current, default, second, None, cx));
            }
            let picked = move |this: &mut SettingsWindow, ix: usize, cx: &mut Context<SettingsWindow>| {
                let word = words[ix];
                let stored = (word != default_word).then(|| word.to_owned());
                this.set(id, GLOBAL.into(), key, stored, cx);
            };
            return Some(self.segmented_row(id, labels, current, default, second, picked, cx));
        }
        Some(match id {
            "N7" => self.pause_row(&values, cx),
            "N13" => self.test_row(cx),
            "NK" => self.keywords_row(window, cx),
            "SV" => wide_row(rows::find(id).map_or("", |row| row.label), None, self.slider_control(id, cx)),
            _ => return None,
        })
    }

    pub(super) fn save_keywords(&mut self, cx: &mut Context<Self>) {
        let raw = self.notify_keywords.read(cx).text().trim().to_owned();
        let stored = (!raw.is_empty()).then_some(raw);
        self.set("NK", GLOBAL.into(), keys::NOTIFY_KEYWORDS, stored, cx);
    }

    fn keywords_row(&mut self, window: &gpui::Window, cx: &mut Context<Self>) -> Div {
        let focused = gpui::Focusable::focus_handle(self.notify_keywords.read(cx), cx).is_focused(window);
        let phone = phone::active();
        let field = crate::gui::components::field(focused)
            .when(phone, |field| field.flex_1().min_w_0().h(px(tokens::TOUCH)))
            .when(!phone, |field| field.w(px(keyword_width(self.width))).h(px(32.)))
            .child(div().flex_1().min_w_0().child(self.notify_keywords.clone()));
        let save = touch(button("nk-save", ButtonKind::Secondary, "Save").h(px(32.)))
            .on_click(cx.listener(|this, _, _, cx| this.save_keywords(cx)));
        let control = div().when(phone, |row| row.w_full().min_w_0()).flex().items_center().gap(px(6.)).child(field).child(save);
        wide_row(
            rows::find("NK").map_or("Keywords", |r| r.label),
            Some("Separate whole words with commas.".into()),
            control,
        )
    }

    fn word_second(&self, id: &str, values: &Values) -> Option<String> {
        match id {
            "N4" => Some(match values.word(GLOBAL, keys::PREVIEW) {
                "sender" => "Ines Ruiz: New message",
                "nothing" => "Slack: New message",
                _ => "Ines Ruiz: Are we still on for 3?",
            }
            .to_owned()),
            "NL" => Some("While the screen is locked. The notification centre shows the same.".to_owned()),
            _ => sound_description(values, id),
        }
    }

    /// Chatd validates custom ids against its saved list, so wait for the Set acknowledgement.
    pub(super) fn preview_import(&mut self, scope: &str, revision: u64, cx: &mut Context<Self>) {
        if !cx.default_global::<Previews>().current_import(revision) {
            return;
        }
        if let Some(sound) = keys::sound_scope(scope).and_then(|id| prefs::values().custom_sound(id)) {
            self.preview_word("S13", sound.word(), cx);
        }
    }

    /// S11: a silent selection stops the previous sample, including an inherited one.
    pub(super) fn preview_sound(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let sound = preview_choice(&prefs::values(), id).unwrap_or("none").to_owned();
        self.preview_word(id, sound, cx);
    }

    /// Plays a sound word once: S11's button, a pick, or a file just added.
    fn preview_word(&mut self, id: &'static str, sound: String, cx: &mut Context<Self>) {
        if !self.reachable(cx) {
            self.failed = Some(id);
            cx.notify();
            return;
        }
        let muted = self.pending.get("SV").copied().unwrap_or_else(|| prefs::values().number(keys::ALERT_VOLUME)) == 0;
        let sound = if muted { "none".to_owned() } else { sound };
        let request = Preview { sound, report: Some((cx.weak_entity(), id)) };
        let next = cx.default_global::<Previews>().select(request);
        send_preview(next, cx);
    }

    /// S13: asks for one audio file, checks it and adds it to every sound picker.
    pub(super) fn add_sound(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.choice = None;
        if prefs::values().custom_sounds().len() >= keys::CUSTOM_SOUND_LIMIT {
            self.sound_error = Some(format!("You can keep {} sounds of your own. Remove one first.", keys::CUSTOM_SOUND_LIMIT));
            cx.notify();
            return;
        }
        self.sound_error = None;
        let asked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Add a sound".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = asked.await {
                if let Some(path) = paths.into_iter().next() {
                    let revision = cx.update(|cx| cx.default_global::<Previews>().begin_import());
                    let work = cx.background_executor().spawn(async move { import_sound(path) }).await;
                    let _ = this.update(cx, |this, cx| match work {
                        Ok((id, name)) => {
                            this.sound_error = None;
                            this.set_with_preview("S13", keys::sound_of(&id), keys::CUSTOM_SOUND, Some(name), Some(revision), cx);
                        }
                        Err(words) => {
                            this.sound_error = Some(words);
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    /// S13: takes one of the user's sounds off every picker and off the disk.
    pub(super) fn remove_sound(&mut self, id: String, cx: &mut Context<Self>) {
        let word = format!("custom:{id}");
        stop_preview(Some(&word), cx);
        // A picker that chose it goes back to its default rather than pointing at nothing.
        for (row, key) in [("S2", keys::MESSAGE_SOUND), ("S3", keys::MENTION_SOUND), ("S4", keys::RING_SOUND)] {
            if prefs::values().word(GLOBAL, key) == word {
                self.set(row, GLOBAL.into(), key, None, cx);
            }
        }
        self.set("S13", keys::sound_of(&id), keys::CUSTOM_SOUND, None, cx);
        let _ = std::fs::remove_file(keys::sound_path(&protocol::support_dir(), &id));
        self.sound_error = None;
        cx.notify();
    }

    fn play_button(&self, id: &'static str, values: &Values, sound: Option<&str>, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let muted = self.pending.get("SV").copied().unwrap_or_else(|| values.number(keys::ALERT_VOLUME)) == 0;
        let name = sound.and_then(|word| values.sound_name(word));
        let enabled = name.is_some() && !muted;
        let tip = match name {
            Some(_) if muted => "Notification volume is zero".to_owned(),
            Some(name) => format!("Play {name}"),
            None => "No sound".to_owned(),
        };
        let word = sound.unwrap_or("none").to_owned();
        let element_id = if id == "S13" { format!("{id}-play-{word}") } else { format!("{id}-play") };
        div()
            .id(SharedString::from(element_id))
            .size(px(if phone::active() { tokens::TOUCH } else { 32. }))
            .flex_none()
            .rounded(px(theme::R_CONTROL))
            .flex()
            .items_center()
            .justify_center()
            .role(gpui::Role::Button)
            .aria_disabled(!enabled)
            .aria_label(SharedString::from(tip.clone()))
            .tooltip(crate::gui::components::tip(tip, None))
            .when(enabled, |play| play.cursor_pointer().tab_index(0)
                .hover(|style| style.bg(theme::hover()))
                .focus_visible(|style| style.shadow(theme::focus_ring()))
                .on_click(cx.listener(move |this, _, _, cx| this.preview_word(id, word.clone(), cx))))
            .child(glyph("icons/play.svg", 16., if enabled { theme::text_soft() } else { theme::text_disabled() }))
    }

    /// N7: Pause opens the three durations, or Resume with until when.
    fn pause_row(&mut self, values: &Values, cx: &mut Context<Self>) -> Div {
        let label = rows::find("N7").map_or("", |row| row.label);
        let now = crate::view::now();
        if let Some(words) = paused_words(values, now) {
            let resume = button("N7-resume", ButtonKind::Secondary, "Resume").on_click(cx.listener(|this, _, _, cx| this.set("N7", GLOBAL.into(), keys::PAUSED_UNTIL, None, cx)));
            return row(label, Some(words.into()), resume);
        }
        let anchors = self.anchors.clone();
        let pause = div()
            .id("N7-pause")
            .relative()
            .h(px(if phone::active() { tokens::TOUCH } else { 32. }))
            .px(px(12.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::hover())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .tab_index(0)
            .role(gpui::Role::Button)
            .aria_label("Pause notifications")
            .aria_expanded(self.choice == Some("N7"))
            .type_ui()
            .font_weight(theme::MEDIUM)
            .text_color(theme::text())
            .hover(|style| style.bg(theme::selected()).border_color(theme::border_strong()))
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .child("Pause")
            .child(glyph("icons/chevron-down.svg", 14., theme::text_soft()))
            .child(canvas(move |bounds, _, _| { anchors.borrow_mut().insert("N7", bounds); }, |_, _, _, _| {}).absolute().top_0().left_0().size_full())
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                if this.choice == Some("N7") {
                    this.close_choice(window, cx);
                } else {
                    this.open_choice("N7", 0, window, cx);
                }
            }));
        row(label, None, pause)
    }

    /// N8's times, under its switch while it is on: From [22:00] to [08:00].
    fn quiet_hours_row(&mut self, cx: &mut Context<Self>) -> Div {
        let values = prefs::values();
        let stepper = |name: &'static str, key: &'static str, cx: &mut Context<Self>| {
            let minute = values.minute(key);
            let default = Values::default().minute(key);
            let step = move |this: &mut SettingsWindow, by: i64, cx: &mut Context<SettingsWindow>| {
                let next = (i64::from(minute) + by).rem_euclid(24 * 60) as u32;
                let stored = (next != default).then(|| next.to_string());
                this.set("N8", GLOBAL.into(), key, stored, cx);
            };
            let small = |id: String, icon: &'static str, by: i64, cx: &mut Context<Self>| {
                div()
                    .id(SharedString::from(id))
                    .size(px(if phone::active() { tokens::TOUCH } else { 28. }))
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!("{name} {}", if by < 0 { "earlier" } else { "later" })))
                    .hover(|style| style.bg(theme::hover()))
                    .child(glyph(icon, 14., theme::text_soft()))
                    .on_click(cx.listener(move |this, _, _, cx| step(this, by, cx)))
            };
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .child(small(format!("{key}-earlier"), "icons/minus.svg", -i64::from(QUIET_STEP), cx))
                .child(div().min_w(px(44.)).flex_none().flex().justify_center().type_ui().font_weight(theme::MEDIUM).child(time_words(minute)))
                .child(small(format!("{key}-later"), "icons/plus.svg", i64::from(QUIET_STEP), cx))
        };
        let from = stepper("From", keys::QUIET_FROM, cx);
        let to = stepper("To", keys::QUIET_TO, cx);
        if phone::active() {
            return div().flex().flex_col().child(row("From", None, from)).child(row("To", None, to));
        }
        let control = div().flex().items_center().gap(px(8.)).child(reset_slot(None)).child(from).child(div().type_ui().text_color(theme::text_soft()).child("to")).child(to);
        row("From", None, control)
    }

    /// N13: posts one real notification and says what came of it, for 8 s.
    fn test_row(&mut self, cx: &mut Context<Self>) -> Div {
        let label = rows::find("N13").map_or("", |row| row.label);
        let second = self.tested.as_ref().filter(|(at, _)| at.elapsed() < TESTED_SHOWN).map(|(_, words)| SharedString::from(words.clone()));
        let send = button("N13", ButtonKind::Secondary, "Send").on_click(cx.listener(|this, _, _, cx| this.send_test(cx)));
        row(label, second, send)
    }

    fn send_test(&mut self, cx: &mut Context<Self>) {
        if !self.reachable(cx) {
            self.failed = Some("N13");
            cx.notify();
            return;
        }
        self.off_thread(cx, || crate::client::ask(&Request::NotifyTest), |this, answer, cx| {
            let words = match answer {
                Ok(Response::NotifyTested { posted: true, .. }) => crate::host::TEST_SENT.to_owned(),
                Ok(Response::NotifyTested { posted: false, detail }) => detail,
                _ => "tinyclient's background service did not answer.".to_owned(),
            };
            this.tested = Some((Instant::now(), words));
            cx.notify();
            // The line goes when its time is up, with nothing else to redraw for it.
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TESTED_SHOWN).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        });
    }
}

/// The custom-sound setting has a 48-byte limit. Keep the longest complete UTF-8 prefix.
fn import_name(stem: &str) -> String {
    let mut name = String::new();
    for ch in stem.trim().chars().filter(|ch| !ch.is_control()) {
        if name.len() + ch.len_utf8() > 48 {
            break;
        }
        name.push(ch);
    }
    if name.is_empty() { "My sound".to_owned() } else { name }
}

/// S13: hashes the file to name it, then asks mediad to check it, level it and save it. The
/// name is the file's, so a person sees what they added, not a hash.
fn import_sound(path: std::path::PathBuf) -> Result<(String, String), String> {
    // The picker accepts arbitrary files. Avoid holding an entire recording while importing it.
    let unreadable = |_| "That file could not be read.".to_owned();
    let mut source = std::fs::File::open(&path).map_err(unreadable)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        let read = source.read(&mut buffer).map_err(unreadable)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    drop(source);
    let hash: String = hasher.finalize().iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    let name = import_name(path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default());
    let output = protocol::launch::no_console(std::process::Command::new(super::mediad_path()).arg("--import-sound").arg(&path).arg(&hash))
        .output()
        .map_err(|_| "tinyclient's sound player could not start. Try again.".to_owned())?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        return Err(if said.is_empty() {
            "That file is not a sound tinyclient can play. Try a WAV, MP3, M4A, OGG or FLAC file.".to_owned()
        } else {
            said
        });
    }
    Ok((hash, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(sound: &str) -> Preview {
        Preview { sound: sound.to_owned(), report: None }
    }

    #[test]
    fn previews_send_one_at_a_time_and_none_supersedes_waiting_samples() {
        let mut queue = Previews::default();
        assert_eq!(queue.select(sample("bell")).unwrap().sound, "bell");
        assert!(queue.select(sample("tap")).is_none());
        assert!(queue.select(sample("none")).is_none());
        assert_eq!(queue.advance().unwrap().sound, "none");
        assert!(queue.advance().is_none());
        assert_eq!(queue.select(sample("pebble")).unwrap().sound, "pebble");
    }

    #[test]
    fn stale_imports_and_removing_other_files_cannot_replace_a_newer_preview() {
        let mut queue = Previews::default();
        let old = queue.begin_import();
        queue.select(sample("custom:a"));
        assert!(!queue.current_import(old));
        assert!(queue.advance().is_none());
        assert!(queue.cancel(Some("custom:b")).is_none());
        assert_eq!(queue.cancel(Some("custom:a")).unwrap().sound, "none");
        let new = queue.begin_import();
        assert!(queue.current_import(new));
        queue.cancel(None);
        assert!(!queue.current_import(new));
    }

    #[test]
    fn muting_while_a_preview_is_in_flight_drops_the_next_sound() {
        let mut queue = Previews::default();
        queue.select(sample("bell"));
        queue.select(sample("custom:a"));
        assert!(queue.cancel(None).is_none());
        assert_eq!(queue.advance().unwrap().sound, "none");
        assert!(queue.advance().is_none());
    }

    #[test]
    fn imported_sound_names_fit_the_saved_utf8_byte_limit() {
        let name = import_name(&"風鈴".repeat(13));
        assert_eq!(name, "風鈴".repeat(8));
        assert!(keys::valid(&keys::sound_of("0123456789abcdef"), keys::CUSTOM_SOUND, &name));
        assert_eq!(import_name("  \n  "), "My sound");
    }

    #[test]
    fn preview_follows_message_sound_and_respects_silent_or_missing_choices() {
        let mut values = Values::default();
        assert_eq!(preview_choice(&values, "S3"), Some("pebble"));
        values.set(GLOBAL, keys::MESSAGE_SOUND, Some("none".into()));
        assert_eq!(preview_choice(&values, "S2"), None);
        assert_eq!(preview_choice(&values, "S3"), None);
        assert_eq!(preview_choice(&values, "S4"), Some("soft_ring"));
        values.set(GLOBAL, keys::MENTION_SOUND, Some("custom:0123456789abcdef".into()));
        assert_eq!(preview_choice(&values, "S3"), None);
        values.set(&keys::sound_of("0123456789abcdef"), keys::CUSTOM_SOUND, Some("Rain".into()));
        assert_eq!(preview_choice(&values, "S3"), Some("custom:0123456789abcdef"));
        assert_eq!(preview_choice(&values, "unknown"), None);
    }

    #[test]
    fn a_silent_ring_or_mention_never_says_missing_sound() {
        let mut values = Values::default();
        values.set(GLOBAL, keys::MESSAGE_SOUND, Some("none".into()));
        values.set(GLOBAL, keys::RING_SOUND, Some("none".into()));
        assert_eq!(sound_description(&values, "S3").as_deref(), Some("Messages are silent."));
        assert_eq!(sound_description(&values, "N5").as_deref(), Some("No ring sound selected."));
    }

    #[test]
    fn keywords_leave_room_for_the_label_and_save_action() {
        assert_eq!(keyword_width(428.), 152.);
        assert_eq!(keyword_width(480.), 190.);
        assert_eq!(keyword_width(680.), 260.);
    }

    #[test]
    fn sound_labels_and_hints_follow_the_same_order_as_the_saved_words() {
        let values = Values::default();
        for id in ["S2", "S3", "S4"] {
            let (_, words, labels) = choices(id).unwrap();
            for (&word, &label) in words.iter().zip(labels) {
                if !matches!(word, "none" | "same") {
                    assert_eq!(values.sound_name(word).as_deref(), Some(label), "{id}: {word}");
                    assert!(sound_hint(label).is_some(), "{id}: {label}");
                }
            }
        }
    }

    #[test]
    fn every_picker_offers_the_words_its_setting_takes() {
        for id in ["N2", "N4", "NL", "N5", "N6", "S2", "S3", "S4"] {
            let (key, words, labels) = choices(id).unwrap();
            assert_eq!(words.len(), labels.len(), "{id}");
            assert!(words.iter().all(|word| keys::valid(GLOBAL, key, word)), "{id}");
            assert!(rows::find(id).is_some_and(|row| row.values == labels), "{id} search values");
        }
    }

    #[test]
    fn times_and_pauses_read_as_people_say_them() {
        assert_eq!((time_words(0), time_words(22 * 60), time_words(8 * 60 + 30)), ("00:00".into(), "22:00".into(), "08:30".into()));
        assert_eq!(quiet_words(22 * 60, 8 * 60), "Every day. Crosses midnight.");
        assert_eq!(quiet_words(9 * 60, 17 * 60), "Every day.");
        let now = 1_800_000_000;
        let morning = tomorrow_morning(now);
        assert!(morning > now && morning - now <= 24 * 3_600);
        let local = crate::gui::time::local(morning);
        assert_eq!((local.hour, local.minute), (8, 0));
        let mut values = Values::default();
        assert_eq!(paused_words(&values, now), None);
        values.set(GLOBAL, keys::PAUSED_UNTIL, Some("resume".into()));
        assert_eq!(paused_words(&values, now).as_deref(), Some("Paused until you resume"));
        assert_eq!(Values::default().sound_name("classic_ring").as_deref(), Some("Classic ring"));
        assert_eq!(sound_hint("Pebble"), Some("soft, low"));
        assert_eq!(sound_hint("Classic ring"), Some("a phone, quieter"));
        assert_eq!(sound_hint("Same as messages"), None);
        assert_eq!(sound_hint("None"), None);
    }
}

