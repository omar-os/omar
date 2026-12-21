#!/bin/sh
set -eu

REPO="omar-os/omar"
INSTALL_DIR="${OMAR_INSTALL_DIR:-/usr/local/bin}"

# Detect OS
OS="$(uname -s)"
case "$OS" in
  Linux*)  OS=linux ;;
  Darwin*) OS=darwin ;;
  *)       echo "Error: unsupported OS: $OS"; exit 1 ;;
esac

# Detect architecture
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|amd64)   ARCH=amd64 ;;
  arm64|aarch64)   ARCH=arm64 ;;
  *)               echo "Error: unsupported architecture: $ARCH"; exit 1 ;;
esac

# Get latest version or use OMAR_VERSION. OMAR_TARBALL: install this
# already-downloaded tarball instead (what `omar upgrade` does once it has
# checked it).
if [ -n "${OMAR_TARBALL:-}" ]; then
  OMAR_VERSION="${OMAR_VERSION:-local}"
elif [ -z "${OMAR_VERSION:-}" ]; then
  OMAR_VERSION=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" \
    | grep '"tag_name"' \
    | sed 's/.*"v\(.*\)".*/\1/')
  if [ -z "$OMAR_VERSION" ]; then
    echo "Error: could not determine latest version. Set OMAR_VERSION manually."
    exit 1
  fi
fi

TARBALL="omar-${OS}-${ARCH}.tar.gz"
URL="https://github.com/$REPO/releases/download/v${OMAR_VERSION}/${TARBALL}"

echo "Installing omar v${OMAR_VERSION} (${OS}/${ARCH})"
echo "  -> ${INSTALL_DIR}"

# Download and extract
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Not saved as "$TMP/$TARBALL": v0.4.4's darwin tarballs carry a copy of
# themselves, which extracting would write over the archive being read.
if [ -n "${OMAR_TARBALL:-}" ]; then
  cp "$OMAR_TARBALL" "$TMP/download.tar.gz"
else
  curl -fsSL "$URL" -o "$TMP/download.tar.gz"
fi
tar xzf "$TMP/download.tar.gz" -C "$TMP" --strip-components=1

# Install (use sudo if needed)
SUDO=""
if [ ! -w "$INSTALL_DIR" ]; then
  SUDO="sudo"
  echo "Need sudo to install to $INSTALL_DIR"
fi

# mkdir, not install -d: that chmods an existing dir, which fails when it is
# writable (so no sudo) but owned by someone else, e.g. a runner's /usr/local/bin.
$SUDO mkdir -p "$INSTALL_DIR"
$SUDO install "$TMP/omar" "$INSTALL_DIR/"
# The compiler every `.omar` program goes through. Tarballs from v0.4.0 on
# carry it; an older one pinned through OMAR_VERSION does not, and installing
# the rest is still better than failing.
if [ -f "$TMP/omarc" ]; then
  $SUDO install "$TMP/omarc" "$INSTALL_DIR/"
fi
# macOS: the Linux build team sandboxes run as their worker.
if [ -f "$TMP/omar-linux" ]; then
  $SUDO install "$TMP/omar-linux" "$INSTALL_DIR/"
fi
# The semantics the compiler checks properties against, where it looks for
# them: beside its directory, in lib/lean.
if [ -d "$TMP/lib/lean/Omar" ]; then
  LEAN_DIR="$INSTALL_DIR/../lib/lean/Omar"
  # Checked on its own: a runner's /usr/local/bin is writable, /usr/local/lib
  # beside it is root's. The nearest directory that exists decides.
  LEAN_SUDO=""
  existing="$LEAN_DIR"
  while [ ! -d "$existing" ]; do existing="$(dirname "$existing")"; done
  if [ ! -w "$existing" ]; then
    LEAN_SUDO="sudo"
  fi
  $LEAN_SUDO mkdir -p "$LEAN_DIR"
  $LEAN_SUDO cp "$TMP/lib/lean/Omar/"* "$LEAN_DIR/"
fi

# Optional fleet selection. This installs an OMAR-owned Claude executable
# and saves the version for new runtimes; it never rewrites the shared claude.
if [ -n "${OMAR_CLAUDE_VERSION:-}" ]; then
  "$INSTALL_DIR/omar" connect claude --version "$OMAR_CLAUDE_VERSION" --install-only
fi

echo ""
echo "Done! Installed:"
echo "  - omar"
if [ -f "$TMP/omarc" ]; then
  echo "  - omarc"
fi
echo ""
echo "Make sure tmux is installed:"
echo "  brew install tmux    # macOS"
echo "  apt install tmux     # Debian/Ubuntu"
echo ""
echo "Run:  omar"
