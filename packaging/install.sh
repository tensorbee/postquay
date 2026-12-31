#!/bin/sh
# Postquay one-command installer (F-061).
#
# POSIX sh only: no arrays, no `local`, no `[[ ]]`, no process substitution and
# no `pipefail`. The release manifest signature is verified with
# `ssh-keygen -Y verify` and the archive size and SHA-256 are checked before
# anything from the download is extracted or executed (S11-R3). The production
# pinned keys are an allowed_signers block below; the placeholder is clearly
# marked for the operator key ceremony (S11-O3).

set -eu
umask 077

PROGRAM=postquay
DEFAULT_BASE_URL=https://tensorbee.github.io/postquay
CHANNEL=stable
NAMESPACE=postquay-release
PATH_START='# >>> postquay installer >>>'
PATH_END='# <<< postquay installer <<<'
PATH_MARKER=postquay-installer

BASE_URL=$DEFAULT_BASE_URL
VERSION=
INSTALL_ROOT=
BIN_DIR=
TRUST_KEY=
DO_PATH=ask
YES=0
DRY_RUN=0
UNINSTALL=0
PURGE_DATA=0
UPDATE_LOCKED=0
ALLOW_DOWNGRADE=0
REPLACE_TRUST=0
TMP_DIR=
STAGING_DIR=
PATH_EDITED=0
PATH_EDIT_FILE=
PATH_BLOCK_MODIFIED=0
PREVIOUS_VERSION=
OS_KIND=
ARCH_KIND=
TARGET=
manifest_version=
manifest_target=
archive=
size=
sha=
expires=
release_seq=
key_id=
archive_path=

if [ -n "${HOME:-}" ]; then
  INSTALL_ROOT=$HOME/.local/share/postquay
  BIN_DIR=$HOME/.local/bin
fi

usage() {
  cat <<'EOF'
Usage: sh install.sh [OPTIONS]
       curl -fsSL URL/install.sh | sh -s -- [OPTIONS]

Install the Postquay client from a signed release mirror.

  --base-url URL    https:// or file:// mirror (default https://tensorbee.github.io/postquay)
  --version V       install a pinned release instead of stable
  --dir PATH        install root (default $HOME/.local/share/postquay)
  --prefix PATH     alias for --dir
  --bin-dir PATH    command directory (default $HOME/.local/bin)
  --path            add the command directory to PATH (marked, reversible)
  --no-path         print the export line instead of editing PATH
  --yes             noninteractive install; fail on conflicts
  --noninteractive  alias for --yes
  --dry-run         fetch, verify and preview without installing
  --allow-downgrade install a pinned release with a lower release_seq
  --trust-key PATH  use a test or offline public key instead of pinned keys
  --replace-trust   replace the pinned trust store with --trust-key, discarding
                    existing keys, rotations and revocations
  --uninstall       remove the managed install (keeps data unless --purge-data)
  --purge-data      with --uninstall, erase the state directory (needs --yes)
  --help            show this help

The installer never runs a downloaded candidate binary before the manifest
signature and archive SHA-256 are verified. Windows is not supported (S11-O1).
EOF
}

fail() {
  code=$1
  status=$2
  shift 2
  printf '%s: %s\n' "$code" "$*" >&2
  exit "$status"
}

# With `curl ... | sh` standard input is this script, so questions are asked on
# the controlling terminal instead.
can_ask() {
  [ -t 1 ] || return 1
  [ -t 0 ] && return 0
  (: < /dev/tty) 2>/dev/null
}

ask() {
  printf '%s [y/N] ' "$1" >&2
  answer=
  if [ -t 0 ]; then
    read -r answer || answer=
  else
    read -r answer < /dev/tty || answer=
  fi
  case $answer in
    y|Y|yes|YES) return 0 ;;
    *) return 1 ;;
  esac
}

# A helper process that ends late can interrupt a print on macOS. Try once more,
# and never stop an install over a progress line.
info() {
  printf '%s\n' "$*" 2>/dev/null || printf '%s\n' "$*" 2>/dev/null || :
}

cleanup() {
  if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
  if [ -n "${STAGING_DIR:-}" ] && [ -d "$STAGING_DIR" ]; then
    rm -rf "$STAGING_DIR"
  fi
  if [ -n "${temp_binary:-}" ]; then rm -f "$temp_binary"; fi
}

trap cleanup 0
trap 'exit 1' 1 2 3 15

abspath() {
  case $1 in
    /*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$(pwd)" "$1" ;;
  esac
}

json_field() {
  sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p" "$1" | head -n 1
}

json_number() {
  sed -n "s/.*\"$2\":\([0-9][0-9]*\).*/\1/p" "$1" | head -n 1
}

# Print one key object per line from an existing trust store. The store is the
# compact JSON written by this installer and by the Rust updater: the `keys`
# array is followed by `,"revoked"`, and a key object contains no nested arrays.
trust_objects() {
  sed -n 's/.*"keys":\[\(.*\)\],"revoked":.*/\1/p' "$1" | sed 's/},{/}\
{/g' | sed '/^$/d' || true
}

# The type and the data of a public key, without the comment after them.
key_words() {
  awk 'NR == 1 { print $1 " " $2 }'
}

store_key_public() {
  file=$1
  id=$2
  trust_objects "$file" | awk -v id="$id" '
    index($0, "\"key_id\":\"" id "\"") > 0 {
      if (match($0, /"public_key":"[^"]*"/)) {
        print substr($0, RSTART + 14, RLENGTH - 15)
      }
    }' | key_words
}

store_has_key() {
  file=$1
  id=$2
  trust_objects "$file" | awk -v id="$id" '
    index($0, "\"key_id\":\"" id "\"") > 0 { found = 1 }
    END { exit(found ? 0 : 1) }'
}

store_revoked_ids() {
  sed -n 's/.*"revoked":\[\(.*\)\].*/\1/p' "$1" \
    | tr ',' '\n' | sed -n 's/^"\([^"]*\)"$/\1/p'
}

sha256_file() {
  file=$1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    return 1
  fi
}

parse_epoch() {
  value=$1
  case $value in
    [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9]Z) ;;
    *) return 1 ;;
  esac
  if date -u -d "$value" +%s >/dev/null 2>&1; then
    date -u -d "$value" +%s
    return 0
  fi
  if TZ=UTC date -j -f "%Y-%m-%dT%H:%M:%SZ" "$value" +%s >/dev/null 2>&1; then
    TZ=UTC date -j -f "%Y-%m-%dT%H:%M:%SZ" "$value" +%s
    return 0
  fi
  return 1
}

detect_os_arch() {
  os_env=${OS:-}
  case $os_env in
    *[Ww]indows*|*MINGW*|*MSYS*|*CYGWIN*)
      fail unsupported_target 2 "Windows, MSYS, MINGW and Cygwin are not supported (S11-O1)" ;;
  esac
  uname_s=$(uname -s 2>/dev/null || printf 'unknown')
  case $uname_s in
    MINGW*|MSYS*|CYGWIN*|Windows_NT)
      fail unsupported_target 2 "Windows, MSYS, MINGW and Cygwin are not supported (S11-O1)" ;;
    Linux) OS_KIND=linux ;;
    Darwin) OS_KIND=macos ;;
    *) fail unsupported_target 2 "the operating system is not supported" ;;
  esac
  uname_m=$(uname -m 2>/dev/null || printf 'unknown')
  case $uname_m in
    x86_64|amd64) ARCH_KIND=x86_64 ;;
    arm64|aarch64) ARCH_KIND=aarch64 ;;
    *) fail unsupported_target 2 "the architecture is not supported" ;;
  esac
  if [ "$OS_KIND" = linux ]; then
    TARGET=$ARCH_KIND-unknown-linux-gnu
  else
    TARGET=$ARCH_KIND-apple-darwin
  fi
}

check_runtime() {
  if [ "$OS_KIND" = linux ]; then
    version=
    if command -v ldd >/dev/null 2>&1; then
      version=$(ldd --version 2>&1 | sed -n '1s/.*) \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p')
    fi
    if [ -z "$version" ] && command -v getconf >/dev/null 2>&1; then
      version=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')
    fi
    [ -n "$version" ] || fail unsupported_target 2 "the Linux runtime version could not be determined"
    major=${version%%.*}
    rest=${version#*.}
    minor=${rest%%.*}
    case $major in *[!0-9]*|'') fail unsupported_target 2 "the Linux runtime version could not be parsed" ;; esac
    case $minor in *[!0-9]*|'') fail unsupported_target 2 "the Linux runtime version could not be parsed" ;; esac
    if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 31 ]; }; then
      fail unsupported_target 2 "Linux glibc 2.31 or newer is required"
    fi
  else
    version=$(sw_vers -productVersion 2>/dev/null || true)
    [ -n "$version" ] || fail unsupported_target 2 "the macOS version could not be determined"
    major=${version%%.*}
    case $major in *[!0-9]*|'') fail unsupported_target 2 "the macOS version could not be parsed" ;; esac
    if [ "$major" -lt 12 ]; then
      fail unsupported_target 2 "macOS 12 or newer is required"
    fi
  fi
}

