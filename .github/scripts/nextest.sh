#!/usr/bin/env bash
# Run cargo-nextest on a Linux CI runner, installing the pinned release first if
# it is missing. The shared workflows take the test step as one command line, so
# they cannot add an install step of their own.
#
# Usage: nextest.sh [cargo nextest run arguments]
#
# nextest skips doctests. There are none in this workspace.
set -euo pipefail

# Keep in step with "cargo-nextest" in mise.toml.
version=0.9.154
sha256=4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31

if ! command -v cargo-nextest >/dev/null 2>&1; then
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  curl -fsSL --retry 5 --retry-all-errors -o "$tmp/nextest.tar.gz" \
    "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$version/cargo-nextest-$version-x86_64-unknown-linux-gnu.tar.gz"
  echo "$sha256  $tmp/nextest.tar.gz" | sha256sum --check --quiet
  tar -xzf "$tmp/nextest.tar.gz" -C "$tmp" cargo-nextest
  install -m 0755 "$tmp/cargo-nextest" "${CARGO_HOME:-$HOME/.cargo}/bin/cargo-nextest"
fi
cargo nextest run "$@"
