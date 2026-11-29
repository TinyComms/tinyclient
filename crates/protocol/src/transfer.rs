//! Moving or adding a whole client to another device, as the shell sees it
//! (`docs/superpowers/specs/2026-11-29-device-transfer-design.md`). chatd runs the transfer
//! (`chatd::transfer`, with `e2ee::transfer` underneath) and owns every key, socket and secret;
//! the shell shows the code, asks for the digits and the choices, and applies the portable shell
//! preferences it is handed back. Nothing here carries a key; the transfer code and the pairing
//! PIN are shown on screen and kept out of `Debug`.
//!
//! The requests, in the order a transfer makes them:
//!
//! * Old device offers: `TransferOffer` → `Transfer` (a code to show). New device asks:
//!   `TransferRequest` → `Transfer` (a code to show).
//! * The other device joins: `TransferJoin` with a scanned or pasted code, or a LAN peer from
//!   `TransferLanPeers` and its PIN.
//! * The old device: `TransferApprove` with the six digits the new device shows, the mode and the
//!   selection; chatd asks the platform's device approval, then sends.
//! * The new device: `TransferApply` once the state is `Staged`; answers `TransferApplied`.
//! * Either: `TransferStatus`, `TransferCancel`. Offline: `TransferExportFile` /
//!   `TransferImportFile`.
//!
//! Every state change also arrives as `Change::Transfer`.

use crate::{is_false, is_zero, is_zero64, AccountKey, Key, Network};
use serde::{Deserialize, Serialize};

/// Add a device (both stay signed in) or move to it (the old one signs out after the new one
/// confirmed its import).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransferMode {
    #[default]
    Add,
    Move,
}

impl DeviceTransferMode {
    pub fn is_add(&self) -> bool {
        *self == DeviceTransferMode::Add
    }
}

/// Which side of a transfer this device is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransferRole {
    /// The device being set up.
    New,
    /// The device that has the accounts.
    Old,
}

/// How the two devices reach each other. The old device's approval sheet shows it as a badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransferTransport {
    /// Directly, on the local network.
    Lan,
    /// Through one of the person's own Tiny servers' blind relay.
    Relay,
    /// An encrypted transfer file (`TNYT1`).
    File,
}

/// What the new device does with incoming settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransferSettingsPolicy {
    /// Take them all (what a fresh install does).
    #[default]
    Apply,
    /// Take only those this device still has at their default.
    Merge,
    /// Take none.
    Skip,
}

impl DeviceTransferSettingsPolicy {
    pub fn is_apply(&self) -> bool {
        *self == DeviceTransferSettingsPolicy::Apply
    }
}

/// How much end-to-end encrypted Tiny history travels. As text: `none`, `all`, `days:<n>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DeviceTransferHistoryScope {
    None,
    /// Messages of the last this many days.
    Days(u32),
    #[default]
    All,
}

impl DeviceTransferHistoryScope {
    pub fn is_all(&self) -> bool {
        *self == DeviceTransferHistoryScope::All
    }

    pub fn parse(text: &str) -> Option<DeviceTransferHistoryScope> {
        match text {
            "none" => Some(DeviceTransferHistoryScope::None),
            "all" => Some(DeviceTransferHistoryScope::All),
            _ => text
                .strip_prefix("days:")
                .filter(|days| !days.is_empty() && days.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|days| days.parse::<u32>().ok())
                .filter(|days| *days > 0)
                .map(DeviceTransferHistoryScope::Days),
        }
    }
}

impl std::fmt::Display for DeviceTransferHistoryScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceTransferHistoryScope::None => f.write_str("none"),
            DeviceTransferHistoryScope::Days(days) => write!(f, "days:{days}"),
            DeviceTransferHistoryScope::All => f.write_str("all"),
        }
    }
}

impl Serialize for DeviceTransferHistoryScope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for DeviceTransferHistoryScope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        DeviceTransferHistoryScope::parse(&text).ok_or_else(|| serde::de::Error::custom("history scope"))
    }
}

/// Where a transfer stands. An older shell that meets a phase it does not know reads `Failed`
/// rather than refusing the whole state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransferPhase {
    /// Nothing in progress.
    #[default]
    Idle,
    /// Showing a code (and listening) until the other device joins or it runs out.
    Waiting,
    /// Reaching the other device and agreeing keys.
    Connecting,
    /// Keys agreed. The new device shows the six digits; the old one asks for them, the mode and
    /// the selection.
    Confirm,
    /// The old device is asking the platform's device approval (Windows Hello, Touch ID, ...).
    Approving,
    /// Moving the payload and its files.
    Transferring,
    /// The new device holds everything, checked, in its staging directory: `TransferApply`.
    Staged,
    /// The new device is writing it in.
    Applying,
    /// Finished. `outcomes` says what happened per account.
    Done,
    /// The other device or the person cancelled.
    Cancelled,
    /// Stopped; `error` says why.
    #[serde(other)]
    Failed,
}

