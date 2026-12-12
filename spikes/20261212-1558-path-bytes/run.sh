#!/bin/sh
# Installs Playwright outside the spike directory, then runs probe.mjs.
set -eu
# Without this, `playwright install` deletes cached browsers other versions use.
export PLAYWRIGHT_SKIP_BROWSER_GC=1
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
(cd "$work" && npm install --silent --no-audit --no-fund playwright@1.65.1 && npx playwright install chromium webkit >&2)
PW_DIR="$work" node "$here/probe.mjs"
