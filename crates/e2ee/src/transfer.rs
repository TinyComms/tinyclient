//! Moving or adding a whole client to another device (`tiny-transfer-1`): the code one device
//! shows, the two ways the devices agree on keys, the channel they talk over, the messages they
//! send on it, the bulk streams beside it, and the offline transfer file. The design is
//! `docs/superpowers/specs/2026-11-29-device-transfer-design.md`.
//!
//! Pure: no sockets, no clock beyond [`std::time::Instant`], no files. chatd owns every
//! transport (LAN TCP, a Tiny server's blind relay, a file the person carries).
//!
//! # The code
//!
//! ```text
//! code    = "tiny-transfer-1." || base64url(payload)
//! payload = version (1) || flags (1: bit 0 role, bit 1 has_relay) || session_id (16)
//!           || init_pub (33, compressed SEC1 P-256) || secret (16)
//!           || lan_count (1, 0..=6) || lan_count * (family (1: 4|6) || ip (4|16) || port (2 BE))
//!           || [relay_len (2 BE) || relay_url (UTF-8)]      when has_relay
//! ```
//!
//! # Path A: a scanned or pasted code (out-of-band 128-bit secret)
//!
//! The initiator ([`TransferPending`]) shows the code. The responder ([`join_transfer`]) answers
//! with a [`HandshakeInit`] (`resp_pub || transcript_nonce`) over whatever transport it reached.
//! Both compute
//!
//! ```text
//! z   = ECDH-P256(mine, theirs)
//! okm = HKDF-SHA256(salt = secret, ikm = z,
//!         info = "tiny-transfer-v1" || session_id || init_role || init_pub || resp_pub
//!                || transcript_nonce, L = 67)
//! k_new_to_old = okm[0..32], k_old_to_new = okm[32..64], check = okm[64..67] → six digits
//! ```
//!
//! The new device shows the six digits; the old device makes the person type them
//! ([`TransferChannel::confirm_digits`]) before anything secret is sent.
//!
//! # Path B: a device found on the LAN, paired by a six-digit PIN
//!
//! No out-of-band secret exists, so the devices run SPAKE2 (RFC 9382) over P-256 with the PIN
//! as the password ([`LanPake`]). The new device is SPAKE2's `A` (blinds with `M`), the old one
//! `B` (blinds with `N`). One failed key confirmation ends the session.
//!
//! # The channel
//!
//! A message is `counter (u64 BE) || AES-256-GCM(plaintext)`, nonce `0x00000000 || counter`,
//! associated data `session_id || direction || counter`, direction 0 from the new device and 1
//! from the old. A counter that is not above every one already opened is refused (replay,
//! reorder, reflection). On a LAN a control message may hold [`MAX_CONTROL_PLAINTEXT`]; through a
//! relay, [`TransferChannel::seal_relay`] splits it so no relay message exceeds
//! [`RELAY_MESSAGE_MAX`].

use crate::archive::{ArchiveKey, CHUNK};
use crate::backup::Params;
use crate::error::{Error, Result};
use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::stream::{DecryptorBE32, EncryptorBE32};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use argon2::{Algorithm, Argon2, Version};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use hkdf::Hkdf;
use p256::elliptic_curve::ops::Reduce;
use p256::elliptic_curve::sec1::{FromEncodedPoint, ToEncodedPoint};
use p256::{
    AffinePoint, EncodedPoint, FieldBytes, ProjectivePoint, PublicKey, Scalar, SecretKey, U256,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

// ---------------------------------------------------------------------------------------------
// Sizes and labels.

/// What every transfer code starts with.
pub const CODE_PREFIX: &str = "tiny-transfer-1.";
/// The payload version this build reads and writes.
pub const CODE_VERSION: u8 = 1;
pub const SESSION_ID_LEN: usize = 16;
/// A compressed P-256 point.
pub const PUBLIC_LEN: usize = 33;
pub const SECRET_LEN: usize = 16;
pub const TRANSCRIPT_NONCE_LEN: usize = 16;
/// The most LAN candidates a code carries.
pub const MAX_LAN_ADDRS: usize = 6;
/// The longest relay URL a code carries.
pub const MAX_RELAY_URL: usize = 512;
/// How long a code is good for. chatd forgets the pending half after this.
pub const CODE_TTL: Duration = Duration::from_secs(5 * 60);

const FLAG_ROLE: u8 = 0b01;
const FLAG_RELAY: u8 = 0b10;
const FIXED_LEN: usize = 1 + 1 + SESSION_ID_LEN + PUBLIC_LEN + SECRET_LEN + 1;
const MAX_PAYLOAD: usize = FIXED_LEN + MAX_LAN_ADDRS * (1 + 16 + 2) + 2 + MAX_RELAY_URL;

const INFO: &[u8] = b"tiny-transfer-v1";
const COUNTER_LEN: usize = 8;
const TAG_LEN: usize = 16;
/// Counter and tag: what sealing adds to a plaintext.
pub const SEAL_OVERHEAD: usize = COUNTER_LEN + TAG_LEN;

/// The largest control message over a LAN connection.
pub const MAX_CONTROL_PLAINTEXT: usize = 512 * 1024;
/// What one Tiny-server relay message may be (tinyserver: `body` at most 16 KiB).
pub const RELAY_MESSAGE_MAX: usize = 16 * 1024;
/// The plaintext one relay piece carries. With its piece header and the seal it stays well
/// inside [`RELAY_MESSAGE_MAX`].
pub const MAX_RELAY_PLAINTEXT: usize = 14 * 1024;
/// The piece header inside each relay message's plaintext: `index (u16 BE) || count (u16 BE)`.
const RELAY_HEADER_LEN: usize = 4;
/// tinyserver keeps at most this many messages per rendezvous (both directions together).
/// Anything bigger than a few pieces goes as a blob (`PUT /v1/transfer/{token}/blob/{id}`).
pub const RELAY_MAX_MESSAGES: usize = 32;

/// How many wrong six-digit entries the old device takes before the session is dead.
pub const MAX_DIGIT_ATTEMPTS: u8 = 3;

// ---------------------------------------------------------------------------------------------
// Secrets that travel inside messages.

/// A credential carried inside a transfer message (a grant code, a session token, a login token).
/// Zeroed when dropped, never printed; serialized as the plain string inside the encrypted
/// channel only.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> SecretString {
        SecretString(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(..)")
    }
}

// ---------------------------------------------------------------------------------------------
// The code.

/// Which device a code, a channel or a handshake belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum TransferRole {
    /// The device being set up (it asks: `request`).
    New = 0,
    /// The device that has everything (it offers: `offer`).
    Old = 1,
}

impl TransferRole {
    /// The channel direction of messages this role sends.
    pub fn direction(self) -> u8 {
        self as u8
    }

    pub fn other(self) -> TransferRole {
        match self {
            TransferRole::New => TransferRole::Old,
            TransferRole::Old => TransferRole::New,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TransferRole::New => "new",
            TransferRole::Old => "old",
        }
    }
}

/// What a device shows as a QR and as text. `secret` is zeroed when dropped and never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct TransferCode {
    /// The role of the device that made (shows) the code.
    pub role: TransferRole,
    pub session_id: [u8; SESSION_ID_LEN],
    pub init_pub: [u8; PUBLIC_LEN],
    secret: [u8; SECRET_LEN],
    /// Where the initiator listens on the LAN, best first.
    pub lan: Vec<SocketAddr>,
    /// A Tiny server's blind relay mailbox for this session.
    pub relay_url: Option<String>,
}

impl Drop for TransferCode {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl std::fmt::Debug for TransferCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferCode")
            .field("role", &self.role)
            .field("lan", &self.lan.len())
            .field("relay", &self.relay_url.is_some())
            .finish_non_exhaustive()
    }
}

impl TransferCode {
    /// The code as text: what the QR draws and what is pasted.
    pub fn encode(&self) -> Zeroizing<String> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_PAYLOAD));
        bytes.push(CODE_VERSION);
        let mut flags = self.role as u8 & FLAG_ROLE;
        if self.relay_url.is_some() {
            flags |= FLAG_RELAY;
        }
        bytes.push(flags);
        bytes.extend_from_slice(&self.session_id);
        bytes.extend_from_slice(&self.init_pub);
        bytes.extend_from_slice(&self.secret);
        let lan = &self.lan[..self.lan.len().min(MAX_LAN_ADDRS)];
        bytes.push(lan.len() as u8);
        for addr in lan {
            match addr.ip() {
                IpAddr::V4(ip) => {
                    bytes.push(4);
                    bytes.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    bytes.push(6);
                    bytes.extend_from_slice(&ip.octets());
                }
            }
            bytes.extend_from_slice(&addr.port().to_be_bytes());
        }
        if let Some(url) = &self.relay_url {
            bytes.extend_from_slice(&(url.len() as u16).to_be_bytes());
            bytes.extend_from_slice(url.as_bytes());
        }
        Zeroizing::new(format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&*bytes)))
    }

    /// A scanned or pasted code. Whitespace anywhere is ignored (a code wrapped over lines);
    /// anything that is not exactly a version-1 code, whose key is not a point of the curve, or
    /// whose relay address is not one this client would contact, is refused. Never panics.
    pub fn parse(text: &str) -> Result<TransferCode> {
        let bad = || Error::Malformed("transfer code");
        let compact: Zeroizing<String> =
            Zeroizing::new(text.chars().filter(|c| !c.is_whitespace()).collect());
        let body = compact.strip_prefix(CODE_PREFIX).ok_or_else(bad)?;
        if body.len() > MAX_PAYLOAD.div_ceil(3) * 4 {
            return Err(bad());
        }
        let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(body).map_err(|_| bad())?);
        if bytes.len() < FIXED_LEN {
            return Err(bad());
        }
        if bytes[0] != CODE_VERSION {
            return Err(Error::UnsupportedVersion);
        }
        let flags = bytes[1];
        if flags & !(FLAG_ROLE | FLAG_RELAY) != 0 {
            return Err(bad());
        }
        let role = if flags & FLAG_ROLE == 0 {
            TransferRole::New
        } else {
            TransferRole::Old
        };
        let mut at = 2;
        let mut take = |n: usize| -> Result<&[u8]> {
            let slice = bytes.get(at..at + n).ok_or_else(bad)?;
            at += n;
            Ok(slice)
        };
        let mut session_id = [0u8; SESSION_ID_LEN];
        session_id.copy_from_slice(take(SESSION_ID_LEN)?);
        let mut init_pub = [0u8; PUBLIC_LEN];
        init_pub.copy_from_slice(take(PUBLIC_LEN)?);
        let mut secret = [0u8; SECRET_LEN];
        secret.copy_from_slice(take(SECRET_LEN)?);
        let lan_count = take(1)?[0] as usize;
        if lan_count > MAX_LAN_ADDRS {
            secret.zeroize();
            return Err(bad());
        }
        let mut code = TransferCode {
            role,
            session_id,
            init_pub,
            secret,
            lan: Vec::with_capacity(lan_count),
            relay_url: None,
        };
        secret.zeroize();
        for _ in 0..lan_count {
            let ip = match take(1)?[0] {
                4 => {
                    let mut octets = [0u8; 4];
                    octets.copy_from_slice(take(4)?);
                    IpAddr::V4(Ipv4Addr::from(octets))
                }
                6 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(take(16)?);
                    IpAddr::V6(Ipv6Addr::from(octets))
                }
                _ => return Err(bad()),
            };
            let port = take(2)?;
            let port = u16::from_be_bytes([port[0], port[1]]);
            if port == 0 {
                return Err(bad());
            }
            code.lan.push(SocketAddr::new(ip, port));
        }
        if flags & FLAG_RELAY != 0 {
            let len = take(2)?;
            let len = u16::from_be_bytes([len[0], len[1]]) as usize;
            let url = std::str::from_utf8(take(len)?).map_err(|_| bad())?;
            validate_relay_url(url)?;
            code.relay_url = Some(url.to_owned());
        }
        if at != bytes.len() {
            return Err(bad());
        }
        compressed_key(&code.init_pub)?;
        Ok(code)
    }

    /// The session id as a relay or a beacon names it.
    pub fn session_id_text(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.session_id)
    }
}