impl DeviceTransferPhase {
    /// Nothing more will happen to this transfer.
    pub fn is_over(self) -> bool {
        matches!(self, DeviceTransferPhase::Idle | DeviceTransferPhase::Done | DeviceTransferPhase::Cancelled | DeviceTransferPhase::Failed)
    }
}

/// The other device, as it says it is (unverified until the digits match).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTransferPeer {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub os: String,
    /// The other device is a phone or tablet: desktop-only settings and shell choices stay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mobile: bool,
}

/// One Tiny server the old device can hand over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTransferTinyItem {
    pub origin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_name: String,
    /// The account this device has there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountKey>,
    /// The server mints a fresh session for the new device; without it, Add mode gives a sign-in
    /// button.
    #[serde(default, skip_serializing_if = "is_false")]
    pub device_handoff: bool,
    /// The account has end-to-end encrypted text, so a new device is cross-signed and history
    /// can travel.
    #[serde(default, skip_serializing_if = "is_false")]
    pub e2ee: bool,
    /// The new device already has this server; it is skipped unless history is merged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub already_on_new: bool,
}

/// One third-party account, and whether its session can travel in the chosen mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTransferNetworkItem {
    pub account: AccountKey,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Can travel in Add mode (Discord; Slack and Teams by opt-in).
    #[serde(default, skip_serializing_if = "is_false")]
    pub add: bool,
    /// Can travel in Move mode (Discord, Slack, Teams, Google Messages, Telegram).
    #[serde(default, rename = "move", skip_serializing_if = "is_false")]
    pub move_: bool,
    /// What the person should know before choosing it, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caveat: Option<String>,
}

/// What the old device chose to send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTransferSelection {
    /// Portable settings (and desktop-only ones between desktops).
    #[serde(default = "crate::yes", skip_serializing_if = "crate::is_true")]
    pub settings: bool,
    #[serde(default = "crate::yes", skip_serializing_if = "crate::is_true")]
    pub custom_sounds: bool,
    #[serde(default = "crate::yes", skip_serializing_if = "crate::is_true")]
    pub shell_prefs: bool,
    /// Tiny servers, by origin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiny: Vec<String>,
    #[serde(default, skip_serializing_if = "DeviceTransferHistoryScope::is_all")]
    pub history: DeviceTransferHistoryScope,
    /// Third-party accounts whose sessions travel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<AccountKey>,
    /// Starred conversations and collapsed groups.
    #[serde(default = "crate::yes", skip_serializing_if = "crate::is_true")]
    pub curation: bool,
}

impl Default for DeviceTransferSelection {
    fn default() -> Self {
        DeviceTransferSelection {
            settings: true,
            custom_sounds: true,
            shell_prefs: true,
            tiny: Vec::new(),
            history: DeviceTransferHistoryScope::All,
            networks: Vec::new(),
            curation: true,
        }
    }
}

/// What the post-transfer checklist offers for an account that needs the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransferFollowUp {
    /// Sign in again (an older or strict Tiny server, an expired Slack or Teams session).
    SignIn,
    /// Telegram wants the account's two-step password on this device.
    TelegramPassword,
    /// Link from the primary phone (Signal) or pair with it (Google Messages).
    LinkFromPhone,
    /// Finish the end-to-end encryption link for a Tiny server after signing in.
    E2eeLink,
}

/// What one account came to on the new device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTransferOutcome {
    pub network: Network,
    /// The account id; a Tiny server's origin before there is an account.
    pub account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<DeviceTransferFollowUp>,
    /// Words for the checklist.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// A device found on the local network with its transfer sheet open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanPeer {
    /// Opaque, for `TransferJoin::lan_peer_id`.
    pub id: String,
    pub role: DeviceTransferRole,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub os: String,
}

/// The shell's own preferences that travel (`gui::app::prefs`). The window's geometry, the open
/// conversation, the screen lock and the panes' widths never do. Absent means "not sent".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableShellPrefs {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<Key>,
    /// The autoplay word the shell stores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoplay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiny_members: Option<bool>,
    /// Domains whose links open without asking.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_links: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details_channels: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details_directs: Option<bool>,
    /// The shell's choices (Settings › Appearance and General), as `name → value` lines the shell
    /// writes and reads itself.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub choices: std::collections::BTreeMap<String, String>,
    /// Text size step. Desktop to desktop only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_step: Option<i32>,
}

