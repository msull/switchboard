Question: Can each test server's tmux socket live inside the test's own temp folder, so it goes with the folder, within macOS's socket path limit?
Answer: Yes with `-S <tempdir>/<name>` (not with `TMUX_TMPDIR`, which overflows 104 bytes for the harness names), and the guard then needs no wait; tmux 3.8 never removes a socket file when a server exits.

# Socket in the test's temp folder

macOS 27.2, tmux 3.8. `bash run.sh` (private sockets under one `mktemp`
folder, removed on exit; the real tmux directory is not touched). Full
output in `output.txt`.

| Section | Result |
| --- | --- |
| 1 exit paths | the socket file stays after `kill-server`, last session killed, SIGTERM and SIGKILL |
| 2 client messages | stale file: `no server running on …`; no file: `error connecting … (No such file or directory)`; regular file: `error connecting … (Socket operation on non-socket)`; a stopped server makes the probe wait |
| 3 `-S` in a temp folder | 61-byte path; 100 runs of `kill-server` then `rm -rf` with no wait, no failure |
| 4 limit | 103 bytes binds, 104 fails `File name too long` |
| 6 cost | `kill-server` median 8.8 ms, with a wait for the pid 10.3 ms (another run: 5.6 and 9.8) |
| 7 `TMUX_TMPDIR` | a tempfile folder plus `tmux-501/switchboard-test-gate-99999-10` is too long |
| 8 full accept queue | a live but stopped server with 128 pending connects answers the probe `no server running` |
| 9 probe cost | 1000 stale sockets in 8.3 s |

## Recommendation

Give each harness a socket path inside its temp folder, passed with `-S`,
keeping the `switchboard-test-` file name. No removal step and no wait.
The cleanup script unlinks only on `no server running on`.
