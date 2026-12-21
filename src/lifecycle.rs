//! Durable service lifecycle preferences.
//!
//! Manual stop and global pause are kept separately from channel switches in
//! the journal. The file lives in the private state directory and is only
//! written while the service lock is held.

use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const LIFECYCLE_FILE: &str = "lifecycle.json";
const LIFECYCLE_VERSION: u64 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Preferences {
    pub manual_stop: bool,
    pub paused: bool,
}

#[derive(Debug)]
pub enum LifecycleError {
    Io(io::Error),
    Invalid(String),
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "lifecycle state I/O error: {error}"),
            Self::Invalid(message) => write!(formatter, "invalid lifecycle state: {message}"),
        }
    }
}

impl std::error::Error for LifecycleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

impl From<io::Error> for LifecycleError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct Lifecycle {
    state: PathBuf,
    preferences: Preferences,
}

impl Lifecycle {
    pub fn load(state: &Path) -> Result<Self, LifecycleError> {
        Ok(Self {
            state: state.to_path_buf(),
            preferences: Preferences::read(state)?,
        })
    }

    pub fn preferences(&self) -> Preferences {
        self.preferences
    }

    pub fn set_manual_stop(&mut self, manual_stop: bool) -> Result<(), LifecycleError> {
        if self.preferences.manual_stop == manual_stop {
            return Ok(());
        }
        let mut next = self.preferences;
        next.manual_stop = manual_stop;
        next.write(&self.state)?;
        self.preferences = next;
        Ok(())
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<(), LifecycleError> {
        if self.preferences.paused == paused {
            return Ok(());
        }
        let mut next = self.preferences;
        next.paused = paused;
        next.write(&self.state)?;
        self.preferences = next;
        Ok(())
    }
}

impl Preferences {
    pub fn read(state: &Path) -> Result<Self, LifecycleError> {
        let path = state.join(LIFECYCLE_FILE);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(LifecycleError::Invalid(
                        "lifecycle file must not be a symlink".into(),
                    ));
                }
                if !metadata.is_file() {
                    return Err(LifecycleError::Invalid(
                        "lifecycle path must be a regular file".into(),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        }

        let bytes = fs::read(&path)?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| LifecycleError::Invalid("lifecycle file is not valid JSON".into()))?;
        let object = value
            .as_object()
            .ok_or_else(|| LifecycleError::Invalid("lifecycle file is not an object".into()))?;
        if object.get("version").and_then(Value::as_u64) != Some(LIFECYCLE_VERSION) {
            return Err(LifecycleError::Invalid(
                "lifecycle file has an unsupported version".into(),
            ));
        }
        let manual_stop = object
            .get("manual_stop")
            .and_then(Value::as_bool)
            .ok_or_else(|| LifecycleError::Invalid("manual_stop is missing or invalid".into()))?;
        let paused = object
            .get("paused")
            .and_then(Value::as_bool)
            .ok_or_else(|| LifecycleError::Invalid("paused is missing or invalid".into()))?;
        Ok(Self {
            manual_stop,
            paused,
        })
    }

    fn write(self, state: &Path) -> Result<(), LifecycleError> {
        let path = state.join(LIFECYCLE_FILE);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(LifecycleError::Invalid(
                        "lifecycle file must not be a symlink".into(),
                    ));
                }
                if !metadata.is_file() {
                    return Err(LifecycleError::Invalid(
                        "lifecycle path must be a regular file".into(),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let value = json!({
            "version": LIFECYCLE_VERSION,
            "manual_stop": self.manual_stop,
            "paused": self.paused,
        });
        let mut data = value.to_string().into_bytes();
        data.push(b'\n');

        let temp = state.join(format!(".lifecycle-{}.tmp", uuid::Uuid::new_v4()));
        let mut created = false;
        let result = (|| -> io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            created = true;
            file.write_all(&data)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &path)?;
            #[cfg(target_os = "linux")]
            {
                let directory = OpenOptions::new().read(true).open(state)?;
                directory.sync_all()?;
            }
            Ok(())
        })();
        if result.is_err() && created {
            let _ = fs::remove_file(&temp);
        }
        result.map_err(LifecycleError::from)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn loads_defaults_when_the_file_is_missing() {
        let dir = PrivateDir::new("missing");
        let preferences = Preferences::read(dir.path()).unwrap();
        assert_eq!(preferences, Preferences::default());
    }

    #[test]
    fn round_trips_manual_stop_and_pause() {
        let dir = PrivateDir::new("round-trip");
        let mut lifecycle = Lifecycle::load(dir.path()).unwrap();
        lifecycle.set_manual_stop(true).unwrap();
        lifecycle.set_paused(true).unwrap();

        let loaded = Lifecycle::load(dir.path()).unwrap().preferences();
        assert!(loaded.manual_stop);
        assert!(loaded.paused);
    }

    #[test]
    fn refuses_a_symlink_lifecycle_file() {
        let dir = PrivateDir::new("symlink");
        let target = dir.path().join("target.json");
        fs::write(&target, b"{}").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(LIFECYCLE_FILE)).unwrap();

        assert!(matches!(
            Preferences::read(dir.path()),
            Err(LifecycleError::Invalid(_))
        ));
    }

    #[test]
    fn refuses_malformed_and_unknown_versions() {
        let dir = PrivateDir::new("malformed");
        fs::write(dir.path().join(LIFECYCLE_FILE), b"{not json").unwrap();
        assert!(matches!(
            Preferences::read(dir.path()),
            Err(LifecycleError::Invalid(_))
        ));

        fs::write(
            dir.path().join(LIFECYCLE_FILE),
            br#"{"version":2,"manual_stop":false,"paused":false}"#,
        )
        .unwrap();
        assert!(matches!(
            Preferences::read(dir.path()),
            Err(LifecycleError::Invalid(_))
        ));
    }

    struct PrivateDir {
        path: PathBuf,
    }

    impl PrivateDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("pq-life-{label}-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
