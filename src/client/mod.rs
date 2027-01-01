//! Connection client: profile/origin validation, HTTP against the service and
//! the OS credential store.
//!
//! An invite is traded for a rotating credential. Origins
//! must be https except loopback. Refresh material is stored only through the
//! injected `CredentialStore`; a locked or missing store fails closed with no
//! plaintext fallback.

pub mod credential;
pub mod http;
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
    ProfileExists,
    CredentialStoreUnavailable,
    ServiceUnavailable,
    #[allow(dead_code)] // Constructed on platforms without a browser opener.
    UnsupportedPlatform,
    ConfirmationRequired,
    InvalidConnectArgs,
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
            Self::ProfileExists => "profile_exists",
            Self::CredentialStoreUnavailable => "credential_store_unavailable",
            Self::ServiceUnavailable => "service_unavailable",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::ConfirmationRequired => "confirmation_required",
            Self::InvalidConnectArgs => "invalid_connect_args",
            Self::InvalidResponse => "invalid_response",
            Self::InvalidToken => "invalid_token",
            Self::InvalidInvitation => "invalid_invitation",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::ServiceUnavailable | Self::CredentialStoreUnavailable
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
                "The service origin must use https; loopback http is allowed only for development."
            }
            Self::ProfileExists => "A signed-in profile with this name already exists.",
            Self::CredentialStoreUnavailable => {
                "The OS credential store is locked or unavailable; no plaintext fallback is used."
            }
            Self::ServiceUnavailable => {
                "The local service is not running or the remote service is unreachable."
            }
            Self::UnsupportedPlatform => "This platform is not supported yet.",
            Self::ConfirmationRequired => {
                "This action requires confirmation on a terminal or --yes."
            }
            Self::InvalidConnectArgs => {
                "Paste the whole link you were given: postquay connect https://SERVER/join/CODE"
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
    // The address is written into the script that a computer joins with. The
    // rules for addresses would allow a quote and other signs of a shell.
    if let Some(url::Host::Domain(name)) = url.host()
        && !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
    {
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

/// Whether an address is a web page that a server may name. It can have another
/// name there than the one this computer connected to.
pub fn is_web_page(address: &str) -> bool {
    if address.is_empty()
        || address != address.trim()
        || address
            .chars()
            .any(|ch| ch.is_whitespace() || crate::terminal_text::controls_the_screen(ch))
    {
        return false;
    }
    Url::parse(address).is_ok_and(|url| {
        url.username().is_empty()
            && url.password().is_none()
            && validate_origin(&url.origin().ascii_serialization()).is_ok()
    })
}

#[cfg(test)]
#[test]
fn only_a_web_page_is_opened() {
    for good in [
        "https://chat.example.test/join/abc",
        "http://127.0.0.1:8787/join/abc",
    ] {
        assert!(is_web_page(good), "{good}");
    }
    for bad in [
        "file:///System/Applications/Calculator.app",
        "smb://host/share",
        "http://chat.example.test/join/abc",
        "https://user:pass@chat.example.test/join/abc",
        "https://user@chat.example.test/join/abc",
        " https://chat.example.test/join/abc",
        "https://chat.example.test/join/abc ",
        "https://chat.example.test/join/a bc",
        "https://chat.example.test/join/\u{202E}abc",
        "--help",
        "https://chat.example.test/\u{1b}[2J",
        "",
    ] {
        assert!(!is_web_page(bad), "{bad}");
    }
}

/// Open a page in the person's browser. `BROWSER` overrides the system choice.
pub fn open_browser(url: &str) -> Result<(), ClientError> {
    use std::process::{Command, Stdio};
    let mut command = if let Some(browser) = std::env::var_os("BROWSER") {
        Command::new(browser)
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        // Not `cmd /C start`, which could read parts of a URL as commands.
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ClientError::UnsupportedPlatform)
        .and_then(wait_for_opener)
}

/// The programs that hand a link to the browser end at once and say whether it
/// worked. One that still runs after a moment is the browser itself.
fn wait_for_opener(mut opener: std::process::Child) -> Result<(), ClientError> {
    for _ in 0..40 {
        match opener.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) | Err(_) => return Err(ClientError::UnsupportedPlatform),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn a_browser_that_did_not_open_is_noticed() {
        let opener = |program: &str| std::process::Command::new(program).spawn().unwrap();
        assert!(wait_for_opener(opener("true")).is_ok());
        assert!(wait_for_opener(opener("false")).is_err());
    }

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
            "https://a';id;'.example.test",
            "https://$(id).example.test",
            "https://a\"b.example.test",
            "https://a`id`.example.test",
        ] {
            assert_eq!(
                validate_origin(origin).unwrap_err(),
                ClientError::InvalidOrigin,
                "{origin}"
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
            ClientError::ProfileExists,
            ClientError::CredentialStoreUnavailable,
            ClientError::ServiceUnavailable,
            ClientError::UnsupportedPlatform,
            ClientError::ConfirmationRequired,
            ClientError::InvalidConnectArgs,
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
