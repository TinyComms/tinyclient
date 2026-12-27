//! The new device's half: the keys it makes for itself (a fresh end-to-end encryption device and
//! a PKCE verifier per Tiny server, a Telegram login token), then everything that arrives, staged
//! in `<support>/transfer-staging/<session>/` (owner-only) and checked whole (every checksum, every
//! cross-signature, every setting, every sound) before anything touches the keychain or the
//! store. Applying is a smart additive merge: an account this device already has is left as it
//! is, settings follow the person's choice (`Apply`, `Merge`, `Skip`), and only then does the new
//! device say `committed`, which is what lets the old one sign out in Move mode.
//!
//! The offline transfer file (`TNYT1`) is here too: it carries settings, sounds, Tiny servers as
//! origins to sign in to, and only the sessions the design allows in a file.

use super::{
    b64, bundle, e2ee_words, hex, lock, network_of, network_word, next_message, relay, unb64, wire_policy, BulkSpec, Host, Link,
    NewTinyDevice, Session, CAPABILITIES, MAX_ARCHIVE_BYTES, MAX_CURATION, MAX_SETTINGS, MAX_SOUNDS, MAX_SOUND_BYTES, PAYLOAD_STREAM,
    PERSON, STEP,
};
use e2ee::archive::ArchiveKey;
use e2ee::link::ApproveSigner;
use e2ee::transfer::{
    self as wire, CommittedResult, CommittedSummary, ExistingAccount, HelloNew, OfferSummary, OfflineSound, OfflineTransferBundle,
    NetworkOffer, OtherSessionTransfer, PlatformKind, ReadyForTransfer, SecretString, TelegramHandoffOutcome, TelegramTokenRequest, TinyEnrollmentRequest,
    TinyHandoffResult, TinyServerOffer, TransferChannel, TransferPayload, TransferWire, TransferredSetting, TransferredSoundMeta,
};
use protocol::settings;
use protocol::{
    AccountKey, DeviceTransferFollowUp, DeviceTransferMode, DeviceTransferOutcome, DeviceTransferPhase, DeviceTransferRole,
    DeviceTransferSelection, DeviceTransferSettingsPolicy, DeviceTransferState, DeviceTransferTinyItem, DeviceTransferTransport, Key,
    Network, PortableShellPrefs,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use e2ee::Zeroizing;

const OUT_OF_TURN: &str = "The other device said something out of turn, so the transfer was stopped.";

/// Whether `data` is a WAV file: `RIFF....WAVE`.
pub(crate) fn wav(data: &[u8]) -> bool {
    data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE"
}

/// The new device's first message: what it is and what it already has (Tiny servers by origin).
pub(crate) fn hello(host: &dyn Host) -> TransferWire {
    let mut existing: Vec<ExistingAccount> = host
        .tiny_accounts()
        .into_iter()
        .map(|account| ExistingAccount { network: "tiny".to_owned(), account: account.origin })
        .collect();
    existing.extend(host.network_accounts().into_iter().map(|account| ExistingAccount {
        network: network_word(account.account.network),
        account: account.account.account,
    }));
    existing.truncate(256);
    TransferWire::HelloNew(HelloNew {
        os: host.os(),
        device_label: host.device_label(),
        platform_kind: if host.mobile() { PlatformKind::Mobile } else { PlatformKind::Desktop },
        existing_accounts: existing,
        capabilities: CAPABILITIES.iter().map(|word| (*word).to_owned()).collect(),
    })
}

/// What the new device made for one Tiny server before the old one acted.
struct Enrolled {
    origin: String,
    user_id: String,
    verifier: Zeroizing<String>,
    device: Option<NewTinyDevice>,
    /// The server's account is encrypted: with no device made here, the encryption did not come.
    e2ee: bool,
}

/// The new device's half of the conversation.
pub(crate) fn run_new(session: &Arc<Session>, link: &mut dyn Link, channel: &mut TransferChannel, first: Option<TransferWire>, hello_sent: bool) -> Result<(), String> {
    let host = session.host.clone();
    let stop = || session.stopped();
    if !hello_sent {
        link.send(channel, &hello(host.as_ref()))?;
    }
    let preview = match first {
        Some(first) => first,
        None => next_message(link, channel, STEP, &stop)?,
    };
    let TransferWire::OfferSummary(preview) = preview else {
        return Err(OUT_OF_TURN.to_owned());
    };
    let digits = channel.check_digits().unwrap_or("").to_owned();
    session.show(|view| {
        view.phase = DeviceTransferPhase::Confirm;
        view.digits = digits;
        view.tiny = preview.tiny_servers.iter().map(tiny_item).collect();
        view.settings = preview.settings_summary.portable + preview.settings_summary.desktop_only;
        view.custom_sounds = preview.settings_summary.custom_sounds;
    });
    // The person on the old device types the digits, chooses, approves.
    let offer = next_message(link, channel, PERSON, &stop)?;
    let TransferWire::OfferSummary(offer) = offer else {
        return Err(OUT_OF_TURN.to_owned());
    };
    session.show(|view| {
        view.phase = DeviceTransferPhase::Transferring;
        view.digits.clear();
        view.mode = super::ipc_mode(offer.mode);
        view.tiny = offer.tiny_servers.iter().map(tiny_item).collect();
    });
    let (ready, enrolled) = prepare(host.as_ref(), &offer)?;
    link.send(channel, &TransferWire::ReadyForTransfer(ready))?;

    let dir = session.staging_dir().join(hex(channel.session_id()));
    let _ = std::fs::remove_dir_all(&dir);
    protocol::private::dir(&session.staging_dir()).map_err(|err| format!("The staging folder could not be made: {err}"))?;
    protocol::private::dir(&dir).map_err(|err| format!("The staging folder could not be made: {err}"))?;
    let result = (|| -> Result<(), String> {
        let moved = |done: u64| session.show(|view| view.done = done);
        // The old device asks its servers and packs history first: a person-sized wait.
        let payload = match next_message(link, channel, PERSON, &stop)? {
            TransferWire::TransferPayload(payload) => *payload,
            TransferWire::BulkHeader(header) if header.stream.stream_id == PAYLOAD_STREAM => {
                let spec = BulkSpec::of(&header.stream, wire::MAX_CONTROL_PLAINTEXT as u64 * 4)?;
                link.receive_bulk(std::slice::from_ref(&spec), &dir, &moved)?;
                let key = stream_key(&header.stream)?;
                let mut json = Zeroizing::new(Vec::new());
                let file = std::fs::File::open(spec.path(&dir)).map_err(|err| err.to_string())?;
                wire::open_stream(&key, &wire::bulk_aad(channel.session_id(), PAYLOAD_STREAM), file, &mut *json, wire::MAX_CONTROL_PLAINTEXT as u64)
                    .map_err(e2ee_words)?;
                let _ = std::fs::remove_file(spec.path(&dir));
                serde_json::from_slice(&json).map_err(|_| "The transfer that came could not be read.".to_owned())?
            }
            _ => return Err(OUT_OF_TURN.to_owned()),
        };
        let specs = bulk_specs(&payload)?;
        let total: u64 = specs.iter().map(|spec| spec.bytes).sum();
        session.show(|view| {
            view.total = total;
            view.done = 0;
        });
        link.receive_bulk(&specs, &dir, &moved)?;
        let incoming = stage(host.as_ref(), payload, &offer, &preview.networks, enrolled, &dir, channel.session_id())?;
        let conflicts = incoming.conflicts(host.as_ref());
        session.show(|view| {
            view.phase = DeviceTransferPhase::Staged;
            view.conflicts = conflicts;
            view.settings = incoming.settings.len() as u32;
            view.custom_sounds = incoming.sounds.len() as u32;
        });
        let policy = session.wait_for(PERSON, |inner| inner.apply.take())?;
        session.show(|view| view.phase = DeviceTransferPhase::Applying);
        let (shell_prefs, outcomes, results) = commit(host.as_ref(), incoming, policy, channel.session_id());
        // TransferApply can return as soon as applied is set. Finish staging cleanup first.
        // A cleanup error cannot undo accounts that have already been committed.
        if let Err(err) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("chatd: transfer: could not remove the staging folder: {err}");
        }
        // Written in already: the old device not hearing it does not undo that here. It keeps
        // everything it has (a Move it cannot confirm signs nothing out).
        session.inner().applied = Some(Ok((shell_prefs, outcomes.clone())));
        match link.send(channel, &TransferWire::Committed(CommittedSummary { results })) {
            Ok(()) => link.linger(),
            Err(why) => tracing::warn!("chatd: transfer: the other device did not hear that this one finished: {why}"),
        }
        session.show(|view| {
            view.phase = DeviceTransferPhase::Done;
            view.outcomes = outcomes;
        });
        Ok(())
    })();
    if let Err(why) = &result {
        let _ = std::fs::remove_dir_all(&dir);
        let mut inner = session.inner();
        if inner.apply.is_some() || inner.view.phase == DeviceTransferPhase::Applying {
            inner.applied = Some(Err(why.clone()));
        }
    }
    result
}

