//! An in-process tinyserver for encrypted text: as much of one as a direct message's first
//! messages need (devices, key packages, the group, the handshake feed, the messages), with the
//! real MLS flow on both ends. It keeps the rule of the real server that matters here: Adds wait
//! out a commit batch before the server signs them (`e2ee_commit_batch_secs`, 30 s by default),
//! and they are signed only when someone asks for the conversation or its feed. The batch is
//! counted in those asks here, so a test does not depend on the clock.

use super::*;
use e2ee::identity::DeviceKey;
use openmls::prelude::tls_codec::{DeserializeBytes as _, Serialize as _};
use openmls::prelude::{
    ExternalProposal, GroupEpoch, GroupId, KeyPackageIn, MlsMessageIn, MlsMessageOut,
    ProtocolMessage, ProtocolVersion, SenderExtensionIndex,
};
use openmls_rust_crypto::OpenMlsRustCrypto;
use openmls_traits::OpenMlsProvider as _;

const CONVERSATION: &str = "c0c0c0c0-c0c0-4c0c-8c0c-c0c0c0c0c0c0";
const ADA: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const BEA: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const CYD: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

struct Add {
    user: String,
    device: String,
    package: Vec<u8>,
    issued: bool,
}

struct Handshake {
    seq: i64,
    kind: &'static str,
    epoch: u64,
    data: Vec<u8>,
    for_device: Option<String>,
}

struct Server {
    key: DeviceKey,
    /// Asks that find unsigned Adds and leave them so: the commit batch not yet waited out.
    hold: usize,
    /// Asks for the conversation that fail, as a dropped connection does.
    fail: usize,
    devices: BTreeMap<String, Vec<Value>>,
    packages: HashMap<String, Vec<Vec<u8>>>,
    epoch: Option<u64>,
    leaves: Vec<(String, String)>,
    joined: HashMap<String, u64>,
    pending: Vec<Add>,
    /// Revoked devices still in the group, and whether their Remove was signed.
    removing: Vec<(String, bool)>,
    feed: Vec<Handshake>,
    messages: Vec<Value>,
    /// Every request line, as "METHOD path", for tests that assert what was not asked.
    seen: Vec<String>,
    /// Sealed reaction blobs, in `seq` order.
    blobs: Vec<Value>,
    /// Reaction list rows a misbehaving server adds: no id, no ciphertext, position only.
    junk: Vec<Value>,
}

struct Fake {
    server: Arc<Mutex<Server>>,
    base: String,
}

impl Fake {
    fn start(hold: usize) -> Fake {
        let server = Arc::new(Mutex::new(Server {
            key: DeviceKey::generate().unwrap(),
            hold,
            fail: 0,
            devices: BTreeMap::new(),
            packages: HashMap::new(),
            epoch: None,
            leaves: Vec::new(),
            joined: HashMap::new(),
            pending: Vec::new(),
            removing: Vec::new(),
            feed: Vec::new(),
            messages: Vec::new(),
            seen: Vec::new(),
            blobs: Vec::new(),
            junk: Vec::new(),
        }));
        let serving = server.clone();
        let base = crate::adapters::tiny::serve(move |request| {
            let (status, body) = lock(&serving).answer(request);
            crate::adapters::tiny::http(status, "-", &body.to_string())
        });
        Fake { server, base }
    }

    /// The conversation's rows, as the read takes them.
    fn read(&self, device: &mut Device) -> HashMap<String, Read> {
        let messages = lock(&self.server).messages.clone();
        let rows: Vec<Row> = messages
            .iter()
            .map(|row| Row {
                id: row["id"].as_str().unwrap(),
                author_id: row["author_id"].as_str().unwrap(),
                kind: "message",
                ciphertext: row["ciphertext"].as_str(),
                epoch: row["epoch"].as_u64().unwrap(),
                generation: None,
                group_id: None,
                created_at: "2026-11-05T00:00:00Z",
                device_id: row["device_id"].as_str().unwrap(),
                target_id: None,
                client_id: row["client_id"].as_str(),
            })
            .collect();
        device.read(CONVERSATION, &rows)
    }
}

