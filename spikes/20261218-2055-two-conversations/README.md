Question: With two long conversations in one window (a session view and a side pane), on the unmodified code at 464fba8c, which one moves when scrolled, and does the repeated discard run to egui's pass limit?
Answer: The session view's conversation (drawn first) is pinned near its start and ignores the wheel, the side pane's one scrolls normally, and the frame takes exactly 2 passes (egui's default `max_passes`), so it does not loop further.

## Commands

    ./run.sh <checkout of 464fba8c>

`run.sh` copies the checkout to a scratch dir, appends `repro.rs` to its `tests/ui.rs`, and runs
`cargo test --locked --test ui spike_671 -- --nocapture --test-threads=1`. The checkout is not touched.
The test seeds `long_conversation(40)` for both the session view's record and the pane's record
(`conversations.seed`), puts the second in the Right pane, and prints the answers visible in each region.

## Output (trimmed)

    opened:        ["x=224 visible answers Some(1)..Some(3)", "x=1238 visible answers Some(38)..Some(40)"]
    passes in one idle step: 2
    after wheel on left (session view), 1 step:  [left 1..3, right 38..40]
    after wheel on left (session view), +8 steps: [left 1..3, right 38..40]
    after wheel on right (side pane), 1 step:  [left 1..3, right 34..36]
    after wheel on right (side pane), +8 steps: [left 1..3, right 33..35]
    after 10 more idle steps: [left 1..3, right 33..35]

## Reading

- The left conversation is the first drawn each pass, so `opened` is true on every pass; `jump_to_end` wipes
  its scroll state and requests a discard every time. It never opens at its end (shows answers 1..3) and
  a wheel over it does nothing: it "does not stay where the reader scrolls it", worse than the issue says.
- The right (second-drawn) one opens at its end and scrolls up and stays.
- One idle step is 2 passes: `max_passes` defaults to 2 (egui-0.37.0 context.rs:2309) and the tree never sets it,
  so the discard does not run away; it costs a second pass every frame and the pass-2 request is ignored.
- Only one of the two is affected, and which one is the one drawn first.