fn tiny_item(server: &TinyServerOffer) -> DeviceTransferTinyItem {
    DeviceTransferTinyItem {
        origin: server.origin.clone(),
        server_name: server.server_name.clone(),
        account: (!server.user_id.is_empty()).then(|| AccountKey { network: Network::Tiny, account: server.user_id.clone() }),
        device_handoff: server.device_handoff,
        e2ee: server.e2ee,
        already_on_new: server.already_on_new,
    }
}

fn stream_key(stream: &wire::ArchiveTransferRef) -> Result<ArchiveKey, String> {
    let key: [u8; 32] = unb64(stream.key.expose()).and_then(|key| key.try_into().ok()).ok_or("A file's key could not be read.")?;
    Ok(ArchiveKey::from_bytes(key))
}

/// A PKCE verifier and a fresh encryption device per Tiny server this device does not have, and
/// a Telegram login token when Telegram is coming.
fn prepare(host: &dyn Host, offer: &OfferSummary) -> Result<(ReadyForTransfer, Vec<Enrolled>), String> {
    let mine: HashSet<String> = host.tiny_accounts().into_iter().map(|account| account.origin).collect();
    let mut enrollments = Vec::new();
    let mut enrolled = Vec::new();
    for server in offer.tiny_servers.iter().take(32) {
        if server.already_on_new || mine.contains(&server.origin) || wire::validate_relay_url(&server.origin).is_err() {
            continue;
        }
        let (verifier, challenge) = super::pkce()?;
        let device = if server.e2ee && e2ee::UserId::parse(&server.user_id).is_ok() {
            match host.tiny_new_device(&server.user_id) {
                Ok(device) => Some(device),
                Err(why) => {
                    tracing::info!("chatd: transfer: no encryption device was made for a Tiny server: {why}");
                    None
                }
            }
        } else {
            None
        };
        enrollments.push(TinyEnrollmentRequest {
            origin: server.origin.clone(),
            device_id: device.as_ref().map(|device| device.device_id.clone()).unwrap_or_default(),
            signature_pub: device.as_ref().map(|device| b64(&device.signature_key)).unwrap_or_default(),
            pkce_challenge: challenge,
        });
        enrolled.push(Enrolled { origin: server.origin.clone(), user_id: server.user_id.clone(), verifier, device, e2ee: server.e2ee });
    }
    let mut telegram_tokens = Vec::new();
    let telegram = offer.networks.iter().find(|network| network.network == "telegram" && network.transferable);
    if let Some(telegram) = telegram {
        let have = host.network_accounts().iter().any(|account| account.account.network == Network::Telegram && account.account.account == telegram.account);
        if !have {
            match host.telegram_export_token() {
                Ok(Some(token)) => telegram_tokens.push(TelegramTokenRequest { account_id: telegram.account.clone(), login_token: SecretString::new(b64(&token)) }),
                Ok(None) => {}
                Err(why) => tracing::info!("chatd: transfer: no Telegram login token: {why}"),
            }
        }
    }
    Ok((ReadyForTransfer { tiny_enrollments: enrollments, telegram_tokens, settings_policy: wire_policy(DeviceTransferSettingsPolicy::Apply) }, enrolled))
}

