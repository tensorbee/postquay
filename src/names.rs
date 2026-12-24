//! Shared short-name validation for channels and agents (F-021).
//!
//! One rule is used by the local journal paths and the server membership
//! paths: 1-32 lowercase ASCII letters, digits and interior hyphens, starting
//! with a letter and never ending with a hyphen. Display names are a separate
//! concern and are never used as a path or identifier.

pub const MAX_SHORT_NAME: usize = 32;

/// A confirmed purge renames its local channel row so the display name is free
/// for a new remote channel. `~` is not a valid short-name character, so this
/// tombstone name can never be created as a new channel (F-042, S7-R7).
pub const PURGED_NAME_MARKER: &str = "~purged-";

/// The longest name a local lookup may carry: a 32-character channel name plus
/// the purge marker and a full local channel UUID.
pub const MAX_LOOKUP_NAME: usize = MAX_SHORT_NAME + PURGED_NAME_MARKER.len() + 36;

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

/// The deterministic local name for a purged channel: the old display name plus
/// the purge marker and the first eight characters of the local channel UUID.
pub fn purged_local_name(name: &str, channel_id: &str) -> String {
    format!(
        "{name}{PURGED_NAME_MARKER}{}",
        channel_id.chars().take(8).collect::<String>()
    )
}

/// The collision fallback for a purged channel name: the full local channel
/// UUID is unique, so the tombstone name cannot collide with another row.
pub fn purged_local_name_full(name: &str, channel_id: &str) -> String {
    format!("{name}{PURGED_NAME_MARKER}{channel_id}")
}

/// True when `name` is a local purged-channel tombstone name. The prefix must be
/// a valid short name and the suffix a local channel ID (eight characters or the
/// full UUID), so no ordinary or newly created channel can match.
pub fn is_purged_local_name(name: &str) -> bool {
    let Some((prefix, suffix)) = name.rsplit_once(PURGED_NAME_MARKER) else {
        return false;
    };
    is_valid_short_name(prefix) && is_channel_id_suffix(suffix)
}

/// True when `name` may be used to look up an existing local channel. Creation
/// still uses [`is_valid_short_name`], so a tombstone name is never accepted as
/// a new channel.
pub fn is_valid_lookup_name(name: &str) -> bool {
    is_valid_short_name(name) || is_purged_local_name(name)
}

fn is_channel_id_suffix(suffix: &str) -> bool {
    let bytes = suffix.as_bytes();
    (8..=36).contains(&bytes.len())
        && bytes.iter().any(|byte| byte.is_ascii_hexdigit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte) || *byte == b'-')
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

    #[test]
    fn a_purged_channel_name_frees_the_display_name_and_is_never_creatable() {
        let channel_id = "00000000-0000-4000-8000-0000000000c1";
        let name = purged_local_name("pilot", channel_id);
        assert_eq!(name, "pilot~purged-00000000");
        assert!(!is_valid_short_name(&name));
        assert!(is_purged_local_name(&name));
        assert!(is_valid_lookup_name(&name));
        assert!(!is_valid_short_name("pilot~purged-00000000"));

        let long = "abcdefghijklmnopqrstuvwxyz123456";
        assert_eq!(long.len(), MAX_SHORT_NAME);
        let long_purged = purged_local_name(long, channel_id);
        assert_eq!(
            long_purged.len(),
            MAX_SHORT_NAME + PURGED_NAME_MARKER.len() + 8
        );
        assert!(is_purged_local_name(&long_purged));
        assert!(is_valid_lookup_name(&long_purged));
        assert!(long_purged.len() <= MAX_LOOKUP_NAME);

        let full = purged_local_name_full(long, channel_id);
        assert_eq!(full.len(), MAX_LOOKUP_NAME);
        assert!(is_purged_local_name(&full));
        assert!(is_valid_lookup_name(&full));
    }

    #[test]
    fn a_tombstone_like_name_without_a_local_channel_id_is_not_a_lookup_name() {
        for name in [
            "pilot~purged-",
            "pilot~purged-short",
            "pilot~purged-0000000g",
            "pilot~purged-0000000A",
            "~purged-00000000",
            "pilot~purged-0000000000000000000000000000000000000000",
            "pilot~purged-00000000~purged-00000000",
        ] {
            assert!(!is_purged_local_name(name), "{name:?}");
            assert_eq!(
                is_valid_lookup_name(name),
                is_valid_short_name(name),
                "{name:?}"
            );
        }
    }
}
