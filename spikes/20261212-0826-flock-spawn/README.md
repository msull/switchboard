Question: Can a process spawned on another thread keep a dropped store's `flock` held long enough that the restarted app comes up locked?
Answer: Yes: 2 of 2000 restarts through the real startup path read `Locked` (and the wrong card state) while other threads spawned processes, and none did once the store unlocked before closing.

# A spawned child holds a dropped `flock`

Measured 2026-12-12 on macOS 27.2.1, 18 cores, rustc 1.99.0, tmux 3.8,
tree at `9d7e32a`.

## The lock alone

`sh run.sh` (`flock_spawn.rs`), output in `flock-output.txt`:

```
no-spawner                   spawners=0 unlock=false busy=0/20000
posix_spawn-close-only       spawners=4 unlock=false busy=73/20000
posix_spawn-unlock-first     spawners=4 unlock=true busy=0/20000
fork-close-only              spawners=4 unlock=false busy=16/20000
fork-unlock-first            spawners=4 unlock=true busy=0/20000
```

## The real startup path

In a copy of the tree: `instrument.diff` (print a failed load) and
`restart_under_spawn.rs` appended to `tests/gate.rs`; the fixed side also
has `unlock.diff`.

```sh
cargo test --locked --test gate -- --ignored spike_restart_under_spawn --nocapture
```

| Side | `SPIKE load failed: Locked` | Restarts reading the wrong state |
| --- | --- | --- |
| before (`amp-before.txt`) | 2 | 2/2000 |
| with `unlock.diff` (`amp-after.txt`) | 0 | 0/2000 |

## The gate file as it is

`gate-loop.sh` ran the whole file repeatedly on both sides at once and was
stopped early. `missing_transcript_is_not_resumable` did not fail: at
least 69 runs before, 13 after (`gate-before.txt`, `gate-after.txt`). The
only failures, on both sides, were `restart_reattaches_to_live_sessions`
timing out on its pane marker (issue #428), which the unlock does not
change.

## Recommendation

Unlock in `JsonStore`'s `Drop`, as `dispatch/src/store.rs` does for its
own `Lock`. It also covers `lock_is_exclusive_across_stores` (issue #501).
A 200-run loop of the whole gate file should count failures by test name,
since #428 can fail it for an unrelated reason.
