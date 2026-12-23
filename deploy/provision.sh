#!/usr/bin/env bash
# Postquay Droplet provisioning for a host the operator has already created and
# separately authorised (F-031).
#
# Run as root on the target host, from the checked-out deploy/ directory. The
# script installs the operator-provided binary and templates, renders the
# configuration and Caddyfile, validates them, runs the read-only
# `serve --check-config`, and only then enables the systemd unit and Caddy.
#
# It never calls the DigitalOcean API, never downloads anything from the
# network, never writes a secret and never applies the firewall automatically.
# The operator applies the rendered firewall after reviewing it and configures
# DNS and the Cloud Firewall in the console.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

usage() {
	cat <<'EOF'
Usage: deploy/provision.sh --domain DOMAIN --acme-email EMAIL --issuer URL
       --client-id ID --org-id UUID --org-name NAME --bootstrap-subject SUBJECT
       --admin-cidr CIDR --binary PATH --yes

Required:
  --domain             Operator-owned DNS name served by Caddy, for example
                       comms.example.invalid (a placeholder, never a real host).
  --acme-email         ACME account email for certificate issuance.
  --issuer             HTTPS OIDC issuer URL.
  --client-id          Public PKCE client id registered with the issuer.
  --org-id             Organisation UUID pinned in the server configuration.
  --org-name           Organisation display name (1-128 characters).
  --bootstrap-subject  Bootstrap administrator subject (1-256 characters).
  --admin-cidr         SSH source CIDR for the firewall, for example
                       203.0.113.0/24 (a documentation placeholder).
  --binary             Path to the operator-provided postquay binary.
  --yes                Required acknowledgement; no interactive prompts.

The script refuses unknown options, missing values and non-root execution. It
is idempotent for the user, directories, binary, unit and rendered files, and
it refuses to overwrite an unrelated systemd unit.
EOF
}

die() {
	printf 'provision: %s\n' "$*" >&2
	exit 1
}

need_arg() {
	if [ "$#" -lt 2 ] || [ -z "$2" ]; then
		die "$1 requires a value"
	fi
}

DOMAIN=""
ACME_EMAIL=""
ISSUER=""
CLIENT_ID=""
ORG_ID=""
ORG_NAME=""
BOOTSTRAP_SUBJECT=""
ADMIN_CIDR=""
BINARY=""
YES=0

while [ "$#" -gt 0 ]; do
	case "$1" in
		--domain)
			need_arg "$1" "${2:-}"
			DOMAIN="$2"
			shift 2
			;;
		--acme-email)
			need_arg "$1" "${2:-}"
			ACME_EMAIL="$2"
			shift 2
			;;
		--issuer)
			need_arg "$1" "${2:-}"
			ISSUER="$2"
			shift 2
			;;
		--client-id)
			need_arg "$1" "${2:-}"
			CLIENT_ID="$2"
			shift 2
			;;
		--org-id)
			need_arg "$1" "${2:-}"
			ORG_ID="$2"
			shift 2
			;;
		--org-name)
			need_arg "$1" "${2:-}"
			ORG_NAME="$2"
			shift 2
			;;
		--bootstrap-subject)
			need_arg "$1" "${2:-}"
			BOOTSTRAP_SUBJECT="$2"
			shift 2
			;;
		--admin-cidr)
			need_arg "$1" "${2:-}"
			ADMIN_CIDR="$2"
			shift 2
			;;
		--binary)
			need_arg "$1" "${2:-}"
			BINARY="$2"
			shift 2
			;;
		--yes)
			YES=1
			shift
			;;
		-h|--help)
			usage
			exit 0
			;;
		*)
			die "unknown option: $1"
			;;
	esac
done

[ "$(id -u)" -eq 0 ] || die "run as root on the target host"
[ "$YES" -eq 1 ] || die "refusing without --yes"
[ -n "$DOMAIN" ] || die "--domain is required"
[ -n "$ACME_EMAIL" ] || die "--acme-email is required"
[ -n "$ISSUER" ] || die "--issuer is required"
[ -n "$CLIENT_ID" ] || die "--client-id is required"
[ -n "$ORG_ID" ] || die "--org-id is required"
[ -n "$ORG_NAME" ] || die "--org-name is required"
[ -n "$BOOTSTRAP_SUBJECT" ] || die "--bootstrap-subject is required"
[ -n "$ADMIN_CIDR" ] || die "--admin-cidr is required"
[ -n "$BINARY" ] || die "--binary is required"

