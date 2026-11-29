//! A Tiny server's blind rendezvous relay, and the other Tiny routes a transfer uses.
//!
//! The relay (tinyserver `crates/api/src/transfer.rs`): a signed-in device opens a mailbox
//! (`POST /v1/transfer/rendezvous`) that lives 5 minutes and keeps at most 32 messages of 16 KiB
//! and one blob; anyone with its 256-bit capability token reaches it with no session:
//! `GET/POST /v1/transfer/{token}/messages`, `PUT/GET /v1/transfer/{token}/blob`,
//! `DELETE /v1/transfer/{token}`. The server only ever sees ciphertext. A payload too big for
//! the messages that are left goes into the blob with the archives and sounds, and the message
//! names it ([`super::PAYLOAD_STREAM`]).
//!
//! The rest: `GET /v1/capabilities` (`device_handoff`, `transfer_relay`), the session handoff
//! (`POST /v1/auth/device-handoff`, `/redeem`), and registering a cross-signed device
//! (`PUT /v1/e2ee/devices/{id}`, `POST /v1/e2ee/key_packages`).

use super::{b64, e2ee_words, unb64, BulkFile, BulkSpec, Host, Link, Pending, Session};
use e2ee::transfer::{self as wire, HandshakeInit, SecretString, TransferChannel, TransferRole, TransferWire};
use protocol::DeviceTransferTransport;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One ordinary request.
const TIMEOUT: Duration = Duration::from_secs(15);
/// One long poll of the mailbox.
const POLL: u64 = 10;
/// A blob upload or download.
const BLOB_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Messages kept back for the new device's `committed` and an `abort`.
const RESERVED: usize = 2;
/// The largest blob this device downloads.
const MAX_BLOB: u64 = 512 * 1024 * 1024;

fn agent(timeout: Duration) -> ureq::Agent {
    crate::adapters::net::apply_proxy(ureq::Agent::config_builder())
        .tls_config(crate::tls::config())
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent("tinyclient")
        .build()
        .into()
}

const UNREACHABLE: &str = "Couldn't reach the Tiny server.";

/// One JSON request: the status and the body (`null` when there is none or it is not JSON).
/// Nothing of the request or the answer is logged: either may hold a token.
pub(crate) fn request(method: &str, url: &str, bearer: Option<&str>, body: Option<Value>, timeout: Duration) -> Result<(u16, Value), String> {
    let agent = agent(timeout);
    let auth = bearer.map(|token| format!("Bearer {token}"));
    let sent = match method {
        "GET" | "DELETE" => {
            let mut request = if method == "GET" { agent.get(url) } else { agent.delete(url) };
            if let Some(auth) = &auth {
                request = request.header("Authorization", auth);
            }
            request.call()
        }
        "POST" | "PUT" => {
            let mut request = if method == "POST" { agent.post(url) } else { agent.put(url) };
            if let Some(auth) = &auth {
                request = request.header("Authorization", auth);
            }
            match body {
                Some(body) => request.send_json(body),
                None => request.send_empty(),
            }
        }
        _ => return Err(UNREACHABLE.to_owned()),
    };
    let mut response = sent.map_err(|_| UNREACHABLE.to_owned())?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(UNREACHABLE.to_owned());
    }
    if status == 204 {
        return Ok((status, Value::Null));
    }
    Ok((status, response.body_mut().read_json().unwrap_or(Value::Null)))
}

fn url(origin: &str, path: &str) -> String {
    format!("{}{path}", origin.trim_end_matches('/'))
}

// ---------------------------------------------------------------------------------------------
// What a Tiny server can do.

/// `GET /v1/capabilities`, as a transfer reads it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Caps {
    /// The server answered (an older one may not know the route: 404, and nothing else).
    pub reachable: bool,
    pub features: Vec<String>,
    /// The owner's switch: `None` from a server that does not say.
    pub device_handoff: Option<bool>,
}

impl Caps {
    /// The server has the handoff routes at all.
    pub fn handoff_routes(&self) -> bool {
        self.features.iter().any(|feature| feature == "device_handoff")
    }