impl Server {
    fn answer(&mut self, request: &str) -> (u16, Value) {
        let (head, body) = request.split_once("\r\n\r\n").unwrap_or((request, ""));
        let mut line = head.lines().next().unwrap_or("").split(' ');
        let (method, target) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let param = |name: &str| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                .unwrap_or("")
                .to_owned()
        };
        let caller = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                let token = value.trim().strip_prefix("Bearer ")?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| token.to_owned())
            })
            .unwrap_or_default();
        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let conversation = format!("/v1/e2ee/conversations/{CONVERSATION}");
        self.seen.push(format!("{method} {path}"));
        match method {
            "GET" if matches!(path, "/v1/channels" | "/v1/rooms") => (200, json!([])),
            "GET" if path == "/v1/directs" => (200, json!([{
                "id": CONVERSATION, "e2ee": true,
                "peer": {"user_id": if caller == ADA { BEA } else { ADA }, "display_name": "Peer"}
            }])),
            "GET" if path == "/v1/capabilities" => (
                200,
                json!({ "features": ["e2ee_text"], "e2ee_text": "optional" }),
            ),
            "GET" if path.starts_with("/v1/e2ee/users/") => {
                let user = path
                    .trim_start_matches("/v1/e2ee/users/")
                    .trim_end_matches("/devices");
                let rows = self.devices.get(user).cloned().unwrap_or_default();
                (200, Value::Array(rows))
            }
            "PUT" if path.starts_with("/v1/e2ee/devices/") => {
                let id = path.trim_start_matches("/v1/e2ee/devices/").to_owned();
                let at = format!("2026-11-05T00:{:02}:{:02}Z", self.seen.len() / 60 % 60, self.seen.len() % 60);
                let rows = self.devices.entry(caller).or_default();
                if !rows.is_empty() && body["cross_signature"].is_null() {
                    return (400, json!({ "error": "cross_signature_required" }));
                }
                rows.push(json!({ "device_id": id, "signature_key": body["signature_key"], "cross_signature": body["cross_signature"], "created_at": at }));
                (201, json!({}))
            }
            "DELETE" if path.starts_with("/v1/e2ee/devices/") => {
                let id = path.trim_start_matches("/v1/e2ee/devices/").to_owned();
                self.devices.entry(caller).or_default().retain(|row| row["device_id"] != id.as_str());
                self.packages.remove(&id);
                if self.leaves.iter().any(|(_, leaf)| *leaf == id) {
                    self.removing.push((id, false));
                }
                (200, json!({}))
            }
            "GET" if path == "/v1/e2ee/key_packages/count" => {
                let remaining = self.packages.get(&param("device_id")).map_or(0, Vec::len);
                (200, json!({ "remaining": remaining }))
            }
            "POST" if path == "/v1/e2ee/key_packages" => {
                let device = body["device_id"].as_str().unwrap_or("").to_owned();
                let packages = body["key_packages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|package| unb64(package.as_str()?));
                self.packages.entry(device).or_default().extend(packages);
                (200, json!({}))
            }
            "GET" if path == conversation => {
                if self.fail > 0 {
                    self.fail -= 1;
                    return (503, json!({ "error": "unavailable" }));
                }
                self.issue();
                (200, self.info())
            }
            "POST" if path == format!("{conversation}/group") => {
                if self.epoch.is_some() {
                    return (409, json!({ "error": "group_exists" }));
                }
                let device = body["device_id"].as_str().unwrap_or("").to_owned();
                self.epoch = Some(0);
                self.leaves.push((caller, device.clone()));
                self.joined.insert(device, 0);
                self.issue();
                (201, json!({ "epoch": 0 }))
            }
            "GET" if path == format!("{conversation}/handshake") => {
                self.issue();
                let after: i64 = param("after").parse().unwrap_or(0);
                let device = param("device_id");
                let joined = self.joined.get(&device).copied();
                let rows: Vec<Value> = self
                    .feed
                    .iter()
                    .filter(|row| row.seq > after)
                    .filter(|row| match row.kind {
                        "welcome" => row.for_device.as_deref() == Some(device.as_str()),
                        _ => joined.is_some_and(|joined| row.epoch >= joined),
                    })
                    .map(|row| json!({ "seq": row.seq, "kind": row.kind, "epoch": row.epoch, "data": b64(&row.data) }))
                    .collect();
                (200, Value::Array(rows))
            }
            "POST" if path == format!("{conversation}/commit") => self.commit(&body),
            "POST" if path == format!("/v1/conversations/{CONVERSATION}/messages") => {
                self.post(&caller, &body)
            }
            "GET"
                if path == format!("/v1/conversations/{CONVERSATION}/messages")
                    || (path.starts_with("/v1/messages/") && path.ends_with("/thread")) =>
            {
                let rows: Vec<Value> = self
                    .messages
                    .iter()
                    .map(|row| {
                        json!({
                            "id": row["id"],
                            "author_id": row["author_id"],
                            "created_at": "2026-11-05T00:00:00Z",
                            "ciphertext": row["ciphertext"],
                            "epoch": row["epoch"],
                            "device_id": row["device_id"],
                            "reactions": [],
                        })
                    })
                    .collect();
                (200, json!({ "messages": rows, "next_before": null }))
            }
            // What the real server says to a plaintext reaction on an encrypted message.
            "PUT" | "DELETE" if path.starts_with("/v1/messages/") && path.ends_with("/reactions") => {
                (400, json!({ "error": "e2ee_required" }))
            }
            "POST" if path == format!("{conversation}/reactions") => self.reaction(&caller, &body),
            "GET" if path == format!("{conversation}/reactions") => {
                let after: i64 = param("after").parse().unwrap_or(0);
                let mut rows: Vec<Value> = self
                    .blobs
                    .iter()
                    .filter(|row| row["seq"].as_i64().unwrap_or(0) > after)
                    .cloned()
                    .collect();
                rows.extend(
                    self.junk
                        .iter()
                        .filter(|row| row["seq"].as_i64().unwrap_or(0) > after)
                        .cloned(),
                );
                (200, Value::Array(rows))
            }
            _ => (404, json!({ "error": "not_found" })),
        }
    }

    fn push(&mut self, kind: &'static str, epoch: u64, data: Vec<u8>, for_device: Option<String>) {
        let seq = self.feed.len() as i64 + 1;
        self.feed.push(Handshake {
            seq,
            kind,
            epoch,
            data,
            for_device,
        });
    }

    /// Every device of the three people that is neither in the group nor waiting gets an Add, with
    /// one of its key packages.
    fn reconcile(&mut self) {
        if self.epoch.is_none() {
            return;
        }
        for user in [ADA, BEA, CYD] {
            for row in self.devices.get(user).cloned().unwrap_or_default() {
                let device = row["device_id"].as_str().unwrap().to_owned();
                if self.leaves.iter().any(|(_, leaf)| *leaf == device)
                    || self.pending.iter().any(|add| add.device == device)
                {
                    continue;
                }
                let Some(package) = self
                    .packages
                    .get_mut(&device)
                    .filter(|all| !all.is_empty())
                    .map(|all| all.remove(0))
                else {
                    continue;
                };
                self.pending.push(Add {
                    user: user.to_owned(),
                    device,
                    package,
                    issued: false,
                });
            }
        }
    }

    /// Signs the waiting Adds into one proposals message, once the batch is waited out.
    fn issue(&mut self) {
        self.reconcile();
        if !self.pending.iter().any(|add| !add.issued) && self.removing.iter().all(|(_, issued)| *issued) {
            return;
        }
        if self.hold > 0 {
            self.hold -= 1;
            return;
        }
        let epoch = self.epoch.unwrap();
        let crypto = OpenMlsRustCrypto::default();
        let group = GroupId::from_slice(&uuid(CONVERSATION).unwrap());
        let mut batch: Vec<MlsMessageOut> = Vec::new();
        for (device, issued) in self.removing.iter_mut().filter(|(_, issued)| !issued) {
            let leaf = self.leaves.iter().position(|(_, leaf)| leaf == device).unwrap();
            batch.push(
                ExternalProposal::new_remove::<OpenMlsRustCrypto>(
                    openmls::prelude::LeafNodeIndex::new(leaf as u32),
                    group.clone(),
                    GroupEpoch::from(epoch),
                    &self.key,
                    SenderExtensionIndex::new(0),
                )
                .unwrap(),
            );
            *issued = true;
        }
        for add in self.pending.iter_mut().filter(|add| !add.issued) {
            let package = KeyPackageIn::tls_deserialize_exact_bytes(&add.package)
                .unwrap()
                .validate(crypto.crypto(), ProtocolVersion::Mls10)
                .unwrap();
            batch.push(
                ExternalProposal::new_add::<OpenMlsRustCrypto>(
                    package,
                    group.clone(),
                    GroupEpoch::from(epoch),
                    &self.key,
                    SenderExtensionIndex::new(0),
                )
                .unwrap(),
            );
            add.issued = true;
        }
        let data = batch.tls_serialize_detached().unwrap();
        self.push("proposals", epoch, data, None);
    }

    fn info(&self) -> Value {
        let members: Vec<Value> = self
            .leaves
            .iter()
            .enumerate()
            .map(|(leaf, (user, device))| json!({ "user_id": user, "device_id": device, "leaf_index": leaf }))
            .collect();
        let pending: Vec<Value> = self
            .pending
            .iter()
            .map(|add| json!({ "op": "add", "user_id": add.user, "device_id": add.device, "issued": add.issued }))
            .collect();
        json!({
            "e2ee": true,
            "epoch": self.epoch,
            "external_sender": b64(&self.key.public_key()),
            "members": members,
            "pending": pending,
        })
    }

    fn commit(&mut self, body: &Value) -> (u16, Value) {
        let Some(epoch) = self
            .epoch
            .filter(|epoch| body["epoch"].as_u64() == Some(*epoch))
        else {
            return (409, json!({ "error": "stale_epoch" }));
        };
        if !self.pending.iter().any(|add| add.issued) && !self.removing.iter().any(|(_, issued)| *issued) {
            return (400, json!({ "error": "no_proposals" }));
        }
        let commit = unb64(body["commit"].as_str().unwrap_or("")).unwrap();
        self.push("commit", epoch, commit, None);
        for welcome in body["welcomes"].as_array().into_iter().flatten() {
            let data = unb64(welcome["data"].as_str().unwrap()).unwrap();
            let device = welcome["device_id"].as_str().unwrap().to_owned();
            self.push("welcome", epoch + 1, data, Some(device));
        }
        let (added, waiting): (Vec<Add>, Vec<Add>) =
            self.pending.drain(..).partition(|add| add.issued);
        self.pending = waiting;
        for (device, _) in self.removing.extract_if(.., |(_, issued)| *issued) {
            self.leaves.retain(|(_, leaf)| *leaf != device);
        }
        for add in added {
            self.joined.insert(add.device.clone(), epoch + 1);
            self.leaves.push((add.user, add.device));
        }
        self.epoch = Some(epoch + 1);
        (200, json!({}))
    }

    fn post(&mut self, caller: &str, body: &Value) -> (u16, Value) {
        let device = body["device_id"].as_str().unwrap_or("").to_owned();
        if body["epoch"].as_u64() != self.epoch {
            return (409, json!({ "error": "stale_epoch" }));
        }
        if !self.leaves.iter().any(|(_, leaf)| *leaf == device) {
            return (403, json!({ "error": "not_in_group" }));
        }
        let id = format!("00000000-0000-4000-8000-{:012}", self.messages.len() + 1);
        self.messages.push(json!({ "id": id, "author_id": caller, "ciphertext": body["ciphertext"], "epoch": body["epoch"], "device_id": device, "client_id": body["client_id"] }));
        (201, json!({ "id": id }))
    }

    /// What the real server's `POST /v1/e2ee/conversations/{id}/reactions` holds: the same
    /// epoch, membership and client id checks, and the ciphertext must carry the reaction's
    /// authenticated data (`docs/e2ee-text.md`, section 8). The blob is otherwise opaque.
    fn reaction(&mut self, caller: &str, body: &Value) -> (u16, Value) {
        let device = body["device_id"].as_str().unwrap_or("").to_owned();
        let client = body["client_id"].as_str().unwrap_or("");
        if client.is_empty() || client.len() > 64 || client.chars().any(|c| c.is_control()) {
            return (400, json!({ "error": "invalid" }));
        }
        if body["epoch"].as_u64() != self.epoch {
            return (409, json!({ "error": "stale_epoch" }));
        }
        if !self.leaves.iter().any(|(_, leaf)| *leaf == device) {
            return (403, json!({ "error": "not_in_group" }));
        }
        let Some(data) = unb64(body["ciphertext"].as_str().unwrap_or("")) else {
            return (400, json!({ "error": "bad_e2ee" }));
        };
        let Ok(message) = MlsMessageIn::tls_deserialize_exact_bytes(&data) else {
            return (400, json!({ "error": "bad_e2ee" }));
        };
        let Ok(protocol) = message.try_into_protocol_message() else {
            return (400, json!({ "error": "bad_e2ee" }));
        };
        let epoch = body["epoch"].as_u64().unwrap_or(0);
        let private = match &protocol {
            ProtocolMessage::PrivateMessage(private) => private,
            _ => return (400, json!({ "error": "bad_e2ee" })),
        };
        if protocol.group_id().as_slice() != uuid(CONVERSATION).unwrap()
            || protocol.epoch().as_u64() != epoch
            || private.aad() != reaction_aad(CONVERSATION).as_slice()
        {
            return (400, json!({ "error": "bad_e2ee" }));
        }
        if let Some(kept) = self.blobs.iter().find(|row| {
            row["device_id"] == body["device_id"] && row["client_id"] == body["client_id"]
        }) {
            return (
                200,
                json!({
                    "id": kept["id"], "ciphertext": kept["ciphertext"], "epoch": kept["epoch"],
                    "created_at": "2026-11-05T00:00:00Z", "seq": kept["seq"], "created": false
                }),
            );
        }
        let id = format!("00000000-0000-4000-8000-{:012}", 1000 + self.blobs.len() + 1);
        let seq = self.blobs.len() as i64 + 1;
        self.blobs.push(json!({
            "id": id, "author_id": caller, "device_id": device, "client_id": body["client_id"],
            "ciphertext": body["ciphertext"], "epoch": epoch, "seq": seq
        }));
        (
            201,
            json!({
                "id": id, "ciphertext": body["ciphertext"], "epoch": epoch,
                "created_at": "2026-11-05T00:00:00Z", "seq": seq, "created": true
            }),
        )
    }
}