/// Whether `url` is a relay address this client would contact: `https://`, or plain `http://`
/// only to this machine (tests). At most [`MAX_RELAY_URL`] bytes, no control or white space.
pub fn validate_relay_url(url: &str) -> Result<()> {
    let bad = Err(Error::Malformed("relay url"));
    if url.is_empty() || url.len() > MAX_RELAY_URL {
        return bad;
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return bad;
    }
    if let Some(rest) = url.strip_prefix("https://") {
        let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let host = &rest[..host_end];
        if host.is_empty() || host.starts_with(':') || host.contains('@') {
            return bad;
        }
        return Ok(());
    }
    if let Some(rest) = url.strip_prefix("http://") {
        for local in ["127.0.0.1", "[::1]", "localhost"] {
            if let Some(after) = rest.strip_prefix(local) {
                if after.is_empty() || after.starts_with([':', '/']) {
                    return Ok(());
                }
            }
        }
    }
    bad
}

fn compressed_key(bytes: &[u8]) -> Result<PublicKey> {
    if bytes.len() != PUBLIC_LEN || !matches!(bytes[0], 2 | 3) {
        return Err(Error::Malformed("transfer key"));
    }
    PublicKey::from_sec1_bytes(bytes).map_err(|_| Error::Malformed("transfer key"))
}

fn fresh_key() -> Result<SecretKey> {
    loop {
        let mut bytes = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *bytes).map_err(|_| Error::Random)?;
        // Zero or at least the group order: about 2^-32. Draw again.
        if let Ok(key) = SecretKey::from_slice(&*bytes) {
            return Ok(key);
        }
    }
}

fn compress(key: &PublicKey) -> [u8; PUBLIC_LEN] {
    let point = key.to_encoded_point(true);
    let mut out = [0u8; PUBLIC_LEN];
    out.copy_from_slice(point.as_bytes());
    out
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(|_| Error::Random)?;
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Path A: the code's secret and an ephemeral ECDH.

/// The responder's answer to a code: its fresh key and a nonce of its own, sent in the clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeInit {
    pub resp_pub: [u8; PUBLIC_LEN],
    pub transcript_nonce: [u8; TRANSCRIPT_NONCE_LEN],
}

/// The length of a [`HandshakeInit`] on the wire.
pub const HANDSHAKE_LEN: usize = PUBLIC_LEN + TRANSCRIPT_NONCE_LEN;

impl HandshakeInit {
    pub fn to_bytes(&self) -> [u8; HANDSHAKE_LEN] {
        let mut out = [0u8; HANDSHAKE_LEN];
        out[..PUBLIC_LEN].copy_from_slice(&self.resp_pub);
        out[PUBLIC_LEN..].copy_from_slice(&self.transcript_nonce);
        out
    }

    /// Exactly [`HANDSHAKE_LEN`] bytes whose key is a point of the curve. Never panics.
    pub fn parse(bytes: &[u8]) -> Result<HandshakeInit> {
        if bytes.len() != HANDSHAKE_LEN {
            return Err(Error::Malformed("transfer handshake"));
        }
        let mut init = HandshakeInit {
            resp_pub: [0; PUBLIC_LEN],
            transcript_nonce: [0; TRANSCRIPT_NONCE_LEN],
        };
        init.resp_pub.copy_from_slice(&bytes[..PUBLIC_LEN]);
        init.transcript_nonce.copy_from_slice(&bytes[PUBLIC_LEN..]);
        compressed_key(&init.resp_pub)?;
        Ok(init)
    }
}

/// The initiator's half before anyone answered: its ephemeral key and the code it shows.
pub struct TransferPending {
    code: TransferCode,
    key: SecretKey,
    created: Instant,
}

impl std::fmt::Debug for TransferPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferPending")
            .field("role", &self.code.role)
            .finish_non_exhaustive()
    }
}

impl TransferPending {
    /// A fresh session for a device in `role`, reachable at `lan` and through `relay_url`. At most
    /// [`MAX_LAN_ADDRS`] addresses, and the relay address must pass [`validate_relay_url`].
    pub fn create(
        role: TransferRole,
        lan: Vec<SocketAddr>,
        relay_url: Option<String>,
    ) -> Result<TransferPending> {
        if lan.len() > MAX_LAN_ADDRS || lan.iter().any(|addr| addr.port() == 0) {
            return Err(Error::Malformed("transfer lan addresses"));
        }
        if let Some(url) = &relay_url {
            validate_relay_url(url)?;
        }
        let key = fresh_key()?;
        Ok(TransferPending {
            code: TransferCode {
                role,
                session_id: random()?,
                init_pub: compress(&key.public_key()),
                secret: random()?,
                lan,
                relay_url,
            },
            key,
            created: Instant::now(),
        })
    }

    pub fn code(&self) -> &TransferCode {
        &self.code
    }

    /// Past [`CODE_TTL`]: no answer may be accepted any more.
    pub fn is_expired(&self) -> bool {
        self.created.elapsed() >= CODE_TTL
    }

    /// A responder's answer: the channel. Not consumed, because anyone on the LAN can send an
    /// answer: a forged one yields a channel on which nothing from the responder opens. chatd
    /// keeps the session until the first message from the responder opens on one channel, then
    /// drops this (single use).
    pub fn accept(&self, init: &HandshakeInit) -> Result<TransferChannel> {
        if self.is_expired() {
            return Err(Error::Malformed("transfer code expired"));
        }
        let theirs = compressed_key(&init.resp_pub)?;
        if init.resp_pub == self.code.init_pub {
            return Err(Error::Malformed("transfer handshake"));
        }
        derive_psk_channel(
            self.code.role,
            &self.code,
            &self.key,
            &theirs,
            &init.resp_pub,
            &init.transcript_nonce,
        )
    }
}

/// The responder's half, from a code it scanned or was pasted: what to send back, and the
/// channel. The responder's role is the other one of the code's.
pub fn join_transfer(code: &TransferCode) -> Result<(HandshakeInit, TransferChannel)> {
    let key = fresh_key()?;
    let init = HandshakeInit {
        resp_pub: compress(&key.public_key()),
        transcript_nonce: random()?,
    };
    let theirs = compressed_key(&code.init_pub)?;
    let channel = derive_psk_channel(
        code.role.other(),
        code,
        &key,
        &theirs,
        &init.resp_pub,
        &init.transcript_nonce,
    )?;
    Ok((init, channel))
}

fn derive_psk_channel(
    mine_role: TransferRole,
    code: &TransferCode,
    mine: &SecretKey,
    theirs: &PublicKey,
    resp_pub: &[u8; PUBLIC_LEN],
    transcript_nonce: &[u8; TRANSCRIPT_NONCE_LEN],
) -> Result<TransferChannel> {
    let shared = p256::ecdh::diffie_hellman(mine.to_nonzero_scalar(), theirs.as_affine());
    let mut info =
        Vec::with_capacity(INFO.len() + SESSION_ID_LEN + 1 + 2 * PUBLIC_LEN + TRANSCRIPT_NONCE_LEN);
    info.extend_from_slice(INFO);
    info.extend_from_slice(&code.session_id);
    info.push(code.role as u8);
    info.extend_from_slice(&code.init_pub);
    info.extend_from_slice(resp_pub);
    info.extend_from_slice(transcript_nonce);
    let mut okm = Zeroizing::new([0u8; 67]);
    Hkdf::<Sha256>::new(Some(&code.secret), shared.raw_secret_bytes())
        .expand(&info, &mut *okm)
        .map_err(|_| Error::Authentication)?;
    let n = u32::from_be_bytes([0, okm[64], okm[65], okm[66]]) % 1_000_000;
    Ok(TransferChannel::from_keys(
        mine_role,
        code.session_id,
        &okm[..32],
        &okm[32..64],
        ChannelAuth::Psk,
        Some(format!("{n:06}")),
    ))
}

// ---------------------------------------------------------------------------------------------
// Path B: SPAKE2 (RFC 9382) over P-256 with a six-digit PIN.

/// RFC 9382 section 4, P-256 `M` (compressed SEC1).
pub const SPAKE2_M: &str = "02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f";
/// RFC 9382 section 4, P-256 `N` (compressed SEC1).
pub const SPAKE2_N: &str = "03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49";
/// SPAKE2's identities: the new device is `A`, the old one `B`.
const PAKE_ID_NEW: &[u8] = b"tiny-transfer-new";
const PAKE_ID_OLD: &[u8] = b"tiny-transfer-old";
const PAKE_W_INFO: &[u8] = b"tiny-transfer-spake2-w-v1";
const PAKE_KEYS_INFO: &[u8] = b"tiny-transfer-spake2-v1";
/// A PAKE share on the wire: one compressed point.
pub const PAKE_MESSAGE_LEN: usize = PUBLIC_LEN;
/// A key confirmation tag.
pub const PAKE_CONFIRM_LEN: usize = 32;
/// Digits in a LAN pairing PIN.
pub const PIN_LEN: usize = 6;

fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

fn decode_point(bytes: &[u8]) -> Result<ProjectivePoint> {
    let bad = || Error::Malformed("pake point");
    if bytes.len() != PUBLIC_LEN || !matches!(bytes[0], 2 | 3) {
        return Err(bad());
    }
    let encoded = EncodedPoint::from_bytes(bytes).map_err(|_| bad())?;
    let affine: Option<AffinePoint> = AffinePoint::from_encoded_point(&encoded).into();
    let point = ProjectivePoint::from(affine.ok_or_else(bad)?);
    if point == ProjectivePoint::IDENTITY {
        return Err(bad());
    }
    Ok(point)
}

fn spake_constant(hex: &str) -> Result<ProjectivePoint> {
    decode_point(&hex_bytes(hex).ok_or(Error::Malformed("pake constant"))?)
}

fn encode_point(point: &ProjectivePoint, compressed: bool) -> Result<Vec<u8>> {
    if *point == ProjectivePoint::IDENTITY {
        return Err(Error::Authentication);
    }
    Ok(point
        .to_affine()
        .to_encoded_point(compressed)
        .as_bytes()
        .to_vec())
}