impl PortableShellPrefs {
    pub fn is_empty(&self) -> bool {
        *self == PortableShellPrefs::default()
    }

    /// What may go to a device of this kind: a phone takes no desktop-only preference.
    pub fn for_target(mut self, to_desktop: bool) -> PortableShellPrefs {
        if !to_desktop {
            self.text_step = None;
        }
        self
    }
}

/// A transfer in progress on this device, whole.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTransferState {
    #[serde(default)]
    pub phase: DeviceTransferPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<DeviceTransferRole>,
    #[serde(default, skip_serializing_if = "DeviceTransferMode::is_add")]
    pub mode: DeviceTransferMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<DeviceTransferTransport>,
    /// The `tiny-transfer-1.` code to show as a QR and as text, while `Waiting`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    /// Unix seconds when the code runs out.
    #[serde(default, skip_serializing_if = "crate::is_zero_i64")]
    pub expires_at: i64,
    /// The six digits the new device shows at `Confirm`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub digits: String,
    /// The LAN pairing PIN this device shows.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin: String,
    /// Wrong six-digit entries the old device still allows.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts_left: u32,
    /// This device is visible to nearby devices.
    #[serde(default, skip_serializing_if = "is_false")]
    pub lan_discovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<DeviceTransferPeer>,
    /// On the old device at `Confirm`: what can be sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiny: Vec<DeviceTransferTinyItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<DeviceTransferNetworkItem>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub settings: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub custom_sounds: u32,
    /// On the new device at `Staged`: settings here that differ from what arrives, so the shell
    /// asks before overwriting them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub conflicts: u32,
    /// Bytes moved so far, of `total`.
    #[serde(default, skip_serializing_if = "is_zero64")]
    pub done: u64,
    #[serde(default, skip_serializing_if = "is_zero64")]
    pub total: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<DeviceTransferOutcome>,
    /// Move mode, old device: the connection dropped before the new device confirmed, so nothing
    /// was signed out. The shell asks the person to check the new device first.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unconfirmed_move: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

