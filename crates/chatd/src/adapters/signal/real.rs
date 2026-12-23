//! The wire to Signal itself: presage, on one current-thread tokio runtime and its `LocalSet`, on a
//! thread of the wire's own. The adapter's threads ask it things over a channel and wait for the
//! answer; what Signal says unasked becomes `Event`s.
//!
//! Built only with the `signal` feature. Untested against a live account: no test can reach
//! Signal without a real phone to link from (see `tests/signal.rs` for what is proven).

use super::style::{self, Mark, Range};
use super::vault::{self, Vault};
use super::wire::{
    decode_sdp_opaque, encode_sdp_opaque, format_group_invite_link,
    gift_badge_label, long_text_parts, parse_group_invite_link, payment_label, too_long, view_once_label, Body, CallKind,
    CallLink, CallLinkJoin, CallLogKind, CallOutcome, CallSignal, ChatFolder, Contact, CONTINUES, Event, Fault,
    GifEntry, GroupAccess, GroupCallCredentials, GroupCallInfo, GroupCallSignal, GroupEdit, GroupInfo, GroupMember,
    GroupMembers, HangupKind, HistoryTransfer, IdentityState, InviteLinkMode, LinkPreview, Linked, Linker,
    MessageRequestAction, OwnCard, Peer, PersonProfile, Pointer, Quote, QuotedAttachment, SafetyNumber, Sticker,
    StickerEntry, StickerPackInfo, StorageAccount, StorageContact, StorageGroup, StorageSnapshot, StorageStickerPack,
    StoryContext,
    StoryDistributionList, StoryMessageData, StoryText, Text, Timer, TransferOutcome, TransferProgress, TurnServer, Wire,
    LONG_TEXT, TEXT_LIMIT,
};
use super::{group_delta, GroupRevisions, GroupSnap, GroupStep, MemberSnap, Saved};
use futures::StreamExt;
use presage::libsignal_service::content::ContentBody;
use presage::libsignal_service::groups_v2::{AccessControl, AccessRequired, Member, Role};
use presage::libsignal_service::libsignal_account_keys::AccountEntropyPool;
use presage::libsignal_service::master_key::StorageServiceKey;
use presage::libsignal_service::prelude::{Content, GroupMasterKey, GroupSecretParams, MasterKey, ProfileKey, PushService, ServiceCredentials, ServiceError, Uuid};
use presage::libsignal_service::profile_name::ProfileName;
use presage::libsignal_service::protocol::{Aci, ServiceId};
use presage::libsignal_service::sender::{AttachmentSpec, AttachmentUploadError, MessageSenderError};
use presage::libsignal_service::StorageService;
use presage::libsignal_service::utils::TryIntoE164;
use presage::libsignal_service::websocket::Identified;
use presage::libsignal_service::configuration::SignalServers;
use presage::manager::{Registered, RegistrationData};
use presage::model::groups::Group;
use presage::model::messages::Received;
use presage::proto::{
    account_record, addressable_message,
    body_range::{AssociatedValue, Style as RangeStyle},
    call_message, chat_folder_record, contact_record, conversation_identifier, data_message, receipt_message, recipient,
    storage_record, sync_message, typing_message, verified, AddressableMessage, BodyRange, CallMessage,
    ConversationIdentifier, DataMessage, EditMessage, GroupContextV2, ReadOperation, ReceiptMessage, StorageItem,
    StorageItems, SyncMessage, TypingMessage, Verified,
};
use presage::store::{ContentsStore, StateStore};
use presage::Manager;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc as async_mpsc;

/// How long the adapter waits for one answer from the wire's thread.
const ANSWER: Duration = Duration::from_secs(45);
/// How long an attachment upload + send may take before the caller gives up.
const SEND_UPLOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// How long connecting may take before the attempt counts as dropped.
const CONNECT: Duration = Duration::from_secs(60);

type Signal = Manager<Vault, Registered>;

/// Reply handle for `Ask::Send` that tracks caller timeout/cancellation so `signal-wire` never
/// ghost-sends a message after the UI has already shown it failed or cancelled.
struct SendReply {
    tx: Sender<Result<u64, Fault>>,
    closed: Arc<AtomicBool>,
}

impl SendReply {
    fn channel() -> (SendReply, Receiver<Result<u64, Fault>>, Arc<AtomicBool>) {
        let (tx, rx) = channel();
        let closed = Arc::new(AtomicBool::new(false));
        (SendReply { tx, closed: closed.clone() }, rx, closed)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn send(self, value: Result<u64, Fault>) {
        let _ = self.tx.send(value);
    }
}

/// An upload-completed message ready for serial Signal ratchet delivery on `signal-wire`.
struct ReadySend {
    to: Peer,
    content: ContentBody,
    at: u64,
    answer: SendReply,
}

/// What the adapter's threads ask of the wire's thread.
enum Ask {
    Send { to: Peer, body: Body, answer: SendReply },
    Typing { to: Peer, started: bool },
    Read { read: Vec<(String, u64)>, receipts: bool, answer: Sender<Result<(), Fault>> },
    Viewed { viewed: Vec<(String, u64)>, receipts: bool, answer: Sender<Result<(), Fault>> },
    Unlink { answer: Sender<Result<(), Fault>> },
    Picture { of: Peer, answer: Sender<Result<Option<Vec<u8>>, Fault>> },
    Card { answer: Sender<Result<OwnCard, Fault>> },
    SetCard { name: Option<String>, about: Option<String>, emoji: Option<String>, answer: Sender<Result<(), Fault>> },
    Lookup { username: String, answer: Sender<Result<Option<String>, Fault>> },
    SetMute { _to: Peer, _until_ms: u64, answer: Sender<Result<(), Fault>> },
    SetArchived { _to: Peer, _archived: bool, answer: Sender<Result<(), Fault>> },
    SetPinned { _to: Peer, _pinned: bool, answer: Sender<Result<(), Fault>> },
    SetMarkedUnread { _to: Peer, _unread: bool, answer: Sender<Result<(), Fault>> },
    SetBlocked { peer: Peer, blocked: bool, answer: Sender<Result<(), Fault>> },
    RespondMessageRequest { peer: Peer, action: MessageRequestAction, answer: Sender<Result<(), Fault>> },
    CreateGroup { title: String, members: Vec<String>, answer: Sender<Result<GroupInfo, Fault>> },
    LeaveGroup { group_id: String, answer: Sender<Result<(), Fault>> },
    GroupMembers { group_id: String, answer: Sender<Result<GroupMembers, Fault>> },
    GroupAddMembers { group_id: String, people: Vec<String>, answer: Sender<Result<(), Fault>> },
    GroupRemoveMember { group_id: String, person: String, answer: Sender<Result<(), Fault>> },
    GroupSetAdmin { group_id: String, person: String, admin: bool, answer: Sender<Result<(), Fault>> },
    GroupUpdate { group_id: String, edit: GroupEdit, answer: Sender<Result<(), Fault>> },
    GroupSetAvatar { group_id: String, bytes: Vec<u8>, answer: Sender<Result<(), Fault>> },
    GroupSetTimer { group_id: String, seconds: u32, answer: Sender<Result<(), Fault>> },
    GroupInviteLink { group_id: String, mode: InviteLinkMode, answer: Sender<Result<String, Fault>> },
    GroupJoinByLink { url: String, answer: Sender<Result<GroupInfo, Fault>> },
    GroupReviewRequest { group_id: String, person: String, approve: bool, answer: Sender<Result<(), Fault>> },
    GroupPendingInvite { group_id: String, accept: bool, answer: Sender<Result<(), Fault>> },
    CreateCallLink { name: String, approve_all: bool, answer: Sender<Result<CallLink, Fault>> },
    UpdateCallLink { root_key: [u8; 32], name: Option<String>, approve_all: Option<bool>, answer: Sender<Result<CallLink, Fault>> },
    DeleteCallLink { root_key: [u8; 32], answer: Sender<Result<(), Fault>> },
    JoinCallLink { url: String, answer: Sender<Result<CallLinkJoin, Fault>> },
    SafetyNumber { aci: String, answer: Sender<Result<Option<SafetyNumber>, Fault>> },
    SetVerified { aci: String, state: IdentityState, answer: Sender<Result<(), Fault>> },
    PersonProfile { aci: String, answer: Sender<Result<PersonProfile, Fault>> },
    DownloadAttachment { pointer: Pointer, dest: std::path::PathBuf, answer: Sender<Result<u64, Fault>> },
    PreviewStickerPack { pack_id: String, pack_key: String, answer: Sender<Result<StickerPackInfo, Fault>> },
    InstallStickerPack { pack_id: String, pack_key: String, answer: Sender<Result<StickerPackInfo, Fault>> },
    RemoveStickerPack { pack_id: String, pack_key: String, answer: Sender<Result<(), Fault>> },
    DownloadSticker {
        pack_id: String,
        pack_key: String,
        sticker_id: u32,
        dest: std::path::PathBuf,
        answer: Sender<Result<u64, Fault>>,
    },
    TurnServers { answer: Sender<Result<Vec<TurnServer>, Fault>> },
}

pub struct Real {
    me: (String, String),
    send_asks: async_mpsc::UnboundedSender<Ask>,
    asks: async_mpsc::UnboundedSender<Ask>,
    heard: Mutex<Option<Receiver<Event>>>,
    closed: Arc<AtomicBool>,
    stop: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    text.len().is_multiple_of(2).then_some(())?;
    (0..text.len()).step_by(2).map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok()).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The conversation a delete-for-me names. A group is its public id, not its master key.
fn conversation_of(to: &Peer) -> Result<ConversationIdentifier, Fault> {
    let identifier = match to {
        Peer::Direct(aci) => conversation_identifier::Identifier::ThreadServiceId(aci.clone()),
        Peer::Group(id) => {
            let bytes = unhex(id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
            conversation_identifier::Identifier::ThreadGroupId(bytes)
        }
    };
    Ok(ConversationIdentifier { identifier: Some(identifier) })
}

fn addressable(author: &str, sent: u64) -> AddressableMessage {
    AddressableMessage {
        author: Some(addressable_message::Author::AuthorServiceId(author.to_owned())),
        sent_timestamp: Some(sent),
        ..Default::default()
    }
}

fn peer_of(conversation: Option<ConversationIdentifier>) -> Option<Peer> {
    match conversation.and_then(|id| id.identifier) {
        Some(conversation_identifier::Identifier::ThreadServiceId(aci)) if super::wire::is_aci(&aci) => Some(Peer::Direct(aci)),
        Some(conversation_identifier::Identifier::ThreadGroupId(id)) => Some(Peer::Group(hex(&id))),
        Some(conversation_identifier::Identifier::ThreadServiceIdBinary(bytes)) => aci_bytes(&bytes).map(Peer::Direct),
        _ => None,
    }
}

fn addressed(message: &AddressableMessage) -> Option<(String, u64)> {
    let sent = message.sent_timestamp?;
    let author = match message.author.as_ref()? {
        addressable_message::Author::AuthorServiceId(aci) if super::wire::is_aci(aci) => aci.clone(),
        addressable_message::Author::AuthorServiceIdBinary(bytes) => aci_bytes(bytes)?,
        _ => return None,
    };
    Some((author, sent))
}

/// A 16-byte ACI, as the delete-for-me sync writes one when it does not use the string form.
/// An account id as this adapter names it. Current Signal apps send ids only as 16 bytes, so
/// every id on a message is read through the library's bytes-first parsers and lands here.
fn aci_text(aci: Option<Aci>) -> String {
    aci.map(|aci| ServiceId::from(aci).raw_uuid().to_string()).unwrap_or_default()
}

/// The 16-byte form of an account id, sent beside the text form.
fn aci_raw(aci: &str) -> Option<Vec<u8>> {
    Uuid::parse_str(aci).ok().map(|id| id.as_bytes().to_vec())
}

/// Who a message sent from another of our devices went to. None when it went to a group.
fn sent_to(sent: &sync_message::Sent) -> Option<String> {
    sent.parse_destination_service_id().map(|id| id.raw_uuid().to_string())
}

fn aci_bytes(bytes: &[u8]) -> Option<String> {
    let raw: [u8; 16] = bytes.try_into().ok()?;
    let aci = Uuid::from_bytes(raw).to_string();
    super::wire::is_aci(&aci).then_some(aci)
}

/// A group's public id: what the contract and typing messages name it by. Its master key opens
/// the group and stays in the vault.
fn group_id(master_key: &[u8; 32]) -> String {
    hex(&GroupSecretParams::derive_from_master_key(GroupMasterKey::new(*master_key)).get_group_identifier())
}

fn proto_access(access: GroupAccess) -> AccessRequired {
    match access {
        GroupAccess::Any => AccessRequired::Any,
        GroupAccess::Member => AccessRequired::Member,
        GroupAccess::Administrator => AccessRequired::Administrator,
        GroupAccess::Unsatisfiable => AccessRequired::Unsatisfiable,
    }
}

fn access_of(req: AccessRequired) -> GroupAccess {
    match req {
        AccessRequired::Any => GroupAccess::Any,
        AccessRequired::Member => GroupAccess::Member,
        AccessRequired::Administrator => GroupAccess::Administrator,
        AccessRequired::Unsatisfiable | AccessRequired::Unknown => GroupAccess::Unsatisfiable,
    }
}

/// The stored group, as a change compares it. Presage fetched this; the change on the message is not read.
fn snap_of(group: &Group) -> GroupSnap {
    let mut members: Vec<MemberSnap> = group
        .members
        .iter()
        .map(|member| MemberSnap { id: member.aci.service_id_string(), admin: member.role == Role::Administrator })
        .collect();
    members.sort_by(|left, right| left.id.cmp(&right.id));
    let mut pending: Vec<String> = group.pending_members.iter().map(|member| member.uuid.to_string()).collect();
    pending.sort();
    let mut requesting: Vec<String> = group.requesting_members.iter().map(|member| member.aci.service_id_string()).collect();
    requesting.sort();
    let link = group.access_control.as_ref().is_some_and(|access| access.add_from_invite_link == AccessRequired::Any);
    GroupSnap {
        title: group.title.clone(),
        description: group.description.clone().unwrap_or_default(),
        timer_secs: group.disappearing_messages_timer.as_ref().map(|timer| timer.duration).unwrap_or(0),
        avatar: group.avatar.clone(),
        members,
        pending,
        requesting,
        link,
    }
}

/// One stored group as the contract tells it whole. `announcements_only` is what the vault read
/// for the group's revision: presage's reading of the group does not say. `waiting` is an account
/// invited, or asking to be let in: out of the group, but not for good.
fn info_of(key: &[u8; 32], group: &Group, snap: &GroupSnap, me: &str, announcements_only: bool) -> GroupInfo {
    let member = snap.members.iter().any(|member| member.id == me);
    let waiting = group.pending_members.iter().any(|member| member.uuid.to_string() == me)
        || group.requesting_members.iter().any(|member| member.aci.service_id_string() == me);
    let member_ids = group.members.iter().map(|member| ServiceId::from(member.aci).raw_uuid().to_string()).collect();
    let admins = group
        .members
        .iter()
        .filter(|member| member.role == Role::Administrator)
        .map(|member| ServiceId::from(member.aci).raw_uuid().to_string())
        .collect();
    let member_access = group.access_control.as_ref().map_or(GroupAccess::Member, |ac| access_of(ac.members));
    let attributes_access = group.access_control.as_ref().map_or(GroupAccess::Member, |ac| access_of(ac.attributes));
    let invite_link_access = group.access_control.as_ref().map_or(GroupAccess::Unsatisfiable, |ac| access_of(ac.add_from_invite_link));
    let invite_link = if !group.invite_link_password.is_empty() && invite_link_access != GroupAccess::Unsatisfiable {
        format_group_invite_link(key, &group.invite_link_password)
    } else {
        String::new()
    };
    GroupInfo {
        id: group_id(key),
        title: group.title.clone(),
        description: group.description.clone().unwrap_or_default(),
        members: group.members.len() as u32,
        member,
        waiting,
        member_ids,
        admins,
        member_access,
        attributes_access,
        invite_link_access,
        announcements_only,
        invite_link,
        timer_secs: snap.timer_secs,
    }
}

/// What reading a group from the Groups service answered.
enum GroupRead {
    /// The group as it stands. `fetch_group` keeps it whole, so the vault says who may send.
    Group(Group),
    /// 403: this account is neither a member nor invited.
    NotMember,
    /// The read failed.
    Failed(Fault),
}

/// What one message does about who may send in its group.
#[derive(Debug, PartialEq, Eq)]
enum SendRuleStep {
    /// Nothing more: the stored group says who may send, or Signal was asked once and that is that.
    Settled,
    /// Read the group now, then decide again with what the read answered.
    Read,
    /// Tell the group whole, with who may send as it was just read.
    Tell,
    /// The read failed. It is said in the log, and the group stays as it was last told.
    Failed(Fault),
}

/// What one message does about who may send in its group. `asked` says whether Signal was already
/// asked for the group on this connection, `stored` is what the vault says when anything does
/// (`true`: only the admins), and `read` is what the Groups service answered, or `None` while
/// nothing was read on this pass.
///
/// Once a group is asked on a connection, this decision asks no more, whatever the read answered:
/// one that Signal fails or refuses costs no websocket, authorization and GET on every message. A
/// new revision is read apart from this, once, by `note_group_change`. A group that was read is
/// told whole again, since the telling before the read could not say who may send.
fn send_rule_step(asked: bool, stored: Option<bool>, read: Option<GroupRead>) -> SendRuleStep {
    match read {
        Some(GroupRead::Group(_)) => SendRuleStep::Tell,
        Some(GroupRead::Failed(fault)) => SendRuleStep::Failed(fault),
        None if !asked && stored.is_none() => SendRuleStep::Read,
        _ => SendRuleStep::Settled,
    }
}

/// Says in the log that a group could not be read for who may send in it. The group then stays as
/// it was last told, without the rule, so this line is what explains a composer left open in a
/// group where only the admins send.
fn send_rule_unread(id: &str, fault: &Fault) {
    tracing::warn!("chatd: Signal: who may send in group {id}: {}", super::super::net::redact(&fault.to_string()));
}

/// Ids whose membership, role, invite or request changed. A rename does not name a person.
fn people_who_changed(before: &GroupSnap, after: &GroupSnap) -> Vec<String> {
    let was: HashMap<&str, bool> = before.members.iter().map(|member| (member.id.as_str(), member.admin)).collect();
    let now: HashMap<&str, bool> = after.members.iter().map(|member| (member.id.as_str(), member.admin)).collect();
    let mut ids: Vec<&str> = Vec::new();
    for id in now.keys() {
        if was.get(id) != now.get(id) {
            ids.push(*id);
        }
    }
    for id in was.keys() {
        if !now.contains_key(id) {
            ids.push(*id);
        }
    }
    let members_now: HashSet<&str> = now.keys().copied().collect();
    let pending: HashSet<&str> = before.pending.iter().map(String::as_str).collect();
    for id in &after.pending {
        if !pending.contains(id.as_str()) && !members_now.contains(id.as_str()) {
            ids.push(id);
        }
    }
    let asking: HashSet<&str> = before.requesting.iter().map(String::as_str).collect();
    for id in &after.requesting {
        if !asking.contains(id.as_str()) {
            ids.push(id);
        }
    }
    let mut owned: Vec<String> = ids.into_iter().map(str::to_owned).collect();
    owned.sort();
    owned.dedup();
    owned
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|err| err.to_string())
}

fn open_vault(saved: &Saved) -> Result<Vault, String> {
    let key = unhex(&saved.vault).filter(|key| key.len() == 32).ok_or("the Signal session has no key to its state")?;
    let path = vault::path_of(&saved.aci);
    if !path.exists() {
        return Err("this computer's Signal state is gone; sign in to Signal again".to_owned());
    }
    Vault::open(&path, &key)
}

/// What this device kept of an account, gone.
pub fn forget(saved: &Saved) {
    vault::remove(&vault::path_of(&saved.aci));
}

/// A refusal in words, and whether it means this device is no longer linked.
fn fault<E: std::error::Error>(err: presage::Error<E>) -> Fault {
    use presage::Error as P;
    let sender = match &err {
        P::MessageSenderError(sender) => Some(&**sender),
        _ => None,
    };
    match (&err, sender) {
        (P::ServiceError(ServiceError::Unauthorized), _) | (_, Some(MessageSenderError::ServiceError(ServiceError::Unauthorized))) => {
            Fault::Ended("This computer was removed from your Signal account.".to_owned())
        }
        (_, Some(MessageSenderError::ProofRequired { .. })) => Fault::Refused(
            "Signal wants to check this is a person. Send a message from Signal on your phone, then try again.".to_owned(),
        ),
        (_, Some(MessageSenderError::NotFound { .. })) => Fault::Refused("That person is no longer on Signal.".to_owned()),
        (_, Some(MessageSenderError::UntrustedIdentity { .. }))
        | (_, Some(MessageSenderError::ProtocolError(presage::libsignal_service::protocol::SignalProtocolError::UntrustedIdentity(_)))) => {
            Fault::Refused(
                "Your safety number with this contact has changed. Review and approve their safety number before sending.".to_owned(),
            )
        }
        (P::ServiceError(ServiceError::RateLimitExceeded { .. }), _) => Fault::Refused("Signal asked for a pause. Try again in a minute.".to_owned()),
        (P::UnknownGroup, _) => Fault::Refused("This group isn't one Signal still knows for you.".to_owned()),
        _ => Fault::Net(err.to_string()),
    }
}

/// What of a payment can be shown beside its label: the note its sender typed, when they did.
/// Nothing else of it is readable — the amount rides inside an encrypted receipt only a wallet
/// can open, and this is not one (#733).
fn payment_note(payment: &data_message::Payment) -> Option<&str> {
    match &payment.item {
        Some(data_message::payment::Item::Notification(notification)) => notification.note.as_deref(),
        _ => None,
    }
}

fn pointer_of(ptr: &presage::proto::AttachmentPointer) -> Pointer {
    let (cdn_id, cdn_key) = match &ptr.attachment_identifier {
        Some(presage::proto::attachment_pointer::AttachmentIdentifier::CdnId(id)) => (Some(*id), None),
        Some(presage::proto::attachment_pointer::AttachmentIdentifier::CdnKey(key)) => (None, Some(key.clone())),
        None => (None, None),
    };
    Pointer {
        cdn_number: ptr.cdn_number.unwrap_or(0),
        cdn_id,
        cdn_key,
        content_type: ptr.content_type.clone().unwrap_or_default(),
        key: ptr.key.clone().unwrap_or_default(),
        size: ptr.size.unwrap_or(0),
        digest: ptr.digest.clone().unwrap_or_default(),
        file_name: ptr.file_name.clone().unwrap_or_default(),
        flags: ptr.flags.unwrap_or(0),
        width: ptr.width.unwrap_or(0),
        height: ptr.height.unwrap_or(0),
        caption: ptr.caption.clone().unwrap_or_default(),
        blurhash: ptr.blur_hash.clone().filter(|h| !h.is_empty()),
        thumbnail: ptr.thumbnail.clone().unwrap_or_default(),
        upload_timestamp: ptr.upload_timestamp.unwrap_or(0),
        url: None,
    }
}

fn proto_pointer_of(pointer: &Pointer) -> Option<presage::proto::AttachmentPointer> {
    let attachment_identifier = if let Some(key) = pointer.cdn_key.as_ref().filter(|k| !k.is_empty()) {
        Some(presage::proto::attachment_pointer::AttachmentIdentifier::CdnKey(key.clone()))
    } else {
        pointer.cdn_id.map(presage::proto::attachment_pointer::AttachmentIdentifier::CdnId)
    }?;
    Some(presage::proto::AttachmentPointer {
        attachment_identifier: Some(attachment_identifier),
        content_type: (!pointer.content_type.is_empty()).then(|| pointer.content_type.clone()),
        key: (!pointer.key.is_empty()).then(|| pointer.key.clone()),
        size: (pointer.size > 0).then_some(pointer.size),
        digest: (!pointer.digest.is_empty()).then(|| pointer.digest.clone()),
        file_name: (!pointer.file_name.is_empty()).then(|| pointer.file_name.clone()),
        flags: (pointer.flags > 0).then_some(pointer.flags),
        width: (pointer.width > 0).then_some(pointer.width),
        height: (pointer.height > 0).then_some(pointer.height),
        caption: (!pointer.caption.is_empty()).then(|| pointer.caption.clone()),
        blur_hash: pointer.blurhash.clone(),
        thumbnail: (!pointer.thumbnail.is_empty()).then(|| pointer.thumbnail.clone()),
        upload_timestamp: (pointer.upload_timestamp > 0).then_some(pointer.upload_timestamp),
        cdn_number: Some(pointer.cdn_number),
        ..Default::default()
    })
}

/// What a message that is not drawn here says, in words. A view-once photo or video is named
/// before its attachment: it opens once, on the phone, so "Photo" would promise a file that is
/// not here to open and say nothing of why (#748). A long text is drawn: it is the message's own
/// words, not a file (#728). Downloadable attachments are drawn inline (#740); only a bare
/// pointer with no CDN identifier falls back to a label.
fn unsupported_label(message: &DataMessage) -> Option<String> {
    if message.is_view_once.unwrap_or(false) {
        let kind = message.attachments.first().and_then(|attachment| attachment.content_type.as_deref());
        return Some(view_once_label(kind).to_owned());
    }
    if long_text(message) {
        return None;
    }
    if let Some(attachment) = message.attachments.first() {
        if attachment.attachment_identifier.is_some() {
            return None;
        }
        if attachment.flags.unwrap_or(0) & 8 != 0 {
            return Some("GIF".to_owned());
        }
        let kind = attachment.content_type.as_deref().unwrap_or("");
        return Some(
            match kind.split('/').next() {
                Some("image") => "Photo",
                Some("video") => "Video",
                Some("audio") => "Audio",
                _ => "File",
            }
            .to_owned(),
        );
    }
    if let Some(sticker) = message.sticker.as_ref() {
        if sticker.data.as_ref().is_some_and(|p| p.attachment_identifier.is_some()) {
            return None;
        }
        return Some("Sticker".to_owned());
    }
    if let Some(payment) = message.payment.as_ref() {
        return Some(payment_label(payment_note(payment)));
    }
    if message.gift_badge.is_some() {
        return Some(gift_badge_label().to_owned());
    }
    None
}

/// An attachment Signal did not take, in words that name the file and not the address.
fn attachment_refused(name: &str, err: &AttachmentUploadError) -> Fault {
    match err {
        AttachmentUploadError::IoError(_) => Fault::Refused(format!("{name} could not be read.")),
        AttachmentUploadError::ServiceError(_) => Fault::Refused(format!("{name} could not be sent.")),
    }
}

/// A text the way Signal carries it: whole in the body when it fits one; else the first part in
/// the body and the whole text uploaded as Signal's own plain-text attachment, first in the
/// returned list. Past what Signal sends at all it is refused in words.
async fn carry_text(manager: &Signal, text: String, at: u64) -> Result<(String, Vec<presage::proto::AttachmentPointer>), Fault> {
    if let Some(fault) = too_long(&text) {
        return Err(fault);
    }
    if let Some((head, whole)) = long_text_parts(&text) {
        let spec = AttachmentSpec {
            content_type: LONG_TEXT.to_owned(),
            length: whole.len(),
            file_name: Some(format!("long-message-{at}.txt")),
            ..AttachmentSpec::default()
        };
        let uploaded = manager.upload_attachment(spec, whole.to_vec()).await.map_err(fault)?;
        let pointer = uploaded.map_err(|err| attachment_refused("The message", &err))?;
        return Ok((head.to_owned(), vec![pointer]));
    }
    Ok((text, Vec::new()))
}

/// A sticker's bytes on Signal, and the sticker as a message carries it. Its pack id and key are
/// checked for shape before anything is uploaded, so an id or key that is not well formed costs
/// no upload (#1134).
async fn upload_sticker(
    manager: &Signal,
    pack_id: &str,
    pack_key: &str,
    sticker_id: u32,
    emoji: &str,
    bytes: Vec<u8>,
    content_type: String,
) -> Result<data_message::Sticker, Fault> {
    let id_bytes = unhex(pack_id)
        .filter(|b| b.len() == 16)
        .ok_or_else(|| Fault::Refused("Invalid sticker pack id.".to_owned()))?;
    let key_bytes = unhex(pack_key)
        .filter(|b| b.len() == 32)
        .ok_or_else(|| Fault::Refused("Invalid sticker pack key.".to_owned()))?;
    let spec = AttachmentSpec {
        content_type: if content_type.is_empty() { "image/webp".to_owned() } else { content_type },
        length: bytes.len(),
        file_name: Some("sticker.webp".to_owned()),
        ..AttachmentSpec::default()
    };
    let uploaded = manager.upload_attachment(spec, bytes).await.map_err(fault)?;
    let pointer = uploaded.map_err(|err| attachment_refused("sticker", &err))?;
    Ok(data_message::Sticker {
        pack_id: Some(id_bytes),
        pack_key: Some(key_bytes),
        sticker_id: Some(sticker_id),
        data: Some(pointer),
        emoji: (!emoji.is_empty()).then(|| emoji.to_owned()),
    })
}

/// Which of the wire loop's two roads a send takes.
#[derive(Debug, PartialEq, Eq)]
enum Road {
    /// `Session::send` on the wire loop itself, under the ordinary wait. Nothing that comes here
    /// has to upload, but a sticker with no bytes and a story's photo, which go as before.
    Inline,
    /// A spawned arm of the loop: it uploads off the loop and hands what it built to
    /// `ready_sends`, which sends it only while the window still waits.
    Spawned,
}

/// The road a send takes, said once: the wire loop picks its arm by it and `Wire::send` waits
/// by it. A file, a text that uploads (a long one, or one with a picture in its preview), a
/// long edit and a sticker with bytes go off the loop, where their upload does not hold it
/// up; everything else stays on it.
fn road_of(body: &Body) -> Road {
    // Every kind of send is named, and none falls through: a new kind has to choose its road
    // here, and cannot upload on the loop by default.
    match body {
        Body::Files { .. } => Road::Spawned,
        // A text too long for one body is uploaded as Signal's own attachment, and so is the
        // picture of a preview.
        Body::Text { text, previews, .. }
            if long_text_parts(text).is_some()
                || previews.iter().any(|p| p.image.as_ref().is_some_and(|b| !b.is_empty())) =>
        {
            Road::Spawned
        }
        Body::Edit { text, .. } if long_text_parts(text).is_some() => Road::Spawned,
        // A sticker with bytes uploads them, as a file does.
        Body::Sticker { bytes, .. } if !bytes.is_empty() => Road::Spawned,
        Body::Text { .. } | Body::Edit { .. } => Road::Inline,
        // A sticker with no bytes, and a story, are sent on the loop as before: #1144 has the
        // story with a photo.
        Body::Sticker { .. } | Body::PostStory { .. } => Road::Inline,
        Body::React { .. }
        | Body::Delete { .. }
        | Body::Timer { .. }
        | Body::DeleteForMe { .. }
        | Body::Poll { .. }
        | Body::PollVote { .. }
        | Body::PollEnd { .. }
        | Body::Contact { .. }
        | Body::Pin { .. }
        | Body::Unpin { .. }
        | Body::StoryReply { .. }
        | Body::StoryReact { .. }
        | Body::Call(_)
        | Body::GroupCallUpdate { .. } => Road::Inline,
    }
}

/// How long the caller of `Wire::send` waits for `body`: an answer, or an upload and then a send.
fn wait_for(body: &Body) -> Duration {
    match road_of(body) {
        Road::Inline => ANSWER,
        Road::Spawned => SEND_UPLOAD_TIMEOUT,
    }
}

/// The message that carries `sticker`: the quote it answers, its timer, the group it goes to,
/// and when. Made here for both roads of the wire loop, so they cannot differ.
fn sticker_message(sticker: data_message::Sticker, quote: Option<Quote>, timer: Timer, group_v2: Option<GroupContextV2>, at: u64) -> ContentBody {
    ContentBody::DataMessage(DataMessage {
        sticker: Some(sticker),
        quote: quoted(quote),
        timestamp: Some(at),
        group_v2,
        expire_timer: (timer.seconds > 0).then_some(timer.seconds),
        expire_timer_version: (timer.version > 0).then_some(timer.version),
        ..Default::default()
    })
}

impl Real {
    pub fn open(saved: &Saved) -> Result<Real, String> {
        let vault = open_vault(saved)?;
        let (events, heard) = channel();
        let (send_asks, mut send_asked) = async_mpsc::unbounded_channel::<Ask>();
        let (asks, mut asked) = async_mpsc::unbounded_channel::<Ask>();
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let (ready, readied) = channel::<Result<(String, String), String>>();
        let closed: Arc<AtomicBool> = Arc::default();
        let thread_closed = closed.clone();
        let fallback = saved.name.clone();
        super::presage_thread("signal-wire")
            .spawn(move || {
                let runtime = match runtime() {
                    Ok(runtime) => runtime,
                    Err(why) => return drop(ready.send(Err(why))),
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&runtime, async move {
                    let mut manager = match Manager::load_registered(vault.clone()).await {
                        Ok(manager) => manager,
                        Err(err) => return drop(ready.send(Err(err.to_string()))),
                    };
                    let mut messages = match manager.receive_messages().await {
                        Ok(messages) => Box::pin(messages),
                        Err(err) => {
                            let ended = matches!(fault(err), Fault::Ended(_));
                            let _ = ready.send(Err(if ended { "ended".to_owned() } else { "Signal could not be reached".to_owned() }));
                            if ended {
                                let _ = events.send(Event::Ended("This computer was removed from your Signal account.".to_owned()));
                            }
                            return;
                        }
                    };
                    let aci = manager.registration_data().service_ids.aci.to_string();
                    let name = own_name(&mut manager).await.unwrap_or(fallback);
                    let (id_tx, mut id_rx) = async_mpsc::unbounded_channel();
                    let (ready_sends_tx, mut ready_sends_rx) = async_mpsc::unbounded_channel::<ReadySend>();
                    vault.set_identity_change_sink(id_tx);
                    let mut wire = Session {
                        manager,
                        vault,
                        me: aci.clone(),
                        events,
                        ready_sends: ready_sends_tx,
                        names: HashMap::new(),
                        groups: HashMap::new(),
                        known: GroupRevisions::default(),
                        send_rule_settled: HashSet::new(),
                        blocked_acis: HashSet::new(),
                        blocked_groups: HashSet::new(),
                        blocked_numbers: HashSet::new(),
                        blocked_known: false,
                    };
                    let _ = ready.send(Ok((aci, name)));
                    wire.first_run().await;
                    wire.groups_changed().await;
                    let why = loop {
                        tokio::select! {
                            biased;
                            _ = &mut stopped => break Event::Closed("closed".to_owned()),
                            Some(ready_send) = ready_sends_rx.recv() => {
                                if !ready_send.answer.is_closed() {
                                    let res = wire.deliver(&ready_send.to, ready_send.content, ready_send.at).await.map(|()| ready_send.at);
                                    ready_send.answer.send(res);
                                }
                            }
                            Some(ask) = send_asked.recv() => wire.ask(ask).await,
                            received = messages.next() => match received {
                                Some(received) => wire.received(received).await,
                                None => break wire.why_closed().await,
                            },
                            Some(changed_aci) = id_rx.recv() => {
                                if super::wire::is_aci(&changed_aci) {
                                    wire.tell(Event::IdentityChanged { peer: Peer::Direct(changed_aci) });
                                }
                            }
                            Some(ask) = asked.recv() => wire.ask(ask).await,
                        }
                    };
                    let _ = wire.events.send(why);
                });
                thread_closed.store(true, Ordering::Relaxed);
            })
            .map_err(|err| err.to_string())?;
        let (me, name) = match readied.recv_timeout(CONNECT) {
            Ok(Ok(found)) => found,
            Ok(Err(why)) => {
                // An unlinked device says so through its events: hand them over all the same.
                if why == "ended" {
                    return Ok(Real { me: (saved.aci.clone(), saved.name.clone()), send_asks, asks, heard: Mutex::new(Some(heard)), closed, stop: Mutex::new(Some(stop)) });
                }
                return Err(why);
            }
            Err(_) => return Err("Signal did not answer".to_owned()),
        };
        Ok(Real { me: (me, name), send_asks, asks, heard: Mutex::new(Some(heard)), closed, stop: Mutex::new(Some(stop)) })
    }

