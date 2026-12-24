#!/bin/sh
# install.sh -- installer for dira + dirad (https://dirahq.sh)
#
#   curl -fsSL https://dirahq.sh/install | sh
#   curl -fsSL https://dirahq.sh/install | sh -s -- --channel prerelease
#
# This file is POSIX `sh` only: no `pipefail`, no `[[ ]]`, no arrays, no
# `${var,,}`. It DOES use `local` inside functions -- that is not in the
# POSIX spec proper, but every shell that ships as `/bin/sh` in practice
# (dash, ash/busybox, bash's POSIX mode, zsh's sh emulation) implements it
# as a de facto extension, so it is safe here. ShellCheck's SC3043 ("local
# is undefined in POSIX sh") is a known-safe informational note and is
# disabled file-wide below.
#
# Truncation safety: apart from `set -eu` below -- which only sets shell
# options and touches nothing outside this process -- everything in this file
# is a function definition, and nothing is CALLED until the very last line,
# `main "$@"`. If a `curl | sh` transfer is cut short, the shell either hits
# EOF mid function body (a parse error, so nothing at all executes) or
# reaches EOF having only ever *defined* functions, never calling any of
# them. Do not add a top-level statement with side effects anywhere in this
# file, and do not call anything except the final `main "$@"`.
#
# shellcheck disable=SC3043

set -eu

# ---------------------------------------------------------------------------
# output helpers
# ---------------------------------------------------------------------------

_is_tty() {
  [ -t 1 ]
}

info() {
  printf '%s\n' "$*" >&2
}

warn() {
  printf 'warning: %s\n' "$*" >&2
}

err() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

debug_log() {
  if [ "${debug:-0}" = "1" ]; then
    printf 'debug: %s\n' "$*" >&2
  fi
}

# _confirm <prompt> [default] [notty] -- ask a yes/no question.
#
# Reads from /dev/tty, never from stdin: under `curl | sh` stdin *is* the
# script being read, so testing or reading it is meaningless. /dev/tty is the
# controlling terminal however stdin is plumbed.
#
# `default` (yes|no, default no) answers a bare Enter. `notty` (yes|no,
# default yes) answers when there is no terminal, no readable /dev/tty, or
# --no-interactive was passed -- and it is deliberately a separate knob,
# because the two questions want opposite fallbacks: a scripted
# `--uninstall` must proceed unattended, while a service install must never
# happen unattended.
_confirm() {
  local prompt="$1" default="${2:-no}" notty="${3:-yes}" reply
  if [ "${no_interactive:-0}" = "1" ] || ! _is_tty || [ ! -r /dev/tty ]; then
    [ "$notty" = "yes" ]
    return $?
  fi
  if [ "$default" = "yes" ]; then
    printf '%s [Y/n] ' "$prompt" >&2
  else
    printf '%s [y/N] ' "$prompt" >&2
  fi
  read -r reply <"/dev/tty" || reply=""
  case "$reply" in
  y | Y | yes | YES) return 0 ;;
  n | N | no | NO) return 1 ;;
  "") [ "$default" = "yes" ] ;;
  *) return 1 ;;
  esac
}

# ---------------------------------------------------------------------------
# usage
# ---------------------------------------------------------------------------

usage() {
  cat <<'EOF'
dira installer

USAGE:
    curl -fsSL https://dirahq.sh/install | sh
    curl -fsSL https://dirahq.sh/install | sh -s -- [FLAGS]

    Flags after `--` are passed through to install.sh. For example, to
    install the newest prerelease build instead of the latest stable one:

        curl -fsSL https://dirahq.sh/install | sh -s -- --channel prerelease

    Or download the script and run it directly:

        sh install.sh [FLAGS]

FLAGS:
    --version <VERSION>    Install this exact version instead of resolving one (default: latest)
    --channel <CHANNEL>    stable | prerelease                                 (default: stable)
    --prerelease            Shorthand for --channel prerelease
    --bin-dir <DIR>         Where to install dira + dirad
                            (default: ${XDG_BIN_HOME:-$HOME/.local/bin})
    --target <TRIPLE>       Override target-triple detection
    --daemon                Start dirad after installing
    --service                Install dirad as a per-user login service (the default
                              on a person's machine; forces it under CI/--no-interactive)
    --no-service             Do not install the login service
    --no-daemon              Never start, restart, or install the daemon -- even if
                              one is already running
    --no-interactive          Never prompt, even on a terminal (implies the historical
                              hands-off daemon behaviour unless --daemon/--service given)
    --force                  Overwrite a `just install` dev symlink; skip the
                              --uninstall confirmation
    --allow-major            Replace an install of a different major version
    --uninstall              Remove dira + dirad (never touches config or data --
                              see `dira nuke`)
    -h, --help                Show this help and exit

ENVIRONMENT:
    DIRA_VERSION              Same as --version                          (default: latest)
    DIRA_CHANNEL               Same as --channel                           (default: stable)
    DIRA_BIN_DIR                Same as --bin-dir
    DIRA_TARGET                  Same as --target
    DIRA_REPO                     GitHub repo to install from               (default: dodi-smart/dirahq-cli)
    DIRA_API_URL                   GitHub API base URL                        (default: https://api.github.com)
    DIRA_DOWNLOAD_URL                Override the release-asset base URL (air-gapped / local installs)
    GITHUB_TOKEN / GH_TOKEN            Bearer token for the private-repo asset path
                                        (GH_TOKEN wins if both are set)
    DIRA_START_DAEMON                   Same as --daemon        (set to 1)
    DIRA_INSTALL_SERVICE                 Same as --service        (set to 1)
    DIRA_NO_SERVICE                      Same as --no-service     (set to 1)
    DIRA_NO_INTERACTIVE                   Same as --no-interactive (set to 1)
    DIRA_ALLOW_MAJOR                      Same as --allow-major   (set to 1)
    DIRA_ALLOW_ROOT                       Silence the "running as root" warning (set to 1)
    DIRA_DEBUG                             Verbose debug output on stderr (set to 1)

    Flags always beat their matching environment variable.

Every download is checked against the release manifest (sha256) before anything is installed -- there is
no --no-verify escape hatch. See docs/install.md for manual checksum
verification, air-gapped installs, proxies, and troubleshooting.
EOF
}

# ---------------------------------------------------------------------------
# preflight
# ---------------------------------------------------------------------------

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "missing required command: $1"
}

preflight() {
  need_cmd uname
  need_cmd tar
  need_cmd mktemp
  if ! command -v curl >/dev/null 2>&1 && ! command -v wget >/dev/null 2>&1; then
    err "need curl or wget to download dira (neither is on PATH)"
  fi
  if ! command -v sha256sum >/dev/null 2>&1 &&
    ! command -v shasum >/dev/null 2>&1 &&
    ! command -v openssl >/dev/null 2>&1; then
    err "need sha256sum, shasum, or openssl to verify checksums (none is on PATH)"
  fi
  if [ "$(id -u 2>/dev/null || printf '0')" = "0" ] && [ "$allow_root" != "1" ]; then
    warn "running as root -- dira is normally installed per-user. Continuing anyway (set DIRA_ALLOW_ROOT=1 to silence this)."
  fi
}

# ---------------------------------------------------------------------------
# OS / arch / target detection
# ---------------------------------------------------------------------------

# Darwin always resolves to universal-apple-darwin: the release ships a lipo
# fat binary covering Apple Silicon and Intel from one artifact, so there is
# deliberately no Rosetta check and no Intel-Mac error path here.
detect_target() {
  local os
  os=$(uname -s)
  case "$os" in
  Darwin)
    printf '%s\n' universal-apple-darwin
    ;;
  Linux)
    local arch
    arch=$(uname -m)
    case "$arch" in
    x86_64 | amd64) arch=x86_64 ;;
    arm64 | aarch64) arch=aarch64 ;;
    *) err "unsupported Linux architecture: $arch (supported: x86_64, aarch64)" ;;
    esac
    # WSL is just Linux to uname -- target selection is unchanged -- but a
    # native Windows install exists and is often what the user actually
    # wants, so point at it once instead of leaving them to discover it later.
    if [ -n "${WSL_DISTRO_NAME:-}" ] || grep -qi microsoft /proc/version 2>/dev/null; then
      info "WSL detected -- installing the Linux build. Native Windows users can instead run: irm https://dirahq.sh/install.ps1 | iex"
    fi
    printf '%s-unknown-linux-musl\n' "$arch"
    ;;
  MINGW* | MSYS* | CYGWIN* | Windows_NT)
    err "native Windows: use the PowerShell installer -- irm https://dirahq.sh/install.ps1 | iex. Alternatively, install inside WSL2 (Windows Subsystem for Linux) and run this script from there: https://learn.microsoft.com/windows/wsl/install"
    ;;
  *)
    err "unsupported OS: $os (supported targets: x86_64-unknown-linux-musl, aarch64-unknown-linux-musl, universal-apple-darwin)"
    ;;
  esac
}

