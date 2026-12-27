//! The old device's half: what it offers, the six digits and the owner approval, the payload it
//! builds once the new device sent its keys, and (Move mode only) letting go of each account,
//! never before the new device's authenticated `committed`.
//!
//! The network matrix (design section 6):
//!
//! | Network  | Add                                   | Move                                       |
//! |----------|---------------------------------------|--------------------------------------------|
//! | Tiny     | fresh session (`device_handoff`)      | same, then the old session and device end  |
//! | Telegram | `auth.acceptLoginToken`               | same, then `auth.logOut` here              |
//! | Discord  | the token                             | the token; forgotten here, no logout       |
//! | Slack    | opt-in, with the rotation caveat      | the session; forgotten here                |
//! | Teams    | opt-in, with the sign-in caveat       | the session; forgotten here                |
//! | Messages | never (pair from the phone)           | the pairing; forgotten here                |
//! | Signal   | never (link from the primary phone)   | never                                      |

use super::{
    b64, e2ee_words, hex, lan, next_message, relay, scope_of, stream_ref, unb64, wire_mode, Approval, BulkFile, Host,
    Link, NetworkAccount, Retire, Session, TinyAccount, MAX_CURATION, MAX_SETTINGS, MAX_SOUNDS, MAX_SOUND_BYTES, PAYLOAD_STREAM,
    PERSON, STEP,
};
use e2ee::archive::ArchiveKey;
use e2ee::transfer::{
    self as wire, BulkHeader, BulkKind, CommittedSummary, E2eeBundlePayload, HelloNew, NetworkOffer, OfferSummary, OtherSessionTransfer,
    PlatformKind, ReadyForTransfer, SettingsSummary, TelegramHandoffOutcome, TelegramHandoffResult, TinyHandoffResult,
    TinyServerOffer, TransferChannel, TransferPayload, TransferWire, TransferredSetting, TransferredSoundMeta,
};
use protocol::settings::{self, Portability};
use protocol::{
    AccountKey, DeviceTransferFollowUp, DeviceTransferMode, DeviceTransferNetworkItem, DeviceTransferOutcome, DeviceTransferPeer,
    DeviceTransferPhase, DeviceTransferSelection, DeviceTransferTinyItem, Network,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const OUT_OF_TURN: &str = "The other device said something out of turn, so the transfer was stopped.";
const REASON: &str = "Approve sending your Tiny accounts and settings to another device";

/// Whether a network's session may travel in `mode`, and what to say about it.
pub(crate) fn travels(network: Network, mode: DeviceTransferMode) -> bool {
    match network {
        Network::Discord | Network::Slack | Network::Teams | Network::Telegram | Network::Mattermost | Network::Fluxer => true,
        Network::Messages => mode == DeviceTransferMode::Move,
        Network::Signal | Network::Tiny => false,
    }
}

pub(crate) fn caveat(network: Network) -> Option<String> {
    match network {
        Network::Slack => Some("Slack may sign out one device when its cookies rotate.".to_owned()),
        Network::Teams => Some("Work or school accounts may ask to sign in again.".to_owned()),
        Network::Messages => Some("Moves the pairing: this device stops receiving texts. In Add mode, pair the new device with your phone instead.".to_owned()),
        Network::Signal => Some("Never copied: link the new device from your primary Signal phone.".to_owned()),
        Network::Telegram => Some("Telegram signs the new device in on its own; it may ask for your two-step password.".to_owned()),
        _ => None,
    }
}

/// What this device has to offer, before the person chose.
pub(crate) struct Catalog {
    pub tiny: Vec<(TinyAccount, relay::Caps, bool)>,
    pub networks: Vec<NetworkAccount>,
    pub settings: Vec<TransferredSetting>,
    pub desktop_only: u32,
    pub sounds: Vec<(String, String)>,
}

impl Catalog {
    pub(crate) fn build(host: &dyn Host, hello: Option<&HelloNew>) -> Catalog {
        let to_desktop = hello.is_none_or(|hello| hello.platform_kind == PlatformKind::Desktop);
        let from_desktop = !host.mobile();
        let has = |network: &str, account: &str| {
            hello.is_some_and(|hello| hello.existing_accounts.iter().any(|existing| existing.network == network && existing.account == account))
        };
        let tiny = host
            .tiny_accounts()
            .into_iter()
            .map(|account| {
                let caps = relay::capabilities(&account.origin, account.token.expose());
                let already = has("tiny", &account.origin);
                (account, caps, already)
            })
            .collect();
        let networks = host.network_accounts().into_iter().filter(|account| account.account.network != Network::Tiny).collect();
        let mut settings_rows = Vec::new();
        let mut desktop_only = 0;
        let mut sounds = Vec::new();
        for row in host.settings() {
            if row.key == settings::CUSTOM_SOUND {
                if let Some(id) = settings::sound_scope(&row.scope) {
                    sounds.push((id.to_owned(), row.value.clone()));
                }
                continue;
            }
            if !settings::transfers(&row.key, from_desktop, to_desktop) || !settings::valid(&row.scope, &row.key, &row.value) {
                continue;
            }
            if settings::portability(&row.key) == Some(Portability::DesktopOnly) {
                desktop_only += 1;
            }
            if settings_rows.len() < MAX_SETTINGS {
                settings_rows.push(TransferredSetting { scope: row.scope, key: row.key, value: row.value });
            }
        }
        sounds.truncate(MAX_SOUNDS);
        Catalog { tiny, networks, settings: settings_rows, desktop_only, sounds }
    }

    fn tiny_offer(&self, origins: Option<&[String]>) -> Vec<TinyServerOffer> {
        self.tiny
            .iter()
            .filter(|(account, _, _)| origins.is_none_or(|origins| origins.contains(&account.origin)))
            .map(|(account, caps, already)| TinyServerOffer {
                origin: account.origin.clone(),
                server_name: host_of(&account.origin),
                user_id: account.user_id.clone(),
                device_handoff: caps.handoff_allowed(),
                e2ee: account.e2ee,
                already_on_new: *already,
            })
            .collect()
    }

    fn network_offer(&self, mode: DeviceTransferMode, chosen: Option<&[AccountKey]>) -> Vec<NetworkOffer> {
        self.networks
            .iter()
            .filter(|account| chosen.is_none_or(|chosen| chosen.contains(&account.account)))
            .map(|account| NetworkOffer {
                network: super::network_word(account.account.network),
                account: account.account.account.clone(),
                label: account.label.clone(),
                transferable: travels(account.account.network, mode),
                caveat: caveat(account.account.network),
            })
            .collect()
    }

    fn summary(&self, mode: DeviceTransferMode, selection: Option<&DeviceTransferSelection>, shell_prefs: bool) -> OfferSummary {
        let settings_on = selection.is_none_or(|selection| selection.settings);
        let sounds_on = selection.is_none_or(|selection| selection.custom_sounds);
        OfferSummary {
            mode: wire_mode(mode),
            tiny_servers: self.tiny_offer(selection.map(|selection| selection.tiny.as_slice())),
            networks: self.network_offer(mode, selection.map(|selection| selection.networks.as_slice())),
            settings_summary: SettingsSummary {
                portable: if settings_on { (self.settings.len() as u32).saturating_sub(self.desktop_only) } else { 0 },
                desktop_only: if settings_on { self.desktop_only } else { 0 },
                custom_sounds: if sounds_on { self.sounds.len() as u32 } else { 0 },
                shell_prefs: shell_prefs && selection.is_none_or(|selection| selection.shell_prefs),
            },
        }
    }
}

pub(crate) fn host_of(origin: &str) -> String {
    let rest = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest).chars().take(120).collect()
}

