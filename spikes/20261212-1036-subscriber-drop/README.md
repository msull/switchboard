Question: Why does the overflowed-subscriber test in `tests/remote.rs` fail now and then, and is either failure a server fault?
Answer: Its unpaced producer can drop the subscriber that is reading, and neither failure is a server fault: dropped alone, the slow one never overflows and its stream ends in 15 s of silence on a `changed` (reproduced on macOS with the fast writer delayed 5 ms); dropped along with the slow one, the count is 0 (read from the code, not reproduced).

The count of 0 is the same overflow reaching both: the setup loop never
looks at the count, and one round queues about 150 events, so both can
fall 256 behind before the test looks.

On macOS, from the repository root:

```sh
dir=$(mktemp -d)
git archive 66d79318 | tar -x -C "$dir"
python3 -I spikes/20261212-1036-subscriber-drop/probe.py "$dir"
cd "$dir" && PROBE_FAST_DELAY_MS=5 cargo test --locked --test remote an_overflowed -- --nocapture
```

The test passes, and the `PROBE result` line carries the report.

For a Linux container, where no result was recorded:

```sh
sh run-linux.sh <checkout> <rust image>
```

`run-linux.sh` archives the checkout's `HEAD` into the container and runs
`inside.sh` there, which applies `probe.py` and runs the test alone, under
load, pinned to one CPU, with the whole `remote` binary, and with the fast
subscriber's writer delayed 5 ms per event (`PROBE_FAST_DELAY_MS=5`).
`probe.py` patches the test as it stood at `66d79318`, so it needs a
checkout of that commit; on a later tree its exact-match substitutions
fail.

The probe replaces the test's assertions with a report of which
subscriber was dropped (`count_after_loop`), how many rounds ran, and how
the slow subscriber's stream ended. With the 5 ms delay it showed, 3 of 3
on macOS, the fast subscriber dropped first: the count after the loop was
1, so the old assertion passed, the slow one never overflowed, and its
stream ended in 15 s of silence on a `changed`.
