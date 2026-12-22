//! Sign-in client: profile/origin validation, browser and device flows, HTTP
//! against the service and the OS credential store.
//!
//! The CLI is a public PKCE client. It never holds a client secret. Origins
//! must be https except loopback. Refresh material is stored only through the
//! injected `CredentialStore`; a locked or missing store fails closed with no
//! plaintext fallback.

pub mod credential;
pub mod http;
pub mod oidc;
pub mod ws;

use crate::domain::ErrorBody;
use url::Url;

pub const MAX_PROFILE_NAME: usize = 32;

/// Client-side error codes. Descriptions never include a token, secret, code,
/// verifier, state, nonce or header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientError {
    InvalidProfile,
    InvalidOrigin,
    InsecureOrigin,
    InvalidIssuer,
    ProfileExists,
    OidcDiscoveryFailed,
    OidcStateMismatch,
    OidcTimeout,
    OidcDeviceFlowDenied,
    OidcDeviceFlowExpired,
    UnsupportedDeviceCode,
    CredentialStoreUnavailable,
    ServiceUnavailable,
    #[allow(dead_code)] // Constructed on platforms without a browser opener.
    UnsupportedPlatform,
    ConfirmationRequired,
    InvalidLoginArgs,
    InvalidResponse,
    InvalidToken,
    InvalidInvitation,
}

impl ClientError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidProfile => "invalid_profile",
            Self::InvalidOrigin => "invalid_origin",
            Self::InsecureOrigin => "insecure_origin",
            Self::InvalidIssuer => "invalid_issuer",
            Self::ProfileExists => "profile_exists",
            Self::OidcDiscoveryFailed => "oidc_discovery_failed",
            Self::OidcStateMismatch => "oidc_state_mismatch",
            Self::OidcTimeout => "oidc_timeout",
            Self::OidcDeviceFlowDenied => "oidc_device_flow_denied",
            Self::OidcDeviceFlowExpired => "oidc_device_flow_expired",
            Self::UnsupportedDeviceCode => "unsupported_device_code",
            Self::CredentialStoreUnavailable => "credential_store_unavailable",
            Self::ServiceUnavailable => "service_unavailable",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::ConfirmationRequired => "confirmation_required",
            Self::InvalidLoginArgs => "invalid_login_args",
            Self::InvalidResponse => "invalid_response",
            Self::InvalidToken => "invalid_token",
            Self::InvalidInvitation => "invalid_invitation",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::ServiceUnavailable
                | Self::OidcTimeout
                | Self::OidcDiscoveryFailed
                | Self::CredentialStoreUnavailable
        )
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::InvalidProfile => {
                "A profile name must be 1-32 lowercase ASCII letters, digits or interior hyphens and start with a letter."
            }
            Self::InvalidOrigin => {
                "The service origin must be an absolute http or https URL without a path, query or fragment."
            }
            Self::InsecureOrigin => {
                "The service origin or identity issuer must use https; loopback http is allowed only for development."
            }
            Self::InvalidIssuer => {
                "The identity provider issuer must be an absolute https URL (loopback http for development) without credentials, query or fragment."
            }
            Self::ProfileExists => "A signed-in profile with this name already exists.",
            Self::OidcDiscoveryFailed => {
                "The identity provider could not be discovered or did not complete the sign-in."
            }
            Self::OidcStateMismatch => "The sign-in response did not match the request state.",
            Self::OidcTimeout => "The sign-in did not complete before it timed out.",
            Self::OidcDeviceFlowDenied => "The device sign-in was denied.",
            Self::OidcDeviceFlowExpired => "The device sign-in code expired.",
            Self::UnsupportedDeviceCode => {
                "The server does not advertise the device authorization flow."
            }
            Self::CredentialStoreUnavailable => {
                "The OS credential store is locked or unavailable; no plaintext fallback is used."
            }
            Self::ServiceUnavailable => {
                "The local service is not running or the remote service is unreachable."
            }
            Self::UnsupportedPlatform => "This platform is not supported yet.",
            Self::ConfirmationRequired => {
                "Saving a profile requires confirmation on a terminal or --yes."
            }
            Self::InvalidLoginArgs => {
                "login requires --profile NAME --origin URL with optional --organisation, --device-code and --yes."
            }
            Self::InvalidResponse => "The service returned an invalid response.",
            Self::InvalidToken => "The credential is invalid or unknown.",
            Self::InvalidInvitation => "The invitation is malformed.",
        }
    }

    pub fn to_error_body(self) -> ErrorBody {
        ErrorBody::new(self.code(), self.retryable(), self.description())
    }
}

