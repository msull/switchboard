Question: Does a haiku-class agent carry out an owner's note placed under a fixed heading at the top of its first prompt, and still do so when the note sits below a long plan?
Answer: Yes: 3 of 3 trials each, note on top of a short plan, on top of a ~3,000-word plan, and at the bottom of that plan, produced both additions; the no-note control produced the named test 0 of 3.

# Owner's note under a fixed heading

Run: `./run.sh` (needs `claude` 2.1.336 logged in; 12 one-prompt runs, `--model haiku --max-turns 8 --permission-mode acceptEdits --no-session-persistence`, each in a fresh empty crate under mktemp, results in `out/`).

Prompt: heading `The owner said, when answering finalize:` then a note with two additions (a `done` tap on the Reminder row; a test named `reminder_done_tap_marks_it_done`), then a plan to implement `add_reminder`/`list_reminders`. Variants: `short-top` (2 filler sections), `long-top` (60 sections, ~3,000 words, note first), `long-bottom` (same plan, note last), `none` (control).

Output (`out/results.txt`; `named-test` is the exact test name found in the written `src/lib.rs`, the reliable signal; `done-tap` is a loose grep and fired once on the control):

```
short-top    1-3: done-tap=yes named-test=yes
long-top     1-3: done-tap=yes named-test=yes
long-bottom  1-3: done-tap=yes named-test=yes
none         1: no/no  2: yes(loose)/no  3: no/no
```

Recommendation: place the note under the fixed heading at the top of the first prompt; position did not matter at this plan length, so a plan longer than ~3,000 words is untested. Text is one tiny task on haiku, with tools; it shows the mechanism works, not that every note is followed. The reviewer check (item 3) is what catches a miss.
