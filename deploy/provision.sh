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
Usage: deploy/provision.sh --domain DOMAIN --acme-email EMAIL
       --admin-cidr CIDR --binary PATH [--replace-config] --yes

Required:
  --domain             Operator-owned DNS name served by Caddy, for example
                       comms.example.invalid (a placeholder, never a real host).
  --acme-email         ACME account email for certificate issuance.
  --admin-cidr         SSH source CIDR for the firewall, for example
                       203.0.113.0/24 (a documentation placeholder).
  --binary             Path to the operator-provided postquay binary.
  --yes                Required acknowledgement; no interactive prompts.

Optional:
  --replace-config     Write /etc/postquay/server.toml again from the template.
                       Without it, an existing one stays as it is, with a legal
                       hold and any other setting changed there.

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
ADMIN_CIDR=""
BINARY=""
REPLACE_CONFIG=0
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
		--replace-config)
			REPLACE_CONFIG=1
			shift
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
command -v curl >/dev/null 2>&1 || die "curl is required"
command -v ss >/dev/null 2>&1 || die "ss is required; install iproute2 first"
command -v runuser >/dev/null 2>&1 || die "runuser is required"
command -v caddy >/dev/null 2>&1 || die "caddy is required; install it from the operator's package source first"
command -v useradd >/dev/null 2>&1 || die "useradd is required"
command -v groupadd >/dev/null 2>&1 || die "groupadd is required"

# The address in a server configuration, or nothing.
configured_origin() {
	sed -n "s/^[[:space:]]*public_origin[[:space:]]*=[[:space:]]*[\"']\([^\"']*\)[\"'].*/\1/p" "$1"
}

# A configuration in use may hold what must not be lost, such as a legal hold.
config=/etc/postquay/server.toml
keep_config=0
if [ -e "$config" ] && [ "$REPLACE_CONFIG" -eq 0 ]; then
	keep_config=1
	if [ "$(configured_origin "$config")" != "https://$DOMAIN" ]; then
		die "$config names another address than https://$DOMAIN; give that one as --domain, correct public_origin there, or use --replace-config to lose every setting in it"
	fi
fi

# The unprivileged service user and its owner-only state directory.
if ! grep -q '^postquay:' /etc/group; then
	groupadd --system postquay
fi
if ! id -u postquay >/dev/null 2>&1; then
	useradd --system --gid postquay --home-dir /var/lib/postquay --no-create-home --shell /usr/sbin/nologin postquay
fi
install -d -m 0700 -o postquay -g postquay /var/lib/postquay
# The service account cannot create folders in /var/lib itself.
install -d -m 0700 -o postquay -g postquay /var/lib/postquay-backups
install -d -m 0755 -o root -g root /etc/postquay
if id -u caddy >/dev/null 2>&1; then
	install -d -m 0750 -o caddy -g caddy /var/log/caddy
else
	install -d -m 0750 /var/log/caddy
fi
install -d -m 0755 -o root -g root /etc/caddy

# Refuse early: nothing in use may change before every check has passed.
for file in server.toml.template Caddyfile.template firewall.nft postquay.service; do
	[ -f "$SCRIPT_DIR/$file" ] || die "$file is missing next to provision.sh"
done
unit_path=/etc/systemd/system/postquay.service
if [ -f "$unit_path" ] && ! grep -q '^Description=Postquay self-hosted server$' "$unit_path"; then
	die "refusing to overwrite an unrelated unit at $unit_path"
fi

# The operator-provided binary, next to the one in use. Never fetch one.
installed=/usr/local/bin/postquay
candidate="$installed"
if [ "$BINARY" != "$installed" ]; then
	candidate="$installed.new"
	trap 'rm -f "$candidate"' EXIT
	install -m 0755 -o root -g root "$BINARY" "$candidate"
fi

# Render the server configuration from the template. Placeholder substitution
# is literal bash replacement, not sed, so no value is reinterpreted.
server_content="$(<"$SCRIPT_DIR/server.toml.template")"
server_content="${server_content//__POSTQUAY_PUBLIC_ORIGIN__/https://$DOMAIN}"

tmp_config="$(mktemp /etc/postquay/server.toml.XXXXXX)"
cleanup() {
	rm -f "$tmp_config"
	[ "$candidate" = "$installed" ] || rm -f "$candidate"
}
trap cleanup EXIT
if [ "$keep_config" -eq 1 ]; then
	cat "$config" >"$tmp_config"
else
	printf '%s\n' "$server_content" >"$tmp_config"
fi
# The diagnostic runs as the service user, so the rendered file must already
# be readable with its final ownership and mode.
chown root:postquay "$tmp_config"
chmod 0640 "$tmp_config"