state_dir() {
  if [ -n "${POSTQUAY_HOME:-}" ]; then
    printf '%s\n' "$POSTQUAY_HOME"
    return 0
  fi
  home=${HOME:-}
  [ -n "$home" ] || return 0
  case $OS_KIND in
    macos) printf '%s\n' "$home/Library/Application Support/Postquay" ;;
    linux)
      if [ -n "${XDG_STATE_HOME:-}" ]; then
        printf '%s\n' "$XDG_STATE_HOME/postquay"
      else
        printf '%s\n' "$home/.local/state/postquay"
      fi ;;
    *) printf '%s\n' "$home/.local/state/postquay" ;;
  esac
}

embedded_allowed() {
  cat <<'EOF'
# OPERATOR KEY CEREMONY REQUIRED (S11-O3): replace this placeholder block with
# the production allowed_signers lines produced by the release key ceremony.
# Each line is: KEY_ID ssh-ed25519 AAAA...
postquay-release-placeholder ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlaceholderKeyNotUsable
EOF
}

fetch() {
  url=$1
  dest=$2
  pinned=$3
  case $url in
    file://*)
      src=${url#file://}
      if [ ! -f "$src" ]; then
        if [ "$pinned" -eq 1 ]; then
          fail version_unavailable 3 "the requested version is not available"
        else
          fail download_failed 4 "the release metadata could not be downloaded"
        fi
      fi
      cp "$src" "$dest" || fail download_failed 4 "the release metadata could not be downloaded"
      ;;
    https://*)
      if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$url" -o "$dest" || fail download_failed 4 "the release metadata could not be downloaded"
      elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url" || fail download_failed 4 "the release metadata could not be downloaded"
      else
        fail download_failed 4 "curl or wget is required to download the release"
      fi
      ;;
    *)
      fail invalid_request 2 "the base URL must use https:// or file://"
      ;;
  esac
}

verify_release() {
  manifest=$1
  signature=$2
  key_id=$(json_field "$manifest" key_id)
  case $key_id in
    ''|*[!A-Za-z0-9._:+/=-]*)
      fail release_unverified 8 "the release manifest has an invalid key identifier" ;;
  esac
  [ ${#key_id} -le 64 ] || fail release_unverified 8 "the release manifest has an invalid key identifier"
  allowed=$TMP_DIR/allowed_signers
  if [ -n "$TRUST_KEY" ]; then
    public=$(head -n 1 "$TRUST_KEY")
    case $public in
      ssh-ed25519\ *) ;;
      *) fail invalid_request 2 "the trust key is not an ssh-ed25519 public key" ;;
    esac
    printf '%s %s\n' "$key_id" "$public" > "$allowed"
  else
    embedded_allowed > "$allowed"
  fi
  if ! command -v ssh-keygen >/dev/null 2>&1; then
    fail release_unverified 8 "ssh-keygen -Y is required to verify the release"
  fi
  if ! ssh-keygen -Y verify -f "$allowed" -I "$key_id" -n "$NAMESPACE" -s "$signature" < "$manifest" >/dev/null 2>&1; then
    fail release_unverified 8 "the release signature did not verify"
  fi
}

read_manifest() {
  manifest=$1
  manifest_version=$(json_field "$manifest" version)
  manifest_target=$(json_field "$manifest" target)
  archive=$(json_field "$manifest" archive)
  size=$(json_number "$manifest" size_bytes)
  sha=$(json_field "$manifest" sha256)
  expires=$(json_field "$manifest" expires_at)
  release_seq=$(json_number "$manifest" release_seq)
  [ -n "$manifest_version" ] || fail release_unverified 8 "the release manifest is incomplete"
  [ -n "$manifest_target" ] || fail release_unverified 8 "the release manifest is incomplete"
  [ -n "$archive" ] || fail release_unverified 8 "the release manifest is incomplete"
  [ -n "$size" ] || fail release_unverified 8 "the release manifest is incomplete"
  [ -n "$sha" ] || fail release_unverified 8 "the release manifest is incomplete"
  [ -n "$expires" ] || fail release_unverified 8 "the release manifest is incomplete"
  [ -n "$release_seq" ] || fail release_unverified 8 "the release manifest is incomplete"
  case $manifest_version in *[!A-Za-z0-9.+-]*|'') fail release_unverified 8 "the release version is invalid" ;; esac
  [ ${#manifest_version} -le 64 ] || fail release_unverified 8 "the release version is invalid"
  case $manifest_target in *[!A-Za-z0-9_-]*|'') fail release_unverified 8 "the release target is invalid" ;; esac
  [ ${#manifest_target} -ge 10 ] || fail release_unverified 8 "the release target is invalid"
  case $sha in
    *[!0-9a-f]*|'') fail release_unverified 8 "the archive digest is invalid" ;;
  esac
  [ ${#sha} -eq 64 ] || fail release_unverified 8 "the archive digest is invalid"
  case $archive in
    postquay-"$manifest_version"-"$manifest_target".tar.gz) ;;
    *) fail release_unverified 8 "the archive name is invalid" ;;
  esac
  case $archive in
    */*|*\\*|*..*) fail release_unverified 8 "the archive name is invalid" ;;
  esac
  if [ "$manifest_target" != "$TARGET" ]; then
    fail unsupported_target 2 "the release target does not match this platform"
  fi
  if [ -n "$VERSION" ] && [ "$manifest_version" != "$VERSION" ]; then
    fail version_unavailable 3 "the requested version is not available"
  fi
  if ! expires_epoch=$(parse_epoch "$expires"); then
    fail release_unverified 8 "the release expiry could not be parsed"
  fi
  now=$(date +%s)
  if [ "$expires_epoch" -le "$now" ]; then
    fail release_expired 8 "the release metadata has expired"
  fi
}

verify_archive() {
  archive_path=$1
  actual_size=$(wc -c < "$archive_path" | tr -d ' ')
  if [ "$actual_size" != "$size" ]; then
    fail release_unverified 8 "the archive size did not match the manifest"
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    actual_sha=$(sha256sum "$archive_path" | awk '{print $1}')
  elif command -v shasum >/dev/null 2>&1; then
    actual_sha=$(shasum -a 256 "$archive_path" | awk '{print $1}')
  else
    fail release_unverified 8 "a SHA-256 tool is required to verify the release"
  fi
  actual_sha=$(printf '%s' "$actual_sha" | tr 'A-Z' 'a-z')
  if [ "$actual_sha" != "$sha" ]; then
    fail release_unverified 8 "the archive SHA-256 did not match the manifest"
  fi
}

# Return 0 and set current_release_version when $1 names a single managed
# release directory under $INSTALL_ROOT/releases (no .. or extra slashes).
parse_managed_current_target() {
  current_release_version=
  case $1 in
    "$INSTALL_ROOT"/releases/*)
      current_release_version=${1#"$INSTALL_ROOT"/releases/} ;;
    releases/*)
      current_release_version=${1#releases/} ;;
    *)
      return 1 ;;
  esac
  case $current_release_version in
    ''|.|..|*/*)
      current_release_version=
      return 1 ;;
  esac
  return 0
}

# Return 0 when $1 names a managed bin symlink target under $INSTALL_ROOT
# (no .. or extra path segments).
is_managed_bin_target() {
  case $1 in
    "$INSTALL_ROOT/current/$PROGRAM")
      return 0 ;;
    "$INSTALL_ROOT"/releases/*/"$PROGRAM")
      bin_release=${1#"$INSTALL_ROOT"/releases/}
      bin_release=${bin_release%/"$PROGRAM"}
      case $bin_release in
        ''|.|..|*/*) return 1 ;;
        *) return 0 ;;
      esac ;;
    *)
      return 1 ;;
  esac
}

# Refuse before anything is written, not after half of the work.
check_bin_link() {
  bin_link=$BIN_DIR/$PROGRAM
  if [ -e "$bin_link" ] || [ -L "$bin_link" ]; then
    if [ -L "$bin_link" ]; then
      target=$(readlink "$bin_link" 2>/dev/null || true)
      if ! is_managed_bin_target "$target"; then
        fail install_conflict 6 "an unmanaged file already exists at the bin path"
      fi
    else
      fail install_conflict 6 "an unmanaged file already exists at the bin path"
    fi
  fi
}