    /// The routes, and the owner allows them.
    pub fn handoff_allowed(&self) -> bool {
        self.handoff_routes() && self.device_handoff.unwrap_or(true)
    }

    pub fn relays(&self) -> bool {
        self.features.iter().any(|feature| feature == "transfer_relay")
    }
}

pub(crate) fn capabilities(origin: &str, token: &str) -> Caps {
    match request("GET", &url(origin, "/v1/capabilities"), Some(token), None, TIMEOUT) {
        Ok((200, body)) => Caps {
            reachable: true,
            features: body
                .get("features")
                .and_then(Value::as_array)
                .map(|all| all.iter().filter_map(Value::as_str).take(256).map(str::to_owned).collect())
                .unwrap_or_default(),
            device_handoff: body.get("device_handoff").and_then(Value::as_bool),
        },
        Ok(_) => Caps { reachable: true, ..Caps::default() },
        Err(_) => Caps::default(),
    }
}

/// What `POST /v1/auth/device-handoff` came to.
pub(crate) enum Handoff {
    Granted(SecretString),
    /// `403 handoff_disabled`: the owner turned it off. Never worked around.
    Disabled,
    /// `404`: a server from before the handoff.
    Missing,
    Failed(String),
}

pub(crate) fn issue_handoff(origin: &str, token: &str, pkce_challenge: &str, device_label: &str) -> Handoff {
    let body = json!({ "pkce_challenge": pkce_challenge, "device_label": device_label.chars().take(80).collect::<String>() });
    match request("POST", &url(origin, "/v1/auth/device-handoff"), Some(token), Some(body), TIMEOUT) {
        Ok((200 | 201, body)) => match body.get("grant_code").and_then(Value::as_str) {
            Some(code) if !code.is_empty() => Handoff::Granted(SecretString::new(code)),
            _ => Handoff::Failed("The server's answer could not be read.".to_owned()),
        },
        Ok((403, body)) if body.get("error").and_then(Value::as_str) == Some("handoff_disabled") => Handoff::Disabled,
        Ok((404 | 405, _)) => Handoff::Missing,
        Ok((429, _)) => Handoff::Failed("The server asked to slow down. Try again in a minute.".to_owned()),
        Ok((401, _)) => Handoff::Failed("The server signed this device out.".to_owned()),
        Ok((status, _)) => Handoff::Failed(format!("The server refused the handoff ({status}).")),
        Err(why) => Handoff::Failed(why),
    }
}

/// Why a redemption failed.
pub(crate) enum Redeem {
    /// `403 handoff_disabled`: turned off between the grant and now.
    Disabled,
    /// Spent, expired or not this verifier's: the same `401 invalid_grant` for all.
    Invalid,
    Failed(String),
}

/// `POST /v1/auth/device-handoff/redeem`: the new device's own session, in the shape of
/// `POST /v1/auth/token`.
pub(crate) fn redeem_handoff(origin: &str, grant_code: &str, verifier: &str) -> Result<Value, Redeem> {
    let body = json!({ "grant_code": grant_code, "pkce_verifier": verifier });
    match request("POST", &url(origin, "/v1/auth/device-handoff/redeem"), None, Some(body), TIMEOUT) {
        Ok((200, body)) => Ok(body),
        Ok((403, _)) => Err(Redeem::Disabled),
        Ok((400 | 401, _)) => Err(Redeem::Invalid),
        Ok((status, _)) => Err(Redeem::Failed(format!("The server could not open a session ({status})."))),
        Err(why) => Err(Redeem::Failed(why)),
    }
}

/// `GET /v1/me` with a session: the person as the server describes them.
pub(crate) fn me(origin: &str, token: &str) -> Option<Value> {
    match request("GET", &url(origin, "/v1/me"), Some(token), None, TIMEOUT) {
        Ok((200, body)) => Some(body),
        _ => None,
    }
}