case "$DOMAIN" in
	*[!A-Za-z0-9.-]*|.*|*.) die "--domain must be a DNS name without a scheme, path or port" ;;
esac
case "$DOMAIN" in
	*.*) ;;
	*) die "--domain must contain a dot" ;;
esac
case "$ACME_EMAIL" in
	*[[:space:]]*|*[!A-Za-z0-9.@_+-]*|*@*@*) die "--acme-email is not a usable address" ;;
esac
case "$ACME_EMAIL" in
	*@*.*) ;;
	*) die "--acme-email must contain a domain part" ;;
esac
case "$ISSUER" in
	https://?*) ;;
	*) die "--issuer must be an https URL" ;;
esac
case "$ISSUER" in
	*[[:space:]]*|*[\"\\]*|*[[:cntrl:]]*) die "--issuer contains characters that are not allowed" ;;
esac
case "$CLIENT_ID" in
	*[!A-Za-z0-9._-]*|'') die "--client-id must use letters, digits, dot, underscore or hyphen" ;;
esac
if ! [[ "$ORG_ID" =~ ^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$ ]]; then
	die "--org-id must be a UUID"
fi
case "$ORG_NAME" in
	*[\"\\]*|*[[:cntrl:]]*) die "--org-name contains characters that are not allowed" ;;
esac
[ "${#ORG_NAME}" -ge 1 ] && [ "${#ORG_NAME}" -le 128 ] || die "--org-name must be 1-128 characters"
case "$BOOTSTRAP_SUBJECT" in
	*[\"\\]*|*[[:cntrl:]]*) die "--bootstrap-subject contains characters that are not allowed" ;;
esac
[ "${#BOOTSTRAP_SUBJECT}" -ge 1 ] && [ "${#BOOTSTRAP_SUBJECT}" -le 256 ] || die "--bootstrap-subject must be 1-256 characters"
if ! [[ "$ADMIN_CIDR" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}/([0-9]|[12][0-9]|3[0-2])$ ]]; then
	die "--admin-cidr must be an IPv4 CIDR such as 203.0.113.0/24"
fi
case "$BINARY" in
	/*) ;;
	*) die "--binary must be an absolute path" ;;
esac
[ -f "$BINARY" ] || die "--binary does not exist: $BINARY"
[ -x "$BINARY" ] || die "--binary is not executable: $BINARY"

command -v systemctl >/dev/null 2>&1 || die "systemctl is required"
command -v runuser >/dev/null 2>&1 || die "runuser is required"
command -v caddy >/dev/null 2>&1 || die "caddy is required; install it from the operator's package source first"
command -v useradd >/dev/null 2>&1 || die "useradd is required"
command -v groupadd >/dev/null 2>&1 || die "groupadd is required"

# The unprivileged service user and its owner-only state directory.
if ! grep -q '^postquay:' /etc/group; then
	groupadd --system postquay
fi
if ! id -u postquay >/dev/null 2>&1; then
	useradd --system --gid postquay --home-dir /var/lib/postquay --no-create-home --shell /usr/sbin/nologin postquay
fi
install -d -m 0700 -o postquay -g postquay /var/lib/postquay
install -d -m 0755 -o root -g root /etc/postquay
if id -u caddy >/dev/null 2>&1; then
	install -d -m 0750 -o caddy -g caddy /var/log/caddy
else
	install -d -m 0750 /var/log/caddy
fi
install -d -m 0755 -o root -g root /etc/caddy

# Install the operator-provided binary. Never fetch one.
if [ "$BINARY" != "/usr/local/bin/postquay" ]; then
	install -m 0755 -o root -g root "$BINARY" /usr/local/bin/postquay
fi

# Render the server configuration from the template. Placeholder substitution
# is literal bash replacement, not sed, so no value is reinterpreted.
if [ ! -f "$SCRIPT_DIR/server.toml.template" ]; then
	die "server.toml.template is missing next to provision.sh"
fi
server_content="$(<"$SCRIPT_DIR/server.toml.template")"
server_content="${server_content//__POSTQUAY_ISSUER__/$ISSUER}"
server_content="${server_content//__POSTQUAY_CLIENT_ID__/$CLIENT_ID}"
server_content="${server_content//__POSTQUAY_PUBLIC_ORIGIN__/https://$DOMAIN}"

tmp_config="$(mktemp /etc/postquay/server.toml.XXXXXX)"
cleanup() {
	rm -f "$tmp_config"
}
trap cleanup EXIT
printf '%s\n' "$server_content" >"$tmp_config"
cat >>"$tmp_config" <<EOF

[[organisations]]
id = "$ORG_ID"
name = "$ORG_NAME"
bootstrap_admin_issuer = "$ISSUER"
bootstrap_admin_subject = "$BOOTSTRAP_SUBJECT"
EOF
# The diagnostic runs as the service user, so the rendered file must already
# be readable with its final ownership and mode.
chown root:postquay "$tmp_config"
chmod 0640 "$tmp_config"

# Render the Caddyfile from the template.
if [ ! -f "$SCRIPT_DIR/Caddyfile.template" ]; then
	die "Caddyfile.template is missing next to provision.sh"
fi
caddy_content="$(<"$SCRIPT_DIR/Caddyfile.template")"
caddy_content="${caddy_content//'{$POSTQUAY_DOMAIN}'/$DOMAIN}"
caddy_content="${caddy_content//'{$POSTQUAY_ACME_EMAIL}'/$ACME_EMAIL}"
tmp_caddy="$(mktemp /etc/caddy/Caddyfile.XXXXXX)"
cleanup_caddy() {
	rm -f "$tmp_caddy"
}
trap 'cleanup; cleanup_caddy' EXIT
printf '%s\n' "$caddy_content" >"$tmp_caddy"

# Validate both rendered files before replacing anything. `caddy validate` is
# static and does not obtain a certificate.
caddy validate --config "$tmp_caddy" --adapter caddyfile

# The diagnostic is strictly read-only: no bind, no lock, no migration. Run it
# as the service user so the data-directory permissions are checked as they
# will be at runtime.
if ! runuser -u postquay -- /usr/local/bin/postquay serve --config "$tmp_config" --check-config; then
	die "serve --check-config failed; the service and Caddy were not enabled"
fi

# Install the validated files, keeping the previous versions.
if [ -f /etc/postquay/server.toml ]; then
	cp -p /etc/postquay/server.toml /etc/postquay/server.toml.previous
fi
install -m 0640 -o root -g postquay "$tmp_config" /etc/postquay/server.toml
if [ -f /etc/caddy/Caddyfile ]; then
	cp -p /etc/caddy/Caddyfile /etc/caddy/Caddyfile.previous
fi
install -m 0644 -o root -g root "$tmp_caddy" /etc/caddy/Caddyfile

# Render the firewall policy but do not apply it: the operator reviews it and
# applies it together with the DigitalOcean Cloud Firewall.
if [ ! -f "$SCRIPT_DIR/firewall.nft" ]; then
	die "firewall.nft is missing next to provision.sh"
fi
firewall_content="$(<"$SCRIPT_DIR/firewall.nft")"
firewall_content="${firewall_content//__POSTQUAY_ADMIN_CIDR__/$ADMIN_CIDR}"
printf '%s\n' "$firewall_content" >/etc/postquay/firewall.nft
chmod 0644 /etc/postquay/firewall.nft

# Install the unit without overwriting an unrelated one.
unit_path=/etc/systemd/system/postquay.service
if [ -f "$unit_path" ] && ! grep -q '^Description=Postquay self-hosted server$' "$unit_path"; then
	die "refusing to overwrite an unrelated unit at $unit_path"
fi
if [ ! -f "$SCRIPT_DIR/postquay.service" ]; then
	die "postquay.service is missing next to provision.sh"
fi
install -m 0644 -o root -g root "$SCRIPT_DIR/postquay.service" "$unit_path"
systemctl daemon-reload

# Only after every check passes.
systemctl enable --now postquay.service
systemctl enable --now caddy

cat <<EOF

Provisioning complete. Next operator steps:
  1. Point DNS for $DOMAIN at this host (A/AAAA) and wait for propagation.
  2. Review /etc/postquay/firewall.nft, then apply it with:
       nft -f /etc/postquay/firewall.nft
     Apply the DigitalOcean Cloud Firewall in the console and keep SSH limited
     to $ADMIN_CIDR. Keep console recovery available.
  3. From an authorised workstation run:
       deploy/pilot-check.sh --domain $DOMAIN --host root@<this-host>
  4. Record the live pilot results in the runbook. The automated test suite
     never contacts this host, a real identity provider or a real domain.
EOF
