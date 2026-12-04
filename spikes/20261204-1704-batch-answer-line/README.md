Question: does a Claude Code standing agent, given the new base text, carry out the line the items card types for several answers, `d1 file, d2 no, d3 file`, answering each item in order in one turn with one report?
Answer: yes, once, on haiku (Claude Code 2.1.336): one turn closed D1 with done, dropped D2 and closed D3 with done, in that order, and wrote one report; an agent started before the base-text change, with the old text, was not run.

# Spike 20261204-1704-batch-answer-line: a line of several item answers

## How it was checked (2026-12-04, Claude Code 2.1.336, Haiku)

`tests/live.rs` `batch_answer_live`, the `#[ignore]`d test that stays
in the tree:

```sh
cargo test --locked --test live -- --ignored batch_answer_live --nocapture
```

It makes a throwaway directory under `$HOME/code_repos` (already
trusted), writes `CLAUDE.md` from `core::standing::base_instructions`
for Claude Code with the helper path, `notes.md` saying D1 to D3 are
open questions where `file` means close with done and `no` or `skip`
means drop, and empty `handoff.md` and `ledger.md`. A stub
`switchboard-item` logs its arguments, prints a fixed `list` with all
three marked `ANSWERED ..., not yet carried out` (as after a board
Send, which records the answers before typing), and refuses `answer`
with "already recorded as tapped". The pane is an interactive
`claude --model haiku --allowedTools "Bash(<abs>/switchboard-item:*)"`
in a private `switchboard-test-*` tmux server, with the batch line as
its first prompt. Cost: well under a cent; 23 s wall time.

## What the agent did

Helper calls, in order:

```
list
done D1 --note Owner answered file; closed per notes.md convention
drop D2 --note Owner answered no; rotation not done
done D3 --note Owner answered file; closed per notes.md convention
list
list --open
```

One turn ("Worked for 15s"), one report listing the three outcomes. It
did not call `answer`: `list` already showed each answer recorded, which
the base text allows ("unless the tool says it is already recorded").
No permission prompt appeared.

The report also said `list --open` still showed the items open. That is
the stub, whose `list` is fixed; the real helper's list reflects the
closes.

## Not measured

- An agent running the old base text (started before this change). The
  design text assumes it needs a Restart to learn the line of several.
- A line naming an item whose state moved since the Send, and Codex.
- More than one run; one pass on haiku is evidence, not a rate.