/// `PUT /v1/e2ee/devices/{id}`: the new device, with the old one's cross-signature.
pub(crate) fn register_device(origin: &str, token: &str, device_id: &str, signature_key: &[u8], cross_signature: &[u8], label: &str) -> Result<(), String> {
    let body = json!({
        "signature_key": b64(signature_key),
        "cross_signature": b64(cross_signature),
        "label": label.chars().take(80).collect::<String>(),
    });
    match request("PUT", &url(origin, &format!("/v1/e2ee/devices/{device_id}")), Some(token), Some(body), TIMEOUT)? {
        // 409: registered already, by an earlier try.
        (200 | 201 | 204 | 409, _) => Ok(()),
        (status, _) => Err(format!("The server did not take this device's encryption key ({status}).")),
    }
}

/// `POST /v1/e2ee/key_packages`: the new device's public MLS key packages.
pub(crate) fn publish_keys(origin: &str, token: &str, device_id: &str, packages: &[Vec<u8>], last_resort: &[u8]) -> Result<(), String> {
    let body = json!({
        "device_id": device_id,
        "key_packages": packages.iter().map(|package| b64(package)).collect::<Vec<_>>(),
        "last_resort": b64(last_resort),
    });
    match request("POST", &url(origin, "/v1/e2ee/key_packages"), Some(token), Some(body), TIMEOUT)? {
        (200 | 201 | 204, _) => Ok(()),
        (status, _) => Err(format!("The server did not take this device's key packages ({status}).")),
    }
}

// ---------------------------------------------------------------------------------------------
// The mailbox.

/// One rendezvous: `https://<origin>/v1/transfer/<token>`. The URL is the capability: it is
/// never logged.
#[derive(Clone)]
pub(crate) struct Mailbox {
    base: String,
    deleted: Arc<AtomicBool>,
}

