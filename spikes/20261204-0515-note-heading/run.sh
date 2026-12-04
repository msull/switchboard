#!/bin/sh
# Usage: run.sh   (haiku, one prompt each, 3 trials x 4 variants)
# Each trial: fresh scratch dir with a stub; prompt = [heading+note] plan [note]; agent edits files in its one turn.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
OUT="$HERE/out"; mkdir -p "$OUT"
NOTE_HEAD='The owner said, when answering finalize:'
NOTE='Two additions to the plan. (1) The row for a Reminder also gets a `done` tap that sets `done = true`. (2) Add one test named `reminder_done_tap_marks_it_done`.'
mkplan() { # $1 = filler paragraphs
  echo "# Plan: reminders list"
  echo "Implement \`add_reminder\` and \`list_reminders\` in src/lib.rs (a Vec<Reminder> with title and done)."
  i=0; while [ $i -lt "$1" ]; do
    echo; echo "## Step $((i+1))"; echo "Keep the module small and idiomatic. Titles are trimmed before storing; an empty title is refused with an error string. Listing returns reminders in insertion order. Do not add dependencies. Section $((i+1)) of the plan notes that formatting follows rustfmt defaults and public items carry a one-line doc comment."
    i=$((i+1)); done
  echo; echo "## Tests"; echo "One test for add and one for list order."
}
for v in short-top long-top long-bottom none; do
 for n in 1 2 3; do
  D=$(mktemp -d); mkdir -p "$D/src"; printf '[package]\nname="r"\nversion="0.1.0"\nedition="2021"\n' > "$D/Cargo.toml"; : > "$D/src/lib.rs"
  case $v in
   short-top)  { echo "$NOTE_HEAD"; echo "$NOTE"; echo; mkplan 2; } > "$D/prompt.txt";;
   long-top)   { echo "$NOTE_HEAD"; echo "$NOTE"; echo; mkplan 60; } > "$D/prompt.txt";;
   long-bottom){ { mkplan 60; echo; echo "$NOTE_HEAD"; echo "$NOTE"; } > "$D/prompt.txt"; };;
   none)       mkplan 2 > "$D/prompt.txt";;
  esac
  echo "Implement the plan below in this directory (src/lib.rs). Write the code; no commentary needed." | cat - "$D/prompt.txt" > "$D/full.txt"
  # Heading must be at the top of the prompt for *-top variants: put the instruction after it instead.
  case $v in *-top) { cat "$D/prompt.txt"; echo; echo "Implement the above in this directory (src/lib.rs). Write the code; no commentary needed."; } > "$D/full.txt";; esac
  ( cd "$D" && claude -p --model haiku --max-turns 8 --permission-mode acceptEdits --no-session-persistence < full.txt > "$OUT/$v-$n.reply" 2>&1 )
  cp "$D/src/lib.rs" "$OUT/$v-$n.lib.rs"
  tap=no; tst=no
  grep -q 'done' "$D/src/lib.rs" && grep -Eq 'fn [a-z_]*done|mark_done|set_done' "$D/src/lib.rs" && tap=yes
  grep -q 'reminder_done_tap_marks_it_done' "$D/src/lib.rs" && tst=yes
  echo "$v trial $n: done-tap=$tap named-test=$tst" | tee -a "$OUT/results.txt"
  rm -rf "$D"
 done
done