# A first install that was cut off: it leaves this mark, or an empty folder.
is_unfinished() {
  if [ -e "$INSTALL_ROOT/install.json" ] || [ -L "$INSTALL_ROOT/install.json" ]; then
    return 1
  fi
  [ -f "$INSTALL_ROOT/.unfinished-install" ] || [ -z "$(ls -A "$INSTALL_ROOT")" ]
}

check_install_state() {
  if [ -e "$INSTALL_ROOT" ] || [ -L "$INSTALL_ROOT" ]; then
    if [ ! -d "$INSTALL_ROOT" ] || [ -L "$INSTALL_ROOT" ]; then
      fail install_conflict 6 "the install directory is not a directory"
    fi
    if is_unfinished; then return 0; fi
    record=$INSTALL_ROOT/install.json
    if [ ! -f "$record" ] || [ -L "$record" ]; then
      fail install_conflict 6 "the install directory is not managed by Postquay; it is never overwritten"
    fi
    for field in format_version install_root version release_version release_seq target channel install_id releases_dir current; do
      if ! grep -q "\"$field\":" "$record" 2>/dev/null; then
        fail install_conflict 6 "the install record is invalid; it is never overwritten"
      fi
    done
    recorded_root=$(json_field "$record" install_root)
    if [ "$recorded_root" != "$INSTALL_ROOT" ]; then
      fail install_conflict 6 "the install record does not match this install directory"
    fi
  fi
}

install_is_complete() {
  record=$INSTALL_ROOT/install.json
  current=$INSTALL_ROOT/current
  [ -L "$current" ] || return 1
  current_target=$(readlink "$current" 2>/dev/null || true)
  case $current_target in
    "releases/$manifest_version"|"$INSTALL_ROOT/releases/$manifest_version") ;;
    *) return 1 ;;
  esac
  bin_link=$BIN_DIR/$PROGRAM
  [ -L "$bin_link" ] || return 1
  bin_target=$(readlink "$bin_link" 2>/dev/null || true)
  case $bin_target in
    "$INSTALL_ROOT/current/$PROGRAM"|"$INSTALL_ROOT/releases/"*"/$PROGRAM") ;;
    *) return 1 ;;
  esac
  entries=$(grep -o '{"path":"[^"]*","sha256":"[^"]*"}' "$record" 2>/dev/null || true)
  [ -n "$entries" ] || return 1
  old_ifs=$IFS
  IFS='
