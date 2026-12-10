//! Moving or adding the whole client to another device (`docs/superpowers/specs/2026-11-29-
//! device-transfer-design.md` §8.4): the transfer sheet. chatd runs the transfer and owns every
//! key, socket and secret (`protocol::transfer`); the sheet shows the code to scan or paste,
//! asks for the six digits, the mode and what to send, shows the progress, asks how incoming
//! settings meet customized ones, applies the portable shell preferences it is handed back, and
//! ends on a checklist with a button for each account that still needs the person.
//!
//! Like the sign-in sheet (`signin.rs`) the state is an entity in a GPUI global, its own loop
//! asks `Wait` while it is open and picks out `Change::Transfer`, and every socket call is off
//! the main thread. The shell knows `open_offer`, `open_receive`, `open_file` and `layer`.
//!
//! What is typed (digits, a PIN, a passphrase) lives only in its field and is cleared once sent.

use super::components::{button, button_disabled, fade_in, field, glyph, modal_close_button, scrim, segment, segmented, ButtonKind};
use super::input::{InputEvent, InputKey, TextInput};
use super::phone;
use super::phone::tokens::{self, PhoneType};
use super::signin::{code_tile, qr};
use super::state::Shell;
use super::theme::{self, Type};
use crate::client::ask_async;
use gpui::{
    deferred, div, prelude::*, px, relative, App, ClipboardItem, Context, Deferred, Div, Entity, FocusHandle, Focusable,
    Global, PathPromptOptions, Rgba, SharedString, Stateful, Task, WeakEntity, Window,
};
use protocol::{
    AccountKey, Change, DeviceTransferFollowUp, DeviceTransferHistoryScope, DeviceTransferMode, DeviceTransferNetworkItem,
    DeviceTransferOutcome, DeviceTransferPhase, DeviceTransferRole, DeviceTransferSelection, DeviceTransferSettingsPolicy,
    DeviceTransferState, DeviceTransferTransport, ErrorCode, LanPeer, Network, PortableShellPrefs, Request, Response,
};
use std::io;
use std::rc::Rc;
use std::time::Duration;

/// Under the sign-in sheet (`Layer::SignIn`), so a checklist's "Sign in" opens over it;
/// above every modal, menu, and popover of the shell.
const PRIORITY: usize = super::components::place::Layer::Sheet as usize;
const RETRY: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_secs(1);
/// Nearby devices are asked for every this many ticks while a code is up.
const PEERS_EVERY: u32 = 3;
const FIELD_H: f32 = 40.;
/// The shortest passphrase a transfer file takes (`TNYT1`).
pub(super) const PASSPHRASE_MIN: usize = 12;
const NO_CHATD: &str = "tinyclient's background service isn't answering. Try again in a moment.";
const NO_TRANSFER: &str = "This build of tinyclient can't transfer to another device yet.";

/// Which way into the sheet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Entry {
    /// This device has the accounts: it shows a code for the new device, or scans the new one's.
    Offer,
    /// This device is being set up.
    Receive,
    /// An encrypted transfer file: `export` writes one, otherwise one is read.
    File { export: bool },
}

impl Entry {
    fn role(self) -> DeviceTransferRole {
        match self {
            Entry::Offer | Entry::File { export: true } => DeviceTransferRole::Old,
            Entry::Receive | Entry::File { export: false } => DeviceTransferRole::New,
        }
    }
}

/// What the sheet draws, worked out from the entry and chatd's state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Face {
    /// Asked for a code; none yet.
    Starting,
    /// A code is up (and nearby devices, and the ways to join the other one).
    Code,
    /// The new device shows the six digits.
    Digits,
    /// The old device asks for the digits, the mode and the selection.
    Approve,
    /// The old device asks the platform's device approval.
    Approving,
    /// Bytes moving, or the other device finishing.
    Progress,
    /// The new device holds everything: how settings land.
    Staged,
    Done,
    /// Failed or cancelled.
    Over,
    /// The transfer file's form.
    File,
}

pub(super) fn face_of(entry: Entry, state: &DeviceTransferState, file_done: bool) -> Face {
    let role = state.role.unwrap_or(entry.role());
    match state.phase {
        DeviceTransferPhase::Idle if file_done => Face::Done,
        DeviceTransferPhase::Idle => match entry {
            Entry::File { .. } => Face::File,
            _ => Face::Starting,
        },
        DeviceTransferPhase::Waiting | DeviceTransferPhase::Connecting => match entry {
            Entry::File { .. } => Face::Progress,
            _ => Face::Code,
        },
        DeviceTransferPhase::Confirm => match role {
            DeviceTransferRole::New => Face::Digits,
            DeviceTransferRole::Old => Face::Approve,
        },
        DeviceTransferPhase::Approving => match role {
            DeviceTransferRole::New => Face::Digits,
            DeviceTransferRole::Old => Face::Approving,
        },
        DeviceTransferPhase::Transferring | DeviceTransferPhase::Applying => Face::Progress,
        DeviceTransferPhase::Staged => match role {
            DeviceTransferRole::New => Face::Staged,
            DeviceTransferRole::Old => Face::Progress,
        },
        DeviceTransferPhase::Done => Face::Done,
        DeviceTransferPhase::Cancelled | DeviceTransferPhase::Failed => Face::Over,
    }
}

// What the sheet decides, kept out of drawing so the proof and the tests can check it.

/// Whether a third-party account's session can travel in `mode`.
pub(super) fn eligible(item: &DeviceTransferNetworkItem, mode: DeviceTransferMode) -> bool {
    match mode {
        DeviceTransferMode::Add => item.add,
        DeviceTransferMode::Move => item.move_,
    }
}

/// What the approval starts with: everything that can go, except Slack and Teams in Add mode (two
/// devices on one session may sign one out) and Google Messages (moving it ends texts here), which
/// the person opts into, and Tiny servers the new device already has. A caveat alone (Telegram's
/// two-step password) does not untick an account.
pub(super) fn seed_selection(state: &DeviceTransferState, mode: DeviceTransferMode) -> DeviceTransferSelection {
    DeviceTransferSelection {
        settings: true,
        custom_sounds: true,
        shell_prefs: true,
        tiny: state.tiny.iter().filter(|tiny| !tiny.already_on_new).map(|tiny| tiny.origin.clone()).collect(),
        history: DeviceTransferHistoryScope::All,
        networks: state.networks.iter().filter(|item| eligible(item, mode) && !opt_in(item.account.network, mode)).map(|item| item.account.clone()).collect(),
        curation: true,
    }
}

/// Accounts the person ticks themselves rather than finding ticked.
fn opt_in(network: Network, mode: DeviceTransferMode) -> bool {
    match network {
        Network::Slack | Network::Teams => mode == DeviceTransferMode::Add,
        Network::Messages => true,
        _ => false,
    }
}

/// After the mode changed: drops the accounts that cannot travel in it.
pub(super) fn keep_eligible(selection: &mut DeviceTransferSelection, state: &DeviceTransferState, mode: DeviceTransferMode) {
    selection.networks.retain(|account| state.networks.iter().any(|item| &item.account == account && eligible(item, mode)));
}

pub(super) fn toggle<T: PartialEq + Clone>(list: &mut Vec<T>, value: &T) {
    if let Some(at) = list.iter().position(|item| item == value) {
        list.remove(at);
    } else {
        list.push(value.clone());
    }
}

/// The badge on the approval: a direct local connection reads safe, a relay reads as a caution.
pub(super) fn transport_badge(transport: Option<DeviceTransferTransport>) -> (&'static str, bool) {
    match transport {
        Some(DeviceTransferTransport::Lan) => ("Local network", true),
        Some(DeviceTransferTransport::Relay) => ("Remote relay", false),
        Some(DeviceTransferTransport::File) => ("Transfer file", true),
        None => ("Connecting", false),
    }
}

/// "4:59 left", or that it ran out.
pub(super) fn remaining_words(expires_at: i64, now: i64) -> String {
    if expires_at <= 0 {
        return String::new();
    }
    let left = expires_at - now;
    if left <= 0 {
        return "This code has expired.".to_owned();
    }
    format!("Expires in {}:{:02}", left / 60, left % 60)
}

pub(super) fn progress_ratio(done: u64, total: u64) -> Option<f32> {
    (total > 0).then(|| (done as f64 / total as f64).clamp(0., 1.) as f32)
}

pub(super) fn bytes_words(bytes: u64) -> String {
    const KIB: f64 = 1024.;
    let b = bytes as f64;
    if b >= KIB * KIB * KIB {
        format!("{:.1} GB", b / (KIB * KIB * KIB))
    } else if b >= KIB * KIB {
        format!("{:.1} MB", b / (KIB * KIB))
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// A transfer file's passphrase: at least twelve characters.
pub(super) fn passphrase_ok(passphrase: &str) -> bool {
    passphrase.chars().count() >= PASSPHRASE_MIN
}

/// The digits of what was typed or pasted, as many as `length`.
pub(super) fn digits_of(typed: &str, length: usize) -> String {
    typed.chars().filter(char::is_ascii_digit).take(length).collect()
}

/// A pasted code, trimmed of what a chat app adds around it; `None` when it is not one.
pub(super) fn pasted_code(text: &str) -> Option<String> {
    let text = text.trim().trim_matches(|c: char| c == '"' || c == '\'' || c == '<' || c == '>');
    let at = text.find("tiny-transfer-1.")?;
    let code: String = text[at..].chars().take_while(|c| !c.is_whitespace()).collect();
    (code.len() > "tiny-transfer-1.".len()).then_some(code)
}

/// Whether the new device asks how incoming settings land: only when something here would be
/// overwritten. A fresh install takes them all with one click.
pub(super) fn asks_policy(conflicts: u32, customized: bool) -> bool {
    conflicts > 0 || customized
}

pub(super) fn default_policy(conflicts: u32, customized: bool) -> DeviceTransferSettingsPolicy {
    if asks_policy(conflicts, customized) {
        DeviceTransferSettingsPolicy::Merge
    } else {
        DeviceTransferSettingsPolicy::Apply
    }
}

/// How the shell's own preferences are applied under a policy: overwrite, merge, or not at all.
pub(super) fn overwrite_for(policy: DeviceTransferSettingsPolicy) -> Option<bool> {
    match policy {
        DeviceTransferSettingsPolicy::Apply => Some(true),
        DeviceTransferSettingsPolicy::Merge => Some(false),
        DeviceTransferSettingsPolicy::Skip => None,
    }
}

pub(super) const HISTORY_CHOICES: [(&str, DeviceTransferHistoryScope); 4] = [
    ("None", DeviceTransferHistoryScope::None),
    ("7 days", DeviceTransferHistoryScope::Days(7)),
    ("30 days", DeviceTransferHistoryScope::Days(30)),
    ("All", DeviceTransferHistoryScope::All),
];

/// The button a checklist row offers for what an account still needs.
pub(super) fn follow_up_words(follow_up: DeviceTransferFollowUp, network: Network) -> &'static str {
    match follow_up {
        DeviceTransferFollowUp::SignIn => "Sign in",
        DeviceTransferFollowUp::TelegramPassword => "Enter password",
        DeviceTransferFollowUp::LinkFromPhone if network == Network::Messages => "Pair with phone",
        DeviceTransferFollowUp::LinkFromPhone => "Link from phone",
        DeviceTransferFollowUp::E2eeLink => "Finish encryption",
    }
}

/// One line of the post-transfer checklist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Checked {
    pub network: Network,
    pub label: String,
    pub detail: String,
    pub ok: bool,
    /// The button, and the network whose sign-in it opens.
    pub action: Option<&'static str>,
}

