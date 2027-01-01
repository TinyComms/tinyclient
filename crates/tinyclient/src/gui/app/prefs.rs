//! What only the window remembers between launches: its frame, pane widths, rail pins, the
//! last conversation and sidebar mode, the two Details switches, the text size, when GIFs
//! play, and the settings only the window acts on (`Choices`, `docs/product/09-settings.md`).
//! One small tab-separated file beside chatd's, read once before the window opens (so the first frame
//! draws where the user was) and written off the main thread. A line this build does not know
//! is kept as it was, so an older build never erases a newer one's choices.
// CONTRACT: the protocol has no home for what only the window knows, so it is a file of its own.

use super::super::anim::Autoplay;
use super::super::layout;
use super::super::settings::Section;
use super::super::sidebar::Mode;
use super::super::theme::{Accent, Appearance, ThemeId};
use protocol::link::Trusted;
use protocol::settings::Values;
use protocol::{Key, Network};
use std::sync::Mutex;

pub const FILE: &str = "shell.prefs";

/// The settings the window keeps (Appearance, Messages, P3) and the Settings section last open.
/// Only what differs from these defaults is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choices {
    /// A1: System (default), Light, or Dark.
    pub appearance: Appearance,
    /// AT: preferred dark theme (used in Dark mode and when System is Dark).
    pub dark_theme: ThemeId,
    /// AT: preferred light theme (used in Light mode and when System is Light).
    pub light_theme: ThemeId,
    /// AC: curated accent colour (`Auto` follows the active theme's signature accent).
    pub accent: Accent,
    /// A5: high-contrast palette (in addition to the OS Increase Contrast setting).
    pub high_contrast: bool,
    /// A3: list rows 40 instead of 48.
    pub compact: bool,
    /// A4: list rows show the last message.
    pub previews: bool,
    /// M1: ⌘Return sends and Return adds a line.
    pub command_return: bool,
    /// M2: a conversation opens at its newest message, not the first unread.
    pub newest: bool,
    /// M3: others typing are shown.
    pub typing: bool,
    /// M4: `:)` and friends become emoji when sent.
    pub emoticons: bool,
    /// P3: pictures and link previews load by themselves.
    pub images: bool,
    /// P3T: text and code attachments fetch their head and show an inline preview.
    pub text_previews: bool,
    /// The composer's formatting row, opened and closed by "Aa" on the desktop.
    pub format_bar: bool,
    /// G4: a newer release is downloaded and installed on quit. Off, the notice still appears.
    pub updates: bool,
    /// G1: tinyclient starts when the user signs in. The switch lives here; what it drives is
    /// the system's own sign-in entry, written and removed to match (`gui/autostart.rs`).
    pub open_at_login: bool,
    /// G3 (Windows so far): closing the window hides it into the tray; the icon is the way
    /// back in, and Quit there ends everything exactly as the menu bar's quit does.
    pub tray: bool,
    /// PL: a click on a web link asks where it goes before the browser opens it.
    pub confirm_links: bool,
    /// PS: tracking parameters (`utm_*`, `fbclid`, ...) are taken out of a link as it opens.
    pub strip_tracking: bool,
    /// M6: misspellings in the message being typed are underlined.
    pub spell: bool,
    /// M7: fetch and attach a preview card for links sent on Tiny servers.
    pub send_link_previews: bool,
    /// M11: scale images over 1600 px on their longest side down before sending.
    pub downsize_images: bool,
    /// V26: automatically pop out a watched share when the main window loses focus.
    pub auto_popout_call: bool,
    /// Show user icons in reaction count: true shows little user icons below messages; false shows only the count number.
    pub reaction_icons: bool,
    /// The Settings section last shown. Written by its name, which stays when sections are
    /// added or moved; a name this build does not know opens Accounts.
    pub section: Section,
}

impl Default for Choices {
    fn default() -> Choices {
        Choices { appearance: Appearance::System, dark_theme: ThemeId::Graphite, light_theme: ThemeId::Paper, accent: Accent::Auto, high_contrast: false, compact: false, previews: true, command_return: false, newest: false, typing: true, emoticons: false, images: true, text_previews: true, format_bar: false, updates: true, open_at_login: false, tray: false, confirm_links: true, strip_tracking: false, spell: true, send_link_previews: true, downsize_images: false, auto_popout_call: false, reaction_icons: true, section: Section::Accounts }
    }
}

