//! Static and real-binary validation of the F-031 deployment package.
//!
//! These tests never provision a host, start a service, open a network socket
//! to a remote host, resolve a real DNS name or contact an identity provider.
//! They parse the templates, inspect the scripts for unsafe patterns and run
//! the real binary's read-only `serve --check-config` against a temporary
//! configuration and data directory.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CADDY: &str = include_str!("../deploy/Caddyfile.template");
const UNIT: &str = include_str!("../deploy/postquay.service");
const SERVER_TEMPLATE: &str = include_str!("../deploy/server.toml.template");
const PROVISION: &str = include_str!("../deploy/provision.sh");
const PILOT: &str = include_str!("../deploy/pilot-check.sh");
const FIREWALL: &str = include_str!("../deploy/firewall.nft");
const ROLLBACK: &str = include_str!("../deploy/rollback.md");
const RUNBOOK: &str = include_str!("../deploy/README.md");

fn private_tempdir() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("temp dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod temp dir");
    }
    directory
}

fn render_server_template(data_dir: &Path) -> String {
    SERVER_TEMPLATE
        .replace("__POSTQUAY_PUBLIC_ORIGIN__", "https://comms.example.test")
        .replace(
            "data_dir = \"/var/lib/postquay\"",
            &format!("data_dir = '{}'", data_dir.display()),
        )
}

fn check_config(config: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["serve", "--config"])
        .arg(config)
        .arg("--check-config")
        .stdin(Stdio::null())
        .output()
        .expect("run serve --check-config")
}

fn report(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid check-config report {stdout:?}: {error}"))
}

fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|item| item["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("missing check {name}: {report}"))
}

#[test]
fn the_caddyfile_template_keeps_streaming_and_redacts_access_logs() {
    for directive in [
        "{$POSTQUAY_DOMAIN}",
        "{$POSTQUAY_ACME_EMAIL}",
        "reverse_proxy 127.0.0.1:8787",
        "flush_interval -1",
        "dial_timeout 5s",
        "read_timeout 0",
        "write_timeout 0",
        "Cache-Control \"no-store\"",
        "Strict-Transport-Security",
        "X-Content-Type-Options",
        "format filter",
        "wrap json",
        "request>uri delete",
        "request>headers delete",
        "log default",
        "output file /var/log/caddy/postquay-access.log",
    ] {
        assert!(
            CADDY.contains(directive),
            "missing Caddy directive {directive}"
        );
    }
    assert!(
        !CADDY.lines().any(|line| {
            let line = line.trim_start();
            !line.starts_with('#') && line.starts_with("request_body")
        }),
        "an active request_body cap could reject a 1 MiB chunk; keep it commented"
    );
    assert!(
        !CADDY.contains("{http.request.body}"),
        "the access log must not contain bodies"
    );
}

#[test]
fn the_systemd_unit_is_hardened_and_runs_unprivileged() {
    for directive in [
        "User=postquay",
        "Group=postquay",
        "UMask=0077",
        "StateDirectory=postquay",
        "StateDirectoryMode=0700",
        "ReadWritePaths=/var/lib/postquay",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "NoNewPrivileges=yes",
        "RestrictSUIDSGID=yes",
        "LockPersonality=yes",
        "Restart=on-failure",
        "RestartSec=5s",
        "TimeoutStopSec=45",
        "KillSignal=SIGTERM",
        "ExecStart=/usr/local/bin/postquay serve --config /etc/postquay/server.toml",
        "LimitNOFILE=65536",
        "StandardOutput=journal",
        "StandardError=journal",
    ] {
        assert!(
            UNIT.contains(directive),
            "missing unit directive {directive}"
        );
    }
    assert!(!UNIT.contains("User=root"), "the unit must not run as root");
    assert!(
        !UNIT.contains("ExecStartPre=/usr/bin/curl"),
        "the unit must not fetch anything at start"
    );
}