/// The checklist, the accounts that need the person first.
pub(super) fn checklist(outcomes: &[DeviceTransferOutcome]) -> Vec<Checked> {
    let mut rows: Vec<Checked> = outcomes
        .iter()
        .map(|outcome| {
            let label = if outcome.label.is_empty() {
                format!("{} · {}", outcome.network.label(), outcome.account)
            } else {
                format!("{} · {}", outcome.network.label(), outcome.label)
            };
            let detail = if !outcome.detail.is_empty() {
                outcome.detail.clone()
            } else if outcome.ok {
                "Signed in on this device".to_owned()
            } else {
                "Needs you on this device".to_owned()
            };
            Checked { network: outcome.network, label, detail, ok: outcome.ok && outcome.follow_up.is_none(), action: outcome.follow_up.map(|f| follow_up_words(f, outcome.network)) }
        })
        .collect();
    rows.sort_by_key(|row| row.ok);
    rows
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

/// The sheet's state: an entity of its own.
pub struct Sheet {
    /// `None`: closed.
    entry: Option<Entry>,
    state: DeviceTransferState,
    /// An answer is on its way: buttons are off.
    busy: bool,
    /// Words for a problem found here or answered by chatd.
    local: Option<String>,
    epoch: u64,
    /// The code on show, encoded once.
    code: Option<(String, Rc<qr::Qr>)>,
    listener: Option<Task<()>>,
    clock: Option<Task<()>>,
    peers: Vec<LanPeer>,
    /// The nearby device whose PIN is being typed.
    peer: Option<String>,
    paste: Entity<TextInput>,
    pin: Entity<TextInput>,
    digits: Entity<TextInput>,
    path: Entity<TextInput>,
    passphrase: Entity<TextInput>,
    mode: DeviceTransferMode,
    selection: DeviceTransferSelection,
    seeded: bool,
    policy: DeviceTransferSettingsPolicy,
    /// This device's own shell preferences differ from a fresh install's.
    customized: bool,
    /// What this device would send of its shell preferences (when it is the old one).
    shell_prefs: PortableShellPrefs,
    /// What the new device came to (`TransferApplied`).
    outcomes: Vec<DeviceTransferOutcome>,
    /// A file import or export answered.
    file_done: bool,
    /// Streamer mode hides the code until asked.
    revealed: bool,
    scanning: bool,
    focus: FocusHandle,
    before: Option<FocusHandle>,
    refocus: bool,
    shell: Option<WeakEntity<Shell>>,
}

struct Holder(Entity<Sheet>);

impl Global for Holder {}

fn holder(cx: &mut App) -> Entity<Sheet> {
    if let Some(holder) = cx.try_global::<Holder>() {
        return holder.0.clone();
    }
    let sheet = cx.new(Sheet::new);
    cx.set_global(Holder(sheet.clone()));
    sheet
}

fn open(entry: Entry, shell: &Shell, cx: &mut Context<Shell>) {
    let prefs = shell.current_prefs();
    let (shell_prefs, customized) = (prefs.export_portable(), prefs.has_custom_portable());
    let weak = cx.entity().downgrade();
    holder(cx).update(cx, |sheet, cx| {
        sheet.shell = Some(weak);
        sheet.open(entry, shell_prefs, customized, cx);
    });
    cx.notify();
}

/// "Add or move to another device…": this device shows a code for the new one.
pub fn open_offer(shell: &Shell, cx: &mut Context<Shell>) {
    open(Entry::Offer, shell, cx);
}

/// "Transfer from another device": this device is being set up.
pub fn open_receive(shell: &Shell, cx: &mut Context<Shell>) {
    open(Entry::Receive, shell, cx);
}

/// "Transfer file…": export one on a device that has accounts, otherwise import.
pub fn open_file(shell: &Shell, cx: &mut Context<Shell>) {
    let export = shell.snapshot.as_ref().is_some_and(|snapshot| !snapshot.signed_in().is_empty());
    open(Entry::File { export }, shell, cx);
}

/// The sheet, when it is open: drawn after everything else in the window.
pub fn layer(window: &mut Window, cx: &mut App) -> Option<Deferred> {
    let sheet = holder(cx);
    let (open, restore) = sheet.update(cx, |sheet, _| {
        let open = sheet.entry.is_some();
        (open, if open { None } else { sheet.before.take() })
    });
    if let Some(before) = restore {
        window.defer(cx, move |window, cx| window.focus(&before, cx));
    }
    open.then(|| deferred(sheet).priority(PRIORITY))
}

impl Shell {
    /// Applies portable shell preferences another device sent: into the live state the shell
    /// draws from, then `shell.prefs`. Geometry, panes and the screen lock are not touched.
    pub(super) fn apply_transferred_prefs(&mut self, incoming: &PortableShellPrefs, overwrite: bool, cx: &mut Context<Self>) {
        let mut prefs = self.current_prefs();
        prefs.apply_portable(incoming, overwrite);
        self.sidebar_state.pins = prefs.pins.clone();
        self.layout_state.details_channels = prefs.details_channels;
        self.layout_state.details_directs = prefs.details_directs;
        self.tiny_state.set_members_open(prefs.tiny_members);
        super::app::prefs::set_trusted_links(prefs.trusted_links.clone());
        super::anim::set_autoplay(prefs.autoplay);
        theme::set_text_step(prefs.text_step);
        self.save_prefs(cx);
        cx.notify();
        cx.refresh_windows();
    }

    pub(super) fn transfer_offer(&mut self, cx: &mut Context<Self>) {
        open_offer(self, cx);
    }

    pub(super) fn transfer_receive(&mut self, cx: &mut Context<Self>) {
        open_receive(self, cx);
    }

    pub(super) fn transfer_file(&mut self, cx: &mut Context<Self>) {
        open_file(self, cx);
    }
}

impl Sheet {
    fn new(cx: &mut Context<Sheet>) -> Sheet {
        let paste = cx.new(|cx| TextInput::new("tiny-transfer-1.…", cx));
        let pin = cx.new(|cx| TextInput::new("6-digit PIN", cx));
        let digits = cx.new(|cx| TextInput::new("6-digit code", cx));
        let path = cx.new(|cx| TextInput::new("Path to a .tnyt1 file", cx));
        let passphrase = cx.new(|cx| TextInput::secret("Passphrase", cx));
        cx.subscribe(&paste, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.join_pasted(cx),
            InputEvent::Changed => this.edited(cx),
        })
        .detach();
        cx.subscribe(&pin, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.join_peer(cx),
            InputEvent::Changed => this.edited(cx),
        })
        .detach();
        cx.subscribe(&digits, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.approve(cx),
            InputEvent::Changed => this.edited(cx),
        })
        .detach();
        for input in [&path, &passphrase] {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.run_file(cx),
                InputEvent::Changed => this.edited(cx),
            })
            .detach();
        }
        for input in [&paste, &pin, &digits, &path, &passphrase] {
            cx.subscribe(input, |this, _, event: &InputKey, cx| {
                if matches!(event, InputKey::Escape) {
                    this.close(cx);
                }
            })
            .detach();
        }
        Sheet {
            entry: None,
            state: DeviceTransferState::default(),
            busy: false,
            local: None,
            epoch: 0,
            code: None,
            listener: None,
            clock: None,
            peers: Vec::new(),
            peer: None,
            paste,
            pin,
            digits,
            path,
            passphrase,
            mode: DeviceTransferMode::Add,
            selection: DeviceTransferSelection::default(),
            seeded: false,
            policy: DeviceTransferSettingsPolicy::Apply,
            customized: false,
            shell_prefs: PortableShellPrefs::default(),
            outcomes: Vec::new(),
            file_done: false,
            revealed: false,
            scanning: false,
            focus: cx.focus_handle(),
            before: None,
            refocus: false,
            shell: None,
        }
    }

    fn edited(&mut self, cx: &mut Context<Sheet>) {
        self.local = None;
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Sheet>) {
        self.epoch += 1;
        self.state = DeviceTransferState::default();
        self.busy = false;
        self.local = None;
        self.code = None;
        self.listener = None;
        self.clock = None;
        self.peers.clear();
        self.peer = None;
        self.seeded = false;
        self.mode = DeviceTransferMode::Add;
        self.selection = DeviceTransferSelection::default();
        self.outcomes.clear();
        self.file_done = false;
        self.revealed = false;
        self.scanning = false;
        for input in [&self.paste, &self.pin, &self.digits, &self.passphrase] {
            input.update(cx, |input, cx| input.set_text("", cx));
        }
    }

    fn open(&mut self, entry: Entry, shell_prefs: PortableShellPrefs, customized: bool, cx: &mut Context<Sheet>) {
        if self.entry.is_some() {
            return;
        }
        self.reset(cx);
        self.entry = Some(entry);
        self.shell_prefs = shell_prefs;
        self.customized = customized;
        self.policy = default_policy(0, customized);
        self.refocus = true;
        self.begin(cx);
        cx.notify();
    }

    /// Closes the sheet. A transfer still going is cancelled on both devices.
    fn close(&mut self, cx: &mut Context<Sheet>) {
        let Some(entry) = self.entry.take() else {
            return;
        };
        let going = !matches!(self.state.phase, DeviceTransferPhase::Done | DeviceTransferPhase::Cancelled | DeviceTransferPhase::Failed)
            && !(matches!(entry, Entry::File { .. }) && self.state.phase == DeviceTransferPhase::Idle);
        self.reset(cx);
        if going {
            cx.spawn(async move |_, _| drop(ask_async(Request::TransferCancel).await)).detach();
        }
        cx.notify();
    }

    /// "Try again": cancels what is left and starts the same way in.
    fn restart(&mut self, cx: &mut Context<Sheet>) {
        let Some(entry) = self.entry else {
            return;
        };
        let (prefs, customized) = (self.shell_prefs.clone(), self.customized);
        self.close(cx);
        self.open(entry, prefs, customized, cx);
    }

    // Talking to chatd.

    /// Starts the way in, then listens for the transfer moving by itself. The place to listen
    /// from is read first, so no state in between is missed.
    fn begin(&mut self, cx: &mut Context<Sheet>) {
        let Some(entry) = self.entry else {
            return;
        };
        self.epoch += 1;
        let epoch = self.epoch;
        let start = match entry {
            Entry::Offer => Request::TransferOffer { shell_prefs: self.shell_prefs.clone() },
            Entry::Receive => Request::TransferRequest,
            Entry::File { .. } => Request::TransferStatus,
        };
        self.busy = !matches!(entry, Entry::File { .. });
        self.listener = Some(cx.spawn(async move |this, cx| {
            let background = cx.background_executor().clone();
            let seq = || async {
                match ask_async(Request::Status).await {
                    Ok(Response::Status { seq, .. }) => Some(seq),
                    _ => None,
                }
            };
            let mut since = seq().await;
            let begun = ask_async(start).await;
            if !this.update(cx, |this, cx| this.begun(epoch, begun, cx)).unwrap_or(false) {
                return;
            }
            loop {
                let Some(from) = since else {
                    background.timer(RETRY).await;
                    since = seq().await;
                    continue;
                };
                let Ok(Response::Changes { seq, reset, changes }) = ask_async(Request::Wait { since: from }).await else {
                    since = None;
                    continue;
                };
                since = Some(seq);
                let states: Vec<DeviceTransferState> = changes
                    .into_iter()
                    .filter_map(|change| match change {
                        Change::Transfer(state) => Some(state),
                        _ => None,
                    })
                    .collect();
                let heard = this.update(cx, |this, cx| {
                    if this.epoch != epoch || this.entry.is_none() {
                        return false;
                    }
                    for state in states {
                        this.show(state, cx);
                    }
                    true
                });
                if !heard.unwrap_or(false) {
                    return;
                }
                if reset {
                    let again = ask_async(Request::TransferStatus).await;
                    if !this.update(cx, |this, cx| this.begun(epoch, again, cx)).unwrap_or(false) {
                        return;
                    }
                }
            }
        }));
        if !matches!(entry, Entry::File { .. }) {
            self.start_clock(cx);
        }
    }

    /// Redraws every second while a code counts down, and asks for nearby devices now and then.
    fn start_clock(&mut self, cx: &mut Context<Sheet>) {
        let epoch = self.epoch;
        self.clock = Some(cx.spawn(async move |this, cx| {
            let mut tick = 0u32;
            loop {
                let ask = this
                    .update(cx, |this, cx| {
                        if this.epoch != epoch || this.entry.is_none() {
                            return None;
                        }
                        cx.notify();
                        Some(matches!(this.state.phase, DeviceTransferPhase::Waiting | DeviceTransferPhase::Idle))
                    })
                    .ok()
                    .flatten();
                let Some(waiting) = ask else {
                    return;
                };
                if waiting && tick.is_multiple_of(PEERS_EVERY) {
                    if let Ok(Response::TransferLanPeers { peers }) = ask_async(Request::TransferLanPeers).await {
                        let _ = this.update(cx, |this, cx| {
                            if this.epoch == epoch {
                                this.peers = peers;
                                cx.notify();
                            }
                        });
                    }
                }
                tick = tick.wrapping_add(1);
                cx.background_executor().timer(TICK).await;
            }
        }));
    }

    /// chatd's answer to the way in. `false` when there is nothing to listen for.
    fn begun(&mut self, epoch: u64, answer: io::Result<Response>, cx: &mut Context<Sheet>) -> bool {
        if epoch != self.epoch || self.entry.is_none() {
            return false;
        }
        self.busy = false;
        cx.notify();
        match answer {
            // The file form starts from nothing: what an earlier transfer ended on is not this one.
            Ok(Response::Transfer(state)) if matches!(self.entry, Some(Entry::File { .. })) && state.phase.is_over() => true,
            Ok(Response::Transfer(state)) => {
                self.show(state, cx);
                true
            }
            Ok(Response::Error { code: ErrorCode::Unsupported, detail }) => {
                self.fail(if detail.is_empty() { NO_TRANSFER.to_owned() } else { detail });
                false
            }
            Ok(Response::Error { detail, .. }) if !detail.is_empty() => {
                self.fail(detail);
                false
            }
            Ok(_) => {
                self.fail(crate::client::OTHER_ANSWER.to_owned());
                false
            }
            Err(_) => {
                self.fail(NO_CHATD.to_owned());
                false
            }
        }
    }

    fn fail(&mut self, words: String) {
        self.state.phase = DeviceTransferPhase::Failed;
        self.state.error = words;
    }

    /// Draws a state, whoever said it.
    fn show(&mut self, state: DeviceTransferState, cx: &mut Context<Sheet>) {
        if state.code.is_empty() {
            self.code = None;
        } else if self.code.as_ref().is_none_or(|(old, _)| *old != state.code) {
            self.code = qr::encode(state.code.as_bytes()).map(|code| (state.code.clone(), Rc::new(code)));
            if self.code.is_none() {
                self.local = Some("This code is too long to draw. Copy it instead.".to_owned());
            }
        }
        let role = state.role.or(self.entry.map(Entry::role));
        if state.phase == DeviceTransferPhase::Confirm && role == Some(DeviceTransferRole::Old) && !self.seeded {
            self.mode = state.mode;
            self.selection = seed_selection(&state, self.mode);
            self.seeded = true;
            self.refocus = true;
        }
        if state.phase == DeviceTransferPhase::Staged && self.state.phase != DeviceTransferPhase::Staged {
            self.policy = default_policy(state.conflicts, self.customized);
        }
        if !state.outcomes.is_empty() {
            self.outcomes.clone_from(&state.outcomes);
        }
        if state.phase != self.state.phase {
            self.local = None;
        }
        self.state = state;
        cx.notify();
    }

    /// Sends one request and draws what comes back.
    fn send(&mut self, request: Request, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.local = None;
        let epoch = self.epoch;
        cx.spawn(async move |this, cx| {
            // The request holds what was typed; it is moved into the call and dropped there.
            let answer = ask_async(request).await;
            let _ = this.update(cx, |this, cx| this.answered(epoch, answer, cx));
        })
        .detach();
        cx.notify();
    }

    fn answered(&mut self, epoch: u64, answer: io::Result<Response>, cx: &mut Context<Sheet>) {
        if epoch != self.epoch || self.entry.is_none() {
            return;
        }
        self.busy = false;
        match answer {
            Ok(Response::Transfer(state)) => {
                if matches!(self.entry, Some(Entry::File { export: true })) && state.phase == DeviceTransferPhase::Done {
                    self.file_done = true;
                }
                self.show(state, cx);
            }
            Ok(Response::TransferApplied { shell_prefs, outcomes }) => self.applied(shell_prefs, outcomes, cx),
            Ok(Response::TransferLanPeers { peers }) => self.peers = peers,
            Ok(Response::Error { code: ErrorCode::Unsupported, detail }) => {
                self.local = Some(if detail.is_empty() { NO_TRANSFER.to_owned() } else { detail })
            }
            Ok(Response::Error { detail, .. }) if !detail.is_empty() => self.local = Some(detail),
            Ok(_) => self.local = Some(crate::client::OTHER_ANSWER.to_owned()),
            Err(_) => self.local = Some(NO_CHATD.to_owned()),
        }
        cx.notify();
    }

    /// The new device wrote everything in: the shell's own preferences are applied here and
    /// saved, under the policy chosen.
    fn applied(&mut self, shell_prefs: Option<PortableShellPrefs>, outcomes: Vec<DeviceTransferOutcome>, cx: &mut Context<Sheet>) {
        if let (Some(prefs), Some(overwrite)) = (shell_prefs, overwrite_for(self.policy)) {
            if let Some(shell) = self.shell.clone() {
                let _ = shell.update(cx, |shell, cx| shell.apply_transferred_prefs(&prefs, overwrite, cx));
            }
        }
        if !outcomes.is_empty() {
            self.outcomes = outcomes;
        }
        self.file_done = true;
        if !self.state.phase.is_over() || self.state.phase == DeviceTransferPhase::Idle {
            self.state.phase = DeviceTransferPhase::Done;
        }
        cx.notify();
    }

    // What the person does.

    fn is_old(&self) -> bool {
        self.state.role.or(self.entry.map(Entry::role)) == Some(DeviceTransferRole::Old)
    }

    fn join_prefs(&self) -> Option<PortableShellPrefs> {
        self.is_old().then(|| self.shell_prefs.clone())
    }

    fn join_pasted(&mut self, cx: &mut Context<Sheet>) {
        let typed = self.paste.read(cx).text().to_owned();
        let Some(code) = pasted_code(&typed) else {
            self.local = Some("Paste the whole code from the other device. It starts with tiny-transfer-1.".to_owned());
            cx.notify();
            return;
        };
        let shell_prefs = self.join_prefs();
        self.send(Request::TransferJoin { code: Some(code), lan_peer_id: None, pin: None, shell_prefs }, cx);
    }

    fn pick_peer(&mut self, id: String, cx: &mut Context<Sheet>) {
        self.peer = Some(id);
        self.pin.update(cx, |input, cx| input.set_text("", cx));
        self.local = None;
        cx.notify();
    }

    fn join_peer(&mut self, cx: &mut Context<Sheet>) {
        let Some(peer) = self.peer.clone() else {
            return;
        };
        let pin = digits_of(self.pin.read(cx).text(), 6);
        if pin.len() != 6 {
            self.local = Some("Type the 6-digit PIN the other device shows.".to_owned());
            cx.notify();
            return;
        }
        self.pin.update(cx, |input, cx| input.set_text("", cx));
        let shell_prefs = self.join_prefs();
        self.send(Request::TransferJoin { code: None, lan_peer_id: Some(peer), pin: Some(pin), shell_prefs }, cx);
    }

    /// The phone's camera, off the UI thread; what it reads joins the other device.
    fn scan(&mut self, cx: &mut Context<Sheet>) {
        if self.scanning || self.busy {
            return;
        }
        self.scanning = true;
        self.local = None;
        let epoch = self.epoch;
        cx.spawn(async move |this, cx| {
            let read = cx.background_executor().spawn(async { protocol::qr_scan::scan() }).await;
            let _ = this.update(cx, |this, cx| {
                if this.epoch != epoch {
                    return;
                }
                this.scanning = false;
                match read {
                    Ok(Some(text)) => match pasted_code(&text) {
                        Some(code) => {
                            let shell_prefs = this.join_prefs();
                            this.send(Request::TransferJoin { code: Some(code), lan_peer_id: None, pin: None, shell_prefs }, cx);
                        }
                        None => this.local = Some("That QR code isn't a Tiny transfer code.".to_owned()),
                    },
                    Ok(None) => {}
                    Err(words) => this.local = Some(words),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn copy_code(&mut self, cx: &mut Context<Sheet>) {
        if !self.state.code.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.state.code.clone()));
            self.local = None;
        }
    }

    fn set_mode(&mut self, mode: DeviceTransferMode, cx: &mut Context<Sheet>) {
        self.mode = mode;
        keep_eligible(&mut self.selection, &self.state, mode);
        if !self.seeded && matches!(self.entry, Some(Entry::File { .. })) {
            self.selection.networks.clear();
        }
        cx.notify();
    }

    fn approve(&mut self, cx: &mut Context<Sheet>) {
        if self.state.phase != DeviceTransferPhase::Confirm || !self.is_old() {
            return;
        }
        let digits = digits_of(self.digits.read(cx).text(), 6);
        if digits.len() != 6 {
            self.local = Some("Type the 6-digit code your new device shows.".to_owned());
            cx.notify();
            return;
        }
        self.digits.update(cx, |input, cx| input.set_text("", cx));
        self.send(Request::TransferApprove { digits, mode: self.mode, selection: self.selection.clone() }, cx);
    }

    fn apply(&mut self, cx: &mut Context<Sheet>) {
        self.send(Request::TransferApply { settings_policy: self.policy }, cx);
    }

    fn browse(&mut self, cx: &mut Context<Sheet>) {
        let export = matches!(self.entry, Some(Entry::File { export: true }));
        let epoch = self.epoch;
        if export {
            let start = crate::host::downloads_or_home();
            let asked = cx.prompt_for_new_path(&start, Some("tiny-transfer.tnyt1"));
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(Some(path))) = asked.await {
                    let _ = this.update(cx, |this, cx| {
                        if this.epoch == epoch {
                            this.path.update(cx, |input, cx| input.set_text(&path.to_string_lossy(), cx));
                        }
                    });
                }
            })
            .detach();
        } else {
            let asked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Import".into()) });
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(Some(paths))) = asked.await {
                    if let Some(path) = paths.into_iter().next() {
                        let _ = this.update(cx, |this, cx| {
                            if this.epoch == epoch {
                                this.path.update(cx, |input, cx| input.set_text(&path.to_string_lossy(), cx));
                            }
                        });
                    }
                }
            })
            .detach();
        }
    }

    fn run_file(&mut self, cx: &mut Context<Sheet>) {
        let Some(Entry::File { export }) = self.entry else {
            return;
        };
        let path = self.path.read(cx).text().trim().to_owned();
        let passphrase = self.passphrase.read(cx).text().to_owned();
        if path.is_empty() {
            self.local = Some("Choose where the transfer file is.".to_owned());
        } else if export && !passphrase_ok(&passphrase) {
            self.local = Some(format!("Use a passphrase of at least {PASSPHRASE_MIN} characters. You'll type it on the new device."));
        } else if passphrase.is_empty() {
            self.local = Some("Type the passphrase the file was made with.".to_owned());
        } else {
            self.passphrase.update(cx, |input, cx| input.set_text("", cx));
            let request = if export {
                Request::TransferExportFile { path, passphrase, mode: self.mode, selection: self.selection.clone(), shell_prefs: self.shell_prefs.clone() }
            } else {
                Request::TransferImportFile { path, passphrase, settings_policy: self.policy }
            };
            self.send(request, cx);
            return;
        }
        cx.notify();
    }

    fn switch_file(&mut self, export: bool, cx: &mut Context<Sheet>) {
        if let Some(Entry::File { .. }) = self.entry {
            self.entry = Some(Entry::File { export });
            self.local = None;
            self.path.update(cx, |input, cx| input.set_text("", cx));
            self.passphrase.update(cx, |input, cx| input.set_text("", cx));
            cx.notify();
        }
    }

    /// A checklist's button: the network's own sign-in, over this sheet.
    fn follow_up(&mut self, network: Network, cx: &mut Context<Sheet>) {
        if let Some(shell) = self.shell.clone() {
            let _ = shell.update(cx, |shell, cx| shell.sign_in(network, cx));
        }
    }

    fn target(&self, face: Face, cx: &App) -> FocusHandle {
        match face {
            Face::Approve => self.digits.focus_handle(cx),
            Face::File => self.path.focus_handle(cx),
            _ => self.focus.clone(),
        }
    }

    // Drawing.

    fn title(&self, face: Face) -> &'static str {
        match (face, self.entry) {
            (Face::File, Some(Entry::File { export: true })) => "Make a transfer file",
            (Face::File, _) => "Import a transfer file",
            (Face::Starting | Face::Code, Some(Entry::Offer)) => "Add or move to another device",
            (Face::Starting | Face::Code, _) => "Transfer from another device",
            (Face::Digits, _) => "Confirm on your other device",
            (Face::Approve, _) => "Approve the new device",
            (Face::Approving, _) => "Confirm it's you",
            (Face::Progress, _) => "Transferring",
            (Face::Staged, _) => "Almost done",
            (Face::Done, _) => "Transfer finished",
            (Face::Over, _) if self.state.phase == DeviceTransferPhase::Cancelled => "Transfer cancelled",
            (Face::Over, _) => "Transfer stopped",
        }
    }

    fn header(&self, face: Face, cx: &Context<Sheet>) -> Div {
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(glyph("icons/arrow-right-left.svg", 22., theme::text_soft()))
            .child(div().flex_1().min_w_0().type_title().when(phone::active(), |title| title.phone_title()).child(self.title(face)))
            .child(modal_close_button("transfer-close-x", cx.listener(|this, _, _, cx| this.close(cx))))
    }

    fn primary(&self, id: &'static str, label: impl Into<SharedString>, enabled: bool, act: fn(&mut Sheet, &mut Context<Sheet>), cx: &Context<Sheet>) -> gpui::AnyElement {
        if self.busy {
            return wide(button_disabled("Please wait…").h(px(32.))).into_any_element();
        }
        if !enabled {
            return wide(button_disabled(label).h(px(32.))).into_any_element();
        }
        wide(button(id, ButtonKind::Primary, label).h(px(32.))).on_click(cx.listener(move |this, _, _, cx| act(this, cx))).into_any_element()
    }

    fn secondary(&self, id: &'static str, label: impl Into<SharedString>, act: fn(&mut Sheet, &mut Context<Sheet>), cx: &Context<Sheet>) -> Stateful<Div> {
        wide(button(id, ButtonKind::Secondary, label).h(px(32.))).on_click(cx.listener(move |this, _, _, cx| act(this, cx)))
    }

    fn cancel(&self, label: &'static str, cx: &Context<Sheet>) -> Stateful<Div> {
        wide(button("transfer-cancel", ButtonKind::Secondary, label).h(px(32.))).on_click(cx.listener(|this, _, _, cx| this.close(cx)))
    }

    fn problem(&self) -> Option<Div> {
        self.local.clone().map(error_line)
    }

    fn input(&self, input: &Entity<TextInput>, window: &Window, cx: &Context<Sheet>) -> Div {
        let focused = input.focus_handle(cx).is_focused(window);
        tall_field(focused, self.local.is_some()).child(input.clone())
    }

    /// The QR tile, or why there is none.
    fn tile(&self, cx: &Context<Sheet>) -> Div {
        if super::streamer::is_active() && !self.revealed {
            return quiet_tile()
                .gap(px(10.))
                .child(div().text_center().child("Hidden while streaming"))
                .child(button("transfer-reveal", ButtonKind::Secondary, "Show code").on_click(cx.listener(|this, _, _, cx| {
                    this.revealed = true;
                    cx.notify();
                })));
        }
        match &self.code {
            Some((_, code)) => code_tile(code.clone()),
            None => quiet_tile().child(div().text_center().child("Getting a code…")),
        }
    }

    /// The code: as a QR to scan, as text to copy, how long it lasts, and the PIN for nearby PCs.
    fn code_block(&self, cx: &Context<Sheet>) -> Div {
        let old = self.is_old();
        let lead = if old {
            "On the new device, choose Transfer from another device, then scan this code or paste it."
        } else {
            "On the device that has your accounts, open Settings › Accounts › Add or move to another device, then scan this code or paste it."
        };
        let shown = !super::streamer::is_active() || self.revealed;
        let text = (!self.state.code.is_empty() && shown).then(|| {
            div()
                .mt(px(10.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(theme::R_CONTROL))
                        .bg(theme::raised())
                        .type_small()
                        .font_family(theme::MONO)
                        .text_color(theme::text_soft())
                        .truncate()
                        .child(self.state.code.clone()),
                )
                .child(button("transfer-copy", ButtonKind::Secondary, "Copy code").on_click(cx.listener(|this, _, _, cx| this.copy_code(cx))))
        });
        let pin = (!self.state.pin.is_empty() && shown).then(|| {
            div()
                .mt(px(10.))
                .flex()
                .items_center()
                .gap(px(8.))
                .text_color(theme::text_soft())
                .child("PIN for nearby PCs:")
                .child(div().font_family(theme::MONO).type_title().text_color(theme::text()).child(spaced(&self.state.pin)))
        });
        div()
            .flex()
            .flex_col()
            .child(div().mt(px(6.)).whitespace_normal().text_color(theme::text_soft()).child(lead))
            .child(div().mt(px(16.)).flex().justify_center().child(self.tile(cx)))
            .child(div().mt(px(8.)).flex().justify_center().type_small().text_color(theme::text_faint()).child(remaining_words(self.state.expires_at, now())))
            .children(text)
            .children(pin)
    }

    /// The other ways to join: paste, scan, a nearby PC.
    fn join_block(&self, window: &Window, cx: &Context<Sheet>) -> Div {
        let old = self.is_old();
        let wanted = if old { DeviceTransferRole::New } else { DeviceTransferRole::Old };
        let scan = protocol::qr_scan::available().then(|| {
            if self.scanning {
                wide(button_disabled("Scanning…").h(px(32.))).into_any_element()
            } else {
                wide(button("transfer-scan", ButtonKind::Secondary, "Scan QR code").h(px(32.)))
                    .on_click(cx.listener(|this, _, _, cx| this.scan(cx)))
                    .into_any_element()
            }
        });
        let paste = div()
            .mt(px(8.))
            .flex()
            .gap(px(8.))
            .when(phone::active(), |row| row.flex_col())
            .child(self.input(&self.paste, window, cx).flex_1().min_w_0())
            .child(self.primary("transfer-join", "Join", true, Sheet::join_pasted, cx));
        let peers: Vec<&LanPeer> = self.peers.iter().filter(|peer| peer.role == wanted).collect();
        let mut nearby = div().mt(px(8.)).flex().flex_col().gap(px(6.));
        if peers.is_empty() {
            nearby = nearby.child(div().type_small().text_color(theme::text_faint()).child("No nearby PCs with their transfer sheet open."));
        }
        for (ix, peer) in peers.into_iter().enumerate() {
            let picked = self.peer.as_deref() == Some(peer.id.as_str());
            let id = peer.id.clone();
            let name = if peer.label.is_empty() { "A nearby device".to_owned() } else { peer.label.clone() };
            nearby = nearby.child(
                div()
                    .id(("transfer-peer", ix))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(theme::R_CONTROL))
                    .bg(if picked { theme::selected() } else { theme::raised() })
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(glyph("icons/monitor-up.svg", 16., theme::text_soft()))
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .child(div().type_small().text_color(theme::text_faint()).child(peer.os.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_peer(id.clone(), cx))),
            );
        }
        let pin = self.peer.is_some().then(|| {
            div()
                .mt(px(8.))
                .flex()
                .gap(px(8.))
                .when(phone::active(), |row| row.flex_col())
                .child(self.input(&self.pin, window, cx).flex_1().min_w_0())
                .child(self.primary("transfer-pin", "Connect", true, Sheet::join_peer, cx))
        });
        let file = (!old).then(|| {
            link("transfer-file", "Import a transfer file (.tnyt1) instead").mt(px(14.)).on_click(cx.listener(|this, _, _, cx| {
                this.close(cx);
                let (prefs, customized) = (this.shell_prefs.clone(), this.customized);
                this.open(Entry::File { export: false }, prefs, customized, cx);
            }))
        });
        div()
            .mt(px(18.))
            .flex()
            .flex_col()
            .children(scan.map(|scan| div().mb(px(12.)).child(scan)))
            .child(label("Paste a transfer code"))
            .child(paste)
            .child(label("Nearby PCs").mt(px(14.)))
            .child(nearby)
            .children(pin)
            .children(file)
    }

    fn code_face(&self, window: &Window, cx: &Context<Sheet>) -> Div {
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Code, cx))
            .child(self.code_block(cx))
            .child(self.join_block(window, cx))
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)))
    }

    fn starting_face(&self, cx: &Context<Sheet>) -> Div {
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Starting, cx))
            .child(div().mt(px(16.)).flex().justify_center().child(quiet_tile().child(div().text_center().child("Getting a code…"))))
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)))
    }

    fn peer_line(&self) -> Div {
        let peer = self.state.peer.clone().unwrap_or_default();
        let name = if peer.label.is_empty() { "The other device".to_owned() } else { peer.label };
        let (badge, safe) = transport_badge(self.state.transport);
        div()
            .mt(px(12.))
            .p(px(12.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::raised())
            .flex()
            .items_center()
            .gap(px(10.))
            .child(glyph(if peer.mobile { "icons/smartphone.svg" } else { "icons/monitor-up.svg" }, 20., theme::text_soft()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().font_weight(theme::SEMIBOLD).truncate().child(name))
                    .children((!peer.os.is_empty()).then(|| div().type_small().text_color(theme::text_soft()).child(peer.os))),
            )
            .child(pill(badge, if safe { theme::positive() } else { theme::warning() }))
    }

    fn digits_face(&self, cx: &Context<Sheet>) -> Div {
        let approving = self.state.phase == DeviceTransferPhase::Approving;
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Digits, cx))
            .child(self.peer_line())
            .child(div().mt(px(16.)).whitespace_normal().text_color(theme::text_soft()).child("Type this code on your other device to approve the transfer:"))
            .child(
                div()
                    .mt(px(12.))
                    .flex()
                    .justify_center()
                    .font_family(theme::MONO)
                    .text_size(px(36.))
                    .line_height(px(44.))
                    .font_weight(theme::SEMIBOLD)
                    .child(spaced(&self.state.digits)),
            )
            .children(approving.then(|| div().mt(px(10.)).text_center().type_small().text_color(theme::text_soft()).child("Your other device is confirming it's you…")))
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)))
    }

    fn approve_face(&self, window: &Window, cx: &Context<Sheet>) -> Div {
        let relay = self.state.transport == Some(DeviceTransferTransport::Relay);
        let caution = relay.then(|| {
            banner_box(theme::warning()).child(
                "This device is connecting through a relay, not your local network. Approve only if you're setting up the other device yourself, right now. Never approve a code someone sent you.",
            )
        });
        let attempts = (self.state.attempts_left > 0 && self.state.attempts_left < 3).then(|| {
            div().mt(px(6.)).type_small().text_color(theme::warning()).child(format!(
                "That code didn't match. {} {} left.",
                self.state.attempts_left,
                if self.state.attempts_left == 1 { "try" } else { "tries" }
            ))
        });
        let ready = digits_of(self.digits.read(cx).text(), 6).len() == 6;
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Approve, cx))
            .child(self.peer_line())
            .children(caution)
            .child(label("Code shown on the new device").mt(px(14.)))
            .child(self.input(&self.digits, window, cx).mt(px(6.)))
            .children(attempts)
            .child(label("Mode").mt(px(14.)))
            .child(self.mode_picker(cx))
            .child(self.selection_block(cx))
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)).child(self.primary("transfer-approve", "Approve", ready, Sheet::approve, cx)))
    }

    fn mode_picker(&self, cx: &Context<Sheet>) -> Div {
        let note = match self.mode {
            DeviceTransferMode::Add => "Both devices stay signed in.",
            DeviceTransferMode::Move => "This device signs out of what moves, but only after the new device confirms it has everything.",
        };
        div()
            .mt(px(6.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                segmented()
                    .child(segment("transfer-mode-add", "Add a device", self.mode == DeviceTransferMode::Add).on_click(cx.listener(|this, _, _, cx| this.set_mode(DeviceTransferMode::Add, cx))))
                    .child(segment("transfer-mode-move", "Move to the new device", self.mode == DeviceTransferMode::Move).on_click(cx.listener(|this, _, _, cx| this.set_mode(DeviceTransferMode::Move, cx)))),
            )
            .child(div().type_small().whitespace_normal().text_color(theme::text_soft()).child(note))
    }

    /// The scope checkboxes: settings, sounds, shell preferences, curation, each Tiny server and
    /// the history scope, each third-party account this mode can carry.
    fn selection_block(&self, cx: &Context<Sheet>) -> Div {
        let state = &self.state;
        let selection = &self.selection;
        let mut list = div().mt(px(6.)).flex().flex_col().gap(px(2.));
        let settings_detail = if state.settings > 0 { format!("{} settings", state.settings) } else { "Appearance, notifications, privacy and calls".to_owned() };
        list = list.child(check_row("transfer-settings", "Settings", Some(settings_detail), selection.settings, cx.listener(|this, _, _, cx| {
            this.selection.settings = !this.selection.settings;
            cx.notify();
        })));
        let sounds_detail = (state.custom_sounds > 0).then(|| format!("{} custom sounds", state.custom_sounds));
        list = list.child(check_row("transfer-sounds", "Custom sounds", sounds_detail, selection.custom_sounds, cx.listener(|this, _, _, cx| {
            this.selection.custom_sounds = !this.selection.custom_sounds;
            cx.notify();
        })));
        list = list.child(check_row("transfer-shell", "Shell preferences", Some("Pins, trusted links, panes shown".to_owned()), selection.shell_prefs, cx.listener(|this, _, _, cx| {
            this.selection.shell_prefs = !this.selection.shell_prefs;
            cx.notify();
        })));
        list = list.child(check_row("transfer-curation", "Starred & collapsed", Some("Starred conversations and collapsed groups".to_owned()), selection.curation, cx.listener(|this, _, _, cx| {
            this.selection.curation = !this.selection.curation;
            cx.notify();
        })));
        let mut block = div().flex().flex_col().child(label("What to send").mt(px(14.))).child(list);
        if !state.tiny.is_empty() {
            let mut tiny = div().mt(px(6.)).flex().flex_col().gap(px(2.));
            for (ix, item) in state.tiny.iter().enumerate() {
                let origin = item.origin.clone();
                let name = if item.server_name.is_empty() { protocol::join_host(&item.origin) } else { item.server_name.clone() };
                let mut badges = vec![];
                if item.e2ee {
                    badges.push("End-to-end encrypted");
                }
                if item.already_on_new {
                    badges.push("Already on the new device");
                }
                if !item.device_handoff {
                    badges.push("Sign-in button on the new device");
                }
                let detail = if badges.is_empty() { item.origin.clone() } else { format!("{} · {}", item.origin, badges.join(" · ")) };
                tiny = tiny.child(check_row(("transfer-tiny", ix), name, Some(detail), selection.tiny.contains(&item.origin), cx.listener(move |this, _, _, cx| {
                    toggle(&mut this.selection.tiny, &origin);
                    cx.notify();
                })));
            }
            let mut history = segmented();
            for (ix, (words, scope)) in HISTORY_CHOICES.into_iter().enumerate() {
                history = history.child(segment(("transfer-history", ix), words, selection.history == scope).on_click(cx.listener(move |this, _, _, cx| {
                    this.selection.history = scope;
                    cx.notify();
                })));
            }
            let any_e2ee = state.tiny.iter().any(|item| item.e2ee);
            block = block
                .child(label("Tiny servers").mt(px(14.)))
                .child(tiny)
                .children(any_e2ee.then(|| {
                    div()
                        .mt(px(8.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .when(phone::active(), |row| row.flex_col().items_start())
                        .child(div().type_small().text_color(theme::text_soft()).child("Encrypted history"))
                        .child(history)
                }));
        }
        if !state.networks.is_empty() {
            let mut networks = div().mt(px(6.)).flex().flex_col().gap(px(2.));
            for (ix, item) in state.networks.iter().enumerate() {
                let account = item.account.clone();
                let allowed = eligible(item, self.mode);
                let name = network_label(&item.account, &item.label);
                // Greyed out: the network's own reason (Signal links from the phone), else the mode's.
                let detail = if !allowed {
                    item.caveat.clone().or_else(|| {
                        Some(match self.mode {
                            DeviceTransferMode::Add => "Only moves; the new device offers a sign-in".to_owned(),
                            DeviceTransferMode::Move => "Can't be moved; the new device offers a sign-in".to_owned(),
                        })
                    })
                } else {
                    item.caveat.clone()
                };
                let on = allowed && selection.networks.contains(&item.account);
                let row = check_row(("transfer-network", ix), name, detail, on, cx.listener(move |this, _, _, cx| {
                    if allowed {
                        toggle(&mut this.selection.networks, &account);
                        cx.notify();
                    }
                }));
                networks = networks.child(if allowed { row } else { row.opacity(0.5) });
            }
            block = block.child(label("Other accounts").mt(px(14.))).child(networks);
        }
        block
    }

    fn approving_face(&self, cx: &Context<Sheet>) -> Div {
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Approving, cx))
            .child(self.peer_line())
            .child(
                div()
                    .mt(px(20.))
                    .text_center()
                    .whitespace_normal()
                    .child("Confirm on this device (biometrics / PIN)…"),
            )
            .child(div().mt(px(6.)).text_center().type_small().text_color(theme::text_soft()).child("Nothing is sent until you do."))
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)))
    }

    fn progress_face(&self, cx: &Context<Sheet>) -> Div {
        let (done, total) = (self.state.done, self.state.total);
        let words = match (self.state.phase, self.is_old()) {
            (DeviceTransferPhase::Staged | DeviceTransferPhase::Applying, true) => "Waiting for the new device to finish setting up…",
            (DeviceTransferPhase::Applying, false) => "Setting up this device…",
            (_, true) => "Sending to your new device…",
            (_, false) => "Receiving from your other device…",
        };
        let counter = if total > 0 {
            format!("{} of {}", bytes_words(done.min(total)), bytes_words(total))
        } else if done > 0 {
            bytes_words(done)
        } else {
            String::new()
        };
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Progress, cx))
            .child(div().mt(px(16.)).text_color(theme::text_soft()).child(words))
            .child(progress_bar(progress_ratio(done, total)).mt(px(12.)))
            .child(div().mt(px(6.)).type_small().text_color(theme::text_faint()).child(counter))
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)))
    }

    fn policy_choice(&self, policy: DeviceTransferSettingsPolicy, title: &'static str, words: &'static str, cx: &Context<Sheet>) -> Stateful<Div> {
        let on = self.policy == policy;
        div()
            .id(match policy {
                DeviceTransferSettingsPolicy::Apply => "transfer-policy-apply",
                DeviceTransferSettingsPolicy::Merge => "transfer-policy-merge",
                DeviceTransferSettingsPolicy::Skip => "transfer-policy-skip",
            })
            .p(px(10.))
            .rounded(px(theme::R_CONTROL))
            .border_1()
            .border_color(if on { theme::accent() } else { theme::hairline() })
            .bg(if on { theme::selected() } else { theme::raised() })
            .cursor_pointer()
            .flex()
            .flex_col()
            .child(div().font_weight(theme::SEMIBOLD).child(title))
            .child(div().type_small().whitespace_normal().text_color(theme::text_soft()).child(words))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.policy = policy;
                cx.notify();
            }))
    }

    fn staged_face(&self, cx: &Context<Sheet>) -> Div {
        let asks = asks_policy(self.state.conflicts, self.customized);
        let lead = if asks {
            if self.state.conflicts > 0 {
                format!(
                    "Everything arrived and checks out. {} of your settings here differ from the other device's. How should they land?",
                    self.state.conflicts
                )
            } else {
                "Everything arrived and checks out. You've customized this device. How should incoming settings land?".to_owned()
            }
        } else {
            "Everything arrived and checks out. Finish to sign in your accounts and apply your settings.".to_owned()
        };
        let choices = asks.then(|| {
            div()
                .mt(px(12.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(self.policy_choice(DeviceTransferSettingsPolicy::Apply, "Apply all incoming", "Your other device's settings replace these.", cx))
                .child(self.policy_choice(DeviceTransferSettingsPolicy::Merge, "Merge (keep local tweaks)", "Take only what you haven't changed here.", cx))
                .child(self.policy_choice(DeviceTransferSettingsPolicy::Skip, "Skip settings", "Keep this device's settings. Accounts still arrive.", cx))
        });
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Staged, cx))
            .child(div().mt(px(12.)).whitespace_normal().text_color(theme::text_soft()).child(lead))
            .children(choices)
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)).child(self.primary("transfer-apply", if asks { "Finish" } else { "Finish setting up" }, true, Sheet::apply, cx)))
    }

    fn done_face(&self, cx: &Context<Sheet>) -> Div {
        let old = self.is_old();
        let export = matches!(self.entry, Some(Entry::File { export: true }));
        let lead = if export {
            "The transfer file is saved. Move it to the new device and import it there with the same passphrase.".to_owned()
        } else if old && self.state.mode == DeviceTransferMode::Move {
            "Your new device is set up. This device signed out of what arrived there and kept the rest:".to_owned()
        } else if old {
            "Your new device is set up. Both devices stay signed in. Here's what the new device took in:".to_owned()
        } else {
            "This device is set up. Here's what came across:".to_owned()
        };
        let unconfirmed = self.state.unconfirmed_move.then(|| {
            banner_box(theme::warning())
                .child("The connection dropped before the new device confirmed. Nothing was signed out here. Confirm the transfer finished on your new device before signing out here.")
        });
        let mut list = div().mt(px(12.)).flex().flex_col().gap(px(6.));
        // The old device lists what arrived too: what did not is what still needs the new one.
        let rows = checklist(&self.outcomes);
        for (ix, row) in rows.into_iter().enumerate() {
            let network = row.network;
            let action = row.action.map(|words| {
                button(("transfer-follow", ix), ButtonKind::Secondary, words).on_click(cx.listener(move |this, _, _, cx| this.follow_up(network, cx)))
            });
            // Only the new device can act on a follow-up; the old one just reads the list.
            let action = action.filter(|_| !old || export);
            list = list.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(theme::R_CONTROL))
                    .bg(theme::raised())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .child(if row.ok { glyph("icons/check.svg", 18., theme::positive()) } else { glyph("icons/circle-alert.svg", 18., theme::warning()) })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            // Two workspaces of one network differ only past the network's name.
                            .child(div().whitespace_normal().child(row.label))
                            .child(div().type_small().whitespace_normal().text_color(theme::text_soft()).child(row.detail)),
                    )
                    // A phone puts the button under the words, full width, a thumb's height.
                    .children(action.map(|action| if phone::active() { div().w_full().min_h(px(44.)).flex().child(action.w_full().min_h(px(44.))) } else { div().child(action) })),
            );
        }
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Done, cx))
            .child(div().mt(px(12.)).whitespace_normal().text_color(theme::text_soft()).child(lead))
            .children(unconfirmed)
            .child(list)
            .child(footer().child(self.primary("transfer-done", "Done", true, Sheet::close, cx)))
    }

    fn over_face(&self, cx: &Context<Sheet>) -> Div {
        let words = if !self.state.error.is_empty() {
            self.state.error.clone()
        } else if self.state.phase == DeviceTransferPhase::Cancelled {
            "The transfer was cancelled on one of the devices. Nothing was changed.".to_owned()
        } else {
            "The transfer stopped before it finished. Nothing was changed.".to_owned()
        };
        let unconfirmed = self.state.unconfirmed_move.then(|| {
            banner_box(theme::warning()).child("Confirm the transfer finished on your new device before signing out here.")
        });
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::Over, cx))
            .child(div().mt(px(12.)).whitespace_normal().child(words))
            .children(unconfirmed)
            .child(footer().child(self.secondary("transfer-dismiss", "Dismiss", Sheet::close, cx)).child(self.primary("transfer-again", "Try again", true, Sheet::restart, cx)))
    }

    fn file_face(&self, window: &Window, cx: &Context<Sheet>) -> Div {
        let export = matches!(self.entry, Some(Entry::File { export: true }));
        let tabs = segmented()
            .child(segment("transfer-file-export", "Export", export).on_click(cx.listener(|this, _, _, cx| this.switch_file(true, cx))))
            .child(segment("transfer-file-import", "Import", !export).on_click(cx.listener(|this, _, _, cx| this.switch_file(false, cx))));
        let lead = if export {
            "For a device that can't reach this one over your network and has no Tiny server in common. The file carries your settings, sounds and the accounts that can travel, encrypted with a passphrase. Tiny servers arrive as sign-in buttons."
        } else {
            "Choose the .tnyt1 file made on your other device and type its passphrase."
        };
        let browse = (!phone::active()).then(|| button("transfer-browse", ButtonKind::Secondary, "Browse…").on_click(cx.listener(|this, _, _, cx| this.browse(cx))));
        let passphrase = self.passphrase.read(cx).text().to_owned();
        let short = export && !passphrase.is_empty() && !passphrase_ok(&passphrase);
        let ready = !self.path.read(cx).text().trim().is_empty() && if export { passphrase_ok(&passphrase) } else { !passphrase.is_empty() };
        let body = if export {
            div()
                .flex()
                .flex_col()
                .child(label("Mode").mt(px(14.)))
                .child(self.mode_picker(cx))
                .child(self.selection_block(cx))
        } else {
            div().flex().flex_col().child(label("Incoming settings").mt(px(14.))).child(
                div()
                    .mt(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(self.policy_choice(DeviceTransferSettingsPolicy::Apply, "Apply all incoming", "The file's settings replace these.", cx))
                    .child(self.policy_choice(DeviceTransferSettingsPolicy::Merge, "Merge (keep local tweaks)", "Take only what you haven't changed here.", cx))
                    .child(self.policy_choice(DeviceTransferSettingsPolicy::Skip, "Skip settings", "Keep this device's settings.", cx)),
            )
        };
        div()
            .flex()
            .flex_col()
            .child(self.header(Face::File, cx))
            .child(div().mt(px(12.)).child(tabs))
            .child(div().mt(px(10.)).whitespace_normal().text_color(theme::text_soft()).child(lead))
            .child(label("File").mt(px(14.)))
            .child(div().mt(px(6.)).flex().gap(px(8.)).child(self.input(&self.path, window, cx).flex_1().min_w_0()).children(browse))
            .child(label("Passphrase").mt(px(14.)))
            .child(self.input(&self.passphrase, window, cx).mt(px(6.)))
            .children(short.then(|| div().mt(px(6.)).type_small().text_color(theme::warning()).child(format!("At least {PASSPHRASE_MIN} characters."))))
            .child(body)
            .children(self.problem().map(|line| line.mt(px(8.))))
            .child(footer().child(self.cancel("Cancel", cx)).child(self.primary("transfer-file-run", if export { "Save file" } else { "Import" }, ready, Sheet::run_file, cx)))
    }
}