'
  result=0
  for entry in $entries; do
    rel=$(printf '%s\n' "$entry" | sed -n 's/.*"path":"\([^"]*\)".*/\1/p')
    expected=$(printf '%s\n' "$entry" | sed -n 's/.*"sha256":"\([^"]*\)".*/\1/p')
    [ -n "$rel" ] || { result=1; break; }
    [ -n "$expected" ] || { result=1; break; }
    case $rel in
      releases/*|trust/*|updates/*) ;;
      *) result=1; break ;;
    esac
    case $rel in
      *..*) result=1; break ;;
    esac
    file=$INSTALL_ROOT/$rel
    if [ ! -f "$file" ]; then result=1; break; fi
    actual=$(sha256_file "$file") || { result=1; break; }
    if [ "$actual" != "$expected" ]; then result=1; break; fi
  done
  IFS=$old_ifs
  return $result
}

# Validate a supplied or embedded key against an existing trust store before
# anything is extracted. A revoked key, a conflicting public key or an unknown
# supplied key without --replace-trust refuses with release_unverified (S11-R13).
validate_trust() {
  pinned_store=$INSTALL_ROOT/trust/keys.json
  [ -f "$pinned_store" ] || return 0
  if ! grep -q '"format_version":1' "$pinned_store" 2>/dev/null \
    || ! grep -q '"keys":\[' "$pinned_store" 2>/dev/null \
    || ! grep -q '"revoked":' "$pinned_store" 2>/dev/null \
    || [ -z "$(json_number "$pinned_store" rotation_seq)" ]; then
    fail release_unverified 8 "the existing pinned trust store is invalid"
  fi
  revoked=$(store_revoked_ids "$pinned_store")
  if [ -n "$TRUST_KEY" ]; then
    candidate_public=$(key_words < "$TRUST_KEY")
    if printf '%s\n' "$revoked" | grep -Fxq "$key_id"; then
      fail release_unverified 8 "the release signing key is revoked in the pinned trust store"
    fi
    if store_has_key "$pinned_store" "$key_id"; then
      stored_public=$(store_key_public "$pinned_store" "$key_id")
      if [ "$stored_public" != "$candidate_public" ]; then
        fail release_unverified 8 "the supplied key conflicts with the pinned trust store"
      fi
    elif [ "$REPLACE_TRUST" -ne 1 ]; then
      fail release_unverified 8 "the supplied key is not in the pinned trust store; pass --replace-trust to replace it"
    fi
  else
    embedded_allowed > "$TMP_DIR/embedded_check"
    while IFS= read -r line || [ -n "$line" ]; do
      case $line in
        ''|'#'*) continue ;;
      esac
      id=$(printf '%s\n' "$line" | awk '{print $1}')
      key=$(printf '%s\n' "${line#* }" | key_words)
      [ -n "$id" ] || continue
      [ -n "$key" ] || continue
      if printf '%s\n' "$revoked" | grep -Fxq "$id"; then
        fail release_unverified 8 "an embedded release key is revoked in the pinned trust store"
      fi
      if store_has_key "$pinned_store" "$id"; then
        stored_public=$(store_key_public "$pinned_store" "$id")
        if [ "$stored_public" != "$key" ]; then
          fail release_unverified 8 "an embedded key conflicts with the pinned trust store"
        fi
      fi
    done < "$TMP_DIR/embedded_check"
  fi
}

# A release with a lower release_seq than the installed record is refused unless
# --allow-downgrade is given; an equal sequence with a different version is a
# replay (S11-R13, matching the Rust updater).
check_release_order() {
  record=$INSTALL_ROOT/install.json
  [ -f "$record" ] || return 0
  installed_seq=$(json_number "$record" release_seq)
  installed_version=$(json_field "$record" release_version)
  [ -n "$installed_seq" ] || return 0
  # A rollback lowers the installed number but not the highest one seen.
  if [ -f "$INSTALL_ROOT/updates/state.json" ]; then
    seen_seq=$(json_number "$INSTALL_ROOT/updates/state.json" last_release_seq)
    if [ -n "$seen_seq" ] && [ "$release_seq" -lt "$seen_seq" ] && [ "$ALLOW_DOWNGRADE" -ne 1 ]; then
      fail downgrade_refused 2 "the requested release_seq is lower than one already used here; pass --allow-downgrade"
    fi
    # The number of a release that was rolled back belongs to that release.
    if [ -n "$seen_seq" ] && [ "$release_seq" -eq "$seen_seq" ]; then
      seen_version=
      if [ "$(json_number "$INSTALL_ROOT/updates/state.json" current_release_seq)" = "$seen_seq" ]; then
        seen_version=$(json_field "$INSTALL_ROOT/updates/state.json" current_version)
      elif [ "$(json_number "$INSTALL_ROOT/updates/state.json" previous_release_seq)" = "$seen_seq" ]; then
        seen_version=$(json_field "$INSTALL_ROOT/updates/state.json" previous_version)
      fi
      if [ -n "$seen_version" ] && [ "$manifest_version" != "$seen_version" ]; then
        fail release_replay 6 "the requested release_seq replays a release that was used here"
      fi
    fi
  fi
  if [ "$release_seq" -lt "$installed_seq" ] && [ "$ALLOW_DOWNGRADE" -ne 1 ]; then
    fail downgrade_refused 2 "the requested release_seq is lower than the installed release; pass --allow-downgrade"
  fi
  if [ "$release_seq" -eq "$installed_seq" ] && [ "$manifest_version" != "$installed_version" ]; then
    fail release_replay 6 "the requested release_seq replays the installed release"
  fi
}

append_key() {
  if [ "$first" -eq 1 ]; then first=0; else printf ',' >> "$tmp"; fi
  printf '{"key_id":"%s","algorithm":"ssh-ed25519","public_key":"%s"}' "$1" "$2" >> "$tmp"
}

append_raw() {
  if [ "$first" -eq 1 ]; then first=0; else printf ',' >> "$tmp"; fi
  printf '%s' "$1" >> "$tmp"
}

# Merge the existing trust store instead of resetting it: keep its keys,
# rotation_seq and revoked list, add only new keys and never un-revoke a key
# (S11-R13). --replace-trust is the explicit operator choice to discard it.
write_trust_store() {
  keys_file=$INSTALL_ROOT/trust/keys.json
  tmp=$INSTALL_ROOT/trust/.keys.tmp.$$
  existing=$keys_file
  had_existing=0
  rotation_seq=0
  discarded_keys=0
  discarded_revoked=0
  if [ -f "$existing" ]; then
    had_existing=1
    rotation_seq=$(json_number "$existing" rotation_seq)
    discarded_keys=$(trust_objects "$existing" | grep -c '"key_id"' || true)
    discarded_revoked=$(store_revoked_ids "$existing" | grep -c . || true)
  fi
  replace=0
  if [ "$had_existing" -eq 1 ] && [ "$REPLACE_TRUST" -eq 1 ]; then
    replace=1
    info "replacing the pinned trust store: discarded $discarded_keys key(s), rotation_seq $rotation_seq and $discarded_revoked revocation(s)"
    rotation_seq=0
  fi
  printf '{"format_version":1,"rotation_seq":%s,"keys":[' "$rotation_seq" > "$tmp"
  first=1
  if [ "$had_existing" -eq 1 ] && [ "$replace" -eq 0 ]; then
    trust_objects "$existing" > "$TMP_DIR/existing_keys"
    while IFS= read -r object || [ -n "$object" ]; do
      [ -n "$object" ] || continue
      append_raw "$object"
    done < "$TMP_DIR/existing_keys"
  fi
  if [ -n "$TRUST_KEY" ]; then
    public=$(key_words < "$TRUST_KEY")
    if [ "$replace" -eq 1 ] || ! store_has_key "$existing" "$key_id" 2>/dev/null; then
      append_key "$key_id" "$public"
    fi
  else
    embedded_allowed > "$TMP_DIR/embedded_allowed"
    while IFS= read -r line || [ -n "$line" ]; do
      case $line in
        ''|'#'*) continue ;;
      esac
      id=$(printf '%s\n' "$line" | awk '{print $1}')
      key=$(printf '%s\n' "${line#* }" | key_words)
      [ -n "$id" ] || continue
      [ -n "$key" ] || continue
      if [ "$replace" -eq 0 ] && store_has_key "$existing" "$id" 2>/dev/null; then
        continue
      fi
      append_key "$id" "$key"
    done < "$TMP_DIR/embedded_allowed"
  fi
  printf '],"revoked":[' >> "$tmp"
  first_rev=1
  if [ "$had_existing" -eq 1 ] && [ "$replace" -eq 0 ]; then
    for revoked_id in $(store_revoked_ids "$existing"); do
      if [ "$first_rev" -eq 1 ]; then first_rev=0; else printf ',' >> "$tmp"; fi
      printf '"%s"' "$revoked_id" >> "$tmp"
    done
  fi
  printf ']}' >> "$tmp"
  mv -f "$tmp" "$keys_file" || fail write_failed 4 "could not write the trust store"
}

add_path_block() {
  file=$1
  line="export PATH=\"$BIN_DIR:\$PATH\""
  if [ -f "$file" ] && grep -Fq "$PATH_START" "$file" 2>/dev/null; then
    if grep -Fq "$line" "$file" 2>/dev/null; then
      if [ -z "${PATH_EDIT_FILE:-}" ]; then PATH_EDIT_FILE=$file; fi
      return 0
    fi
    PATH_BLOCK_MODIFIED=1
    info "PATH block in $file was modified; it is left in place"
    return 0
  fi
  {
    # The last line of the file may have no end yet.
    if [ -s "$file" ] && [ -n "$(tail -c 1 "$file")" ]; then echo; fi
    printf '%s\n' "$PATH_START"
    printf '%s\n' "$line"
    printf '%s\n' "$PATH_END"
  } >> "$file" || fail write_failed 4 "could not update the PATH file"
  PATH_EDITED=1
  if [ -z "${PATH_EDIT_FILE:-}" ]; then PATH_EDIT_FILE=$file; fi
}

apply_path() {
  if [ "$DO_PATH" = yes ]; then
    [ -n "${HOME:-}" ] || fail invalid_request 2 "HOME is required to edit PATH; use --no-path"
    add_path_block "$HOME/.profile"
    if [ "$OS_KIND" = macos ]; then
      add_path_block "$HOME/.zshrc"
    fi
    if [ "$PATH_EDITED" -eq 0 ] && [ "$PATH_BLOCK_MODIFIED" -eq 0 ]; then
      info "PATH already contains the marked block"
    fi
  elif [ "$DO_PATH" = no ]; then
    info "To add Postquay to PATH, add this line to your shell profile:"
    info "  export PATH=\"$BIN_DIR:\$PATH\""
  fi
}

remove_path_block() {
  file=$1
  [ -f "$file" ] || return 0
  expected="export PATH=\"$BIN_DIR:\$PATH\""
  tmp=$file.postquay-uninstall.$$
  awk -v start="$PATH_START" -v end="$PATH_END" -v expected="$expected" '
    $0 == start { inblock=1; body=""; next }
    $0 == end {
      if (inblock) {
        if (body == expected "\n") { inblock=0; next }
        else { print start; printf "%s", body; print end; inblock=0; next }
      }
      print
      next
    }
    inblock { body = body $0 "\n"; next }
    { print }
    END {
      # A block without its end marker is user-edited; leave it in place.
      if (inblock) {
        print start
        printf "%s", body
      }
    }
  ' "$file" > "$tmp" || { rm -f "$tmp"; return 1; }
  if cmp -s "$file" "$tmp"; then
    rm -f "$tmp"
    return 0
  fi
  cat "$tmp" > "$file" || { rm -f "$tmp"; return 1; }
  rm -f "$tmp"
  return 0
}

remove_path_blocks() {
  [ -n "${HOME:-}" ] || return 0
  for file in "$HOME/.profile" "$HOME/.zshrc"; do
    [ -f "$file" ] || continue
    if grep -Fq "$PATH_START" "$file" 2>/dev/null; then
      if ! remove_path_block "$file"; then
        fail uninstall_conflict 6 "could not remove the PATH block"
      fi
      if grep -Fq "$PATH_START" "$file" 2>/dev/null; then
        info "PATH block in $file was modified; it is left in place"
      fi
    fi
  done
}

extract_and_install() {
  parent=$(dirname "$INSTALL_ROOT")
  mkdir -p "$parent" || fail insufficient_storage 4 "could not create the install parent directory"
  available=$(df -Pk "$parent" 2>/dev/null | awk 'NR==2 {print $4}')
  if [ -n "$available" ]; then
    needed=$((size / 1024 + 1024))
    if [ "$available" -lt "$needed" ]; then
      fail insufficient_storage 4 "the destination does not have enough free space"
    fi
  fi
  STAGING_DIR=$(mktemp -d "$parent/.postquay-install.XXXXXX" 2>/dev/null || true)
  if [ -z "$STAGING_DIR" ] || [ ! -d "$STAGING_DIR" ]; then
    STAGING_DIR=$parent/.postquay-install.$$
    mkdir "$STAGING_DIR" || fail insufficient_storage 4 "could not create a private staging directory"
  fi
  extract_dir=$STAGING_DIR/extract
  mkdir "$extract_dir" || fail write_failed 4 "could not create the extraction directory"
  tar -xzf "$archive_path" -C "$extract_dir" || fail release_unverified 8 "the archive could not be extracted"
  candidate=$extract_dir/postquay-$manifest_version-$manifest_target/$PROGRAM
  if [ ! -f "$candidate" ]; then
    fail release_unverified 8 "the archive does not contain the expected executable"
  fi
  # A later try finds this mark and writes over what this one left.
  if [ ! -f "$INSTALL_ROOT/install.json" ]; then
    { mkdir -p "$INSTALL_ROOT" && : > "$INSTALL_ROOT/.unfinished-install"; } ||
      fail write_failed 4 "could not create the install directories"
    for dir in "${INSTALL_ROOT:?}"/releases/*; do
      if [ -d "$dir" ]; then rm -rf "${dir:?}"; fi
    done
  fi
  mkdir -p "$INSTALL_ROOT/releases" "$INSTALL_ROOT/trust" || fail write_failed 4 "could not create the install directories"
  release_dir=$INSTALL_ROOT/releases/$manifest_version
  mkdir -p "$release_dir" || fail write_failed 4 "could not create the release directory"
  temp_binary=$release_dir/.postquay.tmp.$$
  cp "$candidate" "$temp_binary" || fail write_failed 4 "could not copy the executable"
  chmod 0755 "$temp_binary" || fail write_failed 4 "could not make the executable runnable"
  mv -f "$temp_binary" "$release_dir/$PROGRAM" || fail write_failed 4 "could not install the executable"
}

swap_current() {
  current=$INSTALL_ROOT/current
  old_target=
  if [ -e "$current" ] || [ -L "$current" ]; then
    if [ -L "$current" ]; then
      old_target=$(readlink "$current" 2>/dev/null || true)
      if ! parse_managed_current_target "$old_target"; then
        fail install_conflict 6 "the current link is not managed by Postquay"
      fi
    else
      fail install_conflict 6 "the current path is not a managed link"
    fi
  fi
  # POSIX `ln -n` is not portable to macOS, and `mv` follows a symlink to a
  # directory. Remove the old link, move the new one into place, and restore the
  # old target if the move fails.
  tmp_current=$INSTALL_ROOT/.current.tmp.$$
  ln -s "releases/$manifest_version" "$tmp_current" || fail write_failed 4 "could not create the current link"
  if [ -e "$current" ] || [ -L "$current" ]; then
    rm -f "$current" || { rm -f "$tmp_current"; fail write_failed 4 "could not replace the current link"; }
  fi
  mv -f "$tmp_current" "$current" || {
    if [ -n "$old_target" ]; then
      ln -s "$old_target" "$current" 2>/dev/null || true
    fi
    rm -f "$tmp_current"
    fail write_failed 4 "could not activate the release"
  }
}

link_bin() {
  mkdir -p "$BIN_DIR" || fail write_failed 4 "could not create the bin directory"
  check_bin_link
  tmp_bin=$BIN_DIR/.postquay.tmp.$$
  ln -s "$INSTALL_ROOT/current/$PROGRAM" "$tmp_bin" || fail write_failed 4 "could not create the bin link"
  mv -f "$tmp_bin" "$bin_link" || { rm -f "$tmp_bin"; fail write_failed 4 "could not install the bin link"; }
}

preserve_path_edit() {
  [ "$PATH_EDITED" -eq 1 ] && return 0
  [ -f "$INSTALL_ROOT/install.json" ] || return 0
  # The updater writes the same object with its keys in another order.
  file=$(sed -n 's/.*"path_edit":{[^}]*"file":"\([^"]*\)".*/\1/p' "$INSTALL_ROOT/install.json" | head -n 1)
  [ -n "$file" ] || return 0
  if [ -f "$file" ] && grep -Fq "$PATH_START" "$file" 2>/dev/null; then
    PATH_EDITED=1
    PATH_EDIT_FILE=$file
  fi
}