#[test]
fn the_server_template_carries_placeholders_and_the_exact_keys() {
    for directive in [
        "listen = \"127.0.0.1:8787\"",
        "data_dir = \"/var/lib/postquay\"",
        "allow_non_loopback = false",
        "shutdown_timeout_seconds = 30",
        "log_level = \"info\"",
        "public_origin = \"__POSTQUAY_PUBLIC_ORIGIN__\"",
        "postquay server setup",
    ] {
        assert!(
            SERVER_TEMPLATE.contains(directive),
            "missing server template entry {directive}"
        );
    }
    for forbidden in [
        "client_secret",
        "password",
        "private_key",
        "refresh_token =",
    ] {
        assert!(
            !SERVER_TEMPLATE.contains(forbidden),
            "the template must not carry {forbidden}"
        );
    }
}

#[test]
fn the_firewall_defaults_to_drop_and_limits_ssh() {
    for directive in [
        "table inet postquay",
        "policy drop",
        "ct state established,related accept",
        "iif lo accept",
        "ip saddr @admin_v4 tcp dport 22 accept",
        "tcp dport 443 accept",
        "ip saddr 127.0.0.1 tcp dport 8787 accept",
        "__POSTQUAY_ADMIN_CIDR__",
    ] {
        assert!(
            FIREWALL.contains(directive),
            "missing firewall rule {directive}"
        );
    }
    assert!(
        !FIREWALL.contains("flush ruleset"),
        "the policy must not wipe unrelated nftables tables"
    );
    for line in FIREWALL
        .lines()
        .filter(|line| !line.trim_start().starts_with('#') && line.contains("dport 8787"))
    {
        assert!(
            line.contains("saddr"),
            "8787 must be accepted only from a specific source: {line}"
        );
    }
}

#[test]
fn the_provision_script_is_explicit_and_never_provisions_from_the_network() {
    assert!(PROVISION.starts_with("#!/usr/bin/env bash"));
    assert!(PROVISION.contains("set -euo pipefail"));
    assert!(PROVISION.contains("id -u"));
    assert!(PROVISION.contains("--yes"));
    assert!(PROVISION.contains("[ \"$YES\" -eq 1 ]"));
    for flag in ["--domain", "--acme-email", "--admin-cidr", "--binary"] {
        assert!(PROVISION.contains(flag), "missing provision flag {flag}");
    }
    assert!(PROVISION.contains("install -d -m 0700 -o postquay -g postquay /var/lib/postquay"));
    assert!(PROVISION.contains("--check-config"));
    assert!(
        PROVISION.contains("systemctl enable postquay.service"),
        "the script must enable the unit"
    );
    let check_at = PROVISION
        .find("runuser -u postquay -- \"$candidate\" serve --config")
        .expect("the script must run the diagnostic as the service user");
    let enable_at = PROVISION
        .find("systemctl enable postquay.service")
        .expect("the script must enable the unit");
    assert!(
        check_at < enable_at,
        "--check-config must run before the unit is enabled"
    );
    let ready_at = PROVISION
        .find("\nwait_for_postquay\n")
        .expect("wait for ready");
    let public_at = PROVISION
        .find("systemctl enable --now caddy")
        .expect("start the public proxy");
    assert!(
        ready_at < public_at,
        "verify the ready backend before starting the proxy"
    );
    let replaced_at = PROVISION
        .find("mv -f \"$candidate\" \"$installed\"")
        .expect("the script must replace the program");
    let unit_at = PROVISION
        .find("refusing to overwrite an unrelated unit")
        .expect("the script must keep an unrelated unit");
    assert!(
        check_at < replaced_at && unit_at < replaced_at,
        "a refused candidate must leave the program in use alone"
    );
    let readiness = "curl --noproxy '*' --fail --silent --max-time 2 http://127.0.0.1:8787/readyz";
    assert!(PROVISION.contains(readiness), "check readiness on loopback");
    let non_readiness = PROVISION.replace(readiness, "").replace(
        "command -v curl >/dev/null 2>&1 || die \"curl is required\"",
        "",
    );
    for forbidden in [
        "api.digitalocean.com",
        "curl ",
        "wget ",
        "curl | sh",
        "curl|sh",
        "client_secret",
        "PRIVATE KEY",
    ] {
        assert!(
            !non_readiness.contains(forbidden),
            "the provisioning script must not contain {forbidden}"
        );
    }
}

