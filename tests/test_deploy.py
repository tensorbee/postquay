"""Static validation of the F-031 deploy/ package.

These tests never start a service, open a socket, resolve DNS, contact a real
host or provision anything. `systemd-analyze verify`, `caddy validate`,
`shellcheck` and `bash -n` run only when the binaries are installed locally.
"""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEPLOY = ROOT / "deploy"

REQUIRED_FILES = [
    "Caddyfile.template",
    "docker-compose.yml",
    "postquay.service",
    "server.container.toml",
    "server.toml.template",
    "provision.sh",
    "pilot-check.sh",
    "firewall.nft",
    "rollback.md",
    "README.md",
]

UNIT_DIRECTIVES = [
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
    "Restart=on-failure",
    "RestartSec=5s",
    "TimeoutStopSec=45",
    "KillSignal=SIGTERM",
    "ExecStart=/usr/local/bin/postquay serve --config /etc/postquay/server.toml",
    "LimitNOFILE=65536",
]

CADDY_DIRECTIVES = [
    "{$POSTQUAY_DOMAIN}",
    "{$POSTQUAY_ACME_EMAIL}",
    "reverse_proxy 127.0.0.1:8787",
    "flush_interval -1",
    "dial_timeout 5s",
    "read_timeout 0",
    "write_timeout 0",
    'Cache-Control "no-store"',
    "Strict-Transport-Security",
    "X-Content-Type-Options",
    "request>uri delete",
]


