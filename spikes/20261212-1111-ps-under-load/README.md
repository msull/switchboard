Question: Under a loaded machine, does `ps -o pgid= -p <pid>` right after `spawn` of a `process_group(0)` child ever fail or report a group other than the child's own pid (the #565 failure)?
Answer: Not reproduced: 951,602 `ps` reads in 600 s at load average ~31 were all correct, and 30 runs of the dispatch lib suite under the same load all passed.

# `ps` reads under load

Issue #565 saw `an_adopted_orphan_is_stopped_by_its_group` fail at its
`ps_field("pgid", ..)` read once, with no panic text kept. std sets the
child's process group before `spawn` returns (`posix_spawn` with
`POSIX_SPAWN_SETPGROUP`, or `setpgid` in the child before the exec
pipe's EOF), so a wrong group is not expected; this spike looks for
either a failing `ps` or a wrong value.

`src/main.rs` spawns `sleep 30` with `process_group(0)` on N threads,
reads `pgid` and `lstart` with `ps` at once, and counts every read that
did not exit 0 with the child's pid (`pgid`) or a non-empty date
(`lstart`). It prints each bad read in full and a closing
`reads=/bad=/slowest=` line.

## Run (2026-12-12, macOS 27.2.1, 18 cores, rustc 1.99.0)

All three ran at once from the worktree root:

```sh
# load: the switchboard lib suite in a loop (65 runs, all passed)
while :; do cargo test --locked -p switchboard --lib; done
# 30 runs of the dispatch lib suite, with the #565 `ps_field` change in place
for i in $(seq 1 30); do cargo test --locked -p dispatch --lib; done
# the spike, 600 s on 8 threads
cargo run --release --manifest-path spikes/20261212-1111-ps-under-load/Cargo.toml -- 600 8
```

Load average (1 min), sampled every 15 s: mean 31.1, max 37.9 (40
samples).

- Dispatch lib suite: 30 of 30 runs passed (558 passed, 1 ignored each;
  6.5 s to 24.7 s a run).
- Spike: `reads=951602 bad=0 slowest=578.456042ms`.

## Recommendation

No retry or wait in the tests: nothing failed to retry. The tests' `ps`
read now reports `ps`'s status, stdout and stderr in every panic and
assert, so a recurrence names its cause.
