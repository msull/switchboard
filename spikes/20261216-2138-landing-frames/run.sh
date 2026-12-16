#!/bin/sh
# usage: run.sh <switchboard repo root> <work dir>
set -eu
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$2/landing"
(cd "$1" && git archive HEAD) | tar x -C "$2/landing"
cd "$2/landing"
# Take "Updating…" out of the row, so that only the landing can move things.
python3 - <<'PY'
p = "src/ui/session.rs"
s = open(p).read()
old = '''        if updating {
            ui.label(theme::meta_text(ui, "·"));
            ui.label(theme::meta_text(ui, "Updating…"));
        }
'''
assert old in s
open(p, "w").write(s.replace(old, "        let _ = updating;\n"))
PY
cat "$here/landing.rs" >> tests/ui.rs
CARGO_TARGET_DIR="$2/target-landing" cargo test --locked --test ui spike_ -- --nocapture