impl Mailbox {
    /// `POST /v1/transfer/rendezvous` on `origin`, with this device's session there.
    pub(crate) fn open(origin: &str, token: &str, dir: &Path) -> Result<Mailbox, String> {
        match request("POST", &url(origin, "/v1/transfer/rendezvous"), Some(token), None, TIMEOUT)? {
            (200 | 201, body) => {
                let capability = body.get("token").and_then(Value::as_str).filter(|token| token.len() == 43 && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
                let Some(capability) = capability else {
                    return Err("The server's answer could not be read.".to_owned());
                };
                Mailbox::from_url(&url(origin, &format!("/v1/transfer/{capability}")), dir)
            }
            (404 | 405, _) => Err("This server does not relay transfers.".to_owned()),
            (429, _) => Err("The server asked to slow down.".to_owned()),
            (status, _) => Err(format!("The server could not open a relay ({status}).")),
        }
    }

    pub(crate) fn from_url(relay_url: &str, dir: &Path) -> Result<Mailbox, String> {
        wire::validate_relay_url(relay_url).map_err(|_| "The code names a relay this client does not contact.".to_owned())?;
        let _ = dir;
        Ok(Mailbox { base: relay_url.trim_end_matches('/').to_owned(), deleted: Arc::new(AtomicBool::new(false)) })
    }

    pub(crate) fn url(&self) -> &str {
        &self.base
    }

    fn gone(status: u16) -> String {
        match status {
            404 => "The relay ran out (it keeps a transfer five minutes). Start again on both devices.".to_owned(),
            413 => "That was more than the relay takes.".to_owned(),
            429 => "The relay asked to slow down.".to_owned(),
            status => format!("The relay refused ({status})."),
        }
    }

    pub(crate) fn post(&self, sender: TransferRole, data: &[u8]) -> Result<(), String> {
        let body = json!({ "sender": sender.as_str(), "body": b64(data) });
        match request("POST", &format!("{}/messages", self.base), None, Some(body), TIMEOUT)? {
            (200 | 201, _) => Ok(()),
            (status, _) => Err(Mailbox::gone(status)),
        }
    }

    /// The messages after `after`: `(seq, sender, body)`.
    pub(crate) fn read(&self, after: i64, wait: u64) -> Result<Vec<(i64, String, Vec<u8>)>, String> {
        let path = format!("{}/messages?after={after}&wait={wait}", self.base);
        match request("GET", &path, None, None, Duration::from_secs(wait + 15))? {
            (200, Value::Array(rows)) => Ok(rows
                .iter()
                .take(wire::RELAY_MAX_MESSAGES + 1)
                .filter_map(|row| {
                    let body = unb64(row.get("body")?.as_str()?)?;
                    if body.len() > wire::RELAY_MESSAGE_MAX {
                        return None;
                    }
                    Some((row.get("seq")?.as_i64()?, row.get("sender")?.as_str()?.to_owned(), body))
                })
                .collect()),
            (200, _) => Err("The relay's answer could not be read.".to_owned()),
            (status, _) => Err(Mailbox::gone(status)),
        }
    }

    pub(crate) fn put_blob(&self, path: &Path, bytes: u64) -> Result<(), String> {
        let mut file = std::fs::File::open(path).map_err(|err| format!("The files to send could not be read: {err}"))?;
        let sent = agent(BLOB_TIMEOUT)
            .put(&format!("{}/blob", self.base))
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", &bytes.to_string())
            .send(ureq::SendBody::from_reader(&mut file));
        let response = sent.map_err(|_| UNREACHABLE.to_owned())?;
        match response.status().as_u16() {
            200 | 201 | 204 => Ok(()),
            status => Err(Mailbox::gone(status)),
        }
    }

    /// The blob into `to`. `Ok(false)` while it is not there yet.
    pub(crate) fn get_blob(&self, to: &Path, most: u64) -> Result<bool, String> {
        let sent = agent(BLOB_TIMEOUT).get(&format!("{}/blob", self.base)).call();
        let mut response = sent.map_err(|_| UNREACHABLE.to_owned())?;
        match response.status().as_u16() {
            200 => {}
            404 => return Ok(false),
            status => return Err(Mailbox::gone(status)),
        }
        let mut out = protocol::private::create(to).map_err(|err| format!("The staging folder could not be written: {err}"))?;
        let mut reader = response.body_mut().as_reader().take(most + 1);
        let copied = std::io::copy(&mut reader, &mut out).map_err(|_| "The relay stopped sending.".to_owned())?;
        if copied > most {
            return Err("The relay sent more than this device takes.".to_owned());
        }
        out.flush().map_err(|err| err.to_string())?;
        Ok(true)
    }

    /// `DELETE /v1/transfer/{token}`, once, whatever happened.
    pub(crate) fn delete(&self) {
        if !self.deleted.swap(true, Ordering::SeqCst) {
            let _ = request("DELETE", &self.base, None, None, TIMEOUT);
        }
    }
}

/// A mailbox on the first of this device's Tiny servers that relays transfers. `None` when none
/// does (or none answers): the code then names LAN addresses only.
pub(crate) fn open_any(host: &dyn Host) -> Option<Mailbox> {
    let dir = host.support_dir().join("transfer-staging");
    for account in host.tiny_accounts() {
        let caps = capabilities(&account.origin, account.token.expose());
        if !caps.relays() {
            continue;
        }
        match Mailbox::open(&account.origin, account.token.expose(), &dir) {
            Ok(mailbox) => return Some(mailbox),
            Err(why) => tracing::info!("chatd: transfer: a relay could not be opened: {why}"),
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// The link through it.

pub(crate) struct RelayLink {
    mailbox: Mailbox,
    mine: TransferRole,
    after: i64,
    /// Messages in the mailbox so far, both directions.
    used: usize,
    /// The other device's messages read but not yet opened.
    queued: VecDeque<Vec<u8>>,
    dir: PathBuf,
    /// The downloaded blob and how far into it the streams taken so far reach.
    blob: Option<(PathBuf, u64)>,
}

impl RelayLink {
    pub(crate) fn new(mailbox: Mailbox, mine: TransferRole, dir: &Path) -> RelayLink {
        RelayLink { mailbox, mine, after: 0, used: 0, queued: VecDeque::new(), dir: dir.to_owned(), blob: None }
    }

    /// A message in the clear: the handshake.
    pub(crate) fn post_raw(&mut self, data: &[u8]) -> Result<(), String> {
        self.mailbox.post(self.mine, data)?;
        self.used += 1;
        Ok(())
    }

    /// The other device's next raw message, `wait` at most.
    pub(crate) fn next_raw(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, String> {
        if let Some(next) = self.queued.pop_front() {
            return Ok(Some(next));
        }
        let seconds = wait.as_secs().min(POLL);
        let started = Instant::now();
        let rows = self.mailbox.read(self.after, seconds)?;
        for (seq, sender, body) in rows {
            self.after = self.after.max(seq);
            self.used = self.used.max(usize::try_from(seq).unwrap_or(usize::MAX));
            if sender != self.mine.as_str() {
                self.queued.push_back(body);
            }
        }
        if self.queued.is_empty() && seconds == 0 {
            // A zero wait answers at once: do not spin on the server.
            std::thread::sleep(wait.saturating_sub(started.elapsed()).min(Duration::from_millis(500)));
        }
        Ok(self.queued.pop_front())
    }
}

impl Link for RelayLink {
    fn transport(&self) -> DeviceTransferTransport {
        DeviceTransferTransport::Relay
    }

    fn send(&mut self, channel: &mut TransferChannel, message: &TransferWire) -> Result<(), String> {
        let pieces = channel.send_relay(message).map_err(e2ee_words)?;
        for piece in pieces {
            self.post_raw(&piece)?;
        }
        Ok(())
    }

    fn recv(&mut self, channel: &mut TransferChannel, wait: Duration) -> Result<Option<TransferWire>, String> {
        // A message in pieces is gathered by the channel across calls: a wait that ends between
        // two pieces loses nothing.
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next_raw(left)? {
                Some(raw) => {
                    if let Some(message) = channel.receive_relay(&raw).map_err(e2ee_words)? {
                        return Ok(Some(message));
                    }
                }
                None if Instant::now() >= deadline => return Ok(None),
                None => {}
            }
        }
    }

    fn fits(&self, plaintext: usize) -> bool {
        let pieces = plaintext.div_ceil(wire::MAX_RELAY_PLAINTEXT).max(1);
        plaintext <= wire::MAX_CONTROL_PLAINTEXT && self.used + pieces + RESERVED <= wire::RELAY_MAX_MESSAGES
    }

    fn deliver(&mut self, channel: &mut TransferChannel, control: &TransferWire, bulk: &[BulkFile], moved: &dyn Fn(u64)) -> Result<(), String> {
        if !bulk.is_empty() {
            // One blob per mailbox: every stream, in order, one after another.
            std::fs::create_dir_all(&self.dir).map_err(|err| err.to_string())?;
            let joined = self.dir.join(format!("relay-out-{}.bin", std::process::id()));
            let result = (|| {
                let mut out = protocol::private::create(&joined).map_err(|err| format!("The files to send could not be written: {err}"))?;
                let mut total = 0u64;
                for file in bulk {
                    let mut input = std::fs::File::open(&file.path).map_err(|err| format!("A file to send could not be read: {err}"))?;
                    let copied = std::io::copy(&mut input, &mut out).map_err(|err| format!("A file to send could not be read: {err}"))?;
                    if copied != file.bytes {
                        return Err("A file changed while it was being sent.".to_owned());
                    }
                    total += copied;
                }
                out.flush().map_err(|err| err.to_string())?;
                drop(out);
                self.mailbox.put_blob(&joined, total)?;
                moved(total);
                Ok(())
            })();
            let _ = std::fs::remove_file(&joined);
            result?;
        }
        self.send(channel, control)
    }

    fn receive_bulk(&mut self, specs: &[BulkSpec], dir: &Path, moved: &dyn Fn(u64)) -> Result<(), String> {
        if specs.is_empty() {
            return Ok(());
        }
        if self.blob.is_none() {
            let path = dir.join("relay-blob.bin");
            let deadline = Instant::now() + super::STEP;
            loop {
                if self.mailbox.get_blob(&path, MAX_BLOB)? {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("The files never reached the relay.".to_owned());
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            self.blob = Some((path, 0));
        }
        let Some((blob, offset)) = self.blob.as_mut() else {
            return Err("The files never reached the relay.".to_owned());
        };
        let mut input = std::fs::File::open(&blob).map_err(|err| err.to_string())?;
        std::io::Seek::seek(&mut input, std::io::SeekFrom::Start(*offset)).map_err(|err| err.to_string())?;
        let mut done = 0u64;
        for spec in specs {
            let path = spec.path(dir);
            let mut out = protocol::private::create(&path).map_err(|err| format!("The staging folder could not be written: {err}"))?;
            let mut hasher = Sha256::new();
            let mut left = spec.bytes;
            let mut buffer = vec![0u8; 64 * 1024];
            while left > 0 {
                let want = buffer.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                let n = input.read(&mut buffer[..want]).map_err(|err| err.to_string())?;
                if n == 0 {
                    return Err("The files that came are shorter than the other device said.".to_owned());
                }
                out.write_all(&buffer[..n]).map_err(|err| err.to_string())?;
                hasher.update(&buffer[..n]);
                left -= n as u64;
                done += n as u64;
                moved(done);
            }
            let sum: [u8; 32] = hasher.finalize().into();
            if !super::lan::same_sum(&sum, &spec.sha256) {
                return Err("A file that came does not match its checksum, so nothing was taken in.".to_owned());
            }
            *offset += spec.bytes;
        }
        Ok(())
    }

    fn linger(&mut self) {
        // The old device deletes the mailbox once it has read `committed`; deleting it first
        // would take `committed` with it. Wait for that, a little, then delete it anyway.
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            match self.mailbox.read(self.after, 2) {
                Ok(rows) => self.after = rows.iter().fold(self.after, |at, (seq, _, _)| at.max(*seq)),
                Err(_) => {
                    // Gone: the other device took it away.
                    self.mailbox.deleted.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
    }

    fn close(&mut self) {
        self.mailbox.delete();
        if let Some((blob, _)) = self.blob.take() {
            let _ = std::fs::remove_file(blob);
        }
    }
}

/// The device that shows the code, waiting on its mailbox: the other device's handshake, then
/// (the new device speaking first) the first message that opens.
pub(crate) fn wait_initiator(session: &Arc<Session>, mailbox: Mailbox, pending: &Pending, role: TransferRole, stop: &AtomicBool, tell: &SyncSender<super::lan::Won>) {
    let mut link = RelayLink::new(mailbox, role, &session.staging_dir());
    let deadline = Instant::now() + wire::CODE_TTL;
    while !stop.load(Ordering::SeqCst) && !session.stopped() && Instant::now() < deadline {
        let raw = match link.next_raw(Duration::from_secs(POLL)) {
            Ok(Some(raw)) => raw,
            Ok(None) => continue,
            Err(why) => {
                tracing::info!("chatd: transfer: the relay mailbox: {why}");
                return;
            }
        };
        let Ok(init) = HandshakeInit::parse(&raw) else {
            continue;
        };
        let Ok(mut channel) = pending.pending.accept(&init) else {
            continue;
        };
        let mut hello_sent = false;
        if role == TransferRole::New {
            if link.send(&mut channel, &super::apply::hello(session.host.as_ref())).is_err() {
                return;
            }
            hello_sent = true;
        }
        let first = loop {
            if stop.load(Ordering::SeqCst) || session.stopped() || Instant::now() >= deadline {
                return;
            }
            match link.recv(&mut channel, Duration::from_secs(POLL)) {
                Ok(Some(message)) => break Some(message),
                Ok(None) => {}
                Err(_) => break None,
            }
        };
        let Some(first) = first else {
            continue;
        };
        if pending.spent.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = tell.send(super::lan::Won { link: Box::new(link), channel, first, hello_sent });
        return;
    }
}