/// The authenticated data the real server demands of a reaction ciphertext: the message label,
/// the `reaction` kind, no target, then the conversation (`crates/api/src/e2ee_text/mls.rs`).
fn reaction_aad(conversation: &str) -> Vec<u8> {
    let mut aad = b"tiny-e2ee-v1 msg".to_vec();
    aad.push(0);
    aad.extend_from_slice(b"reaction");
    aad.push(0);
    aad.push(0);
    aad.extend_from_slice(conversation.as_bytes());
    aad
}

/// A device of `user` against the fake, in a directory of its own, with keys of its own.
fn device(fake: &Fake, user: &str, name: &str) -> Device {
    let device = later_device(fake, user, name);
    assert_eq!(device.state, DeviceState::Ready, "{name} is a first device");
    device
}

/// [`device`], for a person who may have one already: then it waits to be approved.
fn later_device(fake: &Fake, user: &str, name: &str) -> Device {
    let saved = Saved {
        base_url: fake.base.clone(),
        token: user.to_owned(),
        user_id: user.to_owned(),
        email: None,
        display_name: name.to_owned(),
        role: "member".to_owned(),
        plain_http_ok: false,
        e2ee: Some(Secrets::generate().unwrap()),
    };
    let mut device = Device::new(&saved);
    static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let made = MADE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    device.dir = std::env::temp_dir().join(format!(
        "chatd-e2ee-fake-{}-{name}-{made}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&device.dir);
    device.enrol();
    device
}

/// Bea's only device is gone and she signs in on another: what a person sees after losing a
/// computer, or after being handed a reset account.
fn bea_starts_over(fake: &Fake, ada: &mut Device) -> Device {
    ada.sync(CONVERSATION).unwrap();
    let old = device(fake, BEA, "bea-old");
    ada.sync(CONVERSATION).unwrap();
    assert!(lock(&fake.server).leaves.iter().any(|(user, _)| user == BEA), "the old device is in");
    drop(old);
    let mut fresh = later_device(fake, BEA, "bea-new");
    assert!(matches!(fresh.state, DeviceState::AwaitingApproval { .. }), "{:?}", fresh.state);
    fresh.start_over().unwrap();
    assert_eq!(fresh.state, DeviceState::Ready);
    ada.heard("e2ee.device", &json!({ "user_id": BEA }));
    let _ = ada.sync(CONVERSATION);
    let _ = fresh.sync(CONVERSATION);
    fresh
}

fn in_group(device: &mut Device) -> bool {
    device.engine().unwrap().has_group(ConversationId::parse(CONVERSATION).unwrap())
}

#[test]
fn someone_who_starts_over_is_let_back_in_without_a_click_and_the_chat_says_so_once() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "ada");
    let mut bea = bea_starts_over(&fake, &mut ada);
    assert!(in_group(&mut bea), "Ada's device lets the new one in by itself");
    let from_bea = bea.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("I'm back"), &[]).unwrap();
    assert_eq!(text(&fake.read(&mut ada), &id_of(&from_bea)), "I'm back");
    let from_ada = ada.post(CONVERSATION, "c-2", Kind::Message, None, &Envelope::message("welcome"), &[]).unwrap();
    assert_eq!(text(&fake.read(&mut bea), &id_of(&from_ada)), "welcome");
    assert_eq!(ada.notices(), BTreeMap::from([(CONVERSATION.to_owned(), BTreeSet::from([BEA.to_owned()]))]));
    ada.noticed(CONVERSATION);
    ada.sync(CONVERSATION).unwrap();
    assert!(ada.notices().is_empty(), "said once");
}

#[test]
fn someone_verified_who_starts_over_waits_for_the_person_to_accept() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "ada");
    ada.notes.verified.insert(BEA.to_owned(), "the number Ada compared".to_owned());
    let mut bea = bea_starts_over(&fake, &mut ada);
    assert!(!in_group(&mut bea), "a verified person is never swapped silently");
    assert!(ada.notes.changed.contains(BEA));
    assert!(ada.notices().is_empty());
    ada.accept_identity(BEA).unwrap();
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    assert!(in_group(&mut bea));
}

#[test]
fn starting_over_with_two_old_devices_still_lets_the_next_one_in() {
    let fake = Fake::start(0);
    let approved = |by: &mut Device, name: &str| {
        let mut next = later_device(&fake, BEA, name);
        let DeviceState::AwaitingApproval { code } = next.state.clone() else { panic!("{:?}", next.state) };
        by.approve(&code, &|| false).unwrap();
        next.enrol();
        assert_eq!(next.state, DeviceState::Ready);
        next
    };
    let mut first = device(&fake, BEA, "bea-first");
    drop(approved(&mut first, "bea-second"));
    drop(first);
    let mut fresh = later_device(&fake, BEA, "bea-fresh");
    fresh.start_over().unwrap();
    let mut phone = approved(&mut fresh, "bea-phone");
    for _ in 0..2 {
        fresh.sync(CONVERSATION).unwrap();
        phone.sync(CONVERSATION).unwrap();
    }
    assert!(in_group(&mut phone), "the device that started over vouches for the next");
}

#[test]
fn starting_over_on_a_device_that_is_set_up_removes_nothing() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "ada");
    ada.start_over().unwrap();
    assert!(!lock(&fake.server).seen.iter().any(|line| line.starts_with("DELETE")));
}

fn text(read: &HashMap<String, Read>, id: &str) -> String {
    match read.get(id) {
        Some(Read::Opened(opened) | Read::Legacy(opened)) => opened.text.clone(),
        Some(Read::Undecryptable) => protocol::UNDECRYPTABLE.to_owned(),
        Some(Read::Edit) => "(edit)".to_owned(),
        None => "(absent)".to_owned(),
    }
}

fn id_of(answer: &Value) -> String {
    answer["id"].as_str().unwrap().to_owned()
}

/// Lab prove: Ada's first message opens for Bea when the send waits out the commit batch.
pub(crate) fn prove_first_encrypted_message() -> Result<(), String> {
    let fake = Fake::start(3);
    let ada: Shared = Arc::new(Mutex::new(device(&fake, ADA, "ada")));
    let mut bea = device(&fake, BEA, "bea");
    let hello = Envelope::message("hello Bea");
    let answer = send(&ada, CONVERSATION, "c-1", Kind::Message, None, &hello, &[])
        .map_err(|err| format!("Ada's first message: {err}"))?;
    let first = id_of(&answer);
    lock(&fake.server).hold = 0;
    lock(&ada)
        .sync(CONVERSATION)
        .map_err(|err| format!("Ada commits the Adds: {err}"))?;
    let read = fake.read(&mut bea);
    let opened = text(&read, &first);
    if opened != "hello Bea" {
        return Err(format!("Bea saw {opened:?}, not hello Bea"));
    }
    let reply = Envelope::message("hi Ada");
    let answer = bea
        .post(CONVERSATION, "c-2", Kind::Message, None, &reply, &[])
        .map_err(|err| format!("Bea answers: {err}"))?;
    let read = fake.read(&mut lock(&ada));
    if text(&read, &id_of(&answer)) != "hi Ada" {
        return Err("Ada did not open Bea's reply".into());
    }
    if text(&read, &first) != "hello Bea" {
        return Err("Ada lost her own first message".into());
    }
    Ok(())
}

/// The server signs the Adds of a new conversation only after its commit batch: the first
/// message waits for the other person to be in the group, rather than go to a group of one.
#[test]
fn the_first_message_of_a_new_conversation_opens_for_the_other_person() {
    prove_first_encrypted_message().expect("first message opens for the other person");
}

/// The server unreachable at launch left the device "not set up" until chatd restarted.
#[test]
fn a_device_that_could_not_reach_the_server_at_launch_enrols_when_it_answers() {
    let fake = Fake::start(0);
    let mut device = device(&fake, ADA, "late-launch");
    device.engine = None;
    let unreachable = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    device.saved.base_url = format!("http://{}", unreachable.local_addr().unwrap());
    drop(unreachable);
    device.enrol();
    assert!(matches!(device.state, DeviceState::Failed { .. }), "{:?}", device.state);
    assert!(!device.retry_if_failed(), "still unreachable");
    device.saved.base_url = fake.base.clone();
    assert!(device.retry_if_failed(), "{:?}", device.state);
    assert!(!device.retry_if_failed(), "a ready device is left alone");
}