/// Whether `pin` is exactly six ASCII digits.
pub fn valid_pin(pin: &str) -> bool {
    pin.len() == PIN_LEN && pin.bytes().all(|b| b.is_ascii_digit())
}

/// A fresh, uniformly random six-digit PIN.
pub fn generate_pin() -> Result<Zeroizing<String>> {
    loop {
        let bytes: [u8; 4] = random()?;
        let n = u32::from_be_bytes(bytes);
        // The largest multiple of 10^6 below 2^32: draw again above it, so every PIN is as likely.
        if n < 4_294_000_000 {
            return Ok(Zeroizing::new(format!("{:06}", n % 1_000_000)));
        }
    }
}

/// `w`: the PIN, bound to the session, as a scalar. 64 bytes of HKDF output reduced mod n, so
/// the bias is negligible.
fn pake_w(pin: &str, session_id: &[u8; SESSION_ID_LEN]) -> Result<Scalar> {
    let mut wide = Zeroizing::new([0u8; 64]);
    Hkdf::<Sha256>::new(Some(session_id), pin.as_bytes())
        .expand(PAKE_W_INFO, &mut *wide)
        .map_err(|_| Error::Authentication)?;
    let hi = <Scalar as Reduce<U256>>::reduce_bytes(FieldBytes::from_slice(&wide[..32]));
    let lo = <Scalar as Reduce<U256>>::reduce_bytes(FieldBytes::from_slice(&wide[32..]));
    // 2^256 mod n.
    let two_64 = Scalar::from(1u64 << 63) * Scalar::from(2u64);
    let two_128 = two_64 * two_64;
    let w = hi * (two_128 * two_128) + lo;
    if w == Scalar::ZERO {
        return Err(Error::Authentication);
    }
    Ok(w)
}

/// One side of a LAN pairing, before the peer's share arrived. Its secrets are zeroed when it is
/// dropped.
pub struct LanPake {
    role: TransferRole,
    session_id: [u8; SESSION_ID_LEN],
    x: Scalar,
    w: Scalar,
    mine: [u8; PAKE_MESSAGE_LEN],
}

impl Drop for LanPake {
    fn drop(&mut self) {
        self.x = Scalar::ZERO;
        self.w = Scalar::ZERO;
        // Keep the compiler from eliding the stores above.
        std::hint::black_box((&self.x, &self.w));
    }
}

impl std::fmt::Debug for LanPake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanPake")
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl LanPake {
    /// Starts SPAKE2 for `role` in the session a beacon named, with the PIN one screen shows and
    /// the other was typed into.
    pub fn start(
        role: TransferRole,
        session_id: [u8; SESSION_ID_LEN],
        pin: &str,
    ) -> Result<LanPake> {
        if !valid_pin(pin) {
            return Err(Error::Malformed("pairing pin"));
        }
        let w = pake_w(pin, &session_id)?;
        let blind = spake_constant(match role {
            TransferRole::New => SPAKE2_M,
            TransferRole::Old => SPAKE2_N,
        })?;
        let key = fresh_key()?;
        let x: Scalar = *key.to_nonzero_scalar();
        let share = ProjectivePoint::GENERATOR * x + blind * w;
        let encoded = encode_point(&share, true)?;
        let mut mine = [0u8; PAKE_MESSAGE_LEN];
        mine.copy_from_slice(&encoded);
        Ok(LanPake {
            role,
            session_id,
            x,
            w,
            mine,
        })
    }

    pub fn role(&self) -> TransferRole {
        self.role
    }

    /// The share to send: `pA` from the new device, `pB` from the old.
    pub fn message(&self) -> [u8; PAKE_MESSAGE_LEN] {
        self.mine
    }

    /// The peer's share: the keys and this side's confirmation tag. A share that is not a point,
    /// is the identity, is this side's own share sent back, or leads to the identity is refused.
    pub fn finish(self, peer: &[u8]) -> Result<PakeConfirm> {
        let peer_point = decode_point(peer)?;
        if peer == self.mine.as_slice() {
            return Err(Error::Malformed("pake point"));
        }
        let peer_blind = spake_constant(match self.role {
            TransferRole::New => SPAKE2_N,
            TransferRole::Old => SPAKE2_M,
        })?;
        // K = h * x * (peer - w * blind_peer), h = 1 on P-256.
        let k = (peer_point - peer_blind * self.w) * self.x;
        let k_bytes = Zeroizing::new(encode_point(&k, false)?);
        let mine_full = encode_point(&decode_point(&self.mine)?, false)?;
        let peer_full = encode_point(&peer_point, false)?;
        let (p_a, p_b) = match self.role {
            TransferRole::New => (&mine_full, &peer_full),
            TransferRole::Old => (&peer_full, &mine_full),
        };
        let w_bytes = Zeroizing::new(FieldBytes::from(self.w));
        // RFC 9382 section 3.3: each part as its 8-byte little-endian length then the bytes.
        let mut transcript = Sha256::new();
        for part in [
            PAKE_ID_NEW,
            PAKE_ID_OLD,
            p_a.as_slice(),
            p_b.as_slice(),
            k_bytes.as_slice(),
            w_bytes.as_slice(),
            self.session_id.as_slice(),
        ] {
            transcript.update((part.len() as u64).to_le_bytes());
            transcript.update(part);
        }
        let hash = Zeroizing::new(<[u8; 32]>::from(transcript.finalize()));
        let mut okm = Zeroizing::new([0u8; 128]);
        Hkdf::<Sha256>::new(Some(&self.session_id), &*hash)
            .expand(PAKE_KEYS_INFO, &mut *okm)
            .map_err(|_| Error::Authentication)?;
        let tag = |key: &[u8]| -> Result<[u8; PAKE_CONFIRM_LEN]> {
            // HKDF-Expand with the confirmation key as the PRK is HMAC-SHA256(key, hash || 0x01).
            let mut out = [0u8; PAKE_CONFIRM_LEN];
            Hkdf::<Sha256>::from_prk(key)
                .map_err(|_| Error::Authentication)?
                .expand(&*hash, &mut out)
                .map_err(|_| Error::Authentication)?;
            Ok(out)
        };
        let confirm_new = tag(&okm[64..96])?;
        let confirm_old = tag(&okm[96..128])?;
        let (mine, expected) = match self.role {
            TransferRole::New => (confirm_new, confirm_old),
            TransferRole::Old => (confirm_old, confirm_new),
        };
        let mut new_to_old = Zeroizing::new([0u8; 32]);
        let mut old_to_new = Zeroizing::new([0u8; 32]);
        new_to_old.copy_from_slice(&okm[..32]);
        old_to_new.copy_from_slice(&okm[32..64]);
        Ok(PakeConfirm {
            role: self.role,
            session_id: self.session_id,
            new_to_old,
            old_to_new,
            mine,
            expected,
        })
    }
}

/// Both sides have keys; each must see the other's confirmation tag before the channel opens.
pub struct PakeConfirm {
    role: TransferRole,
    session_id: [u8; SESSION_ID_LEN],
    new_to_old: Zeroizing<[u8; 32]>,
    old_to_new: Zeroizing<[u8; 32]>,
    mine: [u8; PAKE_CONFIRM_LEN],
    expected: [u8; PAKE_CONFIRM_LEN],
}

impl std::fmt::Debug for PakeConfirm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PakeConfirm")
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl PakeConfirm {
    /// This side's tag, to send.
    pub fn confirmation(&self) -> [u8; PAKE_CONFIRM_LEN] {
        self.mine
    }

    /// The peer's tag: the channel, or the end of this session (a wrong PIN or a man in the
    /// middle). Consumed either way: there is no second try with the same keys.
    pub fn verify(self, peer_confirm: &[u8]) -> Result<TransferChannel> {
        if peer_confirm.len() != PAKE_CONFIRM_LEN || !bool::from(peer_confirm.ct_eq(&self.expected))
        {
            return Err(Error::Authentication);
        }
        Ok(TransferChannel::from_keys(
            self.role,
            self.session_id,
            &*self.new_to_old,
            &*self.old_to_new,
            ChannelAuth::Pake,
            None,
        ))
    }
}

// ---------------------------------------------------------------------------------------------
// The channel.

/// How the channel's keys were agreed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelAuth {
    /// A scanned or pasted code (its 128-bit secret), with six check digits.
    Psk,
    /// A LAN pairing PIN (SPAKE2), already confirmed.
    Pake,
}

/// The authenticated channel between the two devices. Keys are zeroed when it is dropped.
pub struct TransferChannel {
    role: TransferRole,
    auth: ChannelAuth,
    session_id: [u8; SESSION_ID_LEN],
    send: Aes256Gcm,
    receive: Aes256Gcm,
    sent: u64,
    /// The lowest counter that may still be opened.
    next_in: u64,
    check: Option<String>,
    digits_confirmed: bool,
    digit_failures: u8,
    /// Set once the digits failed too often: nothing seals or opens any more.
    dead: bool,
    relay_in: RelayInbox,
}

impl std::fmt::Debug for TransferChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferChannel")
            .field("role", &self.role)
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

