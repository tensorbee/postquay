//! Shared short-name validation for channels and agents (F-021).
//!
//! One rule is used by the local journal paths and the server membership
//! paths: 1-32 lowercase ASCII letters, digits and interior hyphens, starting
//! with a letter and never ending with a hyphen. Display names are a separate
//! concern and are never used as a path or identifier.

pub const MAX_SHORT_NAME: usize = 32;

/// True when `name` is a valid channel or agent short name.
pub fn is_valid_short_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SHORT_NAME {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_documented_short_names() {
        for name in [
            "a",
            "infra",
            "dev-mac",
            "a1",
            "team-2-open",
            "abcdefghijklmnopqrstuvwxyz123456",
        ] {
            assert!(is_valid_short_name(name), "{name}");
        }
    }

    #[test]
    fn refuses_names_that_break_the_shared_rule() {
        for name in [
            "",
            "-infra",
            "Infra",
            "dev_mac",
            "dev mac",
            "infra-",
            "1team",
            "abcdefghijklmnopqrstuvwxyz1234567",
            "infra/agent",
            "ünicode",
        ] {
            assert!(!is_valid_short_name(name), "{name:?}");
        }
    }

    /// The local journal and the server share one validator; this pins the
    /// parity the plan requires so the two paths cannot drift.
    #[test]
    fn local_and_server_paths_accept_the_same_names() {
        for name in ["infra", "dev-mac", "a", "a1", "team-2-open", ""] {
            let local = crate::bindings::valid_name_for_test(name);
            assert_eq!(local, is_valid_short_name(name), "{name:?}");
        }
    }
}
