//! The headless proof of the whole-client device transfer (`TINYCLIENT_PROVE=device-transfer`).
//!
//! Two transfer managers, each with a host of its own in a scratch directory (two isolated
//! `TINYCLIENT_DIR`s), talk over real sockets: loopback TCP, and a mock Tiny server on loopback
//! HTTP that implements `/v1/capabilities`, the device handoff and its redemption, the blind
//! relay (`/v1/transfer/...`), `/v1/me`, and the device routes (`PUT /v1/e2ee/devices/{id}`,
//! which checks the cross-signature against the old device's key, and `/v1/e2ee/key_packages`).
//! The end-to-end encryption is the real `e2ee` crate's: real engines, real cross-signatures, a
//! real history archive.
//!
//! What it proves:
//!
//! 1. A code made by either side parses back; a LAN transfer with the six digits; three wrong
//!    entries end the session.
//! 2. The blind relay carries it when the LAN address the code names is dead.
//! 3. A Tiny server hands the new device a session of its own (a new token, not the old one), a
//!    cross-signed encryption device with 50 key packages, the history and `verified.json`;
//!    portable settings arrive and device-local ones do not; a custom sound arrives checked.
//! 4. The merge is additive: what the new device already had is kept.
//! 5. Move mode lets go of nothing before the new device's `committed`, and a drop before it
//!    leaves everything in place.
//! 6. The offline `TNYT1` file goes out and comes back.
//! 7. (Besides) a device found on the LAN pairs by PIN, and a wrong PIN is refused and replaced.

use super::{
    apply, CrossSigned, Host, Manager, NetworkAccount, NewTinyDevice, Options, PackedHistory, Retire, TinyAccount,
};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use e2ee::archive::{self, ArchiveKey, Meta, Target};
use e2ee::link::{ApproveSigner, Scope};
use e2ee::transfer::{SecretString, TelegramHandoffOutcome, TransferCode, TransferRole};
use e2ee::{DeviceId, Engine, UserId};
use protocol::settings::{self, Setting};
use protocol::{
    AccountKey, DeviceTransferFollowUp, DeviceTransferMode, DeviceTransferPhase, DeviceTransferSelection, DeviceTransferSettingsPolicy,
    DeviceTransferState, DeviceTransferTransport, Key, Network, PortableShellPrefs, Request, Response,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    super::lock(mutex)
}

fn check(ok: bool, what: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("device-transfer: {what}"))
    }
}

