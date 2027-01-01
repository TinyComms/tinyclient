//! What the shell knows, and how it stays current. It reads what is on screen once, then holds
//! one `Wait` open; each change chatd reports names the one thing to read again. Every socket
//! call runs off the main thread.

use super::app::{self, service::Service};
use super::autostart;
use super::input::{InputEvent, InputKey, TextInput};
use super::layout::{self, Slots};
use super::sidebar::{self, pages::PAGE, Mode};
use super::{call, composer, conversation, people};
use crate::client::{ask, ask_async};
use gpui::{App, AppContext as _, Context, Entity, FocusHandle, Focusable, Subscription, Task, Window};
use protocol::{
    AccountKey, AccountStatus, AppCommand, Call, Change, CommandKind, Conversation, ErrorCode, Group, Key, Link,
    MediaFile, Network, NetworkStatus, Occupants, Page, Relation, Request, Response, Space,
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// A tree page, as large as chatd gives.
const TREE_PAGE: u32 = 500;
/// The most rows of one Space the shell holds.
// CONTRACT: `Tree` pages by conversation, in position order across Groups, and says nothing of
// how many rows each Group holds. A list with headers and collapsed Groups cannot be laid out
// from a window of that, so one Space is read whole, up to this many rows.
const TREE_LIMIT: u32 = 4000;
/// Paths of files that landed after their row was read, kept until this many.
const MEDIA_KEPT: usize = 2000;
/// A link that has been down this long says so: the first seconds of any connect say nothing.
pub const TROUBLE_SHOWN: Duration = Duration::from_secs(5);
/// A burst of conversation changes is read once. The home already waits this long.
const LIST_QUIET: Duration = Duration::from_millis(150);

/// Gives a field of the main window the keys.
pub(super) fn focus_field(field: &Entity<TextInput>, cx: &mut App) {
    let focus = field.focus_handle(cx);
    in_main_window(cx, move |window, cx| window.focus(&focus, cx));
}

/// Return in any of `fields` is `submit` and Escape is `close`.
fn field_keys<V: 'static>(fields: &[&Entity<TextInput>], submit: fn(&mut V, &mut Context<V>), close: fn(&mut V, &mut Context<V>), cx: &mut Context<V>) {
    for field in fields {
        cx.subscribe(*field, move |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Submit) {
                submit(this, cx);
            }
        })
        .detach();
        cx.subscribe(*field, move |this, _, key: &InputKey, cx| {
            if *key == InputKey::Escape {
                close(this, cx);
            }
        })
        .detach();
    }
}

/// Runs `act` in the main window once what is happening now is done with it: the window that a
/// click or a key was sent to cannot be reached again until then.
fn in_main_window(cx: &mut App, act: impl FnOnce(&mut Window, &mut App) + 'static) {
    cx.defer(move |cx| {
        let main = cx.default_global::<super::MainWindowHost>().window.map(gpui::AnyWindowHandle::from);
        if let Some(window) = main.or_else(|| cx.active_window()) {
            let _ = window.update(cx, |_, window, cx| act(window, cx));
        }
    });
}

/// What a sign-in that did not finish says under its row (`08-first-run-settings.md`, section
/// 2). `None` when the user closed the window: the screen is exactly as before.
// CONTRACT: `ErrorCode::SignIn` covers both "the user closed the window" and every other
// failure, so the two are told apart by chatd's words.
pub fn sign_in_words(network: Network, code: ErrorCode, detail: &str) -> Option<String> {
    let name = match network {
        Network::Teams => "Microsoft Teams",
        other => other.label(),
    };
    match code {
        ErrorCode::SignIn if detail.contains("was closed") => None,
        ErrorCode::SignIn if detail.contains("stopped before") => {
            Some("The sign-in window closed unexpectedly. Try again.".to_owned())
        }
        ErrorCode::SignInUnreachable => Some(format!("Couldn't reach {name}. Check your connection and try again.")),
        ErrorCode::SignInBlocked => Some(format!(
            "Your organization doesn't allow this app. {name} stays in the {name} app for this account."
        )),
        _ => Some(crate::client::refusal_words("sign in", code, detail)),
    }
}

/// The links, accounts and call, as chatd last said.
pub struct Snapshot {
    pub networks: Vec<NetworkStatus>,
    pub accounts: Vec<AccountStatus>,
    pub call: Option<Call>,
    /// A ring waiting beside `call`. The dock shows it when the call slot is empty, and as a
    /// strip while another call is up.
    pub ring: Option<Call>,
    /// The open conversation's row, when one is open and still exists.
    pub open: Option<Conversation>,
}

impl Snapshot {
    /// What stands in before chatd's first answer: nothing signed in that we know of yet.
    pub fn waiting() -> Snapshot {
        Snapshot {
            networks: Vec::new(),
            accounts: Vec::new(),
            call: None,
            ring: None,
            open: None,
        }
    }

    pub fn link(&self, network: Network) -> Link {
        self.networks
            .iter()
            .find(|status| status.network == network)
            .map_or(Link::SignedOut, |status| status.link)
    }

    /// The link of the account a conversation belongs to.
    pub fn account_link(&self, conversation: &Key) -> Link {
        let account = conversation.account();
        let known = self.accounts.iter().find(|status| status.key == account);
        known.map_or_else(|| self.link(conversation.network), |status| status.link)
    }

    pub fn account(&self, account: &AccountKey) -> Option<&AccountStatus> {
        self.accounts.iter().find(|status| &status.key == account)
    }

    /// How many accounts of a network are signed in: more than one, and rows say which.
    pub fn accounts_of(&self, network: Network) -> usize {
        self.accounts.iter().filter(|status| status.key.network == network).count()
    }

    /// The number on a rail button: what needs me on one network, or on all of them.
    pub fn attention(&self, network: Option<Network>) -> u32 {
        self.of(network).map(|account| account.attention).sum()
    }

    /// Something unmuted is unread that has no number.
    pub fn unread(&self, network: Option<Network>) -> bool {
        self.of(network).any(|account| account.unread)
    }

    fn of(&self, network: Option<Network>) -> impl Iterator<Item = &AccountStatus> {
        self.accounts
            .iter()
            .filter(move |account| network.is_none_or(|network| account.key.network == network))
    }

    /// The networks with a session, in the rail's order.
    pub fn signed_in(&self) -> Vec<Network> {
        layout::NETWORK_ORDER
            .into_iter()
            .filter(|network| self.link(*network) != Link::SignedOut)
            .collect()
    }
}

/// One Space's tree, read whole (see `TREE_LIMIT`).
#[derive(Default)]
pub struct SpaceTree {
    pub groups: Vec<Group>,
    pub conversations: Vec<Rc<Conversation>>,
    /// False until the first answer: the rows are placeholders.
    pub loaded: bool,
    /// The current Tiny visit already requested live space data. Background
    /// reads of the local directory must not open a remote space.
    pub(super) opened: bool,
    epoch: u64,
}

/// An answer of the wrong kind: read as a chatd of another version, never shown as a value.
fn unexpected(_: Response) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, crate::client::OTHER_ANSWER)
}

/// What a batch of changes asks to be read again.
#[derive(Default, Debug, PartialEq)]
struct Dirty {
    status: bool,
    spaces: bool,
    inbox: bool,
    trees: HashSet<Key>,
    events: HashSet<Key>,
    rows: Vec<Key>,
}

