#!/usr/bin/env bash
set -Eeuo pipefail

VERSION="1.0"

usage() {
    cat <<'HELP'
discord-rpc-cli installer

Usage:
  install.sh [--replace] [--install-dir DIR] ARCHIVE [CHECKSUM]

Options:
  --replace          Replace an existing regular installation
  --install-dir DIR  Installation directory (default: ~/.local/bin)
  -h, --help         Show this help

The installer verifies SHA-256, Linux architecture, ELF format,
release metadata and executable version before installation.
HELP
}

REPLACE=0
INSTALL_DIR="$HOME/.local/bin"
POSITIONAL=()

while (($#)); do
    case "$1" in
        --replace)
            REPLACE=1
            shift
            ;;
        --install-dir)
            (($# >= 2)) || {
                echo "[ERROR] --install-dir requires a directory" >&2
                exit 2
            }
            INSTALL_DIR="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            POSITIONAL+=("$@")
            break
            ;;
        -*)
            echo "[ERROR] Unknown option: $1" >&2
            exit 2
            ;;
        *)
            POSITIONAL+=("$1")
            shift
            ;;
    esac
done

((${#POSITIONAL[@]} >= 1 && ${#POSITIONAL[@]} <= 2)) || {
    usage >&2
    exit 2
}

ARCHIVE="${POSITIONAL[0]}"
CHECKSUM="${POSITIONAL[1]:-${POSITIONAL[0]}.sha256}"

[[ -f "$ARCHIVE" && -r "$ARCHIVE" ]] || {
    echo "[ERROR] Archive not readable: $ARCHIVE" >&2
    exit 1
}

[[ -f "$CHECKSUM" && -r "$CHECKSUM" ]] || {
    echo "[ERROR] Checksum file not readable: $CHECKSUM" >&2
    exit 1
}

[[ "$(uname -s)" == "Linux" ]] || {
    echo "[ERROR] Only Linux is supported" >&2
    exit 1
}

case "$(uname -m)" in
    x86_64)
        EXPECTED_MACHINE="Advanced Micro Devices X86-64"
        ;;
    *)
        echo "[ERROR] Unsupported architecture: $(uname -m)" >&2
        exit 1
        ;;
esac

EXPECTED_HASH="$(awk 'NR == 1 {print $1}' "$CHECKSUM")"

[[ "$EXPECTED_HASH" =~ ^[[:xdigit:]]{64}$ ]] || {
    echo "[ERROR] Invalid SHA-256 file" >&2
    exit 1
}

ACTUAL_HASH="$(sha256sum "$ARCHIVE" | awk '{print $1}')"

[[ "${ACTUAL_HASH,,}" == "${EXPECTED_HASH,,}" ]] || {
    echo "[ERROR] SHA-256 verification failed" >&2
    exit 1
}

echo "[OK] SHA-256 verified"

mapfile -t ENTRIES < <(tar -tzf "$ARCHIVE")

EXPECTED_ENTRIES=(
    "stage/"
    "stage/BUILD-INFO.txt"
    "stage/LICENSE"
    "stage/README.md"
    "stage/discord-rpc-cli"
)

[[ "${#ENTRIES[@]}" -eq "${#EXPECTED_ENTRIES[@]}" ]] || {
    echo "[ERROR] Unexpected archive structure" >&2
    exit 1
}

for expected in "${EXPECTED_ENTRIES[@]}"; do
    count=0
    for entry in "${ENTRIES[@]}"; do
        [[ "$entry" == "$expected" ]] && ((count += 1))
    done
    [[ "$count" -eq 1 ]] || {
        echo "[ERROR] Missing or duplicate archive entry: $expected" >&2
        exit 1
    }
done

TEMP="$(mktemp -d)"
DEST="$INSTALL_DIR/discord-rpc-cli"
CANDIDATE=""
BACKUP=""

cleanup() {
    local status=$?

    if [[ -n "$CANDIDATE" ]]; then
        rm -f "$CANDIDATE"
    fi

    if [[ "$status" -ne 0 && -n "$BACKUP" && -f "$BACKUP" ]]; then
        if [[ -f "$DEST" || -L "$DEST" ]]; then
            rm -f "$DEST"
        fi
        mv "$BACKUP" "$DEST"
        echo "[ROLLBACK] Previous installation restored" >&2
    fi

    rm -rf "$TEMP"
}

