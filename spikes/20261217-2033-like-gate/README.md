Question: Does a ticket test with `like` on an agent stage and on a gate-only stage, per lane, fail with "no checks command" before the fix and pass once `start_gate` resolves through `command_gate`?
Answer: Yes: both fail with "no checks command for context repo" at 170cda5e, and both start `make check` with the one-line change.

# `like` on agent and gate-only stages (#622)

## Run

`run.sh <repo checkout> <empty work dir>` copies 170cda5e into the work
dir, appends `tests.rs` to `dispatch/tests/first_slice.rs`, runs the two
tests, applies `fix.py`, and runs them again. The checkout is not
touched.

```sh
./run.sh "$HOME/<checkout>" "$(mktemp -d)"
```

## Output (filtered)

```
== before
test spike_like_agent_stage ... gate_only=false state=Failed { reason: "no checks command for context repo" } argv=None
  left: None
 right: Some(["make", "check"])
test spike_like_gate_only_stage ... gate_only=true state=Failed { reason: "no checks command for context repo" } argv=None
  left: None
 right: Some(["make", "check"])
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 689 filtered out
== after
test spike_like_agent_stage ... gate_only=false state=Running argv=Some(["make", "check"])
test spike_like_gate_only_stage ... gate_only=true state=Running argv=Some(["make", "check"])
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 689 filtered out
```

## Not covered

One lane (`repo`) with fake git. The path that restarts checks lost with a
runner restart was not run.

## Recommendation

Resolve the gate in `start_gate` with `p.command_gate(stage)`. `tests.rs`
can seed the real tests.