impl TransferChannel {
    fn from_keys(
        role: TransferRole,
        session_id: [u8; SESSION_ID_LEN],
        new_to_old: &[u8],
        old_to_new: &[u8],
        auth: ChannelAuth,
        check: Option<String>,
    ) -> TransferChannel {
        let new_to_old = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(new_to_old));
        let old_to_new = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(old_to_new));
        let (send, receive) = match role {
            TransferRole::New => (new_to_old, old_to_new),
            TransferRole::Old => (old_to_new, new_to_old),
        };
        TransferChannel {
            role,
            auth,
            session_id,
            send,
            receive,
            sent: 0,
            next_in: 0,
            digits_confirmed: auth == ChannelAuth::Pake,
            check,
            digit_failures: 0,
            dead: false,
            relay_in: RelayInbox::default(),
        }
    }

    pub fn role(&self) -> TransferRole {
        self.role
    }

    pub fn auth(&self) -> ChannelAuth {
        self.auth
    }

    pub fn session_id(&self) -> &[u8; SESSION_ID_LEN] {
        &self.session_id
    }

    /// The six digits the new device shows (a code channel only).
    pub fn check_digits(&self) -> Option<&str> {
        self.check.as_deref()
    }

    /// On the old device: what the person typed. `Ok(true)` once they match; `Ok(false)` for a
    /// wrong entry with tries left; after [`MAX_DIGIT_ATTEMPTS`] wrong entries the channel is dead
    /// and every call fails. A PIN-paired channel is confirmed already.
    pub fn confirm_digits(&mut self, typed: &str) -> Result<bool> {
        if self.dead {
            return Err(Error::Authentication);
        }
        if self.digits_confirmed {
            return Ok(true);
        }
        let check = self.check.as_deref().unwrap_or("");
        let typed: String = typed.chars().filter(|c| !c.is_whitespace()).collect();
        if typed.len() == check.len() && bool::from(typed.as_bytes().ct_eq(check.as_bytes())) {
            self.digits_confirmed = true;
            return Ok(true);
        }
        self.digit_failures += 1;
        if self.digit_failures >= MAX_DIGIT_ATTEMPTS {
            self.dead = true;
            return Err(Error::Authentication);
        }
        Ok(false)
    }

    /// Whether the person confirmed the digits (always true for a PIN-paired channel).
    pub fn is_confirmed(&self) -> bool {
        self.digits_confirmed && !self.dead
    }

    fn aad(&self, direction: u8, counter: u64) -> [u8; SESSION_ID_LEN + 1 + COUNTER_LEN] {
        let mut aad = [0u8; SESSION_ID_LEN + 1 + COUNTER_LEN];
        aad[..SESSION_ID_LEN].copy_from_slice(&self.session_id);
        aad[SESSION_ID_LEN] = direction;
        aad[SESSION_ID_LEN + 1..].copy_from_slice(&counter.to_be_bytes());
        aad
    }

    fn nonce(counter: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        nonce
    }

    fn seal_raw(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        if self.dead {
            return Err(Error::Authentication);
        }
        let counter = self.sent;
        self.sent = counter
            .checked_add(1)
            .ok_or(Error::TooLarge("transfer channel"))?;
        let aad = self.aad(self.role.direction(), counter);
        let sealed = self
            .send
            .encrypt(
                Nonce::from_slice(&Self::nonce(counter)),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| Error::Authentication)?;
        let mut out = Vec::with_capacity(COUNTER_LEN + sealed.len());
        out.extend_from_slice(&counter.to_be_bytes());
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    fn open_raw(&mut self, message: &[u8]) -> Result<(u64, Zeroizing<Vec<u8>>)> {
        if self.dead {
            return Err(Error::Authentication);
        }
        if message.len() < SEAL_OVERHEAD {
            return Err(Error::Malformed("transfer message"));
        }
        if message.len() > MAX_CONTROL_PLAINTEXT + SEAL_OVERHEAD {
            return Err(Error::TooLarge("transfer message"));
        }
        let mut counter = [0u8; COUNTER_LEN];
        counter.copy_from_slice(&message[..COUNTER_LEN]);
        let counter = u64::from_be_bytes(counter);
        if counter < self.next_in {
            return Err(Error::Authentication);
        }
        let aad = self.aad(self.role.other().direction(), counter);
        let plain = self
            .receive
            .decrypt(
                Nonce::from_slice(&Self::nonce(counter)),
                Payload {
                    msg: &message[COUNTER_LEN..],
                    aad: &aad,
                },
            )
            .map_err(|_| Error::Authentication)?;
        self.next_in = counter.checked_add(1).ok_or(Error::Authentication)?;
        Ok((counter, Zeroizing::new(plain)))
    }

    /// One control message to the other device, up to [`MAX_CONTROL_PLAINTEXT`] (a LAN
    /// connection; through a relay use [`TransferChannel::seal_relay`]).
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        if plaintext.len() > MAX_CONTROL_PLAINTEXT {
            return Err(Error::TooLarge("transfer message"));
        }
        self.seal_raw(plaintext)
    }

    /// One message from the other device. Refused, and nothing changes, unless it authenticates
    /// under the other direction's key with a counter above every one opened so far.
    pub fn open(&mut self, message: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        self.open_raw(message).map(|(_, plain)| plain)
    }

    pub fn send(&mut self, message: &TransferWire) -> Result<Vec<u8>> {
        self.seal(&wire_json(message)?)
    }

    pub fn receive(&mut self, sealed: &[u8]) -> Result<TransferWire> {
        let plain = self.open(sealed)?;
        parse_wire(&plain)
    }

    /// One control message as relay messages, each at most [`RELAY_MESSAGE_MAX`] bytes. Each
    /// piece's plaintext is `index (u16 BE) || count (u16 BE) || up to MAX_RELAY_PLAINTEXT bytes`.
    pub fn seal_relay(&mut self, plaintext: &[u8]) -> Result<Vec<Vec<u8>>> {
        if plaintext.len() > MAX_CONTROL_PLAINTEXT {
            return Err(Error::TooLarge("transfer message"));
        }
        let count = plaintext.len().div_ceil(MAX_RELAY_PLAINTEXT).max(1);
        let count16 = u16::try_from(count).map_err(|_| Error::TooLarge("transfer message"))?;
        let mut out = Vec::with_capacity(count);
        let mut piece = Zeroizing::new(Vec::with_capacity(RELAY_HEADER_LEN + MAX_RELAY_PLAINTEXT));
        for index in 0..count {
            let start = index * MAX_RELAY_PLAINTEXT;
            let end = (start + MAX_RELAY_PLAINTEXT).min(plaintext.len());
            piece.clear();
            piece.extend_from_slice(&(index as u16).to_be_bytes());
            piece.extend_from_slice(&count16.to_be_bytes());
            piece.extend_from_slice(&plaintext[start..end]);
            let sealed = self.seal_raw(&piece)?;
            debug_assert!(sealed.len() <= RELAY_MESSAGE_MAX);
            out.push(sealed);
        }
        Ok(out)
    }

    /// One relay message from the other device: `Some` with the whole control message once its
    /// last piece opens, `None` while more pieces are due. A piece out of order, a gap in the
    /// counters inside one message, or a count that changes is refused and drops what was
    /// gathered.
    pub fn open_relay(&mut self, sealed: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>> {
        if sealed.len() > RELAY_MESSAGE_MAX {
            return Err(Error::TooLarge("relay message"));
        }
        let (counter, plain) = self.open_raw(sealed)?;
        let result = self.relay_in.push(counter, &plain);
        if result.is_err() {
            self.relay_in = RelayInbox::default();
        }
        result
    }

    pub fn send_relay(&mut self, message: &TransferWire) -> Result<Vec<Vec<u8>>> {
        self.seal_relay(&wire_json(message)?)
    }

    pub fn receive_relay(&mut self, sealed: &[u8]) -> Result<Option<TransferWire>> {
        match self.open_relay(sealed)? {
            Some(plain) => parse_wire(&plain).map(Some),
            None => Ok(None),
        }
    }
}

/// The pieces of one relay message gathered so far.
#[derive(Default)]
struct RelayInbox {
    buffer: Zeroizing<Vec<u8>>,
    /// `(next index, count, last counter)` while a message is incomplete.
    partial: Option<(u16, u16, u64)>,
}

impl RelayInbox {
    fn push(&mut self, counter: u64, plain: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let bad = || Error::Malformed("relay piece");
        if plain.len() < RELAY_HEADER_LEN || plain.len() > RELAY_HEADER_LEN + MAX_RELAY_PLAINTEXT {
            return Err(bad());
        }
        let index = u16::from_be_bytes([plain[0], plain[1]]);
        let count = u16::from_be_bytes([plain[2], plain[3]]);
        let data = &plain[RELAY_HEADER_LEN..];
        let max_count = MAX_CONTROL_PLAINTEXT.div_ceil(MAX_RELAY_PLAINTEXT) as u16;
        if count == 0 || count > max_count || index >= count {
            return Err(bad());
        }
        match self.partial {
            None if index != 0 => return Err(bad()),
            None => self.buffer.clear(),
            Some((next, want, last)) => {
                if index != next || count != want || Some(counter) != last.checked_add(1) {
                    return Err(bad());
                }
            }
        }
        // Every piece but the last is full.
        if index + 1 < count && data.len() != MAX_RELAY_PLAINTEXT {
            return Err(bad());
        }
        self.buffer.extend_from_slice(data);
        if self.buffer.len() > MAX_CONTROL_PLAINTEXT {
            return Err(Error::TooLarge("transfer message"));
        }
        if index + 1 == count {
            self.partial = None;
            let whole = Zeroizing::new(std::mem::take(&mut *self.buffer));
            return Ok(Some(whole));
        }
        self.partial = Some((index + 1, count, counter));
        Ok(None)
    }
}

fn wire_json(message: &TransferWire) -> Result<Zeroizing<Vec<u8>>> {
    Ok(Zeroizing::new(
        serde_json::to_vec(message).map_err(|_| Error::Malformed("transfer message"))?,
    ))
}

fn parse_wire(plain: &[u8]) -> Result<TransferWire> {
    serde_json::from_slice(plain).map_err(|_| Error::Malformed("transfer message"))
}

// ---------------------------------------------------------------------------------------------
// LAN framing.

/// What one LAN frame carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    /// A [`HandshakeInit`], a PAKE share or a PAKE confirmation, in the clear.
    Handshake = 0,
    /// A sealed channel message.
    Control = 1,
    /// `stream_id (u32 BE) || bytes of a bulk stream` ([`seal_stream`] output, already sealed).
    BulkChunk = 2,
}

/// The largest LAN frame body: a sealed control message, or a bulk chunk.
pub const MAX_FRAME: usize = MAX_CONTROL_PLAINTEXT + SEAL_OVERHEAD;

/// Writes `u32_be len || type || body`, where `len` counts the type and the body.
pub fn write_frame<W: Write>(out: &mut W, kind: FrameType, body: &[u8]) -> Result<()> {
    if body.len() > MAX_FRAME {
        return Err(Error::TooLarge("transfer frame"));
    }
    let len = (body.len() + 1) as u32;
    let io = |result: std::io::Result<()>| result.map_err(|err| Error::Io(err.to_string()));
    io(out.write_all(&len.to_be_bytes()))?;
    io(out.write_all(&[kind as u8]))?;
    io(out.write_all(body))?;
    Ok(())
}

/// Reads one frame. A length past [`MAX_FRAME`] or an unknown type is refused before its body is
/// read.
pub fn read_frame<R: Read>(input: &mut R) -> Result<(FrameType, Vec<u8>)> {
    let io = |result: std::io::Result<()>| result.map_err(|err| Error::Io(err.to_string()));
    let mut head = [0u8; 5];
    io(input.read_exact(&mut head))?;
    let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    if len == 0 || len - 1 > MAX_FRAME {
        return Err(Error::TooLarge("transfer frame"));
    }
    let kind = match head[4] {
        0 => FrameType::Handshake,
        1 => FrameType::Control,
        2 => FrameType::BulkChunk,
        _ => return Err(Error::Malformed("transfer frame")),
    };
    let mut body = vec![0u8; len - 1];
    io(input.read_exact(&mut body))?;
    Ok((kind, body))
}

// ---------------------------------------------------------------------------------------------
// Bulk streams: AES-256-GCM STREAM over raw bytes, 64 KiB chunks, as `archive`.

const STREAM_PREFIX_LEN: usize = 7;
const BULK_LABEL: &[u8] = b"tiny-transfer-bulk-v1";

/// What a sealed stream came to: `bytes` and `sha256` (of the ciphertext) go in a
/// [`BulkHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSummary {
    pub bytes: u64,
    pub sha256: [u8; 32],
    pub chunks: u64,
    pub plain_bytes: u64,
}

