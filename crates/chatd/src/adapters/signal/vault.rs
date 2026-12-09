//! The Signal state of one account, as presage asks for it: identity and prekeys, sessions, group
//! keys, contacts, profile keys. One file under `signal/` in the support directory, a table of
//! names and values, each value sealed (AES-256-GCM-SIV, the name as associated data) with the key
//! the keychain holds. It is SQLite through chatd's own rusqlite, in a file of its own: chatd's
//! store never sees it, and nothing here is in chatd's store.
//!
//! Messages are not kept: they go to chatd's store as they arrive. Avatars and sticker packs are
//! not kept either. Names (who a session or key is for) are left in the clear so a prefix can be
//! listed; what they name is sealed.
//!
//! Per-contact identity verification state (`Default`, `Verified`, `Unverified`) is sealed alongside
//! each trusted identity key. Receiving remains trusting (as in Signal Desktop); sending to a
//! verified contact whose identity key has changed is refused until the user approves or re-verifies.

use super::wire::{self, IdentityState, SafetyNumber};
use aes_gcm_siv::aead::{Aead, KeyInit, Payload};
use aes_gcm_siv::{Aes256GcmSiv, Nonce};
use async_trait::async_trait;
use presage::libsignal_service::libsignal_account_keys::AccountEntropyPool;
use presage::libsignal_service::pre_keys::{KyberPreKeyStoreExt, PreKeysStore};
use presage::libsignal_service::prelude::{Content, MasterKey, ProfileKey, Uuid};
use presage::libsignal_service::protocol::{
    Direction, GenericSignedPreKey, IdentityChange, IdentityKey, IdentityKeyPair, IdentityKeyStore, KyberPreKeyId,
    KyberPreKeyRecord, KyberPreKeyStore, PreKeyId, PreKeyRecord, PreKeyStore, ProtocolAddress, ProtocolStore, PublicKey,
    SenderCertificate, SenderKeyRecord, SenderKeyStore, ServiceId, SessionRecord, SessionStore, SignalProtocolError,
    SignedPreKeyId, SignedPreKeyRecord, SignedPreKeyStore,
};
use presage::libsignal_service::protocol::DeviceId;
use presage::libsignal_service::session_store::SessionStoreExt;
use presage::libsignal_service::zkgroup::GroupMasterKeyBytes;
use presage::libsignal_service::Profile;
use presage::manager::RegistrationData;
use presage::model::contacts::Contact;
use presage::model::groups::Group;
use presage::store::{ContentsStore, StateStore, StickerPack, Store, StoreError, Thread};
use presage::AvatarBytes;
use rusqlite::{params, Connection, OptionalExtension};
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};

/// Highest id Signal takes for a prekey (24 bits).
const MAX_KEY_ID: u32 = 0xFF_FFFF;

#[derive(Debug)]
pub struct VaultError(String);

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VaultError {}
impl StoreError for VaultError {}

impl From<rusqlite::Error> for VaultError {
    fn from(err: rusqlite::Error) -> Self {
        VaultError(err.to_string())
    }
}

impl From<serde_json::Error> for VaultError {
    fn from(err: serde_json::Error) -> Self {
        VaultError(err.to_string())
    }
}

impl From<SignalProtocolError> for VaultError {
    fn from(err: SignalProtocolError) -> Self {
        VaultError(err.to_string())
    }
}

impl From<VaultError> for SignalProtocolError {
    fn from(err: VaultError) -> Self {
        SignalProtocolError::InvalidState("signal state", err.0)
    }
}

type Held<T> = Result<T, VaultError>;

/// A stored group as this vault reads it back for itself. Everything else in the record is
/// presage's reading of the group, which has no place for who may send.
#[derive(serde::Deserialize)]
struct KeptGroup {
    revision: u32,
    /// Whether only the admins may send, when that was read for `revision`. Absent otherwise.
    #[serde(default)]
    announcements_only: Option<bool>,
}

struct Inner {
    db: Mutex<Connection>,
    cipher: Aes256GcmSiv,
    path: PathBuf,
    on_identity_changed: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct IdentityRecord {
    #[serde(default)]
    state: IdentityState,
    #[serde(default)]
    key: Vec<u8>,
    #[serde(default)]
    unapproved_change: bool,
}

/// One account's state. Cloned freely: every clone is the same file.
#[derive(Clone)]
pub struct Vault(Arc<Inner>);

/// Where an account's state lives.
pub fn path_of(name: &str) -> PathBuf {
    protocol::support_dir().join("signal").join(format!("{name}.state"))
}

/// The file and what SQLite keeps beside it.
pub fn remove(path: &Path) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}

/// A fresh key for a new state, 32 random bytes.
pub fn new_key() -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|err| err.to_string())?;
    Ok(key)
}

impl Vault {
    pub fn open(path: &Path, key: &[u8]) -> Result<Vault, String> {
        let cipher = Aes256GcmSiv::new_from_slice(key).map_err(|_| "the Signal state key is the wrong length".to_owned())?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        let db = Connection::open(path).map_err(|err| err.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA cache_size = -256;
             CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID;",
        )
        .map_err(|err| err.to_string())?;
        let vault = Vault(Arc::new(Inner {
            db: Mutex::new(db),
            cipher,
            path: path.to_owned(),
            on_identity_changed: Mutex::new(None),
        }));
        // A key that does not open what is there is the wrong key: say so now, not mid-message.
        if let Some(name) = vault.first_name().map_err(|err| err.0)? {
            vault.get(&name).map_err(|_| format!("the Signal state does not open with the key in {}", crate::session::STORE))?;
        }
        Ok(vault)
    }

