//! Server configuration for `postquay serve --config PATH`.
//!
//! The file is TOML with one `[server]` table. Unknown keys are refused so a
//! secret cannot be placed inline; secret material is referenced by file path
//! elsewhere. A non-loopback listener requires an explicit opt-in.

use crate::server::auth::config::{
    AuthConfig, AuthConfigError, DEFAULT_ACCESS_TOKEN_TTL_SECONDS, DEFAULT_CLOCK_SKEW_SECONDS,
    DEFAULT_JWKS_CACHE_SECONDS, DEFAULT_REFRESH_TOKEN_TTL_SECONDS,
};
use crate::server::tenancy::{MAX_ORG_NAME, OrganisationSeed};
use serde::Deserialize;
use std::collections::HashSet;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECONDS: u64 = 10;
pub const DEFAULT_LOG_LEVEL: &str = "info";
pub const MAX_SHUTDOWN_TIMEOUT_SECONDS: u64 = 300;
/// The minimum restore window is seven days (S7-R4). Values below it are
/// refused so an operator cannot shorten the documented window by mistake.
pub const MIN_RESTORE_WINDOW_SECONDS: u64 = 604_800;
pub const DEFAULT_RESTORE_WINDOW_SECONDS: u64 = MIN_RESTORE_WINDOW_SECONDS;

/// `[lifecycle]` settings. All policies default to off, so purge is refused
/// only by the phase, deadline and confirmation rules unless an operator opts
/// in. A global legal hold refuses purge for every channel in S07.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleConfig {
    pub restore_window_seconds: u64,
    pub legal_hold: bool,
    pub retention_seconds: u64,
    pub second_approver: bool,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            restore_window_seconds: DEFAULT_RESTORE_WINDOW_SECONDS,
            legal_hold: false,
            retention_seconds: 0,
            second_approver: false,
        }
    }
}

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

