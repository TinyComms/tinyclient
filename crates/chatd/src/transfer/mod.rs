//! Moving or adding a whole client to another device (`tiny-transfer-1`), the part with
//! sockets, files, a keychain and a person. The design is
//! `docs/superpowers/specs/2026-11-29-device-transfer-design.md`; the cryptography and the wire
//! messages are `e2ee::transfer`'s.
//!
//! * [`lan`]: the direct TCP connection on the local network, its frames and its bulk streams.
//! * [`discovery`]: the UDP beacon a device with its transfer sheet open sends, and the scan for
//!   one; paired by a six-digit PIN through SPAKE2.
//! * [`relay`]: a Tiny server's blind rendezvous mailbox, and the Tiny routes a transfer uses
//!   (`/v1/capabilities`, the device handoff, the device registration).
//! * [`bundle`]: the old device's half: the offer, the six digits, the approval, the payload,
//!   and in Move mode the sign-out once the new device committed.
//! * [`apply`]: the new device's half: the keys it makes, the staging directory everything is
//!   checked in, and the smart additive merge into the live stores. Also the offline `TNYT1` file.
//! * [`prove`]: the headless proof of all of it against a mock Tiny server.
//!
//! One transfer at a time. Its state is [`DeviceTransferState`], told to every window as
//! `Change::Transfer`. Everything this device holds of the other one (its keys, its sockets) is
//! dropped when the transfer ends, and nothing secret is ever logged.

pub mod apply;
pub mod bundle;
pub mod discovery;
pub mod lan;
pub mod prove;
pub mod relay;

pub use prove::{prove_device_transfer, prove_device_transfer_accounts};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use e2ee::identity::Trust;
use e2ee::link::{ApproveSigner, Scope};
use e2ee::transfer::{
    self as wire, ArchiveTransferRef, SecretString, TelegramHandoffOutcome, TransferChannel, TransferCode, TransferPending,
    TransferRole, TransferWire,
};
use protocol::settings::Setting;
use protocol::{
    AccountKey, DeviceTransferHistoryScope, DeviceTransferMode, DeviceTransferPhase, DeviceTransferRole, DeviceTransferSelection,
    DeviceTransferSettingsPolicy, DeviceTransferState, DeviceTransferTransport, ErrorCode, Key, LanPeer, Network, PortableShellPrefs,
    Request, Response,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use e2ee::Zeroizing;

/// The bulk stream that carries the payload itself, when a relay's message budget cannot.
pub(crate) const PAYLOAD_STREAM: u32 = 0;
/// What this build's new device understands, sent in `HelloNew`.
pub(crate) const CAPABILITIES: [&str; 3] = ["bulk_lan", "relay_blob", "telegram_login_token"];
/// How long a peer may take for one step that needs no person (a key, an answer).
pub(crate) const STEP: Duration = Duration::from_secs(60);
/// How long the person may take on a step of theirs (the digits, an approval, applying).
pub(crate) const PERSON: Duration = Duration::from_secs(10 * 60);
/// The most custom sounds a transfer carries (`settings::CUSTOM_SOUND_LIMIT`).
pub(crate) const MAX_SOUNDS: usize = protocol::settings::CUSTOM_SOUND_LIMIT;
/// The largest custom sound file a transfer carries.
pub(crate) const MAX_SOUND_BYTES: u64 = 8 * 1024 * 1024;
/// The largest history archive one Tiny server sends (its `e2ee_link_archive_max` may say less).
pub(crate) const MAX_ARCHIVE_BYTES: u64 = 96 * 1024 * 1024;
/// The most settings rows a payload carries.
pub(crate) const MAX_SETTINGS: usize = 4096;
/// The most starred conversations or collapsed groups a payload carries.
pub(crate) const MAX_CURATION: usize = 4096;

// ---------------------------------------------------------------------------------------------
// What a transfer needs of the rest of chatd.

/// One Tiny server this device is signed in to. The token never leaves this process except, in
/// Move mode on a server without `device_handoff`, inside the encrypted channel.
#[derive(Clone)]
pub struct TinyAccount {
    pub origin: String,
    pub user_id: String,
    pub token: SecretString,
    pub display_name: String,
    pub role: String,
    /// This device has end-to-end encryption keys for this account.
    pub e2ee: bool,
}

impl std::fmt::Debug for TinyAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TinyAccount").field("origin", &self.origin).field("e2ee", &self.e2ee).finish_non_exhaustive()
    }
}