/// Every bulk stream a payload names, in the order the old device sends them.
fn bulk_specs(payload: &TransferPayload) -> Result<Vec<BulkSpec>, String> {
    let mut specs = Vec::new();
    for handoff in &payload.tiny_handoffs {
        if let Some(archive) = handoff.e2ee.as_ref().and_then(|e2ee| e2ee.archive.as_ref()) {
            specs.push(BulkSpec::of(archive, MAX_ARCHIVE_BYTES)?);
        }
    }
    for sound in &payload.custom_sounds {
        if let Some(stream) = &sound.stream {
            specs.push(BulkSpec::of(stream, MAX_SOUND_BYTES + 64 * 1024)?);
        }
    }
    specs.sort_by_key(|spec| spec.stream_id);
    let mut seen = HashSet::new();
    if specs.iter().any(|spec| spec.stream_id == PAYLOAD_STREAM || !seen.insert(spec.stream_id)) {
        return Err("The transfer names one file twice.".to_owned());
    }
    Ok(specs)
}

// ---------------------------------------------------------------------------------------------
// What arrived, checked.

/// A Tiny server, as it will be written in.
pub(crate) struct TinyIncoming {
    origin: String,
    user_id: String,
    server_name: String,
    grant: Option<(SecretString, Zeroizing<String>)>,
    legacy_token: Option<SecretString>,
    /// The device made here, its cross-signature checked against the old device's key.
    device: Option<(NewTinyDevice, Vec<u8>, ApproveSigner)>,
    archive: Option<(PathBuf, Zeroizing<[u8; 32]>)>,
    verified: BTreeMap<String, String>,
    /// Set when the old device made nothing for it: a sign-in button.
    sign_in: bool,
    /// The encryption did not check out, or did not come: sign in works, linking is separate.
    e2ee_problem: bool,
}

/// Everything that arrived, checked, waiting for `TransferApply`.
pub(crate) struct Incoming {
    pub tiny: Vec<TinyIncoming>,
    pub telegram: Vec<(String, TelegramHandoffOutcome)>,
    /// Telegram accounts offered with no result: a sign-in button.
    pub telegram_missing: Vec<String>,
    pub sessions: Vec<OtherSessionTransfer>,
    /// Accounts that did not travel: (network, account, label, chosen). Not chosen on the other
    /// device, or never able to travel: a card to finish on the phone, or a sign-in.
    pub not_moved: Vec<(Network, String, String, bool)>,
    /// What the other device calls each account, for the checklist.
    pub names: Vec<(Network, String, String)>,
    pub settings: Vec<TransferredSetting>,
    pub sounds: Vec<(TransferredSoundMeta, Vec<u8>)>,
    pub shell_prefs: Option<PortableShellPrefs>,
    pub starred: Vec<Key>,
    pub collapsed: Vec<(Key, String)>,
    /// Tiny servers that came as origins only (a transfer file).
    pub origins: Vec<TinyServerOffer>,
}

impl Incoming {
    /// The other device's name for an account, or the network's.
    fn name(&self, network: Network, account: &str) -> String {
        self.names
            .iter()
            .find(|(net, id, _)| *net == network && id == account)
            .map(|(_, _, label)| label.clone())
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| network.label().to_owned())
    }

    /// Settings here that hold another value than the one arriving.
    pub(crate) fn conflicts(&self, host: &dyn Host) -> u32 {
        let current: BTreeMap<(String, String), String> = host.settings().into_iter().map(|row| ((row.scope, row.key), row.value)).collect();
        self.settings
            .iter()
            .filter(|row| current.get(&(row.scope.clone(), row.key.clone())).is_some_and(|value| *value != row.value))
            .count() as u32
    }
}

/// Settings that may be stored here: valid, known, allowed onto this kind of device.
fn checked_settings(host: &dyn Host, rows: Vec<TransferredSetting>) -> Vec<TransferredSetting> {
    let to_desktop = !host.mobile();
    rows.into_iter()
        .filter(|row| row.key != settings::CUSTOM_SOUND && settings::transfers(&row.key, true, to_desktop) && settings::valid(&row.scope, &row.key, &row.value))
        .take(MAX_SETTINGS)
        .collect()
}

fn checked_sound(meta: &TransferredSoundMeta, data: &[u8]) -> bool {
    settings::sound_id(&meta.id)
        && meta.matches(data)
        && wav(data)
        && data.len() as u64 <= MAX_SOUND_BYTES
        && settings::valid(&settings::sound_of(&meta.id), settings::CUSTOM_SOUND, &meta.name)
}

fn checked_prefs(value: Option<Value>, to_desktop: bool) -> Option<PortableShellPrefs> {
    let prefs: PortableShellPrefs = serde_json::from_value(value?).ok()?;
    let sane = prefs.pins.len() <= 500
        && prefs.trusted_links.len() <= 500
        && prefs.trusted_links.iter().all(|link| link.len() <= 253)
        && prefs.choices.len() <= 200
        && prefs.choices.iter().all(|(name, value)| name.len() <= 100 && value.len() <= 500)
        && prefs.autoplay.as_ref().is_none_or(|word| word.len() <= 40);
    sane.then(|| prefs.for_target(to_desktop))
}

fn checked_curation(starred: &[String], collapsed: &[String]) -> (Vec<Key>, Vec<(Key, String)>) {
    let starred = starred.iter().take(MAX_CURATION).filter_map(|text| serde_json::from_str::<Key>(text).ok()).collect();
    let collapsed = collapsed
        .iter()
        .take(MAX_CURATION)
        .filter_map(|text| {
            let value: Value = serde_json::from_str(text).ok()?;
            let space: Key = serde_json::from_value(value.get("space")?.clone()).ok()?;
            let group = value.get("group")?.as_str()?.chars().take(200).collect();
            Some((space, group))
        })
        .collect();
    (starred, collapsed)
}

fn checked_session(session: &OtherSessionTransfer) -> Option<Network> {
    let network = network_of(&session.network)?;
    let fine = !matches!(network, Network::Tiny | Network::Signal | Network::Telegram)
        && !session.account.is_empty()
        && session.account.len() <= 200
        && !session.session.is_empty()
        && session.session.expose().len() <= 512 * 1024;
    fine.then_some(network)
}