# ---------------------------------------------------------------------------
# POSIX semver compare (sort -V is not POSIX and mis-orders prereleases like
# 0.1.0-develop.9 vs 0.1.0-develop.10)
# ---------------------------------------------------------------------------

_is_numeric() {
  case "$1" in
  '' | *[!0-9]*) return 1 ;;
  *) return 0 ;;
  esac
}

# POSIX-portable string ordering via a byte-wise `sort`, since `[ a > b ]`
# is not defined by POSIX `test`.
_str_gt() {
  [ "$1" != "$2" ] || return 1
  [ "$(printf '%s\n%s\n' "$1" "$2" | LC_ALL=C sort | tail -n1)" = "$1" ]
}

_semver_prerelease_gt() {
  local ap="$1" bp="$2" af bf arest brest
  while :; do
    if [ -z "$ap" ] && [ -z "$bp" ]; then return 1; fi
    if [ -z "$ap" ]; then return 1; fi
    if [ -z "$bp" ]; then return 0; fi
    case "$ap" in
    *.*)
      af="${ap%%.*}"
      arest="${ap#*.}"
      ;;
    *)
      af="$ap"
      arest=""
      ;;
    esac
    case "$bp" in
    *.*)
      bf="${bp%%.*}"
      brest="${bp#*.}"
      ;;
    *)
      bf="$bp"
      brest=""
      ;;
    esac
    if _is_numeric "$af" && _is_numeric "$bf"; then
      if [ "$af" -gt "$bf" ]; then return 0; fi
      if [ "$af" -lt "$bf" ]; then return 1; fi
    else
      if _is_numeric "$af"; then return 1; fi
      if _is_numeric "$bf"; then return 0; fi
      if [ "$af" != "$bf" ]; then
        if _str_gt "$af" "$bf"; then return 0; else return 1; fi
      fi
    fi
    ap="$arest"
    bp="$brest"
  done
}

# _semver_gt A B -- true (0) if bare version A ("MAJOR.MINOR.PATCH[-PRE]",
# no leading "v") is greater than B. A release outranks a prerelease with
# the same core version.
_semver_gt() {
  local a="$1" b="$2"
  local a_core a_pre b_core b_pre
  case "$a" in
  *-*)
    a_core="${a%%-*}"
    a_pre="${a#*-}"
    ;;
  *)
    a_core="$a"
    a_pre=""
    ;;
  esac
  case "$b" in
  *-*)
    b_core="${b%%-*}"
    b_pre="${b#*-}"
    ;;
  *)
    b_core="$b"
    b_pre=""
    ;;
  esac

  local a_maj a_min a_pat b_maj b_min b_pat
  a_maj="${a_core%%.*}"
  a_min="${a_core#*.}"
  a_min="${a_min%%.*}"
  a_pat="${a_core##*.}"
  b_maj="${b_core%%.*}"
  b_min="${b_core#*.}"
  b_min="${b_min%%.*}"
  b_pat="${b_core##*.}"

  if [ "${a_maj:-0}" -gt "${b_maj:-0}" ]; then return 0; fi
  if [ "${a_maj:-0}" -lt "${b_maj:-0}" ]; then return 1; fi
  if [ "${a_min:-0}" -gt "${b_min:-0}" ]; then return 0; fi
  if [ "${a_min:-0}" -lt "${b_min:-0}" ]; then return 1; fi
  if [ "${a_pat:-0}" -gt "${b_pat:-0}" ]; then return 0; fi
  if [ "${a_pat:-0}" -lt "${b_pat:-0}" ]; then return 1; fi

  if [ -z "$a_pre" ] && [ -z "$b_pre" ]; then return 1; fi
  if [ -z "$a_pre" ]; then return 0; fi
  if [ -z "$b_pre" ]; then return 1; fi
  _semver_prerelease_gt "$a_pre" "$b_pre"
}

