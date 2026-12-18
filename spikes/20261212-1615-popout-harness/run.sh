#!/bin/sh
# Builds outside the spike directory so no target/ lands beside it.
cd "$(dirname "$0")" && CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${TMPDIR:-/tmp}/popout-harness-target}" \
  cargo test --offline -- --nocapture