/// Profile names follow the documented short-name rule: 1-32 lowercase ASCII
/// letters, digits and interior hyphens, starting with a letter.
pub fn validate_profile_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PROFILE_NAME {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    if bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Validate and normalise a service origin. The origin is scheme, host and
/// optional port only; a trailing slash is removed.
pub fn validate_origin(origin: &str) -> Result<String, ClientError> {
    let origin = origin.trim();
    let url = Url::parse(origin).map_err(|_| ClientError::InvalidOrigin)?;
    if !url.has_host() || url.query().is_some() || url.fragment().is_some() {
        return Err(ClientError::InvalidOrigin);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ClientError::InvalidOrigin);
    }
    if !matches!(url.path(), "" | "/") {
        return Err(ClientError::InvalidOrigin);
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            if !host_is_loopback(url.host_str()) {
                return Err(ClientError::InsecureOrigin);
            }
        }
        _ => return Err(ClientError::InvalidOrigin),
    }
    let mut text = url.to_string();
    while text.ends_with('/') {
        text.pop();
    }
    Ok(text)
}

/// Validate the identity provider issuer advertised by the service. Unlike a
/// service origin, an OIDC issuer may carry a path (for example a realm); it
/// must still be https except for loopback development, with no credentials,
/// query or fragment. The exact issuer string is preserved for discovery.
pub fn validate_issuer(issuer: &str) -> Result<String, ClientError> {
    let issuer = issuer.trim();
    let url = Url::parse(issuer).map_err(|_| ClientError::InvalidIssuer)?;
    if !url.has_host() || url.query().is_some() || url.fragment().is_some() {
        return Err(ClientError::InvalidIssuer);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ClientError::InvalidIssuer);
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            if !host_is_loopback(url.host_str()) {
                return Err(ClientError::InsecureOrigin);
            }
        }
        _ => return Err(ClientError::InvalidIssuer),
    }
    Ok(issuer.to_owned())
}

/// A parsed `postquay://<origin>/join/<invite_id>#<secret>` invitation. The
/// secret is zeroized on drop and never echoed in an error.
pub struct Invitation {
    pub origin: String,
    pub invite_id: String,
    pub secret: zeroize::Zeroizing<String>,
}

/// Parse and validate an invitation before any network call: exact scheme,
/// a valid service origin, a UUID invite ID and one well-formed secret. Any
/// control character, missing fragment or malformed origin is refused.
pub fn parse_invitation(text: &str) -> Result<Invitation, ClientError> {
    if text.is_empty() || text.len() > 512 || text.chars().any(char::is_control) {
        return Err(ClientError::InvalidInvitation);
    }
    let rest = text
        .strip_prefix("postquay://")
        .ok_or(ClientError::InvalidInvitation)?;
    let (origin, rest) = rest
        .split_once("/join/")
        .ok_or(ClientError::InvalidInvitation)?;
    let (invite_id, secret) = rest.split_once('#').ok_or(ClientError::InvalidInvitation)?;
    if secret.contains('#') || invite_id.is_empty() || secret.is_empty() {
        return Err(ClientError::InvalidInvitation);
    }
    let origin = validate_origin(origin).map_err(|_| ClientError::InvalidInvitation)?;
    if uuid::Uuid::parse_str(invite_id).is_err() {
        return Err(ClientError::InvalidInvitation);
    }
    if !crate::server::invitations::is_well_formed_secret(secret) {
        return Err(ClientError::InvalidInvitation);
    }
    Ok(Invitation {
        origin,
        invite_id: invite_id.to_owned(),
        secret: zeroize::Zeroizing::new(secret.to_owned()),
    })
}

pub fn host_is_loopback(host: Option<&str>) -> bool {
    match host {
        Some(host) => {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        None => false,
    }
}

/// Suggested short device label: the first label of the OS hostname, stripped
/// of controls and capped. Never a full DNS name, account path or address.
pub fn suggested_hostname() -> String {
    hostname_label(&os_hostname())
}

/// Bound and sanitise a raw host name for the device label. Pure so tests never
/// read the real host environment.
fn hostname_label(raw: &str) -> String {
    let label = raw.split('.').next().unwrap_or("device");
    let cleaned: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "device".to_owned()
    } else {
        cleaned
    }
}

fn os_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
        if result == 0 {
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            if let Ok(name) = std::str::from_utf8(&buffer[..end]) {
                return name.to_owned();
            }
        }
        if let Ok(name) = std::env::var("HOSTNAME") {
            return name;
        }
    }
    #[cfg(windows)]
    {
        if let Ok(name) = std::env::var("COMPUTERNAME") {
            return name;
        }
    }
    "device".to_owned()
}