#[test]
fn resuming_after_publishing_conversations_settles_an_add_missed_while_offline() {
    let fake = Fake::start(0);
    let mut creator = device(&fake, ADA, "offline-creator");
    creator.sync(CONVERSATION).unwrap();
    assert_eq!(lock(&fake.server).epoch, Some(0));
    // The creator is now offline. The new recipient can trigger a signed Add,
    // but cannot commit it or join until the creator processes it.
    let mut recipient = device(&fake, BEA, "waiting-recipient");
    recipient.sync(CONVERSATION).unwrap();
    assert!(!recipient.engine().unwrap().has_group(ConversationId::parse(CONVERSATION).unwrap()));
    assert!(lock(&fake.server).pending.iter().any(|add| add.issued));

    let creator_saved = creator.saved.clone();
    let recipient_saved = recipient.saved.clone();
    let creator = Arc::new(Mutex::new(creator));
    let recipient = Arc::new(Mutex::new(recipient));
    let registry_key = |saved: &Saved| (saved.base_url.clone(), saved.user_id.clone());
    struct Registered(Vec<(String, String)>);
    impl Drop for Registered {
        fn drop(&mut self) {
            let mut registry = lock(devices());
            for key in &self.0 {
                registry.remove(key);
            }
        }
    }
    let _registered = Registered(vec![registry_key(&creator_saved), registry_key(&recipient_saved)]);
    lock(devices()).insert(registry_key(&creator_saved), creator.clone());
    lock(devices()).insert(registry_key(&recipient_saved), recipient.clone());
    let context = |saved: &Saved| {
        let hub = Arc::new(crate::hub::Hub::new(crate::store::Store::open(Path::new(":memory:")).unwrap()));
        crate::adapters::local(protocol::AccountKey { network: protocol::Network::Tiny, account: saved.user_id.clone() }, hub)
    };
    let (_adapter, creator_ctx, _inbox) = context(&creator_saved);
    // Navigation refreshes the list too, but must not start membership workers.
    super::super::messages::publish(&creator_ctx, &creator_saved, &HashMap::new());
    assert!(!lock(&creator).membership_nudge);
    assert_eq!(lock(&fake.server).epoch, Some(0));
    // Startup and socket ready/resume explicitly nudge after list publication.
    resume(&creator_saved);
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock(&fake.server).epoch == Some(0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let committed = lock(&fake.server).epoch == Some(1);
    if committed {
        let (_adapter, ctx, _inbox) = context(&recipient_saved);
        super::super::messages::publish(&ctx, &recipient_saved, &HashMap::new());
        resume(&recipient_saved);
        while !lock(&recipient).engine().unwrap().has_group(ConversationId::parse(CONVERSATION).unwrap()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let joined = lock(&recipient).engine().unwrap().has_group(ConversationId::parse(CONVERSATION).unwrap());
    assert!(committed, "returning creator must commit the missed Add without opening or sending a message");
    assert!(joined, "returning recipient must take its Welcome without a live hint");
    let answer = lock(&recipient).post(CONVERSATION, "after-resume", Kind::Message, None, &Envelope::message("joined after reconnect"), &[]).unwrap();
    assert_eq!(text(&fake.read(&mut lock(&creator)), &id_of(&answer)), "joined after reconnect");
}

/// A row that did not open because this device was not in the group yet (here, the sync of the
/// read failed) is read again when the group arrives, not only when another message does.
#[test]
fn a_message_that_did_not_open_for_want_of_the_group_is_read_again_when_it_arrives() {
    let fake = Fake::start(0);
    let ada: Shared = Arc::new(Mutex::new(device(&fake, ADA, "ada")));
    let mut bea = device(&fake, BEA, "bea");
    let hello = Envelope::message("hello Bea");
    let first = id_of(
        &send(&ada, CONVERSATION, "c-1", Kind::Message, None, &hello, &[])
            .expect("Ada's first message goes"),
    );
    lock(&fake.server).fail = 1;
    let read = fake.read(&mut bea);
    assert_eq!(text(&read, &first), protocol::UNDECRYPTABLE);
    let (commands, inbox) = std::sync::mpsc::channel();
    bea.commands = Some(commands);
    bea.heard(
        "e2ee.handshake",
        &json!({ "conversation_id": CONVERSATION }),
    );
    assert!(
        matches!(inbox.try_recv(), Ok(crate::adapters::Command::Backfill(id)) if id == CONVERSATION),
        "the handshake that brings the group asks for the rows again"
    );
    let read = fake.read(&mut bea);
    assert_eq!(text(&read, &first), "hello Bea");
    bea.heard(
        "e2ee.handshake",
        &json!({ "conversation_id": CONVERSATION }),
    );
    assert!(matches!(inbox.try_recv(), Ok(crate::adapters::Command::Backfill(id)) if id == CONVERSATION),
        "later handshakes also refresh rows for linked-device catch-up");
}

/// Lab prove: a reaction in an encrypted conversation goes out sealed and lands on the message
/// when its echo comes back. The lab sets `TINYCLIENT_PROVE=tiny-e2ee-reaction`.
pub(crate) fn prove_encrypted_reaction() -> Result<(), String> {
    encrypted_reaction_round_trip().map_err(|err| format!("sealed reaction: {err}"))
}

/// Lab prove: encrypted reaction reload + custom-emoji persistence, stale plaintext row
/// `400 e2ee_required` auto-upgrade + sealed retry, and bounded per-account live E2EE event
/// worker delivery. The lab sets `TINYCLIENT_PROVE=core-e2ee-security`.
pub(crate) fn prove_core_e2ee_security() -> Result<(), String> {
    core_e2ee_reload_and_custom_emoji().map_err(|err| format!("reload & custom emoji: {err}"))?;
    core_e2ee_required_retry_and_worker().map_err(|err| format!("e2ee_required & worker: {err}"))?;
    Ok(())
}

fn core_e2ee_reload_and_custom_emoji() -> Result<(), String> {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "prove-reload-ada");
    let mut bea = device(&fake, BEA, "prove-reload-bea");
    ada.sync(CONVERSATION).map_err(|err| format!("Ada joins: {err}"))?;
    bea.sync(CONVERSATION).map_err(|err| format!("Bea joins: {err}"))?;
    ada.sync(CONVERSATION).map_err(|err| format!("Ada settles: {err}"))?;
    let first = id_of(
        &ada.post(
            CONVERSATION,
            "c-1",
            Kind::Message,
            None,
            &Envelope::message("hello"),
            &[],
        )
        .map_err(|err| format!("Ada posts: {err}"))?,
    );
    ada.react(CONVERSATION, &first, "\u{1f44d}", true)
        .map_err(|err| format!("Ada unicode react: {err}"))?;
    ada.react(CONVERSATION, &first, ":party_parrot:", true)
        .map_err(|err| format!("Ada custom react: {err}"))?;
    let landed = bea.heard_reaction(CONVERSATION);
    if landed.len() != 2 {
        return Err(format!("expected 2 folded reactions, got {landed:?}"));
    }
    let saved_bea = bea.saved.clone();
    let shared = Arc::new(Mutex::new(bea));
    struct Registered(Saved);
    impl Drop for Registered {
        fn drop(&mut self) {
            lock(devices()).remove(&(self.0.base_url.clone(), self.0.user_id.clone()));
            super::super::messages::stop_e2ee_worker(&self.0);
        }
    }
    let _registered = Registered(saved_bea.clone());
    lock(devices()).insert((saved_bea.base_url.clone(), saved_bea.user_id.clone()), Arc::clone(&shared));
    let hub = Arc::new(crate::hub::Hub::new(
        crate::store::Store::open(Path::new(":memory:")).map_err(|err| err.to_string())?,
    ));
    let account = protocol::AccountKey {
        network: protocol::Network::Tiny,
        account: saved_bea.user_id.clone(),
    };
    let (_adapter, ctx, _inbox) = crate::adapters::local(account.clone(), hub);
    let mut row = crate::store::ConversationRow::new(
        CONVERSATION,
        protocol::ConversationKind::Direct,
        "Ada",
    );
    row.encryption = protocol::Encryption::EndToEnd;
    ctx.hub.store().upsert_conversation(&account, &row).map_err(|err| err.to_string())?;
    let live = super::super::live::Live::new().map_err(|err| err.to_string())?;
    for _ in 0..2 {
        super::super::messages::serve(
            &ctx,
            &saved_bea,
            &live,
            crate::adapters::Command::Backfill(CONVERSATION.to_owned()),
        );
    }
    let stored = ctx
        .stored_message(CONVERSATION, &first)
        .map_err(|err| err.to_string())?
        .ok_or("reloaded message missing")?;
    let chips: Vec<(&str, u32, bool)> = stored
        .reactions
        .iter()
        .map(|r| (r.emoji.as_str(), r.count, r.mine))
        .collect();
    if !chips.contains(&("\u{1f44d}", 1, false)) || !chips.contains(&(":party_parrot:", 1, false)) {
        return Err(format!("reloading encrypted history lost reactions: {chips:?}"));
    }
    let thread_id = format!("{CONVERSATION}:{first}");
    super::super::messages::serve(
        &ctx,
        &saved_bea,
        &live,
        crate::adapters::Command::Backfill(thread_id.clone()),
    );
    let thread_stored = ctx
        .stored_message(&thread_id, &first)
        .map_err(|err| err.to_string())?
        .ok_or("reloaded thread message missing")?;
    let thread_chips: Vec<(&str, u32, bool)> = thread_stored
        .reactions
        .iter()
        .map(|r| (r.emoji.as_str(), r.count, r.mine))
        .collect();
    if !thread_chips.contains(&("\u{1f44d}", 1, false))
        || !thread_chips.contains(&(":party_parrot:", 1, false))
    {
        return Err(format!("reloading sealed thread lost reactions: {thread_chips:?}"));
    }
    Ok(())
}

fn core_e2ee_required_retry_and_worker() -> Result<(), String> {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "prove-retry-ada");
    let mut bea = device(&fake, BEA, "prove-retry-bea");
    bea.sync(CONVERSATION).map_err(|err| format!("Bea joins: {err}"))?;
    let first = id_of(
        &bea.post(
            CONVERSATION,
            "c-1",
            Kind::Message,
            None,
            &Envelope::message("hello"),
            &[],
        )
        .map_err(|err| format!("Bea posts: {err}"))?,
    );
    ada.encrypted.insert(CONVERSATION.to_owned(), false);

    let saved_ada = ada.saved.clone();
    let shared = Arc::new(Mutex::new(ada));
    struct Registered(Saved);
    impl Drop for Registered {
        fn drop(&mut self) {
            lock(devices()).remove(&(self.0.base_url.clone(), self.0.user_id.clone()));
            super::super::messages::stop_e2ee_worker(&self.0);
        }
    }
    let _registered = Registered(saved_ada.clone());
    lock(devices()).insert((saved_ada.base_url.clone(), saved_ada.user_id.clone()), Arc::clone(&shared));
    let hub = Arc::new(crate::hub::Hub::new(
        crate::store::Store::open(Path::new(":memory:")).map_err(|err| err.to_string())?,
    ));
    let account = protocol::AccountKey {
        network: protocol::Network::Tiny,
        account: saved_ada.user_id.clone(),
    };
    let (_adapter, ctx, _inbox) = crate::adapters::local(account.clone(), hub);
    let row = crate::store::ConversationRow::new(
        CONVERSATION,
        protocol::ConversationKind::Direct,
        "Bea",
    );
    ctx.hub.store().upsert_conversation(&account, &row).map_err(|err| err.to_string())?;
    // Seed Bea's message locally in Ada's store without syncing MLS yet, so React hits the
    // plaintext route first (400 e2ee_required), upgrades the row, and retries sealed, and the
    // subsequent live e2ee.reaction echo has a stored message to land on.
    let seeded = protocol::Message::plain(first.clone(), "Bea", "hello", 1_700_000_000, false);
    ctx.message(CONVERSATION, &seeded).map_err(|err| err.to_string())?;
    let live = super::super::live::Live::new().map_err(|err| err.to_string())?;

    let (reply, answer) = std::sync::mpsc::channel();
    super::super::messages::serve(
        &ctx,
        &saved_ada,
        &live,
        crate::adapters::Command::React {
            conversation_id: CONVERSATION.to_owned(),
            message_id: first.clone(),
            emoji: "\u{1f44d}".to_owned(),
            on: true,
            burst: false,
            reply,
        },
    );
    answer
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "React was never answered".to_owned())?
        .map_err(|refusal| format!("400 e2ee_required did not retry sealed: {refusal:?}"))?;
    let upgraded = ctx
        .known(CONVERSATION)
        .map_err(|err| err.to_string())?
        .ok_or("conversation row missing")?;
    if !upgraded.encryption.is_sealed() {
        return Err("row was not upgraded to sealed after 400 e2ee_required".into());
    }
    let landed = bea.heard_reaction(CONVERSATION);
    if !landed.iter().any(|r| r.message == first && r.emoji == "\u{1f44d}" && r.count == 1) {
        return Err(format!("retried sealed reaction did not reach Bea: {landed:?}"));
    }
    // Dispatch the live e2ee.reaction echo through the bounded per-account worker.
    let blob = lock(&fake.server).blobs.last().cloned().ok_or("missing reaction blob")?;
    let frame = json!({
        "conversation_id": CONVERSATION,
        "id": blob["id"],
        "ciphertext": blob["ciphertext"],
        "epoch": blob["epoch"],
        "created_at": "2026-11-27T00:00:00Z",
    });
    super::super::messages::on_live(&ctx, &saved_ada, &HashMap::new(), "e2ee.reaction", &frame);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seen = ctx
            .stored_message(CONVERSATION, &first)
            .map_err(|err| err.to_string())?
            .ok_or("stored message missing")?;
        if seen.reactions.iter().any(|r| r.emoji == "\u{1f44d}" && r.count == 1 && r.mine) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!("bounded worker echo never landed: {:?}", seen.reactions));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn encrypted_reaction_round_trip() -> Result<(), String> {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "react-ada");
    let mut bea = device(&fake, BEA, "react-bea");
    ada.sync(CONVERSATION).map_err(|err| format!("Ada joins: {err}"))?;
    bea.sync(CONVERSATION).map_err(|err| format!("Bea joins: {err}"))?;
    ada.sync(CONVERSATION).map_err(|err| format!("Ada settles the join: {err}"))?;

    // The adapter path, against the device this session started.
    let saved_ada = ada.saved.clone();
    let ada: Shared = Arc::new(Mutex::new(ada));
    let registry_key = |saved: &Saved| (saved.base_url.clone(), saved.user_id.clone());
    struct Registered(Vec<(String, String)>);
    impl Drop for Registered {
        fn drop(&mut self) {
            let mut registry = lock(devices());
            for key in &self.0 {
                registry.remove(key);
            }
        }
    }
    let _registered = Registered(vec![registry_key(&saved_ada)]);
    lock(devices()).insert(registry_key(&saved_ada), ada.clone());
    let context = |saved: &Saved| {
        let hub = Arc::new(crate::hub::Hub::new(crate::store::Store::open(Path::new(":memory:")).unwrap()));
        crate::adapters::local(protocol::AccountKey { network: protocol::Network::Tiny, account: saved.user_id.clone() }, hub)
    };
    let (_adapter, ctx, _inbox) = context(&saved_ada);
    let live = super::super::live::Live::new().map_err(|err| err.to_string())?;
    let serve = |ctx: &crate::adapters::Context, command: crate::adapters::Command| {
        super::super::messages::serve(ctx, &saved_ada, &live, command)
    };

    // Ada says hello, through the adapter, so the message is in the store.
    serve(
        &ctx,
        crate::adapters::Command::Send {
            conversation_id: CONVERSATION.to_owned(),
            client_id: "c-1".to_owned(),
            text: "hello Bea".to_owned(),
            reply_to: None,
        },
    );
    let first = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rows = lock(&fake.server).messages.clone();
            if let Some(row) = rows.first() {
                let id = row["id"].as_str().unwrap().to_owned();
                if ctx.stored_message(CONVERSATION, &id).map_err(|err| err.to_string())?.is_some() {
                    break id;
                }
            }
            if Instant::now() >= deadline {
                return Err("the first message never landed".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    // Bea opens it, so what follows is about the reaction and not about the message.
    let read = fake.read(&mut bea);
    if text(&read, &first) != "hello Bea" {
        return Err("Bea did not open the first message".into());
    }

    // Ada reacts. The sealed path must ask the server's encrypted reactions route, never the
    // plaintext one it refuses.
    let (reply, answer) = std::sync::mpsc::channel();
    serve(
        &ctx,
        crate::adapters::Command::React {
            conversation_id: CONVERSATION.to_owned(),
            message_id: first.clone(),
            emoji: "\u{1f44d}".to_owned(),
            on: true,
            burst: false,
            reply,
        },
    );
    let outcome = answer
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "the reaction was never answered".to_owned())?;
    outcome.map_err(|refusal| format!("the reaction was refused: {refusal:?}"))?;
    let blob = lock(&fake.server).blobs.first().cloned().ok_or("no reaction blob was stored")?;
    if lock(&fake.server).seen.iter().any(|seen| {
        seen.starts_with("PUT /v1/messages/") || seen.starts_with("DELETE /v1/messages/")
    }) {
        return Err("the plaintext reactions route was asked".into());
    }

    // The echo lands it on the message, for Ada and for Bea.
    let frame = json!({
        "conversation_id": CONVERSATION,
        "id": blob["id"],
        "ciphertext": blob["ciphertext"],
        "epoch": blob["epoch"],
        "created_at": "2026-11-05T00:00:00Z",
    });
    super::super::messages::on_live(&ctx, &saved_ada, &HashMap::new(), "e2ee.reaction", &frame);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seen = ctx.stored_message(CONVERSATION, &first)
            .map_err(|err| err.to_string())?
            .ok_or("the first message was lost")?;
        let shown: Vec<(String, u32, bool)> = seen.reactions.iter().map(|have| (have.emoji.clone(), have.count, have.mine)).collect();
        if shown == [("\u{1f44d}".to_owned(), 1, true)] {
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!("Ada's message shows {shown:?}, not the thumbs-up"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Bea folds the same reaction from the server's list alone, as she would after being away:
    // the blob opens for her, and it is not hers.
    let landed = bea.reaction_changes(CONVERSATION);
    let bea_sees = landed.iter().find(|landed| landed.message == first && landed.emoji == "\u{1f44d}");
    match bea_sees {
        Some(landed) if landed.count == 1 && !landed.mine => {}
        other => return Err(format!("Bea folds {other:?} from the list, not one thumbs-up of Ada's")),
    }
    // The event says nothing new once the list fold has it.
    if !bea.heard_reaction(CONVERSATION).is_empty() {
        return Err("the echo of a folded blob changed Bea's fold twice".into());
    }

    // Taking it back is another sealed blob, and the echo takes it off the message.
    let (reply, answer) = std::sync::mpsc::channel();
    serve(
        &ctx,
        crate::adapters::Command::React {
            conversation_id: CONVERSATION.to_owned(),
            message_id: first.clone(),
            emoji: "\u{1f44d}".to_owned(),
            on: false,
            burst: false,
            reply,
        },
    );
    let outcome = answer
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "taking the reaction back was never answered".to_owned())?;
    outcome.map_err(|refusal| format!("taking the reaction back was refused: {refusal:?}"))?;
    let blob = lock(&fake.server).blobs.last().cloned().ok_or("no blob for taking the reaction back")?;
    let frame = json!({
        "conversation_id": CONVERSATION,
        "id": blob["id"],
        "ciphertext": blob["ciphertext"],
        "epoch": blob["epoch"],
        "created_at": "2026-11-05T00:00:00Z",
    });
    super::super::messages::on_live(&ctx, &saved_ada, &HashMap::new(), "e2ee.reaction", &frame);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let shown = ctx.stored_message(CONVERSATION, &first)
            .map_err(|err| err.to_string())?
            .ok_or("the first message was lost")?
            .reactions
            .iter()
            .map(|have| (have.emoji.clone(), have.count))
            .collect::<Vec<_>>();
        if shown.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!("taking the reaction back left {shown:?} on the message"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = bea.heard_reaction(CONVERSATION);
    if bea.reaction_of(CONVERSATION, &first, "\u{1f44d}").is_some_and(|landed| landed.count > 0) {
        return Err("Bea still folds the thumbs-up after it was taken back".into());
    }

    // A restart folds again: the list in the server's order, own blobs from what was kept.
    // Taking the reaction back before the restart must stay taken back.
    lock(&ada).folds.clear();
    let landed = lock(&ada).reaction_changes(CONVERSATION);
    if landed.iter().any(|landed| landed.message == first && landed.count > 0) {
        return Err(format!("a restart folded {landed:?} back onto the message"));
    }
    if lock(&ada).reaction_of(CONVERSATION, &first, "\u{1f44d}").is_some_and(|landed| landed.count > 0) {
        return Err("a restart resurrected the taken-back reaction".into());
    }
    Ok(())
}

/// A reaction in an encrypted conversation is sealed, lands, and echoes back.
#[test]
fn a_reaction_in_an_encrypted_conversation_is_sealed_and_lands() {
    prove_encrypted_reaction().expect("a sealed reaction lands and echoes back");
}

/// A device that restarts still sees the counts, from the fold that persisted in its sealed
/// cache, without re-opening one old blob.
#[test]
fn a_restarted_device_still_sees_the_reaction_counts() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "restart-ada");
    let mut bea = device(&fake, BEA, "restart-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("hello"), &[])
            .unwrap(),
    );
    // Bea folds the empty list once: her cursor stands at the newest blob there is.
    assert!(bea.reaction_changes(CONVERSATION).is_empty());
    // Ada reacts; the echo says the list moved, and Bea folds the blob.
    ada.react(CONVERSATION, &first, "\u{1f44d}", true).unwrap();
    let landed = bea.heard_reaction(CONVERSATION);
    match landed.as_slice() {
        [landed] if landed.count == 1 && !landed.mine => {}
        other => panic!("Bea folds {other:?}, not one thumbs-up of Ada's"),
    }
    // The restart: the same session, her own directory, a fresh device over the state and the
    // sealed cache she left behind.
    let saved_bea = bea.saved.clone();
    let dir_bea = bea.dir.clone();
    drop(bea);
    let mut bea = Device::new(&saved_bea);
    bea.dir = dir_bea.clone();
    bea.enrol();
    assert_eq!(bea.state, DeviceState::Ready, "a restart is a ready device");
    let asks_before = lock(&fake.server).seen.iter().filter(|seen| seen.starts_with("GET") && seen.contains("/reactions")).count();
    // Nothing new on the list, and nothing folded again: the counts come from the fold that
    // persisted, and the one catch-up ask continues from her cursor.
    assert!(bea.reaction_changes(CONVERSATION).is_empty());
    let seen = bea.reaction_of(CONVERSATION, &first, "\u{1f44d}");
    match seen {
        Some(landed) if landed.count == 1 && !landed.mine => {}
        other => panic!("after the restart Bea folds {other:?}, not one thumbs-up of Ada's"),
    }
    let asks_after = lock(&fake.server).seen.iter().filter(|seen| seen.starts_with("GET") && seen.contains("/reactions")).count();
    assert_eq!(asks_after, asks_before + 1, "the restart catches up with one ask");
    // A new reaction after the restart folds from where the cursor stands. The old blob is
    // never re-opened — its key is spent — so a lost cursor would stall behind it and the
    // new one would not land.
    ada.react(CONVERSATION, &first, "\u{2764}\u{fe0f}", true).unwrap();
    let landed = bea.heard_reaction(CONVERSATION);
    match landed.as_slice() {
        [landed] if landed.message == first && landed.emoji == "\u{2764}\u{fe0f}" && landed.count == 1 && !landed.mine => {}
        other => panic!("after the restart a new reaction folds {other:?}, not the heart"),
    }
    for (emoji, expected) in [("\u{1f44d}", 1u32), ("\u{2764}\u{fe0f}", 1)] {
        match bea.reaction_of(CONVERSATION, &first, emoji) {
            Some(landed) if landed.count == expected && !landed.mine => {}
            other => panic!("Bea folds {emoji} as {other:?}, not {expected}"),
        }
    }
}