/// One account of another network, with its own part of the stored session.
#[derive(Clone)]
pub struct NetworkAccount {
    pub account: AccountKey,
    pub label: String,
    pub session: SecretString,
}

/// Each account of one network's stored session, with the session it travels as: the stored
/// shape with every other account taken out. That is what `adopt` and each network's `combine`
/// read on the new device; the per-account split of `adapters::accounts` is the adapter's own
/// (a Teams tenant in it is not a `tenants` list, and two Slack splits do not fold).
pub(crate) fn own_sessions(network: Network, session: &str) -> Vec<NetworkAccount> {
    let signed = crate::adapters::accounts(network, session).unwrap_or_default();
    signed
        .iter()
        .filter_map(|one| {
            let own = signed
                .iter()
                .filter(|other| other.account != one.account)
                .try_fold(session.to_owned(), |left, other| crate::adapters::without(network, &left, &other.account))?;
            Some(NetworkAccount { account: AccountKey { network, account: one.account.clone() }, label: one.name.clone(), session: SecretString::new(own) })
        })
        .collect()
}

/// A fresh end-to-end encryption device the new device made for one Tiny server, before it has
/// a session there. Its private key stays in this device's own state; only the public half and
/// the MLS key packages (public) go anywhere.
pub struct NewTinyDevice {
    pub device_id: String,
    pub signature_key: Vec<u8>,
    /// The keychain secrets of the device's state (`adapters::tiny::e2ee::Secrets`), kept with
    /// the session once there is one.
    pub secrets: Option<serde_json::Value>,
    pub key_packages: Vec<Vec<u8>>,
    pub last_resort: Vec<u8>,
}

/// The old device's approval of a new device's key.
pub struct CrossSigned {
    pub signature: Vec<u8>,
    pub signer: ApproveSigner,
}

/// A history archive the old device packed (`e2ee::archive`), in a file.
pub struct PackedHistory {
    pub key: Zeroizing<[u8; 32]>,
    pub bytes: u64,
    pub sha256: [u8; 32],
    pub chunks: u64,
    pub public_trust: Option<Trust>,
}

/// How the old device lets go of an account once the new device committed (Move mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retire {
    /// End the session on the network (Telegram's `auth.logOut`, Tiny's `DELETE /v1/session`).
    SignOut,
    /// Forget it here only: the session moved and must keep working on the new device.
    ForgetLocally,
}

