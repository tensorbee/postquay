//! Guided first start for the single-binary server.

use super::{ServeError, config, fs, people};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) struct InitOptions {
    pub config: Option<String>,
    pub data_dir: Option<String>,
    pub listen: Option<String>,
    pub address: Option<String>,
    pub allow_non_loopback: bool,
    pub operator: Option<InitialOperator>,
}

pub(crate) struct InitialOperator {
    pub organisation: String,
    pub name: String,
}

pub(super) fn prepare(options: &InitOptions) -> Result<config::ValidatedConfig, ServeError> {
    if let Some(operator) = &options.operator {
        people::clean_name(&operator.organisation, super::tenancy::MAX_ORG_NAME)
            .and_then(|_| people::clean_name(&operator.name, people::MAX_PERSON_NAME))
            .map_err(|error| ServeError::usage(error.code(), error.description()))?;
    }
    let data_dir = options
        .data_dir
        .as_ref()
        .map(PathBuf::from)
        .or_else(config::default_data_dir);
    let config_path = options
        .config
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("POSTQUAY_SERVER_CONFIG").map(PathBuf::from))
        .or_else(|| {
            let system = PathBuf::from(config::SYSTEM_CONFIG);
            if system.exists() {
                Some(system)
            } else {
                Some(data_dir.as_ref()?.join("server.toml"))
            }
        })
        .ok_or_else(config_error)?;
    let read = || {
        config::load(&config_path)
            .map_err(|error| ServeError::usage(error.code(), error.description()))
    };
    match std::fs::symlink_metadata(&config_path) {
        Ok(meta) if meta.is_file() && !fs::is_symlink_or_reparse(&meta) => return read(),
        Ok(_) => return Err(config_error()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(config_error()),
    }
    let data = data_dir
        .as_deref()
        .and_then(Path::to_str)
        .ok_or_else(config_error)?;
    let mut document = toml::Table::new();
    let mut server = toml::Table::new();
    server.insert("data_dir".into(), data.into());
    server.insert(
        "listen".into(),
        options
            .listen
            .as_deref()
            .unwrap_or(config::DEFAULT_LISTEN)
            .into(),
    );
    server.insert(
        "allow_non_loopback".into(),
        options.allow_non_loopback.into(),
    );
    document.insert("server".into(), server.into());
    if let Some(address) = &options.address {
        document.insert("public_origin".into(), address.as_str().into());
    }
    let text = toml::to_string_pretty(&document).map_err(|_| config_error())?;
    let validated = config::parse(&text)
        .map_err(|error| ServeError::usage(error.code(), error.description()))?;
    fs::prepare_data_dir(&validated.data_dir)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
    let parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|_| config_error())?;
    let pending = parent.join(format!(".postquay-config-{}.tmp", Uuid::new_v4()));
    let result = write_new(&pending, &config_path, text.as_bytes());
    let _ = std::fs::remove_file(&pending);
    match result {
        Ok(()) => Ok(validated),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(&config_path).map_err(|_| config_error())?;
            if metadata.is_file() && !fs::is_symlink_or_reparse(&metadata) {
                read()
            } else {
                Err(config_error())
            }
        }
        Err(_) => Err(config_error()),
    }
}

fn write_new(pending: &Path, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(pending)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    // Publishing by link keeps an existing operator configuration intact.
    std::fs::hard_link(pending, target)
}

fn config_error() -> ServeError {
    ServeError::usage(
        "config_unreadable",
        "The server configuration could not be read or created.",
    )
}