    pub fn path(&self) -> &Path {
        &self.0.path
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn first_name(&self) -> Held<Option<String>> {
        Ok(self.db().query_row("SELECT k FROM kv LIMIT 1", [], |row| row.get(0)).optional()?)
    }

    fn seal(&self, name: &str, value: &[u8]) -> Held<Vec<u8>> {
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).map_err(|err| VaultError(err.to_string()))?;
        let sealed = self.0.cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: value, aad: name.as_bytes() });
        let sealed = sealed.map_err(|_| VaultError("could not seal a value".into()))?;
        Ok([&nonce[..], &sealed].concat())
    }

    fn open_value(&self, name: &str, sealed: &[u8]) -> Held<Vec<u8>> {
        if sealed.len() < 12 {
            return Err(VaultError(format!("{name}: too short")));
        }
        let (nonce, body) = sealed.split_at(12);
        let opened = self.0.cipher.decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad: name.as_bytes() });
        opened.map_err(|_| VaultError(format!("{name}: does not open")))
    }

    pub fn get(&self, name: &str) -> Held<Option<Vec<u8>>> {
        let sealed: Option<Vec<u8>> = self.db().query_row("SELECT v FROM kv WHERE k = ?1", [name], |row| row.get(0)).optional()?;
        sealed.map(|sealed| self.open_value(name, &sealed)).transpose()
    }

    pub fn put(&self, name: &str, value: &[u8]) -> Held<()> {
        let sealed = self.seal(name, value)?;
        self.db().execute("INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)", params![name, sealed])?;
        Ok(())
    }

    /// True if it was there.
    pub fn remove(&self, name: &str) -> Held<bool> {
        Ok(self.db().execute("DELETE FROM kv WHERE k = ?1", [name])? > 0)
    }

    fn remove_prefix(&self, prefix: &str) -> Held<usize> {
        let db = self.db();
        let count = match prefix_upper_bound(prefix) {
            Some(upper) => db.execute("DELETE FROM kv WHERE k >= ?1 AND k < ?2", params![prefix, upper])?,
            None => db.execute("DELETE FROM kv WHERE k >= ?1", [prefix])?,
        };
        Ok(count)
    }

    /// The names under a prefix, in order, using an indexable range scan on `k`.
    fn names(&self, prefix: &str) -> Held<Vec<String>> {
        let db = self.db();
        let names = match prefix_upper_bound(prefix) {
            Some(upper) => {
                let mut query = db.prepare("SELECT k FROM kv WHERE k >= ?1 AND k < ?2 ORDER BY k")?;
                let rows = query.query_map(params![prefix, upper], |row| row.get(0))?.collect::<Result<Vec<String>, _>>()?;
                rows
            }
            None => {
                let mut query = db.prepare("SELECT k FROM kv WHERE k >= ?1 ORDER BY k")?;
                let rows = query.query_map([prefix], |row| row.get(0))?.collect::<Result<Vec<String>, _>>()?;
                rows
            }
        };
        Ok(names)
    }

    fn values(&self, prefix: &str) -> Held<Vec<(String, Vec<u8>)>> {
        let rows: Vec<(String, Vec<u8>)> = {
            let db = self.db();
            match prefix_upper_bound(prefix) {
                Some(upper) => {
                    let mut query = db.prepare("SELECT k, v FROM kv WHERE k >= ?1 AND k < ?2 ORDER BY k")?;
                    let rows = query.query_map(params![prefix, upper], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
                    rows
                }
                None => {
                    let mut query = db.prepare("SELECT k, v FROM kv WHERE k >= ?1 ORDER BY k")?;
                    let rows = query.query_map([prefix], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
                    rows
                }
            }
        };
        rows.into_iter().map(|(name, sealed)| Ok((name.clone(), self.open_value(&name, &sealed)?))).collect()
    }

    fn json<T: serde::de::DeserializeOwned>(&self, name: &str) -> Held<Option<T>> {
        self.get(name)?.map(|bytes| serde_json::from_slice(&bytes).map_err(VaultError::from)).transpose()
    }

    fn put_json<T: serde::Serialize>(&self, name: &str, value: &T) -> Held<()> {
        self.put(name, &serde_json::to_vec(value)?)
    }

    /// A small flag the wire keeps for itself: asked once, done.
    pub fn flag(&self, name: &str) -> bool {
        self.get(&format!("flag.{name}")).ok().flatten().is_some()
    }

    pub fn set_flag(&self, name: &str) {
        let _ = self.put(&format!("flag.{name}"), b"1");
    }

    /// The registration's account password, for this device's own requests outside presage
    /// (unlinking itself). Never logged.
    pub fn password(&self) -> Option<String> {
        let reg: serde_json::Value = self.json("reg").ok().flatten()?;
        reg.get("password")?.as_str().map(str::to_owned)
    }

    /// Registers a channel notified with the contact's ACI whenever a stored identity key is replaced.
    pub fn set_identity_change_sink(&self, sink: tokio::sync::mpsc::UnboundedSender<String>) {
        *self.0.on_identity_changed.lock().unwrap_or_else(|p| p.into_inner()) = Some(sink);
    }

    fn notify_identity_changed(&self, aci: &str) {
        if let Some(sink) = self.0.on_identity_changed.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = sink.send(aci.to_owned());
        }
    }

    fn identity_record(&self, aci: &str) -> IdentityRecord {
        self.json(&format!("identity_state.{aci}")).ok().flatten().unwrap_or_default()
    }

    fn put_identity_record(&self, aci: &str, record: &IdentityRecord) -> Held<()> {
        self.put_json(&format!("identity_state.{aci}"), record)
    }

    /// Returns `(verification_state, has_unapproved_change)` for a contact ACI.
    pub fn identity_state(&self, aci: &str) -> (IdentityState, bool) {
        let rec = self.identity_record(aci);
        (rec.state, rec.unapproved_change)
    }

    /// Returns the stored serialized 33-byte identity key for a contact ACI, if known.
    /// When an unapproved key change is pending (e.g. a send-side rotation), prefers the new key
    /// recorded in `identity_state.{aci}` over the stale `aci.trusted.{aci}` entry so the user
    /// sees and approves the new safety number rather than the old one.
    pub fn peer_identity_key(&self, aci: &str) -> Option<Vec<u8>> {
        let rec = self.identity_record(aci);
        if rec.unapproved_change && !rec.key.is_empty() {
            return Some(rec.key);
        }
        self.get(&format!("aci.trusted.{aci}"))
            .ok()
            .flatten()
            .or_else(|| (!rec.key.is_empty()).then_some(rec.key))
    }

    /// Updates a contact's verification state, optionally updating their stored key and clearing any
    /// unapproved-change send block.
    pub fn set_identity_state(&self, aci: &str, state: IdentityState, key: Option<&[u8]>, clear_change: bool) -> Held<()> {
        let mut rec = self.identity_record(aci);
        rec.state = state;
        if let Some(key) = key.filter(|k| !k.is_empty()) {
            rec.key = key.to_vec();
            let _ = self.put(&format!("aci.trusted.{aci}"), key);
        } else if let Some(stored) = self.peer_identity_key(aci) {
            rec.key = stored.clone();
            let _ = self.put(&format!("aci.trusted.{aci}"), &stored);
        }
        if clear_change {
            rec.unapproved_change = false;
        }
        self.put_identity_record(aci, &rec)
    }

    /// Applies an identity record from Signal's Storage Service without silently clearing a newer
    /// local unapproved key change for a different key. Skips redundant writes when neither the
    /// trusted key bytes nor the identity record changed.
    pub fn sync_storage_identity(&self, aci: &str, state: IdentityState, key: &[u8]) {
        let existing = self.identity_record(aci);
        if existing.unapproved_change && !key.is_empty() && !existing.key.is_empty() && existing.key.as_slice() != key {
            return;
        }
        let mut rec = existing.clone();
        rec.state = state;
        if !key.is_empty() {
            rec.key = key.to_vec();
            let trusted_name = format!("aci.trusted.{aci}");
            let current_trusted = self.get(&trusted_name).ok().flatten();
            if current_trusted.as_deref() != Some(key) {
                let _ = self.put(&trusted_name, key);
            }
        }
        if state == IdentityState::Verified && !key.is_empty() && rec.key.as_slice() == key {
            rec.unapproved_change = false;
        }
        if rec != existing {
            let _ = self.put_identity_record(aci, &rec);
        }
    }

    /// Computes the 60-digit Signal v2 safety number for `remote_aci` using our stored ACI identity
    /// key pair and their stored identity key.
    pub fn safety_number(&self, local_aci: &str, remote_aci: &str) -> Option<SafetyNumber> {
        let local_bytes = self.get("aci.identity").ok().flatten()?;
        let local_pair = IdentityKeyPair::try_from(local_bytes.as_slice()).ok()?;
        let local_key = local_pair.identity_key().serialize();
        let remote_key = self.peer_identity_key(remote_aci)?;
        let digits = wire::safety_number_for_acis(local_aci, &local_key, remote_aci, &remote_key)?;
        let (state, changed) = self.identity_state(remote_aci);
        Some(SafetyNumber { digits, state, changed })
    }

    /// Loads one group directly by its master key without scanning every group in the vault.
    pub fn group_by_key(&self, master_key: GroupMasterKeyBytes) -> Held<Option<Group>> {
        self.json(&format!("group.{}", hex(&master_key)))
    }

    /// Every group the account is in, with its master key.
    pub fn group_keys(&self) -> Held<Vec<(GroupMasterKeyBytes, Group)>> {
        let mut groups = Vec::new();
        for (name, bytes) in self.values("group.")? {
            let Some(key) = name.strip_prefix("group.").and_then(unhex32) else {
                continue;
            };
            groups.push((key, serde_json::from_slice(&bytes)?));
        }
        Ok(groups)
    }

    fn kept(&self, master_key: GroupMasterKeyBytes) -> Held<Option<KeptGroup>> {
        self.json(&format!("group.{}", hex(&master_key)))
    }

    /// Whether only the group's admins may send, as read for the revision now stored. `None` when
    /// nothing says: presage stores a group without it, and so did this vault before it kept it.
    pub fn announcements_only(&self, master_key: GroupMasterKeyBytes) -> Option<bool> {
        self.kept(master_key).ok().flatten().and_then(|kept| kept.announcements_only)
    }

    /// Keeps a group libsignal has just decrypted, whole: everything presage reads of it, and
    /// whether only admins may send. Presage's own reading of a group has no place for that and
    /// drops it, so this is the one place it is read.
    pub async fn keep_decrypted_group(&self, master_key: GroupMasterKeyBytes, group: &presage::libsignal_service::groups_v2::Group) -> Held<()> {
        self.write_group(master_key, group.clone().into(), Some(group.announcements_only)).await
    }

    /// Writes a stored group. Who may send is written only when it is known for this revision.
    async fn write_group(&self, master_key: GroupMasterKeyBytes, group: Group, announcements_only: Option<bool>) -> Held<()> {
        let mut value = serde_json::to_value(&group)?;
        let serde_json::Value::Object(record) = &mut value else {
            return Err(VaultError("a group was not written as a record".into()));
        };
        if let Some(announcements_only) = announcements_only {
            record.insert("announcements_only".to_owned(), announcements_only.into());
        }
        self.put(&format!("group.{}", hex(&master_key)), &serde_json::to_vec(&value)?)
    }
}