// Pieces.

fn wide<E: Styled>(button: E) -> E {
    if phone::active() {
        button.w_full().h(px(48.)).rounded(px(12.)).text_size(px(tokens::scaled(16.)))
    } else {
        button
    }
}

fn label(words: &'static str) -> Div {
    div().type_micro().text_color(theme::text_faint()).child(words)
}

fn link(id: &'static str, words: &'static str) -> Stateful<Div> {
    div().id(id).flex_none().type_ui().text_color(theme::accent_text()).cursor_pointer().hover(|style| style.underline()).child(words)
}

fn error_line(words: String) -> Div {
    div().type_small().whitespace_normal().text_color(theme::danger()).child(words)
}

fn footer() -> Div {
    if phone::active() {
        return div().mt(px(24.)).w_full().flex().flex_col_reverse().gap(px(10.));
    }
    div().mt(px(22.)).flex().items_center().justify_end().gap(px(8.))
}

fn tall_field(focused: bool, bad: bool) -> Div {
    field(focused)
        .h(px(if phone::active() { 52. } else { FIELD_H }))
        .px(px(12.))
        .type_body()
        .bg(theme::over(theme::field(), theme::overlay()))
        .when(bad && !focused, |field| field.border_color(theme::danger()))
}

fn quiet_tile() -> Div {
    div()
        .flex_none()
        .size(px(232.))
        .rounded(px(14.))
        .bg(theme::raised())
        .p(px(24.))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .text_color(theme::text_soft())
}