/// Everything a transfer does outside its own sockets and files. chatd's is
/// `server::TransferHost`; the proof and the tests run two in-memory ones side by side.
pub trait Host: Send + Sync {
    /// Where `sounds/` and `transfer-staging/` live.
    fn support_dir(&self) -> PathBuf;
    fn device_label(&self) -> String;
    fn os(&self) -> String;
    fn mobile(&self) -> bool;
    /// Every stored setting (the version row left out).
    fn settings(&self) -> Vec<Setting>;
    fn set_setting(&self, scope: &str, key: &str, value: &str) -> Result<(), String>;
    fn starred(&self) -> Vec<Key>;
    fn collapsed(&self) -> Vec<(Key, String)>;
    /// Stars and collapses what is cached now. Answers how many rows changed.
    fn apply_curation(&self, starred: &[Key], collapsed: &[(Key, String)]) -> usize;
    fn tiny_accounts(&self) -> Vec<TinyAccount>;
    /// Every signed-in account of the other networks.
    fn network_accounts(&self) -> Vec<NetworkAccount>;
    /// Keeps a session (merged into what this device has) and starts its accounts.
    fn adopt(&self, network: Network, session: &str) -> Result<Vec<AccountKey>, String>;
    fn retire(&self, account: &AccountKey, how: Retire);
    /// The platform's owner approval (Windows Hello, Touch ID, ...), with the same Linux policy
    /// as linking a device.
    fn approve(&self, reason: &str, cancelled: &dyn Fn() -> bool) -> Result<(), String>;
    fn tiny_new_device(&self, user_id: &str) -> Result<NewTinyDevice, String>;
    fn tiny_cross_sign(&self, account: &TinyAccount, device_id: &str, signature_key: &[u8]) -> Result<CrossSigned, String>;
    fn tiny_pack_history(&self, account: &TinyAccount, scope: Scope, link_id: &[u8], out: &Path) -> Result<PackedHistory, String>;
    /// Merges an archive into the account the session `saved` names. Answers how many messages
    /// were added.
    fn tiny_merge_history(&self, saved: &str, key: &[u8; 32], link_id: &[u8], archive: &Path, signer: &ApproveSigner)
        -> Result<u64, String>;
    /// Revokes this device's own end-to-end encryption device on the server (Move mode).
    fn tiny_retire_device(&self, account: &TinyAccount);
    /// The new device registered: check the person's own devices again now, so the sibling
    /// joins this device's groups at once rather than at the next sync.
    fn tiny_new_sibling(&self, account: &TinyAccount);
    /// Call safety-number verifications (`verified.json`) of one Tiny account.
    fn tiny_verified(&self, user_id: &str) -> BTreeMap<String, String>;
    fn tiny_merge_verified(&self, user_id: &str, verified: &BTreeMap<String, String>) -> usize;
    /// New device: a Telegram login token (`auth.exportLoginToken`) from a sign-in this starts.
    fn telegram_export_token(&self) -> Result<Option<Vec<u8>>, String>;
    /// Old device: `auth.acceptLoginToken` on the account's own session.
    fn telegram_accept_token(&self, account: &AccountKey, token: &[u8]) -> Result<TelegramHandoffOutcome, String>;
}

/// Where a state change goes: `Change::Transfer` in chatd.
pub type Publish = Arc<dyn Fn(&DeviceTransferState) + Send + Sync>;

/// What a manager may do with the network, for chatd (everything) and for the proof (loopback).
#[derive(Clone, Debug)]
pub struct Options {
    /// Listen for a direct LAN connection.
    pub lan: bool,
    /// The LAN addresses a code names. `None`: this machine's own (`lan::local_ips`).
    pub lan_ips: Option<Vec<IpAddr>>,
    /// Addresses added to a code after the real ones (the proof adds a dead one).
    pub extra_lan: Vec<SocketAddr>,
    /// Open a relay mailbox on a Tiny server that has one.
    pub relay: bool,
    /// The beacon's UDP port.
    pub discovery_port: u16,
    /// Send beacons while waiting.
    pub discovery: bool,
    /// Send the payload in the bulk streams even when it fits a message (the proof uses this to
    /// exercise what a full relay mailbox does).
    pub spill_payload: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { lan: true, lan_ips: None, extra_lan: Vec::new(), relay: true, discovery_port: discovery::PORT, discovery: true, spill_payload: false }
    }
}

// ---------------------------------------------------------------------------------------------
// Small helpers.

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub(crate) fn unb64(text: &str) -> Option<Vec<u8>> {
    STANDARD.decode(text.trim()).ok()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A PKCE pair: the verifier (43 base64url characters of 32 random bytes) stays on the new
/// device; the challenge (base64url of SHA-256 of the verifier's text) goes to the old one.
pub(crate) fn pkce() -> Result<(Zeroizing<String>, String), String> {
    let mut raw = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *raw).map_err(|_| "No randomness is available.".to_owned())?;
    let verifier = Zeroizing::new(URL_SAFE_NO_PAD.encode(*raw));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}

pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