/// Computes the exclusive lexicographical upper bound for a UTF-8 prefix so SQLite can satisfy
/// prefix queries with a primary-key range scan (`WHERE k >= ?1 AND k < ?2`). Returns `None`
/// only when `prefix` is empty or consists solely of `'\u{10FFFF}'`.
fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next = match last as u32 {
            0xD7FF => Some('\u{E000}'),
            code if code < 0x10_FFFF => char::from_u32(code + 1),
            _ => None,
        };
        if let Some(ch) = next {
            chars.push(ch);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (at, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(at * 2..at * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn id_of(name: &str) -> Option<u32> {
    name.rsplit('.').next()?.parse().ok()
}

// The account's own state.

impl StateStore for Vault {
    type StateStoreError = VaultError;

    async fn load_registration_data(&self) -> Held<Option<RegistrationData>> {
        self.json("reg")
    }

    async fn set_aci_identity_key_pair(&self, key_pair: IdentityKeyPair) -> Held<()> {
        self.put("aci.identity", &key_pair.serialize())
    }

    async fn set_pni_identity_key_pair(&self, key_pair: IdentityKeyPair) -> Held<()> {
        self.put("pni.identity", &key_pair.serialize())
    }

    async fn save_registration_data(&mut self, state: &RegistrationData) -> Held<()> {
        self.put_json("reg", state)
    }

    async fn sender_certificate(&self) -> Held<Option<SenderCertificate>> {
        Ok(self.get("sender_cert")?.map(|bytes| SenderCertificate::deserialize(&bytes)).transpose()?)
    }

    async fn save_sender_certificate(&self, certificate: &SenderCertificate) -> Held<()> {
        self.put("sender_cert", certificate.serialized()?)
    }

    async fn is_registered(&self) -> bool {
        self.get("reg").ok().flatten().is_some()
    }

    async fn clear_registration(&mut self) -> Held<()> {
        for name in ["reg", "sender_cert", "master_key", "aep"] {
            self.remove(name)?;
        }
        self.remove_prefix("aci.")?;
        self.remove_prefix("pni.")?;
        Ok(())
    }

    async fn fetch_master_key(&self) -> Held<Option<MasterKey>> {
        let bytes = self.get("master_key")?;
        bytes.map(|bytes| MasterKey::from_slice(&bytes).map_err(|err| VaultError(err.to_string()))).transpose()
    }

    async fn store_master_key(&self, master_key: Option<&MasterKey>) -> Held<()> {
        match master_key {
            Some(key) => self.put("master_key", &key.inner),
            None => self.remove("master_key").map(drop),
        }
    }

    async fn fetch_account_entropy_pool(&self) -> Held<Option<AccountEntropyPool>> {
        let Some(bytes) = self.get("aep")? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes).map_err(|err| VaultError(err.to_string()))?;
        AccountEntropyPool::from_str(&text).map(Some).map_err(|err| VaultError(format!("{err:?}")))
    }

    async fn store_account_entropy_pool(&self, aep: Option<&AccountEntropyPool>) -> Held<()> {
        match aep {
            Some(aep) => self.put("aep", aep.to_string().as_bytes()),
            None => self.remove("aep").map(drop),
        }
    }
}

// What presage would keep of conversations. Only what sending and naming need is kept.

impl ContentsStore for Vault {
    type ContentsStoreError = VaultError;
    type ContactsIter = std::vec::IntoIter<Held<Contact>>;
    type GroupsIter = std::vec::IntoIter<Held<(GroupMasterKeyBytes, Group)>>;
    type MessagesIter = std::vec::IntoIter<Held<Content>>;
    type StickerPacksIter = std::vec::IntoIter<Held<StickerPack>>;

    async fn clear_profiles(&mut self) -> Held<()> {
        self.remove_prefix("profile.")?;
        Ok(())
    }

    async fn clear_contents(&mut self) -> Held<()> {
        for prefix in ["contact.", "group.", "profile.", "profile_key."] {
            self.remove_prefix(prefix)?;
        }
        Ok(())
    }

    async fn clear_messages(&mut self) -> Held<()> {
        Ok(())
    }

    async fn clear_thread(&mut self, _thread: &Thread) -> Held<()> {
        Ok(())
    }

    /// Messages live in chatd's store, not here.
    async fn save_message(&self, _thread: &Thread, _message: Content) -> Held<()> {
        Ok(())
    }

    async fn delete_message(&mut self, _thread: &Thread, _timestamp: u64) -> Held<bool> {
        Ok(false)
    }

    async fn message(&self, _thread: &Thread, _timestamp: u64) -> Held<Option<Content>> {
        Ok(None)
    }

    async fn thread_for_sender_and_timestamp(&self, _sender: &ServiceId, _timestamp: u64) -> Held<Option<Thread>> {
        Ok(None)
    }

    async fn messages(&self, _thread: &Thread, _range: impl RangeBounds<u64>) -> Held<Self::MessagesIter> {
        Ok(Vec::new().into_iter())
    }

    async fn clear_contacts(&mut self) -> Held<()> {
        self.remove_prefix("contact.")?;
        Ok(())
    }

    async fn save_contact(&mut self, contact: &Contact) -> Held<()> {
        self.put_json(&format!("contact.{}", contact.uuid), contact)
    }

    async fn contacts(&self) -> Held<Self::ContactsIter> {
        let contacts: Vec<Held<Contact>> =
            self.values("contact.")?.into_iter().map(|(_, bytes)| serde_json::from_slice(&bytes).map_err(VaultError::from)).collect();
        Ok(contacts.into_iter())
    }

    async fn contact_by_id(&self, id: &ServiceId) -> Held<Option<Contact>> {
        self.json(&format!("contact.{}", id.raw_uuid()))
    }

    async fn clear_groups(&mut self) -> Held<()> {
        self.remove_prefix("group.")?;
        Ok(())
    }

    /// A group presage read itself. Who may send belongs to the revision it was read for, so it
    /// stays only while this is that revision.
    async fn save_group(&self, master_key: GroupMasterKeyBytes, group: impl Into<Group>) -> Held<()> {
        let group = group.into();
        let announcements_only = self.kept(master_key).ok().flatten().filter(|kept| kept.revision == group.revision).and_then(|kept| kept.announcements_only);
        self.write_group(master_key, group, announcements_only).await
    }

    async fn groups(&self) -> Held<Self::GroupsIter> {
        Ok(self.group_keys()?.into_iter().map(Ok).collect::<Vec<_>>().into_iter())
    }

    async fn group(&self, master_key: GroupMasterKeyBytes) -> Held<Option<Group>> {
        self.group_by_key(master_key)
    }

    async fn save_group_avatar(&self, _master_key: GroupMasterKeyBytes, _avatar: &AvatarBytes) -> Held<()> {
        Ok(())
    }

    async fn group_avatar(&self, _master_key: GroupMasterKeyBytes) -> Held<Option<AvatarBytes>> {
        Ok(None)
    }

    async fn upsert_profile_key(&mut self, uuid: &Uuid, key: ProfileKey) -> Held<bool> {
        let name = format!("profile_key.{uuid}");
        let bytes = key.get_bytes();
        if self.get(&name)?.as_deref() == Some(&bytes[..]) {
            return Ok(false);
        }
        self.put(&name, &bytes)?;
        Ok(true)
    }

    async fn profile_key(&self, service_id: &ServiceId) -> Held<Option<ProfileKey>> {
        let Some(bytes) = self.get(&format!("profile_key.{}", service_id.raw_uuid()))? else {
            return Ok(None);
        };
        let bytes: [u8; 32] = bytes.as_slice().try_into().map_err(|_| VaultError("a profile key is the wrong length".into()))?;
        Ok(Some(ProfileKey::create(bytes)))
    }

    async fn save_profile(&mut self, uuid: Uuid, key: ProfileKey, profile: Profile) -> Held<()> {
        self.put_json(&format!("profile.{uuid}.{}", hex(&key.get_bytes())), &profile)
    }

    async fn profile(&self, uuid: Uuid, key: ProfileKey) -> Held<Option<Profile>> {
        self.json(&format!("profile.{uuid}.{}", hex(&key.get_bytes())))
    }

    async fn save_profile_avatar(&mut self, _uuid: Uuid, _key: ProfileKey, _profile: &AvatarBytes) -> Held<()> {
        Ok(())
    }

    async fn profile_avatar(&self, _uuid: Uuid, _key: ProfileKey) -> Held<Option<AvatarBytes>> {
        Ok(None)
    }

    async fn add_sticker_pack(&mut self, pack: &StickerPack) -> Held<()> {
        self.put_json(&format!("sticker_pack.{}", hex(&pack.id)), pack)
    }

    async fn sticker_pack(&self, id: &[u8]) -> Held<Option<StickerPack>> {
        self.json(&format!("sticker_pack.{}", hex(id)))
    }

    async fn remove_sticker_pack(&mut self, id: &[u8]) -> Held<bool> {
        let key = format!("sticker_pack.{}", hex(id));
        let removed = self.db().execute("DELETE FROM kv WHERE k = ?1", params![key])?;
        Ok(removed > 0)
    }

    async fn sticker_packs(&self) -> Held<Self::StickerPacksIter> {
        let packs: Vec<Held<StickerPack>> = self
            .values("sticker_pack.")?
            .into_iter()
            .map(|(_, bytes)| serde_json::from_slice(&bytes).map_err(VaultError::from))
            .collect();
        Ok(packs.into_iter())
    }
}

impl Store for Vault {
    type Error = VaultError;
    type AciStore = Keys;
    type PniStore = Keys;

    async fn clear(&mut self) -> Held<()> {
        self.db().execute("DELETE FROM kv", [])?;
        Ok(())
    }

    fn aci_protocol_store(&self) -> Keys {
        Keys { vault: self.clone(), side: "aci" }
    }

    fn pni_protocol_store(&self) -> Keys {
        Keys { vault: self.clone(), side: "pni" }
    }
}

// The protocol's keys and sessions, for one of the account's two identities.

/// The keys of one identity: the account's (`aci`) or its phone number's (`pni`).
#[derive(Clone)]
pub struct Keys {
    vault: Vault,
    side: &'static str,
}

type Signal<T> = Result<T, SignalProtocolError>;

impl Keys {
    fn name(&self, what: &str) -> String {
        format!("{}.{what}", self.side)
    }

    fn get(&self, what: &str) -> Signal<Option<Vec<u8>>> {
        Ok(self.vault.get(&self.name(what))?)
    }

    fn put(&self, what: &str, value: &[u8]) -> Signal<()> {
        Ok(self.vault.put(&self.name(what), value)?)
    }

    fn session_name(address: &ProtocolAddress) -> String {
        format!("session.{}.{:03}", address.name(), u32::from(address.device_id()))
    }

    /// Ids handed out only go up, so a key consumed and removed is never issued again.
    fn next(&self, counter: &str) -> Signal<u32> {
        let next = self.get(&format!("next.{counter}"))?.and_then(|bytes| Some(u32::from_be_bytes(bytes.try_into().ok()?)));
        Ok(next.filter(|id| (1..=MAX_KEY_ID).contains(id)).unwrap_or(1))
    }

    fn issued(&self, counter: &str, id: u32) -> Signal<()> {
        let next = if id >= MAX_KEY_ID { 1 } else { id + 1 };
        if next > self.next(counter)? || id >= MAX_KEY_ID {
            self.put(&format!("next.{counter}"), &next.to_be_bytes())?;
        }
        Ok(())
    }

    fn ids(&self, kind: &str) -> Signal<Vec<u32>> {
        Ok(self.vault.names(&self.name(&format!("{kind}.")))?.iter().filter_map(|name| id_of(name)).collect())
    }

    fn last_resort(&self, id: u32) -> Signal<bool> {
        Ok(self.get(&format!("kyber_last.{id:08}"))?.is_some())
    }

    fn one_time_kyber(&self) -> Signal<Vec<u32>> {
        let mut ids = Vec::new();
        for id in self.ids("kyber")? {
            if !self.last_resort(id)? {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    fn registration_id(&self) -> Signal<u32> {
        let reg: Option<RegistrationData> = self.vault.json("reg")?;
        let reg = reg.ok_or_else(|| SignalProtocolError::InvalidState("signal state", "not registered".into()))?;
        Ok(match self.side {
            "pni" => reg.pni_registration_id.unwrap_or(reg.registration_id),
            _ => reg.registration_id,
        })
    }
}

#[async_trait(?Send)]
impl IdentityKeyStore for Keys {
    async fn get_identity_key_pair(&self) -> Signal<IdentityKeyPair> {
        let bytes = self.get("identity")?.ok_or_else(|| SignalProtocolError::InvalidState("signal state", "no identity key".into()))?;
        IdentityKeyPair::try_from(bytes.as_slice())
    }

    async fn get_local_registration_id(&self) -> Signal<u32> {
        self.registration_id()
    }

    async fn save_identity(&mut self, address: &ProtocolAddress, identity: &IdentityKey) -> Signal<IdentityChange> {
        let name = format!("trusted.{}", address.name());
        let before = self.get(&name)?;
        let serialized = identity.serialize();
        self.put(&name, &serialized)?;
        let replaced = before.as_ref().is_some_and(|before| before.as_slice() != &*serialized);
        if self.side == "aci" {
            let aci = address.name();
            if replaced {
                let mut rec = self.vault.identity_record(aci);
                if rec.state == IdentityState::Verified {
                    rec.state = IdentityState::Unverified;
                    rec.unapproved_change = true;
                }
                rec.key = serialized.to_vec();
                let _ = self.vault.put_identity_record(aci, &rec);
                self.vault.notify_identity_changed(aci);
            } else if before.is_none() {
                let mut rec = self.vault.identity_record(aci);
                if rec.key.is_empty() {
                    rec.key = serialized.to_vec();
                    let _ = self.vault.put_identity_record(aci, &rec);
                }
            }
        }
        Ok(IdentityChange::from_changed(replaced))
    }

    async fn is_trusted_identity(&self, address: &ProtocolAddress, identity: &IdentityKey, direction: Direction) -> Signal<bool> {
        // Receiving stays trusting, matching Signal Desktop / Android / iOS.
        if direction == Direction::Receiving || self.side != "aci" {
            return Ok(true);
        }
        let aci = address.name();
        let mut rec = self.vault.identity_record(aci);
        if rec.unapproved_change {
            return Ok(false);
        }
        if rec.state == IdentityState::Verified {
            let expected = if !rec.key.is_empty() {
                Some(rec.key.clone())
            } else {
                self.get(&format!("trusted.{aci}"))?
            };
            if let Some(expected) = expected {
                if expected.as_slice() != &*identity.serialize() {
                    rec.state = IdentityState::Unverified;
                    rec.unapproved_change = true;
                    rec.key = identity.serialize().to_vec();
                    let _ = self.vault.put_identity_record(aci, &rec);
                    self.vault.notify_identity_changed(aci);
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    async fn get_identity(&self, address: &ProtocolAddress) -> Signal<Option<IdentityKey>> {
        self.get(&format!("trusted.{}", address.name()))?.map(|bytes| IdentityKey::decode(&bytes)).transpose()
    }
}

#[async_trait(?Send)]
impl PreKeyStore for Keys {
    async fn get_pre_key(&self, prekey_id: PreKeyId) -> Signal<PreKeyRecord> {
        let id = u32::from(prekey_id);
        let bytes = self.get(&format!("prekey.{id:08}"))?.ok_or(SignalProtocolError::InvalidPreKeyId)?;
        PreKeyRecord::deserialize(&bytes)
    }

    async fn save_pre_key(&mut self, prekey_id: PreKeyId, record: &PreKeyRecord) -> Signal<()> {
        let id = u32::from(prekey_id);
        self.put(&format!("prekey.{id:08}"), &record.serialize()?)?;
        self.issued("prekey", id)
    }

    async fn remove_pre_key(&mut self, prekey_id: PreKeyId) -> Signal<()> {
        self.vault.remove(&self.name(&format!("prekey.{:08}", u32::from(prekey_id))))?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl SignedPreKeyStore for Keys {
    async fn get_signed_pre_key(&self, signed_prekey_id: SignedPreKeyId) -> Signal<SignedPreKeyRecord> {
        let id = u32::from(signed_prekey_id);
        let bytes = self.get(&format!("signed.{id:08}"))?.ok_or(SignalProtocolError::InvalidSignedPreKeyId)?;
        SignedPreKeyRecord::deserialize(&bytes)
    }

    async fn save_signed_pre_key(&mut self, signed_prekey_id: SignedPreKeyId, record: &SignedPreKeyRecord) -> Signal<()> {
        let id = u32::from(signed_prekey_id);
        self.put(&format!("signed.{id:08}"), &record.serialize()?)?;
        self.put("signed_current", &id.to_be_bytes())?;
        self.issued("signed", id)
    }
}

#[async_trait(?Send)]
impl KyberPreKeyStore for Keys {
    async fn get_kyber_pre_key(&self, kyber_prekey_id: KyberPreKeyId) -> Signal<KyberPreKeyRecord> {
        let id = u32::from(kyber_prekey_id);
        let bytes = self.get(&format!("kyber.{id:08}"))?.ok_or(SignalProtocolError::InvalidKyberPreKeyId)?;
        KyberPreKeyRecord::deserialize(&bytes)
    }

    async fn save_kyber_pre_key(&mut self, kyber_prekey_id: KyberPreKeyId, record: &KyberPreKeyRecord) -> Signal<()> {
        let id = u32::from(kyber_prekey_id);
        self.put(&format!("kyber.{id:08}"), &record.serialize()?)?;
        self.issued("kyber", id)
    }

    /// A one-time key goes once used. A last-resort key stays, and the same use of it twice (a
    /// replayed message) is refused.
    async fn mark_kyber_pre_key_used(&mut self, kyber_prekey_id: KyberPreKeyId, ec_prekey_id: SignedPreKeyId, base_key: &PublicKey) -> Signal<()> {
        let id = u32::from(kyber_prekey_id);
        if !self.last_resort(id)? {
            self.vault.remove(&self.name(&format!("kyber.{id:08}")))?;
            self.vault.remove(&self.name(&format!("kyber_stale.{id:08}")))?;
            return Ok(());
        }
        let seen = format!("kyber_used.{id:08}.{}.{}", u32::from(ec_prekey_id), hex(&base_key.serialize()));
        if self.get(&seen)?.is_some() {
            return Err(SignalProtocolError::InvalidMessage(presage::libsignal_service::protocol::CiphertextMessageType::PreKey, "a last-resort key was used twice the same way"));
        }
        self.put(&seen, b"")
    }
}

#[async_trait(?Send)]
impl KyberPreKeyStoreExt for Keys {
    async fn store_last_resort_kyber_pre_key(&mut self, kyber_prekey_id: KyberPreKeyId, record: &KyberPreKeyRecord) -> Signal<()> {
        let id = u32::from(kyber_prekey_id);
        self.save_kyber_pre_key(kyber_prekey_id, record).await?;
        self.put(&format!("kyber_last.{id:08}"), b"")?;
        self.put("kyber_last_current", &id.to_be_bytes())
    }

    async fn load_last_resort_kyber_pre_keys(&self) -> Signal<Vec<KyberPreKeyRecord>> {
        let mut records = Vec::new();
        for id in self.ids("kyber")? {
            if self.last_resort(id)? {
                if let Some(bytes) = self.get(&format!("kyber.{id:08}"))? {
                    records.push(KyberPreKeyRecord::deserialize(&bytes)?);
                }
            }
        }
        Ok(records)
    }

    async fn remove_kyber_pre_key(&mut self, kyber_prekey_id: KyberPreKeyId) -> Signal<()> {
        let id = u32::from(kyber_prekey_id);
        for what in ["kyber", "kyber_last", "kyber_stale"] {
            self.vault.remove(&self.name(&format!("{what}.{id:08}")))?;
        }
        self.vault.remove_prefix(&self.name(&format!("kyber_used.{id:08}.")))?;
        Ok(())
    }

    async fn mark_all_one_time_kyber_pre_keys_stale_if_necessary(&mut self, stale_time: chrono::DateTime<chrono::Utc>) -> Signal<()> {
        for id in self.one_time_kyber()? {
            let name = format!("kyber_stale.{id:08}");
            if self.get(&name)?.is_none() {
                self.put(&name, &stale_time.timestamp_millis().to_be_bytes())?;
            }
        }
        Ok(())
    }

    /// Stale one-time keys older than `threshold` go, oldest first, while more than `min_count`
    /// one-time keys are left.
    async fn delete_all_stale_one_time_kyber_pre_keys(&mut self, threshold: chrono::DateTime<chrono::Utc>, min_count: usize) -> Signal<()> {
        let one_time = self.one_time_kyber()?;
        let mut left = one_time.len();
        for id in one_time {
            if left <= min_count {
                break;
            }
            let stale = self.get(&format!("kyber_stale.{id:08}"))?.and_then(|bytes| Some(i64::from_be_bytes(bytes.try_into().ok()?)));
            if stale.is_some_and(|stale| stale < threshold.timestamp_millis()) {
                self.remove_kyber_pre_key(KyberPreKeyId::from(id)).await?;
                left -= 1;
            }
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl PreKeysStore for Keys {
    async fn next_pre_key_id(&self) -> Signal<u32> {
        self.next("prekey")
    }

    async fn next_signed_pre_key_id(&self) -> Signal<u32> {
        self.next("signed")
    }

    async fn next_pq_pre_key_id(&self) -> Signal<u32> {
        self.next("kyber")
    }

    async fn signed_pre_keys_count(&self) -> Signal<usize> {
        Ok(self.ids("signed")?.len())
    }

    async fn kyber_pre_keys_count(&self, last_resort: bool) -> Signal<usize> {
        let mut count = 0;
        for id in self.ids("kyber")? {
            if self.last_resort(id)? == last_resort {
                count += 1;
            }
        }
        Ok(count)
    }

    async fn signed_prekey_id(&self) -> Signal<Option<SignedPreKeyId>> {
        let current = self.get("signed_current")?.and_then(|bytes| Some(u32::from_be_bytes(bytes.try_into().ok()?)));
        Ok(current.filter(|id| self.ids("signed").is_ok_and(|ids| ids.contains(id))).map(SignedPreKeyId::from))
    }

    async fn last_resort_kyber_prekey_id(&self) -> Signal<Option<KyberPreKeyId>> {
        let current = self.get("kyber_last_current")?.and_then(|bytes| Some(u32::from_be_bytes(bytes.try_into().ok()?)));
        Ok(current.filter(|id| self.last_resort(*id).unwrap_or(false)).map(KyberPreKeyId::from))
    }
}

#[async_trait(?Send)]
impl SessionStore for Keys {
    async fn load_session(&self, address: &ProtocolAddress) -> Signal<Option<SessionRecord>> {
        self.get(&Self::session_name(address))?.map(|bytes| SessionRecord::deserialize(&bytes)).transpose()
    }

    async fn store_session(&mut self, address: &ProtocolAddress, record: &SessionRecord) -> Signal<()> {
        self.put(&Self::session_name(address), &record.serialize()?)
    }
}

#[async_trait(?Send)]
impl SessionStoreExt for Keys {
    async fn get_sub_device_sessions(&self, name: &ServiceId) -> Signal<Vec<DeviceId>> {
        let prefix = self.name(&format!("session.{}.", name.service_id_string()));
        let devices = self.vault.names(&prefix)?.iter().filter_map(|session| id_of(session)).filter(|device| *device != 1).collect::<Vec<u32>>();
        Ok(devices.into_iter().filter_map(|device| DeviceId::try_from(device).ok()).collect())
    }

    async fn delete_session(&self, address: &ProtocolAddress) -> Signal<()> {
        if !self.vault.remove(&self.name(&Self::session_name(address)))? {
            return Err(SignalProtocolError::SessionNotFound(address.clone()));
        }
        Ok(())
    }

    async fn delete_all_sessions(&self, address: &ServiceId) -> Signal<usize> {
        Ok(self.vault.remove_prefix(&self.name(&format!("session.{}.", address.service_id_string())))?)
    }
}

#[async_trait(?Send)]
impl SenderKeyStore for Keys {
    async fn store_sender_key(&mut self, sender: &ProtocolAddress, distribution_id: Uuid, record: &SenderKeyRecord) -> Signal<()> {
        self.put(&format!("sender_key.{}.{:03}.{distribution_id}", sender.name(), u32::from(sender.device_id())), &record.serialize()?)
    }

    async fn load_sender_key(&mut self, sender: &ProtocolAddress, distribution_id: Uuid) -> Signal<Option<SenderKeyRecord>> {
        let name = format!("sender_key.{}.{:03}.{distribution_id}", sender.name(), u32::from(sender.device_id()));
        self.get(&name)?.map(|bytes| SenderKeyRecord::deserialize(&bytes)).transpose()
    }
}

impl ProtocolStore for Keys {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_opens_only_with_its_key_and_under_its_own_name() {
        let path = std::env::temp_dir().join(format!("tinyclient-vault-{}.state", std::process::id()));
        remove(&path);
        let key = new_key().unwrap();
        let vault = Vault::open(&path, &key).unwrap();
        vault.put("aci.identity", b"secret bytes").unwrap();
        assert_eq!(vault.get("aci.identity").unwrap().as_deref(), Some(&b"secret bytes"[..]));
        // On disk the value is sealed.
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.windows(12).any(|window| window == b"secret bytes"));
        // A value moved to another name does not open there.
        let sealed: Vec<u8> = vault.db().query_row("SELECT v FROM kv WHERE k = 'aci.identity'", [], |row| row.get(0)).unwrap();
        vault.db().execute("INSERT INTO kv (k, v) VALUES ('pni.identity', ?1)", [sealed]).unwrap();
        assert!(vault.get("pni.identity").is_err());
        drop(vault);
        assert!(Vault::open(&path, &new_key().unwrap()).is_err(), "another key does not open it");
        remove(&path);
    }

    #[test]
    fn key_ids_only_go_up() {
        let path = std::env::temp_dir().join(format!("tinyclient-vault-ids-{}.state", std::process::id()));
        remove(&path);
        let keys = Vault::open(&path, &new_key().unwrap()).unwrap().aci_protocol_store();
        assert_eq!(keys.next("prekey").unwrap(), 1);
        keys.issued("prekey", 41).unwrap();
        keys.issued("prekey", 7).unwrap();
        assert_eq!(keys.next("prekey").unwrap(), 42);
        keys.issued("prekey", MAX_KEY_ID).unwrap();
        assert_eq!(keys.next("prekey").unwrap(), 1);
        remove(&path);
    }

    #[test]
    fn sync_storage_identity_skips_unchanged_writes() {
        let path = std::env::temp_dir().join(format!("tinyclient-vault-id-skip-{}.state", std::process::id()));
        remove(&path);
        let vault = Vault::open(&path, &new_key().unwrap()).unwrap();
        let aci = "11111111-1111-1111-1111-111111111111";
        let key1 = [0x11u8; 33];
        let key2 = [0x22u8; 33];
        let raw_row = |k: &str| -> Vec<u8> {
            vault.db().query_row("SELECT v FROM kv WHERE k = ?1", [k], |row| row.get(0)).unwrap()
        };

        vault.sync_storage_identity(aci, IdentityState::Verified, &key1);
        let trusted_before = raw_row(&format!("aci.trusted.{aci}"));
        let state_before = raw_row(&format!("identity_state.{aci}"));

        // Identical sync must skip writing both rows (ciphertexts keep the exact same random nonce).
        vault.sync_storage_identity(aci, IdentityState::Verified, &key1);
        assert_eq!(raw_row(&format!("aci.trusted.{aci}")), trusted_before);
        assert_eq!(raw_row(&format!("identity_state.{aci}")), state_before);

        // Changing state with same key updates identity_state but leaves aci.trusted untouched.
        vault.sync_storage_identity(aci, IdentityState::Default, &key1);
        assert_eq!(raw_row(&format!("aci.trusted.{aci}")), trusted_before);
        assert_ne!(raw_row(&format!("identity_state.{aci}")), state_before);
        assert_eq!(vault.identity_state(aci).0, IdentityState::Default);

        // Changing key updates both rows.
        let state_mid = raw_row(&format!("identity_state.{aci}"));
        vault.sync_storage_identity(aci, IdentityState::Verified, &key2);
        assert_ne!(raw_row(&format!("aci.trusted.{aci}")), trusted_before);
        assert_ne!(raw_row(&format!("identity_state.{aci}")), state_mid);
        assert_eq!(vault.peer_identity_key(aci).as_deref(), Some(&key2[..]));
        remove(&path);
    }

    #[test]
    fn range_scan_prefix_queries_match_exact_prefix_boundaries() {
        assert_eq!(prefix_upper_bound(""), None);
        assert_eq!(prefix_upper_bound("group.").as_deref(), Some("group/"));
        assert_eq!(prefix_upper_bound("ab\u{10FFFF}").as_deref(), Some("ac"));
        assert_eq!(prefix_upper_bound("\u{10FFFF}"), None);

        let path = std::env::temp_dir().join(format!("tinyclient-vault-range-{}.state", std::process::id()));
        remove(&path);
        let vault = Vault::open(&path, &new_key().unwrap()).unwrap();
        for (k, v) in [
            ("group-", b"before".as_slice()),
            ("group.", b"exact"),
            ("group.a", b"one"),
            ("group.z", b"two"),
            ("group/", b"after"),
            ("group0", b"after2"),
            ("session.1", b"s1"),
        ] {
            vault.put(k, v).unwrap();
        }
        assert_eq!(vault.names("group.").unwrap(), vec!["group.", "group.a", "group.z"]);
        let vals = vault.values("group.").unwrap();
        assert_eq!(
            vals,
            vec![
                ("group.".to_owned(), b"exact".to_vec()),
                ("group.a".to_owned(), b"one".to_vec()),
                ("group.z".to_owned(), b"two".to_vec()),
            ]
        );
        assert_eq!(vault.remove_prefix("group.").unwrap(), 3);
        assert!(vault.names("group.").unwrap().is_empty());
        assert_eq!(vault.get("group-").unwrap().as_deref(), Some(&b"before"[..]));
        assert_eq!(vault.get("group/").unwrap().as_deref(), Some(&b"after"[..]));
        assert_eq!(vault.get("group0").unwrap().as_deref(), Some(&b"after2"[..]));
        assert_eq!(vault.get("session.1").unwrap().as_deref(), Some(&b"s1"[..]));
        remove(&path);
    }

    /// A group as libsignal decrypts it, at `version` with `announcements_only`.
    fn decrypted(version: u32, announcements_only: bool) -> presage::libsignal_service::groups_v2::Group {
        presage::libsignal_service::groups_v2::Group {
            title: "Bridge club".into(),
            avatar: String::new(),
            disappearing_messages_timer: None,
            access_control: None,
            version,
            members: Vec::new(),
            members_pending_profile_key: Vec::new(),
            members_pending_admin_approval: Vec::new(),
            invite_link_password: Vec::new(),
            description_text: None,
            announcements_only,
            members_banned: Vec::new(),
        }
    }

    #[test]
    fn a_decrypted_group_keeps_who_may_send_for_as_long_as_its_revision_is_stored() {
        let path = std::env::temp_dir().join(format!("tinyclient-vault-group-{}.state", std::process::id()));
        remove(&path);
        let vault = Vault::open(&path, &new_key().unwrap()).unwrap();
        let key = [0x5au8; 32];
        // Presage's reading of the stored group, at the revision named: what it hands back.
        let stored = |revision: u32| Group { revision, ..vault.group_by_key(key).unwrap().unwrap() };
        futures::executor::block_on(async {
            // The group presage stores after it fetches it, handed over as libsignal decrypted
            // it: nothing is read for it, so nothing says who may send.
            vault.save_group(key, decrypted(7, true)).await.unwrap();
            assert_eq!(vault.announcements_only(key), None);

            // Decrypted here, the group is kept whole, and presage still reads it.
            vault.keep_decrypted_group(key, &decrypted(7, true)).await.unwrap();
            assert_eq!(vault.announcements_only(key), Some(true));
            assert_eq!(vault.group_by_key(key).unwrap().map(|group| (group.revision, group.title)), Some((7, "Bridge club".into())));

            // Presage storing the same revision again keeps it.
            vault.save_group(key, stored(7)).await.unwrap();
            assert_eq!(vault.announcements_only(key), Some(true));

            // Presage storing another revision leaves it behind: it was read for the old one.
            vault.save_group(key, stored(8)).await.unwrap();
            assert_eq!(vault.announcements_only(key), None);

            // A group read as open to everyone says so, which is not the same as nothing said.
            vault.keep_decrypted_group(key, &decrypted(8, false)).await.unwrap();
            assert_eq!(vault.announcements_only(key), Some(false));
        });
        remove(&path);
    }
}