// One window, one value each, read while drawing: globals, as the text step is.
static CHOICES: Mutex<Choices> = Mutex::new(Choices {
    appearance: Appearance::System,
    dark_theme: ThemeId::Graphite,
    light_theme: ThemeId::Paper,
    accent: Accent::Auto,
    high_contrast: false,
    compact: false,
    previews: true,
    command_return: false,
    newest: false,
    typing: true,
    emoticons: false,
    images: true,
    text_previews: true,
    format_bar: false,
    updates: true,
    open_at_login: false,
    tray: false,
    confirm_links: true,
    strip_tracking: false,
    spell: true,
    send_link_previews: true,
    downsize_images: false,
    auto_popout_call: false,
    reaction_icons: true,
    section: Section::Accounts,
});
// The domains this device was told not to ask about (`link_ok` lines), read on each click.
static TRUSTED_LINKS: Mutex<Option<Trusted>> = Mutex::new(None);
static VALUES: Mutex<Option<Values>> = Mutex::new(None);
static ME: Mutex<Me> = Mutex::new(Me { name: String::new(), picture: String::new() });

/// How Tiny shows the user to themselves on this device: the rail's avatar and the head of its
/// menu. Never sent to a network; each still shows the name and picture the user has there.
/// Empty fields fall back to what the accounts say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Me {
    pub name: String,
    /// A file name in the support directory, copied there when chosen.
    pub picture: String,
}

impl Me {
    pub fn picture_path(&self) -> Option<std::path::PathBuf> {
        (!self.picture.is_empty()).then(|| protocol::support_dir().join(&self.picture))
    }
}

pub fn me() -> Me {
    ME.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

pub fn set_me(me: Me) {
    *ME.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = me;
}

pub fn choices() -> Choices {
    *CHOICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The domains links open for without asking, on this device.
pub fn trusted_links() -> Trusted {
    TRUSTED_LINKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone().unwrap_or_default()
}

pub fn set_trusted_links(trusted: Trusted) {
    *TRUSTED_LINKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(trusted);
}

pub fn set_choices(choices: Choices) {
    *CHOICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = choices;
    super::super::theme::set_compact(choices.compact);
    super::super::theme::set_appearance(choices.appearance);
    super::super::theme::set_dark_theme(choices.dark_theme);
    super::super::theme::set_light_theme(choices.light_theme);
    super::super::theme::set_accent(choices.accent);
    super::super::theme::set_high_contrast(choices.high_contrast);
}

/// chatd's settings as last read (`Request::Settings`). Defaults until the first answer.
pub fn values() -> Values {
    VALUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone().unwrap_or_default()
}

/// Whether chatd's settings have been read since the window opened.
pub fn values_known() -> bool {
    VALUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
}

pub fn set_values(values: Values) {
    *VALUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(values);
}

#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub sidebar: f32,
    pub sidebar_hidden: bool,
    pub overview_hidden: bool,
    /// The one right-pane width.
    pub right: f32,
    pub pins: Vec<Key>,
    /// The window's frame in screen points: x, y, width, height.
    pub frame: Option<(f32, f32, f32, f32)>,
    /// The screen-share pop-out window's remembered frame in screen points: x, y, width, height.
    pub call_popout_share_frame: Option<(f32, f32, f32, f32)>,
    /// The webcam pop-out window's remembered frame in screen points: x, y, width, height.
    pub call_popout_camera_frame: Option<(f32, f32, f32, f32)>,
    /// The in-chat call video pane's remembered height in screen points.
    pub call_picture_height: Option<f32>,
    /// Conversation windows left open, and where each sat (`#756`).
    pub conversation_windows: Vec<(Key, (f32, f32, f32, f32))>,
    /// The conversation that was open, and its title for the strip until its row is read.
    pub open: Option<(Key, String)>,
    pub mode: Mode,
    /// The Telegram folder chip last chosen (T2): the home opens on it again. Folder ids are
    /// the account's own; the home shows every Telegram account's chips, so one choice stands
    /// for the window.
    pub telegram_folder: Option<String>,
    /// The Details switch for channels and groups, and the one for DMs (rule 2).
    pub details_channels: bool,
    pub details_directs: bool,
    pub text_step: i32,
    pub choices: Choices,
    /// Lines this build does not know, as they were.
    pub kept: Vec<String>,
    pub autoplay: Autoplay,
    /// Each Tiny server person's volume and mute for me: server, user, percent, muted. Only
    /// those away from 100 % and heard.
    /// The Tiny server's member list is shown beside the pane.
    pub tiny_members: bool,
    pub me: Me,
    /// Domains whose links open without the question (PL's "Don't ask again for ...").
    pub trusted_links: Trusted,
    /// The window's screen lock (Settings › Privacy). Not one of chatd's settings.
    pub lock: crate::gui::lock::Policy,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            sidebar: layout::SIDEBAR_WIDTH,
            sidebar_hidden: false,
            overview_hidden: false,
            right: layout::RIGHT_WIDTH,
            pins: Vec::new(),
            frame: None,
            call_popout_share_frame: None,
            call_popout_camera_frame: None,
            call_picture_height: None,
            conversation_windows: Vec::new(),
            open: None,
            mode: Mode::Inbox,
            telegram_folder: None,
            details_channels: false,
            details_directs: false,
            text_step: 0,
            choices: Choices::default(),
            kept: Vec::new(),
            autoplay: Autoplay::Always,
            tiny_members: true,
            me: Me::default(),
            trusted_links: Trusted::default(),
            lock: crate::gui::lock::Policy::default(),
        }
    }
}


