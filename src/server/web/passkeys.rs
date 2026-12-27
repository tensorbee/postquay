//! Passkey checks (F-067).
//!
//! A small part of WebAuthn: ES256 and RS256 keys, user verification required
//! and no attestation, because the server does not care who made the device.
//! Registration takes the public key the browser reports. Without attestation
//! nothing in a registration is signed, so what protects it is the one-use
//! challenge and the invite or signed-in session it is tied to.

use crate::server::error::AuthError;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{self, UnparsedPublicKey, VerificationAlgorithm};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const ES256: i64 = -7;
pub const RS256: i64 = -257;

const MAX_FIELD: usize = 4096;
const MAX_CREDENTIAL_ID: usize = 1023;
const FLAG_PRESENT: u8 = 0x01;
const FLAG_VERIFIED: u8 = 0x04;
const FLAG_ATTESTED: u8 = 0x40;
/// SubjectPublicKeyInfo header of an uncompressed P-256 point.
const P256_HEADER: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];
/// The rsaEncryption algorithm identifier inside a SubjectPublicKeyInfo.
const RSA_ALGORITHM: [u8; 15] = [
    0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
];

/// The site a passkey belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub origin: String,
    /// The host name. Browsers refuse passkeys for a bare IP address.
    pub id: String,
}