/// A 43-character base64url secret, the shape of every token and grant.
fn secret() -> String {
    let mut raw = [0u8; 32];
    let _ = getrandom::fill(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

// ---------------------------------------------------------------------------------------------
// The mock Tiny server.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    /// Has `device_handoff`, switched on, and the relay.
    Modern,
    /// A server from before the handoff and the relay: those routes are 404.
    Legacy,
}

#[derive(Default)]
struct Rendezvous {
    messages: Vec<(i64, String, String)>,
    blob: Option<Vec<u8>>,
    deleted: bool,
}

#[derive(Default)]
pub(crate) struct MockState {
    user_id: String,
    display_name: String,
    tokens: Vec<String>,
    /// The old device's signing key, which a new device's cross-signature must check against.
    old_device_key: Vec<u8>,
    grants: HashMap<String, (Vec<u8>, bool)>,
    /// Sessions the handoff opened.
    pub issued: Vec<String>,
    rendezvous: HashMap<String, Rendezvous>,
    /// `(device id, cross-signature checked)`.
    pub registered: Vec<(String, bool)>,
    pub key_packages: HashMap<String, usize>,
    pub deleted_sessions: Vec<String>,
    pub deleted_rendezvous: usize,
    pub log: Vec<String>,
}

pub(crate) struct MockServer {
    pub origin: String,
    mode: Mode,
    pub state: Mutex<MockState>,
    wake: Condvar,
}

impl MockServer {
    pub(crate) fn start(mode: Mode, user_id: &str, token: &str) -> Result<Arc<MockServer>, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|err| err.to_string())?;
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().map_err(|err| err.to_string())?.port());
        let server = Arc::new(MockServer {
            origin,
            mode,
            state: Mutex::new(MockState { user_id: user_id.to_owned(), display_name: "Ada".into(), tokens: vec![token.to_owned()], ..MockState::default() }),
            wake: Condvar::new(),
        });
        let serving = server.clone();
        super::spawn("transfer-mock", move || {
            for stream in listener.incoming().flatten() {
                let server = serving.clone();
                super::spawn("transfer-mock-conn", move || {
                    let _ = server.serve(stream);
                });
            }
        });
        Ok(server)
    }

    fn serve(&self, stream: TcpStream) -> std::io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let target = parts.next().unwrap_or("").to_owned();
        let mut headers = HashMap::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let mut body = Vec::new();
        if let Some(length) = headers.get("content-length").and_then(|length| length.parse::<usize>().ok()) {
            body.resize(length, 0);
            reader.read_exact(&mut body)?;
        } else if headers.get("transfer-encoding").is_some_and(|coding| coding.eq_ignore_ascii_case("chunked")) {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size)?;
                let size = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
                let mut chunk = vec![0u8; size + 2];
                reader.read_exact(&mut chunk)?;
                if size == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..size]);
            }
        }
        let bearer = headers.get("authorization").and_then(|value| value.strip_prefix("Bearer ")).map(str::to_owned);
        let (status, answer) = self.route(&method, &target, bearer.as_deref(), &body);
        let mut stream = stream;
        let reason = match status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            409 => "Conflict",
            _ => "Status",
        };
        let (content_type, bytes) = match answer {
            Answer::Json(value) => ("application/json", serde_json::to_vec(&value).unwrap_or_default()),
            Answer::Bytes(bytes) => ("application/octet-stream", bytes),
            Answer::Empty => ("application/json", Vec::new()),
        };
        write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len())?;
        stream.write_all(&bytes)?;
        stream.flush()
    }

    fn signed_in(&self, bearer: Option<&str>) -> bool {
        bearer.is_some_and(|token| lock(&self.state).tokens.iter().any(|known| known == token))
    }

    fn route(&self, method: &str, target: &str, bearer: Option<&str>, body: &[u8]) -> (u16, Answer) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        lock(&self.state).log.push(format!("{method} {}", path.split('/').take(4).collect::<Vec<_>>().join("/")));
        let modern = self.mode == Mode::Modern;
        match (method, path) {
            ("GET", "/v1/capabilities") if modern => (
                200,
                Answer::Json(json!({ "features": ["e2ee_text", "device_handoff", "transfer_relay"], "device_handoff": true, "transfer_relay": true, "transfer_relay_max": 64 << 20 })),
            ),
            ("GET", "/v1/capabilities") => (404, Answer::Json(json!({ "error": "not_found" }))),
            ("GET", "/v1/me") if self.signed_in(bearer) => {
                let state = lock(&self.state);
                (200, Answer::Json(json!({ "user_id": state.user_id, "display_name": state.display_name, "role": "member" })))
            }
            ("POST", "/v1/auth/device-handoff") if modern => {
                if !self.signed_in(bearer) {
                    return (401, Answer::Json(json!({ "error": "unauthorized" })));
                }
                let Some(challenge) = json.get("pkce_challenge").and_then(Value::as_str).and_then(|text| URL_SAFE_NO_PAD.decode(text).ok()).filter(|raw| raw.len() == 32) else {
                    return (400, Answer::Json(json!({ "error": "invalid" })));
                };
                let code = secret();
                lock(&self.state).grants.insert(code.clone(), (challenge, false));
                (201, Answer::Json(json!({ "grant_code": code, "expires_in": 60 })))
            }
            ("POST", "/v1/auth/device-handoff/redeem") if modern => {
                let code = json.get("grant_code").and_then(Value::as_str).unwrap_or("");
                let verifier = json.get("pkce_verifier").and_then(Value::as_str).unwrap_or("");
                let mut state = lock(&self.state);
                let Some((challenge, used)) = state.grants.get_mut(code) else {
                    return (401, Answer::Json(json!({ "error": "invalid_grant" })));
                };
                let spent = *used;
                *used = true;
                if spent || Sha256::digest(verifier.as_bytes()).as_slice() != challenge.as_slice() {
                    return (401, Answer::Json(json!({ "error": "invalid_grant" })));
                }
                let token = secret();
                state.tokens.push(token.clone());
                state.issued.push(token.clone());
                (200, Answer::Json(json!({ "token": token, "user_id": state.user_id, "email": null, "display_name": state.display_name, "role": "member" })))
            }
            ("POST", "/v1/transfer/rendezvous") if modern => {
                if !self.signed_in(bearer) {
                    return (401, Answer::Json(json!({ "error": "unauthorized" })));
                }
                let token = secret();
                lock(&self.state).rendezvous.insert(token.clone(), Rendezvous::default());
                (201, Answer::Json(json!({ "id": "AAAAAAAAAAAAAAAAAAAAAA", "token": token, "expires_in": 300 })))
            }
            ("PUT", path) if path.starts_with("/v1/e2ee/devices/") => {
                if !self.signed_in(bearer) {
                    return (401, Answer::Json(json!({ "error": "unauthorized" })));
                }
                let device_id = path.trim_start_matches("/v1/e2ee/devices/").to_owned();
                let key = json.get("signature_key").and_then(Value::as_str).and_then(|text| STANDARD.decode(text).ok()).unwrap_or_default();
                let signature = json.get("cross_signature").and_then(Value::as_str).and_then(|text| STANDARD.decode(text).ok()).unwrap_or_default();
                let mut state = lock(&self.state);
                let checked = match (UserId::parse(&state.user_id), DeviceId::parse(&device_id)) {
                    (Ok(user), Ok(device)) => e2ee::identity::verify_cross_signature(&state.old_device_key, user, device, &key, &signature).is_ok(),
                    _ => false,
                };
                state.registered.push((device_id, checked));
                if checked {
                    (201, Answer::Json(json!({})))
                } else {
                    (400, Answer::Json(json!({ "error": "bad_cross_signature" })))
                }
            }
            ("POST", "/v1/e2ee/key_packages") if self.signed_in(bearer) => {
                let device_id = json.get("device_id").and_then(Value::as_str).unwrap_or("").to_owned();
                let count = json.get("key_packages").and_then(Value::as_array).map_or(0, Vec::len);
                lock(&self.state).key_packages.insert(device_id, count);
                (204, Answer::Empty)
            }
            ("DELETE", "/v1/session") if self.signed_in(bearer) => {
                lock(&self.state).deleted_sessions.push(bearer.unwrap_or("").to_owned());
                (204, Answer::Empty)
            }
            (_, path) if modern && path.starts_with("/v1/transfer/") => self.relay(method, path, query, &json, body),
            _ => (404, Answer::Json(json!({ "error": "not_found" }))),
        }
    }

    fn relay(&self, method: &str, path: &str, query: &str, json: &Value, body: &[u8]) -> (u16, Answer) {
        let rest = path.trim_start_matches("/v1/transfer/");
        let (token, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let mut state = lock(&self.state);
        let Some(rv) = state.rendezvous.get_mut(token).filter(|rv| !rv.deleted) else {
            return (404, Answer::Json(json!({ "error": "not_found" })));
        };
        match (method, tail) {
            ("DELETE", "") => {
                rv.deleted = true;
                state.deleted_rendezvous += 1;
                self.wake.notify_all();
                (204, Answer::Empty)
            }
            ("POST", "messages") => {
                if rv.messages.len() >= e2ee::transfer::RELAY_MAX_MESSAGES {
                    return (409, Answer::Json(json!({ "error": "full" })));
                }
                let sender = json.get("sender").and_then(Value::as_str).unwrap_or("").to_owned();
                let data = json.get("body").and_then(Value::as_str).unwrap_or("").to_owned();
                if !matches!(sender.as_str(), "old" | "new") || STANDARD.decode(&data).map_or(true, |raw| raw.is_empty() || raw.len() > e2ee::transfer::RELAY_MESSAGE_MAX) {
                    return (400, Answer::Json(json!({ "error": "invalid" })));
                }
                let seq = rv.messages.len() as i64 + 1;
                rv.messages.push((seq, sender, data));
                self.wake.notify_all();
                (201, Answer::Json(json!({ "seq": seq })))
            }
            ("GET", "messages") => {
                let mut after = 0i64;
                let mut wait = 0u64;
                for pair in query.split('&') {
                    match pair.split_once('=') {
                        Some(("after", value)) => after = value.parse().unwrap_or(0),
                        Some(("wait", value)) => wait = value.parse::<u64>().unwrap_or(0).min(10),
                        _ => {}
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(wait);
                let token = token.to_owned();
                loop {
                    let Some(rv) = state.rendezvous.get(&token) else {
                        return (404, Answer::Json(json!({ "error": "not_found" })));
                    };
                    if rv.deleted {
                        return (404, Answer::Json(json!({ "error": "not_found" })));
                    }
                    let rows: Vec<Value> = rv.messages.iter().filter(|(seq, _, _)| *seq > after).map(|(seq, sender, body)| json!({ "seq": seq, "sender": sender, "body": body })).collect();
                    let left = deadline.saturating_duration_since(Instant::now());
                    if !rows.is_empty() || left.is_zero() {
                        return (200, Answer::Json(Value::Array(rows)));
                    }
                    state = self.wake.wait_timeout(state, left.min(Duration::from_millis(200))).map(|(guard, _)| guard).unwrap_or_else(|poisoned| poisoned.into_inner().0);
                }
            }
            ("PUT", "blob") => {
                if body.is_empty() {
                    return (400, Answer::Json(json!({ "error": "invalid" })));
                }
                rv.blob = Some(body.to_vec());
                (204, Answer::Empty)
            }
            ("GET", "blob") => match &rv.blob {
                Some(blob) => (200, Answer::Bytes(blob.clone())),
                None => (404, Answer::Json(json!({ "error": "not_found" }))),
            },
            _ => (404, Answer::Json(json!({ "error": "not_found" }))),
        }
    }
}

enum Answer {
    Json(Value),
    Bytes(Vec<u8>),
    Empty,
}

// ---------------------------------------------------------------------------------------------
// An in-memory host.

pub(crate) struct MemHost {
    dir: PathBuf,
    label: String,
    pub settings: Mutex<Vec<Setting>>,
    pub starred: Mutex<Vec<Key>>,
    pub collapsed: Mutex<Vec<(Key, String)>>,
    pub curated: Mutex<(Vec<Key>, Vec<(Key, String)>)>,
    pub tiny: Mutex<Vec<TinyAccount>>,
    engines: Mutex<HashMap<String, Engine>>,
    pub networks: Mutex<Vec<NetworkAccount>>,
    pub retired: Mutex<Vec<(AccountKey, Retire)>>,
    pub verified: Mutex<HashMap<String, BTreeMap<String, String>>>,
    pub history: Mutex<HashMap<String, u64>>,
    pub accepted: Mutex<Vec<Vec<u8>>>,
    pub approvals: AtomicUsize,
    pub siblings: AtomicUsize,
    pub revoked: AtomicUsize,
    /// The Telegram account has a two-step password: accepting a token answers `Needs2fa`.
    pub telegram_password: std::sync::atomic::AtomicBool,
}

impl MemHost {
    pub(crate) fn new(name: &str) -> Result<Arc<MemHost>, String> {
        let dir = std::env::temp_dir().join(format!("chatd-transfer-{name}-{}-{}", std::process::id(), secret().get(..8).unwrap_or("x")));
        let _ = std::fs::remove_dir_all(&dir);
        protocol::private::dir(&dir).map_err(|err| err.to_string())?;
        Ok(Arc::new(MemHost {
            dir,
            label: format!("Test {name}"),
            settings: Mutex::default(),
            starred: Mutex::default(),
            collapsed: Mutex::default(),
            curated: Mutex::default(),
            tiny: Mutex::default(),
            engines: Mutex::default(),
            networks: Mutex::default(),
            retired: Mutex::default(),
            verified: Mutex::default(),
            history: Mutex::default(),
            accepted: Mutex::default(),
            approvals: AtomicUsize::new(0),
            siblings: AtomicUsize::new(0),
            revoked: AtomicUsize::new(0),
            telegram_password: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    fn setting(&self, scope: &str, key: &str) -> Option<String> {
        lock(&self.settings).iter().find(|row| row.scope == scope && row.key == key).map(|row| row.value.clone())
    }

    fn seed_setting(&self, scope: &str, key: &str, value: &str) -> Result<(), String> {
        check(settings::valid(scope, key, value), &format!("seed {key}={value} is valid"))?;
        lock(&self.settings).push(Setting { scope: scope.into(), key: key.into(), value: value.into() });
        Ok(())
    }

    /// A signed-in Tiny account with a real (in-memory) encryption device. Answers its key.
    fn sign_in_tiny(&self, origin: &str, user_id: &str, token: &str, e2ee: bool) -> Result<Vec<u8>, String> {
        let mut key = Vec::new();
        if e2ee {
            let engine = Engine::detached(UserId::parse(user_id).map_err(|_| "user id")?).map_err(|err| err.to_string())?;
            key = engine.signature_key();
            lock(&self.engines).insert(user_id.to_owned(), engine);
        }
        lock(&self.tiny).push(TinyAccount { origin: origin.into(), user_id: user_id.into(), token: SecretString::new(token), display_name: "Ada".into(), role: "member".into(), e2ee });
        Ok(key)
    }

    fn sign_in(&self, network: Network, account: &str) {
        lock(&self.networks).push(NetworkAccount {
            account: AccountKey { network, account: account.into() },
            label: format!("{account}"),
            session: SecretString::new(json!({ "account": account, "secret": secret() }).to_string()),
        });
    }

    /// A network's session in the real stored shape, kept as chatd keeps it: folded into what is
    /// here (Slack's item is replaced instead), then every account in it started.
    fn adopt_stored(&self, network: Network, session: &str) -> Result<Vec<AccountKey>, String> {
        let mut networks = lock(&self.networks);
        let mine: Vec<NetworkAccount> = networks.iter().filter(|have| have.account.network == network).cloned().collect();
        let whole = if network == Network::Slack {
            session.to_owned()
        } else {
            mine.iter().try_fold(session.to_owned(), |left, have| crate::adapters::fold(network, have.session.expose(), &left))?
        };
        let found = super::own_sessions(network, &whole);
        if found.is_empty() {
            return Err(format!("{} names no account", network.label()));
        }
        networks.retain(|have| have.account.network != network);
        let started = found.iter().map(|account| account.account.clone()).collect();
        networks.extend(found);
        Ok(started)
    }

    /// Every account of a real stored session, as chatd lists them for a transfer.
    fn sign_in_stored(&self, network: Network, session: &Value) {
        lock(&self.networks).extend(super::own_sessions(network, &session.to_string()));
    }

    fn has(&self, network: Network, account: &str) -> bool {
        lock(&self.networks).iter().any(|have| have.account.network == network && have.account.account == account)
    }

    fn tiny_token(&self, origin: &str) -> Option<String> {
        lock(&self.tiny).iter().find(|account| account.origin == origin).map(|account| account.token.expose().to_owned())
    }
}

impl Drop for MemHost {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Where an archive is merged in the proof: every conversation is the person's.
struct Counting<'a> {
    signer: &'a ApproveSigner,
    added: u64,
}

impl Target for Counting<'_> {
    fn validate_meta(&self, meta: &Meta) -> e2ee::Result<()> {
        let trusted = meta.public_trust.as_ref().is_some_and(|public| public.is_trusted(self.signer.user, self.signer.device, &self.signer.signature_key));
        if meta.from_device != self.signer.device.to_string() || !trusted {
            return Err(e2ee::Error::IdentityChanged);
        }
        Ok(())
    }
    fn is_member(&mut self, _conv: &str) -> bool {
        true
    }
    fn has(&mut self, _conv: &str, _id: &str) -> bool {
        false
    }
    fn put(&mut self, _conv: &str, _id: &str, _opened: Value) -> e2ee::Result<()> {
        self.added += 1;
        Ok(())
    }
    fn verified(&mut self, _user: &str, _number: &str) -> e2ee::Result<()> {
        Ok(())
    }
}

impl Host for MemHost {
    fn support_dir(&self) -> PathBuf {
        self.dir.clone()
    }
    fn device_label(&self) -> String {
        self.label.clone()
    }
    fn os(&self) -> String {
        "Windows".into()
    }
    fn mobile(&self) -> bool {
        false
    }
    fn settings(&self) -> Vec<Setting> {
        lock(&self.settings).clone()
    }
    fn set_setting(&self, scope: &str, key: &str, value: &str) -> Result<(), String> {
        if !settings::valid(scope, key, value) {
            return Err("invalid".into());
        }
        let mut rows = lock(&self.settings);
        rows.retain(|row| !(row.scope == scope && row.key == key));
        rows.push(Setting { scope: scope.into(), key: key.into(), value: value.into() });
        Ok(())
    }
    fn starred(&self) -> Vec<Key> {
        lock(&self.starred).clone()
    }
    fn collapsed(&self) -> Vec<(Key, String)> {
        lock(&self.collapsed).clone()
    }
    fn apply_curation(&self, starred: &[Key], collapsed: &[(Key, String)]) -> usize {
        *lock(&self.curated) = (starred.to_vec(), collapsed.to_vec());
        starred.len() + collapsed.len()
    }
    fn tiny_accounts(&self) -> Vec<TinyAccount> {
        lock(&self.tiny).clone()
    }
    fn network_accounts(&self) -> Vec<NetworkAccount> {
        lock(&self.networks).clone()
    }
    fn adopt(&self, network: Network, session: &str) -> Result<Vec<AccountKey>, String> {
        let value: Value = serde_json::from_str(session).map_err(|_| "unreadable")?;
        if network == Network::Tiny {
            let saved = crate::adapters::tiny::parse(session)?;
            let _ = saved;
            let origin = value["base_url"].as_str().unwrap_or("").to_owned();
            let user_id = value["user_id"].as_str().unwrap_or("").to_owned();
            let token = value["token"].as_str().unwrap_or("").to_owned();
            let e2ee = lock(&self.engines).contains_key(&user_id);
            let mut tiny = lock(&self.tiny);
            tiny.retain(|account| account.origin != origin);
            tiny.push(TinyAccount { origin, user_id: user_id.clone(), token: SecretString::new(token), display_name: "Ada".into(), role: "member".into(), e2ee });
            return Ok(vec![AccountKey { network, account: user_id }]);
        }
        let Some(account) = value["account"].as_str().map(str::to_owned) else {
            return self.adopt_stored(network, session);
        };
        lock(&self.networks).push(NetworkAccount { account: AccountKey { network, account: account.clone() }, label: account.clone(), session: SecretString::new(session) });
        Ok(vec![AccountKey { network, account }])
    }
    fn retire(&self, account: &AccountKey, how: Retire) {
        lock(&self.retired).push((account.clone(), how));
        if account.network == Network::Tiny {
            lock(&self.tiny).retain(|tiny| tiny.user_id != account.account);
        } else {
            lock(&self.networks).retain(|have| have.account != *account);
        }
    }
    fn approve(&self, _reason: &str, _cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        self.approvals.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn tiny_new_device(&self, user_id: &str) -> Result<NewTinyDevice, String> {
        let mut engine = Engine::detached(UserId::parse(user_id).map_err(|_| "user id")?).map_err(|err| err.to_string())?;
        let key_packages = engine.key_packages(50).map_err(|err| err.to_string())?;
        let last_resort = engine.last_resort_key_package().map_err(|err| err.to_string())?;
        let device = NewTinyDevice { device_id: engine.device_id().to_string(), signature_key: engine.signature_key(), secrets: None, key_packages, last_resort };
        lock(&self.engines).insert(user_id.to_owned(), engine);
        Ok(device)
    }
    fn tiny_cross_sign(&self, account: &TinyAccount, device_id: &str, signature_key: &[u8]) -> Result<CrossSigned, String> {
        let engines = lock(&self.engines);
        let engine = engines.get(&account.user_id).ok_or("no device")?;
        let signature = engine.cross_sign(DeviceId::parse(device_id).map_err(|_| "id")?, signature_key).map_err(|err| err.to_string())?;
        Ok(CrossSigned { signature, signer: ApproveSigner { user: engine.user_id(), device: engine.device_id(), signature_key: engine.signature_key() } })
    }
    fn tiny_pack_history(&self, account: &TinyAccount, scope: Scope, link_id: &[u8], out: &Path) -> Result<PackedHistory, String> {
        let engines = lock(&self.engines);
        let engine = engines.get(&account.user_id).ok_or("no device")?;
        let public_trust = engine.public_trust().map_err(|err| err.to_string())?;
        let key = ArchiveKey::generate().map_err(|err| err.to_string())?;
        let meta = Meta { v: archive::VERSION, user: account.user_id.clone(), from_device: engine.device_id().to_string(), created: super::now_secs().to_string(), scope, public_trust: Some(public_trust.clone()) };
        let file = std::fs::File::create(out).map_err(|err| err.to_string())?;
        let mut writer = archive::Writer::new(&key, link_id, &meta, file).map_err(|err| err.to_string())?;
        for (conv, id, text) in [("11111111-0000-4000-8000-000000000001", "m1", "hello"), ("11111111-0000-4000-8000-000000000001", "m2", "again")] {
            writer.message(conv, id, &json!({ "text": text })).map_err(|err| err.to_string())?;
        }
        let (_, summary) = writer.finish().map_err(|err| err.to_string())?;
        Ok(PackedHistory { key: e2ee::Zeroizing::new(*key.as_bytes()), bytes: summary.bytes, sha256: summary.sha256, chunks: summary.chunks, public_trust: Some(public_trust) })
    }
    fn tiny_merge_history(&self, saved: &str, key: &[u8; 32], link_id: &[u8], archive_path: &Path, signer: &ApproveSigner) -> Result<u64, String> {
        let value: Value = serde_json::from_str(saved).map_err(|_| "unreadable")?;
        let user_id = value["user_id"].as_str().unwrap_or("").to_owned();
        let mut into = Counting { signer, added: 0 };
        let open = || std::fs::File::open(archive_path).map_err(|err| e2ee::Error::Io(err.to_string()));
        archive::merge(&ArchiveKey::from_bytes(*key), link_id, &user_id, open, &mut into).map_err(|err| err.to_string())?;
        lock(&self.history).insert(user_id, into.added);
        Ok(into.added)
    }
    fn tiny_retire_device(&self, _account: &TinyAccount) {
        self.revoked.fetch_add(1, Ordering::SeqCst);
    }
    fn tiny_new_sibling(&self, _account: &TinyAccount) {
        self.siblings.fetch_add(1, Ordering::SeqCst);
    }
    fn tiny_verified(&self, user_id: &str) -> BTreeMap<String, String> {
        lock(&self.verified).get(user_id).cloned().unwrap_or_default()
    }
    fn tiny_merge_verified(&self, user_id: &str, verified: &BTreeMap<String, String>) -> usize {
        let mut all = lock(&self.verified);
        let mine = all.entry(user_id.to_owned()).or_default();
        let mut added = 0;
        for (user, key) in verified {
            if !mine.contains_key(user) {
                mine.insert(user.clone(), key.clone());
                added += 1;
            }
        }
        added
    }
    fn telegram_export_token(&self) -> Result<Option<Vec<u8>>, String> {
        Ok(Some(b"telegram-login-token".to_vec()))
    }
    fn telegram_accept_token(&self, _account: &AccountKey, token: &[u8]) -> Result<TelegramHandoffOutcome, String> {
        lock(&self.accepted).push(token.to_vec());
        if self.telegram_password.load(Ordering::SeqCst) {
            return Ok(TelegramHandoffOutcome::Needs2fa);
        }
        Ok(TelegramHandoffOutcome::Accepted)
    }
}

// ---------------------------------------------------------------------------------------------
// The scenarios.

fn quiet() -> super::Publish {
    Arc::new(|_: &DeviceTransferState| {})
}

fn lan_only() -> Options {
    Options { lan: true, lan_ips: Some(vec![Ipv4Addr::LOCALHOST.into()]), extra_lan: Vec::new(), relay: false, discovery_port: 0, discovery: false, spill_payload: false }
}

fn wait_for(manager: &Manager, what: &str, ready: impl Fn(&DeviceTransferState) -> bool) -> Result<DeviceTransferState, String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = manager.status();
        if ready(&state) {
            return Ok(state);
        }
        if Instant::now() >= deadline {
            return Err(format!("device-transfer: waited too long for {what}; at {:?} ({})", state.phase, state.error));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn at(phase: DeviceTransferPhase) -> impl Fn(&DeviceTransferState) -> bool {
    move |state| state.phase == phase
}

fn code_of(response: Response) -> Result<String, String> {
    match response {
        Response::Transfer(state) if !state.code.is_empty() => Ok(state.code),
        other => Err(format!("device-transfer: no code: {other:?}")),
    }
}

/// A WAV file of a few samples, and its sound id.
fn chime() -> (String, Vec<u8>) {
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&44u32.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&[16, 0, 0, 0, 1, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x80, 0x3e, 0, 0, 2, 0, 16, 0]);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&8u32.to_le_bytes());
    wav.extend_from_slice(&[0, 0, 0xff, 0x7f, 0, 0, 0x01, 0x80]);
    let id = super::hex(&Sha256::digest(&wav))[..16].to_owned();
    (id, wav)
}

const USER: &str = "6f1c2a8e-1b2c-4d3e-8f90-a1b2c3d4e5f6";
const LEGACY_USER: &str = "7a2b3c4d-5e6f-4a1b-8c2d-3e4f5a6b7c8d";
const NEW_USER: &str = "8b3c4d5e-6f70-4b2c-9d3e-4f5a6b7c8d9e";

/// The old device: a modern Tiny server with encryption, Discord, Signal, Telegram, settings of
/// each kind, a custom sound, a star.
fn old_device(server: &MockServer, token: &str) -> Result<Arc<MemHost>, String> {
    let host = MemHost::new("old")?;
    let key = host.sign_in_tiny(&server.origin, USER, token, true)?;
    lock(&server.state).old_device_key = key;
    host.sign_in(Network::Discord, "d1");
    host.sign_in(Network::Signal, "+15550001");
    host.sign_in(Network::Telegram, "t1");
    host.seed_setting("", settings::ACCENT, "violet")?;
    host.seed_setting("", settings::DARK_THEME, "nord")?;
    host.seed_setting("", settings::KEEP_RUNNING, "off")?;
    host.seed_setting("", settings::INPUT, "Studio Microphone")?;
    let (id, wav) = chime();
    let path = settings::sound_path(&host.dir, &id);
    protocol::private::dir(path.parent().ok_or("sounds")?).map_err(|err| err.to_string())?;
    std::fs::write(&path, &wav).map_err(|err| err.to_string())?;
    host.seed_setting(&settings::sound_of(&id), settings::CUSTOM_SOUND, "Chime")?;
    lock(&host.verified).insert(USER.to_owned(), BTreeMap::from([("peer-user".to_owned(), "aa01bb02".to_owned())]));
    lock(&host.starred).push(Key { network: Network::Discord, account: "d1".into(), id: "c1".into() });
    lock(&host.collapsed).push((Key { network: Network::Discord, account: "d1".into(), id: "g1".into() }, "voice".into()));
    Ok(host)
}

/// The new device: already has a Discord account, a Tiny server of its own, a theme it chose.
fn new_device(relay: Option<&MockServer>) -> Result<Arc<MemHost>, String> {
    let host = MemHost::new("new")?;
    host.sign_in(Network::Discord, "d2");
    host.seed_setting("", settings::DARK_THEME, "mocha")?;
    match relay {
        Some(relay) => {
            host.sign_in_tiny(&relay.origin, NEW_USER, &lock(&relay.state).tokens[0].clone(), false)?;
        }
        None => {
            host.sign_in_tiny("https://other.example", NEW_USER, &secret(), false)?;
        }
    }
    Ok(host)
}

fn selection(host: &MemHost) -> DeviceTransferSelection {
    super::bundle::everything(host)
}

fn digits_of(state: &DeviceTransferState) -> Result<String, String> {
    check(state.digits.len() == 6 && state.digits.bytes().all(|b| b.is_ascii_digit()), "the new device shows six digits")?;
    Ok(state.digits.clone())
}

fn wrong(digits: &str) -> String {
    digits.chars().map(|c| if c == '9' { '0' } else { char::from(c as u8 + 1) }).collect()
}

/// 1, 3, 4: the old device offers on the LAN, Add mode, everything applied.
fn lan_add() -> Result<(), String> {
    let old_token = secret();
    let server = MockServer::start(Mode::Modern, USER, &old_token)?;
    let old = old_device(&server, &old_token)?;
    let new = new_device(None)?;
    let a = Manager::with_options(old.clone(), quiet(), lan_only());
    let b = Manager::with_options(new.clone(), quiet(), lan_only());
    let shell = PortableShellPrefs { tiny_members: Some(true), text_step: Some(2), trusted_links: vec!["example.org".into()], ..Default::default() };
    let code = code_of(a.handle(Request::TransferOffer { shell_prefs: shell.clone() }).ok_or("offer")?)?;
    let parsed = TransferCode::parse(&code).map_err(|err| format!("device-transfer: the old device's code: {err}"))?;
    check(parsed.role == TransferRole::Old && parsed.lan.iter().any(|addr| addr.ip().is_loopback()) && parsed.relay_url.is_none(), "the old device's code names it and its LAN address")?;
    check(TransferCode::parse(&parsed.encode()).is_ok_and(|again| again == parsed), "the code reads back as itself")?;
    b.handle(Request::TransferJoin { code: Some(code), lan_peer_id: None, pin: None, shell_prefs: None });
    let shown = wait_for(&b, "the new device's digits", at(DeviceTransferPhase::Confirm))?;
    let digits = digits_of(&shown)?;
    let asked = wait_for(&a, "the old device's sheet", at(DeviceTransferPhase::Confirm))?;
    check(asked.transport == Some(DeviceTransferTransport::Lan), "the old device shows a Local Network badge")?;
    check(asked.peer.as_ref().is_some_and(|peer| peer.label == "Test new" && peer.os == "Windows"), "the old device names the new one")?;
    check(asked.tiny.len() == 1 && asked.tiny[0].device_handoff && asked.tiny[0].e2ee, "the Tiny server is offered with handoff and encryption")?;
    check(asked.attempts_left == 3, "three tries")?;
    // One wrong entry is refused and counted; the right one goes on.
    let refused = a.handle(Request::TransferApprove { digits: wrong(&digits), mode: DeviceTransferMode::Add, selection: selection(&old) });
    check(matches!(refused, Some(Response::Error { .. })), "wrong digits are refused")?;
    check(a.status().attempts_left == 2, "two tries are left")?;
    let approved = a.handle(Request::TransferApprove { digits, mode: DeviceTransferMode::Add, selection: selection(&old) });
    check(matches!(approved, Some(Response::Transfer(_))), "the right digits are taken")?;
    wait_for(&b, "the staged import", at(DeviceTransferPhase::Staged))?;
    check(old.approvals.load(Ordering::SeqCst) == 1, "the owner approval was asked once")?;
    check(a.status().phase == DeviceTransferPhase::Transferring, "the old device waits for committed")?;
    let applied = b.handle(Request::TransferApply { settings_policy: DeviceTransferSettingsPolicy::Apply }).ok_or("apply")?;
    let Response::TransferApplied { shell_prefs, outcomes } = applied else {
        return Err(format!("device-transfer: apply answered {applied:?}"));
    };
    check(!new.dir.join("transfer-staging").read_dir().map(|mut entries| entries.any(|entry| entry.is_ok_and(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())))).unwrap_or(false), "the staging folder is gone")?;
    let done = wait_for(&a, "the old device's done", at(DeviceTransferPhase::Done))?;
    check(!done.outcomes.is_empty(), "the old device lists the outcomes")?;

    // 3: a session of its own, not the old token.
    let new_token = new.tiny_token(&server.origin).ok_or("device-transfer: the Tiny server is not on the new device")?;
    {
        let state = lock(&server.state);
        check(state.issued.len() == 1 && state.issued[0] == new_token, "the server minted the new device's session")?;
        check(new_token != old_token, "the new session is not the old token")?;
        check(state.registered.len() == 1 && state.registered[0].1, "the new encryption device registered with a valid cross-signature")?;
        check(state.key_packages.get(&state.registered[0].0) == Some(&50), "50 key packages were published")?;
        check(state.deleted_sessions.is_empty(), "Add mode ends no session")?;
    }
    check(lock(&new.history).get(USER) == Some(&2), "the history archive was merged")?;
    check(lock(&new.verified).get(USER).is_some_and(|verified| verified.get("peer-user").map(String::as_str) == Some("aa01bb02")), "verified.json came")?;
    check(new.setting("", settings::ACCENT).as_deref() == Some("violet"), "a portable setting came")?;
    check(new.setting("", settings::DARK_THEME).as_deref() == Some("nord"), "Apply took the incoming theme")?;
    check(new.setting("", settings::KEEP_RUNNING).as_deref() == Some("off"), "a desktop-only setting came desktop to desktop")?;
    check(new.setting("", settings::INPUT).is_none(), "a device-local setting stayed")?;
    let (id, wav) = chime();
    let sound = std::fs::read(settings::sound_path(&new.dir, &id)).unwrap_or_default();
    check(sound == wav && super::hex(&Sha256::digest(&sound)).starts_with(&id), "the custom sound came, checked against its id")?;
    check(new.setting(&settings::sound_of(&id), settings::CUSTOM_SOUND).as_deref() == Some("Chime"), "the custom sound's row came")?;
    // 4: additive.
    check(new.has(Network::Discord, "d2") && new.has(Network::Discord, "d1"), "the new device kept its Discord account and gained the other")?;
    check(new.tiny_token("https://other.example").is_some(), "the new device kept its own Tiny server")?;
    check(outcomes.iter().any(|outcome| outcome.network == Network::Signal && outcome.follow_up == Some(DeviceTransferFollowUp::LinkFromPhone)), "Signal is never copied")?;
    check(outcomes.iter().any(|outcome| outcome.network == Network::Telegram && outcome.ok), "Telegram took the login token")?;
    check(lock(&old.accepted).first().is_some_and(|token| token == b"telegram-login-token"), "the old device accepted the new one's login token")?;
    check(shell_prefs.as_ref().is_some_and(|prefs| prefs.tiny_members == Some(true) && prefs.text_step == Some(2) && prefs.trusted_links == ["example.org"]), "the shell preferences came back")?;
    check(lock(&new.curated).0.iter().any(|key| key.id == "c1") && lock(&new.curated).1.iter().any(|(_, group)| group == "voice"), "stars and collapsed groups came")?;
    check(lock(&old.retired).is_empty() && old.revoked.load(Ordering::SeqCst) == 0, "Add mode signs nothing out")?;
    check(old.siblings.load(Ordering::SeqCst) == 1, "the old device checked its new sibling")?;
    Ok(())
}

/// 1, 2, 4, 5: the new device asks, the old one joins; the LAN address is dead, so the relay
/// carries it. Move mode, with a server from before the handoff. Merge.
fn relay_move() -> Result<(), String> {
    let old_token = secret();
    let legacy_token = secret();
    let server = MockServer::start(Mode::Modern, USER, &old_token)?;
    let legacy = MockServer::start(Mode::Legacy, LEGACY_USER, &legacy_token)?;
    let relay_server = MockServer::start(Mode::Modern, NEW_USER, &secret())?;
    let old = old_device(&server, &old_token)?;
    old.sign_in_tiny(&legacy.origin, LEGACY_USER, &legacy_token, false)?;
    let new = new_device(Some(&relay_server))?;
    let dead = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|err| err.to_string())?.local_addr().map_err(|err| err.to_string())?;
    let b_options = Options { lan: false, lan_ips: Some(Vec::new()), extra_lan: vec![dead], relay: true, discovery_port: 0, discovery: false, spill_payload: false };
    // The old device puts the payload in the relay's blob, as a full mailbox makes it.
    let a = Manager::with_options(old.clone(), quiet(), Options { relay: false, spill_payload: true, ..lan_only() });
    let b = Manager::with_options(new.clone(), quiet(), b_options);
    let code = code_of(b.handle(Request::TransferRequest).ok_or("request")?)?;
    let parsed = TransferCode::parse(&code).map_err(|err| format!("device-transfer: the new device's code: {err}"))?;
    check(parsed.role == TransferRole::New && parsed.lan == [dead] && parsed.relay_url.as_deref().is_some_and(|url| url.starts_with(&relay_server.origin)), "the new device's code names its dead LAN address and its relay")?;
    a.handle(Request::TransferJoin { code: Some(code), lan_peer_id: None, pin: None, shell_prefs: Some(PortableShellPrefs::default()) });
    let shown = wait_for(&b, "the new device's digits", at(DeviceTransferPhase::Confirm))?;
    let digits = digits_of(&shown)?;
    let asked = wait_for(&a, "the old device's sheet", at(DeviceTransferPhase::Confirm))?;
    check(asked.transport == Some(DeviceTransferTransport::Relay), "the old device shows a Remote Relay badge")?;
    check(asked.tiny.iter().any(|item| item.origin == legacy.origin && !item.device_handoff), "the older server is offered without handoff")?;
    a.handle(Request::TransferApprove { digits, mode: DeviceTransferMode::Move, selection: selection(&old) });
    wait_for(&b, "the staged import", at(DeviceTransferPhase::Staged))?;
    // 5: nothing let go of before committed.
    std::thread::sleep(Duration::from_millis(300));
    check(a.status().phase == DeviceTransferPhase::Transferring, "the old device waits for committed")?;
    check(lock(&old.retired).is_empty() && lock(&server.state).deleted_sessions.is_empty(), "nothing was signed out before committed")?;
    b.handle(Request::TransferApply { settings_policy: DeviceTransferSettingsPolicy::Merge });
    wait_for(&a, "the old device's done", at(DeviceTransferPhase::Done))?;
    let retired = lock(&old.retired).clone();
    let retired_as = |network: Network, account: &str| retired.iter().find(|(key, _)| key.network == network && key.account == account).map(|(_, how)| *how);
    check(retired_as(Network::Tiny, USER) == Some(Retire::SignOut) && old.revoked.load(Ordering::SeqCst) == 1, "the handed-off Tiny session and device end on the old device")?;
    check(retired_as(Network::Tiny, LEGACY_USER) == Some(Retire::ForgetLocally), "the moved token is only forgotten, never ended")?;
    check(retired_as(Network::Discord, "d1") == Some(Retire::ForgetLocally), "Discord is forgotten without a logout")?;
    check(retired_as(Network::Telegram, "t1") == Some(Retire::SignOut), "Telegram's old session logs out")?;
    check(retired_as(Network::Signal, "+15550001").is_none(), "Signal is left alone")?;
    check(lock(&legacy.state).deleted_sessions.is_empty(), "no DELETE /v1/session on the older server")?;
    check(new.tiny_token(&legacy.origin).as_deref() == Some(legacy_token.as_str()), "the older server's token moved")?;
    check(new.tiny_token(&server.origin).is_some_and(|token| token != old_token), "the modern server minted a fresh session")?;
    check(new.setting("", settings::DARK_THEME).as_deref() == Some("mocha"), "Merge kept the theme the new device chose")?;
    check(new.setting("", settings::ACCENT).as_deref() == Some("violet"), "Merge took what the new device had not set")?;
    check(new.has(Network::Discord, "d2"), "the new device kept its own Discord account")?;
    check(lock(&relay_server.state).deleted_rendezvous == 1, "the mailbox was deleted")?;
    check(b.status().transport == Some(DeviceTransferTransport::Relay), "the relay carried it")?;
    Ok(())
}

/// 1: three wrong entries end the session on both devices.
fn three_strikes() -> Result<(), String> {
    let token = secret();
    let server = MockServer::start(Mode::Modern, USER, &token)?;
    let old = old_device(&server, &token)?;
    let new = new_device(None)?;
    let a = Manager::with_options(old.clone(), quiet(), lan_only());
    let b = Manager::with_options(new, quiet(), lan_only());
    let code = code_of(a.handle(Request::TransferOffer { shell_prefs: PortableShellPrefs::default() }).ok_or("offer")?)?;
    b.handle(Request::TransferJoin { code: Some(code), lan_peer_id: None, pin: None, shell_prefs: None });
    let digits = digits_of(&wait_for(&b, "the digits", at(DeviceTransferPhase::Confirm))?)?;
    wait_for(&a, "the sheet", at(DeviceTransferPhase::Confirm))?;
    for _ in 0..3 {
        let answer = a.handle(Request::TransferApprove { digits: wrong(&digits), mode: DeviceTransferMode::Add, selection: selection(&old) });
        check(matches!(answer, Some(Response::Error { .. })), "a wrong entry is refused")?;
    }
    wait_for(&a, "the dead session", at(DeviceTransferPhase::Failed))?;
    // The right digits no longer help.
    let late = a.handle(Request::TransferApprove { digits, mode: DeviceTransferMode::Add, selection: selection(&old) });
    check(matches!(late, Some(Response::Error { .. })), "the session stays dead")?;
    wait_for(&b, "the new device's end", |state| state.phase.is_over())?;
    check(old.approvals.load(Ordering::SeqCst) == 0, "no approval was asked")?;
    Ok(())
}

/// 5: Move mode, the new device stops before committing: nothing is signed out, and the old
/// device says to check the new one first.
fn move_dropped() -> Result<(), String> {
    let token = secret();
    let server = MockServer::start(Mode::Modern, USER, &token)?;
    let old = old_device(&server, &token)?;
    let new = new_device(None)?;
    let a = Manager::with_options(old.clone(), quiet(), lan_only());
    let b = Manager::with_options(new, quiet(), lan_only());
    let code = code_of(a.handle(Request::TransferOffer { shell_prefs: PortableShellPrefs::default() }).ok_or("offer")?)?;
    b.handle(Request::TransferJoin { code: Some(code), lan_peer_id: None, pin: None, shell_prefs: None });
    let digits = digits_of(&wait_for(&b, "the digits", at(DeviceTransferPhase::Confirm))?)?;
    wait_for(&a, "the sheet", at(DeviceTransferPhase::Confirm))?;
    a.handle(Request::TransferApprove { digits, mode: DeviceTransferMode::Move, selection: selection(&old) });
    wait_for(&b, "the staged import", at(DeviceTransferPhase::Staged))?;
    b.handle(Request::TransferCancel);
    let ended = wait_for(&a, "the old device's end", |state| state.phase.is_over())?;
    check(ended.phase == DeviceTransferPhase::Failed && ended.unconfirmed_move, "the old device says the move was not confirmed")?;
    check(lock(&old.retired).is_empty() && old.revoked.load(Ordering::SeqCst) == 0, "nothing was signed out")?;
    check(lock(&server.state).deleted_sessions.is_empty(), "no session ended")?;
    Ok(())
}

/// 7: a device nearby, paired by its PIN; a wrong PIN is refused and replaced.
fn lan_pin() -> Result<(), String> {
    let port = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|socket| socket.local_addr()).map_err(|err| err.to_string())?.port();
    let token = secret();
    let server = MockServer::start(Mode::Modern, USER, &token)?;
    let old = old_device(&server, &token)?;
    let new = new_device(None)?;
    let options = Options { discovery: true, discovery_port: port, ..lan_only() };
    let b = Manager::with_options(new, quiet(), options.clone());
    let shown = match b.handle(Request::TransferRequest).ok_or("request")? {
        Response::Transfer(state) => state,
        other => return Err(format!("device-transfer: request answered {other:?}")),
    };
    check(shown.lan_discovery && shown.pin.len() == 6, "the new device shows a PIN and is visible nearby")?;
    let a = Manager::with_options(old, quiet(), options.clone());
    let peers = match a.handle(Request::TransferLanPeers).ok_or("peers")? {
        Response::TransferLanPeers { peers } => peers,
        other => return Err(format!("device-transfer: peers answered {other:?}")),
    };
    let peer = peers.into_iter().find(|peer| peer.label == "Test new").ok_or("device-transfer: the new device was not found nearby")?;
    let bad = wrong(&shown.pin);
    a.handle(Request::TransferJoin { code: None, lan_peer_id: Some(peer.id.clone()), pin: Some(bad), shell_prefs: None });
    wait_for(&a, "the wrong PIN refused", at(DeviceTransferPhase::Failed))?;
    let rotated = wait_for(&b, "a new PIN", |state| state.pin.len() == 6 && state.pin != shown.pin)?;
    a.handle(Request::TransferJoin { code: None, lan_peer_id: Some(peer.id), pin: Some(rotated.pin), shell_prefs: None });
    let asked = wait_for(&a, "the paired sheet", at(DeviceTransferPhase::Confirm))?;
    check(asked.attempts_left == 0, "a PIN pairing needs no digits")?;
    wait_for(&b, "the paired new device", at(DeviceTransferPhase::Confirm))?;
    a.handle(Request::TransferCancel);
    wait_for(&b, "the new device's end", |state| state.phase.is_over())?;
    Ok(())
}

/// 6: the offline file goes out and comes back; a wrong passphrase opens nothing.
fn offline_file() -> Result<(), String> {
    let token = secret();
    let server = MockServer::start(Mode::Modern, USER, &token)?;
    let old = old_device(&server, &token)?;
    let new = new_device(None)?;
    let path = new.dir.join("move.tnyt");
    let cheap = e2ee::backup::Params { memory_kib: 64, passes: 1, lanes: 1 };
    let shell = PortableShellPrefs { autoplay: Some("never".into()), ..Default::default() };
    let written = apply::export_file_with(old.as_ref(), &path, "correct horse battery staple", DeviceTransferMode::Add, &selection(&old), shell, cheap)?;
    check(written.phase == DeviceTransferPhase::Done && written.transport == Some(DeviceTransferTransport::File), "the file was written")?;
    let bytes = std::fs::read(&path).map_err(|err| err.to_string())?;
    check(bytes.starts_with(b"TNYT1"), "the file is a TNYT1 file")?;
    check(!String::from_utf8_lossy(&bytes).contains(&token), "the Tiny token is not in the file")?;
    check(apply::import_file(new.as_ref(), &path, "the wrong passphrase", DeviceTransferSettingsPolicy::Apply).is_err(), "a wrong passphrase opens nothing")?;
    let (prefs, outcomes) = apply::import_file(new.as_ref(), &path, "correct horse battery staple", DeviceTransferSettingsPolicy::Apply)?;
    check(prefs.and_then(|prefs| prefs.autoplay).as_deref() == Some("never"), "the shell preferences came back")?;
    check(new.setting("", settings::ACCENT).as_deref() == Some("violet") && new.setting("", settings::INPUT).is_none(), "settings came, device-local ones did not")?;
    let (id, wav) = chime();
    check(std::fs::read(settings::sound_path(&new.dir, &id)).is_ok_and(|sound| sound == wav), "the custom sound came")?;
    check(new.has(Network::Discord, "d1") && new.has(Network::Discord, "d2"), "Discord came in Add mode, and the new device's own stayed")?;
    check(!new.has(Network::Signal, "+15550001"), "Signal never travels in a file")?;
    check(outcomes.iter().any(|outcome| outcome.network == Network::Tiny && outcome.account == server.origin && outcome.follow_up == Some(DeviceTransferFollowUp::SignIn)), "the Tiny server came as a sign-in button")?;
    check(lock(&old.retired).is_empty(), "a file signs nothing out")?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
#[cfg(test)]
pub(crate) use accounts::prove_device_transfer_accounts;

#[cfg(test)]
mod accounts {
    use super::*;

    /// One Slack sign-in with two workspaces, under one `d` cookie.
    fn slack_two(cookie: &str) -> Value {
        json!({
            "cookie": cookie, "user_agent": "Test",
            "teams": [
                { "id": "T01PREMIER", "name": "Premier Studio", "token": "xoxc-premier", "url": "https://premier.slack.com/" },
                { "id": "T02PALAM", "name": "Palam Health", "token": "xoxc-palam", "url": "https://palam.slack.com/" },
            ],
        })
    }

    /// One Teams sign-in that reached two tenants.
    fn teams_two() -> Value {
        json!({
            "client_id": "client", "user_agent": "Test", "oid": "oid", "name": "Ada", "cloud": "work",
            "tenants": [
                { "id": "tenant-contoso", "name": "Contoso", "refresh_token": "refresh-contoso" },
                { "id": "tenant-fabrikam", "name": "Fabrikam", "refresh_token": "refresh-fabrikam" },
            ],
        })
    }

    /// A desktop with two Slack workspaces, two Teams tenants, Telegram and Signal.
    fn several_old() -> Result<Arc<MemHost>, String> {
        let host = MemHost::new("several-old")?;
        host.sign_in_stored(Network::Slack, &slack_two("xoxd-same"));
        host.sign_in_stored(Network::Teams, &teams_two());
        host.sign_in(Network::Telegram, "t1");
        host.sign_in(Network::Signal, "+15550001");
        check(lock(&host.networks).len() == 6, "the old device lists both workspaces and both tenants")?;
        Ok(host)
    }

    /// A whole LAN transfer from `old` to `new` with `selection`. Answers the new device's
    /// outcomes and the old device's finished state.
    fn transfer(old: &Arc<MemHost>, new: &Arc<MemHost>, mode: DeviceTransferMode, selection: DeviceTransferSelection) -> Result<(Vec<protocol::DeviceTransferOutcome>, DeviceTransferState), String> {
        let a = Manager::with_options(old.clone(), quiet(), lan_only());
        let b = Manager::with_options(new.clone(), quiet(), lan_only());
        let code = code_of(a.handle(Request::TransferOffer { shell_prefs: PortableShellPrefs::default() }).ok_or("offer")?)?;
        b.handle(Request::TransferJoin { code: Some(code), lan_peer_id: None, pin: None, shell_prefs: None });
        let digits = digits_of(&wait_for(&b, "the new device's digits", at(DeviceTransferPhase::Confirm))?)?;
        wait_for(&a, "the old device's sheet", at(DeviceTransferPhase::Confirm))?;
        let approved = a.handle(Request::TransferApprove { digits, mode, selection });
        check(matches!(approved, Some(Response::Transfer(_))), "the digits are taken")?;
        wait_for(&b, "the staged import", at(DeviceTransferPhase::Staged))?;
        let applied = b.handle(Request::TransferApply { settings_policy: DeviceTransferSettingsPolicy::Apply }).ok_or("apply")?;
        let Response::TransferApplied { outcomes, .. } = applied else {
            return Err(format!("device-transfer: apply answered {applied:?}"));
        };
        let done = wait_for(&a, "the old device's done", at(DeviceTransferPhase::Done))?;
        Ok((outcomes, done))
    }

    fn named<'a>(outcomes: &'a [protocol::DeviceTransferOutcome], network: Network, account: &str) -> Option<&'a protocol::DeviceTransferOutcome> {
        outcomes.iter().find(|outcome| outcome.network == network && outcome.account == account)
    }

    /// Both Slack workspaces and both Teams tenants arrive, by name; Telegram, left unticked, and
    /// Signal, which never travels, are on the checklist anyway.
    fn several_add() -> Result<(), String> {
        let old = several_old()?;
        let new = MemHost::new("several-new")?;
        let mut chosen = selection(&old);
        chosen.networks.retain(|account| account.network != Network::Telegram);
        let (outcomes, done) = transfer(&old, &new, DeviceTransferMode::Add, chosen)?;
        for (network, account, label) in [
            (Network::Slack, "T01PREMIER", "Premier Studio"),
            (Network::Slack, "T02PALAM", "Palam Health"),
            (Network::Teams, "tenant-contoso", "Contoso"),
            (Network::Teams, "tenant-fabrikam", "Fabrikam"),
        ] {
            check(new.has(network, account), &format!("{label} is on the new device"))?;
            check(named(&outcomes, network, account).is_some_and(|outcome| outcome.ok && outcome.label == label), &format!("the new device's checklist names {label} as signed in"))?;
            check(named(&done.outcomes, network, account).is_some_and(|outcome| outcome.ok && outcome.label == label), &format!("the old device's checklist names {label}"))?;
        }
        let telegram = named(&outcomes, Network::Telegram, "t1");
        check(telegram.is_some_and(|outcome| !outcome.ok && outcome.follow_up == Some(DeviceTransferFollowUp::SignIn) && outcome.detail.starts_with("Not sent")), "an unticked Telegram is on the checklist with a sign-in")?;
        let signal = named(&outcomes, Network::Signal, "+15550001");
        check(signal.is_some_and(|outcome| outcome.follow_up == Some(DeviceTransferFollowUp::LinkFromPhone)), "Signal is on the checklist with link-from-phone")?;
        check(lock(&old.retired).is_empty(), "Add mode signs nothing out")?;
        Ok(())
    }

    /// The new device is already signed in to Slack another way. Moving the old device's
    /// workspaces must not replace that sign-in, and the old device must keep the workspaces
    /// that did not arrive.
    fn several_move_other_slack() -> Result<(), String> {
        let old = several_old()?;
        let new = MemHost::new("several-other")?;
        new.sign_in_stored(
            Network::Slack,
            &json!({ "cookie": "xoxd-other", "user_agent": "Test", "teams": [{ "id": "T09OWN", "name": "Own", "token": "xoxc-own", "url": "https://own.slack.com/" }] }),
        );
        let mut chosen = selection(&old);
        chosen.networks.retain(|account| account.network == Network::Slack);
        let (outcomes, _) = transfer(&old, &new, DeviceTransferMode::Move, chosen)?;
        check(new.has(Network::Slack, "T09OWN"), "the new device kept its own Slack sign-in")?;
        check(!new.has(Network::Slack, "T01PREMIER") && !new.has(Network::Slack, "T02PALAM"), "a different sign-in's workspaces were not folded in")?;
        for account in ["T01PREMIER", "T02PALAM"] {
            check(named(&outcomes, Network::Slack, account).is_some_and(|outcome| !outcome.ok && outcome.follow_up == Some(DeviceTransferFollowUp::SignIn)), "a workspace that did not arrive asks for a sign-in")?;
            check(!lock(&old.retired).iter().any(|(key, _)| key.network == Network::Slack && key.account == account), "Move keeps a workspace that did not arrive")?;
            check(old.has(Network::Slack, account), "the old device still has the workspace")?;
        }
        Ok(())
    }

    /// A Telegram account with a two-step password: the new device asks for it instead of waiting
    /// unseen, and Move keeps the old device signed in until it is given.
    fn telegram_password_move() -> Result<(), String> {
        let old = several_old()?;
        old.telegram_password.store(true, Ordering::SeqCst);
        let new = MemHost::new("telegram-password")?;
        let mut chosen = selection(&old);
        chosen.networks.retain(|account| account.network == Network::Telegram);
        let (outcomes, _) = transfer(&old, &new, DeviceTransferMode::Move, chosen)?;
        check(lock(&old.accepted).len() == 1, "the old device accepted the new one's login token")?;
        check(
            named(&outcomes, Network::Telegram, "t1").is_some_and(|outcome| !outcome.ok && outcome.follow_up == Some(DeviceTransferFollowUp::TelegramPassword)),
            "the new device asks for the two-step password",
        )?;
        check(old.has(Network::Telegram, "t1") && lock(&old.retired).is_empty(), "Move keeps Telegram on the old device until the password is given")?;
        Ok(())
    }

    /// Several accounts of one network, in turn.
    pub(crate) fn prove_device_transfer_accounts() -> Result<(), String> {
        for (name, scenario) in [("several-add", several_add as fn() -> Result<(), String>), ("several-move-other-slack", several_move_other_slack), ("telegram-password-move", telegram_password_move)] {
            scenario().map_err(|why| format!("{name}: {why}"))?;
            eprintln!("prove-device-transfer-accounts: {name} ok");
        }
        Ok(())
    }
}

/// Every scenario, in turn. The first failure is the answer.
pub fn prove_device_transfer() -> Result<(), String> {
    for (name, scenario) in [
        ("lan-add", lan_add as fn() -> Result<(), String>),
        ("relay-move", relay_move),
        ("three-strikes", three_strikes),
        ("move-dropped", move_dropped),
        ("lan-pin", lan_pin),
        ("offline-file", offline_file),
    ] {
        scenario().map_err(|why| format!("{name}: {why}"))?;
        eprintln!("prove-device-transfer: {name} ok");
    }
    Ok(())
}