# Reads newline-separated "vX.Y.Z[-pre]" tags on stdin, prints the highest.
_pick_highest_tag() {
  local best="" best_ver="" line ver
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    ver="${line#v}"
    if [ -z "$best" ]; then
      best="$line"
      best_ver="$ver"
      continue
    fi
    if _semver_gt "$ver" "$best_ver"; then
      best="$line"
      best_ver="$ver"
    fi
  done
  [ -n "$best" ] || return 1
  printf '%s\n' "$best"
}

# ---------------------------------------------------------------------------
# HTTP: GitHub API (JSON) + generic file download
# ---------------------------------------------------------------------------

# _gh_get <path> -- GET ${api_url}<path>, print the JSON body to stdout.
# Adds a bearer Authorization header when the global $token is non-empty.
_gh_get() {
  local path="$1" url
  url="${api_url}${path}"
  if command -v curl >/dev/null 2>&1; then
    set -- curl -fsSL -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28"
    case "$url" in https://*) set -- "$@" --proto '=https' --tlsv1.2 ;; esac
    if [ -n "$token" ]; then set -- "$@" -H "Authorization: Bearer $token"; fi
    set -- "$@" "$url"
    "$@"
  elif command -v wget >/dev/null 2>&1; then
    set -- wget -q -O - --header "Accept: application/vnd.github+json" --header "X-GitHub-Api-Version: 2022-11-28"
    if [ -n "$token" ]; then set -- "$@" --header "Authorization: Bearer $token"; fi
    set -- "$@" "$url"
    "$@"
  else
    err "need curl or wget"
  fi
}

# _gh_status <path> -- the HTTP status of a GET to ${api_url}<path> using the
# current $token, or 000 when it can't be determined (no curl/wget, DNS failure,
# TLS error -- anything that isn't an HTTP response). Callers must treat 000 as
# "don't second-guess" and carry on with whatever they were going to do.
#
# Deliberately status-only, unlike _gh_get: `curl -f` collapses every HTTP error
# into exit 22, and the resolve helpers below call `err`, which exits the script.
# So a rejected token can't be recovered from after the fact -- it has to be
# detected before we commit to the authenticated path.
_gh_status() {
  local path="$1" url
  url="${api_url}${path}"
  if command -v curl >/dev/null 2>&1; then
    set -- curl -s -o /dev/null -w '%{http_code}' -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28"
    case "$url" in https://*) set -- "$@" --proto '=https' --tlsv1.2 ;; esac
    if [ -n "$token" ]; then set -- "$@" -H "Authorization: Bearer $token"; fi
    set -- "$@" "$url"
    "$@" 2>/dev/null || printf '000'
  elif command -v wget >/dev/null 2>&1; then
    set -- wget -q -O /dev/null --server-response --header "Accept: application/vnd.github+json" --header "X-GitHub-Api-Version: 2022-11-28"
    if [ -n "$token" ]; then set -- "$@" --header "Authorization: Bearer $token"; fi
    set -- "$@" "$url"
    "$@" 2>&1 | awk '/^  HTTP\// { code = $2 } END { print (code == "" ? "000" : code) }'
  else
    printf '000'
  fi
}

# _dl <url> <out-file> -- unauthenticated download (public asset URLs).
_dl() {
  local url="$1" out="$2"
  if command -v curl >/dev/null 2>&1; then
    set -- curl -fsSL --retry 3 -o "$out"
    case "$url" in https://*) set -- "$@" --proto '=https' --tlsv1.2 ;; esac
    set -- "$@" "$url"
    "$@" || err "download failed: $url"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --tries=3 -O "$out" "$url" || err "download failed: $url"
  else
    err "need curl or wget"
  fi
}

# _dl_asset <asset-id> <out-file> -- authenticated download by asset id.
# browser_download_url is not bearer-fetchable on a private repo, so the
# authenticated path must hit /repos/<repo>/releases/assets/<id> with
# Accept: application/octet-stream instead.
_dl_asset() {
  local id="$1" out="$2" url
  url="${api_url}/repos/${repo}/releases/assets/${id}"
  if command -v curl >/dev/null 2>&1; then
    set -- curl -fsSL --retry 3 -H "Accept: application/octet-stream" -H "X-GitHub-Api-Version: 2022-11-28" -H "Authorization: Bearer $token" -o "$out"
    case "$url" in https://*) set -- "$@" --proto '=https' --tlsv1.2 ;; esac
    set -- "$@" "$url"
    "$@" || err "authenticated download failed for asset $id"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --tries=3 --header="Accept: application/octet-stream" --header="X-GitHub-Api-Version: 2022-11-28" \
      --header="Authorization: Bearer $token" -O "$out" "$url" ||
      err "authenticated download failed for asset $id"
  else
    err "need curl or wget"
  fi
}

# ---------------------------------------------------------------------------
# version + asset resolution
# ---------------------------------------------------------------------------

_err_no_manifest() {
  err "release ${tag} has no $manifest_name. It is still being built (try again in a few minutes), or it predates signed releases (install a 0.x release with the install.sh attached to it)."
}

