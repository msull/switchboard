#!/bin/sh
# Installs Playwright into a temporary directory and runs the measurement
# against the worktree's web/app.js and web/app.css.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
deps=$(mktemp -d)
npm install --silent --no-audit --no-fund --prefix "$deps" playwright@1.65.1
"$deps/node_modules/.bin/playwright" install chromium webkit
NODE_PATH="$deps/node_modules" node "$here/cost.cjs" "$here/../../web"
