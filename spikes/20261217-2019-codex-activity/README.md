Question: Which signal identifies a running Codex turn, an unanswered approval or question, and a finished turn without changing the owner's configuration?
Answer: Codex CLI 0.177.4 sent all three states in OSC 7501 on its terminal, including the reason while a prompt was open. Use the existing raw pane log for display and keep the quiet-pane rule when the signal is missing.

# Codex activity, issue #651

## Measurement

On Linux I ran the actual interactive Codex CLI under a pseudo-terminal
with `TERM=tmux-256color`, a simulated tmux environment, and a temporary
home. A loopback server supplied scripted model responses. No account,
owner configuration, private rollout, or paid model was involved. The
probe uses read-only mode, proposes an edit inside a temporary directory
and cancels its own prompts with Escape. The question case enables the
CLI's experimental default-mode user-input feature.

I held both prompts for 22 seconds, beyond Switchboard's 20-second
quiet threshold. The terminal reported these transitions, in order.

| Case | Root states | Rollout while blocked |
| --- | --- | --- |
| Patch approval | idle → working → blocked (permission) → working → idle | Started, settings, user message and a raw tool call |
| Structured question | idle → working → blocked (question) → working → idle | Same event types and a raw tool call |
| Ordinary answer | idle → working → done | Ends with task_complete |
| Adding three inline hooks | A separate blocked permission with id startup/hooks | No turn yet |

Both cancelled prompts ended with `turn_aborted`. Neither had an
`event_msg` for an outstanding approval or unanswered question. A tool
call can run without needing an answer. A question mark in an ordinary
assistant reply is also insufficient evidence of a blocking dialog.

The measured root frames start with ESC followed by `]7501;`, have a
payload such as `state=blocked:app=codex:kind=question`, and end with
ESC followed by a backslash. They are invisible in rendered pane text.
The standalone Rust decoder handled both prompt traces, the finished
turn and the startup hook review. It retains at most one partial frame
and emits only state changes. Its tests cover split frames, scoped
clears, long gaps, malformed input, other applications and plain text.

This host disallows Unix sockets. I checked the bytes from the CLI's
PTY and the Switchboard pipe implementation separately. The actual
tmux pipe, macOS and the owner's installed app still need a smoke test.

## Other sources

- `codex --help` lists `-c` for per-launch configuration overrides
  (deprecated), and `codex features list` shows hooks stable and enabled.
  Passing `hooks.UserPromptSubmit`, `hooks.PermissionRequest` and
  `hooks.Stop` inline triggered an interactive hook trust review before
  the first turn. No trust bypass was used. PermissionRequest runs
  before approval and does not cover general interactive questions.
- A per-launch `-c notify=[...]` worked, but the event type was always
  `agent-turn-complete`. In this test it had already fired while each
  prompt was waiting. The ordinary turn produced two callbacks.
  We should leave the owner's notification command alone.
- Rollouts give useful turn boundaries, including aborts, but have no
  reliable prompt-open state in these trials. An unterminated turn in
  an old rollout can outlive its process.
- The default title blinked “Action Required” for both cases. A title
  set to `app-name`, `run-state` and `session-id` still said Working
  during the approval. Title contents and animation are configurable.
- The CLI bundled with this workspace (0.172.0-alpha.2) also emitted
  a blocked question. Its response to the scripted patch did not open
  an approval. Detect the signal, avoid a version cutoff.

## Proposed integration

1. Observe only running Codex panes on the host read worker, including
   sessions outside the selected set. Read the raw bytes already saved
   by `TmuxHost::pipe_to` before escape stripping. No second pipe, title
   override, injected hooks, or change to the launch command.
2. Scope each cursor to the current host and pane PID. The log appends
   across launches. Record the start offset for each spawn and never
   replay another process's last status. Handle a lost pipe, an
   unreadable or replaced file, a host generation change, and an
   unverified launch boundary by dropping the observation. Bound work
   per poll, preserve split frames, and retain a known state across
   quiet polls. During reattachment resume only from a verified boundary.
3. Keep a transient observation separate from the saved record's hook
   activity. Map working to Working, blocked to Waiting on you with a
   fixed reason, and idle, done or error to Idle while the pane lives.
   A clear removes the observation. Startup dialogs have their own id
   and clear independently. Unknown or missing sources leave today's
   quiet-pane rule intact. Liveness wins and explicit asks and Dispatch
   decisions keep their existing precedence.
4. Route through `card_state`, `waiting_reason`, and `counts_as_waiting`
   so the existing desktop, waiting list, remote session views and
   revision fingerprints agree. Test transitions without any save.
   Terminal bytes can be imitated. They must never authorize a write,
   answer an approval, deliver a message, or complete a workflow.

## Reproduce

Run from this directory with Python 3, pexpect, Rust, and Codex CLI
0.177.4 on PATH. Each case gets a new home. Only event names and
status fields are printed.

```sh
codex --version
codex --help
codex features list
for case in done approval question hooks; do
    python3 probe.py --hold 22 "$case"
done
rustc --edition 2024 --test status.rs -o /tmp/sb-status-tests
/tmp/sb-status-tests
rustc --edition 2024 status.rs -o /tmp/sb-status
printf '\033]7501;state=working:app=codex\033\\\033]7501;state=blocked:app=codex:kind=question\033\\' | /tmp/sb-status
```

## References

- [Terminal state writer and clear records, rust-v0.177.4](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/tui/src/terminal_program_status.rs)
- [Selection of blocked, working and completed states](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/tui/src/chatwidget/status_surfaces.rs)
- [Terminal support checks](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/tui/src/terminal_capabilities.rs)
- [Rollout persistence policy](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/rollout/src/policy.rs)
- [Hooks and trust](https://developers.openai.com/codex/hooks/)
- [Notification command](https://developers.openai.com/codex/config-advanced/)