/// A conversation that is opened again, and its history fetched again, keeps the reaction
/// chips the fold put on its messages: the wire rows of a sealed conversation never carry
/// reactions, and the store does not let their absence take folded ones away.
#[test]
fn a_conversation_reopened_keeps_its_sealed_reaction_chips() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "reopen-ada");
    let mut bea = device(&fake, BEA, "reopen-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();

    let saved_ada = ada.saved.clone();
    let ada: Shared = Arc::new(Mutex::new(ada));
    let registry_key = |saved: &Saved| (saved.base_url.clone(), saved.user_id.clone());
    struct Registered(Vec<(String, String)>);
    impl Drop for Registered {
        fn drop(&mut self) {
            let mut registry = lock(devices());
            for key in &self.0 {
                registry.remove(key);
            }
        }
    }
    let _registered = Registered(vec![registry_key(&saved_ada)]);
    lock(devices()).insert(registry_key(&saved_ada), ada.clone());
    let context = |saved: &Saved| {
        let hub = Arc::new(crate::hub::Hub::new(crate::store::Store::open(Path::new(":memory:")).unwrap()));
        crate::adapters::local(protocol::AccountKey { network: protocol::Network::Tiny, account: saved.user_id.clone() }, hub)
    };
    let (_adapter, ctx, _inbox) = context(&saved_ada);
    let live = super::super::live::Live::new().map_err(|err| err.to_string()).unwrap();
    let serve = |ctx: &crate::adapters::Context, command: crate::adapters::Command| {
        super::super::messages::serve(ctx, &saved_ada, &live, command)
    };

    serve(
        &ctx,
        crate::adapters::Command::Send {
            conversation_id: CONVERSATION.to_owned(),
            client_id: "c-1".to_owned(),
            text: "hello Bea".to_owned(),
            reply_to: None,
        },
    );
    let first = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rows = lock(&fake.server).messages.clone();
            if let Some(row) = rows.first() {
                let id = row["id"].as_str().unwrap().to_owned();
                if ctx.stored_message(CONVERSATION, &id).map_err(|err| err.to_string()).unwrap().is_some() {
                    break id;
                }
            }
            assert!(Instant::now() < deadline, "the first message never landed");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let (reply, answer) = std::sync::mpsc::channel();
    serve(
        &ctx,
        crate::adapters::Command::React {
            conversation_id: CONVERSATION.to_owned(),
            message_id: first.clone(),
            emoji: "\u{1f44d}".to_owned(),
            on: true,
            burst: false,
            reply,
        },
    );
    assert!(answer.recv_timeout(Duration::from_secs(5)).unwrap().is_ok(), "the reaction was refused");
    let blob = lock(&fake.server).blobs.first().cloned().unwrap();
    let frame = json!({
        "conversation_id": CONVERSATION, "id": blob["id"], "ciphertext": blob["ciphertext"],
        "epoch": blob["epoch"], "created_at": "2026-11-05T00:00:00Z",
    });
    super::super::messages::on_live(&ctx, &saved_ada, &HashMap::new(), "e2ee.reaction", &frame);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let shown: Vec<(String, u32, bool)> = ctx.stored_message(CONVERSATION, &first).unwrap().unwrap()
            .reactions.iter().map(|have| (have.emoji.clone(), have.count, have.mine)).collect();
        if shown == [("\u{1f44d}".to_owned(), 1, true)] {
            break;
        }
        assert!(Instant::now() < deadline, "the chip never landed: {shown:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The conversation is opened again, and its history fetched again, twice. The chips stay.
    for _ in 0..2 {
        serve(&ctx, crate::adapters::Command::Backfill(CONVERSATION.to_owned()));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let history_done = lock(&fake.server).seen.iter().rev().any(|seen| seen.starts_with("GET /v1/conversations/"));
            let shown: Vec<(String, u32, bool)> = ctx.stored_message(CONVERSATION, &first).unwrap().unwrap()
                .reactions.iter().map(|have| (have.emoji.clone(), have.count, have.mine)).collect();
            if history_done && shown == [("\u{1f44d}".to_owned(), 1, true)] {
                break;
            }
            assert!(Instant::now() < deadline, "a refetch wiped or lost the chips: {shown:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A reaction that arrives before this device has caught up with its commit is retried, not
/// skipped: the cursor waits for it, and it lands once the epoch is here.
#[test]
fn a_reaction_that_cannot_open_yet_is_retried_when_its_epoch_arrives() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "retry-ada");
    let mut bea = device(&fake, BEA, "retry-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    // A third person joins: the commit moves the group on, and only a device that has
    // processed it can open what is sealed afterwards.
    let mut cyd = device(&fake, CYD, "retry-cyd");
    cyd.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("hello"), &[])
            .unwrap(),
    );
    ada.react(CONVERSATION, &first, "\u{1f44d}", true).unwrap();
    // Bea folds without having caught up: the blob cannot open yet, so it is not folded, not
    // marked seen, and the cursor does not pass it.
    let before = lock(&fake.server).seen.iter().filter(|seen| seen.starts_with("GET") && seen.contains("/reactions")).count();
    let landed = bea.reaction_changes(CONVERSATION);
    assert!(landed.is_empty(), "Bea folded what she could not open yet: {landed:?}");
    assert!(bea.reaction_of(CONVERSATION, &first, "\u{1f44d}").is_none());
    // Catching up brings the commit; the very same blob then folds.
    bea.sync(CONVERSATION).unwrap();
    let landed = bea.reaction_changes(CONVERSATION);
    match landed.as_slice() {
        [landed] if landed.message == first && landed.emoji == "\u{1f44d}" && landed.count == 1 && !landed.mine => {}
        other => panic!("after catching up Bea folds {other:?}, not the thumbs-up"),
    }
    let asks = lock(&fake.server).seen.iter().filter(|seen| seen.starts_with("GET") && seen.contains("/reactions")).count();
    assert_eq!(asks - before, 2, "the same blob was asked for again, from the waiting cursor");
}

/// A reaction that could not open three times is skipped for this process only: after a
/// restart, with the keys it needs arrived, the fold steps back below it and lands it.
#[test]
fn a_blob_skipped_three_times_is_tried_again_after_a_restart() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "recheck-ada");
    let mut bea = device(&fake, BEA, "recheck-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    // A third person joins: the commit moves the epoch, and a device behind it cannot
    // open what is sealed after.
    let mut cyd = device(&fake, CYD, "recheck-cyd");
    cyd.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("hello"), &[])
            .unwrap(),
    );
    ada.react(CONVERSATION, &first, "\u{1f44d}", true).unwrap();
    let blob_id = lock(&fake.server).blobs[0]["id"].as_str().unwrap().to_owned();
    // Three folds cannot open the blob: the budget runs out, the fold moves past it, and
    // the blob is remembered for a restart — not written off in what persists.
    for _ in 0..3 {
        assert!(bea.reaction_changes(CONVERSATION).is_empty());
    }
    assert!(bea.reaction_of(CONVERSATION, &first, "\u{1f44d}").is_none());
    let fold = bea.folds.get(CONVERSATION).unwrap();
    assert_eq!(fold.state.at, 1, "the cursor passed the skipped blob");
    assert!(fold.state.recheck.contains_key(&blob_id), "the blob waits for a restart");
    assert!(!fold.state.seen.contains_key(&blob_id), "the skip is not persisted");
    // The restart: a fresh device over Bea's own state and the sealed cache she left.
    let saved_bea = bea.saved.clone();
    let dir_bea = bea.dir.clone();
    drop(bea);
    let mut bea = Device::new(&saved_bea);
    bea.dir = dir_bea.clone();
    bea.enrol();
    // Catching up brings the commit; the fold steps back below the blob and opens it.
    bea.sync(CONVERSATION).unwrap();
    let landed = bea.reaction_changes(CONVERSATION);
    match landed.as_slice() {
        [landed] if landed.message == first && landed.emoji == "\u{1f44d}" && landed.count == 1 && !landed.mine => {}
        other => panic!("after the restart Bea folds {other:?}, not the thumbs-up"),
    }
    assert!(
        !bea.folds.get(CONVERSATION).unwrap().state.recheck.contains_key(&blob_id),
        "a landed blob is off the recheck list"
    );
}

