#!/bin/sh
# usage: run.sh <switchboard repo root> <work dir>
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$1" && pwd)
mkdir -p "$2/read-timing"
cp -R "$here/src" "$2/read-timing/"
sed "s|SWITCHBOARD_ROOT|$root|" "$here/Cargo.toml" > "$2/read-timing/Cargo.toml"
cp "$root/Cargo.lock" "$2/read-timing/Cargo.lock"
cd "$2/read-timing"
uptime | sed 's/.*load/load/'
CARGO_TARGET_DIR="$2/target-timing" cargo run --release -q