impl Dirty {
    /// One change names one thing to read. What is ephemeral, or another view's, names nothing.
    fn note(&mut self, change: &Change) {
        match change {
            Change::Status => self.status = true,
            Change::Conversation { conversation } => {
                self.inbox = true;
                // Space badges are not named here. A conversation the lists do not
                // hold yet still asks for them; one they hold is checked after it is read.
                if !self.rows.contains(conversation) {
                    self.rows.push(conversation.clone());
                }
            }
            Change::Spaces { .. } => self.spaces = true,
            Change::Tree { space } => {
                self.trees.insert(space.clone());
            }
            Change::Events { space } => {
                self.events.insert(space.clone());
            }
            Change::Messages { .. }
            | Change::People { .. }
            | Change::Media { .. }
            | Change::MediaProgress { .. }
            | Change::Typing { .. }
            | Change::Ephemeral { .. }
            | Change::Presence { .. }
            | Change::Members { .. }
            | Change::Pins { .. }
            | Change::Occupants { .. }
            | Change::Searched { .. }
            | Change::Transfer(_)
            | Change::SignIn { .. }
            | Change::Call { .. }
            | Change::CallRating { .. }
            | Change::Upload { .. }
            | Change::Playback { .. }
            | Change::Recording { .. }
            | Change::Settings
            | Change::Meter { .. }
            | Change::Open { .. }
            | Change::Tiny { .. }
            | Change::InteractionModal { .. }
            | Change::InteractionFailed { .. }
            | Change::Stories { .. }
            | Change::LiveLocations { .. }
            | Change::History { .. } => {}
            Change::Folders { .. } => self.spaces = true,
        }
    }
}

pub struct Shell {
    pub(super) snapshot: Option<Snapshot>,
    /// What chatd said about the last send or call that failed.
    pub(super) refused: Option<String>,
    /// The network whose sign-in window is open.
    pub(super) signing_in: Option<Network>,
    /// What chatd said about the last sign-in that did not finish.
    pub(super) sign_in_failed: Option<(Network, String)>,
    /// What chatd said when an account of a network was signed out: the network could not be
    /// told to end the session (08 §6). One line a network, kept until dismissed.
    pub(super) sign_out_said: Vec<(Network, String)>,
    pub(super) open: Option<Key>,
    /// The window is the one the user is working in. Only then is what is open read.
    pub(super) active: bool,

    /// Every Space of every network, in the networks' order. Small by nature.
    pub(super) spaces: Vec<Space>,
    /// The trees on show: the Space the sidebar is in, or those open in a network home.
    pub(super) trees: HashMap<Key, SpaceTree>,
    /// Files that landed after the row naming them was read.
    media: HashMap<(AccountKey, String), PathBuf>,
    media_asked: HashSet<(AccountKey, String)>,
    /// Discord message-menu commands already fetched, by conversation. Empty until the first menu.
    pub(in crate::gui) message_commands: HashMap<Key, Vec<AppCommand>>,
    /// Discord person-menu commands already fetched, by the open conversation.
    pub(in crate::gui) user_commands: HashMap<Key, Vec<AppCommand>>,
    message_commands_asked: HashSet<Key>,
    user_commands_asked: HashSet<Key>,
    /// When each account's link was first seen down, for the banner's threshold.
    pub(super) trouble: HashMap<AccountKey, Instant>,
    /// The window's top left corner in screen points, as last drawn: where sign-in opens.
    pub(super) window_at: Cell<Option<(i32, i32)>>,

    /// Keys go to the shell when nothing inside has focus.
    pub(super) focus: FocusHandle,
    /// What the other slices draw into this slice's frames.
    pub(super) slots: Slots,
    pub(super) layout_state: layout::State,
    pub(super) sidebar_state: sidebar::State,
    /// The phone form: which tab, each tab's stack, the list's scope (`gui/phone`).
    pub(super) phone_state: super::phone::State,
    // Each view's own state lives in its own file. They are only held here.
    #[allow(dead_code)]
    pub(super) conversation_state: conversation::State,
    #[allow(dead_code)]
    pub(super) people_state: people::State,
    #[allow(dead_code)]
    pub(super) composer_state: composer::State,
    #[allow(dead_code)]
    pub(super) call_state: call::State,
    pub(super) story_state: super::stories::State,
    pub(super) live_location_state: super::live_location::State,
    pub(super) meeting_form: Option<super::meetings::Form>,
    /// The voice message or audio file playing, across conversations.
    pub(super) playing_state: super::playing::State,
    /// The Tiny server on show.
    pub(super) tiny_state: super::tiny::State,
    /// Per-network / space Home timeline filter state.
    pub(super) network_home_state: super::network_home::State,
    pub(super) catch_up_state: super::catch_up::State,
    /// Discord server settings overlay, when open.
    pub(super) discord_settings: super::discord_settings::State,
    /// Discord admin modals (permissions, audit log, AutoMod & safety).
    pub(super) discord_admin_state: super::discord_admin::State,
    /// Discord server management modal (webhooks, integrations, emoji & stickers).
    pub(super) discord_admin: super::discord_manage::State,

    /// chatd as the shell sees it: starting, live, reconnecting, given up; the keychain.
    pub(super) service: Service,
    /// This window was opened after a crash, at this unix second: the toast says so.
    pub(super) crashed: Option<u64>,
    /// The last launch's open conversation and sidebar mode, until the first answer applies them.
    pub(super) restore: Option<(Option<(Key, String)>, Mode)>,
    /// The window's frame as last drawn, for the prefs.
    pub(super) frame: Cell<Option<(f32, f32, f32, f32)>>,
    /// The prefs as last written, so a frame that changed nothing writes nothing.
    pub(super) saved_prefs: RefCell<String>,
    /// The save waiting for the window to settle. Each change replaces it, which cancels the
    /// last: a drag waits on one timer, not one per frame.
    pub(super) settling: Option<Task<()>>,
    /// What the menu bar was last set for.
    pub(super) menus_set: RefCell<String>,
    /// Lines of `shell.prefs` this build does not know, written back as they were.
    pub(super) prefs_kept: Vec<String>,
    /// The passphrase field on the Linux lock screen.
    #[cfg(target_os = "linux")]
    pub(super) lock_phrase: Option<gpui::Entity<super::input::TextInput>>,
    /// Focus held by the lock cover so keys never reach the composer or sidebar behind it.
    pub(super) lock_focus: FocusHandle,
    /// A window state forced by `--state`, for looking at it.
    #[cfg(feature = "gui-shot")]
    pub(super) forced_state: Option<app::service::Shown>,
    /// `--components`: the component sheet over the whole window.
    #[cfg(feature = "gui-shot")]
    pub(super) sheet: bool,
    _subscriptions: [Subscription; 2],
}