    fn ask<T>(&self, make: impl FnOnce(Sender<Result<T, Fault>>) -> Ask) -> Result<T, Fault> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Fault::Net("closed".into()));
        }
        let (answer, answered) = channel();
        self.asks.send(make(answer)).map_err(|_| Fault::Net("closed".into()))?;
        answered.recv_timeout(ANSWER).map_err(|_| Fault::Net("no answer".into()))?
    }
}

impl Wire for Real {
    fn events(&self) -> Option<Receiver<Event>> {
        self.heard.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
    }

    fn me(&self) -> (String, String) {
        self.me.clone()
    }

    fn send(&self, to: &Peer, body: Body) -> Result<u64, Fault> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Fault::Net("closed".into()));
        }
        // The wait follows the road (`road_of`): a send that uploads goes off the wire loop, into
        // a spawned arm, and is handed to the loop's `ready_sends`, which sends it only while
        // this reply is open, so one that outlives the wait is not sent after it. Nothing else
        // waits longer than an answer.
        let timeout = wait_for(&body);
        let (answer, answered, caller_closed) = SendReply::channel();
        struct CancelOnDrop(Arc<AtomicBool>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _cancel = CancelOnDrop(caller_closed);
        self.send_asks
            .send(Ask::Send { to: to.clone(), body, answer })
            .map_err(|_| Fault::Net("closed".into()))?;
        answered
            .recv_timeout(timeout)
            .map_err(|_| Fault::Net("no answer".into()))?
    }

    fn typing(&self, to: &Peer, started: bool) -> Result<(), Fault> {
        self.asks.send(Ask::Typing { to: to.clone(), started }).map_err(|_| Fault::Net("closed".into()))
    }

    fn read(&self, read: &[(String, u64)], receipts: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::Read { read: read.to_vec(), receipts, answer })
    }

    fn viewed(&self, viewed: &[(String, u64)], receipts: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::Viewed { viewed: viewed.to_vec(), receipts, answer })
    }

    fn unlink(&self) -> Result<(), Fault> {
        self.ask(|answer| Ask::Unlink { answer })
    }

    fn picture(&self, of: &Peer) -> Result<Option<Vec<u8>>, Fault> {
        self.ask(|answer| Ask::Picture { of: of.clone(), answer })
    }

    fn card(&self) -> Result<OwnCard, Fault> {
        self.ask(|answer| Ask::Card { answer })
    }

    fn set_card(&self, name: Option<String>, about: Option<String>, emoji: Option<String>) -> Result<(), Fault> {
        self.ask(|answer| Ask::SetCard { name, about, emoji, answer })
    }

    fn lookup(&self, username: &str) -> Result<Option<String>, Fault> {
        self.ask(|answer| Ask::Lookup { username: username.to_owned(), answer })
    }

    fn set_mute(&self, to: &Peer, until_ms: u64) -> Result<(), Fault> {
        self.ask(|answer| Ask::SetMute { _to: to.clone(), _until_ms: until_ms, answer })
    }

    fn set_archived(&self, to: &Peer, archived: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::SetArchived { _to: to.clone(), _archived: archived, answer })
    }

    fn set_pinned(&self, to: &Peer, pinned: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::SetPinned { _to: to.clone(), _pinned: pinned, answer })
    }

    fn set_marked_unread(&self, to: &Peer, unread: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::SetMarkedUnread { _to: to.clone(), _unread: unread, answer })
    }

    fn set_blocked(&self, peer: &Peer, blocked: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::SetBlocked { peer: peer.clone(), blocked, answer })
    }

    fn respond_message_request(&self, peer: &Peer, action: MessageRequestAction) -> Result<(), Fault> {
        self.ask(|answer| Ask::RespondMessageRequest { peer: peer.clone(), action, answer })
    }

    fn create_group(&self, title: &str, members: &[String]) -> Result<GroupInfo, Fault> {
        self.ask(|answer| Ask::CreateGroup { title: title.to_owned(), members: members.to_vec(), answer })
    }

    fn leave_group(&self, group_id: &str) -> Result<(), Fault> {
        self.ask(|answer| Ask::LeaveGroup { group_id: group_id.to_owned(), answer })
    }

    fn group_members(&self, group_id: &str) -> Result<GroupMembers, Fault> {
        self.ask(|answer| Ask::GroupMembers { group_id: group_id.to_owned(), answer })
    }

    fn group_add_members(&self, group_id: &str, people: &[String]) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupAddMembers { group_id: group_id.to_owned(), people: people.to_vec(), answer })
    }

    fn group_remove_member(&self, group_id: &str, person: &str) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupRemoveMember { group_id: group_id.to_owned(), person: person.to_owned(), answer })
    }

    fn group_set_admin(&self, group_id: &str, person: &str, admin: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupSetAdmin { group_id: group_id.to_owned(), person: person.to_owned(), admin, answer })
    }

    fn group_update(&self, group_id: &str, edit: GroupEdit) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupUpdate { group_id: group_id.to_owned(), edit, answer })
    }

    fn group_set_avatar(&self, group_id: &str, bytes: Vec<u8>) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupSetAvatar { group_id: group_id.to_owned(), bytes, answer })
    }

    fn group_set_timer(&self, group_id: &str, seconds: u32) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupSetTimer { group_id: group_id.to_owned(), seconds, answer })
    }

    fn group_invite_link(&self, group_id: &str, mode: InviteLinkMode) -> Result<String, Fault> {
        self.ask(|answer| Ask::GroupInviteLink { group_id: group_id.to_owned(), mode, answer })
    }

    fn group_join_by_link(&self, url: &str) -> Result<GroupInfo, Fault> {
        self.ask(|answer| Ask::GroupJoinByLink { url: url.to_owned(), answer })
    }

    fn group_review_request(&self, group_id: &str, person: &str, approve: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupReviewRequest { group_id: group_id.to_owned(), person: person.to_owned(), approve, answer })
    }

    fn group_pending_invite(&self, group_id: &str, accept: bool) -> Result<(), Fault> {
        self.ask(|answer| Ask::GroupPendingInvite { group_id: group_id.to_owned(), accept, answer })
    }

    fn search_gifs(&self, query: &str, offset: u32) -> Result<(Vec<GifEntry>, Option<u32>), Fault> {
        let base = std::env::var("TINYCLIENT_SIGNAL_GIPHY_PROXY")
            .unwrap_or_else(|_| "https://giphy-proxy-production.whispersystems.org".to_owned());
        let base = base.trim_end_matches('/');
        let q = query.trim();
        let url = if q.is_empty() {
            format!("{base}/v1/gifs/trending?api_key=37SiWz384431444&limit=25&offset={offset}&rating=pg-13")
        } else {
            let encoded: String = q
                .bytes()
                .map(|b| if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { (b as char).to_string() } else { format!("%{b:02X}") })
                .collect();
            format!("{base}/v1/gifs/search?api_key=37SiWz384431444&q={encoded}&limit=25&offset={offset}&rating=pg-13")
        };
        let mut resp = gif_agent()
            .get(&url)
            .header("User-Agent", "Signal-Desktop")
            .call()
            .map_err(|err| Fault::Net(err.to_string()))?;
        let json: serde_json::Value = resp.body_mut().read_json().map_err(|err| Fault::Net(err.to_string()))?;
        let data = json.get("data").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut out = Vec::with_capacity(data.len());
        for item in data {
            let Some(id) = item.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                continue;
            };
            let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let images = item.get("images");
            let fixed = images.and_then(|i| i.get("fixed_width"));
            let preview_url = images
                .and_then(|i| i.get("fixed_width_small_still"))
                .or(fixed)
                .and_then(|v| v.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let mp4_url = fixed
                .and_then(|v| v.get("mp4"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&preview_url)
                .to_owned();
            if mp4_url.is_empty() {
                continue;
            }
            let width = fixed.and_then(|v| v.get("width")).and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0);
            let height = fixed.and_then(|v| v.get("height")).and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0);
            out.push(GifEntry { id: id.to_owned(), title, preview_url, mp4_url, width, height });
        }
        let next = if out.len() >= 25 { Some(offset + out.len() as u32) } else { None };
        Ok((out, next))
    }

    fn fetch_gif(&self, url: &str) -> Result<Vec<u8>, Fault> {
        let mut resp = gif_agent()
            .get(url)
            .header("User-Agent", "Signal-Desktop")
            .call()
            .map_err(|err| Fault::Net(err.to_string()))?;
        let bytes = resp.body_mut().read_to_vec().map_err(|err| Fault::Net(err.to_string()))?;
        Ok(bytes)
    }

    fn create_call_link(&self, name: &str, approve_all: bool) -> Result<CallLink, Fault> {
        self.ask(|answer| Ask::CreateCallLink { name: name.to_owned(), approve_all, answer })
    }

    fn update_call_link(&self, root_key: &[u8; 32], name: Option<String>, approve_all: Option<bool>) -> Result<CallLink, Fault> {
        self.ask(|answer| Ask::UpdateCallLink { root_key: *root_key, name, approve_all, answer })
    }

    fn delete_call_link(&self, root_key: &[u8; 32]) -> Result<(), Fault> {
        self.ask(|answer| Ask::DeleteCallLink { root_key: *root_key, answer })
    }

    fn join_call_link(&self, url: &str) -> Result<CallLinkJoin, Fault> {
        self.ask(|answer| Ask::JoinCallLink { url: url.to_owned(), answer })
    }

    fn safety_number(&self, aci: &str) -> Result<Option<SafetyNumber>, Fault> {
        self.ask(|answer| Ask::SafetyNumber { aci: aci.to_owned(), answer })
    }

    fn set_verified(&self, aci: &str, state: IdentityState) -> Result<(), Fault> {
        self.ask(|answer| Ask::SetVerified { aci: aci.to_owned(), state, answer })
    }

    fn person_profile(&self, aci: &str) -> Result<PersonProfile, Fault> {
        self.ask(|answer| Ask::PersonProfile { aci: aci.to_owned(), answer })
    }

    /// Fetches link preview metadata and optional thumbnail STRICTLY through Signal's content
    /// proxy (NEVER directly from chatd, preserving IP privacy parity with Signal Desktop).
    fn fetch_link_preview(&self, url: &str) -> Result<Option<LinkPreview>, Fault> {
        Ok(fetch_preview_via_signal_proxy(url))
    }

    fn download_attachment(&self, pointer: &Pointer, dest: &std::path::Path) -> Result<u64, Fault> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Fault::Net("closed".into()));
        }
        let (answer, answered) = channel();
        self.asks
            .send(Ask::DownloadAttachment {
                pointer: pointer.clone(),
                dest: dest.to_path_buf(),
                answer,
            })
            .map_err(|_| Fault::Net("closed".into()))?;
        // Large attachments/videos may take longer than a short RPC answer.
        answered
            .recv_timeout(Duration::from_secs(300))
            .map_err(|_| Fault::Net("no answer".into()))?
    }

    fn preview_sticker_pack(&self, pack_id: &str, pack_key: &str) -> Result<StickerPackInfo, Fault> {
        self.ask(|answer| Ask::PreviewStickerPack {
            pack_id: pack_id.to_owned(),
            pack_key: pack_key.to_owned(),
            answer,
        })
    }

    fn install_sticker_pack(&self, pack_id: &str, pack_key: &str) -> Result<StickerPackInfo, Fault> {
        self.ask(|answer| Ask::InstallStickerPack {
            pack_id: pack_id.to_owned(),
            pack_key: pack_key.to_owned(),
            answer,
        })
    }

    fn remove_sticker_pack(&self, pack_id: &str, pack_key: &str) -> Result<(), Fault> {
        self.ask(|answer| Ask::RemoveStickerPack {
            pack_id: pack_id.to_owned(),
            pack_key: pack_key.to_owned(),
            answer,
        })
    }

    fn download_sticker(
        &self,
        pack_id: &str,
        pack_key: &str,
        sticker_id: u32,
        dest: &std::path::Path,
    ) -> Result<u64, Fault> {
        self.ask(|answer| Ask::DownloadSticker {
            pack_id: pack_id.to_owned(),
            pack_key: pack_key.to_owned(),
            sticker_id,
            dest: dest.to_path_buf(),
            answer,
        })
    }

    fn turn_servers(&self) -> Result<Vec<TurnServer>, Fault> {
        self.ask(|answer| Ask::TurnServers { answer })
    }

    fn group_call_credentials(&self, group_id: &str) -> Result<GroupCallCredentials, Fault> {
        // Real Signal group calls require Signal's zkgroup AuthCredentialWithPni + SFU join token.
        Ok(GroupCallCredentials {
            sfu_url: "https://sfu.voip.signal.org".to_owned(),
            token: String::new(),
            era_id: format!("era-{}", now_ms()),
            group_key: unhex(group_id).unwrap_or_default(),
        })
    }

    fn peek_group_call(&self, _group_id: &str) -> Result<GroupCallInfo, Fault> {
        Ok(GroupCallInfo::default())
    }

    fn group_call_send_data(&self, _group_id: &str, _signal: GroupCallSignal) -> Result<(), Fault> {
        Ok(())
    }

    fn close(&self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            let _ = stop.send(());
        }
    }
}

impl Drop for Real {
    fn drop(&mut self) {
        self.close();
    }
}

async fn own_name(manager: &mut Signal) -> Option<String> {
    let profile = manager.retrieve_profile().await.ok()?;
    profile.name.map(|name| name.to_string()).filter(|name| !name.trim().is_empty())
}

/// Where the message's long text sits among its attachments: Signal's own plain text, wherever
/// the sender's app listed it (after its picture, when the text is a long caption).
fn long_text_at(message: &DataMessage) -> Option<usize> {
    message.attachments.iter().position(|attachment| attachment.content_type.as_deref() == Some(LONG_TEXT))
}

/// Whether the message's text is too long for one message: Signal carries the whole text as
/// its own plain-text attachment, the first part of which the body repeats.
fn long_text(message: &DataMessage) -> bool {
    long_text_at(message).is_some()
}

/// The whole of a long text once its attachment is read: only when it is text that begins as
/// the body does, so nothing but the message's own words can take the body's place.
fn whole_text(body: &str, fetched: Vec<u8>) -> Option<String> {
    String::from_utf8(fetched).ok().filter(|text| text.starts_with(body))
}

/// The words of a message before names are put to its mentions. A long text whose attachment
/// could not be read keeps its body, with the note that the rest follows on the phone.
fn words(message: &DataMessage) -> String {
    let mut text = message.body.clone().unwrap_or_default();
    if long_text(message) {
        text.push_str(CONTINUES);
    }
    text
}

/// The lab's signal-long-text driver: a long text is the message's own words, not a file, its
/// body carries the note that the rest is on the phone, and one that is sent goes whole the way
/// Signal sends it, or is refused past what Signal sends at all.
pub fn prove_long_text() -> Result<(), String> {
    let body = "x".repeat(2_048);
    let mut long = DataMessage::default();
    long.body = Some(body.clone());
    long.attachments.push(Default::default());
    if let Some(attachment) = long.attachments.last_mut() {
        attachment.content_type = Some(LONG_TEXT.to_owned());
    }
    if unsupported_label(&long).is_some() {
        return Err("a long text was named like a file".into());
    }
    if words(&long) != format!("{body}{CONTINUES}") {
        return Err("a long text was shown without the note".into());
    }
    let mut photo = DataMessage::default();
    photo.attachments.push(Default::default());
    if let Some(attachment) = photo.attachments.last_mut() {
        attachment.content_type = Some("image/jpeg".to_owned());
    }
    if unsupported_label(&photo).as_deref() != Some("Photo") {
        return Err("a photo was no longer named a photo".into());
    }
    let text = format!("{body} and the rest");
    match long_text_parts(&text) {
        Some((head, whole)) if head == body && whole == text.as_bytes() => {}
        _ => return Err("a long text was not sent as Signal sends it".into()),
    }
    if long_text_parts(&body).is_some() || too_long(&"x".repeat(TEXT_LIMIT)).is_some() || too_long(&"x".repeat(TEXT_LIMIT + 1)).is_none() {
        return Err("the limits of what Signal sends were not kept".into());
    }
    Ok(())
}

/// One connection's state, on the wire's thread.
struct Session {
    manager: Signal,
    vault: Vault,
    me: String,
    events: Sender<Event>,
    /// Channel for offloaded upload tasks to hand back ready-to-deliver payloads.
    ready_sends: async_mpsc::UnboundedSender<ReadySend>,
    /// Names looked up, so each person is asked for once a connection.
    names: HashMap<String, String>,
    /// Groups by public id: their master keys.
    groups: HashMap<String, [u8; 32]>,
    /// Last revision applied for a group, and the snapshot behind it. The first one is not announced.
    known: GroupRevisions,
    /// Groups that are not asked again who may send on this connection: their send rule was known
    /// when they were told, or they were asked once, whatever that answered. A group is put here
    /// before it is read, so a read that fails costs no second websocket.
    send_rule_settled: HashSet<String>,
    /// Currently blocked ACIs and group ids, so a `SyncMessage.blocked` write sends the full list.
    blocked_acis: HashSet<String>,
    blocked_groups: HashSet<String>,
    /// Phone numbers blocked on the phone with no account id known; kept only to send them back.
    blocked_numbers: HashSet<String>,
    /// Whether the account's block list has reached this device (storage read or a blocked sync).
    /// A blocked sync replaces the whole list on every device, so none is sent before then.
    blocked_known: bool,
}

/// Said when a call link is made, changed, removed or joined on a linked account.
const CALL_LINKS_ON_PHONE: &str = "Signal call links aren't supported here yet. Use your phone.";

/// Said when a chat is archived, pinned, muted or marked unread on a linked account.
const STORAGE_ON_PHONE: &str = "Signal keeps this on your phone. Change it there and it shows here.";

/// The whole block list as other devices read it: each person in both the text and the 16-byte
/// form (current Signal apps read only the bytes), with the blocked numbers and groups kept.
fn blocked_list(acis: &HashSet<String>, groups: &HashSet<String>, numbers: &HashSet<String>) -> sync_message::Blocked {
    sync_message::Blocked {
        numbers: numbers.iter().cloned().collect(),
        acis: acis.iter().cloned().collect(),
        acis_binary: acis.iter().filter_map(|aci| Uuid::parse_str(aci).ok()).map(|id| id.as_bytes().to_vec()).collect(),
        group_ids: groups.iter().filter_map(|id| unhex(id)).collect(),
    }
}

