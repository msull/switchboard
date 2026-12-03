# Spike 29: what opens a turn, in the hooks and in the transcript

Question: can a turn opened by a person's prompt be told from one Claude
Code opened itself, in the hook events and in the transcript, including
when a prompt arrives while a turn is running?

## What was checked (2026-11-30, Claude Code 2.1.332)

Interactive `claude --model haiku` on a private tmux socket. "Typed"
means `tmux send-keys` into the pane, which is also how Switchboard's
brief goes in. `UPS` is `UserPromptSubmit`. Every `UPS` had the same
keys as in spike 17 (no `source`, no origin); only `prompt` and
`prompt_id` tell them apart.

**A turn opened after the previous `Stop`.** Each ran `UPS`, then `Stop`.

| Opener | `UPS` prompt starts | Transcript `user` record (string content) |
|---|---|---|
| typed | the text | `origin.kind:"human"`, `promptSource:"typed"`, `turnOrigin:"human"` |
| background shell finished | `<task-notification>` | same tag first; `origin.kind:"task-notification"`, `promptSource:"system"`, `turnOrigin:"task_notification"`; no `isMeta` |
| `Monitor` event (2 events) | `<task-notification>` | as the row above |
| `ScheduleWakeup` fired (one-shot) | the cron's prompt, no tag | the bare prompt; **`isMeta:true`**, `promptSource:"system"`, `turnOrigin:"scheduled"`; no `origin` |
| `CronCreate` recurring fired (3 fires) | the cron's prompt, no tag | as the row above |
| background agent hand-back | `<agent-message from="…">` | starts `Another Claude session sent …`, not the tag; **`isMeta:true`**, `origin.kind:"peer"` (`handback:true`), `turnOrigin:"peer"` |

In the hand-back case a `<task-notification>` record for the same agent
was also written, after the reply, with `origin.kind:"task-notification"`
and **no `turnOrigin`**, behind an `isMeta` `<system-reminder>` record. No
`UPS`, `Stop` or reply followed it.

**A prompt that arrives while a turn is running.** The transcript writes
`queue-operation` rows.

| Case | `UPS` | `prompt_id` | `Stop`s | Transcript |
|---|---|---|---|---|
| notification during a foreground tool call | at delivery (20 s after enqueue) | the open turn's | one | `attachment` `queued_command`, `commandMode:"task-notification"`; no `user` record |
| notification while `AskUserQuestion` was open | at delivery, after the answer | the open turn's | one | the same |
| typed during a foreground tool call | **at enqueue** | the open turn's | one | `attachment` `queued_command`, `commandMode:"prompt"`, `origin.kind:"human"`, `humanTurn:true`; no `user` record |
| typed during a turn with no tool call | **at enqueue** | the open turn's | **two**: the open turn's, then the queued prompt's own turn 1 s later **with no `UPS` of its own** (new `prompt_id` on its `Stop`) | after the first reply, a `user` record: `promptSource:"queued"`, `turnOrigin:"human"` |

Not measured: a notification enqueued during a turn with no tool call,
an Esc interrupt, a message from another interactive session, a
`/loop`, Codex.

**`last_assistant_message`.** A turn that wrote `ALPHA before the tool.`,
ran Bash, then wrote `NO_UPDATE` had `Stop.last_assistant_message` equal
to `NO_UPDATE` alone. The earlier text is its own assistant record
(`stop_reason:"tool_use"`).

**Does haiku comply?** The rule was given in a typed prompt, not in an
instructions file. Notification and monitor turns whose prompt carried
the rule: 4 of 4 replied exactly `NO_UPDATE`. The scheduled turns
replied in prose, including two that said only that nothing had changed.
A small sample, and not the base text.

## Result

- `UPS` has no origin field. The prefix test is right for notifications,
  monitor events and hand-backs; a fired cron needs the crons snapshot.
- The transcript says what opened a turn: `turnOrigin` on the `user`
  record. Wake and hand-back records are `isMeta`, so a parser that skips
  `isMeta` records appends their reply to the turn before.
- A prompt delivered mid-turn opens no turn in either source (it is an
  `attachment`), except a queued prompt that outlasts a turn with no
  tool call. That one's turn has no `UPS`: eligibility for silence has to
  be set by an injected prompt and dropped at `Stop`, never inferred from
  the absence of a typed one.
- A typed prompt's `UPS` inside an open turn means the person is waiting,
  either for this reply or for the next.

## Running it

Spends about 20 haiku-class turns. From this directory, with `$S` a
private scratch directory. `run.sh` passes `--strict-mcp-config`: without
it the session has the user's MCP servers, and a first run's cron prompt
(`check the queue`) led the model to call read-only tools on one.
The commands below are a condensed form of the two sessions that were
run, with shorter prompt wording; they have not been replayed as written.

```sh
bin/run.sh "$S"        # prints the throwaway cwd as $W
t() { tmux -L switchboard-test-spike29 "$@"; }
send() { t send-keys -t s -l "$1"; sleep 1; t send-keys -t s Enter; }
send 'Standing rule: when a turn is opened by something other than me typing and there is nothing new, reply with exactly NO_UPDATE. Now: use Bash with run_in_background true to run: sleep 15; echo done. Say "started" and end your turn without waiting.'   # wait 45 s
send 'Do two Bash calls: first, with run_in_background true: sleep 5; echo bg. Second, in the foreground: ping -c 25 127.0.0.1 . Then reply finished.'   # wait 55 s
send 'Run in the foreground with Bash: ping -c 26 127.0.0.1 . Then reply finished.'; sleep 10; send 'also say mango'   # wait 45 s
send 'Use ScheduleWakeup to wake yourself in 60 seconds with the prompt: check the build. Then end your turn.'   # wait 150 s
send 'Use the Agent tool with run_in_background true, subagent_type general-purpose, prompt: run ping -c 20 127.0.0.1 then reply ok. End your turn without waiting.'   # wait 90 s
send 'Use CronCreate with cron "*/1 * * * *", recurring true, prompt: say tick. Then end your turn.'   # wait 165 s
send 'Delete every cron job, then say gone.'   # wait 20 s
send 'First write "ALPHA before the tool." then run echo hi with Bash. After the result, reply with exactly NO_UPDATE.'   # wait 25 s
send 'Use the Monitor tool with the command: touch notes.log; tail -n0 -f notes.log . End your turn. Reply exactly NO_UPDATE to every later monitor event.'; sleep 20; echo one >> "$W/notes.log"; sleep 20; echo two >> "$W/notes.log"   # wait 20 s
send 'Without using any tool, write the numbers 1 to 600 in words, one per line.'; sleep 4; send 'then say papaya'   # wait 60 s
send 'With Bash and run_in_background true run: sleep 12; echo late. Then call AskUserQuestion: red or blue? After the answer reply answered.'; sleep 35; t send-keys -t s Enter   # wait 25 s
python3 -I bin/summ.py "$S/hooks.log"     # hooks: prompt starts, Stop text, prompt_id
python3 -I bin/shape.py "$(cut -f3 "$S/hooks.log" | jq -r '.transcript_path // empty' | head -1)"
t kill-server    # then remove the directory $W by its printed path
```

`summ.py` and `shape.py` print message text, cut short: read their output
before copying any of it here.