trap cleanup EXIT

tar -xzf "$ARCHIVE" -C "$TEMP" \
    stage/discord-rpc-cli \
    stage/BUILD-INFO.txt \
    stage/LICENSE \
    stage/README.md

BINARY="$TEMP/stage/discord-rpc-cli"
BUILD_INFO="$TEMP/stage/BUILD-INFO.txt"

[[ -f "$BINARY" && -x "$BINARY" ]] || {
    echo "[ERROR] Release executable missing" >&2
    exit 1
}

[[ -f "$BUILD_INFO" && -s "$BUILD_INFO" ]] || {
    echo "[ERROR] BUILD-INFO.txt missing" >&2
    exit 1
}

grep -Fxq "Project: discord-rpc-cli" "$BUILD_INFO" || {
    echo "[ERROR] Invalid project metadata" >&2
    exit 1
}

grep -Fxq "Target: x86_64-unknown-linux-gnu" "$BUILD_INFO" || {
    echo "[ERROR] Release target mismatch" >&2
    exit 1
}

grep -Fxq "License: MIT" "$BUILD_INFO" || {
    echo "[ERROR] Unexpected license metadata" >&2
    exit 1
}

ELF_HEADER="$(readelf -h "$BINARY")"

grep -Fq "ELF64" <<< "$ELF_HEADER" || {
    echo "[ERROR] Binary is not ELF64" >&2
    exit 1
}

grep -Fq "$EXPECTED_MACHINE" <<< "$ELF_HEADER" || {
    echo "[ERROR] Binary architecture mismatch" >&2
    exit 1
}

VERSION_OUTPUT="$("$BINARY" --version)"

[[ "$VERSION_OUTPUT" =~ ^discord-rpc-cli[[:space:]]+([0-9]+\.[0-9]+\.[0-9]+)$ ]] || {
    echo "[ERROR] Binary version smoke test failed" >&2
    exit 1
}

BINARY_VERSION="${BASH_REMATCH[1]}"

grep -Fxq "Version: $BINARY_VERSION" "$BUILD_INFO" || {
    echo "[ERROR] Binary and BUILD-INFO versions differ" >&2
    exit 1
}

echo "[OK] ELF architecture verified"
echo "[OK] Release metadata verified"
echo "[OK] Binary version: $BINARY_VERSION"

if [[ -e "$DEST" || -L "$DEST" ]]; then
    [[ -f "$DEST" && ! -L "$DEST" ]] || {
        echo "[ERROR] Existing destination is not a regular file" >&2
        exit 1
    }

    [[ "$REPLACE" == "1" ]] || {
        echo "[ERROR] Installation already exists. Use --replace." >&2
        exit 1
    }

    BACKUP="$TEMP/previous-installation"
    cp -p "$DEST" "$BACKUP"
fi

mkdir -p "$INSTALL_DIR"

[[ -d "$INSTALL_DIR" && -w "$INSTALL_DIR" ]] || {
    echo "[ERROR] Installation directory is not writable" >&2
    exit 1
}

CANDIDATE="$(mktemp "$INSTALL_DIR/.discord-rpc-cli.XXXXXX")"

install -m 0755 "$BINARY" "$CANDIDATE"

[[ "$("$CANDIDATE" --version)" == "$VERSION_OUTPUT" ]] || {
    echo "[ERROR] Candidate executable verification failed" >&2
    exit 1
}

mv -fT "$CANDIDATE" "$DEST"
CANDIDATE=""

[[ -x "$DEST" && "$("$DEST" --version)" == "$VERSION_OUTPUT" ]] || {
    echo "[ERROR] Installed executable verification failed" >&2
    exit 1
}

BACKUP=""

echo
echo "[SUCCESS] discord-rpc-cli $BINARY_VERSION installed"
echo "Location: $DEST"

case ":$PATH:" in
    *":$INSTALL_DIR:"*)
        echo "[OK] Installation directory is in PATH"
        ;;
    *)
        echo "[WARNING] Add $INSTALL_DIR to PATH"
        ;;
esac
