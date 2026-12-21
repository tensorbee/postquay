//! Invitation secrets for F-021.
//!
//! A secret is 32 bytes from the OS CSPRNG, encoded as base64url without
//! padding (43 characters). The server stores only the lowercase hex SHA-256
//! of the encoded secret and compares it in constant time. The invite string
//! is `postquay://<public_origin>/join/<invite_id>#<secret>` and is returned
//! exactly once, at creation. It is never stored, logged or returned again.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// The invite secret is 256 bits from the OS CSPRNG.
pub const INVITE_SECRET_BYTES: usize = 32;
/// Base64url without padding of 32 bytes is 43 characters.
pub const INVITE_SECRET_LENGTH: usize = 43;
/// Invitations expire 15 minutes after creation, measured by the server clock.
pub const INVITE_TTL_SECONDS: u64 = 900;

/// Generate a fresh invite secret. The returned value is zeroized on drop.
pub fn generate_secret() -> Zeroizing<String> {
    let mut bytes = [0u8; INVITE_SECRET_BYTES];
    OsRng.fill_bytes(&mut bytes);
    Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes))
}

/// True when `secret` is exactly one 32-byte base64url value without padding.
pub fn is_well_formed_secret(secret: &str) -> bool {
    if secret.len() != INVITE_SECRET_LENGTH {
        return false;
    }
    if !secret
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return false;
    }
    URL_SAFE_NO_PAD
        .decode(secret)
        .map(|bytes| bytes.len() == INVITE_SECRET_BYTES)
        .unwrap_or(false)
}

/// SHA-256 of the encoded secret, exactly as the client presents it.
pub fn hash_secret(secret: &str) -> [u8; 32] {
    let digest = Sha256::digest(secret.as_bytes());
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

/// Lowercase hex encoding of a 32-byte hash, as stored in `invitations`.
pub fn hash_hex(hash: &[u8; 32]) -> String {
    let mut text = String::with_capacity(64);
    for byte in hash {
        use std::fmt::Write;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Decode the stored 64-character lowercase hex hash.
pub fn decode_hash_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut hash = [0u8; 32];
    for index in 0..32 {
        let high = lowercase_hex_value(bytes[index * 2])?;
        let low = lowercase_hex_value(bytes[index * 2 + 1])?;
        hash[index] = (high << 4) | low;
    }
    Some(hash)
}

fn lowercase_hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Constant-time comparison of the stored hash with the presented secret's
/// hash. A malformed stored hash is treated as a mismatch.
pub fn hash_matches(stored_hex: &str, presented: &[u8; 32]) -> bool {
    let Some(stored) = decode_hash_hex(stored_hex) else {
        return false;
    };
    stored.ct_eq(presented).into()
}

/// The one-time invite string. The origin is the configured `public_origin`.
pub fn invite_link(public_origin: &str, invite_id: &str, secret: &str) -> String {
    format!("postquay://{public_origin}/join/{invite_id}#{secret}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_256_bits_and_url_safe() {
        let secret = generate_secret();
        assert_eq!(secret.len(), INVITE_SECRET_LENGTH);
        assert!(is_well_formed_secret(&secret));
        let decoded = URL_SAFE_NO_PAD.decode(secret.as_bytes()).expect("decode");
        assert_eq!(decoded.len(), INVITE_SECRET_BYTES);
        assert!(!secret.contains('='), "no padding");
        let other = generate_secret();
        assert_ne!(*secret, *other, "each secret is fresh");
    }

    #[test]
    fn only_one_encoded_value_per_secret_is_accepted() {
        for secret in [
            "",
            "short",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa=",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa+",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(!is_well_formed_secret(secret), "{secret:?}");
        }
        assert!(is_well_formed_secret(
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        ));
    }

    #[test]
    fn stores_only_a_lowercase_hex_sha256_and_matches_in_constant_time() {
        let secret = generate_secret();
        let hash = hash_secret(&secret);
        let stored = hash_hex(&hash);
        assert_eq!(stored.len(), 64);
        assert!(
            stored
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "lowercase hex only: {stored}"
        );
        assert_ne!(stored, *secret, "the stored value is not the secret");
        assert!(hash_matches(&stored, &hash));
        let other = hash_secret("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        assert!(!hash_matches(&stored, &other));
        assert!(!hash_matches("not-a-hash", &hash));
        assert_eq!(decode_hash_hex(&stored), Some(hash));
    }

    #[test]
    fn the_invite_string_carries_the_origin_id_and_secret() {
        let secret = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let link = invite_link("https://comms.example.test", "invite-1", secret);
        assert_eq!(
            link,
            "postquay://https://comms.example.test/join/invite-1#AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        );
        let rest = link.strip_prefix("postquay://").expect("scheme");
        let (origin, rest) = rest.split_once("/join/").expect("join");
        assert_eq!(origin, "https://comms.example.test");
        let (invite_id, fragment) = rest.split_once('#').expect("fragment");
        assert_eq!(invite_id, "invite-1");
        assert_eq!(fragment, secret);
    }
}
