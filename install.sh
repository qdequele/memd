#!/usr/bin/env bash
# memd installer: build from source, then run the one-command setup.
# Usage: ./install.sh [setup args]
#   MEMD_LAB=1 ./install.sh                 sign in to Meilisearch Lab first
#   MEMD_LAB_URL=<url> ./install.sh         same, against another Lab URL
#   MEMD_LAB_DEVICE=1 ./install.sh          sign in with a code (`memd login --device`),
#                                           for a machine with no browser; implies MEMD_LAB=1
set -euo pipefail

cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: cargo (Rust toolchain) not found. Install Rust from https://rustup.rs and re-run." >&2
  exit 1
fi

echo "==> Building memd (release)…"
cargo build --release

if [ -n "${MEMD_LAB_URL:-}" ] || [ "${MEMD_LAB_DEVICE:-0}" = "1" ]; then
  MEMD_LAB=1
fi
if [ "${MEMD_LAB:-0}" = "1" ]; then
  echo "==> Signing in to Meilisearch Lab (memd login)…"
  login_args=()
  if [ -n "${MEMD_LAB_URL:-}" ]; then
    login_args+=(--url "${MEMD_LAB_URL}")
  fi
  if [ "${MEMD_LAB_DEVICE:-0}" = "1" ]; then
    login_args+=(--device)
  fi
  ./target/release/memd login ${login_args[@]+"${login_args[@]}"}
fi

echo "==> Running memd setup…"
exec ./target/release/memd setup "$@"