/// A page of reaction rows that says nothing this device can file moves the cursor past
/// itself: the same window is never asked for again.
#[test]
fn a_page_of_rows_without_ids_moves_the_cursor_and_is_not_asked_for_twice() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "idless-ada");
    let mut bea = device(&fake, BEA, "idless-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("hello"), &[])
            .unwrap(),
    );
    ada.react(CONVERSATION, &first, "\u{1f44d}", true).unwrap();
    let landed = bea.heard_reaction(CONVERSATION);
    match landed.as_slice() {
        [landed] if landed.count == 1 => {}
        other => panic!("Bea folds {other:?}, not one thumbs-up"),
    }
    // A misbehaving server: a full page of rows with no id and no ciphertext, behind the
    // folded blob.
    for seq in 2..=(REACTIONS_PAGE as i64 + 1) {
        lock(&fake.server).junk.push(json!({ "seq": seq, "created_at": "2026-11-05T00:00:00Z" }));
    }
    let asks = |fake: &Fake| {
        lock(&fake.server).seen.iter().filter(|seen| seen.starts_with("GET") && seen.contains("/reactions")).count()
    };
    // One pass walks the full page, one confirms the list moved, and the fold stops.
    let _ = bea.heard_reaction(CONVERSATION);
    let walked = asks(&fake);
    assert!(walked <= 3, "a page of id-less rows was walked {walked} times in one fold");
    assert_eq!(
        bea.folds.get(CONVERSATION).unwrap().state.at,
        REACTIONS_PAGE as i64 + 1,
        "the cursor moved past the unreadable rows"
    );
    // The next fold does not ask for that window again.
    let _ = bea.heard_reaction(CONVERSATION);
    assert_eq!(asks(&fake) - walked, 1, "the id-less window was asked for again");
}

