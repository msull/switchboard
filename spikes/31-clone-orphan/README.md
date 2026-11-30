# Spike 31: what a killed runner leaves of its `git clone`

## Question

When the runner's pane is killed while it waits on `git clone`, does the
clone live on? What is left in the directory, what does a `git fetch` into
it do, and what does an ssh-style prompt do to a child in a process group
of its own?

## Commands

    bin/run.sh <empty work dir>

`bin/parent.rs` stands for the runner: it waits on a child with
`Command::output()`, optionally with `process_group(0)`. The remote is a
12 MiB `file://` repository whose upload-pack is held to about 1 MB/s. Panes
are on a private `switchboard-test-spike31-<pid>` tmux socket.

Measured on macOS 27.2.1, tmux 3.8, git 2.54.0, rustc 1.99.0. Not run: the
real `dispatch` binary, the app's tmux config, an ssh or https remote.
`ssh-keygen -y` stands in for an `ssh` prompt.

## Output

`output.txt`, the whole run (`$W` is the work directory).

| Case | Result |
| --- | --- |
| A same group (today's shape), `kill-session` | clone and helpers gone, directory removed |
| A own group, `kill-session` | clone lives on, ppid 1, `.git` with a `tmp_pack_*` |
| B `git fetch --prune` into that unfinished clone | exit 0; the orphan finished and checked out afterwards |
| C SIGKILL to the parent, which leads the pane | directory removed, no clone left |
| C2 SIGTERM to the parent, a shell leading the pane | clone lives on, ppid 1 |
| D SIGTERM or SIGHUP to the clone's group | directory removed |
| D SIGKILL to the clone's group | `.git` stays; a new `clone` exits 128; `fetch` exits 0 and sets `origin/HEAD`; `HEAD` has no commit, nothing is checked out, the `tmp_pack_*` stays |
| E prompt, same group | shown in the pane; waits |
| E prompt, own group | process state `T` (stopped); nothing shown in the capture |

## Recommendation

- Do not read `.git` as "clone complete": it is there from the start, a
  fetch into it succeeds, and after SIGKILL nothing was ever checked out.
- A clone moved to its own process group outlives `kill-session`. If it is
  meant to, its identity must be recorded and its completion marked by
  something a later runner can read. If not, the runner must kill the group.
- A child in its own group must not be able to prompt: a stopped process is
  alive, so a wait on it never ends.
- Today's shape did not reproduce the issue's orphan under `kill-session`. It
  did when the killed runner did not lead its pane, so handle an orphan
  whatever made it.