impl Prefs {
    /// The preferences that can safely travel to another device.
    pub fn export_portable(&self) -> protocol::PortableShellPrefs {
        protocol::PortableShellPrefs {
            pins: self.pins.clone(),
            autoplay: Some(self.autoplay.word().to_owned()),
            tiny_members: Some(self.tiny_members),
            trusted_links: self.trusted_links.iter().map(str::to_owned).collect(),
            details_channels: Some(self.details_channels),
            details_directs: Some(self.details_directs),
            text_step: (!crate::gui::phone::active()).then_some(self.text_step),
            ..Default::default()
        }
    }

    /// Whether portable fields differ from their initial values on this device.
    pub fn has_custom_portable(&self) -> bool {
        let default = Self::default();
        self.pins != default.pins || self.autoplay != default.autoplay
            || self.tiny_members != default.tiny_members || self.trusted_links != default.trusted_links
            || self.details_channels != default.details_channels || self.details_directs != default.details_directs
            || (!crate::gui::phone::active() && self.text_step != default.text_step)
    }

    /// Overwrite portable values or merge into fields still at their defaults.
    pub fn apply_portable(&mut self, incoming: &protocol::PortableShellPrefs, overwrite: bool) {
        let default = Self::default();
        if overwrite {
            self.pins = incoming.pins.clone();
            self.trusted_links = Trusted::from_lines(incoming.trusted_links.iter().map(String::as_str));
        } else {
            for pin in &incoming.pins {
                if !self.pins.contains(pin) { self.pins.push(pin.clone()); }
            }
            for domain in &incoming.trusted_links { self.trusted_links.add(domain); }
        }
        if overwrite || self.autoplay == default.autoplay {
            if let Some(value) = incoming.autoplay.as_deref().and_then(Autoplay::from_word) { self.autoplay = value; }
        }
        if overwrite || self.tiny_members == default.tiny_members {
            if let Some(value) = incoming.tiny_members { self.tiny_members = value; }
        }
        if overwrite || self.details_channels == default.details_channels {
            if let Some(value) = incoming.details_channels { self.details_channels = value; }
        }
        if overwrite || self.details_directs == default.details_directs {
            if let Some(value) = incoming.details_directs { self.details_directs = value; }
        }
        if !crate::gui::phone::active() && (overwrite || self.text_step == default.text_step) {
            if let Some(value) = incoming.text_step { self.text_step = value.clamp(-1, 3); }
        }
    }
}

fn network_word(network: Network) -> &'static str {
    match network {
        Network::Telegram => "telegram",
        Network::Discord => "discord",
        Network::Slack => "slack",
        Network::Teams => "teams",
        Network::Signal => "signal",
        Network::Messages => "messages",
        Network::Tiny => "tiny",
        Network::Mattermost => "mattermost",
    }
}

fn network(word: &str) -> Option<Network> {
    Network::ALL.into_iter().find(|n| network_word(*n) == word)
}

/// Fields are tab-separated, so a tab or newline inside one (a title) becomes a space.
fn clean(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

fn key<'a>(mut fields: impl Iterator<Item = &'a str>) -> Option<Key> {
    let network = network(fields.next()?)?;
    let (account, id) = (fields.next()?, fields.next()?);
    Some(Key { network, account: account.to_owned(), id: id.to_owned() })
}

fn width(text: &str, range: (f32, f32), or: f32) -> f32 {
    text.parse::<f32>().ok().filter(|w| w.is_finite()).map_or(or, |w| w.clamp(range.0, range.1))
}