/// The associated data of one bulk stream in a session.
pub fn bulk_aad(session_id: &[u8; SESSION_ID_LEN], stream_id: u32) -> Vec<u8> {
    let mut aad = Vec::with_capacity(BULK_LABEL.len() + SESSION_ID_LEN + 4);
    aad.extend_from_slice(BULK_LABEL);
    aad.extend_from_slice(session_id);
    aad.extend_from_slice(&stream_id.to_be_bytes());
    aad
}

fn fill<R: Read>(reader: &mut R, buffer: &mut Vec<u8>, want: usize) -> Result<()> {
    buffer.clear();
    buffer.resize(want, 0);
    let mut filled = 0;
    while filled < want {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(Error::Io(err.to_string())),
        }
    }
    buffer.truncate(filled);
    Ok(())
}

/// Seals `input` under `key`: `nonce prefix (7) || chunk_0 || ... || chunk_n`, every chunk's
/// associated data `aad`. A key must seal one stream only.
pub fn seal_stream<R: Read, W: Write>(
    key: &ArchiveKey,
    aad: &[u8],
    mut input: R,
    mut out: W,
) -> Result<StreamSummary> {
    let prefix: [u8; STREAM_PREFIX_LEN] = random()?;
    let io = |result: std::io::Result<()>| result.map_err(|err| Error::Io(err.to_string()));
    io(out.write_all(&prefix))?;
    let mut hasher = Sha256::new();
    hasher.update(prefix);
    let mut encryptor = Some(EncryptorBE32::from_aead(
        Aes256Gcm::new(GenericArray::from_slice(key.as_bytes())),
        GenericArray::from_slice(&prefix),
    ));
    let mut current = Zeroizing::new(Vec::with_capacity(CHUNK));
    let mut next = Zeroizing::new(Vec::with_capacity(CHUNK));
    let mut summary = StreamSummary {
        bytes: STREAM_PREFIX_LEN as u64,
        sha256: [0; 32],
        chunks: 0,
        plain_bytes: 0,
    };
    fill(&mut input, &mut current, CHUNK)?;
    loop {
        fill(&mut input, &mut next, CHUNK)?;
        let last = next.is_empty();
        let payload = Payload { msg: &current, aad };
        let sealed = if last {
            encryptor
                .take()
                .ok_or(Error::Malformed("stream"))?
                .encrypt_last(payload)
        } else {
            encryptor
                .as_mut()
                .ok_or(Error::Malformed("stream"))?
                .encrypt_next(payload)
        }
        .map_err(|_| Error::Authentication)?;
        io(out.write_all(&sealed))?;
        hasher.update(&sealed);
        summary.bytes += sealed.len() as u64;
        summary.plain_bytes += current.len() as u64;
        summary.chunks += 1;
        if last {
            break;
        }
        std::mem::swap(&mut current, &mut next);
    }
    io(out.flush())?;
    summary.sha256 = hasher.finalize().into();
    Ok(summary)
}

/// Opens a stream [`seal_stream`] made, writing plaintext to `out` as each chunk authenticates.
/// `Ok` only if the whole stream authenticated, ended on its last chunk and held at most
/// `max_plain` bytes; on an error the caller must discard what was written.
pub fn open_stream<R: Read, W: Write>(
    key: &ArchiveKey,
    aad: &[u8],
    mut input: R,
    mut out: W,
    max_plain: u64,
) -> Result<StreamSummary> {
    let io = |result: std::io::Result<()>| result.map_err(|err| Error::Io(err.to_string()));
    let mut prefix = Vec::new();
    fill(&mut input, &mut prefix, STREAM_PREFIX_LEN)?;
    if prefix.len() != STREAM_PREFIX_LEN {
        return Err(Error::Malformed("stream: cut short"));
    }
    let mut hasher = Sha256::new();
    hasher.update(&prefix);
    let mut decryptor = Some(DecryptorBE32::from_aead(
        Aes256Gcm::new(GenericArray::from_slice(key.as_bytes())),
        GenericArray::from_slice(&prefix),
    ));
    let mut summary = StreamSummary {
        bytes: STREAM_PREFIX_LEN as u64,
        sha256: [0; 32],
        chunks: 0,
        plain_bytes: 0,
    };
    let mut current = Vec::with_capacity(CHUNK + TAG_LEN);
    let mut next = Vec::with_capacity(CHUNK + TAG_LEN);
    fill(&mut input, &mut current, CHUNK + TAG_LEN)?;
    loop {
        if current.len() < TAG_LEN {
            return Err(Error::Malformed("stream: cut short"));
        }
        fill(&mut input, &mut next, CHUNK + TAG_LEN)?;
        let last = next.is_empty();
        let payload = Payload { msg: &current, aad };
        let plain = Zeroizing::new(
            if last {
                decryptor
                    .take()
                    .ok_or(Error::Malformed("stream"))?
                    .decrypt_last(payload)
            } else {
                if current.len() != CHUNK + TAG_LEN {
                    return Err(Error::Malformed("stream: a short chunk before the end"));
                }
                decryptor
                    .as_mut()
                    .ok_or(Error::Malformed("stream"))?
                    .decrypt_next(payload)
            }
            .map_err(|_| Error::Authentication)?,
        );
        hasher.update(&current);
        summary.bytes += current.len() as u64;
        summary.chunks += 1;
        summary.plain_bytes += plain.len() as u64;
        if summary.plain_bytes > max_plain {
            return Err(Error::TooLarge("stream"));
        }
        io(out.write_all(&plain))?;
        if last {
            break;
        }
        std::mem::swap(&mut current, &mut next);
    }
    io(out.flush())?;
    summary.sha256 = hasher.finalize().into();
    Ok(summary)
}

// ---------------------------------------------------------------------------------------------
// Wire messages.

/// Add a device (both stay signed in) or move to it (the old one signs out after `Committed`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    #[default]
    Add,
    Move,
}

/// What the new device does with incoming settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsPolicy {
    /// Take them all (a fresh install).
    #[default]
    Apply,
    /// Take only what this device has not changed from the default.
    Merge,
    /// Take none.
    Skip,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformKind {
    #[default]
    Desktop,
    Mobile,
}

/// An account the new device already has, so the old device skips or offers a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingAccount {
    /// The network's word (`tiny`, `discord`, ...).
    pub network: String,
    /// The account id, or the Tiny server's origin.
    pub account: String,
}

/// The new device's first message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloNew {
    pub os: String,
    pub device_label: String,
    #[serde(default)]
    pub platform_kind: PlatformKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub existing_accounts: Vec<ExistingAccount>,
    /// Feature words the new device understands (`telegram_login_token`, `bulk_lan`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

/// One Tiny server the old device can hand over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TinyServerOffer {
    pub origin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    /// The server mints a fresh session for another device (`device_handoff`).
    #[serde(default)]
    pub device_handoff: bool,
    /// The account has end-to-end encrypted text on this device.
    #[serde(default)]
    pub e2ee: bool,
    /// The new device already has this server.
    #[serde(default)]
    pub already_on_new: bool,
}

/// One third-party account the old device can hand over (or only point at).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkOffer {
    pub network: String,
    pub account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Whether its session can travel in the chosen mode.
    #[serde(default)]
    pub transferable: bool,
    /// What the person should know before choosing it (Slack cookie rotation, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caveat: Option<String>,
}

/// How much of the settings would travel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsSummary {
    #[serde(default)]
    pub portable: u32,
    #[serde(default)]
    pub desktop_only: u32,
    #[serde(default)]
    pub custom_sounds: u32,
    #[serde(default)]
    pub shell_prefs: bool,
}

/// The old device's offer, after the person chose a mode and the scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferSummary {
    pub mode: TransferMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiny_servers: Vec<TinyServerOffer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<NetworkOffer>,
    #[serde(default)]
    pub settings_summary: SettingsSummary,
}

/// A fresh device the new device made for one Tiny server. Public keys only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TinyEnrollmentRequest {
    pub origin: String,
    pub device_id: String,
    /// Base64 of the new device's 65-byte public signing key.
    pub signature_pub: String,
    /// Base64url of SHA-256 of the new device's PKCE verifier.
    pub pkce_challenge: String,
}

/// A Telegram login token the new device exported (`auth.exportLoginToken`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramTokenRequest {
    pub account_id: String,
    /// Base64 of the token.
    pub login_token: SecretString,
}

/// The new device's keys and choices, after the old device approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyForTransfer {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiny_enrollments: Vec<TinyEnrollmentRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub telegram_tokens: Vec<TelegramTokenRequest>,
    #[serde(default)]
    pub settings_policy: SettingsPolicy,
}

/// Where one bulk stream's bytes come from and what they must be.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveTransferRef {
    pub stream_id: u32,
    /// Base64 of the 32-byte stream key.
    pub key: SecretString,
    pub bytes: u64,
    /// Base64 of SHA-256 of the ciphertext.
    pub sha256: String,
    pub chunks: u64,
}

impl std::fmt::Debug for ArchiveTransferRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveTransferRef")
            .field("stream_id", &self.stream_id)
            .field("bytes", &self.bytes)
            .field("chunks", &self.chunks)
            .finish_non_exhaustive()
    }
}

/// A Tiny account's end-to-end encrypted history and trust: the sealed history archive
/// ([`crate::archive`], which carries the public pins and verified safety numbers), and, for a
/// receiver that wants them before the archive arrives, the public trust pins and the call
/// verifications (`verified.json`). Never a private key or MLS state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct E2eeBundlePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveTransferRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_trust: Option<crate::identity::Trust>,
    /// The call safety-number verifications file, as JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_json: Option<serde_json::Value>,
}

/// What the old device did for one Tiny server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TinyHandoffResult {
    pub origin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_name: String,
    /// The single-use code the new device redeems with its PKCE verifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_code: Option<SecretString>,
    /// Move mode, server without `device_handoff` (404) only: the old session's token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_token: Option<SecretString>,
    /// No session travels: the new device shows a sign-in button.
    #[serde(default)]
    pub sign_in_required: bool,
    /// Base64 of the old device's cross-signature over the new device's key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve_signer: Option<crate::link::ApproveSigner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<E2eeBundlePayload>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramHandoffOutcome {
    Accepted,
    /// The new device must ask for the account's 2FA password.
    Needs2fa,
    /// Telegram refused: the new device shows its QR sign-in.
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramHandoffResult {
    pub account_id: String,
    pub outcome: TelegramHandoffOutcome,
}

/// A third-party session that travels as it is (Discord; Slack, Teams, Google Messages in Move
/// mode or by opt-in).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtherSessionTransfer {
    pub network: String,
    pub account: String,
    /// The adapter's saved session, as chatd's `session` module keeps it.
    pub session: SecretString,
}

/// One setting row (`protocol::settings::Setting`), checked by `settings::valid` on arrival.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferredSetting {
    #[serde(default)]
    pub scope: String,
    pub key: String,
    pub value: String,
}

/// One custom sound: its row and the file a bulk stream (or the offline file) carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferredSoundMeta {
    /// Sixteen lower-case hex characters: the start of `sha256`.
    pub id: String,
    pub name: String,
    pub bytes: u64,
    /// Lower-case hex SHA-256 of the `.wav` file.
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<ArchiveTransferRef>,
}

