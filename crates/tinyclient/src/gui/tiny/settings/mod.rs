//! Server Settings: a full-window overlay, as Discord's, over the rail and every pane. A left
//! column of pages, the page on the right, Escape or the close button to leave. A page that edits
//! keeps its changes in a draft until Save in the unsaved-changes bar; Reset puts them back.
//!
//! Each page is one function in its own file, `settings/<page>.rs`, with the same signature:
//!
//! ```ignore
//! pub(in crate::gui::tiny) fn <page>(shell: &Shell, facts: &Facts, window: &mut Window, cx: &mut Context<Shell>) -> AnyElement
//! ```
//!
//! A page that edits also gives `dirty`, `save` and `reset` (Overview, Roles, Channels, Privacy), which the
//! frame calls from [`Shell::tiny_settings_dirty`], [`Shell::tiny_settings_save`] and
//! [`Shell::tiny_settings_reset`]. Its draft lives in [`Overlay`] (and text fields, which need a
//! window context to make, in [`Fields`]). What goes at once (a role made, a new order, a revoke)
//! is sent from the page. A page is listed only where `visible` says this account may see it.
//! The pieces the pages share are in `kit`.

mod audit;
mod backup;
mod bans;
mod bots;
mod channels;
mod danger;
mod emoji;
mod encryption;
mod invites;
mod kit;
pub(in crate::gui::tiny) mod linking;
mod members;
mod overview;
pub(in crate::gui::tiny) mod passkeys;
mod privacy;
mod reports;
mod roles;
mod signin;
mod voice;

use super::Page as Facts;
use crate::gui::chrome;
use crate::gui::components::{button, button_disabled, glyph, ButtonKind};
use crate::gui::input::TextInput;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, AnyElement, Context, Div, Entity, SharedString, Window};

pub(in crate::gui) use bans::banned_name;
pub(in crate::gui::tiny) use audit::{collapse as audit_collapse, icon as audit_icon, marked as audit_marked};
#[cfg(feature = "gui-shot")]
pub(in crate::gui) use channels::Sel;
pub(in crate::gui) use danger::confirmed;
pub(in crate::gui) use invites::revocable;
pub(in crate::gui::tiny) use kit::{card, check_box, note};
pub(in crate::gui::tiny) use passkeys::{Held as Passkeys, LinkFrom};
pub(in crate::gui::tiny) use signin::provider_words;
#[cfg(feature = "gui-shot")]
pub(in crate::gui) use members::selectable as tickable;

/// The roles' ids, most senior first: what `--tiny-pick` counts in.
#[cfg(feature = "gui-shot")]
pub(in crate::gui) fn roles_in_order(community: &protocol::TinyCommunity) -> Vec<String> {
    roles::ordered(community).into_iter().map(|role| role.id.clone()).collect()
}

/// The pages, in the order the column lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::gui) enum Page {
    Overview,
    Roles,
    Emoji,
    Members,
    Bots,
    Invites,
    Bans,
    Channels,
    Voice,
    Audit,
    Reports,
    Privacy,
    SignIn,
    Encryption,
    Danger,
}

impl Page {
    /// Desktop navigation and the phone list always use the same permission checks.
    fn permitted<'a>(facts: &'a Facts<'a>) -> impl Iterator<Item = Page> + 'a {
        Self::ALL.into_iter().filter(move |page| page.visible(facts))
    }

    pub const ALL: [Page; 15] = [
        Page::Overview,
        Page::Roles,
        Page::Emoji,
        Page::Members,
        Page::Bots,
        Page::Invites,
        Page::Bans,
        Page::Channels,
        Page::Voice,
        Page::Audit,
        Page::Reports,
        Page::Privacy,
        Page::SignIn,
        Page::Encryption,
        Page::Danger,
    ];

    fn unavailable(self, community: &protocol::TinyCommunity) -> bool {
        let list = match self {
            Page::Invites => "invites",
            // Newer servers query the filtered log independently.
            Page::Audit if !community.has(protocol::TINY_FEATURE_AUDIT_QUERY) => "audit",
            _ => return false,
        };
        community.unavailable.iter().any(|name| name == list)
    }