pub fn parse(text: &str) -> Prefs {
    let mut prefs = Prefs::default();
    let mut legacy_popout_frame = None;
    for line in text.lines() {
        let mut fields = line.split('\t');
        let Some(name) = fields.next() else { continue };
        match name {
            "sidebar_hidden" => prefs.sidebar_hidden = fields.next() == Some("on"),
            "overview_hidden" => prefs.overview_hidden = fields.next() == Some("on"),
            "sidebar" => {
                prefs.sidebar = width(fields.next().unwrap_or(""), layout::SIDEBAR_RANGE, prefs.sidebar);
            }
            "right" => prefs.right = width(fields.next().unwrap_or(""), layout::RIGHT_RANGE, prefs.right),
            "pin" => prefs.pins.extend(key(fields)),
            "frame" => {
                let numbers: Vec<f32> = fields.filter_map(|n| n.parse().ok()).filter(|n: &f32| n.is_finite()).collect();
                if let [x, y, w, h] = numbers[..] {
                    let (min_w, min_h) = layout::MAIN_MIN;
                    prefs.frame = Some((x, y, w.max(min_w), h.max(min_h)));
                }
            }
            "call_popout_frame" => {
                let numbers: Vec<f32> = fields.filter_map(|n| n.parse().ok()).filter(|n: &f32| n.is_finite()).collect();
                if let [x, y, w, h] = numbers[..] {
                    legacy_popout_frame = Some((x, y, w.max(240.), h.max(135.)));
                }
            }
            "call_popout_share_frame" => {
                let numbers: Vec<f32> = fields.filter_map(|n| n.parse().ok()).filter(|n: &f32| n.is_finite()).collect();
                if let [x, y, w, h] = numbers[..] {
                    prefs.call_popout_share_frame = Some((x, y, w.max(240.), h.max(135.)));
                }
            }
            "call_popout_camera_frame" => {
                let numbers: Vec<f32> = fields.filter_map(|n| n.parse().ok()).filter(|n: &f32| n.is_finite()).collect();
                if let [x, y, w, h] = numbers[..] {
                    prefs.call_popout_camera_frame = Some((x, y, w.max(240.), h.max(135.)));
                }
            }
            "call_picture_height" => {
                if let Some(h) = fields.next().and_then(|n| n.parse::<f32>().ok()).filter(|h| h.is_finite()) {
                    prefs.call_picture_height = Some(h.clamp(160., 1200.));
                }
            }
            "conversation_window" => {
                let mut fields = fields;
                let Some(key) = key(fields.by_ref()) else { continue };
                let numbers: Vec<f32> = fields.filter_map(|n| n.parse().ok()).filter(|n: &f32| n.is_finite()).collect();
                if let [x, y, w, h] = numbers[..] {
                    let (min_w, min_h) = layout::WINDOW_MIN;
                    prefs.conversation_windows.push((key, (x, y, w.max(min_w), h.max(min_h))));
                }
            }
            "open" => {
                let mut fields = fields;
                let found = key(fields.by_ref());
                prefs.open = found.map(|key| (key, fields.next().unwrap_or("").to_owned()));
            }
            "mode" => {
                prefs.mode = match (fields.next(), fields.next()) {
                    (Some("people"), _) => Mode::People,
                    (Some("network"), Some(word)) => network(word).map_or(Mode::Inbox, Mode::Network),
                    (Some("space"), Some(word)) => {
                        let rest = std::iter::once(word).chain(fields);
                        key(rest).map_or(Mode::Inbox, Mode::Space)
                    }
                    _ => Mode::Inbox,
                };
            }
            "telegram_folder" => prefs.telegram_folder = fields.next().filter(|id| !id.is_empty()).map(str::to_owned),
            "details" => {
                let on = |word: Option<&str>| word == Some("on");
                prefs.details_channels = on(fields.next());
                prefs.details_directs = on(fields.next());
            }
            "autoplay" => prefs.autoplay = fields.next().and_then(Autoplay::from_word).unwrap_or_default(),
            "text" => {
                prefs.text_step = fields.next().and_then(|n| n.parse::<i32>().ok()).unwrap_or(0).clamp(-1, 3);
            }
            // A value that does not parse reads as the default.
            "appearance" => prefs.choices.appearance = fields.next().and_then(Appearance::from_word).unwrap_or_default(),
            "dark_theme" => prefs.choices.dark_theme = fields.next().and_then(ThemeId::from_dark_word).unwrap_or(ThemeId::Graphite),
            "light_theme" => prefs.choices.light_theme = fields.next().and_then(ThemeId::from_light_word).unwrap_or(ThemeId::Paper),
            "accent" => prefs.choices.accent = fields.next().and_then(Accent::from_word).unwrap_or(Accent::Auto),
            "high_contrast" => prefs.choices.high_contrast = fields.next() == Some("on"),
            "density" => prefs.choices.compact = fields.next() == Some("compact"),
            "previews" => prefs.choices.previews = fields.next() != Some("off"),
            "send" => prefs.choices.command_return = fields.next() == Some("cmd-return"),
            "open_at" => prefs.choices.newest = fields.next() == Some("newest"),
            "typing" => prefs.choices.typing = fields.next() != Some("off"),
            "emoticons" => prefs.choices.emoticons = fields.next() == Some("on"),
            "images" => prefs.choices.images = fields.next() != Some("click"),
            "text_previews" => prefs.choices.text_previews = fields.next() != Some("off"),
            "format_bar" => prefs.choices.format_bar = fields.next() == Some("on"),
            "updates" => prefs.choices.updates = fields.next() != Some("off"),
            "login" => prefs.choices.open_at_login = fields.next() == Some("on"),
            "tray" => prefs.choices.tray = fields.next() == Some("on"),
            "confirm_links" => prefs.choices.confirm_links = fields.next() != Some("off"),
            "strip_tracking" => prefs.choices.strip_tracking = fields.next() == Some("on"),
            "spell" => prefs.choices.spell = fields.next() != Some("off"),
            "send_link_previews" => prefs.choices.send_link_previews = fields.next() != Some("off"),
            "downsize_images" => prefs.choices.downsize_images = fields.next() == Some("on"),
            "auto_popout_call" => prefs.choices.auto_popout_call = fields.next() == Some("on"),
            "reaction_icons" => prefs.choices.reaction_icons = fields.next() != Some("off"),
            "link_ok" => {
                prefs.trusted_links.add(fields.next().unwrap_or(""));
            }
            // Each person's volume once lived here; chatd keeps it now (`CallGain`).
            "tiny_gain" => {}
            "tiny_members" => prefs.tiny_members = fields.next() != Some("off"),
            "me_name" => prefs.me.name = fields.next().unwrap_or("").trim().to_owned(),
            // Only a bare file name: the picture always lives in the support directory.
            "me_picture" => {
                let file = fields.next().unwrap_or("");
                if !file.is_empty() && !file.contains(['/', '\\']) && !file.starts_with('.') {
                    prefs.me.picture = file.to_owned();
                }
            }
            "settings_section" => prefs.choices.section = fields.next().and_then(Section::from_word).unwrap_or(Section::Accounts),
            "lock_away" => prefs.lock.read_away(fields.next().unwrap_or("")),
            "lock_screen" => prefs.lock.read_screen(fields.next()),
            "lock_salt" => prefs.lock.read_salt(fields.next().unwrap_or("")),
            "lock_hash" => prefs.lock.read_hash(fields.next().unwrap_or("")),
            _ if !line.trim().is_empty() => prefs.kept.push(line.to_owned()),
            _ => {}
        }
    }
    if let Some(frame) = legacy_popout_frame {
        if prefs.call_popout_share_frame.is_none() {
            prefs.call_popout_share_frame = Some(frame);
        }
        if prefs.call_popout_camera_frame.is_none() {
            prefs.call_popout_camera_frame = Some(frame);
        }
    }
    prefs
}

