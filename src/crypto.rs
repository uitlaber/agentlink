//! Encryption at rest and secret handling.
//!
//! Message bodies and room names are sealed with a per-room key
//! (XChaCha20-Poly1305). Room keys are sealed with the server master key,
//! which lives outside the database. Invite secrets and tokens are random and
//! high-entropy, so they are stored as plain SHA-256 hashes; only the human
//! admin password goes through Argon2.

use anyhow::{anyhow, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};

pub type Key32 = [u8; 32];

const NONCE_LEN: usize = 24;
/// 32 symbols (5 bits each), without the look-alikes `l`, `o`, `0`, `1`.
const CODE_ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf).expect("OS random generator is unavailable");
    buf
}

/// Random string of `len` symbols from [`CODE_ALPHABET`], 5 bits of entropy each.
pub fn random_code(len: usize) -> String {
    let mut buf = vec![0u8; len];
    getrandom::getrandom(&mut buf).expect("OS random generator is unavailable");
    buf.iter()
        .map(|b| CODE_ALPHABET[(b & 31) as usize] as char)
        .collect()
}

pub fn is_code_char(c: char) -> bool {
    c.is_ascii() && CODE_ALPHABET.contains(&(c as u8))
}

/// Random bearer token, 256 bits.
pub fn random_token(prefix: &str) -> String {
    format!("{prefix}{}", hex::encode(random_bytes::<32>()))
}

pub fn sha256(parts: &[&[u8]]) -> Vec<u8> {
    let mut h = Sha256::new();
    for p in parts {
        // Length prefix so ("ab","c") and ("a","bc") hash differently.
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    h.finalize().to_vec()
}

/// Encrypts `plaintext`; the result is `nonce || ciphertext`. `aad` binds the
/// blob to its context (e.g. the room id) so it cannot be moved elsewhere.
pub fn seal(key: &Key32, aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let nonce = random_bytes::<NONCE_LEN>();
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .expect("encryption cannot fail for in-memory buffers");
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

pub fn open(key: &Key32, aad: &[u8], blob: &[u8]) -> Result<Vec<u8>> {
    if blob.len() < NONCE_LEN {
        return Err(anyhow!("ciphertext too short"));
    }
    let (nonce, ct) = blob.split_at(NONCE_LEN);
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad })
        .map_err(|_| anyhow!("decryption failed: wrong key or corrupted data"))
}

pub fn open_string(key: &Key32, aad: &[u8], blob: &[u8]) -> Result<String> {
    Ok(String::from_utf8(open(key, aad, blob)?)?)
}

pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::encode_b64(&random_bytes::<16>()).map_err(|e| anyhow!("salt: {e}"))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow!("password hash: {e}"))?
        .to_string())
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_roundtrip() {
        let key = random_bytes::<32>();
        let blob = seal(&key, b"room1", b"hello");
        assert_eq!(open(&key, b"room1", &blob).unwrap(), b"hello");
    }

    #[test]
    fn open_rejects_wrong_key_context_and_tampering() {
        let key = random_bytes::<32>();
        let mut blob = seal(&key, b"room1", b"hello");
        assert!(open(&random_bytes::<32>(), b"room1", &blob).is_err());
        assert!(open(&key, b"room2", &blob).is_err());
        let last = blob.len() - 1;
        blob[last] ^= 1;
        assert!(open(&key, b"room1", &blob).is_err());
    }

    #[test]
    fn same_plaintext_gives_different_ciphertext() {
        let key = random_bytes::<32>();
        assert_ne!(seal(&key, b"", b"same"), seal(&key, b"", b"same"));
    }

    #[test]
    fn password_hash_verifies() {
        let h = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("wrong", &h));
    }

    #[test]
    fn codes_use_only_alphabet() {
        let c = random_code(200);
        assert_eq!(c.len(), 200);
        assert!(c.chars().all(is_code_char));
    }
}
