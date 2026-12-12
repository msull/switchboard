Question: Does `a_killed_clone_is_started_again_by_a_new_runner_and_fails_its_own` still fail under load after #568's fix, and what is it waiting on when it does?
Answer: Yes (11 of 4800 runs): the test sends `kill -TERM` before git's upload-pack is running, the gated `upload-pack.sh` outlives the signal and keeps the group alive past 60 s, and waiting for `asked` before each kill gave 0 failures in 12800 runs against 21 in 12800 without.

# Killed clone loop (issue #585)

macOS 27.2.1, 18 cores, rustc 1.99.0, git 2.54.0 (Apple Git-157), 2026-12-12,
tree `00b23c97` (includes `536e6f45`, #568's fix).

## Commands

From the root of a checkout of `00b23c97` (a later tree has the fix, so
`instrument.patch` does not apply): `sh <this dir>/run.sh <work dir>`, where
`<this dir>` is the path of this directory in a checkout of the branch that holds
it, not in the `00b23c97` one. It builds outside
the tree and runs `loop.sh <test binary> <runs> <out dir>` three times: 8 runs
of the one test at a time, busy shells adjusted to hold the load near `TARGET`,
`RUST_BACKTRACE=1`, the log of every non-passing run kept. `loop.sh` stops its
own busy shells. The measured load overshoots `TARGET` (the 1-minute average
lags and the machine had other work):

```
run1: load1 min 26 max 56 mean 45 (TARGET 30)
run2: load1 min 26 max 48 mean 33 (TARGET 30)
run3: load1 min 35 max 71 mean 52 (TARGET 48)
```

`instrument.patch` changes the test only: with `RACE_WAIT=1` (even-numbered
runs) it waits for `asked` before each `kill_term`; in both modes it removes
`asked` before the second clone and, on a panic, prints what is left in each
group. Run1 was made with an earlier `loop.sh` that differed only in the
`RACE_WAIT` line, 20 starting busy shells and a floor of 4.

## Output

| Batch | Binary | Runs | Failed |
| --- | --- | --- | --- |
| run1 | unpatched | 4800 | 11: 7 `never: the group is gone` (git.rs:6068), 4 `never: the owner reports it` (git.rs:6081) |
| run2 | patched | 4800 no wait + 4800 wait | 3 no wait, 0 wait |
| run3 | patched | 8000 no wait + 8000 wait | 18 no wait, 0 wait |

No run of the 30400 failed any other way: no `unwrap` on an `Err`, no `TERM
takes the wrapper too`, no `no exit status` mismatch, no job or directory left.

All 21 patched failures left the same thing in the group, the wrapper and git
gone and the upload-pack script reparented to pid 1:

```
RACE member 57376     1 57334 S  01:00 /bin/sh <tmp>/upload-pack.sh <tmp>/origin
RACE member 16133 57376 57334 S  00:00 (sleep)
```

Every panic is in `failures-run1.txt`, `failures-run2.txt` and
`failures-run3.txt` (patched line numbers 6087 and 6104 are the tree's 6068 and
6081); `sample-group-not-gone.log` is one whole log.

The script was not running git's side at the instant of the kill, so how it
missed the signal is not observed. XNU's group kill signals a list of members
taken first (`pgrp_iterate`, `bsd/kern/kern_proc.c`), so a child forked after
the list is taken gets nothing, which fits.

## Recommendation

Test-only fix in `dispatch/src/git.rs`: `until(.., || g.asked.exists())` before
both `kill_term` calls, with `std::fs::remove_file(&g.asked)` before the second
`ensure` (the file from the first clone is still there, so the second wait would
otherwise pass at once). Leave `ensure_clone` alone: where the test waited on a
survivor, `ensure` answered `Waiting` for a group that had a live member, which
is correct, and no removal failed.
