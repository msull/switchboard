Question: does `--allowedTools "Bash(<abs>/switchboard-item:*)"` let an agent run that helper by absolute path with no permission prompt, and does it combine with an `--allowedTools` flag already in the owner's launch flags?
Answer: yes to both: with no rule the call is denied; with the helper rule alone, after an owner's `Read` flag, and after an owner's comma list (`Read,Bash(ls:*)`) given as a separate flag, the helper ran and nothing was denied (flags given more than once accumulate); an interactive pane and a chained command were not measured.

# Spike 20261204-0135-item-helper-allow: a helper's allow rule in a standing launch's flags

Not measured: an interactive pane (the `-p` mode denies what would
prompt, and reports it in `permission_denials`), and a command that
chains the helper with another.

## How it was checked (2026-12-03, Claude Code 2.1.336)

`run.sh`: a stub `switchboard-item` (prints `item-ok <args>`) in a throwaway
directory under `$HOME/code_repos`; four one-turn `claude -p --model haiku
--output-format json` runs, the prompt on stdin (a variadic
`--allowedTools` swallows a trailing positional prompt). Cost: about
$0.01 in all.

```sh
./run.sh
```

## Output (`output.txt`)

```
== no rule                  denials: [".../bin/switchboard-item open D1 --title x"]  "The command didn't run ... requires approval"
== helper rule only         denials: []  "The command ran and printed: item-ok open D1 --title x"
== owner flag then helper flag               denials: []  ran
== owner flag has comma list, helper separate denials: []  ran
```

## Recommendation

Append the helper's `--allowedTools "Bash(<abs>/switchboard-item:*)"` as its
own pair of argv items after the owner's `launch_flags`; never merge it into
the owner's value. The base text must teach the plain command
`<abs>/switchboard-item ...` (no `cd`, pipe or `&&`; a chained command is a
different command string and is not covered, per the permissions docs).