# Render the Caddyfile from the template.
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
# It opens the access log, so it runs as the account that writes it later. As
# root it would leave a log that Caddy itself cannot open.
if id -u caddy >/dev/null 2>&1; then
	chmod 0644 "$tmp_caddy"
	if [ -f /var/log/caddy/postquay-access.log ]; then
		chown caddy:caddy /var/log/caddy/postquay-access.log
	fi
	runuser -u caddy -- env HOME=/var/lib/caddy caddy validate --config "$tmp_caddy" --adapter caddyfile
else
	caddy validate --config "$tmp_caddy" --adapter caddyfile
fi

# The diagnostic is strictly read-only: no bind, no lock, no migration. Run it
# as the service user so the data-directory permissions are checked as they
# will be at runtime.
if ! runuser -u postquay -- "$candidate" serve --config "$tmp_config" --check-config; then
	die "serve --check-config failed; the service and Caddy were not enabled"
fi

# Keep the version that a new one replaces. The same one again replaces none:
# the script may have to run twice.
keep_previous() {
	if [ -f "$2" ] && ! cmp -s "$1" "$2"; then
		cp -p "$2" "$2.previous"
	fi
}

# Install the validated files, keeping the previous versions.
if [ "$candidate" != "$installed" ]; then
	keep_previous "$candidate" "$installed"
	mv -f "$candidate" "$installed"
fi
keep_previous "$tmp_config" "$config"
install -m 0640 -o root -g postquay "$tmp_config" "$config"
keep_previous "$tmp_caddy" /etc/caddy/Caddyfile
install -m 0644 -o root -g root "$tmp_caddy" /etc/caddy/Caddyfile

# Render the firewall policy but do not apply it: the operator reviews it and
# applies it together with the DigitalOcean Cloud Firewall.
firewall_content="$(<"$SCRIPT_DIR/firewall.nft")"
firewall_content="${firewall_content//__POSTQUAY_ADMIN_CIDR__/$ADMIN_CIDR}"
printf '%s\n' "$firewall_content" >/etc/postquay/firewall.nft
chmod 0644 /etc/postquay/firewall.nft

install -m 0644 -o root -g root "$SCRIPT_DIR/postquay.service" "$unit_path"
systemctl daemon-reload

# Verify the backend before enabling or reloading the public proxy. A ready
# answer from a different listener on this port does not verify the unit.
wait_for_postquay() {
	local deadline=$((SECONDS + 45))
	local main_pid _state _receive _send address _peer owners
	while [ "$SECONDS" -lt "$deadline" ]; do
		main_pid="$(systemctl show --property=MainPID --value postquay.service)"
		if [[ "$main_pid" =~ ^[1-9][0-9]*$ ]]; then
			while read -r _state _receive _send address _peer owners; do
				if [[ "$address" == "127.0.0.1:8787" && "$owners" == *"pid=$main_pid,"* ]] &&
					curl --noproxy '*' --fail --silent --max-time 2 http://127.0.0.1:8787/readyz >/dev/null &&
					[ "$(systemctl show --property=MainPID --value postquay.service)" = "$main_pid" ]; then
					return 0
				fi
			done < <(ss -H -ltnp 'sport = :8787')
		fi
		sleep 1
	done
	die "Postquay did not become ready. Inspect journalctl -u postquay.service."
}

systemctl enable postquay.service
systemctl restart postquay.service
wait_for_postquay
systemctl enable --now caddy
systemctl reload-or-restart caddy

if [ "$keep_config" -eq 1 ]; then
	printf '\n%s\n' "Kept the settings in $config."
fi
cat <<EOF

Provisioning complete. Next operator steps:
  1. Point DNS for $DOMAIN at this host (A/AAAA) and wait for propagation.
  2. Review /etc/postquay/firewall.nft, then apply it with:
       nft -f /etc/postquay/firewall.nft
     That lasts until the next reboot. Once SSH works from a second session,
     keep it:
       echo 'include "/etc/postquay/firewall.nft"' >> /etc/nftables.conf
       systemctl enable nftables
     Apply the DigitalOcean Cloud Firewall in the console and keep SSH limited
     to $ADMIN_CIDR. Keep console recovery available.
  3. From an authorised workstation run:
       deploy/pilot-check.sh --domain $DOMAIN --host root@<this-host>
  4. Create your organisation and the first administrator. This prints a link
     that connects your computer and sets your password:
       runuser -u postquay -- postquay server setup
  5. Record the live pilot results in the runbook. The automated test suite
     never contacts this host or a real domain.
EOF