impl Shell {
    pub fn new(prefs: app::prefs::Prefs, window: &mut Window, cx: &mut Context<Self>) -> Shell {
        Self::watch(cx);
        Self::watch_updates(cx);
        Self::wake_at_thresholds(cx);
        Self::repair_sign_in_entry(cx);
        #[cfg(debug_assertions)]
        Self::debug_launch_watch(cx);
        let subscriptions = [
            cx.observe_window_activation(window, |this, window, cx| {
                this.active = window.is_window_active();
                super::lock::note_active(this.active);
                this.focus_changed(this.active, cx);
                this.call_auto_popout_on_blur(this.active, cx);
                cx.notify();
            }),
            // A move draws nothing, so render never sees it: the frame is noted here.
            cx.observe_window_bounds(window, |this, window, cx| this.note_place(window, cx)),
        ];
        let mut shell = Shell {
            snapshot: None,
            refused: None,
            signing_in: None,
            sign_in_failed: None,
            sign_out_said: Vec::new(),
            open: None,
            active: window.is_window_active(),
            spaces: Vec::new(),
            trees: HashMap::new(),
            media: HashMap::new(),
            media_asked: HashSet::new(),
            message_commands: HashMap::new(),
            user_commands: HashMap::new(),
            message_commands_asked: HashSet::new(),
            user_commands_asked: HashSet::new(),
            trouble: HashMap::new(),
            window_at: Cell::new(None),
            focus: cx.focus_handle(),
            lock_focus: cx.focus_handle(),
            // The other slices' views, placed in this slice's frames.
            slots: Slots {
                people: Some(people::draw_people),
                own_menu: Some(people::draw_own_menu),
                presence: Some(people::presence_slot),
                typing: Some(people::typing_slot),
                call_dock: Some(call::dock),
                search: Some(Self::open_message_search),
            },
            layout_state: layout::State::new(
                cx.focus_handle().tab_index(0).tab_stop(true),
                [Network::Slack, Network::Mattermost, Network::Discord]
                    .into_iter()
                    .map(|network| (network, cx.focus_handle().tab_index(0).tab_stop(true)))
                    .collect(),
            ),
            sidebar_state: sidebar::State::new(cx),
            phone_state: super::phone::State::default(),
            conversation_state: conversation::State::default(),
            people_state: people::State::default(),
            composer_state: composer::State::default(),
            call_state: call::State::default(),
            story_state: super::stories::State::default(),
            live_location_state: super::live_location::State::default(),
            meeting_form: None,
            playing_state: super::playing::State::default(),
            tiny_state: super::tiny::State::new(cx),
            network_home_state: super::network_home::State::default(),
            catch_up_state: super::catch_up::State::default(),
            discord_settings: super::discord_settings::State::default(),
            discord_admin_state: super::discord_admin::State::default(),
            discord_admin: super::discord_manage::State::default(),
            service: Service::new(!cfg!(feature = "gui-shot") || std::env::args().any(|arg| arg == "--start-chatd")),
            crashed: app::crash::relaunched_after(),
            restore: Some((prefs.open.clone(), prefs.mode.clone())),
            frame: Cell::new(prefs.frame),
            saved_prefs: RefCell::new(String::new()),
            settling: None,
            menus_set: RefCell::new(String::new()),
            prefs_kept: prefs.kept.clone(),
            #[cfg(target_os = "linux")]
            lock_phrase: None,
            #[cfg(feature = "gui-shot")]
            forced_state: None,
            #[cfg(feature = "gui-shot")]
            sheet: false,
            _subscriptions: subscriptions,
        };
        shell.layout_state.sidebar_width = prefs.sidebar;
        shell.layout_state.sidebar_hidden = prefs.sidebar_hidden;
        shell.layout_state.overview_hidden = prefs.overview_hidden;
        shell.layout_state.right_width = prefs.right;
        shell.layout_state.details_channels = prefs.details_channels;
        shell.layout_state.details_directs = prefs.details_directs;
        shell.sidebar_state.pins = prefs.pins;
        shell.sidebar_state.remember_telegram_folder(prefs.telegram_folder.clone());
        // Opening a Tiny server always opens its right drawer by default.
        shell.tiny_state.set_members_open(true);
        if let Some(frame) = prefs.call_popout_share_frame {
            shell.call_state.popout_frames.insert(protocol::PictureKind::Share, frame);
        }
        if let Some(frame) = prefs.call_popout_camera_frame {
            shell.call_state.popout_frames.insert(protocol::PictureKind::Camera, frame);
        }
        shell.call_state.picture_height = prefs.call_picture_height;
        app::prefs::set_me(prefs.me.clone());
        // Before the first snapshot, so a conversation window is not forgotten on the first write.
        shell.conversation_state.windows.set_pending(prefs.conversation_windows);
        shell.saved_prefs.replace(app::prefs::write(&shell.current_prefs()));
        if crate::update::announce().is_some() {
            shell.layout_state.update_alert = true;
        }
        super::lock::note_active(shell.active);
        shell
    }

    /// Fetches Discord's message or person commands for one conversation, once.
    /// The menu that is already open redraws when the list arrives.
    pub(in crate::gui) fn ask_app_commands(&mut self, conversation: Key, kind: CommandKind, cx: &mut Context<Self>) {
        if conversation.network != Network::Discord || !matches!(kind, CommandKind::User | CommandKind::Message) {
            return;
        }
        if super::people::only_draws() {
            return;
        }
        let fresh = match kind {
            CommandKind::User => self.user_commands_asked.insert(conversation.clone()),
            CommandKind::Message => self.message_commands_asked.insert(conversation.clone()),
            CommandKind::ChatInput => return,
        };
        if !fresh {
            return;
        }
        let request = Request::Commands { conversation: conversation.clone(), query: String::new(), kind: Some(kind) };
        cx.spawn(async move |this, cx| {
            let answer = ask_async(request).await;
            let Ok(Response::Commands { commands }) = answer else {
                // A refusal or a dropped answer must not stick, or the next Apps open never asks again.
                let _ = this.update(cx, |this, _| match kind {
                    CommandKind::User => {
                        this.user_commands_asked.remove(&conversation);
                    }
                    CommandKind::Message => {
                        this.message_commands_asked.remove(&conversation);
                    }
                    CommandKind::ChatInput => {}
                });
                return;
            };
            let _ = this.update(cx, |this, cx| {
                match kind {
                    CommandKind::User => {
                        this.user_commands.insert(conversation, commands);
                    }
                    CommandKind::Message => {
                        this.message_commands.insert(conversation, commands);
                    }
                    CommandKind::ChatInput => {}
                }
                this.conversation_state.wake_panes(cx);
                this.people_state.wake_floating(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The open Discord conversation, when `person` is on that account. User commands run there.
    pub(in crate::gui) fn ask_person_apps(&mut self, person: &Key, cx: &mut Context<Self>) {
        let Some(open) = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()) else {
            return;
        };
        if open.key.network == Network::Discord && open.key.account() == person.account() {
            self.ask_app_commands(open.key.clone(), CommandKind::User, cx);
        }
    }

    /// Runs one context-menu command against a message or a person. A refusal is a toast.
    pub(in crate::gui) fn run_app_command(&mut self, conversation: Key, command: AppCommand, target: String, cx: &mut Context<Self>) {
        let request = Request::RunCommand {
            conversation,
            command_id: command.id,
            application_id: command.application_id,
            version: command.version,
            kind: command.kind,
            name: command.name,
            arguments: Vec::new(),
            target_id: Some(target),
            files: Vec::new(),
        };
        cx.spawn(async move |this, cx| {
            let answer = ask_async(request).await;
            let detail = match answer {
                Ok(Response::Error { detail, .. }) => Some(detail),
                Err(_) => Some("Couldn't run that command.".to_owned()),
                _ => None,
            };
            if let Some(detail) = detail {
                let _ = this.update(cx, |this, cx| {
                    this.toast(Some(("icons/circle-alert.svg", super::theme::danger())), detail, cx);
                });
            }
        })
        .detach();
    }

    /// Open at login (G1): while the switch is on, the sign-in entry is rewritten with this
    /// build's path at every launch, so a copy that moved or was replaced keeps starting.
    /// Off the main thread, and a screenshot run writes nothing, as `save_prefs` does not.
    fn repair_sign_in_entry(cx: &mut Context<Self>) {
        if cfg!(feature = "gui-shot") || !app::prefs::choices().open_at_login {
            return;
        }
        cx.spawn(async move |_, cx| {
            if let Err(word) = cx.background_executor().spawn(async { autostart::apply(true) }).await {
                tracing::warn!("tinyclient: {word}");
            }
        })
        .detach();
    }

    /// Makes `fields` one form: Return in any of them is `submit`, which says itself what is
    /// missing, and Escape closes the dialog they are in.
    pub(in crate::gui) fn form_keys(&mut self, fields: &[&Entity<TextInput>], submit: fn(&mut Shell, &mut Context<Shell>), cx: &mut Context<Self>) {
        let close: fn(&mut Shell, &mut Context<Shell>) = |this, cx| {
            if !this.close_dialog(None, cx) {
                this.close_discord_admin(cx);
            }
        };
        field_keys(fields, submit, close, cx);
    }

    /// [`Shell::form_keys`] for a form that is a dialog of its own: its first field has the keys as
    /// it opens, and the window has them back when it goes.
    pub(in crate::gui) fn form(&mut self, fields: &[&Entity<TextInput>], submit: fn(&mut Shell, &mut Context<Shell>), cx: &mut Context<Self>) {
        self.form_keys(fields, submit, cx);
        let Some(first) = fields.first() else { return };
        focus_field(first, cx);
        cx.observe_release(*first, |this, _, cx| {
            let shell = this.focus.clone();
            in_main_window(cx, move |window, cx| {
                if window.focused(cx).is_none() {
                    window.focus(&shell, cx);
                }
            });
        })
        .detach();
    }

    /// Runs `work` on a dedicated worker thread (never occupying GPUI's background executor pool)
    /// and hands its answer back to the shell.
    pub(super) fn off_thread<R: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> R + Send + 'static,
        then: impl FnOnce(&mut Shell, R, &mut Context<Shell>) + 'static,
    ) {
        cx.spawn(async move |this, cx| {
            let (send, receive) = futures_channel::oneshot::channel();
            let spawned = std::thread::Builder::new().name("tinyclient-ipc".into()).spawn(move || {
                let _ = send.send(work());
            });
            if let Err(err) = spawned {
                tracing::warn!("tinyclient: failed to spawn worker thread: {err}");
                return;
            }
            let Ok(answer) = receive.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| then(this, answer, cx));
        })
        .detach();
    }

    pub(super) fn apply_status(
        &mut self,
        networks: Vec<NetworkStatus>,
        accounts: Vec<AccountStatus>,
        call: Option<Call>,
        ring: Option<Call>,
        cx: &mut Context<Self>,
    ) {
        let had = self.snapshot.is_some();
        let known: Vec<AccountKey> = self
            .snapshot
            .iter()
            .flat_map(|snapshot| snapshot.accounts.iter().map(|account| account.key.clone()))
            .collect();
        let open = self.snapshot.take().and_then(|snapshot| snapshot.open);
        let links_before: Vec<(AccountKey, Link)> = self
            .snapshot
            .iter()
            .flat_map(|s| s.accounts.iter().map(|a| (a.key.clone(), a.link)))
            .collect();
        // By account: a network counts as connected while one of its workspaces is down.
        self.trouble.retain(|key, _| {
            accounts
                .iter()
                .any(|account| &account.key == key && account.link == Link::Offline)
        });
        for account in accounts
            .iter()
            .filter(|account| account.link == Link::Offline)
        {
            if let std::collections::hash_map::Entry::Vacant(first) =
                self.trouble.entry(account.key.clone())
            {
                first.insert(Instant::now());
                // One wake at the threshold; nothing counts down before it.
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(TROUBLE_SHOWN).await;
                    let _ = this.update(cx, |_, cx| cx.notify());
                })
                .detach();
            }
        }
        let links_changed = links_before
            != accounts
                .iter()
                .map(|a| (a.key.clone(), a.link))
                .collect::<Vec<_>>();
        // Signed in again since the last answer: what that network's sign-out had to say is history.
        self.sign_out_said = sign_out_said_left(std::mem::take(&mut self.sign_out_said), &links_before, &accounts);
        let arrived = had.then(|| {
            accounts
                .iter()
                .filter(|account| {
                    account.key.network == Network::Tiny
                        && !known.iter().any(|key| key == &account.key)
                })
                .map(|account| account.key.clone())
                .last()
        });
        self.snapshot = Some(Snapshot {
            networks,
            accounts,
            call,
            ring,
            open,
        });
        if let Some(Some(account)) = arrived {
            self.prefer_tiny(account, cx);
        }
        if links_changed {
            self.composer_links_changed(cx);
        }
        // A network that signed out takes its place in the sidebar with it.
        if let Some(network) = self.sidebar_state.mode.network() {
            if self
                .snapshot
                .as_ref()
                .is_some_and(|s| s.link(network) == Link::SignedOut)
            {
                self.sidebar_state.navigation_changed();
                self.sidebar_state.mode = Mode::Inbox;
            }
        }
        // A signed-out account keeps its cache on disk and shows none of it.
        self.drop_signed_out(cx);
        let accounts = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.accounts.clone())
            .unwrap_or_default();
        self.attention_changed(&accounts, cx);
        cx.notify();
    }