    pub fn label(self) -> &'static str {
        match self {
            Page::Overview => "Overview",
            Page::Roles => "Roles",
            Page::Emoji => "Emoji",
            Page::Members => "Members",
            Page::Bots => "Bots",
            Page::Invites => "Invites",
            Page::Bans => "Bans",
            Page::Channels => "Channels",
            Page::Voice => "Voice & media",
            Page::Audit => "Audit log",
            Page::Reports => "Reports",
            Page::Privacy => "Privacy",
            Page::SignIn => "Sign-in & account",
            Page::Encryption => "Encryption",
            Page::Danger => "Danger zone",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Page::Overview => "icons/server.svg",
            Page::Roles => "icons/shield.svg",
            Page::Emoji => "icons/smile.svg",
            Page::Members => "icons/users.svg",
            Page::Bots => "icons/bot.svg",
            Page::Invites => "icons/user-plus.svg",
            Page::Bans => "icons/ban.svg",
            Page::Channels => "icons/volume-2.svg",
            Page::Voice => "icons/signal.svg",
            Page::Audit => "icons/list.svg",
            Page::Reports => "icons/flag.svg",
            Page::Privacy => "icons/eye-off.svg",
            Page::SignIn => "icons/key.svg",
            Page::Encryption => "icons/lock.svg",
            Page::Danger => "icons/triangle-alert.svg",
        }
    }

    /// The column's group the page is under.
    fn group(self) -> &'static str {
        match self {
            Page::Overview | Page::Roles | Page::Emoji => "Server",
            Page::Members | Page::Bots | Page::Invites | Page::Bans => "People",
            Page::Channels | Page::Voice => "Voice",
            Page::Audit | Page::Reports | Page::Privacy | Page::SignIn | Page::Encryption | Page::Danger => "Security",
        }
    }

    /// Whether this account sees the page. Overview is for everyone, read-only to those who
    /// can't change it; the others need what they manage, and a server new enough for them.
    pub fn visible(self, facts: &Facts) -> bool {
        let community = facts.community;
        let may = facts.may;
        let can = |id: &str| community.allowed(id);
        match self {
            Page::Overview => true,
            Page::Roles => community.has(protocol::TINY_FEATURE_ROLES) && may.manage_roles,
            Page::Emoji => (community.has(protocol::TINY_FEATURE_CUSTOM_EMOJI) || community.has(protocol::TINY_FEATURE_STICKERS)) && may.edit_server,
            Page::Members => may.manage_roles || can("community.members.remove") || can("community.members.timeout") || can("community.members.ban"),
            Page::Bots => can("community.bots.manage"),
            Page::Invites => may.read_invites,
            Page::Bans => may.read_bans,
            Page::Channels => may.make_room || may.edit_room || may.delete_room,
            Page::Voice => may.edit_server,
            Page::Audit => may.read_audit,
            Page::Reports => community.has(protocol::TINY_FEATURE_ABUSE_REPORTS) && can("community.reports.manage"),
            // What the server keeps about everyone in it: every member may read it, an owner changes it.
            Page::Privacy => crate::tiny_setup::offered(community),
            // Every member can manage their own profile, avatar, display name, passkeys, sessions,
            // and account deletion on this server.
            Page::SignIn => true,
            // Everyone's own devices and the people they talk to: not a power over the server.
            Page::Encryption => community.has(protocol::TINY_FEATURE_E2EE_TEXT),
            Page::Danger => may.owner,
        }
    }
}

/// Server Settings while it is open: the page on show and each page's draft.
pub(in crate::gui) struct Overlay {
    pub page: Page,
    /// On a phone the navigation column is its own page.
    phone_list: bool,
    /// The channel the Channels page opens on, when it was opened from one.
    pub channel: Option<String>,
    pub overview: overview::Draft,
    pub roles: roles::Draft,
    pub members: members::Draft,
    pub channels: channels::Draft,
    pub bots: bots::Draft,
    pub emoji: emoji::Draft,
    pub audit: audit::Draft,
    pub reports: reports::Draft,
    pub danger: danger::Draft,
    pub encryption: encryption::Draft,
    /// A save is with the server.
    pub saving: bool,
    /// What the server said no to, in the unsaved-changes bar.
    pub error: Option<String>,
    /// Shown for a moment after a save went through.
    pub saved: bool,
    /// The page's scroll: each page opens at its top.
    pub scroll: gpui::ScrollHandle,
}

impl Overlay {
    fn new(page: Page, channel: Option<String>) -> Overlay {
        Overlay {
            page,
            phone_list: page == Page::Overview && crate::gui::phone::active(),
            channel,
            overview: Default::default(),
            roles: Default::default(),
            members: Default::default(),
            channels: Default::default(),
            bots: Default::default(),
            emoji: Default::default(),
            audit: Default::default(),
            reports: Default::default(),
            danger: Default::default(),
            encryption: Default::default(),
            saving: false,
            error: None,
            saved: false,
            scroll: gpui::ScrollHandle::new(),
        }
    }
}

/// The text fields the pages edit with. Made once, with the shell.
pub(in crate::gui) struct Fields {
    pub name: Entity<TextInput>,
    pub description: Entity<TextInput>,
    pub welcome: Entity<TextInput>,
    /// Images and GIFs, as mebibytes, or the current byte count when that is not a whole mebibyte.
    pub image_max: Entity<TextInput>,
    /// Video and every other file, in the same form as `image_max`.
    pub file_max: Entity<TextInput>,
    pub role_name: Entity<TextInput>,
    pub role_color: Entity<TextInput>,
    pub member_search: Entity<TextInput>,
    pub ban_search: Entity<TextInput>,
    pub room_name: Entity<TextInput>,
    pub room_topic: Entity<TextInput>,
    pub category_name: Entity<TextInput>,
    /// The name of a bot about to be created.
    pub bot_name: Entity<TextInput>,
    /// The name of a custom emoji or sticker being uploaded or renamed.
    pub emoji_name: Entity<TextInput>,
    /// What a dangerous modal asks to be typed.
    pub confirm: Entity<TextInput>,
    /// A new device's link code, on the Encryption page.
    pub link_code: Entity<TextInput>,
    /// The six digits a new device shows, typed on the device approving it.
    pub link_check: Entity<TextInput>,
    /// A recovery key typed to check it.
    pub recovery_check: Entity<TextInput>,
    /// A new backup file's passphrase, twice, and the one of a backup to import.
    pub backup_passphrase: Entity<TextInput>,
    pub backup_again: Entity<TextInput>,
    pub backup_open: Entity<TextInput>,
    /// Moderator note input on the Reports page.
    pub report_note: Entity<TextInput>,
    /// This member's display name on the Sign-in & account page.
    pub my_name: Entity<TextInput>,
}