/// A fold kept dozens of times does not pile copies of itself into the sealed log: the log
/// is rewritten with one fold line, and a restart still restores the chips from it.
#[test]
fn a_fold_kept_many_times_leaves_the_sealed_log_bounded() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "compact-ada");
    let mut bea = device(&fake, BEA, "compact-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("hello"), &[])
            .unwrap(),
    );
    let fold_lines = |bea: &Device| {
        std::fs::read_to_string(bea.dir.join(format!("cache-{CONVERSATION}.log")))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("reactionfold "))
            .count()
    };
    // Twice the compaction batch of folds: every reaction moves the cursor, every fold
    // keeps it, and the log is rewritten somewhere along the way.
    for _ in 0..(FOLD_LINES_PER_COMPACT * 2) {
        ada.react(CONVERSATION, &first, "\u{1f44d}", true).unwrap();
        let landed = bea.heard_reaction(CONVERSATION);
        assert_eq!(landed.len(), 1, "every reaction is a change of its own");
    }
    let kept = fold_lines(&bea);
    assert!(kept > 0, "the fold is in the sealed log");
    assert!(
        kept < FOLD_LINES_PER_COMPACT as usize,
        "the log kept {kept} fold lines for {} folds",
        FOLD_LINES_PER_COMPACT * 2
    );
    match bea.reaction_of(CONVERSATION, &first, "\u{1f44d}") {
        Some(landed) if landed.count == 1 => {}
        other => panic!("Bea folds {other:?}, not one thumbs-up of many"),
    }
    // The restart restores the fold from the rewritten log, and asks for nothing behind
    // its cursor.
    let saved_bea = bea.saved.clone();
    let dir_bea = bea.dir.clone();
    drop(bea);
    let mut bea = Device::new(&saved_bea);
    bea.dir = dir_bea.clone();
    bea.enrol();
    assert!(bea.reaction_changes(CONVERSATION).is_empty());
    match bea.reaction_of(CONVERSATION, &first, "\u{1f44d}") {
        Some(landed) if landed.count == 1 && !landed.mine => {}
        other => panic!("after the restart Bea folds {other:?}, not the thumbs-up"),
    }
}

/// A taken-back reaction leaves no empty entry behind, and the fold does not remember
/// blobs its cursor has passed: the fold stays as big as the live reactions.
#[test]
fn a_taken_back_reaction_leaves_no_empty_entry_and_seen_stays_bounded() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "bound-ada");
    let mut bea = device(&fake, BEA, "bound-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("hello"), &[])
            .unwrap(),
    );
    let key = format!("{first}\u{1f}\u{1f44d}");
    for _ in 0..4 {
        ada.react(CONVERSATION, &first, "\u{1f44d}", true).unwrap();
        let landed = bea.heard_reaction(CONVERSATION);
        match landed.as_slice() {
            [landed] if landed.count == 1 && !landed.mine => {}
            other => panic!("Bea folds {other:?}, not one thumbs-up"),
        }
        ada.react(CONVERSATION, &first, "\u{1f44d}", false).unwrap();
        // The take-back still tells the store: a count of zero, no entry left behind.
        let landed = bea.heard_reaction(CONVERSATION);
        match landed.as_slice() {
            [landed] if landed.count == 0 => {}
            other => panic!("a taken-back reaction folds {other:?}, not zero"),
        }
        let fold = bea.folds.get(CONVERSATION).unwrap();
        assert!(!fold.state.on.contains_key(&key), "an empty entry stayed behind after the take-back");
        assert!(fold.state.seen.is_empty(), "the fold kept blobs its cursor has passed");
    }
    assert!(bea.reaction_of(CONVERSATION, &first, "\u{1f44d}").is_none());
}

