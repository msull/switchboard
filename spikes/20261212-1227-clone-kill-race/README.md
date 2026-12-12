Question: Does removing a clone's job directory right after `kill -KILL` of its process group race with the dying `git`, and does waiting for the group to be gone close it?
Answer: Yes: the removal fails with ENOTEMPTY because `git clone` is still creating `repo/.git/config`, both after a STOP and on a running clone, and none of the runs that first waited for `kill -0 -<pgid>` to fail did.

# Clone kill race (issue #568)

macOS 27.2, 18 cores, rustc 1.99.0, git 2.54.0 (Apple Git-157), 2026-12-12.

## Std-only reproduction (`main.rs`)

`MODES="..." ./run.sh <iterations per worker> <workers> <busy shells>` builds it
and runs each mode with the STOP (or, for `running`, the KILL) 0 ms and up to
40 ms after spawn. It stops only the busy shells it started.

`./run.sh 200 8 24` (`now` = the stopped branch before the fix (`28a58321`), `wait` = wait first):

```
== mode=now stop_delay<=0ms
runs=1600 remove_failed=0 ... member_not_T_before_kill=272 stop_lost=296
== mode=now stop_delay<=40ms
runs=1600 remove_failed=2 group_alive_at_failure=0 member_not_T_before_kill=41 retry_after_gone_failed=0 stop_lost=11
  left: .../repo, .../repo/.git, .../repo/.git/config   (both failures)
  Os { code: 66, kind: DirectoryNotEmpty }
== mode=wait stop_delay<=0ms
runs=1600 remove_failed=0 ... stop_lost=427 wait_us_median=2349 wait_us_max=51439
== mode=wait stop_delay<=40ms
runs=1600 remove_failed=0 ... stop_lost=14 wait_us_median=2156 wait_us_max=219862
```

`MODES="running running-wait" ./run.sh 100 8 0` (no STOP: `start_clone`'s
failure branch):

```
== mode=running stop_delay<=0ms      runs=800 remove_failed=1
== mode=running stop_delay<=40ms     runs=800 remove_failed=6
== mode=running-wait stop_delay<=0ms  runs=800 remove_failed=0 wait_us_median=5674 wait_us_max=25709
== mode=running-wait stop_delay<=40ms runs=800 remove_failed=0 wait_us_median=3846 wait_us_max=36802
```

## The real test

`loop.sh <test binary> <runs>` loops
`git::tests::a_clone_stopped_on_a_prompt_is_killed_and_fails`, 8 at a time.
`instrument.patch` (apply to a copy of the tree) makes a failed removal print
the group before the KILL, after it, and what is left.

- Unpatched binary, 400 runs, load about 36-43: 1 failure, the issue's message
  `remove <temp>/clones/p` at the `terminal prompt` assertion.
- Patched, no wait, load about 47: 0 of 1600.
- Patched, no wait, load about 47 falling to 20: 15 of 2400. All 15:
  `Directory not empty (os error 66)`, left `repo/.git/config` (with its two
  parents, so `job.json` was already gone), every member `T` before the KILL,
  4 with `git` still alive (state `U`) after the failure, and a second removal
  once the group was gone succeeded 15 of 15.

The rate varies a lot from batch to batch, so compare only runs made back to
back under the same load.

## Also seen

A `kill -STOP` sent right after spawn is sometimes lost: no member shows `T`
1 s later (`stop_lost`), and in a first run that did not resend it the group
ran on for 10 minutes. Cause not looked into. `main.rs` resends it.

## Recommendation

Before removing the job directory of a killed group, poll `kill -0 -<pgid>`
with a short deadline (measured maximum 220 ms under load), in both the stopped
branch and `start_clone`'s failure branch; try the removal even when the
deadline passes.