impl Fields {
    pub fn new(cx: &mut Context<Shell>) -> Fields {
        let name = cx.new(|cx| TextInput::new("Server name", cx));
        let description = cx.new(|cx| TextInput::multiline("What this server is, in a sentence or two", cx));
        let welcome = cx.new(|cx| TextInput::multiline("What new members read on the server's home", cx));
        let image_max = cx.new(|cx| TextInput::new("MiB", cx));
        let file_max = cx.new(|cx| TextInput::new("MiB", cx));
        let role_name = cx.new(|cx| TextInput::new("Role name", cx));
        let role_color = cx.new(|cx| TextInput::new("#RRGGBB", cx));
        let member_search = cx.new(|cx| TextInput::new("Search by name or email", cx));
        let ban_search = cx.new(|cx| TextInput::new("Search bans", cx));
        let room_name = cx.new(|cx| TextInput::new("Channel name", cx));
        let room_topic = cx.new(|cx| TextInput::new("What the channel is for", cx));
        let category_name = cx.new(|cx| TextInput::new("Category name", cx));
        let bot_name = cx.new(|cx| TextInput::new("Bot name", cx));
        let emoji_name = cx.new(|cx| TextInput::new("emoji_name", cx));
        let confirm = cx.new(|cx| TextInput::new("Type the server's name", cx));
        let link_code = cx.new(|cx| TextInput::new("tiny-link-1.…", cx));
        let link_check = cx.new(|cx| TextInput::new("000 000", cx));
        let recovery_check = cx.new(|cx| TextInput::new("Type your recovery key to check it", cx));
        let backup_passphrase = cx.new(|cx| TextInput::secret("Passphrase · 12+ characters", cx));
        let backup_again = cx.new(|cx| TextInput::secret("Confirm passphrase", cx));
        let backup_open = cx.new(|cx| TextInput::secret("Backup passphrase", cx));
        let report_note = cx.new(|cx| TextInput::new("Add a moderator note…", cx));
        let my_name = cx.new(|cx| TextInput::new("Your display name", cx));
        for input in [&name, &description, &welcome, &image_max, &file_max, &role_name, &role_color, &member_search, &ban_search, &room_name, &room_topic, &category_name, &bot_name, &emoji_name, &confirm, &link_code, &link_check, &recovery_check, &backup_passphrase, &backup_again, &backup_open, &report_note, &my_name] {
            cx.subscribe(input, |_, _, _: &crate::gui::input::InputEvent, cx| cx.notify()).detach();
            // Escape in a field leaves Server Settings, as it does anywhere else in it.
            cx.subscribe(input, |this, _, key: &crate::gui::input::InputKey, cx| {
                if *key == crate::gui::input::InputKey::Escape {
                    this.tiny_escape(cx);
                }
            })
            .detach();
        }
        Fields { name, description, welcome, image_max, file_max, role_name, role_color, member_search, ban_search, room_name, room_topic, category_name, bot_name, emoji_name, confirm, link_code, link_check, recovery_check, backup_passphrase, backup_again, backup_open, report_note, my_name }
    }
}

/// A page's title and the sentence under it.
pub(in crate::gui::tiny) fn page_head(title: &'static str, about: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(div().type_headline().text_color(theme::text()).child(title))
        .when(!about.is_empty(), |head| head.child(div().whitespace_normal().type_ui().text_color(theme::text_soft()).child(about)))
}

/// A labelled section of a page.
pub(in crate::gui::tiny) fn section(label: &'static str) -> Div {
    div().flex().flex_col().gap(px(8.)).child(crate::gui::components::section_label(label, None))
}

/// The unsaved-changes bar at the foot of an edited page. `save` is the button's label and kind.
fn unsaved_bar(saving: bool, error: Option<String>, save: (SharedString, ButtonKind), cx: &mut Context<Shell>) -> Div {
    let save = if saving {
        button_disabled("Saving…").into_any_element()
    } else {
        button("tiny-settings-save", save.1, save.0).on_click(cx.listener(|this, _, _, cx| this.tiny_settings_save(cx))).into_any_element()
    };
    let (words, tone): (SharedString, _) = match error {
        Some(detail) => (detail.into(), theme::danger()),
        None => ("You have unsaved changes.".into(), theme::text()),
    };
    div()
        .w_full()
        .max_w(px(680.))
        .h(px(52.))
        .pl(px(16.))
        .pr(px(10.))
        .rounded(px(theme::R_FLOAT))
        .bg(theme::overlay())
        .border_1()
        .border_color(theme::overlay_edge())
        .shadow(theme::shadow_modal())
        .flex()
        .items_center()
        .gap(px(8.))
        .child(div().flex_1().min_w_0().truncate().type_ui().font_weight(theme::MEDIUM).text_color(tone).child(words))
        .child(button("tiny-settings-reset", ButtonKind::Ghost, "Reset").on_click(cx.listener(|this, _, _, cx| this.tiny_settings_reset(cx))))
        .child(save)
}