impl Site {
    pub fn new(origin: &str) -> Option<Self> {
        let url = url::Url::parse(origin).ok()?;
        let id = url.domain()?.to_owned();
        (url.scheme() == "https" || id == "localhost").then(|| Self {
            origin: origin.to_owned(),
            id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPasskey {
    pub credential_id: Vec<u8>,
    pub algorithm: i64,
    pub public_key: Vec<u8>,
    pub sign_count: u32,
    pub challenge: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assertion {
    pub credential_id: Vec<u8>,
    pub challenge: String,
    authenticator_data: Vec<u8>,
    client_data: Vec<u8>,
    signature: Vec<u8>,
}

fn rejected<T>() -> Result<T, AuthError> {
    Err(AuthError::PasskeyRejected)
}

fn bytes(value: &Value, name: &str) -> Result<Vec<u8>, AuthError> {
    let text = value
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && text.len() <= MAX_FIELD)
        .ok_or(AuthError::InvalidPayload)?;
    URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| AuthError::InvalidPayload)
}

/// The browser's own statement of what it signed and for which site. Returns
/// the challenge, which the caller must find and spend.
fn client_challenge(client_data: &[u8], kind: &str, site: &Site) -> Result<String, AuthError> {
    let value: Value =
        serde_json::from_slice(client_data).map_err(|_| AuthError::PasskeyRejected)?;
    let text = |name: &str| value.get(name).and_then(Value::as_str);
    if text("type") != Some(kind)
        || text("origin") != Some(site.origin.as_str())
        || value.get("crossOrigin").and_then(Value::as_bool) == Some(true)
    {
        return rejected();
    }
    text("challenge")
        .map(str::to_owned)
        .ok_or(AuthError::PasskeyRejected)
}

/// Check the site, presence and verification bits; return the use counter.
fn sign_count(authenticator_data: &[u8], site: &Site) -> Result<u32, AuthError> {
    let Some((site_hash, rest)) = authenticator_data.split_at_checked(32) else {
        return rejected();
    };
    let [flags, a, b, c, d, ..] = rest else {
        return rejected();
    };
    let wanted = FLAG_PRESENT | FLAG_VERIFIED;
    if site_hash != Sha256::digest(site.id.as_bytes()).as_slice() || flags & wanted != wanted {
        return rejected();
    }
    Ok(u32::from_be_bytes([*a, *b, *c, *d]))
}

/// The key bytes `ring` expects from a SubjectPublicKeyInfo.
fn public_key(algorithm: i64, encoded: &[u8]) -> Option<Vec<u8>> {
    match algorithm {
        ES256 => {
            let point = encoded.strip_prefix(&P256_HEADER)?;
            (point.len() == 65 && point[0] == 4).then(|| point.to_vec())
        }
        RS256 => {
            let inner = der(encoded, 0x30)?;
            let bits = der(inner.strip_prefix(&RSA_ALGORITHM)?, 0x03)?;
            bits.strip_prefix(&[0]).map(<[u8]>::to_vec)
        }
        _ => None,
    }
}

/// The content of one DER element that must fill `input` exactly.
fn der(input: &[u8], tag: u8) -> Option<&[u8]> {
    let (&found, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = match first {
        0..=0x7f => (usize::from(first), rest),
        0x81 => (usize::from(*rest.first()?), rest.get(1..)?),
        0x82 => (
            usize::from(u16::from_be_bytes([*rest.first()?, *rest.get(1)?])),
            rest.get(2..)?,
        ),
        _ => return None,
    };
    (found == tag && rest.len() == length).then_some(rest)
}

/// Check a registration. The caller still has to spend the challenge.
pub fn register(value: &Value, site: &Site) -> Result<NewPasskey, AuthError> {
    let challenge = client_challenge(&bytes(value, "client_data")?, "webauthn.create", site)?;
    let authenticator_data = bytes(value, "authenticator_data")?;
    let sign_count = sign_count(&authenticator_data, site)?;
    let credential_id = bytes(value, "id")?;
    if credential_id.len() > MAX_CREDENTIAL_ID || authenticator_data[32] & FLAG_ATTESTED == 0 {
        return rejected();
    }
    // The stored ID must be the one the authenticator made: 16 bytes of model
    // ID, a two-byte length, then the credential ID.
    let named = authenticator_data
        .get(53..55)
        .map(|length| usize::from(u16::from_be_bytes([length[0], length[1]])))
        .and_then(|length| authenticator_data.get(55..55 + length));
    if named != Some(credential_id.as_slice()) {
        return rejected();
    }
    let algorithm = value
        .get("algorithm")
        .and_then(Value::as_i64)
        .ok_or(AuthError::InvalidPayload)?;
    let public_key =
        public_key(algorithm, &bytes(value, "public_key")?).ok_or(AuthError::PasskeyRejected)?;
    Ok(NewPasskey {
        credential_id,
        algorithm,
        public_key,
        sign_count,
        challenge,
    })
}

/// Read a sign-in or approval. Nothing is trusted until `verify` passes.
pub fn read_assertion(value: &Value, site: &Site) -> Result<Assertion, AuthError> {
    let client_data = bytes(value, "client_data")?;
    let challenge = client_challenge(&client_data, "webauthn.get", site)?;
    Ok(Assertion {
        credential_id: bytes(value, "id")?,
        challenge,
        authenticator_data: bytes(value, "authenticator_data")?,
        client_data,
        signature: bytes(value, "signature")?,
    })
}

impl Assertion {
    /// Check the signature with the stored key and return the new use counter.
    /// A counter that does not advance means the passkey was copied; synced
    /// passkeys always report zero.
    pub fn verify(
        &self,
        algorithm: i64,
        key: &[u8],
        last_count: u32,
        site: &Site,
    ) -> Result<u32, AuthError> {
        let count = sign_count(&self.authenticator_data, site)?;
        let method: &dyn VerificationAlgorithm = match algorithm {
            ES256 => &signature::ECDSA_P256_SHA256_ASN1,
            RS256 => &signature::RSA_PKCS1_2048_8192_SHA256,
            _ => return rejected(),
        };
        let mut signed = self.authenticator_data.clone();
        signed.extend_from_slice(&Sha256::digest(&self.client_data));
        UnparsedPublicKey::new(method, key)
            .verify(&signed, &self.signature)
            .map_err(|_| AuthError::PasskeyRejected)?;
        if (count != 0 || last_count != 0) && count <= last_count {
            return rejected();
        }
        Ok(count)
    }
}

/// A software passkey for tests: a real P-256 key that signs like a browser.
#[cfg(test)]
pub mod testing {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use serde_json::json;

    /// Each one has its own new key. The seed only names it.
    pub struct SoftPasskey {
        key: EcdsaKeyPair,
        pub id: Vec<u8>,
        pub count: u32,
        pub flags: u8,
    }

    impl SoftPasskey {
        pub fn new(seed: u8) -> Self {
            let random = SystemRandom::new();
            let algorithm = &ECDSA_P256_SHA256_ASN1_SIGNING;
            let document = EcdsaKeyPair::generate_pkcs8(algorithm, &random).expect("new key");
            Self {
                key: EcdsaKeyPair::from_pkcs8(algorithm, document.as_ref(), &random).expect("key"),
                id: vec![seed; 20],
                count: 0,
                flags: FLAG_PRESENT | FLAG_VERIFIED,
            }
        }

        fn data(&self, site_id: &str, attested: bool) -> Vec<u8> {
            let mut data = Sha256::digest(site_id.as_bytes()).to_vec();
            data.push(self.flags | if attested { FLAG_ATTESTED } else { 0 });
            data.extend(self.count.to_be_bytes());
            if attested {
                data.extend([0; 16]);
                data.extend((self.id.len() as u16).to_be_bytes());
                data.extend(&self.id);
            }
            data
        }

        fn client_data(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
            json!({ "type": kind, "challenge": challenge, "origin": origin })
                .to_string()
                .into_bytes()
        }

        pub fn create(&self, challenge: &str, site: &Site) -> Value {
            let encoded = [&P256_HEADER[..], self.key.public_key().as_ref()].concat();
            json!({
                "id": URL_SAFE_NO_PAD.encode(&self.id),
                "client_data": URL_SAFE_NO_PAD.encode(Self::client_data(
                    "webauthn.create", challenge, &site.origin)),
                "authenticator_data": URL_SAFE_NO_PAD.encode(self.data(&site.id, true)),
                "algorithm": ES256,
                "public_key": URL_SAFE_NO_PAD.encode(encoded),
            })
        }

        pub fn sign(&self, challenge: &str, site: &Site) -> Value {
            let client_data = Self::client_data("webauthn.get", challenge, &site.origin);
            let data = self.data(&site.id, false);
            let mut signed = data.clone();
            signed.extend_from_slice(&Sha256::digest(&client_data));
            let signature = self.key.sign(&SystemRandom::new(), &signed).expect("sign");
            json!({
                "id": URL_SAFE_NO_PAD.encode(&self.id),
                "client_data": URL_SAFE_NO_PAD.encode(client_data),
                "authenticator_data": URL_SAFE_NO_PAD.encode(data),
                "signature": URL_SAFE_NO_PAD.encode(signature.as_ref()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::SoftPasskey;
    use super::*;

    fn site() -> Site {
        Site::new("https://chat.example.com").expect("site")
    }

    #[test]
    fn only_a_named_https_site_or_localhost_can_use_passkeys() {
        assert_eq!(site().id, "chat.example.com");
        assert!(Site::new("http://localhost:8787").is_some());
        for origin in ["http://chat.example.com", "https://192.0.2.1", "nonsense"] {
            assert!(Site::new(origin).is_none(), "{origin}");
        }
    }

    #[test]
    fn a_registered_passkey_signs_in() {
        let mut passkey = SoftPasskey::new(7);
        let stored = register(&passkey.create("abc", &site()), &site()).expect("register");
        assert_eq!(stored.challenge, "abc");
        passkey.count = 1;
        let assertion = read_assertion(&passkey.sign("def", &site()), &site()).expect("read");
        assert_eq!(assertion.challenge, "def");
        assert_eq!(
            assertion.verify(ES256, &stored.public_key, stored.sign_count, &site()),
            Ok(1)
        );
        // The same counter again means a copied passkey.
        assert!(
            assertion
                .verify(ES256, &stored.public_key, 1, &site())
                .is_err()
        );
    }

    #[test]
    fn refuses_another_site_key_type_or_missing_verification() {
        let passkey = SoftPasskey::new(7);
        let other = Site::new("https://evil.example.com").expect("site");
        assert!(register(&passkey.create("abc", &other), &site()).is_err());
        assert!(read_assertion(&passkey.sign("abc", &other), &site()).is_err());
        // A registration cannot be replayed as a sign-in.
        assert!(read_assertion(&passkey.create("abc", &site()), &site()).is_err());

        let stored = register(&passkey.create("abc", &site()), &site()).expect("register");
        let stranger = SoftPasskey::new(8);
        let assertion = read_assertion(&stranger.sign("abc", &site()), &site()).expect("read");
        assert!(
            assertion
                .verify(ES256, &stored.public_key, 0, &site())
                .is_err()
        );

        let mut unverified = SoftPasskey::new(7);
        unverified.flags = FLAG_PRESENT;
        assert!(register(&unverified.create("abc", &site()), &site()).is_err());
        let assertion = read_assertion(&unverified.sign("abc", &site()), &site()).expect("read");
        assert!(
            assertion
                .verify(ES256, &stored.public_key, 0, &site())
                .is_err()
        );
    }

    #[test]
    fn refuses_a_changed_credential_id_or_key() {
        let passkey = SoftPasskey::new(7);
        for (field, replacement) in [
            ("id", URL_SAFE_NO_PAD.encode([9; 20])),
            ("public_key", URL_SAFE_NO_PAD.encode([9; 91])),
            ("authenticator_data", URL_SAFE_NO_PAD.encode([9; 10])),
        ] {
            let mut value = passkey.create("abc", &site());
            value[field] = replacement.into();
            assert!(register(&value, &site()).is_err(), "{field}");
        }
    }

    #[test]
    fn reads_an_rsa_key_and_refuses_trailing_bytes() {
        let body = vec![0x30, 0x03, 0x02, 0x01, 0x05];
        let mut bits = vec![0x03, 0x06, 0x00];
        bits.extend(&body);
        let mut encoded = vec![0x30, (RSA_ALGORITHM.len() + bits.len()) as u8];
        encoded.extend(RSA_ALGORITHM);
        encoded.extend(&bits);
        assert_eq!(public_key(RS256, &encoded), Some(body));
        encoded.push(0);
        assert_eq!(public_key(RS256, &encoded), None);
    }
}