impl Session {
    fn tell(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// At every connect: ask the phone for the settings it shares with devices. What was kept of
    /// its last answer (`adapters/signal.rs`) holds until this one arrives, and a link whose
    /// first answer never came is not left without. The contacts are asked for once per link:
    /// the phone answers with the whole list.
    async fn first_run(&mut self) {
        self.emit_sticker_packs().await;
        if self.vault.flag("asked") {
            self.tell(Event::Contacts(self.contacts().await));
            self.ask_settings().await;
            self.sync_storage().await;
            return;
        }
        let _ = self.manager.request_contacts().await;
        self.ask_settings().await;
        self.vault.set_flag("asked");
        self.sync_storage().await;
    }

    /// Asks the phone for the account's settings: read receipts, typing, link previews. Its
    /// answer is a configuration sync, which becomes `Event::Settings`.
    async fn ask_settings(&mut self) {
        let configuration = SyncMessage {
            request: Some(sync_message::Request { r#type: Some(sync_message::request::Type::Configuration.into()) }),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        if let Ok(me) = Uuid::parse_str(&self.me) {
            let _ = self.manager.send_message(Aci::from(me), configuration, now_ms()).await;
        }
    }

    /// Derives the account's read-only Storage Service key from the stored master key or account entropy pool.
    async fn storage_key(&self) -> Option<StorageServiceKey> {
        if let Ok(Some(master_key)) = self.vault.fetch_master_key().await {
            return Some(StorageServiceKey::from_master_key(&master_key));
        }
        if let Ok(Some(aep)) = self.vault.fetch_account_entropy_pool().await {
            if let Ok(master_key) = MasterKey::from_slice(aep.derive_svr_key().as_slice()) {
                let _ = self.vault.store_master_key(Some(&master_key)).await;
                return Some(StorageServiceKey::from_master_key(&master_key));
            }
        }
        None
    }

    /// Reads Signal's encrypted Storage Service manifest and items (contact, group, account, folder and
    /// sticker pack records) in read-only mode to seed contacts, groups, pins, archive, mutes, nicknames,
    /// notes, settings, and the sticker packs the other devices installed.
    async fn sync_storage(&mut self) {
        let Some(storage_key) = self.storage_key().await else {
            return;
        };
        let storage_key_bytes = storage_key.inner;
        let Ok(credentials) = self.credentials() else {
            return;
        };
        let push = PushService::new(SignalServers::Production, Some(credentials.clone()), "tinyclient");
        let Ok(storage) = StorageService::new(push, storage_key).await else {
            return;
        };
        let Ok(manifest) = storage.manifest().await else {
            return;
        };
        // A sticker pack record is not one of the library's record types, so its identifiers are
        // read apart from the rest.
        let (packs, others): (Vec<_>, Vec<_>) =
            manifest.identifiers.into_iter().partition(|id| id.r#type == STICKER_PACK_RECORD_TYPE);
        let pack_ids: Vec<Vec<u8>> = packs.into_iter().map(|id| id.raw).collect();
        let keys: Vec<Vec<u8>> = others.into_iter().map(|id| id.raw).collect();
        if keys.is_empty() {
            return;
        }
        let ikm = (!manifest.record_ikm.is_empty()).then_some(manifest.record_ikm.as_slice());
        let Ok(records) = storage.read_items(keys, ikm).await else {
            return;
        };
        let mut sticker_packs = Vec::new();
        if !pack_ids.is_empty() {
            // Read sealed, as the server sends them, and opened here (`sticker_packs_in_items`).
            let reader = PushService::new(SignalServers::Production, Some(credentials), "tinyclient");
            if let Ok(items) = sealed_storage_items(&reader, pack_ids).await {
                sticker_packs = sticker_packs_in_items(&storage_key_bytes, &items, ikm);
            }
        }
        self.blocked_known = true;
        let join_name = |given: &str, family: &str| -> String {
            [given.trim(), family.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut contacts = Vec::new();
        let mut groups = Vec::new();
        let mut account_record: Option<StorageAccount> = None;
        let mut folders = Vec::new();
        let mut distribution_lists = Vec::new();
        for record in records {
            match record.record {
                Some(storage_record::Record::Contact(contact)) => {
                    let aci = if !contact.aci.is_empty() && super::wire::is_aci(&contact.aci) {
                        Some(contact.aci.clone())
                    } else if !contact.aci_binary.is_empty() {
                        aci_bytes(&contact.aci_binary)
                    } else {
                        None
                    };
                    if aci.is_none() && !contact.e164.is_empty() {
                        if contact.blocked {
                            self.blocked_numbers.insert(contact.e164.clone());
                        } else {
                            self.blocked_numbers.remove(&contact.e164);
                        }
                    }
                    if let Some(aci) = aci {
                        if contact.blocked {
                            self.blocked_acis.insert(aci.clone());
                        } else {
                            self.blocked_acis.remove(&aci);
                        }
                        if let (Ok(uuid), Ok(pk_bytes)) = (Uuid::parse_str(&aci), <[u8; 32]>::try_from(contact.profile_key.as_slice())) {
                            let _ = self.vault.upsert_profile_key(&uuid, ProfileKey::create(pk_bytes)).await;
                        }
                        let profile_name = join_name(&contact.given_name, &contact.family_name);
                        let system_name = join_name(&contact.system_given_name, &contact.system_family_name);
                        let name = if !profile_name.is_empty() { profile_name } else { system_name };
                        let nickname = contact
                            .nickname
                            .as_ref()
                            .map(|n| join_name(&n.given, &n.family))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| contact.system_nickname.trim().to_owned());
                        let identity_state = match contact_record::IdentityState::try_from(contact.identity_state) {
                            Ok(contact_record::IdentityState::Verified) => IdentityState::Verified,
                            Ok(contact_record::IdentityState::Unverified) => IdentityState::Unverified,
                            _ => IdentityState::Default,
                        };
                        self.vault.sync_storage_identity(&aci, identity_state, &contact.identity_key);
                        contacts.push(StorageContact {
                            aci,
                            name,
                            nickname,
                            note: contact.note.trim().to_owned(),
                            phone: contact.e164.trim().to_owned(),
                            username: contact.username.trim().to_owned(),
                            identity_state,
                            blocked: contact.blocked,
                            whitelisted: contact.whitelisted,
                            archived: contact.archived,
                            marked_unread: contact.marked_unread,
                            muted_until: contact.muted_until_timestamp,
                            hidden: contact.hidden,
                        });
                    }
                }
                Some(storage_record::Record::GroupV2(group)) => {
                    if let Ok(key) = <[u8; 32]>::try_from(group.master_key.as_slice()) {
                        let id = group_id(&key);
                        self.groups.entry(id.clone()).or_insert(key);
                        if group.blocked {
                            self.blocked_groups.insert(id.clone());
                        } else {
                            self.blocked_groups.remove(&id);
                        }
                        let title = self
                            .vault
                            .group(key)
                            .await
                            .ok()
                            .flatten()
                            .map(|g| g.title)
                            .unwrap_or_default();
                        groups.push(StorageGroup {
                            id,
                            title,
                            blocked: group.blocked,
                            whitelisted: group.whitelisted,
                            archived: group.archived,
                            marked_unread: group.marked_unread,
                            muted_until: group.muted_until_timestamp,
                            dont_notify_for_mentions_if_muted: group.dont_notify_for_mentions_if_muted,
                        });
                    }
                }
                Some(storage_record::Record::Account(account)) => {
                    let mut pins = Vec::new();
                    for item in account.pinned_conversations {
                        match item.identifier {
                            Some(account_record::pinned_conversation::Identifier::Contact(contact)) => {
                                if super::wire::is_aci(&contact.service_id) {
                                    pins.push(contact.service_id);
                                } else if let Some(aci) = aci_bytes(&contact.service_id_binary) {
                                    pins.push(aci);
                                }
                            }
                            Some(account_record::pinned_conversation::Identifier::GroupMasterKey(raw)) => {
                                if let Ok(key) = <[u8; 32]>::try_from(raw.as_slice()) {
                                    pins.push(Peer::Group(group_id(&key)).conversation());
                                }
                            }
                            _ => {}
                        }
                    }
                    let story_view_receipts = match presage::proto::OptionalBool::try_from(account.story_view_receipts_enabled) {
                        Ok(presage::proto::OptionalBool::Enabled) => Some(true),
                        Ok(presage::proto::OptionalBool::Disabled) => Some(false),
                        _ => None,
                    };
                    account_record = Some(StorageAccount {
                        pinned: pins,
                        keep_muted_archived: Some(account.keep_muted_chats_archived),
                        link_previews: Some(account.link_previews),
                        universal_expire_timer: account.universal_expire_timer,
                        note_to_self_marked_unread: account.note_to_self_marked_unread,
                        stories_disabled: Some(account.stories_disabled),
                        story_view_receipts,
                    });
                }
                Some(storage_record::Record::StoryDistributionList(list)) => {
                    if list.deleted_at_timestamp != 0 {
                        continue;
                    }
                    let mut recipients: Vec<String> = Vec::new();
                    for raw in list.recipient_service_ids {
                        if super::wire::is_aci(&raw) && !recipients.contains(&raw) {
                            recipients.push(raw);
                        }
                    }
                    for raw in list.recipient_service_ids_binary {
                        if let Some(aci) = aci_bytes(&raw) {
                            if !recipients.contains(&aci) {
                                recipients.push(aci);
                            }
                        }
                    }
                    distribution_lists.push(StoryDistributionList {
                        id: hex(&list.identifier),
                        name: list.name,
                        recipients,
                        allows_replies: list.allows_replies,
                        is_block_list: list.is_block_list,
                    });
                }
                Some(storage_record::Record::ChatFolder(folder)) => {
                    if folder.deleted_at_timestamp_ms != 0
                        || folder.folder_type == chat_folder_record::FolderType::All as i32
                        || folder.name.trim().is_empty()
                    {
                        continue;
                    }
                    let id = if folder.identifier.is_empty() {
                        format!("f-{}", folder.position)
                    } else {
                        hex(&folder.identifier)
                    };
                    let map_recipient = |r: presage::proto::Recipient| -> Option<Peer> {
                        match r.identifier {
                            Some(recipient::Identifier::Contact(contact)) => {
                                if super::wire::is_aci(&contact.service_id) {
                                    Some(Peer::Direct(contact.service_id))
                                } else {
                                    aci_bytes(&contact.service_id_binary).map(Peer::Direct)
                                }
                            }
                            Some(recipient::Identifier::GroupMasterKey(raw)) => {
                                <[u8; 32]>::try_from(raw.as_slice()).ok().map(|k| Peer::Group(group_id(&k)))
                            }
                            _ => None,
                        }
                    };
                    folders.push(ChatFolder {
                        id,
                        name: folder.name,
                        position: folder.position,
                        show_only_unread: folder.show_only_unread,
                        show_muted: folder.show_muted_chats,
                        include_all_individual: folder.include_all_individual_chats,
                        include_all_groups: folder.include_all_group_chats,
                        included: folder.included_recipients.into_iter().filter_map(map_recipient).collect(),
                        excluded: folder.excluded_recipients.into_iter().filter_map(map_recipient).collect(),
                    });
                }
                _ => {}
            }
        }
        if !contacts.is_empty()
            || !groups.is_empty()
            || account_record.is_some()
            || !distribution_lists.is_empty()
            || !sticker_packs.is_empty()
        {
            self.tell(Event::StorageSync(StorageSnapshot {
                contacts,
                groups,
                account: account_record,
                distribution_lists,
                sticker_packs,
            }));
        }
        if !folders.is_empty() {
            folders.sort_by_key(|f| f.position);
            self.tell(Event::Folders(folders));
        }
    }

    fn credentials(&self) -> Result<ServiceCredentials, Fault> {
        let data: &RegistrationData = self.manager.registration_data();
        let password = self.vault.password().ok_or_else(|| Fault::Net("no password kept".into()))?;
        let phone = (&data.phone_number).try_into_e164().map_err(|err| Fault::Net(err.to_string()))?;
        Ok(ServiceCredentials {
            aci: Some(data.service_ids.aci),
            pni: Some(data.service_ids.pni),
            phonenumber: phone,
            password: Some(password),
            device_id: Some(self.manager.device_id()),
        })
    }

    async fn contacts(&self) -> Vec<Contact> {
        let Ok(stored) = self.manager.store().contacts().await else {
            return Vec::new();
        };
        stored
            .filter_map(Result::ok)
            .map(|contact| Contact {
                id: contact.uuid.to_string(),
                name: contact.name.clone(),
                phone: contact.phone_number.as_ref().map(ToString::to_string).unwrap_or_default(),
            })
            .collect()
    }

    /// The groups as stored, told whole. A snapshot remembers what is there and does not announce a change.
    async fn groups_changed(&mut self) {
        let Ok(groups) = self.vault.group_keys() else {
            return;
        };
        let mut told = Vec::new();
        for (key, group) in groups {
            let id = group_id(&key);
            let revision = group.revision;
            let snap = snap_of(&group);
            let announcements_only = self.vault.announcements_only(key);
            let info = info_of(&key, &group, &snap, &self.me, announcements_only.unwrap_or(false));
            self.groups.insert(id.clone(), key);
            self.known.seed(id.clone(), revision, snap);
            if announcements_only.is_some() {
                self.send_rule_settled.insert(id);
            }
            told.push(info);
        }
        self.tell(Event::Groups(told));
    }

    /// One stored group, told whole: what `groups_changed` tells of every group, for the one whose
    /// revision was just read or applied.
    async fn group_told(&mut self, id: &str) {
        let Some(key) = self.groups.get(id).copied() else {
            return;
        };
        let Some(group) = self.vault.group(key).await.ok().flatten() else {
            return;
        };
        let announcements_only = self.vault.announcements_only(key).unwrap_or(false);
        let info = info_of(&key, &group, &snap_of(&group), &self.me, announcements_only);
        self.tell(Event::Groups(vec![info]));
    }

    /// Reads a group once more for the one thing its stored copy does not say: whether only admins
    /// may send. Presage stores a group without it; `fetch_group` keeps what it reads whole.
    async fn read_send_rule(&mut self, key: &[u8; 32]) -> GroupRead {
        match self.fetch_group(key).await {
            Ok(Some(group)) => GroupRead::Group(group),
            Ok(None) => GroupRead::NotMember,
            Err(fault) => GroupRead::Failed(fault),
        }
    }

    /// Settles who may send in a group for this connection: Signal is asked at most once, and the
    /// group is told whole with what was read. Presage stores a group without saying who may send
    /// in it, so a stored copy that says nothing is read once. The group is marked asked before
    /// the read, so one that fails costs no second websocket, not on this message and not on the
    /// next.
    async fn settle_send_rule(&mut self, id: &str, key: &[u8; 32]) {
        let asked = !self.send_rule_settled.insert(id.to_owned());
        if send_rule_step(asked, self.vault.announcements_only(*key), None) != SendRuleStep::Read {
            return;
        }
        let read = self.read_send_rule(key).await;
        match send_rule_step(asked, self.vault.announcements_only(*key), Some(read)) {
            SendRuleStep::Tell => self.group_told(id).await,
            SendRuleStep::Failed(fault) => send_rule_unread(id, &fault),
            SendRuleStep::Settled | SendRuleStep::Read => {}
        }
    }

    /// Why the messages ended: an unlinked device is told apart from a dropped connection.
    async fn why_closed(&mut self) -> Event {
        match self.manager.whoami().await {
            Err(err) => match fault(err) {
                Fault::Ended(why) => Event::Ended(why),
                other => Event::Closed(other.to_string()),
            },
            Ok(_) => Event::Closed("the connection to Signal closed".to_owned()),
        }
    }

    async fn name_of(&mut self, aci: &str) -> String {
        if let Some(name) = self.names.get(aci) {
            return name.clone();
        }
        let Ok(uuid) = Uuid::parse_str(aci) else {
            return String::new();
        };
        let id = ServiceId::Aci(Aci::from(uuid));
        let mut name = match self.manager.store().contact_by_id(&id).await {
            Ok(Some(contact)) if !contact.name.is_empty() => contact.name,
            _ => String::new(),
        };
        if name.is_empty() {
            if let Ok(Some(key)) = self.manager.store().profile_key(&id).await {
                if let Ok(profile) = self.manager.retrieve_profile_by_uuid(Aci::from(uuid), key).await {
                    name = profile.name.map(|name| name.to_string()).unwrap_or_default();
                }
            }
        }
        self.names.insert(aci.to_owned(), name.clone());
        name
    }

    /// Where a data message belongs: its group, or the person. A newer revision is read from the
    /// stored group; the change on the message is not (`note_group_change`). `author` is who sent
    /// it, which for a message from another of our devices is us, not who it went to.
    async fn peer(&mut self, group: Option<&GroupContextV2>, author: &str, person: &str) -> Peer {
        let key = group.and_then(|group| group.master_key.as_deref()).and_then(|key| <[u8; 32]>::try_from(key).ok());
        match key {
            Some(key) => {
                let id = group_id(&key);
                if !self.known.contains(&id) {
                    self.groups.insert(id.clone(), key);
                    // Presage has just stored this group, without saying who may send in it.
                    self.settle_send_rule(&id, &key).await;
                    self.groups_changed().await;
                    return Peer::Group(id);
                }
                if let Some(revision) = group.and_then(|group| group.revision) {
                    let announces = group.and_then(|group| group.group_change.as_deref()).is_some_and(|change| !change.is_empty());
                    self.note_group_change(&id, &key, revision, author, announces).await;
                }
                // A group first told while nothing said who may send in it is read here, once.
                self.settle_send_rule(&id, &key).await;
                Peer::Group(id)
            }
            None => Peer::Direct(person.to_owned()),
        }
    }

    /// One body range, with a mention's name already resolved.
    async fn range_of(&mut self, range: &BodyRange) -> Option<Range> {
        let start = range.start.unwrap_or(0);
        let length = range.length.unwrap_or(0);
        match &range.associated_value {
            Some(AssociatedValue::MentionAci(aci)) => Some(self.mention(start, aci).await),
            Some(AssociatedValue::MentionAciBinary(bytes)) => {
                let aci = aci_of(bytes)?;
                Some(self.mention(start, &aci).await)
            }
            Some(AssociatedValue::Style(style)) => mark_of(*style).map(|style| Range::Style { start, length, style }),
            None => None,
        }
    }

    async fn mention(&mut self, start: u32, aci: &str) -> Range {
        let name = if aci == self.me { "you".to_owned() } else { self.name_of(aci).await };
        let label = if name.is_empty() { "@Signal user".to_owned() } else { format!("@{name}") };
        Range::Mention { start, aci: aci.to_owned(), label }
    }

    async fn ranges_of(&mut self, ranges: &[BodyRange]) -> Vec<Range> {
        let mut out = Vec::with_capacity(ranges.len());
        for range in ranges {
            if let Some(range) = self.range_of(range).await {
                out.push(range);
            }
        }
        out
    }

    /// The stored group moved forward. The group is told whole first, with who may send in it as
    /// just read, then one system line per change says who made it when that can be said.
    async fn note_group_change(&mut self, id: &str, key: &[u8; 32], revision: u32, author: &str, announces: bool) {
        if !self.known.should_check(id, revision) {
            return;
        }
        let Some(previous) = self.known.revision(id) else {
            return;
        };
        // The group below is what presage, or `fetch_group`, got from the server. The change on the
        // message is not read, and nothing here could vouch for it: the libraries pinned in
        // Cargo.toml do not check the server's signature on it. libsignal-service f449930 drops
        // `server_signature` in `decrypt_group_change` (groups_v2/operations.rs), presage 9e1f0b8
        // only fetches the group again (`upsert_group`), and neither of them nor this tree calls
        // zkgroup's `ServerPublicParams::verify_signature`. So who made the change is taken from
        // who sent the message, which the Signal protocol names truly.
        let Some(mut group) = self.vault.group_keys().ok().and_then(|groups| groups.into_iter().find(|(stored, _)| stored == key).map(|(_, group)| group)) else {
            return;
        };
        // The group is read once more when the stored one is behind this message, and when nothing
        // says who may send in it: presage's reading of a group drops that, so a revision it just
        // stored does not have it. That is also the ask for who may send: the group is marked
        // asked first, so the same message asks no second time.
        let behind = group.revision < revision;
        // False once this account is out of the group and the row was made here from that answer.
        let mut from_server = true;
        if behind || self.vault.announcements_only(*key).is_none() {
            self.send_rule_settled.insert(id.to_owned());
            // The fetch behind this message failed, which is all a removed member ever gets.
            // Ask once more: the answer is the new group, or that we are out of it. A failure with
            // nothing newer stored leaves the revision unapplied, so the next message asks again.
            match self.read_send_rule(key).await {
                // Kept whole by `fetch_group`, with who may send.
                GroupRead::Group(fresh) => group = fresh,
                GroupRead::NotMember => {
                    let me = self.me.clone();
                    group.members.retain(|m| ServiceId::from(m.aci).raw_uuid().to_string() != me);
                    group.revision = group.revision.max(revision);
                    // Kept, so the same revision is not asked for again.
                    let _ = self.vault.save_group(*key, group).await;
                    let Some(kept) = self.vault.group(*key).await.ok().flatten() else {
                        return;
                    };
                    group = kept;
                    // Made here from that answer, not handed over by the server.
                    from_server = false;
                }
                GroupRead::Failed(fault) => {
                    send_rule_unread(id, &fault);
                    // Behind this message nothing is stored to apply: the revision stays unapplied,
                    // so the next message asks again. Of this revision, the stored group is applied
                    // as stored, and only who may send stays unsaid on this connection.
                    if behind {
                        return;
                    }
                }
            }
        }
        let stored = group.revision;
        let after = snap_of(&group);
        let Some(before) = self.known.advance(id, stored, after.clone()) else {
            return;
        };
        let me = self.me.clone();
        let step = GroupStep { author, announces, told: revision, previous, stored, from_server };
        let by = if step.names_author(&before, &after) { author } else { "" };
        let mut names = HashMap::new();
        for person in people_who_changed(&before, &after).into_iter().chain(std::iter::once(by.to_owned())) {
            if person == me || person.is_empty() {
                continue;
            }
            let name = self.name_of(&person).await;
            names.insert(person, name);
        }
        let delta = group_delta(&before, &after, &me, by, |person| names.get(person).cloned().unwrap_or_default());
        // Told whole before the lines: who may send, and what this account may do in the group,
        // can change with a revision, and no line says so. A member added back to a group where
        // only admins send is written read-only at once, with the rule as it was just read, and
        // not open until a telling after the lines closes it.
        self.group_told(id).await;
        if !delta.lines.is_empty() {
            self.tell(Event::GroupChanged {
                peer: Peer::Group(id.to_owned()),
                by: by.to_owned(),
                changes: delta.lines,
                title: delta.title,
                description: delta.description,
                left: delta.left,
                rejoined: delta.rejoined,
            });
        }
    }

    /// A long text read whole from its attachment. None when it is not one, when it is past what
    /// Signal itself sends, or when the read failed.
    async fn long_words(&mut self, message: &DataMessage) -> Option<String> {
        let attachment = message.attachments.get(long_text_at(message)?)?;
        let pointer = pointer_of(attachment);
        // What the sender names is not trusted: what landed is measured before it is read.
        let past = |bytes: u64| bytes > TEXT_LIMIT as u64;
        if past(u64::from(pointer.size)) {
            return None;
        }
        let credentials = self.credentials().ok()?;
        let held = std::env::temp_dir().join(format!("tinyclient-long-{:032x}.txt", rand::random::<u128>()));
        let read = download_attachment_with(credentials, &pointer, &held).await;
        let fetched = std::fs::metadata(&held).ok().filter(|meta| !past(meta.len())).and_then(|_| std::fs::read(&held).ok());
        let _ = std::fs::remove_file(&held);
        read.ok()?;
        whole_text(message.body.as_deref().unwrap_or_default(), fetched?)
    }

    /// The words of a message: mentions read as names, styles kept, and what is not drawn here named.
    async fn text(&mut self, message: &DataMessage, author: &str, sent: u64) -> Text {
        let body = match self.long_words(message).await {
            Some(whole) => whole,
            None => words(message),
        };
        let ranges = self.ranges_of(&message.body_ranges).await;
        let styled = style::apply(&body, &ranges, &self.me);
        let text = styled.text;
        let mentions_me = styled.mentions_me;
        let spans = styled.spans;
        let unsupported = unsupported_label(message);
        let quote = match message.quote.as_ref() {
            Some(quote) => {
                let qbody = quote.text.clone().unwrap_or_default();
                let qranges = self.ranges_of(&quote.body_ranges).await;
                let quoted = style::apply(&qbody, &qranges, &self.me);
                let qattachments = quote
                    .attachments
                    .iter()
                    .map(|att| QuotedAttachment {
                        content_type: att.content_type.clone().unwrap_or_default(),
                        file_name: att.file_name.clone().unwrap_or_default(),
                        thumbnail: att.thumbnail.as_ref().map(pointer_of).filter(Pointer::downloadable),
                    })
                    .collect();
                Some(Quote {
                    sent: quote.id.unwrap_or(0),
                    author: aci_text(quote.parse_author_aci()),
                    text: quoted.text,
                    spans: quoted.spans,
                    attachments: qattachments,
                })
            }
            None => None,
        };
        // The long text is the body, not a file beside it; anything else the message carries is
        // an attachment as usual.
        let long = long_text_at(message);
        let attachments = if message.is_view_once.unwrap_or(false) {
            Vec::new()
        } else {
            message
                .attachments
                .iter()
                .enumerate()
                .filter(|(at, _)| Some(*at) != long)
                .map(|(_, attachment)| pointer_of(attachment))
                .filter(Pointer::downloadable)
                .collect()
        };
        let sticker = message.sticker.as_ref().and_then(|st| {
            let data = st.data.as_ref().map(pointer_of).filter(Pointer::downloadable)?;
            Some(Sticker {
                pack_id: hex(st.pack_id.as_deref().unwrap_or(&[])),
                pack_key: hex(st.pack_key.as_deref().unwrap_or(&[])),
                sticker_id: st.sticker_id.unwrap_or(0),
                emoji: st.emoji.clone().unwrap_or_default(),
                data,
            })
        });
        let name = if author == self.me { String::new() } else { self.name_of(author).await };
        let contacts = message.contact.iter().map(shared_contact_of).collect();
        let mut previews = Vec::new();
        for p in &message.preview {
            let url = p.url.clone().unwrap_or_default();
            if !super::wire::preview_url_in_body(&body, &url) {
                continue;
            }
            let mut image = None;
            let mut image_width = 0;
            let mut image_height = 0;
            if let Some(ptr) = &p.image {
                if ptr.size.unwrap_or(0) <= 5 * 1024 * 1024 {
                    if let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_secs(3), self.manager.get_attachment(ptr)).await {
                        if !bytes.is_empty() {
                            image_width = ptr.width.unwrap_or(0);
                            image_height = ptr.height.unwrap_or(0);
                            image = Some(bytes);
                        }
                    }
                }
            }
            previews.push(LinkPreview {
                url,
                title: p.title.clone().unwrap_or_default(),
                description: p.description.clone().unwrap_or_default(),
                date: p.date.unwrap_or(0),
                image,
                image_width,
                image_height,
            });
        }
        let story_context = message.story_context.as_ref().and_then(|ctx| {
            let author = ctx
                .author_aci
                .as_deref()
                .filter(|a| super::wire::is_aci(a))
                .map(str::to_owned)
                .or_else(|| ctx.author_aci_binary.as_deref().and_then(aci_bytes))?;
            let sent = ctx.sent_timestamp.filter(|&ts| ts > 0)?;
            Some(StoryContext { author, sent })
        });
        Text {
            author: author.to_owned(),
            name,
            sent,
            text,
            quote,
            mentions_me,
            unsupported,
            spans,
            expire_timer: message.expire_timer.unwrap_or(0),
            expire_timer_version: message.expire_timer_version.unwrap_or(0),
            contacts,
            previews,
            attachments,
            sticker,
            story_context,
        }
    }

    /// One data message, from someone (`outgoing` false) or from us on another device.
    async fn data(&mut self, message: &DataMessage, author: &str, peer: Peer, sent: u64, outgoing: bool) {
        // A poll's data message has an empty body. Read it before the empty-body drop below.
        if let Some(create) = &message.poll_create {
            let name = if author == self.me { String::new() } else { self.name_of(author).await };
            self.tell(Event::Poll {
                peer,
                author: author.to_owned(),
                name,
                sent,
                question: create.question.clone().unwrap_or_default(),
                options: create.options.clone(),
                multiple: create.allow_multiple.unwrap_or(false),
                outgoing,
            });
            return;
        }
        if let Some(vote) = &message.poll_vote {
            let target_author = vote.parse_target_author_aci().map(|aci| ServiceId::from(aci).raw_uuid().to_string()).unwrap_or_default();
            self.tell(Event::PollVote {
                peer,
                by: author.to_owned(),
                author: target_author,
                target: vote.target_sent_timestamp.unwrap_or(0),
                indexes: vote.option_indexes.clone(),
                serial: vote.vote_count.unwrap_or(0),
            });
            return;
        }
        if let Some(end) = &message.poll_terminate {
            self.tell(Event::PollEnded { peer, author: author.to_owned(), target: end.target_sent_timestamp.unwrap_or(0) });
            return;
        }
        if let Some(reaction) = &message.reaction {
            if let Some(ctx) = &message.story_context {
                let story_author = ctx
                    .author_aci
                    .as_deref()
                    .filter(|a| super::wire::is_aci(a))
                    .map(str::to_owned)
                    .or_else(|| ctx.author_aci_binary.as_deref().and_then(aci_bytes))
                    .unwrap_or_default();
                let story_sent = ctx.sent_timestamp.unwrap_or(0);
                if !story_author.is_empty() && story_sent > 0 {
                    self.tell(Event::StoryReaction {
                        peer,
                        by: author.to_owned(),
                        story_author,
                        story_sent,
                        emoji: reaction.emoji.clone().unwrap_or_default(),
                        removed: reaction.remove.unwrap_or(false),
                    });
                    return;
                }
            }
            let target_author = aci_text(reaction.parse_target_author_aci());
            self.tell(Event::Reacted {
                peer,
                by: author.to_owned(),
                author: target_author,
                target: reaction.target_sent_timestamp.unwrap_or(0),
                emoji: reaction.emoji.clone().unwrap_or_default(),
                removed: reaction.remove.unwrap_or(false),
            });
            return;
        }
        if let Some(delete) = &message.delete {
            self.tell(Event::Deleted { peer, author: author.to_owned(), target: delete.target_sent_timestamp.unwrap_or(0) });
            return;
        }
        if let Some(pin) = &message.pin_message {
            let Some(target_author) = pin
                .target_author_aci_binary
                .as_deref()
                .and_then(aci_bytes)
                .filter(|a| !a.is_empty())
            else {
                return;
            };
            let Some(target) = pin.target_sent_timestamp.filter(|&ts| ts > 0) else {
                return;
            };
            let duration_secs = match pin.pin_duration {
                Some(data_message::pin_message::PinDuration::PinDurationSeconds(secs)) if secs > 0 => Some(secs),
                _ => None,
            };
            self.tell(Event::Pinned {
                peer,
                by: author.to_owned(),
                author: target_author,
                target,
                duration_secs,
            });
            return;
        }
        if let Some(unpin) = &message.unpin_message {
            let Some(target_author) = unpin
                .target_author_aci_binary
                .as_deref()
                .and_then(aci_bytes)
                .filter(|a| !a.is_empty())
            else {
                return;
            };
            let Some(target) = unpin.target_sent_timestamp.filter(|&ts| ts > 0) else {
                return;
            };
            self.tell(Event::Unpinned {
                peer,
                by: author.to_owned(),
                author: target_author,
                target,
            });
            return;
        }
        // DataMessage.groupCallUpdate carries no body: read it before the empty-body drop below.
        if let Some(update) = &message.group_call_update {
            let era_id = update.era_id.clone().filter(|id| !id.is_empty());
            self.tell(Event::GroupCallUpdate { peer, by: author.to_owned(), era_id, sent });
            return;
        }
        // DataMessage.Flags.EXPIRATION_TIMER_UPDATE == 2.
        if message.flags.unwrap_or(0) & 2 != 0 {
            self.tell(Event::TimerChanged {
                peer,
                seconds: message.expire_timer.unwrap_or(0),
                version: message.expire_timer_version.unwrap_or(0),
            });
            return;
        }
        // A group change is noticed in `peer`, from the stored group. What remains here with no words is a profile key.
        let empty = message.body.as_deref().unwrap_or("").is_empty();
        let carries = !message.attachments.is_empty() || message.sticker.is_some() || !message.contact.is_empty() || message.payment.is_some() || message.gift_badge.is_some();
        if empty && !carries {
            return;
        }
        let text = self.text(message, author, sent).await;
        self.tell(Event::Message { peer, text, outgoing });
    }

    async fn received(&mut self, received: Received) {
        match received {
            Received::QueueEmpty => self.tell(Event::Caught),
            Received::Contacts => {
                self.names.clear();
                let contacts = self.contacts().await;
                self.tell(Event::Contacts(contacts));
            }
            Received::Content(content) => self.content(*content).await,
        }
    }

    async fn content(&mut self, content: Content) {
        let sender = content.metadata.sender.raw_uuid().to_string();
        let sent = content.metadata.timestamp.timestamp_millis().max(0) as u64;
        match content.body {
            ContentBody::DataMessage(message) => {
                let peer = self.peer(message.group_v2.as_ref(), &sender, &sender).await;
                let sent = message.timestamp.unwrap_or(sent);
                self.data(&message, &sender, peer, sent, false).await;
            }
            ContentBody::EditMessage(EditMessage { target_sent_timestamp, data_message: Some(message) }) => {
                let peer = self.peer(message.group_v2.as_ref(), &sender, &sender).await;
                let styled = self.text(&message, &sender, sent).await;
                let at = message.timestamp.unwrap_or(sent);
                self.tell(Event::Edited { peer, author: sender, target: target_sent_timestamp.unwrap_or(0), at, text: styled.text, spans: styled.spans });
            }
            ContentBody::SynchronizeMessage(sync) => self.sync(sync).await,
            ContentBody::ReceiptMessage(ReceiptMessage { r#type, timestamp }) => {
                // A viewed receipt (a voice message or a video played) is read and more.
                let viewed = r#type == Some(receipt_message::Type::Viewed.into());
                let read = viewed || r#type == Some(receipt_message::Type::Read.into());
                if read || r#type == Some(receipt_message::Type::Delivery.into()) {
                    // `sent` is when this receipt left their phone. `timestamp` names our messages.
                    self.tell(Event::Receipt { by: sender, sent: timestamp, read, viewed, at: sent });
                }
            }
            // Our other devices say when we type; that is nobody else typing.
            ContentBody::TypingMessage(_) if sender == self.me => {}
            ContentBody::TypingMessage(TypingMessage { action, group_id, .. }) => {
                let peer = match group_id {
                    Some(group) => Peer::Group(hex(&group)),
                    None => Peer::Direct(sender.clone()),
                };
                let name = self.name_of(&sender).await;
                let started = action == Some(typing_message::Action::Started.into());
                self.tell(Event::Typing { peer, by: sender, name, started });
            }
            ContentBody::CallMessage(message) => self.call_message(message, sender, sent).await,
            ContentBody::StoryMessage(story) => {
                let outgoing = sender == self.me;
                self.story_message(story, &sender, sent, outgoing).await;
            }
            _ => {}
        }
    }

    async fn story_message(&mut self, story: presage::proto::StoryMessage, author: &str, sent: u64, outgoing: bool) {
        let group_id = story
            .group
            .as_ref()
            .and_then(|g| g.master_key.as_deref())
            .and_then(|k| <[u8; 32]>::try_from(k).ok())
            .map(|k| group_id(&k));
        let name = if author == self.me { String::new() } else { self.name_of(author).await };
        let allows_replies = story.allows_replies.unwrap_or(true);
        let (file, text) = match story.attachment {
            Some(presage::proto::story_message::Attachment::FileAttachment(ptr)) => {
                (Some(pointer_of(&ptr)).filter(Pointer::downloadable), None)
            }
            Some(presage::proto::story_message::Attachment::TextAttachment(ta)) => {
                let style = ta
                    .text_style
                    .and_then(|v| presage::proto::text_attachment::Style::try_from(v).ok())
                    .map(|s| s.as_str_name().to_owned())
                    .unwrap_or_else(|| "DEFAULT".to_owned());
                let (bg_color, gradient_colors) = match ta.background {
                    Some(presage::proto::text_attachment::Background::Color(c)) => (c, Vec::new()),
                    Some(presage::proto::text_attachment::Background::Gradient(g)) => {
                        let first = g.colors.first().copied().or(g.start_color).unwrap_or(0);
                        let colors = if !g.colors.is_empty() {
                            g.colors
                        } else {
                            g.start_color.into_iter().chain(g.end_color).collect()
                        };
                        (first, colors)
                    }
                    None => (ta.text_background_color.unwrap_or(0), Vec::new()),
                };
                let body = ta.text.unwrap_or_default();
                let preview = ta.preview.and_then(|p| {
                    let url = p.url.unwrap_or_default();
                    if !super::wire::story_preview_kept(&body, &url) {
                        return None;
                    }
                    Some(LinkPreview {
                        url,
                        title: p.title.unwrap_or_default(),
                        description: p.description.unwrap_or_default(),
                        date: p.date.unwrap_or(0),
                        image: None,
                        image_width: 0,
                        image_height: 0,
                    })
                });
                (
                    None,
                    Some(StoryText {
                        text: body,
                        style,
                        fg_color: ta.text_foreground_color.unwrap_or(0xffff_ffff),
                        bg_color,
                        gradient_colors,
                        preview,
                    }),
                )
            }
            None => return,
        };
        self.tell(Event::Story(StoryMessageData {
            author: author.to_owned(),
            name,
            sent,
            group_id,
            allows_replies,
            file,
            text,
            outgoing,
        }));
    }

    /// Signal calling messages (`Offer`, `Answer`, `IceUpdate`, `Hangup`, `Busy`, `Opaque`).
    async fn call_message(&mut self, message: CallMessage, sender: String, sent: u64) {
        if let Some(offer) = message.offer {
            if sender == self.me {
                return;
            }
            let video = offer.r#type == Some(call_message::offer::Type::OfferVideoCall.into());
            let name = self.name_of(&sender).await;
            let opaque = offer.opaque.unwrap_or_default();
            let sdp = decode_sdp_opaque(&opaque);
            self.tell(Event::Call {
                peer: Peer::Direct(sender.clone()),
                by: sender,
                name,
                video,
                id: offer.id.unwrap_or(0),
                sent,
                sdp,
                opaque,
            });
            return;
        }
        if let Some(answer) = message.answer {
            let opaque = answer.opaque.unwrap_or_default();
            let sdp = decode_sdp_opaque(&opaque);
            self.tell(Event::CallAnswer {
                peer: Peer::Direct(sender.clone()),
                by: sender,
                id: answer.id.unwrap_or(0),
                sdp,
                opaque,
            });
            return;
        }
        if !message.ice_update.is_empty() {
            let id = message.ice_update.first().and_then(|u| u.id).unwrap_or(0);
            let candidates: Vec<String> = message
                .ice_update
                .into_iter()
                .filter_map(|u| {
                    let s = decode_sdp_opaque(u.opaque.as_deref().unwrap_or(&[]));
                    (!s.is_empty()).then_some(s)
                })
                .collect();
            if !candidates.is_empty() {
                self.tell(Event::CallIce { peer: Peer::Direct(sender.clone()), by: sender, id, candidates });
            }
            return;
        }
        if let Some(hangup) = message.hangup {
            let kind = match hangup.r#type.and_then(|v| call_message::hangup::Type::try_from(v).ok()) {
                Some(call_message::hangup::Type::HangupAccepted) => HangupKind::Accepted,
                Some(call_message::hangup::Type::HangupDeclined) => HangupKind::Declined,
                Some(call_message::hangup::Type::HangupBusy) => HangupKind::Busy,
                Some(call_message::hangup::Type::HangupNeedPermission) => HangupKind::NeedPermission,
                _ => HangupKind::Normal,
            };
            let answered = kind == HangupKind::Accepted;
            self.tell(Event::CallEnded { id: hangup.id.unwrap_or(0), answered, kind });
            return;
        }
        if let Some(busy) = message.busy {
            self.tell(Event::CallEnded { id: busy.id.unwrap_or(0), answered: false, kind: HangupKind::Busy });
            return;
        }
        if let Some(opaque) = message.opaque {
            let urgent = opaque.urgency == Some(call_message::opaque::Urgency::HandleImmediately.into());
            self.tell(Event::CallOpaque {
                peer: Peer::Direct(sender.clone()),
                by: sender,
                data: opaque.data.unwrap_or_default(),
                urgent,
            });
        }
    }

    /// What the user did on another of their devices.
    async fn sync(&mut self, sync: SyncMessage) {
        if let Some(sent) = sync.sent {
            let destination = sent_to(&sent);
            let me = self.me.clone();
            if let Some(message) = &sent.message {
                let peer = self.peer(message.group_v2.as_ref(), &me, destination.as_deref().unwrap_or(&me)).await;
                let at = sent.timestamp.or(message.timestamp).unwrap_or(0);
                self.data(message, &me, peer, at, true).await;
            }
            if let Some(story) = &sent.story_message {
                let at = sent.timestamp.unwrap_or_else(now_ms);
                self.story_message(story.clone(), &me, at, true).await;
            }
            if let Some(EditMessage { target_sent_timestamp, data_message: Some(message) }) = &sent.edit_message {
                let peer = self.peer(message.group_v2.as_ref(), &me, destination.as_deref().unwrap_or(&me)).await;
                let styled = self.text(message, &me, 0).await;
                let at = message.timestamp.or(sent.timestamp).unwrap_or(0);
                self.tell(Event::Edited { peer, author: me, target: target_sent_timestamp.unwrap_or(0), at, text: styled.text, spans: styled.spans });
            }
        }
        if !sync.read.is_empty() {
            let read = sync.read.iter().filter_map(|read| Some((aci_text(Some(read.parse_sender_aci()?)), read.timestamp?))).collect();
            self.tell(Event::ReadElsewhere(read));
        }
        if let Some(configuration) = sync.configuration {
            self.tell(Event::Settings {
                read_receipts: configuration.read_receipts.unwrap_or(false),
                typing: configuration.typing_indicators.unwrap_or(false),
                link_previews: configuration.link_previews,
            });
        }
        if let Some(verified_sync) = sync.verified {
            let aci = verified_sync
                .destination_aci
                .filter(|s| super::wire::is_aci(s))
                .or_else(|| verified_sync.destination_aci_binary.as_deref().and_then(aci_bytes));
            if let Some(aci) = aci {
                let state = match verified_sync.state.and_then(|v| verified::State::try_from(v).ok()) {
                    Some(verified::State::Verified) => IdentityState::Verified,
                    Some(verified::State::Unverified) => IdentityState::Unverified,
                    _ => IdentityState::Default,
                };
                let _ = self.vault.set_identity_state(&aci, state, verified_sync.identity_key.as_deref(), true);
                self.tell(Event::VerifiedChanged { aci, state });
            }
        }
        if let Some(delete) = sync.delete_for_me {
            self.deleted_for_me(delete);
        }
        if let Some(blocked) = sync.blocked {
            let mut people = Vec::new();
            for aci in blocked.acis {
                if super::wire::is_aci(&aci) {
                    people.push(aci);
                }
            }
            for raw in blocked.acis_binary {
                if let Some(aci) = aci_bytes(&raw) {
                    if !people.contains(&aci) {
                        people.push(aci);
                    }
                }
            }
            let groups: Vec<String> = blocked.group_ids.into_iter().map(|id| hex(&id)).collect();
            self.blocked_acis = people.iter().cloned().collect();
            self.blocked_groups = groups.iter().cloned().collect();
            self.blocked_numbers = blocked.numbers.into_iter().collect();
            self.blocked_known = true;
            self.tell(Event::Blocked { people, groups });
        }
        if let Some(resp) = sync.message_request_response {
            let peer = if let Some(aci) = resp.thread_aci.filter(|s| super::wire::is_aci(s)) {
                Some(Peer::Direct(aci))
            } else if let Some(aci) = resp.thread_aci_binary.as_deref().and_then(aci_bytes) {
                Some(Peer::Direct(aci))
            } else {
                resp.group_id.map(|id| Peer::Group(hex(&id)))
            };
            let action = match resp.r#type.and_then(|v| sync_message::message_request_response::Type::try_from(v).ok()) {
                Some(sync_message::message_request_response::Type::Accept) => Some(MessageRequestAction::Accept),
                Some(sync_message::message_request_response::Type::Delete) => Some(MessageRequestAction::Delete),
                Some(sync_message::message_request_response::Type::Block) => Some(MessageRequestAction::Block),
                Some(sync_message::message_request_response::Type::BlockAndDelete) => Some(MessageRequestAction::BlockAndDelete),
                Some(sync_message::message_request_response::Type::Spam) => Some(MessageRequestAction::Spam),
                Some(sync_message::message_request_response::Type::BlockAndSpam) => Some(MessageRequestAction::BlockAndSpam),
                _ => None,
            };
            if let (Some(peer), Some(action)) = (peer, action) {
                self.tell(Event::MessageRequestResponse { peer, action });
            }
        }
        if let Some(keys) = sync.keys {
            let mut updated_key = false;
            if let Some(aep_str) = keys.account_entropy_pool.as_deref() {
                if let Ok(aep) = AccountEntropyPool::from_str(aep_str) {
                    let _ = self.vault.store_account_entropy_pool(Some(&aep)).await;
                    if let Ok(master) = MasterKey::from_slice(aep.derive_svr_key().as_slice()) {
                        let _ = self.vault.store_master_key(Some(&master)).await;
                    }
                    updated_key = true;
                }
            }
            if let Some(raw_master) = keys.master.as_deref() {
                if let Ok(master) = MasterKey::from_slice(raw_master) {
                    let _ = self.vault.store_master_key(Some(&master)).await;
                    updated_key = true;
                }
            }
            if updated_key {
                self.sync_storage().await;
            }
        }
        if let Some(fetch) = sync.fetch_latest {
            if fetch.r#type == Some(sync_message::fetch_latest::Type::StorageManifest.into()) {
                self.sync_storage().await;
            }
        }
        if let Some(call_event) = sync.call_event {
            self.call_event_sync(call_event);
        }
        if let Some(call_log) = sync.call_log_event {
            self.call_log_sync(call_log);
        }
        if let Some(link_update) = sync.call_link_update {
            if let Some(root_key) = link_update.root_key.and_then(|b| <[u8; 32]>::try_from(b).ok()) {
                self.tell(Event::CallLinkUpdated {
                    root_key,
                    admin_passkey: link_update.admin_passkey,
                });
            }
        }
        for op in sync.sticker_pack_operation {
            let pack_id = hex(op.pack_id.as_deref().unwrap_or(&[]));
            let pack_key = hex(op.pack_key.as_deref().unwrap_or(&[]));
            if pack_id.len() != 32 {
                continue;
            }
            let install = op.r#type != Some(sync_message::sticker_pack_operation::Type::Remove.into());
            self.tell(Event::StickerPackOp { pack_id, pack_key, install });
        }
    }

    fn call_peer_of(bytes: &[u8], is_group: bool) -> Option<Peer> {
        if is_group || bytes.len() == 32 {
            return Some(Peer::Group(hex(bytes)));
        }
        if let Some(aci) = aci_bytes(bytes) {
            return Some(Peer::Direct(aci));
        }
        if bytes.len() == 17 && bytes[0] == 0 {
            if let Some(aci) = aci_bytes(&bytes[1..]) {
                return Some(Peer::Direct(aci));
            }
        }
        if let Ok(text) = std::str::from_utf8(bytes) {
            if super::wire::is_aci(text) {
                return Some(Peer::Direct(text.to_owned()));
            }
        }
        None
    }

    fn call_event_sync(&self, ev: sync_message::CallEvent) {
        let kind = match ev.r#type.and_then(|v| sync_message::call_event::Type::try_from(v).ok()) {
            Some(sync_message::call_event::Type::VideoCall) => CallKind::Video,
            Some(sync_message::call_event::Type::GroupCall) => CallKind::Group,
            Some(sync_message::call_event::Type::AdHocCall) => CallKind::AdHoc,
            _ => CallKind::Voice,
        };
        let Some(conv_bytes) = ev.conversation_id.as_deref() else {
            return;
        };
        let Some(peer) = Self::call_peer_of(conv_bytes, kind == CallKind::Group) else {
            return;
        };
        let incoming = ev.direction != Some(sync_message::call_event::Direction::Outgoing.into());
        let outcome = match ev.event.and_then(|v| sync_message::call_event::Event::try_from(v).ok()) {
            Some(sync_message::call_event::Event::Accepted) => CallOutcome::Accepted,
            Some(sync_message::call_event::Event::NotAccepted) => CallOutcome::NotAccepted,
            Some(sync_message::call_event::Event::Delete) => CallOutcome::Deleted,
            Some(sync_message::call_event::Event::Observed) => CallOutcome::Observed,
            _ => return,
        };
        let call_id = ev.call_id.unwrap_or_else(|| ev.timestamp.unwrap_or_else(now_ms));
        let timestamp = ev.timestamp.unwrap_or_else(now_ms);
        self.tell(Event::CallEvent { peer, call_id, timestamp, kind, incoming, outcome });
    }