/// Checks every part of the payload against what this device made and what it is.
fn stage(
    host: &dyn Host,
    payload: TransferPayload,
    offer: &OfferSummary,
    preview: &[NetworkOffer],
    enrolled: Vec<Enrolled>,
    dir: &Path,
    session_id: &[u8; 16],
) -> Result<Incoming, String> {
    let to_desktop = !host.mobile();
    let mut enrolled: Vec<Option<Enrolled>> = enrolled.into_iter().map(Some).collect();
    let mut tiny = Vec::new();
    for handoff in payload.tiny_handoffs.into_iter().take(32) {
        let TinyHandoffResult { origin, user_id, server_name, grant_code, legacy_token, sign_in_required, cross_signature, approve_signer, e2ee } = handoff;
        // Only a server this device asked for: anything else is ignored.
        let Some(made) = enrolled.iter_mut().find(|made| made.as_ref().is_some_and(|made| made.origin == origin)).and_then(Option::take) else {
            continue;
        };
        if !made.user_id.is_empty() && !user_id.is_empty() && made.user_id != user_id {
            continue;
        }
        let mut item = TinyIncoming {
            origin: origin.clone(),
            user_id: if user_id.is_empty() { made.user_id.clone() } else { user_id },
            server_name: server_name.chars().filter(|c| !c.is_control()).take(120).collect(),
            grant: grant_code.map(|code| (code, made.verifier.clone())),
            legacy_token,
            device: None,
            archive: None,
            verified: BTreeMap::new(),
            sign_in: sign_in_required,
            e2ee_problem: made.e2ee && made.device.is_none(),
        };
        if item.grant.is_none() && item.legacy_token.is_none() {
            item.sign_in = true;
        }
        if let Some(device) = made.device {
            let checked = (|| -> Result<(Vec<u8>, ApproveSigner), String> {
                let signature = cross_signature.as_deref().and_then(unb64).ok_or("no cross-signature")?;
                let signer = approve_signer.clone().ok_or("no signer")?;
                let user = e2ee::UserId::parse(&item.user_id).map_err(|_| "user id")?;
                let id = e2ee::DeviceId::parse(&device.device_id).map_err(|_| "device id")?;
                signer.verify(user, id, &device.signature_key, &signature).map_err(e2ee_words)?;
                Ok((signature, signer))
            })();
            match checked {
                Ok((signature, signer)) => {
                    if let Some(archive) = e2ee.as_ref().and_then(|e2ee| e2ee.archive.as_ref()) {
                        let spec = BulkSpec::of(archive, MAX_ARCHIVE_BYTES)?;
                        item.archive = Some((spec.path(dir), Zeroizing::new(*stream_key(archive)?.as_bytes())));
                    }
                    if let Some(verified) = e2ee.as_ref().and_then(|e2ee| e2ee.verified_json.clone()) {
                        item.verified = serde_json::from_value(verified).unwrap_or_default();
                    }
                    item.device = Some((device, signature, signer));
                }
                Err(why) => {
                    tracing::info!("chatd: transfer: a Tiny server's cross-signature did not check out: {why}");
                    item.e2ee_problem = true;
                }
            }
        }
        tiny.push(item);
    }
    let telegram: Vec<(String, TelegramHandoffOutcome)> = payload.telegram_results.into_iter().take(4).map(|result| (result.account_id, result.outcome)).collect();
    let telegram_missing = offer
        .networks
        .iter()
        .filter(|network| network.network == "telegram" && !telegram.iter().any(|(account, _)| *account == network.account))
        .map(|network| network.account.clone())
        .collect();
    let sessions: Vec<OtherSessionTransfer> = payload.other_sessions.into_iter().take(64).filter(|session| checked_session(session).is_some()).collect();
    // Everything the other device has: what was chosen but cannot travel, and what was not chosen
    // (the first offer lists every account; the second only the chosen ones).
    let chosen = |network: &NetworkOffer| offer.networks.iter().find(|have| have.network == network.network && have.account == network.account);
    let mut not_moved: Vec<(Network, String, String, bool)> = offer
        .networks
        .iter()
        .filter(|network| !network.transferable)
        .filter_map(|network| Some((network_of(&network.network)?, network.account.clone(), network.label.clone(), true)))
        .collect();
    let here = host.network_accounts();
    not_moved.extend(
        preview
            .iter()
            .take(256)
            .filter(|network| chosen(network).is_none())
            .filter(|network| !here.iter().any(|have| network_word(have.account.network) == network.network && have.account.account == network.account))
            .filter_map(|network| Some((network_of(&network.network)?, network.account.clone(), network.label.clone(), false))),
    );
    let names = offer
        .networks
        .iter()
        .chain(preview.iter().take(256))
        .filter_map(|network| Some((network_of(&network.network)?, network.account.clone(), network.label.chars().filter(|c| !c.is_control()).take(120).collect())))
        .collect();
    let mut sounds = Vec::new();
    for meta in payload.custom_sounds.into_iter().take(MAX_SOUNDS) {
        let Some(stream) = &meta.stream else {
            continue;
        };
        let spec = BulkSpec::of(stream, MAX_SOUND_BYTES + 64 * 1024)?;
        let key = stream_key(stream)?;
        let mut data = Vec::new();
        let file = std::fs::File::open(spec.path(dir)).map_err(|err| err.to_string())?;
        if wire::open_stream(&key, &wire::bulk_aad(session_id, stream.stream_id), file, &mut data, MAX_SOUND_BYTES).is_err() {
            return Err("A custom sound that came does not check out, so nothing was taken in.".to_owned());
        }
        if !checked_sound(&meta, &data) {
            return Err("A custom sound that came is not the sound its name says, so nothing was taken in.".to_owned());
        }
        sounds.push((meta, data));
    }
    let (starred, collapsed) = checked_curation(&payload.starred, &payload.collapsed);
    Ok(Incoming {
        tiny,
        telegram,
        telegram_missing,
        sessions,
        not_moved,
        names,
        settings: checked_settings(host, payload.settings),
        sounds,
        shell_prefs: checked_prefs(payload.shell_prefs, to_desktop),
        starred,
        collapsed,
        origins: Vec::new(),
    })
}

