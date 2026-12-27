//! Fluxer gives LiveKit's shared key provider the grant string as UTF-8.
//! The room uses key index zero and does not ratchet it.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes128Gcm, KeyInit, Nonce};
use sha2::{Digest, Sha256};

pub(super) struct Key(Aes128Gcm);

impl Key {
    pub fn new(secret: &str) -> Self {
        let mut key = [0; 16];
        pbkdf2::pbkdf2_hmac::<Sha256>(secret.as_bytes(), b"LKFrameEncryptionKey", 100_000, &mut key);
        Self(Aes128Gcm::new((&key).into()))
    }

    pub fn seal(&self, opus: &[u8], ssrc: u32, time: u32, count: u32) -> Option<Vec<u8>> {
        let (prefix, payload) = opus.split_at_checked(1)?;
        let mut iv = [0; 12];
        iv[..4].copy_from_slice(&ssrc.to_be_bytes());
        iv[4..8].copy_from_slice(&time.to_be_bytes());
        iv[8..].copy_from_slice(&time.wrapping_sub(count % 0xffff).to_be_bytes());
        let sealed = self.0.encrypt(Nonce::from_slice(&iv), Payload { msg: payload, aad: prefix }).ok()?;
        let mut wire = Vec::with_capacity(1 + sealed.len() + 14);
        wire.extend_from_slice(prefix);
        wire.extend_from_slice(&sealed);
        wire.extend_from_slice(&iv);
        wire.extend_from_slice(&[12, 0]);
        Some(wire)
    }
}

pub(super) fn open(key: Option<&Key>, wire: &[u8], sif: &[u8]) -> Option<Vec<u8>> {
    if !sif.is_empty() {
        if let Some(frame) = wire.strip_suffix(sif) {
            // The JS worker also checks the payload. A copied trailer cannot let arbitrary
            // clear audio through the encryption boundary.
            let hash: [u8; 32] = Sha256::digest(frame).into();
            return (hash == OPUS_SILENCE_HASH).then(|| frame.to_vec());
        }
    }
    let (body, trailer) = wire.split_at_checked(wire.len().checked_sub(14)?)?;
    let (prefix, sealed) = body.split_at_checked(1)?;
    if trailer[12..] != [12, 0] || sealed.len() < 16 {
        return None;
    }
    let plain = key?.0.decrypt(Nonce::from_slice(&trailer[..12]), Payload { msg: sealed, aad: prefix }).ok()?;
    let mut opus = Vec::with_capacity(body.len() - 16);
    opus.extend_from_slice(prefix);
    opus.extend_from_slice(&plain);
    Some(opus)
}

const OPUS_SILENCE_HASH: [u8; 32] = [
    0xaa, 0xd8, 0xd3, 0x1f, 0xc5, 0x6b, 0x28, 0x02, 0xca, 0x50, 0x0e, 0x58, 0xc2, 0xfb, 0x9d, 0x0b,
    0x29, 0xad, 0x71, 0xbb, 0x7c, 0xb5, 0x2c, 0xd6, 0x53, 0x02, 0x51, 0xea, 0xde, 0x18, 0x89, 0x88,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_crypto_vector() {
        let key = Key::new("example-room-key_-");
        let opus = [0x78, 1, 2, 3, 4];
        let wire = key.seal(&opus, 0x01020304, 960, 2).unwrap();
        // Independent WebCrypto PBKDF2 and AES-GCM, with the Opus TOC as AAD.
        let hex: String = wire.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "78b35f2263e97353b60b9ec7ede2a298351c8f154501020304000003c0000003be0c00");
        assert_eq!(open(Some(&key), &wire, &[]).unwrap(), opus);
        let mut damaged = wire;
        damaged[0] ^= 1;
        assert!(open(Some(&key), &damaged, &[]).is_none());
        assert!(open(None, &damaged, &[]).is_none());
    }

    #[test]
    fn only_known_opus_silence_can_use_the_sif_trailer() {
        let sif = [7, 8, 9];
        let mut frame = vec![0; 80];
        frame[..3].copy_from_slice(&[0xf8, 0xff, 0xfe]);
        frame.extend_from_slice(&sif);
        assert_eq!(open(None, &frame, &sif).unwrap(), frame[..80]);
        frame[4] = 3;
        assert!(open(None, &frame, &sif).is_none());
    }
}
