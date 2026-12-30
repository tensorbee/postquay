//! What a test does when the computer lacks what it needs.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

/// The test needs a Secret Service of its own and cannot have one here. CI sets
/// `POSTQUAY_REQUIRE_SECRET_SERVICE`, so that there it fails and is not left out
/// without anybody noticing.
pub fn no_secret_service() {
    let required = std::env::var_os("POSTQUAY_REQUIRE_SECRET_SERVICE");
    assert!(
        required.is_none_or(|value| value.is_empty()),
        "dbus-run-session and gnome-keyring-daemon are needed for this test"
    );
    eprintln!("SKIPPED: no disposable Secret Service");
}