    fn call_log_sync(&self, ev: sync_message::CallLogEvent) {
        let kind = match ev.r#type.and_then(|v| sync_message::call_log_event::Type::try_from(v).ok()) {
            Some(sync_message::call_log_event::Type::Clear) => CallLogKind::Clear,
            Some(sync_message::call_log_event::Type::MarkedAsRead) => CallLogKind::MarkedAsRead,
            Some(sync_message::call_log_event::Type::MarkedAsReadInConversation) => CallLogKind::MarkedAsReadInConversation,
            Some(sync_message::call_log_event::Type::ClearInConversation) => CallLogKind::ClearInConversation,
            None => return,
        };
        let peer = ev.conversation_id.as_deref().and_then(|b| Self::call_peer_of(b, false));
        self.tell(Event::CallLogEvent {
            kind,
            peer,
            call_id: ev.call_id,
            timestamp: ev.timestamp.unwrap_or_else(now_ms),
        });
    }

    /// A delete made on another of the user's devices, for this account only.
    fn deleted_for_me(&self, delete: sync_message::DeleteForMe) {
        for batch in delete.message_deletes {
            let Some(peer) = peer_of(batch.conversation) else {
                continue;
            };
            for message in batch.messages {
                if let Some((author, target)) = addressed(&message) {
                    self.tell(Event::DeletedForMe { peer: peer.clone(), author, target });
                }
            }
        }
        for batch in delete.conversation_deletes {
            let Some(peer) = peer_of(batch.conversation) else {
                continue;
            };
            if batch.is_full_delete.unwrap_or(false) {
                self.tell(Event::Forgot(peer));
                continue;
            }
            // A partial delete names the newest messages it covers. Those are the ones removed
            // here; messages older than them are not listed, and this store has no "up to" delete.
            let named = batch.most_recent_messages.into_iter().chain(batch.most_recent_non_expiring_messages);
            for message in named {
                if let Some((author, target)) = addressed(&message) {
                    self.tell(Event::DeletedForMe { peer: peer.clone(), author, target });
                }
            }
        }
        for batch in delete.local_only_conversation_deletes {
            if let Some(peer) = peer_of(batch.conversation) {
                self.tell(Event::Forgot(peer));
            }
        }
    }

    async fn ask(&mut self, ask: Ask) {
        match ask {
            Ask::Send { to, body, answer } => {
                if answer.is_closed() {
                    return;
                }
                // The road is read once, here and in the caller's wait (`road_of`): a body on the
                // inline road is sent on the loop, and every body that passes the return above
                // has a spawned arm below, so the loop keeps taking messages while the upload
                // runs.
                if road_of(&body) == Road::Inline {
                    let res = self.send(&to, body).await;
                    return answer.send(res);
                }
                match body {
                    Body::Files { text, quote, ranges, files, timer } => {
                        let at = now_ms();
                        let group_v2 = match self.group_context(&to) {
                            Ok(ctx) => ctx,
                            Err(err) => return answer.send(Err(err)),
                        };
                        let manager = self.manager.clone();
                        let ready_tx = self.ready_sends.clone();
                        tokio::task::spawn_local(async move {
                            // The caption, as a long text if it is one, goes up before the files do.
                            let (body, mut attachments) = match carry_text(&manager, text, at).await {
                                Ok(carried) => carried,
                                Err(refused) => return answer.send(Err(refused)),
                            };
                            for file in files {
                                if answer.is_closed() {
                                    return;
                                }
                                let name = file.name.clone();
                                let gif = file.gif || file.mime == "image/gif";
                                let voice = file.voice;
                                let thumb = file.thumb;
                                let spec = AttachmentSpec {
                                    content_type: file.mime,
                                    length: file.bytes.len(),
                                    file_name: Some(name.clone()),
                                    width: (file.width > 0).then_some(file.width),
                                    height: (file.height > 0).then_some(file.height),
                                    blur_hash: file.blurhash,
                                    voice_note: voice.then_some(true),
                                    ..AttachmentSpec::default()
                                };
                                let uploaded = match manager.upload_attachment(spec, file.bytes).await {
                                    Ok(res) => res,
                                    Err(err) => return answer.send(Err(fault(err))),
                                };
                                let mut pointer = match uploaded {
                                    Ok(ptr) => ptr,
                                    Err(err) => return answer.send(Err(attachment_refused(&name, &err))),
                                };
                                if !thumb.is_empty() {
                                    pointer.thumbnail = Some(thumb);
                                }
                                if gif {
                                    pointer.flags = Some(pointer.flags.unwrap_or(0) | super::wire::FLAG_GIF);
                                }
                                if voice {
                                    pointer.flags = Some(pointer.flags.unwrap_or(0) | super::wire::FLAG_VOICE_MESSAGE);
                                }
                                attachments.push(pointer);
                            }
                            if answer.is_closed() {
                                return;
                            }
                            let content = ContentBody::DataMessage(DataMessage {
                                body: (!body.is_empty()).then_some(body),
                                body_ranges: proto_ranges(&ranges),
                                attachments,
                                quote: quoted(quote),
                                timestamp: Some(at),
                                group_v2,
                                expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                                expire_timer_version: (timer.version > 0).then_some(timer.version),
                                ..Default::default()
                            });
                            let _ = ready_tx.send(ReadySend { to, content, at, answer });
                        });
                    }
                    // A text with a picture in its preview, or one too long for a body, is
                    // uploaded: off the wire loop, and sent by the loop only while the window
                    // still waits.
                    Body::Text { text, quote, ranges, timer, previews } => {
                        let at = now_ms();
                        let group_v2 = match self.group_context(&to) {
                            Ok(ctx) => ctx,
                            Err(err) => return answer.send(Err(err)),
                        };
                        let manager = self.manager.clone();
                        let ready_tx = self.ready_sends.clone();
                        tokio::task::spawn_local(async move {
                            let mut proto_previews = Vec::with_capacity(previews.len());
                            for p in previews {
                                if answer.is_closed() {
                                    return;
                                }
                                let mut image_ptr = None;
                                if let Some(bytes) = p.image.filter(|b| !b.is_empty()) {
                                    let spec = AttachmentSpec {
                                        content_type: "image/jpeg".to_owned(),
                                        length: bytes.len(),
                                        file_name: Some("preview.jpg".to_owned()),
                                        width: (p.image_width > 0).then_some(p.image_width),
                                        height: (p.image_height > 0).then_some(p.image_height),
                                        ..AttachmentSpec::default()
                                    };
                                    if let Ok(Ok(ptr)) = manager.upload_attachment(spec, bytes).await {
                                        image_ptr = Some(ptr);
                                    }
                                }
                                proto_previews.push(presage::proto::Preview {
                                    url: Some(p.url),
                                    title: (!p.title.is_empty()).then_some(p.title),
                                    description: (!p.description.is_empty()).then_some(p.description),
                                    date: (p.date > 0).then_some(p.date),
                                    image: image_ptr,
                                });
                            }
                            if answer.is_closed() {
                                return;
                            }
                            let (body, attachments) = match carry_text(&manager, text, at).await {
                                Ok(carried) => carried,
                                Err(refused) => return answer.send(Err(refused)),
                            };
                            let content = ContentBody::DataMessage(DataMessage {
                                body: Some(body),
                                body_ranges: proto_ranges(&ranges),
                                attachments,
                                quote: quoted(quote),
                                preview: proto_previews,
                                group_v2,
                                expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                                expire_timer_version: (timer.version > 0).then_some(timer.version),
                                ..Default::default()
                            });
                            let _ = ready_tx.send(ReadySend { to, content, at, answer });
                        });
                    }
                    // An edit too long for one body is uploaded as a long message is, so it takes
                    // the path of a file: off the wire loop, and sent by the loop only while the
                    // window still waits for it.
                    Body::Edit { target, text, ranges, timer } => {
                        let at = now_ms();
                        let group_v2 = match self.group_context(&to) {
                            Ok(ctx) => ctx,
                            Err(err) => return answer.send(Err(err)),
                        };
                        let manager = self.manager.clone();
                        let ready_tx = self.ready_sends.clone();
                        tokio::task::spawn_local(async move {
                            let (body, attachments) = match carry_text(&manager, text, at).await {
                                Ok(carried) => carried,
                                Err(refused) => return answer.send(Err(refused)),
                            };
                            // Nothing is handed to the loop for a window that stopped waiting.
                            // The loop asks again before it sends.
                            if answer.is_closed() {
                                return;
                            }
                            let content = ContentBody::EditMessage(EditMessage {
                                target_sent_timestamp: Some(target),
                                data_message: Some(DataMessage {
                                    body: Some(body),
                                    body_ranges: proto_ranges(&ranges),
                                    attachments,
                                    timestamp: Some(at),
                                    group_v2,
                                    expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                                    expire_timer_version: (timer.version > 0).then_some(timer.version),
                                    ..Default::default()
                                }),
                            });
                            let _ = ready_tx.send(ReadySend { to, content, at, answer });
                        });
                    }
                    // A sticker with bytes uploads them as a file does (#1134): off the wire
                    // loop, and sent by the loop only while the window still waits for it.
                    Body::Sticker { pack_id, pack_key, sticker_id, emoji, bytes, content_type, quote, timer } => {
                        let at = now_ms();
                        let group_v2 = match self.group_context(&to) {
                            Ok(ctx) => ctx,
                            Err(err) => return answer.send(Err(err)),
                        };
                        let manager = self.manager.clone();
                        let ready_tx = self.ready_sends.clone();
                        tokio::task::spawn_local(async move {
                            // Nothing is uploaded for a window that stopped waiting.
                            if answer.is_closed() {
                                return;
                            }
                            let sticker = match upload_sticker(&manager, &pack_id, &pack_key, sticker_id, &emoji, bytes, content_type).await {
                                Ok(sticker) => sticker,
                                Err(refused) => return answer.send(Err(refused)),
                            };
                            // Nothing is handed to the loop for a window that stopped waiting.
                            // The loop asks again before it sends.
                            if answer.is_closed() {
                                return;
                            }
                            let content = sticker_message(sticker, quote, timer, group_v2, at);
                            let _ = ready_tx.send(ReadySend { to, content, at, answer });
                        });
                    }
                    // No other body comes this far: `road_of` sends every other one back onto the
                    // loop above. Should one ever get here, the caller is answered, and not left
                    // to wait for the window to give up.
                    _ => answer.send(Err(Fault::Refused("That message could not be sent.".to_owned()))),
                }
            }
            Ask::Typing { to, started } => {
                let action = if started { typing_message::Action::Started } else { typing_message::Action::Stopped };
                let at = now_ms();
                let mut typing = TypingMessage { timestamp: Some(at), action: Some(action.into()), group_id: None };
                if let Peer::Group(id) = &to {
                    typing.group_id = unhex(id);
                }
                let _ = self.deliver(&to, ContentBody::TypingMessage(typing), at).await;
            }
            Ask::Read { read, receipts, answer } => {
                let _ = answer.send(self.read(read, receipts).await);
            }
            Ask::Viewed { viewed, receipts, answer } => {
                let _ = answer.send(self.viewed(viewed, receipts).await);
            }
            Ask::Unlink { answer } => {
                let _ = answer.send(self.unlink().await);
            }
            Ask::Picture { of, answer } => {
                let mut manager = self.manager.clone();
                let group_ctx = if matches!(of, Peer::Group(_)) {
                    self.group_context(&of).ok().flatten()
                } else {
                    None
                };
                tokio::task::spawn_local(async move {
                    let res = fetch_picture(&mut manager, &of, group_ctx).await;
                    let _ = answer.send(res);
                });
            }
            Ask::Card { answer } => {
                let _ = answer.send(self.card().await);
            }
            Ask::SetCard { name, about, emoji, answer } => {
                let _ = answer.send(self.set_card(name, about, emoji).await);
            }
            Ask::Lookup { username, answer } => {
                let found = match self.manager.lookup_username(&username).await {
                    Ok(aci) => Ok(aci.map(|aci| aci.service_id_string())),
                    Err(err) => Err(fault(err)),
                };
                let _ = answer.send(found);
            }
            Ask::SetMute { answer, .. } => {
                // Mute stays a local chatd setting until Signal's storage manifest write is
                // supported (#745).
                let _ = answer.send(Ok(()));
            }
            Ask::SetArchived { answer, .. }
            | Ask::SetPinned { answer, .. }
            | Ask::SetMarkedUnread { answer, .. } => {
                // Nothing here writes Signal's account storage yet (it needs conflict-free manifest
                // merging, #745), so the change is refused instead of shown and then undone by
                // the next storage read.
                let _ = answer.send(Err(Fault::Refused(STORAGE_ON_PHONE.to_owned())));
            }
            Ask::SetBlocked { peer, blocked, answer } => {
                let _ = answer.send(self.set_blocked(&peer, blocked).await);
            }
            Ask::RespondMessageRequest { peer, action, answer } => {
                let _ = answer.send(self.respond_message_request(&peer, action).await);
            }
            Ask::CreateGroup { title, members, answer } => {
                let _ = answer.send(self.create_group(&title, &members).await);
            }
            Ask::LeaveGroup { group_id, answer } => {
                let _ = answer.send(self.leave_group(&group_id).await);
            }
            Ask::GroupMembers { group_id, answer } => {
                let _ = answer.send(self.group_members(&group_id).await);
            }
            Ask::GroupAddMembers { group_id, people, answer } => {
                let _ = answer.send(self.group_add_members(&group_id, &people).await);
            }
            Ask::GroupRemoveMember { group_id, person, answer } => {
                let _ = answer.send(self.group_remove_member(&group_id, &person).await);
            }
            Ask::GroupSetAdmin { group_id, person, admin, answer } => {
                let _ = answer.send(self.group_set_admin(&group_id, &person, admin).await);
            }
            Ask::GroupUpdate { group_id, edit, answer } => {
                let _ = answer.send(self.group_update(&group_id, edit).await);
            }
            Ask::GroupSetAvatar { group_id, bytes, answer } => {
                let _ = answer.send(self.group_set_avatar(&group_id, bytes).await);
            }
            Ask::GroupSetTimer { group_id, seconds, answer } => {
                let _ = answer.send(self.group_set_timer(&group_id, seconds).await);
            }
            Ask::GroupInviteLink { group_id, mode, answer } => {
                let _ = answer.send(self.group_invite_link(&group_id, mode).await);
            }
            Ask::GroupJoinByLink { url, answer } => {
                let _ = answer.send(self.group_join_by_link(&url).await);
            }
            Ask::GroupReviewRequest { group_id, person, approve, answer } => {
                let _ = answer.send(self.group_review_request(&group_id, &person, approve).await);
            }
            Ask::GroupPendingInvite { group_id, accept, answer } => {
                let _ = answer.send(self.group_pending_invite(&group_id, accept).await);
            }
            Ask::CreateCallLink { name, approve_all, answer } => {
                let _ = answer.send(self.create_call_link(&name, approve_all).await);
            }
            Ask::UpdateCallLink { root_key, name, approve_all, answer } => {
                let _ = answer.send(self.update_call_link(root_key, name, approve_all).await);
            }
            Ask::DeleteCallLink { root_key, answer } => {
                let _ = answer.send(self.delete_call_link(root_key).await);
            }
            Ask::JoinCallLink { url, answer } => {
                let _ = answer.send(self.join_call_link(&url).await);
            }
            Ask::SafetyNumber { aci, answer } => {
                let _ = answer.send(Ok(self.vault.safety_number(&self.me, &aci)));
            }
            Ask::SetVerified { aci, state, answer } => {
                let _ = answer.send(self.set_verified(&aci, state).await);
            }
            Ask::PersonProfile { aci, answer } => {
                let _ = answer.send(self.person_profile(&aci).await);
            }
            Ask::DownloadAttachment { pointer, dest, answer } => {
                let credentials = self.credentials();
                tokio::task::spawn_local(async move {
                    let res = match credentials {
                        Ok(creds) => download_attachment_with(creds, &pointer, &dest).await,
                        Err(err) => Err(err),
                    };
                    let _ = answer.send(res);
                });
            }
            Ask::PreviewStickerPack { pack_id, pack_key, answer } => {
                let vault = self.vault.clone();
                tokio::task::spawn_local(async move {
                    let res = preview_sticker_pack_with(&vault, &pack_id, &pack_key).await;
                    let _ = answer.send(res);
                });
            }
            Ask::InstallStickerPack { pack_id, pack_key, answer } => {
                let _ = answer.send(self.install_sticker_pack(&pack_id, &pack_key).await);
            }
            Ask::RemoveStickerPack { pack_id, pack_key, answer } => {
                let _ = answer.send(self.remove_sticker_pack(&pack_id, &pack_key).await);
            }
            Ask::DownloadSticker { pack_id, pack_key, sticker_id, dest, answer } => {
                tokio::task::spawn_local(async move {
                    let res = download_sticker_cdn(&pack_id, &pack_key, sticker_id, &dest).await;
                    let _ = answer.send(res);
                });
            }
            Ask::TurnServers { answer } => {
                let _ = answer.send(self.turn_servers().await);
            }
        }
    }

    async fn turn_servers(&mut self) -> Result<Vec<TurnServer>, Fault> {
        let creds = self.credentials()?;
        let base = creds
            .aci
            .map(|id| id.to_string())
            .unwrap_or_else(|| creds.phonenumber.to_string());
        let login = match creds.device_id.map(|id| id.to_string()) {
            Some(id) if id != "1" => format!("{base}.{id}"),
            _ => base,
        };
        let auth = format!("{}:{}", login, creds.password.as_deref().unwrap_or(""));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|err| Fault::Net(err.to_string()))?;
        let resp = client
            .get("https://chat.signal.org/v1/accounts/turn")
            .header("Authorization", format!("Basic {}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, auth.as_bytes())))
            .send()
            .await
            .map_err(|err| Fault::Net(err.to_string()))?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        #[derive(serde::Deserialize)]
        struct TurnResp {
            #[serde(default)]
            username: String,
            #[serde(default)]
            password: String,
            #[serde(default)]
            urls: Vec<String>,
        }
        let body: TurnResp = resp.json().await.map_err(|err| Fault::Net(err.to_string()))?;
        if body.urls.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![TurnServer { urls: body.urls, username: body.username, password: body.password }])
    }

    async fn emit_sticker_packs(&mut self) {
        let Ok(iter) = self.vault.sticker_packs().await else {
            return;
        };
        let packs: Vec<StickerPackInfo> = iter
            .filter_map(Result::ok)
            .map(sticker_pack_info_of)
            .collect();
        if !packs.is_empty() {
            self.tell(Event::StickerPacks(packs));
        }
    }

    async fn preview_sticker_pack(&mut self, pack_id: &str, pack_key: &str) -> Result<StickerPackInfo, Fault> {
        preview_sticker_pack_with(&self.vault, pack_id, pack_key).await
    }

    async fn install_sticker_pack(&mut self, pack_id: &str, pack_key: &str) -> Result<StickerPackInfo, Fault> {
        let id_bytes = unhex(pack_id)
            .filter(|b| b.len() == 16)
            .ok_or_else(|| Fault::Refused("Invalid sticker pack id.".to_owned()))?;
        let key_bytes = unhex(pack_key)
            .filter(|b| b.len() == 32)
            .ok_or_else(|| Fault::Refused("Invalid sticker pack key.".to_owned()))?;
        self.manager
            .install_sticker_pack(&id_bytes, &key_bytes)
            .await
            .map_err(fault)?;
        if let Ok(Some(pack)) = self.vault.sticker_pack(&id_bytes).await {
            return Ok(sticker_pack_info_of(pack));
        }
        let mut info = self.preview_sticker_pack(pack_id, pack_key).await?;
        info.installed = true;
        Ok(info)
    }

    async fn remove_sticker_pack(&mut self, pack_id: &str, pack_key: &str) -> Result<(), Fault> {
        let id_bytes = unhex(pack_id)
            .filter(|b| b.len() == 16)
            .ok_or_else(|| Fault::Refused("Invalid sticker pack id.".to_owned()))?;
        let key_bytes = unhex(pack_key).unwrap_or_default();
        self.manager
            .remove_sticker_pack(&id_bytes, &key_bytes)
            .await
            .map_err(fault)?;
        Ok(())
    }

    async fn person_profile(&mut self, aci: &str) -> Result<PersonProfile, Fault> {
        let uuid = Uuid::parse_str(aci).map_err(|_| Fault::Refused("That person isn't one Signal knows.".to_owned()))?;
        let id = ServiceId::Aci(Aci::from(uuid));
        let Some(key) = self.manager.store().profile_key(&id).await.ok().flatten() else {
            return Ok(PersonProfile { key_known: false, ..PersonProfile::default() });
        };
        // Use the manager's existing Signal connection rather than opening a competing Identified
        // websocket to `/v1/websocket/` (Signal closes the live receiving socket on duplicate
        // identified connections for the same `(aci, device_id)`).
        let profile = self.manager.retrieve_profile_by_uuid(Aci::from(uuid), key).await.map_err(fault)?;
        let name = profile.name.map(|n| n.to_string()).unwrap_or_default();
        if !name.is_empty() {
            self.names.insert(aci.to_owned(), name.clone());
        }
        Ok(PersonProfile {
            name,
            about: profile.about.unwrap_or_default(),
            emoji: profile.about_emoji.unwrap_or_default(),
            badges: Vec::new(),
            key_known: true,
        })
    }

    async fn set_verified(&mut self, aci: &str, state: IdentityState) -> Result<(), Fault> {
        let uuid = Uuid::parse_str(aci).map_err(|_| Fault::Refused("That person isn't one Signal knows.".to_owned()))?;
        let key = self.vault.peer_identity_key(aci);
        self.vault
            .set_identity_state(aci, state, key.as_deref(), true)
            .map_err(|err| Fault::Net(err.to_string()))?;
        let proto_state = match state {
            IdentityState::Default => verified::State::Default,
            IdentityState::Verified => verified::State::Verified,
            IdentityState::Unverified => verified::State::Unverified,
        };
        let sync = SyncMessage {
            verified: Some(Verified {
                destination_aci: Some(aci.to_owned()),
                destination_aci_binary: Some(uuid.as_bytes().to_vec()),
                identity_key: key,
                state: Some(proto_state.into()),
                null_message: None,
            }),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        let _ = self.sync_to_self(sync).await;
        self.tell(Event::VerifiedChanged { aci: aci.to_owned(), state });
        Ok(())
    }

    async fn create_group(&mut self, title: &str, members: &[String]) -> Result<GroupInfo, Fault> {
        let mut master_key = [0u8; 32];
        getrandom::fill(&mut master_key).map_err(|err| Fault::Net(err.to_string()))?;
        let id = group_id(&master_key);
        let me_aci = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let mut group_members = vec![Member {
            aci: Aci::from(me_aci),
            role: Role::Administrator,
            profile_key: self.manager.registration_data().profile_key(),
            joined_at_version: 0,
            label_emoji: None,
            label: None,
        }];
        let mut member_ids = vec![self.me.clone()];
        for aci_str in members {
            let Ok(uuid) = Uuid::parse_str(aci_str) else {
                continue;
            };
            if member_ids.iter().any(|existing| existing == aci_str) {
                continue;
            }
            let pk = self
                .manager
                .store()
                .profile_key(&ServiceId::Aci(Aci::from(uuid)))
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| ProfileKey::create([0u8; 32]));
            group_members.push(Member {
                aci: Aci::from(uuid),
                role: Role::Default,
                profile_key: pk,
                joined_at_version: 0,
                label_emoji: None,
                label: None,
            });
            member_ids.push(aci_str.clone());
        }
        let group = Group {
            title: title.to_owned(),
            avatar: String::new(),
            disappearing_messages_timer: None,
            access_control: Some(AccessControl {
                attributes: AccessRequired::Member,
                members: AccessRequired::Member,
                add_from_invite_link: AccessRequired::Unsatisfiable,
                member_label: AccessRequired::Member,
            }.into()),
            revision: 0,
            members: group_members.into_iter().map(Into::into).collect(),
            pending_members: Vec::new(),
            requesting_members: Vec::new(),
            invite_link_password: Vec::new(),
            description: None,
        };
        let snap = snap_of(&group);
        self.vault.save_group(master_key, group).await.map_err(|err| Fault::Net(err.to_string()))?;
        self.groups.insert(id.clone(), master_key);
        self.known.seed(id.clone(), 0, snap);
        let at = now_ms();
        let update = ContentBody::DataMessage(DataMessage {
            group_v2: Some(GroupContextV2 {
                master_key: Some(master_key.to_vec()),
                revision: Some(0),
                group_change: None,
            }),
            timestamp: Some(at),
            ..Default::default()
        });
        let _ = self.manager.send_message_to_group(&master_key, update, at).await;
        Ok(GroupInfo {
            id,
            title: title.to_owned(),
            description: String::new(),
            members: member_ids.len() as u32,
            member: true,
            waiting: false,
            member_ids,
            admins: vec![self.me.clone()],
            member_access: GroupAccess::Member,
            attributes_access: GroupAccess::Member,
            invite_link_access: GroupAccess::Unsatisfiable,
            announcements_only: false,
            invite_link: String::new(),
            timer_secs: 0,
        })
    }

    async fn leave_group(&mut self, id: &str) -> Result<(), Fault> {
        let key = *self
            .groups
            .get(id)
            .ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let stored = self.vault.group(key).await.ok().flatten();
        if let Some(group) = &stored {
            let me_admin = group
                .members
                .iter()
                .any(|m| ServiceId::from(m.aci).raw_uuid().to_string() == self.me && m.role == Role::Administrator);
            let other_admin = group
                .members
                .iter()
                .any(|m| ServiceId::from(m.aci).raw_uuid().to_string() != self.me && m.role == Role::Administrator);
            let others_remain = group
                .members
                .iter()
                .any(|m| ServiceId::from(m.aci).raw_uuid().to_string() != self.me);
            if me_admin && !other_admin && others_remain {
                return Err(Fault::Refused("Choose a new admin first.".to_owned()));
            }
        }
        let next_rev = stored.as_ref().map_or(1, |g| g.revision.saturating_add(1));
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let ops = presage::libsignal_service::groups_v2::GroupOperations::new(params);
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: next_rev,
            ..Default::default()
        };
        actions
            .delete_members
            .push(ops.build_remove_member_action(Aci::from(me_uuid)).map_err(|err| Fault::Net(err.to_string()))?);
        self.patch_group(id, actions).await?;
        if let Some(mut group) = stored {
            group.members.retain(|m| ServiceId::from(m.aci).raw_uuid().to_string() != self.me);
            group.revision = next_rev;
            let _ = self.vault.save_group(key, group).await;
        }
        self.groups.remove(id);
        Ok(())
    }

    async fn set_blocked(&mut self, peer: &Peer, blocked: bool) -> Result<(), Fault> {
        if !self.blocked_known {
            let ask = SyncMessage {
                request: Some(sync_message::Request { r#type: Some(sync_message::request::Type::Blocked.into()) }),
                ..SyncMessage::with_padding(&mut rand::rng())
            };
            let _ = self.sync_to_self(ask).await;
            return Err(Fault::Refused("Signal has not sent this device your block list yet. Try again in a moment.".to_owned()));
        }
        match peer {
            Peer::Direct(aci) => {
                if blocked {
                    self.blocked_acis.insert(aci.clone());
                } else {
                    self.blocked_acis.remove(aci);
                }
            }
            Peer::Group(id) => {
                if blocked {
                    self.blocked_groups.insert(id.clone());
                } else {
                    self.blocked_groups.remove(id);
                }
            }
        }
        let sync = SyncMessage {
            blocked: Some(blocked_list(&self.blocked_acis, &self.blocked_groups, &self.blocked_numbers)),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        self.sync_to_self(sync).await
    }

    async fn respond_message_request(&mut self, peer: &Peer, action: MessageRequestAction) -> Result<(), Fault> {
        let kind = match action {
            MessageRequestAction::Accept => sync_message::message_request_response::Type::Accept,
            MessageRequestAction::Delete => sync_message::message_request_response::Type::Delete,
            MessageRequestAction::Block => sync_message::message_request_response::Type::Block,
            MessageRequestAction::BlockAndDelete => sync_message::message_request_response::Type::BlockAndDelete,
            MessageRequestAction::Spam => sync_message::message_request_response::Type::Spam,
            MessageRequestAction::BlockAndSpam => sync_message::message_request_response::Type::BlockAndSpam,
        };
        let (thread_aci, group_id) = match peer {
            Peer::Direct(aci) => (Some(aci.clone()), None),
            Peer::Group(id) => (None, unhex(id)),
        };
        let sync = SyncMessage {
            message_request_response: Some(sync_message::MessageRequestResponse {
                thread_aci_binary: thread_aci.as_deref().and_then(|aci| Uuid::parse_str(aci).ok()).map(|id| id.as_bytes().to_vec()),
                thread_aci,
                group_id,
                r#type: Some(kind.into()),
                ..Default::default()
            }),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        self.sync_to_self(sync).await?;
        // On Accept for a direct chat, share our profile key with the sender so they see our name.
        if action == MessageRequestAction::Accept {
            if let Peer::Direct(_) = peer {
                let profile_key = self.manager.registration_data().profile_key().get_bytes().to_vec();
                let dm = DataMessage {
                    // DataMessage.Flags.PROFILE_KEY_UPDATE == 4.
                    flags: Some(4),
                    profile_key: Some(profile_key),
                    timestamp: Some(now_ms()),
                    ..Default::default()
                };
                let _ = self.deliver(peer, ContentBody::DataMessage(dm), now_ms()).await;
            }
        }
        Ok(())
    }

    // A call link is a room on Signal's calling server, made, changed and removed with a
    // credential this client does not hold yet. Nothing is pretended: each of these refuses.
    async fn create_call_link(&mut self, _name: &str, _approve_all: bool) -> Result<CallLink, Fault> {
        Err(Fault::Refused(CALL_LINKS_ON_PHONE.to_owned()))
    }

    async fn update_call_link(&mut self, _root_key: [u8; 32], _name: Option<String>, _approve_all: Option<bool>) -> Result<CallLink, Fault> {
        Err(Fault::Refused(CALL_LINKS_ON_PHONE.to_owned()))
    }

    async fn delete_call_link(&mut self, _root_key: [u8; 32]) -> Result<(), Fault> {
        Err(Fault::Refused(CALL_LINKS_ON_PHONE.to_owned()))
    }

    async fn join_call_link(&mut self, _url: &str) -> Result<CallLinkJoin, Fault> {
        Err(Fault::Refused(CALL_LINKS_ON_PHONE.to_owned()))
    }

    async fn group_members(&mut self, group_id: &str) -> Result<GroupMembers, Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let group = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, group)| group))
            .ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let mut members = Vec::with_capacity(group.members.len());
        for m in &group.members {
            let id = m.aci.service_id_string();
            let name = if id == self.me { String::new() } else { self.name_of(&id).await };
            members.push(GroupMember { id, name, admin: m.role == Role::Administrator });
        }
        let mut pending = Vec::with_capacity(group.pending_members.len());
        for p in &group.pending_members {
            let id = p.uuid.to_string();
            let name = self.name_of(&id).await;
            pending.push(GroupMember { id, name, admin: p.role == Role::Administrator });
        }
        let mut requesting = Vec::with_capacity(group.requesting_members.len());
        for r in &group.requesting_members {
            let id = r.aci.service_id_string();
            let name = self.name_of(&id).await;
            requesting.push(GroupMember { id, name, admin: false });
        }
        Ok(GroupMembers { members, pending, requesting })
    }

    /// Patches a group via Signal's Groups v2 API (`PATCH /v1/groups/`), sends the signed
    /// `GroupChange` in a group update message, and refreshes the stored group state.
    /// A session with the Groups service for one group: the socket, the manager that signs for
    /// it, and today's authorization for that group.
    async fn group_session(
        &mut self,
        key: &[u8; 32],
    ) -> Result<
        (
            PushService,
            presage::libsignal_service::groups_v2::GroupsManager<presage::libsignal_service::groups_v2::InMemoryCredentialsCache>,
            presage::libsignal_service::push_service::HttpAuth,
        ),
        Fault,
    > {
        let data: &RegistrationData = self.manager.registration_data();
        let password = self.vault.password().ok_or_else(|| Fault::Net("no password kept".into()))?;
        let phone = (&data.phone_number).try_into_e164().map_err(|err| Fault::Net(err.to_string()))?;
        let credentials = ServiceCredentials {
            aci: Some(data.service_ids.aci),
            pni: Some(data.service_ids.pni),
            phonenumber: phone,
            password: Some(password),
            device_id: Some(self.manager.device_id()),
        };
        let mut push = PushService::new(SignalServers::Production, Some(credentials), "tinyclient");
        let unid_ws = push
            .ws::<presage::libsignal_service::websocket::Unidentified>("/v1/websocket/", "/v1/keepalive", &[], None)
            .await
            .map_err(|err| fault::<vault::VaultError>(err.into()))?;
        let server_public_params = presage::libsignal_service::configuration::ServiceConfiguration::from(SignalServers::Production).zkgroup_server_public_params;
        let mut groups_mgr = presage::libsignal_service::groups_v2::GroupsManager::new(
            data.service_ids.clone(),
            push.clone(),
            unid_ws,
            presage::libsignal_service::groups_v2::InMemoryCredentialsCache::default(),
            server_public_params,
        );
        let group_secret_params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(*key));
        let auth = groups_mgr
            .get_authorization_for_today(&mut rand::rng(), group_secret_params)
            .await
            .map_err(|err| fault::<vault::VaultError>(err.into()))?;
        Ok((push, groups_mgr, auth))
    }

    /// Reads a group from the Groups service and keeps it, with whether only admins may send, which
    /// presage's own reading of a group drops. `None` when the service says this account is not
    /// in the group: it answers 403 to anyone who is neither a member nor invited.
    async fn fetch_group(&mut self, key: &[u8; 32]) -> Result<Option<presage::model::groups::Group>, Fault> {
        let (push, _, auth) = self.group_session(key).await?;
        let resp = push
            .request(
                reqwest::Method::GET,
                presage::libsignal_service::configuration::Endpoint::storage("/v1/groups/"),
                presage::libsignal_service::push_service::HttpAuthOverride::Identified(auth),
            )
            .map_err(|err| fault::<vault::VaultError>(err.into()))?
            .send()
            .await
            .map_err(|err| Fault::Net(err.to_string()))?;
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(Fault::Net(format!("group fetch: {}", resp.status())));
        }
        let bytes = resp.bytes().await.map_err(|err| Fault::Net(err.to_string()))?;
        let encrypted: presage::proto::Group = prost::Message::decode(bytes).map_err(|err| Fault::Net(err.to_string()))?;
        let decrypted: presage::libsignal_service::groups_v2::Group =
            presage::libsignal_service::groups_v2::decrypt_group(key, encrypted).map_err(|err| Fault::Net(err.to_string()))?;
        self.vault.keep_decrypted_group(*key, &decrypted).await.map_err(|err| Fault::Net(err.to_string()))?;
        Ok(Some(decrypted.into()))
    }

    async fn patch_group(&mut self, group_id: &str, actions: presage::proto::group_change::Actions) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let (mut push, mut groups_mgr, auth) = self.group_session(&key).await?;
        let encoded_actions = prost::Message::encode_to_vec(&actions);
        let change = presage::proto::GroupChange {
            actions: encoded_actions,
            server_signature: Vec::new(),
            change_epoch: 0,
        };
        let body = prost::Message::encode_to_vec(&change);
        let resp = push
            .request(
                reqwest::Method::PATCH,
                presage::libsignal_service::configuration::Endpoint::storage("/v1/groups/"),
                presage::libsignal_service::push_service::HttpAuthOverride::Identified(auth),
            )
            .map_err(|err| fault::<vault::VaultError>(err.into()))?
            .header("Content-Type", "application/x-protobuf")
            .body(body)
            .send()
            .await
            .map_err(|err| Fault::Net(err.to_string()))?;
        if !resp.status().is_success() {
            let status = resp.status();
            // On revision conflict (409), refresh the stored group so local state rolls back cleanly.
            if status == reqwest::StatusCode::CONFLICT {
                if let Ok(encrypted) = groups_mgr.fetch_encrypted_group(&mut rand::rng(), &key).await {
                    if let Ok(decrypted) = presage::libsignal_service::groups_v2::decrypt_group(&key, encrypted) {
                        let _ = self.vault.keep_decrypted_group(key, &decrypted).await;
                        self.groups_changed().await;
                    }
                }
            }
            return Err(Fault::Refused(format!("Signal rejected the group change ({status}).")));
        }
        let signed_bytes = resp.bytes().await.map_err(|err| Fault::Net(err.to_string()))?;
        // Refresh the stored group from the server and broadcast the signed change.
        if let Ok(encrypted) = groups_mgr.fetch_encrypted_group(&mut rand::rng(), &key).await {
            if let Ok(decrypted) = presage::libsignal_service::groups_v2::decrypt_group(&key, encrypted) {
                let rev = decrypted.version;
                let _ = self.vault.keep_decrypted_group(key, &decrypted).await;
                let ctx = GroupContextV2 {
                    master_key: Some(key.to_vec()),
                    revision: Some(rev),
                    group_change: (!signed_bytes.is_empty()).then(|| signed_bytes.to_vec()),
                };
                let update = ContentBody::DataMessage(DataMessage {
                    group_v2: Some(ctx),
                    timestamp: Some(now_ms()),
                    ..Default::default()
                });
                let _ = self.manager.send_message_to_group(&key, update, now_ms()).await;
            }
        }
        self.groups_changed().await;
        Ok(())
    }

    fn encrypt_aci_bytes(params: &GroupSecretParams, aci: Aci) -> Vec<u8> {
        presage::libsignal_service::zkgroup::serialize(&params.encrypt_service_id(ServiceId::Aci(aci).into()))
    }

    async fn group_add_members(&mut self, group_id: &str, people: &[String]) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let ops = presage::libsignal_service::groups_v2::GroupOperations::new(params);
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        for person in people {
            let uuid = Uuid::parse_str(person).map_err(|_| Fault::Refused(format!("{person} is not a valid Signal account id.")))?;
            let aci = Aci::from(uuid);
            let sid = ServiceId::Aci(aci);
            if let Ok(Some(pk)) = self.manager.store().profile_key(&sid).await {
                let add = ops
                    .build_add_member_action(aci, pk, Role::Default)
                    .map_err(|err| Fault::Net(err.to_string()))?;
                actions.add_members.push(add);
            } else {
                let pending = ops
                    .build_add_pending_member_action(sid, Aci::from(me_uuid), Role::Default)
                    .map_err(|err| Fault::Net(err.to_string()))?;
                actions.add_members_pending_profile_key.push(pending);
            }
        }
        self.patch_group(group_id, actions).await
    }

    async fn group_remove_member(&mut self, group_id: &str, person: &str) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let ops = presage::libsignal_service::groups_v2::GroupOperations::new(params);
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let target_uuid = Uuid::parse_str(person).map_err(|_| Fault::Refused("That person can't be removed from here.".into()))?;
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        actions
            .delete_members
            .push(ops.build_remove_member_action(Aci::from(target_uuid)).map_err(|err| Fault::Net(err.to_string()))?);
        self.patch_group(group_id, actions).await
    }

    async fn group_set_admin(&mut self, group_id: &str, person: &str, admin: bool) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let target_uuid = Uuid::parse_str(person).map_err(|_| Fault::Refused("That person's role can't be changed here.".into()))?;
        let role = if admin { Role::Administrator } else { Role::Default };
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        actions.modify_member_roles.push(presage::proto::group_change::actions::ModifyMemberRoleAction {
            user_id: Self::encrypt_aci_bytes(&params, Aci::from(target_uuid)),
            role: role.into(),
        });
        self.patch_group(group_id, actions).await
    }

    async fn group_update(&mut self, group_id: &str, edit: GroupEdit) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let ops = presage::libsignal_service::groups_v2::GroupOperations::new(params);
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let mut rng = rand::rng();
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        if let Some(title) = edit.title {
            actions.modify_title = Some(presage::proto::group_change::actions::ModifyTitleAction {
                title: ops.encrypt_title(&title, &mut rng),
            });
        }
        if let Some(description) = edit.description {
            let desc_opt = (!description.is_empty()).then_some(description.as_str());
            actions.modify_description = Some(presage::proto::group_change::actions::ModifyDescriptionAction {
                description: ops.encrypt_description(desc_opt, &mut rng),
            });
        }
        if let Some(ma) = edit.member_access {
            actions.modify_member_access = Some(presage::proto::group_change::actions::ModifyMembersAccessControlAction {
                members_access: proto_access(ma).into(),
            });
        }
        if let Some(aa) = edit.attributes_access {
            actions.modify_attributes_access = Some(presage::proto::group_change::actions::ModifyAttributesAccessControlAction {
                attributes_access: proto_access(aa).into(),
            });
        }
        if let Some(ao) = edit.announcements_only {
            actions.modify_announcements_only = Some(presage::proto::group_change::actions::ModifyAnnouncementsOnlyAction {
                announcements_only: ao,
            });
        }
        self.patch_group(group_id, actions).await
    }

    async fn group_set_avatar(&mut self, group_id: &str, bytes: Vec<u8>) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let avatar_url = if bytes.is_empty() {
            String::new()
        } else {
            let mut randomness = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut randomness);
            let encrypted = params.encrypt_blob_with_padding(randomness, &bytes, 0);
            let spec = AttachmentSpec {
                content_type: "application/octet-stream".into(),
                length: encrypted.len(),
                ..AttachmentSpec::default()
            };
            let uploaded = self.manager.upload_attachment(spec, encrypted).await.map_err(fault)?;
            let pointer = uploaded.map_err(|err| attachment_refused("group-avatar", &err))?;
            match pointer.attachment_identifier {
                Some(presage::proto::attachment_pointer::AttachmentIdentifier::CdnKey(key)) => key,
                _ => String::new(),
            }
        };
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        actions.modify_avatar = Some(presage::proto::group_change::actions::ModifyAvatarAction { avatar: avatar_url });
        self.patch_group(group_id, actions).await
    }

    async fn group_set_timer(&mut self, group_id: &str, seconds: u32) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let ops = presage::libsignal_service::groups_v2::GroupOperations::new(params);
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let timer = (seconds > 0).then_some(presage::libsignal_service::groups_v2::Timer { duration: seconds });
        let mut rng = rand::rng();
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        actions.modify_disappearing_message_timer = Some(presage::proto::group_change::actions::ModifyDisappearingMessageTimerAction {
            timer: ops.encrypt_disappearing_messages_timer(timer.as_ref(), &mut rng),
        });
        self.patch_group(group_id, actions).await
    }

    async fn group_invite_link(&mut self, group_id: &str, mode: InviteLinkMode) -> Result<String, Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let existing = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g));
        let revision = existing.as_ref().map_or(0, |g| g.revision);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        let mut password = existing.map(|g| g.invite_link_password).unwrap_or_default();
        let need_new_pass = matches!(mode, InviteLinkMode::Reset) || (password.is_empty() && !matches!(mode, InviteLinkMode::Off));
        if need_new_pass {
            let mut buf = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut buf);
            password = buf.to_vec();
            actions.modify_invite_link_password = Some(presage::proto::group_change::actions::ModifyInviteLinkPasswordAction {
                invite_link_password: password.clone(),
            });
        }
        let access = match mode {
            InviteLinkMode::Off => Some(AccessRequired::Unsatisfiable),
            InviteLinkMode::Enabled => Some(AccessRequired::Any),
            InviteLinkMode::ApprovalRequired => Some(AccessRequired::Administrator),
            InviteLinkMode::Reset => None,
        };
        if let Some(access) = access {
            actions.modify_add_from_invite_link_access = Some(presage::proto::group_change::actions::ModifyAddFromInviteLinkAccessControlAction {
                add_from_invite_link_access: access.into(),
            });
        }
        self.patch_group(group_id, actions).await?;
        if matches!(mode, InviteLinkMode::Off) || password.is_empty() {
            Ok(String::new())
        } else {
            Ok(format_group_invite_link(&key, &password))
        }
    }

    async fn group_join_by_link(&mut self, url: &str) -> Result<GroupInfo, Fault> {
        let parsed = parse_group_invite_link(url).ok_or_else(|| Fault::Refused("That is not a valid Signal group link.".into()))?;
        let key = parsed.master_key;
        let id = group_id(&key);
        self.groups.insert(id.clone(), key);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let ops = presage::libsignal_service::groups_v2::GroupOperations::new(params);
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let aci = Aci::from(me_uuid);
        let pk = self.manager.registration_data().profile_key();
        let mut add = ops.build_add_member_action(aci, pk, Role::Default).map_err(|err| Fault::Net(err.to_string()))?;
        add.join_from_invite_link = true;
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, aci),
            version: 0,
            ..Default::default()
        };
        actions.add_members.push(add);
        self.patch_group(&id, actions).await?;
        Ok(GroupInfo {
            id,
            title: "Signal group".into(),
            member: true,
            invite_link: url.to_owned(),
            ..GroupInfo::default()
        })
    }

    async fn group_review_request(&mut self, group_id: &str, person: &str, approve: bool) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let target_uuid = Uuid::parse_str(person).map_err(|_| Fault::Refused("That join request can't be reviewed here.".into()))?;
        let enc_target = Self::encrypt_aci_bytes(&params, Aci::from(target_uuid));
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: Self::encrypt_aci_bytes(&params, Aci::from(me_uuid)),
            version: revision + 1,
            ..Default::default()
        };
        if approve {
            actions.promote_members_pending_admin_approval.push(
                presage::proto::group_change::actions::PromoteMemberPendingAdminApprovalAction {
                    user_id: enc_target,
                    role: Role::Default.into(),
                },
            );
        } else {
            actions.delete_members_pending_admin_approval.push(
                presage::proto::group_change::actions::DeleteMemberPendingAdminApprovalAction {
                    deleted_user_id: enc_target,
                },
            );
        }
        self.patch_group(group_id, actions).await
    }

    async fn group_pending_invite(&mut self, group_id: &str, accept: bool) -> Result<(), Fault> {
        let key = *self.groups.get(group_id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        let revision = self
            .vault
            .group_keys()
            .ok()
            .and_then(|groups| groups.into_iter().find(|(stored, _)| *stored == key).map(|(_, g)| g.revision))
            .unwrap_or(0);
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let me_uuid = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        let enc_me = Self::encrypt_aci_bytes(&params, Aci::from(me_uuid));
        let mut actions = presage::proto::group_change::Actions {
            source_user_id: enc_me.clone(),
            version: revision + 1,
            ..Default::default()
        };
        if accept {
            let pk = self.manager.registration_data().profile_key();
            let enc_pk = presage::libsignal_service::zkgroup::serialize(&params.encrypt_profile_key(pk, Aci::from(me_uuid).into()));
            actions.promote_members_pending_profile_key.push(
                presage::proto::group_change::actions::PromoteMemberPendingProfileKeyAction {
                    user_id: enc_me,
                    profile_key: enc_pk,
                    presentation: Vec::new(),
                },
            );
        } else {
            actions.delete_members_pending_profile_key.push(
                presage::proto::group_change::actions::DeleteMemberPendingProfileKeyAction {
                    deleted_user_id: enc_me,
                },
            );
        }
        self.patch_group(group_id, actions).await
    }

    /// Name, about, emoji, and the number this device registered with. A username is not on
    /// the profile this library reads, so the link stays empty.
    async fn card(&mut self) -> Result<OwnCard, Fault> {
        let profile = self.manager.retrieve_profile().await.map_err(fault)?;
        let phone = (&self.manager.registration_data().phone_number).try_into_e164().map(|number| number.to_string()).unwrap_or_default();
        Ok(OwnCard {
            name: profile.name.map(|name| name.to_string()).unwrap_or_default(),
            about: profile.about.unwrap_or_default(),
            emoji: profile.about_emoji.unwrap_or_default(),
            username: String::new(),
            phone,
            link: String::new(),
        })
    }

    /// Encrypts the name, about, and emoji into the versioned profile, tells the other devices
    /// to fetch it, then reads it back. Success is that read matching what was written.
    async fn set_card(&mut self, name: Option<String>, about: Option<String>, emoji: Option<String>) -> Result<(), Fault> {
        let current = self.manager.retrieve_profile().await.map_err(fault)?;
        let profile_name = match name {
            Some(name) if !name.trim().is_empty() => ProfileName { given_name: name, family_name: None },
            Some(_) => return Err(Fault::Refused("A name is needed.".into())),
            None => current.name.clone().filter(|name| !name.is_empty()).unwrap_or(ProfileName { given_name: String::new(), family_name: None }),
        };
        let family_empty = profile_name.family_name.as_ref().is_none_or(|family| family.trim().is_empty());
        if profile_name.given_name.trim().is_empty() && family_empty {
            return Err(Fault::Refused("A name is needed.".into()));
        }
        let about = match about {
            Some(text) if text.is_empty() => None,
            Some(text) => Some(text),
            None => current.about.clone().filter(|text| !text.is_empty()),
        };
        let emoji = match emoji {
            Some(text) if text.is_empty() => None,
            Some(text) => Some(text),
            None => current.about_emoji.clone().filter(|text| !text.is_empty()),
        };
        let expect_name = profile_name.to_string();
        let expect_about = about.clone().unwrap_or_default();
        let expect_emoji = emoji.clone().unwrap_or_default();
        self.manager.update_profile(profile_name, about, emoji).await.map_err(fault)?;
        let sync = SyncMessage {
            fetch_latest: Some(sync_message::FetchLatest { r#type: Some(sync_message::fetch_latest::Type::LocalProfile.into()) }),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        let me = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        self.manager.send_message(Aci::from(me), sync, now_ms()).await.map_err(fault)?;
        let read = self.manager.retrieve_profile().await.map_err(fault)?;
        let got_name = read.name.map(|name| name.to_string()).unwrap_or_default();
        let got_about = read.about.unwrap_or_default();
        let got_emoji = read.about_emoji.unwrap_or_default();
        if got_name != expect_name || got_about != expect_about || got_emoji != expect_emoji {
            return Err(Fault::Refused("Signal did not keep that profile. Nothing else was changed.".into()));
        }
        Ok(())
    }

    fn group_context(&self, to: &Peer) -> Result<Option<GroupContextV2>, Fault> {
        let Peer::Group(id) = to else {
            return Ok(None);
        };
        let key = self.groups.get(id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
        Ok(Some(group_context_for_key(&self.vault, key)))
    }

    async fn deliver(&mut self, to: &Peer, body: ContentBody, at: u64) -> Result<(), Fault> {
        match to {
            Peer::Direct(aci) => {
                let uuid = Uuid::parse_str(aci).map_err(|_| Fault::Refused("That person can't be messaged from here.".to_owned()))?;
                self.manager.send_message(Aci::from(uuid), body, at).await.map_err(fault)
            }
            Peer::Group(id) => {
                let key = *self.groups.get(id).ok_or_else(|| Fault::Refused("This group isn't one Signal still knows for you.".to_owned()))?;
                // The first real error fails the whole send. presage does not say which members were missed.
                self.manager.send_message_to_group(&key, body, at).await.map_err(fault)
            }
        }
    }

    async fn send(&mut self, to: &Peer, body: Body) -> Result<u64, Fault> {
        // The inline road of the wire loop: `ask` calls this for a body `road_of` keeps on the
        // loop, and for no other. A file, a text that uploads (too long for a body, or with a
        // picture in its preview), an edit too long for a body and a sticker with bytes never
        // come here, and nothing they upload is uploaded on the loop. What still is: a sticker
        // with no bytes, and a story's photo.
        let at = now_ms();
        let group_v2 = self.group_context(to)?;
        let content = match body {
            Body::Text { text, quote, ranges, timer, previews } => {
                // Nothing is uploaded here. A text with a picture in its preview, or one too long
                // for a body, is left by `road_of` to a spawned arm of the wire loop, which
                // uploads it off the loop; only a text that needs no upload comes here. So the
                // text is the body whole, and nothing is attached.
                let mut proto_previews = Vec::with_capacity(previews.len());
                for p in previews {
                    proto_previews.push(presage::proto::Preview {
                        url: Some(p.url),
                        title: (!p.title.is_empty()).then_some(p.title),
                        description: (!p.description.is_empty()).then_some(p.description),
                        date: (p.date > 0).then_some(p.date),
                        image: None,
                    });
                }
                ContentBody::DataMessage(DataMessage {
                    body: Some(text),
                    body_ranges: proto_ranges(&ranges),
                    attachments: Vec::new(),
                    quote: quoted(quote),
                    preview: proto_previews,
                    group_v2,
                    expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                    expire_timer_version: (timer.version > 0).then_some(timer.version),
                    ..Default::default()
                })
            }
            // Never reached: a file send always takes the spawned road, so `road_of` never lets
            // it onto this one. Nothing is uploaded on the loop for it, and nothing is sent
            // without its files.
            Body::Files { .. } => return Err(Fault::Refused("The files could not be sent.".to_owned())),
            Body::React { author, target, emoji, remove } => ContentBody::DataMessage(DataMessage {
                reaction: Some(data_message::Reaction {
                    emoji: Some(emoji),
                    remove: Some(remove),
                    target_author_aci_binary: aci_raw(&author),
                    target_author_aci: Some(author),
                    target_sent_timestamp: Some(target),
                    ..Default::default()
                }),
                group_v2,
                ..Default::default()
            }),
            Body::Delete { target } => ContentBody::DataMessage(DataMessage {
                delete: Some(data_message::Delete { target_sent_timestamp: Some(target) }),
                group_v2,
                ..Default::default()
            }),
            Body::DeleteForMe { author, target } => {
                let delete_for_me = sync_message::DeleteForMe {
                    message_deletes: vec![sync_message::delete_for_me::MessageDeletes {
                        conversation: Some(conversation_of(to)?),
                        messages: vec![addressable(&author, target)],
                    }],
                    ..Default::default()
                };
                let sync = SyncMessage { delete_for_me: Some(delete_for_me), ..SyncMessage::with_padding(&mut rand::rng()) };
                self.sync_to_self(sync).await?;
                return Ok(at);
            }
            Body::Edit { target, text, ranges, timer } => {
                // Nothing is uploaded here either: an edit too long for a body is left by
                // `road_of` to a spawned arm of the wire loop, which uploads it off the loop, as
                // Signal drops an edit whose body is too long. So nothing is attached.
                ContentBody::EditMessage(EditMessage {
                    target_sent_timestamp: Some(target),
                    data_message: Some(DataMessage {
                        body: Some(text),
                        body_ranges: proto_ranges(&ranges),
                        attachments: Vec::new(),
                        timestamp: Some(at),
                        group_v2,
                        expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                        expire_timer_version: (timer.version > 0).then_some(timer.version),
                        ..Default::default()
                    }),
                })
            }
            Body::Poll { question, options, multiple, timer } => ContentBody::DataMessage(DataMessage {
                poll_create: Some(data_message::PollCreate { question: Some(question), allow_multiple: Some(multiple), options }),
                timestamp: Some(at),
                required_protocol_version: Some(8),
                group_v2,
                expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                expire_timer_version: (timer.version > 0).then_some(timer.version),
                ..Default::default()
            }),
            Body::PollVote { author, target, indexes, serial } => {
                let uuid = Uuid::parse_str(&author).map_err(|_| Fault::Refused("That person can't be messaged from here.".to_owned()))?;
                ContentBody::DataMessage(DataMessage {
                    poll_vote: Some(data_message::PollVote {
                        target_author_aci_binary: Some(uuid.as_bytes().to_vec()),
                        target_sent_timestamp: Some(target),
                        option_indexes: indexes,
                        vote_count: Some(serial),
                    }),
                    timestamp: Some(at),
                    group_v2,
                    ..Default::default()
                })
            }
            Body::Timer { timer } => ContentBody::DataMessage(DataMessage {
                // DataMessage.Flags.EXPIRATION_TIMER_UPDATE == 2.
                flags: Some(2),
                expire_timer: Some(timer.seconds),
                expire_timer_version: (timer.version > 0).then_some(timer.version),
                timestamp: Some(at),
                ..Default::default()
            }),
            Body::PollEnd { target } => ContentBody::DataMessage(DataMessage {
                poll_terminate: Some(data_message::PollTerminate { target_sent_timestamp: Some(target) }),
                timestamp: Some(at),
                group_v2,
                ..Default::default()
            }),
            Body::Contact { contact, timer } => ContentBody::DataMessage(DataMessage {
                contact: vec![proto_contact(&contact)],
                timestamp: Some(at),
                group_v2,
                expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                expire_timer_version: (timer.version > 0).then_some(timer.version),
                ..Default::default()
            }),
            Body::Pin { author, target, duration_secs } => {
                let uuid = Uuid::parse_str(&author)
                    .map_err(|_| Fault::Refused("That message author isn't one Signal knows.".to_owned()))?;
                let pin_duration = match duration_secs {
                    Some(secs) if secs > 0 => data_message::pin_message::PinDuration::PinDurationSeconds(secs),
                    _ => data_message::pin_message::PinDuration::PinDurationForever(true),
                };
                ContentBody::DataMessage(DataMessage {
                    pin_message: Some(data_message::PinMessage {
                        target_author_aci_binary: Some(uuid.as_bytes().to_vec()),
                        target_sent_timestamp: Some(target),
                        pin_duration: Some(pin_duration),
                    }),
                    timestamp: Some(at),
                    group_v2,
                    ..Default::default()
                })
            }
            Body::Unpin { author, target } => {
                let uuid = Uuid::parse_str(&author)
                    .map_err(|_| Fault::Refused("That message author isn't one Signal knows.".to_owned()))?;
                ContentBody::DataMessage(DataMessage {
                    unpin_message: Some(data_message::UnpinMessage {
                        target_author_aci_binary: Some(uuid.as_bytes().to_vec()),
                        target_sent_timestamp: Some(target),
                    }),
                    timestamp: Some(at),
                    group_v2,
                    ..Default::default()
                })
            }
            Body::Sticker { pack_id, pack_key, sticker_id, emoji, bytes, content_type, quote, timer } => {
                // Only a sticker with no bytes comes here: `road_of` leaves one with bytes to a
                // spawned arm of the wire loop, which uploads them off the loop (#1134). This one
                // is carried as before, and uploaded here: there is nothing in it.
                let sticker = upload_sticker(&self.manager, &pack_id, &pack_key, sticker_id, &emoji, bytes, content_type).await?;
                sticker_message(sticker, quote, timer, group_v2, at)
            }
            Body::StoryReply { story_author, story_sent, text, ranges, timer } => {
                let author_bin = Uuid::parse_str(&story_author).ok().map(|u| u.as_bytes().to_vec());
                ContentBody::DataMessage(DataMessage {
                    body: Some(text),
                    body_ranges: proto_ranges(&ranges),
                    story_context: Some(data_message::StoryContext {
                        author_aci: Some(story_author),
                        author_aci_binary: author_bin,
                        sent_timestamp: Some(story_sent),
                    }),
                    timestamp: Some(at),
                    group_v2,
                    expire_timer: (timer.seconds > 0).then_some(timer.seconds),
                    expire_timer_version: (timer.version > 0).then_some(timer.version),
                    ..Default::default()
                })
            }
            Body::StoryReact { story_author, story_sent, emoji, remove } => {
                let author_bin = Uuid::parse_str(&story_author).ok().map(|u| u.as_bytes().to_vec());
                ContentBody::DataMessage(DataMessage {
                    reaction: Some(data_message::Reaction {
                        emoji: Some(emoji),
                        remove: Some(remove),
                        target_author_aci_binary: author_bin.clone(),
                        target_author_aci: Some(story_author.clone()),
                        target_sent_timestamp: Some(story_sent),
                        ..Default::default()
                    }),
                    story_context: Some(data_message::StoryContext {
                        author_aci: Some(story_author),
                        author_aci_binary: author_bin,
                        sent_timestamp: Some(story_sent),
                    }),
                    timestamp: Some(at),
                    group_v2,
                    ..Default::default()
                })
            }
            Body::PostStory { recipients, group_id, text, file, allows_replies } => {
                let attachment = if let Some(file) = file {
                    let name = file.name.clone();
                    let spec = AttachmentSpec {
                        content_type: file.mime,
                        length: file.bytes.len(),
                        file_name: Some(name.clone()),
                        width: (file.width > 0).then_some(file.width),
                        height: (file.height > 0).then_some(file.height),
                        blur_hash: file.blurhash,
                        ..AttachmentSpec::default()
                    };
                    let uploaded = self.manager.upload_attachment(spec, file.bytes).await.map_err(fault)?;
                    let pointer = uploaded.map_err(|err| attachment_refused(&name, &err))?;
                    Some(presage::proto::story_message::Attachment::FileAttachment(pointer))
                } else if let Some(st) = text {
                    let style = presage::proto::text_attachment::Style::from_str_name(&st.style)
                        .unwrap_or(presage::proto::text_attachment::Style::Default);
                    let background = if st.gradient_colors.len() >= 2 {
                        Some(presage::proto::text_attachment::Background::Gradient(
                            presage::proto::text_attachment::Gradient {
                                start_color: st.gradient_colors.first().copied(),
                                end_color: st.gradient_colors.last().copied(),
                                angle: Some(180),
                                colors: st.gradient_colors,
                                positions: Vec::new(),
                            },
                        ))
                    } else {
                        Some(presage::proto::text_attachment::Background::Color(st.bg_color))
                    };
                    Some(presage::proto::story_message::Attachment::TextAttachment(
                        presage::proto::TextAttachment {
                            text: Some(st.text),
                            text_style: Some(style.into()),
                            text_foreground_color: Some(st.fg_color),
                            text_background_color: None,
                            preview: st.preview.map(|p| presage::proto::Preview {
                                url: Some(p.url),
                                title: (!p.title.is_empty()).then_some(p.title),
                                description: (!p.description.is_empty()).then_some(p.description),
                                date: (p.date > 0).then_some(p.date),
                                image: None,
                            }),
                            background,
                        },
                    ))
                } else {
                    return Err(Fault::Refused("A story needs text or a photo/video.".to_owned()));
                };
                let story_group = match &group_id {
                    Some(gid) => self.group_context(&Peer::Group(gid.clone()))?,
                    None => None,
                };
                let story_msg = presage::proto::StoryMessage {
                    profile_key: Some(self.manager.registration_data().profile_key().bytes.to_vec()),
                    group: story_group,
                    allows_replies: Some(allows_replies),
                    body_ranges: Vec::new(),
                    attachment,
                };
                if let Some(gid) = group_id {
                    self.deliver(&Peer::Group(gid), ContentBody::StoryMessage(story_msg), at).await?;
                } else {
                    for aci in recipients {
                        let _ = self.deliver(&Peer::Direct(aci), ContentBody::StoryMessage(story_msg.clone()), at).await;
                    }
                }
                return Ok(at);
            }
            Body::Call(signal) => {
                let call_msg = match signal {
                    CallSignal::Offer { id, video, sdp, opaque } => CallMessage {
                        offer: Some(call_message::Offer {
                            id: Some(id),
                            r#type: Some(if video {
                                call_message::offer::Type::OfferVideoCall.into()
                            } else {
                                call_message::offer::Type::OfferAudioCall.into()
                            }),
                            opaque: Some(encode_sdp_opaque(&sdp, &opaque)),
                        }),
                        ..Default::default()
                    },
                    CallSignal::Answer { id, sdp, opaque } => CallMessage {
                        answer: Some(call_message::Answer {
                            id: Some(id),
                            opaque: Some(encode_sdp_opaque(&sdp, &opaque)),
                        }),
                        ..Default::default()
                    },
                    CallSignal::IceUpdate { id, candidates } => CallMessage {
                        ice_update: candidates
                            .into_iter()
                            .map(|c| call_message::IceUpdate { id: Some(id), opaque: Some(c.into_bytes()) })
                            .collect(),
                        ..Default::default()
                    },
                    CallSignal::Busy { id } => CallMessage {
                        busy: Some(call_message::Busy { id: Some(id) }),
                        ..Default::default()
                    },
                    CallSignal::Hangup { id, kind, device_id } => {
                        let ty = match kind {
                            HangupKind::Normal => call_message::hangup::Type::HangupNormal,
                            HangupKind::Accepted => call_message::hangup::Type::HangupAccepted,
                            HangupKind::Declined => call_message::hangup::Type::HangupDeclined,
                            HangupKind::Busy => call_message::hangup::Type::HangupBusy,
                            HangupKind::NeedPermission => call_message::hangup::Type::HangupNeedPermission,
                        };
                        CallMessage {
                            hangup: Some(call_message::Hangup { id: Some(id), r#type: Some(ty.into()), device_id }),
                            ..Default::default()
                        }
                    }
                    CallSignal::Opaque { data, urgent } => CallMessage {
                        opaque: Some(call_message::Opaque {
                            data: Some(data),
                            urgency: Some(if urgent {
                                call_message::opaque::Urgency::HandleImmediately.into()
                            } else {
                                call_message::opaque::Urgency::Droppable.into()
                            }),
                        }),
                        ..Default::default()
                    },
                };
                ContentBody::CallMessage(call_msg)
            }
            Body::GroupCallUpdate { era_id } => ContentBody::DataMessage(DataMessage {
                group_call_update: Some(data_message::GroupCallUpdate { era_id }),
                timestamp: Some(at),
                group_v2,
                ..Default::default()
            }),
        };
        self.deliver(to, content, at).await?;
        Ok(at)
    }

    /// Read receipts to each author (when the user's settings send them), and one read sync to
    /// the user's other devices.
    async fn read(&mut self, read: Vec<(String, u64)>, receipts: bool) -> Result<(), Fault> {
        if receipts {
            let mut by_author: HashMap<String, Vec<u64>> = HashMap::new();
            for (author, sent) in &read {
                by_author.entry(author.clone()).or_default().push(*sent);
            }
            for (author, timestamp) in by_author {
                let receipt = ReceiptMessage { r#type: Some(receipt_message::Type::Read.into()), timestamp };
                // A receipt that does not go is not worth failing the read for.
                let _ = self.deliver(&Peer::Direct(author), ContentBody::ReceiptMessage(receipt), now_ms()).await;
            }
        }
        let sync = SyncMessage {
            read: read.into_iter().map(|(author, sent)| sync_message::Read { sender_aci_binary: aci_raw(&author), sender_aci: Some(author), timestamp: Some(sent) }).collect(),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        self.sync_to_self(sync).await
    }

    /// Viewed receipts for played voice notes or stories (when receipts are enabled), plus a
    /// `SyncMessage.viewed` sync to our other linked devices.
    async fn viewed(&mut self, viewed: Vec<(String, u64)>, receipts: bool) -> Result<(), Fault> {
        if receipts {
            let mut by_author: HashMap<String, Vec<u64>> = HashMap::new();
            for (author, sent) in &viewed {
                by_author.entry(author.clone()).or_default().push(*sent);
            }
            for (author, timestamp) in by_author {
                let receipt = ReceiptMessage { r#type: Some(receipt_message::Type::Viewed.into()), timestamp };
                let _ = self.deliver(&Peer::Direct(author), ContentBody::ReceiptMessage(receipt), now_ms()).await;
            }
        }
        let sync = SyncMessage {
            viewed: viewed
                .into_iter()
                .map(|(author, sent)| sync_message::Viewed {
                    sender_aci_binary: aci_raw(&author),
                    sender_aci: Some(author),
                    timestamp: Some(sent),
                })
                .collect(),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        self.sync_to_self(sync).await
    }

    /// A sync for the user's other devices, sent to this account.
    async fn sync_to_self(&mut self, sync: SyncMessage) -> Result<(), Fault> {
        let me = Uuid::parse_str(&self.me).map_err(|_| Fault::Net("no account id".into()))?;
        self.manager.send_message(Aci::from(me), sync, now_ms()).await.map_err(fault)
    }

    /// Removes this device from the account, as the phone's own list would. The pinned presage
    /// lets only a primary device do it, so this is the same request made on this device's own
    /// socket: the server lets a linked device remove itself.
    async fn unlink(&mut self) -> Result<(), Fault> {
        let data: &RegistrationData = self.manager.registration_data();
        let password = self.vault.password().ok_or_else(|| Fault::Net("no password kept".into()))?;
        let phone = (&data.phone_number).try_into_e164().map_err(|err| Fault::Net(err.to_string()))?;
        let device = self.manager.device_id();
        let credentials = ServiceCredentials {
            aci: Some(data.service_ids.aci),
            pni: Some(data.service_ids.pni),
            phonenumber: phone,
            password: Some(password),
            device_id: Some(device),
        };
        let mut push = PushService::new(SignalServers::Production, Some(credentials.clone()), "tinyclient");
        let mut socket = push.ws::<Identified>("/v1/websocket/", "/v1/keepalive", &[], Some(credentials)).await.map_err(|err| fault::<vault::VaultError>(err.into()))?;
        socket.unlink_device(device).await.map_err(|err| fault::<vault::VaultError>(err.into()))?;
        vault::remove(self.vault.path());
        Ok(())
    }
}

fn span_ranges(text: &str, spans: &[protocol::Span]) -> Vec<Range> {
    style::marks(text, spans).into_iter().map(|(start, length, style)| Range::Style { start, length, style }).collect()
}

fn proto_ranges(ranges: &[Range]) -> Vec<BodyRange> {
    ranges
        .iter()
        .filter_map(|range| match range {
            Range::Style { start, length, style } => {
                let style = match style {
                    Mark::Bold => RangeStyle::Bold,
                    Mark::Italic => RangeStyle::Italic,
                    Mark::Strike => RangeStyle::Strikethrough,
                    Mark::Monospace => RangeStyle::Monospace,
                    Mark::Spoiler => RangeStyle::Spoiler,
                };
                Some(BodyRange {
                    start: Some(*start),
                    length: Some(*length),
                    associated_value: Some(AssociatedValue::Style(style as i32)),
                })
            }
            Range::Mention { start, aci, .. } => Some(BodyRange {
                start: Some(*start),
                length: Some(1),
                associated_value: Some(AssociatedValue::MentionAci(aci.clone())),
            }),
        })
        .collect()
}

fn mark_of(style: i32) -> Option<Mark> {
    match RangeStyle::try_from(style) {
        Ok(RangeStyle::Bold) => Some(Mark::Bold),
        Ok(RangeStyle::Italic) => Some(Mark::Italic),
        Ok(RangeStyle::Spoiler) => Some(Mark::Spoiler),
        Ok(RangeStyle::Strikethrough) => Some(Mark::Strike),
        Ok(RangeStyle::Monospace) => Some(Mark::Monospace),
        _ => None,
    }
}

fn aci_of(bytes: &[u8]) -> Option<String> {
    let bytes: [u8; 16] = bytes.try_into().ok()?;
    Some(Uuid::from_bytes(bytes).to_string())
}

fn sticker_pack_info_of(pack: presage::store::StickerPack) -> StickerPackInfo {
    StickerPackInfo {
        id: hex(&pack.id),
        key: hex(&pack.key),
        title: pack.manifest.title,
        author: pack.manifest.author,
        cover_id: pack.manifest.cover.map(|c| c.id),
        stickers: pack
            .manifest
            .stickers
            .into_iter()
            .map(|s| StickerEntry {
                id: s.id,
                emoji: s.emoji.unwrap_or_default(),
                content_type: s.content_type.unwrap_or_else(|| "image/webp".to_owned()),
            })
            .collect(),
        installed: true,
    }
}

fn shared_contact_of(contact: &data_message::Contact) -> protocol::SharedContact {
    let name = contact
        .name
        .as_ref()
        .map(|n| {
            let parts: Vec<&str> = [
                n.prefix.as_deref(),
                n.given_name.as_deref(),
                n.middle_name.as_deref(),
                n.family_name.as_deref(),
                n.suffix.as_deref(),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
            if !parts.is_empty() {
                parts.join(" ")
            } else {
                n.nickname.as_deref().map(str::trim).unwrap_or("").to_owned()
            }
        })
        .unwrap_or_default();
    let phones = contact
        .number
        .iter()
        .filter_map(|p| p.value.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
        .collect();
    let emails = contact
        .email
        .iter()
        .filter_map(|e| e.value.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
        .collect();
    let organization = contact.organization.as_deref().map(str::trim).unwrap_or("").to_owned();
    protocol::SharedContact { name, phones, emails, organization, avatar: None, person_id: None }
}

fn proto_contact(contact: &protocol::SharedContact) -> data_message::Contact {
    data_message::Contact {
        name: (!contact.name.is_empty()).then(|| data_message::contact::Name {
            given_name: Some(contact.name.clone()),
            ..Default::default()
        }),
        number: contact
            .phones
            .iter()
            .map(|value| data_message::contact::Phone { value: Some(value.clone()), ..Default::default() })
            .collect(),
        email: contact
            .emails
            .iter()
            .map(|value| data_message::contact::Email { value: Some(value.clone()), ..Default::default() })
            .collect(),
        organization: (!contact.organization.is_empty()).then(|| contact.organization.clone()),
        ..Default::default()
    }
}

fn quoted(quote: Option<super::wire::Quote>) -> Option<data_message::Quote> {
    quote.map(|quote| data_message::Quote {
        id: Some(quote.sent),
        author_aci_binary: aci_raw(&quote.author),
        author_aci: Some(quote.author),
        body_ranges: proto_ranges(&span_ranges(&quote.text, &quote.spans)),
        text: Some(quote.text),
        r#type: Some(data_message::quote::Type::Normal.into()),
        ..Default::default()
    })
}

fn group_context_for_key(vault: &Vault, key: &[u8; 32]) -> GroupContextV2 {
    let revision = vault
        .group_by_key(*key)
        .ok()
        .flatten()
        .map_or(0, |group| group.revision);
    GroupContextV2 {
        master_key: Some(key.to_vec()),
        revision: Some(revision),
        group_change: None,
    }
}

async fn fetch_picture(
    manager: &mut Signal,
    of: &Peer,
    group_ctx: Option<GroupContextV2>,
) -> Result<Option<Vec<u8>>, Fault> {
    match of {
        Peer::Direct(aci) => {
            let Ok(uuid) = Uuid::parse_str(aci) else {
                return Ok(None);
            };
            let Ok(Some(key)) = manager.store().profile_key(&ServiceId::Aci(Aci::from(uuid))).await else {
                return Ok(None);
            };
            manager.retrieve_profile_avatar_by_uuid(uuid, key).await.map_err(fault)
        }
        Peer::Group(_) => match group_ctx {
            Some(context) => manager.retrieve_group_avatar(context).await.map_err(fault),
            None => Ok(None),
        },
    }
}

/// `ManifestRecord.Identifier.Type.STICKER_PACK`: an installed sticker pack in the Storage Service.
const STICKER_PACK_RECORD_TYPE: i32 = 6;

/// The most this adapter reads of the sealed items behind the sticker pack records in one answer.
/// A record is under 200 bytes, so this holds every pack an account could install and stops
/// anything larger.
const MAX_STICKER_RECORD_BYTES: usize = 256 * 1024;

/// An `InstalledStickerPackRecord` of the Storage Service (`StorageService.proto`). The pinned
/// libsignal-service predates it: its `StorageRecord` has no sticker pack field, so its reader
/// decodes each item into the record types it knows and drops this one.
#[derive(prost::Message)]
struct StickerPackRecord {
    /// 16 bytes.
    #[prost(bytes = "vec", tag = "1")]
    pack_id: Vec<u8>,
    /// 32 bytes; unset on a record that only says the pack was removed.
    #[prost(bytes = "vec", tag = "2")]
    pack_key: Vec<u8>,
    /// Where the other devices show the pack in their picker.
    #[prost(uint32, tag = "3")]
    position: u32,
    /// Non-zero when another device removed the pack.
    #[prost(uint64, tag = "4")]
    deleted_at_timestamp: u64,
}

/// The key of one Storage Service item, named by its identifier in the manifest: from the
/// manifest's key (`record_ikm`) on accounts since 2024-08, and before that from the account's
/// storage key. libsignal-service keeps its own a private function. `None` when it cannot be made.
fn storage_item_key(storage_key: &[u8; 32], raw_id: &[u8], record_ikm: Option<&[u8]>) -> Option<[u8; 32]> {
    use hmac::{Hmac, Mac};

    const ITEM_KEY_INFO_PREFIX: &[u8] = b"20240801_SIGNAL_STORAGE_SERVICE_ITEM_";
    let mut key = [0u8; 32];
    match record_ikm {
        Some(ikm) if !ikm.is_empty() => {
            hkdf::Hkdf::<sha2::Sha256>::new(None, ikm).expand(&[ITEM_KEY_INFO_PREFIX, raw_id].concat(), &mut key).ok()?;
        }
        _ => {
            let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(storage_key).ok()?;
            mac.update(b"Item_");
            mac.update(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, raw_id).as_bytes());
            key = mac.finalize().into_bytes().into();
        }
    }
    Some(key)
}

/// Opens one sealed Storage Service item to the bytes before decoding, which is where the
/// library's reader loses a sticker pack. `None` when the item does not open.
fn open_storage_item(storage_key: &[u8; 32], item: &StorageItem, record_ikm: Option<&[u8]>) -> Option<Vec<u8>> {
    use aes_gcm::aead::Aead;
    use aes_gcm::{Aes256Gcm, Key, KeyInit, Nonce};

    let key = storage_item_key(storage_key, &item.key, record_ikm)?;
    // The item is `iv (12 bytes) || ciphertext || tag` under AES-256-GCM.
    let (iv, sealed) = item.value.split_at_checked(12)?;
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key[..])).decrypt(Nonce::from_slice(iv), sealed).ok()
}

/// Reads the sealed Storage Service items behind `ids` as the server sends them, without decoding
/// them: the library's own reader answers only the records it has decoded. An answer larger than
/// [`MAX_STICKER_RECORD_BYTES`] is refused.
async fn sealed_storage_items(push: &PushService, ids: Vec<Vec<u8>>) -> Result<Vec<StorageItem>, Fault> {
    use presage::libsignal_service::configuration::Endpoint;
    use presage::libsignal_service::push_service::{HttpAuth, HttpAuthOverride};

    // The Storage Service takes a login of its own, fetched with the account's.
    #[derive(serde::Deserialize)]
    struct StorageAuth {
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
    }
    let refused = |err: reqwest::Error| Fault::Net(err.to_string());
    let resp = push
        .request(reqwest::Method::GET, Endpoint::service("/v1/storage/auth"), HttpAuthOverride::NoOverride)
        .map_err(|err| Fault::Net(err.to_string()))?
        .send()
        .await
        .map_err(refused)?;
    if !resp.status().is_success() {
        return Err(Fault::Net(format!("storage auth: {}", resp.status())));
    }
    let auth: StorageAuth = resp.json().await.map_err(refused)?;
    let resp = push
        .request(
            reqwest::Method::PUT,
            Endpoint::storage("/v1/storage/read"),
            HttpAuthOverride::Identified(HttpAuth { username: auth.username, password: auth.password }),
        )
        .map_err(|err| Fault::Net(err.to_string()))?
        .header("Content-Type", "application/x-protobuf")
        .body(prost::Message::encode_to_vec(&ReadOperation { read_key: ids }))
        .send()
        .await
        .map_err(refused)?;
    if !resp.status().is_success() {
        return Err(Fault::Net(format!("storage read: {}", resp.status())));
    }
    let mut bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(refused)?;
        if bytes.len() + chunk.len() > MAX_STICKER_RECORD_BYTES {
            return Err(Fault::Refused("Signal's sticker pack records are larger than expected.".to_owned()));
        }
        bytes.extend_from_slice(&chunk);
    }
    let items: StorageItems = prost::Message::decode(bytes.as_slice()).map_err(|err| Fault::Net(err.to_string()))?;
    Ok(items.items)
}

/// The sticker pack records among `items`, in the order the other devices show them: by
/// `position`, then by pack id. A record that does not open, or that names no pack this client
/// can fetch, is left out. That is the rule Signal's own apps keep: an id of 16 bytes, and a key
/// of 32 unless the pack was removed.
fn sticker_packs_in_items(storage_key: &[u8; 32], items: &[StorageItem], record_ikm: Option<&[u8]>) -> Vec<StorageStickerPack> {
    let mut packs: Vec<(u32, StorageStickerPack)> = items
        .iter()
        .filter_map(|item| {
            let opened = open_storage_item(storage_key, item, record_ikm)?;
            let record: StickerPackRecord = prost::Message::decode(opened.as_slice()).ok()?;
            let removed = record.deleted_at_timestamp != 0;
            if record.pack_id.len() != 16 || (!removed && record.pack_key.len() != 32) {
                return None;
            }
            // A removal keeps no key, whatever it was sealed with.
            let key = if removed { String::new() } else { hex(&record.pack_key) };
            Some((record.position, StorageStickerPack { id: hex(&record.pack_id), key, removed }))
        })
        .collect();
    packs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
    packs.into_iter().map(|(_, pack)| pack).collect()
}

async fn preview_sticker_pack_with(
    vault: &Vault,
    pack_id: &str,
    pack_key: &str,
) -> Result<StickerPackInfo, Fault> {
    use futures::AsyncReadExt;
    use prost::Message as _;

    let key_bytes = unhex(pack_key)
        .filter(|b| b.len() == 32)
        .ok_or_else(|| Fault::Refused("Invalid sticker pack key.".to_owned()))?;
    if pack_id.len() != 32 || !pack_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Fault::Refused("Invalid sticker pack id.".to_owned()));
    }
    let id_lower = pack_id.to_ascii_lowercase();
    let mut push = PushService::new(SignalServers::Production, None, "tinyclient");
    let mut ws = push
        .ws::<presage::libsignal_service::websocket::Unidentified>("/v1/websocket/", "/v1/keepalive", &[], None)
        .await
        .map_err(|err| Fault::Net(err.to_string()))?;
    let mut stream = ws
        .get_sticker_pack_manifest(&id_lower)
        .await
        .map_err(|err| Fault::Net(err.to_string()))?;
    let mut enc = Vec::new();
    stream.read_to_end(&mut enc).await.map_err(|err| Fault::Net(err.to_string()))?;
    let tmp = tempfile::NamedTempFile::new().map_err(|err| Fault::Net(err.to_string()))?;
    super::files::decrypt_sticker_stream(std::io::Cursor::new(&enc), &key_bytes, tmp.path())
        .map_err(Fault::Refused)?;
    let plain = std::fs::read(tmp.path()).map_err(|err| Fault::Net(err.to_string()))?;
    let pack = presage::proto::Pack::decode(plain.as_slice())
        .map_err(|err| Fault::Refused(format!("Invalid sticker pack manifest: {err}")))?;
    let installed = match unhex(&id_lower) {
        Some(id) => vault.sticker_pack(&id).await.ok().flatten().is_some(),
        None => false,
    };
    Ok(StickerPackInfo {
        id: id_lower,
        key: pack_key.to_ascii_lowercase(),
        title: pack.title.unwrap_or_default(),
        author: pack.author.unwrap_or_default(),
        cover_id: pack.cover.and_then(|c| c.id),
        stickers: pack
            .stickers
            .into_iter()
            .filter_map(|s| {
                Some(StickerEntry {
                    id: s.id?,
                    emoji: s.emoji.unwrap_or_default(),
                    content_type: s.content_type.unwrap_or_else(|| "image/webp".to_owned()),
                })
            })
            .collect(),
        installed,
    })
}

async fn download_sticker_cdn(
    pack_id: &str,
    pack_key: &str,
    sticker_id: u32,
    dest: &std::path::Path,
) -> Result<u64, Fault> {
    use futures::AsyncReadExt;

    let key_bytes = unhex(pack_key)
        .filter(|b| b.len() == 32)
        .ok_or_else(|| Fault::Refused("Invalid sticker pack key.".to_owned()))?;
    let id_lower = pack_id.to_ascii_lowercase();
    let mut push = PushService::new(SignalServers::Production, None, "tinyclient");
    let mut ws = push
        .ws::<presage::libsignal_service::websocket::Unidentified>("/v1/websocket/", "/v1/keepalive", &[], None)
        .await
        .map_err(|err| Fault::Net(err.to_string()))?;
    let mut stream = match ws.get_sticker(&id_lower, sticker_id).await {
        Ok(s) => s,
        Err(ServiceError::UnhandledResponseCode { status, .. })
            if matches!(status.as_u16(), 403 | 404 | 410) =>
        {
            return Err(Fault::Refused("No longer available".to_owned()));
        }
        Err(err) => return Err(Fault::Net(err.to_string())),
    };
    let mut enc = Vec::new();
    stream.read_to_end(&mut enc).await.map_err(|err| Fault::Net(err.to_string()))?;
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || {
        super::files::decrypt_sticker_stream(std::io::Cursor::new(&enc), &key_bytes, &dest)
    })
    .await
    .map_err(|err| Fault::Net(err.to_string()))?
    .map_err(Fault::Refused)
}

async fn download_attachment_with(
    credentials: ServiceCredentials,
    pointer: &Pointer,
    dest: &std::path::Path,
) -> Result<u64, Fault> {
    use futures::AsyncReadExt;
    use std::io::Write;

    let proto = proto_pointer_of(pointer).ok_or_else(|| Fault::Refused("No longer available".to_owned()))?;
    let mut push = PushService::new(SignalServers::Production, Some(credentials), "tinyclient");
    let mut stream = match push.get_attachment(&proto).await {
        Ok(s) => s,
        Err(ServiceError::UnhandledResponseCode { status, .. })
            if matches!(status.as_u16(), 403 | 404 | 410) =>
        {
            return Err(Fault::Refused("No longer available".to_owned()));
        }
        Err(ServiceError::SendError { reason })
            if reason.contains("404") || reason.contains("410") || reason.contains("403") =>
        {
            return Err(Fault::Refused("No longer available".to_owned()));
        }
        Err(err) => return Err(Fault::Net(err.to_string())),
    };
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|err| Fault::Net(err.to_string()))?;
    }
    let enc_path = dest.with_extension("sigenc");
    {
        let mut enc_file = protocol::private::create(&enc_path).map_err(|err| Fault::Net(err.to_string()))?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        let cap = super::files::MAX_FILE_BYTES + 1024 * 1024;
        loop {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    total = total.saturating_add(n as u64);
                    if total > cap {
                        drop(enc_file);
                        let _ = std::fs::remove_file(&enc_path);
                        return Err(Fault::Refused("Attachment exceeds Signal's size limit.".to_owned()));
                    }
                    if let Err(err) = enc_file.write_all(&buf[..n]) {
                        drop(enc_file);
                        let _ = std::fs::remove_file(&enc_path);
                        return Err(Fault::Net(err.to_string()));
                    }
                }
                Err(err) => {
                    drop(enc_file);
                    let _ = std::fs::remove_file(&enc_path);
                    return Err(Fault::Net(err.to_string()));
                }
            }
        }
    }
    let key = pointer.key.clone();
    let digest = pointer.digest.clone();
    let size = pointer.size;
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || super::files::decrypt_attachment_file(&enc_path, &key, &digest, size, &dest))
        .await
        .map_err(|err| Fault::Net(err.to_string()))?
        .map_err(Fault::Refused)
}