    /// Drops chats, the open thread, and list rows for accounts that are signed out. While the
    /// keychain is still being read those accounts have not arrived yet, so nothing is dropped.
    fn drop_signed_out(&mut self, cx: &mut Context<Self>) {
        if self.service.keychain.reading {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let keep: HashSet<AccountKey> = snapshot
            .accounts
            .iter()
            .filter(|account| account.link != Link::SignedOut)
            .map(|account| account.key.clone())
            .collect();
        let visible = |key: &Key| keep.contains(&key.account());

        if self.open.as_ref().is_some_and(|key| !visible(key)) {
            self.open = None;
            if let Some(snapshot) = &mut self.snapshot {
                snapshot.open = None;
            }
            self.sync_popout_composers(cx);
        }

        let (inbox_changed, home_changed) = self.sidebar_state.without_signed_out(&keep);
        let trees_changed = {
            let mut changed = false;
            for tree in self.trees.values_mut() {
                let before = tree.conversations.len();
                tree.conversations.retain(|row| visible(&row.key));
                changed |= tree.conversations.len() != before;
            }
            changed
        };
        if inbox_changed {
            self.rebuild_inbox(cx);
            let pages = self.sidebar_state.inbox.stale();
            self.load_inbox(pages, cx);
        }
        if home_changed || trees_changed {
            self.rebuild_rows(cx);
        }
        if home_changed {
            self.load_home(cx);
        }
    }

    pub(super) fn load_status(&mut self, cx: &mut Context<Self>) {
        self.off_thread(
            cx,
            || ask(&Request::Status),
            |this, answer, cx| {
                if let Ok(Response::Status {
                    networks,
                    accounts,
                    call,
                    ring,
                    ..
                }) = answer
                {
                    this.apply_status(networks, accounts, call, ring, cx);
                }
            },
        );
    }

    /// Reads again everything that is on screen: at start, and when chatd no longer knows what
    /// changed.
    pub(super) fn reload_all(&mut self, cx: &mut Context<Self>) {
        let dirty = Dirty {
            status: false,
            spaces: true,
            inbox: true,
            trees: self.trees.keys().cloned().collect(),
            events: HashSet::new(),
            rows: self.open.iter().cloned().collect(),
        };
        self.reload(dirty, cx);
        self.load_directs(cx);
        self.load_stories_for_accounts(cx);
        self.load_active_live_locations(cx);
        self.tiny_e2ee_load(cx);
    }

    /// What chatd reported since the last `Wait`. Stored things are read again, each by its own
    /// scope; the call is applied in place; then every view is offered each change and takes
    /// the ones it draws.
    pub(super) fn changed(&mut self, changes: &[Change], cx: &mut Context<Self>) {
        let mut dirty = Dirty::default();
        for change in changes {
            dirty.note(change);
            if let Change::Conversation { conversation } = change {
                if !self.lists_conversation(conversation) {
                    dirty.spaces = true;
                }
            }
            match change {
                Change::Media { account, file } => self.media_landed(account, file, cx),
                Change::Call { call, ring } => {
                    if let Some(snapshot) = &mut self.snapshot {
                        snapshot.call = call.clone();
                        snapshot.ring = ring.clone();
                        cx.notify();
                    }
                    self.feed_follow(call.as_ref(), cx);
                }
                Change::Occupants {
                    conversation,
                    occupants,
                } => self.occupants_changed(conversation, occupants, cx),
                Change::Playback { playback } => self.playback_changed(playback.clone(), cx),
                Change::Settings => self.load_settings(cx),
                Change::Open { conversation } => self.open_from_notification(conversation, cx),
                Change::Meter { level } => super::settings::meter(*level, cx),
                Change::Stories { account, rings } => self.stories_changed(account, rings, cx),
                Change::LiveLocations { account, shares } => self.live_locations_changed(account, shares.clone(), cx),
                _ => {}
            }
            self.composer_changed(change, cx);
            self.conversation_changed(change, cx);
            self.people_changed(change, cx);
            self.call_changed(change, cx);
            self.tiny_changed(change, cx);
        }
        self.reload(dirty, cx);
    }

    fn reload(&mut self, dirty: Dirty, cx: &mut Context<Self>) {
        if dirty.status {
            self.load_status(cx);
        }
        if dirty.spaces {
            // A conversation burst already waits on the Inbox. Space badges wait with it.
            // A Spaces or Folders change does not, and is read now.
            if dirty.inbox {
                self.load_spaces_soon(cx);
            } else {
                self.load_spaces(cx);
            }
        }
        if dirty.inbox {
            self.inbox_arrived(&dirty.rows, cx);
            self.catch_up_changed(&dirty.rows, cx);
        }
        for space in dirty.trees {
            if self.trees.contains_key(&space) {
                self.load_tree(space, cx);
            }
        }
        for space in dirty.events {
            let viewing = matches!(&self.sidebar_state.mode, super::sidebar::Mode::Space(shown) if shown == &space)
                || self.sidebar_state.events_modal.as_ref().is_some_and(|m| m.space == space);
            if viewing {
                self.load_space_events(space, cx);
            }
        }
        let mut directs = false;
        for key in dirty.rows {
            let in_tree = self.trees.values().any(|tree| tree.conversations.iter().any(|c| c.key == key));
            directs |= !in_tree && self.sidebar_state.home.network == Some(key.network);
            if in_tree || self.open.as_ref() == Some(&key) {
                self.load_row(key, cx);
            }
        }
        if directs {
            self.load_directs(cx);
        }
    }

    /// Who is in a voice channel changed: the row carries it, so the row is changed where it is.
    /// The open conversation's row too, which the header's pill and the bar under it read.
    fn occupants_changed(&mut self, channel: &Key, occupants: &Occupants, cx: &mut Context<Self>) {
        let inside = (occupants.total > 0).then(|| occupants.clone());
        let mut changed = false;
        for tree in self.trees.values_mut() {
            if let Some(row) = tree.conversations.iter_mut().find(|c| &c.key == channel && c.occupants != inside) {
                Rc::make_mut(row).occupants = inside.clone();
                changed = true;
            }
        }
        if self.snapshot.as_mut().is_some_and(|snapshot| following(&mut snapshot.open, channel, occupants)) {
            changed = true;
            self.refresh_conversation_window(channel, cx);
        }
        if changed {
            self.rebuild_rows(cx);
        }
    }

    /// Rows of the Inbox changed. Its order is held while the user is aiming at it: then the
    /// rows change where they are, and the list is read again in its new order once let go.
    fn inbox_arrived(&mut self, rows: &[Key], cx: &mut Context<Self>) {
        match self.sidebar_state.hold.arrived(Instant::now()) {
            sidebar::hold::Arrival::Reorder => self.reorder_inbox(cx),
            sidebar::hold::Arrival::InPlace(later) => {
                let held: Vec<Key> =
                    rows.iter().filter(|key| self.sidebar_state.inbox.rows().any(|(_, row)| &row.key == *key)).cloned().collect();
                for key in held {
                    self.load_row(key, cx);
                }
                if let Some(later) = later {
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(later).await;
                        let _ = this.update(cx, |this, cx| {
                            if this.sidebar_state.hold.settle(Instant::now()) {
                                this.reorder_inbox(cx);
                            }
                        });
                    })
                    .detach();
                }
            }
        }
    }

    pub(super) fn reorder_inbox(&mut self, cx: &mut Context<Self>) {
        // One read for a burst. The epoch moves when the read starts, so a late
        // answer from before it is dropped, and a preview does not refetch 500 rows.
        if std::mem::replace(&mut self.sidebar_state.inbox_pending, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LIST_QUIET).await;
            let _ = this.update(cx, |this, cx| {
                this.sidebar_state.inbox_pending = false;
                let pages = this.sidebar_state.inbox.stale();
                this.load_inbox(pages, cx);
            });
        })
        .detach();
    }

    /// The Inbox or a tree already shows this conversation, so its Space badge is
    /// read only when unread, mentions, or mute moved.
    fn lists_conversation(&self, key: &Key) -> bool {
        self.sidebar_state.inbox.all().iter().any(|row| &row.key == key)
            || self.trees.values().any(|tree| tree.conversations.iter().any(|row| &row.key == key))
    }

    pub(in crate::gui) fn load_spaces_soon(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.sidebar_state.spaces_pending, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LIST_QUIET).await;
            let _ = this.update(cx, |this, cx| {
                this.sidebar_state.spaces_pending = false;
                this.load_spaces(cx);
            });
        })
        .detach();
    }

    /// Reads the Inbox as it is filtered now, whole: it is cut at 30 days and 500 rows, and its
    /// day groups and Apps row need all of it. `pages` is always the whole list now.
    pub(super) fn load_inbox(&mut self, pages: Vec<u32>, cx: &mut Context<Self>) {
        let _ = pages;
        let filter = self.sidebar_state.filter;
        let epoch = self.sidebar_state.inbox.epoch();
        let read = move || -> io::Result<(Vec<Conversation>, u32, protocol::InboxCounts)> {
            let mut all = Vec::new();
            loop {
                let request = Request::Inbox { network: None, filter, offset: all.len() as u32, limit: PAGE };
                match ask(&request)? {
                    Response::Conversations { conversations, total, counts } => {
                        let last = conversations.is_empty();
                        all.extend(conversations);
                        if last || all.len() as u32 >= total.min(sidebar::pages::HELD) {
                            return Ok((all, total, counts));
                        }
                    }
                    other => return Err(unexpected(other)),
                }
            }
        };
        self.off_thread(cx, read, move |this, answer, cx| {
            let Ok((rows, total, counts)) = answer else {
                if this.sidebar_state.inbox.fail(epoch) {
                    cx.notify();
                }
                return;
            };
            #[cfg(feature = "gui-shot")]
            if let (true, Some(launched)) = (this.sidebar_state.inbox.fresh, super::LAUNCHED.get()) {
                // The rows are in hand here and drawn on the next frame.
                tracing::warn!("tinyclient: first list after {} ms", launched.elapsed().as_millis());
            }
            this.inbox_read(epoch, rows, total, counts, cx);
        });
    }

    pub(super) fn load_spaces(&mut self, cx: &mut Context<Self>) {
        self.off_thread(cx, || ask(&Request::Spaces { network: None }), |this, answer, cx| {
            if let Ok(Response::Spaces { spaces }) = answer {
                this.spaces = spaces;
                this.sidebar_state.spaces_loaded = true;
                // Space icons are few and drawn in many lists: asked for once, here.
                let missing: Vec<(Key, String)> = this
                    .spaces
                    .iter()
                    .filter_map(|space| {
                        let icon = space.icon.as_ref()?;
                        this.media_missing(&space.key, icon).then(|| (space.key.clone(), icon.id.clone()))
                    })
                    .collect();
                this.want_media(missing, cx);
                this.show_mode(cx);
                this.load_requests(cx);
            }
        });
    }

    /// Reads one Space's tree whole. Asking is also what makes chatd bring it up to date.
    pub(super) fn load_tree(&mut self, space: Key, cx: &mut Context<Self>) {
        let visible = matches!(self.sidebar_state.mode, super::sidebar::Mode::Network(Network::Tiny))
            || matches!(&self.sidebar_state.mode, super::sidebar::Mode::Space(key) if key == &space);
        let tree = self.trees.entry(space.clone()).or_default();
        let peek = space.network == Network::Tiny && (!visible || tree.opened);
        tree.opened = visible;
        tree.epoch += 1;
        let epoch = tree.epoch;
        let wanted = space.clone();
        let read = move || -> io::Result<(Vec<Group>, Vec<Conversation>)> {
            let mut all = Vec::new();
            loop {
                let request = Request::Tree { space: wanted.clone(), offset: all.len() as u32, limit: TREE_PAGE, peek };
                match ask(&request)? {
                    Response::Tree { groups, conversations, total, .. } => {
                        let last = conversations.is_empty();
                        all.extend(conversations);
                        if last || all.len() as u32 >= total.min(TREE_LIMIT) {
                            return Ok((groups, all));
                        }
                    }
                    other => return Err(unexpected(other)),
                }
            }
        };
        self.off_thread(cx, read, move |this, answer, cx| {
            let Some(tree) = this.trees.get_mut(&space) else { return; };
            if tree.epoch != epoch {
                return;
            }
            let Ok((groups, conversations)) = answer else {
                tree.opened = false;
                return;
            };
            tree.groups = groups;
            tree.conversations = conversations.into_iter().map(Rc::new).collect();
            tree.loaded = true;
            this.rebuild_rows(cx);
            this.restore_conversation_windows(cx);
        });
    }

    /// The lists of the network home on show (`sidebar/home_view.rs`).
    pub(super) fn load_directs(&mut self, cx: &mut Context<Self>) {
        // A burst of changes reads the home once.
        if std::mem::replace(&mut self.sidebar_state.home_pending, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LIST_QUIET).await;
            let _ = this.update(cx, |this, cx| {
                this.sidebar_state.home_pending = false;
                this.load_home(cx);
            });
        })
        .detach();
    }

    /// One row changed: the open conversation's, or one in a list, which changes in place.
    fn load_row(&mut self, key: Key, cx: &mut Context<Self>) {
        let request = Request::Conversation { conversation: key.clone() };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            let Ok(Response::Conversation { conversation }) = answer else {
                return;
            };
            if this.open.as_ref() == Some(&key) {
                if let Some(snapshot) = &mut this.snapshot {
                    snapshot.open = Some(conversation.clone());
                }
            }
            let fresh = Rc::new(conversation);
            let before = this
                .sidebar_state
                .inbox
                .all()
                .iter()
                .chain(this.trees.values().flat_map(|tree| &tree.conversations))
                .find(|row| row.key == key)
                .map(|row| (row.unread, row.mentions, row.muted, row.space.clone()));
            let state = &mut this.sidebar_state;
            state.inbox.replace(|row| row.key == key, &fresh);
            let home = &mut state.home;
            for list in [&mut home.chats, &mut home.drilled, &mut home.in_voice, &mut home.archive] {
                for row in list.iter_mut().filter(|row| row.key == key) {
                    *row = fresh.clone();
                }
            }
            for tree in this.trees.values_mut() {
                for row in tree.conversations.iter_mut().filter(|c| c.key == key) {
                    *row = fresh.clone();
                }
            }
            this.rebuild_inbox(cx);
            this.rebuild_rows(cx);
            let after = (fresh.unread, fresh.mentions, fresh.muted, fresh.space.clone());
            let spaced = fresh.space.is_some() || before.as_ref().is_some_and(|mark| mark.3.is_some());
            if spaced && before.as_ref() != Some(&after) {
                this.load_spaces_soon(cx);
            }
            this.refresh_conversation_window(&key, cx);
        });
    }

    pub(super) fn refresh_row(&mut self, key: Key, cx: &mut Context<Self>) {
        let pages = self.sidebar_state.inbox.stale();
        self.load_inbox(pages, cx);
        self.load_directs(cx);
        self.load_row(key, cx);
    }

    /// Our own picture on an account, for our pending rows and the rail.
    pub(super) fn own_avatar(&self, account: &AccountKey) -> Option<PathBuf> {
        let status = self.snapshot.as_ref()?.accounts.iter().find(|status| &status.key == account)?;
        let key = Key::new(account, status.me.clone());
        self.media_path(&key, status.avatar.as_ref())
    }

    /// Opens a conversation in the conversation region. The sidebar does not follow.
    pub(super) fn select(&mut self, key: Key, title: &str, cx: &mut Context<Self>) {
        self.sidebar_state.navigation_changed();
        #[cfg(target_os = "android")]
        if self.sidebar_state.find(&self.trees, &key).is_some_and(|row| {
            !row.read_only && !row.archived && !row.locked
                && !matches!(row.kind, protocol::ConversationKind::Forum | protocol::ConversationKind::Voice)
        }) {
            crate::mobile_share::note_recent(&key, title);
        }
        if self.open.as_ref() == Some(&key) {
            // Asked for from a page over it: that page goes, and the conversation shows.
            self.tiny_state.drawer_asked = false;
            return;
        }
        self.remember();
        self.open_now(key, title, cx);
    }

    /// Opens without adding to history: what back and forward do.
    pub(super) fn open_now(&mut self, key: Key, title: &str, cx: &mut Context<Self>) {
        self.sidebar_state.navigation_changed();
        // A Tiny server's People, where it is the whole pane, is drawn over the conversation:
        // opening one from anywhere puts it away.
        self.tiny_state.drawer_asked = false;
        let row = self.sidebar_state.find(&self.trees, &key);
        let opened_forum = row
            .as_ref()
            .filter(|row| row.kind == protocol::ConversationKind::Forum && row.key.network == Network::Discord)
            .map(|row| row.key.clone());
        let catch_up = row.as_ref().and_then(|row| {
            if row.unread == 0 && row.mentions == 0 {
                return None;
            }
            row.peer.clone().map(|peer| (row.key.clone(), peer))
        });
        let known = row.is_some();
        if let Some(snapshot) = &mut self.snapshot {
            // Until its row is read, a conversation no list holds is its key and title.
            snapshot.open = row.or_else(|| Some(Self::bare_row(&key, title)));
        }
        if !known {
            self.load_row(key.clone(), cx);
        }
        let active_call = self.snapshot.as_ref().and_then(|snapshot| {
            self.call_shown(snapshot)
                .filter(|call| !matches!(call.state, protocol::CallState::Failed { .. }))
                .map(|call| call.conversation)
        });
        let keep_stage = super::call::stage_follows(
            self.call_state.view.is_some(),
            self.call_state.stage_dismissed_for.as_ref(),
            active_call.as_ref(),
            &key,
        );
        self.open = Some(key.clone());
        if let Some(forum) = opened_forum {
            self.conversation_state.refresh_forum(&forum, cx);
        }
        if keep_stage {
            self.call_state.view = Some(key);
        } else {
            self.call_state.view = None;
        }
        self.refused = None;
        // A floating sidebar closes on pick.
        self.layout_state.floating = false;
        self.rebuild_rows(cx);
        if let Some((conversation, peer)) = catch_up {
            self.catch_up_if_blocked(conversation, peer, cx);
        }
        self.sync_popout_composers(cx);
    }

    /// Opening a DM with someone we blocked clears the badge even when their history will not
    /// load. A screenshot never does this, so an unread row stays unread in a shot.
    fn catch_up_if_blocked(&mut self, conversation: Key, peer: String, cx: &mut Context<Self>) {
        if cfg!(feature = "gui-shot") {
            return;
        }
        let person = Key { id: peer.clone(), ..conversation.clone() };
        if let Some(found) = self.people_state.hub().person(&person) {
            if found.relation == Relation::Blocked {
                self.mark_conversation_read(conversation, cx);
            }
            return;
        }
        let request = Request::People {
            network: Some(conversation.network),
            relation: Some(Relation::Blocked),
            query: None,
            offset: 0,
            limit: protocol::PAGE_LIMIT,
        };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            let blocked = matches!(answer, Ok(Response::People { people, .. }) if people.iter().any(|person| person.key.id == peer));
            if blocked && this.open.as_ref() == Some(&conversation) {
                this.mark_conversation_read(conversation, cx);
            }
        });
    }

    /// What stands for a conversation's row before chatd has answered with it.
    fn bare_row(key: &Key, title: &str) -> Conversation {
        Conversation::new(key.clone(), protocol::ConversationKind::Channel, title)
    }

    /// ⌥⌘U: the open conversation's newest message becomes unread.
    pub(super) fn mark_open_unread(&mut self, cx: &mut Context<Self>) {
        if let Some(conversation) = self.open.clone() {
            self.mark_conversation_unread(conversation, cx);
        }
    }

    /// `shift-esc`: the open conversation is read up to its newest message.
    pub(super) fn mark_open_read(&mut self, cx: &mut Context<Self>) {
        if let Some(conversation) = self.open.clone() {
            self.mark_read(conversation, cx);
        }
    }

    /// Marks a conversation read up to its newest message, here and on the network: a row's
    /// menu, or the open conversation's Mark as Read.
    pub(super) fn mark_read(&mut self, conversation: Key, cx: &mut Context<Self>) {
        // A screenshot or a driven test never reads anything on a network.
        if cfg!(feature = "gui-shot") {
            return;
        }
        let read = move || -> io::Result<()> {
            let newest = Request::Messages { conversation: conversation.clone(), page: Page::Newest, limit: 1 };
            if let Response::Messages { messages, .. } = ask(&newest)? {
                if let Some(last) = messages.last() {
                    ask(&Request::MarkRead { conversation, message_id: last.id.clone() })?;
                }
            }
            Ok(())
        };
        self.off_thread(cx, read, |_, _, _| {});
    }

    // Media.

    /// Where a file is on disk: as its row said, or as it landed since.
    pub(super) fn media_path(&self, account: &Key, file: Option<&MediaFile>) -> Option<PathBuf> {
        let file = file?;
        match &file.path {
            Some(path) => Some(PathBuf::from(path)),
            None => self.media.get(&(account.account(), file.id.clone())).cloned(),
        }
    }

    /// The file is not on disk and has not been asked for.
    pub(super) fn media_missing(&self, account: &Key, file: &MediaFile) -> bool {
        let named = (account.account(), file.id.clone());
        file.path.is_none() && !self.media.contains_key(&named) && !self.media_asked.contains(&named)
    }

    /// Asks for the pictures of rows that are on screen and not on disk. Asked once each.
    pub(super) fn want_media(&mut self, files: Vec<(Key, String)>, cx: &mut Context<Self>) {
        let mut wanted: HashMap<AccountKey, Vec<String>> = HashMap::new();
        for (key, id) in files {
            if self.media_asked.insert((key.account(), id.clone())) {
                wanted.entry(key.account()).or_default().push(id);
            }
        }
        for (account, ids) in wanted {
            let request = Request::Fetch { retry: false, size: None, account: account.clone(), ids, span: None };
            self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
                if let Ok(Response::Media { files }) = answer {
                    for file in &files {
                        this.media_landed(&account, file, cx);
                    }
                }
            });
        }
    }

    fn media_landed(&mut self, account: &AccountKey, file: &MediaFile, cx: &mut Context<Self>) {
        let Some(path) = &file.path else {
            return;
        };
        if self.media.len() >= MEDIA_KEPT {
            self.media.clear();
            self.media_asked.clear();
        }
        self.media.insert((account.clone(), file.id.clone()), PathBuf::from(path));
        cx.notify();
    }

    // Sessions.

    /// Opens the network's sign-in window. chatd answers when the user has finished with it.
    pub(super) fn sign_in(&mut self, network: Network, cx: &mut Context<Self>) {
        self.begin_sign_in(network, None, None, cx);
    }

    /// Re-signs in an existing account (such as an expired Tiny server). For Tiny, passes the
    /// account and its known server host so the sheet skips the invite/host prompt and launches
    /// browser sign-in directly for that server.
    pub(super) fn sign_in_account(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        let network = account.network;
        if network == Network::Tiny {
            let server = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.account(&account))
                .map(|status| status.name.trim().to_owned())
                .filter(|name| !name.is_empty());
            if super::signin::open_account(account, server, cx) {
                return;
            }
        }
        self.begin_sign_in(network, None, None, cx);
    }

    /// A personal Microsoft account (Teams free), not a work or school account.
    pub(super) fn sign_in_personal(&mut self, cx: &mut Context<Self>) {
        self.begin_sign_in(Network::Teams, None, Some("personal".to_owned()), cx);
    }

    /// Continues Slack SSO or two-factor for one workspace. The others stay connected.
    pub(super) fn continue_slack(&mut self, account: String, cx: &mut Context<Self>) {
        self.begin_sign_in(Network::Slack, Some(account), None, cx);
    }

    fn begin_sign_in(&mut self, network: Network, resume: Option<String>, kind: Option<String>, cx: &mut Context<Self>) {
        if super::signin::open(network, cx) { return; }
        if self.signing_in.is_some() {
            return;
        }
        self.signing_in = Some(network);
        self.sign_in_failed = None;
        cx.notify();
        let request = Request::SignIn { at: self.window_at.get(), network, resume, kind };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            this.signing_in = None;
            this.sign_in_failed = match answer {
                Ok(Response::Error { code, detail }) => sign_in_words(network, code, &detail).map(|words| (network, words)),
                Ok(_) => None,
                // The service went away mid sign-in: the window says so in its banner.
                Err(_) => Some((network, "Couldn't finish signing in. Try again.".to_owned())),
            };
            if this.sign_in_failed.is_none() {
                this.layout_state.menu = None;
            }
            this.load_status(cx);
            this.reload_all(cx);
            cx.notify();
        });
    }

    /// Forgets one account's session and everything stored for it.
    /// `erase`: a Tiny server's encrypted history goes too (`Request::SignOut`).
    pub(super) fn sign_out(&mut self, account: AccountKey, erase: bool, cx: &mut Context<Self>) {
        if self.open.as_ref().is_some_and(|open| open.account() == account) {
            self.open = None;
            if let Some(snapshot) = &mut self.snapshot {
                snapshot.open = None;
            }
            self.sync_popout_composers(cx);
        }
        let network = account.network;
        let request = Request::SignOut { account, erase };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            // Signed out either way; the status read below shows that.
            if let Some(words) = sign_out_notice(&answer) {
                this.sign_out_said.retain(|(at, _)| *at != network);
                this.sign_out_said.push((network, words.to_owned()));
            }
            this.load_status(cx);
            this.reload_all(cx);
        });
    }

    /// Puts away what chatd said about a sign-out of `network`.
    pub(super) fn dismiss_sign_out_said(&mut self, network: Network, cx: &mut Context<Self>) {
        self.sign_out_said.retain(|(at, _)| *at != network);
        cx.notify();
    }
}