pub fn write(prefs: &Prefs) -> String {
    let mut text = format!("sidebar\t{}\nright\t{}\n", prefs.sidebar, prefs.right);
    if prefs.sidebar_hidden {
        text.push_str("sidebar_hidden\ton\n");
    }
    if prefs.overview_hidden {
        text.push_str("overview_hidden\ton\n");
    }
    let key = |key: &Key| format!("{}\t{}\t{}", network_word(key.network), clean(&key.account), clean(&key.id));
    for pin in &prefs.pins {
        text.push_str(&format!("pin\t{}\n", key(pin)));
    }
    if let Some((x, y, w, h)) = prefs.frame {
        text.push_str(&format!("frame\t{x}\t{y}\t{w}\t{h}\n"));
    }
    if let Some((x, y, w, h)) = prefs.call_popout_share_frame {
        text.push_str(&format!("call_popout_share_frame\t{x}\t{y}\t{w}\t{h}\n"));
    }
    if let Some((x, y, w, h)) = prefs.call_popout_camera_frame {
        text.push_str(&format!("call_popout_camera_frame\t{x}\t{y}\t{w}\t{h}\n"));
    }
    if let Some(h) = prefs.call_picture_height {
        text.push_str(&format!("call_picture_height\t{h}\n"));
    }
    for (window, (x, y, w, h)) in &prefs.conversation_windows {
        text.push_str(&format!("conversation_window\t{}\t{x}\t{y}\t{w}\t{h}\n", key(window)));
    }
    if let Some((open, title)) = &prefs.open {
        text.push_str(&format!("open\t{}\t{}\n", key(open), clean(title)));
    }
    match &prefs.mode {
        Mode::Inbox => text.push_str("mode\tinbox\n"),
        Mode::People => text.push_str("mode\tpeople\n"),
        Mode::Network(network) => text.push_str(&format!("mode\tnetwork\t{}\n", network_word(*network))),
        Mode::Space(space) => text.push_str(&format!("mode\tspace\t{}\n", key(space))),
    }
    if let Some(folder) = &prefs.telegram_folder {
        text.push_str(&format!("telegram_folder\t{}\n", clean(folder)));
    }
    let word = |on: bool| if on { "on" } else { "off" };
    text.push_str(&format!("details\t{}\t{}\n", word(prefs.details_channels), word(prefs.details_directs)));
    text.push_str(&format!("text\t{}\n", prefs.text_step));
    let (choices, default) = (prefs.choices, Choices::default());
    let lines: [(&str, bool, &str); 25] = [
        ("appearance", choices.appearance != default.appearance, choices.appearance.word()),
        ("dark_theme", choices.dark_theme != default.dark_theme, choices.dark_theme.word()),
        ("light_theme", choices.light_theme != default.light_theme, choices.light_theme.word()),
        ("accent", choices.accent != default.accent, choices.accent.word()),
        ("high_contrast", choices.high_contrast != default.high_contrast, "on"),
        ("density", choices.compact != default.compact, "compact"),
        ("previews", choices.previews != default.previews, "off"),
        ("send", choices.command_return != default.command_return, "cmd-return"),
        ("open_at", choices.newest != default.newest, "newest"),
        ("typing", choices.typing != default.typing, "off"),
        ("emoticons", choices.emoticons != default.emoticons, "on"),
        ("images", choices.images != default.images, "click"),
        ("text_previews", choices.text_previews != default.text_previews, "off"),
        ("format_bar", choices.format_bar != default.format_bar, "on"),
        ("updates", choices.updates != default.updates, "off"),
        ("login", choices.open_at_login != default.open_at_login, "on"),
        ("tray", choices.tray != default.tray, "on"),
        ("confirm_links", choices.confirm_links != default.confirm_links, "off"),
        ("strip_tracking", choices.strip_tracking != default.strip_tracking, "on"),
        ("spell", choices.spell != default.spell, "off"),
        ("send_link_previews", choices.send_link_previews != default.send_link_previews, "off"),
        ("downsize_images", choices.downsize_images != default.downsize_images, "on"),
        ("auto_popout_call", choices.auto_popout_call != default.auto_popout_call, "on"),
        ("reaction_icons", choices.reaction_icons != default.reaction_icons, "off"),
        ("settings_section", choices.section != default.section, ""),
    ];
    for (name, changed, value) in lines {
        if !changed {
            continue;
        }
        match name {
            "settings_section" => text.push_str(&format!("{name}\t{}\n", choices.section.word())),
            _ => text.push_str(&format!("{name}\t{value}\n")),
        }
    }
    for domain in prefs.trusted_links.iter() {
        text.push_str(&format!("link_ok\t{}\n", clean(domain)));
    }
    for line in &prefs.kept {
        text.push_str(line);
        text.push('\n');
    }
    if !prefs.tiny_members {
        text.push_str("tiny_members\toff\n");
    }
    if !prefs.me.name.is_empty() {
        text.push_str(&format!("me_name\t{}\n", clean(&prefs.me.name)));
    }
    if !prefs.me.picture.is_empty() {
        text.push_str(&format!("me_picture\t{}\n", clean(&prefs.me.picture)));
    }
    if prefs.autoplay != Autoplay::default() {
        text.push_str(&format!("autoplay\t{}\n", prefs.autoplay.word()));
    }
    text.push_str(&prefs.lock.write_lines());
    text
}

