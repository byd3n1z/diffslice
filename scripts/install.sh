#!/usr/bin/env bash
set -euo pipefail

REPO="byd3n1z/diffslice"
INSTALL_DIR="${DIFFSLICE_INSTALL_DIR:-${HOME}/.local/bin}"
VERSION="${DIFFSLICE_VERSION:-latest}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}:${ARCH}" in
  Linux:x86_64|Linux:amd64)
    TARGET="x86_64-unknown-linux-gnu"
    ;;
  Darwin:arm64|Darwin:aarch64)
    TARGET="aarch64-apple-darwin"
    ;;
  Darwin:x86_64|Darwin:amd64)
    TARGET="x86_64-apple-darwin"
    ;;
  *)
    echo "error: unsupported platform ${OS}/${ARCH}. Install from source with: cargo install --git https://github.com/${REPO}" >&2
    exit 1
    ;;
esac

LOCAL="${DIFFSLICE_ARCHIVE_DIR:-}"
if [ -n "$LOCAL" ] && [ "$VERSION" = latest ]; then
  echo "Set DIFFSLICE_VERSION to an explicit tag for local archives" >&2
  exit 1
fi
if [ "${VERSION}" = "latest" ]; then
  VERSION="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
    | head -n1)"
  if [ -z "${VERSION}" ]; then
    echo "error: could not determine latest release tag from GitHub." >&2
    exit 1
  fi
fi

[[ "$VERSION" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.-]+)?$ ]] || { echo "Invalid release tag" >&2; exit 1; }
ARCHIVE="diffslice-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

if [ -n "$LOCAL" ]; then
  cp "$LOCAL/$ARCHIVE" "$LOCAL/SHA256SUMS.txt" "$TMP_DIR/"
else
  echo "Downloading ${ARCHIVE}..."
  curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
  curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt"
fi
EXPECTED="$(awk -v name="$ARCHIVE" '$2 == name {print $1}' "$TMP_DIR/SHA256SUMS.txt")"
if [ -z "${EXPECTED}" ]; then
  echo "error: ${ARCHIVE} not found in SHA256SUMS.txt" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
else
  echo "error: neither sha256sum nor shasum found to verify download integrity" >&2
  exit 1
fi

if [ "${EXPECTED}" != "${ACTUAL}" ]; then
  echo "error: SHA256 checksum mismatch for ${ARCHIVE}" >&2
  echo "  expected: ${EXPECTED}" >&2
  echo "  actual:   ${ACTUAL}" >&2
  exit 1
fi

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"
BIN="$TMP_DIR/diffslice-$VERSION-$TARGET/diffslice"
[ -f "$BIN" ] && [ ! -L "$BIN" ] && [ "$("$BIN" --version)" = "diffslice ${VERSION#v}" ] || { echo "Unexpected executable version" >&2; exit 1; }
mkdir -p "${INSTALL_DIR}"
install -m 755 "${TMP_DIR}/diffslice-${VERSION}-${TARGET}/diffslice" "${INSTALL_DIR}/diffslice"

echo "Installed diffslice ${VERSION} to ${INSTALL_DIR}/diffslice"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "Add ${INSTALL_DIR} to your PATH:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
