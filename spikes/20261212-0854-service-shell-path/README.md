Question: What does a Dispatch service's `$SHELL -lc 'exec "$@"' dispatch-service env ...` launch read, print and exit with when a tool is only set up in `.zshrc` or is missing, does the `fnm env --shell bash` line work outside bash, and what does it need under a write sandbox?
Answer: zsh reads `.zshenv`, `.zprofile` and `.zlogin` but not `.zshrc`; a missing command is reported by `env` (`env: <cmd>: No such file or directory`, exit 127), a missing command under `sandbox-exec` exits 71, and the fnm output evaluates under bash, zsh, sh and dash but needs `fnm` itself on `PATH`, and under a write sandbox it needs `fnm_multishells` writable with its parent already there, else it complains and the command after `&&` still runs.

# Service shell and PATH

macOS 27.2.1, zsh 5.9, bash 3.2.57, tmux 3.8, fnm 1.39.0 (Homebrew).
`HOME` is a temporary directory whose startup files each append their
name to `SEEN`, so nothing from a real account is read.

## Command

```sh
sh run.sh
```

## Output

```
== 1. the service's argv: startup files read
/bin/zsh SEEN= zshenv zprofile zlogin
/bin/bash SEEN= profile
== 2. the service's argv with a missing command
env: nosuchcmd: No such file or directory
/bin/zsh exit=127
env: nosuchcmd: No such file or directory
/bin/bash exit=127
env: nosuchcmd: No such file or directory
/bin/dash exit=127
== 3. PATH order after a login shell (path_helper)
/usr/local/bin:/System/Cryptexes/App/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin:/var/run/com.apple.security.cryptexd/codex.system/bootstrap/usr/local/bin:/var/run/com.apple.security.cryptexd/codex.system/bootstrap/usr/bin:/var/run/com.apple.security.cryptexd/codex.system/bootstrap/usr/appleinternal/bin:/pkg/env/global/bin:/Library/Apple/usr/bin:/opt/homebrew/bin
== 4. fnm env --shell bash evaluated by other shells
bash ok
zsh ok
sh ok
dash ok
-- same line with fnm itself not on PATH
bash: fnm: command not found
reached the command, exit of eval=0
exit=0
== 5. a missing command under sandbox-exec (a confined gate)
sandbox-exec: execvp() of 'nosuchcmd' failed: No such file or directory
sandbox-exec exit=71
under the reporting sh exit=71
== 6. SHELL inside a pane of a private tmux server
server started with SHELL=/bin/bash: pane SHELL=/bin/bash
server started with no SHELL: pane SHELL=/bin/zsh
== 7. fnm env under a seatbelt profile that denies writes (a confined command)
-- folder not listed, parent missing
error: Can't create the symlink for multishells at "T/home/.local/state/fnm_multishells/N". Maybe there are some issues with permissions for the directory? No such file or directory (os error 2)
reached the command
-- folder listed, parent missing
error: Can't create the symlink for multishells at "T/home/.local/state/fnm_multishells/N". Maybe there are some issues with permissions for the directory? No such file or directory (os error 2)
reached the command
-- folder not listed, parent present
error: Can't create the symlink for multishells at "T/home/.local/state/fnm_multishells/N". Maybe there are some issues with permissions for the directory? No such file or directory (os error 2)
reached the command
-- folder listed, parent present
reached the command
== 8. where fnm env writes its link
export FNM_MULTISHELL_PATH="T/home/.local/state/fnm_multishells/N"
-- created in a new HOME:
fnm_multishells
export FNM_MULTISHELL_PATH="T/xdg-state/fnm_multishells/N"
export FNM_MULTISHELL_PATH="T/xdg-runtime/fnm_multishells/N"
```

## Recommendation

For the guide: name the message `env: <cmd>: No such file or directory`
and exit 127 for a service. A version-manager line inside `bash -c`
works only when the manager's own binary is already on `PATH`; an `eval`
of a failed `$(...)` succeeds, so the command after `&&` still runs.
Exit 127 does not cover a confined gate whose first word is missing
(71 from `sandbox-exec`). Under `confine`, list `~/.local/state/fnm_multishells`
as `writable` and create its parent first; `fnm env` run once outside the
sandbox does.

Not covered: fish (not installed), nvm (not installed), the real
runner's `PATH`, and an end-to-end Dispatch ticket.
