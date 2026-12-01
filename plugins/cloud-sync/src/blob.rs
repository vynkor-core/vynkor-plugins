//! Remote snapshot envelope.
//!
//! ```text
//! "VYNCS" | version u8 (1) | flags u8 (bit0 = encrypted) | [nonce 12] | body
//! ```
//! `body` is the JSON document `{format, host_version, pushed_at_ms, state}`,
//! sealed with ChaCha20-Poly1305 when encrypted. The 7-byte header is the
//! AEAD associated data, so flipping the flag or version fails decryption.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde_json::{json, Value};

const MAGIC: &[u8; 5] = b"VYNCS";
const VERSION: u8 = 1;
const FLAG_ENCRYPTED: u8 = 1;
const HEADER_LEN: usize = 7;
const NONCE_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub host_version: i64,
    pub pushed_at_ms: u64,
    pub state: serde_json::Map<String, Value>,
}

pub fn seal(snap: &Snapshot, key: Option<&[u8; 32]>) -> Result<Vec<u8>, String> {
    let body = serde_json::to_vec(&json!({
        "format": 1,
        "host_version": snap.host_version,
        "pushed_at_ms": snap.pushed_at_ms,
        "state": snap.state,
    }))
    .map_err(|e| format!("encode snapshot: {e}"))?;
    let mut out = Vec::with_capacity(HEADER_LEN + NONCE_LEN + body.len() + 16);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    match key {
        None => {
            out.push(0);
            out.extend_from_slice(&body);
        }
        Some(k) => {
            out.push(FLAG_ENCRYPTED);
            let mut nonce = [0u8; NONCE_LEN];
            getrandom::fill(&mut nonce).map_err(|e| format!("nonce: {e}"))?;
            let header = out.clone();
            let ct = ChaCha20Poly1305::new(Key::from_slice(k))
                .encrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: &body,
                        aad: &header,
                    },
                )
                .map_err(|_| "encryption failed".to_string())?;
            out.extend_from_slice(&nonce);
            out.extend_from_slice(&ct);
        }
    }
    Ok(out)
}

pub fn open(raw: &[u8], key: Option<&[u8; 32]>) -> Result<Snapshot, String> {
    if raw.len() < HEADER_LEN || &raw[..5] != MAGIC {
        return Err("remote object is not a cloud-sync snapshot".into());
    }
    if raw[5] != VERSION {
        return Err(format!("unsupported snapshot version {}", raw[5]));
    }
    let header = &raw[..HEADER_LEN];
    let body = if raw[6] & FLAG_ENCRYPTED != 0 {
        let k = key.ok_or("remote snapshot is encrypted but no encryption key is configured")?;
        if raw.len() < HEADER_LEN + NONCE_LEN {
            return Err("encrypted snapshot is truncated".into());
        }
        let nonce = &raw[HEADER_LEN..HEADER_LEN + NONCE_LEN];
        ChaCha20Poly1305::new(Key::from_slice(k))
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: &raw[HEADER_LEN + NONCE_LEN..],
                    aad: header,
                },
            )
            .map_err(|_| "decryption failed (wrong key or tampered snapshot)".to_string())?
    } else {
        if key.is_some() {
            // A key is configured, so an unencrypted remote is unexpected:
            // someone else may have written it. Refuse rather than merge.
            return Err(
                "remote snapshot is unencrypted but an encryption key is configured".into(),
            );
        }
        raw[HEADER_LEN..].to_vec()
    };
    let doc: Value = serde_json::from_slice(&body).map_err(|e| format!("snapshot JSON: {e}"))?;
    Ok(Snapshot {
        host_version: doc["host_version"].as_i64().unwrap_or(0),
        pushed_at_ms: doc["pushed_at_ms"].as_u64().unwrap_or(0),
        state: doc["state"].as_object().cloned().unwrap_or_default(),
    })
}

/// 32-byte key as 64 hex chars or standard base64.
pub fn parse_key(raw: &str) -> Result<[u8; 32], String> {
    use base64::Engine;
    let raw = raw.trim();
    let bytes = if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        hex::decode(raw).map_err(|e| e.to_string())?
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(raw)
            .map_err(|_| "encryption key must be 64 hex chars or base64".to_string())?
    };
    bytes
        .try_into()
        .map_err(|b: Vec<u8>| format!("encryption key is {} bytes, expected 32", b.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> Snapshot {
        let mut state = serde_json::Map::new();
        state.insert("theme".into(), json!("dark"));
        state.insert("n".into(), json!({"a": [1, 2]}));
        Snapshot {
            host_version: 7,
            pushed_at_ms: 1,
            state,
        }
    }

    #[test]
    fn encrypted_round_trip_and_tamper_detection() {
        let k = [9u8; 32];
        let mut raw = seal(&snap(), Some(&k)).unwrap();
        assert!(!raw.windows(4).any(|w| w == b"dark"), "plaintext leaked");
        assert_eq!(open(&raw, Some(&k)).unwrap(), snap());
        assert!(open(&raw, Some(&[1u8; 32]))
            .unwrap_err()
            .contains("decryption failed"));
        assert!(open(&raw, None).unwrap_err().contains("no encryption key"));
        // Clearing the flag must not turn ciphertext into "plaintext".
        raw[6] = 0;
        assert!(open(&raw, Some(&k)).is_err());
        let last = raw.len() - 1;
        raw[6] = 1;
        raw[last] ^= 1;
        assert!(open(&raw, Some(&k)).is_err());
    }

    #[test]
    fn plaintext_round_trip_and_mismatches() {
        let raw = seal(&snap(), None).unwrap();
        assert_eq!(open(&raw, None).unwrap(), snap());
        assert!(open(&raw, Some(&[0u8; 32]))
            .unwrap_err()
            .contains("unencrypted"));
        assert!(open(b"<html>", None)
            .unwrap_err()
            .contains("not a cloud-sync"));
    }

    #[test]
    fn keys_parse_from_hex_or_base64() {
        assert_eq!(parse_key(&"ab".repeat(32)).unwrap(), [0xab; 32]);
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode([5u8; 32]);
        assert_eq!(parse_key(&b64).unwrap(), [5; 32]);
        assert!(parse_key("short").is_err());
        assert!(
            parse_key(&base64::engine::general_purpose::STANDARD.encode([1u8; 16]))
                .unwrap_err()
                .contains("16 bytes")
        );
    }
}