class DeployPackageTests(unittest.TestCase):
    def test_compose_starts_rootless_with_a_loopback_port_and_one_data_volume(self):
        compose = (DEPLOY / "docker-compose.yml").read_text(encoding="utf-8")
        dockerfile = (ROOT / "packaging/Dockerfile").read_text(encoding="utf-8")
        config = (DEPLOY / "server.container.toml").read_text(encoding="utf-8")
        self.assertIn('"127.0.0.1:8787:8787"', compose)
        self.assertEqual(compose.count("postquay-data:/var/lib/postquay"), 1)
        self.assertIn("read_only: true", compose)
        self.assertIn("USER 10001:10001", dockerfile)
        self.assertIn("cargo build --locked --release", dockerfile)
        self.assertIn("http://127.0.0.1:8787/readyz", dockerfile)
        self.assertIn('data_dir = "/var/lib/postquay"', config)
        self.assertIn("allow_non_loopback = true", config)

    def test_required_files_exist(self):
        for name in REQUIRED_FILES:
            self.assertTrue((DEPLOY / name).is_file(), name)

    @unittest.skipIf(os.name != "posix", "deploy scripts target Linux")
    def test_shell_syntax(self):
        bash = shutil.which("bash")
        if not bash:
            self.skipTest("bash is not installed")
        for name in ("provision.sh", "pilot-check.sh"):
            result = subprocess.run(
                [bash, "-n", str(DEPLOY / name)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, f"{name}: {result.stderr}")

    @unittest.skipIf(os.name != "posix", "deploy scripts target Linux")
    def test_shellcheck_when_available(self):
        shellcheck = shutil.which("shellcheck")
        if not shellcheck:
            self.skipTest("shellcheck is not installed")
        for name in ("provision.sh", "pilot-check.sh"):
            result = subprocess.run(
                [shellcheck, "-S", "warning", "-s", "bash", str(DEPLOY / name)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, f"{name}: {result.stdout}{result.stderr}")

    def test_gitattributes_pins_shell_scripts_to_lf(self):
        attrs = (ROOT / ".gitattributes").read_text(encoding="utf-8")
        self.assertIn("*.sh text eol=lf", attrs)

    def test_systemd_unit(self):
        unit = (DEPLOY / "postquay.service").read_text(encoding="utf-8")
        for directive in UNIT_DIRECTIVES:
            self.assertIn(directive, unit)
        self.assertNotIn("User=root", unit)

        systemd_analyze = shutil.which("systemd-analyze")
        if not systemd_analyze:
            self.skipTest("systemd-analyze is not installed")
        with tempfile.TemporaryDirectory() as tmp:
            # Point ExecStart at an existing binary so verify checks the unit
            # structure without requiring the installed server binary.
            rendered = unit.replace(
                "ExecStart=/usr/local/bin/postquay serve --config /etc/postquay/server.toml",
                "ExecStart=/bin/true",
            )
            path = Path(tmp) / "postquay.service"
            path.write_text(rendered, encoding="utf-8")
            result = subprocess.run(
                [systemd_analyze, "verify", str(path)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_every_documented_restore_can_run(self):
        """Restore refuses to start without a choice about deletions, and it
        writes beside data_dir, where the service account may not."""
        documents = ["deploy/README.md", "deploy/rollback.md", "docs/digitalocean.md"]
        documents.append("docs/guide/operator-reference.html")
        for name in documents:
            with self.subTest(document=name):
                text = (ROOT / name).read_text(encoding="utf-8")
                commands = [
                    line for line in text.replace("`", "\n").splitlines()
                    if "backup restore --config" in line
                ]
                self.assertTrue(commands)
                for command in commands:
                    self.assertRegex(command, "--deletions |--no-independent-deletions")
                    self.assertNotIn("runuser", command)
                self.assertIn("chown -R postquay:postquay", text)
        provision = (ROOT / "deploy/provision.sh").read_text(encoding="utf-8")
        self.assertIn("-o postquay -g postquay /var/lib/postquay-backups", provision)

    def test_caddyfile(self):
        caddyfile = (DEPLOY / "Caddyfile.template").read_text(encoding="utf-8")
        for directive in CADDY_DIRECTIVES:
            self.assertIn(directive, caddyfile)
        self.assertNotIn("{http.request.body}", caddyfile)
        self.assertNotIn("{http.request.uri}", caddyfile)

        caddy = shutil.which("caddy")
        if not caddy:
            self.skipTest("caddy is not installed")
        with tempfile.TemporaryDirectory() as tmp:
            rendered = caddyfile.replace(
                "{$POSTQUAY_DOMAIN}", "comms.example.test"
            ).replace("{$POSTQUAY_ACME_EMAIL}", "ops@example.test")
            path = Path(tmp) / "Caddyfile"
            path.write_text(rendered, encoding="utf-8")
            result = subprocess.run(
                [caddy, "validate", "--config", str(path), "--adapter", "caddyfile"],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_scripts_never_provision_or_call_the_cloud_api(self):
        provision = (DEPLOY / "provision.sh").read_text(encoding="utf-8")
        pilot = (DEPLOY / "pilot-check.sh").read_text(encoding="utf-8")
        for text in (provision, pilot):
            self.assertIn("set -euo pipefail", text)
            for forbidden in (
                "api.digitalocean.com",
                "curl | sh",
                "curl|sh",
                "wget | sh",
                "client_secret",
                "PRIVATE KEY",
            ):
                self.assertNotIn(forbidden, text)

        self.assertIn("--yes", provision)
        self.assertIn("[ \"$YES\" -eq 1 ]", provision)
        for flag in (
            "--domain",
            "--acme-email",
            "--admin-cidr",
            "--binary",
        ):
            self.assertIn(flag, provision)
        self.assertIn("--check-config", provision)
        # The new program is checked before it replaces the old one and starts.
        order = [
            provision.index('runuser -u postquay -- "$candidate" serve --config'),
            provision.index('mv -f "$candidate" "$installed"'),
            provision.index("systemctl enable postquay.service"),
            provision.index("\nwait_for_postquay\n"),
            provision.index("systemctl enable --now caddy"),
        ]
        self.assertEqual(order, sorted(order))
        self.assertNotIn("systemctl enable --now postquay.service", pilot)
        self.assertNotIn("useradd", pilot)

        self.assertIn("--domain", pilot)
        self.assertIn("--host", pilot)
        self.assertIn("--restore-host", pilot)
        self.assertIn("openssl s_client", pilot)
        self.assertIn("127.0.0.1:8787", pilot)

    def test_firewall_is_static_and_default_drop(self):
        firewall = (DEPLOY / "firewall.nft").read_text(encoding="utf-8")
        self.assertIn("table inet postquay", firewall)
        self.assertIn("policy drop", firewall)
        self.assertIn("ip saddr @admin_v4 tcp dport 22 accept", firewall)
        self.assertIn("__POSTQUAY_ADMIN_CIDR__", firewall)
        self.assertNotIn("flush ruleset", firewall)
        for line in firewall.splitlines():
            stripped = line.strip()
            if stripped.startswith("#"):
                continue
            if "dport 8787" in stripped:
                self.assertIn("saddr", stripped, stripped)

    def test_provision_readiness_is_owned_by_the_expected_unit(self):
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("bash is unavailable")
        source = (DEPLOY / "provision.sh").read_text(encoding="utf-8")
        start = source.index("wait_for_postquay()")
        end = source.index("\n\nsystemctl enable postquay.service", start)
        shim = r"""
systemctl() { printf '%s\n' 42; }
ss() {
    printf 'LISTEN 0 128 127.0.0.1:8787 0.0.0.0:* users:(("postquay",pid=%s,fd=5))\n' "$owner"
}
curl() { return 0; }
sleep() { SECONDS=$((SECONDS + 45)); }
die() { printf '%s\n' "$*" >&2; exit 1; }
owner=$1
"""
        for owner, expected in (("42", 0), ("87", 1)):
            result = subprocess.run(
                [bash, "-s", "--", owner],
                input=shim + source[start:end] + "\nwait_for_postquay\n",
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, expected, result.stderr)
            if expected:
                self.assertIn("journalctl -u postquay.service", result.stderr)


if __name__ == "__main__":
    unittest.main()