#[derive(Debug, PartialEq, Eq)]
enum PhoneBack { Stay, List, Close }

fn phone_back(list: bool, dirty: bool, saving: bool) -> PhoneBack {
    if list {
        PhoneBack::Close
    } else if saving || dirty {
        PhoneBack::Stay
    } else {
        PhoneBack::List
    }
}

impl Shell {
    /// Opens Server Settings at `page`, from the header menu or a channel's Edit.
    pub(in crate::gui) fn tiny_open_settings(&mut self, page: Page, channel: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        self.tiny_state.float = None;
        self.tiny_state.sub = None;
        self.tiny_state.modal = None;
        self.tiny_state.card = None;
        self.tiny_state.settings = Some(Overlay::new(page, channel));
        self.tiny_settings_reset_all(cx);
        self.tiny_settings_refreshed(cx);
        self.tiny_settings_enter(page, cx);
        cx.notify();
    }

    /// Selects a connected Tiny server and opens its Server Settings › Sign-in page directly
    /// (e.g. from Settings › Accounts › Sign-in & passkeys).
    pub(in crate::gui) fn tiny_open_account_signin(&mut self, account: protocol::AccountKey, cx: &mut Context<Self>) {
        self.go(crate::gui::sidebar::Mode::Network(protocol::Network::Tiny), cx);
        self.prefer_tiny(account, cx);
        self.tiny_state.float = None;
        self.tiny_state.sub = None;
        self.tiny_state.modal = None;
        self.tiny_state.card = None;
        self.tiny_state.settings = Some(Overlay::new(Page::SignIn, None));
        self.tiny_settings_reset_all(cx);
        self.tiny_settings_refreshed(cx);
        self.tiny_settings_enter(Page::SignIn, cx);
        cx.notify();
    }

    /// A page comes on show: the audit reads its first page the first time.
    fn tiny_settings_enter(&mut self, page: Page, cx: &mut Context<Self>) {
        if page == Page::Audit && self.tiny_state.settings.as_ref().is_some_and(|overlay| !overlay.audit.asked) {
            self.tiny_audit_load(false, cx);
        }
        if page == Page::Reports && self.tiny_state.settings.as_ref().is_some_and(|overlay| !overlay.reports.asked) {
            self.tiny_reports_load(false, cx);
        }
        if page == Page::Bots && self.tiny_state.settings.as_ref().is_some_and(|overlay| !overlay.bots.asked) {
            self.tiny_bots_load(cx);
        }
        if page == Page::Emoji && self.tiny_state.settings.as_ref().is_some_and(|overlay| !overlay.emoji.asked) {
            self.tiny_emoji_load(cx);
        }
        if page == Page::Encryption {
            self.tiny_e2ee_load(cx);
        }
        // An owner's page is the server's own outline, read once.
        if page == Page::Privacy {
            self.tiny_privacy_enter(cx);
        }
        // This account's own passkeys, read each time the page comes on show.
        if page == Page::SignIn {
            self.tiny_signin_enter(cx);
        }
    }

    pub(in crate::gui) fn tiny_close_settings(&mut self, cx: &mut Context<Self>) {
        if crate::gui::phone::active() {
            let Some(overlay) = self.tiny_state.settings.as_ref() else { return };
            let saving = overlay.saving;
            match phone_back(overlay.phone_list, self.tiny_settings_dirty(cx), saving) {
                PhoneBack::Stay => {
                    self.toast(None, if saving { "Saving changes…" } else { "Save or reset your changes before leaving." }, cx);
                    return;
                }
                PhoneBack::List => {
                    if let Some(overlay) = self.tiny_state.settings.as_mut() {
                        overlay.encryption.invalidate_reads();
                        overlay.page = Page::Overview;
                        overlay.phone_list = true;
                        overlay.scroll.set_offset(gpui::point(px(0.), px(0.)));
                        overlay.error = None;
                    }
                    cx.notify();
                    return;
                }
                PhoneBack::Close => {}
            }
        }
        self.tiny_state.settings = None;
        cx.notify();
    }

    fn tiny_settings_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if let Some(overlay) = self.tiny_state.settings.as_mut() {
            overlay.phone_list = false;
            if overlay.page != page {
                overlay.encryption.invalidate_reads();
            }
            overlay.page = page;
            overlay.error = None;
            overlay.saved = false;
            overlay.scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
        // What was typed on the page left is put back: a page's changes don't follow to another.
        self.tiny_settings_reset_all(cx);
        self.tiny_settings_enter(page, cx);
        cx.notify();
    }

    fn tiny_settings_reset_all(&mut self, cx: &mut Context<Self>) {
        self.tiny_overview_reset(cx);
        self.tiny_roles_reset(cx);
        self.tiny_channels_reset(cx);
        self.tiny_privacy_reset();
    }