/// What to let go of in Move mode once the new device committed.
enum Moved {
    Tiny { account: TinyAccount, legacy: bool },
    Telegram(AccountKey),
    Network(AccountKey),
}

/// The old device's half of the conversation.
pub(crate) fn run_old(session: &Arc<Session>, link: &mut dyn Link, channel: &mut TransferChannel, first: Option<TransferWire>) -> Result<(), String> {
    let host = session.host.clone();
    let stop = || session.stopped();
    let hello = match first {
        Some(first) => first,
        None => next_message(link, channel, STEP, &stop)?,
    };
    let TransferWire::HelloNew(hello) = hello else {
        return Err(OUT_OF_TURN.to_owned());
    };
    let peer_mobile = hello.platform_kind == PlatformKind::Mobile;
    let catalog = Catalog::build(host.as_ref(), Some(&hello));
    let shell_prefs = session.inner().shell_prefs.clone();
    let pake = channel.auth() == wire::ChannelAuth::Pake;
    session.show(|view| {
        view.phase = DeviceTransferPhase::Confirm;
        view.peer = Some(DeviceTransferPeer {
            label: hello.device_label.chars().filter(|c| !c.is_control()).take(80).collect(),
            os: hello.os.chars().filter(|c| !c.is_control()).take(40).collect(),
            mobile: peer_mobile,
        });
        view.tiny = catalog
            .tiny
            .iter()
            .map(|(account, caps, already)| DeviceTransferTinyItem {
                origin: account.origin.clone(),
                server_name: host_of(&account.origin),
                account: Some(AccountKey { network: Network::Tiny, account: account.user_id.clone() }),
                device_handoff: caps.handoff_allowed(),
                e2ee: account.e2ee,
                already_on_new: *already,
            })
            .collect();
        view.networks = catalog
            .networks
            .iter()
            .map(|account| DeviceTransferNetworkItem {
                account: account.account.clone(),
                label: account.label.clone(),
                add: travels(account.account.network, DeviceTransferMode::Add),
                move_: travels(account.account.network, DeviceTransferMode::Move),
                caveat: caveat(account.account.network),
            })
            .collect();
        view.settings = catalog.settings.len() as u32;
        view.custom_sounds = catalog.sounds.len() as u32;
        view.attempts_left = if pake { 0 } else { u32::from(wire::MAX_DIGIT_ATTEMPTS) };
    });
    // A first look for the new device; also what authenticates this side when it listened.
    link.send(channel, &TransferWire::OfferSummary(catalog.summary(DeviceTransferMode::Add, None, !shell_prefs.is_empty())))?;

    // The digits, the mode and the selection.
    let mut wrong = 0u32;
    let approval: Approval = loop {
        let asked = lan::idle_until(session, link, channel, PERSON, |inner| inner.approval.take())?;
        match channel.confirm_digits(&asked.digits) {
            Ok(true) => {
                session.inner().verdict = Some(Ok(true));
                session.wake.notify_all();
                break asked;
            }
            Ok(false) => {
                wrong += 1;
                let left = u32::from(wire::MAX_DIGIT_ATTEMPTS).saturating_sub(wrong);
                session.inner().verdict = Some(Ok(false));
                session.show(|view| view.attempts_left = left);
            }
            Err(_) => {
                let why = "Too many wrong digits, so the transfer was stopped. Start again on both devices.".to_owned();
                session.inner().verdict = Some(Err(why.clone()));
                session.wake.notify_all();
                return Err(why);
            }
        }
    };
    let mode = approval.mode;
    session.show(|view| {
        view.phase = DeviceTransferPhase::Approving;
        view.mode = mode;
        view.attempts_left = 0;
    });
    // The owner approval, with nothing locked while the person authenticates.
    host.approve(REASON, &stop)?;
    if session.stopped() {
        return Err(super::STOPPED.to_owned());
    }
    let selection = approval.selection;
    link.send(channel, &TransferWire::OfferSummary(catalog.summary(mode, Some(&selection), !shell_prefs.is_empty())))?;
    session.show(|view| view.phase = DeviceTransferPhase::Transferring);

    let ready = next_message(link, channel, STEP, &stop)?;
    let TransferWire::ReadyForTransfer(ready) = ready else {
        return Err(OUT_OF_TURN.to_owned());
    };
    let out = session.staging_dir().join(format!("out-{}", hex(channel.session_id())));
    let _ = std::fs::remove_dir_all(&out);
    protocol::private::dir(&out).map_err(|err| format!("The staging folder could not be made: {err}"))?;
    let result = (|| {
        let built = build(host.as_ref(), &catalog, &hello, &ready, mode, &selection, shell_prefs, channel.session_id(), &out)?;
        let total: u64 = built.bulk.iter().map(|file| file.bytes).sum();
        session.show(|view| {
            view.total = total;
            view.done = 0;
        });
        let json = serde_json::to_vec(&built.payload).map_err(|_| "The transfer could not be written.".to_owned())?;
        let moved = |done: u64| session.show(|view| view.done = done);
        if link.fits(json.len()) && !session.options.spill_payload {
            link.deliver(channel, &TransferWire::TransferPayload(Box::new(built.payload)), &built.bulk, &moved)?;
        } else {
            // Too much for the relay's messages: the payload goes in the blob, first.
            let (header, file) = spill(&json, channel.session_id(), &out)?;
            let mut bulk = vec![file];
            bulk.extend(built.bulk.iter().cloned());
            session.show(|view| view.total = total + bulk[0].bytes);
            link.deliver(channel, &TransferWire::BulkHeader(header), &bulk, &moved)?;
        }
        // Nothing is let go of before this.
        let committed = match next_message(link, channel, PERSON, &stop) {
            Ok(TransferWire::Committed(committed)) => committed,
            Ok(_) => return Err(OUT_OF_TURN.to_owned()),
            Err(why) => {
                if mode == DeviceTransferMode::Move {
                    session.show(|view| view.unconfirmed_move = true);
                    return Err(format!("{why} Nothing was signed out here: check the new device before signing out of this one."));
                }
                return Err(why);
            }
        };
        finish(host.as_ref(), session, mode, built.moved, &committed, &catalog);
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&out);
    result
}

/// The new device committed: the outcomes, the siblings, and in Move mode letting go.
fn finish(host: &dyn Host, session: &Session, mode: DeviceTransferMode, moved: Vec<Moved>, committed: &CommittedSummary, catalog: &Catalog) {
    let ok = |network: &str, account: &str| committed.results.iter().any(|result| result.ok && result.network == network && result.account == account);
    for item in &moved {
        if let Moved::Tiny { account, .. } = item {
            if ok("tiny", &account.origin) {
                host.tiny_new_sibling(account);
            }
        }
    }
    if mode == DeviceTransferMode::Move {
        for item in moved {
            match item {
                Moved::Tiny { account, legacy } if ok("tiny", &account.origin) => {
                    let key = AccountKey { network: Network::Tiny, account: account.user_id.clone() };
                    if legacy {
                        // The token itself moved: ending it would sign the new device out.
                        host.retire(&key, Retire::ForgetLocally);
                    } else {
                        host.tiny_retire_device(&account);
                        host.retire(&key, Retire::SignOut);
                    }
                }
                Moved::Telegram(key) if ok("telegram", &key.account) => host.retire(&key, Retire::SignOut),
                Moved::Network(key) if ok(&super::network_word(key.network), &key.account) => host.retire(&key, Retire::ForgetLocally),
                _ => {}
            }
        }
    }
    let outcomes: Vec<DeviceTransferOutcome> = committed
        .results
        .iter()
        .take(256)
        .filter_map(|result| {
            let network = super::network_of(&result.network)?;
            let label = if network == Network::Tiny {
                host_of(&result.account)
            } else {
                catalog
                    .networks
                    .iter()
                    .find(|account| account.account.network == network && account.account.account == result.account)
                    .map(|account| account.label.clone())
                    .unwrap_or_default()
            };
            Some(DeviceTransferOutcome {
                network,
                account: result.account.chars().take(200).collect(),
                label,
                ok: result.ok,
                follow_up: None,
                detail: result.detail.clone().unwrap_or_default().chars().filter(|c| !c.is_control()).take(300).collect(),
            })
        })
        .collect();
    session.show(|view| {
        view.phase = DeviceTransferPhase::Done;
        view.mode = mode;
        view.outcomes = outcomes;
    });
}

/// The payload's JSON as a stream of its own, for the relay's blob.
fn spill(json: &[u8], session_id: &[u8; 16], out: &Path) -> Result<(BulkHeader, BulkFile), String> {
    let key = ArchiveKey::generate().map_err(e2ee_words)?;
    let path = out.join("payload.bin");
    let file = protocol::private::create(&path).map_err(|err| err.to_string())?;
    let summary = wire::seal_stream(&key, &wire::bulk_aad(session_id, PAYLOAD_STREAM), json, std::io::BufWriter::new(file)).map_err(e2ee_words)?;
    let stream = stream_ref(PAYLOAD_STREAM, key.as_bytes(), summary.bytes, &summary.sha256, summary.chunks);
    Ok((BulkHeader { kind: BulkKind::Archive, stream }, BulkFile { stream_id: PAYLOAD_STREAM, path, bytes: summary.bytes }))
}

struct Built {
    payload: TransferPayload,
    bulk: Vec<BulkFile>,
    moved: Vec<Moved>,
}

#[allow(clippy::too_many_arguments)]
fn build(
    host: &dyn Host,
    catalog: &Catalog,
    hello: &HelloNew,
    ready: &ReadyForTransfer,
    mode: DeviceTransferMode,
    selection: &DeviceTransferSelection,
    shell_prefs: protocol::PortableShellPrefs,
    session_id: &[u8; 16],
    out: &Path,
) -> Result<Built, String> {
    let to_desktop = hello.platform_kind == PlatformKind::Desktop;
    let mut bulk = Vec::new();
    let mut moved = Vec::new();
    let mut next_stream = PAYLOAD_STREAM + 1;
    let mut payload = TransferPayload {
        mode: wire_mode(mode),
        tiny_handoffs: Vec::new(),
        telegram_results: Vec::new(),
        other_sessions: Vec::new(),
        settings: Vec::new(),
        shell_prefs: None,
        custom_sounds: Vec::new(),
        starred: Vec::new(),
        collapsed: Vec::new(),
    };

    // Telegram first: the new device's login tokens last about thirty seconds, and the Tiny servers
    // below ask the network and pack history. Accepted on this device's own sessions.
    let telegram: Vec<&NetworkAccount> = catalog
        .networks
        .iter()
        .filter(|account| account.account.network == Network::Telegram && selection.networks.contains(&account.account))
        .collect();
    for request in ready.telegram_tokens.iter().take(4) {
        // A new device from before it named the account sends none: then the only one.
        let named = telegram.iter().find(|account| account.account.account == request.account_id);
        let Some(account) = named.or(telegram.first().filter(|_| request.account_id.is_empty() && telegram.len() == 1)) else {
            tracing::warn!("chatd: transfer: a Telegram login token named no account here");
            continue;
        };
        let outcome = match unb64(request.login_token.expose()) {
            Some(token) if !token.is_empty() && token.len() <= 512 => {
                host.telegram_accept_token(&account.account, &token).unwrap_or_else(|why| {
                    tracing::warn!("chatd: transfer: Telegram did not take the new device's login token: {why}");
                    TelegramHandoffOutcome::Fallback
                })
            }
            _ => {
                tracing::warn!("chatd: transfer: the new device's Telegram login token could not be read");
                TelegramHandoffOutcome::Fallback
            }
        };
        if outcome == TelegramHandoffOutcome::Accepted {
            moved.push(Moved::Telegram(account.account.clone()));
        }
        payload.telegram_results.push(TelegramHandoffResult { account_id: account.account.account.clone(), outcome });
    }

    // Tiny servers.
    for (account, caps, _) in &catalog.tiny {
        if !selection.tiny.contains(&account.origin) {
            continue;
        }
        let Some(enrollment) = ready.tiny_enrollments.iter().find(|enrollment| enrollment.origin == account.origin) else {
            // The new device has it already, or does not want it.
            continue;
        };
        let mut result = TinyHandoffResult {
            origin: account.origin.clone(),
            user_id: account.user_id.clone(),
            server_name: host_of(&account.origin),
            grant_code: None,
            legacy_token: None,
            sign_in_required: false,
            cross_signature: None,
            approve_signer: None,
            e2ee: None,
        };
        if caps.handoff_routes() {
            if !caps.handoff_allowed() {
                // The owner turned it off: respected, in either mode.
                result.sign_in_required = true;
            } else {
                match relay::issue_handoff(&account.origin, account.token.expose(), &enrollment.pkce_challenge, &hello.device_label) {
                    relay::Handoff::Granted(code) => result.grant_code = Some(code),
                    relay::Handoff::Disabled => result.sign_in_required = true,
                    relay::Handoff::Missing if mode == DeviceTransferMode::Move => result.legacy_token = Some(account.token.clone()),
                    relay::Handoff::Missing => result.sign_in_required = true,
                    relay::Handoff::Failed(why) => {
                        tracing::info!("chatd: transfer: a Tiny handoff failed: {why}");
                        result.sign_in_required = true;
                    }
                }
            }
        } else if caps.reachable && mode == DeviceTransferMode::Move {
            // A server from before the handoff: only a move may carry the token itself.
            result.legacy_token = Some(account.token.clone());
        } else {
            result.sign_in_required = true;
        }
        let travels = result.grant_code.is_some() || result.legacy_token.is_some();
        if travels && account.e2ee && !enrollment.device_id.is_empty() {
            match e2ee_bundle(host, account, enrollment, selection, session_id, out, next_stream) {
                Ok((signature, signer, e2ee, file)) => {
                    result.cross_signature = Some(b64(&signature));
                    result.approve_signer = Some(signer);
                    result.e2ee = Some(e2ee);
                    if let Some(file) = file {
                        next_stream += 1;
                        bulk.push(file);
                    }
                }
                Err(why) => tracing::info!("chatd: transfer: the encryption of a Tiny server did not travel: {why}"),
            }
        }
        if travels {
            moved.push(Moved::Tiny { account: account.clone(), legacy: result.legacy_token.is_some() });
        }
        payload.tiny_handoffs.push(result);
    }

    // The other networks, as the matrix allows in this mode.
    for account in &catalog.networks {
        let network = account.account.network;
        if network == Network::Telegram || !selection.networks.contains(&account.account) || !travels(network, mode) {
            continue;
        }
        payload.other_sessions.push(OtherSessionTransfer {
            network: super::network_word(network),
            account: account.account.account.clone(),
            session: account.session.clone(),
        });
        moved.push(Moved::Network(account.account.clone()));
    }

    // Settings, sounds, the shell's own, curation.
    if selection.settings {
        payload.settings = catalog
            .settings
            .iter()
            .filter(|row| settings::transfers(&row.key, !host.mobile(), to_desktop))
            .cloned()
            .collect();
    }
    if selection.custom_sounds {
        for (id, name) in &catalog.sounds {
            match seal_sound(host, id, name, session_id, out, next_stream) {
                Ok((meta, file)) => {
                    next_stream += 1;
                    bulk.push(file);
                    payload.custom_sounds.push(meta);
                }
                Err(why) => tracing::info!("chatd: transfer: a custom sound was left out: {why}"),
            }
        }
    }
    if selection.shell_prefs && !shell_prefs.is_empty() {
        payload.shell_prefs = serde_json::to_value(shell_prefs.for_target(to_desktop)).ok();
    }
    if selection.curation {
        payload.starred = host.starred().iter().take(MAX_CURATION).filter_map(|key| serde_json::to_string(key).ok()).collect();
        payload.collapsed = host
            .collapsed()
            .iter()
            .take(MAX_CURATION)
            .map(|(space, group)| json!({ "space": space, "group": group }).to_string())
            .collect();
    }
    Ok(Built { payload, bulk, moved })
}

type E2eeParts = (Vec<u8>, e2ee::link::ApproveSigner, E2eeBundlePayload, Option<BulkFile>);

/// Cross-signs the new device's key, and packs the history (with the public pins) for it.
fn e2ee_bundle(
    host: &dyn Host,
    account: &TinyAccount,
    enrollment: &wire::TinyEnrollmentRequest,
    selection: &DeviceTransferSelection,
    session_id: &[u8; 16],
    out: &Path,
    stream_id: u32,
) -> Result<E2eeParts, String> {
    let key = unb64(&enrollment.signature_pub)
        .filter(|key| key.len() == e2ee::identity::SIGNATURE_KEY_LEN && key[0] == 4)
        .ok_or("The new device's encryption key could not be read.")?;
    e2ee::DeviceId::parse(&enrollment.device_id).map_err(|_| "The new device's id could not be read.".to_owned())?;
    let signed = host.tiny_cross_sign(account, &enrollment.device_id, &key)?;
    // Even with no history chosen, the archive carries the public identity pins.
    let path: PathBuf = out.join(format!("archive-{stream_id}.bin"));
    let packed = host.tiny_pack_history(account, scope_of(selection.history), session_id, &path)?;
    let file = BulkFile { stream_id, path, bytes: packed.bytes };
    let verified = host.tiny_verified(&account.user_id);
    let e2ee = E2eeBundlePayload {
        archive: Some(stream_ref(stream_id, &*packed.key, packed.bytes, &packed.sha256, packed.chunks)),
        public_trust: packed.public_trust,
        verified_json: (!verified.is_empty()).then(|| serde_json::to_value(&verified).unwrap_or(Value::Null)),
    };
    Ok((signed.signature, signed.signer, e2ee, Some(file)))
}

/// A custom sound, checked against its id and sealed as a bulk stream.
fn seal_sound(host: &dyn Host, id: &str, name: &str, session_id: &[u8; 16], out: &Path, stream_id: u32) -> Result<(TransferredSoundMeta, BulkFile), String> {
    let path = settings::sound_path(&host.support_dir(), id);
    let size = std::fs::metadata(&path).map_err(|err| err.to_string())?.len();
    if size == 0 || size > MAX_SOUND_BYTES {
        return Err("too large".to_owned());
    }
    let data = std::fs::read(&path).map_err(|err| err.to_string())?;
    let sha = super::hex(&<sha2::Sha256 as sha2::Digest>::digest(&data));
    let meta = TransferredSoundMeta { id: id.to_owned(), name: name.to_owned(), bytes: data.len() as u64, sha256: sha, stream: None };
    if !meta.matches(&data) || !super::apply::wav(&data) {
        return Err("the file is not the sound its id names".to_owned());
    }
    let key = ArchiveKey::generate().map_err(e2ee_words)?;
    let sealed = out.join(format!("sound-{stream_id}.bin"));
    let file = protocol::private::create(&sealed).map_err(|err| err.to_string())?;
    let summary = wire::seal_stream(&key, &wire::bulk_aad(session_id, stream_id), data.as_slice(), std::io::BufWriter::new(file)).map_err(e2ee_words)?;
    let meta = TransferredSoundMeta { stream: Some(stream_ref(stream_id, key.as_bytes(), summary.bytes, &summary.sha256, summary.chunks)), ..meta };
    Ok((meta, BulkFile { stream_id, path: sealed, bytes: summary.bytes }))
}

/// The selection a person would make by default on this device: everything, every server.
pub(crate) fn everything(host: &dyn Host) -> DeviceTransferSelection {
    DeviceTransferSelection {
        tiny: host.tiny_accounts().into_iter().map(|account| account.origin).collect(),
        networks: host.network_accounts().into_iter().map(|account| account.account).collect(),
        ..DeviceTransferSelection::default()
    }
}

/// Words for an account that needs the person, for the new device's checklist.
pub(crate) fn follow_up_words(follow_up: DeviceTransferFollowUp, network: Network, name: &str) -> String {
    match follow_up {
        DeviceTransferFollowUp::SignIn => format!("Sign in to {name} on this device."),
        DeviceTransferFollowUp::TelegramPassword => "Telegram wants your two-step password on this device.".to_owned(),
        DeviceTransferFollowUp::LinkFromPhone if network == Network::Signal => "Link this device from your primary Signal phone.".to_owned(),
        DeviceTransferFollowUp::LinkFromPhone => "Pair this device with your Android phone.".to_owned(),
        DeviceTransferFollowUp::E2eeLink => format!("Finish the encryption link for {name} after signing in."),
    }
}