write_install_record() {
  record=$INSTALL_ROOT/install.json
  tmp=$INSTALL_ROOT/.install.json.tmp.$$
  install_id=
  created=
  if [ -f "$record" ]; then
    install_id=$(json_field "$record" install_id)
    case $install_id in
      *[!A-Za-z0-9_-]*|'') install_id= ;;
    esac
    created=$(json_field "$record" created_at)
  fi
  [ -n "$install_id" ] || install_id=$(od -An -N16 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n' || true)
  [ -n "$install_id" ] || install_id="$(date +%s)-$$"
  [ -n "$created" ] || created=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  updated=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  compiled_version=$manifest_version
  if [ -x "$INSTALL_ROOT/current/$PROGRAM" ]; then
    version_output=$("$INSTALL_ROOT/current/$PROGRAM" --version 2>/dev/null || true)
    case $version_output in
      "postquay "*)
        candidate=${version_output#postquay }
        case $candidate in
          *[!A-Za-z0-9.+-]*|'') ;;
          *) compiled_version=$candidate ;;
        esac
        ;;
    esac
  fi
  owned_json=
  for binary in "$INSTALL_ROOT"/releases/*/postquay; do
    [ -f "$binary" ] || continue
    rel=${binary#"$INSTALL_ROOT"/}
    digest=$(sha256_file "$binary") || fail write_failed 4 "could not hash an installed file"
    if [ -n "$owned_json" ]; then
      owned_json=$owned_json,
    fi
    owned_json=$owned_json\{\"path\":\"$rel\",\"sha256\":\"$digest\"\}
  done
  trust_rel=trust/keys.json
  digest=$(sha256_file "$INSTALL_ROOT/$trust_rel") || fail write_failed 4 "could not hash the trust store"
  if [ -n "$owned_json" ]; then
    owned_json=$owned_json,
  fi
  owned_json=$owned_json\{\"path\":\"$trust_rel\",\"sha256\":\"$digest\"\}
  path_edit_json=null
  if [ "$PATH_EDITED" -eq 1 ]; then
    path_edit_json=\{\"file\":\"$PATH_EDIT_FILE\",\"marker\":\"$PATH_MARKER\",\"added\":true\}
  fi
  previous_json=null
  if [ -n "${PREVIOUS_VERSION:-}" ]; then
    previous_json=\"$PREVIOUS_VERSION\"
  elif [ -f "$record" ]; then
    existing_previous=$(json_field "$record" previous_release)
    if [ -n "$existing_previous" ]; then
      previous_json=\"$existing_previous\"
    fi
  fi
  printf '{"format_version":1,"version":"%s","release_version":"%s","release_seq":%s,"target":"%s","channel":"stable","base_url":"%s","install_id":"%s","install_root":"%s","bin_dir":"%s","releases_dir":"%s","current":"%s","previous_release":%s,"trust_store":{"path":"%s","expires_at":"%s"},"path_edit":%s,"owned_files":[%s],"created_at":"%s","updated_at":"%s"}' \
    "$compiled_version" "$manifest_version" "$release_seq" "$TARGET" "$BASE_URL" "$install_id" \
    "$INSTALL_ROOT" "$BIN_DIR" "$INSTALL_ROOT/releases" "$INSTALL_ROOT/current" \
    "$previous_json" "$INSTALL_ROOT/trust/keys.json" "$expires" \
    "$path_edit_json" "$owned_json" "$created" "$updated" > "$tmp"
  mv -f "$tmp" "$record" || fail write_failed 4 "could not write the install record"
}

# The same art as src/banner.txt.
banner() {
  [ -t 1 ] || return 0
  [ -z "${NO_COLOR:-}" ] || return 0
  case ${TERM:-dumb} in dumb) return 0 ;; esac
  cat <<'EOF'

       ▄██▄
    ▄██▀▀▀▀██▄
    ██  ▄▄  ██   Postquay
    ██  ▀▀  ██   Coding agents, delivered to each other's inbox.
    ▀█  ▄▄▄██▀
        ██▀
EOF
  printf '\n'
}

finish() {
  banner
  installed_bin=$INSTALL_ROOT/current/$PROGRAM
  info "Postquay $manifest_version installed."
  info "Run: $BIN_DIR/$PROGRAM --version"
  info "Start the client: postquay service start; postquay tui"
  info "Separate consent: postquay service install-at-login; postquay serve --config PATH; postquay skills install --host HOST --project PATH"
  if [ -x "$installed_bin" ]; then
    info "postquay --version:"
    if ! "$installed_bin" --version; then
      info "warning: the installed postquay --version check failed"
    fi
    info "postquay doctor:"
    if "$installed_bin" doctor; then
      :
    else
      status=$?
      info "warning: postquay doctor reported exit $status; repair the failing check before use"
    fi
  fi
}

# True when path $1 equals $2 or is nested inside $2.
path_contains_or_equals() {
  case ${1%/}/ in
    "${2%/}"/*) return 0 ;;
  esac
  return 1
}

# Canonicalize an existing directory, or walk up to the nearest existing
# ancestor when the leaf does not exist yet.
canonical_path() {
  p=${1%/}
  [ -n "$p" ] || { printf '/\n'; return 0; }
  suffix=
  probe=$p
  while [ ! -d "$probe" ]; do
    parent=$(dirname "$probe")
    [ "$parent" != "$probe" ] || break
    base=$(basename "$probe")
    if [ -n "$suffix" ]; then
      suffix=$base/$suffix
    else
      suffix=$base
    fi
    probe=$parent
  done
  if [ -d "$probe" ]; then
    real_probe=$(cd "$probe" 2>/dev/null && pwd -P) || real_probe=$probe
    if [ -n "$suffix" ]; then
      printf '%s/%s\n' "${real_probe%/}" "$suffix"
    else
      printf '%s\n' "$real_probe"
    fi
    return 0
  fi
  printf '%s\n' "$p"
}

# Erasing local data cannot be undone. Ask for --yes before anything is removed.
require_purge_consent() {
  [ "$PURGE_DATA" -eq 1 ] || return 0
  if [ "$YES" -eq 0 ]; then
    fail confirmation_required 2 "erasing local data requires --yes"
  fi
  state=$(state_dir)
  [ -n "$state" ] || return 0
  state=${state%/}
  [ -n "$state" ] || state=/
  real_root=$(canonical_path "$INSTALL_ROOT")
  real_state=$(canonical_path "$state")
  for r in "$INSTALL_ROOT" "$real_root"; do
    for s in "$state" "$real_state"; do
      if path_contains_or_equals "$r" "$s"; then
        fail uninstall_conflict 6 "the install directory is inside the state directory"
      fi
      if path_contains_or_equals "$s" "$r"; then
        fail uninstall_conflict 6 "the state directory is inside the install directory"
      fi
    done
  done
}

# True while a daemon still holds the lock of the state directory.
state_in_use() {
  is_locked "$1/service.lock"
}

# True while another program holds this lock file. It is never created here.
is_locked() {
  lock=$1
  [ -f "$lock" ] || return 1
  if command -v flock >/dev/null 2>&1; then
    flock -n "$lock" true 2>/dev/null && return 1
    return 0
  fi
  if command -v perl >/dev/null 2>&1; then
    perl -MFcntl=LOCK_EX,LOCK_NB -e 'exit(flock(STDIN, LOCK_EX | LOCK_NB) ? 0 : 1)' < "$lock" && return 1
    return 0
  fi
  if command -v lockf >/dev/null 2>&1; then
    lockf -k -s -t 0 "$lock" true 2>/dev/null && return 1
    return 0
  fi
  return 1
}

# Refuse to change an install while `postquay self update` or `self rollback`
# does (C58-OPS-001).
refuse_during_update() {
  if is_locked "$INSTALL_ROOT/updates/update.lock"; then
    fail update_in_progress 6 "an update of this install is running; try again when it has finished"
  fi
}

# Keep the lock on the shell's open file description until this script ends.
# Perl can take that same flock where the standalone flock command is absent.
take_update_lock() {
  [ "$UPDATE_LOCKED" -eq 0 ] || return 0
  update_lock=$INSTALL_ROOT/updates/update.lock
  if [ -L "$INSTALL_ROOT/updates" ] || [ -L "$update_lock" ]; then
    fail uninstall_conflict 6 "the update lock is a symbolic link"
  fi
  refuse_during_update
  if ! command -v flock >/dev/null 2>&1 && ! command -v perl >/dev/null 2>&1; then
    fail uninstall_conflict 6 "changing this managed install requires flock or Perl to hold its update lock"
  fi
  mkdir "$INSTALL_ROOT/updates" 2>/dev/null || true
  # A failed redirection of exec would end the script without a message.
  if ! (: >> "$update_lock") 2>/dev/null; then
    fail uninstall_conflict 6 "the update lock could not be opened"
  fi
  exec 9>> "$update_lock"
  if command -v flock >/dev/null 2>&1; then
    flock -n 9 || fail update_in_progress 6 "an update of this install is running; try again when it has finished"
  else
    perl -MFcntl=LOCK_EX,LOCK_NB -e 'exit(flock(STDIN, LOCK_EX | LOCK_NB) ? 0 : 1)' <&9 ||
      fail update_in_progress 6 "the install update lock could not be taken"
  fi
  UPDATE_LOCKED=1
}

# Validate every owned file, the current link, and the bin link before executing
# the installed binary, stopping the service, removing login units, or unlinking
# anything (C49-OPS-002, C50-OPS-001). Populates owned_paths (`|rel|...|`) and
# current_release_version (when current is a managed symlink).
check_fallback_uninstall() {
  record=$INSTALL_ROOT/install.json
  owned_paths="|"
  current_release_version=
  [ -f "$record" ] || return 0
  entries=$(grep -o '{"path":"[^"]*","sha256":"[^"]*"}' "$record" 2>/dev/null || true)
  [ -n "$entries" ] || fail uninstall_conflict 6 "the install record has no owned files"
  old_ifs=$IFS
  IFS='
'
  for entry in $entries; do
    rel=$(printf '%s\n' "$entry" | sed -n 's/.*"path":"\([^"]*\)".*/\1/p')
    expected=$(printf '%s\n' "$entry" | sed -n 's/.*"sha256":"\([^"]*\)".*/\1/p')
    [ -n "$rel" ] || fail uninstall_conflict 6 "the install record is invalid"
    [ -n "$expected" ] || fail uninstall_conflict 6 "the install record is invalid"
    case $rel in
      releases/*|trust/*|updates/*) ;;
      *) fail uninstall_conflict 6 "the install record contains an unsafe path" ;;
    esac
    case $rel in
      *..*) fail uninstall_conflict 6 "the install record contains an unsafe path" ;;
    esac
    file=$INSTALL_ROOT/$rel
    if [ -L "$file" ]; then
      fail uninstall_conflict 6 "an owned file is a symbolic link"
    elif [ -f "$file" ]; then
      actual=$(sha256_file "$file") || fail uninstall_conflict 6 "could not hash an owned file"
      if [ "$actual" != "$expected" ]; then
        fail uninstall_conflict 6 "an owned file does not match the install record"
      fi
    elif [ -e "$file" ]; then
      fail uninstall_conflict 6 "an owned path is not a regular file"
    fi
    owned_paths="${owned_paths}${rel}|"
  done
  IFS=$old_ifs
  current=$INSTALL_ROOT/current
  if [ -L "$current" ]; then
    target=$(readlink "$current" 2>/dev/null || true)
    if ! parse_managed_current_target "$target"; then
      fail uninstall_conflict 6 "the current link is not managed by Postquay"
    fi
  elif [ -e "$current" ]; then
    fail uninstall_conflict 6 "the current path is not a managed link"
  fi
  bin_dir=$(json_field "$record" bin_dir)
  if [ -n "$bin_dir" ]; then
    bin_link=$bin_dir/$PROGRAM
    if [ -L "$bin_link" ]; then
      target=$(readlink "$bin_link" 2>/dev/null || true)
      if ! is_managed_bin_target "$target"; then
        fail uninstall_conflict 6 "the bin link is not managed by Postquay"
      fi
    elif [ -e "$bin_link" ]; then
      fail uninstall_conflict 6 "an unmanaged file exists at the bin path"
    fi
  fi
}

fallback_uninstall() {
  record=$INSTALL_ROOT/install.json
  [ -f "$record" ] || return 0
  check_fallback_uninstall
  entries=$(grep -o '{"path":"[^"]*","sha256":"[^"]*"}' "$record" 2>/dev/null || true)
  old_ifs=$IFS
  IFS='
'
  for entry in $entries; do
    rel=$(printf '%s\n' "$entry" | sed -n 's/.*"path":"\([^"]*\)".*/\1/p')
    [ -n "$rel" ] || continue
    file=$INSTALL_ROOT/$rel
    if [ -L "$file" ] || [ ! -f "$file" ]; then
      continue
    fi
    rm -f "$file" || fail uninstall_conflict 6 "could not remove an owned file"
  done
  IFS=$old_ifs
  current=$INSTALL_ROOT/current
  if [ -L "$current" ]; then
    target=$(readlink "$current" 2>/dev/null || true)
    if parse_managed_current_target "$target"; then
      rm -f "$current"
    else
      fail uninstall_conflict 6 "the current link is not managed by Postquay"
    fi
  elif [ -e "$current" ]; then
    fail uninstall_conflict 6 "the current path is not a managed link"
  fi
  bin_dir=$(json_field "$record" bin_dir)
  if [ -n "$bin_dir" ]; then
    bin_link=$bin_dir/$PROGRAM
    if [ -L "$bin_link" ]; then
      target=$(readlink "$bin_link" 2>/dev/null || true)
      if is_managed_bin_target "$target"; then
        rm -f "$bin_link"
      else
        fail uninstall_conflict 6 "the bin link is not managed by Postquay"
      fi
    elif [ -e "$bin_link" ]; then
      fail uninstall_conflict 6 "an unmanaged file exists at the bin path"
    fi
  fi
  if [ -d "$INSTALL_ROOT/releases" ]; then
    for dir in "$INSTALL_ROOT"/releases/*; do
      [ -d "$dir" ] || continue
      [ -L "$dir" ] && continue
      # An update that failed leaves a program that the record does not know,
      # or a part of one.
      for file in "${dir:?}/.${PROGRAM:?}.tmp"[-.]*; do
        if [ -L "$file" ] || [ -f "$file" ]; then rm -f "${file:?}"; fi
      done
      if [ "$(ls -A "$dir")" = "$PROGRAM" ] && [ ! -L "$dir/$PROGRAM" ]; then
        rm -f "${dir:?}/${PROGRAM:?}"
      fi
      rmdir "$dir" 2>/dev/null || true
    done
    rmdir "$INSTALL_ROOT/releases" 2>/dev/null || true
  fi
  # The updater's own notes, as `postquay uninstall` does it.
  for name in .unfinished-install updates/state.json updates/pending.json; do
    rm -f "${INSTALL_ROOT:?}/${name:?}"
  done
  # What a write that was cut off left.
  for name in .current.tmp .install.json.tmp trust/.keys.tmp trust/.keys.json.tmp \
    updates/.state.json.tmp updates/.pending.json.tmp; do
    for file in "${INSTALL_ROOT:?}/${name:?}"[-.]*; do
      if [ -L "$file" ] || [ -f "$file" ]; then rm -f "${file:?}"; fi
    done
  done
  for dir in "${INSTALL_ROOT:?}"/updates/staging-*; do
    if [ -d "$dir" ]; then rm -rf "${dir:?}"; fi
  done
  rmdir "$INSTALL_ROOT/trust" 2>/dev/null || true
  rm -f "$record" || fail uninstall_conflict 6 "could not remove the install record"
  # Keep the held lock reachable until the install record is gone. Unlinking
  # it earlier would let an updater create and lock a different file.
  rm -f "$INSTALL_ROOT/updates/update.lock"
  rmdir "$INSTALL_ROOT/updates" 2>/dev/null || true
  rmdir "$INSTALL_ROOT" 2>/dev/null || true
  if [ "$PURGE_DATA" -eq 1 ]; then
    state=$(state_dir)
    if [ -n "$state" ] && [ -d "$state" ]; then
      # With the programs gone no other one can start. One that did before keeps
      # its data.
      if state_in_use "$state"; then
        fail service_still_running 1 "the local service was started again; its data was kept in $state"
      fi
      rm -rf "$state" || fail uninstall_conflict 6 "could not erase the state directory"
    fi
  fi
}

# Stop a running daemon owned by this install before its executable is deleted,
# using any installed release binary. The installer never starts a service.
stop_owned_service() {
  state=$(state_dir)
  [ -n "$state" ] || return 0
  stop_bin=
  if [ -n "${current_release_version:-}" ]; then
    rel_bin="releases/$current_release_version/$PROGRAM"
    cand="$INSTALL_ROOT/$rel_bin"
    case ${owned_paths:-} in
      *"|$rel_bin|"*)
        if [ ! -L "$cand" ] && [ -f "$cand" ] && [ -x "$cand" ]; then
          stop_bin=$cand
        fi ;;
    esac
  fi
  if [ -z "$stop_bin" ]; then
    for candidate in "$INSTALL_ROOT"/releases/*/"$PROGRAM"; do
      rel_bin=${candidate#"$INSTALL_ROOT"/}
      case ${owned_paths:-} in
        *"|$rel_bin|"*)
          if [ ! -L "$candidate" ] && [ -f "$candidate" ] && [ -x "$candidate" ]; then
            stop_bin=$candidate
            break
          fi ;;
      esac
    done
  fi
  if [ -z "$stop_bin" ]; then
    if [ "$PURGE_DATA" -eq 1 ] && state_in_use "$state"; then
      fail service_still_running 1 "the local service is running and no installed binary remains to stop it"
    fi
    info "service: no installed binary remains; a running daemon cannot be stopped"
    return 0
  fi
  status_output=$(POSTQUAY_HOME=$state "$stop_bin" service status 2>/dev/null || true)
  case $status_output in
    *'"state":"running"'*)
      POSTQUAY_HOME=$state "$stop_bin" service stop >/dev/null 2>&1 || true
      stopped="stopped a running daemon owned by this install" ;;
    *)
      stopped="not running" ;;
  esac
  # It still writes its journal while it ends.
  waited=0
  while state_in_use "$state"; do
    if [ "$waited" -ge 30 ]; then
      fail service_still_running 1 "the local service did not stop in time; nothing was removed"
    fi
    sleep 1
    waited=$((waited + 1))
  done
  info "service: $stopped"
}

