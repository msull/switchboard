#!/bin/sh
# usage: run.sh <repo root>
set -eu
here=$(cd "$(dirname "$0")" && pwd)
deps=$(mktemp -d)
(cd "$deps" && npm install --no-audit --no-fund playwright@1.65.1 >/dev/null && npx playwright install chromium webkit >/dev/null)
node "$here/probe.mjs" "$deps" "$1"
rm -rf "$deps"