fn pill(words: &'static str, color: Rgba) -> Div {
    div()
        .flex_none()
        .h(px(22.))
        .px(px(8.))
        .rounded(px(11.))
        .border_1()
        .border_color(color)
        .flex()
        .items_center()
        .type_small()
        .font_weight(theme::SEMIBOLD)
        .text_color(color)
        .child(words)
}

fn banner_box(color: Rgba) -> Div {
    div()
        .mt(px(12.))
        .p(px(10.))
        .rounded(px(theme::R_CONTROL))
        .border_1()
        .border_color(color)
        .bg(theme::raised())
        .type_small()
        .whitespace_normal()
        .text_color(theme::text())
}

fn progress_bar(ratio: Option<f32>) -> Div {
    let fill = div().h_full().rounded(px(3.)).bg(theme::accent());
    let fill = match ratio {
        Some(ratio) => fill.w(relative(ratio)),
        None => fill.w(relative(0.15)),
    };
    div().w_full().h(px(6.)).rounded(px(3.)).bg(theme::hover()).child(fill)
}

/// A checkbox row: the box, the words, a line under them. The whole row is the target.
fn check_row(
    id: impl Into<gpui::ElementId>,
    title: impl Into<SharedString>,
    detail: Option<String>,
    on: bool,
    act: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let boxed = div()
        .flex_none()
        .size(px(18.))
        .rounded(px(4.))
        .border_1()
        .border_color(if on { theme::accent() } else { theme::border_strong() })
        .bg(if on { theme::accent() } else { theme::field() })
        .flex()
        .items_center()
        .justify_center()
        .children(on.then(|| glyph("icons/check.svg", 14., theme::on_accent())));
    div()
        .id(id)
        .px(px(8.))
        .py(px(6.))
        .when(phone::active(), |row| row.min_h(px(44.)))
        .rounded(px(theme::R_CONTROL))
        .cursor_pointer()
        .hover(|style| style.bg(theme::hover()))
        .flex()
        .items_center()
        .gap(px(10.))
        .child(boxed)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().when(phone::active(), |title| title.whitespace_normal()).when(!phone::active(), |title| title.truncate()).child(title.into()))
                .children(detail.map(|detail| div().type_small().whitespace_normal().text_color(theme::text_soft()).child(detail))),
        )
        .on_click(act)
}