    /// The page on show has changes not yet saved.
    pub(in crate::gui) fn tiny_settings_dirty(&self, cx: &gpui::App) -> bool {
        let Some(overlay) = self.tiny_state.settings.as_ref() else {
            return false;
        };
        match overlay.page {
            Page::Overview => self.tiny_overview_dirty(cx),
            Page::Roles => self.tiny_roles_dirty(cx),
            Page::Channels => self.tiny_channels_dirty(cx),
            Page::Privacy => self.tiny_privacy_dirty(),
            _ => false,
        }
    }

    /// What Save says: Privacy's is the setup form's, which may be "Switch anyway".
    fn tiny_settings_save_button(&self, page: Page) -> (SharedString, ButtonKind) {
        match self.tiny_state.setup.data.as_ref() {
            Some(setup) if page == Page::Privacy => self.tiny_setup_apply_button(setup),
            _ => ("Save changes".into(), ButtonKind::Primary),
        }
    }

    pub(in crate::gui) fn tiny_settings_save(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.tiny_state.settings.as_ref().map(|overlay| overlay.page) else {
            return;
        };
        let early = self.tiny_state.kept;
        if let Some(overlay) = self.tiny_state.settings.as_mut() {
            overlay.error = early.then(|| "Still reading this server. Try again in a moment.".to_owned());
        }
        if early {
            cx.notify();
            return;
        }
        match page {
            Page::Overview => self.tiny_overview_save(cx),
            Page::Roles => self.tiny_roles_save(cx),
            Page::Channels => self.tiny_channels_save(cx),
            Page::Privacy => self.tiny_privacy_save(cx),
            _ => {}
        }
    }

    pub(in crate::gui) fn tiny_settings_reset(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.tiny_state.settings.as_ref().map(|overlay| overlay.page) else {
            return;
        };
        if let Some(overlay) = self.tiny_state.settings.as_mut() {
            overlay.error = None;
        }
        match page {
            Page::Overview => self.tiny_overview_reset(cx),
            Page::Roles => self.tiny_roles_reset(cx),
            Page::Channels => self.tiny_channels_reset(cx),
            Page::Privacy => self.tiny_privacy_reset(),
            _ => {}
        }
        cx.notify();
    }

    /// The first read of a server: the fields start from what it holds.
    pub(in crate::gui::tiny) fn tiny_settings_loaded(&mut self, cx: &mut Context<Self>) {
        if self.tiny_state.settings.is_some() {
            self.tiny_settings_reset_all(cx);
        }
    }

    /// Every read of the server: what each page picked is checked against it (a role or a
    /// channel gone is let go of, one just made is picked).
    pub(in crate::gui::tiny) fn tiny_settings_refreshed(&mut self, cx: &mut Context<Self>) {
        if self.tiny_state.settings.is_none() {
            return;
        }
        self.tiny_roles_refreshed(cx);
        self.tiny_channels_refreshed(cx);
        self.tiny_members_refreshed();
        self.tiny_danger_refreshed();
    }

    /// A save went through: the draft is what the server holds now.
    pub(in crate::gui::tiny) fn tiny_settings_saved(&mut self, cx: &mut Context<Self>) {
        let Some(overlay) = self.tiny_state.settings.as_mut() else {
            return;
        };
        if overlay.saving {
            overlay.saving = false;
            overlay.saved = true;
            overlay.overview = Default::default();
            overlay.roles.hoist = None;
            overlay.roles.permissions = None;
            let channels = &mut overlay.channels;
            (channels.limit, channels.bitrate, channels.video, channels.ptt) = (None, None, None, None);
            channels.overrides.clear();
            let _ = cx;
        }
    }

    /// A save was refused in a way the page says itself, beside what can be done: the bar stops
    /// saying "Saving" and has nothing to add.
    pub(in crate::gui::tiny) fn tiny_settings_unsaved(&mut self) {
        if let Some(overlay) = self.tiny_state.settings.as_mut() {
            overlay.saving = false;
        }
    }

    pub(in crate::gui::tiny) fn tiny_settings_failed(&mut self, detail: &str) {
        if let Some(overlay) = self.tiny_state.settings.as_mut().filter(|overlay| overlay.saving) {
            overlay.saving = false;
            overlay.error = Some(detail.to_owned());
        }
    }

