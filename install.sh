#!/usr/bin/env sh
set -eu

REPO="Orellius/kly"
VERSION="${KLY_VERSION:-latest}"
ARCH="$(uname -m)"
OS="$(uname -s)"

if [ "$OS" != "Darwin" ]; then
  echo "kly is built specifically for macOS (detected: $OS)." >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

install_from_release() {
  case "$ARCH" in
    arm64|aarch64) ASSET="kly-macos-arm64.tar.gz" ;;
    x86_64)        ASSET="kly-macos-x86_64.tar.gz" ;;
    *)             return 1 ;;
  esac

  if [ "$VERSION" = "latest" ]; then
    BASE_URL="https://github.com/$REPO/releases/latest/download"
  else
    BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
  fi

  echo "Downloading $ASSET from $REPO..."
  curl -fsSL "$BASE_URL/$ASSET" -o "$TMP_DIR/$ASSET" || return 1

  if curl -fsSL "$BASE_URL/SHA256SUMS.txt" -o "$TMP_DIR/SHA256SUMS.txt" 2>/dev/null; then
    EXPECTED="$(grep " $ASSET\$" "$TMP_DIR/SHA256SUMS.txt" | awk '{print $1}')"
    if [ -n "$EXPECTED" ]; then
      ACTUAL="$(shasum -a 256 "$TMP_DIR/$ASSET" | awk '{print $1}')"
      if [ "$EXPECTED" != "$ACTUAL" ]; then
        echo "Checksum mismatch for $ASSET (expected $EXPECTED, got $ACTUAL)" >&2
        exit 1
      fi
      echo "SHA256 verified."
    fi
  fi

  tar -xzf "$TMP_DIR/$ASSET" -C "$TMP_DIR"
  "$TMP_DIR/kly" install --plugin-src "$TMP_DIR/plugin"
}

install_from_source() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "No prebuilt release found for $ARCH and cargo is not installed." >&2
    echo "Install Rust (https://rustup.rs) and re-run this script." >&2
    exit 1
  fi
  echo "Building kly from source..."
  git clone --depth 1 "https://github.com/$REPO.git" "$TMP_DIR/src"
  (cd "$TMP_DIR/src" && cargo build --release --locked && ./target/release/kly install --plugin-src ./plugin)
}

if ! install_from_release; then
  install_from_source
fi

echo ""
"$HOME/.local/bin/kly" doctor
echo ""
echo "Done. Restart your agent or reload MCP servers, then run 'kly stats' or 'kly ui'."
