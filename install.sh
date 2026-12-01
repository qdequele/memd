#!/usr/bin/env bash
# memd installer: build from source, then run the one-command setup.
# Usage: ./install.sh [setup args]
#   MEMD_LAB=1 ./install.sh                 sign in to Meilisearch Lab first
#   MEMD_LAB_URL=<url> ./install.sh         same, against another Lab URL
set -euo pipefail

cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: cargo (Rust toolchain) not found. Install Rust from https://rustup.rs and re-run." >&2
  exit 1
fi

echo "==> Building memd (release)…"
cargo build --release

if [ -n "${MEMD_LAB_URL:-}" ]; then
  MEMD_LAB=1
fi
if [ "${MEMD_LAB:-0}" = "1" ]; then
  echo "==> Signing in to Meilisearch Lab (memd login)…"
  if [ -n "${MEMD_LAB_URL:-}" ]; then
    ./target/release/memd login --url "${MEMD_LAB_URL}"
  else
    ./target/release/memd login
  fi
fi

echo "==> Running memd setup…"
exec ./target/release/memd setup "$@"