/// The network's stored word (`tiny`, `discord`, ...).
pub(crate) fn network_word(network: Network) -> String {
    match serde_json::to_value(network) {
        Ok(serde_json::Value::String(word)) => word,
        _ => String::new(),
    }
}

pub(crate) fn network_of(word: &str) -> Option<Network> {
    serde_json::from_value(serde_json::Value::String(word.to_owned())).ok()
}

pub(crate) fn e2ee_words(err: e2ee::Error) -> String {
    match err {
        e2ee::Error::Authentication => "The other device's message did not check out, so the transfer was stopped.".to_owned(),
        e2ee::Error::UnsupportedVersion => "The other device runs a different version of Tiny. Update both and try again.".to_owned(),
        other => format!("The transfer was stopped: {other}"),
    }
}

pub(crate) fn scope_of(history: DeviceTransferHistoryScope) -> Scope {
    match history {
        DeviceTransferHistoryScope::None => Scope::None,
        DeviceTransferHistoryScope::Days(days) => Scope::Days(days),
        DeviceTransferHistoryScope::All => Scope::All,
    }
}

pub(crate) fn wire_mode(mode: DeviceTransferMode) -> wire::TransferMode {
    match mode {
        DeviceTransferMode::Add => wire::TransferMode::Add,
        DeviceTransferMode::Move => wire::TransferMode::Move,
    }
}

pub(crate) fn ipc_mode(mode: wire::TransferMode) -> DeviceTransferMode {
    match mode {
        wire::TransferMode::Add => DeviceTransferMode::Add,
        wire::TransferMode::Move => DeviceTransferMode::Move,
    }
}

pub(crate) fn wire_policy(policy: DeviceTransferSettingsPolicy) -> wire::SettingsPolicy {
    match policy {
        DeviceTransferSettingsPolicy::Apply => wire::SettingsPolicy::Apply,
        DeviceTransferSettingsPolicy::Merge => wire::SettingsPolicy::Merge,
        DeviceTransferSettingsPolicy::Skip => wire::SettingsPolicy::Skip,
    }
}

/// A ref for a stream the old device sealed or packed.
pub(crate) fn stream_ref(stream_id: u32, key: &[u8], bytes: u64, sha256: &[u8; 32], chunks: u64) -> ArchiveTransferRef {
    ArchiveTransferRef { stream_id, key: SecretString::new(b64(key)), bytes, sha256: b64(sha256), chunks }
}

/// What a bulk stream must be, read back from its ref.
#[derive(Clone)]
pub(crate) struct BulkSpec {
    pub stream_id: u32,
    pub bytes: u64,
    pub sha256: [u8; 32],
}

impl BulkSpec {
    pub(crate) fn of(stream: &ArchiveTransferRef, most: u64) -> Result<BulkSpec, String> {
        let sha256: [u8; 32] = unb64(&stream.sha256)
            .and_then(|sum| sum.try_into().ok())
            .ok_or_else(|| "A file in the transfer has no readable checksum.".to_owned())?;
        if stream.bytes == 0 || stream.bytes > most {
            return Err("A file in the transfer is larger than this device takes.".to_owned());
        }
        Ok(BulkSpec { stream_id: stream.stream_id, bytes: stream.bytes, sha256 })
    }

    /// Where it lands in a staging directory.
    pub(crate) fn path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("stream-{}.bin", self.stream_id))
    }
}

/// A bulk stream the old device sends, from a file.
#[derive(Clone)]
pub(crate) struct BulkFile {
    pub stream_id: u32,
    pub path: PathBuf,
    pub bytes: u64,
}

// ---------------------------------------------------------------------------------------------
// The link: a LAN connection or a relay mailbox, with the channel's messages on it.

