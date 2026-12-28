//! Folders of a test that are gone when it ends, also when it fails.

#![allow(dead_code)] // Shared test support; each integration target uses a subset.

use std::cell::RefCell;
use std::path::PathBuf;

struct Made(RefCell<Vec<PathBuf>>);

impl Drop for Made {
    fn drop(&mut self) {
        for path in self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

thread_local! {
    // Every test has a thread of its own, which ends after the values of the
    // test are dropped, and so after its service was stopped.
    static MADE: Made = const { Made(RefCell::new(Vec::new())) };
}

/// A path of this name in the temporary folder. The test creates what it wants
/// there, and it is removed when the thread that asked for it ends.
pub fn dir(name: impl AsRef<str>) -> PathBuf {
    let path = std::env::temp_dir().join(name.as_ref());
    MADE.with(|made| made.0.borrow_mut().push(path.clone()));
    path
}
