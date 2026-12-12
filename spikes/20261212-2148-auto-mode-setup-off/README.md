Question: Does `"skillOverrides": {"auto-mode-setup": "off"}` in a `--settings` file, beside the hooks, remove `/auto-mode-setup` while the hooks still report?
Answer: Yes on Claude Code 2.1.346: with the key the session no longer offers `/auto-mode-setup` and still runs its hooks; without it the command is offered; the end-of-turn offer itself was not reproduced.

# Turning off the auto mode setup offer from `--settings`

## What was run (2026-12-12, Claude Code 2.1.346)

`run.sh` in this directory, from any directory. It makes a throwaway
directory under `$HOME/code_repos` (already trusted, so no trust
dialog), writes two settings files, and launches
`claude -p --model haiku --settings <file> --output-format stream-json
--verbose --include-hook-events` with a one-turn prompt for each. The
hooks are `SessionStart`, `UserPromptSubmit` and `Stop`, each a command
appending its name to a log, in the same shape as
`hook_settings_json` (`src/adapters/hooks.rs`). The files differ only in
the `skillOverrides` entry. It deletes the directory afterwards.

## Output

```
== with
system hook_started SessionStart
system hook_response SessionStart
system hook_started UserPromptSubmit
system hook_response UserPromptSubmit
init offers auto-mode-setup: False slash commands: 69
system hook_started Stop
system hook_response Stop
result ok
SessionStart
UserPromptSubmit
Stop
== without
system hook_started SessionStart
system hook_response SessionStart
system hook_started UserPromptSubmit
system hook_response UserPromptSubmit
init offers auto-mode-setup: True slash commands: 70
system hook_started Stop
system hook_response Stop
result ok
SessionStart
UserPromptSubmit
Stop
```

"Offers" is whether `auto-mode-setup` is in the init message's
`slash_commands`. The one command that differs between the two lists is
`auto-mode-setup`. Two runs gave the same result.

## What this does not show

- The end-of-turn offer ("Teach auto mode about your environment?")
  itself was not reproduced: it needs an account past its denial
  threshold. The vendor's documentation says the one entry turns off
  both the command and the offer; that part is taken on its word.
- This is print mode. The interactive TUI reads the same `--settings`
  file, but was not driven here.
- Whether a pane already running picks up a changed `--settings` file
  was not checked.

## Recommendation

Put the entry beside `hooks` in `claude-hooks.json`. Keep the second
layer (read the pane before typing) because the offer's suppression was
not watched directly.