/// One way the two devices talk once they agreed keys.
pub(crate) trait Link: Send {
    fn transport(&self) -> DeviceTransferTransport;
    fn send(&mut self, channel: &mut TransferChannel, message: &TransferWire) -> Result<(), String>;
    /// The next whole message, or `None` once `wait` passed without one.
    fn recv(&mut self, channel: &mut TransferChannel, wait: Duration) -> Result<Option<TransferWire>, String>;
    /// Whether a control message of this many bytes still fits (a relay keeps few messages).
    fn fits(&self, plaintext: usize) -> bool;
    /// The payload message and the bulk streams after it, in the order this transport needs (a
    /// relay's blob is uploaded before the message that names it).
    fn deliver(&mut self, channel: &mut TransferChannel, control: &TransferWire, bulk: &[BulkFile], moved: &dyn Fn(u64))
        -> Result<(), String>;
    /// The bulk streams `specs` names, in order, each into `spec.path(dir)`, each checked.
    fn receive_bulk(&mut self, specs: &[BulkSpec], dir: &Path, moved: &dyn Fn(u64)) -> Result<(), String>;
    /// After this device's last message: give the other device time to read it before
    /// [`Link::close`] takes it away (a relay mailbox is deleted with what is in it).
    fn linger(&mut self) {}
    /// Ends it: closes the socket, deletes the mailbox.
    fn close(&mut self);
}