fn network_label(account: &AccountKey, label: &str) -> String {
    let name = match account.network {
        Network::Teams => "Microsoft Teams",
        other => other.label(),
    };
    if label.is_empty() {
        name.to_owned()
    } else {
        format!("{name} · {label}")
    }
}

/// "123 456": six digits in two groups, easier to read across a room.
fn spaced(digits: &str) -> String {
    if digits.len() == 6 && digits.is_ascii() {
        format!("{} {}", &digits[..3], &digits[3..])
    } else {
        digits.to_owned()
    }
}

fn panel() -> Div {
    div()
        .w(px(480.))
        .max_w_full()
        .p(px(20.))
        .rounded(px(theme::R_MODAL))
        .bg(theme::overlay())
        .border_1()
        .border_color(theme::overlay_edge())
        .shadow(theme::shadow_modal())
        .font_family(theme::FONT)
        .type_ui()
        .text_color(theme::text())
        .occlude()
}

fn page(body: Div) -> Div {
    let bottom = tokens::safe_bottom().max(tokens::keyboard()) + 24.;
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .bg(theme::canvas())
        .font_family(theme::FONT)
        .text_size(px(tokens::scaled(16.)))
        .line_height(px(tokens::scaled(22.)))
        .text_color(theme::text())
        .occlude()
        .flex()
        .flex_col()
        .pt(px(tokens::safe_top() + 12.))
        .child(
            div().id("transfer-page").flex_1().min_h_0().overflow_y_scroll().child(
                div()
                    .pl(px(tokens::GUTTER + tokens::safe_left()))
                    .pr(px(tokens::GUTTER + tokens::safe_right()))
                    .pb(px(bottom))
                    .flex()
                    .flex_col()
                    .child(body),
            ),
        )
}