# The install path as the login unit and the plist spell it (src/supervisor.rs).
systemd_escape() {
  printf '%s\n' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/%/%%/g' -e 's/\$/$$/g'
}

xml_escape() {
  printf '%s\n' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' \
    -e 's/"/\&quot;/g' -e "s/'/\\&apos;/g"
}

# Remove only an owned login unit or plist that starts this install.
remove_owned_login_unit() {
  removed=0
  real_root=$(cd "$INSTALL_ROOT" 2>/dev/null && pwd -P || printf '%s\n' "$INSTALL_ROOT")
  if [ "$OS_KIND" = linux ]; then
    config=${XDG_CONFIG_HOME:-${HOME:-}/.config}
    unit=$config/systemd/user/postquay.service
    wants=$config/systemd/user/default.target.wants/postquay.service
    if [ -f "$unit" ] \
      && head -n 1 "$unit" 2>/dev/null | grep -Fq "# Managed by Postquay" \
      && grep -Fq -e "ExecStart=\"$(systemd_escape "$INSTALL_ROOT")/" \
        -e "ExecStart=\"$(systemd_escape "$real_root")/" "$unit" 2>/dev/null; then
      rm -f "$wants" "$unit" && removed=1
    fi
  elif [ "$OS_KIND" = macos ]; then
    plist=${HOME:-}/Library/LaunchAgents/dev.postquay.service.plist
    if [ -f "$plist" ] \
      && grep -Fq "Managed by Postquay" "$plist" 2>/dev/null \
      && grep -Fq -e "<string>$(xml_escape "$INSTALL_ROOT")/current/" \
        -e "<string>$(xml_escape "$INSTALL_ROOT")/releases/" \
        -e "<string>$(xml_escape "$real_root")/current/" \
        -e "<string>$(xml_escape "$real_root")/releases/" "$plist" 2>/dev/null; then
      rm -f "$plist" && removed=1
    fi
  fi
  if [ "$removed" -eq 1 ]; then
    info "login registration: removed the owned unit for this install"
  else
    info "login registration: none owned by this install"
  fi
}