# Sets globals: version, tag, tarball_name, tarball_url, manifest_url.
# No jq, no API calls beyond a single grep/sed scrape of "tag_name" -- this
# is the path every real end user takes.
_resolve_unauthenticated() {
  if [ "$version_pin" != "latest" ]; then
    version="${version_pin#v}"
    tag="v${version}"
  elif [ "$channel" = "prerelease" ]; then
    local body tags
    body=$(_gh_get "/repos/${repo}/releases?per_page=30") ||
      err "failed to list releases for ${repo} (GitHub rate-limits anonymous requests to 60/hr per IP -- set GITHUB_TOKEN/GH_TOKEN to raise it; otherwise a network error)"
    tags=$(printf '%s' "$body" |
      grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' |
      sed -E 's/.*"tag_name"[[:space:]]*:[[:space:]]*"([^"]*)".*/\1/')
    [ -n "$tags" ] || err "no releases found for ${repo}"
    tag=$(printf '%s\n' "$tags" | _pick_highest_tag) || err "could not determine the newest prerelease tag"
    version="${tag#v}"
  else
    local body
    body=$(_gh_get "/repos/${repo}/releases/latest") ||
      err "failed to resolve the latest stable release for ${repo} (no stable release yet? try --channel prerelease. GitHub also rate-limits anonymous requests to 60/hr per IP -- set GITHUB_TOKEN/GH_TOKEN to raise it)"
    tag=$(printf '%s' "$body" |
      grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' |
      head -n1 |
      sed -E 's/.*"tag_name"[[:space:]]*:[[:space:]]*"([^"]*)".*/\1/')
    [ -n "$tag" ] || err "could not determine the latest release tag for ${repo}"
    version="${tag#v}"
  fi

  tarball_name="dira-v${version}-${target}.tar.gz"
  local base
  base="${download_url:-https://github.com/${repo}/releases/download/${tag}}"
  base="${base%/}"
  tarball_url="${base}/${tarball_name}"
  manifest_url="${base}/${manifest_name}"
}

# _asset_id <name> -- looks up an asset id by exact filename in the global
# $assets_json (a JSON array of GitHub release asset objects).
_asset_id() {
  local name="$1"
  printf '%s' "$assets_json" | jq -r --arg n "$name" '.[] | select(.name==$n) | .id' | head -n1
}

# Sets globals: version, tag, tarball_name, tarball_id, manifest_id.
# Requires jq (only reached when a GITHUB_TOKEN/GH_TOKEN is present).
_resolve_authenticated() {
  local body
  if [ "$version_pin" != "latest" ]; then
    version="${version_pin#v}"
    tag="v${version}"
    body=$(_gh_get "/repos/${repo}/releases/tags/${tag}") ||
      err "failed to resolve release ${tag} for ${repo} (authenticated) -- does that tag have a published release?"
    assets_json=$(printf '%s' "$body" | jq -c '.assets')
  elif [ "$channel" = "prerelease" ]; then
    local tags
    body=$(_gh_get "/repos/${repo}/releases?per_page=30") ||
      err "failed to list releases for ${repo} (authenticated)"
    tags=$(printf '%s' "$body" | jq -r '.[] | select(.draft==false) | .tag_name')
    [ -n "$tags" ] || err "no releases found for ${repo}"
    tag=$(printf '%s\n' "$tags" | _pick_highest_tag) || err "could not determine the newest prerelease tag"
    version="${tag#v}"
    assets_json=$(printf '%s' "$body" | jq -c --arg tag "$tag" '[.[] | select(.tag_name==$tag)][0].assets')
  else
    body=$(_gh_get "/repos/${repo}/releases/latest") ||
      err "failed to resolve the latest stable release for ${repo} (authenticated) -- does a stable release exist yet? try --channel prerelease"
    tag=$(printf '%s' "$body" | jq -r '.tag_name')
    if [ -z "$tag" ] || [ "$tag" = "null" ]; then
      err "no stable release found for ${repo}"
    fi
    version="${tag#v}"
    assets_json=$(printf '%s' "$body" | jq -c '.assets')
  fi

  tarball_name="dira-v${version}-${target}.tar.gz"
  # The manifest first: it is uploaded last, so without it the rest may be missing
  # too, and "still being built" is the answer the user needs.
  manifest_id=$(_asset_id "$manifest_name")
  [ -n "$manifest_id" ] || _err_no_manifest
  tarball_id=$(_asset_id "$tarball_name")
  [ -n "$tarball_id" ] || err "release ${tag} has no asset named ${tarball_name} -- was it built for this target?"
}

# ---------------------------------------------------------------------------
# checksum verification (mandatory -- there is no --no-verify)
# ---------------------------------------------------------------------------

_sha256_hex() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    openssl dgst -sha256 "$file" | awk '{print $NF}'
  fi
}

# The sha256 the release manifest gives for a file. The manifest keeps one artifact
# per line with a fixed field order (dira-release's build_manifest), so this needs
# no jq. This script does not check the manifest's signatures: it has no tool it can
# rely on for that, and is itself trusted only as far as the HTTPS connection it
# came over. `dira update` checks them from then on.
_manifest_digest() {
  local manifest="$1" want="$2"
  grep -F "\"name\":\"$want\"" "$manifest" |
    sed -n 's/.*"sha256":"\([0-9a-f]\{64\}\)".*/\1/p' |
    head -n1
}

verify_checksum() {
  local manifest="$1" want_name="$2" file_path="$3"
  local expected actual
  grep -qF "\"version\": \"$version\"" "$manifest" ||
    err "the release manifest is not for dira $version -- aborting"
  expected=$(_manifest_digest "$manifest" "$want_name")
  [ -n "$expected" ] || err "release $version has no build for $target"
  actual=$(_sha256_hex "$file_path")
  actual=$(printf '%s' "$actual" | tr 'A-F' 'a-f')
  if [ "$expected" != "$actual" ]; then
    err "checksum mismatch for $want_name: expected $expected, got $actual -- download is corrupt or tampered, aborting"
  fi
  debug_log "checksum OK for $want_name"
}

# ---------------------------------------------------------------------------
# install-time helpers
# ---------------------------------------------------------------------------

# True if $1 is a symlink into a `just install` dev build (target/release or
# target/debug) -- re-running this installer over one of those must refuse
# unless --force.
_is_dev_symlink() {
  local path="$1" link_target
  [ -L "$path" ] || return 1
  link_target=$(readlink "$path") || return 1
  case "$link_target" in
  /*) ;;
  *) link_target="$(dirname "$path")/$link_target" ;;
  esac
  # Cargo's own marker files, for a build outside a directory called target/.
  if [ -e "$(dirname "$link_target")/.cargo-lock" ] || [ -d "$(dirname "$link_target")/.fingerprint" ]; then
    return 0
  fi
  case "$link_target" in
  */target/release/* | */target/debug/* | target/release/* | target/debug/*) return 0 ;;
  *) return 1 ;;
  esac
}

# The major version of the dira at $1, or nothing if it does not say.
_installed_major() {
  "$1" --version 2>/dev/null | sed -n '1s/^dira \([0-9][0-9]*\)\..*/\1/p'
}

