# Spike 28: hook order when a Claude Code pane is replaced, and on `/clear`

**Question.** After `tmux kill-session` (`Effect::Kill`) and an immediate
launch with a new `--session-id`, does the old process still run
`SessionEnd`, with which id and reason, and when against the new
`SessionStart`? On `/clear`, which events run, with which ids?

**Setup.** Claude Code 2.1.332, tmux 3.8, macOS (Darwin 27.2), socket
`switchboard-test-spike28`, hooks by `--settings` with `timeout: 5` (as
`hook_settings_json`), a throwaway directory under `$HOME/code_repos`,
`--model haiku`. No prompt is sent, so there is no model call. `/clear` is
typed with `send-keys` into the spike's own pane. Run with a clean
environment, so nothing is inherited from an agent's own session:

```sh
env -i HOME="$HOME" USER="$USER" PATH="$PATH" TERM=xterm-256color LANG=en_US.UTF-8 sh ./run.sh
```

## Results (out.txt)

Times in ms from `kill-session` being issued. The shell's own stamps cost
about 40 ms each (a `python3` start), so the "returned" and "spawned" marks
are upper bounds.

| Trial | kill returned | replacement spawned | old `SessionEnd` | new `SessionStart` |
|---|---|---|---|---|
| 1 | 40 | 79 | 115 | 260 |
| 2 | 39 | 78 | 113 | 267 |
| 3 | 40 | 79 | 114 | 262 |

- The old process ran `SessionEnd` in all three, `reason=other`, with the
  **old** id, after the replacement had been spawned.
- It came before the new `SessionStart` in all three. The two are separate
  processes, so this is a measured margin (about 150 ms, idle sessions), not
  a guarantee.
- `/clear` (once): `SessionEnd reason=clear` with the **pre-clear** id, then
  75 ms later `SessionStart source=clear` with a **new** id.

## Recommendation

Treat the replaced process's `SessionEnd` as certain on a Restart, and do not
let a guard against it expire when the new `SessionStart` arrives. A real
`/clear` needs no rebind from its `SessionEnd`: that carries the id the record
already holds, and the new id comes on `SessionStart`. Not measured: a kill in
the middle of a turn or with background tasks, discard, `/resume`.

The run leaves a transcript folder for its throwaway directory under
`~/.claude/projects/`.