impl From<AuthConfigError> for ConfigError {
    fn from(error: AuthConfigError) -> Self {
        Self::Invalid(error.description())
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
    pub auth: AuthConfig,
    /// `[lifecycle]` restore window, legal hold, retention and second approver.
    pub lifecycle: LifecycleConfig,
    /// Public origin used in invitation links (F-021). Validated when present.
    pub public_origin: Option<String>,
    /// Operator-pinned organisations and their bootstrap administrators.
    pub organisations: Vec<OrganisationSeed>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    server: ServerSection,
    auth: AuthSection,
    #[serde(default)]
    lifecycle: LifecycleSection,
    #[serde(default)]
    public_origin: Option<String>,
    #[serde(default)]
    organisations: Vec<OrganisationEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OrganisationEntry {
    id: String,
    name: String,
    bootstrap_admin_issuer: String,
    bootstrap_admin_subject: String,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthSection {
    issuer: String,
    client_id: String,
    #[serde(default = "default_scopes")]
    scopes: Vec<String>,
    #[serde(default)]
    device_code: bool,
    #[serde(default = "default_access_ttl")]
    access_token_ttl_seconds: u64,
    #[serde(default = "default_refresh_ttl")]
    refresh_token_ttl_seconds: u64,
    #[serde(default = "default_jwks_cache")]
    jwks_cache_seconds: u64,
    #[serde(default = "default_clock_skew")]
    clock_skew_seconds: u64,
    #[serde(default)]
    allow_loopback_issuer: bool,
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

fn default_scopes() -> Vec<String> {
    vec![
        "openid".to_owned(),
        "profile".to_owned(),
        "email".to_owned(),
    ]
}

fn default_access_ttl() -> u64 {
    DEFAULT_ACCESS_TOKEN_TTL_SECONDS
}

fn default_refresh_ttl() -> u64 {
    DEFAULT_REFRESH_TOKEN_TTL_SECONDS
}

fn default_jwks_cache() -> u64 {
    DEFAULT_JWKS_CACHE_SECONDS
}

fn default_clock_skew() -> u64 {
    DEFAULT_CLOCK_SKEW_SECONDS
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LifecycleSection {
    #[serde(default = "default_restore_window")]
    restore_window_seconds: u64,
    #[serde(default)]
    legal_hold: bool,
    #[serde(default)]
    retention_seconds: u64,
    #[serde(default)]
    second_approver: bool,
}

impl Default for LifecycleSection {
    fn default() -> Self {
        Self {
            restore_window_seconds: DEFAULT_RESTORE_WINDOW_SECONDS,
            legal_hold: false,
            retention_seconds: 0,
            second_approver: false,
        }
    }
}

fn default_restore_window() -> u64 {
    DEFAULT_RESTORE_WINDOW_SECONDS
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

    let auth = AuthConfig::validate(
        &config.auth.issuer,
        &config.auth.client_id,
        &config.auth.scopes,
        config.auth.device_code,
        config.auth.access_token_ttl_seconds,
        config.auth.refresh_token_ttl_seconds,
        config.auth.jwks_cache_seconds,
        config.auth.clock_skew_seconds,
        config.auth.allow_loopback_issuer,
    )?;

    if config.lifecycle.restore_window_seconds < MIN_RESTORE_WINDOW_SECONDS {
        return Err(ConfigError::Invalid(
            "lifecycle.restore_window_seconds must be at least 604800 (seven days).",
        ));
    }
    let lifecycle = LifecycleConfig {
        restore_window_seconds: config.lifecycle.restore_window_seconds,
        legal_hold: config.lifecycle.legal_hold,
        retention_seconds: config.lifecycle.retention_seconds,
        second_approver: config.lifecycle.second_approver,
    };

    let public_origin = match config.public_origin.as_deref() {
        None => None,
        Some(origin) => Some(crate::client::validate_origin(origin).map_err(|_| {
            ConfigError::Invalid(
                "public_origin must be an https origin (loopback http for development) without a path, query or fragment.",
            )
        })?),
    };

    let mut organisations = Vec::with_capacity(config.organisations.len());
    let mut ids = HashSet::new();
    for entry in config.organisations {
        if uuid::Uuid::parse_str(&entry.id).is_err() {
            return Err(ConfigError::Invalid("Each organisation id must be a UUID."));
        }
        if !ids.insert(entry.id.clone()) {
            return Err(ConfigError::Invalid(
                "Organisation ids must be unique in the configuration.",
            ));
        }
        let name = entry.name.trim();
        if name.is_empty() || name.len() > MAX_ORG_NAME || name.chars().any(char::is_control) {
            return Err(ConfigError::Invalid(
                "Each organisation name must be 1-128 characters without control characters.",
            ));
        }
        if entry.bootstrap_admin_issuer.trim().is_empty()
            || entry.bootstrap_admin_issuer.len() > 512
            || entry.bootstrap_admin_issuer.chars().any(char::is_control)
        {
            return Err(ConfigError::Invalid(
                "Each bootstrap_admin_issuer must be a non-empty identity issuer without control characters.",
            ));
        }
        if entry.bootstrap_admin_subject.trim().is_empty()
            || entry.bootstrap_admin_subject.len() > 256
            || entry.bootstrap_admin_subject.chars().any(char::is_control)
        {
            return Err(ConfigError::Invalid(
                "Each bootstrap_admin_subject must be a non-empty subject without control characters.",
            ));
        }
        organisations.push(OrganisationSeed {
            id: entry.id,
            name: name.to_owned(),
            bootstrap_issuer: entry.bootstrap_admin_issuer,
            bootstrap_subject: entry.bootstrap_admin_subject,
        });
    }

    Ok(ValidatedConfig {
        listen,
        data_dir: server.data_dir,
        shutdown_timeout: Duration::from_secs(server.shutdown_timeout_seconds),
        log_level,
        auth,
        lifecycle,
        public_origin,
        organisations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_section(extra: &str) -> String {
        format!(
            "[auth]\nissuer = \"https://id.example.test\"\nclient_id = \"postquay-client\"\n{extra}"
        )
    }

    fn valid(server_extra: &str) -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = \"/tmp/postquay-server\"\n{server_extra}\n{}",
            auth_section("")
        )
    }

    #[test]
    fn applies_documented_defaults() {
        let config = parse(&format!(
            "[server]\ndata_dir = \"/var/lib/postquay\"\n{}",
            auth_section("")
        ))
        .expect("valid");
        assert_eq!(config.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(config.shutdown_timeout, Duration::from_secs(10));
        assert_eq!(config.log_level, tracing::Level::INFO);
        assert!(config.listen.ip().is_loopback());
        assert_eq!(config.auth.issuer, "https://id.example.test");
        assert_eq!(config.auth.client_id, "postquay-client");
        assert_eq!(config.auth.scope_string(), "openid profile email");
        assert!(!config.auth.device_code);
        assert_eq!(config.auth.access_token_ttl, Duration::from_secs(900));
        assert_eq!(
            config.auth.refresh_token_ttl,
            Duration::from_secs(2_592_000)
        );
        assert_eq!(config.auth.jwks_cache, Duration::from_secs(300));
        assert_eq!(config.auth.clock_skew, Duration::from_secs(60));
        assert_eq!(config.public_origin, None);
        assert!(config.organisations.is_empty());
        assert_eq!(config.lifecycle, LifecycleConfig::default());
        assert_eq!(config.lifecycle.restore_window_seconds, 604_800);
        assert!(!config.lifecycle.legal_hold);
        assert_eq!(config.lifecycle.retention_seconds, 0);
        assert!(!config.lifecycle.second_approver);
    }

    #[test]
    fn accepts_a_lifecycle_section_and_refuses_a_short_restore_window() {
        let text = format!(
            "[server]\ndata_dir = \"/tmp/x\"\n{}\n[lifecycle]\nrestore_window_seconds = 1209600\nlegal_hold = true\nretention_seconds = 2592000\nsecond_approver = true\n",
            auth_section("")
        );
        let config = parse(&text).expect("valid");
        assert_eq!(config.lifecycle.restore_window_seconds, 1_209_600);
        assert!(config.lifecycle.legal_hold);
        assert_eq!(config.lifecycle.retention_seconds, 2_592_000);
        assert!(config.lifecycle.second_approver);

        let text = format!(
            "[server]\ndata_dir = \"/tmp/x\"\n{}\n[lifecycle]\nrestore_window_seconds = 604799\n",
            auth_section("")
        );
        let error = parse(&text).expect_err("refused");
        assert_eq!(error.code(), "invalid_config");

        let text = format!(
            "[server]\ndata_dir = \"/tmp/x\"\n{}\n[lifecycle]\nsecret = \"inline\"\n",
            auth_section("")
        );
        let error = parse(&text).expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }

    fn with_organisations(entries: &str) -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = \"/tmp/postquay-server\"\n{}\n{entries}",
            auth_section("")
        )
    }

    #[test]
    fn accepts_operator_pinned_organisations_and_a_public_origin() {
        let org_a = uuid::Uuid::new_v4();
        let org_b = uuid::Uuid::new_v4();
        let text = format!(
            "public_origin = \"https://comms.example.test\"\n{}",
            with_organisations(&format!(
                "[[organisations]]\nid = \"{org_a}\"\nname = \"Engineering\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"subject-a\"\n\
                 [[organisations]]\nid = \"{org_b}\"\nname = \"Operations\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"subject-b\"\n"
            ))
        );
        let config = parse(&text).expect("valid");
        assert_eq!(
            config.public_origin.as_deref(),
            Some("https://comms.example.test")
        );
        assert_eq!(config.organisations.len(), 2);
        assert_eq!(config.organisations[0].id, org_a.to_string());
        assert_eq!(config.organisations[0].name, "Engineering");
        assert_eq!(
            config.organisations[0].bootstrap_subject.as_str(),
            "subject-a"
        );
    }

    #[test]
    fn refuses_invalid_organisation_entries() {
        let id = uuid::Uuid::new_v4();
        for entries in [
            "[[organisations]]\nid = \"not-a-uuid\"\nname = \"A\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"s\"\n".to_owned(),
            format!("[[organisations]]\nid = \"{id}\"\nname = \"  \"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"s\"\n"),
            format!("[[organisations]]\nid = \"{id}\"\nname = \"A\"\nbootstrap_admin_issuer = \"\"\nbootstrap_admin_subject = \"s\"\n"),
            format!("[[organisations]]\nid = \"{id}\"\nname = \"A\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"\"\n"),
            format!("[[organisations]]\nid = \"{id}\"\nname = \"A\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"s\"\nextra = \"x\"\n"),
            format!("[[organisations]]\nid = \"{id}\"\nname = \"A\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"s\"\n[[organisations]]\nid = \"{id}\"\nname = \"B\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"t\"\n"),
        ] {
            let error = parse(&with_organisations(&entries)).expect_err("refused");
            assert_eq!(error.code(), "invalid_config", "{entries}");
        }
    }

    #[test]
    fn refuses_an_insecure_public_origin() {
        for origin in [
            "http://comms.example.test",
            "https://comms.example.test/app",
            "https://comms.example.test?x=1",
        ] {
            let text = format!("public_origin = \"{origin}\"\n{}", with_organisations(""));
            let error = parse(&text).expect_err("refused");
            assert_eq!(error.code(), "invalid_config", "{origin}");
        }
    }

    #[test]
    fn accepts_an_ephemeral_loopback_port() {
        let config = parse(&valid("")).expect("valid");
        assert_eq!(config.listen.port(), 0);
        assert!(config.listen.ip().is_loopback());
    }

    #[test]
    fn refuses_a_relative_data_dir() {
        let error = parse(&format!(
            "[server]\ndata_dir = \"relative/path\"\n{}",
            auth_section("")
        ))
        .expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }

    #[test]
    fn refuses_a_missing_auth_section() {
        let error = parse("[server]\ndata_dir = \"/tmp/x\"\n").expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }

    #[test]
    fn refuses_unknown_keys_including_inline_secrets() {
        for server_extra in ["token = \"secret\"\n", "client_secret = \"secret\"\n"] {
            let error = parse(&valid(server_extra)).expect_err("refused");
            assert_eq!(error.code(), "invalid_config");
        }
        for auth_extra in ["client_secret = \"secret\"\n", "token = \"secret\"\n"] {
            let text = format!(
                "[server]\ndata_dir = \"/tmp/x\"\n{}",
                auth_section(auth_extra)
            );
            let error = parse(&text).expect_err("refused");
            assert_eq!(error.code(), "invalid_config");
        }
        let error = parse(&format!(
            "[server]\ndata_dir = \"/tmp/x\"\n[identity]\nissuer = \"https://x\"\n{}",
            auth_section("")
        ))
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
        let error = parse(&format!(
            "[server]\nlisten = \"localhost:8787\"\ndata_dir = \"/tmp/x\"\n{}",
            auth_section("")
        ))
        .expect_err("refused");
        assert_eq!(error.code(), "invalid_listen_address");
    }

    #[test]
    fn refuses_a_non_loopback_listener_without_opt_in() {
        for listen in ["0.0.0.0:8787", "[::]:8787"] {
            let error = parse(&format!(
                "[server]\nlisten = \"{listen}\"\ndata_dir = \"/tmp/x\"\n{}",
                auth_section("")
            ))
            .expect_err("refused");
            assert_eq!(error.code(), "non_loopback_listener", "{listen}");
        }
    }

    #[test]
    fn accepts_ipv6_loopback() {
        let config = parse(&format!(
            "[server]\nlisten = \"[::1]:0\"\ndata_dir = \"/tmp/x\"\n{}",
            auth_section("")
        ))
        .expect("valid");
        assert!(config.listen.ip().is_loopback());
    }

    #[test]
    fn accepts_a_non_loopback_listener_with_explicit_opt_in() {
        let config = parse(&format!(
            "[server]\nlisten = \"0.0.0.0:8787\"\ndata_dir = \"/tmp/x\"\nallow_non_loopback = true\n{}",
            auth_section("")
        ))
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

    #[test]
    fn refuses_a_loopback_issuer_without_the_development_opt_in() {
        let text = "[server]\ndata_dir = \"/tmp/x\"\n[auth]\nissuer = \"http://127.0.0.1:8080\"\nclient_id = \"postquay-client\"\n";
        let error = parse(text).expect_err("refused");
        assert_eq!(error.code(), "invalid_config");

        let text = "[server]\ndata_dir = \"/tmp/x\"\n[auth]\nissuer = \"http://127.0.0.1:8080\"\nclient_id = \"postquay-client\"\nallow_loopback_issuer = true\n";
        let config = parse(text).expect("valid loopback issuer");
        assert_eq!(config.auth.issuer, "http://127.0.0.1:8080");
    }

    #[test]
    fn the_deploy_server_template_parses_after_placeholder_substitution() {
        let template = include_str!("../../deploy/server.toml.template");
        let rendered = template
            .replace("__POSTQUAY_ISSUER__", "https://id.example.test")
            .replace("__POSTQUAY_CLIENT_ID__", "postquay-client")
            .replace("__POSTQUAY_PUBLIC_ORIGIN__", "https://comms.example.test");
        let config = parse(&rendered).expect("the rendered template parses");
        assert_eq!(config.listen.to_string(), "127.0.0.1:8787");
        assert_eq!(config.data_dir, PathBuf::from("/var/lib/postquay"));
        assert!(config.listen.ip().is_loopback());
        assert_eq!(config.shutdown_timeout, Duration::from_secs(30));
        assert_eq!(config.log_level, tracing::Level::INFO);
        assert_eq!(config.auth.issuer, "https://id.example.test");
        assert_eq!(config.auth.client_id, "postquay-client");
        assert_eq!(
            config.public_origin.as_deref(),
            Some("https://comms.example.test")
        );
        assert!(config.organisations.is_empty());
        assert_eq!(config.lifecycle, LifecycleConfig::default());
    }

    #[test]
    fn the_deploy_server_template_accepts_an_appended_organisation() {
        let template = include_str!("../../deploy/server.toml.template");
        let id = uuid::Uuid::new_v4();
        let rendered = format!(
            "{}\n[[organisations]]\nid = \"{id}\"\nname = \"Engineering\"\nbootstrap_admin_issuer = \"https://id.example.test\"\nbootstrap_admin_subject = \"subject-alex\"\n",
            template
                .replace("__POSTQUAY_ISSUER__", "https://id.example.test")
                .replace("__POSTQUAY_CLIENT_ID__", "postquay-client")
                .replace("__POSTQUAY_PUBLIC_ORIGIN__", "https://comms.example.test")
        );
        let config = parse(&rendered).expect("organisation appended");
        assert_eq!(config.organisations.len(), 1);
        assert_eq!(config.organisations[0].id, id.to_string());
        assert_eq!(config.organisations[0].name, "Engineering");
    }

    #[test]
    fn the_raw_deploy_template_is_refused_until_its_placeholders_are_replaced() {
        let template = include_str!("../../deploy/server.toml.template");
        let error = parse(template).expect_err("placeholders are not a usable configuration");
        assert_eq!(error.code(), "invalid_config");
    }

    #[test]
    fn the_deploy_server_template_refuses_an_unknown_key() {
        let template = include_str!("../../deploy/server.toml.template");
        let rendered = format!(
            "{}\nclient_secret = \"synthetic\"\n",
            template
                .replace("__POSTQUAY_ISSUER__", "https://id.example.test")
                .replace("__POSTQUAY_CLIENT_ID__", "postquay-client")
                .replace("__POSTQUAY_PUBLIC_ORIGIN__", "https://comms.example.test")
        );
        let error = parse(&rendered).expect_err("refused");
        assert_eq!(error.code(), "invalid_config");
    }
}