_warn_shadow() {
  local dir="$1" found
  found=$(command -v dira 2>/dev/null || true)
  if [ -n "$found" ] && [ "$found" != "$dir/dira" ]; then
    warn "an existing 'dira' is earlier on PATH at $found -- it will shadow $dir/dira unless you reorder PATH."
  fi
}

# _atomic_install_one <name> <src-file> <dst-dir> -- cp into a same-directory
# staging file, then `mv -f` it over the destination. The rename is a same-
# filesystem inode swap, never a truncating write onto a binary a running
# dirad might have open.
_atomic_install_one() {
  local name="$1" src="$2" dst_dir="$3" staging
  staging="$dst_dir/.$name.new.$$"
  cp "$src" "$staging"
  chmod 0755 "$staging"
  mv -f "$staging" "$dst_dir/$name"
}

# The literal $PATH inside these messages is deliberate example syntax shown
# to the user, not meant to expand -- shellcheck SC2016 is a known-safe note.
# shellcheck disable=SC2016
_path_hint() {
  local dir="$1"
  case ":$PATH:" in
  *":$dir:"*) return 0 ;;
  esac
  local shell_name
  shell_name=$(basename "${SHELL:-}")
  printf '\n%s is not on your PATH.\n' "$dir" >&2
  case "$shell_name" in
  fish)
    printf 'Add it with:\n  fish_add_path %s\n' "$dir" >&2
    ;;
  zsh)
    printf 'Add this to %s/.zshrc, then restart your shell:\n  export PATH="%s:$PATH"\n' "${HOME:-\$HOME}" "$dir" >&2
    ;;
  bash)
    local rc="${HOME:-\$HOME}/.bashrc"
    case "$(uname -s)" in
    Darwin) rc="${HOME:-\$HOME}/.bash_profile" ;;
    esac
    printf 'Add this to %s, then restart your shell:\n  export PATH="%s:$PATH"\n' "$rc" "$dir" >&2
    ;;
  *)
    printf 'Add this to %s/.profile, then restart your shell:\n  export PATH="%s:$PATH"\n' "${HOME:-\$HOME}" "$dir" >&2
    ;;
  esac
}

# ---------------------------------------------------------------------------
# uninstall (binaries + service units only -- never config or data)
# ---------------------------------------------------------------------------

# The real path of a directory, or $1 itself if there is none. The shell's own `pwd`
# keeps the letter case that was typed, which macOS accepts; the program does not.
_real_dir() {
  (cd -P "$1" 2>/dev/null && env pwd -P) || printf '%s\n' "$1"
}

_is_bin_dir() {
  [ "$(_real_dir "$1")" = "$(_real_dir "$bin_dir")" ]
}

# True unless the service definition $1 starts a dirad outside $bin_dir: that one
# belongs to another install, which keeps its service.
_runs_from_here() {
  local dirad
  # The program is a <string> of the plist, XML-escaped, or the unit's ExecStart.
  dirad=$(sed -n \
    -e 's/.*<string>\(.*\/dirad\)<\/string>.*/\1/p' \
    -e 's/^ExecStart="\{0,1\}\(.*\/dirad\)\([" ].*\)\{0,1\}$/\1/p' "$1" |
    sed -e 's/&lt;/</g; s/&gt;/>/g; s/&quot;/"/g; s/&amp;/\&/g' -e 1q)
  [ -z "$dirad" ] || _is_bin_dir "${dirad%/dirad}"
}

# Whose the login service of $bin_dir/dira is: `own`, `other` if it starts another
# install's dirad, or `none`. That dira would stop and remove it by name in any case.
_service_owner() {
  local svc file
  # Its settings folder ends the way its service does: dira and dirad in 0.x,
  # dira-v1-work and dirad-v1-work here. The version number does not tell.
  # DIRA_CONFIG_DIR would put another folder in its place.
  svc=$(unset DIRA_CONFIG_DIR && "$bin_dir/dira" config path 2>/dev/null) || svc=""
  svc=${svc%/*}
  svc=${svc##*/}
  svc=${svc#sh.dirahq.}
  svc="dirad${svc#dira}"
  case "$(uname -s)" in
  Darwin) file="${HOME:-}/Library/LaunchAgents/sh.dirahq.$svc.plist" ;;
  *) file="${HOME:-}/.config/systemd/user/$svc.service" ;;
  esac
  if [ ! -f "$file" ]; then
    echo none
  elif _runs_from_here "$file"; then
    echo own
  else
    echo other
  fi
}

# The pid in $1, the output of `daemon status --json`, if that daemon is the dirad in
# $bin_dir.
_own_daemon() {
  local pid exe
  pid=$(printf '%s\n' "$1" | sed -n -e 's/.*"pid": *\([0-9][0-9]*\).*/\1/p' | sed 1q)
  [ -n "$pid" ] || return 0
  # On macOS `ps` only has the name it was started by, such as ./dirad.
  exe=$(readlink "/proc/$pid/exe" 2>/dev/null) ||
    exe=$(PATH="$PATH:/usr/sbin" lsof -a -p "$pid" -d txt -Fn 2>/dev/null | sed -n 's/^n//p' | sed 1q)
  # Linux says so when the file has been replaced since.
  exe=${exe% (deleted)}
  case "$exe" in
  */dirad) ! _is_bin_dir "${exe%/dirad}" || printf '%s\n' "$pid" ;;
  esac
}

# Stop the daemon $1 and wait for it to go, as long as dira itself gives it to write
# its data out.
_stop_daemon() {
  local tries
  kill "$1" 2>/dev/null || true
  tries=0
  while kill -0 "$1" 2>/dev/null && [ "$tries" -lt 15 ]; do
    sleep 1
    tries=$((tries + 1))
  done
}

