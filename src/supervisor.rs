//! Opt-in login registration for the local service.
//!
//! Linux uses a systemd user unit and an owned `default.target.wants` link.
//! macOS writes an owned launchd plist and prints the `launchctl` commands for
//! the operator; it never calls `launchctl` itself. Windows returns
//! `Unsupported` (deferred by S11-O1). Registration never overwrites an
//! unrelated unit or plist and never calls the user manager.

use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum SupervisorError {
    #[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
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
    /// Operator commands to activate the registration. Empty on Linux, which
    /// has no separate activation step.
    pub activation_commands: Vec<String>,
}

pub struct Removal {
    pub unit_path: PathBuf,
    pub wants_path: PathBuf,
    pub changed: bool,
    /// Operator commands to deactivate the registration. Empty on Linux.
    pub deactivation_commands: Vec<String>,
}

#[cfg(target_os = "linux")]
pub fn install(state: &std::path::Path) -> Result<Installation, SupervisorError> {
    let exe = std::env::current_exe().map_err(SupervisorError::Io)?;
    let exe = crate::self_update::login_executable(&exe);
    linux::install_for(&exe, state)
}

#[cfg(target_os = "macos")]
pub fn install(state: &std::path::Path) -> Result<Installation, SupervisorError> {
    macos::install_for(state)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn install(_state: &std::path::Path) -> Result<Installation, SupervisorError> {
    Err(SupervisorError::Unsupported)
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> Result<Removal, SupervisorError> {
    linux::uninstall()
}

/// Remove the owned login registration only when it points at one of
/// `install_roots` (lexical or canonical spellings of the same install root,
/// C48-OPS-002). An unrelated or user-edited unit/plist is left in place.
#[cfg(target_os = "linux")]
pub fn uninstall_for_install(
    install_roots: &[&std::path::Path],
) -> Result<Option<Removal>, SupervisorError> {
    linux::uninstall_for_install(install_roots)
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<Removal, SupervisorError> {
    macos::uninstall()
}

#[cfg(target_os = "macos")]
pub fn uninstall_for_install(
    install_roots: &[&std::path::Path],
) -> Result<Option<Removal>, SupervisorError> {
    macos::uninstall_for_install(install_roots)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn uninstall() -> Result<Removal, SupervisorError> {
    Err(SupervisorError::Unsupported)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn uninstall_for_install(
    _install_roots: &[&std::path::Path],
) -> Result<Option<Removal>, SupervisorError> {
    Ok(None)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn candidate_root_strings(
    install_roots: &[&std::path::Path],
) -> Result<Vec<String>, SupervisorError> {
    let mut out = Vec::new();
    for root in install_roots {
        let text = root
            .to_str()
            .ok_or_else(|| SupervisorError::Invalid("the install root is not UTF-8".into()))?;
        if !out.iter().any(|existing| existing == text) {
            out.push(text.to_owned());
        }
        if let Ok(real) = std::fs::canonicalize(root)
            && let Some(real_text) = real.to_str()
            && !out.iter().any(|existing| existing == real_text)
        {
            out.push(real_text.to_owned());
        }
    }
    Ok(out)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn install_root_from_executable(exe: &str) -> Option<&std::path::Path> {
    let path = std::path::Path::new(exe);
    let parent = path.parent()?;
    if parent.file_name().and_then(|name| name.to_str()) == Some("current") {
        return parent.parent();
    }
    let grandparent = parent.parent()?;
    if grandparent.file_name().and_then(|name| name.to_str()) == Some("releases") {
        return grandparent.parent();
    }
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn executable_belongs_to_roots(exe: &str, roots: &[String]) -> bool {
    let Some(recorded_root) = install_root_from_executable(exe) else {
        return false;
    };
    if recorded_root
        .to_str()
        .is_some_and(|text| roots.iter().any(|root| root == text))
    {
        return true;
    }
    if let Ok(real_recorded) = std::fs::canonicalize(recorded_root)
        && let Some(real_text) = real_recorded.to_str()
        && roots.iter().any(|root| root == real_text)
    {
        return true;
    }
    false
}

#[cfg(target_os = "linux")]
pub fn is_installed() -> Result<bool, SupervisorError> {
    linux::is_installed()
}

#[cfg(target_os = "macos")]
pub fn is_installed() -> Result<bool, SupervisorError> {
    macos::is_installed()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn is_installed() -> Result<bool, SupervisorError> {
    Ok(false)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Installation, Removal, SupervisorError};
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    const LABEL: &str = "dev.postquay.service";
    const PLIST_NAME: &str = "dev.postquay.service.plist";
    const MARKER: &str =
        "<!-- Managed by Postquay; remove with: postquay service uninstall-at-login -->";
    const PLIST_MODE: u32 = 0o600;

    pub fn install_for(state: &Path) -> Result<Installation, SupervisorError> {
        let home = home()?;
        let exe = std::env::current_exe().map_err(SupervisorError::Io)?;
        let exe = crate::self_update::login_executable(&exe);
        install_at(&home, &exe, state)
    }

    pub fn uninstall() -> Result<Removal, SupervisorError> {
        let home = home()?;
        uninstall_at(&home)
    }

    pub fn is_installed() -> Result<bool, SupervisorError> {
        let home = home()?;
        is_installed_at(&home)
    }

    fn home() -> Result<PathBuf, SupervisorError> {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| SupervisorError::Invalid("HOME is not set".into()))?;
        let path = PathBuf::from(home);
        if !path.is_absolute() {
            return Err(SupervisorError::Invalid(
                "the user home directory must be absolute".into(),
            ));
        }
        Ok(path)
    }

    fn plist_path(home: &Path) -> PathBuf {
        home.join("Library").join("LaunchAgents").join(PLIST_NAME)
    }

    fn install_at(home: &Path, exe: &Path, state: &Path) -> Result<Installation, SupervisorError> {
        let plist = plist_path(home);
        let content = plist_content(exe, state)?;
        let agents = plist
            .parent()
            .ok_or_else(|| SupervisorError::Invalid("plist path has no parent".into()))?;
        ensure_dir(&home.join("Library"))?;
        ensure_dir(agents)?;

        let existing = read_regular_optional(&plist)?;
        let changed = match &existing {
            Some(current) if current == content.as_bytes() => false,
            Some(current) => {
                if !is_owned(current) {
                    return Err(SupervisorError::Conflict(format!(
                        "{} is not managed by Postquay",
                        plist.display()
                    )));
                }
                atomic_write(&plist, content.as_bytes(), PLIST_MODE)?;
                true
            }
            None => {
                atomic_write(&plist, content.as_bytes(), PLIST_MODE)?;
                true
            }
        };

        Ok(Installation {
            unit_path: plist.clone(),
            wants_path: plist.clone(),
            changed,
            activation_commands: vec![bootstrap_command(&plist)?, bootout_command(&plist)?],
        })
    }

    fn uninstall_at(home: &Path) -> Result<Removal, SupervisorError> {
        let plist = plist_path(home);
        let existing = read_regular_optional(&plist)?;
        if existing.as_ref().is_some_and(|content| !is_owned(content)) {
            return Err(SupervisorError::Conflict(format!(
                "{} is not managed by Postquay",
                plist.display()
            )));
        }
        let changed = match existing {
            Some(_) => {
                fs::remove_file(&plist)?;
                true
            }
            None => false,
        };
        let deactivation_commands = if changed {
            vec![bootout_command(&plist)?]
        } else {
            Vec::new()
        };
        Ok(Removal {
            unit_path: plist.clone(),
            wants_path: plist,
            changed,
            deactivation_commands,
        })
    }

    pub fn uninstall_for_install(
        install_roots: &[&Path],
    ) -> Result<Option<Removal>, SupervisorError> {
        let home = home()?;
        uninstall_for_install_at(&home, install_roots)
    }

    fn uninstall_for_install_at(
        home: &Path,
        install_roots: &[&Path],
    ) -> Result<Option<Removal>, SupervisorError> {
        let plist = plist_path(home);
        let Some(content) = read_regular_optional(&plist)? else {
            return Ok(None);
        };
        if !is_owned(&content) {
            return Ok(None);
        }
        let roots = super::candidate_root_strings(install_roots)?;
        // The program it starts, not merely a path that begins alike.
        let text = String::from_utf8_lossy(&content);
        if !program_argument_executable(&text)
            .is_some_and(|exe| super::executable_belongs_to_roots(&exe, &roots))
        {
            return Ok(None);
        }
        fs::remove_file(&plist)?;
        Ok(Some(Removal {
            unit_path: plist.clone(),
            wants_path: plist,
            changed: true,
            deactivation_commands: Vec::new(),
        }))
    }

    fn is_installed_at(home: &Path) -> Result<bool, SupervisorError> {
        let plist = plist_path(home);
        let content = match read_regular_optional(&plist)? {
            Some(content) => content,
            None => return Ok(false),
        };
        if !is_owned(&content) {
            return Ok(false);
        }
        let exe = std::env::current_exe().map_err(SupervisorError::Io)?;
        let exe = crate::self_update::login_executable(&exe);
        let exe = exe
            .to_str()
            .ok_or_else(|| SupervisorError::Invalid("the executable path is not UTF-8".into()))?;
        let text = String::from_utf8_lossy(&content);
        let expected = format!("<string>{}</string>", xml_escape(exe));
        Ok(text.contains(&expected)
            && text.contains("<string>service</string>")
            && text.contains("<string>run</string>"))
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

    fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<(), SupervisorError> {
        let parent = path
            .parent()
            .ok_or_else(|| SupervisorError::Invalid("plist path has no parent".into()))?;
        let temp = parent.join(format!(".{PLIST_NAME}-{}.tmp", uuid::Uuid::new_v4()));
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
        String::from_utf8_lossy(content).contains(MARKER)
    }

    fn plist_content(exe: &Path, state: &Path) -> Result<String, SupervisorError> {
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
        let exe = xml_escape(exe);
        let state = xml_escape(state);
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             {MARKER}\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\
             \t<string>{LABEL}</string>\n\
             \t<key>ProgramArguments</key>\n\
             \t<array>\n\
             \t\t<string>{exe}</string>\n\
             \t\t<string>service</string>\n\
             \t\t<string>run</string>\n\
             \t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<true/>\n\
             \t<key>KeepAlive</key>\n\
             \t<false/>\n\
             \t<key>EnvironmentVariables</key>\n\
             \t<dict>\n\
             \t\t<key>POSTQUAY_HOME</key>\n\
             \t\t<string>{state}</string>\n\
             \t</dict>\n\
             </dict>\n\
             </plist>\n"
        ))
    }

    fn program_argument_executable(text: &str) -> Option<String> {
        let after_key = text.split_once("<key>ProgramArguments</key>")?.1;
        let after_array = after_key.split_once("<array>")?.1;
        let array_body = after_array.split_once("</array>")?.0;
        let after_string = array_body.split_once("<string>")?.1;
        let raw_exe = after_string.split_once("</string>")?.0;
        Some(xml_unescape(raw_exe))
    }

    fn xml_unescape(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix("&amp;") {
                out.push('&');
                rest = after;
            } else if let Some(after) = rest.strip_prefix("&lt;") {
                out.push('<');
                rest = after;
            } else if let Some(after) = rest.strip_prefix("&gt;") {
                out.push('>');
                rest = after;
            } else if let Some(after) = rest.strip_prefix("&quot;") {
                out.push('"');
                rest = after;
            } else if let Some(after) = rest.strip_prefix("&apos;") {
                out.push('\'');
                rest = after;
            } else if let Some(ch) = rest.chars().next() {
                out.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
        out
    }

    fn xml_escape(value: &str) -> String {
        let mut out = String::new();
        for ch in value.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&apos;"),
                _ => out.push(ch),
            }
        }
        out
    }

    fn shell_quote(value: &str) -> String {
        let mut out = String::from("'");
        for ch in value.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        out
    }

    fn bootstrap_command(plist: &Path) -> Result<String, SupervisorError> {
        let path = plist
            .to_str()
            .ok_or_else(|| SupervisorError::Invalid("the plist path is not UTF-8".into()))?;
        Ok(format!(
            "launchctl bootstrap gui/$(id -u) {}",
            shell_quote(path)
        ))
    }

    fn bootout_command(plist: &Path) -> Result<String, SupervisorError> {
        let path = plist
            .to_str()
            .ok_or_else(|| SupervisorError::Invalid("the plist path is not UTF-8".into()))?;
        Ok(format!(
            "launchctl bootout gui/$(id -u) {}",
            shell_quote(path)
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_the_install_that_registered_it_removes_the_login_item() {
            let home = tempfile::tempdir().expect("home");
            let state = home.path().join("state");
            for name in ["pq-staging", "pq & \"co\" %d $e"] {
                let root = home.path().join(name);
                let exe = root.join("current/postquay");
                install_at(home.path(), &exe, &state).expect("install");
                for other in ["pq", "pq-stag", "state"] {
                    let other = home.path().join(other);
                    let removed =
                        uninstall_for_install_at(home.path(), &[other.as_path()]).expect("other");
                    assert!(removed.is_none(), "{name}");
                }
                let removed =
                    uninstall_for_install_at(home.path(), &[root.as_path()]).expect("own");
                assert!(removed.is_some_and(|removal| removal.changed), "{name}");
                let again =
                    uninstall_for_install_at(home.path(), &[root.as_path()]).expect("again");
                assert!(again.is_none(), "{name}");
            }
        }

        #[test]
        fn cycle48_removes_login_item_across_symlinked_parent_aliases() {
            let home = tempfile::tempdir().expect("home");
            let real_parent = home.path().join("real");
            let link_parent = home.path().join("link");
            let real_root = real_parent.join("postquay");
            fs::create_dir_all(&real_root).expect("real root");
            std::os::unix::fs::symlink(&real_parent, &link_parent).expect("symlink");
            let lexical_root = link_parent.join("postquay");
            let state = home.path().join("state");

            // Registered via lexical path, uninstalled via canonical + recorded roots.
            let exe = lexical_root.join("current/postquay");
            install_at(home.path(), &exe, &state).expect("install lexical");
            let removed = uninstall_for_install_at(
                home.path(),
                &[real_root.as_path(), lexical_root.as_path()],
            )
            .expect("remove lexical via alias");
            assert!(removed.is_some_and(|r| r.changed));

            // Registered via canonical path, uninstalled via lexical path alone.
            let exe_real = real_root.join("current/postquay");
            install_at(home.path(), &exe_real, &state).expect("install canonical");
            let removed = uninstall_for_install_at(home.path(), &[lexical_root.as_path()])
                .expect("remove canonical via lexical");
            assert!(removed.is_some_and(|r| r.changed));

            // Registered via one symlink alias, uninstalled via a second symlink alias.
            let other_link_parent = home.path().join("link-b");
            std::os::unix::fs::symlink(&real_parent, &other_link_parent).expect("second symlink");
            let other_lexical_root = other_link_parent.join("postquay");
            let exe_release = lexical_root.join("releases/0.1.0/postquay");
            install_at(home.path(), &exe_release, &state).expect("install via first alias");
            let unrelated_root = home.path().join("other-install");
            fs::create_dir_all(&unrelated_root).expect("unrelated root");
            assert!(
                uninstall_for_install_at(home.path(), &[unrelated_root.as_path()])
                    .expect("unrelated")
                    .is_none()
            );
            let removed = uninstall_for_install_at(home.path(), &[other_lexical_root.as_path()])
                .expect("remove first alias via second alias");
            assert!(removed.is_some_and(|r| r.changed));
        }
    }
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
            activation_commands: Vec::new(),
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
            deactivation_commands: Vec::new(),
        })
    }

    pub fn uninstall_for_install(
        install_roots: &[&Path],
    ) -> Result<Option<Removal>, SupervisorError> {
        let config = config_home()?;
        uninstall_for_install_at(&config, install_roots)
    }

    fn uninstall_for_install_at(
        config: &Path,
        install_roots: &[&Path],
    ) -> Result<Option<Removal>, SupervisorError> {
        let paths = unit_paths(config);
        let Some(content) = read_regular_optional(&paths.unit)? else {
            return Ok(None);
        };
        if !is_owned(&content) {
            return Ok(None);
        }
        let roots = super::candidate_root_strings(install_roots)?;
        // The program it starts, not merely a path that begins alike.
        let text = String::from_utf8_lossy(&content);
        let matches = roots.iter().any(|root| {
            let quoted = quote(root);
            let start = format!("\nExecStart={}/", quoted.trim_end_matches('"'));
            text.contains(&start)
        }) || exec_start_executable(&text)
            .is_some_and(|exe| super::executable_belongs_to_roots(&exe, &roots));
        if !matches {
            return Ok(None);
        }
        let mut changed = false;
        if let Some(target) = read_link_optional(&paths.wants)?
            && target == paths.unit
        {
            fs::remove_file(&paths.wants)?;
            changed = true;
        }
        if let Err(error) = fs::remove_file(&paths.unit) {
            if changed {
                let _ = symlink(&paths.unit, &paths.wants);
            }
            return Err(error.into());
        }
        Ok(Some(Removal {
            unit_path: paths.unit,
            wants_path: paths.wants,
            changed: true,
            deactivation_commands: Vec::new(),
        }))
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

    fn exec_start_executable(text: &str) -> Option<String> {
        let rest = text.split_once("\nExecStart=\"")?.1;
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => return Some(out),
                '\\' => out.push(chars.next()?),
                '%' => {
                    if chars.next()? == '%' {
                        out.push('%');
                    } else {
                        return None;
                    }
                }
                '$' => {
                    if chars.next()? == '$' {
                        out.push('$');
                    } else {
                        return None;
                    }
                }
                _ => out.push(ch),
            }
        }
        None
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
        fn only_the_install_that_registered_it_removes_the_login_item() {
            let home = tempfile::tempdir().expect("home");
            let state = home.path().join("state");
            for name in ["pq-staging", "pq & \"co\" %d $e"] {
                let root = home.path().join(name);
                let exe = root.join("current/postquay");
                install_at(home.path(), &exe, &state).expect("install");
                for other in ["pq", "pq-stag", "state"] {
                    let other = home.path().join(other);
                    let removed =
                        uninstall_for_install_at(home.path(), &[other.as_path()]).expect("other");
                    assert!(removed.is_none(), "{name}");
                }
                let removed =
                    uninstall_for_install_at(home.path(), &[root.as_path()]).expect("own");
                assert!(removed.is_some_and(|removal| removal.changed), "{name}");
                let again =
                    uninstall_for_install_at(home.path(), &[root.as_path()]).expect("again");
                assert!(again.is_none(), "{name}");
            }
        }

        #[test]
        fn cycle48_removes_login_item_across_symlinked_parent_aliases() {
            let home = PrivateDir::new("symlink-alias");
            let real_parent = home.path().join("real");
            let link_parent = home.path().join("link");
            let real_root = real_parent.join("postquay");
            fs::create_dir_all(&real_root).expect("real root");
            symlink(&real_parent, &link_parent).expect("symlink");
            let lexical_root = link_parent.join("postquay");
            let other_root = home.path().join("other-install");
            fs::create_dir_all(&other_root).expect("other root");
            let state = home.path().join("state");

            // Registered via lexical path, uninstalled via canonical + recorded roots.
            let exe = lexical_root.join("current/postquay");
            install_at(home.path(), &exe, &state).expect("install lexical");
            assert!(
                uninstall_for_install_at(home.path(), &[other_root.as_path()])
                    .expect("other")
                    .is_none(),
                "another install must not remove this login unit"
            );
            let removed = uninstall_for_install_at(
                home.path(),
                &[real_root.as_path(), lexical_root.as_path()],
            )
            .expect("remove lexical via alias");
            assert!(removed.is_some_and(|r| r.changed));

            // Registered via canonical path, uninstalled via lexical path alone.
            let exe_real = real_root.join("current/postquay");
            install_at(home.path(), &exe_real, &state).expect("install canonical");
            let removed = uninstall_for_install_at(home.path(), &[lexical_root.as_path()])
                .expect("remove canonical via lexical");
            assert!(removed.is_some_and(|r| r.changed));

            // Registered via one symlink alias, uninstalled via a second symlink alias.
            let other_link_parent = home.path().join("link-b");
            std::os::unix::fs::symlink(&real_parent, &other_link_parent).expect("second symlink");
            let other_lexical_root = other_link_parent.join("postquay");
            let exe_release = lexical_root.join("releases/0.1.0/postquay");
            install_at(home.path(), &exe_release, &state).expect("install via first alias");
            let unrelated_root = home.path().join("other-install");
            fs::create_dir_all(&unrelated_root).expect("unrelated root");
            assert!(
                uninstall_for_install_at(home.path(), &[unrelated_root.as_path()])
                    .expect("unrelated")
                    .is_none()
            );
            let removed = uninstall_for_install_at(home.path(), &[other_lexical_root.as_path()])
                .expect("remove first alias via second alias");
            assert!(removed.is_some_and(|r| r.changed));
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