fn gif_agent() -> ureq::Agent {
    static SHARED: Mutex<Option<(protocol::settings::ProxyConfig, ureq::Agent)>> = Mutex::new(None);
    let cfg = crate::adapters::net::proxy_config();
    let mut guard = crate::hub::lock(&SHARED);
    if let Some((saved, agent)) = guard.as_ref() {
        if *saved == cfg {
            return agent.clone();
        }
    }
    let built: ureq::Agent = crate::adapters::net::apply_proxy(ureq::Agent::config_builder())
        .tls_config(crate::tls::config())
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(10)))
        .max_idle_age(Duration::from_secs(30))
        .user_agent("Signal-Desktop")
        .build()
        .into();
    *guard = Some((cfg, built.clone()));
    built
}

fn signal_proxy_agent(proxy_url: &str) -> Option<ureq::Agent> {
    static SHARED: Mutex<Option<(String, ureq::Agent)>> = Mutex::new(None);
    let mut guard = crate::hub::lock(&SHARED);
    if let Some((saved, agent)) = guard.as_ref() {
        if saved == proxy_url {
            return Some(agent.clone());
        }
    }
    let proxy = ureq::Proxy::new(proxy_url).ok()?;
    let built: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(crate::tls::config())
        .proxy(Some(proxy))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .max_idle_age(Duration::from_secs(30))
        .timeout_global(Some(Duration::from_millis(1500)))
        .user_agent("WhatsApp/2")
        .build()
        .into();
    *guard = Some((proxy_url.to_owned(), built.clone()));
    Some(built)
}

