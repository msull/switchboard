Question: With every slot taken, do a rerun at a bare human gate, a proceed on a held stage and a fixer at ready start an agent today?
Answer: The rerun and the fixer do (2 running of 1 slot); the proceed does not, because it only advances the stage and the next pass makes the slot test.

# Slot test bypass (#669)

Run at `13745d2d`, rustc 1.99.0, against the fake Switchboard of
`dispatch/tests/first_slice.rs` (no real session, nothing spent).
`probe.rs` is appended to a copy of that file; the tree is not touched.

```sh
./run.sh <repo checkout> <empty work dir>
```

Cases A and C set `slots = 1` with another ticket's agent holding it.
Case B sets `slots = 0`, since the held ticket itself counts today.

## Output

```
C before: ticket [] other ["investigate/root Agent"]
C fixer at ready: sessions cloned = 1
C fixer at ready: session.new sent by the answer = 0; ticket open agents = ["ready/repo Agent"]; other ticket open agents = ["investigate/root Agent"]; status = [(2, 1)]
B proceed on held stage, slots 0, pass 1: stage = 2, session.new since the answer = 0, open = []
B proceed on held stage, slots 0, pass 2: stage = 2, session.new since the answer = 0, open = []
B proceed on held stage, slots 0, pass 3: stage = 2, session.new since the answer = 0, open = []
B proceed on held stage, slots 0, pass 4: stage = 2, session.new since the answer = 0, open = []
B control, slots back to 2, one pass: session.new since the answer = 1, open = ["polish/repo Agent"]
A before: ticket [] other ["investigate/root Agent"]
A rerun at bare human gate, one pass: session.new sent by the answer = 1; ticket open agents = ["implement/repo Agent"]; other ticket open agents = ["investigate/root Agent"]; status = [(2, 1)]
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 704 filtered out; finished in 0.99s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 708 filtered out; finished in 0.18s
```

`status` is `(running, slots)`. The last result line is the control,
`an_answer_waiting_for_a_slot_is_withdrawn_by_an_unslotted_park`: an
answer at a counted stage with nothing open does wait. In C the fixer is
a cloned session, so it shows in the clone count, not in `session.new`.

## Recommendation

A slot test made only in `step_one`, on the stage before the step, is not
enough: make it where the agent is started (send-back and the pull-request
remedies). Turn A, B and C into `first_slice.rs` tests with the expected
waiting behaviour.