// ---------------------------------------------------------------------------------------------
// Writing it in.

fn outcome(network: Network, account: &str, label: &str, ok: bool, follow_up: Option<DeviceTransferFollowUp>, detail: String) -> DeviceTransferOutcome {
    DeviceTransferOutcome { network, account: account.to_owned(), label: label.to_owned(), ok, follow_up, detail }
}

/// A session for this device in the keychain's shape (`adapters::tiny::Saved`).
fn tiny_saved(origin: &str, answer: &Value, token: &str, secrets: Option<&Value>) -> Result<String, String> {
    let text = |field: &str| answer.get(field).and_then(Value::as_str).unwrap_or("").to_owned();
    let mut saved = json!({
        "base_url": origin,
        "token": token,
        "user_id": text("user_id"),
        "email": answer.get("email").and_then(Value::as_str).filter(|email| !email.is_empty()),
        "display_name": text("display_name"),
        "role": text("role"),
    });
    if let Some(secrets) = secrets {
        saved["e2ee"] = secrets.clone();
    }
    let text = saved.to_string();
    crate::adapters::tiny::parse(&text).map_err(|why| format!("The new session could not be kept: {why}"))?;
    Ok(text)
}

/// Writes in what arrived, additively. Answers the shell's preferences, the outcomes for the
/// checklist, and the results the old device reads in `committed`.
pub(crate) fn commit(host: &dyn Host, mut incoming: Incoming, policy: DeviceTransferSettingsPolicy, link_id: &[u8]) -> (Option<PortableShellPrefs>, Vec<DeviceTransferOutcome>, Vec<CommittedResult>) {
    let mut outcomes = Vec::new();
    let mut results = Vec::new();
    let said = |outcome: DeviceTransferOutcome, results: &mut Vec<CommittedResult>, outcomes: &mut Vec<DeviceTransferOutcome>| {
        results.push(CommittedResult {
            network: network_word(outcome.network),
            account: outcome.account.clone(),
            ok: outcome.ok,
            detail: (!outcome.detail.is_empty()).then(|| outcome.detail.clone()),
        });
        outcomes.push(outcome);
    };
    let here: HashSet<String> = host.tiny_accounts().into_iter().map(|account| account.origin).collect();
    for item in std::mem::take(&mut incoming.tiny) {
        let name = if item.server_name.is_empty() { bundle::host_of(&item.origin) } else { item.server_name.clone() };
        if here.contains(&item.origin) {
            said(outcome(Network::Tiny, &item.origin, &name, true, None, "Already on this device: kept as it was.".to_owned()), &mut results, &mut outcomes);
            continue;
        }
        let (result, follow_up) = tiny_commit(host, &item, link_id);
        match result {
            Ok(detail) => {
                let follow = follow_up.or(item.e2ee_problem.then_some(DeviceTransferFollowUp::E2eeLink));
                let done = outcome(Network::Tiny, &item.origin, &name, true, follow, detail);
                if follow == Some(DeviceTransferFollowUp::E2eeLink) {
                    // Signed in here, but the keys or the history did not land: the other device
                    // is the only one holding them, so a Move must not sign it out.
                    results.push(CommittedResult {
                        network: network_word(Network::Tiny),
                        account: item.origin.clone(),
                        ok: false,
                        detail: Some("Signed in, but the encryption did not come. The other device keeps its own.".to_owned()),
                    });
                    outcomes.push(done);
                } else {
                    said(done, &mut results, &mut outcomes);
                }
            }
            Err(why) => {
                let follow = follow_up.unwrap_or(DeviceTransferFollowUp::SignIn);
                let detail = if why.is_empty() { bundle::follow_up_words(follow, Network::Tiny, &name) } else { why };
                said(outcome(Network::Tiny, &item.origin, &name, false, Some(follow), detail), &mut results, &mut outcomes);
            }
        }
    }
    for server in &incoming.origins {
        if here.contains(&server.origin) {
            continue;
        }
        let name = if server.server_name.is_empty() { bundle::host_of(&server.origin) } else { server.server_name.clone() };
        let detail = bundle::follow_up_words(DeviceTransferFollowUp::SignIn, Network::Tiny, &name);
        said(outcome(Network::Tiny, &server.origin, &name, false, Some(DeviceTransferFollowUp::SignIn), detail), &mut results, &mut outcomes);
    }
    for (account, result) in &incoming.telegram {
        let (ok, follow, detail) = match result {
            TelegramHandoffOutcome::Accepted => (true, None, "Telegram is signing this device in with a session of its own.".to_owned()),
            TelegramHandoffOutcome::Needs2fa => (false, Some(DeviceTransferFollowUp::TelegramPassword), bundle::follow_up_words(DeviceTransferFollowUp::TelegramPassword, Network::Telegram, "Telegram")),
            TelegramHandoffOutcome::Fallback => (false, Some(DeviceTransferFollowUp::SignIn), bundle::follow_up_words(DeviceTransferFollowUp::SignIn, Network::Telegram, "Telegram")),
        };
        let label = incoming.name(Network::Telegram, account);
        said(outcome(Network::Telegram, account, &label, ok, follow, detail), &mut results, &mut outcomes);
    }
    for account in &incoming.telegram_missing {
        let label = incoming.name(Network::Telegram, account);
        said(
            outcome(Network::Telegram, account, &label, false, Some(DeviceTransferFollowUp::SignIn), bundle::follow_up_words(DeviceTransferFollowUp::SignIn, Network::Telegram, "Telegram")),
            &mut results,
            &mut outcomes,
        );
    }
    sessions_commit(host, &incoming, &mut results, &mut outcomes);
    for (network, account, label, chosen) in &incoming.not_moved {
        let follow = match network {
            Network::Signal | Network::Messages => DeviceTransferFollowUp::LinkFromPhone,
            _ => DeviceTransferFollowUp::SignIn,
        };
        let steps = bundle::follow_up_words(follow, *network, network.label());
        let detail = if *chosen { steps } else { format!("Not sent from the other device. {steps}") };
        outcomes.push(outcome(*network, account, label, false, Some(follow), detail));
    }
    // Settings, by the person's choice.
    let current: BTreeMap<(String, String), String> = host.settings().into_iter().map(|row| ((row.scope, row.key), row.value)).collect();
    let mut applied = 0;
    for row in &incoming.settings {
        let take = match policy {
            DeviceTransferSettingsPolicy::Apply => true,
            DeviceTransferSettingsPolicy::Merge => !current.contains_key(&(row.scope.clone(), row.key.clone())),
            DeviceTransferSettingsPolicy::Skip => false,
        };
        if take && host.set_setting(&row.scope, &row.key, &row.value).is_ok() {
            applied += 1;
        }
    }
    // Custom sounds: their files, then their rows. One already here stays.
    let mut installed = 0;
    let have_sounds = current.keys().filter(|(_, key)| key == settings::CUSTOM_SOUND).count();
    for (meta, data) in incoming.sounds.iter().take(MAX_SOUNDS.saturating_sub(have_sounds)) {
        let path = settings::sound_path(&host.support_dir(), &meta.id);
        let written = path.exists()
            || path.parent().is_some_and(|parent| protocol::private::dir(parent).is_ok()) && protocol::private::write_atomic(&path, data).is_ok();
        if written && host.set_setting(&settings::sound_of(&meta.id), settings::CUSTOM_SOUND, &meta.name).is_ok() {
            installed += 1;
        }
    }
    if !incoming.settings.is_empty() || installed > 0 {
        let detail = format!("{applied} settings and {installed} custom sounds taken in.");
        outcomes.push(outcome(Network::Tiny, "settings", "Settings", true, None, detail));
    }
    // Stars and collapsed groups: now for what is cached, again as the accounts fill in.
    if !incoming.starred.is_empty() || !incoming.collapsed.is_empty() {
        host.apply_curation(&incoming.starred, &incoming.collapsed);
        reapply_later(host, incoming.starred, incoming.collapsed);
    }
    (incoming.shell_prefs, outcomes, results)
}