#[test]
fn reloading_encrypted_history_keeps_folded_reactions_and_custom_emoji() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "reload-ada");
    let mut bea = device(&fake, BEA, "reload-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(
            CONVERSATION,
            "c-1",
            Kind::Message,
            None,
            &Envelope::message("hello"),
            &[],
        )
        .unwrap(),
    );
    // Both a Unicode reaction and a server custom-emoji shortcode round-trip through MLS.
    ada.react(CONVERSATION, &first, "\u{1f44d}", true).unwrap();
    ada.react(CONVERSATION, &first, ":party_parrot:", true).unwrap();
    let landed = bea.heard_reaction(CONVERSATION);
    assert_eq!(landed.len(), 2, "both unicode and custom emoji should fold: {landed:?}");
    let stood = bea.reactions_for(CONVERSATION, &first);
    assert_eq!(stood.len(), 2, "reactions_for must return every standing reaction: {stood:?}");
    assert!(stood.iter().any(|r| r.emoji == "\u{1f44d}" && r.count == 1 && !r.mine));
    assert!(stood.iter().any(|r| r.emoji == ":party_parrot:" && r.count == 1 && !r.mine));

    // Also verify `fetch_page` re-attaches folded reactions on a reload (and in a sealed thread)
    // instead of wiping them with the server's empty plaintext list.
    let saved_bea = bea.saved.clone();
    let shared = Arc::new(Mutex::new(bea));
    lock(devices()).insert(
        (saved_bea.base_url.clone(), saved_bea.user_id.clone()),
        Arc::clone(&shared),
    );
    let hub = Arc::new(crate::hub::Hub::new(
        crate::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
    ));
    let account = protocol::AccountKey {
        network: protocol::Network::Tiny,
        account: saved_bea.user_id.clone(),
    };
    let (_adapter, ctx, _inbox) = crate::adapters::local(account.clone(), hub);
    let mut row = crate::store::ConversationRow::new(
        CONVERSATION,
        protocol::ConversationKind::Direct,
        "Ada",
    );
    row.encryption = protocol::Encryption::EndToEnd;
    ctx.hub.store().upsert_conversation(&account, &row).unwrap();
    // First fetch loads the message and attaches both folded reactions.
    let live = super::super::live::Live::new().unwrap();
    super::super::messages::serve(
        &ctx,
        &saved_bea,
        &live,
        crate::adapters::Command::Backfill(CONVERSATION.to_owned()),
    );
    // Second fetch reloads the same page (server returns empty plaintext reactions);
    // folded reactions must survive.
    super::super::messages::serve(
        &ctx,
        &saved_bea,
        &live,
        crate::adapters::Command::Backfill(CONVERSATION.to_owned()),
    );
    let stored = ctx.stored_message(CONVERSATION, &first).unwrap().unwrap();
    let chips: Vec<(&str, u32, bool)> = stored
        .reactions
        .iter()
        .map(|r| (r.emoji.as_str(), r.count, r.mine))
        .collect();
    assert!(
        chips.contains(&("\u{1f44d}", 1, false)) && chips.contains(&(":party_parrot:", 1, false)),
        "reloading encrypted history must preserve folded reactions: {chips:?}"
    );

    // Sealed thread reload must also pre-attach standing folded reactions.
    let thread_id = format!("{CONVERSATION}:{first}");
    super::super::messages::serve(
        &ctx,
        &saved_bea,
        &live,
        crate::adapters::Command::Backfill(thread_id.clone()),
    );
    let thread_stored = ctx.stored_message(&thread_id, &first).unwrap().unwrap();
    let thread_chips: Vec<(&str, u32, bool)> = thread_stored
        .reactions
        .iter()
        .map(|r| (r.emoji.as_str(), r.count, r.mine))
        .collect();
    assert!(
        thread_chips.contains(&("\u{1f44d}", 1, false))
            && thread_chips.contains(&(":party_parrot:", 1, false)),
        "reloading a sealed thread must preserve folded reactions: {thread_chips:?}"
    );
    lock(devices()).remove(&(saved_bea.base_url.clone(), saved_bea.user_id.clone()));
}

/// A reply in an encrypted conversation carries its reference inside the envelope, as an id. It
/// takes the name and the first words of the message answered from that message, on a first
/// fetch that reads the page, and on a second one, which rebuilds the reference although both
/// messages are stored by then.
#[test]
fn a_sealed_reply_names_the_message_it_answers() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "reply-ada");
    let mut bea = device(&fake, BEA, "reply-bea");
    ada.sync(CONVERSATION).unwrap();
    bea.sync(CONVERSATION).unwrap();
    ada.sync(CONVERSATION).unwrap();
    let first = id_of(
        &ada.post(CONVERSATION, "c-1", Kind::Message, None, &Envelope::message("hello Bea"), &[])
            .unwrap(),
    );
    let mut answering = Envelope::message("answering that");
    answering.reply_to = Some(first.clone());
    let answer = id_of(
        &ada.post(CONVERSATION, "c-2", Kind::Message, None, &answering, &[])
            .unwrap(),
    );

    let saved_bea = bea.saved.clone();
    let shared = Arc::new(Mutex::new(bea));
    let registry_key = (saved_bea.base_url.clone(), saved_bea.user_id.clone());
    // The registry is one map for the whole process: the device leaves it however this test
    // ends, so that a failed assertion does not leave it for a later test to find.
    struct Registered((String, String));
    impl Drop for Registered {
        fn drop(&mut self) {
            lock(devices()).remove(&self.0);
        }
    }
    let _registered = Registered(registry_key.clone());
    lock(devices()).insert(registry_key, Arc::clone(&shared));
    let hub = Arc::new(crate::hub::Hub::new(
        crate::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
    ));
    let account = protocol::AccountKey {
        network: protocol::Network::Tiny,
        account: saved_bea.user_id.clone(),
    };
    let (_adapter, ctx, _inbox) = crate::adapters::local(account.clone(), hub);
    let mut row = crate::store::ConversationRow::new(
        CONVERSATION,
        protocol::ConversationKind::Direct,
        "Ada",
    );
    row.encryption = protocol::Encryption::EndToEnd;
    ctx.hub.store().upsert_conversation(&account, &row).unwrap();
    let live = super::super::live::Live::new().unwrap();
    // Both fetches read the page: the fake serves the two rows again. The second pins that a
    // reload rebuilds the reference, now that both messages are stored too.
    for round in ["the first fetch", "the second fetch"] {
        super::super::messages::serve(
            &ctx,
            &saved_bea,
            &live,
            crate::adapters::Command::Backfill(CONVERSATION.to_owned()),
        );
        let said = ctx
            .stored_message(CONVERSATION, &first)
            .unwrap()
            .expect("the message answered is stored");
        let quoted = ctx
            .stored_message(CONVERSATION, &answer)
            .unwrap()
            .expect("the reply is stored")
            .reply_to
            .expect("the sealed reply keeps its reference");
        assert_eq!(quoted.id, first, "it answers the first message");
        assert_eq!(quoted.snippet, "hello Bea", "the first words are taken from the message answered ({round})");
        assert_eq!(quoted.sender, said.sender.name, "the name is taken from the message answered ({round})");
        assert_eq!(quoted.person, Some(ctx.key(&said.sender.id)), "the author's key is taken from the message answered ({round})");
        assert!(!quoted.deleted);
    }
}

#[test]
fn e2ee_required_reaction_upgrades_row_and_retries_sealed_when_device_ready() {
    let fake = Fake::start(0);
    let mut ada = device(&fake, ADA, "retry-ada");
    let mut bea = device(&fake, BEA, "retry-bea");
    // Bea creates the encrypted conversation and posts a message while Ada's local state
    // still believes the conversation is plaintext (stale row + stale device cache, never synced).
    bea.sync(CONVERSATION).unwrap();
    let first = id_of(
        &bea.post(
            CONVERSATION,
            "c-1",
            Kind::Message,
            None,
            &Envelope::message("hello"),
            &[],
        )
        .unwrap(),
    );
    ada.encrypted.insert(CONVERSATION.to_owned(), false);

    let saved_ada = ada.saved.clone();
    let shared = Arc::new(Mutex::new(ada));
    lock(devices()).insert(
        (saved_ada.base_url.clone(), saved_ada.user_id.clone()),
        Arc::clone(&shared),
    );
    let hub = Arc::new(crate::hub::Hub::new(
        crate::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
    ));
    let account = protocol::AccountKey {
        network: protocol::Network::Tiny,
        account: saved_ada.user_id.clone(),
    };
    let (_adapter, ctx, _inbox) = crate::adapters::local(account.clone(), hub);
    // Start with a STALE local row (encryption = None) even though the server requires E2EE.
    let row = crate::store::ConversationRow::new(
        CONVERSATION,
        protocol::ConversationKind::Direct,
        "Bea",
    );
    ctx.hub.store().upsert_conversation(&account, &row).unwrap();
    let live = super::super::live::Live::new().unwrap();
    let (reply, answer) = std::sync::mpsc::channel();
    super::super::messages::serve(
        &ctx,
        &saved_ada,
        &live,
        crate::adapters::Command::React {
            conversation_id: CONVERSATION.to_owned(),
            message_id: first.clone(),
            emoji: "\u{1f44d}".to_owned(),
            on: true,
            burst: false,
            reply,
        },
    );
    answer.recv().unwrap().expect("400 e2ee_required should auto-upgrade and retry sealed");
    let upgraded = ctx.known(CONVERSATION).unwrap().unwrap();
    assert!(upgraded.encryption.is_sealed(), "row must be marked encrypted after 400 e2ee_required");
    // Bea must receive the sealed reaction through MLS.
    let landed = bea.heard_reaction(CONVERSATION);
    assert!(
        landed.iter().any(|r| r.message == first && r.emoji == "\u{1f44d}" && r.count == 1),
        "retried sealed reaction must arrive at peer: {landed:?}"
    );
    lock(devices()).remove(&(saved_ada.base_url.clone(), saved_ada.user_id.clone()));
}

