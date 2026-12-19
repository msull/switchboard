Question: Which of git's stalled-transfer settings, and which ssh options, end a fetch whose server accepts the connection and never answers, and do TERM then KILL on git's process group stop its helpers and leave the clone fetchable?
Answer: https: `http.lowSpeedLimit`/`http.lowSpeedTime` end a stalled plain-http request at the time set (3 s) but not a stalled TLS handshake; ssh: only `ServerAliveInterval`+`ServerAliveCountMax` and `ConnectTimeout` together cover every stall measured, and a TLS handshake stall and a fake `ssh` that sleeps need the wall-clock cap; a process group holds every helper and a signalled fetch leaves the clone fetchable.

# Fetch stall spike

git 2.54.0 (Apple Git-157), OpenSSH_10.5p1, macOS, 2026-12-18. Scripts here; outputs in `*.out`.

- `run.sh` / `run.out`: A–E, a listener (`silent.py`) that accepts and never answers.
- `run2.sh` / `run2.out`: F–J, an ssh listener that sends its banner and goes silent (`banner.py`); a stale ref lock; a fake `ssh` that sleeps.
- `run3.sh` / `run3.out`: K, https (TLS) against the silent listener.
- `kill.sh` / `kill.out`: a fetch of 6 MB from a throttled smart-HTTP server (`slowhttp.py`) started as leader of its own group (`setpgrp`), signalled mid-download with TERM, then with KILL (separate runs); the next fetch from a fast server.

Results (seconds are wall clock, 20 s or 25 s watchdog):

| | setting | result |
|---|---|---|
| A | https, none | hangs (watchdog) |
| B, B2 | `http.lowSpeedLimit=1000`, `http.lowSpeedTime=3`, as `-c` or `GIT_HTTP_LOW_SPEED_*` | exit 128 at 3 s, "Operation too slow" |
| C | ssh, none | hangs |
| D | ssh `ServerAliveInterval=2 ServerAliveCountMax=2` only, no banner ever sent | hangs |
| E | ssh `ConnectTimeout=3` only, no banner | exit 128 at 3 s, "timed out during banner exchange" |
| F | banner sent then silence, `ServerAlive` 2×2 only | exit 128 at 4 s |
| G | banner sent then silence, `ConnectTimeout=3` only | hangs (watchdog), although the man page says the handshake is covered |
| I | banner then silence, both | exit 128 at 4 s |
| J | fake `ssh` that sleeps | hangs; no option is read |
| K | https (TLS) with the handshake never answered, lowSpeed 1000/3 | hangs (20 s watchdog): lowSpeed does not cover a stalled TLS handshake |
| H | stale `refs/remotes/o/main.lock` | next fetch exit 1, "Unable to create ... File exists" |

`kill.out`: the group held four processes (`git fetch`, `git remote-http`, `git-remote-http`, `git unpack-objects`), all with the leader's pgid; none called `setsid`. After TERM and after KILL the group was gone within the first 50 ms poll, no `*.lock` and no `tmp_pack_*` was left (none existed mid-download either), and the next fetch exited 0. The download phase holds no lock; a lock exists only for the moments of the ref update, which this run did not hit (H shows what a leftover one does).

Recommendation: send both ssh option sets and https lowSpeed as early ends, and treat the wall-clock cap as the only guaranteed end (TLS handshake, fake ssh), TERM the group first, KILL after a grace, wait for the group.