/// The other networks' sessions: each network's folded into one item (with what this device has,
/// for Slack, which keeps one sign-in per item) and adopted once. An account counts as moved only
/// when it started here.
fn sessions_commit(host: &dyn Host, incoming: &Incoming, results: &mut Vec<CommittedResult>, outcomes: &mut Vec<DeviceTransferOutcome>) {
    let mut say = |outcome: DeviceTransferOutcome| {
        results.push(CommittedResult {
            network: network_word(outcome.network),
            account: outcome.account.clone(),
            ok: outcome.ok,
            detail: (!outcome.detail.is_empty()).then(|| outcome.detail.clone()),
        });
        outcomes.push(outcome);
    };
    let here = host.network_accounts();
    // (network, the folded session, the accounts it brings)
    let mut groups: Vec<(Network, Zeroizing<String>, Vec<&OtherSessionTransfer>)> = Vec::new();
    for session in &incoming.sessions {
        let Some(network) = checked_session(session) else {
            continue;
        };
        let (name, label) = (network.label(), incoming.name(network, &session.account));
        if here.iter().any(|have| have.account.network == network && have.account.account == session.account) {
            say(outcome(network, &session.account, &label, true, None, "Already on this device: kept as it was.".to_owned()));
            continue;
        }
        // One pairing per device: taking another would end the one this device has.
        if network == Network::Messages && here.iter().any(|have| have.account.network == network) {
            say(outcome(network, &session.account, &label, false, Some(DeviceTransferFollowUp::LinkFromPhone), format!("This device is already paired with {name}.")));
            continue;
        }
        let group = match groups.iter().position(|(net, _, _)| *net == network) {
            Some(index) => Some(index),
            None => {
                // Slack's item is replaced on adopt, not folded: start from what is here.
                let mine: Vec<&str> = here.iter().filter(|have| network == Network::Slack && have.account.network == network).map(|have| have.session.expose()).collect();
                match mine.split_first() {
                    None => None,
                    Some((first, rest)) => {
                        let base = rest.iter().try_fold((*first).to_owned(), |left, more| crate::adapters::fold(network, &left, more));
                        match base {
                            Ok(base) => {
                                groups.push((network, Zeroizing::new(base), Vec::new()));
                                Some(groups.len() - 1)
                            }
                            Err(why) => {
                                tracing::warn!("chatd: transfer: this device's own {name} session could not be read: {why}");
                                say(outcome(network, &session.account, &label, false, Some(DeviceTransferFollowUp::SignIn), format!("Sign in to {label} on this device.")));
                                continue;
                            }
                        }
                    }
                }
            }
        };
        match group {
            None => groups.push((network, Zeroizing::new(session.session.expose().to_owned()), vec![session])),
            Some(index) => match crate::adapters::fold(network, &groups[index].1, session.session.expose()) {
                Ok(folded) => {
                    groups[index].1 = Zeroizing::new(folded);
                    groups[index].2.push(session);
                }
                Err(why) => {
                    tracing::warn!("chatd: transfer: a {name} session could not join the others: {why}");
                    let follow = if network == Network::Messages { DeviceTransferFollowUp::LinkFromPhone } else { DeviceTransferFollowUp::SignIn };
                    say(outcome(network, &session.account, &label, false, Some(follow), format!("This device is already signed in to {name} another way. Sign in to add {label} too.")));
                }
            },
        }
    }
    for (network, folded, sessions) in groups.into_iter().filter(|(_, _, sessions)| !sessions.is_empty()) {
        let name = network.label();
        let started = host.adopt(network, &folded).unwrap_or_else(|why| {
            tracing::warn!("chatd: transfer: the {name} sessions were not taken: {why}");
            Vec::new()
        });
        for session in sessions {
            let label = incoming.name(network, &session.account);
            if started.iter().any(|account| account.network == network && account.account == session.account) {
                say(outcome(network, &session.account, &label, true, None, format!("Signed in to {label}.")));
            } else {
                let follow = if network == Network::Messages { DeviceTransferFollowUp::LinkFromPhone } else { DeviceTransferFollowUp::SignIn };
                say(outcome(network, &session.account, &label, false, Some(follow), bundle::follow_up_words(follow, network, &label)));
            }
        }
    }
}