impl Render for Sheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Sheet>) -> impl IntoElement {
        let Some(entry) = self.entry else {
            return div();
        };
        let face = face_of(entry, &self.state, self.file_done);
        if std::mem::take(&mut self.refocus) {
            if self.before.is_none() && !self.focus.contains_focused(window, cx) {
                self.before = window.focused(cx);
            }
            let target = self.target(face, cx);
            window.defer(cx, move |window, cx| window.focus(&target, cx));
        }
        let body = match face {
            Face::Starting => self.starting_face(cx),
            Face::Code => self.code_face(window, cx),
            Face::Digits => self.digits_face(cx),
            Face::Approve => self.approve_face(window, cx),
            Face::Approving => self.approving_face(cx),
            Face::Progress => self.progress_face(cx),
            Face::Staged => self.staged_face(cx),
            Face::Done => self.done_face(cx),
            Face::Over => self.over_face(cx),
            Face::File => self.file_face(window, cx),
        };
        let root = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .track_focus(&self.focus)
            .key_context("Transfer")
            .on_action(cx.listener(|this, _: &super::CloseTop, _, cx| this.close(cx)));
        if phone::active() {
            return root.child(fade_in("transfer-page-in", 160, page(body)));
        }
        let max_h = (f32::from(window.viewport_size().height) - 32.).max(240.);
        root.child(scrim()).child(
            div().absolute().top_0().left_0().size_full().p(px(16.)).flex().items_center().justify_center().child(fade_in(
                "transfer-sheet",
                160,
                panel().id("transfer-panel-scroll").max_h(px(max_h)).overflow_y_scroll().child(body),
            )),
        )
    }
}