/// Reads the file now. Small, and read once before the window opens.
pub fn read() -> Prefs {
    std::fs::read_to_string(protocol::support_dir().join(FILE)).map(|text| parse(&text)).unwrap_or_default()
}

/// Whether a saved frame may be used on these displays: at least half of it on one of them.
pub fn frame_visible(frame: (f32, f32, f32, f32), displays: &[(f32, f32, f32, f32)]) -> bool {
    let (x, y, w, h) = frame;
    displays.iter().any(|&(dx, dy, dw, dh)| {
        let across = (x + w).min(dx + dw) - x.max(dx);
        let down = (y + h).min(dy + dh) - y.max(dy);
        across > 0. && down > 0. && across * down >= w * h / 2.
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(network: Network, id: &str) -> Key {
        Key { network, account: "T1".into(), id: id.into() }
    }

    #[test]
    fn portable_preferences_leave_geometry_and_lock_on_this_device() {
        let source = Prefs {
            pins: vec![key(Network::Slack, "channel")],
            frame: Some((10., 20., 900., 700.)),
            autoplay: Autoplay::Hover,
            tiny_members: false,
            details_channels: true,
            details_directs: true,
            trusted_links: Trusted::from_lines(["example.com"]),
            text_step: 2,
            ..Prefs::default()
        };
        let portable = source.export_portable();
        for overwrite in [true, false] {
            let mut target = Prefs { frame: Some((50., 60., 1000., 800.)), sidebar: 333., lock: crate::gui::lock::Policy { on_screen_lock: true, ..Default::default() }, ..Prefs::default() };
            let lock = target.lock.clone();
            target.apply_portable(&portable, overwrite);
            assert_eq!(target.frame, Some((50., 60., 1000., 800.)));
            assert_eq!(target.sidebar, 333.);
            assert_eq!(target.lock, lock);
            assert_eq!(target.pins, source.pins);
            assert_eq!(target.trusted_links, source.trusted_links);
            assert_eq!(target.autoplay, source.autoplay);
            assert_eq!(target.tiny_members, source.tiny_members);
            assert_eq!(target.details_channels, source.details_channels);
            assert_eq!(target.details_directs, source.details_directs);
            if !crate::gui::phone::active() { assert_eq!(target.text_step, 2); }
            assert!(target.has_custom_portable());
        }
        let mut target = Prefs { autoplay: Autoplay::Never, pins: vec![key(Network::Discord, "existing")], ..Prefs::default() };
        target.apply_portable(&portable, false);
        assert_eq!(target.autoplay, Autoplay::Never);
        assert_eq!(target.pins.len(), 2);
    }

    #[test]
    fn everything_the_window_remembers_survives_a_round_trip() {
        let saved = Prefs {
            sidebar: 300.,
            sidebar_hidden: true,
            overview_hidden: true,
            right: 380.,
            pins: vec![key(Network::Slack, "T1"), key(Network::Discord, "9")],
            frame: Some((120., 80., 1300., 800.)),
            call_popout_share_frame: Some((1400., 760., 480., 270.)),
            call_popout_camera_frame: Some((900., 600., 368., 207.)),
            call_picture_height: Some(360.),
            conversation_windows: vec![(key(Network::Telegram, "dm"), (40., 40., 720., 640.))],
            open: Some((key(Network::Discord, "c1"), "#general\twith a tab".into())),
            mode: Mode::Space(key(Network::Discord, "9")),
            telegram_folder: Some("2".into()),
            details_channels: true,
            details_directs: false,
            text_step: 2,
            choices: Choices { appearance: Appearance::Light, dark_theme: ThemeId::Mocha, light_theme: ThemeId::Stone, accent: Accent::Emerald, high_contrast: true, compact: true, previews: false, send_link_previews: false, downsize_images: true, auto_popout_call: true, reaction_icons: false, command_return: true, newest: true, typing: false, emoticons: true, images: false, text_previews: false, format_bar: true, updates: false, open_at_login: true, tray: true, confirm_links: false, strip_tracking: true, spell: false, section: Section::Audio },
            kept: Vec::new(),
            autoplay: Autoplay::Hover,
            tiny_members: false,
            me: Me { name: "Justin\tS".into(), picture: "me-17.png".into() },
            trusted_links: Trusted::from_lines(["example.com", "example.co.uk"]),
            lock: crate::gui::lock::Policy::default(),
        };
        let read = parse(&write(&saved));
        let me = Me { name: "Justin S".into(), picture: "me-17.png".into() };
        assert_eq!(read, Prefs { open: Some((key(Network::Discord, "c1"), "#general with a tab".into())), me, ..saved.clone() });
        assert_eq!(read.telegram_folder.as_deref(), Some("2"), "the folder chip last chosen is remembered");
        assert!(read.choices.tray, "the tray choice survives the round trip");
        assert_eq!(parse(&write(&Prefs { telegram_folder: None, ..Prefs::default() })).telegram_folder, None, "nothing is written for All");
        for mode in [Mode::Inbox, Mode::People, Mode::Network(Network::Telegram)] {
            assert_eq!(parse(&write(&Prefs { mode: mode.clone(), ..Prefs::default() })).mode, mode);
        }
    }

    #[test]
    fn a_single_old_popout_frame_seeds_each_kind_without_overriding_newer_keys() {
        let legacy = parse("call_popout_frame\t1400\t760\t368\t207\n");
        assert_eq!(legacy.call_popout_share_frame, Some((1400., 760., 368., 207.)));
        assert_eq!(legacy.call_popout_camera_frame, Some((1400., 760., 368., 207.)));
        let mixed = parse(
            "call_popout_frame\t1400\t760\t368\t207\ncall_popout_share_frame\t100\t120\t480\t270\n",
        );
        assert_eq!(mixed.call_popout_share_frame, Some((100., 120., 480., 270.)));
        assert_eq!(mixed.call_popout_camera_frame, Some((1400., 760., 368., 207.)));
        let written = write(&mixed);
        assert!(written.contains("call_popout_share_frame\t100\t120\t480\t270\n"));
        assert!(written.contains("call_popout_camera_frame\t1400\t760\t368\t207\n"));
        assert!(!written.contains("\ncall_popout_frame\t"));
        assert_eq!(parse(&written).call_popout_share_frame, mixed.call_popout_share_frame);
        assert_eq!(parse(&written).call_popout_camera_frame, mixed.call_popout_camera_frame);
    }

    #[test]
    fn our_picture_is_only_ever_a_file_in_the_support_directory() {
        for bad in ["../secret.png", "C:\\Users\\x.png", "/etc/x.png", ".hidden.png", ""] {
            assert_eq!(parse(&format!("me_picture\t{bad}\n")).me.picture, "", "{bad}");
        }
        assert_eq!(parse("me_picture\tme-1.webp\n").me.picture, "me-1.webp");
        // Nothing is written for a profile left to the accounts.
        assert!(!write(&Prefs::default()).contains("me_"));
    }

    #[test]
    fn bad_lines_are_skipped_and_values_are_kept_in_range() {
        let odd = parse(
            "sidebar\t9000\nright\twide\npin\tmyspace\ta\tb\nnonsense\npin\tslack\tT1\tT1\nframe\t1\t2\t100\t100\ntext\t9\nmode\tspace\tnope\nautoplay\tsometimes\n",
        );
        assert_eq!(odd.sidebar, 420.);
        assert_eq!(odd.right, layout::RIGHT_WIDTH);
        assert_eq!(odd.pins, vec![key(Network::Slack, "T1")]);
        // A frame below the minimum grows to it; the text step stops at +3.
        assert_eq!(odd.frame, Some((1., 2., layout::MAIN_MIN.0, layout::MAIN_MIN.1)));
        let tiny = parse("conversation_window\ttelegram\tT1\tdm\t10\t10\t10\t10\n");
        assert_eq!(tiny.conversation_windows, vec![(key(Network::Telegram, "dm"), (10., 10., layout::WINDOW_MIN.0, layout::WINDOW_MIN.1))]);
        assert_eq!((odd.text_step, odd.mode, odd.autoplay), (3, Mode::Inbox, Autoplay::Always));
        assert_eq!(parse(""), Prefs::default());
    }

    #[test]
    fn only_changed_choices_are_written_and_lines_from_a_newer_build_are_kept() {
        let text = write(&Prefs::default());
        for name in ["dark_theme", "light_theme", "accent", "density", "previews", "send", "open_at", "typing", "emoticons", "images", "text_previews", "downsize_images", "format_bar", "settings_section", "confirm_links", "strip_tracking", "link_ok", "spell", "login", "tray"] {
            assert!(!text.contains(name), "{name} is at its default and not written");
        }
        assert!(write(&Prefs { choices: Choices { dark_theme: ThemeId::Nord, light_theme: ThemeId::Stone, accent: Accent::Rose, ..Choices::default() }, ..Prefs::default() }).contains("dark_theme\tnord\nlight_theme\tstone\naccent\trose\n"));
        assert_eq!(parse("dark_theme\tpaper\nlight_theme\tnord\naccent\tneon\n").choices, Choices::default());
        assert!(write(&Prefs { choices: Choices { text_previews: false, ..Choices::default() }, ..Prefs::default() }).contains("text_previews\toff\n"));
        assert!(!parse("text_previews\toff\n").choices.text_previews);
        assert!(parse("text_previews\ton\n").choices.text_previews);
        assert!(write(&Prefs { choices: Choices { downsize_images: true, ..Choices::default() }, ..Prefs::default() }).contains("downsize_images\ton\n"));
        assert!(parse("downsize_images\ton\n").choices.downsize_images);
        assert!(!parse("downsize_images\toff\n").choices.downsize_images);
        let newer = "sidebar\t300\ntheme\tlight\nbounce\tonce\n";
        let read = parse(newer);
        assert_eq!(read.kept, ["theme\tlight", "bounce\tonce"]);
        let again = write(&read);
        assert!(again.contains("theme\tlight\n") && again.contains("bounce\tonce\n"), "{again}");
        // Junk reads as the default.
        assert_eq!(parse("density\tcosy\nsend\t?\nsettings_section\tx\nlogin\t?\n").choices, Choices::default());
        // The tray choice is off until it is turned on, and junk reads as off.
        assert!(write(&Prefs { choices: Choices { tray: true, ..Choices::default() }, ..Prefs::default() }).contains("tray\ton\n"));
        assert!(parse("tray\ton\n").choices.tray);
        assert!(!parse("tray\talways\n").choices.tray);
        // A section is kept by its name: an index from an older build, or a section a newer
        // build added, opens Accounts rather than whatever sits at that place now.
        assert!(write(&Prefs { choices: Choices { section: Section::Privacy, ..Choices::default() }, ..Prefs::default() }).contains("settings_section\tprivacy\n"));
        assert_eq!(parse("settings_section\tstorage\n").choices.section, Section::Storage);
        assert_eq!(parse("settings_section\t6\n").choices.section, Section::Accounts);
        assert_eq!(parse("settings_section\tnotifications\n").choices.section, Section::Notifications);
        assert_eq!(parse("settings_section\tintegrations\n").choices.section, Section::Accounts);
        // Open at login is off until it is switched on, and only "on" is written.
        assert!(write(&Prefs { choices: Choices { open_at_login: true, ..Choices::default() }, ..Prefs::default() }).contains("login\ton\n"));
        assert!(parse("login\ton\n").choices.open_at_login);
        assert!(!parse("login\toff\n").choices.open_at_login);
    }

    #[test]
    fn a_frame_is_restored_only_when_half_of_it_is_on_a_display() {
        let main = [(0., 0., 1512., 982.)];
        assert!(frame_visible((100., 100., 1120., 720.), &main));
        // Mostly off the right edge: centered instead.
        assert!(!frame_visible((1200., 100., 1120., 720.), &main));
        // On a display that is gone.
        assert!(!frame_visible((-1900., 0., 1120., 720.), &main));
        assert!(frame_visible((-1900., 0., 1120., 720.), &[(0., 0., 1512., 982.), (-1920., 0., 1920., 1080.)]));
    }
}
