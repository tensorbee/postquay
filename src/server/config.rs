//! Server configuration for `postquay serve --config PATH`.
//!
//! The file is TOML with one `[server]` table. Unknown keys are refused so a
//! secret cannot be placed inline; secret material is referenced by file path
//! elsewhere. A non-loopback listener requires an explicit opt-in.

use serde::Deserialize;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECONDS: u64 = 10;
pub const DEFAULT_LOG_LEVEL: &str = "info";
pub const MAX_SHUTDOWN_TIMEOUT_SECONDS: u64 = 300;

#[derive(Debug)]
pub enum ConfigError {
    Unreadable,
    Invalid(&'static str),
    InvalidListen,
    NonLoopback,
}

impl ConfigError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unreadable => "config_unreadable",
            Self::Invalid(_) => "invalid_config",
            Self::InvalidListen => "invalid_listen_address",
            Self::NonLoopback => "non_loopback_listener",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Unreadable => "The server configuration file could not be read.",
            Self::Invalid(message) => message,
            Self::InvalidListen => {
                "The configured listener must be an IP address and port, for example 127.0.0.1:8787."
            }
            Self::NonLoopback => {
                "A non-loopback listener requires allow_non_loopback = true in the server configuration."
            }
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.description())
    }
}

impl std::error::Error for ConfigError {}

/// Validated configuration consumed by the server runtime.
#[derive(Debug, Clone)]
pub struct ValidatedConfig {
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    pub shutdown_timeout: Duration,
    pub log_level: tracing::Level,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    server: ServerSection,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerSection {
    #[serde(default = "default_listen")]
    listen: String,
    data_dir: PathBuf,
    #[serde(default)]
    allow_non_loopback: bool,
    #[serde(default = "default_shutdown_timeout")]
    shutdown_timeout_seconds: u64,
    #[serde(default = "default_log_level")]
    log_level: String,
}

fn default_listen() -> String {
    DEFAULT_LISTEN.to_owned()
}

fn default_shutdown_timeout() -> u64 {
    DEFAULT_SHUTDOWN_TIMEOUT_SECONDS
}

fn default_log_level() -> String {
    DEFAULT_LOG_LEVEL.to_owned()
}

pub fn load(path: &Path) -> Result<ValidatedConfig, ConfigError> {
    let contents = std::fs::read_to_string(path).map_err(|_| ConfigError::Unreadable)?;
    parse(&contents)
}

/// Parse configuration text. Kept separate from file access so tests can
/// exercise every refusal without touching the filesystem.
pub fn parse(contents: &str) -> Result<ValidatedConfig, ConfigError> {
    let config: Config = toml::from_str(contents).map_err(|_| {
        ConfigError::Invalid(
            "The server configuration is not valid TOML or contains unsupported keys.",
        )
    })?;
    let server = config.server;

    if !server.data_dir.is_absolute() {
        return Err(ConfigError::Invalid(
            "The server data_dir must be an absolute path.",
        ));
    }

    let listen: SocketAddr = server
        .listen
        .parse()
        .map_err(|_| ConfigError::InvalidListen)?;
    if !listen.ip().is_loopback() && !server.allow_non_loopback {
        return Err(ConfigError::NonLoopback);
    }

    if server.shutdown_timeout_seconds == 0
        || server.shutdown_timeout_seconds > MAX_SHUTDOWN_TIMEOUT_SECONDS
    {
        return Err(ConfigError::Invalid(
            "shutdown_timeout_seconds must be between 1 and 300.",
        ));
    }

    let log_level = match server.log_level.as_str() {
        "error" => tracing::Level::ERROR,
        "warn" => tracing::Level::WARN,
        "info" => tracing::Level::INFO,
        "debug" => tracing::Level::DEBUG,
        "trace" => tracing::Level::TRACE,
        _ => {
            return Err(ConfigError::Invalid(
                "log_level must be one of error, warn, info, debug or trace.",
            ));
        }
    };

    Ok(ValidatedConfig {
        listen,
        data_dir: server.data_dir,
        shutdown_timeout: Duration::from_secs(server.shutdown_timeout_seconds),
        log_level,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(extra: &str) -> String {
        format!("[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = \"/tmp/postquay-server\"\n{extra}")
    }

    #[test]
    fn applies_documented_defaults() {
        let config = parse("[server]\ndata_dir = \"/var/lib/postquay\"\n").expect("valid");
        assert_eq!(config.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(config.shutdown_timeout, Duration::from_secs(10));
        assert_eq!(config.log_level, tracing::Level::INFO);
        assert!(config.listen.ip().is_loopback());
    }

    #[test]
    fn accepts_an_ephemeral_loopback_port() {
        let config = parse(&valid("")).expect("valid");
        assert_eq!(config.listen.port(), 0);
        assert!(config.listen.ip().is_loopback());
    }

    #[test]
    fn refuses_a_relative_data_dir() {
        let error = parse("[server]\ndata_dir = \"relative/path\"\n").expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }

    #[test]
    fn refuses_unknown_keys_including_inline_secrets() {
        for extra in ["token = \"secret\"\n", "client_secret = \"secret\"\n"] {
            let error = parse(&valid(extra)).expect_err("refused");
            assert_eq!(error.code(), "invalid_config");
        }
        let error = parse("[server]\ndata_dir = \"/tmp/x\"\n[identity]\nissuer = \"https://x\"\n")
            .expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }

    #[test]
    fn refuses_a_malformed_document() {
        let error = parse("not toml at all").expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
        let error = parse("[server]\ndata_dir = 7\n").expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }

    #[test]
    fn refuses_an_invalid_listener() {
        let error = parse("[server]\nlisten = \"localhost:8787\"\ndata_dir = \"/tmp/x\"\n")
            .expect_err("refused");
        assert_eq!(error.code(), "invalid_listen_address");
    }

    #[test]
    fn refuses_a_non_loopback_listener_without_opt_in() {
        let error = parse("[server]\nlisten = \"0.0.0.0:8787\"\ndata_dir = \"/tmp/x\"\n")
            .expect_err("refused");
        assert_eq!(error.code(), "non_loopback_listener");

        let error = parse("[server]\nlisten = \"[::]:8787\"\ndata_dir = \"/tmp/x\"\n")
            .expect_err("refused");
        assert_eq!(error.code(), "non_loopback_listener");
    }

    #[test]
    fn accepts_ipv6_loopback() {
        let config =
            parse("[server]\nlisten = \"[::1]:0\"\ndata_dir = \"/tmp/x\"\n").expect("valid");
        assert!(config.listen.ip().is_loopback());
    }

    #[test]
    fn accepts_a_non_loopback_listener_with_explicit_opt_in() {
        let config = parse(
            "[server]\nlisten = \"0.0.0.0:8787\"\ndata_dir = \"/tmp/x\"\nallow_non_loopback = true\n",
        )
        .expect("valid");
        assert!(!config.listen.ip().is_loopback());
    }

    #[test]
    fn refuses_out_of_range_shutdown_timeouts() {
        for seconds in ["0", "301"] {
            let error = parse(&valid(&format!("shutdown_timeout_seconds = {seconds}\n")))
                .expect_err("refused");
            assert_eq!(error.code(), "invalid_config");
        }
    }

    #[test]
    fn refuses_an_unknown_log_level() {
        let error = parse(&valid("log_level = \"verbose\"\n")).expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }
}
