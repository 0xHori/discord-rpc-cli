#!/usr/bin/env bash
set -Eeuo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALLER="$ROOT/scripts/install.sh"
UNINSTALLER="$ROOT/scripts/uninstall.sh"
if (( $# > 2 )); then
    printf 'Usage: %s [ARCHIVE [PREVIOUS_ARCHIVE]]\n' "$0" >&2
    exit 2
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

ARCHIVE="${1:-}"
if [[ -z "$ARCHIVE" ]]; then
    ARCHIVE="$(bash "$ROOT/scripts/package-release.sh" "$TMP")"
fi
CHECKSUM="$ARCHIVE.sha256"
PREVIOUS_ARCHIVE="${2:-}"
VERSION="$(tar -xOzf "$ARCHIVE" stage/BUILD-INFO.txt | awk '$1 == "Version:" { print $2 }')"
VERSION_OUTPUT="discord-rpc-cli $VERSION"

INSTALL_DIR="$TMP/install"
mkdir -p "$INSTALL_DIR"

echo "========== TEST 1: CLEAN INSTALL =========="

bash "$INSTALLER" --install-dir "$INSTALL_DIR" "$ARCHIVE" "$CHECKSUM"

[[ -x "$INSTALL_DIR/discord-rpc-cli" ]]
[[ "$("$INSTALL_DIR/discord-rpc-cli" --version)" == "$VERSION_OUTPUT" ]]

echo "[OK] Clean installation"

echo
echo "========== JSON PLAYLISTS =========="
playlists="$TMP/playlists"
python3 "$ROOT/scripts/game-playlists.py" split "$playlists"
playlist="$playlists/games-0001.json"

check_playlist_error() {
    local file="$1" expected="$2" output status=0
    # The deliberately invalid socket path marks the end of argument and file validation.
    output="$(DISCORD_RPC_SOCKET=relative-socket timeout 5s "$INSTALL_DIR/discord-rpc-cli" \
        games cycle --file "$file" --interval 1 2>&1)" || status=$?
    if [[ "$status" != 2 || "$output" != *"$expected"* ]]; then
        printf '[ERROR] Unexpected playlist result (exit %s): %s\n' "$status" "$output" >&2
        exit 1
    fi
}

check_playlist_error "$playlist" 'DISCORD_RPC_SOCKET must be an absolute Unix socket path'
cat > "$TMP/bad-playlist.json" <<'JSON'
{"schema_version":1,"games":[{"id":"123456789012345678"},{"id":"bad-id"}]}
JSON
check_playlist_error "$TMP/bad-playlist.json" 'entry 2: Application ID must contain only digits'
echo "[OK] Generated playlist accepted and invalid ID rejected before IPC"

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

if [[ -n "$PREVIOUS_ARCHIVE" ]]; then
    echo "========== UPGRADE FROM PREVIOUS RELEASE =========="
    upgrade_dir="$TMP/upgrade"
    bash "$INSTALLER" --install-dir "$upgrade_dir" "$PREVIOUS_ARCHIVE"
    previous_version="$("$upgrade_dir/discord-rpc-cli" --version)"
    [[ "$previous_version" != "$VERSION_OUTPUT" ]]
    bash "$INSTALLER" --replace --install-dir "$upgrade_dir" "$ARCHIVE"
    [[ "$("$upgrade_dir/discord-rpc-cli" --version)" == "$VERSION_OUTPUT" ]]
fi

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

export XDG_CONFIG_HOME="$TMP/config"
"$INSTALL_DIR/discord-rpc-cli" profile create smoke 123456789012345678
PROFILE="$XDG_CONFIG_HOME/discord-rpc-cli/profiles/smoke.toml"
cp "$PROFILE" "$TMP/smoke.before.toml"
bash "$UNINSTALLER" --install-dir "$INSTALL_DIR"

[[ ! -e "$INSTALL_DIR/discord-rpc-cli" ]]
cmp "$PROFILE" "$TMP/smoke.before.toml"

echo "[OK] Uninstallation"

echo
echo "========== TEST 6: IDEMPOTENT UNINSTALL =========="

bash "$UNINSTALLER" --install-dir "$INSTALL_DIR"

echo "[OK] Repeated uninstallation"

echo
echo "========== TEST 7: REJECT SYMLINK =========="

mkdir -p "$TMP/symlink-install"
ln -s "$PROFILE" "$TMP/symlink-install/discord-rpc-cli"

if bash "$UNINSTALLER" --install-dir "$TMP/symlink-install"; then
    echo "[ERROR] Symlink removal was unexpectedly accepted"
    exit 1
fi

[[ -L "$TMP/symlink-install/discord-rpc-cli" ]]

echo "[OK] Symlink protected"

echo
echo "[SUCCESS] All installation integration tests passed"