/// What a sign-out's answer has to tell the person: the notice chatd wrote, when it wrote one.
/// chatd alone knows whether the network could be told to end the session; the window shows it.
fn sign_out_notice(answer: &io::Result<Response>) -> Option<&str> {
    match answer {
        Ok(Response::Status { notice, .. }) if !notice.is_empty() => Some(notice),
        _ => None,
    }
}

/// The lines sign-outs left, without those of a network an account of which is signed in now
/// and was not at the last answer. A workspace that stayed signed in while another was signed
/// out is no reason to drop what that sign-out had to say.
fn sign_out_said_left(said: Vec<(Network, String)>, before: &[(AccountKey, Link)], now: &[AccountStatus]) -> Vec<(Network, String)> {
    let signed_in = |link: &Link| matches!(link, Link::Connected | Link::Offline);
    said.into_iter()
        .filter(|(network, _)| {
            !now.iter().any(|account| {
                account.key.network == *network && signed_in(&account.link) && !before.iter().any(|(key, link)| key == &account.key && signed_in(link))
            })
        })
        .collect()
}

/// The open conversation's row follows who is in it when that is all that changed: the header's
/// pill and the bar under it read them from there. As a row read again would say it, so a call
/// that is only scheduled is not dropped.
fn following(open: &mut Option<Conversation>, channel: &Key, occupants: &Occupants) -> bool {
    let Some(row) = open.as_mut().filter(|row| &row.key == channel) else {
        return false;
    };
    // Kept as chatd keeps it: nothing going on is forgotten, a stage with a topic or an
    // activity is not.
    let kept = occupants.active() || (occupants.stage && (!occupants.stage_topic.is_empty() || occupants.activity.is_some()));
    let shown = kept.then(|| occupants.clone());
    if row.occupants == shown {
        return false;
    }
    row.occupants = shown;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{MediaKind, Presence};

    fn key(id: &str) -> Key {
        Key { network: Network::Discord, account: "me".into(), id: id.into() }
    }

    /// A form as a dialog holds one: a view with its fields, and what Return and Escape did.
    #[cfg(feature = "gui-shot")]
    struct Form {
        name: Entity<TextInput>,
        about: Entity<TextInput>,
        said: Vec<&'static str>,
    }

    #[cfg(feature = "gui-shot")]
    impl gpui::Render for Form {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            use gpui::ParentElement as _;
            gpui::div().child(self.name.clone()).child(self.about.clone())
        }
    }

    #[cfg(feature = "gui-shot")]
    #[gpui::test]
    fn a_form_opens_in_its_first_field_and_takes_return_and_escape(cx: &mut gpui::TestAppContext) {
        cx.update(super::super::input::bind_keys);
        let (form, cx) = cx.add_window_view(|_, cx| {
            let (name, about) = (cx.new(|cx| TextInput::new("Name", cx)), cx.new(|cx| TextInput::new("About", cx)));
            field_keys(&[&name, &about], |form: &mut Form, _| form.said.push("submit"), |form, _| form.said.push("close"), cx);
            Form { name, about, said: Vec::new() }
        });
        cx.update(|window, _| window.activate());
        cx.run_until_parked();
        // As a click opens one: from inside an update of the window.
        cx.update(|_, cx| focus_field(&form.read(cx).name.clone(), cx));
        cx.run_until_parked();
        cx.simulate_input("general");
        cx.simulate_keystrokes("enter escape");
        form.update(cx, |form, cx| {
            assert_eq!(form.name.read(cx).text(), "general", "the first field has the keys as the form opens");
            assert_eq!(form.said, ["submit", "close"]);
        });
    }

    #[test]
    fn the_open_conversations_row_follows_who_is_in_it() {
        let channel = Key { network: Network::Slack, account: "acme".into(), id: "C0GEN".into() };
        let mut open = Some(Conversation::new(channel.clone(), protocol::ConversationKind::Channel, "#general"));
        let two = Occupants { total: 2, ..Default::default() };
        fn seated(open: &Option<Conversation>) -> Option<&Occupants> {
            open.as_ref().and_then(|row| row.occupants.as_ref())
        }
        // A huddle starts in the open conversation.
        assert!(following(&mut open, &channel, &two));
        assert_eq!(seated(&open).map(|inside| inside.total), Some(2));
        assert!(!following(&mut open, &channel, &two), "the same again changes nothing");
        // It ends: nothing is in it.
        assert!(following(&mut open, &channel, &Occupants::default()));
        assert!(seated(&open).is_none());
        // Another conversation's people leave the open row alone.
        assert!(!following(&mut open, &key("other"), &two));
        assert!(seated(&open).is_none());
        // A call that is only scheduled is something, as a row read again would say.
        let scheduled = Occupants { scheduled_at: Some(2_000), ..Default::default() };
        assert!(following(&mut open, &channel, &scheduled));
        assert_eq!(seated(&open).map(|inside| inside.scheduled_at), Some(Some(2_000)));
        // Nothing open: nothing to follow.
        let mut none: Option<Conversation> = None;
        assert!(!following(&mut none, &channel, &two));
    }

    #[test]
    fn only_a_sign_out_that_chatd_wrote_a_notice_for_has_something_to_say() {
        let status = |notice: &str| -> io::Result<Response> {
            Ok(Response::Status {
                networks: Vec::new(),
                accounts: Vec::new(),
                media: protocol::Media::Stopped,
                call: None,
                ring: None,
                seq: 1,
                keychain: protocol::Keychain::default(),
                started: 1,
                session: String::new(),
                notice: notice.to_owned(),
            })
        };
        // The phone took the unpair: nothing to say.
        assert_eq!(sign_out_notice(&status("")), None);
        // It could not be asked: chatd's words, and nothing of the window's own.
        assert_eq!(sign_out_notice(&status("Remove it there.")), Some("Remove it there."));
        let other = Ok(Response::Ok);
        assert_eq!(sign_out_notice(&other), None);
        let failed: io::Result<Response> = Err(io::Error::other("down"));
        assert_eq!(sign_out_notice(&failed), None);
    }

    #[test]
    fn a_line_a_sign_out_left_goes_when_that_network_is_signed_in_again() {
        fn account(network: Network, name: &str, link: Link) -> AccountStatus {
            AccountStatus {
                key: AccountKey { network, account: name.into() },
                name: String::new(),
                link,
                detail: String::new(),
                me: String::new(),
                attention: 0,
                unread: false,
                reconnecting: false,
                required: String::new(),
                ended_soon_after_sign_in: false,
                avatar: None,
                presence: Presence::Unknown,
                status: String::new(),
                status_emoji: String::new(),
                status_until: None,
                can: Default::default(),
                send_as: Vec::new(),
            }
        }
        let links = |accounts: &[AccountStatus]| accounts.iter().map(|a| (a.key.clone(), a.link)).collect::<Vec<_>>();
        let said = vec![(Network::Messages, "Remove it there.".to_owned())];
        // The answer to the sign-out itself: the account is signed out, so the line stays.
        let out = [account(Network::Messages, "ada", Link::SignedOut)];
        assert_eq!(sign_out_said_left(said.clone(), &links(&out), &out), said);
        // Another network's sign-in is not this one's.
        let other = [account(Network::Messages, "ada", Link::SignedOut), account(Network::Slack, "acme", Link::Connected)];
        assert_eq!(sign_out_said_left(said.clone(), &links(&out), &other), said);
        // Signed in again, even only as far as connecting: nothing to warn about any more.
        let again = [account(Network::Messages, "ada", Link::Offline)];
        assert!(sign_out_said_left(said.clone(), &links(&out), &again).is_empty());
        let back = [account(Network::Messages, "ada", Link::Connected)];
        assert!(sign_out_said_left(said, &[], &back).is_empty());
        // A second workspace of the network, signed in all along, keeps the line.
        let slack = vec![(Network::Slack, "Remove it there.".to_owned())];
        let two = [account(Network::Slack, "acme", Link::SignedOut), account(Network::Slack, "inc", Link::Connected)];
        assert_eq!(sign_out_said_left(slack.clone(), &links(&two), &two), slack);
        let reentered = [account(Network::Slack, "acme", Link::Connected), account(Network::Slack, "inc", Link::Offline)];
        assert!(sign_out_said_left(slack, &links(&two), &reentered).is_empty());
    }

    #[test]
    fn each_change_names_only_what_it_touched() {
        let account = key("").account();
        let mut dirty = Dirty::default();
        for change in [
            Change::Conversation {
                conversation: key("a"),
            },
            Change::Conversation {
                conversation: key("a"),
            },
            Change::Tree {
                space: key("server"),
            },
        ] {
            dirty.note(&change);
        }
        // A row changing reads the Inbox once however often it was reported. Space
        // badges are not named here. The links were not touched, so `Status` is not asked.
        let expected = Dirty {
            status: false,
            spaces: false,
            inbox: true,
            trees: HashSet::from([key("server")]),
            events: HashSet::new(),
            rows: vec![key("a")],
        };
        assert_eq!(dirty, expected);

        assert_eq!(
            sign_in_words(
                Network::Slack,
                ErrorCode::SignIn,
                "The sign-in window was closed."
            ),
            None
        );
        assert_eq!(
            sign_in_words(Network::Discord, ErrorCode::SignInUnreachable, "x").as_deref(),
            Some("Couldn't reach Discord. Check your connection and try again.")
        );
        assert_eq!(
            sign_in_words(
                Network::Slack,
                ErrorCode::SignIn,
                "The sign-in window stopped before it finished."
            )
            .as_deref(),
            Some("The sign-in window closed unexpectedly. Try again.")
        );
        assert!(sign_in_words(Network::Slack, ErrorCode::SignInBlocked, "x")
            .unwrap()
            .starts_with("Your organization doesn't allow this app."));

        let mut links = Dirty::default();
        links.note(&Change::Status);
        assert_eq!(
            links,
            Dirty {
                status: true,
                ..Dirty::default()
            }
        );
        let mut spaces = Dirty::default();
        spaces.note(&Change::Spaces {
            account: account.clone(),
        });
        assert_eq!(
            spaces,
            Dirty {
                spaces: true,
                ..Dirty::default()
            }
        );

        // Typing, presence, the call, another view's messages and people, a file landing: no
        // list is read again for any of them.
        let mut quiet = Dirty::default();
        for change in [
            Change::Typing {
                conversation: key("a"),
                typists: Vec::new(),
            },
            Change::Presence {
                person: key("p"),
                presence: Presence::Idle,
                status: String::new(),
                emoji: String::new(),
                activity: None,
            },
            Change::Call {
                call: None,
                ring: None,
            },
            Change::Messages {
                conversation: key("a"),
            },
            Change::People {
                account: account.clone(),
                person: None,
            },
            Change::Media {
                account,
                file: MediaFile::new("f", MediaKind::Image),
            },
        ] {
            dirty.note(&change);
            quiet.note(&change);
        }
        assert_eq!(quiet, Dirty::default());
        assert_eq!(dirty, expected);
    }
}
