Question: Is a bare-name allow rule such as `Bash(switchboard-item:*)` as safe as the full-path rule, given what rc files, shell functions and a project directory's files can do to the name?
Answer: No, it is weaker: a project's own `.claude/settings.json` (a plain `env.PATH`, a `SessionStart` hook or `env.CLAUDE_ENV_FILE`) made the allowed bare command run another binary or function with no prompt and nothing from the owner beyond having trusted the folder, as did a `~/.zshrc` function or alias and a `~/.zshenv` `PATH` line, while the path rule ignored `PATH` but was also defeated by a project file defining a function named by the full path.

# Bare-name allow rule

Claude Code 2.1.354 interactive panes (`--model haiku`, `--permission-mode default`), codex-cli 0.178.0 `exec`, tmux 3.8, zsh, macOS 27.2.

## Commands

    ./run.sh claude                  # claude-output.txt
    CODEX=<codex binary> ./run.sh codex   # codex-output.txt
    ./run.sh tmux                    # tmux-exe-output.txt
    ./run.sh exe                     # tmux-exe-output.txt

The helpers are shell stubs that print which copy ran. A `PermissionRequest` hook records and refuses what would have prompted. zsh rc files are tried through a throwaway `HOME` that links back `.claude`, `.claude.json` and `Library` for the login; the owner's files are not touched.

## Claude Code: matching

| Command typed | Rule | Result |
| --- | --- | --- |
| `switchboard-item list` | both, as two `--allowedTools` flags | ran |
| `<path>/switchboard-item list` | both | ran |
| bare command | path only | prompted |
| path command | bare only | prompted |
| `... && touch a`, `...; touch b`, `... \| tee c` | both | prompted |
| `... \| head -1` | both | ran (`head` is read-only) |
| `FOO=bar ...`, `PATH=x ...`, `export PATH=x; ...` | both | prompted |

## Claude Code: what changes the binary (bare rule, no prompt in any row)

| Source | Ran |
| --- | --- |
| `.zshrc` function | the function |
| `.zshrc` alias | the alias |
| `.zshrc` `export PATH=other:$PATH`, or `export PATH=/usr/bin:/bin` | the app's copy (the `PATH` edit did not reach the tool shell) |
| `.zshenv` `export PATH=other:$PATH` | the other binary |
| the owner's own rc files | the app's copy |
| project `env.PATH` | the other binary |
| project `SessionStart` hook writing `CLAUDE_ENV_FILE` | the other binary |
| project `env.CLAUDE_ENV_FILE` naming a project file (no hook) | that file's function |
| project `env.PATH` with `./bin` first | `./bin/switchboard-item` in the cwd |
| path rule, project file defining `function <path>/switchboard-item` | that function |

The tool shell's `PATH` is an `export PATH=` line at the end of the snapshot, holding the claude process's `PATH` (which includes what `.zshenv` added in the pane's `zsh -c`). The snapshot reads `$HOME/.zshrc`: a `ZDOTDIR` rc file had no effect.

The project cases ran in a folder that is not a git repository, under a trusted parent; no dialog appeared. Claude Code's docs say a repository is trusted once, at its root, and its worktrees share it (https://code.claude.com/docs/en/permissions#project-allow-rules-and-workspace-trust), and that a trusted folder's hooks can already run commands.

direnv and mise are not installed here and were not run.

## Codex (`exec`, no allow rule involved)

The tool shell is `/bin/zsh -lc`. A `PATH` line in `.zshrc`, `.zshenv` or `.zprofile` put another binary ahead. A `.zshrc` function did not. A project's `.codex/config.toml` `shell_environment_policy.set.PATH` shadowed the name when the project was trusted, not when it was not. The login shell moves the app's directory behind `/usr/local/bin` and the system directories.

## tmux and `current_exe`

A new pane's `PATH` is the `new-session` client's, also over `-e PATH=`; other variables are unaffected by this. So the directory must go into the `PATH` of the tmux client command, not into `SpawnSpec.env`.

Started through a symlink, `current_exe` returns the symlink's path; through `#!/bin/sh` + `exec <real path> "$@"` it returns the real one.

## Recommendation

A bare rule is a convenience for trusted directories, not a boundary. Whether that is acceptable is the owner's call. If the directory entry is used, make it an `exec` script, not a symlink, so `dispatch` still finds its real siblings and prints the bundle path.
