#!/bin/sh
# Run from the repository root. Builds a copy of HEAD with the limit lifted and
# the measuring test appended; the tree itself is not touched. About 30 minutes.
# SPIKE_PROJECTS is how many projects are listed (9). SPIKE_ROWS is `all`,
# `typing` (a prompt box dictated into) or `open` (the list, then the open
# conversation, with one session working).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
git archive HEAD | tar -x -C "$work"
cat "$here/measure.rs" >> "$work/tests/remote.rs"
cp "$here/measure.mjs" "$work/tests/browser/"
perl -pi -e 's/pub const API_PER_MINUTE: usize = 600;/pub const API_PER_MINUTE: usize = 1_000_000;/' "$work/src/adapters/remote.rs"
cd "$work/tests/browser" && npm ci && npx playwright install chromium
cd "$work" && cargo test --locked --test remote -- --ignored measure_one_tab --nocapture
