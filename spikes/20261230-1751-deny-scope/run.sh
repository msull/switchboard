#!/bin/sh
# Usage: run.sh <repo checkout> <empty work dir>. Works on a copy; the checkout is not touched.
set -eu
repo=$1; work=$2
mkdir -p "$work/bin" "$work/tree"
base=89b3ad4a  # the commit the README measured; later ones carry the fix
git -C "$repo" archive "$base" | tar -x -C "$work/tree"
url=https://github.com/EmbarkStudios/cargo-deny/releases/download/0.22.2/cargo-deny-0.22.2-aarch64-apple-darwin.tar.gz
curl -sL "$url" -o "$work/bin/deny.tgz"
echo "901e729e66a544985d85762b75d6e109e06a67372c8176a4faf7ef30ec2468cd  $work/bin/deny.tgz" | shasum -a 256 -c -
tar -xzf "$work/bin/deny.tgz" -C "$work/bin" --strip-components=1
cd "$work/tree"
deny() { "$work/bin/cargo-deny" --locked check advisories 2>&1 | grep -E '^(error|warning)|ID: |^advisories' || true; }
echo '== before: main as is'; deny
cargo update -p zbus -p async-executor -p owned_ttf_parser -p pin-project-lite
echo '== updated lock, deny.toml as is'; deny
perl -pi -e 's/^\[advisories\]$/[advisories]\nunmaintained = "all"/' deny.toml
echo '== updated lock, unmaintained = "all"'; deny
cargo metadata --locked --format-version 1 >/dev/null && echo '== --locked accepted'
echo '== lock diff'; git -C "$repo" show "$base:Cargo.lock" >"$work/Cargo.lock.base"
git diff --no-index --stat "$work/Cargo.lock.base" Cargo.lock || true
# Linux-only crates the update moves, checked for the Linux target (pure Rust, no C cross compiler).
if rustup target list --installed | grep -q x86_64-unknown-linux-gnu; then
  CARGO_TARGET_DIR="$work/target" cargo check --locked --target x86_64-unknown-linux-gnu \
    -p zbus -p zvariant -p owned_ttf_parser -p accesskit_unix -p ashpd
fi