/// The accounts just started fill the store over the next minutes: the stars and collapsed
/// groups are put on again a few times, then forgotten.
fn reapply_later(host: &dyn Host, starred: Vec<Key>, collapsed: Vec<(Key, String)>) {
    let _ = host;
    let Some(host) = lock(&LIVE_HOST).clone() else {
        return;
    };
    super::spawn("transfer-curation", move || {
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_secs(30));
            host.apply_curation(&starred, &collapsed);
        }
    });
}

/// A host that outlives a request, for the curation thread: only chatd's own registers one.
static LIVE_HOST: std::sync::Mutex<Option<Arc<dyn Host>>> = std::sync::Mutex::new(None);

/// chatd's own host, kept so work that outlives a request (curation) can reach the store.
pub(crate) fn register_live_host(host: Arc<dyn Host>) {
    *lock(&LIVE_HOST) = Some(host);
}

/// One Tiny server: its own session (redeemed, or the token that moved), its encryption device,
/// its history and verifications. `Err("")` means "sign in" with the standard words.
fn tiny_commit(host: &dyn Host, item: &TinyIncoming, link_id: &[u8]) -> (Result<String, String>, Option<DeviceTransferFollowUp>) {
    if item.sign_in {
        return (Err(String::new()), Some(DeviceTransferFollowUp::SignIn));
    }
    let (answer, token, how) = if let Some((grant, verifier)) = &item.grant {
        match relay::redeem_handoff(&item.origin, grant.expose(), verifier) {
            Ok(answer) => {
                let token = answer.get("token").and_then(Value::as_str).unwrap_or("").to_owned();
                (answer, token, "Signed in with a session of its own.")
            }
            Err(relay::Redeem::Disabled) => return (Err("The server's owner turned off device handoff. Sign in on this device.".to_owned()), Some(DeviceTransferFollowUp::SignIn)),
            Err(relay::Redeem::Invalid) => return (Err("The handoff ran out before it was used. Sign in on this device.".to_owned()), Some(DeviceTransferFollowUp::SignIn)),
            Err(relay::Redeem::Failed(why)) => return (Err(why), Some(DeviceTransferFollowUp::SignIn)),
        }
    } else if let Some(token) = &item.legacy_token {
        let mut answer = relay::me(&item.origin, token.expose()).unwrap_or(Value::Null);
        if answer.get("user_id").and_then(Value::as_str).is_none() {
            answer["user_id"] = json!(item.user_id);
        }
        if answer.get("role").and_then(Value::as_str).is_none_or(|role| !matches!(role, "owner" | "admin" | "member")) {
            answer["role"] = json!("member");
        }
        (answer, token.expose().to_owned(), "The session moved from the other device.")
    } else {
        return (Err(String::new()), Some(DeviceTransferFollowUp::SignIn));
    };
    if answer.get("user_id").and_then(Value::as_str) != Some(item.user_id.as_str()) {
        return (Err("The server opened a session for another account, so it was not kept.".to_owned()), Some(DeviceTransferFollowUp::SignIn));
    }
    let token = Zeroizing::new(token);
    let secrets = item.device.as_ref().and_then(|(device, _, _)| device.secrets.as_ref());
    let saved = match tiny_saved(&item.origin, &answer, &token, secrets) {
        Ok(saved) => Zeroizing::new(saved),
        Err(why) => return (Err(why), Some(DeviceTransferFollowUp::SignIn)),
    };
    // The encryption device first, so the account starts with it ready.
    let mut detail = how.to_owned();
    let mut follow = None;
    if let Some((device, signature, signer)) = &item.device {
        let registered = relay::register_device(&item.origin, &token, &device.device_id, &device.signature_key, signature, &host.device_label())
            .and_then(|()| relay::publish_keys(&item.origin, &token, &device.device_id, &device.key_packages, &device.last_resort));
        match registered {
            Ok(()) => detail.push_str(" Encryption is set up with a device of its own, approved by the other device."),
            Err(why) => {
                tracing::info!("chatd: transfer: a Tiny device was not registered: {why}");
                follow = Some(DeviceTransferFollowUp::E2eeLink);
            }
        }
        if follow.is_none() {
            if let Err(why) = host.adopt(Network::Tiny, &saved) {
                return (Err(format!("The session could not be kept: {why}")), Some(DeviceTransferFollowUp::SignIn));
            }
            if let Some((path, key)) = &item.archive {
                match host.tiny_merge_history(&saved, key, link_id, path, signer) {
                    Ok(messages) => detail.push_str(&format!(" {messages} encrypted messages came with it.")),
                    Err(why) => tracing::info!("chatd: transfer: a history archive was not taken in: {why}"),
                }
            }
            let added = host.tiny_merge_verified(&item.user_id, &item.verified);
            if added > 0 {
                detail.push_str(&format!(" {added} verified safety numbers kept."));
            }
            return (Ok(detail), None);
        }
    }
    if let Err(why) = host.adopt(Network::Tiny, &saved) {
        return (Err(format!("The session could not be kept: {why}")), Some(DeviceTransferFollowUp::SignIn));
    }
    (Ok(detail), follow)
}

// ---------------------------------------------------------------------------------------------
// The offline transfer file.

/// Writes a `TNYT1` file. Never a Tiny private key, MLS state or Signal vault: Tiny servers go as
/// origins, and only the sessions the design allows in a file (Discord, Mattermost and Fluxer; Slack and
/// Teams in Move mode). A file cannot say it arrived, so nothing is ever signed out here.
pub(crate) fn export_file(
    host: &dyn Host,
    path: &Path,
    passphrase: &str,
    mode: DeviceTransferMode,
    selection: &DeviceTransferSelection,
    shell_prefs: PortableShellPrefs,
) -> Result<DeviceTransferState, String> {
    export_file_with(host, path, passphrase, mode, selection, shell_prefs, e2ee::backup::Params::default())
}