/// Fetches a link preview strictly through Signal's content proxy (`contentproxy.signal.org`,
/// overridable via `TINYCLIENT_SIGNAL_CONTENT_PROXY`). NEVER connects directly to target hosts.
fn fetch_preview_via_signal_proxy(url: &str) -> Option<LinkPreview> {
    use crate::adapters::tiny::preview as og;
    use std::io::Read as _;
    use std::time::Instant;

    const MAX_REDIRECTS: usize = 3;
    const MAX_HTML_BYTES: u64 = 512 * 1024;
    const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
    const DEADLINE: Duration = Duration::from_millis(1500);

    og::validate_https_url(url).ok()?;
    let proxy_url = std::env::var("TINYCLIENT_SIGNAL_CONTENT_PROXY")
        .unwrap_or_else(|_| "https://contentproxy.signal.org:443".to_owned());
    let agent = signal_proxy_agent(proxy_url.trim())?;
    let deadline = Instant::now() + DEADLINE;

    let fetch = |start: &str, max_bytes: u64| -> Option<(String, String, Vec<u8>)> {
        let mut current = start.to_owned();
        for hop in 0..=MAX_REDIRECTS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            og::validate_https_url(&current).ok()?;
            let resp = agent
                .get(&current)
                .config()
                .timeout_global(Some(remaining))
                .build()
                .header("Accept", "text/html,application/xhtml+xml,image/*;q=0.8,*/*;q=0.1")
                .call()
                .ok()?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    return None;
                }
                let loc = resp.headers().get("location").and_then(|v| v.to_str().ok())?;
                current = og::resolve_redirect(&current, loc)?;
                continue;
            }
            if !(200..300).contains(&status) {
                return None;
            }
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let mut buf = Vec::new();
            resp.into_body().into_reader().take(max_bytes).read_to_end(&mut buf).ok()?;
            return Some((current, content_type, buf));
        }
        None
    };

    let (final_url, content_type, html_bytes) = fetch(url, MAX_HTML_BYTES)?;
    if !content_type.is_empty()
        && !content_type.contains("text/html")
        && !content_type.contains("application/xhtml")
    {
        return None;
    }
    let html = String::from_utf8_lossy(&html_bytes);
    let parsed = og::parse_html_metadata(&html, url)?;
    let mut image = None;
    let mut image_width = 0;
    let mut image_height = 0;
    if let Some(img_ref) = parsed.image_url {
        if let Some(resolved) = og::resolve_redirect(&final_url, &img_ref) {
            if let Some((_, _, img_bytes)) = fetch(&resolved, MAX_IMAGE_BYTES) {
                if let Some(reencoded) = og::reencode_preview_image(&img_bytes) {
                    image_width = reencoded.width;
                    image_height = reencoded.height;
                    image = Some(reencoded.jpeg);
                }
            }
        }
    }
    if parsed.title.is_empty() && parsed.description.is_empty() && image.is_none() {
        return None;
    }
    Some(LinkPreview {
        url: url.to_owned(),
        title: parsed.title,
        description: parsed.description,
        date: 0,
        image,
        image_width,
        image_height,
    })
}