# Stop the daemon and remove the service that $bin_dir/dira started, and no other
# copy's. Says whether a daemon was stopped.
_tear_down() {
  local owner status pid again
  owner=$(_service_owner)
  if [ "$owner" = "other" ]; then
    info "leaving the dirad service alone -- it belongs to another copy of dira"
  fi
  status=$("$bin_dir/dira" daemon status --json 2>/dev/null) || true
  if [ -z "$status" ]; then
    # Before 0.12 a dira cannot say which daemon runs.
    [ "$owner" != "other" ] || return 1
    pid=""
    ! "$bin_dir/dira" daemon status >/dev/null 2>&1 || pid=unknown
    "$bin_dir/dira" daemon stop >/dev/null 2>&1 || true
    "$bin_dir/dira" daemon uninstall >/dev/null 2>&1 || true
    [ -n "$pid" ]
    return
  fi
  # Not `daemon stop`: that stops whichever daemon runs. First the service, which
  # would start its daemon again.
  pid=$(_own_daemon "$status")
  [ "$owner" != "own" ] || "$bin_dir/dira" daemon uninstall >/dev/null 2>&1 || true
  [ -z "$pid" ] || _stop_daemon "$pid"
  # A hook of a running agent starts a daemon that is down.
  again=$(_own_daemon "$("$bin_dir/dira" daemon status --json 2>/dev/null || true)")
  [ -z "$again" ] || _stop_daemon "$again"
  [ -n "$pid" ]
}

do_uninstall() {
  local dira_path dirad_path installed
  dira_path="$bin_dir/dira"
  dirad_path="$bin_dir/dirad"

  installed=1
  if [ ! -e "$dira_path" ] && [ ! -L "$dira_path" ] && [ ! -e "$dirad_path" ] && [ ! -L "$dirad_path" ]; then
    installed=0
  fi

  local config_hint=""
  if [ "$installed" = "1" ]; then
    if _is_dev_symlink "$dira_path"; then
      err "$dira_path is a symlink into a 'just install' dev build ($(readlink "$dira_path")) -- this installer only manages its own installs. Remove it yourself if that's what you want."
    fi

    if [ "$force" != "1" ] && ! _confirm "Remove dira and dirad from $bin_dir?"; then
      info "aborted -- nothing removed."
      return 0
    fi

    if [ -x "$dira_path" ]; then
      config_hint=$("$dira_path" config path 2>/dev/null || true)
      # The binary knows which service names it registered; the fallback below
      # only knows the ones this version uses.
      _tear_down || true
      # The skill would go on telling agents to use a dira that is gone. One the
      # person changed stays.
      "$dira_path" skill remove >/dev/null 2>&1 || true
    fi
  fi

  # Best-effort service-unit teardown, independent of whether the binaries
  # are still present -- a stray unit from a previous install must still go.
  # Names as in cli/core/src/instance.rs. A 0.x unit has other names and is not
  # this installer's to remove.
  local svc="dirad-v1${DIRA_INSTANCE:+-$DIRA_INSTANCE}"
  case "$(uname -s)" in
  Darwin)
    if [ -n "${HOME:-}" ]; then
      local plist="$HOME/Library/LaunchAgents/sh.dirahq.$svc.plist"
      if [ -f "$plist" ] && _runs_from_here "$plist"; then
        launchctl unload "$plist" >/dev/null 2>&1 || true
        rm -f "$plist"
        info "removed launchd agent: $plist"
      fi
    fi
    ;;
  Linux)
    if [ -n "${HOME:-}" ]; then
      local unit="$HOME/.config/systemd/user/$svc.service"
      if [ -f "$unit" ] && _runs_from_here "$unit"; then
        systemctl --user disable --now "$svc.service" >/dev/null 2>&1 || true
        rm -f "$unit"
        systemctl --user daemon-reload >/dev/null 2>&1 || true
        info "removed systemd-user unit: $unit"
      fi
    fi
    ;;
  esac

  if [ "$installed" = "0" ]; then
    info "dira is not installed at $bin_dir -- nothing to remove."
    return 0
  fi

  rm -f "$dira_path" "$dirad_path"
  # `dira update` keeps its backups and the --rollback copy in one owned
  # directory; the .old.<pid> rename-aside files are the swap convention this
  # script shares with it (D-0003).
  rm -rf "$bin_dir/.dira-update"
  rm -f "$bin_dir"/.dira.old.* "$bin_dir"/.dirad.old.* 2>/dev/null || true
  info "removed dira and dirad from $bin_dir"

  printf '\nConfig and data were NOT removed.\n' >&2
  if [ -n "$config_hint" ]; then
    printf '  config: %s\n' "$config_hint" >&2
  fi
  printf 'To remove everything, reinstall dira and run '\''dira nuke'\'', or delete the\nXDG config/data/cache directories by hand -- see docs/install.md.\n' >&2
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

