#!/usr/bin/env bash
set -Eeuo pipefail

INSTALL_DIR="$HOME/.local/bin"

usage() {
    echo "Usage: uninstall.sh [--install-dir DIR]"
}

while (($#)); do
    case "$1" in
        --install-dir)
            (($# >= 2)) || exit 2
            INSTALL_DIR="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "[ERROR] Unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

DEST="$INSTALL_DIR/discord-rpc-cli"

if [[ ! -e "$DEST" && ! -L "$DEST" ]]; then
    echo "[INFO] discord-rpc-cli is not installed"
    exit 0
fi

[[ -f "$DEST" && ! -L "$DEST" ]] || {
    echo "[ERROR] Refusing to remove a non-regular file or symlink" >&2
    exit 1
}

rm -- "$DEST"

[[ ! -e "$DEST" ]] || {
    echo "[ERROR] Uninstallation verification failed" >&2
    exit 1
}

echo "[SUCCESS] discord-rpc-cli removed from $DEST"
echo "[INFO] User configuration and other files were not touched"
