//! AES-256-GCM sealing of chat messages and pictures with a chat key.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Result, anyhow};
use rand::RngCore;

/// nonce (12 bytes) followed by the ciphertext and tag. `aad` binds the
/// sealed bytes to where they belong (room, epoch), so they cannot be moved.
pub fn seal(key: &[u8; 32], plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
    let cipher = Aes256Gcm::new(key.into());
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .expect("AES-GCM encryption");
    let mut out = nonce.to_vec();
    out.extend(ct);
    out
}

pub fn open(key: &[u8; 32], sealed: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    if sealed.len() < 12 + 16 {
        return Err(anyhow!("too short"));
    }
    let (nonce, ct) = sealed.split_at(12);
    let nonce: [u8; 12] = nonce.try_into().expect("12 bytes");
    Aes256Gcm::new(key.into())
        .decrypt(&Nonce::from(nonce), Payload { msg: ct, aad })
        .map_err(|_| anyhow!("cannot decrypt: wrong key or changed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_opens_only_with_the_key_and_place() {
        let k = [7u8; 32];
        let s = seal(&k, b"form up", b"g_1#0/3");
        assert_eq!(open(&k, &s, b"g_1#0/3").unwrap(), b"form up");
        assert!(open(&[8u8; 32], &s, b"g_1#0/3").is_err());
        assert!(open(&k, &s, b"g_2#0/3").is_err());
    }
}
