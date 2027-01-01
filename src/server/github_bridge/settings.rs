use crate::names::is_valid_short_name;
use crate::server::config::ConfigError;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const MAX_SOURCES: usize = 16;
const MAX_CREDENTIAL: usize = 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server) struct Settings {
    pub name: String,
    pub organisation: String,
    pub project: String,
    pub repository: String,
    pub sender: String,
    pub reviewer_role: String,
    pub topic: Option<String>,
    pub token_file: PathBuf,
    pub webhook_secret_file: Option<PathBuf>,
    #[serde(default = "default_api_origin")]
    pub api_origin: String,
    #[serde(default = "default_poll_seconds")]
    pub poll_seconds: i64,
}

fn default_api_origin() -> String {
    "https://api.github.com".to_owned()
}

fn default_poll_seconds() -> i64 {
    60
}

pub(super) fn provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

pub(in crate::server) fn validate(
    settings: &mut [Settings],
    public_origin: Option<&str>,
) -> Result<(), ConfigError> {
    let invalid = || ConfigError::Invalid("Invalid GitHub bridge settings.");
    if settings.len() > MAX_SOURCES {
        return Err(invalid());
    }
    let mut names = HashSet::new();
    for source in settings {
        if !is_valid_short_name(&source.name)
            || !names.insert(source.name.clone())
            || !super::super::is_uuid(&source.organisation)
            || !is_valid_short_name(&source.project)
            || !is_valid_short_name(&source.sender)
            || !is_valid_short_name(&source.reviewer_role)
            || source
                .topic
                .as_deref()
                .is_some_and(|name| !is_valid_short_name(name))
            || !source
                .repository
                .split_once('/')
                .is_some_and(|(owner, repo)| provider_name(owner) && provider_name(repo))
            || !(1..=3600).contains(&source.poll_seconds)
            || !source.token_file.is_absolute()
            || source.webhook_secret_file.as_ref().is_some_and(|path| {
                !path.is_absolute()
                    || path == &source.token_file
                    || !public_origin.is_some_and(|origin| origin.starts_with("https://"))
            })
        {
            return Err(invalid());
        }
        source.api_origin =
            crate::client::validate_origin(&source.api_origin).map_err(|_| invalid())?;
        source.repository.make_ascii_lowercase();
    }
    Ok(())
}

pub(super) fn credential(path: &Path) -> Result<Zeroizing<String>, ConfigError> {
    let invalid =
        || ConfigError::Invalid("A GitHub bridge credential file is unreadable or invalid.");
    crate::ipc::refuse_reparse(path, "GitHub bridge credential").map_err(|_| invalid())?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| invalid())?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() > MAX_CREDENTIAL as u64 {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 {
            return Err(invalid());
        }
    }
    let mut raw = Zeroizing::new(String::new());
    file.take((MAX_CREDENTIAL + 1) as u64)
        .read_to_string(&mut raw)
        .map_err(|_| invalid())?;
    let value = raw.trim_end_matches(['\r', '\n']);
    if raw.len() > MAX_CREDENTIAL
        || value.len() < 16
        || !value.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(invalid());
    }
    Ok(Zeroizing::new(value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            name: "fixture-provider".to_owned(),
            organisation: "00000000-0000-4000-8000-0000000000a1".to_owned(),
            project: "fixture-project".to_owned(),
            repository: "Fixture-Org/Fixture-Repo".to_owned(),
            sender: "operator".to_owned(),
            reviewer_role: "reviewer".to_owned(),
            topic: None,
            token_file: std::env::temp_dir().join("fixture-token"),
            webhook_secret_file: None,
            api_origin: "http://127.0.0.1:8080".to_owned(),
            poll_seconds: 15,
        }
    }

    #[test]
    fn configuration_requires_a_safe_origin_and_separate_webhook_file() {
        let mut source = settings();
        validate(std::slice::from_mut(&mut source), None).unwrap();
        assert_eq!(source.repository, "fixture-org/fixture-repo");
        source.webhook_secret_file = Some(source.token_file.clone());
        assert!(
            validate(
                std::slice::from_mut(&mut source),
                Some("https://fixture.test")
            )
            .is_err()
        );
        source.webhook_secret_file = Some(std::env::temp_dir().join("fixture-webhook"));
        assert!(validate(std::slice::from_mut(&mut source), None).is_err());
        assert!(
            validate(
                std::slice::from_mut(&mut source),
                Some("https://fixture.test")
            )
            .is_ok()
        );
        source.api_origin = "http://fixture.test".to_owned();
        assert!(
            validate(
                std::slice::from_mut(&mut source),
                Some("https://fixture.test")
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn credentials_require_a_private_regular_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("token");
        let link = directory.path().join("link");
        std::fs::write(&file, "synthetic-bridge-credential\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(credential(&file).is_err());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            credential(&file).unwrap().as_str(),
            "synthetic-bridge-credential"
        );
        symlink(&file, &link).unwrap();
        assert!(credential(&link).is_err());
        assert!(credential(directory.path()).is_err());
    }
}
