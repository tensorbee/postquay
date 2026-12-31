#!/usr/bin/env bash
# Postquay pilot checks for an already-provisioned Droplet (F-031, S5-O1).
#
# The operator runs this from a workstation against a host they have separately
# authorised. It is read-only apart from a deliberate service restart and a
# Caddy restart: it provisions nothing, creates no account, reads no
# credential and never calls the DigitalOcean API. It prints a pass/fail record
# for the operator to copy into the runbook.
#
# Automated checks: TLS chain and expiry, GET /livez, internal GET /readyz,
# listener reachability (443 public, 8787 loopback-only), a forced unit
# restart, a Caddy restart, the WebSocket upgrade route, and, when
# --restore-host is given, a restored replacement host.
#
# Manual checks (printed as MANUAL): a signed-in client WebSocket reconnect and
# catch-up after a dropped link, and the full-disk guard on a disposable host.
set -euo pipefail

usage() {
	cat <<'EOF'
Usage: deploy/pilot-check.sh --domain DOMAIN --host SSH_TARGET
       [--restore-host SSH_TARGET] [--expected-schema N]

Required:
  --domain           Operator-owned DNS name served by Caddy (placeholder).
  --host             SSH target of the Droplet, for example root@203.0.113.10.

Optional:
  --restore-host     SSH target of a replacement host already restored by the
                     backup drill (F-032); verifies it is live and ready.
  --expected-schema  Expected server schema version (default 36).

The script needs curl, openssl and ssh on the workstation and BatchMode SSH
access to the host. It never reads or prints a token, invitation code or key.
EOF
}

die() {
	printf 'pilot-check: %s\n' "$*" >&2
	exit 2
}

need_arg() {
	if [ "$#" -lt 2 ] || [ -z "$2" ]; then
		die "$1 requires a value"
	fi
}

DOMAIN=""
HOST=""
RESTORE_HOST=""
EXPECTED_SCHEMA="36"

while [ "$#" -gt 0 ]; do
	case "$1" in
		--domain)
			need_arg "$1" "${2:-}"
			DOMAIN="$2"
			shift 2
			;;
		--host)
			need_arg "$1" "${2:-}"
			HOST="$2"
			shift 2
			;;
		--restore-host)
			need_arg "$1" "${2:-}"
			RESTORE_HOST="$2"
			shift 2
			;;
		--expected-schema)
			need_arg "$1" "${2:-}"
			EXPECTED_SCHEMA="$2"
			shift 2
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

[ -n "$DOMAIN" ] || die "--domain is required"
[ -n "$HOST" ] || die "--host is required"
case "$EXPECTED_SCHEMA" in
	''|*[!0-9]*) die "--expected-schema must be a number" ;;
esac

for tool in curl openssl ssh; do
	command -v "$tool" >/dev/null 2>&1 || die "$tool is required on the workstation"
done

PASS=0
FAIL=0
MANUAL=0

record() {
	case "$1" in
		PASS)
			PASS=$((PASS + 1))
			printf 'PASS   %s: %s\n' "$2" "$3"
			;;
		FAIL)
			FAIL=$((FAIL + 1))
			printf 'FAIL   %s: %s\n' "$2" "$3"
			;;
		MANUAL)
			MANUAL=$((MANUAL + 1))
			printf 'MANUAL %s: %s\n' "$2" "$3"
			;;
	esac
}

ssh_host() {
	ssh -o BatchMode=yes -o ConnectTimeout=10 "$HOST" "$1"
}

wait_for_livez() {
	attempt=0
	while [ "$attempt" -lt 30 ]; do
		if curl --fail --silent --show-error --max-time 10 "https://${DOMAIN}/livez" >/dev/null 2>&1; then
			return 0
		fi
		attempt=$((attempt + 1))
		sleep 2
	done
	return 1
}

# 1. TLS chain and expiry. `-verify_return_error` makes a broken chain fail.
tls_output="$(openssl s_client -connect "${DOMAIN}:443" -servername "$DOMAIN" -verify_return_error </dev/null 2>&1 || true)"
if grep -q 'Verify return code: 0 (ok)' <<<"$tls_output"; then
	subject="$(printf '%s' "$tls_output" | openssl x509 -noout -subject 2>/dev/null || true)"
	record PASS tls_chain "verified chain: ${subject}"
else
	record FAIL tls_chain "certificate chain did not verify"
fi
if printf '%s' "$tls_output" | openssl x509 -noout -checkend 604800 >/dev/null 2>&1; then
	record PASS tls_expiry "certificate is valid for at least 7 days"
else
	record FAIL tls_expiry "certificate is missing or expires within 7 days"
fi

# 2. Public liveness through Caddy.
if livez="$(curl --fail --silent --show-error --max-time 15 "https://${DOMAIN}/livez")"; then
	record PASS livez "$livez"
else
	record FAIL livez "GET /livez failed"
fi

# 3. Internal readiness on loopback only.
if readyz="$(ssh_host 'curl --fail --silent --show-error --max-time 15 http://127.0.0.1:8787/readyz')"; then
	record PASS readyz_internal "$readyz"
else
	record FAIL readyz_internal "GET /readyz on loopback failed"
fi

