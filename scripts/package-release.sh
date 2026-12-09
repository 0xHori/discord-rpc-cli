#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

if (( $# > 1 )); then
    printf 'Usage: %s [OUTPUT_DIRECTORY]\n' "$0" >&2
    exit 2
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
output="${1:-$root/dist}"
mkdir -p -- "$output"
output="$(cd "$output" && pwd)"
cd "$root"

host="$(rustc -vV | awk '$1 == "host:" { print $2 }')"
if [[ "$host" != x86_64-unknown-linux-gnu ]]; then
    printf 'Packaging requires the x86_64-unknown-linux-gnu Rust host\n' >&2
    exit 1
fi

revision="$(git rev-parse HEAD)"
mtime="$(git show -s --format=%ct "$revision")"
source_tree=clean
if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
    source_tree=modified
fi
# Pin the target explicitly so workspace configuration cannot change the artifact's ABI.
cargo build --release --locked --target "$host" --target-dir "$root/target" >&2
binary="$root/target/$host/release/discord-rpc-cli"
version_output="$("$binary" --version)"
if [[ ! "$version_output" =~ ^discord-rpc-cli\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    printf 'Unexpected binary version output\n' >&2
    exit 1
fi
version="${BASH_REMATCH[1]}"
archive="discord-rpc-cli-v$version-$host.tar.gz"

temp="$(mktemp -d "$output/.package.XXXXXXXX")"
trap 'rm -rf -- "$temp"' EXIT
mkdir "$temp/stage"
install -m 0755 "$binary" "$temp/stage/discord-rpc-cli"
install -m 0644 "$root/README.md" "$root/LICENSE" "$temp/stage"
cat > "$temp/stage/BUILD-INFO.txt" <<INFO
Project: discord-rpc-cli
Version: $version
Target: $host
Source revision: $revision
Source tree: $source_tree
Build profile: release
Build command: cargo build --release --locked --target $host
Rust host: $host
Rust compiler: $(rustc --version)
License: MIT
INFO
chmod 0644 "$temp/stage/BUILD-INFO.txt"

tar --sort=name --mtime="@$mtime" --owner=0 --group=0 --numeric-owner \
    -cf - -C "$temp" stage | gzip -n > "$temp/$archive"
(
    cd "$temp"
    sha256sum -- "$archive" > "$archive.sha256"
)
mv -fT -- "$temp/$archive" "$output/$archive"
mv -fT -- "$temp/$archive.sha256" "$output/$archive.sha256"
printf '%s\n' "$output/$archive"
