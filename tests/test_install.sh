#!/usr/bin/env bash
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALLER="$ROOT/scripts/install.sh"
UNINSTALLER="$ROOT/scripts/uninstall.sh"
BINARY="$ROOT/target/release/discord-rpc-cli"

[[ -x "$BINARY" ]] || {
    echo "[ERROR] Release binary missing; build it first"
    exit 1
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

ARCHIVE="$TMP/release.tar.gz"
CHECKSUM="$ARCHIVE.sha256"
STAGE="$TMP/stage"

mkdir -p "$STAGE"

cp "$BINARY" "$STAGE/discord-rpc-cli"
cp "$ROOT/LICENSE" "$STAGE/LICENSE"
cp "$ROOT/README.md" "$STAGE/README.md"

VERSION_OUTPUT="$("$BINARY" --version)"

[[ "$VERSION_OUTPUT" =~ ^discord-rpc-cli[[:space:]]+([0-9]+\.[0-9]+\.[0-9]+)$ ]] || {
    echo "[ERROR] Test binary version output is invalid" >&2
    exit 1
}

VERSION="${BASH_REMATCH[1]}"

cat > "$STAGE/BUILD-INFO.txt" <<INFO
Project: discord-rpc-cli
Version: $VERSION
Target: x86_64-unknown-linux-gnu
Source revision: test
Build profile: release
Build command: cargo build --release --locked
Rust host: x86_64-unknown-linux-gnu
License: MIT
INFO

tar -czf "$ARCHIVE" -C "$TMP" stage
sha256sum "$ARCHIVE" > "$CHECKSUM"

INSTALL_DIR="$TMP/install"
mkdir -p "$INSTALL_DIR"

echo "========== TEST 1: CLEAN INSTALL =========="

bash "$INSTALLER" --install-dir "$INSTALL_DIR" "$ARCHIVE" "$CHECKSUM"

[[ -x "$INSTALL_DIR/discord-rpc-cli" ]]
[[ "$("$INSTALL_DIR/discord-rpc-cli" --version)" == "$VERSION_OUTPUT" ]]

echo "[OK] Clean installation"

echo
echo "========== TEST 2: PROTECT EXISTING INSTALLATION =========="

if bash "$INSTALLER" --install-dir "$INSTALL_DIR" "$ARCHIVE" "$CHECKSUM"; then
    echo "[ERROR] Existing installation was overwritten without permission"
    exit 1
fi

[[ -x "$INSTALL_DIR/discord-rpc-cli" ]]

echo "[OK] Existing installation protected"

echo
echo "========== TEST 3: EXPLICIT UPDATE =========="

bash "$INSTALLER" --replace --install-dir "$INSTALL_DIR" "$ARCHIVE" "$CHECKSUM"

[[ "$("$INSTALL_DIR/discord-rpc-cli" --version)" == "$VERSION_OUTPUT" ]]

echo "[OK] Explicit update"

echo
echo "========== TEST 4: CHECKSUM REJECTION =========="

cp "$ARCHIVE" "$TMP/corrupted.tar.gz"
printf 'corruption' >> "$TMP/corrupted.tar.gz"

if bash "$INSTALLER" \
    --install-dir "$TMP/corrupted-install" \
    "$TMP/corrupted.tar.gz" "$CHECKSUM"; then
    echo "[ERROR] Corrupted archive accepted"
    exit 1
fi

[[ ! -e "$TMP/corrupted-install/discord-rpc-cli" ]]

echo "[OK] Corrupted archive rejected"

echo
echo "========== TEST 5: UNINSTALL =========="

bash "$UNINSTALLER" --install-dir "$INSTALL_DIR"

[[ ! -e "$INSTALL_DIR/discord-rpc-cli" ]]

echo "[OK] Uninstallation"

echo
echo "========== TEST 6: IDEMPOTENT UNINSTALL =========="

bash "$UNINSTALLER" --install-dir "$INSTALL_DIR"

echo "[OK] Repeated uninstallation"

echo
echo "========== TEST 7: REJECT SYMLINK =========="

mkdir -p "$TMP/symlink-install"
ln -s "$BINARY" "$TMP/symlink-install/discord-rpc-cli"

if bash "$UNINSTALLER" --install-dir "$TMP/symlink-install"; then
    echo "[ERROR] Symlink removal was unexpectedly accepted"
    exit 1
fi

[[ -L "$TMP/symlink-install/discord-rpc-cli" ]]

echo "[OK] Symlink protected"

echo
echo "[SUCCESS] All installation integration tests passed"