// The lab's proof.

/// base64url without padding, for a made-up transfer code.
fn base64url(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(LETTERS[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// A transfer code laid out as `e2ee::transfer` writes it (spec §3.1): version, flags, session
/// id, a compressed P-256 key, the secret, two LAN addresses and a relay URL. The bytes are
/// made up; the length and shape are a real one's.
pub(super) fn sample_code() -> String {
    let mut payload = vec![1u8, 0b11];
    payload.extend((0..16u8).map(|i| i.wrapping_mul(17)));
    payload.push(0x02);
    payload.extend((0..32u8).map(|i| i.wrapping_mul(29) ^ 0x5a));
    payload.extend((0..16u8).map(|i| i.wrapping_mul(53) ^ 0xa5));
    payload.push(2);
    payload.extend([4, 192, 168, 1, 23, 0xc3, 0x50]);
    payload.extend([4, 10, 0, 0, 7, 0xc3, 0x51]);
    let relay = b"https://tiny.example.org/v1/transfer/Zm9vYmFyYmF6cXV4";
    payload.extend((relay.len() as u16).to_be_bytes());
    payload.extend(relay);
    format!("tiny-transfer-1.{}", base64url(&payload))
}

/// The lab's device-transfer driver: the shell's half of a transfer, with no window and no chatd.
/// Portable shell preferences travel without geometry or the screen lock and merge or overwrite
/// as asked, `text_step` only between desktops; a real-sized transfer code draws as a QR code a
/// phone reads back; the approval's selection, mode switch, badges, the staged policy and the
/// post-transfer checklist decide as designed.
pub fn prove_device_transfer() -> Result<(), String> {
    use super::app::prefs::Prefs;
    use protocol::{DeviceTransferTinyItem, Key};

    // Shell preferences.
    let source = Prefs {
        pins: vec![Key { network: Network::Slack, account: "T1".into(), id: "C1".into() }],
        frame: Some((10., 20., 900., 700.)),
        autoplay: super::anim::Autoplay::Hover,
        tiny_members: false,
        details_channels: true,
        details_directs: true,
        text_step: 2,
        ..Prefs::default()
    };
    let portable = source.export_portable();
    if portable.text_step != Some(2) {
        return Err("a desktop export did not carry text_step".into());
    }
    if portable.clone().for_target(false).text_step.is_some() {
        return Err("an export for a phone kept the desktop-only text_step".into());
    }
    let wire = serde_json::to_string(&portable).map_err(|e| e.to_string())?;
    if wire.contains("frame") || wire.contains("lock") || wire.contains("sidebar") {
        return Err(format!("portable shell preferences carried device-local geometry or the lock: {wire}"));
    }
    for overwrite in [true, false] {
        let mut target = Prefs { frame: Some((50., 60., 1000., 800.)), sidebar: 333., ..Prefs::default() };
        target.lock.on_screen_lock = true;
        let lock = target.lock.clone();
        target.apply_portable(&portable, overwrite);
        if target.frame != Some((50., 60., 1000., 800.)) || target.sidebar != 333. || target.lock != lock {
            return Err("applying portable preferences touched geometry or the screen lock".into());
        }
        if target.pins != source.pins || target.autoplay != source.autoplay || target.tiny_members || target.text_step != 2 {
            return Err(format!("portable preferences did not land on a fresh target (overwrite {overwrite})"));
        }
    }
    let mut tweaked = Prefs { autoplay: super::anim::Autoplay::Never, pins: vec![Key { network: Network::Discord, account: "1".into(), id: "9".into() }], ..Prefs::default() };
    tweaked.apply_portable(&portable, false);
    if tweaked.autoplay != super::anim::Autoplay::Never || tweaked.pins.len() != 2 {
        return Err("merge overwrote a local tweak or dropped a pin".into());
    }
    tweaked.apply_portable(&portable, true);
    if tweaked.autoplay != source.autoplay || tweaked.pins != source.pins {
        return Err("overwrite did not replace local tweaks".into());
    }
    let was_phone = phone::active();
    phone::set_active(true);
    let mut on_phone = Prefs::default();
    on_phone.apply_portable(&portable, true);
    let phone_export = source.export_portable();
    phone::set_active(was_phone);
    if on_phone.text_step != Prefs::default().text_step || phone_export.text_step.is_some() {
        return Err("a phone took or sent the desktop-only text_step".into());
    }

    // The code, as a QR a phone reads.
    let code = sample_code();
    if !(code.len() > 120 && code.len() < 260) {
        return Err(format!("the sample transfer code is {} characters, not a real one's size", code.len()));
    }
    let drawn = qr::encode(code.as_bytes()).ok_or("the transfer code did not fit a QR code")?;
    let version = (drawn.size() - 17) / 4;
    if !(5..=10).contains(&version) {
        return Err(format!("the transfer code drew as QR version {version}, not 5 to 10"));
    }
    let grid: Vec<bool> = (0..drawn.size() * drawn.size()).map(|at| drawn.dark(at % drawn.size(), at / drawn.size())).collect();
    if qr::read::modules(&grid, drawn.size()).as_deref() != Some(code.as_bytes()) {
        return Err("the QR modules did not read back as the transfer code".into());
    }
    let scale = 4usize;
    let side = (drawn.size() + 8) * scale;
    let mut pixels = vec![235u8; side * side];
    for y in 0..side {
        for x in 0..side {
            let (mx, my) = ((x / scale).wrapping_sub(4), (y / scale).wrapping_sub(4));
            if drawn.dark(mx, my) {
                pixels[y * side + x] = 20;
            }
        }
    }
    if qr::read::luma(&pixels, side, side, side).as_deref() != Some(code.as_bytes()) {
        return Err("a picture of the QR code did not read back as the transfer code".into());
    }
    if pasted_code(&format!("  \"{code}\"\n")).as_deref() != Some(code.as_str()) || pasted_code("tiny-link-1.abc").is_some() {
        return Err("a pasted code was not trimmed to the code, or a link code passed".into());
    }

    // The approval.
    let discord = AccountKey { network: Network::Discord, account: "1".into() };
    let slack = AccountKey { network: Network::Slack, account: "T1".into() };
    let messages = AccountKey { network: Network::Messages, account: "m".into() };
    let telegram = AccountKey { network: Network::Telegram, account: "t".into() };
    let state = DeviceTransferState {
        phase: DeviceTransferPhase::Confirm,
        role: Some(DeviceTransferRole::Old),
        transport: Some(DeviceTransferTransport::Relay),
        tiny: vec![
            DeviceTransferTinyItem { origin: "https://a.example".into(), e2ee: true, device_handoff: true, ..Default::default() },
            DeviceTransferTinyItem { origin: "https://b.example".into(), already_on_new: true, ..Default::default() },
        ],
        networks: vec![
            DeviceTransferNetworkItem { account: discord.clone(), label: String::new(), add: true, move_: true, caveat: None },
            DeviceTransferNetworkItem { account: slack.clone(), label: String::new(), add: true, move_: true, caveat: Some("Slack may sign out one device".into()) },
            DeviceTransferNetworkItem { account: messages.clone(), label: String::new(), add: false, move_: true, caveat: None },
            DeviceTransferNetworkItem { account: telegram.clone(), label: String::new(), add: true, move_: true, caveat: Some("it may ask for your two-step password".into()) },
        ],
        settings: 40,
        custom_sounds: 2,
        ..Default::default()
    };
    if face_of(Entry::Offer, &state, false) != Face::Approve || face_of(Entry::Receive, &DeviceTransferState { role: Some(DeviceTransferRole::New), ..state.clone() }, false) != Face::Digits {
        return Err("the confirm phase did not draw the approval on the old device and the digits on the new".into());
    }
    let mut selection = seed_selection(&state, DeviceTransferMode::Add);
    // Telegram's caveat is a heads-up, not an opt-in: it starts ticked. Slack in Add mode does not.
    if selection.tiny != ["https://a.example"] || selection.networks != [discord.clone(), telegram.clone()] || selection.history != DeviceTransferHistoryScope::All || !selection.settings {
        return Err(format!("the approval did not start with what can go: {selection:?}"));
    }
    toggle(&mut selection.networks, &slack);
    selection.history = DeviceTransferHistoryScope::Days(30);
    let mut moving = selection.clone();
    toggle(&mut moving.networks, &messages);
    keep_eligible(&mut moving, &state, DeviceTransferMode::Move);
    if moving.networks.len() != 4 {
        return Err("Move mode dropped an account that can move".into());
    }
    keep_eligible(&mut moving, &state, DeviceTransferMode::Add);
    if moving.networks.contains(&messages) {
        return Err("switching back to Add kept an account that only moves".into());
    }
    let request = Request::TransferApprove { digits: digits_of("012 345", 6), mode: DeviceTransferMode::Add, selection: selection.clone() };
    let text = serde_json::to_string(&request).map_err(|e| e.to_string())?;
    if !text.contains("\"days:30\"") || !text.contains("\"012345\"") {
        return Err(format!("the approval went out wrong: {text}"));
    }
    if transport_badge(Some(DeviceTransferTransport::Lan)) != ("Local network", true) || transport_badge(Some(DeviceTransferTransport::Relay)) != ("Remote relay", false) {
        return Err("the transport badge did not tell a local connection from a relay".into());
    }
    if remaining_words(1_000_300, 1_000_001) != "Expires in 4:59" || remaining_words(5, 10) != "This code has expired." {
        return Err("the code's countdown read wrong".into());
    }
    if passphrase_ok("short") || !passphrase_ok("correct horse") || progress_ratio(50, 200) != Some(0.25) || progress_ratio(1, 0).is_some() {
        return Err("passphrase or progress checks read wrong".into());
    }

    // The new device's end.
    if asks_policy(0, false) || default_policy(0, false) != DeviceTransferSettingsPolicy::Apply || default_policy(3, false) != DeviceTransferSettingsPolicy::Merge || !asks_policy(0, true) {
        return Err("a fresh install was asked about settings, or a customized one was not".into());
    }
    if overwrite_for(DeviceTransferSettingsPolicy::Apply) != Some(true) || overwrite_for(DeviceTransferSettingsPolicy::Merge) != Some(false) || overwrite_for(DeviceTransferSettingsPolicy::Skip).is_some() {
        return Err("the settings policy did not map to overwrite, merge and skip".into());
    }
    let outcomes = vec![
        DeviceTransferOutcome { network: Network::Tiny, account: "https://a.example".into(), label: "a".into(), ok: true, follow_up: None, detail: String::new() },
        DeviceTransferOutcome { network: Network::Signal, account: "+1".into(), label: String::new(), ok: false, follow_up: Some(DeviceTransferFollowUp::LinkFromPhone), detail: "Link from your primary Signal phone".into() },
        DeviceTransferOutcome { network: Network::Telegram, account: "7".into(), label: "me".into(), ok: false, follow_up: Some(DeviceTransferFollowUp::TelegramPassword), detail: String::new() },
        DeviceTransferOutcome { network: Network::Tiny, account: "https://b.example".into(), label: String::new(), ok: true, follow_up: Some(DeviceTransferFollowUp::E2eeLink), detail: String::new() },
    ];
    let rows = checklist(&outcomes);
    if rows.len() != 4 || rows.iter().take(3).any(|row| row.ok) || !rows[3].ok {
        return Err("the checklist did not put what needs the person first".into());
    }
    let actions: Vec<_> = rows.iter().filter_map(|row| row.action.map(|a| (row.network, a))).collect();
    if actions != [(Network::Signal, "Link from phone"), (Network::Telegram, "Enter password"), (Network::Tiny, "Finish encryption")] {
        return Err(format!("the checklist's buttons were wrong: {actions:?}"));
    }
    if face_of(Entry::Receive, &DeviceTransferState { phase: DeviceTransferPhase::Staged, role: Some(DeviceTransferRole::New), ..Default::default() }, false) != Face::Staged
        || face_of(Entry::Offer, &DeviceTransferState { phase: DeviceTransferPhase::Staged, role: Some(DeviceTransferRole::Old), ..Default::default() }, false) != Face::Progress
        || face_of(Entry::File { export: false }, &DeviceTransferState::default(), true) != Face::Done
        || face_of(Entry::File { export: true }, &DeviceTransferState::default(), false) != Face::File
        || face_of(Entry::Offer, &DeviceTransferState { phase: DeviceTransferPhase::Failed, ..Default::default() }, false) != Face::Over
    {
        return Err("a phase drew the wrong face".into());
    }
    let debug = format!("{:?}", DeviceTransferState { code: code.clone(), pin: "424242".into(), digits: "135790".into(), ..Default::default() });
    if debug.contains(&code) || debug.contains("424242") || debug.contains("135790") {
        return Err("the transfer state's Debug showed a code, PIN or digits".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_transfer_proof_passes() {
        assert_eq!(prove_device_transfer(), Ok(()));
    }

    #[test]
    fn a_sample_code_is_valid_base64url() {
        let code = sample_code();
        let body = code.strip_prefix("tiny-transfer-1.").unwrap();
        assert!(body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_eq!(base64url(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64url(b"fo"), "Zm8");
    }

    #[test]
    fn digits_and_spacing() {
        assert_eq!(digits_of("12a 34-5678", 6), "123456");
        assert_eq!(spaced("123456"), "123 456");
        assert_eq!(spaced("12"), "12");
    }
}
