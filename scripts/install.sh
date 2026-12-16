#!/usr/bin/env bash
# memd installer — downloads the latest prebuilt binary and runs `memd setup`.
#
#   curl -fsSL https://raw.githubusercontent.com/qdequele/memd/main/scripts/install.sh | bash
#
# Meilisearch Lab mode (memories in the Memory of a Lab project, shared with
# the team members who use it, instead of a local engine; you pick the team and
# the project when you sign in):
#
#   curl -fsSL https://raw.githubusercontent.com/qdequele/memd/main/scripts/install.sh | MEMD_LAB=1 bash
#
# On a machine with no browser (SSH), add MEMD_LAB_DEVICE=1 to sign in with a
# code typed on any device (memd also picks it on its own over SSH).
#
# Env overrides:
#   MEMD_VERSION   release tag to install (default: latest)
#   MEMD_NO_SETUP  set to "1" to skip running `memd setup`
#   MEMD_LAB       set to "1" to run `memd login` (Meilisearch Lab) before setup
#   MEMD_LAB_URL   Lab API URL for `memd login --url` (implies MEMD_LAB=1)
#   MEMD_LAB_DEVICE set to "1" to sign in with a code (`memd login --device`), for
#                  a machine with no browser (implies MEMD_LAB=1). Without it,
#                  `memd login` picks the code sign-in itself over SSH.
set -euo pipefail

REPO="qdequele/memd"
INSTALL_DIR="${HOME}/.local/bin"
BIN="${INSTALL_DIR}/memd"

# --- detect platform ---------------------------------------------------------
os="$(uname -s)"
arch="$(uname -m)"
case "${os}-${arch}" in
  Darwin-arm64)   target="aarch64-apple-darwin" ;;
  Darwin-x86_64)  target="x86_64-apple-darwin" ;;
  Linux-x86_64)   target="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64)  target="aarch64-unknown-linux-gnu" ;;
  *) echo "error: unsupported platform ${os}-${arch}" >&2; exit 1 ;;
esac

# --- resolve download url ----------------------------------------------------
asset="memd-${target}"
if [ "${MEMD_VERSION:-latest}" = "latest" ]; then
  url="https://github.com/${REPO}/releases/latest/download/${asset}"
else
  url="https://github.com/${REPO}/releases/download/${MEMD_VERSION}/${asset}"
fi

echo "==> Downloading ${asset} (${MEMD_VERSION:-latest})…"
mkdir -p "${INSTALL_DIR}"
tmp="$(mktemp)"
if ! curl -fSL --proto '=https' "${url}" -o "${tmp}"; then
  echo "error: download failed from ${url}" >&2
  echo "       (no release yet? build from source: git clone + ./install.sh)" >&2
  exit 1
fi
install -m 0755 "${tmp}" "${BIN}"
rm -f "${tmp}"
echo "==> Installed ${BIN}"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "    (add ${INSTALL_DIR} to your PATH to run 'memd' directly)" ;;
esac

# Under `curl … | bash` stdin is the script itself: give memd the terminal so
# the sign-in and the interactive agent picker work.
tty_in=/dev/stdin
if [ ! -t 0 ] && [ -r /dev/tty ] && (exec </dev/tty) 2>/dev/null; then
  tty_in=/dev/tty
fi

# --- Meilisearch Lab login (optional) -----------------------------------------
if [ -n "${MEMD_LAB_URL:-}" ] || [ "${MEMD_LAB_DEVICE:-0}" = "1" ]; then
  MEMD_LAB=1
fi
if [ "${MEMD_LAB:-0}" = "1" ]; then
  echo "==> Signing in to Meilisearch Lab ('memd login')…"
  login_args=()
  if [ -n "${MEMD_LAB_URL:-}" ]; then
    login_args+=(--url "${MEMD_LAB_URL}")
  fi
  if [ "${MEMD_LAB_DEVICE:-0}" = "1" ]; then
    login_args+=(--device)
  fi
  "${BIN}" login ${login_args[@]+"${login_args[@]}"} <"${tty_in}"
fi

# --- run setup ---------------------------------------------------------------
if [ "${MEMD_NO_SETUP:-0}" = "1" ]; then
  echo "==> Skipping setup (MEMD_NO_SETUP=1). Run '${BIN} setup' when ready."
else
  echo "==> Running 'memd setup'…"
  exec "${BIN}" setup <"${tty_in}"
fi