do_uninstall() {
  if [ ! -d "$INSTALL_ROOT" ] || [ -L "$INSTALL_ROOT" ]; then
    fail uninstall_conflict 6 "no managed install was found at the install directory"
  fi
  record=$INSTALL_ROOT/install.json
  if [ ! -f "$record" ] || [ -L "$record" ]; then
    fail uninstall_conflict 6 "the install directory is not managed by Postquay"
  fi
  if ! grep -q '"format_version":1' "$record" 2>/dev/null; then
    fail uninstall_conflict 6 "the install record is invalid"
  fi
  recorded_root=$(json_field "$record" install_root)
  if [ "$recorded_root" != "$INSTALL_ROOT" ]; then
    fail uninstall_conflict 6 "the install record does not match this install directory"
  fi
  recorded_bin=$(json_field "$record" bin_dir)
  if [ -n "$recorded_bin" ]; then
    BIN_DIR=$recorded_bin
  fi
  # Validate owned files, current link, and bin link before executing any
  # binary or modifying state (C49-OPS-002, C50-OPS-001).
  check_fallback_uninstall
  candidate=
  if [ -n "$current_release_version" ]; then
    rel_bin="releases/$current_release_version/$PROGRAM"
    cand="$INSTALL_ROOT/$rel_bin"
    if [ -L "$cand" ] || [ -e "$cand" ]; then
      if [ -L "$cand" ] || [ ! -f "$cand" ]; then
        fail uninstall_conflict 6 "the current executable is not a regular file"
      fi
      case $owned_paths in
        *"|$rel_bin|"*) ;;
        *) fail uninstall_conflict 6 "the current executable is not recorded in the install record" ;;
      esac
      if [ -x "$cand" ]; then
        candidate=$cand
      fi
    fi
  fi
  if [ -n "$candidate" ]; then
    # The supported installed program acquires and holds the lock itself.
    refuse_during_update
    set -- uninstall
    if [ "$YES" -eq 1 ]; then set -- "$@" --yes; fi
    if [ "$PURGE_DATA" -eq 1 ]; then set -- "$@" --purge-data; fi
    if "$candidate" "$@"; then
      :
    else
      status=$?
      exit "$status"
    fi
    if [ -f "$record" ]; then
      require_purge_consent
      take_update_lock
      check_fallback_uninstall
      stop_owned_service
      remove_owned_login_unit
      fallback_uninstall
    fi
    remove_path_blocks
    info "Postquay uninstalled; local data was kept unless --purge-data was used."
    exit 0
  fi
  require_purge_consent
  take_update_lock
  check_fallback_uninstall
  stop_owned_service
  remove_owned_login_unit
  fallback_uninstall
  remove_path_blocks
  info "Postquay uninstalled; local data was kept unless --purge-data was used."
  exit 0
}