impl TransferredSoundMeta {
    /// Whether `data` is this sound: its length, its hash, an id that is the hash's start.
    pub fn matches(&self, data: &[u8]) -> bool {
        let hash: String = Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        valid_sound_id(&self.id)
            && data.len() as u64 == self.bytes
            && self.sha256 == hash
            && hash.starts_with(&self.id)
    }
}

fn valid_sound_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Everything the old device sends once approved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransferPayload {
    pub mode: TransferMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiny_handoffs: Vec<TinyHandoffResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub telegram_results: Vec<TelegramHandoffResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_sessions: Vec<OtherSessionTransfer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<TransferredSetting>,
    /// The shell's portable preferences, as the shell writes them. Opaque here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_prefs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_sounds: Vec<TransferredSoundMeta>,
    /// Conversation keys starred on the old device.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starred: Vec<String>,
    /// Group keys collapsed on the old device.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collapsed: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkKind {
    Archive,
    Sound,
}

/// A bulk stream about to follow on the LAN connection (or as a relay blob).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkHeader {
    pub kind: BulkKind,
    pub stream: ArchiveTransferRef,
}

/// What one account came to on the new device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedResult {
    pub network: String,
    pub account: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The new device committed its import. Only after this may the old device sign anything out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedSummary {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<CommittedResult>,
}

/// What the two devices say on the channel, in order: `hello_new` (new to old), `offer_summary`
/// (old to new), `ready_for_transfer` (new to old), `transfer_payload` and `bulk_header`s (old to
/// new), `committed` (new to old). `abort` from either at any point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum TransferWire {
    HelloNew(HelloNew),
    OfferSummary(OfferSummary),
    ReadyForTransfer(ReadyForTransfer),
    TransferPayload(Box<TransferPayload>),
    BulkHeader(BulkHeader),
    Committed(CommittedSummary),
    Abort { reason: String },
}

// ---------------------------------------------------------------------------------------------
// The offline transfer file.

/// What every offline transfer file starts with.
pub const TNYT1_MAGIC: &[u8; 5] = b"TNYT1";
const TNYT1_SALT_LEN: usize = 16;
pub const TNYT1_HEADER_LEN: usize = TNYT1_MAGIC.len() + TNYT1_SALT_LEN + 12;
const TNYT1_LABEL: &[u8] = b"tiny-transfer-file-v1";
/// The bundle format inside the file.
pub const TNYT1_VERSION: u32 = 1;
/// The largest bundle a file may hold (custom sounds are most of it).
pub const MAX_TNYT1_PLAINTEXT: u64 = 64 * 1024 * 1024;
/// The shortest passphrase a new file takes.
pub const MIN_PASSPHRASE_CHARS: usize = 12;

/// One custom sound inside the offline file, with its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineSound {
    pub meta: TransferredSoundMeta,
    #[serde(with = "b64")]
    pub data: Vec<u8>,
}

/// What an offline transfer file holds. Never a Tiny private key, MLS state or a Signal vault:
/// Tiny servers travel as origins for a sign-in button.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OfflineTransferBundle {
    pub v: u32,
    #[serde(default)]
    pub created: String,
    pub mode: TransferMode,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_os: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<TransferredSetting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_prefs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_sounds: Vec<OfflineSound>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_sessions: Vec<OtherSessionTransfer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiny_servers: Vec<TinyServerOffer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starred: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collapsed: Vec<String>,
}

impl OfflineTransferBundle {
    /// An empty bundle of this version.
    pub fn new(mode: TransferMode) -> OfflineTransferBundle {
        OfflineTransferBundle {
            v: TNYT1_VERSION,
            created: String::new(),
            mode,
            from_label: String::new(),
            from_os: String::new(),
            settings: Vec::new(),
            shell_prefs: None,
            custom_sounds: Vec::new(),
            other_sessions: Vec::new(),
            tiny_servers: Vec::new(),
            starred: Vec::new(),
            collapsed: Vec::new(),
        }
    }

    fn validate(&self) -> Result<()> {
        if self.v != TNYT1_VERSION {
            return Err(Error::UnsupportedVersion);
        }
        if self
            .custom_sounds
            .iter()
            .any(|sound| !sound.meta.matches(&sound.data))
        {
            return Err(Error::Malformed("transfer file: a sound does not match"));
        }
        Ok(())
    }
}

mod b64 {
    use super::STANDARD;
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

/// An offline file's header: its salt and Argon2id cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tnyt1Header {
    pub salt: [u8; TNYT1_SALT_LEN],
    pub params: Params,
}

impl Tnyt1Header {
    pub fn new(params: Params) -> Result<Tnyt1Header> {
        Ok(Tnyt1Header {
            salt: random()?,
            params,
        })
    }

    pub fn to_bytes(&self) -> [u8; TNYT1_HEADER_LEN] {
        let mut out = [0u8; TNYT1_HEADER_LEN];
        out[..5].copy_from_slice(TNYT1_MAGIC);
        out[5..21].copy_from_slice(&self.salt);
        out[21..25].copy_from_slice(&self.params.memory_kib.to_be_bytes());
        out[25..29].copy_from_slice(&self.params.passes.to_be_bytes());
        out[29..33].copy_from_slice(&self.params.lanes.to_be_bytes());
        out
    }