# 4. Listener reachability: 8787 must be loopback-only.
if listeners="$(ssh_host 'ss -ltn')"; then
	if grep -Eq '127\.0\.0\.1:8787|\[::1\]:8787' <<<"$listeners"; then
		record PASS listener_loopback "8787 is bound on loopback"
	else
		record FAIL listener_loopback "8787 is not bound on loopback"
	fi
	if grep -Eq '0\.0\.0\.0:8787|\*:8787|\[::\]:8787' <<<"$listeners"; then
		record FAIL listener_private "8787 is exposed beyond loopback"
	else
		record PASS listener_private "8787 is not exposed on a wildcard address"
	fi
else
	record FAIL listener_loopback "ss -ltn failed over SSH"
	record FAIL listener_private "ss -ltn failed over SSH"
fi

# 5. Forced unit restart and recovery.
if ssh_host 'systemctl restart postquay.service && systemctl is-active --quiet postquay.service'; then
	if wait_for_livez; then
		record PASS restart "postquay.service restarted and /livez recovered"
	else
		record FAIL restart "postquay.service restarted but /livez did not recover"
	fi
else
	record FAIL restart "postquay.service restart failed"
fi

# 6. Caddy restart (proxy restart) and recovery.
if ssh_host 'systemctl restart caddy && systemctl is-active --quiet caddy'; then
	if wait_for_livez; then
		record PASS proxy_restart "caddy restarted and /livez recovered"
	else
		record FAIL proxy_restart "caddy restarted but /livez did not recover"
	fi
else
	record FAIL proxy_restart "caddy restart failed"
fi

# 7. WebSocket upgrade route reachability. Without a token the server answers
# 401, which proves Caddy forwards the upgrade request to the server.
ws_status="$(curl --silent --output /dev/null --write-out '%{http_code}' --max-time 15 \
	--http1.1 \
	-H 'Connection: Upgrade' \
	-H 'Upgrade: websocket' \
	-H 'Sec-WebSocket-Version: 13' \
	-H 'Sec-WebSocket-Key: cG9zdHF1YXktcGlsb3QtY2hlY2s=' \
	"https://${DOMAIN}/v1/events" || true)"
if [ "$ws_status" = "401" ]; then
	record PASS websocket_upgrade "upgrade reached the server and was refused 401 without a token"
else
	record FAIL websocket_upgrade "upgrade returned ${ws_status}, expected 401"
fi
record MANUAL websocket_reconnect "start a signed-in client, drop the link (or restart the proxy), and confirm the socket reconnects and catch-up reaches lag 0"

# 8. Schema version from the readiness log of the server that runs now. An
# earlier one may have logged another version.
if journal="$(ssh_host 'journalctl "_SYSTEMD_INVOCATION_ID=$(systemctl show --property=InvocationID --value postquay.service)" --no-pager 2>/dev/null')"; then
	if grep -Eq "schema_version=${EXPECTED_SCHEMA}([^0-9]|\$)" <<<"$journal"; then
		record PASS schema_version "server reports schema_version=${EXPECTED_SCHEMA}"
	else
		record FAIL schema_version "server did not report schema_version=${EXPECTED_SCHEMA}"
	fi
else
	record FAIL schema_version "journalctl failed over SSH"
fi

# 9. Restore onto a replacement host (F-032 drill), when one is provided.
if [ -n "$RESTORE_HOST" ]; then
	if restore_livez="$(ssh -o BatchMode=yes -o ConnectTimeout=10 "$RESTORE_HOST" 'curl --fail --silent --show-error --max-time 15 http://127.0.0.1:8787/livez')"; then
		record PASS restore_live "restored host /livez: ${restore_livez}"
	else
		record FAIL restore_live "restored host /livez failed"
	fi
	if restore_ready="$(ssh -o BatchMode=yes -o ConnectTimeout=10 "$RESTORE_HOST" 'curl --fail --silent --show-error --max-time 15 http://127.0.0.1:8787/readyz')"; then
		record PASS restore_ready "restored host /readyz: ${restore_ready}"
	else
		record FAIL restore_ready "restored host /readyz failed"
	fi
	if restore_mode="$(ssh -o BatchMode=yes -o ConnectTimeout=10 "$RESTORE_HOST" 'stat -c %a /var/lib/postquay 2>/dev/null || true')"; then
		if [ "$restore_mode" = "700" ]; then
			record PASS restore_mode "restored data directory is 0700"
		else
			record FAIL restore_mode "restored data directory mode is ${restore_mode:-unknown}, expected 700"
		fi
	fi
else
	record MANUAL restore_host "restore the backup onto a replacement host (F-032 drill), then rerun with --restore-host"
fi

# 10. Full-disk guard is destructive to stage, so it is manual and must run on
# a disposable host, never on the live pilot host with real data.
record MANUAL full_disk_guard "on a disposable host, fill the filesystem to at least 85% and confirm POST /v1/channels/{id}/uploads returns 503 insufficient_storage, then free space"

printf '\nPilot record: %d passed, %d failed, %d manual\n' "$PASS" "$FAIL" "$MANUAL"
if [ "$FAIL" -gt 0 ]; then
	printf 'pilot: FAILED\n'
	exit 1
fi
if [ "$MANUAL" -gt 0 ]; then
	printf 'pilot: automated checks passed; manual steps remain and must be recorded\n'
	exit 0
fi
printf 'pilot: complete\n'