    pub(in crate::gui::tiny) fn tiny_settings_overlay(&self, facts: &Facts, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(overlay) = self.tiny_state.settings.as_ref() else {
            return div().into_any_element();
        };
        let wide = f32::from(window.viewport_size().width);
        let stacked_nav = wide < 680.;
        let compact = wide < 820.;
        let nav_w = if compact { 184. } else { 232. };
        let pad_x = if compact { 16. } else { 40. };
        let shown = if overlay.page.visible(facts) { overlay.page } else { Page::Overview };
        let nav_el = if stacked_nav {
            let mut pills = div()
                .id("tiny-settings-nav-strip")
                .w_full()
                .flex_none()
                .px(px(pad_x))
                .py(px(8.))
                .bg(theme::sidebar())
                .border_b_1()
                .border_color(theme::hairline())
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.));
            for page in Page::permitted(facts) {
                let on = page == shown;
                let danger = page == Page::Danger;
                pills = pills.child(
                    div()
                        .id(SharedString::from(format!("tiny-settings-nav-{}", page.label())))
                        .role(gpui::Role::Tab)
                        .aria_label(page.label())
                        .aria_selected(on)
                        .tab_index(0)
                        .focus_visible(|style| style.shadow(theme::focus_ring()))
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .when(on, |row| row.bg(theme::selected()))
                        .when(!on, |row| row.hover(|style| style.bg(theme::hover())))
                        .on_click(cx.listener(move |this, _, _, cx| this.tiny_settings_page(page, cx)))
                        .child(glyph(page.icon(), 14., if danger { theme::danger() } else if on { theme::text() } else { theme::text_soft() }))
                        .child(div().type_small().text_color(if danger { theme::danger() } else if on { theme::text() } else { theme::text_soft() }).child(page.label())),
                );
            }
            pills.into_any_element()
        } else {
            let mut nav_items = div()
                .id("tiny-settings-nav-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(12.))
                .pb(px(16.))
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .px(px(8.))
                        .pb(px(12.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(crate::gui::components::Avatar::named(&facts.name, 24.).shape(crate::gui::components::Shape::Place).image_at(facts.icon()).build())
                        .child(div().min_w_0().truncate().type_ui().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(facts.name.clone())),
                );
            let mut group = "";
            for page in Page::permitted(facts) {
                if page.group() != group {
                    group = page.group();
                    nav_items = nav_items.child(div().h(px(28.)).px(px(8.)).pb(px(4.)).flex().items_end().child(crate::gui::components::section_label(group, None)));
                }
                let on = page == shown;
                let danger = page == Page::Danger;
                nav_items = nav_items.child(
                    div()
                        .id(SharedString::from(format!("tiny-settings-nav-{}", page.label())))
                        .role(gpui::Role::Tab)
                        .aria_label(page.label())
                        .aria_selected(on)
                        .tab_index(0)
                        .focus_visible(|style| style.shadow(theme::focus_ring()))
                        .h(px(32.))
                        .px(px(8.))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .when(on, |row| row.bg(theme::selected()))
                        .when(!on, |row| row.hover(|style| style.bg(theme::hover())))
                        .on_click(cx.listener(move |this, _, _, cx| this.tiny_settings_page(page, cx)))
                        .child(glyph(page.icon(), 16., if danger { theme::danger() } else if on { theme::text() } else { theme::text_soft() }))
                        .child(div().min_w_0().truncate().type_ui().text_color(if danger { theme::danger() } else if on { theme::text() } else { theme::text_soft() }).child(page.label())),
                );
            }
            div()
                .w(px(nav_w))
                .h_full()
                .flex_none()
                .bg(theme::sidebar())
                .border_r_1()
                .border_color(theme::hairline())
                .flex()
                .flex_col()
                .child(crate::gui::layout::drags_window(div().h(px(48.)).w_full().flex_none()))
                .child(nav_items)
                .into_any_element()
        };
        let body = self.tiny_settings_body(shown, facts, window, cx);
        let dirty = self.tiny_settings_dirty(cx);
        let close = div()
            .id("tiny-settings-close")
            .role(gpui::Role::Button)
            .aria_label("Close server settings")
            .tab_index(0)
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .h(px(32.))
            .px(px(10.))
            .rounded(px(theme::R_CONTROL))
            .border_1()
            .border_color(theme::border())
            .hover(|style| style.bg(theme::hover()))
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| this.tiny_close_settings(cx)))
            .child(glyph("icons/x.svg", 14., theme::text_soft()))
            .child(div().type_micro().text_color(theme::text_faint()).child("ESC"));
        let header = crate::gui::layout::drags_window(div())
            .h(px(48.))
            .w_full()
            .flex_none()
            .overflow_hidden()
            .pl(px(pad_x))
            .pr(px(chrome::corner_pad(window, if compact { 16. } else { 24. })))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .border_b_1()
            .border_color(theme::hairline())
            .child(div().min_w_0().truncate().type_title().text_color(theme::text()).child(shown.label()))
            .child(close);
        let mut header_opt = Some(header);
        let content = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .relative()
            .flex()
            .flex_col()
            .bg(theme::canvas())
            .children((!stacked_nav).then(|| header_opt.take()).flatten())
            .child(
                div().flex_1().min_h_0().child(crate::gui::components::scroll_frame(
                    "tiny-settings-scroll-frame",
                    overlay.scroll.clone(),
                    div()
                        .id("tiny-settings-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&overlay.scroll)
                        .child(div().w_full().max_w(px(740.)).px(px(pad_x)).pt(px(24.)).pb(px(120.)).child(body)),
                )),
            )
            .when(dirty || overlay.error.is_some(), |content| {
                content.child(div().absolute().bottom(px(20.)).left(px(pad_x)).right(px(pad_x)).flex().child(unsaved_bar(overlay.saving, overlay.error.clone(), self.tiny_settings_save_button(overlay.page), cx)))
            });
        div()
            .id("tiny-settings")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(theme::canvas())
            .occlude()
            // A slider's thumb follows the pointer anywhere over Server Settings while it is held.
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(gpui::MouseButton::Left) {
                    this.tiny_channels_slide(f32::from(event.position.x), cx);
                } else {
                    this.tiny_channels_slide_end();
                }
            }))
            .on_mouse_up(gpui::MouseButton::Left, cx.listener(|this, _, _, _| this.tiny_channels_slide_end()))
            .flex()
            .when(stacked_nav, |root| root.flex_col())
            .font_family(theme::FONT)
            .text_color(theme::text())
            .children(header_opt)
            .child(nav_el)
            .child(content)
            .into_any_element()
    }

    /// One page's body, as the desktop overlay and the phone's pushed page both show it.
    fn tiny_settings_body(&self, shown: Page, facts: &Facts, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if shown.unavailable(facts.community) {
            let account = facts.account.clone();
            let retry = if self.tiny_state.reads.active {
                button_disabled("Refreshing…").into_any_element()
            } else {
                button("tiny-settings-refresh", ButtonKind::Secondary, "Retry")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_state.retry_count = 0;
                        this.fetch(account.clone(), None, cx);
                        cx.notify();
                    }))
                    .into_any_element()
            };
            return div().flex().flex_col().items_start().gap(px(12.))
                .child(page_head(shown.label(), "This list couldn't be refreshed."))
                .child(retry)
                .into_any_element();
        }
        match shown {
            Page::Overview => overview::overview(self, facts, window, cx),
            Page::Roles => roles::roles(self, facts, window, cx),
            Page::Members => members::members(self, facts, window, cx),
            Page::Bots => bots::bots(self, facts, window, cx),
            Page::Emoji => emoji::emoji(self, facts, window, cx),
            Page::Invites => invites::invites(self, facts, window, cx),
            Page::Bans => bans::bans(self, facts, window, cx),
            Page::Channels => channels::channels(self, facts, window, cx),
            Page::Voice => voice::voice(self, facts, window, cx),
            Page::Audit => audit::audit(self, facts, window, cx),
            Page::Reports => reports::reports(self, facts, window, cx),
            Page::Privacy => privacy::privacy(self, facts, window, cx),
            Page::SignIn => signin::signin(self, facts, window, cx),
            Page::Encryption => encryption::encryption(self, facts, window, cx),
            Page::Danger => danger::danger(self, facts, window, cx),
        }
    }

    /// A phone pushes a settings page over the same permitted destinations as the desktop.
    fn tiny_settings_phone_list(&self, facts: &Facts, cx: &mut Context<Self>) -> AnyElement {
        use crate::gui::phone::tokens;
        let mut list = div().flex().flex_col().w_full().gap(px(4.));
        let mut group = "";
        for page in Page::permitted(facts) {
            if page.group() != group {
                group = page.group();
                list = list.child(crate::gui::components::section_label(group, None).py(px(6.)));
            }
            let color = if page == Page::Danger { theme::danger() } else { theme::text() };
            list = list.child(
                div()
                    .id(SharedString::from(format!("tiny-settings-nav-{}", page.label())))
                    .role(gpui::Role::Button)
                    .aria_label(page.label())
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring()))
                    .min_h(px(tokens::TOUCH))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(theme::R_CONTROL))
                    .bg(theme::raised())
                    .flex().items_center().gap(px(12.))
                    .cursor_pointer()
                    .active(|row| row.bg(theme::pressed()))
                    .on_click(cx.listener(move |this, _, _, cx| this.tiny_settings_page(page, cx)))
                    .child(glyph(page.icon(), 18., color))
                    .child(div().flex_1().min_w_0().whitespace_normal().type_ui().text_color(color).child(page.label()))
                    .child(glyph("icons/chevron-right.svg", 16., theme::text_soft())),
            );
        }
        list.into_any_element()
    }

    pub(in crate::gui) fn tiny_settings_phone_page(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::gui::phone::tokens::{self, PhoneType};
        let overlay = self.tiny_state.settings.as_ref()?;
        let facts = self.tiny_page_facts()?;
        let shown = if overlay.page.visible(&facts) { overlay.page } else { Page::Overview };
        let list = overlay.phone_list;
        let body = if list { self.tiny_settings_phone_list(&facts, cx) } else { self.tiny_settings_body(shown, &facts, window, cx) };
        let dirty = !list && self.tiny_settings_dirty(cx);
        let strip = div()
            .flex_none()
            .h(px(tokens::NAV))
            .pl(px(4.))
            .pr(px(tokens::GUTTER))
            .flex()
            .items_center()
            .gap(px(4.))
            .border_b_1()
            .border_color(theme::hairline())
            .child(
                crate::gui::components::icon_button("phone-tiny-settings-back", "icons/chevron-left.svg", false)
                    .aria_label(if list { "Close server settings" } else { "Back to server settings" })
                    .size(px(tokens::TOUCH))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| this.tiny_close_settings(cx))),
            )
            .child(div().flex_1().min_w_0().truncate().phone_title().child(if list { "Server settings" } else { shown.label() }));
        let page = div()
            .id("phone-tiny-settings")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::canvas())
            .text_color(theme::text())
            .child(div().flex_none().w_full().h(px(tokens::safe_top())))
            .child(strip)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("phone-tiny-settings-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&overlay.scroll)
                            .child(div().w_full().px(px(tokens::GUTTER)).pt(px(16.)).pb(px(96. + tokens::safe_bottom())).child(body)),
                    ),
            )
            .when(!list && (dirty || overlay.error.is_some()), |page| {
                page.child(
                    div()
                        .absolute()
                        .bottom(px(12. + tokens::safe_bottom()))
                        .left(px(tokens::GUTTER))
                        .right(px(tokens::GUTTER))
                        .flex()
                        .child(unsaved_bar(overlay.saving, overlay.error.clone(), self.tiny_settings_save_button(overlay.page), cx)),
                )
            })
            // The back swipe from the left edge, as every pushed page has.
            .child(self.phone_edge(cx));
        Some(page.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::Page;
    #[test]
    fn phone_settings_back_preserves_changes_then_returns_to_the_page_list() {
        use super::PhoneBack::*;
        assert_eq!(super::phone_back(false, true, false), Stay);
        assert_eq!(super::phone_back(false, false, true), Stay);
        assert_eq!(super::phone_back(false, false, false), List);
        assert_eq!(super::phone_back(true, false, false), Close);
    }
    use crate::gui::tiny::{model, Page as Facts};
    use protocol::{AccountKey, Network, TinyAccess, TinyCommunity, TINY_ALL, TINY_KICK_MEMBERS, TINY_VIEW_AUDIT_LOG};

    fn shown(community: &TinyCommunity) -> Vec<&'static str> {
        let account = AccountKey { network: Network::Tiny, account: "me".into() };
        let facts = Facts { community, account: &account, may: model::may(community), live: true, me: "me", mine: None, audio: false, name: String::new(), space_icon: None };
        Page::permitted(&facts).map(Page::label).collect()
    }

    #[test]
    fn unavailable_lists_are_distinct_from_empty_lists_and_independent_audit_queries() {
        let mut community = model::blank_community();
        assert!(!Page::Invites.unavailable(&community));
        assert!(!Page::Audit.unavailable(&community));
        community.unavailable.push("invites".into());
        assert!(Page::Invites.unavailable(&community));
        assert!(!Page::Audit.unavailable(&community));
        community.unavailable.push("audit".into());
        assert!(Page::Audit.unavailable(&community));
        community.capabilities.features.push(protocol::TINY_FEATURE_AUDIT_QUERY.into());
        assert!(!Page::Audit.unavailable(&community));
        community.unavailable.clear();
        assert!(!Page::Invites.unavailable(&community));
    }

    #[test]
    fn a_page_is_listed_only_where_the_account_may_use_it_and_the_server_has_it() {
        let legacy = |role: &str| -> TinyCommunity { serde_json::from_value(serde_json::json!({"role": role, "members": [], "invites": [], "audit": [], "me": "me"})).unwrap() };
        assert_eq!(shown(&legacy("member")), ["Overview", "Sign-in & account"]);
        let admin = shown(&legacy("admin"));
        assert!(admin.contains(&"Members") && admin.contains(&"Invites") && admin.contains(&"Audit log"), "{admin:?}");
        assert!(!admin.contains(&"Roles") && !admin.contains(&"Bans") && !admin.contains(&"Danger zone"), "an older server has no roles or bans: {admin:?}");
        let mut modern = legacy("member");
        modern.capabilities.features = ["server", "roles", "categories", "bans", "timeouts", "invite_options", "audit_query", "voice_moderation", "e2ee_text"].map(String::from).to_vec();
        modern.access = Some(TinyAccess { permissions: TINY_KICK_MEMBERS | TINY_VIEW_AUDIT_LOG, ..TinyAccess::default() });
        assert_eq!(shown(&modern), ["Overview", "Members", "Audit log", "Sign-in & account", "Encryption"], "a moderator sees what they moderate, and everyone sees Sign-in & account and Encryption where the server has it");
        // Privacy is also for everyone on a server that has setup.
        modern.capabilities.features.push("first_run_setup".to_owned());
        assert_eq!(shown(&modern), ["Overview", "Members", "Audit log", "Privacy", "Sign-in & account", "Encryption"]);
        modern.access = Some(TinyAccess { permissions: TINY_ALL, rank: 3, ..TinyAccess::default() });
        assert!(shown(&modern).contains(&"Roles") && shown(&modern).contains(&"Bans"));
        assert!(!shown(&modern).contains(&"Reports"), "reports needs the abuse_reports server feature");
        modern.capabilities.features.push("abuse_reports".to_owned());
        modern.capabilities.features.push("custom_emoji".to_owned());
        assert!(shown(&modern).contains(&"Reports"), "a moderator with manage_reports sees Reports");
        assert!(!shown(&modern).contains(&"Danger zone"), "only owners see the danger zone");
        modern.access = Some(TinyAccess { owner: true, ..TinyAccess::default() });
        assert_eq!(shown(&modern).len(), Page::ALL.len());
        modern.capabilities.features.retain(|feature| feature != "first_run_setup");
        assert!(!shown(&modern).contains(&"Privacy"), "an older server has nothing to show");
    }

    #[test]
    fn every_page_has_a_label_an_icon_and_a_group_and_each_group_is_together() {
        let mut seen: Vec<&str> = Vec::new();
        for page in Page::ALL {
            assert!(!page.label().is_empty());
            assert!(page.icon().starts_with("icons/"));
            if seen.last() != Some(&page.group()) {
                assert!(!seen.contains(&page.group()), "{} is apart from its group", page.label());
                seen.push(page.group());
            }
        }
    }
}