#[test]
fn the_pilot_check_script_is_read_only_and_never_provisions() {
    assert!(PILOT.starts_with("#!/usr/bin/env bash"));
    assert!(PILOT.contains("set -euo pipefail"));
    for argument in ["--domain", "--host", "--restore-host", "--expected-schema"] {
        assert!(
            PILOT.contains(argument),
            "missing pilot argument {argument}"
        );
    }
    for step in [
        "openssl s_client",
        "/livez",
        "/readyz",
        "127.0.0.1:8787",
        "systemctl restart postquay.service",
        "systemctl restart caddy",
        "/v1/events",
        "restore",
        "full_disk_guard",
        "insufficient_storage",
    ] {
        assert!(PILOT.contains(step), "missing pilot step {step}");
    }
    assert!(
        PILOT.contains("_SYSTEMD_INVOCATION_ID"),
        "an earlier server must not answer for the one that runs"
    );
    let migrate_rs = include_str!("../src/server/migrate.rs");
    let schema_line = migrate_rs
        .lines()
        .find(|line| {
            line.trim_start()
                .starts_with("pub const SCHEMA_VERSION: i64 = ")
        })
        .expect("SCHEMA_VERSION constant in src/server/migrate.rs");
    let expected = schema_line
        .trim_start()
        .strip_prefix("pub const SCHEMA_VERSION: i64 = ")
        .and_then(|rest| rest.strip_suffix(';'))
        .expect("parse SCHEMA_VERSION");
    assert!(
        PILOT.contains(&format!("EXPECTED_SCHEMA=\"{expected}\"")),
        "deploy/pilot-check.sh EXPECTED_SCHEMA default must match migrate::SCHEMA_VERSION ({expected})"
    );
    assert!(
        PILOT.contains(&format!("(default {expected})")),
        "deploy/pilot-check.sh help text must match migrate::SCHEMA_VERSION ({expected})"
    );
    let journal_rs = include_str!("../src/journal.rs");
    let local_expected = journal_rs
        .lines()
        .find(|line| {
            line.trim_start()
                .starts_with("pub const SCHEMA_VERSION: i64 = ")
        })
        .expect("SCHEMA_VERSION constant in src/journal.rs")
        .trim_start()
        .strip_prefix("pub const SCHEMA_VERSION: i64 = ")
        .and_then(|rest| rest.strip_suffix(';'))
        .expect("parse local SCHEMA_VERSION");
    let release_candidate = include_str!("../docs/release/RELEASE_CANDIDATE.md");
    let release_decision = include_str!("../docs/release/RELEASE_DECISION.md");
    let operator_ref = include_str!("../docs/guide/operator-reference.html");
    let installation = include_str!("../docs/installation.md");
    let since_phrase = format!(
        "the server schema is now {expected} and the local journal schema {local_expected}"
    );
    assert!(
        release_candidate.contains(&since_phrase),
        "docs/release/RELEASE_CANDIDATE.md must match server schema {expected} / local schema {local_expected}"
    );
    assert!(
        release_decision.contains(&since_phrase),
        "docs/release/RELEASE_DECISION.md must match server schema {expected} / local schema {local_expected}"
    );
    assert!(
        operator_ref.contains(&format!(
            "(server schema {expected} and local journal {local_expected})"
        )),
        "docs/guide/operator-reference.html must match server schema {expected} / local schema {local_expected}"
    );
    assert!(
        installation.contains(&format!(
            "`journal.sqlite` presence and 0600 mode, schema {local_expected},"
        )),
        "docs/installation.md must match local journal schema {local_expected}"
    );
    assert!(
        !PILOT.contains("systemctl enable"),
        "the pilot script must not enable a service"
    );
    assert!(
        !PILOT.contains("useradd") && !PILOT.contains("install -d"),
        "the pilot script must not provision"
    );
    for forbidden in [
        "api.digitalocean.com",
        "curl | sh",
        "client_secret",
        "PRIVATE KEY",
    ] {
        assert!(
            !PILOT.contains(forbidden),
            "the pilot script must not contain {forbidden}"
        );
    }
}