    /// The first [`TNYT1_HEADER_LEN`] bytes of a file, with the same cost bounds as an encrypted
    /// backup (`crate::backup`). Never panics.
    pub fn parse(bytes: &[u8]) -> Result<Tnyt1Header> {
        if bytes.len() < TNYT1_HEADER_LEN || &bytes[..5] != TNYT1_MAGIC {
            return Err(Error::Malformed("transfer file"));
        }
        let word = |at: usize| {
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let params = Params {
            memory_kib: word(21),
            passes: word(25),
            lanes: word(29),
        };
        use crate::backup::{MAX_LANES, MAX_MEMORY_KIB, MAX_PASSES};
        let fair = (1..=MAX_LANES).contains(&params.lanes)
            && (1..=MAX_PASSES).contains(&params.passes)
            && (8 * params.lanes..=MAX_MEMORY_KIB).contains(&params.memory_kib);
        if !fair {
            return Err(Error::Malformed("transfer file cost"));
        }
        let mut salt = [0u8; TNYT1_SALT_LEN];
        salt.copy_from_slice(&bytes[5..21]);
        Ok(Tnyt1Header { salt, params })
    }

    fn key(&self, passphrase: &str) -> Result<ArchiveKey> {
        let params = argon2::Params::new(
            self.params.memory_kib,
            self.params.passes,
            self.params.lanes,
            Some(32),
        )
        .map_err(|_| Error::Malformed("transfer file cost"))?;
        let mut key = Zeroizing::new([0u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), &self.salt, &mut *key)
            .map_err(|_| Error::Malformed("transfer file cost"))?;
        Ok(ArchiveKey::from_bytes(*key))
    }

    fn aad(&self) -> Vec<u8> {
        let mut aad = Vec::with_capacity(TNYT1_LABEL.len() + TNYT1_HEADER_LEN);
        aad.extend_from_slice(TNYT1_LABEL);
        aad.extend_from_slice(&self.to_bytes());
        aad
    }
}

/// Whether a passphrase is long enough for a new file.
pub fn passphrase_ok(passphrase: &str) -> bool {
    passphrase.chars().count() >= MIN_PASSPHRASE_CHARS
}

/// Writes `bundle` as a `TNYT1` file under `passphrase` with the default cost (Argon2id, 64 MiB,
/// 3 passes, 1 lane).
pub fn write_tnyt1<W: Write>(
    bundle: &OfflineTransferBundle,
    passphrase: &str,
    out: W,
) -> Result<StreamSummary> {
    write_tnyt1_with(bundle, passphrase, Params::default(), out)
}

/// [`write_tnyt1`] with a given cost (tests use a cheap one).
pub fn write_tnyt1_with<W: Write>(
    bundle: &OfflineTransferBundle,
    passphrase: &str,
    params: Params,
    mut out: W,
) -> Result<StreamSummary> {
    if !passphrase_ok(passphrase) {
        return Err(Error::Malformed(
            "transfer passphrase: at least 12 characters",
        ));
    }
    bundle.validate()?;
    let json =
        Zeroizing::new(serde_json::to_vec(bundle).map_err(|_| Error::Malformed("transfer file"))?);
    if json.len() as u64 > MAX_TNYT1_PLAINTEXT {
        return Err(Error::TooLarge("transfer file"));
    }
    let header = Tnyt1Header::new(params)?;
    // Parse back what was made, so a cost this build would refuse to read is never written.
    Tnyt1Header::parse(&header.to_bytes())?;
    let key = header.key(passphrase)?;
    out.write_all(&header.to_bytes())
        .map_err(|err| Error::Io(err.to_string()))?;
    let mut summary = seal_stream(&key, &header.aad(), json.as_slice(), &mut out)?;
    summary.bytes += TNYT1_HEADER_LEN as u64;
    Ok(summary)
}

/// Reads a `TNYT1` file. A wrong passphrase, a changed byte anywhere (the header included), a
/// file cut short or a bundle that does not check out fails, and nothing is returned.
pub fn read_tnyt1<R: Read>(mut input: R, passphrase: &str) -> Result<OfflineTransferBundle> {
    let mut head = Vec::new();
    fill(&mut input, &mut head, TNYT1_HEADER_LEN)?;
    let header = Tnyt1Header::parse(&head)?;
    let key = header.key(passphrase)?;
    let mut plain = Zeroizing::new(Vec::new());
    open_stream(&key, &header.aad(), input, &mut *plain, MAX_TNYT1_PLAINTEXT)?;
    let bundle: OfflineTransferBundle =
        serde_json::from_slice(&plain).map_err(|_| Error::Malformed("transfer file"))?;
    bundle.validate()?;
    Ok(bundle)
}

// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn lan() -> Vec<SocketAddr> {
        vec![
            "192.168.1.20:47001".parse().unwrap(),
            "[fe80::1]:47001".parse().unwrap(),
        ]
    }

    fn pair(role: TransferRole) -> (TransferPending, TransferChannel, TransferChannel) {
        let pending = TransferPending::create(
            role,
            lan(),
            Some("https://tiny.example/v1/transfer/abc".into()),
        )
        .unwrap();
        let code = TransferCode::parse(&pending.code().encode()).unwrap();
        let (init, responder) = join_transfer(&code).unwrap();
        let init = HandshakeInit::parse(&init.to_bytes()).unwrap();
        let initiator = pending.accept(&init).unwrap();
        (pending, initiator, responder)
    }

    #[test]
    fn a_code_reads_back_exactly() {
        for role in [TransferRole::New, TransferRole::Old] {
            for relay in [
                None,
                Some("https://tiny.example/v1/transfer/tok".to_owned()),
            ] {
                let pending = TransferPending::create(role, lan(), relay.clone()).unwrap();
                let text = pending.code().encode();
                assert!(text.starts_with(CODE_PREFIX));
                let back = TransferCode::parse(&text).unwrap();
                assert_eq!(&back, pending.code());
                assert_eq!(back.relay_url, relay);
                assert_eq!(back.lan, lan());
                // Wrapped over lines, it still reads.
                let wrapped: String = text
                    .chars()
                    .enumerate()
                    .flat_map(|(i, c)| if i % 20 == 19 { vec![c, '\n'] } else { vec![c] })
                    .collect();
                assert_eq!(TransferCode::parse(&wrapped).unwrap(), back);
            }
        }
        let pending = TransferPending::create(TransferRole::Old, vec![], None).unwrap();
        assert!(TransferCode::parse(&pending.code().encode())
            .unwrap()
            .lan
            .is_empty());
        assert!(!format!("{:?}", pending.code()).contains("secret"));
    }

    fn raw_code(mutate: impl FnOnce(&mut Vec<u8>)) -> String {
        let pending = TransferPending::create(TransferRole::Old, lan(), None).unwrap();
        let text = pending.code().encode();
        let mut bytes = URL_SAFE_NO_PAD
            .decode(text.strip_prefix(CODE_PREFIX).unwrap())
            .unwrap();
        mutate(&mut bytes);
        format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes))
    }

    #[test]
    fn malformed_codes_are_refused() {
        assert!(TransferCode::parse("").is_err());
        assert!(TransferCode::parse("tiny-link-1.AAAA").is_err());
        assert!(TransferCode::parse(&format!("{CODE_PREFIX}!!!")).is_err());
        assert!(TransferCode::parse(&format!("{CODE_PREFIX}{}", "A".repeat(5000))).is_err());
        // Wrong version.
        assert!(matches!(
            TransferCode::parse(&raw_code(|b| b[0] = 2)),
            Err(Error::UnsupportedVersion)
        ));
        // Unknown flag bits.
        assert!(TransferCode::parse(&raw_code(|b| b[1] |= 0x80)).is_err());
        // A key that is not a point.
        assert!(TransferCode::parse(&raw_code(|b| b[18..51].fill(0xff))).is_err());
        assert!(TransferCode::parse(&raw_code(|b| b[18] = 4)).is_err());
        // Trailing bytes, a cut, too many addresses, a bad family, port 0.
        assert!(TransferCode::parse(&raw_code(|b| b.push(0))).is_err());
        assert!(TransferCode::parse(&raw_code(|b| {
            b.pop();
        }))
        .is_err());
        let lan_at = FIXED_LEN - 1;
        assert!(TransferCode::parse(&raw_code(|b| b[lan_at] = 7)).is_err());
        assert!(TransferCode::parse(&raw_code(|b| b[lan_at + 1] = 5)).is_err());
        assert!(TransferCode::parse(&raw_code(|b| {
            // count, family 4, four address bytes, then the port.
            b[lan_at + 6] = 0;
            b[lan_at + 7] = 0;
        }))
        .is_err());
        // has_relay set but nothing follows.
        assert!(TransferCode::parse(&raw_code(|b| b[1] |= FLAG_RELAY)).is_err());
    }

    #[test]
    fn relay_addresses_are_checked() {
        for good in [
            "https://tiny.example/v1/transfer/abc",
            "https://tiny.example:8443/v1/transfer/abc",
            "http://127.0.0.1:8080/v1/transfer/abc",
            "http://[::1]:8080/x",
            "http://localhost/x",
        ] {
            assert!(validate_relay_url(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "http://tiny.example/v1/transfer/abc",
            "http://localhost.evil.example/x",
            "http://127.0.0.10/x",
            "ftp://tiny.example/",
            "https://",
            "https:///path",
            "https://user@tiny.example/",
            "https://tiny.example/a b",
            "https://tiny.example/\u{7}",
        ] {
            assert!(validate_relay_url(bad).is_err(), "{bad}");
        }
        let long = format!("https://tiny.example/{}", "a".repeat(MAX_RELAY_URL));
        assert!(validate_relay_url(&long).is_err());
        assert!(
            TransferPending::create(TransferRole::New, vec![], Some("http://evil/".into()))
                .is_err()
        );
        let too_many = vec!["10.0.0.1:1".parse().unwrap(); MAX_LAN_ADDRS + 1];
        assert!(TransferPending::create(TransferRole::New, too_many, None).is_err());
    }

    #[test]
    fn both_sides_agree_and_talk_both_ways() {
        for role in [TransferRole::New, TransferRole::Old] {
            let (_, mut initiator, mut responder) = pair(role);
            assert_eq!(initiator.role(), role);
            assert_eq!(responder.role(), role.other());
            let digits = initiator.check_digits().unwrap().to_owned();
            assert_eq!(digits.len(), 6);
            assert_eq!(Some(digits.as_str()), responder.check_digits());
            let a = initiator.seal(b"hello").unwrap();
            assert_eq!(&*responder.open(&a).unwrap(), b"hello");
            let b = responder.seal(b"back").unwrap();
            assert_eq!(&*initiator.open(&b).unwrap(), b"back");
        }
    }

    #[test]
    fn replays_reorders_and_reflections_do_not_open() {
        let (_, mut new, mut old) = pair(TransferRole::New);
        let first = new.seal(b"one").unwrap();
        let second = new.seal(b"two").unwrap();
        // Reflection: my own message back to me.
        assert!(new.open(&first).is_err());
        assert_eq!(&*old.open(&second).unwrap(), b"two");
        // Reorder (older counter) and replay.
        assert!(old.open(&first).is_err());
        assert!(old.open(&second).is_err());
        // A changed bit.
        let mut third = new.seal(b"three").unwrap();
        let last = third.len() - 1;
        third[last] ^= 1;
        assert!(old.open(&third).is_err());
    }

    #[test]
    fn a_forged_answer_or_a_swapped_code_yields_nothing() {
        let pending = TransferPending::create(TransferRole::New, vec![], None).unwrap();
        let code = TransferCode::parse(&pending.code().encode()).unwrap();
        let (init, mut old) = join_transfer(&code).unwrap();
        // An attacker answers with their own key: the initiator gets a channel nothing opens on.
        let other = TransferPending::create(TransferRole::New, vec![], None).unwrap();
        let (_, mut attacker) = join_transfer(other.code()).unwrap();
        let mut forged = init;
        forged.transcript_nonce[0] ^= 1;
        let mut new = pending.accept(&forged).unwrap();
        assert_ne!(new.check_digits(), old.check_digits());
        assert!(new.open(&old.seal(b"x").unwrap()).is_err());
        assert!(new.open(&attacker.seal(b"x").unwrap()).is_err());
        // The code's own key reflected as the answer is refused.
        let reflected = HandshakeInit {
            resp_pub: pending.code().init_pub,
            transcript_nonce: [0; 16],
        };
        assert!(pending.accept(&reflected).is_err());
        assert!(HandshakeInit::parse(&[0u8; HANDSHAKE_LEN]).is_err());
        assert!(HandshakeInit::parse(&[2u8; 10]).is_err());
    }

    #[test]
    fn three_wrong_digit_entries_kill_the_channel() {
        let (_, mut new, mut old) = pair(TransferRole::New);
        let right = new.check_digits().unwrap().to_owned();
        let wrong = if right == "000000" {
            "111111"
        } else {
            "000000"
        };
        assert!(!old.is_confirmed());
        assert_eq!(old.confirm_digits(wrong).unwrap(), false);
        assert_eq!(
            old.confirm_digits(&format!("{} {}", &right[..3], &right[3..]))
                .unwrap(),
            true
        );
        assert!(old.is_confirmed());

        let (_, new2, mut old2) = pair(TransferRole::New);
        let _ = new2;
        assert_eq!(old2.confirm_digits(wrong).unwrap(), false);
        assert_eq!(old2.confirm_digits(wrong).unwrap(), false);
        assert!(old2.confirm_digits(wrong).is_err());
        assert!(old2.confirm_digits(&right).is_err());
        assert!(old2.seal(b"x").is_err());
        let msg = new.seal(b"x").unwrap();
        let _ = old.open(&msg).unwrap();
    }

    #[test]
    fn wire_messages_travel_as_json() {
        let (_, mut new, mut old) = pair(TransferRole::Old);
        let hello = TransferWire::HelloNew(HelloNew {
            os: "Android 15".into(),
            device_label: "Pixel".into(),
            platform_kind: PlatformKind::Mobile,
            existing_accounts: vec![],
            capabilities: vec!["bulk_lan".into()],
        });
        let sealed = new.send(&hello).unwrap();
        assert_eq!(old.receive(&sealed).unwrap(), hello);
        let text = serde_json::to_string(&hello).unwrap();
        assert!(text.contains(r#""t":"hello_new""#), "{text}");
        let payload = TransferWire::TransferPayload(Box::new(TransferPayload {
            mode: TransferMode::Move,
            tiny_handoffs: vec![TinyHandoffResult {
                origin: "https://tiny.example".into(),
                user_id: "u1".into(),
                server_name: String::new(),
                grant_code: Some(SecretString::new("grant-secret")),
                legacy_token: None,
                sign_in_required: false,
                cross_signature: None,
                approve_signer: None,
                e2ee: None,
            }],
            telegram_results: vec![],
            other_sessions: vec![OtherSessionTransfer {
                network: "discord".into(),
                account: "1".into(),
                session: SecretString::new("token-secret"),
            }],
            settings: vec![TransferredSetting {
                scope: String::new(),
                key: "accent".into(),
                value: "teal".into(),
            }],
            shell_prefs: None,
            custom_sounds: vec![],
            starred: vec![],
            collapsed: vec![],
        }));
        let debug = format!("{payload:?}");
        assert!(
            !debug.contains("grant-secret") && !debug.contains("token-secret"),
            "{debug}"
        );
        let sealed = old.send(&payload).unwrap();
        assert_eq!(new.receive(&sealed).unwrap(), payload);
        let abort: TransferWire =
            serde_json::from_str(r#"{"t":"abort","reason":"cancelled"}"#).unwrap();
        assert_eq!(
            abort,
            TransferWire::Abort {
                reason: "cancelled".into()
            }
        );
    }

    #[test]
    fn control_messages_are_bounded() {
        let (_, mut new, mut old) = pair(TransferRole::New);
        let big = vec![7u8; MAX_CONTROL_PLAINTEXT];
        let sealed = new.seal(&big).unwrap();
        assert_eq!(old.open(&sealed).unwrap().len(), MAX_CONTROL_PLAINTEXT);
        assert!(new.seal(&vec![0u8; MAX_CONTROL_PLAINTEXT + 1]).is_err());
    }

    #[test]
    fn relay_pieces_fit_the_relay_and_reassemble() {
        let (_, mut new, mut old) = pair(TransferRole::New);
        for len in [
            0,
            1,
            MAX_RELAY_PLAINTEXT,
            MAX_RELAY_PLAINTEXT + 1,
            100_000,
            MAX_CONTROL_PLAINTEXT,
        ] {
            let message: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let pieces = new.seal_relay(&message).unwrap();
            assert_eq!(pieces.len(), len.div_ceil(MAX_RELAY_PLAINTEXT).max(1));
            let mut whole = None;
            for (i, piece) in pieces.iter().enumerate() {
                assert!(piece.len() <= RELAY_MESSAGE_MAX, "{}", piece.len());
                assert!(piece.len() <= 16 * 1024);
                let got = old.open_relay(piece).unwrap();
                assert_eq!(got.is_some(), i + 1 == pieces.len());
                whole = got;
            }
            assert_eq!(whole.unwrap().as_slice(), message.as_slice());
        }
        // A dropped piece inside one message is refused.
        let message = vec![1u8; 3 * MAX_RELAY_PLAINTEXT];
        let pieces = new.seal_relay(&message).unwrap();
        assert!(old.open_relay(&pieces[0]).unwrap().is_none());
        assert!(old.open_relay(&pieces[2]).is_err());
        // A message starting mid-way is refused; the next whole one reads.
        let pieces = new.seal_relay(&message).unwrap();
        assert!(old.open_relay(&pieces[1]).is_err());
        let wire = TransferWire::Committed(CommittedSummary::default());
        let pieces = new.send_relay(&wire).unwrap();
        assert_eq!(pieces.len(), 1);
        assert_eq!(old.receive_relay(&pieces[0]).unwrap(), Some(wire));
        assert!(new
            .seal_relay(&vec![0u8; MAX_CONTROL_PLAINTEXT + 1])
            .is_err());
    }

    #[test]
    fn spake2_constants_are_the_rfc_points() {
        let m = spake_constant(SPAKE2_M).unwrap();
        let n = spake_constant(SPAKE2_N).unwrap();
        assert_ne!(m, n);
        assert_eq!(
            hex_bytes(SPAKE2_M).unwrap(),
            encode_point(&m, true).unwrap()
        );
        assert_eq!(
            hex_bytes(SPAKE2_N).unwrap(),
            encode_point(&n, true).unwrap()
        );
    }

    fn pake(pin_new: &str, pin_old: &str) -> Result<(TransferChannel, TransferChannel)> {
        let session = [9u8; 16];
        let new = LanPake::start(TransferRole::New, session, pin_new)?;
        let old = LanPake::start(TransferRole::Old, session, pin_old)?;
        let (pa, pb) = (new.message(), old.message());
        let new = new.finish(&pb)?;
        let old = old.finish(&pa)?;
        let (ca, cb) = (new.confirmation(), old.confirmation());
        let old = old.verify(&ca)?;
        let new = new.verify(&cb)?;
        Ok((new, old))
    }

    #[test]
    fn spake2_with_the_same_pin_opens_a_channel() {
        let pin = generate_pin().unwrap();
        assert!(valid_pin(&pin));
        let (mut new, mut old) = pake(&pin, &pin).unwrap();
        assert_eq!(new.auth(), ChannelAuth::Pake);
        assert!(new.check_digits().is_none());
        assert!(old.is_confirmed());
        let sealed = new.seal(b"hello").unwrap();
        assert_eq!(&*old.open(&sealed).unwrap(), b"hello");
        let sealed = old.seal(b"back").unwrap();
        assert_eq!(&*new.open(&sealed).unwrap(), b"back");
        let mine = new.seal(b"me").unwrap();
        assert!(new.open(&mine).is_err());
    }

    #[test]
    fn spake2_with_a_wrong_pin_fails_confirmation() {
        assert!(matches!(
            pake("123456", "123457"),
            Err(Error::Authentication)
        ));
        // Different sessions with the same PIN do not agree either.
        let new = LanPake::start(TransferRole::New, [1; 16], "123456").unwrap();
        let old = LanPake::start(TransferRole::Old, [2; 16], "123456").unwrap();
        let (pa, pb) = (new.message(), old.message());
        let new = new.finish(&pb).unwrap();
        let old = old.finish(&pa).unwrap();
        assert!(old.verify(&new.confirmation()).is_err());
        for bad in ["12345", "1234567", "12345a", "", "１２３４５６"] {
            assert!(
                LanPake::start(TransferRole::New, [0; 16], bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn spake2_refuses_bad_points() {
        let session = [3u8; 16];
        let start = || LanPake::start(TransferRole::New, session, "424242").unwrap();
        // Not a point, the identity's encoding, the wrong length.
        assert!(start().finish(&[0u8; PAKE_MESSAGE_LEN]).is_err());
        assert!(start().finish(&[0u8]).is_err());
        assert!(start().finish(&[2u8; 10]).is_err());
        let mut not_on_curve = [0xffu8; PAKE_MESSAGE_LEN];
        not_on_curve[0] = 2;
        assert!(start().finish(&not_on_curve).is_err());
        // My own share reflected.
        let me = start();
        let mine = me.message();
        assert!(me.finish(&mine).is_err());
        // A share of exactly w*N makes K the identity: refused.
        let w = pake_w("424242", &session).unwrap();
        let wn = spake_constant(SPAKE2_N).unwrap() * w;
        let wn = encode_point(&wn, true).unwrap();
        assert!(start().finish(&wn).is_err());
    }

    #[test]
    fn frames_round_trip_and_are_bounded() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, FrameType::Control, b"sealed").unwrap();
        write_frame(&mut buffer, FrameType::BulkChunk, &[1, 2, 3]).unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            (FrameType::Control, b"sealed".to_vec())
        );
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            (FrameType::BulkChunk, vec![1, 2, 3])
        );
        let huge = ((MAX_FRAME + 2) as u32).to_be_bytes();
        let mut bad = huge.to_vec();
        bad.push(1);
        assert!(read_frame(&mut bad.as_slice()).is_err());
        assert!(read_frame(&mut [0, 0, 0, 1, 9].as_slice()).is_err());
        assert!(read_frame(&mut [0, 0, 0, 0, 1].as_slice()).is_err());
    }

    #[test]
    fn bulk_streams_round_trip_and_fail_when_changed() {
        let key = ArchiveKey::generate().unwrap();
        let aad = bulk_aad(&[5; 16], 1);
        for len in [0usize, 1, CHUNK, CHUNK + 1, 3 * CHUNK + 17] {
            let data: Vec<u8> = (0..len).map(|i| (i % 13) as u8).collect();
            let mut sealed = Vec::new();
            let summary = seal_stream(&key, &aad, data.as_slice(), &mut sealed).unwrap();
            assert_eq!(summary.bytes, sealed.len() as u64);
            assert_eq!(summary.plain_bytes, len as u64);
            let mut plain = Vec::new();
            let opened = open_stream(&key, &aad, sealed.as_slice(), &mut plain, u64::MAX).unwrap();
            assert_eq!(plain, data);
            assert_eq!(opened, summary);
            // Another stream id does not open it.
            assert!(open_stream(
                &key,
                &bulk_aad(&[5; 16], 2),
                sealed.as_slice(),
                std::io::sink(),
                u64::MAX
            )
            .is_err());
            // Cut short.
            if len > CHUNK {
                let cut = &sealed[..sealed.len() - TAG_LEN - 1];
                assert!(open_stream(&key, &aad, cut, std::io::sink(), u64::MAX).is_err());
                let whole_chunks = &sealed[..STREAM_PREFIX_LEN + CHUNK + TAG_LEN];
                assert!(open_stream(&key, &aad, whole_chunks, std::io::sink(), u64::MAX).is_err());
            }
        }
        let mut sealed = Vec::new();
        seal_stream(&key, &aad, [1u8; 100].as_slice(), &mut sealed).unwrap();
        assert!(open_stream(&key, &aad, sealed.as_slice(), std::io::sink(), 99).is_err());
    }

    fn cheap() -> Params {
        Params {
            memory_kib: 64,
            passes: 1,
            lanes: 1,
        }
    }

    fn bundle() -> OfflineTransferBundle {
        let wav = b"RIFF....WAVEfmt fake".to_vec();
        let hash: String = Sha256::digest(&wav)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut bundle = OfflineTransferBundle::new(TransferMode::Add);
        bundle.created = "2026-11-29T00:00:00Z".into();
        bundle.settings.push(TransferredSetting {
            scope: String::new(),
            key: "dark_theme".into(),
            value: "nord".into(),
        });
        bundle.custom_sounds.push(OfflineSound {
            meta: TransferredSoundMeta {
                id: hash[..16].to_owned(),
                name: "Ding".into(),
                bytes: wav.len() as u64,
                sha256: hash,
                stream: None,
            },
            data: wav,
        });
        bundle.tiny_servers.push(TinyServerOffer {
            origin: "https://tiny.example".into(),
            server_name: "Example".into(),
            user_id: String::new(),
            device_handoff: false,
            e2ee: true,
            already_on_new: false,
        });
        bundle.shell_prefs = Some(serde_json::json!({"pins": ["a"]}));
        bundle
    }

    const PASS: &str = "correct horse battery staple";

    #[test]
    fn a_transfer_file_reads_back() {
        let mut file = Vec::new();
        let summary = write_tnyt1_with(&bundle(), PASS, cheap(), &mut file).unwrap();
        assert_eq!(summary.bytes, file.len() as u64);
        assert_eq!(&file[..5], TNYT1_MAGIC);
        assert_eq!(read_tnyt1(file.as_slice(), PASS).unwrap(), bundle());
    }

    #[test]
    fn a_transfer_file_refuses_a_wrong_passphrase_a_short_one_and_tampering() {
        assert!(write_tnyt1_with(&bundle(), "short pass", cheap(), Vec::new()).is_err());
        let mut file = Vec::new();
        write_tnyt1_with(&bundle(), PASS, cheap(), &mut file).unwrap();
        assert!(matches!(
            read_tnyt1(file.as_slice(), "correct horse battery stapler"),
            Err(Error::Authentication)
        ));
        // A changed byte in the ciphertext.
        let mut changed = file.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        assert!(read_tnyt1(changed.as_slice(), PASS).is_err());
        // A changed salt or cost in the header (it is the associated data too).
        let mut changed = file.clone();
        changed[6] ^= 1;
        assert!(read_tnyt1(changed.as_slice(), PASS).is_err());
        let mut changed = file.clone();
        changed[24] = 128;
        assert!(read_tnyt1(changed.as_slice(), PASS).is_err());
        // Cut short, the wrong magic, a cost no reader takes.
        assert!(read_tnyt1(&file[..file.len() - 1], PASS).is_err());
        assert!(read_tnyt1(&file[..TNYT1_HEADER_LEN], PASS).is_err());
        let mut changed = file.clone();
        changed[..5].copy_from_slice(b"TNYB1");
        assert!(read_tnyt1(changed.as_slice(), PASS).is_err());
        let mut changed = file;
        changed[21..25].copy_from_slice(&(crate::backup::MAX_MEMORY_KIB + 1).to_be_bytes());
        assert!(read_tnyt1(changed.as_slice(), PASS).is_err());
        // A sound whose bytes do not match its hash is never written.
        let mut bad = bundle();
        bad.custom_sounds[0].data.push(0);
        assert!(write_tnyt1_with(&bad, PASS, cheap(), Vec::new()).is_err());
    }

    #[test]
    fn the_default_file_cost_is_argon2id_64_mib_3_passes_1_lane() {
        assert_eq!(
            Params::default(),
            Params {
                memory_kib: 64 * 1024,
                passes: 3,
                lanes: 1
            }
        );
    }
}