pub fn platform() -> &'static str {
    std::env::consts::OS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_documented_profile_names() {
        for name in ["a", "engineering", "team-1", "a-b-c", "x2"] {
            assert!(validate_profile_name(name), "{name}");
        }
        assert!(validate_profile_name(&"a".repeat(MAX_PROFILE_NAME)));
    }

    #[test]
    fn refuses_malformed_profile_names() {
        for name in [
            "",
            "-team",
            "team-",
            "Team",
            "team_1",
            "team.1",
            "1team",
            "team one",
            "é",
            &"a".repeat(MAX_PROFILE_NAME + 1),
        ] {
            assert!(!validate_profile_name(name), "{name}");
        }
    }

    #[test]
    fn accepts_https_and_loopback_origins() {
        assert_eq!(
            validate_origin("https://comms.example.test/").unwrap(),
            "https://comms.example.test"
        );
        assert_eq!(
            validate_origin("https://comms.example.test:8443").unwrap(),
            "https://comms.example.test:8443"
        );
        for origin in [
            "http://127.0.0.1:8787",
            "http://[::1]:8787",
            "http://localhost:8787",
        ] {
            assert_eq!(validate_origin(origin).unwrap(), origin, "{origin}");
        }
    }

    #[test]
    fn refuses_insecure_non_loopback_and_non_origin_urls() {
        assert_eq!(
            validate_origin("http://comms.example.test").unwrap_err(),
            ClientError::InsecureOrigin
        );
        for origin in [
            "comms.example.test",
            "https://comms.example.test/app",
            "https://comms.example.test?x=1",
            "https://comms.example.test#frag",
            "https://user:secret@comms.example.test",
            "ftp://comms.example.test",
            "https://",
        ] {
            assert_eq!(
                validate_origin(origin).unwrap_err(),
                ClientError::InvalidOrigin,
                "{origin}"
            );
        }
    }

    #[test]
    fn accepts_issuers_with_a_path_and_loopback_http() {
        for issuer in [
            "https://id.example.test",
            "https://id.example.test/realms/main",
            "https://id.example.test/realms/main/",
            "http://127.0.0.1:8080/realms/main",
        ] {
            assert_eq!(validate_issuer(issuer).unwrap(), issuer, "{issuer}");
        }
    }

    #[test]
    fn refuses_insecure_or_credential_bearing_issuers() {
        assert_eq!(
            validate_issuer("http://id.example.test").unwrap_err(),
            ClientError::InsecureOrigin
        );
        for issuer in [
            "id.example.test",
            "https://id.example.test?x=1",
            "https://id.example.test#fragment",
            "https://user:secret@id.example.test",
            "ftp://id.example.test",
            "https://",
        ] {
            assert_eq!(
                validate_issuer(issuer).unwrap_err(),
                ClientError::InvalidIssuer,
                "{issuer}"
            );
        }
    }

    #[test]
    fn suggests_a_short_control_free_hostname() {
        // Pure label mapping: the test never reads the real host environment.
        let hostname = hostname_label("Synthetic-Host.Example.Test");
        assert_eq!(hostname, "Synthetic-Host");
        assert!(hostname.len() <= 64);
        assert!(!hostname.contains('.'));
        assert!(!hostname.chars().any(char::is_control));
        assert_eq!(hostname_label("bad host\u{1b}\n"), "badhost");
        assert_eq!(hostname_label(""), "device");
        assert_eq!(hostname_label(&"x".repeat(80)).len(), 64);
    }

    #[test]
    fn parses_a_well_formed_invitation_and_rejects_malformed_ones() {
        let invite_id = "00000000-0000-4000-8000-000000000001";
        let secret = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let text = format!("postquay://https://comms.example.test/join/{invite_id}#{secret}");
        let parsed = parse_invitation(&text).expect("valid invitation");
        assert_eq!(parsed.origin, "https://comms.example.test");
        assert_eq!(parsed.invite_id, invite_id);
        assert_eq!(parsed.secret.as_str(), secret);

        for malformed in [
            String::new(),
            format!("https://comms.example.test/join/{invite_id}#{secret}"),
            format!("postquay://https://comms.example.test/join/{invite_id}"),
            format!("postquay://https://comms.example.test/join/not-a-uuid#{secret}"),
            format!("postquay://https://comms.example.test/join/{invite_id}#"),
            format!("postquay://https://comms.example.test/join/{invite_id}#{secret}#extra"),
            format!("postquay://http://comms.example.test/join/{invite_id}#{secret}"),
            format!("postquay://https://comms.example.test/path/join/{invite_id}#{secret}"),
            format!("postquay://https://comms.example.test/join/{invite_id}#{secret}\u{0007}"),
        ] {
            assert!(
                parse_invitation(&malformed).is_err(),
                "accepted malformed invitation {malformed:?}"
            );
        }
    }

    #[test]
    fn descriptions_never_contain_secret_material() {
        for error in [
            ClientError::InvalidProfile,
            ClientError::InvalidOrigin,
            ClientError::InsecureOrigin,
            ClientError::InvalidIssuer,
            ClientError::ProfileExists,
            ClientError::OidcDiscoveryFailed,
            ClientError::OidcStateMismatch,
            ClientError::OidcTimeout,
            ClientError::OidcDeviceFlowDenied,
            ClientError::OidcDeviceFlowExpired,
            ClientError::UnsupportedDeviceCode,
            ClientError::CredentialStoreUnavailable,
            ClientError::ServiceUnavailable,
            ClientError::UnsupportedPlatform,
            ClientError::ConfirmationRequired,
            ClientError::InvalidLoginArgs,
            ClientError::InvalidResponse,
            ClientError::InvalidToken,
            ClientError::InvalidInvitation,
        ] {
            for marker in ["pqa_", "pqr_", "Bearer", "code=", "state=", "nonce="] {
                assert!(!error.description().contains(marker), "{marker}");
            }
        }
    }
}
