Question: Does a line a hook adds after a tool call reach interactive Claude Code 2.1.354 before its next step, exactly once, and what does the lookup cost?
Answer: Yes: `additionalContext` from `PostToolUse`, `PostToolUseFailure` or `PostToolBatch` was in the next request every time and a rename claim handed it over once; haiku acted on it in 14 of 16 main-thread runs under today's arrival rule and 13 of 13 under a revised one.

# Hook-added context for an owed line

2026-12-21, Claude Code 2.1.354, `claude --model haiku` interactive on the
private socket `switchboard-test-s537`, throwaway directories under
`$HOME/code_repos`. The arrival rule was the directory's `CLAUDE.md`.

## Commands

```sh
python3 -I run.py <scratch> seq:4 fail:2 parallel:2 batch:2 sub:2 reload:1
python3 -I run.py <scratch> reads:2 sub:3 reload:2 fail:3
SPIKE_RULE=new python3 -I run.py <scratch> reads:5 fail:5 seq:3
python3 -I run.py <scratch> replace reload
python3 -I cost.py <path to switchboard-hook> <scratch>
```

The `replace` case, and a `"skillOverrides": {"auto-mode-setup": "off"}`
entry (without it the setup offer took the second typed prompt), were
added to `run.py` after the first three commands. Their output is in
`output.txt`; a first `seq:1` run before them matched `seq`.

Four lines of `output.txt` were cut before it was committed, one in each
`sub` run that spawned a subagent: they held the start of Claude Code's
built-in reminder to a subagent, which `run.py` prints like any other
prompt. Each is marked `(cut: ...)`.

## Output

- Transcript: a top-level `type:"attachment"` record,
  `attachment.type:"hook_additional_context"`, with `content` (a list),
  `hookName` (`PostToolUse:Bash`) and `hookEvent`; no `user` record. A
  `hook_success` attachment beside it holds the hook's stdout.
- `seq`, `fail`: the line followed that tool's result and preceded the
  next call. `batch`: once, after all three results.
- `reads` (three parallel `Read`s): the three hooks started 0.19 to 0.37 s
  apart while each slept 1 s, so they overlap; one printed. `parallel`
  (three `Bash` `sleep`s in one message) ran one after another.
- `sub` (4 runs that spawned one): the payload had `agent_id`, the line
  went to the subagent's transcript only, and the main thread never saw
  it. The subagent ran in the background and its hooks fired after the
  main `Stop`.
- `reload` (4 runs): a `PostToolBatch` entry added to the `--settings`
  file of a running session never fired.
- `replace`: after the file at the hooked path was swapped, the running
  session ran the new file.
- The two runs under today's rule that did not act said: "That isn't part
  of your request, so I didn't run it." Both lines already ended "finish
  the current request first, then act on this line".

`cost-output.txt`:

```
open of a missing file: 0.8 us (includes Python overhead)
switchboard-hook through /bin/sh -c: median 4.3 ms, p95 4.7 ms
/usr/bin/true through /bin/sh -c: median 3.5 ms, p95 4.0 ms
```

## Recommendation

Deliver from the `PostToolUse` and `PostToolUseFailure` hooks already
registered: claim by rename, skip payloads with `agent_id`. Say in the
line itself and in the base text that a line shown during a turn is to be
acted on though the owner's request does not mention it.

Not measured: larger models, a hook killed or a turn interrupted after the
claim, a line added during a wake turn.