impl std::fmt::Debug for DeviceTransferState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceTransferState")
            .field("phase", &self.phase)
            .field("role", &self.role)
            .field("mode", &self.mode)
            .field("transport", &self.transport)
            .field("code", &(!self.code.is_empty()).then_some("[redacted]"))
            .field("digits", &(!self.digits.is_empty()).then_some("[redacted]"))
            .field("pin", &(!self.pin.is_empty()).then_some("[redacted]"))
            .field("peer", &self.peer)
            .field("tiny", &self.tiny.len())
            .field("networks", &self.networks.len())
            .field("done", &self.done)
            .field("total", &self.total)
            .field("outcomes", &self.outcomes)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Change, Request, Response};

    fn account() -> AccountKey {
        AccountKey { network: Network::Discord, account: "1".into() }
    }

    #[test]
    fn requests_round_trip() {
        let requests = [
            Request::TransferOffer { shell_prefs: PortableShellPrefs { tiny_members: Some(false), text_step: Some(2), ..Default::default() } },
            Request::TransferRequest,
            Request::TransferLanPeers,
            Request::TransferJoin { code: Some("tiny-transfer-1.AAAA".into()), lan_peer_id: None, pin: None, shell_prefs: None },
            Request::TransferJoin { code: None, lan_peer_id: Some("p1".into()), pin: Some("123456".into()), shell_prefs: Some(PortableShellPrefs::default()) },
            Request::TransferApprove {
                digits: "012345".into(),
                mode: DeviceTransferMode::Move,
                selection: DeviceTransferSelection {
                    tiny: vec!["https://tiny.example".into()],
                    history: DeviceTransferHistoryScope::Days(30),
                    networks: vec![account()],
                    custom_sounds: false,
                    ..Default::default()
                },
            },
            Request::TransferApply { settings_policy: DeviceTransferSettingsPolicy::Merge },
            Request::TransferStatus,
            Request::TransferCancel,
            Request::TransferExportFile {
                path: "C:/x.tnyt".into(),
                passphrase: "correct horse battery".into(),
                mode: DeviceTransferMode::Add,
                selection: DeviceTransferSelection::default(),
                shell_prefs: PortableShellPrefs::default(),
            },
            Request::TransferImportFile { path: "/x.tnyt".into(), passphrase: "p".into(), settings_policy: DeviceTransferSettingsPolicy::Apply },
        ];
        for request in requests {
            let text = serde_json::to_string(&request).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request, "{text}");
        }
        // The smallest forms, as an older or terser peer writes them.
        let join: Request = serde_json::from_str(r#"{"op":"transfer_join"}"#).unwrap();
        assert_eq!(join, Request::TransferJoin { code: None, lan_peer_id: None, pin: None, shell_prefs: None });
        let offer: Request = serde_json::from_str(r#"{"op":"transfer_offer"}"#).unwrap();
        assert_eq!(offer, Request::TransferOffer { shell_prefs: PortableShellPrefs::default() });
        let apply: Request = serde_json::from_str(r#"{"op":"transfer_apply"}"#).unwrap();
        assert_eq!(apply, Request::TransferApply { settings_policy: DeviceTransferSettingsPolicy::Apply });
        let approve: Request = serde_json::from_str(r#"{"op":"transfer_approve","digits":"1","mode":"add"}"#).unwrap();
        assert_eq!(
            approve,
            Request::TransferApprove { digits: "1".into(), mode: DeviceTransferMode::Add, selection: DeviceTransferSelection::default() }
        );
    }

    #[test]
    fn answers_and_changes_round_trip_and_hide_the_code() {
        let state = DeviceTransferState {
            phase: DeviceTransferPhase::Waiting,
            role: Some(DeviceTransferRole::Old),
            transport: Some(DeviceTransferTransport::Lan),
            code: "tiny-transfer-1.SECRETCODE".into(),
            pin: "424242".into(),
            expires_at: 1_800_000_000,
            peer: Some(DeviceTransferPeer { label: "Pixel".into(), os: "Android".into(), mobile: true }),
            tiny: vec![DeviceTransferTinyItem { origin: "https://tiny.example".into(), e2ee: true, ..Default::default() }],
            networks: vec![DeviceTransferNetworkItem { account: account(), label: "me".into(), add: true, move_: true, caveat: None }],
            outcomes: vec![DeviceTransferOutcome {
                network: Network::Signal,
                account: "+1".into(),
                label: String::new(),
                ok: false,
                follow_up: Some(DeviceTransferFollowUp::LinkFromPhone),
                detail: "Link from your primary Signal phone".into(),
            }],
            ..Default::default()
        };
        let debug = format!("{state:?}");
        assert!(!debug.contains("SECRETCODE") && !debug.contains("424242"), "{debug}");
        for response in [
            Response::Transfer(state.clone()),
            Response::TransferApplied { shell_prefs: Some(PortableShellPrefs { pins: vec![], autoplay: Some("never".into()), ..Default::default() }), outcomes: vec![] },
            Response::TransferApplied { shell_prefs: None, outcomes: state.outcomes.clone() },
            Response::TransferLanPeers { peers: vec![LanPeer { id: "p".into(), role: DeviceTransferRole::New, label: "Laptop".into(), os: "Windows".into() }] },
        ] {
            let text = serde_json::to_string(&response).unwrap();
            assert_eq!(serde_json::from_str::<Response>(&text).unwrap(), response, "{text}");
        }
        let change = Change::Transfer(state);
        let text = serde_json::to_string(&change).unwrap();
        assert!(text.contains(r#""what":"transfer""#), "{text}");
        assert_eq!(serde_json::from_str::<Change>(&text).unwrap(), change);
        assert!(change.is_ephemeral());
        assert!(change.same_scope(&Change::Transfer(DeviceTransferState::default())));
        // An idle state is nearly nothing on the wire, and a phase from a newer chatd reads as failed.
        let idle = serde_json::to_string(&Response::Transfer(DeviceTransferState::default())).unwrap();
        assert_eq!(idle, r#"{"op":"transfer","phase":"idle"}"#);
        let newer: Response = serde_json::from_str(r#"{"op":"transfer","phase":"verifying_quantum"}"#).unwrap();
        assert_eq!(newer, Response::Transfer(DeviceTransferState { phase: DeviceTransferPhase::Failed, ..Default::default() }));
    }

    #[test]
    fn history_scopes_read_back() {
        for scope in [DeviceTransferHistoryScope::None, DeviceTransferHistoryScope::All, DeviceTransferHistoryScope::Days(7)] {
            assert_eq!(DeviceTransferHistoryScope::parse(&scope.to_string()), Some(scope));
        }
        for bad in ["days:", "days:0", "days:+1", "ALL", "some"] {
            assert_eq!(DeviceTransferHistoryScope::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_phone_takes_no_desktop_only_shell_preference() {
        let prefs = PortableShellPrefs { text_step: Some(3), tiny_members: Some(true), ..Default::default() };
        assert_eq!(prefs.clone().for_target(true).text_step, Some(3));
        let phone = prefs.for_target(false);
        assert_eq!(phone.text_step, None);
        assert_eq!(phone.tiny_members, Some(true));
        assert!(PortableShellPrefs::default().is_empty());
    }
}