main() {
  umask 022

  # 1. defaults from environment
  version_pin="${DIRA_VERSION:-latest}"
  channel="${DIRA_CHANNEL:-stable}"
  channel_explicit=0
  [ -n "${DIRA_CHANNEL:-}" ] && channel_explicit=1
  bin_dir_opt="${DIRA_BIN_DIR:-}"
  target_opt="${DIRA_TARGET:-}"
  repo="${DIRA_REPO:-dodi-smart/dirahq-cli}"
  api_url="${DIRA_API_URL:-https://api.github.com}"
  download_url="${DIRA_DOWNLOAD_URL:-}"
  start_daemon=0
  [ "${DIRA_START_DAEMON:-0}" = "1" ] && start_daemon=1
  install_service=0
  [ "${DIRA_INSTALL_SERVICE:-0}" = "1" ] && install_service=1
  no_service=0
  [ "${DIRA_NO_SERVICE:-0}" = "1" ] && no_service=1
  allow_root=0
  [ "${DIRA_ALLOW_ROOT:-0}" = "1" ] && allow_root=1
  debug=0
  [ "${DIRA_DEBUG:-0}" = "1" ] && debug=1
  no_daemon=0
  no_interactive=0
  [ "${DIRA_NO_INTERACTIVE:-0}" = "1" ] && no_interactive=1
  force=0
  allow_major=0
  [ "${DIRA_ALLOW_MAJOR:-0}" = "1" ] && allow_major=1
  uninstall_flag=0

  # 2. flags (beat env)
  while [ $# -gt 0 ]; do
    case "$1" in
    --version)
      [ $# -ge 2 ] || err "--version requires a value"
      version_pin="$2"
      shift 2
      ;;
    --version=*)
      version_pin="${1#*=}"
      shift
      ;;
    --channel)
      [ $# -ge 2 ] || err "--channel requires a value"
      channel="$2"
      channel_explicit=1
      shift 2
      ;;
    --channel=*)
      channel="${1#*=}"
      channel_explicit=1
      shift
      ;;
    --prerelease)
      channel="prerelease"
      channel_explicit=1
      shift
      ;;
    --bin-dir)
      [ $# -ge 2 ] || err "--bin-dir requires a value"
      bin_dir_opt="$2"
      shift 2
      ;;
    --bin-dir=*)
      bin_dir_opt="${1#*=}"
      shift
      ;;
    --target)
      [ $# -ge 2 ] || err "--target requires a value"
      target_opt="$2"
      shift 2
      ;;
    --target=*)
      target_opt="${1#*=}"
      shift
      ;;
    --daemon)
      start_daemon=1
      shift
      ;;
    --service)
      install_service=1
      shift
      ;;
    --no-daemon)
      no_daemon=1
      shift
      ;;
    --no-service)
      no_service=1
      shift
      ;;
    --no-interactive)
      no_interactive=1
      shift
      ;;
    --force)
      force=1
      shift
      ;;
    --allow-major)
      allow_major=1
      shift
      ;;
    --uninstall)
      uninstall_flag=1
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      err "unknown flag: $1 (see --help)"
      ;;
    *)
      err "unexpected argument: $1 (see --help)"
      ;;
    esac
  done

  case "$channel" in
  stable | prerelease) ;;
  *) err "--channel must be 'stable' or 'prerelease' (got: $channel)" ;;
  esac

  # 3. bin_dir -- same env var name the justfile already uses.
  bin_dir="${bin_dir_opt:-${XDG_BIN_HOME:-}}"
  if [ -z "$bin_dir" ]; then
    [ -n "${HOME:-}" ] || err "the HOME environment variable is not set -- pass --bin-dir explicitly, or set DIRA_BIN_DIR"
    bin_dir="$HOME/.local/bin"
  fi
  case "$bin_dir" in
  /*) ;;
  *) bin_dir="$PWD/$bin_dir" ;;
  esac

  # 4. auth token: GH_TOKEN wins if both are set (matches `gh`'s own precedence).
  token=""
  if [ -n "${GH_TOKEN:-}" ]; then
    token="$GH_TOKEN"
  elif [ -n "${GITHUB_TOKEN:-}" ]; then
    token="$GITHUB_TOKEN"
  fi

  preflight

  if [ "$uninstall_flag" = "1" ]; then
    do_uninstall
    return 0
  fi

  # 5. target
  if [ -n "$target_opt" ]; then
    target="$target_opt"
  else
    target=$(detect_target)
  fi
  debug_log "target: $target"

  # 6. tmp dir + cleanup trap, installed before the first download.
  _tmp=$(mktemp -d "${TMPDIR:-/tmp}/dira-install.XXXXXX") || err "mktemp -d failed"
  trap 'rm -rf "$_tmp"' EXIT INT TERM HUP

  # 7. version + asset resolution
  manifest_name="release-manifest.json"
  version="" tag="" tarball_name=""
  tarball_url="" manifest_url="" tarball_id="" manifest_id="" assets_json=""
  # A token is an optimization on a public repo, never a requirement: it only
  # lifts GitHub's 60 req/hr anonymous per-IP limit. So a token the API rejects
  # must not be fatal -- drop it and resolve anonymously, which is the path
  # every normal user takes anyway. Without this, any developer with a stale or
  # expired GITHUB_TOKEN/GH_TOKEN exported in their shell -- extremely common,
  # and nothing to do with dira -- got a hard 401 and could not install at all,
  # on a repo that needs no credentials.
  #
  # Clearing $token (rather than retrying one call) is the point: it also
  # switches the download below off _dl_asset, which would send the same
  # rejected bearer, and drops the jq requirement the authenticated path has.
  if [ -n "$token" ] && [ "$(_gh_status "/repos/${repo}")" = "401" ]; then
    warn "GITHUB_TOKEN/GH_TOKEN was rejected by GitHub (401) -- ignoring it and continuing anonymously. Unset or replace that token to silence this."
    token=""
  fi
  if [ -n "$token" ]; then
    need_cmd jq
    _resolve_authenticated
  else
    _resolve_unauthenticated
  fi
  info "installing dira ${version} (${target})"

  # 8. download. The manifest first: a release without one is not finished.
  local_tarball="$_tmp/$tarball_name"
  local_manifest="$_tmp/$manifest_name"
  if [ -n "$token" ]; then
    _dl_asset "$manifest_id" "$local_manifest"
    _dl_asset "$tarball_id" "$local_tarball"
  else
    (_dl "$manifest_url" "$local_manifest") || _err_no_manifest
    _dl "$tarball_url" "$local_tarball"
  fi

  # 9. checksum verification is mandatory.
  verify_checksum "$local_manifest" "$tarball_name" "$local_tarball"

  # 10. extract; the tarball root is flat (dira + dirad, no leading dir).
  extract_dir="$_tmp/extract"
  mkdir -p "$extract_dir"
  tar -xzf "$local_tarball" -C "$extract_dir"
  [ -f "$extract_dir/dira" ] || err "downloaded archive is missing 'dira' at its root -- packaging layout may have changed (see docs/install.md)"
  [ -f "$extract_dir/dirad" ] || err "downloaded archive is missing 'dirad' at its root -- packaging layout may have changed (see docs/install.md)"
  [ -s "$extract_dir/dira" ] || err "downloaded 'dira' binary is empty"
  [ -s "$extract_dir/dirad" ] || err "downloaded 'dirad' binary is empty"
  chmod 0755 "$extract_dir/dira" "$extract_dir/dirad"

  # 11. was a daemon already running, before we touch anything?
  daemon_was_running=0
  if [ -x "$bin_dir/dira" ] && "$bin_dir/dira" daemon status >/dev/null 2>&1; then
    daemon_was_running=1
  fi

  # 12. existing-install checks, before writing anything.
  mkdir -p "$bin_dir"
  _warn_shadow "$bin_dir"

  if [ -e "$bin_dir/dira" ] || [ -L "$bin_dir/dira" ]; then
    if _is_dev_symlink "$bin_dir/dira"; then
      if [ "$force" != "1" ]; then
        err "$(readlink "$bin_dir/dira") is a 'just install' dev build symlinked at $bin_dir/dira -- refusing to overwrite it. Re-run with --force, or remove the symlink yourself."
      fi
      warn "overwriting dev symlink at $bin_dir/dira (--force)"
    elif [ -e "$bin_dir/dirad" ] &&
      cmp -s "$extract_dir/dira" "$bin_dir/dira" &&
      cmp -s "$extract_dir/dirad" "$bin_dir/dirad"; then
      info "dira ${version} is already installed at $bin_dir -- nothing to do."
      return 0
    fi
    # Another major keeps its own data and service (DIRASH-0072). Overwriting its
    # binaries would leave that service running this version.
    installed_major=$(_installed_major "$bin_dir/dira")
    if [ -n "$installed_major" ] && [ "$installed_major" != "${version%%.*}" ]; then
      if [ "$allow_major" != "1" ]; then
        err "$bin_dir has dira $installed_major.x, a different major version. Nothing was changed. Install this one beside it with --bin-dir <DIR>, or replace it with --allow-major."
      fi
      # Only the old binary knows its own service. Left behind, that service would
      # start the new dirad beside the new one's. Step 14 starts a daemon of this
      # version in place of one that ran.
      if _tear_down; then
        start_daemon=1
      fi
      # This version cannot restart another major's daemon.
      daemon_was_running=0
    fi
  fi

  # 13. atomic install. dirad FIRST, then dira -- same order as the updater's
  # swap_binaries, and load-bearing for the same reason (D-0003): dying
  # between the two leaves a new dirad under an old dira, which `dira version`
  # already detects and warns about. The reverse leaves a new CLI silently
  # driving a stale daemon, which looks like success.
  _atomic_install_one dirad "$extract_dir/dirad" "$bin_dir"
  _atomic_install_one dira "$extract_dir/dira" "$bin_dir"
  info "installed dira + dirad ${version} -> $bin_dir"

  # 14. daemon handling: default do nothing. If one was already running,
  # always restart it -- otherwise the user is left with a new CLI nagging
  # about an old daemon. --no-daemon opts all the way out.
  #
  # The service question is decided FIRST, before anything else touches the
  # daemon. `dira daemon install` (launchd KeepAlive=true / systemd
  # Restart=always) never stops an already-running unmanaged daemon itself,
  # so restarting or starting one and THEN installing the service left the
  # freshly-installed service racing an already-live bare process for
  # D-0009's single-instance control-socket flock -- both sides losing the
  # race in turn and respawning indefinitely. Deciding first and taking
  # exactly one of the three arms below removes the race instead of papering
  # over it.
  if [ "$no_daemon" != "1" ]; then
    want_service=0
    if [ "$install_service" = "1" ]; then
      want_service=1
    # The per-user login service is the default on a person's machine, terminal
    # or not: it needs no root, is fully undone by --uninstall, and without it
    # capture silently stops at the next reboot. CI and --no-interactive keep
    # the historical hands-off behaviour, so release smoke legs and scripted
    # installs change nothing they did not ask for. See DIRASH-0051.
    elif [ "$no_service" != "1" ] && [ "$no_interactive" != "1" ] && [ "${CI:-}" != "true" ]; then
      want_service=1
    fi

    if [ "$want_service" = "1" ]; then
      # Best-effort stop of an unmanaged daemon that may or may not be
      # running. `dira daemon install` now does this itself and waits for the
      # process to exit, so this is belt-and-braces -- kept because the binary
      # being installed here may be OLDER than that change, and on such a
      # binary skipping it is what let the fresh service flap against a
      # still-live bare process for the control socket. Silent -- "nothing was
      # running" is not a warning-worthy outcome here, only a failed *install*
      # is.
      "$bin_dir/dira" daemon stop >/dev/null 2>&1 || true
      info "installing the dirad service..."
      "$bin_dir/dira" daemon install || warn "could not install the dirad service automatically -- run '$bin_dir/dira daemon install' yourself"
    elif [ "$daemon_was_running" = "1" ]; then
      info "restarting dirad..."
      "$bin_dir/dira" daemon restart || warn "could not restart dirad automatically -- run '$bin_dir/dira daemon restart' yourself"
    elif [ "$start_daemon" = "1" ]; then
      info "starting dirad..."
      "$bin_dir/dira" daemon start || warn "could not start dirad automatically -- run '$bin_dir/dira daemon start' yourself"
    else
      debug_log "no daemon action requested -- skipping"
    fi
  fi

  # 14b. remember a channel the user CHOSE, so background updates follow it
  # (DIRASH-0050). Without one, background updates follow the installed
  # version's own channel, so a pinned prerelease keeps following prereleases.
  # Best effort: a pinned older binary may not know the knob.
  if [ "$channel_explicit" = "1" ]; then
    "$bin_dir/dira" config set update.channel "$channel" >/dev/null 2>&1 || true
  fi

  # 15. PATH hint + next steps. One command, because the previous three-line
  # block omitted `dira init` and so left anyone who followed it with a
  # running daemon that captured nothing. It also recommended `daemon start`,
  # which takes the control socket and blocks the `daemon install` above.
  _path_hint "$bin_dir"

  # 16. one command to a working setup: with a terminal, go straight into
  # onboarding (it prompts on /dev/tty and is safe to re-run). Without one,
  # say what to run.
  if [ "$no_interactive" != "1" ] && [ "${CI:-}" != "true" ] && (exec </dev/tty) 2>/dev/null; then
    printf '\n'
    info "starting onboarding (re-run any time with: dira onboard)"
    "$bin_dir/dira" onboard </dev/tty || warn "onboarding did not finish -- run '$bin_dir/dira onboard' to continue"
  else
    cat <<EOF

Next steps:
  $bin_dir/dira onboard     wire your harnesses, link this device, verify capture
EOF
  fi
}

main "$@"
# end of install.sh