fn normalised(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[test]
fn the_rollback_runbook_keeps_the_data_and_never_downgrades_the_schema() {
    let rollback = normalised(ROLLBACK);
    for step in [
        "systemctl stop postquay.service",
        "systemctl stop caddy",
        "/var/lib/postquay",
        "server.sqlite3",
        "--check-config",
        "/livez",
        "restore the previous binary",
        "never downgrade the schema",
    ] {
        assert!(rollback.contains(step), "missing rollback step {step}");
    }
}

#[test]
fn the_runbook_covers_every_pilot_step_and_records_the_external_gap() {
    for step in [
        "TLS chain",
        "Private listeners",
        "forced systemd restart",
        "WebSocket reconnect",
        "restore onto a replacement host",
        "separately authorised",
        "external gap",
        "pilot-check.sh",
        "70%",
        "85%",
        "insufficient_storage",
        "maintenance/",
        "lease-",
        "0700",
        "0600",
    ] {
        assert!(RUNBOOK.contains(step), "missing runbook step {step}");
    }
    assert!(
        normalised(RUNBOOK).contains("never runs the pilot script"),
        "the runbook must state that automated tests never run the pilot"
    );
}

#[test]
fn the_rendered_template_passes_the_real_check_config() {
    let directory = private_tempdir();
    let config_path = directory.path().join("server.toml");
    std::fs::write(&config_path, render_server_template(directory.path())).expect("write config");

    let output = check_config(&config_path);
    assert_eq!(
        output.status.code(),
        Some(0),
        "check-config failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = report(&output);
    assert_eq!(value["ok"].as_bool(), Some(true), "{value}");
    for name in [
        "config",
        "data_dir",
        "database",
        "lock",
        "files_dir",
        "stage_dir",
        "maintenance_dir",
        "disk_headroom",
    ] {
        assert!(check(&value, name)["ok"].as_bool() == Some(true), "{name}");
    }
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("\"ready\":true"),
        "the diagnostic must not print a readiness line"
    );
    assert!(
        !directory.path().join("server.lock").exists(),
        "the diagnostic must not create the lock"
    );
    assert!(
        !directory.path().join("server.sqlite3").exists(),
        "the diagnostic must not create or migrate the database"
    );
}

#[test]
fn the_rendered_template_refuses_an_unknown_key() {
    let directory = private_tempdir();
    let config_path = directory.path().join("server.toml");
    let mut rendered = render_server_template(directory.path());
    rendered.push_str("client_secret = \"synthetic-secret\"\n");
    std::fs::write(&config_path, rendered).expect("write config");

    let output = check_config(&config_path);
    assert_eq!(output.status.code(), Some(2));
    let value = report(&output);
    assert_eq!(value["ok"].as_bool(), Some(false));
    let config_check = check(&value, "config");
    assert_eq!(config_check["ok"].as_bool(), Some(false));
    assert_eq!(config_check["code"].as_str(), Some("invalid_config"));
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("synthetic-secret"),
        "the diagnostic must not echo configuration values"
    );
}