/// Waits for the next message, `total` at most, checking `stop` about every second.
pub(crate) fn next_message(
    link: &mut dyn Link,
    channel: &mut TransferChannel,
    total: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<TransferWire, String> {
    let deadline = Instant::now() + total;
    loop {
        if stop() {
            return Err(STOPPED.to_owned());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("The other device stopped answering.".to_owned());
        }
        if let Some(message) = link.recv(channel, left.min(Duration::from_secs(1)))? {
            if let TransferWire::Abort { reason } = &message {
                let reason: String = reason.chars().filter(|c| !c.is_control()).take(200).collect();
                return Err(if reason.is_empty() { "The other device stopped the transfer.".to_owned() } else { format!("The other device stopped the transfer: {reason}") });
            }
            return Ok(message);
        }
    }
}

pub(crate) const STOPPED: &str = "The transfer was stopped.";

// ---------------------------------------------------------------------------------------------
// One transfer.

/// The old device's answer to the sheet: the digits, the mode, what to send.
#[derive(Clone)]
pub(crate) struct Approval {
    pub digits: Zeroizing<String>,
    pub mode: DeviceTransferMode,
    pub selection: DeviceTransferSelection,
}

pub(crate) type Applied = Result<(Option<PortableShellPrefs>, Vec<protocol::DeviceTransferOutcome>), String>;

#[derive(Default)]
pub(crate) struct Inner {
    pub view: DeviceTransferState,
    /// Set by `TransferApprove`, taken by the old device's worker.
    pub approval: Option<Approval>,
    /// The worker's answer to the digits just typed: right, wrong with tries left, or dead.
    pub verdict: Option<Result<bool, String>>,
    /// Set by `TransferApply`, taken by the new device's worker.
    pub apply: Option<DeviceTransferSettingsPolicy>,
    pub applied: Option<Applied>,
    /// What the old device's shell would send.
    pub shell_prefs: PortableShellPrefs,
    /// The LAN pairing PIN this device shows.
    pub pin: Option<Zeroizing<String>>,
}

/// A transfer, shared by its worker thread and the requests about it.
pub struct Session {
    pub(crate) inner: Mutex<Inner>,
    pub(crate) wake: Condvar,
    pub(crate) host: Arc<dyn Host>,
    publish: Publish,
    pub(crate) cancelled: AtomicBool,
    pub(crate) options: Options,
}

impl Session {
    fn new(host: Arc<dyn Host>, publish: Publish, options: Options, view: DeviceTransferState) -> Arc<Session> {
        Arc::new(Session {
            inner: Mutex::new(Inner { view, ..Inner::default() }),
            wake: Condvar::new(),
            host,
            publish,
            cancelled: AtomicBool::new(false),
            options,
        })
    }

    pub(crate) fn inner(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    pub(crate) fn view(&self) -> DeviceTransferState {
        self.inner().view.clone()
    }

    /// Changes the state, tells every window, and wakes whoever waits on it.
    pub(crate) fn show(&self, change: impl FnOnce(&mut DeviceTransferState)) {
        let view = {
            let mut inner = self.inner();
            change(&mut inner.view);
            inner.view.clone()
        };
        self.wake.notify_all();
        (self.publish)(&view);
    }

    pub(crate) fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn fail(&self, why: &str) {
        let why = why.to_owned();
        self.show(|view| {
            if !view.phase.is_over() {
                view.phase = if why == STOPPED { DeviceTransferPhase::Cancelled } else { DeviceTransferPhase::Failed };
                view.error = if why == STOPPED { String::new() } else { why };
            }
            view.code.clear();
            view.digits.clear();
            view.pin.clear();
            view.lan_discovery = false;
        });
    }

    /// Waits until `ready` holds for the shared state, `total` at most, or the transfer stops.
    pub(crate) fn wait_for<T>(&self, total: Duration, mut ready: impl FnMut(&mut Inner) -> Option<T>) -> Result<T, String> {
        let deadline = Instant::now() + total;
        let mut inner = self.inner();
        loop {
            if self.stopped() {
                return Err(STOPPED.to_owned());
            }
            if let Some(found) = ready(&mut inner) {
                return Ok(found);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("The transfer waited too long and was stopped.".to_owned());
            }
            inner = self.wake.wait_timeout(inner, left.min(Duration::from_millis(250))).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    pub(crate) fn staging_dir(&self) -> PathBuf {
        self.host.support_dir().join("transfer-staging")
    }
}

/// Runs the conversation once a channel and a link exist: the old device's half or the new one's.
pub(crate) fn converse(session: &Arc<Session>, mut link: Box<dyn Link>, mut channel: TransferChannel, first: Option<TransferWire>, hello_sent: bool) {
    let transport = link.transport();
    session.show(|view| {
        view.transport = Some(transport);
        view.code.clear();
        view.pin.clear();
        view.lan_discovery = false;
    });
    let result = match channel.role() {
        TransferRole::Old => bundle::run_old(session, link.as_mut(), &mut channel, first),
        TransferRole::New => apply::run_new(session, link.as_mut(), &mut channel, first, hello_sent),
    };
    if let Err(why) = &result {
        // Tell the other device, best effort: a dead channel cannot seal.
        let reason = if why == STOPPED { "cancelled".to_owned() } else { "the transfer failed".to_owned() };
        let _ = link.send(&mut channel, &TransferWire::Abort { reason });
        session.fail(why);
    }
    link.close();
}

// ---------------------------------------------------------------------------------------------
// The manager: the requests.

/// The device transfer of one chatd: at most one at a time.
pub struct Manager {
    host: Arc<dyn Host>,
    publish: Publish,
    options: Options,
    current: Mutex<Option<Arc<Session>>>,
}

fn refused(detail: impl Into<String>) -> Response {
    Response::Error { code: ErrorCode::Refused, detail: detail.into() }
}

impl Manager {
    pub fn new(host: Arc<dyn Host>, publish: Publish) -> Manager {
        Manager::with_options(host, publish, Options::default())
    }

    pub fn with_options(host: Arc<dyn Host>, publish: Publish, options: Options) -> Manager {
        Manager { host, publish, options, current: Mutex::new(None) }
    }

    fn session(&self) -> Option<Arc<Session>> {
        lock(&self.current).clone()
    }

    /// A transfer that is over may be replaced; one in progress is cancelled first.
    fn replace(&self, view: DeviceTransferState) -> Arc<Session> {
        let session = Session::new(self.host.clone(), self.publish.clone(), self.options.clone(), view);
        if let Some(old) = lock(&self.current).replace(session.clone()) {
            old.cancelled.store(true, Ordering::SeqCst);
            old.wake.notify_all();
        }
        session
    }

    pub fn status(&self) -> DeviceTransferState {
        self.session().map(|session| session.view()).unwrap_or_default()
    }

    /// Answers one `Request::Transfer*`. Anything else is `None`.
    pub fn handle(&self, request: Request) -> Option<Response> {
        Some(match request {
            Request::TransferOffer { shell_prefs } => self.begin(TransferRole::Old, shell_prefs),
            Request::TransferRequest => self.begin(TransferRole::New, PortableShellPrefs::default()),
            Request::TransferLanPeers => Response::TransferLanPeers { peers: self.lan_peers() },
            Request::TransferJoin { code, lan_peer_id, pin, shell_prefs } => self.join(code, lan_peer_id, pin, shell_prefs.unwrap_or_default()),
            Request::TransferApprove { digits, mode, selection } => self.approve(digits, mode, selection),
            Request::TransferApply { settings_policy } => self.apply(settings_policy),
            Request::TransferStatus => Response::Transfer(self.status()),
            Request::TransferCancel => {
                if let Some(session) = self.session() {
                    session.cancelled.store(true, Ordering::SeqCst);
                    session.wake.notify_all();
                    session.fail(STOPPED);
                }
                Response::Transfer(self.status())
            }
            Request::TransferExportFile { path, passphrase, mode, selection, shell_prefs } => {
                let passphrase = Zeroizing::new(passphrase);
                match apply::export_file(self.host.as_ref(), Path::new(&path), &passphrase, mode, &selection, shell_prefs) {
                    Ok(state) => {
                        (self.publish)(&state);
                        Response::Transfer(state)
                    }
                    Err(why) => refused(why),
                }
            }
            Request::TransferImportFile { path, passphrase, settings_policy } => {
                let passphrase = Zeroizing::new(passphrase);
                match apply::import_file(self.host.as_ref(), Path::new(&path), &passphrase, settings_policy) {
                    Ok((shell_prefs, outcomes)) => {
                        let state = DeviceTransferState {
                            phase: DeviceTransferPhase::Done,
                            role: Some(DeviceTransferRole::New),
                            transport: Some(DeviceTransferTransport::File),
                            outcomes: outcomes.clone(),
                            ..DeviceTransferState::default()
                        };
                        (self.publish)(&state);
                        Response::TransferApplied { shell_prefs, outcomes }
                    }
                    Err(why) => refused(why),
                }
            }
            _ => return None,
        })
    }

    /// Shows a code (and listens) as the device in `role`.
    fn begin(&self, role: TransferRole, shell_prefs: PortableShellPrefs) -> Response {
        let ipc_role = match role {
            TransferRole::Old => DeviceTransferRole::Old,
            TransferRole::New => DeviceTransferRole::New,
        };
        let session = self.replace(DeviceTransferState { phase: DeviceTransferPhase::Waiting, role: Some(ipc_role), ..Default::default() });
        session.inner().shell_prefs = shell_prefs;
        match lan::start_initiator(&session, role) {
            Ok(()) => Response::Transfer(session.view()),
            Err(why) => {
                session.fail(&why);
                refused(why)
            }
        }
    }

    fn lan_peers(&self) -> Vec<LanPeer> {
        discovery::scan(self.options.discovery_port, Duration::from_millis(1500))
            .into_iter()
            .map(|peer| LanPeer { id: peer.id(), role: peer.role, label: peer.label, os: peer.os })
            .collect()
    }

    fn join(&self, code: Option<String>, lan_peer_id: Option<String>, pin: Option<String>, shell_prefs: PortableShellPrefs) -> Response {
        if let Some(code) = code {
            let code = Zeroizing::new(code);
            let parsed = match TransferCode::parse(&code) {
                Ok(parsed) => parsed,
                Err(e2ee::Error::UnsupportedVersion) => return refused("That code is from a different version of Tiny. Update both devices."),
                Err(_) => return refused("That isn't a transfer code. Copy it again from the other device."),
            };
            let mine = parsed.role.other();
            let session = self.replace(DeviceTransferState {
                phase: DeviceTransferPhase::Connecting,
                role: Some(if mine == TransferRole::Old { DeviceTransferRole::Old } else { DeviceTransferRole::New }),
                ..Default::default()
            });
            session.inner().shell_prefs = shell_prefs;
            let worker = session.clone();
            spawn("transfer-join", move || lan::run_responder(&worker, parsed));
            return Response::Transfer(session.view());
        }
        let (Some(peer_id), Some(pin)) = (lan_peer_id, pin) else {
            return refused("Scan or paste the other device's code, or pick it from the list with its PIN.");
        };
        let pin = Zeroizing::new(pin);
        if !wire::valid_pin(&pin) {
            return refused("The PIN is the six digits the other device shows.");
        }
        let Some(peer) = discovery::scan(self.options.discovery_port, Duration::from_millis(1500)).into_iter().find(|peer| peer.id() == peer_id) else {
            return refused("That device is no longer showing its transfer sheet nearby.");
        };
        let mine = peer.joiner_role();
        let session = self.replace(DeviceTransferState {
            phase: DeviceTransferPhase::Connecting,
            role: Some(if mine == TransferRole::Old { DeviceTransferRole::Old } else { DeviceTransferRole::New }),
            peer: Some(protocol::DeviceTransferPeer { label: peer.label.clone(), os: peer.os.clone(), mobile: false }),
            ..Default::default()
        });
        session.inner().shell_prefs = shell_prefs;
        let worker = session.clone();
        spawn("transfer-pair", move || lan::run_pake_responder(&worker, peer, pin));
        Response::Transfer(session.view())
    }

    fn approve(&self, digits: String, mode: DeviceTransferMode, selection: DeviceTransferSelection) -> Response {
        let digits = Zeroizing::new(digits);
        let Some(session) = self.session() else {
            return refused("There is no transfer to approve.");
        };
        {
            let mut inner = session.inner();
            if inner.view.role != Some(DeviceTransferRole::Old) || inner.view.phase != DeviceTransferPhase::Confirm {
                return refused("This transfer is not waiting for the digits.");
            }
            inner.verdict = None;
            inner.approval = Some(Approval { digits, mode, selection });
        }
        session.wake.notify_all();
        // The worker checks the digits on its channel and answers at once; the approval itself
        // (which may wait on the person) goes on behind the answer.
        let verdict = session.wait_for(Duration::from_secs(10), |inner| inner.verdict.take());
        match verdict {
            Ok(Ok(true)) => Response::Transfer(session.view()),
            Ok(Ok(false)) => refused(format!("Those aren't the digits the new device shows. {} tries left.", session.view().attempts_left)),
            Ok(Err(why)) | Err(why) => refused(why),
        }
    }

    fn apply(&self, policy: DeviceTransferSettingsPolicy) -> Response {
        let Some(session) = self.session() else {
            return refused("There is no transfer to apply.");
        };
        {
            let mut inner = session.inner();
            if inner.view.role != Some(DeviceTransferRole::New) || inner.view.phase != DeviceTransferPhase::Staged {
                return refused("Nothing is ready to apply yet.");
            }
            inner.applied = None;
            inner.apply = Some(policy);
        }
        session.wake.notify_all();
        match session.wait_for(Duration::from_secs(5 * 60), |inner| inner.applied.take()) {
            Ok(Ok((shell_prefs, outcomes))) => Response::TransferApplied { shell_prefs, outcomes },
            Ok(Err(why)) | Err(why) => refused(why),
        }
    }
}

pub(crate) fn spawn(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(err) = std::thread::Builder::new().name(name.to_owned()).stack_size(2 * 1024 * 1024).spawn(work) {
        tracing::warn!("chatd: transfer: {err}");
    }
}

/// The pending half of a code and the time it was made, shared by everything that listens.
pub(crate) struct Pending {
    pub pending: TransferPending,
    /// Set once one responder's first message opened: the code is spent.
    pub spent: AtomicBool,
}

impl Pending {
    pub(crate) fn code(&self) -> &TransferCode {
        self.pending.code()
    }
}

#[cfg(test)]
mod tests;