pub(crate) fn export_file_with(
    host: &dyn Host,
    path: &Path,
    passphrase: &str,
    mode: DeviceTransferMode,
    selection: &DeviceTransferSelection,
    shell_prefs: PortableShellPrefs,
    params: e2ee::backup::Params,
) -> Result<DeviceTransferState, String> {
    if !wire::passphrase_ok(passphrase) {
        return Err(format!("The passphrase needs at least {} characters.", wire::MIN_PASSPHRASE_CHARS));
    }
    let catalog = bundle::Catalog::build(host, None);
    let mut file = OfflineTransferBundle::new(super::wire_mode(mode));
    file.created = super::now_secs().to_string();
    file.from_label = host.device_label();
    file.from_os = host.os();
    if selection.settings {
        file.settings = catalog.settings.clone();
    }
    if selection.custom_sounds {
        for (id, name) in &catalog.sounds {
            let Ok(data) = std::fs::read(settings::sound_path(&host.support_dir(), id)) else {
                continue;
            };
            let sha = hex(&<sha2::Sha256 as sha2::Digest>::digest(&data));
            let meta = TransferredSoundMeta { id: id.clone(), name: name.clone(), bytes: data.len() as u64, sha256: sha, stream: None };
            if checked_sound(&meta, &data) {
                file.custom_sounds.push(OfflineSound { meta, data });
            }
        }
    }
    for account in &catalog.networks {
        let network = account.account.network;
        let allowed = match network {
            Network::Discord | Network::Mattermost | Network::Fluxer => true,
            Network::Slack | Network::Teams => mode == DeviceTransferMode::Move,
            // Google Messages too: a file never signs this device out, so a copied pairing
            // would run on two devices.
            _ => false,
        };
        if allowed && selection.networks.contains(&account.account) {
            file.other_sessions.push(OtherSessionTransfer { network: network_word(network), account: account.account.account.clone(), session: account.session.clone() });
        }
    }
    file.tiny_servers = catalog
        .tiny
        .iter()
        .filter(|(account, _, _)| selection.tiny.contains(&account.origin))
        .map(|(account, caps, _)| TinyServerOffer {
            origin: account.origin.clone(),
            server_name: bundle::host_of(&account.origin),
            user_id: account.user_id.clone(),
            device_handoff: caps.handoff_allowed(),
            e2ee: account.e2ee,
            already_on_new: false,
        })
        .collect();
    if selection.shell_prefs && !shell_prefs.is_empty() {
        file.shell_prefs = serde_json::to_value(shell_prefs).ok();
    }
    if selection.curation {
        file.starred = host.starred().iter().take(MAX_CURATION).filter_map(|key| serde_json::to_string(key).ok()).collect();
        file.collapsed = host.collapsed().iter().take(MAX_CURATION).map(|(space, group)| json!({ "space": space, "group": group }).to_string()).collect();
    }
    // Written beside and moved over, owner-only: a half-written file never takes the name.
    let part = path.with_extension("tnyt.part");
    let result = (|| {
        let out = protocol::private::create(&part).map_err(|err| format!("The file could not be written: {err}"))?;
        let mut out = std::io::BufWriter::new(out);
        wire::write_tnyt1_with(&file, passphrase, params, &mut out).map_err(e2ee_words)?;
        std::io::Write::flush(&mut out).map_err(|err| err.to_string())?;
        drop(out);
        std::fs::rename(&part, path).map_err(|err| format!("The file could not be written: {err}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result?;
    let mut outcomes = vec![outcome(
        Network::Tiny,
        "settings",
        "Settings",
        true,
        None,
        format!("{} settings and {} custom sounds written.", file.settings.len(), file.custom_sounds.len()),
    )];
    for session in &file.other_sessions {
        if let Some(network) = network_of(&session.network) {
            outcomes.push(outcome(network, &session.account, "", true, None, "Written to the file. This device stays signed in.".to_owned()));
        }
    }
    Ok(DeviceTransferState {
        phase: DeviceTransferPhase::Done,
        role: Some(DeviceTransferRole::Old),
        mode,
        transport: Some(DeviceTransferTransport::File),
        outcomes,
        ..DeviceTransferState::default()
    })
}

/// Reads a `TNYT1` file and writes it in, additively.
pub(crate) fn import_file(host: &dyn Host, path: &Path, passphrase: &str, policy: DeviceTransferSettingsPolicy) -> Result<(Option<PortableShellPrefs>, Vec<DeviceTransferOutcome>), String> {
    let file = std::fs::File::open(path).map_err(|err| format!("The file could not be opened: {err}"))?;
    let bundle = wire::read_tnyt1(std::io::BufReader::new(file), passphrase).map_err(|err| match err {
        e2ee::Error::Authentication => "That passphrase does not open this file (or the file was changed).".to_owned(),
        other => e2ee_words(other),
    })?;
    let to_desktop = !host.mobile();
    let mut sounds = Vec::new();
    for sound in bundle.custom_sounds.into_iter().take(MAX_SOUNDS) {
        if !checked_sound(&sound.meta, &sound.data) {
            return Err("A custom sound in the file is not the sound its name says, so nothing was taken in.".to_owned());
        }
        sounds.push((sound.meta, sound.data));
    }
    let (starred, collapsed) = checked_curation(&bundle.starred, &bundle.collapsed);
    // Files have no separate offer. Recover the name from the selected account
    // so two workspaces on the same network remain distinguishable in the checklist.
    let sessions: Vec<_> = bundle.other_sessions.into_iter().take(64).filter(|session| checked_session(session).is_some()).collect();
    let names = sessions.iter().filter_map(|session| {
        let network = checked_session(session)?;
        let account = crate::adapters::accounts(network, session.session.expose()).ok()?.into_iter().find(|a| a.account == session.account)?;
        let label = account.name.chars().filter(|c| !c.is_control()).take(120).collect();
        Some((network, account.account, label))
    }).collect();
    let incoming = Incoming {
        tiny: Vec::new(),
        telegram: Vec::new(),
        telegram_missing: Vec::new(),
        sessions,
        not_moved: Vec::new(),
        names,
        settings: checked_settings(host, bundle.settings),
        sounds,
        shell_prefs: checked_prefs(bundle.shell_prefs, to_desktop),
        starred,
        collapsed,
        origins: bundle.tiny_servers.into_iter().take(32).filter(|server| wire::validate_relay_url(&server.origin).is_ok()).collect(),
    };
    let (prefs, outcomes, _) = commit(host, incoming, policy, b"tnyt1");
    Ok((prefs, outcomes))
}