#[test]
fn the_rendered_template_refuses_a_relative_data_dir() {
    let directory = private_tempdir();
    let config_path = directory.path().join("server.toml");
    let rendered = render_server_template(directory.path()).replace(
        &format!("data_dir = '{}'", directory.path().display()),
        "data_dir = 'relative/path'",
    );
    std::fs::write(&config_path, rendered).expect("write config");

    let output = check_config(&config_path);
    assert_eq!(output.status.code(), Some(2));
    let value = report(&output);
    assert_eq!(
        check(&value, "config")["code"].as_str(),
        Some("invalid_config")
    );
    assert!(!PathBuf::from("relative/path").exists());
}

#[test]
fn the_rendered_template_refuses_a_non_loopback_listener_without_opt_in() {
    let directory = private_tempdir();
    let config_path = directory.path().join("server.toml");
    let rendered = render_server_template(directory.path())
        .replace("listen = \"127.0.0.1:8787\"", "listen = \"0.0.0.0:8787\"");
    std::fs::write(&config_path, rendered).expect("write config");

    let output = check_config(&config_path);
    assert_eq!(output.status.code(), Some(2));
    let value = report(&output);
    assert_eq!(
        check(&value, "config")["code"].as_str(),
        Some("non_loopback_listener")
    );
}

#[test]
fn the_rendered_template_refuses_a_blank_organisation_name() {
    let directory = private_tempdir();
    let config_path = directory.path().join("server.toml");
    let mut rendered = render_server_template(directory.path());
    rendered.push_str(&format!(
        "\n[[organisations]]\nid = \"{}\"\nname = \"  \"\nadmin = \"Alex\"\n",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&config_path, rendered).expect("write config");

    let output = check_config(&config_path);
    assert_eq!(output.status.code(), Some(2));
    let value = report(&output);
    assert_eq!(
        check(&value, "config")["code"].as_str(),
        Some("invalid_config")
    );
}

/// A legal hold must not end because somebody installs a new version.
#[cfg(unix)]
#[test]
fn a_repeated_setup_keeps_the_settings() {
    let from = PROVISION.find("# The address in a server").expect("start");
    let part = &PROVISION[from..];
    let part = &part[..part.find("\n# The unprivileged").expect("end")];
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let part = part.replace("/etc/postquay/server.toml", config.to_str().expect("path"));
    let keeps = |domain: &str, replace: u8| {
        let script = format!(
            "die() {{ echo \"$*\"; exit 1; }}; DOMAIN={domain}; REPLACE_CONFIG={replace}
             {part}
             printf %s \"$keep_config\""
        );
        let output = Command::new("bash").args(["-euc", &script]).output();
        let output = output.expect("bash");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    };
    assert_eq!(keeps("comms.example.test", 0), (true, "0".to_owned()));
    let rendered = render_server_template(directory.path());
    std::fs::write(&config, rendered).expect("config");
    let own = std::fs::read_to_string(&config).expect("config");
    let own = own
        .lines()
        .find_map(|line| line.strip_prefix("public_origin = \"https://"))
        .and_then(|rest| rest.split('"').next())
        .expect("address");
    assert_eq!(keeps(own, 0), (true, "1".to_owned()));
    assert_eq!(keeps(own, 1), (true, "0".to_owned()));
    let (went_on, told) = keeps("other.example.test", 0);
    assert!(!went_on && told.contains("names another address"), "{told}");
    assert!(PROVISION.contains("cat \"$config\" >\"$tmp_config\""));
}

/// A setup that stopped half-way is run again. What it replaced has to survive.
#[cfg(unix)]
#[test]
fn a_repeated_setup_keeps_the_version_before() {
    let from = PROVISION.find("keep_previous() {").expect("function");
    let function = &PROVISION[from..];
    let function = &function[..function.find("\n}\n").expect("end") + 3];
    let directory = private_tempdir();
    let script = format!(
        "{function}
         printf old > installed; printf new > candidate
         keep_previous candidate installed; cp candidate installed
         keep_previous candidate installed
         cat installed.previous"
    );
    let output = Command::new("bash")
        .args(["-ec", &script])
        .current_dir(directory.path())
        .output()
        .expect("bash");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"old");
}
