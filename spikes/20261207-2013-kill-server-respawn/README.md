Question: After `tmux kill-server`, does an immediate spawn with the app's argv reach a new server, and are the old panes' processes gone by then?
Answer: Yes with no client or a responsive one (140 of 140, new pid), but a client that does not answer holds the old server and every spawn fails "server exited unexpectedly", and a pane process that is slow to exit or ignores SIGHUP outlives the new spawn.

# Spike: kill-server, then respawn

**Setup.** tmux 3.8, macOS 27.2.1, a `switchboard-test-spike463-<pid>`
socket, its own config (`remain-on-exit on`), a minimal environment. The
spawn is `start-server ; source-file -` with the `new-session` line on
stdin, as `src/adapters/tmux.rs` does it. No agent is run.

```sh
python3 -I run.py     # output in out.txt
python3 -I stuck.py   # output in stuck.txt
```

## Results

| Case | Immediate respawn | new `#{pid}` |
|---|---|---|
| no client, 1 pane (100) | 100 ok | 100 |
| no client, 30 panes (20) | 20 ok | 20 |
| attached client, 30 panes (20) | 20 ok | 20 |
| attached client under SIGSTOP, 3 panes (5) | 5 failed, "server exited unexpectedly" | n/a |

- `kill-server` returned in at most 43 ms, with exit 0 in every case.
- With the stopped client, the old server pid was still alive at +0, +2 and
  +7 s, and `list-sessions` and the spawn both answered "server exited
  unexpectedly". By +22 s it was gone and the spawn worked. (The last line
  of `stuck.txt`, `rc=1`, is only the duplicate session name.)
- A pane process that handles SIGHUP and takes 1.5 s to exit was still
  alive when the respawn had returned (41 ms), and gone at 1575 ms. It
  received SIGHUP only, no SIGTERM.
- A pane under `trap "" HUP` was still alive afterwards.

## Recommendation

Do not take `kill-server` returning, or a "server exited unexpectedly"
answer, as the server being gone: `is_no_server` matches that message while
the old server still lives. Read the server's pid before the kill and wait,
off the frame thread or bounded, until that process has exited (or the
answer is "no server running"), and report a failure if it does not. Not
measured: a real Ghostty window, an agent mid-turn, tmux 3.2 to 3.7.