/// Metadata returned by Signal's `GET /v1/devices/transfer_archive` endpoint once the primary
/// phone finishes uploading the encrypted linked-device history archive (or declines/errors).
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransferArchiveResponse {
    #[serde(default)]
    cdn: Option<u32>,
    #[serde(default)]
    cdn_number: Option<u32>,
    #[serde(default)]
    cdn_key: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Long-polls Signal's `/v1/devices/transfer_archive` endpoint and streams the encrypted history
/// archive from Signal's CDN to a private temporary file on disk.
struct RealHistoryTransfer {
    credentials: ServiceCredentials,
    ephemeral_key: [u8; 32],
    aci: String,
}

impl RealHistoryTransfer {
    fn new(credentials: ServiceCredentials, ephemeral_key: [u8; 32], aci: String) -> Self {
        Self { credentials, ephemeral_key, aci }
    }

    async fn poll_and_download(
        &self,
        on_progress: &dyn Fn(TransferProgress),
        skip: &AtomicBool,
    ) -> TransferOutcome {
        use futures::StreamExt as _;
        use presage::libsignal_service::configuration::Endpoint;
        use presage::libsignal_service::push_service::{HttpAuth, HttpAuthOverride};
        use std::io::Write as _;

        let Some(password) = self.credentials.password.clone() else {
            return TransferOutcome::Failed("Missing Signal credentials for history transfer.".into());
        };
        let http_auth = HttpAuth {
            username: self.credentials.phonenumber.to_string(),
            password,
        };
        let push = PushService::new(SignalServers::Production, Some(self.credentials.clone()), "tinyclient");
        let deadline = std::time::Instant::now() + Duration::from_secs(300);

        on_progress(TransferProgress::Waiting);

        let (cdn, cdn_key) = loop {
            if skip.load(Ordering::Relaxed) {
                return TransferOutcome::Skipped;
            }
            if std::time::Instant::now() >= deadline {
                return TransferOutcome::Expired(
                    "Timed out waiting for your phone to send message history.".into(),
                );
            }
            let req = match push.request(
                reqwest::Method::GET,
                Endpoint::service("/v1/devices/transfer_archive"),
                HttpAuthOverride::Identified(http_auth.clone()),
            ) {
                Ok(r) => r,
                Err(err) => return TransferOutcome::Failed(err.to_string()),
            };
            let resp = match req.send().await {
                Ok(r) => r,
                Err(err) => return TransferOutcome::Failed(format!("Could not reach Signal: {err}")),
            };
            let status = resp.status().as_u16();
            match status {
                202 | 204 => {
                    for _ in 0..8 {
                        if skip.load(Ordering::Relaxed) {
                            return TransferOutcome::Skipped;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    continue;
                }
                404 | 410 => {
                    return TransferOutcome::Expired(
                        "The message history transfer window expired on Signal's servers.".into(),
                    );
                }
                409 | 412 => {
                    return TransferOutcome::Declined(
                        "Your phone chose not to transfer message history.".into(),
                    );
                }
                200 => {
                    let body: TransferArchiveResponse = match resp.json().await {
                        Ok(b) => b,
                        Err(err) => {
                            return TransferOutcome::Failed(format!(
                                "Unreadable transfer archive response: {err}"
                            ));
                        }
                    };
                    if let Some(err) = body.error.as_deref().filter(|e| !e.is_empty()) {
                        let lower = err.to_ascii_lowercase();
                        if lower.contains("decline") || lower.contains("skip") || lower.contains("continue_without") {
                            return TransferOutcome::Declined(
                                "Your phone chose not to transfer message history.".into(),
                            );
                        }
                        if lower.contains("expir") || lower.contains("timeout") {
                            return TransferOutcome::Expired(
                                "The message history transfer archive expired.".into(),
                            );
                        }
                        return TransferOutcome::Failed(format!("Signal reported transfer error: {err}"));
                    }
                    let cdn = body.cdn.or(body.cdn_number).unwrap_or(3);
                    match body.cdn_key.filter(|k| !k.is_empty()) {
                        Some(key) => break (cdn, key),
                        None => {
                            return TransferOutcome::Declined(
                                "No message history archive was provided by your phone.".into(),
                            );
                        }
                    }
                }
                other => {
                    return TransferOutcome::Failed(format!(
                        "Signal returned HTTP {other} while waiting for history transfer."
                    ));
                }
            }
        };

        // Stream the encrypted archive from Signal CDN straight to disk.
        let mut resp = None;
        for path in [format!("attachments/{cdn_key}"), format!("backups/{cdn_key}")] {
            let req = match push.request(
                reqwest::Method::GET,
                Endpoint::cdn(cdn, path),
                HttpAuthOverride::Unidentified,
            ) {
                Ok(r) => r,
                Err(err) => return TransferOutcome::Failed(err.to_string()),
            };
            match req.send().await {
                Ok(r) if r.status().is_success() => {
                    resp = Some(r);
                    break;
                }
                Ok(r) if matches!(r.status().as_u16(), 404 | 410) => continue,
                Ok(r) => {
                    return TransferOutcome::Failed(format!(
                        "Signal CDN returned HTTP {} downloading history archive.",
                        r.status().as_u16()
                    ));
                }
                Err(err) => return TransferOutcome::Failed(format!("CDN download failed: {err}")),
            }
        }
        let Some(resp) = resp else {
            return TransferOutcome::Expired(
                "The history transfer archive expired on Signal's CDN before download finished.".into(),
            );
        };
        let total_hint = resp.content_length().unwrap_or(0);
        let dest = protocol::support_dir()
            .join("signal")
            .join(format!("transfer-{}.enc", self.aci));
        if let Some(parent) = dest.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                return TransferOutcome::Failed(err.to_string());
            }
        }
        let mut file = match protocol::private::create(&dest) {
            Ok(f) => f,
            Err(err) => return TransferOutcome::Failed(err.to_string()),
        };
        let mut downloaded = 0u64;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            if skip.load(Ordering::Relaxed) {
                drop(file);
                let _ = std::fs::remove_file(&dest);
                return TransferOutcome::Skipped;
            }
            let bytes = match chunk {
                Ok(b) => b,
                Err(err) => {
                    drop(file);
                    let _ = std::fs::remove_file(&dest);
                    return TransferOutcome::Failed(format!("Transfer archive stream interrupted: {err}"));
                }
            };
            if let Err(err) = file.write_all(&bytes) {
                drop(file);
                let _ = std::fs::remove_file(&dest);
                return TransferOutcome::Failed(err.to_string());
            }
            downloaded = downloaded.saturating_add(bytes.len() as u64);
            on_progress(TransferProgress::Downloading {
                downloaded_bytes: downloaded,
                total_bytes: total_hint.max(downloaded),
            });
        }
        TransferOutcome::Ready {
            path: dest,
            ephemeral_key: self.ephemeral_key,
            total_bytes: downloaded,
        }
    }
}

impl HistoryTransfer for RealHistoryTransfer {
    fn fetch(
        self: Box<Self>,
        on_progress: &dyn Fn(TransferProgress),
        skip: Arc<AtomicBool>,
    ) -> TransferOutcome {
        let Ok(rt) = runtime() else {
            return TransferOutcome::Failed("Could not start Signal transfer runtime.".into());
        };
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, self.poll_and_download(on_progress, &skip))
    }
}

/// Links this computer to an account, as Signal Desktop is linked.
pub struct RealLinker;

