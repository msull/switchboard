Question: Does a host poll falling due in the last of the READ_LONG steps make the "settled" check of a_landing_asks_for_the_frame_that_scrolls_to_the_new_end fail, and what asks for the frame?
Answer: Yes: with a 1.2 s pause before the last step it failed 5 of 5 times (delay 0ns), the host worker's reply (`src/hostwork.rs:298`, `Answers::send`) asked for the frame; with no pause 5 of 5 passed (delay 50ms).

# Late host reply

Run on a scratch copy of the tree (not the tree), `tests/ui.rs` patched by `ui.rs.patch` (a pause hook, a cause print, and a wait-until-delay>0 loop before the settled assert). `run.sh` has the loop.

Output (5 runs each, abridged):

    pause 0:    last-step delay 50ms causes [src/app.rs:2309, 2326, 2347]   test result: ok
    pause 1200: last-step delay 0ns  ...  panicked at tests/ui.rs:3994:5: settled   (5/5)

With the wait loop, the following steps print:

    after 0: delay 0ns   causes [app.rs:2309, 2326, 2347]
    after 1: delay 0ns   causes [app.rs:2309, hostwork.rs:298, 2326, 2347]
    after 2: delay 50ms  causes [app.rs:2309, 2326, 2347]
    test result: ok

So the zero lasts two passes (egui: a zero request sets `outstanding = 1`, the next pass starts at zero). With the landing's `ctx.request_repaint()` in `logic` (`src/app.rs`, `conversation_reads.landed`) emptied, the landing assert fails: `left: 1s right: 0ns`, so the wait loop does not weaken it.

Recommendation: wait for `delay > 0` within a deadline before the settled assert only; keep the landing assert as is.