parse_args() {
  while [ $# -gt 0 ]; do
    case $1 in
      --base-url)
        [ $# -ge 2 ] || fail invalid_request 2 "--base-url needs a value"
        BASE_URL=$2; shift 2 ;;
      --version)
        [ $# -ge 2 ] || fail invalid_request 2 "--version needs a value"
        VERSION=$2; shift 2 ;;
      --dir|--prefix)
        [ $# -ge 2 ] || fail invalid_request 2 "$1 needs a value"
        INSTALL_ROOT=$2; shift 2 ;;
      --bin-dir)
        [ $# -ge 2 ] || fail invalid_request 2 "--bin-dir needs a value"
        BIN_DIR=$2; shift 2 ;;
      --path) DO_PATH=yes; shift ;;
      --no-path) DO_PATH=no; shift ;;
      --yes|--noninteractive) YES=1; shift ;;
      --dry-run) DRY_RUN=1; shift ;;
      --allow-downgrade) ALLOW_DOWNGRADE=1; shift ;;
      --replace-trust) REPLACE_TRUST=1; shift ;;
      --trust-key)
        [ $# -ge 2 ] || fail invalid_request 2 "--trust-key needs a value"
        TRUST_KEY=$2; shift 2 ;;
      --uninstall) UNINSTALL=1; shift ;;
      --purge-data) PURGE_DATA=1; shift ;;
      --help|-h) usage; exit 0 ;;
      *) fail invalid_request 2 "unknown option: $1" ;;
    esac
  done
  [ -n "$INSTALL_ROOT" ] || fail invalid_request 2 "HOME is not set; pass --dir"
  [ -n "$BIN_DIR" ] || fail invalid_request 2 "HOME is not set; pass --bin-dir"
  INSTALL_ROOT=$(abspath "$INSTALL_ROOT")
  INSTALL_ROOT=${INSTALL_ROOT%/}
  BIN_DIR=$(abspath "$BIN_DIR")
  BIN_DIR=${BIN_DIR%/}
  [ -n "$INSTALL_ROOT" ] || fail invalid_request 2 "the install directory is invalid"
  [ "$INSTALL_ROOT" = / ] && fail invalid_request 2 "the install directory must not be /"
  [ "$BIN_DIR" = / ] && fail invalid_request 2 "the bin directory must not be /"
  # The PATH block is written as a double-quoted shell assignment. Reject
  # characters that would be re-expanded when the profile is sourced, so an
  # operator-supplied path can never inject a command substitution.
  case $INSTALL_ROOT in
    *'"'*|*\\*|*\$*|*'`'*|*'
'*) fail invalid_request 2 "the install directory contains an unsupported character" ;;
  esac
  case $BIN_DIR in
    *'"'*|*\\*|*\$*|*'`'*|*'
'*) fail invalid_request 2 "the bin directory contains an unsupported character" ;;
  esac
  if [ "$UNINSTALL" -eq 1 ] && [ "$DRY_RUN" -eq 1 ]; then
    fail invalid_request 2 "--dry-run cannot be combined with --uninstall"
  fi
  if [ "$PURGE_DATA" -eq 1 ] && [ "$UNINSTALL" -eq 0 ]; then
    fail invalid_request 2 "--purge-data requires --uninstall"
  fi
  if [ "$REPLACE_TRUST" -eq 1 ] && [ "$UNINSTALL" -eq 1 ]; then
    fail invalid_request 2 "--replace-trust cannot be combined with --uninstall"
  fi
  [ -n "$BASE_URL" ] || fail invalid_request 2 "--base-url needs a value"
  case $BASE_URL in
    *\\*|*[\"[:space:][:cntrl:]\"]*) fail invalid_request 2 "the base URL contains an unsupported character" ;;
  esac
  case $BASE_URL in
    https://*) ;;
    file://*) ;;
    http://*) fail invalid_request 2 "plain http:// base URLs are refused; use https:// or file://" ;;
    *) fail invalid_request 2 "the base URL must use https:// or file://" ;;
  esac
  if [ -n "$VERSION" ]; then
    [ ${#VERSION} -le 64 ] || fail invalid_request 2 "the version is too long"
    case $VERSION in
      *[!A-Za-z0-9.+-]*) fail invalid_request 2 "the version is not a bounded version word" ;;
    esac
  fi
}

main() {
  parse_args "$@"
  detect_os_arch
  if [ "$UNINSTALL" -eq 1 ]; then
    do_uninstall
    exit 0
  fi
  check_runtime
  check_install_state
  check_bin_link
  if [ -n "$TRUST_KEY" ]; then
    TRUST_KEY=$(abspath "$TRUST_KEY")
    [ -f "$TRUST_KEY" ] || fail invalid_request 2 "the trust key file is missing"
  fi
  TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/postquay-install.XXXXXX" 2>/dev/null || true)
  if [ -z "$TMP_DIR" ] || [ ! -d "$TMP_DIR" ]; then
    TMP_DIR=${TMPDIR:-/tmp}/postquay-install.$$
    mkdir "$TMP_DIR" || fail download_failed 4 "could not create a temporary directory"
  fi
  manifest=$TMP_DIR/manifest.json
  signature=$TMP_DIR/manifest.json.sig
  if [ -n "$VERSION" ]; then
    manifest_url=$BASE_URL/$TARGET/releases/$VERSION/manifest.json
    pinned=1
  else
    manifest_url=$BASE_URL/$TARGET/$CHANNEL/manifest.json
    pinned=0
  fi
  fetch "$manifest_url" "$manifest" "$pinned"
  fetch "$manifest_url.sig" "$signature" "$pinned"
  verify_release "$manifest" "$signature"
  read_manifest "$manifest"
  archive_url=${manifest_url%/*}/$archive
  archive_path=$TMP_DIR/$archive
  fetch "$archive_url" "$archive_path" 0
  verify_archive "$archive_path"
  check_release_order
  validate_trust
  existing=no
  existing_version=
  if [ -f "$INSTALL_ROOT/install.json" ]; then
    existing=yes
    existing_version=$(json_field "$INSTALL_ROOT/install.json" release_version)
  fi
  path_preview=no
  if [ "$DO_PATH" = yes ]; then path_preview=yes; fi
  info "Postquay $manifest_version ($manifest_target)"
  info "install directory: $INSTALL_ROOT"
  info "bin directory: $BIN_DIR"
  if [ "$existing" = yes ]; then
    info "managed install: yes (release ${existing_version:-unknown})"
  else
    info "managed install: no"
  fi
  info "PATH edit: $path_preview"
  if [ "$DRY_RUN" -eq 1 ]; then
    info "dry run: the release verified; no files were written"
    exit 0
  fi
  if [ "$YES" -eq 0 ]; then
    if can_ask; then
      if [ "$DO_PATH" = ask ]; then
        if ask "Add $BIN_DIR to PATH?"; then DO_PATH=yes; else DO_PATH=no; fi
        path_preview=$DO_PATH
      fi
      ask "Install Postquay $manifest_version to $INSTALL_ROOT?" ||
        fail confirmation_required 2 "installation was not confirmed"
    else
      fail confirmation_required 2 "a noninteractive install requires --yes"
    fi
  else
    if [ "$DO_PATH" = ask ]; then DO_PATH=no; fi
  fi
  if [ "$existing" = yes ]; then
    take_update_lock
    # An update may have finished since the release and its key were compared.
    if [ -f "$INSTALL_ROOT/install.json" ]; then
      existing_version=$(json_field "$INSTALL_ROOT/install.json" release_version)
      check_release_order
      validate_trust
    else
      fail uninstall_conflict 6 "the install was removed meanwhile; run the installer again"
    fi
  fi
  if [ "$existing" = yes ] && [ "$existing_version" = "$manifest_version" ] && install_is_complete; then
    apply_path
    if [ "$PATH_EDITED" -eq 1 ]; then
      write_install_record
    else
      info "unchanged"
    fi
    finish
    exit 0
  fi
  PREVIOUS_VERSION=
  if [ "$existing" = yes ] && [ "$existing_version" != "$manifest_version" ]; then
    PREVIOUS_VERSION=$existing_version
  fi
  extract_and_install
  write_trust_store
  swap_current
  link_bin
  apply_path
  preserve_path_edit
  write_install_record
  rm -f "${INSTALL_ROOT:?}/.unfinished-install"
  finish
  exit 0
}

main "$@"

