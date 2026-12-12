Question: Are keys sent to a tmux pane before zsh shows its first prompt lost, or only run late?
Answer: Only late: with startup files sleeping 8 s the command still ran (7.66 s after Enter), and 540 sends from 18 fresh servers at a time never lost or delayed one past 0.025 s.

# Keys typed before the first prompt

tmux 3.8, zsh 5.9, macOS 27.2, 18 CPUs, load average 8 to 12. Private
sockets `switchboard-test-facts428-*`, killed on exit. Not run inside
Dispatch's `sandbox-exec` confinement, and not under the full suite.

## Commands

```sh
./run.sh            # output.txt: one slow-rc case, five with the user's own rc
./burst.sh 18 30    # burst-output.txt
```

`run.sh` sends the test's line with `send-keys -H`, waits 300 ms, sends CR,
then polls `capture-pane` every 25 ms for up to 60 s.

## Output

```
tmux 3.8
zsh 5.9 (arm64-apple-darwin26.0)
23:59  up 7 days,  8:19, 1 user, load averages: 11.84 10.44 11.70
== 1. rc sleeps 8 s, keys typed before the first prompt
default-shell: /bin/zsh  default-command: ''
right after new-session: pane_current_command=sleep ps args=-zsh
slow: new-session 0.017 s; marker after Enter: 7.659 s
--- pane
echo GATE_MAR""KER_E7E4904F0AB84744A4371CF272A11E72
user@HOST T % echo GATE_MAR""KER_E7E4904F0AB84744A4371CF272A11E72
GATE_MARKER_E7E4904F0AB84744A4371CF272A11E72
user@HOST T %
---
== 2. the user's own startup files, five times
own1: new-session 0.019 s; marker after Enter: 0.028 s
own2: new-session 0.019 s; marker after Enter: 0.029 s
own3: new-session 0.016 s; marker after Enter: 0.025 s
own4: new-session 0.015 s; marker after Enter: 0.030 s
own5: new-session 0.018 s; marker after Enter: 0.027 s
parallel=18 rounds=30
 0:00  up 7 days,  8:21, 1 user, load averages: 7.81 9.53 11.26
 0:00  up 7 days,  8:21, 1 user, load averages: 10.10 9.95 11.37
seen=     540 never=0
p50=0.007s
p90=0.011s
p99=0.021s
p100=0.025s
```

In the slow case the pane shows the typed line twice (the tty's echo, then
the line editor's) and then the marker once, so the test's quoting still
keeps a typed line from matching.

## Recommendation

A longer deadline on the marker wait is enough for a slow shell start. The
real 5 s failures did not reproduce here, so have the failure print the pane
and any `capture-pane` error, which tells a late shell from a lost line.
