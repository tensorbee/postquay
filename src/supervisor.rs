//! Opt-in login registration for the local service.
//!
//! Linux uses a systemd user unit and an owned `default.target.wants` link.
//! macOS and Windows return `Unsupported` until F-065. Registration never
//! overwrites an unrelated unit and never calls the user manager.

use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum SupervisorError {
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Unsupported,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Invalid(String),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Conflict(String),
    Io(io::Error),
}

impl fmt::Display for SupervisorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => write!(formatter, "login installation is not supported here"),
            Self::Invalid(message) => write!(formatter, "invalid login registration: {message}"),
            Self::Conflict(message) => write!(formatter, "login registration conflict: {message}"),
            Self::Io(error) => write!(formatter, "login registration I/O error: {error}"),
        }
    }
}

impl std::error::Error for SupervisorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for SupervisorError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct Installation {
    pub unit_path: PathBuf,
    pub wants_path: PathBuf,
    pub changed: bool,
}

pub struct Removal {
    pub unit_path: PathBuf,
    pub wants_path: PathBuf,
    pub changed: bool,
}

#[cfg(target_os = "linux")]
pub fn install(state: &std::path::Path) -> Result<Installation, SupervisorError> {
    let exe = std::env::current_exe().map_err(SupervisorError::Io)?;
    linux::install_for(&exe, state)
}