impl Linker for RealLinker {
    fn link(self: Box<Self>, device: &str, show: &dyn Fn(String), cancelled: Arc<AtomicBool>) -> Result<Linked, Fault> {
        let key = vault::new_key().map_err(Fault::Net)?;
        let pending = vault::path_of(&format!("linking-{}", hex(&key[..6])));
        vault::remove(&pending);
        let store = Vault::open(&pending, &key).map_err(Fault::Net)?;
        let runtime = runtime().map_err(Fault::Net)?;
        let local = tokio::task::LocalSet::new();
        let (shown_tx, shown_rx) = futures::channel::oneshot::channel();
        let linked = local.block_on(&runtime, async {
            let link = Manager::link_secondary_device(store.clone(), SignalServers::Production, device.to_owned(), shown_tx);
            let show_link = async {
                if let Ok(mut url) = shown_rx.await {
                    // Advertise linked-device history transfer capability in the linking URI.
                    if !url.query_pairs().any(|(k, _)| k == "capabilities") {
                        url.query_pairs_mut().append_pair("capabilities", "transfer");
                    }
                    show(url.to_string());
                }
                futures::future::pending::<()>().await
            };
            let watch = async {
                while !cancelled.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            };
            tokio::select! {
                linked = link => Some(linked),
                _ = show_link => None,
                _ = watch => None,
            }
        });
        let mut manager = match linked {
            Some(Ok(manager)) => manager,
            Some(Err(err)) => {
                drop(store);
                vault::remove(&pending);
                return Err(fault(err));
            }
            None => {
                drop(store);
                vault::remove(&pending);
                return Err(Fault::Net("cancelled".into()));
            }
        };
        let aci = manager.registration_data().service_ids.aci.to_string();
        let name = local.block_on(&runtime, own_name(&mut manager)).unwrap_or_default();
        let transfer_creds = {
            let data = manager.registration_data();
            store.password().and_then(|password| {
                (&data.phone_number).try_into_e164().ok().map(|phonenumber| ServiceCredentials {
                    aci: Some(data.service_ids.aci),
                    pni: Some(data.service_ids.pni),
                    phonenumber,
                    password: Some(password),
                    device_id: Some(manager.device_id()),
                })
            })
        };
        // Closed before the user saw it finish: undone, never left on the account.
        if cancelled.load(Ordering::Relaxed) {
            let (ready_tx, _) = async_mpsc::unbounded_channel();
            let mut session = Session { manager, vault: store.clone(), me: aci, events: channel().0, names: HashMap::new(), groups: HashMap::new(), known: GroupRevisions::default(), send_rule_settled: HashSet::new(), blocked_acis: HashSet::new(), blocked_groups: HashSet::new(), blocked_numbers: HashSet::new(), blocked_known: false, ready_sends: ready_tx };
            let _ = local.block_on(&runtime, session.unlink());
            drop(session);
            vault::remove(&pending);
            return Err(Fault::Net("cancelled".into()));
        }
        drop(manager);
        drop(store);
        let home = vault::path_of(&aci);
        vault::remove(&home);
        std::fs::rename(&pending, &home).map_err(|err| Fault::Net(err.to_string()))?;
        let saved = Saved { aci: aci.clone(), name, vault: hex(&key) };
        let session = serde_json::to_string(&saved).map_err(|err| Fault::Net(err.to_string()))?;
        // Pinned presage rev 9e1f0b8d / libsignal-service-rs f449930 decodes
        // `ProvisionMessage.ephemeral_backup_key` in protobuf but does not yet surface it on
        // `NewDeviceRegistration`. Once upstream exposes it, wiring `Some(ephemeral_key)` here
        // activates `RealHistoryTransfer` automatically without changing the rest of the pipeline.
        let ephemeral_backup_key: Option<[u8; 32]> = None;
        let transfer: Option<Box<dyn HistoryTransfer>> = ephemeral_backup_key
            .zip(transfer_creds)
            .map(|(k, creds)| Box::new(RealHistoryTransfer::new(creds, k, aci)) as Box<dyn HistoryTransfer>);
        Ok(Linked { session, transfer })
    }
}

/// The lab's signal-payment-labels driver: the words of a payment and a gift badge, read off the
/// proto the way the wire carries them. A build without this stays up, so the driver fails.
pub fn prove_payment_labels() -> Result<(), String> {
    let mut message = DataMessage::default();
    message.payment = Some(data_message::Payment {
        item: Some(data_message::payment::Item::Notification(data_message::payment::Notification {
            note: Some("for coffee".to_owned()),
            transaction: None,
        })),
    });
    let payment = message.payment.as_ref().ok_or("the payment did not stay set")?;
    let said = payment_label(payment_note(payment));
    if said != "Payment · open Signal on your phone — for coffee" {
        return Err(format!("a payment with a note is labelled {said:?}"));
    }

    let mut message = DataMessage::default();
    message.payment = Some(data_message::Payment {
        item: Some(data_message::payment::Item::Notification(data_message::payment::Notification {
            note: None,
            transaction: None,
        })),
    });
    let payment = message.payment.as_ref().ok_or("the bare payment did not stay set")?;
    let said = payment_label(payment_note(payment));
    if said != "Payment · open Signal on your phone" {
        return Err(format!("a payment without a note is labelled {said:?}"));
    }

    let mut message = DataMessage::default();
    message.gift_badge = Some(data_message::GiftBadge { receipt_credential_presentation: Some(vec![0xde, 0xad]) });
    if message.gift_badge.is_none() {
        return Err("the gift badge did not stay set".into());
    }
    let said = gift_badge_label();
    if said != "Gift badge · open Signal on your phone to redeem" {
        return Err(format!("a gift badge is labelled {said:?}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_text_is_read_whole_only_when_it_continues_its_body() {
        assert_eq!(whole_text("Dear all", b"Dear all, and the rest".to_vec()).as_deref(), Some("Dear all, and the rest"));
        assert_eq!(whole_text("Dear all", b"something else".to_vec()), None);
        assert_eq!(whole_text("Dear all", vec![0xff, 0xfe]), None);
    }

    #[test]
    fn ids_sent_only_as_bytes_are_read() {
        let aci = "9d0652a3-dcc3-4d11-975f-74d61598733f";
        let raw = aci_raw(aci);
        // A message typed on the phone names its chat only in bytes; unread, it files under Note to Self.
        let sent = sync_message::Sent { destination_service_id_binary: raw.clone(), ..Default::default() };
        assert_eq!(sent_to(&sent).as_deref(), Some(aci));
        let reaction = data_message::Reaction { target_author_aci_binary: raw.clone(), ..Default::default() };
        assert_eq!(aci_text(reaction.parse_target_author_aci()), aci);
        let quote = data_message::Quote { author_aci_binary: raw.clone(), ..Default::default() };
        assert_eq!(aci_text(quote.parse_author_aci()), aci);
        let read = sync_message::Read { sender_aci_binary: raw, ..Default::default() };
        assert_eq!(aci_text(read.parse_sender_aci()), aci);
    }

    #[test]
    fn a_block_list_names_each_person_in_bytes_and_keeps_numbers_and_groups() {
        let aci = "9d0652a3-dcc3-4d11-975f-74d61598733f";
        let list = blocked_list(
            &HashSet::from([aci.to_owned()]),
            &HashSet::from(["0a0b".to_owned()]),
            &HashSet::from(["+15550100".to_owned()]),
        );
        assert_eq!(list.acis, vec![aci.to_owned()]);
        assert_eq!(list.acis_binary, vec![Uuid::parse_str(aci).unwrap().as_bytes().to_vec()]);
        assert_eq!(list.group_ids, vec![vec![0x0a, 0x0b]]);
        assert_eq!(list.numbers, vec!["+15550100".to_owned()]);
    }

    /// A payment as the wire carries it: the sender's note beside a receipt no wallet here opens.
    fn payment(note: Option<&str>) -> DataMessage {
        let mut message = DataMessage::default();
        message.payment = Some(data_message::Payment {
            item: Some(data_message::payment::Item::Notification(data_message::payment::Notification {
                note: note.map(str::to_owned),
                transaction: Some(data_message::payment::notification::Transaction::MobileCoin(
                    data_message::payment::notification::MobileCoin { receipt: Some(vec![0xde, 0xad]) },
                )),
            })),
        });
        message
    }

    fn gift_badge() -> DataMessage {
        let mut message = DataMessage::default();
        message.gift_badge = Some(data_message::GiftBadge { receipt_credential_presentation: Some(vec![0xbe, 0xef]) });
        message
    }

    #[test]
    fn a_payment_names_where_it_is_acting_and_shows_its_note() {
        // The note is the one readable field; the amount stays unread in its encrypted receipt.
        let with_note = payment(Some("for coffee"));
        let paid = with_note.payment.as_ref().unwrap();
        assert_eq!(payment_label(payment_note(paid)), "Payment · open Signal on your phone — for coffee");

        // No note, no dash: the words stand alone.
        let bare = payment(None);
        let paid = bare.payment.as_ref().unwrap();
        assert_eq!(payment_label(payment_note(paid)), "Payment · open Signal on your phone");

        // A payments-activation request is a payment too, and carries no note.
        let mut activation = DataMessage::default();
        activation.payment = Some(data_message::Payment {
            item: Some(data_message::payment::Item::Activation(data_message::payment::Activation {
                r#type: Some(data_message::payment::activation::Type::Request as i32),
            })),
        });
        let paid = activation.payment.as_ref().unwrap();
        assert_eq!(payment_label(payment_note(paid)), "Payment · open Signal on your phone");
    }

    #[test]
    fn a_gift_badge_says_where_it_is_redeemed() {
        // The presentation is opaque bytes here; redeeming is the phone's work and the words say so.
        let badge = gift_badge();
        assert!(badge.gift_badge.is_some());
        assert_eq!(gift_badge_label(), "Gift badge · open Signal on your phone to redeem");
    }

    /// A view-once message as the wire carries it: the flag, usually one attachment with its
    /// content type, and no caption.
    fn view_once(content_type: Option<&str>) -> DataMessage {
        let mut message = DataMessage::default();
        message.is_view_once = Some(true);
        if let Some(kind) = content_type {
            message.attachments.push(presage::proto::AttachmentPointer { content_type: Some(kind.to_owned()), ..Default::default() });
        }
        message
    }

    fn photo() -> DataMessage {
        let mut message = DataMessage::default();
        message.attachments.push(presage::proto::AttachmentPointer { content_type: Some("image/jpeg".to_owned()), ..Default::default() });
        message
    }

    #[test]
    fn a_view_once_photo_is_not_promised_as_a_photo() {
        // The attachment branch used to name it "Photo": a row that opens to nothing and tells
        // nobody why.
        assert_eq!(unsupported_label(&view_once(Some("image/jpeg"))).as_deref(), Some("View-once photo · open it on your phone"));
        assert_eq!(unsupported_label(&view_once(Some("video/mp4"))).as_deref(), Some("View-once video · open it on your phone"));
        assert_eq!(unsupported_label(&view_once(None)).as_deref(), Some("View-once media · open it on your phone"));

        // Without the flag a photo stays a photo, and an explicit false is no view-once.
        assert_eq!(unsupported_label(&photo()).as_deref(), Some("Photo"));
        let mut plain = photo();
        plain.is_view_once = Some(false);
        assert_eq!(unsupported_label(&plain).as_deref(), Some("Photo"));
    }

    /// A message whose text is too long for one message: 2 KB in the body, the whole text as a
    /// plain-text pointer.
    fn long() -> DataMessage {
        let mut message = DataMessage::default();
        message.body = Some("x".repeat(2_048));
        message.attachments.push(Default::default());
        if let Some(attachment) = message.attachments.last_mut() {
            attachment.content_type = Some(LONG_TEXT.to_owned());
        }
        message
    }

    fn with_attachment(kind: &str) -> DataMessage {
        let mut message = DataMessage::default();
        message.attachments.push(Default::default());
        if let Some(attachment) = message.attachments.last_mut() {
            attachment.content_type = Some(kind.to_owned());
        }
        message
    }

    #[test]
    fn a_long_text_is_the_message_not_a_file() {
        let body = "x".repeat(2_048);
        assert_eq!(unsupported_label(&long()), None);
        assert_eq!(words(&long()), format!("{body}{CONTINUES}"));
        // A file of no kind the window draws keeps its name, and so does everything else.
        assert_eq!(unsupported_label(&with_attachment("application/pdf")).as_deref(), Some("File"));
        assert_eq!(unsupported_label(&with_attachment("image/jpeg")).as_deref(), Some("Photo"));
        assert_eq!(unsupported_label(&with_attachment("video/mp4")).as_deref(), Some("Video"));
        assert_eq!(unsupported_label(&with_attachment("audio/ogg")).as_deref(), Some("Audio"));
        let mut sticker = DataMessage::default();
        sticker.sticker = Some(Default::default());
        assert_eq!(unsupported_label(&sticker).as_deref(), Some("Sticker"));
        assert_eq!(unsupported_label(&DataMessage::default()), None);
        assert_eq!(words(&DataMessage::default()), String::new());
    }

    #[test]
    fn a_long_text_is_found_wherever_it_sits() {
        // A long caption from an app that lists its picture first: the text is still the text,
        // and the message is not named after its picture.
        let long = with_attachment(LONG_TEXT).attachments.remove(0);
        let mut beside = photo();
        beside.attachments.push(long);
        assert!(long_text(&beside));
        assert_eq!(unsupported_label(&beside), None);
    }

    #[test]
    fn the_lab_driver_holds_both_ends_of_a_long_text() {
        // What it checks is the receive rule above and the send rule `wire.rs` tests on its own.
        assert_eq!(prove_long_text(), Ok(()));
    }

    #[test]
    fn group_context_for_key_reads_single_group_without_scanning_other_groups() {
        let path = std::env::temp_dir().join(format!("tinyclient-real-group-lookup-{}.state", std::process::id()));
        vault::remove(&path);
        let vault = Vault::open(&path, &vault::new_key().unwrap()).unwrap();
        let target_key = [0x42u8; 32];
        let broken_key = [0x99u8; 32];
        let group = Group {
            title: "Team".into(),
            avatar: String::new(),
            disappearing_messages_timer: None,
            access_control: None,
            revision: 7,
            members: Vec::new(),
            pending_members: Vec::new(),
            requesting_members: Vec::new(),
            invite_link_password: Vec::new(),
            description: None,
        };
        let encoded = serde_json::to_vec(&group).unwrap();
        vault.put(&format!("group.{}", hex(&target_key)), &encoded).unwrap();
        // Plant an unreadable unrelated group row; a full `group_keys()` scan fails on it.
        vault.put(&format!("group.{}", hex(&broken_key)), b"not-valid-json").unwrap();
        assert!(vault.group_keys().is_err(), "full scan must fail on the corrupt sibling row");

        let ctx = group_context_for_key(&vault, &target_key);
        assert_eq!(ctx.master_key.as_deref(), Some(&target_key[..]));
        assert_eq!(ctx.revision, Some(7));
        vault::remove(&path);
    }

    /// A group as presage reads it back from the vault.
    fn stored_group() -> Group {
        Group {
            title: "Team".into(),
            avatar: String::new(),
            disappearing_messages_timer: None,
            access_control: None,
            revision: 7,
            members: Vec::new(),
            pending_members: Vec::new(),
            requesting_members: Vec::new(),
            invite_link_password: Vec::new(),
            description: Some("Tuesdays".into()),
        }
    }

    #[test]
    fn a_group_is_asked_once_a_connection_who_may_send_in_it() {
        use SendRuleStep::{Failed, Read, Settled, Tell};
        // Nothing stored says who may send, and Signal was not asked for this group: read it once.
        assert_eq!(send_rule_step(false, None, None), Read);
        // The stored group says, admins only or open to all: Signal is not asked.
        assert_eq!(send_rule_step(false, Some(true), None), Settled);
        assert_eq!(send_rule_step(false, Some(false), None), Settled);
        // Asked once already, whatever that answered: a group Signal fails or refuses costs no
        // websocket, authorization and GET on every message after.
        assert_eq!(send_rule_step(true, None, None), Settled);

        // A group that was read is told whole, with who may send as the vault says since.
        assert_eq!(send_rule_step(false, Some(true), Some(GroupRead::Group(stored_group()))), Tell);
        assert_eq!(send_rule_step(false, Some(false), Some(GroupRead::Group(stored_group()))), Tell);
        // Not a member: nothing new is said of the group.
        assert_eq!(send_rule_step(false, None, Some(GroupRead::NotMember)), Settled);
        // A failed read is handed back to be said in the log, not turned into "open to all".
        let fault = Fault::Net("group fetch: 503".into());
        assert_eq!(send_rule_step(false, None, Some(GroupRead::Failed(fault.clone()))), Failed(fault));
    }

    #[test]
    fn cancelled_send_reply_marks_closed_to_prevent_ghost_send() {
        let (reply, rx, closed) = SendReply::channel();
        assert!(!reply.is_closed());
        closed.store(true, Ordering::Release);
        drop(rx);
        assert!(reply.is_closed());
    }

    /// A file as a send carries it.
    fn file() -> super::super::wire::File {
        super::super::wire::File {
            name: "photo.jpg".to_owned(),
            mime: "image/jpeg".to_owned(),
            bytes: vec![0xff, 0xd8, 0xff],
            width: 0,
            height: 0,
            thumb: Vec::new(),
            blurhash: None,
            gif: false,
            voice: false,
        }
    }

    /// Files, with no caption.
    fn files() -> Body {
        Body::Files { text: String::new(), quote: None, ranges: Vec::new(), files: vec![file()], timer: Timer::default() }
    }

    /// A message's text, with the previews a link leaves beside it.
    fn text(text: &str, previews: Vec<LinkPreview>) -> Body {
        Body::Text { text: text.to_owned(), quote: None, ranges: Vec::new(), timer: Timer::default(), previews }
    }

    /// An edit of the message sent at 1, to say `text`.
    fn edit(text: &str) -> Body {
        Body::Edit { target: 1, text: text.to_owned(), ranges: Vec::new(), timer: Timer::default() }
    }

    /// A link preview, with a picture or without one.
    fn preview(image: Option<Vec<u8>>) -> LinkPreview {
        LinkPreview { url: "https://example.com/".to_owned(), image, ..LinkPreview::default() }
    }

    /// A sticker of an installed pack, with `bytes` or with none.
    fn sticker(bytes: Vec<u8>) -> Body {
        Body::Sticker {
            pack_id: "0123456789abcdef0123456789abcdef".to_owned(),
            pack_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
            sticker_id: 7,
            emoji: "frog".to_owned(),
            bytes,
            content_type: "image/webp".to_owned(),
            quote: None,
            timer: Timer::default(),
        }
    }

    /// A sticker as a message carries it once its bytes are on Signal.
    fn uploaded_sticker() -> data_message::Sticker {
        data_message::Sticker {
            pack_id: Some(vec![0x11; 16]),
            pack_key: Some(vec![0x22; 32]),
            sticker_id: Some(7),
            data: Some(presage::proto::AttachmentPointer { content_type: Some("image/webp".to_owned()), ..Default::default() }),
            emoji: Some("frog".to_owned()),
        }
    }

    #[test]
    fn a_send_that_uploads_takes_a_spawned_arm_of_the_wire_loop() {
        let long_text = "x".repeat(2_049);
        assert_eq!(road_of(&files()), Road::Spawned);
        assert_eq!(road_of(&text(&long_text, vec![])), Road::Spawned);
        assert_eq!(road_of(&text("Dear all", vec![preview(Some(vec![0xff, 0xd8]))])), Road::Spawned);
        assert_eq!(road_of(&edit(&long_text)), Road::Spawned);
        assert_eq!(road_of(&sticker(vec![0x52, 0x49, 0x46, 0x46])), Road::Spawned);
    }

    #[test]
    fn a_send_that_uploads_nothing_stays_on_the_wire_loop() {
        let aci = "9d0652a3-dcc3-4d11-975f-74d61598733f";
        // A text that fits a body: with no preview, and with previews that carry no picture.
        assert_eq!(road_of(&text("Dear all", vec![])), Road::Inline);
        assert_eq!(road_of(&text("Dear all", vec![preview(None), preview(Some(Vec::new()))])), Road::Inline);
        assert_eq!(road_of(&edit("Dear all")), Road::Inline);
        // A sticker with no bytes.
        assert_eq!(road_of(&sticker(Vec::new())), Road::Inline);
        // Everything else `Body` has.
        assert_eq!(road_of(&Body::React { author: aci.to_owned(), target: 1, emoji: "thumbsup".to_owned(), remove: false }), Road::Inline);
        assert_eq!(road_of(&Body::Delete { target: 1 }), Road::Inline);
        assert_eq!(road_of(&Body::Timer { timer: Timer::default() }), Road::Inline);
        assert_eq!(road_of(&Body::DeleteForMe { author: aci.to_owned(), target: 1 }), Road::Inline);
        assert_eq!(
            road_of(&Body::Poll { question: "Noon or one?".to_owned(), options: vec!["Noon".to_owned(), "One".to_owned()], multiple: false, timer: Timer::default() }),
            Road::Inline
        );
        assert_eq!(road_of(&Body::PollVote { author: aci.to_owned(), target: 1, indexes: vec![0], serial: 1 }), Road::Inline);
        assert_eq!(road_of(&Body::PollEnd { target: 1 }), Road::Inline);
        assert_eq!(road_of(&Body::Contact { contact: protocol::SharedContact::default(), timer: Timer::default() }), Road::Inline);
        assert_eq!(road_of(&Body::Pin { author: aci.to_owned(), target: 1, duration_secs: None }), Road::Inline);
        assert_eq!(road_of(&Body::Unpin { author: aci.to_owned(), target: 1 }), Road::Inline);
        assert_eq!(
            road_of(&Body::StoryReply { story_author: aci.to_owned(), story_sent: 1, text: "Nice".to_owned(), ranges: Vec::new(), timer: Timer::default() }),
            Road::Inline
        );
        assert_eq!(road_of(&Body::StoryReact { story_author: aci.to_owned(), story_sent: 1, emoji: "thumbsup".to_owned(), remove: false }), Road::Inline);
        // A story with text only. One with a photo uploads it on the loop, as a sticker did
        // before: nothing passes a file today, and #1144 has it.
        assert_eq!(
            road_of(&Body::PostStory { recipients: vec![aci.to_owned()], group_id: None, text: Some(StoryText::default()), file: None, allows_replies: false }),
            Road::Inline
        );
        assert_eq!(road_of(&Body::Call(CallSignal::Busy { id: 1 })), Road::Inline);
        assert_eq!(road_of(&Body::GroupCallUpdate { era_id: None }), Road::Inline);
    }

    #[test]
    fn the_wait_follows_the_road() {
        let long_text = "x".repeat(2_049);
        // What uploads waits for an upload, whatever kind of send it is.
        assert_eq!(wait_for(&files()), SEND_UPLOAD_TIMEOUT);
        assert_eq!(wait_for(&text(&long_text, vec![])), SEND_UPLOAD_TIMEOUT);
        assert_eq!(wait_for(&text("Dear all", vec![preview(Some(vec![0xff, 0xd8]))])), SEND_UPLOAD_TIMEOUT);
        assert_eq!(wait_for(&edit(&long_text)), SEND_UPLOAD_TIMEOUT);
        assert_eq!(wait_for(&sticker(vec![0x52, 0x49, 0x46, 0x46])), SEND_UPLOAD_TIMEOUT);
        // The rest waits for an answer, and no longer.
        assert_eq!(wait_for(&text("Dear all", vec![])), ANSWER);
        assert_eq!(wait_for(&edit("Dear all")), ANSWER);
        assert_eq!(wait_for(&sticker(Vec::new())), ANSWER);
    }

    #[test]
    fn a_sticker_message_is_its_sticker_and_what_every_message_carries_and_nothing_else() {
        let at: u64 = 1_700_000_000_000;
        let group_v2 = GroupContextV2 { master_key: Some(vec![0x33; 32]), revision: Some(4), group_change: None };
        let ContentBody::DataMessage(message) = sticker_message(uploaded_sticker(), None, Timer { seconds: 60, version: 2 }, Some(group_v2.clone()), at) else {
            panic!("a sticker goes as a data message");
        };
        let mut expected = DataMessage::default();
        expected.sticker = Some(uploaded_sticker());
        expected.timestamp = Some(at);
        expected.group_v2 = Some(group_v2);
        expected.expire_timer = Some(60);
        expected.expire_timer_version = Some(2);
        assert_eq!(message, expected);

        // The message it answers is quoted on it; with no timer and no group, neither is on it.
        let quote = Quote { sent: 5, author: "9d0652a3-dcc3-4d11-975f-74d61598733f".to_owned(), text: "See this".to_owned(), ..Quote::default() };
        let ContentBody::DataMessage(answer) = sticker_message(uploaded_sticker(), Some(quote), Timer::default(), None, at) else {
            panic!("a sticker goes as a data message");
        };
        let quote = answer.quote.expect("the message answered is quoted");
        assert_eq!((quote.id, quote.text, quote.author_aci), (Some(5), Some("See this".to_owned()), Some("9d0652a3-dcc3-4d11-975f-74d61598733f".to_owned())));
        assert_eq!(answer.sticker, Some(uploaded_sticker()));
        assert_eq!((answer.group_v2, answer.expire_timer, answer.expire_timer_version), (None, None, None));
    }

    /// Seals `plain` the way the Storage Service keeps an item: `iv (12 bytes) || ciphertext || tag`.
    fn sealed(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Key, Nonce};

        let iv = [7u8; 12];
        let ciphertext = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key[..]))
            .encrypt(Nonce::from_slice(&iv[..]), plain)
            .expect("AES-256-GCM seals");
        let mut value = iv.to_vec();
        value.extend_from_slice(&ciphertext);
        value
    }

    #[test]
    fn a_storage_item_opens_as_the_library_sealed_it() {
        use presage::proto::{storage_record, GroupV2Record, StorageRecord};

        // The library derives an item's key itself and keeps that private. An item it seals has to
        // open here to the same record, on an account with a manifest key and on an older one.
        let storage_key = StorageServiceKey { inner: [9u8; 32] };
        let ikm = [4u8; 32];
        let record = StorageRecord {
            record: Some(storage_record::Record::GroupV2(GroupV2Record { master_key: vec![5; 32], ..Default::default() })),
        };
        for ikm in [None, Some(ikm.as_slice())] {
            let item = StorageService::encrypt_item(&storage_key, vec![0xab; 16], &record, ikm);
            let opened = open_storage_item(&storage_key.inner, &item, ikm).expect("the sealed item opens");
            let decoded: StorageRecord = <StorageRecord as prost::Message>::decode(opened.as_slice()).unwrap();
            assert!(decoded == record, "another record came out");

            // Another item's identifier does not open it. On an account with no manifest key the
            // item is keyed by the account's storage key, so another account's does not open it.
            let mut renamed = item.clone();
            renamed.key = vec![0xac; 16];
            assert!(open_storage_item(&storage_key.inner, &renamed, ikm).is_none());
            if ikm.is_none() {
                let stranger = StorageServiceKey { inner: [8u8; 32] };
                assert!(open_storage_item(&stranger.inner, &item, ikm).is_none());
            }
        }
        // An item shorter than its iv is not opened.
        let item = StorageService::encrypt_item(&storage_key, vec![0xab; 16], &record, None);
        for cut in 0..12 {
            let mut short = item.clone();
            short.value.truncate(cut);
            assert!(open_storage_item(&storage_key.inner, &short, None).is_none());
        }
    }

    #[test]
    fn sticker_pack_records_are_read_in_the_pickers_order_and_bad_ones_are_left_out() {
        let record = |pack_id: Vec<u8>, pack_key: Vec<u8>, position: u32, deleted_at_timestamp: u64| StickerPackRecord {
            pack_id,
            pack_key,
            position,
            deleted_at_timestamp,
        };
        let cats = record(vec![1; 16], vec![2; 32], 1, 0);
        let dogs = record(vec![3; 16], vec![4; 32], 0, 0);
        let removed = record(vec![5; 16], vec![6; 32], 0, 1_700_000_000_000);
        let short_id = record(vec![6; 8], vec![4; 32], 0, 0);
        let keyless = record(vec![7; 16], Vec::new(), 0, 0);

        // An older account names each item in an HMAC of the storage key.
        let storage_key = [9u8; 32];
        let mut items: Vec<StorageItem> = [cats, dogs, removed, short_id, keyless]
            .iter()
            .enumerate()
            .map(|(at, record)| {
                let raw_id = [6u8, at as u8];
                let key = storage_item_key(&storage_key, &raw_id, None).expect("an item key");
                StorageItem { key: raw_id.to_vec(), value: sealed(&key, &prost::Message::encode_to_vec(record)) }
            })
            .collect();
        items.push(StorageItem { key: vec![6, 9], value: vec![1, 2, 3] });

        // By position, then by id. A removed pack keeps its id and no key. An id of the wrong
        // length, a pack with no key and bytes that do not open are left out.
        assert_eq!(
            sticker_packs_in_items(&storage_key, &items, None),
            vec![
                StorageStickerPack { id: hex(&[3; 16]), key: hex(&[4; 32]), removed: false },
                StorageStickerPack { id: hex(&[5; 16]), key: String::new(), removed: true },
                StorageStickerPack { id: hex(&[1; 16]), key: hex(&[2; 32]), removed: false },
            ]
        );
    }
}