#[cfg(not(target_os = "linux"))]
pub fn install(_state: &std::path::Path) -> Result<Installation, SupervisorError> {
    Err(SupervisorError::Unsupported)
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> Result<Removal, SupervisorError> {
    linux::uninstall()
}

#[cfg(not(target_os = "linux"))]
pub fn uninstall() -> Result<Removal, SupervisorError> {
    Err(SupervisorError::Unsupported)
}

#[cfg(target_os = "linux")]
pub fn is_installed() -> Result<bool, SupervisorError> {
    linux::is_installed()
}

#[cfg(not(target_os = "linux"))]
pub fn is_installed() -> Result<bool, SupervisorError> {
    Ok(false)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Installation, Removal, SupervisorError};
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    const UNIT_NAME: &str = "postquay.service";
    const MARKER: &str = "# Managed by Postquay; remove with: postquay service uninstall-at-login";
    const UNIT_MODE: u32 = 0o644;

    pub fn install_for(exe: &Path, state: &Path) -> Result<Installation, SupervisorError> {
        let config = config_home()?;
        install_at(&config, exe, state)
    }

    pub fn uninstall() -> Result<Removal, SupervisorError> {
        let config = config_home()?;
        uninstall_at(&config)
    }

    pub fn is_installed() -> Result<bool, SupervisorError> {
        let config = config_home()?;
        is_installed_at(&config)
    }

    fn config_home() -> Result<PathBuf, SupervisorError> {
        let path = if let Some(value) = std::env::var_os("XDG_CONFIG_HOME") {
            PathBuf::from(value)
        } else {
            let home = std::env::var_os("HOME")
                .ok_or_else(|| SupervisorError::Invalid("HOME is not set".into()))?;
            PathBuf::from(home).join(".config")
        };
        if !path.is_absolute() {
            return Err(SupervisorError::Invalid(
                "the user configuration directory must be absolute".into(),
            ));
        }
        Ok(path)
    }

    fn install_at(
        config: &Path,
        exe: &Path,
        state: &Path,
    ) -> Result<Installation, SupervisorError> {
        let paths = unit_paths(config);
        let content = unit_content(exe, state)?;
        ensure_dir(config)?;
        ensure_dir(&paths.systemd)?;
        ensure_dir(&paths.user)?;
        ensure_dir(&paths.wants_dir)?;

        let existing = read_regular_optional(&paths.unit)?;
        let created_unit = existing.is_none();
        let previous = existing.clone();
        let unit_changed = match &existing {
            Some(current) if current == content.as_bytes() => false,
            Some(current) => {
                if !is_owned(current) {
                    return Err(SupervisorError::Conflict(format!(
                        "{} is not managed by Postquay",
                        paths.unit.display()
                    )));
                }
                atomic_write(&paths.unit, content.as_bytes(), UNIT_MODE)?;
                true
            }
            None => {
                atomic_write(&paths.unit, content.as_bytes(), UNIT_MODE)?;
                true
            }
        };

        let link_changed = match ensure_wants_link(&paths) {
            Ok(changed) => changed,
            Err(error) => {
                if unit_changed {
                    rollback_unit(&paths.unit, created_unit, previous.as_deref())?;
                }
                return Err(error);
            }
        };

        Ok(Installation {
            unit_path: paths.unit,
            wants_path: paths.wants,
            changed: unit_changed || link_changed,
        })
    }

    fn uninstall_at(config: &Path) -> Result<Removal, SupervisorError> {
        let paths = unit_paths(config);
        let existing = read_regular_optional(&paths.unit)?;
        if existing.as_ref().is_some_and(|content| !is_owned(content)) {
            return Err(SupervisorError::Conflict(format!(
                "{} is not managed by Postquay",
                paths.unit.display()
            )));
        }
        let link = read_link_optional(&paths.wants)?;
        if let Some(target) = &link
            && target != &paths.unit
        {
            return Err(SupervisorError::Conflict(format!(
                "{} is not managed by Postquay",
                paths.wants.display()
            )));
        }

        let mut changed = false;
        if link.is_some() {
            fs::remove_file(&paths.wants)?;
            changed = true;
        }
        if existing.is_some() {
            if let Err(error) = fs::remove_file(&paths.unit) {
                if changed {
                    let _ = symlink(&paths.unit, &paths.wants);
                }
                return Err(error.into());
            }
            changed = true;
        }
        Ok(Removal {
            unit_path: paths.unit,
            wants_path: paths.wants,
            changed,
        })
    }

    fn is_installed_at(config: &Path) -> Result<bool, SupervisorError> {
        let paths = unit_paths(config);
        let unit = match read_regular_optional(&paths.unit)? {
            Some(content) => content,
            None => return Ok(false),
        };
        if !is_owned(&unit) {
            return Ok(false);
        }
        match read_link_optional(&paths.wants)? {
            Some(target) => Ok(target == paths.unit),
            None => Ok(false),
        }
    }

    struct UnitPaths {
        systemd: PathBuf,
        user: PathBuf,
        wants_dir: PathBuf,
        unit: PathBuf,
        wants: PathBuf,
    }

    fn unit_paths(config: &Path) -> UnitPaths {
        let systemd = config.join("systemd");
        let user = systemd.join("user");
        let wants_dir = user.join("default.target.wants");
        UnitPaths {
            unit: user.join(UNIT_NAME),
            wants: wants_dir.join(UNIT_NAME),
            systemd,
            user,
            wants_dir,
        }
    }

    fn ensure_dir(path: &Path) -> Result<(), SupervisorError> {
        match fs::metadata(path) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(SupervisorError::Conflict(format!(
                        "{} is not a directory",
                        path.display()
                    )));
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(path)?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn read_regular_optional(path: &Path) -> Result<Option<Vec<u8>>, SupervisorError> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(SupervisorError::Conflict(format!(
                        "{} is not a regular file",
                        path.display()
                    )));
                }
                Ok(Some(fs::read(path)?))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn read_link_optional(path: &Path) -> Result<Option<PathBuf>, SupervisorError> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_symlink() {
                    return Err(SupervisorError::Conflict(format!(
                        "{} is not a symlink",
                        path.display()
                    )));
                }
                Ok(Some(fs::read_link(path)?))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn ensure_wants_link(paths: &UnitPaths) -> Result<bool, SupervisorError> {
        match read_link_optional(&paths.wants)? {
            Some(target) if target == paths.unit => Ok(false),
            Some(_) => Err(SupervisorError::Conflict(format!(
                "{} is not managed by Postquay",
                paths.wants.display()
            ))),
            None => {
                symlink(&paths.unit, &paths.wants)?;
                Ok(true)
            }
        }
    }

    fn rollback_unit(
        path: &Path,
        created: bool,
        previous: Option<&[u8]>,
    ) -> Result<(), SupervisorError> {
        if created {
            fs::remove_file(path)?;
        } else if let Some(previous) = previous {
            atomic_write(path, previous, UNIT_MODE)?;
        }
        Ok(())
    }

    fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<(), SupervisorError> {
        let parent = path
            .parent()
            .ok_or_else(|| SupervisorError::Invalid("unit path has no parent".into()))?;
        let temp = parent.join(format!(".{UNIT_NAME}-{}.tmp", uuid::Uuid::new_v4()));
        let mut created = false;
        let result = (|| -> io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true).mode(mode);
            let mut file = options.open(&temp)?;
            created = true;
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)?;
            let directory = OpenOptions::new().read(true).open(parent)?;
            directory.sync_all()?;
            Ok(())
        })();
        if result.is_err() && created {
            let _ = fs::remove_file(&temp);
        }
        result.map_err(SupervisorError::from)
    }

    fn is_owned(content: &[u8]) -> bool {
        content.starts_with(MARKER.as_bytes())
    }

    fn unit_content(exe: &Path, state: &Path) -> Result<String, SupervisorError> {
        if !state.is_absolute() {
            return Err(SupervisorError::Invalid(
                "the state directory must be absolute".into(),
            ));
        }
        let exe = exe
            .to_str()
            .ok_or_else(|| SupervisorError::Invalid("the executable path is not UTF-8".into()))?;
        let state = state
            .to_str()
            .ok_or_else(|| SupervisorError::Invalid("the state path is not UTF-8".into()))?;
        if exe.contains('\n') || exe.contains('\r') {
            return Err(SupervisorError::Invalid(
                "the executable path contains a line break".into(),
            ));
        }
        if state.contains('\n') || state.contains('\r') {
            return Err(SupervisorError::Invalid(
                "the state path contains a line break".into(),
            ));
        }
        let escaped_exe = quote(exe);
        let environment = environment_assignment("POSTQUAY_HOME", state);
        Ok(format!(
            "{MARKER}\n\
             [Unit]\n\
             Description=Postquay local service\n\
             \n\
             [Service]\n\
             Type=simple\n\
             Environment={environment}\n\
             ExecStart={escaped_exe} service run\n\
             Restart=on-failure\n\
             RestartSec=2\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n"
        ))
    }

    /// ExecStart expands `$` variables, so literal dollars are doubled there.
    fn quote(value: &str) -> String {
        let mut out = String::from("\"");
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '%' => out.push_str("%%"),
                '$' => out.push_str("$$"),
                _ => out.push(ch),
            }
        }
        out.push('"');
        out
    }

    /// Environment assignments are quoted as a whole. Dollars are literal;
    /// percent signs still need specifier escaping.
    fn environment_assignment(name: &str, value: &str) -> String {
        let mut out = String::from("\"");
        out.push_str(name);
        out.push('=');
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '%' => out.push_str("%%"),
                _ => out.push(ch),
            }
        }
        out.push('"');
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn quotes_special_characters_and_rejects_line_breaks() {
            let content = unit_content(
                Path::new("/tmp/a b\"c%d$e\\f"),
                Path::new("/tmp/state with space%d$e\\f"),
            )
            .unwrap();
            assert!(content.contains("ExecStart=\"/tmp/a b\\\"c%%d$$e\\\\f\" service run\n"));
            assert!(
                content.contains("Environment=\"POSTQUAY_HOME=/tmp/state with space%%d$e\\\\f\"")
            );
            assert!(content.starts_with(MARKER));
            assert!(unit_content(Path::new("/tmp/a\nb"), Path::new("/tmp/state")).is_err());
            assert!(unit_content(Path::new("/bin/postquay"), Path::new("relative")).is_err());
        }

        #[test]
        fn installs_idempotently_and_uninstalls() {
            let config = PrivateDir::new("install");
            let exe = std::env::current_exe().unwrap();
            let state = config.path().join("state");
            let installed = install_at(config.path(), &exe, &state).unwrap();
            assert!(installed.changed);
            assert!(installed.unit_path.exists());
            assert_eq!(
                fs::read_link(&installed.wants_path).unwrap(),
                installed.unit_path
            );
            assert!(is_installed_at(config.path()).unwrap());
            let content = fs::read_to_string(&installed.unit_path).unwrap();
            assert!(content.starts_with(MARKER));

            let again = install_at(config.path(), &exe, &state).unwrap();
            assert!(!again.changed);

            let removed = uninstall_at(config.path()).unwrap();
            assert!(removed.changed);
            assert!(!removed.unit_path.exists());
            assert!(!removed.wants_path.exists());
            assert!(!is_installed_at(config.path()).unwrap());

            let again = uninstall_at(config.path()).unwrap();
            assert!(!again.changed);
        }

        #[test]
        fn refuses_an_unrelated_unit_without_changing_it() {
            let config = PrivateDir::new("conflict");
            let paths = unit_paths(config.path());
            ensure_dir(&paths.user).unwrap();
            fs::write(&paths.unit, b"[Unit]\nDescription=Other\n").unwrap();

            assert!(matches!(
                install_at(
                    config.path(),
                    Path::new("/bin/postquay"),
                    &config.path().join("state")
                ),
                Err(SupervisorError::Conflict(_))
            ));
            assert_eq!(
                fs::read(&paths.unit).unwrap(),
                b"[Unit]\nDescription=Other\n"
            );

            assert!(matches!(
                uninstall_at(config.path()),
                Err(SupervisorError::Conflict(_))
            ));
            assert_eq!(
                fs::read(&paths.unit).unwrap(),
                b"[Unit]\nDescription=Other\n"
            );
        }

        #[test]
        fn rolls_back_the_unit_when_the_wants_link_conflicts() {
            let config = PrivateDir::new("rollback");
            let paths = unit_paths(config.path());
            ensure_dir(&paths.wants_dir).unwrap();
            let other = paths.wants_dir.join("other.service");
            symlink(&other, &paths.wants).unwrap();

            assert!(matches!(
                install_at(
                    config.path(),
                    Path::new("/bin/postquay"),
                    &config.path().join("state")
                ),
                Err(SupervisorError::Conflict(_))
            ));
            assert!(!paths.unit.exists());
            assert_eq!(fs::read_link(&paths.wants).unwrap(), other);
        }

        #[test]
        fn refuses_a_symlink_unit() {
            let config = PrivateDir::new("symlink");
            let paths = unit_paths(config.path());
            ensure_dir(&paths.user).unwrap();
            let target = paths.user.join("target.service");
            fs::write(&target, b"[Unit]\nDescription=Other\n").unwrap();
            symlink(&target, &paths.unit).unwrap();

            assert!(matches!(
                install_at(
                    config.path(),
                    Path::new("/bin/postquay"),
                    &config.path().join("state")
                ),
                Err(SupervisorError::Conflict(_))
            ));
            assert_eq!(fs::read(&target).unwrap(), b"[Unit]\nDescription=Other\n");
        }

        struct PrivateDir {
            path: PathBuf,
        }

        impl PrivateDir {
            fn new(label: &str) -> Self {
                let path =
                    std::env::temp_dir().join(format!("pq-unit-{label}-{}", uuid::Uuid::new_v4()));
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
}
