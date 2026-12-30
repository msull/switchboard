# Switchboard

## Status

Design draft, 2026-09-05. Revised the same day to put persistence at the
center, then again after Spike 0 and an external review, which added the
durable store contract, the trust boundary, the host lifecycle (agents
always inside tmux, Ghostty attaches), reconcile-on-start, and the
Milestone 1 gate.

## The problem

A good workspace takes real effort to set up: named agent sessions
mid-task, a dev server, a few shells in the right directories. Those get
revisited weeks or a month later. Today they live in terminal
multiplexers, and a reboot, an app update, or a crash loses all of it.
Finding, previewing, and opening the files a session is working on means
leaving for Finder or an editor. And nothing shows, across every project,
which agents are waiting for a decision.

Switchboard is a tool with persistence as the first design constraint, a
file browser beside the sessions, and one view over all of them.

Prior art: Cmux (a macOS multiplexer on embedded Ghostty, aimed at agent
sessions) has the per-project workspace and side-by-side sessions, and
recent versions have grown some session restore. It is GPL and its control
socket is closed to outside processes by default. Switchboard does not
integrate with or embed it; it is a reference for what the session side
should feel like, nothing more.

## The core idea: workspaces are data, processes are a cache

Nothing survives a reboot except what is on disk. So a workspace is never
"a set of running processes." It is a **description** on disk of what
should be running, plus everything needed to bring each piece back:

- for a shell: its directory and environment profile;
- for a command or service: its command line, directory, env profile;
- for an agent session: all of the above plus the agent's own **resume
  handle** (Claude Code's session id, for example), the name you gave it,
  and your notes about where it was;
- for every session: the scrollback, on disk, so what happened is
  readable even when nothing is running.

Running processes are a cache of that description. Switchboard starts
them on demand, reattaches to them if they are still alive, and writes
enough back to the description (last seen, exit code, updated resume
handle) that the next start picks up where the last left off. Quitting
Switchboard, restarting it, or rebooting the machine changes only whether
the cache is warm.

This is the discipline the whole app follows: every feature asks "what is
the on-disk record, and how is it rehydrated?" before "what does the pane
look like?"

## Priorities, in order

1. **A workspace comes back.** After quit, crash, update, or reboot, every
   project shows its sessions by name with a one-click return. Agent
   sessions resume their conversation where the agent supports it and
   for as long as the agent's own retention keeps it. Everything else
   about a month-old workspace, names, notes, directories, scrollback,
   is as usable as this morning's.
2. **Fast to the file.** Open a project, find a file, read it, open it
   elsewhere: seconds, keyboard-driven.
3. **One place for the running things.** What is running, in which
   project, since when, is it healthy.
4. **Stay out of the way.** Switchboard organizes; it does not wrap or
   reinvent the agents, editors, or shells. If the native tool is better
   at something, hand off to it.
5. **Portable core.** The workspace model and session registry do not
   depend on egui, so a CLI or another front end can reuse them.

## Concepts

### Project

- `name`, `root` (absolute path), optional `notes` (Markdown), optional
  tags for grouping (client, personal, code).
- Concrete projects: one per client; one each for Prompt Box and
  Switchboard; one for the PTA role; one for Cub Scouts.
- **Layout kinds**, detected rather than declared: `root` is itself a git
  repo, or `root` contains repos in subdirectories with notes and tooling
  beside them. Both are shown the same way; git decorations attach to
  whichever directories are repos.
- All records, the project list and every workspace record, live in
  Switchboard's private data directory (see "Durable store"). Nothing is
  read from, or written to, the project directory in Milestone 1. A
  later, optional, committed `project.json` for shareable commands is
  described under "Trust boundary" and is never executed without
  approval. Records are plain JSON, readable and hand-editable, so a
  broken app never locks the user out of their own workspace.

### Workspace record

One per project, the durable heart of the app. Contains the list of
sessions with, per session:

- `id` (Switchboard's own, stable, never reused), `name`, `kind` (agent,
  command, service, shell), `cwd`, `env profile`, `created`, `last seen`,
  `notes`;
- what to run: for launches Switchboard composes itself (agents), a
  structured `argv`; for user-authored commands and services, the command
  string plus the shell that runs it, stored as written;
- `host` (the tmux session or pane id while one exists; cleared when the
  pane is gone);
- `resume` (the provider's handle: Claude Code session UUID, Codex rollout
  id, or nothing) plus the provider's `transcript` path as last seen, so
  availability can be checked without searching. The three ids are
  distinct and never conflated: record id for Switchboard, host id for
  the process, resume id for the agent;
- `autostart` for services, honored only when the record is trusted (see
  "Trust boundary");
- `layout` hints (card position and grouping on the board) so the view
  comes back as it was;
- `scrollback` path.

Also holds the project's pinned documents.

### Durable store

The store is the product, so its mechanics are fixed here rather than
left to the implementation:

- **Format.** JSON, one file per project record plus a global project
  index, each with a `schema_version` integer. Readers accept older
  versions and migrate forward; the app refuses to write a version it does
  not understand.
- **Location.** Private runtime state lives under the platform data
  directory (`~/Library/Application Support/Switchboard/`), file mode
  `0600`, directories `0700`. Nothing executable or secret is read from a
  project directory in Milestone 1; see "Trust boundary" for the later,
  optional shareable config.
- **Writes.** Every change: serialize to a temp file in the same
  directory, `fsync` it, rename the current file to `.bak`, rename the
  temp file into place, then `fsync` the directory. At every instant at
  least one of the current file and `.bak` is a complete, valid record.
  A crash loses at most the last change in flight.
- **Reads.** Validate on load. A truncated or unparsable file falls back
  to `.bak` with a visible notice, never silently to empty. A project
  whose root has moved is shown as *missing* with a relocate action; its
  record is never deleted automatically.
- **Single writer.** An OS-held advisory lock (`flock`) on a file under
  the data directory, released automatically when the process dies, so a
  crash never leaves a stale lock; a second instance opens read-only and
  says so. The store unlocks when it drops rather than relying on the
  close, because a child being spawned shares the open file until its
  exec (spike `20261212-0826-flock-spawn`). External edits by hand are
  supported by re-reading on a file watch and reconciling, not by
  assuming the in-memory copy is authoritative.
- **Ids.** UUIDs generated by Switchboard. Renaming, moving, or resuming
  never changes a record id.

### Session kinds

- **Agent sessions** are the reason for the app. Naming is required at
  launch. Switchboard assigns or captures the agent's resume handle and
  runs the agent inside the process host. "Return to it" is idempotent:
  if the host pane is alive (warm), it attaches a terminal to it; if not
  (cold), it starts the agent's resume command inside a new pane in the
  recorded directory, then attaches. Two clicks never make two processes
  for one record. If the agent cannot resume, the session still comes
  back with its scrollback, notes, and directory, and a fresh agent can be
  started with the notes as context.
- **Services** are long-running commands with start/stop, a health line
  (running since, exit code if it died), and a log tail. Marked
  `autostart` or not; a workspace can bring its dev server back with it.
- **Commands** are one-shot, saved per project with a name, exit code
  recorded.
- **Shells** are plain terminals in a directory.
- **Scrollback.** Every session's output is kept on disk so reading what
  happened does not depend on the process still existing. Two files per
  session, both private:
  - the **raw VT stream** from `pipe-pane`, kept for the state fallback
    and for faithful replay of the recent past. Rotated by size: stop
    `pipe-pane`, rename the file, restart `pipe-pane` on a fresh file
    (the old `cat` keeps its descriptor, so a bare rename is not enough).
    Only the newest few chunks are kept. Replay starts from a chunk
    boundary, so a chunk begins with a reset and a snapshot of the grid
    taken at rotation time (`capture-pane -e`), which is what makes a
    truncated prefix safe;
  - the **readable text**, derived incrementally in the app by feeding
    the stream through the terminal parser and appending finished lines,
    the way a scrollback buffer would. This is what the history view and
    search read, and it is not subject to the raw cap; it has its own,
    larger cap and rotation.
  Each session has a delete action that removes both. Default caps are
  an implementation choice, exposed in Settings.

### File browser and preview

- Tree of the root, lazily loaded, with a fuzzy finder across the project
  honoring `.gitignore`.
- Preview pane: rendered Markdown, syntax-highlighted text, images, a
  size-capped fallback. Read-only. The bottom half of the file side
  shows the selected file; Expand opens it full size.
- The file side is always next to a board and can be toggled next to a
  session (Files button, Cmd+B), so a file can be checked without
  leaving the terminal or the conversation.
- Actions: open in default app, open in editor, reveal in Finder, copy
  path; for directories, open a shell session there.
- Git decorations on rows: modified, untracked, branch on repo roots.

### Environment

- Env profiles per project, layered: global secrets (macOS Keychain,
  referenced by name) < project `.env` files < profile overrides.
- Sessions record which profile they use; the resolved environment is
  shown with secrets masked.
- Helpers: diff `.env` against `.env.example`; flag variables a saved
  command references but the profile does not define. Resolved
  environment values are never persisted by Switchboard; process output
  may still expose a secret in the private scrollback (see "Trust
  boundary").
- Named environment sets (built 2026-10-06; see "Environment sets"
  below) hold credentials that never enter a pane: a session, its
  project or the Dispatch runner is granted sets, and
  `switchboard-env exec -- <command>` puts their variables in that one
  child's environment, resolved over `env.resolve`.

### Trust boundary

Switchboard executes commands from records, so where records come from
matters. A record that arrived via `git clone` or a branch checkout must
never run anything on its own.

- **Milestone 1: private state only.** Records live under Application
  Support and are written only by Switchboard on this machine. Nothing in
  a project directory is executed or even parsed as configuration.
- **Shareable config (built 2026-09-08).** A committed
  `<root>/.switchboard/project.json` carries command and service
  definitions with the variable names they expect (never values). It
  never carries transcripts, secrets, or live-session state. Its contents
  are shown, not run, until the user approves each entry; approval
  records a hash of the entry on the record, and any change or new entry
  requires approval again. Autostart from shared config is never honored
  without that approval. The file is capped at 64 KiB and refused when
  it is a symlink; the README documents its schema.
- **Secrets** come from the Keychain and from `.env` files the user
  already owns; Switchboard writes them nowhere else. They leave the app
  only as `new-session -e` written to the tmux client's stdin
  (`start-server ; source-file -`, spike 18), or as the `env.resolve`
  reply on the owner-only `control.sock` to `switchboard-env`, which
  puts them in its child's environment and nowhere else. Neither is a
  command line, so no value reaches the client's argv or the server's,
  which keeps the argv of the client that started it. `env.resolve`
  answers only the holder of a record's launch token
  (`SWITCHBOARD_RECORD_TOKEN`, new at every spawn, its SHA-256 on the
  record). The same token gates `session.ask`, which marks only its
  holder's own record as asking the owner something. The token and the
  values of variables flagged secret reach the pane's process, and the
  same stdin script then removes them from the tmux session environment
  (`set-environment -r`) and keeps the `new-session` line out of tmux's
  message log (`message-limit 0`), so tmux does not hand them to
  another client of its socket (spike `20261217-2336-token-scrub`).
  The one other way a secret's surroundings leave the app is as
  redacted text on the remote port: a paired device reads a pane's
  screen with every value Switchboard holds for the project replaced
  by its name, and Dispatch's ticket text (the list, a ticket's
  summary and body, its events, and every text file of an attempt, the
  checks log included) with every value of the runner's, each attempt
  session's and every project's grants replaced the same way, since no
  ticket names the project it runs in; that over-masks rather than
  leaks. The match is literal: a value in an encoded form, or one a
  `set -x` trace writes differently (a value holding `'`, `\` or a
  newline), can pass, and a value the app never held is not found. The
  port's key and tokens never reach a record or a log. The port refuses
  a dotenv file by its name on every route that reads a file by name
  (`file.read` and its watch, a session's diff, a ticket's text and
  image files): `.env` and `.env.*`, compared ignoring ASCII case and
  the characters some Mac file systems ignore in a name, with a diff
  and a ticket file refused by the resolved path too, and a diff
  answering one file only. Transcripts, pane text and run output are
  not read by file name: the mask alone covers them, so they can show
  what an agent or a command printed.
  The writes (`env.set.upsert`, `env.secret.store`, `env.grant`) are
  accepted only inside a five-minute setup window the owner opens from
  the app's Settings window. A session is given sets over the control
  socket only by the Dispatch runner, which proves itself on
  `session.new` and `session.clone` with its record id and launch
  token, and only sets already granted to the runner; any other
  request naming sets is refused whole, with the set and the grant
  command in the error. The proof stops a socket client that holds no
  runner credentials; it does not stop a same-user process that obtains
  the runner's environment and presents its token with the runner's
  record id (spike `20261217-2336-token-scrub`: a non-platform
  process's environment is visible to the same user). What a
  child prints reaches the agent's tool result and the provider's
  transcript: the owner accepts that by granting a set. Scrollback can
  contain secrets that a process printed; it is stored privately, capped,
  rotatable, and deletable, and the UI says so. Agent transcripts stay
  where the provider keeps them; Switchboard reads them and never edits
  one. The one write is cloning a session, which puts a *new* transcript
  (a prefix of the original under a fresh id, owner-readable only)
  beside the original; spike 7 has the mechanism.

  Keeping the launch token and the secret-flagged values off the tmux
  server is all that the removal does. Processes of the same user are
  not walled off from each other: one can type into another pane, read
  some programs' environment (`ps -E` shows some and not others), or
  set a tmux hook before a spawn and read the values as the session
  starts. A window or split opened by hand inside a session gets
  neither the token nor the secrets, so `switchboard-env` and
  `switchboard-ask` do not work there. `.env` values and variables not
  flagged secret stay readable in the session environment, and a
  removed name is still listed there, as `-NAME`, without its value.

## How it looks

**Workspace switcher.** One project is active at a time. Switching is a
single keystroke or click: a strip or palette of projects, most recent
first, with a dot showing whether anything in it is running or waiting.

**The board.** The active workspace is a board of cards, not a tree of
tabs. Two kinds of card:

- **Session cards**, one per shell, agent, command, or service. Each shows
  the name, kind, directory, how long it has been running or since it was
  last seen, and a state derived from what the process is doing:
  *waiting on you* (the agent asked a question or stopped for approval),
  *working*, *idle at a prompt*, *exited* (with the exit code), or *not
  running* (the record exists, click to bring it back). The last line or
  two of output as a caption. Clicking a card opens the session; a
  keystroke gets back to the board.
- **Document cards** for pinned files: the design doc, a to-do list, a
  client brief. Click opens the preview; a modifier opens the default
  app. Any file in the browser can be pinned with one action.

Cards can be dragged into an order and grouped; the arrangement is part
of the workspace record and comes back with it. "Waiting on you" cards
sort or highlight first so the board is also a to-do list of agents that
need attention.

**The switchboard.** Above all workspaces sits the view the app is named
for: every session across every project that is running, waiting, or
recently exited, as one list of cards grouped by project and sorted with
*waiting on you* first. It is the morning start page and the "what did I
leave running" check before shutting the laptop. Clicking a card switches
to that workspace and opens the session. The dock badge counts the
sessions waiting on you.

**The session view.** The terminal for one session, with its metadata in
a sidebar (notes, env profile, resume handle, scrollback link). Never a
dead end: the board is one keystroke away, and the next waiting session
is one more.

**The file side.** The tree, finder, and preview from the concepts above
live in a panel next to the board, so pinning a document or opening a
shell in a directory is a drag or a click away.

## Spike 0: resumability first, rendering second

The spike exists to prove the core idea against the real agents before
any UI is built. Questions, in order:

1. **Can Claude Code sessions be captured and resumed reliably?** Confirm
   the exact mechanism: whether a session id can be assigned at launch or
   must be discovered from `~/.claude/projects/` after the fact, whether
   `--resume` works from a different terminal weeks later, and what state
   (permissions, working directory) it needs. Repeat for any other agent
   in use (Codex, etc.).
2. **What survives an app restart without a reboot, and is it worth
   keeping?** A tmux server keeps processes alive across Switchboard
   restarts. That is a nice warm cache, but it must not become the
   persistence mechanism, since it dies on reboot. Decide whether tmux is
   the process host (also giving reattach for free) or whether Switchboard
   owns PTYs directly and accepts that processes die with it.
3. **How is "waiting on you" detected?** The board depends on knowing a
   session's state without reading the screen. Candidates: Claude Code's
   hooks (a `Notification` or `Stop` hook can write a marker file or hit a
   local socket), its transcript files, the terminal bell, or as a last
   resort an idle-output heuristic. Find the cheapest signal that is
   right nearly always, per agent.
4. **How is a terminal shown?** Only after 1 to 3. Options: hand off to
   Ghostty or Cmux with a jump-to button; render tmux control mode panes
   in egui; or own PTYs with `alacritty_terminal` and an egui view
   (evaluate the `egui_term` crate first). Measure whether an
   egui-rendered terminal handles a full-screen TUI (a coding agent,
   `vim`) acceptably.

Deliverable (as planned; the actual spikes landed as four directories
under `spikes/`, see `spikes/README.md`): a README recording the mechanisms
that actually work, and a recommendation for the process host and the
terminal view. Likely shape: tmux as the warm cache and process host,
agents resumed through their own commands, terminal shown either in
Ghostty via hand-off or in egui depending on what question 3 finds.

## Spike 0 results (2026-09-05)

Four spikes ran in parallel; see `spikes/README.md` and each directory for
evidence. The decisions:

1. **Claude Code resume: solved.** Switchboard generates a UUID, stores it
   in the workspace record, then launches `claude --session-id <uuid>
   --name <name>` in the project directory. Return-to runs `claude --resume
   <uuid>` in the recorded cwd (resume works from any cwd but costs ~7x
   more elsewhere). Live status is also readable from
   `~/.claude/sessions/<pid>.json`. Codex has `codex resume <uuid>` but no
   launch-time id, so its id must be discovered from the rollout file it
   creates, and that file records only cwd, not anything Switchboard
   injects. Two Codex launches in the same cwd at the same time are
   therefore indistinguishable by file alone. **Rule:** Codex launches are
   serialized per machine: a launch waits until the previous Codex
   launch's rollout file has appeared and been bound (the spike measured
   this in seconds), with a timeout that marks the record *id unknown*
   rather than guessing. A focused follow-up spike may find a
   deterministic pid-to-rollout mapping (for example via the process's
   open files) and lift the serialization.
   **Retention:** Claude Code prunes transcripts after `cleanupPeriodDays`
   (default 30). Switchboard does not copy or back up agent transcripts;
   the provider's retention is the user's choice and the limit of what
   can be resumed. Before offering a resume, Switchboard checks that the
   recorded transcript path still exists. That is a preflight, not proof:
   a resume can still fail (provider upgrade, corrupt transcript), and a
   failed resume gets the same treatment as a missing one. Either way the
   card says *not resumable*, keeps its name, notes, and scrollback, and
   offers a fresh session in the same directory. A one-time hint names
   the retention setting when the first pruned session is encountered.
2. **Process host: tmux.** One private tmux server (own socket, own config)
   hosts every session. Sessions outlive the app, a fresh process reattaches
   and reads history, `list-panes -a -F` gives liveness, pid, and exit code
   for the whole board in one ~3 ms call, and a control-mode client streams
   output for the session view. `pipe-pane -o` writes scrollback to disk
   and the raw stream carries escapes tmux strips from its own state.
   tmux 3.2 or newer is a hard requirement in Milestone 1: without it the
   app explains what to install and does not offer persistent launches.
   A `portable-pty` adapter implements the same `ProcessHost` trait for
   tests only; bundling tmux inside the app is the later answer (the spike
   showed it is feasible). Control-mode readers must be byte-oriented
   (chunks split mid-character).
3. **Session state: hooks first.** Claude Code hooks map cleanly onto the
   card states: `PermissionRequest` (also covers questions) = waiting on
   you; `UserPromptSubmit` / `PostToolUse` = working; `Stop` = idle;
   `SessionEnd` = exited. Switchboard ships a `switchboard-hook` binary
   that writes one line to a Unix socket and spools to a file when the app
   is down. Hooks are passed at launch via `--settings`, so nothing is
   written into the project. Correlation never relies on cwd: for Claude
   Code the session UUID is assigned by Switchboard and known before
   spawn; for every host pane Switchboard also injects
   `SWITCHBOARD_RECORD_ID` into the tmux environment so the hook helper
   reports the record id directly, which is how Codex and shells
   correlate. **Event delivery is append-first.** The hook helper always
   appends the event, with a wall-clock timestamp and a per-helper
   sequence, to a durable log under the private data directory; the
   socket is only a wake-up signal and carries no state. The app consumes
   the log from a checkpointed offset, so an event written just before a
   crash is replayed on the next start, and a duplicate replay is
   harmless. Each record stores the timestamp of the last event it
   applied; an older event (a spooled `Stop` arriving after a live
   `UserPromptSubmit`) is ignored, never applied out of order. The log is
   compacted by rotating it with an atomic rename once its offset is
   checkpointed. Liveness from tmux still overrides: a dead pane is
   *exited* whatever the last event said. Hook-free fallback for Claude Code:
   the OSC 777 notify text ("needs your permission") from the pane's raw
   stream; tmux state alone cannot tell idle from waiting. Shells get
   idle/working and exit codes from Ghostty's OSC 133 shell integration,
   which works inside tmux. Transcript tailing is the last resort.
4. **Terminal view: hand off agents, embed the rest.** Agent sessions are
   shown in Ghostty, but Ghostty never runs the agent itself: it runs
   `tmux -L <switchboard socket> attach-session -t <host id>`, launched as
   `open -na Ghostty --args --title=<record id> --working-directory=<cwd>
   -e <that attach command>`, and the window is raised later by title.
   Closing the Ghostty window detaches; the agent keeps running in tmux
   with its liveness, scrollback, hook signals, and reattach intact.
   Shells, commands, and services render inside the app with
   `egui_term` (vendored from git; builds on egui 0.37 unchanged; renders
   `top`, `vim`, and Claude Code's TUI correctly at 1-3 ms per frame).
   Two patches needed: keys are dropped unless the pointer is over the
   widget, and `TERM` must be set explicitly. Cmux was surveyed and is
   not integrated (user decision). libghostty is not usable from Rust yet.

## Architecture

Follows the template layering. Nothing below touches egui.

- `core`: project registry, workspace records, env resolution, and the
  state machine for launching, watching, reattaching, and retiring
  sessions. Actions in, effects out, clock injected. Startup is a
  **reconcile**, not a launch: records plus the host's live pane list go
  in, and out come card states (warm, cold, exited) and launch effects
  only for trusted `autostart` services. Agents are never resumed
  automatically, since a resume costs money. The reconcile is pure and
  fully unit tested.
- `ports`: `Store` (records), `FileSystem` (list, read, watch), `Git`
  (status, branch, repo discovery), `ProcessHost` (spawn with env and
  cwd, attach, signal, stream output; tmux adapter, plus a PTY adapter
  used only by tests), `Agent`
  (launch and resume command lines per agent kind), `StateSignals` (hook
  socket, raw-stream parser), `Opener` (default app, editor, Finder,
  Ghostty hand-off and raise), `SecretStore`.
- `adapters`: real implementations, each with a fake. The fake process
  host plays scripted output so UI tests never spawn anything.
- `app`: runs effects, drains worker channels, feeds results back.
- `ui`: workspace switcher, board of cards, session view, file panel.

## Milestones

0. **Resumability spike.** Done; see "Spike 0 results".
1. **Workspace records** (done, see status above). Projects, sessions as
   records on a board of cards, launch and return-to for agents via tmux
   with Ghostty attached,
   session state from hooks, and the cross-project switchboard view built
   from the same records. **Gate**, demonstrated end to end before any
   Milestone 2 work:
   - two Claude Code sessions in the same cwd map to the correct cards;
   - closing the Ghostty window detaches without killing the agent;
   - repeated "return" never duplicates an agent;
   - killing and restarting Switchboard preserves live processes and
     state;
   - a record whose provider transcript was deleted shows *not resumable*
     and offers a fresh session instead of failing;
   - a Codex session resumes from a discovered id;
   - a corrupt record recovers from `.bak` with a visible notice;
   - hook events produced while the app was down are neither lost nor
     misapplied;
   - two Codex sessions launched at the same moment in the same cwd each
     resume the correct conversation;
   - a hostile `<root>/.switchboard/project.json` with an autostart
     service is listed and never run until approved; approving, editing
     the file, and the dropped approval are exercised end to end.

   Restart the app, reboot the machine: everything remains listed, and
   agent conversations remain resumable only while the provider retains
   them. This is the product's reason to exist, so it comes before the
   file browser.
2. **Projects and files** (built 2026-09-06, see status below). Tree,
   fuzzy finder, preview, open in default app and editor, reveal in
   Finder, pinned document cards.
3. **Commands and services** (built 2026-09-06, see status below).
   Saved commands, services with start/stop, autostart, health,
   scrollback on disk.
4. **Environment** (built 2026-09-06 after Spike 5, see status below).
   Global and per-project variables, Keychain secrets, opt-in `.env`,
   masked view, `.env.example` diff.
5. **Git awareness and polish** (built 2026-09-06, see progress below).
   Decorations, sub-repo discovery, global quick-switcher, dock badge
   with waiting-session count.

## Milestone 1 status (2026-09-06)

Built overnight from the design, in five parallel work items on the
skeleton's shared types, then integrated and exercised against real
tmux, Claude Code, Codex, and Ghostty. Verified by hand on this machine:

- project and session records persist; the app was killed and restarted
  repeatedly and every session came back warm, with the reconcile
  finding the live tmux panes;
- a Claude Code session launches inside tmux, Ghostty attaches, hooks
  flow through `switchboard-hook` to the board: working, then idle after
  a one-word prompt, then *waiting on you* (orange, "1 waiting" badge,
  red project dot) when the agent asked a question;
- closing the Ghostty window (detaching) leaves the agent running with
  the same pid; "return" raises the existing window when one exists and
  opens a fresh attached one when it does not; never two processes;
- a shell session shows inside the app through the embedded terminal
  (an `egui_term` view running `tmux attach`), with output flowing in;
- a Codex session's rollout id is discovered after its first prompt and
  stored as the resume handle, including after an app restart.

Known gaps, for the next session:

- Codex has no hooks; since Milestone 2 a quiet pane reads as *idle*,
  but the raw stream fallback (OSC 777 parsing) is not implemented.
- Only Claude Code's `--settings` hooks are wired; the "hooks absent"
  transcript-tail fallback is not implemented.
- The Add-project and New-session dialogs were verified headlessly
  (kittest), not by clicking in the live app; the live app was driven
  through `SWITCHBOARD_SCRIPT`.
- Captions can contain glyphs the UI font lacks (shown as boxes).

## Milestone 2 status (2026-09-06)

Built in one unattended session after Milestone 1 was accepted. The
file side lives in a right-hand panel next to the board and the preview
it opens; the preview is its own view (`View::Document`) so Back and Esc
behave as everywhere else.

- **Tree.** Lazily read per directory through the `ignore` crate, so
  `.gitignore` (plus global excludes) and hidden entries stay out, and
  symlinks are neither followed nor listed. Refresh re-reads everything.
- **Finder.** Typing in the Find field switches the panel to fuzzy
  matches over a whole-project index built on a background thread
  (capped at 50k entries, the panel says when it stopped). Scoring favors
  segment starts, contiguous runs, and file names. Enter previews the
  first hit.
- **Preview.** Markdown through the conversation view's renderer, text
  in monospace, PNG/JPEG/GIF/WebP through egui's image loaders, and
  honest notes for binary, oversized (over 2 MB), or unreadable files.
  Reloads when the file changes on disk.
- **Hand-offs.** Open (default app), Open in editor (the `editor`
  setting: a command such as `code` or `zed`, blank for the system text
  editor), Reveal in Finder, Copy path, Pin/Unpin; all on the preview
  header and on the tree's right-click menu. A directory's menu offers
  "New shell here", which creates a shell session record in that
  directory.
- **Pinned cards** preview on click, and carry Open in app and Unpin.
- **Codex cards** no longer sit at *working* forever: an agent without
  hooks whose pane has printed nothing for 20 s reads as *idle*; output
  flips it back to *working*. Claude Code keeps using its hooks.
- **Settings** (theme, exclusive mode, editor) persist in
  `settings.json`; sessions can be renamed from their header. (Exclusive
  mode was later superseded by workspaces.)

Verified headlessly (kittest with a real temp directory: ignored
directories absent, folder open on click, preview shows the file's text,
editor and reveal hand-offs recorded, pin round trip, finder match, pinned
card open) and by hand against this repository as the project (tree,
Markdown preview of this document). Text previews use egui's built-in
highlighter (Rust, C-likes, Python, TOML; plain otherwise). Not yet done
from this milestone's list: git decorations on rows, copy-path feedback,
and drag-to-pin from the tree.

## Milestone 3 status (2026-09-06)

Most of this milestone came with Milestone 1's records: commands and
services are session kinds with a saved command line, a recorded exit
code on the card ("exited (1) since 3h"), Kill, and `pipe-pane`
scrollback on disk. Added now:

- **Restart** on the session header of a shell, command, or service:
  kills the pane if there is one and launches the record fresh; idempotent
  while the relaunch is in flight. Agents get no Restart (it would
  discard the conversation), except a standing agent's (below,
  "Standing agents"); Return covers them.
- **Autostart** checkbox on a service's header; the reconcile on start
  already launched cold autostart services.
- **Scrollback after the pane is gone.** The raw `pipe-pane` stream is
  read back with escape sequences stripped (CSI, OSC, charset escapes;
  `\r` overwrites a line): the open session shows the last 200 lines
  under "last output kept on disk", and cards get their caption from it.
  Verified by killing both the app and the tmux server and reopening the
  session. Removing a cold record deletes its scrollback file; removing a
  running one leaves the process and its file alone, as before.

Not done: the parser-fed readable history with its own cap and search,
raw-stream rotation in the running app, and a per-session "delete
scrollback" action separate from Remove.

## Milestone 4 status (2026-09-06)

Spike 5 (`spikes/05-keychain`) first: generic-password items created by
the bundle are readable by later builds signed with the same identity and
bundle identifier, without a prompt (the item ACL is identifier plus
certificate, not a build hash). Decisions taken with the user: variables
exist at two levels, global and per project; `.env` loading is opt-in
per project.

- **Layers.** Global variables (in `settings.json`), then the project's
  `.env` files when it opted in, then the project's own variables; later
  layers win. Resolution is a pure function in `core::env`; the app feeds
  it parsed files and a secret lookup.
- **Secrets.** A variable marked secret keeps only its name in the
  record; the value is a Keychain item under service
  `com.sadburger.switchboard`, account `global/NAME` or
  `project/<id>/NAME`, or `set/<name>/NAME` for an environment set. The
  adapter is tested against a throwaway keychain file, never the login
  keychain. Values reach tmux as `new-session -e` on the tmux client's
  stdin, never on any command line (spike 18), and are never logged
  (names only). A set's values reach only
  the `env.resolve` reply to `switchboard-env` and its child's
  environment.
- **Dialog.** Settings > Environment… edits the global layer; the board's
  Environment button edits the project: name/value rows with a Secret
  toggle (secret values are typed into a password field and stored on
  Save; the field never shows them back), Remove, the `.env` opt-in with
  a file list, and a "New sessions get" preview with sources, masked
  secrets behind a Reveal button, "no value stored" for a secret the
  Keychain lacks, and the names `.env.example` declares that nothing
  defines.
- Verified live: a scratch project with `.env` (`FOO`, `BAZ`), a project
  variable overriding `FOO`, a secret `BAR`; the shell session's
  environment held all three with the right precedence, and the dialog's
  preview and `.env.example` line matched.

Not done: per-session overrides (the `env_profile` field is still
unused), flagging `$VAR` references in saved commands, and a masked
environment section on the session view itself.

## Milestone 5 progress (2026-09-06)

- **Git awareness.** The board header shows each repository the project
  holds (the root, or repositories one or two directories down, so a
  clients folder works) with its branch and changed-path count; tree rows
  carry M/?/! for modified, untracked, conflicted files and a dot on
  directories with changes below them. Read through `git status` every
  5 s on a background thread while the board is on screen; nothing is
  written.
- **Quick-switcher.** Cmd+K (or the Go to button) opens a palette that
  fuzzy-matches projects and sessions you may see (exclusive mode
  applies), with each session's state; Enter opens the best hit, Esc
  closes.
- **Dock badge.** The number of sessions waiting on you sits on the Dock
  icon (AppKit `dockTile`, main thread, updated only when the count
  changes; exclusive mode hides other projects' counts too). Verified
  with an injected `PermissionRequest` hook event: card, "1 waiting", red
  project dot, and the badge all agreed.

- **Message box.** Multi-line: Enter (or Cmd+Enter) sends, Shift+Enter
  adds a line, the box grows to eight rows then scrolls. Drafts are
  kept per session, so leaving and coming back does not lose one. Files
  dropped on the window, rows dragged in from the file side, Shift+click
  on a row, the row menu's "Add path to message", and the preview
  pane's "To message" all add a path to the draft, which is the first step toward
  attachments: an agent given a path to an image or a
  document reads it itself. Copying a pasted image to a file in the
  data directory and dropping that path in is the planned next step.
- **File side next to a session.** The Files toggle in the session
  header (or Cmd+B) opens the project's tree and finder beside the
  terminal or conversation. The side's bottom half previews the
  selected file in place, on boards too; a click no longer leaves the
  view, and Expand (or Preview in the row menu) opens the full document
  view. The toggle is saved in `settings.json`, so it comes back the way
  it was left.

## Milestone 6 progress (2026-09-08)

Items are the ids in `docs/feedback-2026-09.md`.

- **A1 Interrupt.** A Stop button beside Send, and Cmd+. anywhere in a
  session view, send Escape to the pane (`AppAction::Interrupt`,
  `Effect::SendKeys`, the existing raw `ProcessHost::write`). Escape
  itself stays Back: it would also blur the message box.
- **C2 Context size.** The conversation meta line shows the tokens the
  last assistant message carried (input plus cache read and write)
  against an approximate window for the model, as `ctx 84k / 200k (42%)`.
  Only the session on screen reads its transcript, so cards do not show
  it yet.
- **B1 Wrapping.** Activity rows wrap instead of being cut at the pane
  width; tool rows keep one line but show the whole line on hover; pane
  snapshots scroll both ways, since a capture is a grid.
- **B2 Terminal size.** The private server runs with `window-size
  latest` (spike 06): a pane follows whichever client attached last, so
  the embedded terminal and a Ghostty window both see the whole pane.
  The option is re-applied on launch because the server outlives the
  app.
- **B3 Raw pane panel.** The Terminal toggle in the conversation header
  (or Cmd+T) opens the pane snapshot as a resizable panel under the
  message box, with no header row; Hide floats over its top-right
  corner, so closing it never means scrolling back to the top.
- **C1 Waiting states with a reason.** A session that waits says why
  next to its state, on the card and in the session header: "waiting on
  you: question" for `AskUserQuestion`, "permission for Bash" for a
  tool, "rate limit" (or another provider code) when the turn ended on
  an API error, "input requested" and "quota" for the matching
  notifications. `StopFailure` is its own event now instead of reading
  as idle; notification kinds are matched exactly; and a Claude Code
  pane reads as *starting* until its first hook, so a session that is
  still loading is not mistaken for one that is working. The reason is
  stored with the activity (`activity_reason`, schema v2, older files
  load with it empty). States that fire no hook are still invisible
  (pane scraping is an open question).
- **D3, D4 Definitions and approval.** `<root>/.switchboard/project.json`
  (schema in the README) is read at startup, when a project is added,
  and every 5 s by mtime. Each entry becomes a record with a `source`
  (name, content hash, env names, autostart request) that cannot run
  until approved; `approved_hash` on the record (schema v3) must equal
  the current hash, so an edit drops the approval and reverting it
  restores it. Entries removed from the file are orphaned, not deleted.
  Parsing is strict per entry and tolerant per file, so one typo yields
  one warning naming the entry. The gate test covers list, approve,
  autostart after a restart, and the dropped approval.
- **D1, D2 Run tab.** The side panel next to a board or session has two
  tabs, Files and Run (Cmd+R shows Run, opening the side beside a
  session if needed; the header's Files toggle is now "Side"). The Run
  tab lists the project's services then commands, each with its state,
  Start/Stop or Run now, Show, the command line and directory, the
  variables it asks for (marked when the project's environment does not
  define them), the approval line (Approve, Revoke, "definition changed
  since approval", "no longer in project.json" with Remove), and the
  pane's last output. A pane that exited now reads its output from
  disk like a gone pane, so a finished command's output is there in the
  session view and the Run tab instead of an empty "Not running".
- **D1, D2 Run bar and board rows.** Under the board strip and the
  session header, one button per command (▶ name) and service (• name,
  colored by state): a click runs the command, starts or stops the
  service, or shows a running command; an unapproved entry opens the Run
  tab instead. On the board, agents and shells stay cards under "Agents
  and shells" while commands and services are rows under "Commands and
  services" with Start/Stop/Run now, Show, and Remove. A running
  command shows a spinner and its latest output line next to its
  button; once it finished, the line and the exit state are on the
  button's hover.
- **Message box keeps a failed send.** The draft is cleared only after
  the pane accepted the text; a dead session or a failed write leaves it
  in the box with the error notice, ready to resend.
- **Documents scroll sideways for tables.** Prose wraps at the visible
  width as before, and a Markdown table or a wide image, which cannot
  wrap, scrolls horizontally instead of being cut off at the edge.
- **Markdown in GitHub's colors.** Documents and final responses use
  GitHub's link blue, code block grey with a hairline border, and inline
  code tint, in light and dark, set on the egui style around the viewer.
- **Not done.** Pane scraping for states that fire no hook (C1); the
  question text and choices of an `AskUserQuestion` in the summary view
  (C3); arrow keys reaching a picker in the embedded terminal (A2);
  restricting an approved command to the variables it lists; per-run
  output history; the switchboard view still shows commands and
  services as cards; the context figure on cards.

## Restyle status (2026-09-11)

The colours and the control font below were replaced on 2026-12-16: see
"Desktop decisions and settings".

The app draws with the "Broadsheet" system from the design hand-off
(`App styling help.zip`, screens 1b, 1d, 1e, 1f, and 1a's file panel):
one serif (Source Serif 4, embedded) at a real type scale, a paper
ground with cyan for interaction and magenta for *waiting on you*,
hierarchy from size and whitespace rather than frames. Everything lives
in `src/ui/theme.rs` (tokens for both themes, fonts, text styles, the
status dot, kicker, and button helpers) and the views draw only through
it.

Built:

- Left project rail replaces the top bar: brand, *All sessions* with the
  waiting count, project rows with the project's most urgent state as a
  dot, *+ Add project*, and *Go to* / *Settings* pinned at the bottom.
  Beside a session the rail lists that project's entries with *← Board*
  and *Files ⌘B* / *Terminal ⌘T*. It is resizable and draws dots and
  initials below about 120 px.
- One card widget for every entry kind, laid out in a grid that adds
  columns as the width allows; the agents grid ends in a dashed *+ New
  session* cell, commands and services have their own grid below.
  Not-running cards are outlined instead of filled. The title is the
  click target that opens the session.
- Board header (title, primary *New session*, secondary *Environment*,
  mono root path with the branch), run bar as ghost buttons with the
  service's status dot, all-sessions view with a summary line and
  *Open board →* per project (sessions only; entries stay on the board).
- Session header without a frame (title, dot and state, actions; kind,
  directory, resume handle; run bar), user turns on a cyan tint with a
  *YOU · time* kicker, activity rows unframed, answers on a surface block,
  reading width capped at 860 px, composer with a primary *Send*.
- Files panel: tab row, *Find a path…* input, tree at 13 px, preview as a
  surface block with the actions under the name. Markdown gets cyan
  links and a dark code block on both themes.
- Dialogs, the Go-to palette, the Environment dialog, and the Run tab
  restyled with the same helpers; notices and the host error are toasts
  at the top centre. Dark theme is the token inversion from the hand-off.
- The window opens filling the primary display's visible frame, by an
  explicit size rather than the system's zoomed state (which the app
  cannot bound to the GPU's surface limit), on the screen it showed
  last. The current board or session is kept in `settings.json`
  (`last_view`, written whenever the view moves) and pushed back onto
  the view stack when the store loads, if the project or record still
  exists. Restoring is only a view change: nothing is launched or
  resumed. A document preview remembers its board.

Light mode is a three-step ladder:

- A grey ground (`bg` e0dede), near-white blocks on it (`surface` f4f3f3,
  1.21:1 and 7.3 L* off the ground, at least dark's step), and white
  blocks on a pane (`raised`).
- The file side pane and the carousel panes take `pane` (`surface` in
  light, the ground in dark); `theme::on_pane` steps the blocks and
  inputs drawn inside them up to `raised`. Text editors read the `Ui`'s
  `text_edit_bg_color` rather than setting a fill, so they step too.
- Surface blocks, and the user turn, get a 1 px opaque `edge` border in
  light only; dark is unchanged, pinned by `dark_tokens_are_pinned`.
- `light_contrasts_hold` checks the floors: `text`, `n700`, `n600`,
  `accent_text` and `accent_2_text` at 4.5:1 or more on `bg`, `surface`
  and `raised` (muted `n600` is 4.94 on `bg`); the user-turn
  `accent_fill` at least 12 CIE76 ΔE from each ground, since a fill
  between two grounds 1.21:1 apart cannot be told from both by
  lightness.

Known gaps:

- The rail width is not persisted across launches (egui keeps it for the
  process); persisting it needs a settings field.
- The rail does not snap to the 56 px dot rail; it draws compact when
  dragged below 120 px.
- Card kickers show the state and age; the model line on agent cards
  only appears once the transcript has been read.
- egui has no letter-spacing per style, so kickers set it at the call
  site (`theme::kicker`); there is no keyboard-focus ring beyond egui's.
- The primary button's label (`on_accent`, white on `accent`) is 4.08:1
  in light, below AA for 13 px text; reaching 4.5 means a darker
  `accent`, which both themes share.

## Working sets status (2026-09-14)

A working set is the user's own grid of cards from any project:
sessions of every kind and files. There can be any number; each has an
id (`SetId`) and a name. They live in `views.json` in the data
directory (schema version `VIEWS_SCHEMA_VERSION`, now 11: v1 sets had no
id and get one on load; atomic write with `.bak`; a file from a newer
build is kept and never written over). An item is a target (a record
id, or a project id and a relative path) and a rectangle in grid units;
a set owns nothing, and a card whose session or project is gone is
dropped from every set on the next dispatch. The rail has a "Working
sets" section with a row per set and "+ New working set"; a set's
header has Rename (inline), Clone (a copy named "<name> copy", shown at
once), Delete (confirmed), and Arrange. A target sits on any number of
sets: the "Working sets" menu on a board card, the session header, the
file tree's menu (a submenu), and the document header lists every set
with a check where it holds the item, a click toggling it, and "New
working set with this". Adding never launches or resumes anything. The
last view remembers the set (`SavedView::Set`; the older unit variant
still reads as the first set). A session made over the control port
with `replaces` takes over the old session's pins on every hand-placed
set of its space, in place.

Built so far: the model, store, core transitions (`AddToWorkingSet`,
`RemoveFromWorkingSet`, `PlacePin`), the rail row, and the view, which
draws today's cards at the working-set sizes (a unit is 34 px, so a
board card is 7 units; sessions start at 10 by 8, commands and services
at 7 by 5, files at 10 by 10). Columns come from the window width and a
card past the right edge is reached by scrolling.

Arrange mode: the Arrange button in the header (Done to leave it)
disables the cards and shows the unit grid as dots; dragging a card
moves it and dragging its bottom-right handle resizes it, both in whole
units, with the card drawn where it would land and its outline magenta
where that overlaps another card. Release dispatches `PlacePin`, which
the core refuses on an overlap, so a bad drop snaps back. Minimum size
is 3 by 2 units.

A set can instead be chosen by a rule (2026-10-02): see "Rule sets".

Cards: an agent or shell card shows state and project, the name, the
last prompt on one line ("You: …", hover for the whole prompt), then
the last answer above a one-line send box. An agent's final response
is rendered as Markdown and scrolls, so the whole of it can be read on
the set without opening the session, and "View" in the actions row
opens it in the message dialog, rendered or raw for copying
(2026-09-24); a plain answer (an
agent's activity line while it works, or a shell's pane tail refreshed
with the captions while the set is on screen) is cut at the send box,
shows up to a screenful on hover, and opens the raw message dialog on
click. An agent card has "Terminal" at the bottom
right of its actions row: hovering it shows the pane's last 40 lines
in a code block, so the raw output is a glance away without opening the
session. On a narrow card the actions row wraps, each button moving to
the next row whole, and the extra rows take their height from the body,
so the send box and the row stay inside the card; "Terminal" sits at the
right edge when it fits on the row and otherwise wraps with the rest.
Enter in the send box dispatches `SendMessage`, which
clears the line only once the pane has it; the box is off while the
session is not running. Commands and services keep the board card. A file card shows the file inside the card,
scrolling: Markdown rendered with a Raw toggle, raw and plain text with
a Wrap/Sideways toggle, plus Open in app and Take off. Previews for
file cards are loaded per path and reloaded when the file changes.

A hand set can also hold one active document card (2026-12-09), which
shows the file a path link on a session's answer or a standing agent's
items last named: see "Active document card".

Carousel (2026-12-10). Any set, hand or rule, can be drawn as a
carousel instead of a grid (the header's Grid | Carousel switch,
`SetSetLayout`): a strip naming every card in `set_cards` order (the
shown one lit, a card that waits on the owner (`card_waits`) marked: a
session that `counts_as_waiting`, or a standing agent's items card with
a question or to-do not yet answered, while the agent exists), the shown
card at full size between two side panes, and a bar between each pane
and the card. A session card is the session's own page; a file, active
document or items card is the card the grid draws. The shown card,
each card's panes (`CardPanes`: open or closed, and a document,
another session of the set, the shown agent's edited files with a
diff, or a standing agent's items) and the two bars' places in
thousandths of the view's width are on the set (`views.json` v11; a
v10 file reads as a grid). The shown card has one writer,
`activate_card`: a click on a chip, a step (Left and Right along the
strip, at the edge nothing moves), the stick's flick and next waiting
save it; a card that left the set falls back to the first. Dispatch's
`set.sync` replaces only `items`, so the view survives its redraws. A
session is never drawn twice: the chooser does not offer the card's
own session and the core refuses it, or the other open pane's. A
session in a pane never shows the raw pane, whose flag is one for
every session view. A file link in the shown session goes to the set
(`OpenFileLink`): an open document pane takes it (left first), else an
open chooser, else a closed pane that is empty, else a closed one
holding a document (right first in each of these three), else what a
grid does. A closed pane keeping a session, items or edited files is
left alone; one whose session was removed (past the undo window) counts
as empty. Widths are one pure function
(`core::carousel::widths`, `MIN_PANE` 200, `MIN_CARD` 320, `BAR` 6): a
pane folds, its content kept, only when the card and the open panes do
not fit at their least widths, the right first; otherwise the wider
pane gives way to the card. The keys are in the README's Keys list;
the chords (Cmd+[, Cmd+], Cmd+Shift+H, L, Y) work with a text field
or terminal focused. Each pane also has a toggle at its end of the
carousel's top row that sends the same `TogglePane`, lit while the pane is open and
disabled while it is folded or while reopening it is refused
(`pane_reopen_refused`); its hover text names the chord from
`CAROUSEL_KEYS`.

Known gaps: no game controller beyond the stick's steps; no web page
pane (the Mac has no web view); the remote port and the headset do not
see the view (`SetView` has no layout field); an items card's mark is
not counted in the Dock badge, the rail or the switcher; the least
widths have not yet been seen on the owner's display.

## Clone session status (2026-09-15)

Right-clicking one of the user's own prompts in a Claude Code session's
conversation offers "Clone session". It dispatches `CloneSession { id,
before, prompt }`; the core answers with `Effect::CloneTranscript` and
nothing else, so no record exists until the copy does. The transcript
reader's `clone_before` writes the records before that prompt (the
turn numbering the reader itself uses; a stale number past the end is
an error, never the whole file) under a fresh session UUID, mode 0600,
beside the original, and returns the new handle. `TranscriptCloned`
then adds a cold record beside the source ("<name> clone", same
project, cwd, kind, and launch, next order on the board, resumable
through the new handle), shows it, and queues the prompt as that
record's draft; the shell moves queued drafts into the UI after each
dispatch (`take_primed`). Nothing is launched: opening the clone is a
Return, which resumes it as any cold agent record, and the primed
message is sent when the user says so. Codex sessions and sessions
without a transcript get a notice instead. Dev aid: `clone-session
<session> <turn>`.

Known gaps: Codex rollouts are not cloned (unverified format); a
subagent directory beside the original is not copied (the resume did
not need it in the spike); the clone's card shows no link to its source.

## Terminal on launch (2026-09-15)

Starting or resuming an agent no longer opens its Ghostty window: the
agent runs in its tmux pane and the conversation view follows the
transcript, so the window is opened only by Open (a Return on a running
session). `Settings.open_terminal_on_launch` (default off, set from the
Settings window, `open-terminal on|off` in scripts) restores the old
behaviour of attaching right after the spawn. Shells, commands, and
services are unchanged: they are embedded and never opened a window.

## Prompt Box status (2026-09-15)

Agent sessions' message box is the Prompt Box editor
(`github.com/msull/promptbox`, a git dependency pinned by revision; spike
8 has the mechanism). One `promptbox::Editor` per agent session lives in
`UiState.prompt_boxes`, made on the first draw of the session with its
own sink, save directory (the project root), and the shared key and
settings; drafts and undo history are per session and in memory only. One
`promptbox::Voice` runtime is bound to at most one session: Start
listening on a session (re)binds it, finishing another session's
utterance into that session first; the rail shows "● Listening · name"
with Stop listening while the runtime is live, whatever view is up, and
the click goes to that session. Send hands the prompt to the session's
pane (`SendMessage`) through the editor's sink; a session that is not
running refuses it and the prompt stays. A write that fails gives the
prompt back to the editor, which still shows "Prompt sent" and lists
the prompt in its recent list. The clipboard is never touched
by Send; Copy still copies.

The embedded editor is built compact (`Editor::set_compact`, #524): the
prompt over one row of controls, the rest under the row's More, the AI
row only when switched on from there (`show_ai_row`, per session and in
memory, nothing stored) or while in use. The compact layout reverses the
crate's fixed toast strip: the strip takes a row from the prompt only
while it has a line. "Session view height" has the rows.

Nothing is shared with the standalone Prompt Box app: settings are
`Settings.prompt_box` and `Settings.voice` (trigger, model, captions) in
Switchboard's `settings.json`; the `OpenAI` key is a Keychain item under
`VOICE_KEY_ACCOUNT`, read once per run and passed into every editor;
history and drafts use Prompt Box's in-memory store and vanish on exit;
tools have no folder. The one file in common is the whisper model, at
Prompt Box's own path, downloaded once by either app.

`Settings.prompt_box` (default on; the Settings window, `prompt-box on|off`
in scripts) falls back to the plain message box. Known gaps: no Dock
badge while recording (Switchboard's badge is the waiting count); the
level meter and status glyphs rely on the fallback fonts; the standalone
app's project vocabulary is not available to embedded editors; a
failed write still reads as "Prompt sent" in the editor and its recent
list, because promptbox settles a delivery when the text is queued, not
when it is written.

## Notes in the side (2026-09-16)

A session's notes are a tab of the side panel (Files, Run, Notes) rather
than a row under the session header, so the terminal or conversation
gets the full height. The tab exists only beside a session: Cmd+N, the
rail's Notes item, or the tab shows it, and a second press closes the
side as Files and Run do. A board keeps a Notes choice in settings but
draws Files. The field is the whole side; every edit goes to
`SetSessionNotes` and is saved with the record.

## Agent messages along the way (2026-09-16)

An agent often writes text between tool calls before its final answer
(findings, a plan, a status line). Each such message is its own Agent
block in the conversation, in order, with the tool calls that preceded
it folded under a count between the blocks; the first fold carries the
turn's totals. `Activity::text` holds the whole message (the line stays
the excerpt for cards and lists), and a message written in the same
assistant record as a tool call is placed before that call.

## Discard to a prompt (2026-09-16)

"Discard to here" on one of the user's messages does what Clone session
does, in place: the provider-side copy of the conversation up to that
turn becomes what the record resumes through, the message is primed
again, and a running agent is stopped because it sits on the old
conversation. The record keeps the handle it replaced in `discard`
(`Discarded { previous, before, prompt }`), so "Undo discard" in the
session header swaps it back, across restarts, until a message reaches
the pane: a message from the owner's boxes or any other writer
(`SendMessage` or `SendInput`) with a live pane clears it, and a prompt
typed in the terminal shows as a turn past the cut and hides the
button. Neither
transcript file is ever modified; the unused copy stays on disk.

## Shown folders (2026-09-16)

`show` in `.switchboard/project.json` names folders the file side lists
despite the root's `.gitignore`, for a workspace root whose sub-repos are
ignored. The core copies the list onto the project record (`shown`) when
the file is read, so the side has it without re-reading; the file index
walks each shown folder as its own tree with parent ignore files off, so
the folder's own rules still hold, and lists the folder among its
parent's children whatever the rules say.

## Config editor (2026-09-16)

The board's Config button opens `.switchboard/project.json` as text in
a dialog, with the options listed beside it and the parse result (or the
error) shown as it is typed; Save is disabled while the text does not
parse. Save dispatches `SaveProjectConfig`, the core emits
`WriteProjectConfig`, the adapter writes atomically (temp file and
rename, never through a symlink, under the size cap), and the core reads
the file again on success so entries and shown folders follow. This is
the one write into a project directory, and only on the user's click;
approvals are unchanged, so a saved entry still needs approving.

## Plan review workflow (2026-09-17, core built)

A workflow is a durable record that drives other records. The first one
automates the plan review loop the user runs by hand: a planning session
writes a plan; a fresh reviewer (Codex by default) critiques it into a
feedback file; a clone of the planning session accepts each point by
updating the plan or refutes it in a response file; the reviewer reads
both and either raises another round or declares nothing further; this
repeats until the reviewer is satisfied or a round cap is hit. The user
then reviews the final plan, has Switchboard delete the round files, and
hands the plan back to the *original* planning session, whose context
never saw the review, to enter plan mode and implement.

### Records

- `WorkflowRun` lives in the project's directory of the store beside
  its sessions: `definition`, `source` (the planning session), `plan`
  (absolute path), `planner` and `reviewer` (record ids, created by the
  run), `rounds: Vec<Round>`, `state`, `cap`, and timestamps.
  `Round { n, feedback, response, verdict, snapshot }`: the two file
  paths under the project, the reviewer's verdict (`Changes`, `None`),
  and the snapshot directory under the data dir holding copies of the
  plan, feedback, and response as they were at the end of the round.
- `state` is a small machine: `AwaitingFeedback(n)`,
  `AwaitingResponse(n)`, `Converged`, `AtCap`, `Paused(reason)`,
  `Failed(reason)`, `Finalized`, `HandedOff`. Every transition emits
  `Effect::Save`, so a restart mid-round rehydrates and keeps waiting.
- `WorkflowDefinition` is a record in the data directory, never in the
  project: the reviewer's first prompt, its per-round prompt, the
  planner's first prompt, its per-round prompt, the handoff prompt, the
  reviewer's agent kind, the round cap, and the file naming pattern.
  Prompts are templates with `{plan}`, `{feedback}`, `{response}`,
  `{round}`, and `{cap}`. A built-in definition ships with the app;
  editing one in the Definitions dialog writes a copy the user owns.
- Settings gain `workflow_round_cap` (default 4); a definition may
  override it.

The three sessions are ordinary `SessionRecord`s so every existing view
works on them. The original planner is never touched. The planner clone
is made once with the clone path (`clone_before` at the end of the
transcript) and continued each round; the reviewer is launched fresh
and continued each round. Cards show a "review" badge linking to the
run.

### Signals

Codex reports no hook events, so "the agent is done" cannot come from
`Activity`. Each prompt names the exact file the agent must write, and
the run advances when that file exists and has not changed for a settle
period (three ticks). "No feedback" is a file too: its first line is a
fixed sentence the definition states, so the verdict is a string
compare, never a judgement of prose. A missing file after the agent's
pane exits, or after a Claude Code agent stopped since it was asked
(each round keeps `feedback_asked` and `response_asked`) and its card
has read idle for `STOP_GRACE` (thirty seconds, Dispatch's
`STOP_IDLE_POLLS` wait), moves the run to `Failed` with the reason; a
resume failure moves it to `Paused`. Nothing retries on its own. Codex
has no Stop hook, so a Codex reviewer that sits idle without its file
still only gets the stall notice below; the planner is always a Claude
Code clone, so its half is always covered. A round saved before the
asked times were kept never fails on a stop (the stop may be the
previous round's). A Claude Code agent whose hooks have reported since its
pane was spawned (see Known gaps), that has
started no turn since it was asked (no typed `UserPromptSubmit` after
the ask: `SessionRecord::last_prompt_at`; an injected notification does
not show the ask was taken), whose pane runs, whose card is not on an
open turn or at a permission dialog, and that holds nothing for the
owner (the trust question, an outside wait) fails the run the same way
once `LOST_PROMPT_AFTER` (three minutes) has passed since the ask: a
dialog in the pane swallowed the prompt, and no Stop will ever come.
Codex has no hooks, so a Codex reviewer whose prompt is lost still only
gets the stall notice.

An approval prompt inside the agent (Codex asking to run `gh`, say) is
invisible the same way, and a round can sit on it for as long as nobody
looks. So a waiting run whose agent's pane has printed nothing for two
minutes (`STALL_AFTER`) is marked stalled: one notice names the agent
and the file, the agent reads as *waiting on you* in the rail and the
Dock count, and the round's word on the review page turns to "quiet,
check it". Output again lifts the mark, so a later stall is noticed
again. It is a guess from silence, so a long quiet think trips it too;
the cost is a glance. Commands the reviewer needs without asking (issue
and PR reads through `gh`) belong in Codex's own rules file as
`prefix_rule` allows, not in Switchboard.

Round files live beside the plan, because Codex's sandbox refuses
writes outside the working directory: `<plan stem>.feedback-<n>.md` and
`<plan stem>.response-<n>.md`. The agents write them, not Switchboard.
At the end of each round Switchboard copies the plan and the two files
into `<data dir>/projects/<project>/workflows/<run>/round-<n>/`, which
is what the review page reads, so the trail survives cleanup.

### Trust and money

- A run is launched by the user and thereby authorizes its own agent
  launches, bounded by the cap. This is the one exception to "agents
  are never resumed automatically", and the startup reconcile still
  never resumes anything: a run that was waiting keeps waiting for its
  file, and the next launch happens only when the file arrives.
- At the cap the run stops in `AtCap`; the page offers "Continue" for
  one more round at a time, or "Raise cap".
- Cleanup deletes only the files the run itself named and recorded on
  its rounds, after a confirmation that lists them. Nothing else in a
  project directory is deleted.
- Step 1 never guesses: the launch dialog lists markdown files the
  source session wrote, taken from its transcript, newest first (the
  newest eight, in a scroll region of fixed height), and the user
  confirms one or types a path.

### Handoff

`Finalize` moves to `Finalized` and shows the handoff panel for the
original planner with three choices: back to the planning session as
is, `/compact` first, or a fresh session in the same directory. In
every case the handoff prompt is primed as that session's message box
draft, never sent: the user reads it, edits it and presses send
(only `/compact` goes straight to the pane). Plan mode is requested in
the prompt text (the agent has a tool for it), never with a keypress.
Choosing marks `HandedOff` and shows the session the draft is in.

### UI

- Launch: "Review plan" on an agent session's header and in the
  message menu; a dialog with the plan path list, the definition, the
  reviewer kind, and the cap.
- Review page (`ui/workflow.rs`): rounds down the left with each
  verdict; the plan at that round in the middle with a diff toggle
  against the previous round; feedback and response side by side on the
  right. The note box sends the user's own feedback as one more round.
  It and its "Send my feedback" button are one block pinned under the
  header, above the columns, so a short window never pushes the button
  off the page; the box scrolls rather than grows, and Cmd+Enter in it
  sends (a blank box sends nothing). Header buttons follow the state:
  Pause, Continue, Raise cap, Finalize, Clean up, Hand off.
- Board: runs listed under their project with state; working-set cards
  for the run's sessions carry the badge.

### Actions and effects

`StartWorkflow`, `RoundFileProbed` (the probe found or settled a
file), `PauseWorkflow`, `ContinueWorkflow`, `RaiseWorkflowCap`,
`FinalizeWorkflow`, `CleanUpWorkflow`, `HandOffWorkflow`, plus results.
Effects: `ProbeRoundFile`, `SnapshotRound`, `RemoveRoundFiles`, and the
existing clone, launch, send-input, and save effects. `Tick` probes the
awaited files; the probe is the `RoundFiles` port, with a fake.

### Not a step language

Two roles and a loop are what this workflow needs, so the core gets a
concrete state machine, with prompts, cap, and naming in the
definition. A generic step language waits for the second workflow to
show what is actually shared.

### Build order

1. Model, migration, definition record with the built-in default, core
   state machine and tests with faked file signals. **Built.**
2. Round files port, adapter, fake; snapshot and cleanup effects.
   **Built** (`ports::round_files`, `adapters::round_files`).
3. Launch dialog and the review page, headless UI tests, script lines.
   **Built**: "Review plan" in a Claude Code session's header offers
   the Markdown files its transcript shows it wrote (the newest eight,
   in a scroll region of fixed height, so a long session cannot push
   the buttons off screen; an older file is typed); the page has the
   rounds at the left, the plan (with a line diff against the previous
   round's snapshot) in the middle, feedback beside response at the
   right, the note box for the user's own round, and the controls the
   state allows, with cleanup behind a confirmation that lists the
   files; the board lists the project's reviews. Dev aids:
   `review-plan`, `show-review`, `review-file`, `review-continue`,
   `review-finalize`.
4. Handoff panel: **built** as a menu on the page (as is, compact
   first, fresh session). Still to do: one real loop on a throwaway
   plan, and the definitions editor (the built-in prompts can only be
   changed by editing `settings.json` until then).

### As built (steps 1 and 2)

- The first prompt of a launch rides on the agent's command line
  (`first_prompts`, consumed by `launch_prepared`): `claude --resume
  <id> "<prompt>"` for the planner clone and `codex "<prompt>"` for a
  fresh reviewer. No key is ever sent into a pane that is still
  starting. A later round goes in as `SendInput` when the pane is
  running and rides on a resume when it is not. **Unverified:** `codex
  resume <id> "<prompt>"` for a reviewer whose pane died; a spike is
  due before relying on it.
- The definitions live in `settings.json` (`workflows`), with the
  built-in one (`WorkflowDefinition::default`) always available by name
  and never stored; `workflow_round_cap` is the setting. A user round
  (`UserFeedback`) sends the text in the prompt and keeps it on the
  round, so Switchboard still writes nothing into the project.
- `Continue` from `Paused` or `Failed` re-enters the interrupted wait
  and re-prompts an agent whose pane is gone or that stopped since it
  was asked (for a round saved without an asked time, any recorded stop
  with the card idle), setting the asked time anew; a running agent
  that has not stopped is left to finish. A round with no asked time
  never fails on a stop, so Pause it first to free it; Continue does
  nothing while a run waits. From `AtCap` or `Converged` it opens one
  more reviewer round and raises the cap to match.
- The owner's objection arrives over the control port as
  `workflow.object {run, round, text}` (`ObjectWorkflow`), sent by
  Dispatch's `revise` answer to `finalize`. It is refused unless the run
  is `Converged` or `AtCap`, has a planner, the text is not blank, and
  `round` is the run's round count plus one, so the feedback file the
  sender wrote beside the plan and the round opened here carry the same
  number. The round keeps the text in `user_feedback` with `objection`
  set (schema v13), and the planner gets the `respond_to_user` prompt,
  as for a notes-box round. Once its response settles the reviewer is
  prompted for the next round whatever the cap, which is raised to
  match; a notes-box round still ends the review at `Converged`. The
  rounds list reads it as "owner's objection".
- The ticket page's Plan tab titles a round Dispatch lists with
  `PlanRoundView.by` as "owner", or "owner, via the supervisor" when
  `by` is `supervisor`, so a reader tells the owner's round from the
  reviewer's and sees when the supervisor typed it on the owner's
  behalf.
- The planner clone is `clone_all` on the transcript port: the whole
  conversation under a fresh id, the same private write as a clone.
- The page reads round files itself through the preview cache, live
  for the round in progress and from the snapshot directory once a
  round was copied, so a cleaned-up run still shows every version.

## A narrowed file side (2026-09-24)

A directory's right-click menu offers "Show as top level": the file
side's tree then starts there and the finder searches only under it,
which is what a workspace directory with several repositories inside
needs. The narrowed side says so above the finder, in the accent, with
a Project root button that puts the whole project back. The choice is
per project (the side belongs to the project, and a session's own
window shares it) and lives in settings (`file_roots`), so it survives
a relaunch; removing the project drops it. Paths stay relative to the
project root underneath, so pins, decorations, and the message box's
paths are unchanged. The preview pane's second button is Open, in the
file's app, since that is what is wanted far more often than the
editor, which the row's menu still offers.

## Session windows (2026-09-23)

A session can have a window of its own, so a working set stays up on
one display as the dashboard while the sessions being worked in sit on
another. The window is an egui viewport drawn from the main frame with
the same page code: header, conversation or terminal, message box, run
bar, and the side panel with its own remembered width. The list of
open windows is data (`Settings.popouts`, with each window's frame once
it has held still), so they come back where they were on the next
launch, and one whose session is gone is dropped on load.

The page of a session is drawn in one place. Cards read the pane's
snapshot and attach nothing, so they keep working everywhere; the full
page attaches a tmux client through the embedded terminal, and two of
those on one pane would fight. So while a session has a window, the
main window's page for it is a note and a button that raises the
window, and showing the session from the rail or switcher raises it
too (`Effect::FocusWindow`). Popping out a session that is the main
window's page steps the main window back to what it showed before.
That holds for a window's own session. A session in one of its side
panes can be on another page too, and there the one-place rule covers
the terminal alone: see "Side panes in a session's own window".

Entry points: Pop out in the session header (Cmd+Shift+P), Open in
window on a card's right-click menu, and the `pop-out` script line.
Cmd+W in the window, its close button, or Close window in its header
puts the page back. Voice binding is untouched: it is per session, as
before. Boards and working sets are not popped out yet; the window
holds a session only, though nothing in the mechanism is session
specific.

## Windows come back where they were (2026-09-24)

Every window's frame is saved once it has held still, in native screen
points with the name of the display it is on (`WindowFrame.monitor`):
pop-outs on their record, the main window in `Settings.main_window`.
A launch opens the main window at its saved frame, and a pop-out at
its own, only while that display is attached; otherwise the main window
is zoomed to the main screen as before and the pop-out opens where the
system puts it. The main window's frame is read from the settings file
before eframe starts, since that is when a window's first position is
decided, and the launch logs what it loaded and chose. Quitting saves
the frames last seen, so a window moved just before Cmd+Q is not lost
to the settle wait. A Dock launch drags the new window onto the Dock's
display and clamps it to that screen after the window exists, so for
the first moment after launch the main window is asked back to its
saved frame instead of being saved where the system put it. A window zoomed to its screen comes back as that frame rather
than as a zoomed state, which macOS would put on the main screen.

Every restore (the main window at launch, a pop-out, the Dispatch
window, the preview panel, and the launch hold) fits the saved frame
to its display's visible frame and to 8192 device pixels a side
(`core::window_fit::fit`) after the attached check, and the launch log
records the fitted frame next to the saved one. With nothing saved, the
main window opens at the primary display's visible frame.

## Zoom per display (2026-09-24)

Cmd+= and Cmd+- zoom the window they are pressed in, and the zoom is
remembered for the display that window is on (`Settings.monitor_zoom`,
by the display's name, native when absent), so a window moved to the
other display takes that display's zoom and a new window opens at it.
A window across two displays follows its centre. egui keeps one zoom
factor for the whole context and applies a new one only at the main
window's pass, so the main window sets it from its display each frame
and a pop-out's pass runs with the factor swapped to its own display's
and back (`ui/zoom.rs`); egui's own zoom keys are off. Pointer events
are converted to points as they arrive, between frames, with the
factor installed then, so the frame ends with the factor of the window
under the pointer installed and the main window's is put back, with
its raw input rescaled, just before its next pass. Each change shows
the new percent and display as a notice in the window it was made in.
Cmd+0 stays "show Switchboard", so there is no reset key: step back to
100.

## Open files (2026-09-23)

A macOS app launched from Finder starts with a soft limit of 256 open
files. An embedded terminal costs a pty, a poller, and two threads, and
the review page opened one per frame because terminals were kept by
the view (a session's own) rather than by what was drawn; the vendored
widget's event thread also spun on forever after its terminal was
dropped. Terminals are now kept by the panes drawn last frame, the
thread ends with its channel, a test attaches and drops twenty and
checks the descriptor count is flat, and the launcher raises the soft
limit to what the system allows.

## Watching a review round (2026-09-22)

A round in progress used to be a word ("reviewing") and an empty pane
until the file arrived. Now the pane that round's file will fill (the
Feedback pane while the reviewer works, the Response pane while the
planner answers) shows that agent's live terminal with an Open session
button, and the word under the round in the list ("reviewing ↗",
"answering ↗") opens the session itself, so the work can be watched and
nudged. A run that is still starting says so in the pane.

## Following /clear (2026-09-18)

`/clear` keeps the Claude Code process and starts a fresh conversation
under a new session id and transcript, so a record bound to the old id
went quiet: the view read the old file and a resume would have brought
the old conversation back. An event that carries the pane's record id
(from `SWITCHBOARD_RECORD_ID`, so it is that pane and no other process
in the cwd) and a Claude Code session id other than the record's now
rebinds the record to the new id and transcript, clears any pending
discard undo, and says so in a notice; the shell drops the cached
conversation when a handle changes under an event. The old transcript
stays on disk.

A pane killed and replaced is the opposite case: the old process's
`SessionEnd` (`reason=other`, its own id) arrives after the replacement
was spawned, about 150 ms before the new `SessionStart` in the measured
runs, though the order is not guaranteed (`spikes/28-restart-hooks`).
Applied, that end rebound the record to the old id, so the new start
read as a `/clear` ("started a new conversation"), a standing agent's
brief was never sent, and a resume would have brought the old
conversation back. So a launch that leaves a Claude Code id behind (a
standing Restart, a plain agent's fresh fallback), a discard and its
Undo record the id they left in `SessionRecord::replaced` (schema v19,
the last eight, oldest first), and every event carrying one of those
ids is ignored whole: no rebind, no activity, no stamps, no answer
delivered. The guard does not lapse at the new start and needs no end
to arrive. The one exception is a `SessionStart` with `source=resume`,
which an in-pane `/resume` back to that conversation sends: it rebinds
and takes the id off the list. The hook helper now copies the start's
`source` into `events.log` for this. The list is saved with the handle
change because an end written before a quit is applied on the replay
after the relaunch, when no in-memory guard would remember the id. A
resume that keeps its id lists nothing, and a `/clear` still rebinds
with its notice.

Two narrow gaps stay, both a `SessionStart` written just before a
replacement and not yet applied by the once-a-second poll: a `/clear`
there leaves the process on an id the record never held, so it is not
listed and its events still rebind; and a `source=resume` start of the
outgoing id there reads as an in-pane `/resume`.

## Removing with an undo (2026-09-25)

Cards move as states change, so a click meant for one can land on
another's Remove. Remove now takes the session off its board at once
but keeps the record whole in the core, untouched on disk, for ten
seconds (`UNDO_WINDOW`), with a toast "Removed <name> · Undo". Undo
puts the record and its working-set cards back; when the window
closes, the record is dropped as before (the pane is left alone, a
cold pane's scrollback is forgotten, its own window and its place in
the Codex queue go). Quitting inside the window is the safe direction:
the record was never removed from disk, so it is back on the next
launch. Session views open scrolled to the end: each window remembers
each conversation it drew on the previous pass, and a conversation shown
afresh starts at its end instead of at the scroll of the one shown
before.

## The preview panel, kept where it was put (2026-09-28)

Prompt Box can open its whole-prompt preview by itself while listening
and lets the panel be dragged and resized. Switchboard passes the
choice through as the voice setting "Preview while listening", and
keeps the panel's place: each editor remembers the panel's frame only
for its own run, so when the panel opens Switchboard puts the saved
frame on the viewport itself (if its display is attached), and once
the panel has held still for a moment its frame is saved in native
screen points, as a window's is. So the panel comes back where it was
left, for every session and after a relaunch.

## A hand controller (2026-09-25)

Clicking cards and the microphone all day hurts. A Wii nunchuk on a
Feather RP2040 (`firmware/nunchuk/code.py`) reports its two buttons
and its stick over USB serial, one short line per change, and the
`Controller` port polls those lines every frame from a thread that owns
the port and reconnects when the cable goes (spike 10). The core keeps
a selected card per working set, drawn with an accent border and
defaulting to the top-left card; a press on a card selects it, and a
flick of the stick steps to the nearest card that way, preferring one
that shares rows or columns and never wrapping. The grid scrolls a new
selection into view. Holding Z opens a radial menu on the selected
session's card, a slice per stick direction: up View (the answer in
the message dialog), right Open, down Stop (Escape to the pane), left
Terminal (the live pane in a dialog that stays until closed). The
stick lights a slice; holding it there for half a second (`DWELL`, a
ring grows round the disc) picks it, as does letting Z go while it is
lit, so it does not matter which of stick and Z is let go of first;
letting go on none cancels. The stick that made a pick is spent until it comes back to
centre, so one still held over cannot move the page the pick brought
up. On a session's page Z opens a menu of its
own mid-window: up Pop out, right Back, down Stop, left Terminal (the
raw pane under the message box, as Cmd+T). On that page the stick
alone scrolls the conversation, in the main window; a flick left or
right steps a cursor to the previous or next of the user's messages
and scrolls it to the top, starting from the end so the first flick
back lands on the latest one, and past the end is the end again. Two presses of Z within 400 ms are Escape instead: a dialog
closes, a card's text field is left, and no menu opens. View and Terminal are things only the UI can show, so the
core queues them as `UiRequest`s that the shell moves into the UI's
state after the dispatch, the way primed drafts travel. Holding C
holds the selected agent session (or the session being shown) open for
dictation: the core records which, and the Prompt Box pump starts and
stops the one voice runtime to match, through the same path as the
microphone button. Two presses of C within 400 ms latch listening
on past the second release, and the next press turns it off as a
single press would; each press that starts listening counts up, so
the UI hears a fresh press even when the same session is already
held. On a file card C holds the card instead and the stick scrolls
it, at a steady speed while the stick is held over, sideways too. A
shell card under C gets a notice. The waiting count goes back down the
wire for the LED strip, and a ping once a second: the device answers
each one, and a device that has been pinged treats the pings stopping
as Switchboard gone, which the USB side cannot tell it (macOS keeps the
line asserted after a program closes the port). The selection is
transient; nothing here touches the store.

The keyboard drives the same selection when no field has focus: h, j,
k, l or the arrows step, i or Enter puts the cursor in the selected
card's "Send a line" field and Esc gives the keys back, v starts and
stops listening into the selected agent (the microphone's toggle), and
o opens the session. So a round trip is: move, i, type, Enter, Esc,
move on.

## Workspaces (2026-09-25)

The top level. A workspace (`Space` in the code, since `Workspace` is
the older name of a project's record) owns projects and working sets,
each of which is in exactly one, and outside Everywhere (the global
workspace, below) the rail shows one workspace at a time: its working
sets, its projects, its "All sessions". The point is a boundary as much
as a grouping: with a screen shared, nothing on screen names anything
from another workspace unless the selector is opened or Everywhere is
active, which lifts the boundary on purpose. Outside Everywhere, then,
the quick switcher searches the active workspace only, with an "All
workspaces" checkbox that is off each time it opens; Cmd+1..9 count the
active workspace's projects; a working set holds cards from its own
workspace only, except a set made in Everywhere, which holds any
(moving a project out of a workspace drops its cards from that
workspace's sets); a notice about a record in another workspace shows
as "Something in another workspace needs you", with no name; and the
rail's count is the active workspace's, while the Dock badge counts
every workspace, so a waiting agent elsewhere still gets through. The
selector is the active workspace's name at the top of the rail: a menu
of every workspace with its waiting count, then New, Rename, and Delete
(only an empty workspace that is not the last). "Move to" on a
project's board and a working set's header moves it, offered only when
another workspace exists.

Records: `Views.spaces` lists the workspaces (views.json, v5 and later), and
`Project.space` (records v8) and `WorkingSet.space` name each thing's
workspace, defaulting to the fixed id of the default workspace, so
files from before workspaces read as members of it with no step. The
active workspace is `Settings.space` and the next launch opens on it;
the last view is restored only if it is in that workspace. Showing
something in another workspace (a pop-out's Show its window, a hit
with "All workspaces" on) steps into that workspace. Session windows
stay open across a switch: they were opened on purpose, and nothing
lists them outside their workspace. Exclusive mode is superseded: its
setting and action stay for older files, but the checkbox and the
filtering are gone.

The global workspace. A workspace is a boundary, and the global
workspace takes it away when the user asks: it is a view that stands
for every workspace together, not a record. Its id is fixed
(`SpaceId::GLOBAL`, `00000000-0000-0000-0000-000000000002`); it is
never listed in `Views.spaces`, holds no projects, and cannot be
renamed, deleted, or moved into, but it can be the active workspace.
While it is, the rail lists every workspace's projects under their
workspace names, "All sessions" covers them all, the quick switcher
searches everything without its checkbox, and a notice names its
record. Working sets made there belong to it and may hold cards from
any workspace; moving a project between workspaces leaves them alone,
and a global set has no "Move to". It lists only its own sets. A
project added while it is active goes to the workspace picked in the
add dialog (`AppAction::AddProjectTo`). The Dock badge already counted
every workspace and is unchanged; it still differs from the rail's
"All sessions" count by Dispatch's decisions, which keep their own row.
Nothing new is stored: `Settings.space` and `WorkingSet.space` may hold
the fixed id, and views.json went to v5 only so an older build, which
would move a global set into a real workspace and prune its cards,
refuses to read or rewrite the file.

The downgrade is not lossless. A build from before Everywhere reads a
v5 views.json as having no workspaces and sends every project to the
default workspace, saving each record (records are still v8, which it
writes). views.json itself survives, so on returning the workspaces and
their sets are back, but projects outside the default workspace must be
moved back by hand. From this build on, a views file newer than the
build moves no project: the build works in Everywhere instead, so a
later bump does not repeat the loss.

## Side panel position (2026-09-22)

The side panel (Files, Run, Notes) sits on the right of the page by
default; the Settings window's "Side panel on the left" puts it between
the project rail and the page instead, as `Settings.side_left`. Either
way it is dragged to size at its edge facing the page, and the hairline
marking it off is drawn on that edge.

## Commands as runs (2026-09-21)

A command used to be one pane and one scrollback file, so two runs
blurred together and nothing said when a run happened or how it ended.
Now every launch of a command or service opens a `Run` on the record
(number, start time, log path) and the host poll that sees the pane
exit closes it with the exit code and the end time; a pane found gone
closes it without a code. Each run has its own log,
`scrollback/<host>-r<n>.vt`, and the last twenty runs are kept with
their logs. Cards show the last run's verdict as the kicker (`ok · 1.2 s
· 3m ago`, `exit 2 · …`, `running · 12 s`, `never run`) and keep its
output on the card after it finishes; the command's page lists the runs
on the left with the chosen run's log or live pane in the middle.

Outputs are declared, never guessed: a command's `output` in
`project.json` (or the Output files field of the New session dialog) is
a glob or a list of globs relative to the command's directory. When a
run closes, the files matching those patterns that were modified during
the run become the run's artifacts. They appear as chips on the card
and in a Files section under the output on the page, each the full
width of the page with a dragged split between them, so a page of a
PDF reads; a Markdown file renders in place, a PDF's first page is
rasterized by Quick Look (`qlmanage`) into `renders/` on a thread and
shown at the width it is given on the card and the page, and anything
can be opened in its app or revealed. The artifact list is capped at
fifty per run and the finder is a port so the core never touches the
disk.

One vocabulary everywhere a command appears: its name opens its page
(or the Run tab when it is not yet approved), `▶ Run` or `▶ Start` runs
it, `Stop` stops it. Board card, working-set card, run bar, Run tab,
and the page header all use these three.

Known gaps: only a PDF's first page is shown; a service's run closes
only when its pane exits, so a long-lived service is one run until it
is stopped.

## The control port (2026-09-29)

Another process (Dispatch, `docs/dispatch.md`) drives Switchboard over
`<data dir>/control.sock`: newline-delimited JSON, one request in, one
reply out, the contract in the `switchboard-control` crate rather than
`AppAction`. Every command carries an operation id. The core runs it as
`AppAction::Control` with a quiet flag set: no view changes, no
terminal window, and every record it makes (project, session, space,
working set, run, and the run's reviewer and planner clone) carries the
id in a new `op` field (records v9, views v4). A creation appends a
request line to `operations.log` before its save, and the reply is
appended after, so `find` answers from the log first and a record
removed in the window still reads as made, a repeated id is answered
from its reply line without running again (which is also what keeps a
repeated `session.send` from sending twice), and `op.status` reads a
request line with no reply, or a record still marked `pending_launch`
(set before a control-owned launch, saved, cleared when the launch
reports), as interrupted. A `Stop` hook event now records
`last_stop_at`, and `session.waiting` sets an outside reason on a
record that makes its card read as waiting on you while the pane runs,
so the badge and the rail count Dispatch's pending decisions without
knowing about them. `session.ask`, sent by `switchboard-ask` with the
pane's launch token, sets the session's own question beside it in a
field Dispatch's `session.waiting` never touches. A run's `paused`
state carries `failed: true` when its agent let the round down (the
core's `Failed`) rather than a user's Pause; the flag is omitted when
false and read with a default, so either side may be older. Dispatch
fails the review attempt on it. Only the instance holding the store
lock listens.
An agent record whose `launch` is `Argv` adds those flags to the
composed command line, ahead of the first prompt (with `--` between,
since Claude Code's multi-value flags would otherwise read the prompt
as one more value), which is how a pipeline operator names a model and
how Dispatch grants Claude Code its artifact directory with an
`Edit(//<dir>/**)` allow rule.
`session.new` takes an optional `replaces`, a record id: the new
session takes that record's place on every hand-placed working set
whose space it belongs to, at the same rect (`AppCore::take_over_pins`;
a set that already pins the new session just drops the old card). It
is not written when absent; an id that does not parse refuses the
request, and one that matches no pin moves nothing.
A session view carries the pane's process `pid` while it runs, so
Dispatch can read the pane's process group when it stops a service
(dispatch `RECORD_VERSION` 30 records it on the service record); an
older app omits it.

The port runs the other way too. Dispatch serves its own
(`dispatch-control`, `<Dispatch data dir>/dispatch.sock`, while
`dispatch run` is up), and the app is a client of it: a status poll
every two seconds enters the core as `DispatchStatus` (tickets,
decisions and attempts as views, never Dispatch's records), the Dispatch
page lists what waits on the user with each option as a button and one
`DispatchDecide` is one call whose reply is one more action, a ticket
page reads a stage's artifacts, the ticket's events and the ticket in
full through the port (see "Dispatch ticket page"), a session Dispatch
made links to its ticket, the rail's Dispatch row and the Dock badge
count pending decisions, and the console is a shell session of the
app's own in a `Dispatch` space and project rooted at Dispatch's data
directory, remembered in the settings, into which a typed line is sent
as the `dispatch` executable beside the app's plus the words (a `!`
line goes to the shell as it is). Without a runner the page shows the
last status it had and the console still works, which is how a runner
is started. The status carries each project's policy limits and where
it stands against them (slots in use, decisions waiting), so a ticket
that is not moving says why it is held and the project's section says
what it allows; the page narrows to one project with a chip row, and a
decision card names its project. The page can leave for a window of
its own (`Settings.dispatch_window`, like a session's pop-out: frame
saved once it settles, Cmd+W closes), with navigation of its own so a
ticket opened there does not touch the main window's stack, which
shows only a note pointing at the window while it is open. A ticket's
page offers Close where the runner says a close would start, and
Remove trees where a closed ticket's trees were kept. Resume, on the
board's row and the ticket's page, is `dispatch resume`: it reruns what
the park cancelled mid-run, which spends agent runs on one click, and
says so on its hover text; `--no-rerun` is only on the command line.
Built: the wire crate, the core path and read models, the log and socket
adapters, `serve` in the app, `tests/control.rs`, and the close:
`DispatchClose` behind a confirmation dialog that lists the paths the
runner reports it would remove (`TicketView::removes`), answered by
Dispatch with the ticket `closing` once the intent is saved, the
runner's pass doing the rest. Dispatch's services are `session.new`
service records with an argv launch that carries the port through `env`
and through `{port}` in the serve argv,
killed and then removed with `session.remove`, and a service's `before`
runs as a child of the runner. A service whose `serve.env` names
another lane of its stage (`{services.<lane>}`, `{ports.<lane>}`)
starts after that lane answers, and its record keeps which record of
that lane it was launched against (`pointed_at`), so when the lane is
served again it is stopped and started against the new address. Gaps: `service.new` and `command.run`
stay unbuilt; nothing marks Dispatch-owned records as such in the
window.

Claude Code asks whether to trust a folder before it runs any hook, so
a launch into a fresh worktree of a clone not yet trusted sits at that
question with nothing to report. The shell reads every Claude Code pane that has reported no
hook yet (with the captions, every two seconds) for the question's
text and tells the core with `PromptSeen`; the card reads as waiting on
you with the reason, the count includes it even when Dispatch has
marked the session, and the first hook event clears it. Transient, so
a restart reads the pane again.

The Dispatch page shows a ticket's own agents waiting for themselves
(`waiting_agents_of`: an open attempt whose session counts as waiting,
with the trust question or the hook's reason): a card under "Waiting
on you" with the attempt and an Open session button, the ticket row's
standing, a line on the attempt on the ticket page, and the rail count
beside the decisions. The page can then be the one view watched. The
question is answered from the card or the session page ("Trust this
folder", `TrustFolder`): down arrow and Enter to the pane, sent only
while the pane was last seen showing it. The port reports the question
on the session view (`trust_question`) and answers it with
`session.trust`, so a pipeline whose policy says `trust_folders = true`
has Dispatch answer it for the agents of its agent stages, not a review
stage's sessions.

The `dispatch` crate holds the first slice of `docs/dispatch.md`: the
Switchboard pipeline through `investigate`, the automatic `lanes`
decision, `plan`, and a review run on a copy of the plan, stopping at
the `finalize` decision. A ticket's tree comes first: Dispatch keeps
its own clone of the project's `repo` under `<data>/repos/<project>`,
fetches it before every cut, and cuts the ticket's worktree from
`<remote>/<base>` under `~/.dispatch/worktrees/<ticket>` (the
`dispatch worktrees` setting in `<data>/settings.json`, or the
pipeline's own `worktrees`; a root with a space or a shell-special
character is refused at take, since the repository's tooling gets the
path; `--migrate`, or the page's "Set and migrate", moves idle tickets'
trees with git, repairs the lane clones and re-points the Switchboard
projects through the new `project.root` command), so the user's
checkout is never read or touched and a
ticket starts from what the remote has now. Every stage runs in that
tree, under one Switchboard project per ticket named `#<n> <title>`
and rooted there. A lane with a `repo` of its own (Orchard's workspace
holds three) is Dispatch's clone of that repository too, cut as a
worktree at the lane's path inside the ticket's tree; every lane is
cut before the first stage, the `lanes` decision only chooses which
lanes the stages run in (label hints answer it when the dial says
auto), and a lane's setup runs once, finished before the first stage
that serves the lane or runs in it starts anything there (a root or
joined stage sets up every chosen lane, or every cut lane before the
lanes decision; a failure parks). A review
stage's reviewer may be Claude Code or Codex; the operator's flags go
over the port with `workflow.start`. What each kind needs is answered
by `OperatorKind` alone (a Claude Code reviewer runs in the ticket's
tree with an allow rule for the attempt directory, Codex in the attempt
directory), so a new kind of agent is one variant and its answers. A project with `root`
instead of `repo` works in place with no branch, for one that is not a
repository. An agent stage's command gate (`implement`) runs after
the agent stops: the context's tree must be clean, its head is
recorded, the fixed argv starts as a child of the runner with the
ticket's values in its environment and its output in the attempt's
`checks.log`, and the exit is bound to that head only if the tree is
still clean at it after; a dirty tree, a nonzero exit or a changed
head is a failed attempt and a rerun decision, and a runner restart
starts the lost check again on the same head, except a gate-only
command, which is asked about and waited for, never started again or
signalled. (The design has the gate run as a Switchboard command
record; a child of the runner is what is built, so the port needs no
per-record environment yet.)
A gate-only `pr-checks` stage (`ready`) opens one attempt per
context that launches nothing: it finds the lane's PR by branch
through `gh` (the provider is read from the remote; another host
parks the ticket until an adapter exists), reads its checks once a
minute, and completes bound to the tree's head when they are green at
it, or at once on a merged PR or, with `checks = "none"` on the
stage, on an open PR at the head; no PR, another head (unless Dispatch
pushed the tree's head under two minutes ago), red checks or
missing checks past the young-head window is one `pr` decision with
`recheck` and `park`, never a failed attempt, and a provider that
cannot be read is retried quietly for an hour first. On GitHub it reads
the check list and the head's workflow runs together, holds a pass
while any check it saw earlier at the head is missing (a job being
rerun) or the head is under two minutes old, and asks rather than
starting a fixer for a job the provider cancelled or timed out; the
`merge` watch reads the checks once more before its question, and
names a PR pushed past the head `ready` passed at instead. The PR is
recorded on the attempt and shown on the ticket page as a link with
the last reading. A `pr-merged` stage (`merge`) makes the
confirmation decision the design describes (`recheck` and `park` can
be answered by hand; the session is marked waiting), reads the same PR
once a minute, and on merged completes the attempt and answers the
decision as Dispatch. A base that moved into a conflict under it (a
local `git merge-tree` probe, or the provider's `conflicting`, which
Bitbucket's `diffstat` gives) sends the ticket back through the
`pr-checks` stage before it to be rebased, pushed and checked again,
as does `recheck`; a tree that is not clean, a stage between that is
not gate-only, or a trip back that left the head where it is asks
instead. A lane may name lanes whose pull requests merge first
(`merge_after`, with `merge_after_deploy` for the base pipeline on that
merge's commit, or one step of it): its merge question is held, and
the hold is shown on the ticket page and logged as a `waits` event,
until they merged and their run finished, then asked plainly, or with a
"but" naming a failed, late or unread run, a missing merge commit, or a
closed pull request. The base pipeline wait is refused for Bitbucket
until spike 16's reads are run there. The order is static per pipeline
rather than per ticket, and the supervisor's seed is told to merge in
it; one that merges outside `gh` merges by hand in the same order. A
human gate-only stage (`inspect`) asks once per lane with the branch,
its head, what it adds over its base, the tree and the notes (Bitbucket
Cloud is a second provider for both PR gates, read through `curl` with
the account token from the environment or `<data>/env`); `proceed`
passes, `rerun` with a note (typed under the decision on the page) sends
that lane back to the nearest earlier agent stage with the note and
the previous attempt's notes path in the next prompt, restarting that
stage's services with a fresh `before`. The question shows each
notes file's first line. A gate's own `question` follows these lines
after a blank line rather than replacing them, and a branch or diff
line whose git read fails is left out (and logged) rather than failing
the gate. A `confirm` gate (`tried`) inside its agent
stage's hold run offers `rerun` beside `done` and `park`, so a try
that could not test runs again on the same deploy while the stack
stays held. The note box under a decision is multi-line, and an
option the decision lists in `DecisionView.needs_note` (`revise` on
`finalize`) stays disabled until the note has text: Dispatch refuses
that answer without one and the decision stays pending, so the page
gates it rather than send a click that changes nothing. That is on the
Dispatch page; the ticket page takes a plan review's note in the Plan
tab's block. A gate-only stage and a ticket closing past its last
stage hold no slot. A PR GitHub reports as conflicting is rebased by
the policy's `rebaser`, a session the new `session.clone` port command
makes from the lane's implementer's transcript (the record is made
first, so the reply carries its id and recovery finds it by its op;
the copy and the resumed launch follow), capped by `max_rebases` and
never repeated at the same head; a rebaser's or fixer's completion
logs with its role and the head it left. Everything else in that document (external and
human gates on agent stages, gate-only command stages, budgets, the
other pipelines) parks the ticket with a reason. The runner's pass over a project is
one transaction under the data directory's writer lock, and `decide`,
`take` and `queue` take the same lock around their read and write, so
an answer from the terminal is never overwritten by a pass that read
the record before it; a second `dispatch run` on the same directory is
refused by `runner.lock`. Every request keeps its body in the ledger,
so a lost reply to an idempotent one (`workflow.finalize`,
`session.kill`) is sent again as the same operation; a
lost reply to a non-replayable one (`session.send`,
`workflow.continue`, `workflow.object`, and an objection the port
answered "the app did not answer in time") is a `lost-send` question asked once, since its
ledger entry is marked asked and recovery skips it from then on. A
ticket's ledger holds only that ticket's requests: the queue set's
`set.new` and `set.sync` live on the project record's `view_op`,
resolved before any new sync. A lost `set.new` there is found as any
creation is; a lost `set.sync` is not replayed but superseded by a
redraw of the current queue, since the layout it carried may be stale. An
attempt with no launch on the books fails rather than waits. Parking
and a rerun follow the design's cancellation sequence: the intent is
written (for parking, with every open decision on the ticket
cancelled in the same write: a pending one, an answer not yet acted
on, an acted `rerun` whose replacement has not launched, and a human
gate's send-back note not yet carried by an attempt, so no answer
given before the park launches on the resume or keeps its context
from being asked again, while a `rerun` answer to the resume's
question puts the quoted note back; the session's waiting mark is then cleared
and read back), the review run paused and read back as paused, every
process killed and read back as gone, the attempt's running checks
killed with their process group and read back as gone (or, past a
two-minute limit, sent SIGKILL and named in the cancellation reason),
and only then does the ticket read as parked or the rerun's answer
count as acted (which is what lets the replacement start); the
sequence runs from the saved intent on every pass, so a restart at any
point resumes it whole. A close does the same before it writes an
open attempt cancelled: its checks stopped under the same limit, then
its command reviewers killed. `dispatch park` writes the same intent
by command, and the runner's next pass finishes it. A resume is the
`rerun` answer, recorded as answered by `resume`, for each latest
attempt its park cancelled mid-run (its end logged after the park's
`parking` event) with no question about it withdrawn (`--no-rerun`
answers none). A resumed ticket asks `rerun` again, under a new id and
without waiting for a slot, about each other failed or cancelled
attempt with no rerun question in flight, with the attempt's own
reason (for a sent-back attempt, the note) and the options its failure
first had; a pending decision holds its stage only in the context it
is about. With every slot
taken, a `park` answer is still acted on, since parking launches
nothing; any other answer waits for a slot. An answer's acted mark
reaches disk only with its action's first write (the parking state,
the ledger entry, the lane record), so a stop leaves an answer either
still unacted or with a durable intent. A record's backup is a hard
link, so its primary is never absent mid-write. The reviewer's
templates get `{worktree}`, `{branch}` and `{project.root}` rendered
in, and a template naming neither is prefixed with the repository's
path, since the reviewer works in the attempt directory.
The runner is patient. A Stop with the card still `working` holds an
agent, reviewer or fix attempt; it fails only after about thirty
seconds idle at its prompt without its artifact, or when the pane
exits. A plan review run the app reports failed (its reviewer or
planner exited or stopped without its round file) fails the attempt
the same way, with the ordinary rerun/park question and `max_reruns`;
a rerun kills the old run's agents and starts a fresh run, and a
`paused` question left from a pause continued in the app is cancelled.
Only `no such run` fails a review run's query or reads a paused run as
stopped; any other failed reply or socket error is asked again next
pass with one warning. A `none` check reading within two minutes
of the head's last move is pending. Answering clears every session a
decision marked, not only the ticket's newest.
Review rounds carry forward. A new attempt of a code review stage
carries the last attempt's settled and open points (`carried_from`,
ids qualified `a<n>/...`) and reads only the change since, unless its
note says "start over"; a send-back note moves onto the attempt when it
starts (dispatch `RECORD_VERSION` 4). A `style:` point, or an untagged
one from the `style` reviewer, holds no round open from `style_rounds`
(default 2, live) and is left to the merge; a `decided:` point contests
the plan's "Decisions" section, which the reviewers are given as
settled, and is found but not done; a reviewer's line that every point
left is wording is a note, not a point. The first review after a
rebase with commits checks it, with the rebaser's notes. A completed
review attempt writes `summary.md`. A code review stage with `commits =
"fold"` or `"one"` rewrites the branch as it completes, with the tree
proven unchanged and the rewrite on the attempt (dispatch
`RECORD_VERSION` 5); a branch the remote already holds is left alone.
A rebase that conflicts after the last code review stage, with no PR
to push to, gets one resolution review of the range-diff between the
reviewed and the resolved branch before the stage runs, with the
conflict and its commits on the lane and its bring-up (dispatch
`RECORD_VERSION` 9).
A refresh holds a lane whose worktree is mid-rebase or off its branch
with a `refresh` question instead of reading it, and a failed
rebaser's `rerun` question holds the stage and reads the lane again
(no record change).
A rebase is made as Dispatch (`dispatch <dispatch@localhost>`) when git
has no committer identity of its own (`git var GIT_COMMITTER_IDENT`
fails); the author is kept and a configured committer is never
replaced. A rebase that stops with no unmerged files is not a conflict:
it is aborted, no rebaser starts and nothing is recorded as a conflict,
and the lane's `refresh` question carries git's message and asks
`recheck` once it is put right. The ticket's tree is left with a
warning, as for a conflict.
The `refreshed` event and `show` say who brought a lane up (git, the
rebaser, or a hand rebase adopted by a `recheck` or `rerun` answer) and
how many commits conflicted, derived from the ticket's attempts and
answers and the time the conflict was recorded (record v11), so a
rebaser from before the conflict is never credited; a bring-up after a
rebaser that failed or was cancelled, with no answer since, reads
`stopped`, since the record cannot tell the rebaser's work from a hand
rebase made before a park.
A ticket's tree with no chosen lane on its branch is brought up to the
project's base at every stage but a gate-only one, the joined tester
among them, recorded as the ticket's `tree_refreshed` with a copy at
each stage entry that a ranged restart restores (record v20), and
logged as a `refreshed` event naming `root`.
`dispatch park` writes the parking intent by command, and a resume
reruns the attempts that park cancelled mid-run, recorded as `rerun`
answers by `resume` (no record change).
A prompt's `{lanes}` is the lanes the ticket chose, in pipeline order
(every lane before the `lanes` decision), and `{lanes.all}` every lane.
A retake after close deletes each kept branch with nothing beyond its
base and asks `reuse | fresh | park` about one with commits, holding
the ticket at the cut; `close` lists the branches it keeps.
A fold or squash that cannot rewrite the branch asks `rerun | keep |
park`, and `keep` completes the review at the reviewed head with the
history as it is, once the head, the checks and a clean tree say it may.
A `one` fold takes the message and author of the last commit no fix
round made that is not a `fixup!` or `squash!` commit, so a spike's
commit no longer leads; this project's pipeline folds with `one`. A
later `one` fold of the same context keeps the commit an earlier one
left leading, known by its author name, email and raw date, which a
bring-up's rebase keeps (dispatch `RECORD_VERSION` 40, a rewrite's
`author`; spike `20261212-1019-rebase-identity`), so a rerun from
`try` no longer takes the rerun commit's message. The
agent stage right after a review that folds to `one`, or folds with a
stage declared `keeps_commit`, counts the branch's commits in the lane
before its agent starts and fails with `rerun | park`, listing each,
when there are more than one plus the kept stages (no record change).
A `lane:<name>` deploy with `without_lane = "base"` deploys the lane's
base for a ticket that did not choose the lane, instead of skipping:
it holds the stage's resource, runs as `<name>@base` in the project's
shared base tree (a detached worktree of the project's clone with the
lane's clone detached inside, moved to the bases and set up right
before each start, waiting while another ticket's base deploy runs
there), and its commit is what the tester and `tried` read. The tree's
path is recorded on the project (record v21) and `worktrees --migrate`
moves it when nothing runs in it.
`dispatch/tests/first_slice.rs` is the acceptance table, plus a test
per point above; `dispatch/tests/live.rs` runs the first stage against
a real Switchboard and a haiku agent. Known gap: Claude Code keys
folder trust on the main checkout's root, so the first agent in each of
Dispatch's clones (the project's and each lane's) waits at the question
until it is answered once; `trust_folders = true` answers it only where
that agent is an agent stage's, so a review stage that is first in a
clone waits regardless, and `dispatch` shows nothing for it
(`spikes/20261212-0846-worktree-trust`). Nothing in
Switchboard or Dispatch writes Claude's trust file. One more: `close`
(and `retake`, which closes by it) leaves pending decisions pending.
And: a ticket's tree with commits of its own whose rebase onto the
moved base conflicts is left stale with only a log line, and a ticket
with a chosen lane on the tree's branch has its tree brought up only by
that lane, so it is stale at a stage the lane skip rule skips, the
joined tester among them.
And: a `working` card left stale by a subagent's last hook, with the
main agent never taking another turn, holds the attempt until it is
parked; the Stop hook's `background_tasks`
(`spikes/03-session-state/README.md:94`) would say it exactly but is
not on the wire. And: the ticket page does not show that an attempt was
carried or how many points a round left to the merge (each would need a
field on the `dispatch-control` views), and a command reviewer cannot
tag a point as style. And: a check or command reviewer runs in its own
process group, so it outlives a runner killed by Ctrl-C or a closed
pane; the restarted runner stops it by its recorded group before
anything of it runs again, but a leaderless group with no fresh kill of
its own, and the one-`fsync` window before the group is saved, are
left running. And: the `refresh` question is asked per stage, not
per lane, so one `recheck` covers every held lane; a lane whose rebaser
finished and that is brought up in the pass right after another lane's
`recheck` reads `rebased by hand (adopted)`. And: a base that moves
cleanly under a ticket waiting at `merge` is not brought up unless the
owner answers `recheck`, so a provider that requires branches to be up
to date waits on that answer.

A supervising agent has commands of its own, all read-only:
`dispatch health` (the runner's `runner.json`, written after every
pass, plus one query on each socket, with repeated failures folded
into one line per ticket and error and `--verbose` to list each),
`show` (a ticket with its lanes' base, head and pushed head, its
rounds' files and a `paths` view of the files to read next), `events` and `wait` over `events.jsonl`, `report`
(stage time, plan and code review points counted by id, fix passes,
rebases, the PR's range from git), and `tail`, which reads a running
agent's pane through the new `session.screen` query with the project's
secret values replaced by their names. The event log is diffed at the
one ticket write path and synced before the record's rename, so a
crash repeats a transition and never loses one, and a failed write is
withdrawn with a `void`. Usage errors exit 64; `wait` exits 2 on a
timeout and 3 when the ticket parks or closes. `wait` reads the record
first, so a parked or closed ticket and a pending decision return at
once, and `--since <seq>` replays the log from a cursor. A supervisor's
watch re-arms from the seq it last printed (the same one after a
timeout), so a decision raised between two watches is returned and one
left pending is not returned again. Any event
the record does not bear out yet, live or replayed, is held until the
record's `updated_ms` passes its write. The agent guide is the
contract, and a test holds it to the usage. Gaps: `events.jsonl` is
never rotated; cost and turns are not recorded, so `report` says so;
tickets from before this build have no events until their next
transition; and a `void` whose own append fails leaves its events
standing, which only `wait`'s check against the record covers. A
replayed event of a kind with no record check is covered only by the
`updated_ms` hold. A ticket's `updated_ms` moves only on a write that
changes more than poll bookkeeping (`store::write_ticket_stamped`), and
every write that logs an event moves it. When the event's write and its
`void` both failed, three cases remain. An event the record bears
out, held or replayed, is returned only if no later line logs the same
transition (a decision by its id, a pull request by its url and
attempt; no other kind, since every other kind can recur for real); if
one does, the event gives way to that line, so a decision asked again
returns the write that landed, not the phantom. A replayed event with
no check of its own is let through once any later write that changes
the ticket lands; a write of poll bookkeeping alone does not move
`updated_ms` and lets nothing through. And the hold lets an event
through at once when the clock did not move forward between two writes
(the same millisecond, or a step backwards) and the later write's
rename failed.

A close's tree removal runs with the writer lock let go: `git worktree
remove` of a tree with a large build directory can take minutes, and
`take`, `decide` and `close` do not wait behind it. One finisher at a
time holds the ticket's `closing.lock` (a pass reaching a ticket a hand
close is finishing leaves it alone, and a second retry is refused),
the ticket and the project are read again once the lock is back, and a
lock that cannot be taken back refuses every later write in that
transaction. A retry of kept trees keeps its `trees_kept` mark until
the removal reads back, so a retry killed mid-removal stays retryable.
A command that waits more than two seconds for the writer lock logs a
line naming the holder, which writes `pid <n>: <command>` into the
lock file. Gap: fetches, lane setup, rebases, port calls and PR reads
on active tickets still run under a step's lock. One fetch or push in a
pass is stopped after about 309 seconds at most ("A limit on Dispatch's
network git calls"), but while a remote stays silent every ticket that
fetches from it waits out its own limit, pass after pass, with the lock
held each time. The `gh` calls in `github.rs` still wait without a limit.

`dispatch restart <ticket> [<stage>] [--keep | --discard] [--dry-run] [--note <text> | --file <path>]` (`src/restart.rs`) gives a
ticket a fixed pipeline: it puts the ticket at its stage, or an earlier
one, under a fresh copy of the live file (`pipeline.<n>.toml`, the
first copy never rewritten), with stages mapped by name. The target
may be a stage only the live file has, when every live stage before it
was run; the work from the stage after it on is discarded. The intent
rides on the park sequence, so nothing moves until every process is
read back as gone. A ranged restart cancels the later completed work as
discarded and resets each branch with `git reset --keep` to the head
recorded as the ticket last advanced into that stage (`entered`, record
version 12), restoring the lane's base and bring-up record. Without a
recorded head, a branch stays where it is when nothing after the target
(an agent, workflow or review attempt in the range, or a rebaser after
the entry) can have moved it, or when it is at its base with a clean
tree; a gate-only command is assumed not to commit. Each reset
is saved as it lands, and a refusal holds the restart parked with its
intent, which `resume` will not drop. The root tree's cleanliness check,
with a recorded head or without, leaves out every lane with a
repository of its own, so the worktree of a lane the ticket did not
choose, untracked content in the root, no longer holds the restart. A
lane whose `setup` changed runs it again, before a `check` answer's
checks too, failing the checks
rather than parking. No agent of the stage launches until its `rerun`
question is answered, unless the restart gave `--note`: the note is the
answer, so the agent launches without asking and `check` is not
offered. Without a note, attempts whose checks may be run again under
the new copy are offered `check`. A note (record version 23, on the
intent and the restart) is put on `rework` for each context the target
ran in, with where that context's latest attempt left its notes, and
the discarded attempt's reason quotes it so a `rerun` answer after a
park puts it back. A ticket from pull requests takes a ranged restart
only when every branch already stands at its target head, so nothing
is reset; a moved branch refuses it, and a reset is never run on one.
An active ticket keeps its holds through the restart except one a
deleted secret was made under, so it deploys again as a parked one
does, and the note waits for the tester. A ranged restart takes a mode
(record version 35): `--discard` is the reset above, with each old
head kept under `refs/dispatch/restart/<ticket>/<asked ms>-<key>`
first; `--keep` resets nothing and writes no entry, supersedes the
range's completed attempts but the `lanes` gate's, sends the target's
agent back with a prompt that opens with the note and the work already
on the branch, and runs each later stage again without a `rerun`
question; it is allowed on a pull-request ticket and in place. A ranged
restart naming neither is refused when its discard would cancel an
agent, review or workflow attempt or move a branch, with what each mode
would do; `--dry-run` prints that and writes nothing. A human gate's
`rerun` supersedes the stages between its target and the gate the same
way, so a code review between runs again on the new head. Gaps: no
port body or Switchboard button yet (the CLI only); a discard restart
asks `rerun` again at each later agent stage it reaches, since those
attempts are discarded; a later stage whose latest attempt the park
cancelled or that had failed is asked about again under keep too, as
only completed attempts are superseded; the `tried` question after a
gate's `rerun` still says the work passed code review; the restart refs
are never removed; a ticket without entries can be restarted earlier only
where no branch moved after the target; a note on a never-run stage is
refused rather than held for its first attempt; a code review stage
takes no restart note; and a park before the agent launches keeps the
note only through a completed attempt's discard reason, so the note on
a failed or park-cancelled attempt at the current stage is lost to that
park.

## Global workspace status (2026-10-01)

Built: `SpaceId::GLOBAL` and `SpaceId::contains` in the core, the rehydration
that keeps a global active workspace and global sets (and sends a project
hand-edited into global to the first workspace), the refusals (rename,
delete, move into, move a global set out, a project added into it from
the window or the control port), "◇ Everywhere" first in the selector
when more than one workspace or any global set exists, while it is
active, or while a project's workspace is unlisted (views.json from a
newer build, where the core works in Everywhere for the run without
saving that choice), the rail grouped by workspace with unlisted ones
under "Other workspaces" (Cmd+1..9 count it as drawn), the add dialog's
workspace choice, notices named, the switcher without its checkbox, the
`workspace-global` script line, and `set.new` accepting the fixed id on
the control port, whose `spaces` reply lists it last with `view: true`
so a client walking the spaces finds every set it can make. views.json
is v5.

Known gap: a real workspace's sets are not listed in global, so a set
of one workspace is reached by switching to it.

## Rule sets (2026-10-02)

A rule set is a working set whose cards a rule chooses instead of the
user. One rule exists: every session of the set's workspace active in
the last N hours (default 24, 1 to 720) that its filters (below) let
through, newest first, laid out by the core left to right at one card
size (`grid::flow`, 10 by 8). The rule is the record
(`WorkingSet.rule`,
`SetRule::Recent { hours, show_unattended, hidden }`, on disk
`{"kind": "recent", "hours": 24, "show_unattended": false, "hidden": {...}}`,
`hidden` one bool per kind group); membership is a cache
(`AppCore::rule_members`) worked out again after every action, so
nothing is written per card and a tick never saves. Everything that
draws or walks a set reads `AppCore::set_cards`: a hand set's pins, or
a rule set's members laid out. views.json is v8, so an older build
leaves a file with rules alone; a v5 file reads as hand sets.

Two settings sit beside the rule. `WorkingSet.running_only` leaves out
members whose pane is not running (`AppCore::is_running`). It is applied
where membership is worked out (`members_at`), so every reader agrees:
the cards, the keys and the controller, the rail's count, and the
control port's `items`. Before the first `HostListed` no pane is known
to be running, so such a set is empty for up to a second at startup; a
pane that dies leaves it within a second. `WorkingSet.card_scale` is
the cards' size in percent, 90 to 200 in steps of 10 (`RULE_SCALE`),
default 100; `grid::rule_card` turns it into units, with the width
growing 1.4 times as fast as the height (90 is 9 by 7, 100 is 10 by 8,
200 is 24 by 16), and clamps again for a hand-edited file. Both were
added in views v7; a v6 file reads with the toggle off and the scale
at 100. Clone and Move to carry them. The header shows them as a
"Running only" checkbox and a "Card size" slider after the hours.

### Filters: Dispatch's unattended sessions and session kinds (2026-11-30)

The rule carries two filters (views v8): `show_unattended` and
`hidden: HiddenKinds` (one bool per `KindGroup`: agents, standing
agents included, shells, services, commands). Both default to the plain
`false`, so a v7 set, and every new one, reads hiding Dispatch's
unattended sessions with every kind shown. Only the kind filters'
defaults reproduce the old membership: a set that listed Dispatch's
workers before the upgrade stops listing the marked ones and the runner
once it loads. `new_rule_set` clamps the hours and keeps the filters it
is given; Clone and Move to copy the whole rule.

Who is Dispatch's is a mark on the record, never a guess from a name,
a space, notes or an `op`: `SessionRecord::dispatch_role`
(`DispatchRole::Unattended` or `Attended`, schema v21), set once when
the record is made and never cleared, so a kill, resume, restart or
move keeps it and an answered held stage stays attended. It arrives as
an optional `dispatch_role` on `session.new`, `session.clone` and
`workflow.start`; the last saves it on the run
(`WorkflowRun::dispatch_role`) because the planner is made after the
request has returned. A clone, the window's or the port's, and a
workflow's planner take the mark the request names, never the
source's: an owner's clone or run of a Dispatch session is unmarked.
Dispatch marks a held stage's launch and relaunch and the supervisor
`attended`; every other stage agent, the conflict rebaser and PR fixer
(fresh or cloned), reviewers, the round implementer, the message
rewriter, lane services and its `workflow.start` `unattended`. The
runner is matched by `Settings.dispatch_runner`, so it is hidden even
if made before the mark; the console, standing agents, definitions,
the owner's window, CLI, MCP and a paired device (whose
`remote_new_session` builds its own body) are unmarked. The control
socket does not identify its callers, so any local process allowed on
the 0600 socket can send the mark; all it changes is what a rule set
lists.

`members_at` applies them after the window, dismissals, space and
running-only: unless `show_unattended`, it drops a session marked
unattended or whose id is the runner's and counts it; it tallies the
rest by `KindGroup`; then drops the hidden kinds. The tally
(`AppCore::rule_tally`, a `RuleTally`) is cached beside `rule_members`
and never saved, so a kind's count is what the set shows with that pill
lit given every other filter. Dismissals are unchanged: a filtered
session keeps its dismissal. Sets have no waiting badge; the rail's
space and project waiting counts still count a hidden session.

Sets do not read `switchboard_control::is_dispatch_worker_op`, the
remote port's worker scope. `Scheduler::send` gives every ticket
request the same `<ticket>-<nonce>` op, a held stage's included, so it
would hide sessions the owner works in, and for older records it is
the guess the mark replaces. The remote scope stays as it was, so a
device's `sessions` listing and a set's `items` can differ.

The header draws a wrapping row of pills under the hours: "Hide
Dispatch's unattended", lit while it hides, then "Agents N", "Shells
N", "Services N", "Commands N", lit when shown, each drawn while its
count is above zero or its kind is hidden. An empty set that a filter
emptied says "The filters hide every session active in the last N h".
Script lines: `show-unattended <set> on|off` (`on` unlights the Hide
pill) and `show-kind <set> agents|shells|services|commands on|off`.

Known gaps: the headset and the web page draw no pills (the web page
lists no sets). The wire's `rule` carries only `hours`, so a CLI or
MCP reader of a `set` reply can see `items` leave out sessions active
inside that window with nothing in the reply to say why. Sessions from
before the mark read as not Dispatch's and leave a set only once quiet
for its window; one whose pane keeps printing, such as an old lane
service, stays as long as it does. A runner on an old image marks
nothing until it is restarted.

Activity (`AppCore::last_active`) is the latest of `last_seen` (the
launch, and every hook event), `last_event_at`, `last_stop_at`, and the
pane's last output, alive or exited, while tmux still holds the pane.
A live pane counts through what it prints, not by being alive, or an
idle shell would never leave. When the pane goes (a kill, a restart, a
stop, or the server dying), the core first raises `last_seen` to that
output time, so the session keeps its place until the window passes.
Every kind of session is included, Codex through its pane output.

Dismissing (the "×" on a card, "Dismiss" on a stopped card, "Kill and
dismiss" in a running card's menu) stores the session's activity time
on the set (`WorkingSet.dismissed`), so it stays off while it is quiet
and comes back by itself the moment it does something. A `SessionEnded`
event moves a dismissal in force up to the end, so the end a kill sends
does not bring the card back; Kill and dismiss is one core action
(`KillAndDismiss`) that stamps the dismissal and kills the pane.
Dismissals are pruned when their record is gone, ride along in the undo
window of a removal, and are not pruned by age, so widening the hours
does not bring back what was dismissed.

A rule set takes no pins by any path (`AddToWorkingSet`, `PlacePin`,
`NewWorkingSet { with }`, the control port's `SyncSet`, which answers
"the set is chosen by a rule"), is left out of the "Working sets" menu,
and has no Arrange. Its header shows "Sessions active in the last [24]
h" with the hours as a field. A set's workspace decides which sessions
it may hold through `target_in`, so a rule set made while Everywhere is
active covers every workspace with no code of its own. Clone and Move
to carry the rule and the dismissals. The control port's `set` replies
carry `rule`, with `items` the members laid out at 24 columns. Script
lines: `new-recent-set`, `set-hours`, `running-only <set> on|off`,
`card-scale <set> <percent>`, `dismiss-from-set`, `show-unattended`,
`show-kind`; all but the first
take a multi-word set name (every word but the last). Hours from any
sender are clamped to 1 to 720. The rail lists rule sets before hand
sets, each in record order (`AppCore::working_sets_in_rail_order`); the
control port's `set` replies keep record order.

Known edges: a pane that redraws forever (`top`, a clock in a prompt)
cannot stay dismissed past its next redraw; Kill and dismiss is the way
out. Rule sets are rule-only (no hand pins beside the rule's cards).
The keys and the controller step across a rule set's grid as drawn:
each frame the view reports its width (`AppAction::ViewColumns`, a
transient measurement that saves nothing), and the core lays the set
out at it before `grid::neighbour` picks the next card. Right from the
last card of a row does not wrap; Down from above the empty end of a
short last row goes to the nearest card below by centre line, as on a
hand set. Only the control port, which has no view, lays a set out at
24 columns (`RULE_COLUMNS`), as the core does before the first frame.

## Cleanup pass (2026-10-03)

One pass over the workspace with no change in records or wire
formats, and one change in behaviour: returning to an exited pane now
kills it through the same path as every other kill, so it first raises
`last_seen` to the pane's last output (and saves the record) as a stop
or restart already did. Otherwise: duplicated code merged into helpers (the core's running,
waiting-reason and host-error checks, the store's one atomic write, the
binary lookup, Dispatch's attempt lookups and `git -C` calls), comments
moved to the items they describe or brought up to date, fake fields
nothing read removed (`fakes::services()` builds the default set),
narrower visibility, the unused `fd-lock` dependency dropped, and seven
fewer tests, each removed or merged into another that already covers
it.

Known gap: `HookLog::compact` and `rotate_scrollback` are called only
from tests, so `events.log` grows without bound and the compaction the
hook section above describes does not happen yet.

## Test waits and times (2026-10-04)

A test that waits on a real process (a tmux pane, a child check, the
file index's thread) polls to a deadline through its file's helper and
never sleeps a fixed time before an assert, so a loaded machine makes a
test slower, not red. Dispatch's dirty-tree wait after an implementer's
response moved from a count of passes to the clock: five minutes from
the round's `dirty_since_ms`, which the record now carries (record
version 6), so a restart keeps the clock and the acceptance table steps
over it with `Env::wait`. Dispatch's integration tests skip the device
flush in `store::atomic_write`, which was most of their time on macOS.
`scripts/test-times.sh` measures every test serially against a budget
of 5 s a test, and the README records the slowest.
A test that waits on a child's setup waits on a marker the child
writes after that setup, because a deadline after the action cannot
order the action behind it: the check kill test waits for the inner
shell's `ready` after its `trap "" TERM`, and the long typing test waits
for the pane's `ready` after `stty -icanon` before it writes.
A test that says something does not wait for slow work holds that work
at a gate and asserts the order, not a duration: Dispatch's two take
tests stop a tree removal at a `Gate` that only the taker releases,
after its take returns, so a take that waited would leave the gate shut
and fail the test without a speed cap (#310). The `shell running` waits
in `tests/gate.rs` report the pane's status and the notices when they
time out, which tells a failed spawn from a pane tmux does not list.
Dispatch's tests read a check's group with `ps`, and a failed read
reports `ps`'s exit status, stdout and stderr; the one #565 failure at
the orphan test's `pgid` read was not reproduced under load
(`spikes/20261212-1111-ps-under-load`).

Known gap: tmux 3.4 on the Linux runner can leave a pane dead without
a status. The exit-code test accepts that on a tmux older than 3.5,
and CI (`scripts/ci-test.sh`) retries a failed test once and warns
`flaky:` when the retry passes. A test binary that crashes without
naming its failed tests fails CI with no retry.

## Frames while hidden (2026-10-04)

eframe 0.36 runs no egui pass while the root window is occluded or
minimized; it calls only `App::logic`, once per honored repaint
request. The tick, `pump` (the control port, the hook wake, the host
and hook-log polls), the tick's `request_repaint_after` re-arm and the
Dock badge therefore live in `SwitchboardApp::logic`, and so does
raising a session window the core asked for; `ui` only draws. Work
that must keep running while the window is hidden belongs in `logic`.
While hidden, eframe throttles repaints to one per 100 ms, so a
control request is answered within about 100 ms. Spike 12 has the
measurements.

The window counts as hidden when `ui` has not run since the previous
`logic` call, which is the condition eframe uses to skip it; a visible
popout keeps the root visible, by eframe's rule. Visible, every `logic`
call ticks and the host and hook log are polled once a second.
Hidden, `src/cadence.rs` backs the tick off to 5 s, and with it
everything that rides the tick, each up to 5 s late: every
`AppCore::tick` timer (notices, the update check, pairing and env-setup
expiry, trash undo, `workflow_tick`, the radial-menu dwell), captions,
the trust check, definition files, the Dispatch poll, the Dock badge,
pane death and remote change events. The radial dwell in particular is
not honoured promptly while hidden: a held stick sends no event, and a
controller event does not force a tick. The control port, controller
events and Dispatch answers are served on every `logic` call, so they
stay within about 100 ms.

A hook wake reads the event log at once, so a session that starts
waiting moves the badge within about 100 ms, but lists the host at most
once per second: `PostToolUse` fires per tool call, and a burst of
wakes gets one `list-panes` and one trailing list when the second ends.
On uncover the first `logic` still reads as hidden; `ui` sees that and
asks for one more pass, which lists the host, so the first visible
frame is at most one frame stale.

The saving is arithmetic, not a measurement: visible, about
`1 + N/2 + M/2` forks a second (one `list-panes`; a caption capture
every 2 s for each of the view's `N` running sessions; a trust capture
every 2 s for each of `M` running Claude Code agents whose state is
still unknown); hidden, about a fifth of that.

Known gap: the sleep and wake cycle and the Dock badge while hidden
were not measured; spike 12 lists the steps. A window merely covered by
others, rather than minimized or hidden, was not measured to be
reported occluded, so it may keep the visible cadence.

## Dispatch ticket page (2026-10-04)

A ticket's page is a header (title, actions, the meta row with the
lanes and the latest attempt's pull request as chips), the ticket's
pending decisions pinned under it on every tab, and a strip of tabs.
The chosen tab per ticket is `UiState.dispatch_ticket_tabs`, transient;
a tab click dispatches nothing. The meta row wraps by whole items: a
chip or the PR link that does not fit moves to the next row rather than
breaking inside, and the header and pinned decisions sit outside the
tab body's scroll. A long question folds past its first paragraph (see
"Long decisions fold").

- **Timeline**: `AppCore::ticket_timeline` groups rows newest first,
  a new group each time the stage changes. The rows are the runner's
  event log for the ticket, after the record's rows from before its
  first event less those the log has too, since a ticket in progress
  when the log began has its earlier history only on the record. The
  core marks the row each attempt's details (state, checks, PR,
  rewrite, rounds, session and artifact buttons, the chosen artifact
  as markdown) go under (`TimelineRow.details`): its end row, or its
  start row while it runs; attempts no row carries are listed last
  (`Timeline.earlier`). A decision row
  shows the decision's full question and answer, not the log's capped
  line.
- **Issue**: the title linked out, labels, the body as markdown.
- **Plan**: the plan as it stands, an open review's copy labelled
  with its round ("Reviewed copy, round 2: review open"), else the
  newest complete plan labelled with the stage that wrote it; an
  agent's prompt is still handed only complete files (`Ticket::shown`
  against `Ticket::input`). Then the plan review's rounds folded, each
  read when opened. While a plan review's `finalize` is pending
  (`dispatch::revisable`, which skips a workflow stage reviewing
  another subject), the tab pins the owner's note box and "Send my
  feedback" above the plan with the round count. Sending answers
  `revise` with the note, so Dispatch writes the round's feedback file
  and the tab lists it when it lands; Cmd+Enter sends, and an empty box
  sends nothing. On this page the pending card shows "Revise…" in
  place of `revise`, and no note box of its own; "Revise…" switches to
  the Plan tab and focuses the box, and the card's `finalize` and
  `park` send no note.
- **Notes**: every attempt's `notes` artifact, newest first, the
  newest open and the rest folded.
- **Review**: each code review attempt's rounds, their findings and
  responses folded, its summary, and what it did to the commits.
- **Changes**: per lane, the branch's commits over its base and the
  files it changes with their line counts, read through the
  `BranchChanges` port (`git log base..head`, `git diff --numstat -z
  -M base...head`, so a rename names both paths) on a thread when the
  ticket's `updated_ms` or the
  lane's range moves. The base and head are the status's lane, current
  every poll; the full ticket only adds the clone. The tree is the lane's worktree, or Dispatch's clone of the lane
  (`LaneView.clone`) once the worktree is removed. Open and Reveal are
  offered while the worktree stands. A click on a file's path opens its
  diff under the row (below).

Reads. The events read is `Body::Events { ticket, since }`; the runner
answers with the ticket's events after `since` from `events.jsonl`, the
highest seq it read as the next cursor, and the seqs this ticket's
`void` lines in the batch withdraw. The core caches them on
`DispatchState.events` with the cursor, and the ticket in full
(`Body::Ticket`, which alone carries `paths`, the plan review's round
files and each lane's clone) on `DispatchState.details`; both are
transient and fill on the page's first draw. The page asks only when
`AppCore::events_read_due` and `ticket_read_due` say so: connected, not in flight, and
not yet asked at the ticket's `updated_ms` from the status poll, so an
idle ticket costs nothing. `updated_ms` moves only when the ticket
changes in more than poll bookkeeping (settle counts, idle-poll
counters, a pull request's `checked_ms`), so a ticket waiting on a
decision keeps its place in the list and its "updated" time. A runner
from before the events read answers it `Failed`; the page then builds the timeline from the record
(attempts started and ended, decisions made and answered, restarts)
without a notice, and asks again when a runner reconnects. The single
ticket view is kept while the runner is away, so the plan and changes
still read. An artifact is read the same way (`artifact_read_due`,
`DispatchState.artifact_reads`): a failed read is said under its name
("Not written yet." for a missing file, since an agent writes its notes
after the runner hands out the path) without a notice, and asked again
once the ticket's `updated_ms` moves or its button is clicked. An
artifact with text is read again once the ticket's `updated_ms` moves
past the one it was read at (`DispatchState.artifacts_at`), since a
review edits its copy in place under one path; the old text stays
drawn until the new text arrives, and a failed re-read keeps it.
During a review `updated_ms` moves on each `revise` answer, revision
and `finalize` ask, so the copy is current whenever `finalize` is
asked. Times
read "3 min ago" with the local time on hover
(`cards::ago_ms`), the ticket table's too.

Known gaps:

- `DispatchReadArtifact` reads a path once, so a plan or notes file
  rewritten on an active ticket stays stale until the app restarts.
- `read_since` reads the whole event log on every events read; the
  log is never rotated.
- A failed artifact read is retried only on a change to the ticket
  other than poll bookkeeping, or on a click, so "Not written yet." can
  stay while an artifact settles.
- The Changes tab reads trees on this machine, so it cannot show a
  runner's on another machine.

## Supervisor sessions (2026-10-04)

A project whose live pipeline has a `[supervisor]` table gets one
long-lived Claude Code session that watches its tickets
(`dispatch/src/supervisor.rs`; the spec is "Supervisor" in
`docs/dispatch.md`). Built:

- The table (`guidance`, `read`, `setup` as one argv or several,
  `model`, `decides`), validated against the decisions Dispatch asks
  (`scheduler::DECISIONS`, held to the ask sites by a test) and the ones
  the file's gates ask; `stuck` is in the list but refused in `decides`,
  since its answer is the owner's. A template's `{decisions.<name>}` is
  checked against the same names only when a ticket takes the file,
  never on a running ticket's copy.
- `ProjectState.supervisor` (record v13): the workspace, the current
  session by Switchboard record id with its seed hash, the ones it
  replaced, an intent from the port, the one request in flight (made
  and recovered as a ticket's creations are), and the last error.
- `dispatch supervisor <project> [--fresh [--setup] | --resume |
  --kill [--reason]]`, `dispatch brief <project>`, and `dispatch
  events --follow --timeout <secs>` (exit 0 once something printed, 2
  when nothing came) for a supervisor's watch loop, beside `dispatch
  wait <ticket> --for move --since <seq> --timeout 540` as its watch on
  one ticket.
- The actor: `SWITCHBOARD_RECORD_ID` naming a project's current or
  past supervisor makes a command that supervisor's. It may read
  anything, `take` and `queue` on its own project, and `decide`,
  `park`, `resume --no-rerun` and `close` on its own tickets; a plain
  `resume` needs `rerun` in `decides`. Refused with exit 1: `restart`
  (unless `may` lists it, and even with it while the ticket runs a
  deploy), `run`, `worktrees <path>` and `--migrate`, `supervisor --fresh`,
  `--resume` and `--kill`, any verb not on the list
  (`supervisor::SUPERVISOR_VERBS`, held to `USAGE` by a test), and any
  other project. A `decide` outside `decides` saves a `Refusal` on the
  decision and logs a `refused` event (unless the running runner is
  another version; then the command gets the version refusal and
  nothing is saved), and its message names the
  owner's two routes (`supervisor::OWNER_ROUTES`). The answer's `by`, a
  ticket's `state_by`, its source's `taken_by` and an event's `actor`
  say `supervisor`.
- The control port's `session.resume` (non-replayable): resumes an
  agent's conversation with no terminal, leaves a running pane alone,
  and refuses a session that cannot resume rather than launching it
  fresh (`ControlAction::Resume`).
- The control port's `session.prompt` (non-replayable): `session.send`
  only when `AppCore::ready_for_prompt` allows it, checked and typed in
  one dispatch (`ControlAction::Prompt`), else a `Failed` naming the
  reason, which `SessionView.prompt_refusal` also reports. A key into a
  session's embedded terminal dispatches `AppAction::InputTyped`, a
  transient mark a submitted prompt clears. Dispatch's subscriptions
  deliver through it. A delivery leaves the message box's draft and
  the Prompt Box editor alone. Only the box's own Send
  (`AppAction::SendMessage`) settles its draft: it is cleared once the
  pane has the message, kept on a failed write, and given back to the
  editor on a failed editor write. A draft in a box does not hold
  deliveries off. Only keys in the embedded terminal do.
- The runner subscribes the supervisor to every active ticket of the
  project: `take` subscribes the new ticket (`by` `runner`, from the
  log's tail, with or without a supervisor seated), and each pass,
  before delivering, subscribes every Active ticket that has none, from
  one before its oldest `decision` line still waiting on the user when
  there is one, so a gate already open is delivered once. Parked
  tickets wait until they resume and closing or closed ones are
  skipped; an existing cursor is never moved. The seed no longer tells
  the supervisor to subscribe, which with `--since` would move the
  runner's cursor; `dispatch subscribe` stays for `--since`.
- The runner types each settled burst into its pane through
  `session.prompt`, which the core refuses unless
  `AppCore::ready_for_prompt` holds: a running Claude Code agent
  between turns by the same `between_turns` an owner's queued answer
  waits for, no trust question, no answer waiting, and no key typed
  into its embedded terminal within `TYPED_HOLD` (60 s) or since
  before its last submitted prompt, nor a `session.prompt` typed and
  not yet submitted (refused as "a prompt is being submitted", so the
  wait is not blamed on the owner). The check and the typing are one
  dispatch, and `SessionView.prompt_refusal` reports the same verdict
  so Dispatch asks with a query before it writes. A lost reply is sent
  again under the same op and answered from the operations log. The
  app keeps no queue: Dispatch's cursor is the queue, offered once a
  pass, so a delivery lands on the first pass after the `Stop`.
- A Fresh's `session.new` names the last session in `replaces`, so the
  new supervisor's card takes the old one's place on the owner's
  working sets, and each session is named `Supervisor · <project> ·
  <date> <time>` from its start in the runner's local time, while the
  Switchboard project keeps `Supervisor · <project>`.
- Dispatch's port: `supervisor-fresh` writes the intent the runner's
  next pass carries out; `ProjectView.supervisor` is the chip's data.
- The Dispatch page: a chip after each project's limits, `Supervisor ·
  working | waiting on you | idle | cold | asks to trust its folder |
  none`, with `seed changed`, `starting` and the error; Open, Resume
  (only for a record that can resume, since a return on any other
  launches it fresh with its first prompt), Trust, and Fresh behind a
  confirmation (`UiState.confirm_supervisor_fresh`). A decision card
  and the timeline say who answered.
- A rotation keeps one `## From the session of <date>` heading over the
  session's own text, replacing the ones earlier rotations left on top.
- `wait --for move` returns on what a supervisor acts on, and `--for
  any` / `--for move` return a burst: every match within two seconds
  of the last (ten at most), by the clock and by the lines' own times
  so a replay from an old cursor comes a burst at a time, ended at once
  by a decision and after the lines before it by a park or close,
  followed from the seq of the last event line.

Known gaps:

- The seed's subscribe lines changed, so a supervisor started before
  the runner followed every ticket reads "seed changed" until a Fresh,
  and until then its seed may still run `subscribe --since` and move a
  cursor the runner set.
- A ticket the supervisor unsubscribes is subscribed again on the next
  pass: it follows every active ticket.
- Keys typed into an outside terminal attached to the supervisor's
  tmux session are invisible to the typed mark.
- A draft left in the embedded terminal past `TYPED_HOLD` is still in
  Claude Code's input box: the delivery is pasted after it and both go
  in as one prompt, which arrives as the owner's `PromptSubmitted`, so
  the half-typed text reaches the agent and clears an ask as if the
  owner had sent it.
- After an Esc interrupt no `Stop` comes, so the pane reads busy and a
  delivery waits for the owner's next prompt and its `Stop`; after a
  `StopFailed` (a rate limit) it reads at a prompt until the next turn.
- A Fresh while a delivery is in flight drops it unsent and gives the
  new supervisor the same lines, which the old one may also have seen.
- An app that dies after typing a delivery and before writing its
  reply line has no record of the op, so the resend types it again;
  each line carries its seq.
- `deliver_answer` does not read the typed mark: an owner's answer
  given between a delivery being typed and its `PromptSubmitted` can be
  typed behind it, as with any `session.send`.
- Setup runs unconfined and under the writer lock, as a lane's setup
  does.
- With a non-default `DISPATCH_DATA_DIR`, the supervisor's commands
  need the variable, which its allow rule does not cover.
- The actor check is a guard against mistakes, not a boundary: an
  agent can unset the variable.
- A refused `resume`, `restart`, `runner`, `worktrees` or `supervisor`
  is an exit and a message, not an event, since no ticket carries it;
  a refused `runner stop`, `start` or `restart`, and a refused
  `restart <ticket>`, are kept on the project's record, unless the
  running runner is another version; then it is only logged.
- Project refusals are not in `dispatch-control`'s `SupervisorView`,
  so the app does not show them; only `dispatch supervisor <project>`
  does.
- `Restart` has no `by`: the park a supervisor's restart makes is
  stamped `supervisor`, but once the restart applies only the
  supervisor's report says who restarted the ticket.
- The flags pass the allow rules on the command line; whether a second
  `--settings` would have replaced Switchboard's hooks was not tried.
- An older app drops `replaces`, so the old card stays pinned and the
  owner re-pins the new supervisor by hand.
- Two Fresh runs within one minute make two sessions with the same
  name.

## The rail scrolls (2026-10-05)

The rail's head (the workspace menu, All sessions, Dispatch) is fixed
and its bottom (the listening indicator, Settings, Go to, and beside a
session Terminal, Files and Notes) is pinned; the middle, the working
sets and then the project list or a session's neighbours, scrolls
between them. Before, nothing bounded that middle, so a long list
painted over the bottom items. The project list and each project's
neighbours keep their own offset, so a visit to a session leaves the
project list where it was. A change of view scrolls the selected row
into sight once (`UiState::rail_followed`), the rule the working set
grid follows, so a manual scroll is left alone. The scroll bar takes
egui's defaults, as the file tree does: it shows only when the list
overflows and floats over the rows while hovered.

Known gap: the offset is not persisted, as the rail's width is not;
after a restart the rail starts at the top and follows the restored
selection.

## The Dispatch runner as a service (2026-10-05)

The Dispatch overview's standing line is a toggle. Start makes one
`Service` record named `runner` in the `Dispatch` project beside the
console (remembered as `Settings.dispatch_runner`, made again if
removed) and launches it; Stop kills it. The record's launch is
`Launch::Argv(["/usr/bin/env", "RUST_LOG=info",
"DISPATCH_DATA_DIR=<Dispatch data dir>", "SWITCHBOARD_DATA_DIR=<this
app's data dir>", "<dispatch>", "run"])` with Dispatch's data directory
as its cwd: no shell, and the pane's pid is the runner's. Both data
directories are explicit because the tmux server keeps the environment
it was started with, not this app's, so without them a runner started
from a dev instance could work on another Dispatch directory or make
its sessions in the production app.

The record's launch is otherwise frozen, so `DispatchConfigured` (sent
by `start()` before the first host listing) and every Start rewrite it
from the executable the app found. In the bundle that is
`Contents/MacOS/dispatch`, so a rebundle plus Stop and Start runs the
new build. Outside the bundle a bare `dispatch` (no sibling binary) is
refused with a notice, since nothing says which one would run, and is
never written over the record, so the reconcile relaunches the last
absolute `dispatch` a Start wrote rather than whichever one is on the
tmux server's `PATH`.

`autostart` is the toggle's state: Start sets it, Stop clears it. It is
written by the app on a click, never read from a project directory, so
the trust boundary is unchanged, and the startup reconcile relaunches
the runner exactly when the last toggle was Start. **This is the one
deliberate exception to "agents are never resumed automatically".** The
runner resumes nothing itself, but it reads an attempt lost with the
old runner and starts it again for an active ticket, so after an app
launch or a reboot agents start and spend money without a click. It is
accepted because Start is a standing, visible instruction to run
Dispatch, as typing `dispatch run` was; Stop withdraws it durably;
Dispatch's own slots and parks still bound the work; and nothing else
Switchboard launches at start changes. The Start button's hover says
so.

Stop clears `autostart`, closes the open run as killed and kills the
pane. A killed runner can hold `runner.lock` for a moment, and a runner
launched then exits 1. So the core keeps a transient
`DispatchState::runner_stop`: a Stop that killed a pane is `Stopping`
until a status arrives `RUNNER_LET_GO` (`DISPATCH_POLL`, the app's
two-second status poll, plus a second) after it; a Start in between
queues as `StartWhenStopped`. A silent answer then launches it. A
runner still answering with the app's pane gone may be the killed one,
slow to exit, or one the app did not start; the port cannot tell them
apart, so the queued Start is dropped with `RUNNER_STILL_ANSWERS`, which
says to Start again once it is gone, and its `autostart` cleared. A
Start while a runner the app did not start answers the port is refused
with `RUNNER_OUTSIDE`, which the disabled Start's hover repeats. The
row's state is `AppCore::runner_standing`, and the refusal is
`runner_refusal`, which both the click and the button read. Board-card
Start and Stop on the same record stay plain service actions and leave
`autostart` alone.

The runner's pane carries its record id and launch token, and its
children inherit the id. A command gate of a stage with `env` runs
under `switchboard-env exec --` with the token, so it resolves the
runner's grants (`switchboard-env grant --runner <set>`); every other
child of the runner has the token removed. Every child is built
through `dispatch/src/child.rs`, and a test fails when a
`Command::new` appears anywhere else in the crate's code.

The row reads `runner up · pid N · K ticket(s)` with Stop, `runner
starting…` while the pane runs but has not answered, `runner
stopping…` or `starting after the old runner stops…` during a Stop,
`runner up outside the app`, `runner gone; showing its last status`, or
`runner stopped`; stopped, it adds the last run's kicker (`exit 1 · …`,
`killed · …`). A Runner section above the console shows the live pane
while it runs and the tail of the last run's log when it does not.

Known gaps:

- Stop is `kill-session` mid-pass. A check or command reviewer runs in
  its own process group, so a Stop leaves it running orphaned; the next
  runner stops it by its recorded group before the checks start again,
  the lost reviewer fails its round, or the attempt is cancelled. Left
  running: a leaderless group with no `orphans_killed` entry younger
  than the stop limit, and a group whose spawn the Stop cut off before
  the save that records it. Stopping the groups on Stop, or a graceful
  stop, needs a signal handler or a port call in Dispatch.
- A Stop leaves a repository's first clone running: it has its own
  process group so it outlives the runner, and the next runner adopts
  it (waits for it, or completes it from its `exit` file). `dispatch
  health` shows it as `clone <name>: in progress for …s (process group
  N; stop it with kill -- -N)`. To give up on a clone, park every
  ticket waiting on it, then kill the group (`kill -- -N`; the recorded
  pid is the `sh` wrapper's, not git's, so kill the group, not the
  pid). A clone found by its command line, left by a runner from before
  this, is named by a plain pid and is never signalled by Dispatch. See
  "A first clone off the runner's pass".
- A Stop during a deploy leaves the deploy running. The next runner
  waits for its group rather than killing it: a park, a close or a
  `rerun` holds until the group empties or the owner answers `stuck`
  with `released`.
- No restart on a crash while the app is up; the runner stays down
  until Start or the next app launch, like every service.
- A rebundle or an update with the runner up no longer waits for
  `dispatch runner restart`: the app restarts a runner on an older build
  itself once no attempt is open, and otherwise offers Restart on the
  row (below). `dispatch runner restart` (the owner's, or a supervisor's
  whose table's `may` lists `runner`) still asks the app over the
  control port to kill the pane without turning autostart off and
  start it again once the old runner lets go, refused while a ticket
  runs a deploy. A supervisor that runs the bundle script is still
  stopped by its permission prompt.
- The runner's children inherit `SWITCHBOARD_RECORD_ID` and `TMUX`.
- `runner stopping…` ends on the first status `RUNNER_LET_GO` after
  the Stop, answered or not. A kill that fails leaves the pane running,
  and the next host listing shows it `Up` again. A killed runner that
  takes longer than that to exit still answers, so the row reads
  `runner up outside the app` until it exits, and a queued Start is
  dropped with a notice to Start again.

### The runner's build (2026-10-27)

A runner keeps the binary it started with when the file is replaced, so
after an update (the self-updating app included) or a rebundle the old
runner went on serving with the old code: a pipeline the new CLI
validated, with a gate's `question` naming `{decisions.*}`, reached the
agent with the fields as written. (The issue named the CLI 0.5.0; a gate's
`question` and `validate_decision_vars` are in v0.6.0, so the validating
binary was 0.6.0 or later.)

- **What a runner records.** `dispatch run` stats its own executable
  once, before its first pass, since after an update the path names the
  new file: `BuildId { version, mtime_ms, len }`, the version stamped by
  `dispatch/build.rs` from the app's `Cargo.toml` (the crate's own
  `0.1.0` never moves). It goes into `runner.json` and the `Status`
  reply's `runner`; a runner from before the field sends it blank.
- **Stale.** `dispatch_control::stale` compares the recorded build with
  the version wanted and the file on disk now: blank is `Unrecorded`, a
  different version is `Version`, and a different mtime or length (both
  known on both sides) is `Build`. Inequality only, never "newer": an
  install may keep the archive's times. A rebuild with the same mtime
  and length is undetectable until a content hash is recorded.
- **The app.** Before each status answer the app reads the `dispatch`
  beside it (`DispatchPort::build_on_disk`, on the port's thread) and
  sends `DispatchBuildOnDisk`; `AppCore::runner_stale` is the rule above
  for a runner that answers, the app's or one started outside it. Each status poll
  then tries `restart_stale_runner`. There is no pass boundary to
  restart at (the runner has no pause or handshake), so the safe moment
  is "no attempt is open on any ticket" (`runner_is_busy`), with one
  exception: a `gate-only` attempt whose ticket has a pending decision
  at its stage only waits on the owner, whose question survives on the
  record. The view's decision carries its stage, not its attempt, so
  the match is by stage; a deploy has no pending decision of its own
  while it runs, so it stays busy. Busy, one notice says the runner is
  older and that Restart on the row restarts it now. The automatic
  restart happens at most once per build on disk (`StaleGuard`): the
  file can itself be older than the app (`cargo run` after building only
  the app), and then one notice says the restarted runner still runs an
  older build. A new file on disk is a new key and one more restart.
  A runner started outside the app is named and labelled but never
  restarted by it (the app restarts only its own); one notice says so.
  Known gap: "no attempt open" covers agent panes, reviews, resolution
  passes and gates, but not a lane bring-up's rebase, a lane `setup`
  (`cargo fetch`) or a `gh` read, which are no attempt, and the restart
  is a tmux hangup the runner does not catch, so an automatic restart
  can end one of those mid-way. That is the exposure every by-hand
  `runner restart` has had; the recheck path recovers it.
- **Restart on the row.** While the runner is stale the row reads
  `… · older build` with a Restart button (`DispatchRunnerRestart`,
  `SWITCHBOARD_SCRIPT` line `dispatch-runner-restart`). It is refused
  while the runner is not the app's own, not up or a `gate-only` attempt is at work
  (the CLI's deploy refusal, `mid_apply`); an open agent attempt does
  not refuse it, since the owner who clicks accepts restarting it.
- **The CLI.** `dispatch health` adds a line comparing the runner's
  build with its own, which is the app's too since the bundle ships both,
  by version only: the CLI may be another copy of the binary than the
  runner's (a development build beside the bundled one), and only the app
  knows which file a restart runs. It never changes `ok` or the exit code. `dispatch brief` prints the
  same line. A command that writes a record (`health::writes`: `take`,
  `decide`, `park`, `resume`, `close`, `subscribe`, `unsubscribe`,
  `restart` without `--dry-run`, `report` with `--refresh`, `queue` with
  ticket ids, `worktrees` with an argument, `supervisor` with `--fresh`,
  `--resume` or `--kill`) is refused, before its route and with no
  override, while the running runner is another version
  (`health::mismatch`): `runner.json`'s build differs by the same rule,
  and a connect to `dispatch.sock` does not fail with "not found" or
  "refused". A connect is used rather than `ps` on the recorded pid,
  which a sandbox can stop and a reused pid fools; one that cannot tell
  keeps the refusal. The line names
  `dispatch runner restart` and, for a runner started in a terminal,
  the `dispatch run` to stop first with its last recorded pid. Two gaps:
  a starting runner binds the socket before `recover` but writes
  `runner.json` after it, so for those seconds the file's version is the
  previous runner's, and a write whose version matches that previous
  runner goes through; and the check is made before the writer lock, so
  a runner started between the two is not seen.
- **At run time.** `Vars::render_checked` refuses a pipeline template
  that names a `{decisions.X}` or `{decisions.X.note}` with no value:
  every decision a gate asks is set, empty while unanswered, so a
  missing one means a runner older than the pipeline file. A stage
  prompt or its guidance fails the attempt with `rerun`/`park` offered;
  a lane refresh's or a PR remedy's guidance fails that attempt the same
  way; a reviewer's or a fix round's prompt fails the reviewer or the
  round, and a rewriter's fails the message step; a gate's own
  `question` is asked without that block and the error logged, since no
  attempt exists to fail; a plan review's definition is rendered before
  the owner file or the attempt directory is written and parks the
  ticket. The check reads the template, not the output, so a
  note holding `{decisions.x}` cannot trip it. Other families
  (`lane.*`, `inputs.*`, `services.*`) keep `render`'s rule, since their
  keys are set only where they apply.

The thread's disk read travels on its own channel, ahead of the status
answer it goes with, rather than inside the answer: `DispatchDone` is
the port's one reply type for every call, and widening it for one body
would touch each caller for a pairing the channel's order already holds.

Not built: a pass-boundary handshake with the runner; the attempt key on
`DecisionView`, so the owner-wait match need not be by stage; a content
hash in `BuildId`; a version refusal that sees a starting runner before
it writes `runner.json`, or one made under the writer lock.

## Bracketed paste in the embedded terminal (2026-10-05)

A multi-line paste into a Claude Code session in the embedded terminal
arrived as one Enter per line: the vendored widget wrote the clipboard
raw, so Claude Code submitted the first line and the rest landed as
separate input. The widget now frames a paste in `ESC[200~` ..
`ESC[201~` whenever the terminal has bracketed-paste mode (DECSET 2004),
with line breaks as LF and ESC dropped inside the bracket, and each line
break as CR when the mode is off (patch 4 in
`vendor/egui_term/SWITCHBOARD-PATCHES.md`).

The widget always sees the mode on, because its pty runs a tmux client
and tmux enables 2004 at the client on every attach. tmux passes the
markers through to a pane that asked for 2004 and strips them for one
that did not, so a plain shell pane still runs pasted lines one by one.

Known gap: off macOS a plain paste still sends ^V (an upstream hotfix);
only Cmd+Shift pastes the text.

## Secret artifacts (2026-10-05)

A gate-only command stage writes artifacts: its command gets
`DISPATCH_WRITES_<NAME>` for each, and its exit 0 fails the attempt
when one is missing. An artifact may be `secret`: the attempt records
which names are, the port refuses to read one, the ticket page draws
it as a label, and it is deleted (`Attempt.forgotten`, a `forgotten`
event) when the ticket leaves its stage's hold range, when its attempt
is replaced, failed or cancelled, and when the ticket parks or closes.
Agent sessions get each input their prompt names as
`DISPATCH_INPUT_<NAME>`, carried on the Switchboard record
(`SessionRecord.env`) so a resume keeps it. `{inputs.<stage>.<name>}`
names one stage's artifact and has its own variable,
`DISPATCH_INPUT_<STAGE>_<NAME>`. Both forms read the reader's own
lane from a stage that runs per lane, and a root or joined stage that
names a per-lane file is refused when the pipeline loads. Dispatch's
own reads of `plan` and `notes` follow the same lane rule: the refresh
and remedy agents' plan, a lane's human gate's notes line, and the
review workflow's plan (the reviewer's and the fixer's `{plan}`, the
decisions section, the message rewriter's input). A joined or root
code review lists every lane's plan in all three when the newest plan
writer runs per lane: `{plan}` is each lane's path with its lane in
parentheses, the decisions come one block per lane, and the rewriter's
input has one line per lane. A root or joined
human gate and `report` list one file per lane when the newest writer
runs per lane, and the one file otherwise, and read complete files
only; a lane's refresh notes stand in for that lane only. `show` and
the port's `PathsView.plan_files` and `notes_files` follow the same
per-lane rule, but `plan_files` shows an open review's copy for its
lane (`scheduler::shown_lane_files`), since they show the plan as it
stands rather than hand it to an agent.

Known gaps:

- The `checks` log holds whatever the command prints, and is readable
  on the Mac's ticket page and on the disk unmasked; the remote port
  masks it (Remote client, "Ticket text masked").
- The file is chmodded 0600 after the command exits, not created so;
  the 0700 attempt directory covers the window.
- No secret on agent stages: an agent that wrote one would hold it in
  its transcript.
- The consuming agent's transcript: a tester that reads the file holds
  its contents in its Claude Code transcript, which Dispatch cannot
  forget.
- Switchboard's scrollback (`<data dir>/scrollback/*.vt`) and run
  logs, if the agent prints the file. Only the path reaches a
  Switchboard record (`SessionRecord.env`); the contents reach these
  files only through the agent's own output.
- A root pull-request remedy over per-lane plans gets no plan clause
  (`plan_clause` is one path).
- An agent launched before the lane rule, or before a joined review
  listed every lane's plan, keeps the plan its prompt was given, which
  may be another lane's or none.
- A session launched before `{inputs.<stage>.<name>}` had its own
  `DISPATCH_INPUT_<STAGE>_<NAME>` keeps its old environment on resume:
  one `DISPATCH_INPUT_<NAME>`, which may hold the stage-qualified file.

## Environment sets (2026-10-06)

Credentials for one child, from named sets, without a pane's
environment holding them. `Settings.env_sets` holds each set's
variables (secrets by name only, values under `set/<name>/<VAR>`) and
its AWS method (`vault`, `sso` or `static`). `Project.env_sets` and
`SessionRecord.env_sets` are the grants; a session resolves its
project's sets, then its own, later variables winning, and two sets that
both give an AWS method are an error naming both. Schema v12.

- **Resolution** is pull-only. `switchboard-env exec -- <command>`
  sends `env.resolve { session, token }`; the app checks the token
  against `SessionRecord.token_hash`, resolves with
  `core::env::resolve_sets` and the Keychain at that moment (values are
  never cached), and answers the pairs. The binary removes the token and
  any `AWS_VAULT` from the child, and when a set gives an AWS method
  every ambient AWS key, token and profile variable too (the CLI prefers
  ambient keys to `AWS_PROFILE`); then it adds the pairs, and for
  `vault` runs the command under `aws-vault exec <profile> --`, for
  `sso` checks `aws sts get-caller-identity --profile <p>` first and
  sets `AWS_PROFILE`, and for `static` refuses unless the sets supply
  `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. `env.resolve` is a query, so it never reaches the
  operations log; `session.screen` redacts a set's secrets too.
- **Tokens.** The app makes a token (two v4 uuids) at every
  `Effect::Spawn`, dispatches `RecordTokenIssued` so the hash is saved
  before the pane exists, and sets `SWITCHBOARD_RECORD_TOKEN` in the
  pane's process; the spawn script removes it from the tmux session
  environment. A pane that outlives the app still resolves; a relaunch
  replaces the hash.
  The port's clone takes the sets Dispatch names, the planner clone gets
  none, and the user's own clone keeps the source's (it continues the
  same conversation, as it keeps `env`); all three start with no hash.
- **Port launches with sets.** `session.new` and `session.clone` attach
  `env_sets` only with a `proof` (`LaunchProof { session, token }`)
  naming `Settings::dispatch_runner` and the token its latest spawn was
  given, and only sets stored and granted to that record. The setup
  window is not asked for, since Dispatch launches unattended; the
  owner's approval is the `switchboard-env grant --runner` already
  made. A request without the proof, or with a set the runner lacks, is
  refused before any record is made, naming the set and the grant to
  run (`--session` afterwards for a session started without it,
  `--runner` for a set the runner lacks). Dispatch adds the proof in
  `Runner::call` on the way out, so no ledger entry holds the token; a
  request naming no sets needs none. `env.runner` answers the runner
  record's granted set names, for `dispatch check`.
- **Setup** is `switchboard-env set create|var|secret|aws`, `grant` and
  `revoke`, accepted only within `ENV_SETUP_WINDOW` of the settings
  menu's Unlock environment setup (transient, closed by `Tick` and by a
  restart). A secret's value comes from the terminal or a pipe, never
  argv, and never travels in an upsert.
- **Dispatch.** `env` on an operator and a stage; an agent launch
  carries the union on `session.new` / `session.clone` and one prompt
  sentence naming the absolute `switchboard-env` beside `dispatch`.
  Validation refuses `env` on a non-claude operator, and on a stage
  whose agent, implementer, or the policy's rebaser or fixer is one.
- **Off the argv.** `spawn` writes its `new-session -e …` line to the
  tmux client's stdin after `start-server` (spike 18), so no value,
  launch token or pane command shows in any process listing. The same
  script turns tmux's message log off first and removes the token and
  the secrets from the session environment after.
- **Spike 14.** A pane's `-e` variables reach a grandchild. Check (e),
  whether Claude Code with Dispatch's launch flags runs
  `<abs>/switchboard-env exec -- true` without a permission prompt, and
  check (d), the `aws-vault exec` form against a cached session, were
  not run; the spike README has the commands. Until (e) is run, no
  allow rule is passed, and the fallback (`OperatorKind::env_flags`,
  `SessionClone.args`) is unbuilt.

Known gaps:

- No GUI editor for sets and grants; `switchboard-env` is the editor.
- The global and project layers still live in the pane's environment
  (over stdin, not argv).
- A `switchboard` server started by an older build keeps that spawn's
  values in its argv until it exits; killing it ends every session on
  it, and the values that appeared there should be rotated.
- An expired SSO session is reported, not refreshed.
- Codex operators are refused `env`: their sandbox may not reach
  `control.sock`.
- `env.resolve` writes no audit line.
- A pane launched before tokens cannot resolve until it is relaunched.
- A runner started outside Switchboard fails every `env` gate, and its
  launches with sets are refused.
- The runner's proof stops a socket client without runner credentials,
  not a same-user process that obtains the runner's environment and
  presents its token with the runner's record id.
- The runner's grants serve every `env` gate it runs; a stage's `env`
  names on a gate are not consulted.
- An older app drops `env_sets` from `session.new` silently, and
  ignores the `proof`.
- An aws-vault prompt cannot be answered from an agent's Bash tool.
- Scrollback holds whatever a child prints.

## Asking the owner (2026-10-07)

A session can say it waits on the owner without a hook to say so: an
agent that ends its turn on a question, or a supervisor with a call to
make. `switchboard-ask "<one line>"` sends `session.ask { session,
token, message }`; `switchboard-ask --clear` sends it with no message.
Schema v14.

- **The record.** `SessionRecord.asking: Option<Ask>` (the message, cut
  to its first line and `ASK_MAX_CHARS`, and when the app took it),
  separate from `waiting_on`, which Dispatch sets and clears after every
  answer, so neither clears the other. The token is checked in the core
  against `token_hash`, as `env.resolve` checks it; a blank message is
  refused rather than read as a clear.
- **Showing it.** While the pane runs, an ask makes the card read as
  waiting on you and counts toward the Dock badge, the rail and the hand
  controller even after a Dispatch status has arrived (it is not
  Dispatch's decision). The message is the waiting reason on the board
  card, the working-set card (which now reads `waiting_reason` like the
  board), a lane agent's card on the Dispatch page, and the port's
  `SessionView.waiting_reason`. `AppCore::standing_ask` gives the whole
  message while the pane runs, and the surfaces read it so the ask is
  never hidden behind a reason that blocks the pane on top of it. The
  session page shows it whole on a wrapped line under the header with
  "Dismiss question", and the supervisor's ask has a wrapped line of
  its own under its project's row (`SupervisorChip.ask`; the chip's
  `reason` is `None` when it is the ask). The board card, the
  working-set card and the lane agent's card show it under a waiting
  reason that differs ("permission for Bash"), through
  `AppCore::ask_beside_reason`, which is `None` when the reason already
  is the ask; the board card clamps it to two lines and the working-set
  card to its body, so the whole question is on the session page.
- **Clearing it.** The owner's next typed prompt, sent while no turn is
  open and later than the ask (a prompt from the turn that asked does
  not count), the cards' "Dismiss question" (`DismissAsk`, the session
  is not told), the session's own `--clear`, or any new spawn of the
  record. What does not clear it:
  - A background task's notification or a harness reminder. Where
    Claude Code runs `UserPromptSubmit` for these, the tagged text is the
    `prompt`. The helper writes `"injected": true` on the line when the
    prompt, less leading whitespace, starts with `<task-notification>`
    or `<system-reminder>` (spike 17: the payload has no field naming
    the origin), and the adapter reads that as `PromptInjected`, which
    sets the session working and leaves the ask. The prompt itself is
    never written.
  - A prompt the helper reads as typed while a turn is open (the
    record's activity before the event is `Working`): the turn guard. A
    reminder the helper could not flag arrives inside the turn it
    interrupts, so it cannot pass for the owner's reply, even after an
    earlier injected turn has stopped. A `SessionStart` sets `Working`
    without opening a turn: Claude Code runs it on `/clear`, `/compact`
    and `/resume` as well as at launch, with no `Stop` after, so the
    record is marked in a transient `started` set that the next hook
    event setting an activity drops, and the guard ignores a `Working`
    it set. A
    `SessionStart` inside an open turn (an automatic compaction) keeps
    the turn open.
  - A prompt sent with `session.send` over `control.sock`, such as
    Dispatch's dirty-tree nudge. The send marks an asking session in a
    transient `relayed` set, only while the pane runs, since nothing
    reaches one that is gone; the next typed prompt event consumes the
    mark and leaves the ask, and a new spawn drops it. The app's own
    message box and Prompt Box (`AppAction::SendMessage`) set no mark, so
    the owner's sends clear. So does a send from a paired device, by
    `/send` or the draft's Send: the remote port serves it as the owner's
    and it reaches the core as `ControlAction::OwnerSend`, which sets no
    mark. The origin is the channel the app read the request from, set in
    the app and never a wire field, since any socket client could set
    one: everything on `control.sock` is a tool's, `session.prompt`
    included, even from a pane holding its launch token.
  - A prompt a workflow sends on its own account: a reviewer's
    `review_first` or `review_round`, the planner's `respond` after a
    Changes verdict, a Continue re-prompt, and the `/compact` at a
    Compact hand-off. Each marks an asking session the same way
    (`AppCore::mark_relayed`, shared with `session.send`). The owner's
    own words through a workflow (`respond_to_user` for a note,
    `workflow.object`'s objection, the `owner_round` a rerun opens with)
    set no mark and clear the ask as a typed send does. A send that
    becomes a launch's first prompt sets no mark either: the spawn
    clears the ask.
- **The supervisor.** Its seed gains one line telling it to run
  `switchboard-ask` before it stops on something the owner must answer,
  and its launch flags the allow rules `Bash(<abs>/switchboard-ask:*)`
  and `Bash(switchboard-ask:*)`, all only when the binary sits beside
  `dispatch` (by name since #695, "Helpers by bare name"). The line is
  in `seed_hash`, so a running supervisor reads "seed changed" until a
  Fresh.

Known gaps:

- Spike 14 check (f), whether the supervisor's allow rule runs
  `switchboard-ask` without a permission prompt, has not been run; the
  spike README has the command. A prompt would be answered once per
  supervisor. When `<abs>` holds a space the seed names the binary
  single-quoted while the rule names it bare, so if Claude Code matches
  the rule against the command as typed, that path may prompt even
  after (f) passes; (f) runs an unspaced path only.
- A supervisor started before this asks nothing until a Fresh picks up
  the new seed.
- Lane agents are not told about `switchboard-ask`; their prompts come
  from the pipeline.
- A reminder injected while the pane is blocked at a mid-turn
  permission or question prompt (`WaitingOnYou` with a turn open) reads
  as typed if it carries neither tag, and clears the ask.
- A reply typed after an Esc interrupt: Claude Code runs no `Stop` hook
  on an interrupt, so the activity stays `Working` and the guard refuses
  the reply. The ask stands until it is dismissed or a prompt follows a
  later `Stop`. Spike 17 did not measure whether an interrupt fires any
  other hook.
- The `relayed` mark is transient. A send to a running pane that never
  becomes a prompt (Claude Code drops it) leaves the mark until the
  owner's next prompt, which then leaves the ask; a restart between a
  send and its prompt loses the mark, and the send clears the ask. The
  hand-off `/compact` is such a send if the hook does not report it as
  a prompt (not measured). A mark pushed for a Codex reviewer is never
  consumed, since Codex reports no hooks; it goes with the record.
- The `started` mark is transient too, while the record's `Working`
  persists. A restart between a `SessionStart` outside a turn (a
  `/clear` after the ask) and the owner's reply loses the mark, the
  guard reads the reply as typed inside a turn, and the ask stands
  until it is dismissed or a prompt follows a later `Stop`.
- The owner's reply sent from the message box while an injected turn
  runs reads as typed inside an open turn, and the guard refuses it.
  The ask stands until it is dismissed or a prompt follows that turn's
  `Stop`.

## Structured asks (2026-10-07)

A Claude Code session may ask for an answer of a shape, and the owner
answers on the card rather than in the pane. `switchboard-ask
"<question>"` takes `--confirm` (Yes or No), `--choice "<option>"` once
per option, or `--text` (one line of the owner's own); the wire's
`session.ask` gains `ask_kind` and `choices` (not `kind`, the request's
tag). Schema v15.

- **The record.** `Ask` gains `kind: AskKind` (`Note`, `Confirm`,
  `Choice(options)`, `Text`; older files read as `Note`, the plain ask
  above) and `answer: Option<String>`, the owner's answer while it
  waits to be sent. A choice takes 2 to `ASK_CHOICES_MAX` (6) options,
  each cut to its first line and `ASK_CHOICE_MAX_CHARS` (60), none blank
  or repeated. Any kind but `Note` is refused from a record that is not
  a Claude Code agent, since only Claude Code's `Stop` hook says when
  the answer can go in.
- **Answering.** The board card, the session page, the supervisor's
  line on the Dispatch page and a lane agent's card draw Yes and No, a
  button per option, or a line and "Send answer" under the question
  (`AppCore::answerable_ask`). A click dispatches `AnswerAsk { id, at,
  answer }`, where `at` is the ask's, so a click on an ask that was
  answered by a typed prompt, replaced by a newer ask, dismissed or
  cleared is refused with an info line; one on a pane that stopped
  since is refused as not running, and the ask stays. An answer that
  does not fit the kind is refused. A text answer's draft is kept with
  the `at` of the ask it was typed for and emptied when a newer ask
  shows. The working-set card shows the question but takes no
  answer; its body is clipped.
- **Between turns.** The answer goes into the pane as one typed line,
  `Owner answered "<question>": <answer>`, only when the pane runs and
  sits at its prompt: activity `Idle`, or `Working` from a
  `SessionStart` outside a turn (the `started` mark). An MCP dialog's
  `elicitation_complete` or `elicitation_response` notification sets
  `Working`, not `Idle`: the turn it interrupted goes on. A permission
  prompt, an `AskUserQuestion` or a failed stop (`WaitingOnYou`) is not
  between turns: keys there would answer that dialog. Otherwise the
  answer is kept on the record, and a second answer replaces it.
- **Delivery, at most once.** `deliver_answer` runs at every `Stop`
  and for every record holding an answer on every host poll. The
  second covers a restart: the app polls the hook log before tmux, so a
  replayed `Stop` lands while no pane reads as running; it still sets
  the record `Idle`, and the first host list sends. The ask clears in
  the same step that emits the send, and the save precedes the send in
  the effects, so a crash or a failed write loses the answer rather
  than sending it twice (a duplicate prompt is a paid turn). The send
  is `Effect::SendAnswer`, which the app writes like `SendInput`, and
  like it settles no draft: only the box's own `SendMessage` does. It
  ends a pending discard's undo like any send, and sets no `relayed`
  mark; the prompt it starts comes back between turns with no ask left
  to clear.
- **The typed reply wins.** A prompt typed between turns clears the ask
  and any answer on it, as before. When that drops a stored answer
  (after a failed stop), an info line names it: sending it after the
  owner's own reply would be a second, stale one.
- **The supervisor.** Its seed line on `switchboard-ask` names the
  three flags and the shape of the reply. It is in `seed_hash`.
- **Measured** (spike 19, Claude Code 2.1.293): an answer typed between
  turns and one held through a turn each arrive as the next user
  message, submitted once.

Known gaps:

- Codex panes and shells take plain asks only.
- Only Dismiss question or a new spawn clears a Codex agent's ask.
  The terminal status described below cannot identify the sender of a
  prompt.
- A pane that dies with an answer pending loses it: a new spawn clears
  the ask.
- A failed write loses the answer; the error toast ("send input to
  <host>") is what remains, and the owner retypes it in the pane.
- A new `switchboard-ask` in the same turn replaces the ask and a
  pending answer with it.
- A running supervisor learns the flags only after a Fresh.
- The card keeps reading "sent when the turn ends" for an answer that
  will not go out until the owner dismisses it:
  - an Esc interrupt runs no `Stop` hook, so the activity stays
    `Working` and an answer stored in that turn waits for a `Stop` that
    does not come;
  - the `started` mark is transient, so after a restart an answer
    clicked at the prompt that follows a `/clear` reads the pane as mid
    turn and is stored, and no `Stop` follows to send it.
- By design: after a failed stop the owner's typed prompt drops a
  stored answer rather than send it after the prompt; an info line
  names the dropped answer.

## Multi-line sends paste (2026-10-07)

A message with a blank line, sent from the message box or Prompt Box,
reached Claude Code cut short: `write_line` typed the text with
`send-keys`, so each LF arrived as typed input and a blank line
submitted the part before it. `write_line` now sends text that holds a
line break as one paste, `load-buffer -` then `paste-buffer -p -r -d`
(spike 15): tmux brackets it in `ESC[200~` .. `ESC[201~` only for a
pane that asked for bracketed paste, so a shell or service never sees
the markers; `-r` keeps LF, and `-d` leaves no copy in the server's
buffer list. The text goes over stdin, never a command line. Line
breaks go as LF and ESC is removed first, the same rule as the embedded
terminal's paste. Single-line text is still typed. Enter follows as a
separate write after the paste returns, so it lands after the closing
marker and submits once. Dispatch's `session.send` and the handoff
prompts go through the same call. Claude Code records such a message
inside `<pasted_content>` tags, as it does any paste. The items card's
send with a message or an own-words answer is typed instead, line breaks
and all (`ProcessHost::send_typed`, "Standing items" below), so the agent
reads it as the owner's.

## File links in the conversation (2026-10-08)

A path an agent writes in its prose is a link that opens the file in
the full document view. It links in the agent's messages and in each
turn's final answer, never in the user's prompt or the tool rows. A
token links when it is path-shaped (it starts with `/`, `~/`, `./` or
`../`, holds a `/`, or is a bare `name.ext`; it has a letter and no
`://`), whether in prose or as a whole code span, outside code blocks,
links, images and headings, and when it names an existing regular file.
A `:line`, `:line:col` or `:line-line` suffix gives the line.
Punctuation a sentence hangs on the end is dropped. A token right
after `!` is not linked, since `![..](..)` would draw as an image.

An absolute path is taken as it is and `~/` is under home. A relative
path is tried under the session's project root, then under the
session's working directory. The file opens under the project whose
root holds it most closely, so Pin works for a file of any project, and
under the session's own project when no root does
(`AppAction::ShowFileRef`). The line rides beside the view in the core
(`document_line`, with a request number so a repeat click scrolls
again) and is cleared by every other show, the same file's from the
file tree too, and by Back; nothing about it is saved.

A text file is drawn unwrapped in the full view, so each source line is
one row: it scrolls to the line with three lines above it and marks the
line with a faint band, and the header shows `path:line`. The previews
in working sets and workflows still wrap. A Markdown file opens at the
top, since rendered Markdown has no line map.

The finder and the rewrite are pure, in `core::file_refs`; whether a
path exists is `adapters::files::existing_file`, a `stat` per token on
the UI thread. It is made the first time a message text is drawn and
cached per record and text hash in
`UiState.file_links` for as long as that text is in the conversation.
A re-read of the transcript keeps the entries of texts still there, so
only new messages are scanned. A file created after its message was
first drawn links only after a relaunch.

## Active document card (2026-12-09)

A hand set can hold one active document card, which shows the file a
link on another card of the set last named. It is added from the set's
header ("Add document card", shown while the set has none) or with the
`add-document-to-working-set [set]` script line. Its target is the unit
`PinTarget::ActiveDocument`, so a set holds it once; a rule set and a
set the control port made (the Dispatch set, which `set.sync` redraws)
refuse it. What it follows is stored on the set,
`WorkingSet.active_document` (`views.json` v10): the owner project and
the absolute path. Taking the card off leaves the field, so putting it
back shows the same file; while the card is off, nothing reads it.

Links on cards: a session card's rendered final answer, and an items
card's item bodies and folded-open detail, link the files they name by
the rule of "File links in the conversation". A session's relative path
is tried under its project root, then its working directory; an items
card's under the standing agents' project root, then the agent's own
directory, and only while the agent has a live record. A dotenv file
(`.env`, `.env.*`, `file_refs::is_dotenv`, which compares names as the
remote port does) is never linked there, and the core refuses one. The plain activity line, a shell's tail, the
prompt, the item titles and the reason line do not link. The cards keep
their own cache, `UiState.card_links`, by card and text hash, started
over past 400 texts; the session view's `file_links` is pruned against
one conversation and is not shared.

A click sends `OpenFileLink { set, from, path, line }`. The owner is the
project whose root holds the path most closely, else the project of the
card the link was on (a session's, or the live standing record's); with
neither, nothing happens. With an active document card on the set, the
file loads into it (a `SaveViews`) and the set stays on screen;
without one, it opens in the full document view as the session view's
link does, at its line. The card draws the file as a file card does:
Raw/Rendered, Wrap/Sideways, Open in app, Take off, and the title's
working-set menu while the file is under its project's root; its title
and an Open button show it in the full document view. Empty, or with
its project gone, it says "Click a file path on another card to read it
here."; a deleted file shows "Cannot read this file" and the card stays.

Known gaps: the web page and the headset get no card (`pin_view`
leaves it off the wire, as the items card, since an installed client
fails the whole set on an unknown case); there is no document window
on the Mac; the line a link names is lost on the card, which shows the
file from its top; a dotenv path named in the session view's prose
still opens there; while arranging, the cards are disabled and a link
takes no click; and the card adds one more half-second stat of the kind
every file card's preview already makes, not measured on a card-heavy
set.

## A file's diff on the Changes tab (2026-10-08)

A click on a changed file's path on the ticket page's Changes tab shows
its `base...head` diff under the row; a second click closes it. One
file is open per lane, which lives in `UiState.ticket_diff_open`
beside the expanded folds, so a relaunch shows none.

The diff is read through `BranchChanges::diff` with pinned flags:
`git --literal-pathspecs -c core.quotepath=off diff --no-color
--no-ext-diff --no-textconv -M --unified=5000 base...head -- path
[old_path]`. The path comes from numstat, never from a diff header, and
goes after `--` as a literal path, so `[id]` or a leading `:` in a name
is never a glob or pathspec magic. Output over
1 MiB is not parsed, and a diff body over 5000 lines (`DIFF_LINE_CAP`)
is `TooLarge`; both say "Too large to show here".

The context equals the cap, so a file under it comes back as one hunk
holding the whole file, and folding is a pure view over its context
runs (`core::diff::runs`): a run between two changes keeps three lines
each side, a leading or trailing run keeps the three nearest the
change, and a fold that would hide fewer than four lines is not made.
Expanding a fold is view state and never reads git again; it is keyed
by the new-side number of the fold's first line, so it stays with those
lines when the head moves and the diff is read again.

`adapters::diff::parse` is a hand-written reader of that one format:
the extended header (`new file mode`, `deleted file mode`, `rename
from`, `Binary files`), then `@@` hunks numbered on both sides, `\ No
newline at end of file` flagging the line before it, and an empty line
read as blank context (`diff.suppressBlankEmpty`). The crates looked at
either have no notion of git's extended headers or are unmaintained.
Changed words are marked on the read thread: each run of removed lines
is paired with the added run right after it, line by line, and each
pair goes through `similar`'s word diff with its default config (no
deadline, so the marks are deterministic). A pair with a line over 500
bytes, or with fewer than half its words equal, is a rewrite and gets
no marks.

The core holds each diff in `DispatchState.diffs` by ticket, lane and
path, with the `DiffRange` it answered: the lane's tree, base and head,
and the ticket's `updated_ms`, since the head may be a branch name that
never moves. `ReadFileDiff` is sent only when nothing is on its way and
nothing good is held for that range; the page asks
`AppCore::file_diff_due` each frame, so a moved head re-reads while the
held diff stays drawn. A failure is not due again at the same range;
Retry dispatches the read, which the core then sends. The read is an
`Effect::ReadFileDiff` that the app runs on a thread of its own and
drains in `logic` as `FileDiffRead`, repainting every 50 ms while one
is out. Nothing is saved.

The diff draws each run as one highlighted block, unwrapped and
scrolling sideways per hunk, beside a gutter of old and new line
numbers in the same font. Added and removed rows are tinted full width
(`diff_add`, `diff_del`) and their changed words take `diff_add_word`
or `diff_del_word`. While the lane's worktree stands, a new-side number
opens the tree's file at that line (`AppAction::ShowFileAt`), under the
project whose root holds it most closely, else the ticket's
`root_project`, else the active one. The `ticket-diff <id> <lane>
<path>` script line opens a file's diff.

Known gaps:

- The gutter jump opens the worktree's file at head's line number, so
  uncommitted edits in the tree can shift it.
- A removed lane with no clone shows nothing, as the list does.
- Only egui's built-in languages are coloured; everything else is
  plain.
- `DispatchState.diffs` is never evicted while the app runs.
- No side-by-side view yet.

## Held stops (2026-10-08)

A Claude Code `Stop` ends a turn, not always the work: an agent can end
its turn with a background agent or shell still running, or with a
`ScheduleWakeup` set, and write its file in a later turn. The `Stop`
payload says so in `background_tasks` and `session_crons`
(`spikes/20-stop-pending`). The helper keeps each task's `type`,
`status` and `agent_type` and each cron's `schedule` and `recurring`,
never a description, command or prompt, and writes them as `tasks` and
`crons` on the `Stop` line. The hook adapter turns them into a
`StopPending` (task kinds, wakeups with a fire time read from a one-shot
`M H * * *` schedule in local time) on `EventKind::Stopped`.

The record keeps the last snapshot as `SessionRecord::pending_at_stop`:
replaced on every `Stop`, cleared on `SessionStart`, `StopFailure`,
`SessionEnd` and a new spawn. `StopPending::held_until(stop)` is the
rule, in one place, read through `SessionRecord::held_until`: a one-shot
wakeup holds until its time plus `STOP_GRACE`, but never past
`WAKEUP_HOLD` (65 minutes, `ScheduleWakeup`'s longest delay and its
rounding) after the `Stop`, so a schedule whose minute had passed by the
`Stop` and rolled to the next day cannot hold for a day; background
work, a recurring cron or an unreadable one holds for `BACKGROUND_HOLD`
(30 minutes) after the `Stop`; the later of the two wins. The card still reads idle, with "idle: N pending" as
its state text, so a held agent never counts as waiting on you and a
`session.prompt` is not refused as busy.

The app's plan review (`fail_if_stopped`) fails a round only once the
grace is past and the agent is not held (its pane runs and the hold is
in the future); the stall notice and mark are skipped while held. The
control port's session view carries `pending`, `wakeup_at_ms` and
`held_until_ms`. Dispatch's `held(view, now)` resets the idle count on
the missing-artifact path only (stage agent, reviewer, implementer,
rewriter): a present artifact completes as ever, and a `working` card is
still `busy`. While held, the attempt records `held` per session, which
`dispatch show` prints; a failure after the hold ends names what the
last `Stop` still listed.

A subagent's hand-back and a fired wakeup start a turn the owner did
not type, so the helper writes `injected` for both and an open ask and
a waiting card answer survive them. The hand-back is recognised by its
`<agent-message` tag. A fired one-shot wakeup carries no tag: its prompt
is the cron's `prompt` verbatim (spike 20), so on every `Stop` the
helper writes an FNV-1a hash of the session id and each listed cron's
trimmed prompt, never the text, to `crons/<session_id>` (0600, temp file
and rename), and a `UserPromptSubmit` whose hash is in that file is
injected. Each helper call is its own process, so the file is how the
`Stop` reaches the later prompt; the log keeps only the verdict. The
file is replaced on every `Stop` (removed when the list is empty or
unreadable), removed on `SessionStart` and `SessionEnd`, since crons
belong to one `claude` process, and any file older than 24 hours is
swept on each `Stop`, which covers a pane killed without a
`SessionEnd`.

Known gaps: there is no "the session is alive: wait" answer, so a pane
still holding when the cap runs out fails into `rerun | park`. Only a
one-shot wakeup is claimed: a recurring `CronCreate` and a `/loop` are
unmeasured, so whether they fire their listed prompt verbatim is
unknown. A prompt the owner types byte for byte like a listed cron's
reads as injected. A wakeup that fires after a `/compact` and before
the next `Stop` reads as typed, because the `SessionStart` dropped the
file.

## Evidence directories (2026-10-09)

A stage may keep the files it produced beside its notes, mainly a
tester's screenshots, in one evidence directory:
`writes = ["notes", { name = "evidence", dir = true }]`. It is not a
file artifact: `Stage::write_names()` leaves it out, so nothing that
assumes a file (the missing-artifact check, the artifact buttons, the
port's inline read) sees it, and no other stage reads it. The attempt
records it as `Attempt.evidence`: made under the attempt directory,
mode 0700, before the launch; `{evidence}` in the prompt and
`DISPATCH_WRITES_EVIDENCE` in the session's env (kept on the session
record, so a resume keeps it), the same variable for a gate-only
command. While the writer settles, the directory is one settle entry
(total size, newest time); when it finishes, one walk that never
follows a symlink lists its regular files, with anything over
`evidence_file_mb` or past `evidence_attempt_mb` kept but not listed.
Readers take the recorded listing and never walk the directory, so the
ticket page, `show`, `report` and `dispatch evidence` agree, after a
sweep too; an open human gate's is recorded again on every pass
("Evidence at a human gate"). The
`tried` question names the count.

A closed ticket's directories are removed `evidence_keep_days` (30)
after `close.closed_ms`, by a sweep the runner runs once a day, or at
close with `dispatch close --drop-evidence`; the attempt keeps
`evidence.swept` and the event log an `evidence-swept` line. The
ticket page lists each file with its size and age, Open only for
documents and images (`evidence_opens`, since an agent's file has no
quarantine flag), Reveal for every file, and View for `.md` and `.txt`
through the port, which reads an evidence file only up to 768 KiB,
the same bound as every ticket file.

Spike 21 measured which writes reach the directory unasked: the Write
tool does under the attempt directory's existing allow rule; Bash `cp`,
`mv` and `mkdir` ask even with `--add-dir`, so no flag was added; a
Playwright MCP screenshot reaches it only when the operator's server
runs with `--allow-unrestricted-file-access`, the owner's choice.

Known gaps: a runner on another machine records paths that do not open
here. Codex is refused, since it writes only inside its cwd. Images are
not drawn inline. Keep days are read from the ticket's copy, so
shortening them does not reach older tickets. Bash copies into the
directory ask for permission, and a screenshot needs the Playwright
flag above.

## Long decisions fold (2026-10-10)

A decision card draws its question's first paragraph (up to the first
blank line) always. The rest is drawn whole when it is 8 lines or
fewer, counted by newlines so the default does not depend on the
window's width; past 8 it folds behind a "… N more lines" toggle that
reads "Show less" when open. The toggled state is
`UiState.dispatch_question_folds`, by ticket and decision id (decision
ids repeat across tickets): transient, kept for the run
across the overview and the ticket page, and dropped when the decision
is answered from a card. The overview and the ticket page draw the same
card, so both fold.

Dispatch's `inspect` question carries at most 6 `diff --stat` file
rows, then "… and N more files" and git's totals line; the ticket
page's Changes tab lists every file. The scheduler finds the rows by
counting back from the totals line rather than matching `" | "`, which
a commit subject can contain, and leaves a summary with no totals line
as it is. `GitCli::summary` runs `diff --stat` with `LC_ALL=C` so the
totals line is English under any locale.

Known gaps: several pending decisions can still push the ticket page's
tabs down on a short window. Decisions already pending keep their long
question until answered, and `report` and `show` print it whole.

## Dispatch definitions pruned (2026-10-11)

Dispatch installs one reviewer definition per operator and content
hash, named with `DISPATCH_WORKFLOW_PREFIX` (`"Dispatch: "`), and never
deletes any. Switchboard prunes them: a Dispatch install, and every
store load, drops each `Dispatch: ` definition that no unfinished run
in any workspace names, keeping the one just installed. Unfinished is
every state but `Finalized` and `HandedOff`: a `Failed` or `Paused` run
can be continued, `Converged` and `AtCap` take more rounds, and each
reads its prompts from its definition, where a missing one would fall
back to the built-in's, which do not name the ticket's worktree. The
prefix is reserved, so an owner's definition named this way is pruned
too; an owner install prunes nothing. The prune at load runs after the
store's notices, so a locked load prunes memory only and writes no
settings. The pruned list reaches disk through the usual
`SaveSettings`; there is no record change.

The Review plan dialog never lists `Dispatch: ` definitions, since
Dispatch starts its own reviews. Past six definitions it draws a
"Definition" menu instead of radios, so its height no longer depends on
how many there are.

Known gaps: a finished Dispatch run whose definition was pruned
refuses an owner's note and a handoff with an error, rather than run
them on the built-in prompts; the owner starts a fresh review instead.
An owner-named run whose definition was deleted still falls back to the
built-in. Dispatch's install and start are two requests, so a second
`dispatch` process installing between them can prune the first
definition; the start then fails with "no workflow definition called …"
and Dispatch fails the attempt, which a retry recovers.

## Remote client (2026-10-12)

A native visionOS and iPadOS client that browses the sessions and
working sets of several running Switchboard installations and sends
prompts to them is specified in `docs/remote-client.md`: a port over
the control port's wire contract, pairing with a pinned host key, one
revision counter and `changed` events, and content work off the frame
thread. The plan is Spike 22 and then Milestone A as five commits.

Built so far:

- **A0, the conversation cache in the app.** Parsed transcripts moved
  from `UiState` to `SwitchboardApp::conversations`
  (`content::ConversationCache`): each entry keeps the handle and file
  time it was read through, `is_current` answers the refresh without a
  read, and the views reach the cache through `DrawCtx::conversations`.
  A seeded conversation (tests, the script) has no handle and no file
  time and is never read over. Behaviour is unchanged; the UI tests
  seed the new place.
- **Spike 22** (`spikes/22-remote-port`). A pinned-TLS HTTP and
  WebSocket port on std threads with the frame as the executor works
  as specified: the frame's share is under 0.25 ms per pass, a
  request's latency is one frame interval (a client that sends on the
  reply synchronizes with the frame), the connection pools, the
  handshake timeout and the subscriber overflow hold under a stall and
  an unread socket, a wrong pin fails at the handshake, and `mdns-sd`
  advertises a service `dns-sd` sees (the host has since moved to
  mDNSResponder, see "Bonjour through mDNSResponder"). The largest
  transcript on this machine (146 MB) reads and parses in 290 ms at
  575 MB peak, which
  settles that content work runs off the frame and argues for one
  content worker rather than one per connection. ctime and inode see
  the same-size rewrite, the rename and the regrown log that mtime,
  size and length miss. Not measured: the visionOS pinning delegate
  and the read-model diff.
- **A1, identity and an authenticated read-only host.** `identity.json`
  holds the server id, the display name, the self-signed certificate
  (made with `rcgen` on first start, over a P-256 key) and its SPKI
  hash, and where the port binds (loopback until the owner allows the
  local network, port 43187 or `SWITCHBOARD_REMOTE_PORT`); the private
  key is a Keychain item under `remote-key:<server id>`. A certificate whose key is gone
  is remade over a new key under the same id, `devices.json` is cleared
  and the dialog says so; a Keychain error, a key this build cannot
  parse and a key that is not the identity's keep the identity and the
  pairings, the port does not listen, and the dialog says why and offers
  the owner a new identity (see "A host key this build cannot use"). The
  item's service and account are logged
  before the startup read, because that read can block on a password
  prompt before the first frame; there is no switch to keep a dev
  instance's key out of the Keychain. `adapters/remote.rs` is the TLS
  listener in the control socket's shape, with the pools, deadlines,
  body cap and rate limits of the spec's §4.1, handing at most eight
  requests per pass to the frame; `app.rs` authenticates the bearer,
  routes the allowlist (`/info`, `/pair`, projects, spaces, sets, one set,
  sessions, one session, waiting, screen) onto the control port's
  `answer`, bounds every string in a reply (4 KiB, notes 64 KiB alone,
  each cut named in `truncated`), caps the body at 1 MiB and wraps it
  in `{epoch, revision, body}`; everything else is refused by name,
  before translation. Pairing: the Remote devices dialog (settings
  menu) opens a five-minute window with an eight-character Crockford
  code shown as a QR carrying the server id, key hash, code and
  address; `/pair` must carry the host's own key hash and the code.
  Failures are counted per source address: the third from one address
  locks that address out for the rest of the window (403
  `pairing_locked`, listed in the dialog and named in a notice) while
  the window stays open for everyone else, and reopening clears the
  lockouts, and the window closes once failures from all addresses
  reach `PAIRING_FAILURES_MAX` (three for each of 32 tracked sources),
  so rotating addresses cannot guess until it ends; a body with no key
  is refused 400 without counting.
  `/pair` and `/info` are rate-limited per source address, over a map
  of at most 256 addresses (past it the stalest address's window is
  dropped, so rotating addresses resets the limit; the total of
  failures above is the bound there). The first
  success spends the window, and the device gets a 43-character bearer token
  whose SHA-256 is what `devices.json` keeps. The dialog lists devices
  with scope (read or control, changed there and nowhere else), last
  seen and Revoke. Not in A1: events, the content worker (the screen
  is answered on the frame as the control port answers it, until the
  screen cache of A4), Bonjour (A2), and `server_name` lives in
  `identity.json` rather than `Settings`, which the spec now says.
- **A2, two hosts and the first client.** The host advertises
  `_switchboard._tcp` through mDNSResponder (`adapters/bonjour.rs` over
  `adapters/dnssd.rs`, a stub off macOS) while the port is on the local
  network, under the display name with a short id suffix and TXT `v`,
  `name` and `id`; a rename re-advertises, loopback withdraws. The Swift package under `client/`
  is the protocol (the wire views as `Codable`, decoded against
  fixtures the Rust port writes and checks), the transport (`URLSession`
  with a delegate that accepts only a certificate over the pinned
  P-256 key, and `Network.framework` browsing), the core (known servers
  apart from discovery, credentials in the Keychain for the apps and an
  owner-only file for the command-line browser, one `ServerConnection`
  actor per host with the §6.2 states, the per-key revision rule, the
  epoch check, a key change dropping the token and keeping the entry,
  and the unified store with source labels and offline marks) and a
  SwiftUI browser. Measured on this Mac with two throwaway instances:
  discovery finds both, the command-line browser pairs with each and
  shows both hosts' sessions under distinct labels, a killed host's
  items stay visible marked offline while the other keeps refreshing,
  and the host back on another port is reconnected under the same pin
  within one refresh, because a host that is not connected is resolved
  again from its Bonjour record on every tick (a killed process sends
  no goodbye). Not in A2: the visionOS and iPadOS app targets (an
  Xcode project; the package builds for both), events (A3), and the
  Swift tests are not in the pre-commit hook or CI.
- **A3, synchronization.** The revision moves from a read-model diff:
  `core::revision::Fingerprints` hashes every exported view (sessions
  with `quiet_secs` held still, sets, projects, spaces, and each
  collection's membership) and the app compares two passes, once per
  pass that dispatched something while the port is bound, before
  requests are served and again at the end of the frame; one `changed`
  or `removed` per resource that moved, the counter bumped once. The
  diff is the gate rather than the effect list, so a set rename, a
  trust question and a quiet Codex pane all surface with no save, and
  ten passes over a running pane emit nothing. Measured: 0.4 ms per
  pass over three hundred sessions in a release build (3.3 ms debug),
  against the spec's 1 ms; the first cut hashed each view's JSON with
  SHA-256 and took 1.1 ms, so the wire views derive `Hash` and are
  hashed directly. `GET /api/v1/events` with an upgrade is the events
  socket: `hello` with the revision goes into the subscriber's queue
  on the frame before anything later can move the counter, so a
  snapshot taken after it reconciles against everything that follows;
  the connection thread runs the socket non-blocking (an earlier cut
  blocked up to 100 ms in a read between events, and any burst past
  the queue inside that window dropped every subscriber), writes with
  the 10 s deadline, drops a subscriber that fell 256 events behind
  with `resync_required` and the close, and closes on Revoke. The
  bound counts events, not time, so a device that is reading is
  dropped too if its writer thread falls that far behind; one that
  takes nothing for the 10 s write deadline is closed with no
  `resync_required`. The
  control port's `serve` logs a non-replayable command's request line
  before it runs and refuses to append nothing; an op with a request
  line and no reply is answered `interrupted` and never run again;
  `/api/v1/ops/{op}` reads the status. `SessionView` gains the
  additive `last_activity_ms`. The Swift client opens the socket
  through the same session and pin, waits for `hello`, buffers frames
  while it fetches the collections, applies the buffer against each
  resource's held revision (a member falls back to its collection's),
  refetches only past the held revision, drops on `removed`, starts
  over on a new epoch, and reconnects on `resync_required` or a closed
  socket under its backoff; the timer refresh is gone, the manager's
  loop retries only hosts that are not connected. Not in A3: watched
  content (A4) and the `runs` collection, which has no endpoint yet.
- **A4, watched content.** A screen read is the spec's two-step
  handoff: the frame checks the record and resolves the redaction
  policy (the project's secret values and its granted sets', with a
  fingerprint), one content worker thread (`content::ContentWorker`,
  over the same `Arc<dyn ProcessHost>`) snapshots the pane's whole
  window, hashes it as the source version, masks and trims it, and
  reports back; the frame assigns the key a new revision and emits
  `changed {screen, id}` only when the source or the policy moved, and
  stamps the reply with the key's revision, so two reads of one text
  carry one revision however many lines each asked for, and a secret
  added to the project moves a watched screen though the pane did not.
  A policy that fails to resolve refuses the read; nothing is served
  unmasked. The worker polls the watch set every two seconds: every key
  a subscriber sent `watch` for (answered `watching`, never refused)
  plus every key read in the last minute, capped at 128 with the least
  recently read evicted and re-entered by its next read; `unwatch`, a
  closed socket and a revocation each drop their watches. The policy
  is resolved and cached on the frame, cleared by any save or secret
  change, which is the one Keychain read left there until Milestone C.
  The control port's `session.screen` shares the policy and refuses
  the same way. The Swift client counts holders per screen, sends
  `watch` at the first and `unwatch` at the last, reads the screen on
  `changed` past its held revision, resends every watch after `hello`
  on a reconnect before it snapshots, and the command-line browser's
  `screen <session id>` shows a pane live. Measured with the real
  adapter: five tests in `tests/remote.rs`, including four stalled
  strangers filling only their pool and a fifth closed at once while a
  paired subscriber keeps receiving. Not in A4: the conversation, file
  and run-output content kinds (Milestone C), which take the same
  worker and cache.
- **B1, the app shell.** The visionOS app is an xcodegen project
  (`client/project.yml`, the `.xcodeproj` git-ignored) with one thin
  target over the package: the entry declares the main window and
  where the registry lives, and `RootView` in `SwitchboardUI` draws
  the sessions and hosts tabs, so the iPad shell will reuse it.
  Bonjour on visionOS needs the service and the local-network reason
  in `Info.plist`. `scripts/sim.sh` builds, installs, launches and
  screenshots the app on the simulator from the terminal, and a
  launch-time `SWITCHBOARD_INVITE` pairs it with a host without
  typing. Measured: the simulator paired with a throwaway host on this
  Mac and listed its sessions under the source label.
  The Mac host's bundle (`scripts/bundle.sh`) carries the same pair, so
  the first launch of a signed bundle after that change may show the
  Local Network prompt once, with that text: at launch if the LAN
  listen setting is saved on, otherwise at the first tick of "Allow
  devices on the local network". The keys are necessary but not shown
  to be sufficient for a Developer ID build that sends raw multicast.
  The host no longer sends multicast itself (it registers through
  mDNSResponder); whether the prompt still appears is not yet observed,
  so the keys and the hint stay.
- **B2, card windows.** A session in the browser opens as a window of
  its own through `WindowGroup(for: CardWindowRequest.self)`: a
  request is the qualified session plus a window id, so two requests
  on one session are two windows, while opening a request again brings
  its window forward: a click on a listed session goes to the window
  it already has, and "Open another window" in its context menu makes
  a second. The window offers the modes its
  kind can take, draws `compact` and `screen`, and greys the rest with
  the note that they arrive with Milestone C; the screen mode holds a
  watch for as long as it is on screen (the model counts holders, so
  two windows on one pane send one `watch`) and the pane's text
  follows the host's `changed` events. The browser model now mirrors
  the manager's store when the manager says it changed rather than on
  a timer. A host that is not connected leaves the window on what it
  last showed with the mode row disabled; a session a connected host
  no longer lists is marked removed; closing a window releases the
  watch and nothing else. Each window's mode is kept in
  `presentation.json` in the app's container by window id, because
  visionOS restores an app's windows on relaunch and a restored card
  came up in the default mode before this. A launch-time
  `SWITCHBOARD_OPEN` opens card windows for the simulator run. Seen
  on the simulator: a line typed into the watched pane on the host
  showed in the window within the poll interval; the system restored
  the previous run's card windows on one relaunch and not on another
  forced termination, which is its call.
- **B3, browsing and persistence.** The main window lays the sessions
  out as a list, a grid, or one session in focus with previous and
  next (the cursor is kept by ref, so a session moving in the order
  stays focused), with the §8 filters as toggles over hosts, kinds and
  the states in view (an empty set admits everything, so turning one
  member off selects the rest first); working sets are grouped by
  source. The layout, the filters, the focused session, each card
  window's mode and the card windows open at the last save live in
  `presentation.json`; a launch waits a moment for the system's own
  window restoration and then reopens the saved windows it did not
  bring back, under their ids, so each keeps its mode. Seen on the
  simulator with two throwaway hosts: both hosts' sessions under
  labels told apart by the short id, a window from each host open at
  once, a screen window surviving the host's restart (the offline
  banner with the mode row disabled, then the pane refilled live once
  the watch was resent after `hello`), and a screen window reopened
  with its mode and content after the app was terminated. On the
  headset the first run showed a gap the simulator could not: a run
  that ends with only card windows is restored without the browser,
  and nothing started the connections either, since the boot lived in
  the main window's view. Every scene now boots the model (the first
  call does the work), the first card window to find the main window
  missing after the restoration grace opens it, and the card header
  carries a Sessions button that brings the main window forward (it
  is a value-keyed window group, so this never makes a second one).
  From the first hours with it: the card header is small (a short
  host pill, the Sessions button an icon) so a tall narrow card, the
  shape the conversation and document modes will want, holds
  together, and the mode pills are mini and become icons when the
  titles would wrap; the text of every mode but the card (the screen,
  the run output, the last response and the conversation, through an
  environment value the prose views size their fonts from) scales
  through a readout at the end of the mode row that opens a slider
  and snap sizes (50 to 200 percent), kept per window while it is open
  and starting over in
  a new one, since the comfortable size depends on where the window
  sits in the room. A pinch on the pane was tried first and did
  nothing on the headset, and a slider along the window's bottom edge
  was hard to take hold of next to the system's own bar, so the
  control moved up; the pinch may come back later.
  Milestone B runs on the headset, installed from the terminal with
  `client/scripts/device.sh` once the one-time Xcode setup was done
  (Developer Mode, the device paired in Xcode's Devices window, one
  run from Xcode with a development team on the target). Not in B: the
  conversation, last-response and run-output modes (Milestone C), the
  QR scanner (the invite is pasted or passed at launch), and the
  Xcode project is generated, not checked in.
- **C1 and C2, content on the wire and the conversation.** The port
  serves `session.conversation` (a page of turns from a number,
  stopping at `limit`, 100 at most, or the page's byte cap, with
  `next`; or anchored at its end with `from=last` or `before=n`,
  filling backward so the anchor is always in it, since a page of
  large turns walked forward from a count stopped short of the end and
  showed a stale tail; a page carries the first 512 bytes of each
  tool call's input and result, marked `more`, and
  `session.turn` reads one turn whole for a client that opened its
  activity, which cut a page of this project's own transcript from
  half a megabyte for six turns to a page of twenty; a client follows
  a change page after page to the end; a turn over 256 KiB loses its tool detail and
  notes first, then its prompt is shortened, then its answer is cut
  from the front, and says `truncated`), `session.last_response` (the
  last turn's answer, a projection of the conversation key at its
  revision), `session.runs` (from the record, artifacts by name) and
  `session.run_output` (the log's tail, 500 lines at most). The
  content worker reads them all: a transcript is parsed through the
  reader's new `read_masked`, which runs the mask over every text
  before the parser's caps, and the parsed, masked conversation stays
  on the worker by handle, file version and policy, so a poll is a
  stat and a page is served from memory; a run's log is read through
  `scrollback::tail_masked`, which starts the longest secret's length
  before the tail window so a value on the window's edge is masked
  whole, and is versioned by inode, change time and size. The key for
  a run is `record/n`, and the diff pass fingerprints a record's runs
  as the `runs` collection. Only a Claude Code session has a
  conversation; the rest are refused `no_conversation`. The client
  holds a conversation as pages merged by turn number (`ConversationState`):
  a `changed {conversation}` refetches from the last turn held, which
  replaces that turn and everything after, a page reaching the end
  drops anything after it, and another `resume_id` drops it all; the
  card windows draw Last response (the answer with its inline
  Markdown), Conversation (each turn's prompt, its activity folded
  under a line with the tool calls' input and result one level deeper,
  its answer; "Earlier turns" loads the page ending before the first held;
  the end follows the host) and Run output (a run picker with its
  status and the tail, scaled like the screen). Seen on the simulator
  against a throwaway host: a real transcript's last page scrolled to
  its end, and a service's run with its exit code and log. Not yet in
  C: `file.read` (no view asks for a file before Milestone D) and the
  policy reads off the frame.
- **C3, the control scope.** `POST sessions/{id}/send|resume|trust`
  for a device whose scope is `control` (a read device is refused
  `scope`, by name, with nothing run). The body carries the device's
  own operation id, `op`, and for a send the text (16 KiB at most).
  The request becomes the wire request the control socket would carry
  and goes through `serve_from` as the owner's, which is what lets a
  send answer a standing ask (Asking the owner, above); nothing new
  runs or logs: a send or a resume is written to `operations.log`
  before it runs, a repeat of the op is answered from the log without
  typing or launching again, and an op that was started and never
  answered is refused `interrupted` (409) rather than run twice. `/info` lists
  `control` among the capabilities and the send and op caps among the
  limits. The client makes a UUID per command and follows the spec's
  rule on a timeout: a status query, never a blind resend; `done`
  takes the logged reply (its failure reason included), `interrupted`
  is shown as started with the outcome unknown, `unknown` resends once
  with the same op. A `scope` refusal names the reason and keeps the
  pairing (only an unauthorized or revoked token drops it), and a
  timeout on a command does not count against the connection. The
  card window of a Claude session ends in a control bar: a message
  field with a microphone button that starts dictation at once
  through the Speech framework, on-device where the device has it,
  the words revised in place after what was typed (the keyboard's own
  mic still works; "look to dictate" is a system affordance of search
  fields only, and an app gets no gaze event, so the button is a tap),
  Send, "Trust this folder" when the session view
  carries the question, and Resume for a not-running session with a
  handle, behind "Resume spends a turn". The bar is disabled unless
  the session is live, and a read device sees why instead of the
  controls. Tests cover a read device refused, a send typed once for
  one op, a resume launching once, a running one launching nothing,
  trust answering the question once, the bad bodies, and the scope
  lowered again; on the client the op per command, the three status
  outcomes after a timeout, the one resend and the give-up, and the
  refusals.
- **C3, the draft.** An agent session's prompt as a device reads and
  works on it is its Prompt Box editor on the host, made on demand as
  the card's microphone makes one (`prompt_box::ensure_editor`).
  `GET sessions/{id}/draft` answers the editor's rendered text, the
  live utterance's range, its status and what undo, redo and the AI
  pass can do (`DraftView`); `POST` with `action` applies replace,
  undo, redo, clear, clean_up, delete_sentence or delete_paragraph,
  or `send` with the device's `op`, which takes the draft to the pane
  as the owner's, as the plain send does, and clears the editor (a
  repeat of a send that went is answered from the log; an empty draft
  is refused); `POST sessions/{id}/dictation` feeds a device's speech
  events (`started`, `voice_started`, `partial`, `final`,
  `voice_ended`, `stopped`, with the device's own recognizer session
  number) to the editor as `SpeechEventReceived`, so the device
  recognizes and the editor keeps the document. The drafts are
  fingerprinted every 150 ms while a subscriber is connected and an
  editor that moved emits `changed {draft, id}`; the device holding it
  re-reads. `/info` lists the `draft` capability. The client's
  control bar on such a host is a view of the editor: typing replaces
  the text once it pauses, dictation goes as speech events in order
  with a recognizer session per run, the tools sit above the field,
  Send goes through the draft under an op, and `changed {draft}`
  re-reads what a bar holds. The prompt window on the headset
  (`PromptWindowView`, one per app) shows the whole draft of the
  session whose input is active, the live utterance in amber, with a
  microphone, the tools and Send, the desktop preview's role for the
  Working Set. Known gaps: the AI
  pass runs in the editor's worker, pumped by the host's frame, so a
  host whose window is occluded finishes it on its next frame; the
  Mac's own voice runtime and a device dictate into the same editor
  under different session numbers, and nothing stops both at once.
- **C3, restoration.** A card window keeps its place in a
  conversation (`ConversationPlace`): the turn at the top of the view,
  or the end it follows, and the folds open per turn and per activity,
  keyed by the transcript's `resume_id`. The scroll view is positioned
  by turn number, so a page merging under the view keeps the turn at
  the top where it is, and "Earlier turns" pins the turn that was
  first; the end is followed only while the end marker is on screen,
  so reading an old turn while the agent works no longer jumps. The
  folds live in the window rather than the rows, so a turn replaced by
  a refetch, or the whole conversation dropped and re-read on a
  reconnect, comes back with the same folds open. The place is saved
  beside the window's mode in `presentation.json` (an older file reads
  with no place), so a relaunch restores it; a turn no longer held
  after a reconnect, or another transcript, falls back to the end.
- **C4, the policy off the frame and `file.read`.** The frame no
  longer resolves a redaction policy: a content job carries a
  `PolicySpec` (the project's environment, the sets it and the session
  may use, and `policy_epoch`, moved by every save and secret change)
  and the content worker reads the dotenv files and the secret store,
  caching the policy per spec for a minute, so a slow Keychain call
  costs the worker, never a frame; `Services.secrets` is an `Arc` for
  that. A store that fails refuses with `policy` (503) rather than
  answering unmasked. `GET projects/{id}/files/{path}` reads a file
  some working set pins (`PinTarget::File`), through
  `adapters::files::open_pinned`: the path checked before the disk,
  the root opened as a directory descriptor and every component
  opened from the previous one with `NOFOLLOW` (no symlink is followed,
  parent or leaf; macOS says `ENOTDIR` where Linux says `ELOOP`), the
  leaf non-blocking so a FIFO does not park the thread and checked to
  be a regular file, dotenv names refused whatever is pinned, the read
  one byte past the 768 KiB limit so growth cannot pass it, the version
  the inode, change time and size. The worker caches the masked file
  per key and re-reads only when the version or the policy moved; a
  watched file emits `changed {file, project/path}` on the poll.
  Refusals: `not_pinned` (404), `too_large` (413, with the size),
  `failed` (400) for a dotenv file, a symlink, a FIFO or a non-text
  file. The client holds files as content (`FileBody`, `watch(file:)`,
  re-read on `changed`); no window shows one yet, which the working set
  view brings. Milestone C is complete.
- **Scope on the listings.** A listing over the remote port leaves
  out the records Dispatch made for its own use (a ticket's project
  and its sessions, a worker session anywhere), told by the
  `<ticket>-<nonce>` op they were made under
  (`switchboard_control::is_dispatch_worker_op`); a supervisor's
  (`sup-…`) and the owner's own stay. `?scope=all` on `projects`,
  `sessions`, `waiting` and the `events` subscription lists and
  announces them, and a worker record is still read by its id, for
  the ticket view to come. The sets routes (`spaces/{id}/sets`,
  `sets/{id}`) likewise leave out the pins of worker records, a Recent
  set's worker sessions among them, but never the set, unless asked
  with `?scope=all`. Frames for a worker record go to `scope=all`
  subscribers alone. The control socket is untouched, so Dispatch sees
  everything as before.
- **On the headset (2026-10-14).** Scene restoration is ruled out: a
  launch opens the Sessions window and nothing else (the card and
  prompt window groups have `restorationBehavior(.disabled)`), after a
  restored window kept the process alive out of view so that an icon
  tap presented nothing. A launch log in the app's container
  (`launch.log`: launches, window appearances, scene phases) stands in
  for a device syslog the Mac cannot read. The conversation's end
  marker lives outside the lazy stack, so the follow button and
  opening at the end hold on the device. Following the end was then
  made a mode (2026-10-16): the view is held at the end with scrolling
  off, and anything growing under it pulls the end back on screen; a
  button at the right edge releases it to read, the ellipsis at the
  foot returns it. Before, following meant "the marker is on screen",
  and a new turn's row growing after the scroll landed pushed the
  marker off and turned following off by itself; the turn at the top
  was also a position bound to the scroll view, which re-applied it as
  the content grew and sent the view up. Markdown tables in an answer
  are laid out as grids. A Bonjour resolve that gets no answer is
  given up after 5 s, and each offline host resolves on its own task,
  after the retry loop hung on one resolve left waiting by the system.
- **Tickets on the headset (2026-10-17).** The port serves Dispatch's
  tickets from the app's own status poll (`src/core/tickets.rs`, spec
  §4.7): a listing by project with each ticket's standing worded as the
  Mac's page words it and its decisions; one ticket with its body,
  attempts and lanes; `decide` and `resume` under `control`, answered
  when Dispatch answers the call the Mac's action became
  (`TicketReply`, the content worker's deferred channel reused). The
  tickets are one fingerprinted collection, so a device hears one
  `changed tickets` frame per status that moved. The client lists them
  on a Tickets tab, oldest first within a project, urgent ones marked,
  with a detail view that answers decisions (the recommended option
  first, a note field, several options for a `multiple` one), resumes
  a parked ticket, and opens the project's supervisor session.
  The next day (2026-10-18) the attempts' files came: each attempt
  lists its artifacts, checks log, review rounds' files and evidence
  by a key that stands for the path, the port reads one as text
  through the Mac's own artifact read (from its cache while the ticket
  stands) or as an image from the disk, serves the ticket's events
  from the Mac's cache, and takes `close`; `info` lists `evidence` for
  it. The client's list is ordered last-moved-first with a menu for
  the order (waiting first, newest, by project), the hosts, projects
  and states (closed hidden unless asked), and a "waiting on me"
  switch; the detail shows each attempt's checks and rounds with a
  button per readable file, a Notes shortcut to the newest notes, a
  timeline, and Close. Left out for now: take, the console, the plan
  review's feedback flow; a worker session is named but not opened,
  since the plain listing hides worker records.
- **A session opened from the headset (2026-10-19).** The port takes
  `POST projects/{id}/sessions` under `control` (spec §4.5): the
  body's `op` the key, through the control socket's `session.new`,
  a Claude Code, Codex or shell session named by the device, in the
  project's root or a directory under it (`project_dir` in `app.rs`
  refuses a path that steps out or is not a directory), an agent's
  `prompt` its first turn on the command line. `info` lists `create`,
  and `/ops/{op}` names what a done creation made, so a lost reply
  still finds its record. The client offers a plus button on the
  Sessions tab and "New session in this project" on a listed session
  for a host that is connected, paired under `control` and serves
  `create`; the sheet (`NewSessionView.swift`) picks the host, the
  project by workspace, the kind, a name (defaulting to the kind's
  word and a count), a directory and the first message, and Start
  opens the session's window on the reply. Not from a device yet:
  commands and services, environment sets on the new session, a new
  project or workspace.
- **Pairing by the typed code (2026-10-14).** visionOS gives an app
  no camera, so the QR code is never scanned on the headset. A
  discovered host that is not paired offers Pair on the Servers screen:
  the client resolves its record, reads `/info` under no trust and
  shows the key the host presented in the dialog's own short form
  (`KeyFingerprint.short`, the first sixteen hex digits in fours), the
  owner compares it with the Key line on the Mac and types the
  eight-character code, and the pairing goes out pinned to that key
  (`ConnectionManager.lookup` and `pair(_:code:)`; the resolver is
  injectable for the tests). Pasting the invite's text stays as the
  fallback.
- **Known gaps at the first merge.** Milestone D, the iPad shell, is
  not started. The Codex transcript parser: a Codex session's
  conversation is refused with `400 no_conversation`, since only a
  Claude Code session with a resume handle is served. The Dispatch
  ticket view; tickets and a ticket's worker session (read by id) are
  not gated on `scope`, which filters only the projects, sessions and
  waiting lists. Removing dead sessions
  from a device. A Recent sessions set is not scope-filtered: by
  default it leaves out sessions marked unattended, and it still holds
  attended and unmarked older workers (see "Rule sets"). The
  screen and run-output modes follow the end without the
  conversation's end marker. The draft path makes the editor on the
  frame (`prompt_box::ensure_editor` reads the voice key there), so an
  unsigned host freezes on the Keychain prompt while a device asks for
  a draft; the signed bundle never prompts. Remote access off the LAN
  is §9 of the spec, deferred.
- **A web page on the port (2026-10-23).** The port answers `GET /`,
  `/app.js` and `/app.css` to anyone from `web/`, built in by
  `adapters/web.rs` and served on the connection thread with a strict
  content security policy, `no-store`, `nosniff`, no referrer and
  `Connection: close`, under a window of 120 a minute; nothing else
  outside `/api/v1/` changed. The invite the QR and "Copy invite" carry
  is the page's URL, `https://<address>:<port>/#code=…&key=…&id=…`
  (`core::remote::invite_url`), the code in the fragment so no request
  carries it; the address is the loopback when the port is Mac-only,
  and the dialog says so. The Swift client's `PairingInvite.parse`
  takes the URL as well as the JSON. The page reads `/info`, compares
  the key and id with the fragment's, and pairs with
  `transport: "cookie"`: the token comes back as an `HttpOnly`,
  `Secure`, `SameSite=Strict` cookie named `__Host-sb-<server_id>`,
  absent from the body, and the host accepts it beside the bearer. A
  cookie-only write or upgrade must carry `Origin: https://<Host>`
  (403 `origin`). `GET /api/v1/me` tells the page its device and
  scope. The page lists sessions waiting first, reads a Claude Code
  session's last response and any other's screen, replies under
  `control` with an op kept across a retry (a failed or unsure send
  leaves the box as it is, and the page's promise that a retry is not
  typed twice holds while the box is unchanged), polls `/waiting` every
  3 s, and treats the events socket as a hastener; a 401 is told
  apart through `/info` (same key and id: removed on the host;
  otherwise: identity changed). Spike 23 says what was measured.
  Known gaps: headless Chromium keeps the cookie from the self-signed
  IP-literal host and connects `wss://` past the `Origin` gate (the
  browser test below), but Safari is a hand check, and whether a
  browser a person drives offers a way past the certificate warning
  (today's certificate has no subject alternative names, and Chrome
  matches only those) is untested; the trusted-certificate path and a
  token-in-page fallback are the owner's decisions. The card's one-line
  excerpt is not on the wire, so the page's rows have none.
- **The conversation on the web page (2026-10-24).** A Claude Code
  session opens as its conversation rather than its last response:
  `conversation?from=last&limit=20`, then `before=<lowest held
  turn>` for "Earlier turns", merged by turn number in memory only
  (`mergeTurns`; a page that starts past the turn after the last held
  one, or ends short of the turn before the first, replaces them, and
  turns past `total` or under another `resume_id` are dropped).
  "Earlier turns" reads its lowest held turn when its turn in the
  queue comes, so a refresh queued ahead of it that replaced the turns
  leaves no gap, and a session switch hides the turns and the button
  and clears the earlier-turns error. Each turn shows its prompt, its
  steps' one-line summaries folded under "N steps" (errors marked), and
  its answer. Any other kind keeps the screen, and `400 no_conversation`
  says the host's message in the block. The page's requests go one at
  a time through one queue, the list's, `/waiting`'s and the
  conversation's alike. The open conversation is refetched when the
  session's own list entry moved (anything on it but `quiet_secs`,
  which the host's revision leaves out too, compared by `entryMark`
  against the entry the drawn read was made against) and skipped when
  only another session's did; a failed or discarded read leaves no
  mark, so the next refresh reads. A turn's boundary (the card or
  `last_stop_at_ms` changed) is read once more 3 s later, since the
  order of the transcript line and the hook is Claude Code's and the
  entry goes quiet after a Stop; a line later than that shows on the
  entry's next move or a reopen. The shell's screen is still refetched
  on every list refresh. No host code changed;
  the route-table test now fails on a path placeholder it does not
  fill. Known gaps: Safari was not driven (headless Chromium is, by
  the browser test below). A step's tool input and
  result are not shown (a page carries 512 bytes of each; reading a
  turn whole through `conversation/{n}` is a later increment). The
  next features, each its own issue, in order: Dispatch tickets and
  decisions (needs the socket frame's kind read before refetching,
  since the revision moves for tickets, a ticket fill rule in the
  route-table test, and a "no runner connected" state); a session's
  runs and their output (artifacts by name only, having no content
  route); the draft as a text area with `replace` and `send` (after
  the owner decides whether the draft read is masked or refused to
  `read` scope, since it is sent as typed today); and dictation last,
  behind `isSecureContext` and the recognizer check on each device.
- **The web page's sessions list (2026-10-25).** The list opens on
  the live sessions (liveness `running`, whatever the card says) as one
  flat list, waiting first and then by recency, each row naming its
  project. A search box and a "Filters" button sit in one row; behind
  the button are the state (live, waiting on you, ended, everything),
  the kind (the wire's five words), the projects (checkboxes, none
  meaning all) and the sort (waiting first, recent, by project, by
  name), the words following the native client's filter vocabulary.
  The button counts the choices that differ from the defaults, a count
  line says "N of M shown", and a line says how many waiting sessions
  the filters hide. An empty default list says "No live sessions; N
  not running" with a "Show everything" button, so the host's first
  moments, when every session reads not running, are never a blank
  page. Everything runs in the browser over the last list loaded
  (`arrangeSessions`), so a control never refetches. The choices,
  but not the search text, are kept in `localStorage` under
  `switchboard-list`, read through `readView`, which turns anything
  odd into the defaults. `SessionView` gains an additive
  `last_seen_ms` (the record's `last_seen`, for every liveness), so
  an ended session has an age; recency is the latest of it,
  `last_activity_ms` and `last_stop_at_ms`. Known gaps: the layout is
  checked at 390 px in headless Chromium only (the browser test
  below), not at 375 px or in Safari; the Swift client does not read
  `last_seen_ms`; the search text is not remembered.
- **The web page in a browser (2026-10-25).** `tests/remote.rs`'s
  `the_page_works_in_a_real_browser` drives the page in headless
  Chromium (Playwright, pinned under `tests/browser/`) against the test
  host, which the test pumps while `page.mjs` asks for each step: a
  browser that refuses the cookie is told so and remembers no host;
  pairing from the invite clears the fragment, keeps the host and a
  `Secure`, `HttpOnly`, `SameSite=Strict` cookie script cannot read,
  and draws the list with no horizontal scroll at 390 px; a chosen
  sort survives a reload; a conversation opens; a poll that redraws
  the list and the open session leaves the reply box's text alone;
  "Earlier turns" clicked while a list refresh is held behind a grown
  transcript ends with consecutive turns up to the last; switching to
  a shell hides the turns and the button while its screen loads, and
  an earlier-turns error does not survive a switch; another session's
  rename reads no conversation while the open one's reads it once; and
  a transcript that changes after the read a Stop caused is drawn by
  the confirming re-read;
  five tab switches leave one polling chain; a send is typed once and
  says "Sent."; and a 401 says "Identity changed" or "removed" as
  `/info` decides. It is `#[ignore]`d, so the hook does not run it;
  CI's `browser` job does, and the doc comment has the commands.
  Layout is checked at 390 px only, and Safari stays a hand check.
  The page's node tests now fail
  on CI without node, which CI installs, and print `SKIPPED:`
  elsewhere. Text typed into the reply box while a send is in flight
  stays: on success the sent text is removed as a prefix of the box
  (leading whitespace ignored), only whitespace left clears it, and a
  box edited away from the sent text is kept whole; the run checks
  that ` extra` typed mid-flight remains. `socket:` and `polls in
  9 s:` are printed as measurements rather than checks.
- **A session's runs on the web page (2026-10-27).** A command or
  service session lists its runs beneath the text block, newest first,
  each a row in the Mac's run-list words (`Run 3`, when it started, how
  long it took and `ok`, `exit 2`, `running` or `killed`) with the
  files it produced by name only. Once the pane has stopped the block
  shows the chosen run's output (`runs/{n}/output`, its last 200
  lines, masked), the newest by default and any other a tap away; a
  choice the host no longer keeps (it keeps 20 runs) falls back to the
  newest. While the pane runs the block keeps its screen and the rows
  are not buttons. The page calls `sessions/{id}/runs` and
  `sessions/{id}/runs/{n}/output`, both served before; no host code or
  wire field changed. A log that grows does not move the list's
  revision (the `Runs` fingerprint is the count, the last end and the
  last exit), so on each poll tick with the list unchanged an open
  command or service reads its runs listing again, and an output again
  while its run is open or once after it closed (`needsOutput`); the
  requests go through the page's one queue. The browser test opens a
  finished command, checks both runs' verdicts, the file name and the
  output of each, and a running command keeping its screen across a
  tick. Known gaps: two files of one name in different folders look
  alike; the list's row carries no run verdict (that needs a
  `SessionView` field); a live pane's screen is still read only when
  the list moves; a pinned artifact is served whole by the files route,
  which the page does not use; Safari at 390 px with a long output is
  unchecked.
- **A bounded request head (2026-10-25).** The request line and each
  header are read through `read_head_line`, which takes at most what
  is left of the 8 KiB head budget plus one byte, so a stranger who
  never sends a newline is refused at the bound (one `BufReader` fill
  past it at most) instead of growing a `String` until the read
  timeout; a head of exactly 8 KiB still parses. A subscriber's
  inbound WebSocket frame and message are capped at 16 KiB, past which
  the subscription ends; what the port sends is not capped. Unit tests
  count the bytes a refused head pulls from its reader, and
  `tests/remote.rs` checks a stranger streaming 64 KiB with no newline
  is closed within 2 s with no reply and a 20 KiB frame ends a paired
  device's subscription. Known gaps: a paired headset or iPad has not
  been checked against the frame cap.
- **The unauthenticated pool per source (2026-10-25).** One address
  holds at most 3 of the 4 unauthenticated slots
  (`MAX_UNAUTHENTICATED_PER_SOURCE`), counted by `Admission` on the
  peer's canonical address (an IPv4-mapped address is its IPv4 form);
  past its share or past the total a stranger is closed at accept with
  a debug log line. The slot is a drop guard (`Slot`) moved into the
  connection's thread, so it is given back when the connection ends,
  when the thread panics, and when the spawn fails. Before a
  connection is paired it runs on absolute deadlines, checked on every
  socket read beneath rustls (`Timed`): the handshake within 5 s of the
  accept, the head within 5 s of the handshake, the body within 10 s
  of the head; on promotion the deadline is dropped and the 30 s idle
  timeout set. Every reply on a connection that is not yet paired says
  `Connection: close` and the host closes after it, `/info` and
  `/pair` included, so a stranger holds a slot for one request at
  most; a paired device's own 401 or 429 keeps its connection. Unit
  tests drive `Admission` with made-up addresses (one source refused
  past its share, another admitted up to the total) and the guard
  through a drop, a promotion and a panic, and run a listener with
  300 ms deadlines against a handshake, a head and a body trickled a
  byte every 100 ms below TLS, each closed in time and its slot freed;
  `tests/remote.rs` checks the share from one address, a paired call
  beside two stalled strangers, and the close after `/info`, a 403, a
  401 and a 429 while a paired connection answers twice. Known gaps:
  strangers on several addresses can still fill the 4 (3 from one, 1
  from another), and whether a paired LAN device is shut out that way
  in practice is unchecked; a stranger's frames still queue to the
  frame before `authenticate`; a paired connection's head and body
  have no deadline; how many connections Safari and Chrome open per
  page load is unmeasured, so the share of 3 is unconfirmed on a
  device. Refusals the frame makes are logged at debug, with one info
  line a minute per cause (the refusal code, or `rate_limited` for the
  listener's 429s), and a lockout once at info. What pairing still
  lacks: the code has no check digit and no O/I/L input mapping; the
  page's rate window is per listener, not per source; a source is one
  address, never an IPv6 `/64`; and the per-source limits (6 `/pair`
  and 60 `/info` a minute) are unconfirmed against a browser on a
  device.
- **Paths are percent-decoded (2026-12-18, #610).** The file route and
  the diff route read their path through one helper,
  `decoded_relative_path` in `src/app.rs`: the raw path is split on `/`
  first, each segment is decoded once, and the decoded name is checked,
  so a decoded slash never adds a segment or reaches the route table.
  An encoded slash, an empty, `.` or `..` segment, a NUL and a bad
  escape are refused `400 bad_request`; every later check sees the
  decoded path. `docs/remote-client.md` has the encoding rule. Known
  gap: the Swift client encodes every `%` twice
  (`spikes/20261218-2152-swift-path-encode/`), so for a name with a
  space or a non-ASCII character it still asks for the wrong file.
- **Ticket text masked (2026-10-25).** Every ticket text the port
  sends (the list, a ticket read alone, its events, a text file of an
  attempt, and the `{decision}` or `{ticket}` a command answers) goes
  to the content worker as a `ContentKey::TicketText` job with a
  `Source::Json` value, which masks every string in it before it is
  serialized, so a value holding a quote or a backslash is found as it
  is. The policy is the union of one spec per project and per stored
  set, each set resolved alone so two sets' values of one name both
  mask (every stored set, not only the ones granted now, so text a
  child printed under a grant stays masked after the grant is taken
  back or its session is gone), carried in `ContentJob.policies`; any
  that fails to resolve refuses the read `policy` (503), so a set
  whose secret the store cannot read refuses ticket text until it is
  fixed. The worker caches the masked value per key under the hash of
  its input and the policy's fingerprint. A text file over 768 KiB is
  refused `too_large` rather than masked and cut (a file between 256
  KiB and that is still cut after masking). `resolve_policy` now
  fails on a store error for a set's secret too, not only a project
  variable's, which tightens the screen read as well. A gate that ran
  under `switchboard-env exec` is marked (`GateRun.env`, sent as
  `ChecksView.env`; a runner without it, and an attempt recorded
  before it, read as `false`), and an attempt that ran so, or whose
  session holds sets now, says so to a device as `TicketAttempt.env`,
  which labels its images, since no mask reads pixels. The images
  are served: 0.7.3 withheld them, which kept every tester screenshot
  off the headset, since a try stage runs with a set, and the owner
  accepts that a grant may show in a tool result or a picture of the
  app alike. The checks log, which the runner lists among the
  artifacts too, is listed once, as `checks` or the artifact's name.
  `tests/remote.rs` checks the body, the checks log, an evidence text
  and the events with a set value named, a grant taken back, a failing
  store, a file over the cap, and an env attempt's image served with
  the attempt marked. Known gaps: the
  Mac's own ticket page and the files on disk are not masked; a value
  in an encoded or `set -x`-quoted form can pass; a gate still resolves
  the runner's grants and ignores the stage's `env` names; and whether a
  real `switchboard-env exec` gate's log carries a set value to the
  port was not run, only the fixture.
- Ticket text bounds (2026-10-26): the port cut every ticket string
  at 4 KiB, so a file or a body past it lost the rest; it now cuts per
  read: a file's `text` at 256 KiB, a ticket alone's `notes` and
  `body` at 64 KiB, an event's `text` and the list's strings at 4 KiB.
  Dispatch reads every ticket file with `take(FILE_TEXT_MAX + 1)` and
  refuses one over 768 KiB before reading it, with the size in a
  stable reason prefix; the port maps that refusal to `too_large`
  (413, naming source bytes), and the Mac's page drops the text it
  held and says `Not read:` with the size.
- Evidence image whole (2026-10-26): the image route named no long
  field, so an evidence image was cut at 4 KiB of base64 (3 KiB of
  bytes); its `data` now takes the body cap, an image up to 700 KiB is
  sent whole, and the length is checked again after the read so a file
  that grew past the limit gets the documented 413 `too_large`.
  `tests/remote.rs` reads a 200 KiB image and one at the limit whole
  and refuses one a byte over. A paired Mac's side pane asks with
  `large=1` for up to 32 MiB (2026-12-21). Known gaps: the evidence path is read as
  Dispatch's status names it, with no containment check in the core; a
  real runner's image and a paired device were not run.

## Versioning and updates (2026-10-15)

The version in `Cargo.toml` is the one source, by semantic versioning,
and reaches the binary, the bundle's `Info.plist` and the host's
`/info` reply; each user-visible change is a fragment under
`changelog.d/` until `scripts/bump.sh` folds the fragments into
`CHANGELOG.md` under the next version, dated, and
`scripts/release.sh` publishes that version as a GitHub release tagged
`v<version>` with the signed bundle, its SHA-256 and the changelog
section as notes. The app updates itself from there: `core::updates`
checks thirty seconds after launch and once a day through the
`UpdateSource` port (`adapters::updates::GitHubReleases`, the fake in
tests), offers a newer release as a notice and a rail item, downloads
it on a click to a staging directory, checks the zip against its
published SHA-256 and the bundle with `codesign` against the running
app's Team ID, and on "Restart to update" arranges a helper that swaps
the bundle after the process exits, keeps the old one aside for a
failed copy, and relaunches. A pre-release or unparsable tag is never
offered; a bare binary or an unsigned bundle refuses to install.

`Settings::check_for_updates` (on by default; a `settings.json` from
before it reads as on, so it needs no schema step) gates only the
scheduled check: off, the tick at launch and the daily one do nothing,
while Check for updates in the Settings window still looks and a release
it finds is offered, downloaded and installed as before. The schedule
counts from launch and from the last check of either kind, so turning
the setting back on checks at once unless one was answered within the
day.

The schedule is on the wall clock: `settings.json` keeps when the host
last answered, so a relaunch or a sleep does not move the next check,
and the day is stretched by up to thirty minutes derived from that
answer's second, so copies that answered at different times ask at
different minutes; the 30 s launch delay applies on every launch. The
reply's `ETag` is kept with the release it described and sent back as
`If-None-Match`, and a 304 judges that kept release, which is also
offered again after a relaunch. A host that answers with an error
(403, 429, 5xx) is asked again only after the day; a check that got no
HTTP answer at all is retried after an hour; a scheduled failure is
quiet and leaves an offer in place, while a click on Check for updates
shows its reason. The check request alone is capped at 1 MiB and
follows redirects only over `https` to `api.github.com` or
`github.com`; the download path is not pinned or capped. Known gaps:
an unauthenticated 304 may still count against GitHub's 60 an hour, so
the `ETag` is relied on only to spare the body and the parse, and no
system-wake notification is observed (a due check starts on the next
tick).

Settings' "What's new" shows the changelog. The built-in one is
`CHANGELOG.md` compiled in (`core::changelog`, `include_str!`), from the
running version down; Unreleased and any section above the running
version are left out, so nothing reads as installed that is not, and
`changelog.d/` fragments appear only once a release folds them. While a
release is on offer its notes come first, marked not installed, with its
`published_at` date; they are the release body read as groups up to the
`Built from` footer `scripts/release.sh` writes, which never shows. Only
the newest release is fetched, so the sections between the running
version and it appear in the view after the update installs them.

An update does **not** keep local network access for certain for the
sessions under the surviving tmux server: the server outlives the app,
and the relaunched app is not the one that started it, so programs
under it may be refused the local network until the server is
restarted. While an update is ready and sessions run, the Settings window
and both "Restart to update" hovers say so and how many sessions a
restart would end (`AppCore::lan_update_warning`); the update is never
blocked. After the relaunch the app flags the surviving server ("Local
network after a relaunch").

## Token and time accounting (2026-10-20)

`dispatch report` and the ticket page's Usage tab show every session a
ticket started with its tokens by model (input, output, cache write
with its hour-long part, cache read) and its time: span, active (inside
turns), asking (an `AskUserQuestion` waiting on its answer) and idle
(between turns). The counts roll up per attempt, per stage and per
ticket, and across tickets in `report --project`. They are read from
Claude Code's transcripts after the fact; only counts, model names and
timestamps are kept, never message content.

The record keeps what the transcripts cannot be found again without.
`Ticket.transcripts` lists, per Switchboard record id, every
`TranscriptRef` (kind, provider id, path, when first seen), a `/clear`
adding one rather than replacing the last. `Attempt.run_sessions` keeps
a plan review's reviewer and planner, which only the workflow run names,
and `Attempt.agent` the kind of operator an agent attempt launched.
`SessionView.transcript` carries the path from the resume handle. The
runner notes a ref whenever it reads a session: the stage agent's poll
(`watched_view`), every review, fixer and rewriter poll (`seen`), the
first read of a run's sessions in `poll_workflow`, and
`retire_processes`, which notes a session before judging whether it
still runs, so one that exited long ago is still recorded at park and
close. `report --refresh` asks Switchboard once for a ticket from before
these fields and adds what it finds under the lock.

Each session counts within a window: from its attempt's start (its
round's, for a round's sessions) to where the next naming of the same
record id starts. The start drops a clone's copied history, whose
timestamps come before its attempt, and splits one session that two
attempts name. A plan review attempt's own `session` is the card's face
and is left to `run_sessions`. A message is written once per content
block with the usage growing, so the last record per `message.id` is
the message; `<synthetic>` is skipped; Agent-tool subagents' files under
`<transcript minus .jsonl>/subagents/` fold into their parent's tokens,
not its time. A session's kind is the one recorded beside its id, else
any ref's, else its operator in the ticket's pipeline copy, marked as
such. Codex and command sessions are not counted and show their round's
or attempt's span; a Claude session with no transcript read is "not
found", and one whose kind nothing says is "kind unknown", never zero.

The rows are cached in `<data>/tickets/<id>/usage.json`
(`store::USAGE_VERSION`, refused when newer), one entry per file with
its size, mtime and `read_ms`, so the counts outlive Claude Code's
deletion of transcripts after `cleanupPeriodDays`; a vanished file's
entry is kept and marked `gone`. A changed file is read again. Files
are read with the writer lock not held, and the lock is taken only to
merge by `read_ms` and write, so two writers keep each other's newer
entries. The close reads the counts once its processes are retired,
letting the runner's held lock go around the read as the tree removal
does. The port answers `usage` from the cache brought up to date, never
asking Switchboard.

Known gaps: a permission prompt's wait counts as active. A running
agent's counts on the tab are as of the ticket's last change. Codex is
not counted. A cold Usage read of a large open ticket holds the port's
handler for its duration. A ticket from before this change takes a
session's kind from its pipeline copy, which a restart may have
replaced. Prices are an estimate from a default table in the binary
under the project's live `[policy] rates` (five fields per model,
cache included), recomputed at report time; nothing is stored. The
estimate prices every row at standard speed, since the `speed` value
for fast mode is not known, and Haiku 5.5 at its up-to-100k tier,
since per-model totals cannot be split by request; both need pricing
per cache row. `claude-fable-5-1` has no default row and shows as
unpriced. No budget is wired. The session page counts each `message.id`
once and skips `<synthetic>`, as the tab does, but it reads only the
main transcript and counts an assistant record with no `message.id`
once, which the tab drops. The two agree only for a session with no
subagent files whose records all carry an id; a session whose
Agent-tool subagents wrote their own files shows fewer tokens on the
session page.

## Lost review prompts (2026-10-24)

A Claude Code first-run dialog (auto mode's environment setup, at
least) can take a review round's prompt: the reviewer sits idle with no
turn, the round file never comes, no Stop fires, and the run waited
forever. That dialog is now turned off at launch and, should it show
anyway, recognised before anything is typed (see "A dialog is not
typed into"); this check stays for any other dialog that takes a
prompt (see Signals under Workflows). Each session keeps `last_prompt_at`, stamped by
`PromptSubmitted` only; a waiting run whose Claude Code
agent has none after the ask fails after `LOST_PROMPT_AFTER`, which
Dispatch reads as a failed review and offers to rerun. Continue
re-sends the ask once when no turn began. Nothing re-sends on its own,
since a re-send into a pane still at the dialog is lost the same way.

A pane this process spawned must report an event later than its spawn
before the check may blame it (`AppCore::spawned_at`, transient): the
record's `last_event_at` is the previous process's until then, so a
reviewer relaunched on Continue and still starting up used to fail the
round as "never started a turn" once the bound passed. Continue sends
nothing into such a pane either; once it reports and has still taken
no prompt, Continue re-sends as before. A restart loses the spawn time,
so an adopted pane keeps the plain "has reported" rule.

The failure's reason ends with the session's state at that moment, so a
lost prompt can be told apart afterwards: `(session: last hook 190 s
ago, card idle; waiting on nothing; pane started 400 s ago)`, or "pane
adopted, start time unknown" for a pane this process did not spawn. No
hook name is kept, so "last hook" is `last_event_at` with the card's
`activity`; `activity_reason` is free text from a hook and is left out,
and so is the pane's screen. See "A plan review rerun keeps the
planner's edits".

Known gaps: Codex agents report no hooks and keep the stall notice
only, which includes the built-in definition's reviewer. Whether the
dialog or its Esc writes any hook line is not settled; if a lost prompt
turns out to fire `UserPromptSubmit`, the check needs a turn count
rather than a timestamp. No event carries a process identity, so a
late event from the old process stamped after the spawn counts as the
new one's when the relaunch keeps its session id (Continue relaunches
only a gone pane, whose `SessionEnd` has already fired); a relaunch
that replaces the id ignores the old one's events, short of the gaps
in "Following /clear". Between the new process's `SessionStart` and its
`UserPromptSubmit`, milliseconds apart, the prompt reads as not yet
taken, the same window the `started` mark already has. A spawned pane
that never reports any event is no longer blamed by this check.
`PromptSubmitted` can be lost if Claude Code cancels the hook helper at
its 5 s timeout (whether the log line was already appended is not
documented), and a turn that then uses no tool for `LOST_PROMPT_AFTER`
fails as unprompted; any tool use or Stop covers it.

The agent's own standing ask no longer excuses it from the check: a
workflow's round prompt leaves the ask standing (see Asking the owner),
and a prompt that was taken stamps `last_prompt_at` whether or not it
answered, so only a prompt that was lost fails the run.

## A human gate's own question (2026-10-25)

A human gate's own `question` used to replace the default question, so
a custom-question gate lost the branch, diff, `Tree:`, notes and
`Deployed:`/`Served:` lines, and naming `{inputs.notes}` brought back
only the path, not the first line. The custom text now follows the
default after a blank line. The supervisor seed's "shown in the
question" is true for every human gate as a result. A `question` on the
built-in `lanes` gate, which was silently ignored, is refused at load.
The default's `git.head` and `git.summary` reads no longer fail the
gate attempt: the line is left out and the error logged.

Known gaps: a question that names `{inputs.notes}` (the shipped
`decisions` gate does) shows the notes path twice. There is no opt-out
key for a gate that wants only its own text; `Gate::Human` does not deny
unknown fields, so a misspelt key would pass silently, and the key
waits for a gate that needs it. A decision pending from before the
change keeps its stored question until `dispatch restart` asks again.

## A plan review rerun keeps the owner's revise (2026-10-25)

A plan review whose run failed after the owner answered `revise` (the
app answering `no such run`, say) was rerun from the plan stage's
original, so the owner's objection and the planner's edits for it were
lost. `Ticket::revised_copy` now says when a failed or cancelled review
attempt holds the owner's revision: a `Revision` past round 1, which
only a `revise` records, with its round file in place, or a rerun that
carried one with its round 1 in place. The decision is not read, since
a restart cancels it. The rerun copies that attempt's copy, writes
the revise text (and any `rerun` note) as its `plan.feedback-1.md`, and
sends it as `workflow.start`'s `owner_round`. The app opens such a run
with the owner's round: the reviewer launches idle, the planner answers
first, and the reviewer's first prompt is `review_first` at round 2.
The rerun clones the failed run's planner when the app still has its
transcript, else the plan stage's session. The rerun question, `show`
(`plan_revised`) and the Plan tab name the copy. No record version
changes: `revisions` and `carried_from` carry it.

A run leaves the app's memory only by `remove_workflow`,
`remove_project`, or a load of an older or unreadable workspace file;
the other cause of `no such run` is a different instance or data
directory answering. The `workflow` query holds no state of its own, so
nothing retries or reattaches. Instead the runner asks `find` for the
operation that started the run and fails the attempt saying which: the
app logged the start and no longer has the run (dropped), the app that
answered has no record of the start (another instance), or the log
could not say (a failed `find`, no start operation in the ledger, or
the run listed as present). A live reviewer or planner is left as it
was, and the reason lists the sessions recorded for the run without
checking that their panes exist.

Known gaps: only the last revise is carried (earlier ones are already
in the copy if their edits landed). A failed run's half-finished edits
are kept with the copy, the cost of reviewing the revised copy at all.
A `Starting` or `AwaitingFeedback` run's state after an app restart is
not traced, and the workspace `.bak` is a possible, untried source for a
lost run, left out.

A rerun now also carries a copy the planner revised with no owner
`revise`; see "A plan review rerun keeps the planner's edits".

## Poisoned locks recovered (2026-10-26)

The frame's locks are taken with `sync::lock_recover`, which takes a
poisoned mutex back (`PoisonError::into_inner`), clears the poison and
logs the site once: the Prompt Box outbox and saved paths, on both the
editor side and the take in `draw`. A panic on the UI thread is not
caught (eframe 0.36.1 has no `catch_unwind`; winit 0.30.13 stops the
app and re-raises it), so a poisoned `expect` there ended the app. In
this tree nothing can poison those two locks: every holder runs on the
UI thread and does one `push` or one `mem::take`. The change hardens
the sites a future worker would hit rather than fixing a reproduced
crash; the original report had no backtrace.

The content worker's locks (the poll interval and the watch set) go
through the same helper, so a poisoned one no longer kills the worker
or silently drops `set_watch` and `set_poll`. A read that panics is
caught per job like the diff read: it answers `failed` ("the read
panicked") through the usual refusal, stamps no revision, starts the
worker's cache over, and the worker reads on.

Known gaps, left out:

- The tmux Enter thread (`adapters/tmux.rs`): one detached thread per
  send sleeps 150 ms and writes the Enter. Two single-line sends inside
  150 ms should, from the code, type A, B and then two Enters, so the
  pane submits `AB` once plus a stray Enter; quitting inside the 150 ms
  drops the Enter. Neither has been run. Queueing the Enter means
  joining the text write to it, which changes the `write_line` failure
  contract the send relies on to hand the text back.
- The PDF preview (`ui/document.rs`): a `qlmanage` thread that panics or
  hangs leaves the preview `Pending`, a spinner forever, since the poll
  never checks for a disconnected channel. A stuck spinner, not a crash.
- The `promptbox` crate has its own poisonable `expect`s (the mic mutex
  read in `pump_live`, the mic error mutex written from the audio error
  callback); whether cpal calls that callback on its own thread was not
  checked. A fix is upstream plus a rev bump.

## Window frames fit the surface limit (2026-10-26)

A frame saved on a larger display setup asked for a window bigger than
the GPU makes a surface (and, maximized, a size the app could not
bound); wgpu's surface error had no handler, so its default panic ran
inside an `AppKit` callback and aborted the app at launch.
`core::window_fit` fits a frame to its display (the one it names, else
the one holding its centre, else the first): the size to `8192 / scale`
points a side and to the visible frame less a title bar (`TITLE_BAR`, 32
points, measured on macOS 26), the origin inside the visible frame. The
displays and their backing scales come from `adapters::displays`
(promptbox's screen list with `NSScreen.backingScaleFactor`); with no
display listed the fit is scale 1 and the 8192 cap alone. The fit runs
wherever a stored frame is read: `main.rs` before eframe starts,
`popout::opening` (pop-outs and the Dispatch window), `hold_at_launch`,
and the preview panel's restore. Each window open reads the display list
afresh, so a display attached during the run is known; only the launch
hold keeps one read in `UiState` for its per-frame check. A stored
oversize frame stays on disk until the window settles at its fitted frame and the settle path saves
that. The first launch with nothing saved opens at the primary display's
visible frame, position and size explicit, in place of `with_maximized`.
The wgpu device gets an uncaptured-error handler in the app creator, so
a later over-limit configure is logged. No record or schema change.

Known gaps: a live window dragged or resized past the limit logs the
error, and whether it then keeps drawing its previous surface or goes
blank was not established. The launch fit uses the displays listed when
`main` runs; a display that attaches later in startup (Sidecar) is not
seen. The ceiling is a fixed 8192 device pixels, so a frame of 4097 to
8192 points on a 2x display opens at 4096 although the GPU could draw
more. `TITLE_BAR` was measured on one macOS release; an older one with a
shorter title bar opens the first window a few points short of the
visible frame.

## CI on macOS (2026-10-27)

CI only ever ran on Linux, so nothing under `cfg(target_os = "macos")`
was compiled before a merge: the Keychain, Bonjour and Dock adapters,
`dispatch`'s macOS-only git tests and sandbox test, and the vendored
terminal widget's macOS key bindings. A `macos` job on `macos-latest`
(arm64, Homebrew under `/opt/homebrew`) now runs the pre-commit hook's
four commands: `cargo fmt --all --check`, Clippy over the workspace with
`--all-targets`, `cargo test --locked --workspace --no-fail-fast` (so one failing binary
does not hide the rest) and `cargo test --locked -p egui_term --lib`. It installs tmux with `brew`,
so the tmux integration tests run rather than skip, and node, which the
web page's tests need. Unlike Linux's `scripts/ci-test.sh` it has no
retry of a flaky test; a flake there is red.

A `deny` job runs `cargo deny` with `deny.toml`, as two matrix entries:
`advisories`, and `bans licenses sources`. Licences are an allow list of
what the lockfile uses today; git sources are limited to promptbox.
Advisories were red on the lockfile when the job was added; the three
TLS crates with fixes (`rustls`, `rustls-webpki`, `webpki-roots`) were
updated. `unmaintained = "all"` is set so the gate covers transitive
crates, since cargo-deny's default is direct dependencies only. Five
unmaintained crates with no safe upgrade are ignored by id with a
reason: `chrono`, which the app uses directly, and four transitive ones
pulled in by the GUI stack (`ttf-parser`, `zbus_names`, `zvariant`,
`zvariant_derive`). Advisories are a
separate check because a new one turns it red with no code change; it
gates pull requests for now (the checks are named `deny (advisories)`
and `deny (bans licenses sources)`; those are the names branch
protection must require, along with `check`, `msrv` and `macos`), and making it non-blocking is a one-line
`continue-on-error` on that matrix entry. `cargo deny check` (0.22.2)
passes on this lockfile locally: advisories, bans, licenses and sources
all ok, with warnings only for duplicate versions.

The workflow reads the repository only (`permissions: contents: read`),
runs one at a time per branch or pull request (a newer push to a pull
request cancels the older run; pushes to `main` all finish), skips a
push to `main` that touches only Markdown or `docs/` (pull requests are
never filtered, since a skipped workflow leaves a required check
pending), and pins every action to a commit with its version in a
comment. `.github/dependabot.yml` proposes weekly updates for the cargo
lockfile (minor and patch grouped into one pull request), the actions,
and `tests/browser`'s npm lockfile. No record or schema change.

The first runs settled what was open: both Keychain round-trip tests
pass in a headless runner session, the tmux adapter tests run for real
once brew has installed tmux, and the job takes about 5 minutes on a
warm cache against its 45-minute bound. Known gaps: `macos-latest` is
moving from macOS 15 to 26, and `macos-15` is the label to pin if the
move breaks the build. Dependabot's first pass proposed no `rev` bump
for the promptbox git dependency, so whether it ever will is still
unknown. Nothing builds or signs the bundle in CI, the Swift client
stays outside it, and which checks `main` requires is the owner's
branch-protection setting.

The `browser` job runs the web page's `#[ignore]`d browser test on
`ubuntu-latest`: `ci-apt.sh`, the stable toolchain, node 22, `npm ci`
in `tests/browser`, `npx playwright install --with-deps chromium` with
`~/.cache/ms-playwright` cached on the npm lockfile, then `cargo test
--locked --test remote -- --ignored the_page_works_in_a_real_browser
--nocapture`. Naming the test keeps `tests/live.rs` and the gate's
agent items out. It has no flaky-test retry. Playwright advises
against caching browsers (the restore costs about what the download
does), so the cache is an optimisation the job passes without. It is
advisory: branch protection gets `browser` only after it has passed on
`main`. Its first run on `main` was green: about 11 minutes, nearly all
the Chromium download before the cache was saved, with the test itself
24 seconds against its 120 s deadline; node 22 suffices, and Linux
Chromium keeps the `__Host-` cookie and connects `wss://` to the
self-signed IP host as the macOS build does. Known gaps: whether
`--with-deps` is needed on the runner image, and the job's time once
the cache restores.

The runs after the merge answered the time question: on a warm cache
`check` takes 4 minutes, `msrv` 3.5, `browser` 2 and `macos` 5 to 6,
and the macOS runner's queue alone has reached 11 minutes. Two things
made cold runs of 14 to 20 minutes: a stable point release
(1.99.0 to 1.99.1) changed every cache key at once, and the
repository's caches, about a gigabyte per job per branch, passed
GitHub's 10 GB cap, after which `main`'s own entries were evicted by
branches' and jobs on `main` rebuilt from nothing. So `rust-cache`
saves only on `main` (`save-if`); a pull request restores `main`'s
entry, keyed on the toolchain and the lockfile, and saves nothing;
`browser` restores `check`'s entry (`shared-key`) rather than keeping
a near copy. The `macos` job moved to its own workflow,
`.github/workflows/macos.yml`: every non-docs push to `main`, pull
requests that touch the macOS-only files (the adapters, `main.rs`, the
dispatch sandbox and its git tests, `tests/gate.rs`, the vendored
terminal widget), the Cargo files or the toolchain file, and
`workflow_dispatch` for a branch the owner wants checked. It is
advisory: a required check that a path filter skips leaves the pull
request pending, so branch protection lists `check`, `msrv` and the
two `deny` entries, not `macos`.

Since 2026-12-16 the `macos` job runs once a week and by hand only. Its
277 runs from 2026-10-27 on had no failure that was macOS's alone to
find: four Clippy failures and one real bug (git's `--before` reading a
small number as a day of the month) that Linux failed on too, and 15
runs with one failing test each, while Linux passed on the same commit
(they read as timing; not each was traced). 16 attempts never got a
runner, and pull requests waited on this job alone for nearly eight
hours in all. Every commit from the agents' Mac has run the same
commands through the pre-commit hook. Known gap: an update merged from
GitHub that breaks only macOS code is first seen at the next commit on a
Mac, at the weekly run or by the release build.

## egui 0.37 (2026-10-30)

`eframe`, `egui`, `egui_extras` and `egui_kittest` moved to 0.37,
`egui_commonmark` to 0.26 and the vendored `egui_term` with them, in one
step: their types cross each other's APIs, so a single crate left on 0.36
puts two `egui`s in the graph and nothing type-checks. promptbox crosses
them too (`Context`, `Ui`, `Id`, `Rect`), so it moves in the same step.
`eframe::App` is unchanged. The changes the move did need:

- `Id::new` and `Ui::id` are deprecated (`Id::unique`, `Ui::scope_id`),
  `WidgetType` is `egui::Role`; all call sites migrated rather than
  allowed. `Id::new` forwards to `Id::unique`, so the ids keep their values.
- egui 0.37 has no default features, and its default fonts no longer
  carry the emoji fonts `theme::fonts()` falls back on, so `egui` takes
  `monochrome_emoji_fonts` (see the comment in `Cargo.toml`). kittest
  0.37 panics on a missing glyph, which is how the loss showed.
- A panel's stored id is now salted by its parent `Ui`, so a test drags
  the side's resize handle rather than writing its `PanelState`; a
  submenu button's accessible label no longer carries its `⏵`.
- The standalone `egui_term` test build passes without `default_fonts`.

Before and after screenshots of the terminal, a rendered document, the
code view and the Dispatch page, both themes, differ in three ways:
`egui_extras`' syntax highlighting draws function names yellow rather
than teal (the code view and a document's code blocks), a document's
code block has more padding, and a text field's hint and text sit
further in. Glyphs and the rest of the layout are unchanged, with
eframe's `system_fonts` default kept.

Known gaps: whether eframe 0.37 still runs only `App::logic` while
the window is hidden (spike 12, `src/cadence.rs`) is not re-measured;
the signed bundle's grants are the owner's to check. No record or
schema change.

## A held joined stage reads its nested lanes (2026-11-02)

A held stage in the joined context could not be answered `proceed` in
a workspace whose lanes are repositories of their own: the joined
context's tree is the ticket's tree, a clean lane worktree nested in it
is untracked content to the outer repository's `git status`, and the
plain `is_clean` refused it. `git::is_clean_beside` reads each nested
lane on its own and the tree beside them, as a close's preflight
(`git::dirty`) does, and falls back to the plain check with no lanes
or with the tree gone, so a vanished tree still errors. The
scheduler's `tree_clean` lists, in the root or joined context only, the
lanes that `removes_lane` names and that sit strictly inside the
directory; a lane's own context keeps the plain check, since a lane at
`path = "."` shares its directory with the ticket's tree and another
lane's work is not its business. Every clean-tree check that can
receive the ticket's tree (the held `proceed`, an agent stage's command
gate, a gate's start and poll, the code review's rounds, fixes, checks
and rewrites, `back_to_checks`) takes it. A lane without a repository
is a directory of the tree and is never excluded: one at `path = "."`
would filter every change. The fake repository's `changes_dirty` makes
its `is_clean` count a seeded `changes` entry, as real git would.

Known gaps: a joined completion records only the root tree's head,
while `docs/dispatch.md` says a joined result records every lane's;
how a moved lane head voids such an attempt is not traced. The root
rebase passes lanes without a repository to `tree_changes` and can hide
their changes.

## Every listed lane is served (2026-11-02)

A stage's `services` serve every lane they name, chosen or not: a lane
the ticket is not working on is still needed for testing. Every lane
with a repository of its own is cut at the start as before; once the
`lanes` decision is answered, `choose_lanes` detaches each such lane
not chosen at its base (`Pipeline::lane_start`: its remote's branch,
or the commit its `base` pins) and checks a chosen one left detached
back out on its branch (`Repo::checkout_branch`), parking with git's
message when git refuses. A lane with no repository of its own is a
path in the ticket's one tree and is not served unchosen, as before.
Each served lane's `setup` runs once in its tree before anything of it
is served: the stage setup that finishes a lane's setup before the
stage serves it (`ensure_stage_setup`) counts a served unchosen lane
as served, parking on a failure. A restart
leaves an unchosen lane out of its reset targets and out of the root's
cleanliness check, unread (`git::dirty`'s `left_out`); a chosen lane is
still checked on its own terms. One across the `lanes` gate puts every
detached lane back on its branch first.

A lane with a repository of its own may pin its `base` to a commit,
written `commit:<sha>` (a bare hex-looking name such as `20251101` is a
branch): it is cut from the bare sha, never `<remote>/<sha>`, read in
the clone after the plain fetch, and a sha the clone does not have parks
the ticket naming it. A pin on `[project] base` or on a lane without a
repository is refused when the pipeline is read. Fetching a bare sha from a hosted remote is not built. A chosen
lane pinned to a commit is never brought up, since its base never
moves. No record or schema change.

Known gaps: a lane pinned to a commit and chosen would still open its
pull request against `base`, which is not a branch; the pin is meant
for a lane that is only served. The `setup` of a served lane now runs
before its service whether or not it was chosen, so a chosen lane's
setup can run before its first agent at a serving stage, and a restart
that changes a served unchosen lane's `setup` runs it again, once, in
that lane's detached tree. A stage that names services may not come at
or before the `lanes` gate, since choosing the lanes moves the trees a
running service would be serving from (`dispatch check` refuses it).

## Host work off the frame (2026-11-06)

Every tmux call is a process launch, and the frame used to wait on them:
a list a second, and a capture per card every two seconds. On a quiet Mac
each call costs about 4 ms whatever the number of sessions (`tmux_call_timings`
in `tests/gate.rs`), so a caption cycle over 30 cards held the frame for
about 140 ms, and a loaded machine stretches every call. Keys typed during
a stall are queued, not lost, so it read as lag. Host polls and pane writes
now run on `src/hostwork.rs`, whose answers `logic` drains next to the diff
reads. No record changes shape, and every answer enters the core as an
action that already exists (`HostListed`, `PromptSeen`, `Failed`). Captions
and snapshots are UI state, written at the drain.

Two lanes, each one thread on a FIFO channel. The read lane takes lists
and capture batches, at most one of each out at a time, so a slow tmux
cannot pile up polls. The write lane takes every pane write in the order
its effect ran. A send's text, its pause and its Enter are one job
(`ProcessHost::send_line`), which makes order a property of the queue: the
detached Enter thread behind `write_line` could let two sends to one pane
inside its 150 ms reach it as text, text, Enter, Enter. One lane for all
writes also means no two pastes on a pane's `sb-send-<host>` buffer overlap.
The cost is that a write waits for the ones before it, Stop included, each
line taking at least the 150 ms pause.

The list generation guard. A list result can write the record
(`host_listed` through `keep_last_output`), and a list asked for before a
spawn does not show the new pane and would mark it gone. `spawn`, `kill`
and `attach`, still on the frame, move `host_gen`, and a list stamped with
an older value is dropped; the next poll is at most a tick away. The
startup list stays a direct call in `start`, before the first frame,
because `rearm_discoveries` reads what it reconciles.

The draft guard. A message box keeps its draft until the pane has the text,
now across frames, so `UiState::sending` holds the sessions with a box's
message out, and Send and Enter are inert for them. The Prompt Box editor
empties itself when it queues, so it needs no guard; a failed write hands
its text back at the drain.

The badge follows the drain: a hidden pass that hears a list answer updates
the Dock count, since that pass, not the one that asked, has the new count.

`logic` itself, on the switchboard view, one tick with a real tmux, base
against this change: about 24 ms at 1 session, 75 ms at 10 and 140 ms at 30
before; after, under 2 ms at each, but for one 10.8 ms pass at 10 sessions, a
known gap: likely the first pass after startup, not confirmed.

Known gaps:

- `spawn`, `kill` and `attach` still block the frame.
- A hung tmux child is never killed (there is no timeout), so its lane stays
  busy until tmux answers. A hung write leaves Send inert for that session
  and every later write queued.
- Captions and trust results may land one cycle late.
- A write queued at quit may be lost with its notice and draft, which are not
  durable.
- `turn_block` layout stays on the frame. The transcript read and parse
  moved off it with the section below.
- A write queued before a restart of its session (kill, then spawn under the
  same host id) can outlive the pane it was meant for: `kill` and `spawn`
  run on the frame and do not wait for the write lane, so the text lands in
  the new process or fails against a dead pane.

## Session views open at the end of the current conversation (2026-11-06)

Coming back to a session showed the copy read before leaving, at a
place that had little to do with the end of it, and the area went blank
when the owner scrolled before the load finished. The rule: a session
always opens at its end, and goes up only when the owner scrolls up.
Nothing is saved or restored, so this needs no record field and no saved
place.

The rule in "Following /clear" above, that a window remembers each
conversation it drew on the previous pass ("Two conversations in one
window" below), now counts only a frame that drew a conversation. A frame with
only the loading line leaves the record out, so the jump to the end
waits for the first frame that has one, however long the read takes.

Coming to a session starts a refresh at once: a stat, and a read only
if the file changed; the two-second tick stays as the safety net. The
read runs on a thread of its own and the frame drains the answer, one
reader per session at a time (`ConversationCache::begin_read`). An
answer for a resume handle the session has since left (a `/clear`, a
discard) is dropped and the current file read. While a read runs the
cached copy stays on screen, with "Updating…" on its header line once
the read has run for about a second; with no copy yet, "Loading the
conversation…" and the pane snapshot sit in the conversation's own
scroll area, so a wheel event always lands on it. A session in its own
window is refreshed whatever the main window shows, since its page says
it is loading until that happens.

Each session has its own scroll id, so an offset and a stuck flag no
longer travel from one conversation to the next. A jump to the end
removes the area's stored scroll state before drawing, and discards
that pass, so the next is the one painted. A scroll offset past the end
is not a way to get there in egui 0.37: with stored bounds, egui takes
it for an overscroll, leaves it unclamped and springs it back over many
frames with the turns far above the view, and at `1.0e9` it also lays
the turns out where `f32` holds only multiples of 64, so the height it
measures is wrong. A fresh state is stuck to the end and lands there
exactly, so the view then follows new content until the user scrolls.

A message sent by any route (the message box, a working-set card, the
editor's outbox) makes every window forget it drew that session, and no
other, so each one jumps on the next frame that draws the conversation,
even from scrolled up, and a conversation beside it stays where it is;
the reply is followed until
the user scrolls up, after which new content does not pull them back.

Known gap: laying out every turn of a very long conversation on every
frame is untouched. If a session stalls with the read off the frame
thread, a virtualised turn list is the follow-up.

## Standing agents (2026-11-09)

The desktop Schedules board stores owner-written messages on the standing
record (workspace schema 24). A successful host listing checks due local
times, oldest first per agent. Claude Code uses turn readiness. Codex uses
idle status and a check for its composer in the pane. A waiting agent is
never launched or resumed. The writer sends the marked message only
after the workspace records the attempt. A successful write advances to
the next future occurrence on the original local calendar, collapsing
missed repeats. A blocked write waits, a failure needs a manual retry,
and an interrupted attempt remains unconfirmed across restart.


A standing agent is a session record whose identity is its directory,
`<data dir>/standing/<name>/`, of either agent kind. The directory holds
its instructions, in the kind's file (`AgentKind::instructions_file`:
`CLAUDE.md` for Claude Code, `AGENTS.md` for Codex), and the
`notes.md`, `ledger.md` and `handoff.md` the agent keeps. Those files are
the memory; nothing depends on the agent tool's own memory. Restart is a
kill and a fresh launch in the same directory, never a resume, so a
standing agent can run for months across fresh sessions.

The record is an ordinary card in one project, "Standing agents", whose
root is `<data dir>/standing/`, made by the first one. The record adds
only `SessionRecord::standing` (schema v18): the instructions hash as of
the last launch, the restart count, the hand-off's modified time, and
`brief_pending`, which says the launch prompt is owed to the current
session. The instructions file is Switchboard's base text, a marker line,
and the owner's text; the card's Instructions editor shows the base read
only and saves the owner's part through the store's atomic path, with a
`.bak`. The launch prompt and the base text are built from one
convention string, so they cannot disagree.

The launch prompt is never on Claude Code's command line, because a
positional prompt may not survive the folder-trust dialog. It is typed
into the pane on the first of two releases: the new session's own
`SessionStart` (its id matches the one the launch chose, and no trust
question shows), or `session.trust` answering the dialog, which sends it
after the keys. The first clears `brief_pending` as it sends; the second
leaves it until a submitted prompt is seen, so a prompt the dialog ate
still shows "brief not sent". The replaced pane's late events (its
`SessionEnd` lands between the spawn and the new start) are ignored by
id ("Following /clear"), so they neither take the record back to the old
session nor make the new start read as a `/clear`. A record returned by
resume has nothing owed. Codex has no hooks and binds its rollout only
after a first prompt, so its brief rides argv, and a bound rollout
clears the flag. A poll on the tick hashes the instructions file and
stats the hand-off; a hash other than the launched one shows a "stale"
chip until a Restart, and a brief still owed when it should have gone
shows "brief not sent".

The control port gains `standing.new {name, agent?, instructions?,
launch_flags?, remote_control?}` (a creation; the record is reported
once its directory is ready, one action later), `standing.restart
{session}` (non-replayable: it starts a paid turn), `standing.remove
{session}` (idempotent; the directory stays, so a standing agent made
again under the name finds its memory) and `standing.remote-control
{session, on}` (idempotent; see Remote Control below).

Known gaps:

- No way to make a standing agent from the UI; only `standing.new` and
  the `standing-new` script line.
- No autostart: a standing agent comes back cold after the app restarts
  and needs Restart, because the hard rule says agents are never resumed
  or launched automatically.
- Codex's instructions file name (`AGENTS.md` in its launch directory),
  and whether a Codex trust dialog can swallow the argv brief, are not
  verified; the recovery is the "brief not sent" chip and Restart.
- Claude Code loads every ancestor `CLAUDE.md` of the data directory and
  `~/.claude/CLAUDE.md` too; the stale marker covers only the
  directory's own file.
- When a `SessionStart` arrives while the card still holds the trust
  mark (the owner answered the question in the terminal and the pane was
  not read again yet), the brief is not sent: the hook clears the mark,
  so no answer through the card follows. The "brief not sent" chip shows,
  and Restart or a typed prompt recovers it.
- Neither release has been watched on a live pane: when `SessionStart`
  fires relative to the dialog, and whether the input box takes typed
  text that early, are not measured.

### Silent turns

Switchboard prefixes scheduled deliveries with `Switchboard scheduled wake:`
and includes the silent reply rule in each prompt. The saved message stays
unchanged. The Claude Code hook and transcript recognize this prefix like a
ticket event. The Codex standing reader checks the same prefix on completed
turns, then folds an exact silent reply into the preceding turn after
processing rollbacks and tool results. A steering message starts a new turn
and keeps its reply visible. A manual paste of the reserved prefix can also
match, so the marker carries no authorization.

A Claude Code standing agent woken by something other than a person (a
background task's or monitor's notification, a fired wakeup or cron, a
subagent's report) may answer with exactly `NO_UPDATE`
(`core::standing::SILENT_REPLY`) when nothing changed. The base text above
the marker teaches it, for Claude Code only. Such a reply leaves the last
shown answer in place and adds no waiting state, notice or notification;
the card reads working during the wake and idle after.
`spikes/29-silent-turn` measured what each source says.

- **Eligibility** is positive and lives in the core, transient
  (`AppCore::turns`, a `TurnState` per Claude Code standing record). An
  injected `UserPromptSubmit` (including a fired cron) between turns
  opens a wake; a typed prompt inside it makes it the person's
  (`Joined`, which stays the person's through the next `Stop`, because a
  queued message may run as its own turn with no hook). A notification
  inside a typed turn never makes it a wake. A `Stop` is silent only
  from a wake, with `last_assistant_message` trimmed equal to the token.
  With no state after a restart, only a record saved idle can wake.
  The absence of a typed prompt never makes a turn eligible. A ticket
  event's line (`core::ticket_waits::is_event_line`: after leading
  whitespace it starts with `Switchboard ticket event, not the owner:`)
  is typed by Switchboard, but the hook reports a prompt that starts
  that way as injected, so the turn it opens is a wake under the same
  rules, the restart rule included; `TurnState` is not persisted. The
  hook input says nothing of where a prompt came from, so a pasted copy
  of the prefix counts too, as a pasted `<system-reminder>` does.
  `session.send` and Machinery sends stay a person's turn. The echo
  clears the line's own marks: scheduled wakes and ticket events both
  use `mark_injected_write` to note the record in `AppCore::injected_writes`, and a `PromptInjected` within `TYPED_HOLD`
  drops it, the `relayed` mark and a prompt-kind `typed` mark (never the
  owner's keys), so a board answer can go at the next `Stop`. A
  notification that reaches the hook before the line's echo takes those
  marks one event early: the hook reports only a verdict, so the two
  cannot be told apart. An injected line never stamps `last_prompt_at`;
  only a workflow round's prompt check reads it, and a line Switchboard
  typed is not the prompt that check looks for.
- **The record** (schema v20) adds `Standing::silent`, the run since the
  last shown reply (count and last time), and `Standing::replied_at`,
  the last `Stop` that was not silent. A shown reply, a typed prompt,
  `StopFailure`, a `SessionStart` outside a turn, a launch and a spawn
  end the run. No reply text is stored.
- **The parser fold** (`TranscriptReader::read_standing`, used for a
  standing record by the session view and the content worker) reads each
  `user` record's `turnOrigin` before the `isMeta` rejection. A wake
  record (`task_notification`, `scheduled` or `peer`, and `isMeta` or a
  systemish prompt, or a ticket event's line whatever its origin, since
  a typed line is `turnOrigin:"human"`) opens a segment on the turn
  before it; a human `queued_command` attachment marks the segment
  joined. At the next boundary a segment that nobody joined and that
  ended in the token puts back the turn's answer and end time, drops the
  token and the wake's System row, keeps its tools and notes, and adds
  one to `Turn::silent`. A turn opens for exactly the records plain
  `read` opens one for, so turn numbers and `fork`'s prompt count agree.
  A ticket event's line is systemish in both: a System row on the turn
  before, never a turn of its own, so older conversations that hold one
  renumber. The duplicate removal now drops the row the answer came from
  rather than the last text row.
- **Lists**: `AppCore::listed_at` is `replied_at` while a wake runs or a
  run is set, unless the card waits on the owner. The wire's
  `SessionView` carries it as `listed_ms`, with the run as `silent`; the
  web page orders and ages a row by `listed_ms` when it is present; the
  headset only orders by it, and its "Last stop" time is still the last
  stop's. A turn's JSON carries `silent` when set, and the Mac and the
  web page draw `no update ×4, last 17:56` under the answer. The headset
  has no such line.
- **Restart** rewrites the base text above the marker before the launch
  (`StandingFiles::refresh_base`, through the atomic path with a `.bak`,
  only when the bytes change), keeping the owner's bytes after the marker
  as they are; a file without the marker is left alone. Its hash becomes
  both the seen and the launched one. Running agents are never
  rewritten, so an agent learns the token at its next Restart.

Known gaps:

- Codex has no general injected-turn hook. Only Switchboard scheduled
  wakes support silent replies, in the standing transcript reader.
- Other Claude Code transcript versions: the fold rests on `turnOrigin`
  as 2.1.332 writes it. With no recognised origin nothing is folded and
  the token shows as written.
- Not measured: a notification enqueued during a turn with no tool call,
  an Esc interrupt, messages from another interactive session, `/loop`.
- The core and the parser can disagree: the core may count a run the
  transcript does not show (no recognised origin), and the parser folds a
  wake that a queued message outlasted with no tool call, which the core,
  having seen the typed hook, does not count. Neither infers eligibility
  to match the other.
- While a wake is still running, text it wrote before the token can show
  as the turn's answer until the token arrives.
- Recency rule sets and card dismissals on the Mac still see a wake as
  activity, so a wake can bring a dismissed card back.
- The headset orders by `listed_ms` but draws no "no update" line; an
  installed headset build keeps the old order until it is updated.
- Whether agents use the token is not settled: in the spike, notification
  turns complied and scheduled turns replied in prose.

### Remote Control

A standing Claude Code agent can ask for Remote Control at every
launch, so the owner reaches it from the Claude app on a phone or the
web. The definition's `remote_control` (schema v23, with
`remote_control_launched`) is set by `standing.new {remote_control:
true}`, changed by `standing.remote-control {session, on}`, or by the
script lines `standing-new <name> [claude|codex] [remote-control]` and
`standing-remote-control <name> on|off`. Codex is refused at creation
and by the change, with "Remote Control is for Claude Code agents only";
turning it off on Codex is a no-op.

The flag is read when a launch is prepared (`launch_prepared`), so the
first start, each Restart and a return by resume all carry it, and a
change applies at the next launch with nothing killed or typed. It is
one word, `--remote-control=<name>`, after the record's own flags and
before `--allowedTools`: a bare flag takes the next word as its name
unless that word starts with `-`, and a standing name may, so two words
would misparse; and after the record's flags, the agent's name wins over
a `--remote-control` left in `launch_flags`. The name is the one
`--name` already gets.

Switchboard only asks. An ineligible login (an API key, a setup token,
Bedrock, Vertex, a Team or Enterprise plan whose owner has not enabled
it) starts the session with Remote Control off, a failed connection
leaves the local session running, and `disableRemoteControl` refuses the
flag. Off means only that Switchboard does not ask: the owner's
`/config` ("Enable Remote Control for all sessions") or an account
default can still turn it on, and no flag turns it off. The card shows a
chip from `standing_remote_control`: "remote control requested" when on;
while a pane runs, "remote control at next launch" when it was turned on
after the pane started and "remote control off at next launch" when it
was turned off. The chip never says Remote Control connected or failed,
and its hover says Switchboard does not check.

Each Restart starts a new conversation, which gets a new Remote Control
session with a new URL; the owner finds it by name in the session list,
so no URL is passed on. The old entry may stay listed as offline.

Known gaps:

- No toggle on the card; only the control port and the script lines.
- No "connected" mark. Possible sources, not yet settled: the
  transcript's `bridge_status` and `bridge-session` records
  (undocumented), and `CLAUDE_CODE_BRIDGE_SESSION_ID`, which hook
  subprocesses have while a connection is active but which is not known
  to be set at `SessionStart`.
- A failed start cannot be detected: no hook event fires on connect,
  disconnect or failure, and there is no documented failure signal.
- Not watched on a live pane: whether the first start with the flag
  shows a one-time "Enable Remote Control" question before the brief
  arrives, whether a refusal under `disableRemoteControl` exits the
  process or starts without it, and whether an old entry is archived or
  stays offline after a Restart.
- The Claude app may replace the agent's name with a generated title
  after messages are sent from the app or web (a known Claude Code bug),
  so the name in the phone's list is not guaranteed to stay.

## Switchboard MCP status (2026-11-09)

Built: `switchboard-mcp` (`mcp/`, in the bundle), an MCP server an
agent session runs on stdio to watch and drive paired hosts through
their remote port, as the headset does. It answers both handshakes,
lists the reads, `wait`, `new_session`, `run`, `decide`,
`close_ticket`, `ask_supervisor`, `dispatch report|park`, `resume`
(sent only with `confirm`) and `add_project`, and has no raw send and
no shell. Its paired hosts and their tokens are in `hosts.json`, `0600`
in its `0700` config directory. One event subscription per host serves
every `wait`, `run` and `ask_supervisor` in the process.

On the host: a pairing window carries an Agent choice the owner makes,
and the device paired in it is marked (`PairedDevice.agent`); its
decisions, closes and parks reach Dispatch as `mcp:<device>`, held to
the project's supervisor table and logged as the event's actor
(`Actor::Agent` for the command-line rules). The owner channel queues a
message on the project's record (`Supervision.asks`, record version
32) and the runner types it into the supervisor's pane before any
subscription burst, once, through the same delivery record and
`session.prompt` a subscription uses; its answer is read from the
supervisor's transcript, not stored. The port gains a project's brief
(`dispatch brief` as a view, `dispatch/src/brief.rs`), a ticket's
report, park, `session.run` of an approved command, `POST projects`
below a folder of the home directory, the `owner_channel` capability,
and a per-source window on every `/api/v1/` path but `events`
(docs/remote-client.md §4.3 and §4.6).

Known gaps: `dispatch restart` through the MCP, which needs a `may`
entry for an agent; `session kill` over the port, which needs a
`confirm` on `SessionKill` first; a seed line naming `Owner message` in
the supervisor guide, which would mark every supervisor's seed stale;
whether `project add` roots should be an allow-list; whether a
plaintext token file is acceptable beyond the owner's laptop. The live
check (`tests/live.rs`, `owner_message_live`) reads a headed message
back from a one-turn haiku session's transcript; the typing between
turns in a real pane is checked only against the fake.

Dialing (2026-11-30, #402): `http::connect` resolves each stored
address in turn and dials its results IPv4 first, since the host listens
on IPv4 only, then IPv6, each family in the resolver's order. An IPv6
link-local address without a scope id is dropped (it names no interface
and fails at once anyway); a scoped one names an interface, so it can be
dialed and stays as a fallback. Each TCP
connect gets `CONNECT_TIMEOUT` (3 s); reads and writes, the TLS
handshake's included, keep the 20 s `TIMEOUT`. Spike 30 measured a
silent address lasting exactly as long as the caller's connect timeout
(3, 20 and 45 s) and a healthy LAN host answering in under 15 ms. A
tool exchange that gets any reply from a stored address other than the
first moves that string to the front of the host's `addresses`, in
memory for the rest of the call and in `hosts.json` through
`config::prefer_address` (under the lock, only while the token is the
same; the usual case writes nothing). Pairing and the event
subscription dial the same way but store nothing. The stored strings
are reordered; no resolved IP is saved, so the client never adds an
address that can go stale or that the owner did not type.

Known gaps in dialing:
- A host that accepts TCP and then stalls still costs the 20 s read
  timeout per address, since the handshake has no limit of its own.
- A name lookup runs outside the connect timeout: an absent `.local`
  name takes 5 s to fail (spike 30).
- Each exchange opens a new connection; one per tool call is a
  follow-up.
- 3 s is untested on lossy Wi-Fi or against a sleeping Mac behind a
  sleep proxy; only one idle LAN peer was timed.
- The reorder can move an owner-typed literal ahead of a name. If
  another Switchboard later holds that IP, its `Pin` failure marks the
  host `needs_pairing` before the name is tried. To recover, edit
  `hosts.json` to put the name back first and set `needs_pairing` to
  `false` (this works while the real host's key and the token are still
  good), or pair again, which replaces the entry with the one address
  given (`mcp/src/pair.rs`), so any fallback has to be added back by
  hand. A follow-up that remembers resolved IPs has to settle first how
  to treat a `Pin` failure from a promoted address.

Owner-channel receipts (2026-12-07, #469): a message says what became
of it. Dispatch's `Ask` (record version 36) gains the states `typed`,
`dropped` and `withdrawn` and the fields `device`, `to`, `resume`,
`transcript`, `mark`, `typed_ms`, `settled_ms` and `reason`.
`session.prompt`'s `Ok` makes a message `typed`, since it says the keys
were queued, not submitted; the delivery pass makes it `delivered` once
`subscribe::reached_prompt` finds its header in a main-chain prompt
(a `user` record's text, or a `queued_command` attachment of mode
`prompt`) after the transcript length taken before the send, read at
most 1 MiB, for ten minutes; after a minute unseen it says a dialog may
have taken the keys. A pass that first comes later than that still
reads once. A queued message is for the supervisor current
when it was accepted (`to`): replaced or killed first, it is
`dropped`, never typed into the next one. A queued message no delivery
carries can be withdrawn by the device that sent it, and the pass
checks again under the lock before it writes a delivery, so a withdraw
that lands between its read and its write sends nothing. Every message
not queued is kept seven days from when it settled, its text dropped.
The supervisor's standing is worded once in `dispatch-control`
(`supervisor_state`, `queued_reason`); the app fills it into a receipt
and a brief from its own core, and `dispatch brief` asks the app on
its own, reading `unknown` when it cannot. The app's reply match takes
the header anywhere in a turn's prompt and the first such turn: a
multi-line message goes as a paste, which Claude Code records inside
`<pasted_content>` tags, so the match on the prompt's start never saw
it and every answer to a wrapped message read `delivered` with no
reply. After a `/clear` the reply is read from the conversation the
message was typed into, keyed as ticket text so the read moves nothing
kept for the current one. The MCP keeps the id once the POST is
answered (a failed status read is tried again, and the result carries
`poll_error`), reports a POST with no reply as unknown and never sends
it again, and gains `ask_status` and `withdraw_ask`; its session tools
take a unique id prefix of at least 8 characters. An idle compaction
(`SessionStart` of source `compact` on an `Idle` record) no longer sets
`Working`, which after a relaunch read as busy until the next hook.

Short ids (2026-12-17, #640): a session id prefix is resolved by one
read, `GET /sessions?prefix=` (capability `session_prefix`), after
`/info` the first time a process needs it. An older host gets the
per-project sweep, one request per project. `/info` is read once per
process, so a host updated under a running `switchboard-mcp` is still
swept until that process restarts.

Known gaps in the receipts:
- A record already saved as `Working` by an idle compaction, and a
  launch or `/clear` followed by a relaunch before any prompt, still
  read busy until the next hook: "no turn is open" is not on the
  record.
- Only the auto mode setup dialog is recognised before typing (see "A
  dialog is not typed into"); a message another dialog swallows stays
  `typed` with its reason, and that dialog can still take the Enter.
  A send refused by the write lane, after `session.send` has replied
  `persisted`, is reported only by a notice.
- Subscription deliveries are still counted delivered on `Ok`.
- A message that lands mid-turn reads `delivered` and never
  `answered`: it opens no turn of its own.
- A message accepted before device ids were kept is `not_found` to
  every device, and none withdraws it; only a status request with no
  device, from an older app, reads it.

Replies that fit a tool result (2026-12-08, #472): Claude Code saves a
text result over 50,000 characters to a file, and the ticket list, a
large ticket, a long checks log and every screenshot passed it (spike
`20261208-0131-reply-sizes`). `switchboard-mcp` now fits each ticket
reply to `REPLY_BUDGET` (40,000 characters as sent) in `mcp/src/shape.rs`,
pure functions over the port's replies, so an older host still works
and nothing the host has not masked is cut. `tickets` takes `state`
(default `open`: every state but closed), `project` and `full`, sends a
line a ticket, and leaves out closed tickets first, then open ones from
the end, counted in `omitted`; a project's `waiting_on_me` is now the
count of decisions waiting, its limit `waiting_on_me_limit` (the port's
keys stay, as the headset decodes them). `ticket` is whole when it fits,
else trimmed in order (settled decisions to their outcome, evidence of
an attempt its stage has redone, the body to 4,000 characters, then a
head, pending decisions and an attempt a line), and `attempt: "stage/n"`
returns one attempt's records and files a page at a time with
`files_from`, so every file key stays reachable. `ticket_events` takes
`since` and `limit` (20 by default, at most 500), and `last` is the
seq to pass back, never the port's own cursor of every ticket.
`ticket_file` sends text as plain text in windows of 39,000 characters
with a header line and `offset` (negative from the end), and an image as
an MCP image block. `wait` on a ticket takes `for` (`decision`, `stage`,
`done`, `any`) and `since`, and confirms each logged event against the
record as Dispatch's own wait does, holding its cursor below an event
whose write may still be landing. On the host, plan review round files
are listed among their attempt's files (`RoundFiles::names`,
`core::tickets::plan_rounds`), a checks log past 256 KiB keeps its end
(`cut: "start"`), a spike's scripts are text, and the events reply
drops its oldest events rather than being refused for size
(`TicketEvents::fit`).

Known gaps in the fitted replies:
- An event the agent has already read can be withdrawn without notice;
  the port does not serve `withdrawn`.
- A restart is confirmed by the record's `updated_ms` alone, as the port
  serves no `restarts`: another write in the same millisecond passes it.
- With an `unavailable` event log, `wait for: decision` cannot place a
  decision and ignores `since`: a loop passing `last` back gets the same
  pending decision again at once.
- A text file over 768 KiB and an image over 700 KiB stay refused. The
  port serves a larger image with `large=1` (2026-12-21), which
  `switchboard-mcp` does not ask for.
- A plan round file read while half written stays partial until the
  ticket moves.
- A single-ticket read over the port's 1 MiB is still refused before the
  MCP can trim it; thousands of small evidence files could reach it.
- Evidence of other types, and evidence over Dispatch's listing cap, is
  not readable; the branch's diff is out of scope.
- Characters per token is unmeasured; 40,000 characters is a margin, not
  a measured fit to the 25,000-token limit.
- That Claude Code shows an image block as a picture is from its
  documentation, not yet checked by hand with a screenshot.

## Bonjour through mDNSResponder (2026-11-10)

Built: the host's `_switchboard._tcp` record is registered with the
system's mDNSResponder through `DNSServiceRegister`
(`adapters/dnssd.rs`, FFI against libSystem, the one module allowed
`unsafe`), replacing the in-process `mdns-sd` responder that bound UDP
5353 beside the system's. One responder now answers for the Mac; the
record is among the services a Sleep Proxy can hold for it; it is
deregistered when the ref is deallocated (withdraw, drop) and when the
app is killed (spike 27; measured with the app itself: a SIGKILL takes
the record out of a `dns-sd -B` browse about a second later, where the
`mdns-sd` record stayed listed). The record carries no host name of its
own (`NULL` host, so mDNSResponder uses the Mac's), and an
advertisement equal to the one in force is not registered again. If
mDNSResponder renames the instance on a conflict, the name it used is
logged at warn; nothing reads it back.

Known gaps:
- The listener stays IPv4-only (`0.0.0.0`) while mDNSResponder
  publishes every address it has for the Mac, IPv6 included; a client
  that dials an AAAA answer finds nothing. Binding `[::]` is the
  follow-up.
- A TTL-0 goodbye on the wire at quit or kill is not captured: that
  needs `tcpdump` as root on UDP 5353. Left to the owner (`sudo tcpdump -i any -vv -n 'udp port
  5353'` across a quit and a kill). The client's pre-flight re-resolve
  stays either way.
- If mDNSResponder restarts, the registration ends (logged) and is not
  rebuilt until the next `advertise` call, which registers again because
  the worker no longer holds a registration.
- The Local Network prompt on the signed bundle is unverified before
  and after: observing it means installing a signed bundle over the
  owner's app. `NSLocalNetworkUsageDescription` and `NSBonjourServices`
  stay; a refused registration (`PolicyDenied`) is an `Err` with the
  code in the log.

## A first clone off the runner's pass (2026-11-30)

Built (#418, spike 31): a repository's first clone (the project's or a
lane's) no longer runs on the runner's pass. Before, `prepare` ran `git
clone` under the writer lock, so for the minutes a large clone took no
other ticket was stepped, the pass looked stale to `dispatch health`,
and a port request that takes the writer lock queued behind it while
holding the handler mutex, so `Status` calls waited too and the app
dropped its client. A clone alone does not block `Status`; the lock
behind it does. Either way the clone is now out of the lock and the
handler path.

The clone's state is a job directory per clone,
`<data>/clones/<name of the repos/ directory>/` (mode 0700): `job.json`
(`CloneJob { pid, started, ours, since_ms }`, no URL, since it may
carry a credential), `repo/` (the staging clone), `exit` (git's exit
status, written by the `sh` wrapper the clone runs under, through a
temp file and a rename) and `stderr`. It is a status directory like
`runner.json`, not a versioned record; no ticket or project record
changed. The clone runs in its own process group, stdin and stdout
null. On exit 0 the runner writes `repo/.git/dispatch-cloned`, renames
`repo/` to `repos/<name>` and removes the job, so a `repos/<name>`
made by this build is complete by construction; `.git` is never the
test (spike 31: it is there from the start, and after SIGKILL nothing
was checked out).

`Repo::ensure_clone(url, dir, job)` returns `Ready` or `Waiting` and
never waits on a clone that runs: a marked clone is Ready; the runner's own finished child
is reaped; an `exit` file is taken up (0 completes, anything else fails
with git's stderr, so a failed checkout is no longer accepted); a live
job is Waiting, unless a member of its group is stopped (state `T`, a
terminal prompt from the background), which is killed and fails; a
dead job fails if this runner spawned it (no restart loop) and is
cleaned up otherwise; a live `git clone --quiet` into the directory or
its staging that nothing recorded (a clone from before this build) is
recorded as found and waited on, never signalled; a leftover `.git`
with no marker is accepted and marked when `HEAD` names a commit, a
local branch exists or a worktree is registered, removed and cloned
again when none holds (a SIGKILL-shaped leftover), and left alone with
an error when git cannot read it; then a new clone is started.

A killed group (a stopped clone, or a clone whose `job.json` could not
be written) is waited for, at most 2 s, before its job is removed:
`kill` only sends, and a dying `git clone` still creating
`repo/.git/config` made the removal fail with ENOTEMPTY, so a stopped
clone parked its ticket with `remove <job>` instead of the prompt reason
(#568, spike `20261212-1227-clone-kill-race`: the wait measured a median
of about 2 ms and at most 220 ms under load). The removal is tried even
when the wait runs out, and a failed removal is a warning: the stopped
clone still fails with the prompt reason.

`cut_trees` asks for each context's clone in order before `survey`, and
returns at the first `Waiting`: one clone at a time, and nothing is
fetched until every clone is Ready. A ticket that cannot take a step
(no slot, the decision limit, a disk hold) but has a job directory for
one of its uncut contexts polls its clones anyway: the finished one is
taken up and the next started, a failure parks it; the fetch, the cut
and the first stage keep today's limits. A waiting ticket reserves no
slot. Two tickets of one project share one job; a failure is reported
to the first that polls it. The ticket stays `Active`, and its card and
`dispatch status` say `waiting for the clone of lane <name>` (or `the
clone of the tree`) ahead of any resource wait. `dispatch health`
prints a line per job, which never changes `ok`. `dispatch run --once`
may return with a clone running; the next run adopts it.

Prompts: the clone runs with `GIT_TERMINAL_PROMPT=0` and
`GIT_SSH_COMMAND="<core.sshCommand or ssh> -o BatchMode=yes"`, so a
custom key or wrapper is kept. Git's own askpass program (over https)
and its credential helpers still work. ssh in batch mode asks for
nothing, not even through `SSH_ASKPASS`: a clone over ssh that would ask
for a passphrase, a password or a host key fails with ssh's reason and
parks its ticket; typing a
passphrase into the runner's pane no longer works for a first clone,
which needs an ssh agent, a keychain or a credential helper. Later
fetches are unchanged. After a park, `resume` tries again.

Status: built and tested against a local origin whose upload-pack waits
on a gate file, and against the fakes. Not run against the owner's
remotes, timings or restart route. Whether the lane remotes clone with
no prompt is for the owner.

Known gaps:

- The per-context fetch, `refresh_base_tree` (its fetch and the lanes'
  setups) and later fetches that can prompt still run under the writer
  lock. If a stall remains, look there.
- No clone time limit and no `http.lowSpeedLimit`; whether a clone on a
  dead network ever exits is unresolved. The wait stays visible in
  `health` and blocks no other ticket.
- A clone nothing recorded is found by its command line. A surviving
  helper whose `git clone` parent is gone is not matched (not tested);
  new clones go to staging, so it cannot collide with one.
- Why the issue's clone outlived a restart is unresolved (spike 31: not
  after `kill-session` of a runner leading its pane; yes when the runner
  does not lead it). It is handled whatever made it.
- A killed clone's job that could not be removed stays until the next
  `ensure_clone` for that directory (a `resume`, or another ticket
  asking for the same clone), which removes it; the parked ticket is
  not stepped meanwhile. Once its `job.json` is gone, `dispatch health`
  does not name it.
- On Linux a zombie still counts as a group member until it is reaped,
  so the wait may run out there (not run); the removal is tried anyway.
- A cheaper first clone is #421.

## A note on an answer reaches the work or is refused (2026-12-04)

Built (#447 and #526, spike `20261204-0515-note-heading`): a note
given with an answer is either read by an agent or refused at `decide`,
never saved for no one. The rule is one function, `note_use(name,
answer)` in `dispatch/src/lib.rs`, which follows the arms of the
runner's answer loop: `Read` (a `revise`, a `rerun` or send-back, a
review's `fix`/`more`: the answer's own action carries the note),
`Forward` (`finalize`, `continue`, `proceed`, `done`: the action reads
no note), `Rebase` (`recheck` on `refresh` or on a merge decision
under whatever name the pipeline gives it: a rebaser reads the note if
a conflict starts one), `Park`, and `Unread` (`lanes`, `rerun` answered
`check`/`keep`/`accept`, `recheck` on `pr` or `base`, `reuse`/`fresh`,
`message` answers, `retry`, `relaunch`, `stuck`, and `accept` on
`review-code`, `review-cap` and `resolution`: it closes the points and
starts no pass that could read a note, #587). `Pipeline::note_route`
turns it into where the note goes, read off the ticket's frozen copy
alone, so nothing is stored and no record changed.

A forward note is accepted when a later stage's templates name
`{decisions.<name>.note}`, when a code review or plan review stage
follows the gate, or, for `proceed` and `done`, when a later agent
stage exists; it goes to the naming stages, the code and plan reviews,
and the first later agent stage when that stage does not name it. A
`proceed` or `done` with no code review after the gate says so in its
route, after the last stage: `(no review holds the branch to it)`, or
`(no code review holds the branch to it)` when a plan review follows. A
`finalize` or `continue` is not accepted by an agent stage alone: the
next agent there reads the work the answer approved, and nobody would
hold it to the note. A refused
note is refused with the alternative the decision offers (`revise
--note`, `rerun --note` naming the stage it sends back to, or no note).
An unread answer's note is refused; a `pr` `recheck`'s refusal names
`dispatch restart <ticket> <stage> --keep --note <text>` at the nearest
agent stage at or before the gate. A `park` takes its note and says no
agent reads it. A blank note is no note; an unreadable pipeline copy
refuses nothing.

A rebase note's route is `a rebaser, only if one starts on a conflict`
with why a clean rebase reads nothing; a `refresh` one adds that the
refresh starts none for a lane past `max_rebases` and that any lane's
rebaser may read it. It is refused when the file shows no rebaser can
follow: no `rebaser` or a `max_rebases` of 0 (both rebasers are capped
by it), or a merge decision asked at a stage that is not a `pr-merged`
watch, or whose `pr-checks` stage before it has a stage between that is
not gate-only (`back_to_checks` refuses that trip). A watch with no
checks stage before it is accepted, since `recheck` reads the pull
request again and a conflict starts its rebaser; `refresh = false` rules
out only the refresh's rebaser. Two rebasers read it, the refresh's
(`start_refresh_rebaser`) and the pull request's (`Remedy::Rebase` in
`start_remedy`, never the fixer), each with the notes at the very top of
the prompt under the same opening line. `rebase_notes` picks them: per
decision name, the newest decision the lane sees in any state, kept if
it is answered with a non-blank rebase note. The refresh's rebaser
reads it until the lane is brought up after the answer; the pull
request's reads it after a clean bring-up on the same trip, a `refresh`
answer only while the ticket is still at the stage it was asked at. A
merge note is spent when `merge` is asked again. A `refresh` question
has no lane, so its note carries the question it answered, which names
the lane.

Delivery: the default stage's prompt opens with `The owner said, when
answering <name>:` and the note, the placement the spike tested (3/3
at the top of a short and of a ~3,000-word plan, 0/3 for the control),
recomputed from the decisions at every launch, so it holds until a
newer answer to the same decision replaces it. A root or joined stage
also reads each chosen lane's answers, since it does not see a gate
asked about a per-lane attempt; such a note's line names the lane,
`The owner said, when answering <name> (<lane>):`. A stage that names the
note gets it where it names it and no paragraph. Code reviewers get
every newest non-blank note but a `park`'s and the review's own
(`review-code`, `review-cap`, `resolution`, whose notes scope the fix
pass), each with the question it answered and the existing files that
question's template names, and report each point under `## Owner's
notes` as `done`, `not done` (also raised as a point) or `not checked`
with a reason (never a point). The round file collects those lines per
reviewer (`N1 (style)`, `N1 (correctness)`), the summary keeps them,
and the try gate's question lists the `not done` and `not checked`
ones, at most 20 each; nothing about them holds a round open or gates
an answer.

Where it is said: `dispatch decide`, `show`'s answered list and the
`answered` event end with `; note goes to: <stages>` or `; no agent
reads this note`; `DecisionView.note_routes` carries the route per
option over the port; the Dispatch page disables an answer whose note
would be refused (its hover is the refusal) and lists where the note
goes under the box; a device's answer is refused by the app before it
is sent. `dispatch check` warns of each human gate whose forward note
would be refused.

Departures from the issue: the spike sits at its time-stamped path with
no index row (the `spikes/README.md` rule); a forward note is also
accepted when a later stage names it without a code review, which keeps
the `decisions` gate's note working in a pipeline with no review. The
plan reviewer is given the notes since #460 ("The plan reviewer holds
the plan to the owner's notes" below).

Status: built and tested with fakes and invented pipelines. Not run
against a real review: whether a reviewer, or an implementer under a
real pipeline prompt, follows a note is unresolved; the ignored
`a_reviewer_reports_on_the_owners_note` in `dispatch/tests/live.rs` is
that check. No real `pr` agent or rebaser has been run with a note:
what is promised is delivery, not that either acts on it.

Known gaps:

- A note given before this build with an answer now refused stays
  saved; `show` and the event print no route clause for it.
- The delivery reaches attempts not yet launched; the decide-time parts
  reach a running ticket once the runner restarts on this build. A note
  saved before #447 on a `proceed` can now be delivered to a stage not
  yet launched.
- A `proceed` note does not reach a rebaser at a later stage's entry:
  the rebase at `pr`'s start, for one, runs before the `pr` agent that
  reads the note.
- A lane that is up to date after a `refresh` `recheck`, with no new
  question, keeps its note until its next bring-up.
- A `refresh` answer is not scoped to a lane: any lane's rebaser may
  read it, and a later `refresh` question about another lane spends it.
- A `recheck` on a question asked because `max_rebases` is spent asks
  again, and no refresh rebaser reads the note.
- A watch that reads the pull request as conflicting before it asks
  `merge` again sends the ticket back with the older merge note still
  live.
- A named-lane agent stage does not see another lane's gate note.
- A `proceed` note is unread if the next agent stage is skipped.

## Standing items (2026-12-04)

Built (#436, spike `20261204-0135-item-helper-allow`): a standing agent
keeps what waits on the owner as items Switchboard stores for it, and a
working-set card shows them. The record is data, as everything else is:
`<data dir>/standing-items/<name>.json` (`core::items::ItemStore`,
`ITEMS_SCHEMA_VERSION` 1), written only through the store's atomic path
with a `.bak`, outside the agent's own directory so the agent cannot
edit it except through the helper.

- **The helper.** `switchboard-item` (std and the wire crate, beside
  `switchboard-hook`) sends `session.item` (non-replayable: the op is
  logged first, a repeat is answered from the log with the same key) and
  `session.items` (a query) with the pane's record id and token; the
  core refuses a wrong token and a record that is not a standing agent.
  Verbs: `open` (a question with option words, or `--todo`), `sub` (a
  child of an open item), `answer` (the owner's typed words), `wait`
  (`--due` or `--on`, with `--then`), `done`, `drop`, `note`, `list`.
  Keys are `D<n>` per agent and only go up, across drops and reloads.
  A child needs an open parent; an item with an open child cannot close;
  a second answer is refused with the one recorded; `wait`, `done` and
  `drop` carry out a recorded answer and clear it.
- **Save before reply.** Every change is computed in the core
  (`items::apply`), saved through `Effect::SaveItems`, and only on
  `ItemsSaved` installed in memory and answered, so a key the agent sees
  is always on disk. A failed save leaves memory as it was.
- **The allow rule.** A standing Claude Code launch appends
  `--allowedTools "Bash(<abs>/switchboard-item:*)"` after the owner's
  flags when the helper is installed, and `Bash(switchboard-item:*)`
  after it when the session has the name on its `PATH`, so the agent runs
  it without a permission prompt; the base text teaches the name (the
  absolute path without the directory) and to run it as a plain command
  (neither rule covers anything chained to it). Codex gets the base text
  but no rule. See "Helpers by bare name".
- **The card.** `PinTarget::StandingItems(name)` (views schema 9) puts
  the agent's items on a working set: Needs you, Answered (not yet
  carried out), Waiting (a passed due time marked `due`, with whether
  the agent was told, see "Due items") and a count
  done today. A question's options are buttons, and a to-do has one,
  `done`. A tap chooses an option (a draft in `UiState`, never on the
  record; a second tap takes it back, a tap on another option changes
  it), and `Send N answers` sends every chosen one at once
  (`AppAction::ItemsSend`, #455): each is recorded `Tapped` in one save,
  then the pane gets the typed forms joined on one line, `d5 file, d6
  no, d7 file` (`d98 done` for a to-do, which the agent carries out by
  closing it). One line has no line break, so it goes as typed keys,
  never as a paste. One answer that cannot be taken refuses the whole
  Send, names its key, and leaves the choices standing. A Send while a
  turn runs is held (`AppCore::held_items`) and typed at the turn's
  `Stop` or the next host list that finds the agent between turns; a
  second Send meanwhile joins it, and the card says it is held. An
  option is refused, the button disabled with the reason, while the
  agent is not running, is at a prompt or the trust question, is Codex,
  or the item already has an answer, and on a read-only instance. A
  chosen option that is disabled for a while stays chosen
  (`ItemBoard::staged_answers`); while one is, Send is disabled and its
  hover names the first such key and its reason. A choice is dropped
  only when its row no longer waits on the owner unanswered or its word
  is gone. An option word holds no space and no comma, so the line
  parses one way. The base text teaches the line of several to every
  agent, since the owner can type it too: each named item answered on
  its own, in order, carried out in one turn with one report, an item
  that moved since left alone (spike `20261204-1704-batch-answer-line`).
  The card survives its agent's removal and is left out of the wire's
  `pins`; a set sync from a device keeps it.
- **"other" and a message (#481).** An unanswered question with options
  shows `other` after them (`BoardItem::other`), unless the agent
  already named an option `other`, which then stays an ordinary option;
  a to-do has none. Choosing it stages `OWN_CHOICE` ("own words", which
  has a space, so it is never an option word) and opens a one-line
  input, 1000 characters at most; an empty one stays chosen and is not
  counted. Below the list a two-row message box takes several lines,
  Enter making a new one; only Send sends. The button reads `Send N
  answers`, `Send N answers + message` or `Send message`, and is
  disabled for exactly what the core refuses
  (`AppCore::item_send_blocked`): any key the tap gate refuses, a
  message alone while the agent itself is gated (`item_agent_gate`), an
  option word with a comma, and a send whose text, with what is still
  held for the pane, passes `SEND_MAX` (4000 characters). An own-words
  answer is recorded as `Tapped` with the folded text as its words and
  history `other "<text>"`: no new `AnsweredBy` variant and no schema
  bump, since an older build fails to parse an unknown variant. The
  helper's `show` tells such an answer (its `other` history line, never
  a comparison with the options as they are now, which `amend` may have
  replaced) as given in the owner's own words, not as a tapped option;
  its history reader shows that line as `answered: in their own words
  on the board, "<text>"`, and `export` carries both, while `list`
  (and `list --search`) marks the answer `ANSWERED in their own words`.
  The message is never stored: it waits in the held send (`HeldSend`)
  until it is typed, and a send the core refuses, a failed save or a
  held send dropped because the pane went hands it back to the box
  (`Effect::ReturnItemMessage`), ahead of anything typed there since,
  since the card empties the box on Send. While the tmux server
  restarts the core refuses every send, typed or one line, with
  `HOST_RESTARTING` (the card disables Send with that reason), and a
  held send waits; the host list after the restart finds the pane gone,
  so the message comes back.
  What is typed, each part only when present:

  ```
  d5 file, d6 no
  d7 other: ship it, but not on Friday
  Owner message: I am out after three.

  Leave the rest for Monday.
  ```

  A second send while one is held joins it: words into the one line,
  own lines and labelled messages appended in order. With no own words
  and no message the bytes and the path are those of the one line
  (`Effect::SendAnswer`); otherwise `Effect::SendTyped` reaches
  `ProcessHost::send_typed`, which tmux runs as `send-keys -H` of the
  text with LF line breaks, TAB as a space, other control characters
  removed and one trailing space (a final `\` or an open emoji popup
  would otherwise take the Enter), then Enter after 150 ms (spike
  `20261207-2116-typed-newline`). Claude Code takes that as one typed
  prompt, where a paste of more than three lines is marked as pasted.
  The base text tells a Claude Code agent that an `other:` line answers
  that item only, already recorded, and that `Owner message: ` starts a
  message to it that answers nothing. Codex has no direct board send. Desktop drafts are
  described under Codex conversations below.
  `tests/live.rs`'s `items_typed_send_live` passed (2026-12-07, Claude
  Code 2.1.339, haiku): one `send_typed` of an option answer, an
  own-words answer with a comma and a message with a blank line and
  non-ASCII text, 3,950 characters, arrived as one user record with no
  paste marker; the agent carried out D1 and D2 and left D3, which only
  the message named, open.
- **A removed agent.** `standing.remove` trashes the record and leaves
  the items file; an agent made again under the name (once the remove's
  undo window has closed) reads it back, keys continuing from the old
  ones.
- **Reads.** `standing.items` on the control socket and
  `GET /api/v1/standing/{name}/items` on the remote port, every string
  masked under the agent's project and record policy; the port's
  content key `standing_items` moves with each save and each policy
  change.

Known gaps:

- A running agent learns the helper only at its next Restart, which
  rewrites the base text and adds the rule.
- `tests/live.rs`'s `item_helper_live` passed once (2026-12-03, Claude
  Code 2.1.336, haiku): the interactive pane ran the helper as a plain
  command with no permission prompt. The owner's own settings had that
  session in auto mode, so the run does not separate the allow rule
  from auto mode; a pane in the default permission mode is not
  measured.
- Codex now also offers desktop drafts (see Codex conversations below).
- A crash between a Send's save and the keys reaching the pane keeps the
  answers recorded but never typed; the agent sees them on its next
  `list`. A held send is not on the record either, so a restart drops it
  the same way.
- A running agent learns the line of several answers only at its next
  Restart, which rewrites the base text; one started before reads the
  old text, which teaches one answer per line (assumed, not measured).
- No headset or web surface chooses or sends answers.
- An option word with a comma, opened before commas were refused,
  cannot be sent from the card; the owner types it instead.
- The card's message is not stored. A restart drops a held one, and a
  pane write that fails loses it with only the failure notice.
- A typed send under Claude Code's vim mode, or with `chat:newline`
  rebound, is not measured; neither is typed text past 4.2 KB, hence
  `SEND_MAX`.
- If an agent exits without saying so and leaves a shell in its pane,
  each typed line of a send would run there as a command.
- A running agent learns "other" and the message label at its next
  Restart; the card's hovers say so, and nothing marks an agent whose
  base text is older than the build.
- Why spike 15 saw a typed blank line submit, which Claude Code
  2.1.337 and 2.1.339 did not, is not known.
- A `.bak` read in place of an unreadable file is logged, not shown.

## Local network after a relaunch (2026-12-07)

Built (#444): the app says when programs under its tmux server may have
lost local network access, what a server restart would end, and warns of
it before an update. Nothing restarts without the owner's confirmation,
and how the server is started does not change.

macOS charges a local network connect to the "responsible" app, and a
tmux server that outlives the app instance that started it can leave
the non-Apple programs in its panes refused with `EHOSTUNREACH` (errno
65, "No route to host") while `/usr/bin/nc` and `ssh` to the same
address succeed. It is not universal. The owner has seen it here after
updates, and the one relaunch without an update (2 Dec) kept working for
an hour, for reasons not known. Other projects (muxify, tuios) report it
as soon as the starting app exits, with no new build, so the app does not
tie it to a version change.
macOS offers no API that says whether a process has access, so the app
reports what it can know:

- **A server that outlived its app.** `ProcessHost::server_pid` (tmux:
  `display-message -p '#{pid}'`, which never starts a server; no server
  is `None`) is asked in `SwitchboardApp::start` right after the store
  loads, before anything can spawn. A server already there was started
  by an earlier instance: `AppAction::HostServerOutlived(pid)`, ignored
  by a read-only instance, whose other instance may own the server.
  While that finding stands the host poll's read lane reads the pid too
  (`HostWork::list`'s `ask_server`, under the same `host_gen` guard),
  and `HostServerChecked` with a different pid or none ends the finding.
  The watch is on only when `main.rs` calls `watch_local_network` on
  macOS.
- **A refused connect.** `switchboard-mcp`'s connect notes an address
  whose dial failed with `HostUnreachable` (loopback aside); only if the
  whole connect then fails does `mcp::lan` run `/usr/bin/nc -z -G 3` on
  it, as the control, and send `session.lan-refused` (`Idempotent`,
  with the pane's launch token, to `control.sock`) with whether `nc`
  reached it. At most once a minute per process, only inside a
  Switchboard pane, only on macOS; a failure to send is ignored and the
  agent's tool result is unchanged. The core checks the token, strips
  control characters and cuts the target at 80 characters
  (`ControlAction::LanRefused`, `AppAction::LanRefused`). A proven
  refusal (the control got through) is never replaced by an unproven
  one, and the first proven one brings back a dismissed toast.

The finding (`core::lan::LanFinding`) is transient, never on a record:
every start asks the host again, so a relaunch finds the state again,
and a dismissal lasts one run. The main window shows it as a toast that
does not expire, with "What to do…" and "Dismiss"; the Settings window
has "Local network…" while there is one. The dialog says why, what was
reported, to check System Settings, Privacy & Security, Local Network,
and, only for a server that outlived its app, that restarting it is the
likely cure (not a certain one) and what it ends (running sessions by
kind in every space, counts only, with how many are mid-turn or
waiting, from the same `AppCore::restart_cost` the restart's
confirmation lists by name). It then offers "Restart tmux server…",
which closes the dialog and opens the restart's own confirmation (next
section): the same UI state the Settings window's button sets, so the
restart is dispatched only from there. A restart from the app ends the
finding, since the new server is this run's: the next host poll reads
no server or a new pid (`HostServerChecked`). A refusal under this
instance's own server gets no cure and no button, since a restart would
not change who started it.

Known gaps:

- A Codex session's `switchboard-mcp` reports nothing: Codex does not
  pass the pane's variables to its MCP children by default. Nor does a
  pane running an older `switchboard-mcp`.
- Only `switchboard-mcp` reports: another program's refusal (a Homebrew
  Python) stays unseen; the outlived-server flag covers it.
- TCP only; a scoped IPv6 link-local address reaches `nc` without its
  scope, so its control may fail and the refusal reads as unproven.
- Not run, since each needs a signed, granted bundle, a Local Network
  change or a LAN connect from this Mac: a real denial, an in-place
  update of a signed and granted bundle, a byte-identical reinstall,
  and the `nc` control against a refused connect. None gates the
  feature. At the next release, note whether the toast shows, whether
  a paired call fails, and whether the failing call raises the proven
  wording.
- On a test build (test data directory, `switchboard-test-444`
  socket): a launch with no server flagged nothing; a relaunch over the
  shell the first launch left logged `tmux server <pid> was running
  before this start`. Screenshots of the window came out blank (no
  screen recording grant where it ran), so the toast, the dialog's
  counts and the clearing after `kill-server` were checked only in the
  headless and core tests.
- No start method that keeps the grant across an update is built; a
  helper app or a launchd agent that owns the server is untested.

## Items read back, amended and exported (2026-12-07)

Built (#467, spike `20261207-2015-item-detail-size`): an agent reads one
item back whole, keeps a long markdown detail on it, amends an open one,
lists closed items or searches them, and exports them.

- **The record.** `ITEMS_SCHEMA_VERSION` 2. `Item` gains `detail` and
  `detail_left_out` (both default, so no migrate step; an older build
  reads the file and refuses to write it). The detail is cut to
  `DETAIL_MAX` (16,000 characters) at the last whitespace before the
  cap, else hard; blank lines at the start and whitespace at the end
  are trimmed. A whole file of 60 such items saves in about 9 ms. An
  item stored with no `asked` line is read with one made from its
  opening; nothing is written.
- **Amend.** `ItemCall::Amend` changes an open item's title, body,
  detail or options (`--recommend` alone moves the mark). Its options
  cannot change while an answer is recorded and not yet carried out;
  the title, body and detail can. One `changed` history line,
  `amended: ...`, keeps the earlier title, options and body whole and
  an earlier detail's length only. The state, the answer and the links
  are untouched.
- **The reply.** An `open`, `sub` or `amend` carrying a detail answers a
  second line, `detail stored: N characters` or `detail cut: kept K of
  T characters`. A helper that sent a detail on `open` and gets the bare
  key back is talking to an older app, which dropped the field: it says
  the detail was not stored and to add it with `amend` after a restart,
  never to open the item again.
- **Reads.** `session.items.read` (a query, a kind of its own so an
  older app refuses it rather than answering a plain list) carries
  `ItemRead::Show`, `List` (closed, oldest close first, `--since` a
  local date; `--search` over title, body, detail, the current answer
  and every history line) and `Export` (markdown, every written text in
  a block quote so a heading or fence in it stays inside; or JSON).
  Every helper read, the plain `list` included, renders from views
  masked with the agent's project and record sets
  (`AppCore::agent_items`, then `mask_item`, which now covers the
  detail), and is refused when the set cannot be resolved. `show` puts
  the owner's answer (typed or tapped, and when it was carried out) and
  the close note first and the detail last. Export is the token
  holder's own items only.
- **Instructions.** The base text teaches `show`, `amend`, the closed
  and searched lists, `export` and `--detail-file`: anything longer
  than one line goes in a file, a close carries a note, `show` comes
  before acting on a late answer, and an export is private.

Known gaps:

- Running agents learn the new commands only at a Restart, which is the
  owner's to do.
- A staged, unsent choice on the board survives an amend of that
  option's text.
- Masking covers only set values, and finds only a whole one. The
  detail cut can split a value holding a space or a line break, or any
  value when there is no whitespace to cut at. The existing hard cuts
  of other fields (`cut`: body, notes, consequences and the rest) can
  split any value. Answer lines stored before this change hold escaped
  quotes.
- The file only grows; at about 500 full details a save is about 25 ms
  on the frame.
- Not measured: the frame cost with a real secret set, whether a fresh
  agent reads `show` correctly, and whether `export > file` runs
  without a permission prompt. Whether a multi-line quoted `--body`
  raises a permission prompt is unsettled, so the base text sends
  anything multi-line to `--detail-file`, which works either way.

## Restarting the tmux server (2026-12-07)

After an update, the panes of the old tmux server could lose Local
Network access ("no route to host"), and restarting the server by hand,
so that the running app was again responsible for it, restored the access
(issue #444, the owner's observations). Settings
now has "Restart tmux server…". Nothing about it is saved: the record
ids, host names and resume handles are what bring the sessions back,
and an app that dies mid-restart starts into the ordinary reconcile,
which is the same end state.

The confirmation is worked out each frame from
`AppCore::restart_cost`: the running panes by kind; agents mid-turn
(working, starting, or held by background work) and sessions waiting
on the owner, by name; the services that start again; the reviews it
pauses; and, when a runner record exists, a runner answers or an
attempt is open, what becomes of the Dispatch runner
(`runner_after_restart`, the same function the restart decides by) and
the tickets with an open attempt. It says that a turn in progress is
cut off and may be lost, and that the session can be resumed; whether
the partial reply survives was not settled. It does not say a new runner
starts the lost attempts again: a cut-off agent fails its attempt or
holds its stage, which asks the owner; only lost checks restart by
themselves, and a runner that is up goes on scheduling. Mid-turn work is
listed, never a reason to refuse.

`RestartHost` pauses every review run waiting on an agent (a file
landing later would otherwise prompt, or resume, the next agent), drops
queued Codex launches, decides the runner's fate while the snapshot
still holds its pane, and emits `ShutDownHost`. `TmuxHost::shut_down`
reads the server's pid, sends `kill-server`, and waits up to 30 s for
that pid to be gone; neither `kill-server` returning nor "server exited
unexpectedly" proves exit (the kill-server spike held a server 22 s
behind an unresponsive client). It runs on a thread of its own, on
neither host lane. Until it answers, host lists are ignored (the old
panes stay in the snapshot, so the reconcile keeps their last output),
launches are refused, and so is whatever would type at one of those
panes or set a review waiting on one (an answer waiting on a turn's end
is held, not typed), and the runner's let-go and stale restart do
nothing. `HostShutDown` then lists the empty host, closes the open runs,
queues the runner behind a Stop when its record still says to come back,
so a Stop or Start made meanwhile stands (it launches on the
first silent status past `RUNNER_LET_GO`, since the old runner may hold
`runner.lock`), and launches the other approved autostart services. No
agent is resumed. A runner the app's service is not running gets no
start, which would be answered and would clear `autostart`. A failed
shutdown starts nothing and says to restart again once the old server
has exited.

The control port's `host.restart` is refused unless the owner opened a
five-minute window from the confirmation, and the window is used up by
one restart. Paired devices get no route; the web page and the headset's
hosts list say the restart is done on the Mac.

Known gaps:

- A process that ignores SIGHUP survives the kill, as do checks, command
  reviewers and first clones in their own process groups, and a slow one
  may still run when its service starts again (such a service may still
  hold its port).
- A tmux command that never answers leaves the restart pending until the
  app quits.
- A runner slower to exit than `RUNNER_LET_GO` drops the queued start
  with `RUNNER_STILL_ANSWERS` and clears autostart, as the runner's own
  Restart does.
- The window guards the op, not the machine: an owner-side process can
  already end sessions with `session.kill` or `tmux`.
- A write still queued behind a hung one can reach a restarted service's
  pane, the existing gap for a kill and respawn under one name.
- The Local network dialog (#444, above) opens this confirmation for
  a server that outlived its app; its toast and the update warning do
  not offer the restart.
- No drain form that moves sessions to a second server: the socket name
  is fixed (`TmuxHost::default_socket`), so a second server needs a
  socket field on every record and a schema bump, and would leave two
  Local Network states.
## Ticket waits (2026-12-07)

Built (#475): `switchboard-item wait <key> --on-ticket <ticket> [--for
decision|stage|done|failed] --then <next>` arms a wait that Switchboard
owns, so a standing agent no longer keeps a `dispatch wait` of its own
that dies with its session. The wait is data on the item
(`WaitsOn.ticket`, a `core::items::TicketWait`, `ITEMS_SCHEMA_VERSION` 3;
an older file reads with no ticket wait), written only through
`Effect::SaveItems`. Rehydration is the items load at start: the next
status poll checks armed waits, and the next time the agent is between
turns takes an owed line. The agent re-arms nothing after a restart.

- **Arming** (`AppCore::arm_ticket_wait`, in the core because it reads
  the status). Refused, with nothing changed, for a `--host` that is not
  `local`, `localhost` or this app's server name, while the last status
  poll failed, and for a ticket the runner does not list: a wait that
  can never fire is the silent failure the issue is about. `--for`
  defaults to `decision`. A new wait replaces the item's last one; on
  the same ticket it carries `told`, the marks of earlier fires, plus
  the last fire's mark whether its line reached the agent or not, so a
  gate still pending never fires twice. A line the agent was never told
  is quoted in the reply of whatever wait replaces it, on a ticket or
  not. A close already told refuses the wait, as a park already told
  refuses `failed`; the other kinds keep the park's mark while the
  ticket stays parked, and drop it once it is brought back so it can
  park again. A gate already pending, or a ticket already ended, fires
  at the next poll.
  **On a paired host** (`--host <name>`, a host paired in Settings >
  Paired hosts, `core::paired_hosts`): the name resolves to one pairing,
  case ignored, and the wait stores the host's `server_id`, so a rename
  on either side keeps it. A broken pairing or an unknown name refuses,
  naming the hosts there are. The arm needs a read of the ticket no
  older than `READ_FRESH` (30 s) or a live follow already watching it;
  without one it starts a read (`Effect::ReadHostTicket`) and refuses
  with "run the same command again", and the rerun arms on what the read
  found. `switchboard-item` reruns it itself while that refusal
  (`switchboard_control::ARM_STILL_READING`) comes back, after 0.5, 1,
  1.5 and 2 s, so an arm whose read lands within about 5 s takes one
  command. The saved wait adds the ticket to the host's follow
  (`Effect::FollowHosts`).
- **Firing** (`ticket_waits::fires`) reads the `Status` the app already
  polls every 2 s, only a fresh one, never the stale one kept while the
  runner is away. `decision`: the first `pending` decision not told, in
  any ticket state (a `stuck` question holds a parking or closing
  ticket); `stage`: a stage index other than the armed one that names a
  stage (past the last one waits for the close); `done`: a finish;
  `failed`: a park or any other close. A finish is a close with
  `dispatch_control::DONE_REASON`. `decision` and `stage` also fire on a
  park or a close; a park or a close counts only once settled and then
  wins over a stage change; a ticket the runner no longer lists ends any
  wait. A `done` or `failed` wait that ends the other way, or on a
  ticket gone, fires with `The wait was for <kind>, so do not do its
  next step` in place of `Then:`. Each agent's fires go in one save
  (`ItemsThen::TicketFired`), with a `note` in the item's history.
  A paired host's ticket fires by the same rules on what its follow
  reports: the adapter (`adapters::paired_hosts`) keeps a pinned
  WebSocket on `/api/v1/events` per followed host and, on each ticket
  event and every reconnect, reads the listing (whether that host's
  runner answered) and each watched ticket. A ticket the host does not
  have, while its runner answers, ends the wait as gone. Pings every
  30 s; a link silent for 75 s is dead; reconnects back off from 1 s to
  30 s. A 401 or another key at every address marks the pairing broken,
  and its waits end; so does Remove.
- **The line.** `Switchboard ticket event, not the owner: D5 ticket
  8a0dd2c1 asks decision d3 (approve-plan) at head 1a2b3c4d5e6f. This
  wait has fired and is no longer armed: arm it again or close D5. Then:
  <next>`; or `moved to stage <name>`, `finished: every stage is done`,
  `parked: <reason>`, `closed: <reason>`, `is not in the runner's
  tickets; the wait ended`. A paired host's ticket reads `ticket
  8a0dd2c1 on studio`; a removed or broken pairing ends its waits with
  `the pairing with studio was removed; the wait ended`, and every kind
  of wait, `decision` and `stage` included, ends with `The wait was for
  <kind>, so do not do its next step` in place of `Then:`. It says it
  is not the owner because the owner did not type it; the hook reports
  a prompt that starts with the prefix as injected, so the agent's turn
  on it is a wake (see "Silent turns"). It says the wait is spent
  because, told so only by the base text, a haiku agent in
  `ticket_event_live` did the next step and left D1 as it was, reading
  its notes as saying the wait was still in place. Every piece from the
  runner is one line with control characters removed and cut (200
  characters for a reason). The head is the decision's attempt's
  (`DecisionView.head`, filled by the runner from the attempt; many
  gates have none, and the line reads whole without it); the decision's
  question is left out.
- **Delivery** (`core::owed`, #537) has two routes, and a line takes
  exactly one. A line is *owed* while its `Fired.sent` is unset on an
  open, waiting item; `sent` means handed to the agent, by either route,
  and `mark_owed` is the one place it is set or cleared. Ticket waits are
  the first `OwedKind`, a subscription's decisions the second ("Decision
  subscriptions") and due times the third ("Due items"); another kind of line owed to a standing agent
  adds a variant and its arms there.
  *Shown at the next tool call.* Claude Code puts a `PostToolUse` or
  `PostToolUseFailure` hook's `additionalContext` in the model's next
  request (`spikes/20261221-2200-hook-context`), and both hooks are
  already registered. For each running Claude Code standing agent whose
  launch brief is not owed, the app keeps what is owed in an offer file,
  `<data dir>/owed/<record id>` (0600 in a 0700 directory, temp file and
  rename): a receipt, `ticket:D1:<fire time in ms>` per line, and under it
  the text, the owed lines followed in brackets by words that say the
  line was shown and not typed, is part of the agent's work, and waits
  for the owner's request in a turn the owner started. The file is a
  cache: `sync_owed_offers` runs after every action and writes or removes
  it whenever the record wants something else, so firing, closing,
  re-arming, a dead pane and removal need no code of their own. It does
  not wait for the pane to be ready, since a hook presses no keys.
  `switchboard-hook` claims the file by renaming it to `<record
  id>.taken`, prints it, and logs the receipt as `shown` on the tool
  call's own line; a payload with an `agent_id` never claims, because a
  subagent's hook output reaches that subagent alone. The log reader
  turns `shown` into a second event, `EventKind::OwedShown`, at the tool
  call's `at`, so the core applies it outside the "no newer than the last
  event" rule; the fire time in the receipt makes a replay or a stale one
  harmless. The lines are marked in memory at once, because a `Stop` in
  the same poll is applied before any effect runs. A receipt from a
  replaced conversation marks nothing. A shown line leaves the turn's
  state alone, so a wake stays a wake and a person's turn theirs, and it
  is not drawn in the conversation view.
  *Typed between turns* is the fallback, for a turn with no tool call
  left: the third step of `deliver_at_stop`, after an answered ask and
  held answers, never joined to either. It types only when
  `ready_for_prompt` says the line would arrive as its own prompt
  (Claude Code, running, between turns, no trust question, no answer
  waiting, the owner has not typed in the embedded terminal within
  `TYPED_HOLD`), no answers are held, nothing was typed this turn
  (`answer_typed`, which held answers and the launch brief now set too,
  and which the answered ask waits on), and the launch brief is not
  owed. The offer is taken back first (`Effect::TakeBackOwed`): unclaimed,
  it is gone and every check is made again before typing; claimed, nothing
  is typed and the next host list asks again. A claim with no receipt for
  10 s, twice the hook's timeout, is a dead helper's and its lines are
  typed. The lines are marked sent in memory, saved
  (`ItemsThen::TicketType`), then typed, marked relayed so a question
  the agent has open for the owner stands, and marked as a prompt being
  submitted. A failed save puts nothing in the pane, clears the mark and
  lets a later turn try again; a write refused at a dialog clears it with
  one save. The host list visits agents with an owed line, so a
  line fired with no pane is typed in the next session, after its brief,
  once. Closing the item cancels its line. While the tmux server
  restarts `ready_for_prompt` refuses, so an owed line stays unsent
  through the restart and is typed in the agent's next session like any
  line owed with no pane.
  *Order.* The app runs each effect's reply, and all that follows from
  it, before the next effect, so `finish` puts every `DropOwedClaim` and
  then every `OfferOwed` first: neither reports anything, and an offer
  left to its turn could be written after a nested action had typed its
  lines. After a restart nothing is known of the files: `poll_events`
  replays receipts logged meanwhile before the first host list, and the
  first action rewrites or removes each offer.
  *Several at once* go as one line on either route: `Switchboard ticket
  event, not the owner: 3 events, oldest first. [1/3] D5 ... [2/3] ...`,
  each part the stored line without its prefix, while the whole stays
  within `BATCH_BYTES` (4000 bytes); the rest stay owed for the next
  delivery. One line alone goes exactly as stored.
  *Trust.* What is in `owed/` enters the agent's context. The data
  directory is already trusted as the source of the lines that are typed.
- **Codex** gets no ticket line typed: its wait fires on the card and in
  `list --waits`, marked not delivered, and the base text tells it to
  look. Only due lines are typed there ("Due items").
- **The card** shows an armed wait as `on ticket 8a0dd2c1 (decision)` in
  Waiting with a `runner not answering` chip while the last poll
  failed; on a paired host as `on ticket 8a0dd2c1 on studio (decision)`
  with `host not answering` from a lost link until a ticket is read
  again, or `its runner not answering` while that host's runner is, a
  free-text `--on` as `(a note; does not fire)`, and a fired
  wait in Answered with its line and `waits to reach the agent`, `sent,
  not yet carried out` or `not delivered to Codex`. `list --waits` gives
  the same state per item, or `no armed waits`, rendered from the masked
  views every helper read uses (`ticket_waits::waits_text`); `list` and
  `show` name an item's ticket wait too.
- **A failing save.** A fire or a sent mark that cannot be written is
  tried again by the next poll or host list, with one notice per agent
  until a save lands.
- **Runner silent.** Armed waits stay armed. After 30 s with no status
  answered while a wait is armed or a project here is subscribed to, one
  app notice says the runner is not answering and that ticket waits and
  decision subscriptions hear nothing until it does; once per outage,
  reset by the next answer. Nothing is typed to the agent. Only waits and
  subscriptions on this Mac count. A paired host silent for 10 minutes
  (`HOST_SILENCE`) while a wait on it is armed or a project there is
  subscribed to gets one notice of its own, reset when a ticket or list
  read lands: an `/info` answer alone does not end the outage.

Known gaps:

- Remove forgets the pairing here only; the device stays on the other
  host's list until it is revoked there.
- A host too old to read `/pair`'s `scope` grants its window's scope;
  Settings says so for a pairing that got `control`, which this Mac
  never uses beyond reading.
- The other host's silent runner shows only a chip on the card; no
  notice is raised for it.
- Waits are per ticket. A project's decisions alone are project-wide
  ("Decision subscriptions"); its stages, parks and closes are not.
- An arm on a paired host whose read takes longer than about 5 s (a
  silent stored address ahead of a live one costs 3 s on each of the
  read's three requests) still takes two commands, and a silence
  recorded in the last 30 s refuses with "is not answering" without a
  retry, though that refusal starts a read a later command arms from.
- The status is state, not history: stages passed while the app was
  shut read as the stage the ticket is on now, and a gate opened and
  answered meanwhile is not reported.
- A crash between the save that marks a line sent and the keys reaching
  the pane, or a dialog that eats them, loses the typed line;
  `list --waits` still shows it.
- A line typed as a turn starts can fold into that turn: Claude Code
  queues a message typed while it works.
- A turn with no tool call left, or one long blocking call, gets the line
  only at its end.
- A helper killed after it printed and before it logged, or a receipt
  whose save fails and is followed by an app restart, shows a line twice.
- A turn interrupted after a logged claim can lose the line; `list
  --waits` still shows it.
- Whether models larger than haiku act on a shown line as often was not
  measured (`ticket_event_shown_live` is haiku's; the spike has the
  counts).
- `PostToolBatch`, which fires once per batch of calls, is not used: a
  running session does not pick up a hook added to its settings.
- A draft left in the embedded terminal past `TYPED_HOLD` is submitted
  with the event line as one prompt, as the owner's words, with nobody
  there (as for the supervisor's deliveries). Keys typed into an outside
  terminal attached to the pane are not seen at all, so no hold applies
  to them.
- A runner outage is a card chip and one app notice on this Mac; nothing
  is typed to the agent.
- Codex gets no ticket line typed.
- A running agent learns the new form at its next Restart, which
  rewrites the base text. The base text's silent paragraph names the
  ticket line as a wake: do its Then step and arm again or close first,
  then reply `NO_UPDATE` alone, never when the event needs the owner or
  its `Then:` step is to tell or ask the owner.
- `ticket_event_shown_live` ran once with haiku (2026-12-21): asked only
  for `sleep 1`, the agent was shown the line at its first tool call, ran
  the `Then:` step in that turn and told the owner in its reply.
- `ticket_event_live` ran twice with haiku (2026-12-07), in a throwaway
  pane on a private socket with a stub helper. With the first wording
  the agent read the line as an event and not the owner's word and did
  its `Then:` step, but ran no helper call and left D1 alone, saying its
  notes had the wait in place. With `This wait has fired and is no
  longer armed` added it re-armed D1 with `--on-ticket` in the same turn
  and did the step. That run also asked the owner's own `switchboard`
  MCP server about the real ticket the line names and reported the line
  as contradicted by it; the test now launches with
  `--strict-mcp-config` and was not run again. One run per wording
  measures no rate.

## Items detail and history on the card (2026-12-07)

Built (#468, spike `20261208-0129-detail-frame-cost`): the Items card
opens an item's detail and history in place, lists closed items, and
marks an open item the agent amended since the owner last opened it.

- **The record.** `ITEMS_SCHEMA_VERSION` 4. `Item` gains `seen_history`
  (default 0, so no migrate step): how many history lines there were
  when the owner last opened the item on the card. A count rather than
  a time, because history only appends, so it needs no clock and cannot
  tie with an amend made in the same instant. It is on the record so a
  restart does not mark every amended item again. An item amended
  before this build is marked until it is opened once. Which folds are
  open is not recorded.
- **The mark.** `Item::amended_since_seen` is true for an open item with
  a `changed` line past `seen_history` that starts `amended: `; a wait
  and a close write `changed` lines too and do not count. Only the agent
  amends, so the owner's own taps never raise it. `BoardItem::changed`
  carries it to the card.
- **Seen.** The click that opens a marked row dispatches
  `AppAction::ItemSeen`, never drawing, so a failed save is not retried
  every frame. The core saves a copy with `seen_history` moved to the
  end through the existing `Effect::SaveItems`, installed only on
  `ItemsSaved`: a failed save raises the usual notice and leaves the
  mark, and a read-only instance drops the save. An amend that lands
  while the row is open shows the mark until it is shut and opened
  again.
- **The fold.** Every row, answered and fired ones too, has `Show
  detail` on its title line, after the key and title, with the amended
  mark beside it (wrapped to a line of its own when it does not fit), so
  a shut row is no taller than one without a fold. Open, it draws the
  detail through the markdown viewer, a line when the cap cut it, and
  the history oldest first, each line named as `show` and `export` name
  it (`items::card_history`). Folds start shut and nothing opens them
  all: the spike measured 0.1 ms a frame with sixty 16,000-character
  details shut, 0.6 ms with one open, and 50 ms with all open. Only open
  rows read their detail and history from the store. The detail is read
  by reference; the history is not: every frame, each open fold copies
  its lines into the wire view and formats them again, and an amend line
  holds the whole old body. That cost is not measured. No parse cache is
  added.
- **Closed items.** `Show closed (N)` under `Done today`
  (`ItemBoard::closed`) lists `AppCore::closed_items`, newest close
  first, 50 at a time with `Show more`: key, title, `done` or `dropped`
  with the time, the body and the same fold. No options, no input, no
  mark.
- Text is drawn unmasked, as the title and body already were.

Known gaps:

- The web page draws no item's history and no closed list ("Items board
  on the web page"); the wire's pins leave the card out.
- An earlier detail's text is not kept, so an amend line says only that
  the detail was added, removed or changed and its old length.
- A click on a link in a detail hands the link, `file://` included, to
  the default browser, as answer cards do; what a custom scheme
  launches is not established.
- The closed list was not measured in the running app.

## A ticket on a base of its own (2026-12-07)

Built (#474): `dispatch take <project> … --base <branch>` (also
`<lane>=<branch>`, `commit:<sha>`, `<lane>=commit:<sha>`, and `pr
<lane>/<n>` for an open pull request's head on the lane's own remote)
cuts a ticket's branches there instead of at the pipeline's base, and
every range, question and prompt is read from that record. Spike:
`spikes/20261208-0131-base-merge-rebase`.

- **The record.** `Ticket.bases`, a map from key to
  `TicketBase { kind: Branch | Pr | Commit, name, pr, offer, leaving,
  kept }` (`RECORD_VERSION` 39; an older record reads with an empty
  map). The key is a lane's name for a lane with a repository of its
  own, `root` for the tree and every repo-less lane, which share one
  branch. It sits on the ticket because take saves it before any lane
  exists. An absent key is today's behaviour at every site.
  `LaneRecord.base_sha` keeps its meaning, the commit the lane sits on,
  and every range counts from it, so a base's own commits are never the
  ticket's. `StageEntry.bases` keeps the map at each stage entry, and a
  `--discard` restart puts it back with the heads and `base_sha`
  (`restore_bases`). A value equal to the lane's pipeline base records
  nothing.
- **One resolver.** `base::lane_start`, `base::tree_start` and
  `Runner::ticket_base_ref` give `<remote>/<name>`, or the commit, else
  what `lane_base_ref` gives. The cut, `lane_base_sha`, the refresh and
  the tree's bring-up, the unchosen-lane detach (falling back to
  `base_sha` when the ref was pruned), the merge watch's base probe, the
  human gate's question (`over origin/feature-x (PR #12)`, its summary
  from `base_sha`), the rebase remedy, the review base of a root
  context and the restart fallbacks use it. The deploy of a lane's base
  keeps the pipeline's base tree. A branch is checked after the cut's
  fetch: missing, the ticket parks naming it; a `Pr` base also parks
  unless `<remote>/<branch>` is at the pull request's head, which is
  what catches a fork.
- **The verdict** (`base::verdict`, pure) is read at the stage-start
  refresh after the fetch with `--prune`, and at each merge-watch poll,
  only for a `Branch` or `Pr` record. The base's own pull request is
  looked up (by number, or by head branch) only while the base is not
  the pipeline's branch; a remote on no provider Dispatch reads counts
  as not merged. A deleted ref is a reading, not an error. First match
  wins:

  | Reading | What happens |
  |---|---|
  | merged, the ticket's PR already goes where it merged | record the move as the provider's (`leaving` set), ask nothing, bring up |
  | merged, ref present, not `kept` | `base`: move, keep, park |
  | merged, ref gone | `base`: move, park |
  | ref gone, lookup unreadable | `base`: recheck, park |
  | ref gone, not merged | `base`: move (to the pipeline base, dropping the base's commits), recheck, park |
  | `base_sha` not under the new head, not agreed in `leaving` | `base`: move, park (a force push, told by ancestry: a dropped commit leaves behind at 0) |
  | anything else | bring up as now |

  A branch base's merged pull request counts only while the ref is gone
  or still at the head that merged, so a long-lived branch that merged
  once and moved on is not read as merged. A merge answered `keep` is
  not recorded as the provider's move while the ref exists. One `base`
  question is open at a time and only its context carries an `offer`, so
  an answer never moves a base it did not name. `move` records the offered
  branch (a plain `Branch` from then on when the name changes) and sets
  `leaving` to the lane's `base_sha`; the next bring-up is `git rebase
  --onto <onto> <base_sha>` (`Repo::rebase_from`) while that commit is
  under the head, which replays only the ticket's own commits, and then
  clears `leaving`. "Up" on a recorded base is ancestry
  (`Repo::is_ancestor`), not the behind count. A move of `root` moves
  every repo-less lane's `base_sha` together. The tree's own refresh
  never asks: it follows a fast-forward or an agreed move and otherwise
  leaves the tree with a warning.
- **The pull request read back.** At `pr-checks` and `pr-merged`, a
  recorded lane's pull request is compared with the base's name; a
  difference (unless the verdict above reads it as the provider's move,
  never with `refresh = false`) withdraws a pending merge question and
  asks `base` (recheck, park) naming `gh pr edit <n>
  --base <name>` on GitHub, the provider's destination branch elsewhere;
  the attempt does not pass meanwhile. A closed pull request on a
  deleted base says it cannot be retargeted and gives the push line.
- **At the merge watch** a `base` question cancels the merge question;
  while `leaving` is set the ticket goes back through the `pr-checks`
  stage before it (whose refresh brings the branch up), or, refused or
  with no refresh at that stage, the
  merge question says why and that the branch holds the old base's
  commits. With `refresh = false` the watch reads no base. A merge
  question on a base other than the pipeline's names
  the branch it merges into.
- **Prompts.** `{base.branch}` is the recorded branch, else the
  pipeline's (for a commit or a pin, the pipeline's); command gates get
  `DISPATCH_BASE`, the lane's `base_sha`.

Known gaps: the deploy of a lane's base still deploys the pipeline's base
for a ticket that did not choose the lane; Bitbucket's behaviour when a
destination branch is deleted, and GitHub's closing of dependent pull
requests, are unverified; a base that merges while a ticket waits at a
human gate is noticed at the next refresh stage, not at once.

## The title bar is opaque (2026-12-11)

Built (#518): on macOS 27.2.1 the main window's title bar was
see-through (window alpha 0.00 in the bar, the desktop showing
through). Spike: `spikes/20261211-1505-titlebar-opaque`.

- **The cause.** The root viewport is created with
  `with_transparent(true)` (`native_options` in `src/main.rs`), which
  winit turns into a non-opaque `NSWindow` with a clear background, and
  macOS 27 draws such a window's title bar see-through. Other projects
  report and fix the same on 27; none names 26.
- **The fix.** `draw_frame` sends `ViewportCommand::Transparent(false)`
  to the root once, on its first frame (`UiState::opaque_sent`).
  winit's `set_transparent(false)` makes the window opaque with
  `windowBackgroundColor`; the bar measured alpha 1.00 in light and dark
  in the spike, and it recolours and stays opaque across a theme switch.
  No native code and no OS gate.
- **Why the root flag stays.** eframe builds every viewport's painter
  from the root's transparency flag and egui-wgpu picks the surface
  alpha mode from it once, so the caption and preview overlays of the
  Prompt Box are transparent only while the root is created
  transparent. The command changes the window, not the surface, and the
  spike's overlay stayed clear after it.
- **The bar's colour** is the system title-bar colour (255,254,255
  light, 51,50,49 dark), not the palette `bg`, even with the window's
  background set to `bg`. Only a full-size content view could paint
  `bg` there.
- **Pop-out and Dispatch windows** set no transparency and were opaque
  in the spike, so they get no command.

Known gaps: macOS 15 and 26 are unverified (on 15 the command is
expected to change nothing visible); the bar may show see-through for a
frame or two at launch before the command lands; the real caption and
preview overlays and the real pop-outs were checked only through the
spike's builder flags; a `bg`-coloured bar (full-size content view) is
not done.

## Session view height (2026-12-11)

Built (#520): the session view leaves the conversation more of the
window. Nothing stored changes; no action, effect or port is added.

- **The header.** The name is the 19 pt heading style in every session
  view. Stop agent sits with the actions (after the open button, for an
  agent while the Prompt Box is on; the plain message box keeps its own
  Stop), and the host row above the Prompt Box is gone. Side, Terminal
  and Expand activity join the actions, and a More menu holds what the
  meta line and the run bar showed: the kind, the full directory, a
  standing agent's restarts and hand-off age, Copy directory, Copy
  session id and Copy transcript path, and a "Commands and services"
  submenu with each entry's Run, Start or Stop and Open (the run bar's
  logic, shared in `runbar.rs`) and Open Run tab. A standing agent's
  stale and brief-not-sent chips follow the state text on the title
  row. An agent's one meta line is its conversation's; a shell,
  command or service page keeps kind, directory and Autostart. The run
  bar stays on the board.
- **One row or two** (#538). Title and actions share a row when what
  that row shows (the actions, toggles, More, pane toggles, Rename, the
  ticket and standing chips) fits with 120 pt of name (320 while this
  session is being renamed, for the editor) and 120 pt of state text,
  measured each frame by laying the same widgets out in an invisible
  sizing-pass child (`spikes/20261212-0732-header-row-widths`).
  Otherwise the actions, toggles and More wrap on a row of their own;
  under 700 pt the actions go into More. The state text counts as
  120 pt whatever it says, so a change of the state text never moves
  the header; on a tight row it truncates instead. At 1512 pt (a 1264 pt
  page, a 1256 pt carousel card) plain Claude, Codex, shells, commands
  and services take one row; the longest set (a standing Claude Code
  agent with Undo discard and Review plan, about 1435 pt) takes two,
  and one at 1728 pt. The same rule covers the page, a carousel card,
  a pane's session and a pop-out, all drawn by `session::show`.
- **The carousel's top row.** A carousel with cards draws the set's
  name, Grid | Carousel, the count and the strip on one row, with a
  More (Clone, Move to, Add document card, Rename, Delete with its
  confirmation) at the right, and a pane toggle (#516) at each end of
  the row; under 120 pt left for the strip, the strip drops to a row
  of its own while the toggles stay at the top row's ends. Grid sets and empty carousels keep their header.
- **The message panel** (#524) holds the Prompt Box in the crate's
  compact layout (promptbox `09f9237`, `Editor::set_compact`) and opens
  at 156 pt (300 before #520, 252 after it): the least at which the
  editor shows three lines of prompt above its row of controls, with
  the speech-model row a fresh install shows. The one row, at the
  panel's bottom edge inside the prompt's frame, holds the status and
  level, Start listening / Stop, CC, Undo, Clear, Clean up, More and
  Send →; under More are Redo, Delete sentence, Save…, Copy and the
  checkboxes "Ask the AI" and "Commands". The AI row shows only when
  switched on there, while a dictated instruction is captured, or
  while it holds text; the switch (`Editor::show_ai_row`) is per
  session and in memory, like the draft. The toast strip takes a row
  only while it has a line, taken from the prompt, which has it back
  when the toast goes; the speech-model row shows only while the model
  is missing. A test pins three to 3.1 lines, so a crate rev that
  changes the row fails it. The header's More and the Prompt Box's
  More both stay; on a session page the header's is the upper one.

Measured with `egui_kittest` (`session_view_rows` in `tests/ui.rs`) at
1 point per pixel, the same in both themes; a conversation line is the
14 pt body font's row, 19.19 pt.

| Scene | Before | After |
|---|---|---|
| 1512 x 944, carousel, panes closed, run bar of two rows | conversation 285 pt, 14.9 lines | 606 pt, 31.6 lines |
| 1728 x 1079, session page, no commands | 626 pt, 32.6 lines | 826 pt, 43.0 lines |

#520 alone gave 510 pt (26.6 lines) and 730 pt (38.0); the compact
Prompt Box (#524) gave the rest. With the header on one row (#538) the
carousel card's conversation is 644 pt (33.6 lines); the page's is
unchanged at 826 pt. The panel is now 176 pt on the
carousel and 172 on the page: the speech-model row, three lines of
prompt and the compact row.

With #520 and #524, before the header went to one row, the rows above
the carousel's conversation went from set name (49 pt), count, strip, title with actions (49), meta with toggles, two
run-bar rows and the conversation's meta line, 339 pt in all, to the
top row, the title, the actions and the conversation's meta line,
162 pt; the panel went from 320 pt to 272, then to 176 with #524.

Known gaps:

- On one row the header's waiting reason can be truncated (a
  permission for an MCP tool names it in full); hovering shows it
  whole.
- Near the width where the header goes from one row to two, a button
  or chip appearing or changing (Undo discard, Return, "stale") or
  opening Rename moves it between the two, and an open More menu
  closes (its button's id changes).
- The figures are from the headless harness. Screenshots of the
  running app at those window sizes, in both themes, with a toast and
  with the AI row on (`prompt-toast`, `prompt-ai-row` script lines),
  are taken at the try gate; whether the nine-control row fits a
  carousel card at 1512 pt without wrapping is known only from them
  (the row wraps rather than clips, so every control stays reachable).
- While a toast shows, the prompt loses a row to the strip and has it
  back when the toast goes: the compact layout reverses the crate's
  fixed toast strip, accepted for the height it gives back.
- The panel's dragged height is not kept across launches (eframe
  persistence is off).

## Side panes on the session view (2026-12-11)

Built (#517): a session's view in the main window has the carousel's
two side panes, with their bars, chooser, toggles and Cmd+Shift+H and
Cmd+Shift+L. The drawing is shared: `ui/panes.rs` holds the columns
`[left | bar | card | bar | right]`, the panes, the chooser, the bars
and the toggles, and the carousel and the session view both call it.
`PaneHolder` (a set or a session) is the one name for whose panes they
are in the core and the UI.

- **Stored.** `views.json` v12 adds `session_panes` (one `CardPanes`
  per session whose panes were ever touched, its card the session
  itself), one pair of bar places for every session view, and
  `Pane.line`, the line a link named for a document pane. A session on
  a carousel and the same session opened alone keep two states. A v11
  file reads with none, through serde defaults; the bump keeps an older
  build from dropping them. A removed session's entry is pruned with
  the set's stale cards.
- **The chooser.** A lone session has no strip, so a session pane
  offers the sessions of the session's project as its board lists them,
  the session's own edited files as documents, its edited files and its
  own standing agent's items. The session itself and what the other
  open pane shows are refused, as on a carousel.
- **Links.** A file path clicked in the session, or in a session shown
  in its pane, goes into a pane by the carousel's order (an open
  document pane, an open chooser, a closed empty pane, a closed one
  holding a document; a folded one never, nor a closed one keeping a
  session, items or edited files), now with its line, which the pane's
  text marks and scrolls to once per click. If no pane takes it, the
  document view opens as before.
  The carousel's own links keep their line too.
- **Width.** The measured width is kept per holder, so a set's and a
  session's do not overwrite each other. With the Files side open the
  panes fold by the same rule; the side never folds.
- **Keys.** Only the two pane chords are bound on a session view: the
  carousel's previous, next and next-waiting keys step a strip a lone
  session has not got.

Known gaps:

- A session's own window had no panes in this cut; it has them since
  "Side panes in a session's own window", below.
- The line a pane scrolls to is drawn only for a text file: Markdown,
  PDF and other bodies ignore it.
- The remote port and the headset do not show the panes in this cut:
  the panes are a Mac session-view feature only.
- The edited-files pane needs a git checkout to show a diff, in the
  session view as in the carousel.

## Side panes in a session's own window (2026-12-18)

Built (#545): a session's own window (`popout.rs`) has the session
view's two side panes, for every kind of session, with the toggles,
bars, chooser, fold note, Items button, Cmd+Shift+H and Cmd+Shift+L.
It draws the same `panes::columns` around the same page. Spike:
`spikes/20261212-1615-popout-harness`.

- **Same record, same holder.** The panes are `PaneHolder::Session`'s,
  kept in `views.json` as before, so a session has the same panes in
  its window and, once that closes, in the main one, and the bars are
  the one pair every session view shares. No second holder is needed:
  while a session has a window the main window draws only the note for
  it, with no columns, so one window draws a holder's columns at a time.
- **Width.** `SessionPanesWidth` is kept only while the main view is
  that session, so the window sends `PopoutPanesWidth` with its record,
  kept only while the session has a window.
- **Links.** A file path clicked in the window goes to the window's own
  panes by the order of "Side panes on the session view". When no pane
  can take it, the document view opens in the main window, by the same
  rule as there.
- **One window per terminal.** A session in a window's pane can also be
  the main window's page, pane or carousel card, or be in another
  window's pane. There is one `EmbeddedTerminal` per record and every
  draw resizes it, so the first window to draw it in a frame claims it
  (`UiState::claim_terminal`) and the others show a note. The order is
  the main window, the session windows as `Settings.popouts` lists them,
  then the Dispatch window. The claim names the window, since egui can
  run a window's callback twice in a frame.
- **Header.** No session in a session window offers Back, which would
  move the main window. Close window is on the window's own session
  only; a session in a pane has Pop out.
- **Kept fresh.** The conversations of the sessions in a window's open
  panes are read with the window's own.

Known gaps:

- Not seen in a live window. The test harness draws a session window
  embedded in the main one, so two real windows staying apart (input,
  ids, zoom, repaint) is not tested.
- Only the Mac app's session window has the panes: the headset, the
  remote port, the Dispatch window and board or working-set pop-outs
  have none.
- In a session window the Files side, a document pane's own open
  controls and a line number in the edited-files diff still navigate
  the main window, as does a link no pane can take.
- A session's conversation and message box can show in two windows at
  once, sharing one draft.
- A minimized main window still claims a terminal it shows, so a
  session window's pane shows the note for it.

## The script sets the window's size (2026-12-11)

A `window-size <w> <h>` line in `SWITCHBOARD_SCRIPT` sets the main
window's size for a screenshot at a known size. Spike:
`spikes/20261212-0633-window-size`.

- **Outer size.** The figures are the window's outer size in native
  points, title bar included, which is what `screencapture -l` takes.
  They do not change with the window's zoom.
- **Title bar at run time.** The inner size asked for is the request
  minus the difference between the window's outer and inner rects, read
  each frame. `TITLE_BAR` is not used: 32 points is measured only on
  macOS 26 and 27.
- **Held, then let go.** The script runs before the first frame and has
  no context, so the line only stores the request in `UiState`; the
  launch hold (`popout.rs`) asks for it every frame for its 1.5 s, at
  the saved position when a frame is saved on an attached display and
  at the window's own position otherwise. It goes into the hold rather
  than beside it, since of two `InnerSize` commands in a frame the
  last wins. After the hold the window can be resized by hand.
- **Never saved.** A run with the line saves no main window frame,
  neither when the window settles nor at quit, so the next launch opens
  as before. Pop-outs and the Dispatch window are untouched.
- **Cut on a smaller display.** The size is fitted by `window_fit`'s
  rules, so on a display without room the window is shorter or
  narrower than asked, and a warning in the log names both sizes on
  the first frame.

Known gaps:

- Nothing is measured on a 2x or notched display, or before macOS 26.
  Where the title bar differs from 32, `window_fit::fit` still caps
  with `TITLE_BAR`, so only a request over the display is off, by the
  difference.

## Script lines quote names (2026-12-11)

Names of projects, sessions and working sets may hold spaces, and a
screenshot script has to reach them, so `SWITCHBOARD_SCRIPT` lines take
double quotes.

- **The rule.** A word that starts with `"` and has a `"` followed by
  whitespace or the line's end is one word, spaces included, without
  its quotes. Any other `"` is an ordinary character, so an unmatched
  quote changes nothing. It is applied once, where every line is cut
  into words, so it covers every name, path and value.
- **Free-text tails keep their quotes.** `send`'s text, `new-service`'s
  command, `review-object`, `review-file`, `show-message` and the
  `item-*` texts reach their action as typed, so `sh -c "sleep 1"`
  still reaches the shell with its quotes. A quoted stretch there keeps
  its runs of spaces.
- **A set's name at the end or middle.** The `add-*-to-working-set`
  lines take it as the rest of the line, and `set-hours` as every word
  before the hours, bare or quoted.
- **New lines.** `place-file-card <set> <project> <path> <left> <top>
  <width> <height>` adds a file's card if it is not there and places it,
  failing when the rect is taken; `set-pane-widths <set> <left> <right>`
  sets the set's carousel pane widths in thousandths, as stored;
  `dismiss-lan-notice` hides the local network toast for the run and
  leaves the finding in Settings.
- **A failing `set-secret` line** is logged without the line or its
  error, since both may hold the secret.

Known gaps:

- No escape: a name holding a `"` followed by a space cannot be quoted.
- Names are not unique; a line resolves a duplicate to the first.
- No line sets the session view's pane widths.

## Service shell and PATH (2026-12-12)

The pipeline guide says what starts a service (a non-interactive login
shell, which must be POSIX-compatible) and what starts `setup`, command
gates, command reviewers and `before` (no login shell, the runner's
environment), with the in-command fix for a version manager and,
under `confine`, the `writable` entry fnm needs
(`spikes/20261212-0854-service-shell-path`). No code changed.

Known gaps:

- No per-lane `init` command: the line is written in each command that
  needs it.
- A service that exits at once reads `the service exited` with a
  `ready` probe. Without one, a single `serve` table can show nothing
  and a process of a list reads `<name> exited`. The pane's message is
  never on the ticket.
- fish as the login shell cannot run a service.
- The exit 127 text does not cover a missing first word of `argv`.
- A confined command whose `fnm env` cannot write its link still
  passes that step; only the guide and the command's output say why.

## Dispatch refuses an answer for a moved head (2026-12-12)

An answer that is good only at the head its question was asked at is
refused by `dispatch decide` when the context's tree has moved since,
instead of being taken and parking the ticket on the runner's next
pass. One `Runner::decide` serves the CLI, the control port, the
remote port, `switchboard-mcp` and the device, so every caller gets
the refusal.

- **The rule.** `review::asked_head` mirrors the runner's own guards,
  so `decide` refuses only where the runner would park: `fix`,
  `accept`, `more` on `review-code`, `review-cap` and `resolution`
  against the last round's head when that round has findings;
  `accept`, `rewrite` on `message` against the rewritten head when the
  attempt is open with stale messages; `keep` on `rerun` against the
  head the checks passed at when the attempt failed. `park`, and every
  other answer, is taken at any head.
- **Nothing is written.** The decision stays pending with no refusal
  entry and no event; the error is an ordinary failure (exit 1), naming
  both heads and the route: `park`, `resume`, then `rerun` on the new
  question for the review questions and `message`, since nothing asks
  them again in place; `rerun` on the same decision for `keep`.
- **An unread head refuses nothing.** When the pipeline, the tree or
  the head cannot be read, `decide` logs it and takes the answer. The
  runner compares again once it can read, and still parks on a head
  that moved.

Known gaps:

- Only the lane's local `HEAD` is read: a push that is only on the
  remote is caught by neither check.
- A `resolution` question whose lane is brought up again on resume
  gets no `rerun` question: a conflict resolved in that bring-up is
  reviewed unasked, and a clean bring-up gets no resolution review.

## Escape cancels a rename (2026-12-12)

Escape in a session's or a working set's name field ends the rename
and keeps the old name; a rule set's hours field in the working set
view cancels the same way. egui blurs the field on Escape before anything
is drawn, and the main window's key gate spends that key as "left a
field"; the gate now also notes which field it left
(`UiState::cancel_rename`, set every frame), and `rename_field`
returns `Cancelled` when that is its id, without taking focus back.
The same press is not also Back. The next Escape is, unless a
terminal pane is on screen: it takes the free focus, and that Escape
is spent leaving it. Escape in a card's "Send a line" field still only
leaves the field.

The hours field in a rule set's header ("Sessions active in the last")
cancels the same way: Escape drops what was typed and the field shows
the stored hours again. Enter, Tab and a click elsewhere still commit.
With a dialog open the gate leaves the key in the input, and the field
reads it there.

Known gaps:

- The controller's Escape (`UiRequest::Escape`) is not a key press: it
  drops focus, the rename field takes it back, and the rename stays
  open. The hours field does not take focus back, so there it commits
  the typed hours.

## Test tmux sockets (2026-12-12)

tmux never unlinks its socket file when a server exits, so every test
server started by name left a file in `tmux-<uid>`. Each harness now
puts its server's socket inside its own temp folder, as
`<tmp>/switchboard-test-s` with `tmux -S`, and the folder's removal
takes the file with it.

- **The rule.** `TmuxHost::new` takes a socket name (`-L`) or, when the
  string contains `/`, a path (`-S`); so does `SWITCHBOARD_TMUX_SOCKET`.
  A relative path is made absolute when the host is built, since attach
  commands run in the session's working directory.
  `adapters::fakes::test_tmux_socket` builds the path and panics past
  103 bytes (macOS `sun_path`), because a path tmux cannot bind fails
  the smoke test and the harnesses would skip and pass instead.
  `TMUX_TMPDIR` is not used: tmux realpaths it and adds `tmux-<uid>/`,
  which overflows the limit for the longer names.
- **The cost.** None added. The guards keep `kill-server` and wait for
  nothing: `drop` runs before the fields, so the server is told to exit
  before its folder goes, and 100 of 100 `kill-server` then `rm -rf`
  runs left nothing (spike `20261212-1036-socket-in-tempdir`).
- **The files already there.** `scripts/clean-test-sockets.sh`, run by
  hand, removes a `switchboard-test*` socket in
  `${TMUX_TMPDIR:-/tmp}/tmux-<uid>` only when `tmux list-sessions` on it
  answers `no server running on`; every other answer keeps the file. The
  probe runs under `timeout 5` where there is one, since a stopped
  server makes it wait without end.

Known gaps:

- A killed test binary runs no `Drop`, so its socket stays, now under
  `$TMPDIR/.tmp*/`, where the script does not look. A killed
  `tests/live.rs` run also leaves the agent's working directory,
  `~/code_repos/sb-*-live-*`.
- A live server with 128 connects pending answers `no server running`,
  so the script would remove its file. An idle or abandoned test server
  has no such queue.
- A server that binds a name between its probe and its `rm` loses the
  file. Harnesses no longer use that directory; a branch without this
  change still does.

## A plan review rerun keeps the planner's edits (2026-12-12)

A review whose agent never started a turn after the planner had
answered a round was rerun from the plan stage's original, because only
an owner's `revise` made a copy carryable: the planner's fixes were
lost and the next reviewer raised the same points again.
`Ticket::revised_copy` now also carries a failed or cancelled attempt's
copy on the files beside it, for every `n` with a `feedback-n` or a
`response-n`, listed rather than counted:

| At round `n` | Meaning |
|---|---|
| `response-n` exists | answered; go on |
| no response; `feedback-n`'s first line is the "nothing further" line and it reports no owner's note `not done` | planner not asked; go on |
| no response; any other `feedback-n` | cut short at `n` |

The copy is carried when at least one round is answered and none is cut
short. The owner's revise comes first and keeps its rule, half-finished
round included. A carried revise counts as the owner's only when the
attempt it came from yields one itself, so a reviewer's or a rerun
note's `feedback-1` in an automatically carried attempt is never sent
on as the owner's objection. The scan for a copy (`carried_review`)
runs newest first and stops at the newest complete attempt that wrote
the subject; the rerun and its question share it, and the question
names the copy, or says the asked attempt's round was cut short.

**The restart barrier.** A review cancelled with a reason starting
`discarded by restart at` or `superseded by` had completed, and while
it stood it stopped the scan. It is never carried, and neither is any
attempt older than it (`carry_barred`), a failed review with an owner
revise included. Nor is a review whose source document a restart
discarded, the newest earlier completed attempt writing the subject
that is not a review, so a restart at the plan stage hides the failed
review's copy while the new plan is written. An open review cancelled
by `restarting at <stage>` was never completed and is carried as a
parked one is. A review run after the restart carries normally.

**The record.** `Attempt::no_feedback`, the definition's line, set on
each plan review attempt; `None` on an older record reads as "No
further feedback.", mirrored as `NO_FEEDBACK_LINE`. `RECORD_VERSION`
41; nothing is transformed.

Known gaps: a round opened from the app's notes box writes no feedback
file, so one cut short is not seen (every later round is). A response
file does not prove the planner's edits landed: the prompt orders
neither, and the observed order was edits first. A round cut short
leaves that attempt's earlier answered rounds behind too, and the rerun
falls back to an older carryable attempt or the plan stage's output.

## The host's log file (2026-12-12)

An app started with `open`, as Finder, the Dock and login items start
it, has stdin, stdout and stderr on `/dev/null` (spike
`20261212-1214-finder-stdio`), so the log lines the host prints were
lost for every launch but `cargo run`. `adapters::logfile` now tees
them into a file. It is a side file nothing reads back: no record, no
schema change.

- **Where.** `SWITCHBOARD_LOG_FILE` if set; otherwise
  `~/Library/Logs/Switchboard/Switchboard.log`, where Console finds it,
  for the installed app, and `<data dir>/Switchboard.log` for a test or
  dev instance. The installed app is `SWITCHBOARD_DATA_DIR` unset, or
  set to the default directory by a binary inside a `.app` bundle
  (`updates::running_bundle`). Every pane carries the variable, set to
  the spawning app's own directory, and `open` passes the caller's
  environment on, so the variable alone cannot tell a relaunch from a
  pane apart from a `cargo run` there.
- **What.** Exactly what stderr gets, under the same filter: `Tee`
  asks `env_logger`'s `matches` before writing the file. Each line is
  `[<UTC>Z LEVEL target] message`, cut at 64 KiB; the first marks each
  launch with the version and process id. Lines that kept a find's
  query (`ContentKey::log_id`), a script line, a whole `list-panes` line
  or a whole Dispatch reply now keep only ids, counts, positions, a path
  or a failed reply's reason. serde's message, which can quote the file,
  became its kind and position for item files (`adapters/items.rs`) and
  the operations log (`adapters/control.rs`) only.
- **The cap.** 10,000,000 bytes, then a `rename` to `Switchboard.1.log`
  and a new file: 20 MB at most. Before each line the path is
  `stat`ed, and a file that was moved or deleted (by another instance's
  rotation or by the user) is reopened, its directory made again if that
  went too. Mode 0600, append, no fsync.
- **Failure.** A file that cannot be opened leaves the app on stderr
  alone, with a warning there. A failed write drops the line from the
  file only. The sink never logs itself and recovers a poisoned lock
  without `sync::lock_recover`, which logs.
- **Reveal log.** Settings shows it only when the file opened; it reuses
  `RevealDocument`.

Known gaps:

- A `views.json` or `settings.json` (`adapters/store.rs`), or a
  `devices.json` or `identity.json` (`adapters/remote.rs`), that does not
  parse is still logged with serde's message, which can quote a string
  from the file.
- Panics, an `expect` in `main` and the error `run_native` returns still
  reach stderr only. A panic hook that logs would catch the worst case
  a Finder launch hides.
- Bytes per hour at the default filter were not measured; the cap
  bounds the file either way, and only the history's length depends on
  it.
- tmux's stderr on a failed spawn is kept as it was. It did not echo an
  `-e` value in the eight cases of spike `20261212-1215-tmux-errors`,
  but not every error was tried.
- A `RUST_LOG` broader than the default puts dependencies' debug and
  trace lines in the file, unaudited.
- Two instances sharing one file can, in a narrow race, lose a backup
  early.

## A fix note's reading is said (2026-12-12)

A note on `fix` or `more` scopes the fix pass, and the owner could not
see how it was read until the fixer ran. Now `dispatch decide`, `dispatch
show`, the `answered` event, the port's decision and round views, the
MCP wait and the ticket page's Timeline say it: the points the note
selects of the round's open points, or that all pass, then any numbers
beyond the count, and on a pull request the file-shaped words it names,
checked after the fix.

- **Derived, never stored.** `review::fix_line` reads the note with
  `scope::selected`, `scope::beyond` and `scope::named_files` over
  `ReviewRound.open_points`, which equals the points `feedback.md`
  numbers, so nothing is read from disk and no record changes.
- **Which round.** A decision names its attempt, not its round: an
  answer the runner has not acted on reads the attempt's last round
  while it waits, and an acted one the round that was last when it was
  answered, only if that round took the note.

Known gaps:

- A note that selects every point reads as "no clear selection", since
  `scope::selected` returns the whole file for it.
- An extensionless file name (`Makefile`) is not listed, though the
  file check may still allow it.
- The device client does not draw the line; adding it needs a signed
  build.

## The plan reviewer holds the plan to the owner's notes (2026-12-12)

Built (#460, spike `20261212-1333-long-prompt-tmux`): a plan review's
reviewer gets the owner's forward notes the way a code reviewer does,
reports each point, and a point it finds `not done` keeps the review
from converging.

The record. `workflow.start` gains `owner_notes: { first, round }`
(`switchboard_control::OwnerNotes`, optional and skipped when absent),
two texts because a template that already quotes
`{decisions.<name>.note}` must not get the note twice, and the shipped
`review_first` quotes it while `review_round` does not. The app keeps
them on `WorkflowRun.owner_notes` (`SCHEMA_VERSION` 22), since it
renders every later prompt itself; the ticket keeps them in its ledger's
`run` operation body (`RECORD_VERSION` 42), and a build that would drop
the field refuses the record, or a held round would read as answered to
its `cut_round`. The definition never sees the notes: it is rendered
from the templates alone, so its name and hash are what they were.

The text. `review::forward_notes` is the one filter both kinds of review
use (newest answers, non-blank, `Forward`, from a gate before the stage,
not the code review's own decisions). `plan_owner_notes` builds the
texts from the pipeline's unrendered `review_first` and `review_round`:
an intro that says to hold the plan to the notes as requirements, each
note with its question and the files that question names, then the
report instructions, which say they override "write exactly this line
alone" and "raise nothing new". A note the template quotes is replaced
by a pointer to the quoted text; its question and report stay. The app
appends `first` after a rendered `review_first` and `round` after any
other reviewer prompt (start, the next round, the first prompt after an
owner round, continue), after rendering, so braces in a note reach the
reviewer as typed. The spike measured no size cap on either tmux path.

The hold. The parser moved from `dispatch` to `switchboard_control::
owner_notes`, which both crates read: items marked `- `, `* ` or `1. `
under an owner's-notes heading of any level and case, up to the next
heading. `Probed.notes_not_done` carries `any_not_done` of the round
file; on a run with notes a round whose first line is the no-feedback
line but which reports a `not done` is `Changes`, goes to the planner
with one more sentence (`not done` points are to be answered whatever
the first line says), and ends `AtCap` at the cap like any other. A run
without notes is judged on its first line alone. `cut_round` reads a
held, unanswered round as cut short, so a rerun does not carry it as
converged.

The report. When the attempt's ledger `run` request carried notes,
`review_done` reads the last round the reviewer wrote (an owner's
objection is not one) and appends its `not done` and `not checked`
points to the `finalize` question, saying first that the planner
answered afterwards when that round has a response; a round with no
parsable report is named instead. With `finalize = auto` nothing is
asked and the runner logs a warning naming the copy.

Routing. `note_readers` and `note_accepted` count a plan review as they
count a code review. A `proceed` or `done` note with a plan review but
no code review after the gate reads `(no code review holds the branch
to it)`. A `finalize` or `continue` note with a plan review after it is
now accepted, and also tops the first later agent stage's prompt, though
nothing holds that agent's work to it: a plan review holds only the
plan.

Departures from the issue: the code reviewers' path is unchanged (the
runner builds their prompts itself); the `finalize = auto` dial stands
and the report goes to the log, not a question; the notes are stored on
the run and the ticket record, which the facts said was not needed.

Status: built and tested with fakes. Not run against a real reviewer:
whether a plan reviewer writes the section over "write exactly this
line alone" is unresolved, which is why a missing report is named in
`finalize` and a `not done` holds the round whatever the first line
says.

Known gaps:

- With `finalize = auto` a plan can be finalized with points `not done`
  or no report, seen only in the runner's log. Whether the report should
  override the dial is the owner's choice.
- An app older than the runner drops `owner_notes` silently: the review
  runs without notes or a hold, and the only sign is the missing-report
  line in `finalize`.
- A review already started when the runner updates gets no notes; a
  `rerun` is a new start and does.

## After a park and a close (2026-12-12)

A pipeline's `[after]` table names a `park` command, run once a park has
stopped everything and before the ticket reads `parked`, and a `close`
command, run once a close has stopped everything and before its trees
are removed: a teardown of what the ticket's stages brought up. Both
are read from the ticket's copy, run as the ticket's own command in its
primary tree (the project's `root` in place, else the log directory),
with `DISPATCH_TREE` and `DISPATCH_WORKTREES` set even when empty, and
confined as a root-context check is when `confine` is on. A failure is
recorded and undoes neither.

**Who runs it.** Only the process that spawned a check can read its
exit, and `dispatch close` and `dispatch restart` run the finishers in
the CLI. So `Runner::stepping`, set by `step_all`, marks the one
process that may start and poll the command (`after::after_done`); any
other leaves the ticket `closing` or `parking` for the runner's next
pass. A restart passing through its park runs nothing; a held one
writes `parking` with `park_held`, and the next pass runs the command
and writes `parked` with its holds kept.

**The record.** `ticket::CommandRun` (argv, log, start, process group,
end, why it failed) as `Ticket::park_command` and
`CloseProgress::command`, saved before the spawn so a crash between
never starts it twice; `Ticket::park_held`. Each park's intent clears
both park fields. `RECORD_VERSION` 43; nothing is transformed.

**The limit.** At 10 minutes `Repo::destroy_check` sends SIGKILL to the
group, reaps the leader and waits for the group to empty before the end
is written. A command lost with a runner restart is recorded as such,
waited for while its recorded group runs (as a lost deploy is) and
adopted and destroyed at the limit.

Known gaps: the limit reaches the process group only, so work the
command detaches, and a container daemon's containers, outlive it. A
lost group whose leader has exited cannot be proved ours, so it is not
signalled and is left running past the limit. There is no `dispatch`
verb that runs an `[after]` command again, and a failure raises no event of its
own: it shows in `dispatch show` and the ticket view.

## Points the fixer skips under a fix note (2026-12-12)

A note on `fix` or `more` that names no number ("only the error
handling points") passed every point, so the fixer had to fix or
dispute the points the owner meant to leave out, and those it left
alone stayed open. Now the fixer may answer such a point `- <id>:
skipped <reason>`, quoting the note. With a reason, in a fix pass that
finished and did not fail at the file check, the point is closed as a
numbered selection's left-outs are.

- **Derived, never stored.** A skip and its reason are read again from
  the round's note, `head_after`, `out_of_scope`, `state`,
  `feedback.md` and `response.md`; `RECORD_VERSION` is unchanged.
- **Strict reading.** `scope::names_no_number` refuses skips under any
  digit outside a point id, so "skip 2, it is wrong" and "only point
  no.2", which `scope::selected` reads as the whole file, leave every
  point open; so does "skip the 2 flaky tests".
- **Sending back takes an ask.** `scope::sends_back` wants a fix verb
  before the id, so a note confirming a skip does not undo it. A
  reopened point the fixer does not fix is open again.
- **Where it is said.** The next review question (with how to send one
  back), the `rerun` question, `summary.md`, `dispatch show`, and the
  next rounds' reviewers, who are told not to raise it.
- **At the human gate after a converged review (#611).** The gate's
  question lists the newest finished review's skips, each lane's gate
  its own and a root gate over a per-lane review none. What it says of
  sending one back is worked out from where its `rerun` goes: a note in
  words where a code review follows that agent, not offered where none
  does, and no word of `rerun` where the gate does not offer it. A point
  carried from an earlier review (`a<n>/<id>`) stays listed after a
  rerun fixed it, with one line saying it may have been.

Known gaps:

- A send-back in other words ("r1/lint-2 does matter") is not read; the
  point stays in the next question's skipped list.
- "do not", "no", "without" and "except" reach the end of their clause,
  so "not the naming ones, fix r1/lint-2" asks nothing; "but fix" or
  ", also fix" does.
- At a human gate a point is sent back only in words, in a `rerun`
  note; the agent is not handed the point, and nothing records that it
  was fixed, so the next gate lists it again as `a<n>/<id>`.
- "start over" in a gate's `rerun` note reaches the agent, not the code
  review after it, so that review still carries the earlier skips.
- The `rerun` question cannot send one back: `check` takes no note, and
  a `rerun` note is the new attempt's, not a fix note.
- A number written as a word ("points one and three") accepts skips.
- A reviewer can raise a skipped matter again under a new id.
- No real fixer run has shown the line is written.

## A screenshot drawn by the app (2026-12-12)

Built (#527, spike `20261212-1453-screenshot-locked`): a
`SWITCHBOARD_SCRIPT` line `screenshot <file>` writes the main window's
own rendered frame to a PNG. With the screen locked and the display
asleep, a test instance captured its window through
`Context::request_screenshot`, reading its own texture: no screen,
grant or second process.

No record, action, effect or port: like `window-size`, the request is
transient UI state (`UiState::screenshot`, a `screenshot::Pending`), a
relaunch does not repeat it, and the PNG is the only trace. The line
refuses at once a relative path (`~` included; a launchd job's working
directory is not relied on), a missing parent folder, a `.claude` or
`.switchboard` component (any case, in the path as written or its
parent's real path, so a test instance cannot write into a project it
does not know), and a second `screenshot` line, since every line runs
before the first frame.

eframe paints nothing for a minimized or covered window unless asked,
and egui-wgpu hands a capture over only when a later paint submits to
the GPU queue: the one paint a pending screenshot forces takes the
picture and never delivers it. So `screenshot::pass` sends
`ViewportCommand::RequestPaintWhileHidden` on every call while a picture
is pending, and runs from `App::logic`, never `ui`, which such a window
may not run. It sends the request `SETTLE` (3 s) after the first pass that follows a
drawn frame, because a request inside the 1.5 s launch hold captures
the window before it reaches its size and still reports success; it
asks for a repaint, as egui does not repaint for the reply. The reply
is written on the frame thread with `Color32::to_srgba_unmultiplied`
and the `image` crate to a new temporary sibling that is renamed over
the target, so a waiter never reads half a file. At `DEADLINE` (10 s
after the first pass, asked or not) the line gives up and drops the
receiver, so a late frame writes nothing. stderr names the path; the
log file keeps the outcome without it.

Known gaps:

- Main window only: pop-outs are not captured (in egui 0.37.0 a
  screenshot of an immediate viewport never completes).
- One picture per run, taken once; slower work the script started may
  not have finished.
- A minimized window gives its picture (measured locked). A window
  covered on an unlocked screen, one minimized there and an app hidden
  with Cmd+H were not run; with no picture, each ends in the timeout.
- The picture has no title bar or shadow; `screencapture -l` stays the
  way to get them, with its own screen and grant needs.
- Only a debug build on a 1x display was run; on a 2x display the
  picture is expected in physical pixels.

## Pinned files on the web page (2026-12-12)

The web page lists the files pinned in the host's working sets. No
route was needed: `GET spaces/{space}/sets` already carries each set's
pins inline, so the page walks `spaces` and then each space's `sets`,
the global view among them. Nothing on the host changed.

- **Where.** A Pins button at the right of the header opens a
  read-only section from any view, closing an open session first (an
  unsent reply goes, as with Back). Per set, a heading with the set's
  name and its space, then a row per file pin with its path and its
  project. Session pins are left out, as are projects the page does
  not list (the sets are not filtered as the projects are for worker
  projects), rule sets and sets left with no file. Rows go top to
  bottom, then left to right, as the Mac places the cards.
- **When it is read.** Opening the section walks once, 1 + S requests
  for S spaces. After that the poll walks again, after any list
  reload and at most once per poll, when the list's epoch or revision
  differs from the one the last walk filtered by, and only while the
  section is open. A list reload that failed leaves the walk to the
  poll whose reload succeeds. A socket frame adds no request for the
  pins.
  A walk that got no answer, or a 429, is repeated at the next answered
  poll; any other refusal is not retried until something moves.
- **Errors.** A space whose `sets` is refused (`too_large` past 1 MiB,
  or a space removed mid-walk) adds a line naming the space and the
  message, and the other spaces still draw; a refused `spaces` says its
  message in the section's status line. A 401 is handled as everywhere.
- **Untrusted text.** Names, paths and messages are set as text, and a
  long path breaks anywhere instead of widening the page.

Known gaps:

- A pinned file's contents are not shown. That needs
  `GET projects/{id}/files/{path}`, which the host serves to paired
  devices but the page does not call; the owner decides whether it may.
  The page would encode the path as `docs/remote-client.md` says ("A
  path in a URL").
- With the events socket up the poll runs every 20 s, so a new pin can
  take that long to show.
- A space whose sets pass 1 MiB in one reply is refused whole and named
  in a line; its pins are not listed.

## Tickets on the web page (2026-12-12)

Built (#250, in part): the web page has a Tickets section beside
Sessions and Pins in its header, the three one row of buttons with the
shown one marked; the Pins section's Back goes to Sessions. The index lists the tickets not closed by
project, in the host's order, each with its title, number, stage and
standing (the waiting border when it `waits`, the standing coloured
when `urgent`), and the closed ones folded under "Closed (N)", newest
change first, with the listing's `dropped` count said. A ticket shows
its title, project, kind and number, stage, standing and address (as
text, not a link), and each pending decision: name and stage, the
question, the options with the recommended one marked, "Any number of
these" when `multiple`, "cancelling" when it is, and the files the
decision is about by name, stage and attempt number. Nothing is
answered or opened from the page: no input, no answer button, no file
read. Host text is set with `textContent` only. All of it is in
`web/app.js`; no route, wire type, record or `src/` change.

Departures from the issue:

- **Answer controls** are left to the owner's word, as the named
  follow-up "Answer controls under `control`" below. The host already
  serves `decide` to `control`-scope devices; the page calls no POST
  ticket route, and every scope sees the same page.
- **A decision's files are listed, never opened** (the owner's
  narrowing): each row says "Open it on the Mac or the headset." The
  page calls no `files/{key}` route.
- **Worker records under `?scope=all`**: `scope` changes nothing on the
  ticket routes, which answer before workers are hidden, so the page
  sends none and links no worker session.
- **Reading a frame's kind** saves requests only while the socket is
  open: `/waiting` reports one revision for every change and there is
  no revision per kind. In the Sessions section a `tickets` frame no
  longer reloads the list, but the next poll sees the revision moved
  and does (20 s with the socket, 3 s without).

Which files a decision is about: neither the listing nor a decision
carries files, a decision names a stage but no attempt, and a human
gate's own attempt writes nothing (its question is about work done
before it). So `decisionFiles` walks back from the decision's stage
through the ticket's `stages` to the first stage with files, and takes,
per context (lane), the files of that stage's newest attempt that has
any. A stage not among `stages` looks only at itself.

Signals. One poll chain, as before; what it reads depends on the
section shown. In the Tickets section the list is not read: each poll
reads `/waiting`, and only when its mark (epoch, revision, with the
ticket open then) differs from the one held does it read the listing
and then the open ticket. The mark is the `/waiting` reply's, read
before them, because a ticket reply's own revision can be newer than
its content. A failed read says the host's message above the tickets,
drops the held mark so the next poll reads again though nothing moved,
and brings that poll forward as a frame would. A reply over the port's
body cap (`too_large`) would be refused again, so its mark is held and
it is read again only when the host moves or on a click. A 404 on the
open ticket says it is no longer on the host. A
socket frame (`resync_required`, or one about `tickets`) or the socket
closing only brings the next poll forward, to no sooner than 3 s after
the last poll began; a frame during a poll in flight sets a flag that
poll's own scheduling honours, so frames never queue polls. The socket
stays a hint: the section works by polling alone (whether Safari counts
a `wss:` socket against its per-host connections is unknown).

Cost, against the host's 600 requests a minute per paired device:

| State of the Tickets section | Requests |
|---|---|
| Idle | one `/waiting` per 3 s (20 s with the socket), no ticket read |
| Host changing all the time | at most one refresh per 3 s: `/waiting`, the listing, one ticket: 60 a minute |
| A click | opening a ticket: 3; the section: 2 |

Known gaps:

- A plan review round that moves no revision appears when the ticket
  is opened again or at the next move.
- A decision's files are chosen by stage order, so a question about an
  older stage's file than the nearest one with files does not show it.
- A slow ticket read holds the one-at-a-time queue for up to 60 s.
- The listing may be up to 768 KiB, so a host with many closed tickets
  that changes constantly, with no socket, can send about 15 MiB a
  minute.
- Only headless Chromium is driven; Safari on a phone is a hand check.
- No body, events, report or images; no file is opened.

Follow-ups for the owner:

- **Answer controls under `control`.** The host serves `decide` today.
  It takes no `op`, and a repeat while the decision is still pending is
  dispatched again, so after a lost reply the page must read the ticket
  again and resend only if the decision is still pending. `resume`,
  `close` and `park` are further routes.
- **Open a decision's file from the page**: the `files/{key}` route
  serves text, cut at 256 KiB, and images.
- **Safari on the phone**: does the Tickets section read and switch
  correctly? A "no" is a follow-up fix.

## A dialog is not typed into (2026-12-12)

Claude Code can end a turn with an offer, "Teach auto mode about your
environment?", a menu with `1. Yes` highlighted (#589). A line typed
into it is lost, and its Enter accepts the offer and opens the setup
screen of the same title, where on 2.1.296 another Enter means
Continue. No hook fires for either screen. Two layers keep a typed line
out of it.

**Turned off at launch.** `claude-hooks.json` carries
`"skillOverrides": {"auto-mode-setup": "off"}` beside the hooks, for
every Claude Code session the app launches or resumes, the owner's own
included. `spikes/20261212-2148-auto-mode-setup-off` showed on 2.1.346
that the key is honoured from `--settings`: the session no longer
offers `/auto-mode-setup` and still runs its hooks. The end-of-turn
offer itself was not reproduced; the vendor documents one entry as
covering both. Whether a pane already running picks up the changed
file is not known, so only new launches and resumes are counted on;
the README tells the owner how to turn it off for the account.

**Read before typing.** `core::shows_auto_mode_dialog` recognises
either screen in a pane's text: its footer ("esc to cancel") at the
bottom or directly above a live input box, and one of the screens' own
strings in the block that a column-0 rule opens above it. A quoted
dialog is indented by Claude Code, so its rule never counts. Two
readers use it:

- *The caption poll* reads 30 lines of each running Claude Code pane
  that is between turns by the rule without the mark, is awaited by a
  waiting review run, or is already marked (`AppCore::dialog_watch`),
  and dispatches `PaneDialogSeen` when the answer changes. The mark
  (`dialogs`, transient, with when it was first seen) counts only while
  the pane runs, and is dropped by a new spawn and by removing the
  record.
- *The write lane* reads the pane before any text write to a Claude
  Code pane (`PaneWrite::guard`; raw keys never) and, on the dialog,
  writes nothing and answers `Done::Blocked`. The app settles an
  owner's box as failed and dispatches `SendBlocked`. A read that fails
  writes as before. The check is best effort: the dialog can still
  come between the read and the Enter, which is why the first layer
  matters.

While a pane is marked, `between_turns` is false, so a queued answer,
held items and a ticket line wait; `ready_for_prompt`, `send_to_pane`
and `session.send` refuse by name, before any relay or typing mark is
set (a refusal reaches the caller as `failed`). `SendBlocked` stamps
the mark anew, posts a notice and drops the typing marks. When the
refused write was a queued delivery (`queued`), it also puts that
delivery back (`in_hand`, one per record: an answer onto its ask, held
items ahead of newer ones, a ticket line marked unsent), for the host
list to send once the mark is gone. A
waiting review run whose agent was marked after the ask, with no
prompt taken since, fails at once naming the dialog; Continue re-sends
as for any lost prompt. With no mark the bound stays
`LOST_PROMPT_AFTER`, since how late `UserPromptSubmit` can be is not
known.

Nothing presses a key for the owner: Escape cancels the dialog, but
whether it records a dismissal is not known and it is reported to
discard queued input. Pane text is never saved, logged or put in a
reason.

Known gaps: another unprompted dialog (a survey, a rate-limit menu) is
not recognised and is left to `LOST_PROMPT_AFTER`. The web page reuses
a send's `op` while its text is unchanged, so resending after the
dialog is cancelled replays the refusal until the text is edited or
the page reloaded. A marked pane is not yet shown as waiting on you.

## A Back at the bottom of the web page (2026-12-14)

An open session and an open ticket on the web page have a second
`Back` as the last thing in the view (`#back-bottom` after the reply
box, outside it so a read device or a refused prompt keeps it;
`#ticket-back-bottom` after "Answer on the Mac or the headset."). It
closes the view as the top one does and then scrolls the window to
(0, 0) in the same click handler. The reset is needed: closing only
toggles `hidden`, and from the end of a long conversation the old
offset is clamped, so a list taller than the screen shows at its end
(`spikes/20261215-0002-list-scroll/`, headless Chromium and Playwright
WebKit). The top `Back` sets no scroll; it is tapped near the top of
the page, where the list lands at its top anyway. The Pins view has
no bottom control.

A conversation read belongs to the opening of the session it was asked
for (`state.opening`, moved on by each open and each close): one that
comes back after a Back, or after a Back and the same session opened
again, changes nothing on the page: it does not merge its turns, take
the one scroll to the newest turn, or touch the reopened session's
"Earlier turns" button
(`spikes/20261218-2025-late-earlier-scroll/`, headless Chromium).

Known gaps: Safari on a phone (the floating toolbar over the button,
the scroll with the on-screen keyboard up) is a hand check, not a
test. Neither control restores the place the list had before the
view was opened; nothing saves it.

## Items as cards (2026-12-14)

Each open item on a standing agent's items card (Needs you, Answered,
Waiting) is drawn inside a bordered card of its own (#616), so where
one item ends and the next starts shows on a quick scroll. Drawing
only: no record, action or effect changed, and the groups look alike.

**The frame** is `theme::item_card`: a 1 px stroke with `GAP` padding
and no fill. The stroke is the hairline in dark and light's opaque
`edge`; a `surface` fill would not show on the dark card's own
`surface`. Against the ground the card sits on that is a contrast of
1.62 in dark, 1.81 on the light grid card and 2.01 in a light side
pane. Text contrast is unchanged. The frame goes round `item_row`, not
inside it, because that returns early for answered and fired rows, and
sets its width to the list's: a `Frame` is only as wide as its content.
No `push_id` is needed: `Frame::show` salts its child with a constant,
so the own-words input keeps its id and its focus when a card above it
goes (`spikes/20261214-2352-item-card-frame`, and a UI test).

**The gap.** Between two cards it is `GAP` plus `item_spacing.y`, 12
pt, against 4 pt between lines inside one; before this it was 8 pt
between items, so nothing bounded one. The 4 pt the row added above
its title is gone: the first card sits 4 pt under its group's kicker.

**The amended mark** stays unwrapped when it fits the row, so it moves
whole to a line of its own; wider than the row (a narrow card or a
200 pt pane) it wraps, measured each frame, since unwrapped it widened
the card past the list.

Closed rows under Done today are left plain, as are the footer and the
headset pane. A sub-item has no cue beyond its key (`D2.1`): no indent
and no reorder.

Known gaps: the headset pane (`ItemsPane.swift`) already fills each
row as a rounded card; that was read, not viewed on the headset.
Whether the border is enough on a quick scroll is the owner's call; a
fill or a wider gap is the follow-up if not.

## Markdown answers on the web page (2026-12-14)

Built (#617): the web page draws a turn's answer (`final_text`) as
Markdown. The prompt, the step lines under "N steps", a session's screen
and a run's output stay plain text. No host, route, record or wire
change: the reader is `parseMarkdown`, `safeHref` and `renderAnswer` in
`web/app.js` itself, a fourth page file being past the three
connections an address may hold.

- **What is read.** ATX headings, paragraphs, fenced code (backtick
  and tilde; unclosed, it runs to the end of its container) and
  indented code, block quotes, bullet and ordered lists nested by the
  marker's width plus its spaces with an ordered list's start kept,
  thematic breaks and GFM tables; inline, backslash escapes, six named
  entities and numeric ones, code spans, `*` and `_` emphasis by
  CommonMark's flanking rules, `[text](destination "title")` and
  `<http…>`. A single newline in a paragraph stays a line break, as
  before and as on the headset.
- **Trust.** The reader's tags are its own constants; the renderer
  makes each with `createElement` and its text with text nodes, and
  makes no element outside its list. Raw HTML is text, and a masked
  secret, `<NAME>`, is taken whole so its underscores are not
  emphasis. A link's destination is read (escapes and entities) and
  then parsed by `new URL` with no base: only `http:` and `https:`
  become a link, opened with `target="_blank"` and
  `rel="noopener noreferrer"`; anything else, or an address holding
  `<`, shows its whole source as text, and so does an image. No `id`,
  no `style` attribute (table alignment is a class), and the content
  policy is unchanged. A throw anywhere leaves the answer as plain
  text.
- **Bounds.** Every pass is linear: quotes and lists nest to 16 levels
  and read each level's lines once; at most 16 inline frames are open
  at once; a code span's closer is looked up from the backtick runs
  collected first; a destination is scanned over at most 2048
  characters and 32 nested parentheses. A table's short row is not
  padded (GFM pads it), so every cell drawn is paid for by text: 200
  KB of pipe-less lines under a 1,000-column header make one cell a
  line. `web/app.test.js` holds each hostile shape to 2 s, a bounded
  depth and at most two nodes per character.
- **Redraw.** `drawTurns` no longer replaces the list. Each article has
  fixed slots (meta, the cut notice, prompt, steps, answer, silent
  line), and a refresh updates, inserts or removes articles by turn
  number without moving a kept one, redrawing only a slot whose data
  changed. An unchanged answer is not parsed again, so its boxes keep
  their sideways scroll (a box that is detached and put back loses it
  in Chromium and WebKit, `spikes/20261215-0002-scroll-redraw/`); a
  redrawn answer gives each code block or table its scroll back when
  its new text continues the old. "N steps" stays open because its
  element stays. A new `resume_id` clears the list. Kept turns give the
  browser's scroll anchoring something to hold the reader by, so
  "Earlier turns" moves the reader only by how far the first turn held
  has moved, which is nothing where the browser already held it.
- **A cut turn** says "This turn was cut to fit." under its header.
  `truncated` does not say which part was cut, so the line does not say
  it was the answer; a cut answer that starts inside a fence is drawn as
  it parses.
- **Cost** (`spikes/20261215-0022-markdown-render-cost/`, headless at
  phone width, ms, today's `textContent` then Markdown, Chromium 159 /
  WebKit 27.2): 20 turns 2.2 → 3.8 / 1 → 7; 100 turns 10.6 → 15.0 /
  3 → 29; a 128 KiB answer 8.3 → 11.3 / 2 → 22; a 100 KB single line
  5.6 → 18.3 / 1 → 24; 200 KB of pipe-less rows under a 64-column
  header 19.3 → 98.8 / 7 → 174.

Known gaps:

- Not read, and so shown as written: setext headings, reference links,
  footnotes, bare URLs, task boxes, strikethrough, lazy continuation
  lines.
- File paths stay text: the page has no file view.
- Touch scrolling on a phone or tablet, and a redraw during a momentum
  scroll, were not driven; the owner's check on a device is the test.

## Items board on the web page (2026-12-14)

Built (#618): an open standing agent's session on the web page has its
items board under the reply box, in a `<details>` folded until opened,
its line `Items: N need you`. The fold is kept per agent in
`localStorage`; staged choices and own-words text are page memory,
dropped when another session is opened, as the reply box is. No record
changes: items stay in `<data dir>/standing-items/<name>.json`.

- **Which session.** The wire has no flag. As the headset reads it, a
  `claude` or `codex` session whose `cwd`'s parent folder is `standing`
  is a standing agent named by the last component, lower-cased; the
  items route's `not_found` means no board.
- **Freshness.** Items are not in `/waiting`'s fingerprint, so the page
  reads `GET /standing/{name}/items` in `loadSession` before the
  unchanged-conversation early return, and on each poll whose mark did
  not move. That read is also what keeps the content key watched, so a
  `changed` frame can follow a save.
- **The board** mirrors `item_board`: Needs you in the host's order,
  Answered (an answer, or a fired ticket wait), Waiting with the due ones
  first, then by due time, then `Done today N`. A card has its key and
  title, body, a folded Detail drawn by the page's Markdown reader with
  the "characters cut" line, then by state: the options as buttons with
  the consequence printed under each word (a phone has no hover),
  `(recommended)` on the marked one, `done` on a to-do, and `other` with
  a one-line input of at most 1000 characters; the recorded answer; a
  fired ticket's line and its delivery; or a waiting item's due mark,
  `until`/`on` line and `then:` line, worded as `src/ui/items.rs` words
  them. No history, no closed list.
- **Choosing and sending.** A tap chooses, a second tap takes it back,
  another word replaces it. `Send N answers` counts as
  `staged_answers` does. The page disables what it can tell from the
  session (Codex, not running, the trust question) and says why; every
  other gate is the host's, whose refusal is shown with the choices left
  standing. A device answers only with `control` scope and when not
  paired as an agent; any other sees the options as text.
- **The route** is `POST /standing/{name}/items/answer`, the wire's
  `standing.answer` (`NonReplayable`), run as `ControlAction::AnswerItems`
  through `item_send`, so answers are recorded as tapped and move to
  Answered at once. The control socket refuses the body before its op is
  read or logged, so only a paired device records an owner's tap. A
  failed save is written into the command's outcome
  (`ItemsThen::Send::op`), and nothing to send and an unknown agent are
  refused rather than answered as success. The page reuses an op only
  for an identical send that got no answer; any HTTP reply drops it,
  since a logged refusal would be replayed.
- **Redraw keeps focus.** Cards are kept by key with fixed slots; the
  unwanted are removed first and only those not in place inserted, so a
  Needs you card is never moved (a move drops focus and `moveBefore` is
  not in Safari). A slot is rewritten only when its data changed. The
  own-words input is left alone while its draft is live, and is dropped
  once its words are sent or the item draws as answered. The browser
  test types into it while the host amends and adds items, and checks
  focus, caret, text, the choice and the reply box.
- **A long list still reads** (#632). On the content worker, after
  masking, `fit_items_reply` fits a body past `ITEMS_BODY_BUDGET` (1 MiB
  less 4 KiB): closed items go, the oldest close first, counted in
  `closed_left_out`; open items are never left out, and only when they
  alone pass the budget are their history, then details, then bodies
  shortened and marked. The foot then reads `Done today 3 · 40 closed
  left out` (`3+` when a left-out one may be today's) and a shortened
  text says so; the headset adds the count to its "N closed". Closed
  items left out cannot be fetched remotely: the Mac's card and the
  control socket have them all. Items that do not read back from the
  masked body are passed on whole and logged by agent name only.
- **A refused read** (open items that no cut brings within 1 MiB are
  `too_large`) is said in the board's place, with any cards already drawn
  left under "not current", and the reply box works.

Known gaps:

- Safari on a phone with the on-screen keyboard (the fold, the buttons,
  the own-words input) is the owner's hand check; the test is headless
  Chromium.
- Some hundreds of open items can still pass 1 MiB after every cut
  (titles, options, links, waits and answers are never shortened), and
  then the board does not load, here or on the headset. The one real
  store measured reads as 82 KB, 45 items
  (`spikes/20261216-2134-items-read-cost`).
- No per-option reason, held send or runner state is on the wire, so
  the page cannot disable an option for a prompt it cannot see or show
  that a send is held.
- The remote items reply masks option words (`mask_item`), so an option
  word that holds a masked secret value reaches the page masked, and the
  host refuses its tap as "not an option of" that item (`tap`).
- The headset's items pane records no answer itself. It sends the line it
  shows as text through `POST /sessions/{id}/send`
  (`ControlAction::OwnerSend`), so the item waits on the owner until the
  agent acts on it: a question's answer is recorded as typed, a to-do is
  closed. The Mac card and the web page record a tap at once.

## Desktop decisions and settings (2026-12-16)

The look changed in both themes. Controls use egui's bundled sans, with
Source Serif 4 kept for headings, reading and as the sans's fallback for
marks it lacks. Teal is interaction and coral is *waiting on you*, where
the first restyle had cyan and magenta. A count in coral on a lit control
sits on `accent_fill`, which the theme test holds to a 4.5 contrast.

A standing session's Items button uses the current session or carousel
as the pane holder. It reopens the matching board, then prefers an empty
right pane over an empty left one. A hidden pane still counts as occupied.
If neither is free, the user chooses a side explicitly. Filtering a board
changes the rows drawn and leaves staged answers and the message intact.
The carousel scrolls the current card into view on a selection change so
a manual scroll through other cards still works.

On the Dispatch page the project applies to both tickets and questions.
Text and state apply only to tickets, so an answer stays accessible even
when its ticket is filtered out. Each project's slots, what holds new starts
and its supervisor's controls come above the tickets, which can run to
hundreds. At 850 points of available width the
inbox gets its own column. In a smaller window it scrolls above the queue.
Draft decision notes belong to a ticket and decision together, including
when the same decision is opened on the ticket's plan tab.

The main window's Settings dialog groups controls by task. Search matches
all the words typed against section keywords. Dispatch opens the same
dialog at its worktree editor. The detached Dispatch window uses the same
editor locally. These are desktop view changes with no new stored settings,
host calls or wire formats.

## The conversation's meta row (2026-12-16)

An agent at work changes its transcript at every tool call, and each read
put "Updating…" at the end of a header line that had no room for it. The
line grew past the column, and everything under it was wrapped again,
twice per tool call. Three rules now hold.

**The row fits its column.** Its parts are measured and the width is
shared out (`meta_row` in `src/ui/session.rs`). The counts line truncates,
but keeps 135 points while Claude's title truncates beside it. A title
that would get under 80 points and does not fit whole is left out, and
then "Updating…" is, because a truncating label is never narrower than its
ellipsis and so can widen the column too. The room for "Updating…" is kept
whether or not it shows, so it moves nothing.

**"Updating…" waits for one second of reading.** The app's `logic` keeps
the egui input time at which each session's unbroken spell of reading
began (`UiState::reading_since`); a read that lands and starts again in
the same pass is one spell. A hidden window's passes do not start a spell,
because the input time stands still there. The longest read measured took
0.12 s (`spikes/20261216-2138-read-timing`), so the word is for a read
that is stuck or far slower than those.

**A landing asks for one more frame.** egui moves the offset of an area
stuck to its end after it has drawn the content, and requests no repaint
for that, so the new end could come into view as much as a second late
(`spikes/20261216-2138-landing-frames`). Every landing, a failed one
included, now requests that frame.

Known gaps:

- The read time with a cold page cache was not measured. A slower read
  only shows the word.
- A landing that shortens the conversation (a discard, a `/clear`), and one
  beside a side pane in a real window, were not exercised.

## Web page request rate (2026-12-16)

The page reloaded its whole list, 1 + P requests for P projects, for every
events frame not about tickets, and a working session sends a frame a
second. One tab could pass the host's 600 requests a minute, and a
refusal replaced the open conversation with the host's message.

**What a frame asks for** (`frameWants`):

| Frame | List | Open session |
|---|---|---|
| `draft`, `tickets` | no | no |
| `screen`, `conversation`, `run_output` of the open session; `standing_items` when it is a standing agent | no | yes |
| any other content | no | no |
| `session`, `runs` of the open session; `resync_required` | yes | yes |
| any other kind | yes | no |

Each side runs through one `spaced`: one run at a time, starts a gap
apart, and an ask during a run gives one after it. The open session's
entry is read alone (`GET sessions/{id}`), then what it shows, at most
once a second. The list's gap (`listGap`) is the larger of 3 s and 0.2 s
for each request the reload makes, so that reloads stay near 300 requests
a minute: about 6 s with 30 projects and 12 s with 60. **The list may
therefore lag by that much, longer on a host with many projects**; the
open session does not. A reader's own action loads at once. A hidden tab
reads nothing on a frame; the poll that shows it catches up.

**A 429.** `call` then sends nothing until the hold is over (`backOff`):
the host's `Retry-After`, or 15 s without one, twice the last hold on each
further refusal, 60 s at most. What is drawn stays, a send says it was not
sent and keeps its text, and one line says the host asked the page to slow
down. The line and the doubling end only when a whole list reload has
succeeded; in the Tickets section, which reads no list, when that
section's own reads all have. A first load, or the sign-in after pairing,
refused this way is tried again by itself.

**The host** counts a request by the paired device whose live token it
carries, else by address, and its API `Retry-After` waits until a tenth of
the window is free: a wait for one slot would have a reload refused again
at its second request (`docs/remote-client.md`, §4.6).

Measured with `spikes/20261216-2137-page-request-rate`: headless Chromium,
one tab, the app with fakes, the limit lifted so that demand is counted.
These are not a recording of a real day. Requests a minute with the socket
open:

| View | Before, 9 projects | After, 9 projects | After, 60 projects |
|---|---|---|---|
| List, one session working | 603 | 203 | 308 |
| Conversation open, one working | 723 | 321 | 426 |
| Conversation open, typing in its prompt box | 2975 | 36 | 189 |
| Shell printing once a second | 1334 | 341 | not measured |
| Tickets, three working | 6 | 6 | not measured |

Frames reaching the page: about one a second for each working session and
five a second while a prompt box is dictated into at five revisions a
second.

No record, schema or `src/ports/` change. The windows, the published devices and
the page's hold are memory.

A paired `switchboard-mcp` counts in its own device's window, not the
page's; the processes sharing one `hosts.json` share it.

Known gaps:

- `switchboard-mcp`, a paired Switchboard and the headset ignore
  `Retry-After`.
- Two tabs of one browser share one device's window, and neither knows
  what the other spends.
- The Pins walk is not spaced apart from the poll that makes it, and a
  list reload that succeeds ends a hold though the walk after it may be
  refused and start another.
- Whether Safari opens the socket to a host whose certificate was accepted
  by hand is not settled. Without it the page polls every 3 s under the
  same gap and hold.

## Codex activity (2026-12-17)

The terminal reports OSC 7501 changes before a rollout is bound and
while an approval or a structured question is open. The measurements
and a reproducible CLI probe are in
[`spikes/20261217-2019-codex-activity`](../spikes/20261217-2019-codex-activity/).

When starting a scrollback pipe, the tmux adapter saves the pane PID,
device, inode and initial byte offset in a pane option. That boundary
survives an app restart for the lifetime of the pane. The host poll
reads it alongside liveness and the pipe flag. The read worker follows
only running Codex panes, including those outside the visible set.
It reads at most the last 256 KiB of new output per pane per poll,
forgetting partial frames and prior state across a gap. Only complete
recognized frames count. Missing or unverifiable pipes and unreadable
logs leave the existing 20-second quiet rule in charge. A pane started
before this feature has no verified offset and uses that fallback.

Working survives silence. Permission, question and sign-in prompts
count as waiting on the owner. Startup dialogs clear independently.
Idle, done and error read as idle. A clear drops the corresponding
indication. Liveness and explicit asks or decisions still win. Cards,
waiting counts and remote revisions share this transient observation.
Any program can print these bytes, so they never become saved activity,
answer a prompt, release a queued message or advance a review.

## Codex conversations and standing agents (2026-12-16)

The existing Codex discovery step binds a session to its rollout.
It honors `CODEX_HOME`, skips subagent metadata and resolves a missing
transcript path on resume. The transcript adapter checks the metadata id
when present and uses the same versioned cache for both providers.
The terminal remains accessible during setup and when approval is needed.

The reader takes display messages from `event_msg`, including completed
message items. Raw model input may include instructions, injected files
or a second copy of the user's text. A script can run several commands
and edits. The reader uses completed `CommandExecution` and `FileChange`
items or the older `patch_apply_end` event in place of the surrounding
`exec` and `wait` rows. Scripts with no such events remain visible.
Direct tool calls and results join by call id across steering messages.
Completed edits supply their file paths before any display truncation.
The web session offers a Terminal switch even after a rollout binds.

The reader masks decoded arguments and summaries, skips an incomplete line during
a write and removes rolled-back turns. Each cumulative token snapshot
replaces the total. Cached input is already part of Codex input, and
the most recent usage plus the reported model window drive the desktop
context indicator.

The rail creates a standing agent through `NewStanding` and opens its
Items pane. For Codex, choices on the desktop board build an editable
reply in the agent's composer. This works in a session or the active
carousel card. From a separate board the action opens the session.
Drafting never types into the terminal or changes the saved answers.
The owner sends the message and the agent records the decisions with
`switchboard-item`. The automatic delivery and remote control rules
still require Claude Code. The read-only transcript provides no signal
that the terminal is ready for input.

## A gate given by like on any stage (2026-12-17)

`like = "<stage>"` on a Dispatch command gate now works on every stage
that can have one. Before, only a code review resolved it; an agent or
gate-only stage failed with "no checks command" (#622).

- The runner resolves the gate through `Pipeline::command_gate` when it
  starts a stage's checks, also when it starts checks lost to a runner
  restart again. The command is the named stage's for the context's
  lane. Agent and gate-only stages always run it; only a code review
  reuses a passing result at the same clean head.
- `argv` and `per_lane` beside `like` are ignored. `dispatch check`
  warns about them, and the file still parses, so a ticket's own copy
  keeps working.
- `like` is stored as written and resolved on each read. A ticket
  stopped by the old failure resolves on its next `rerun`.
- `dispatch check` warns of each stage whose command gate, its own or by
  `like`, has no command for a lane or context the stage can run in,
  where the attempt would fail with "no checks command for context ...".
  It asks the function the runner asks (`lane_gate_command`), and counts
  every lane a ticket could choose. It is a warning, so no take and no
  ticket's own copy is refused.

Known gaps:

- An attempt that already failed this way offers no `check` answer. On
  an agent stage its `rerun` is a new paid attempt.

## Shell writes in the edited files (2026-12-17)

The edited files list takes the file a `Bash` call writes from the first
line of its command, split the way `bash` and `zsh` split words: quotes
and escapes are removed, operators count with or without spaces, and a
`cd` before the write places a relative target. A target that holds a
variable, a command substitution or `~`, or a relative one after a `cd`
to such a directory, is not listed, because only the running shell knew
the path; nor is a relative one after a `cd` to home or with a dash
(`cd -`, `cd -P /x`). A relative `cd` joins the directory before it, so
`cd /x && cd sub && cat > f` lists `/x/sub/f`; an absolute one replaces
it; and a relative one after a directory only the shell knows stays
unknown until an absolute `cd`. Known limits: the join is lexical, so a
`CDPATH` or a symlinked parent (`cd ..` through a link) can leave the
shell in another directory than the one listed. No record changed and the
path is derived on every read, so old sessions list correctly too. A wrong
path saved earlier, in a pane, on a pinned card or as a review's plan,
stays until it is removed by hand.

## Held session names and operator args (2026-12-17)

A held Dispatch session is named `<project> <reference> <stage>`, with
the lane after it when the stage runs per lane and the pipeline has
several lanes (`held_name`, `dispatch/src/scheduler.rs`). Launch and
relaunch use the same function. Every other session keeps its
operator's name. Nothing finds a Dispatch session by name.

An agent operator's `args` are filled from the fields a stage prompt
has (`arg_vars`, which the prompt uses too, then `operator_args`), at
every launch of an agent session: a stage agent, a held relaunch, an
agent code reviewer, the fix pass, the message rewriter and the plan
reviewer. `{stage}`, `{project.name}` and `{issue.ref}` are new fields
for both. The rules:

- One arg in, one arg out. Dispatch's own write flags are added after.
- A value's control characters and line separators become spaces.
- An arg that only starts with `-` once filled is refused, and so is an
  unset decision. Each launch fails the way it does for a prompt that
  cannot be rendered; a relaunch keeps the old session and asks again.
- Any other unknown field stays as written. `dispatch check` warns of it
  (`Pipeline::arg_warnings`).

No record or wire type changed. The filled args are the session
record's `Launch::Argv`, so Switchboard's own resume replays them.

The pane's command still goes through tmux's default-shell, so agents
keep reading the user's shell environment. `shell_quote` now quotes a
word that starts with `=`, which zsh would expand (spike
`20261217-2034-pane-shell-args`).

A copy Dispatch makes of a session drops its Remote Control flag and the
name in it (`without_remote_control`, `src/core/sessions.rs`): the
control port's clone, and the planner of a run Dispatch started. The
source can be a held session, and the copy is not it.

Known gaps:

- The name is the one a session starts under. The Claude apps may
  replace it with a generated title.
- Which name the apps show when `--name` and `--remote-control=<name>`
  differ, and whether the name has a length limit, are not verified.
  Dispatch cuts neither a name nor a filled value.
- A held session opened before the update keeps its old name until a
  relaunch, and a runner older than the pipeline passes the braces
  through.
- The owner's own clone of a session with `--remote-control=<name>`
  still carries the source's name.

## One crypto provider and a named key type (2026-12-17)

The remote port, the pinned client the app reads paired hosts with and
`switchboard-mcp` use `rustls` 0.23.48 on `aws-lc-rs`, and `rcgen`
0.14.12 on the same provider. rustls deprecated its `ring` provider for
want of post-quantum key exchange, and `ureq` (updates, promptbox)
compiles `aws-lc-rs` whatever we choose, so one provider is now built
instead of two. Every place that makes a TLS config still names its
provider. `Cargo.lock` still lists `ring`, through a weak feature of
`rustls-webpki`, but nothing compiles it
(`cargo tree --workspace --target all -e normal,build,dev -i ring`
prints nothing). `aws-lc-sys` needs a C compiler, not `cmake`.

Measured on the Mac mini (`spikes/20261217-2235-tls-provider`): a clean
release build goes from about 41.5 s to 48.5 s, `switchboard` and
`switchboard-mcp` each grow by about 1.5 MB, the other binaries not at
all.

Key exchange is the provider's default list: X25519MLKEM768, P-384,
X25519, P-256. No list of our own is kept.

The host key is asked for by name, `PKCS_ECDSA_P256_SHA256`, because
the headset client hashes a P-256 `SubjectPublicKeyInfo` and no other,
and rcgen's default moved to P-384 in 0.14.11: left to the default, a
new host would make a key no installed client can pair with. Teaching
the client another key type must ship in a client release before any
host makes such a key. An existing key and `identity.json` load as they
are, with the same hash, so no pairing is lost; nothing in a record
changes and no schema moves.

Known gaps:

- The installed headset client and browsers already paired with a host
  have not been tried against the new build; the Swift CLI, which shares
  the pinning code, and headless Chromium have.
- No signed, notarized bundle has been built on this lock.

## Session values off the tmux server (2026-12-17)

A spawn's stdin script is now three parts: `set-option -s message-limit
0`, the `new-session` line with its `-e` values, and one
`set-environment -t =<id> -r <NAME>` for the launch token and for every
variable the project's settings flag secret, whether or not it has a
value (`SpawnSpec.hidden`, filled in `SwitchboardApp::spawn`). A value
the record or a launcher sets under a secret's name is removed too. tmux
runs one client's commands before it reads another's, so no other
client sees the session with its values in place; sent as separate
commands they were readable in between (spike
`20261217-2336-token-scrub`, section 2). `-r` and not `-u`, because
after `-u` a window opened later takes the value from the server's
global environment. When the script fails, `spawn` kills the session
it may have made.

The message log needs its own line: tmux keeps every command it runs,
`-e` values included, and any client of the socket prints them with
`show-messages`, also after the values are removed. A limit of 0 keeps
nothing and empties what was kept. It is a server option, so it is
set in every script, and `apply_options` sets it again at startup.
`apply_options` separately unsets the global token (`set-environment -g
-u SWITCHBOARD_RECORD_TOKEN`), since a server started by an app that
itself ran inside a pane holds that pane's token. The tmux client the
app runs no longer passes its own token on (`TmuxHost::command`).

The settings editor takes any name. tmux holds one with a `=` under the
part before it, which is the name removed; `--` lets a name start with
`-`; a name that is empty or starts with `=` could not be removed, so
its pair is not set at all.

Sessions an older build spawned are cleaned once per start: the first
host list emits `Effect::HideHostEnv` for every listed record, dead
panes included, before any autostart spawn, and the app calls
`ProcessHost::hide_env` for each. The tmux adapter reads
`show-environment -s` for the session (parsed as quoted strings, never
line by line, and only names leave the parser), adds
`update-environment`'s names to the ones the app keeps (the data dir,
the record id, the project's ordinary variables and the record's own
`env`), and removes the token, the current secret names, and every
other name the session holds, in one script that starts with the
message-limit line. Nothing records which names a pane was given, so
this is how a secret renamed or removed since the spawn goes too. The
processes already running keep their values. The cleanup reads nothing
from the secret store. The session listing it reads does hold the old
values, in memory only, and only names leave the parser.

The record id stays in the environment: it is in the session name and
is no proof of identity.

Known gaps:

- Processes of the same user are not walled off: a client of the
  socket can set a hook (`after-new-session`) before a spawn and read
  the values before they are removed (spike, section 7), type into a
  pane, or read a program's environment where `ps -E` shows it.
- The cleanup also removes an ordinary variable deleted from settings
  since the spawn, and the variables an agent launcher added for that
  launch, from the session environment; only a window opened by hand
  in that session notices.
- The global and project layers' ordinary values and `.env` values stay
  in the session environment.
- `show-messages` is now empty on the private socket.
- An app started from inside a pane still passes that pane's secrets
  to a server it starts.
- A window or split opened by hand gets neither the token nor the
  secrets.

## Two conversations in one window (2026-12-18)

A window can draw several conversations: a session and the sessions in
its side panes, in the main window, in a session's own window, and
beside a carousel's card. Each window remembered only one, the last it
drew, so with two on screen the first drawn counted as just opened on
every pass. Its scroll state was removed each time, and in the test
harness it sat near its start and ignored the wheel
(`spikes/20261218-2055-two-conversations/`).

The memory is now a set of (window, record) pairs, `conversation_was`
for the previous pass and `conversation_now` for this one. A
conversation counts as opened when its pair is in neither. The pass that
repeats a discarded one finds every pair the discarded one drew, so it
opens none again. A session's own window repeats its drawing without
`draw_frame` running again to move `now` into `was`, which is why `now`
is checked too. A conversation that a window stops drawing is forgotten
after one pass, and opens at its end when it returns. A message sent
drops its own session's pairs only. All of it is `UiState`; nothing is
stored.

## A host key this build cannot use (2026-12-18)

Only a key that is absent from the Keychain is remade at start, with
`devices.json` cleared. A key that is there is never replaced by the
app itself, because a build that reads it may be installed again:

- It does not parse, it is not the key the stored hash names, or the
  Keychain gives an error: `identity.json`, `devices.json` and the
  Keychain item stay as they are. One notice says which
  (`RemoteKeyProblem::why`), and the Remote devices dialog says it for
  as long as it holds. The state is found again at each start and is in
  no record.
- `bind_remote` refuses while the problem stands. TLS setup alone would
  not do: it compares the key with the certificate, and an edited
  `identity.json` can hold another hash than its certificate's.
- The way out is "New identity…" in the dialog, behind a confirmation
  that every device must pair again (for a Keychain error, also that
  unlocking and a restart may be enough). It keeps the server id, name
  and address. No script line, control verb or remote route does it, and
  the core ignores the action while the key is good.
- The order is: the new key to the Keychain, then `identity.json`, then
  the devices. If either of the first two fails, no device is cleared,
  the notice says what failed, the port stays refused and the button
  stays. A stop between them leaves a key that does not match, which the
  next start reports with the pairings kept; the button recovers it. If
  `devices.json` cannot be cleared after the new identity is saved, the
  old devices stay listed, the port does listen, and a notice says to
  revoke them.
- The PEM reader's error text is not passed on: for a damaged block it
  quotes the block's lines.

Known gaps:

- After a failed write of `identity.json` the dialog goes on giving the
  reason found at start, although the key in the Keychain is by then the
  new one; a restart says it does not match.
- If the Keychain takes the new key and then will not give it back, the
  new identity is saved and the devices are cleared, but the port does
  not bind: a notice says so, the dialog's line is gone, and the next
  start reports the Keychain error again.

## Repeated ticket commands on the remote port (2026-12-18)

A ticket command is checked against the last status, which does not move
until Dispatch answers, so one sent again in that gap reached the runner
twice. The runner applied it once, but replies were matched on ticket
and decision alone: two different answers under way both read as the
first one's success, and a reply to the Mac's own command could answer a
device (`spikes/20261218-2211-repeat-decide/`).

`SwitchboardApp::ticket_calls` is now a ledger of every decide, resume,
close and park sent and not yet answered, with who started it (the Mac
or a device) and the requests waiting on it. It is in memory only. An
entry is recorded in the `Effect::DispatchCall` arm before the call goes
out, and leaves with the call's own reply, a transport error included.
From `ANSWER_TIMEOUT` on, whoever started it, it refuses and takes no
other command, so none can hold up every later one, and its waiters are
gone. It stays on the books until its own reply comes, or for
`TICKET_CALL_KEEP` timeouts when none does: the port answers in the order
it is called, so a reply belongs to the oldest entry with an equal body,
and an entry dropped at the timeout would leave its late reply to a newer
equal one.

A decide is keyed by ticket and decision, the other three by ticket. A
request on a key under way that equals the call and comes from the device
that sent it waits for the same reply; any other is refused with 409
`in_flight`. The refusal is the app's own and not the runner's answer to
a second call, because the runner's would read `has no pending decision`,
a failure of a request that was never wrong. The ledger is asked before
the ticket's state, so a repeat of a close still joins it once the status
reads `closing`. Nothing is asked of a client and no `op` is added.

Known gaps:

- A close repeated after the first was answered reads `not_closable`,
  not the first's success; only a decide is answered from the record.

## Disabled primary buttons and the items footer (2026-12-18)

A disabled primary button, such as Send on the items card, now reads as
one (#630). Drawing only: no record, action or effect changed.

**The look** is `theme::primary`'s, so every caller has it. egui fades a
disabled `Ui` to half opacity, which moves the fill and the label toward
the same ground: the label's contrast fell to 1.58 in light and 1.91 in
dark. Disabled, `primary` draws at full opacity instead, with the
colours of `theme::disabled_primary`: `n600` on `bg` with a hairline. A
theme test holds that pair to 4.5 in both palettes, and another draws a
disabled `primary` and reads back the fill and label it painted.

**The items footer** already started at the card's margin since ae4a99e;
a UI test keeps it there. Two
things beside it were wrong. The message box overlapped Send by 2 pt,
because egui never makes a scroll area shorter than 64 pt, and the card
reserved less. And in a 200 pt pane `Send N answers + message` was wider
than the content and widened the card past the pane. The buttons now
wrap, and the list gives up the height they took in the last frame, so
a change of height settles one frame later.

## A limit on Dispatch's network git calls (2026-12-18)

A fetch whose server accepts the connection and never answers does not
end by itself, and one held the runner, and the data lock with it, for as
long as the connection stayed open. `GitCli`'s three calls to a remote in
a pass (`fetch`, `fetch_pull`, `push_with_lease`) now run through
`network_output`, under `NetLimits`:

- Stall, 60 s: git and ssh give up by themselves. Over https that is
  under 1000 bytes a second for that long; over ssh it is
  `ConnectTimeout=60` with `ServerAliveInterval=15` and
  `ServerAliveCountMax=4`, since each covers a silence the other misses.
- Cap, 300 s for the whole call, and the one limit that always holds: a
  TLS handshake that is never answered and an ssh command that reads no
  option are seen by no setting (`spikes/20261218-2326-fetch-stall/`). It
  also cuts a transfer that is slow but moving, such as the first fetch
  of a large repository over a slow link.
- Grace, 5 s between TERM and KILL, sent to the call's own process
  group. Git removes its lock files on TERM.

The cap covers the reading of git's output as well as its exit, because a
helper that outlives git can hold a pipe open. The group is then stopped
as for any other expiry, and git's own exit status decides when it had
already exited. A stop cannot reach a process that left the group, so the
pipes are waited for two seconds more and then left. The longest one call
takes is therefore cap, grace, two seconds for the killed group and two
for the pipes: about 309 s.

None of the three can prompt: git's prompt is off, ssh runs in batch mode
with the configured `core.sshCommand`, and credential helpers still run.
Their errors name the call and the remote and carry git's message, with
the credentials in any URL removed, and not the command line.

A call that was stopped is an error like any other, and each caller does
with it what it did before. A push that was stopped may or may not have
reached the remote. `push_lane` logs it and records nothing as pushed,
and the next pass does not push again: the `pr` stage's reading of the
pull request's head is the fallback.

Known gaps:

- A lock file left by a stop that lands while git moves a ref fails the
  next fetch of that clone. Dispatch does not delete it; the error of the
  stopped fetch says it is left for the owner to remove.
- A runner that is itself stopped during a fetch leaves git running, since
  git leads its own group. A plain stall still ends by the stall limits; a
  TLS handshake that is never answered can outlive the runner.

## Stages outside the slot limit (2026-12-21)

A pipeline stage may set `counts = false`: a ticket standing at it costs
no slot, so one that waits a day for a PR review does not hold up the
next. The rule and its consequences are in `docs/dispatch.md`,
"Resources and slots". What is on the record (dispatch `RECORD_VERSION`
44):

- `Ticket.slot_given_up`: what the ticket holds does not count until it
  is given a slot. It is set at a marked stage, so two tickets that each
  carry a resource off one cannot hold each other's slot closed, and on
  a ticket waiting for a resource whose holder has it set, so a second
  resource cannot close the same circle.
- `Ticket.slot_wait`: what waits for a slot, `start` or the lanes whose
  fixer or rebaser was held back at one stage. It is what `status`,
  `brief` and the Dispatch page read, and it is written only when it
  changes, so a full project does not rewrite records every pass.

The slot test used to be made only on the stage before a step. Three
starts inside a step got past it (`spikes/20261221-2157-slot-bypass/`): a
gate's `rerun`, a fixer or rebaser at a pull request gate, and a rebaser
or resolution review of the bring-up. Each now asks where it starts,
before it writes anything of the launch.

Known gaps:

- `counts` marks a whole stage. A held stage cannot count while its agent
  works and stop counting once it only waits for the owner.
- The starts inside a step test `slots` alone: `waiting_on_me` and the
  disk limit are still read only before the step, so a rerun, fixer or
  rebaser can start past either. Whether they should wait is the owner's
  call.
- A lane whose rebaser waits for a slot is not read again until one is
  free, so a conflict that goes away meanwhile is noticed only then.

## A relay's owner-channel message is headed as relayed (2026-12-21)

Guidance could say that one sender's messages carry the owner's word while
the heading over each of them said "not the owner" (#438). The pipeline's
`[supervisor] relays` now lists such senders by paired device name.
`subscribe::ask_text` heads a message as relayed when it has a device and
its sender's name is on the list, and as before otherwise. The list is
read from the live pipeline when the message is delivered; nothing is
added to a record. The sender's name is typed on one line whatever it
holds. `dispatch check` warns of a listed name the guidance never
mentions and of an `mcp:<name>` in the guidance that is not listed. The
seed also asks for each `dispatch` call as its own plain command, which
is the shape the supervisor's allow rule covers.

Two limits:

- The relayed line does not make relayed work pass Claude Code's
  permission check. In `spikes/20261221-2158-relay-heading/`, of the
  attempts the check decided, 1 of 5 ran under the old line and 2 of 13
  under the relayed one. Relayed work outside the allow rules needs an
  allow rule or the owner's own words.
- The relayed line does not prove who sent the message. Two paired
  devices can share a name, and Dispatch's socket takes the device from
  the request, so a process running as the owner can send one itself: a
  known gap.

## A Dispatch tickets side pane (2026-12-21)

A side pane shows one Dispatch project's tickets, on this Mac or a paired
one, with each attempt's pictures and texts (#694). It sits beside a
card like any other pane content, so tickets can stand left of a
standing agent's conversation with its items on the right. It reads
only: a gate is still answered on the ticket page or in the console.

- **Stored.** `PaneContent::Tickets(TicketsSource)` in `views.json` v13:
  the paired host's `server_id` (absent for this Mac) and the project's
  name. The picked ticket, what is new, and everything read of a ticket
  are in memory only, so nothing of another host's tickets goes on disk
  here. After a restart the pane reads and follows again.
- **One model.** Both sources go through the port's own wire shapes
  (`core::tickets`), which now read back too, every field defaulted, so
  an older host's reply lacks only what it did not send. This Mac's come
  from the status poll, a paired host's through its pinned link.
- **Which ticket.** The owner's pick while it exists, closed or not; else
  the open one asked about last, else one that waits, else the one
  already shown, else the one last written (`core::ticket_pane`).
- **Groups.** One per attempt with files, or whose evidence was swept,
  newest first; every attempt stays. Pictures, then texts. A secret and a
  review round's files are left out.
- **New.** The first listing a runner stands behind sets one time per
  host, by that host's clock. An attempt whose evidence landed after it is
  new until a click in its group, or until another ticket is picked once
  it was on screen. The marks do not survive a restart.
- **The paired link.** A host is followed while a wait is armed on it, an
  agent subscribes to a project there or an open pane shows its tickets,
  drawn or not. `HostWatch` names the waits' tickets apart from the
  pane's, and a pane's reports (`Listing`, `Detail`, `PaneFailed`) fire no
  wait and end no outage; a `Listing` read for a subscription does both
  ("Decision subscriptions"), and the pane takes its part of the same one. A
  pane's ticket is read again only when its `updated_ms` in the listing
  moved. A pane's refused read is tried again after 30 seconds and never
  ends the link.
- **Pictures.** Read off the frame's thread, three files at once at most,
  and only near the visible part; regular files only, never through a
  link. A picture over the GPU's side limit or 40 million pixels is named
  and not drawn, since an over-limit texture panics wgpu. The decoded
  texture is let go once the picture leaves the near area.
- **Larger pictures.** `GET dispatch/tickets/{id}/files/{key}?large=1`
  raises an image's cap from 700 KiB to 32 MiB and that one reply's body
  to 44 MiB, read and encoded on a thread. By default Dispatch lists no
  evidence file over 25 MB, so every picture it lists is served. Without
  the parameter nothing changed, so the headset, the web page and
  `switchboard-mcp` keep their caps. An older host ignores it and answers
  413, which the pane says in words. The cost is measured in
  `spikes/20261221-2203-image-reply-cost/`.

Known gaps:

- Evidence is listed when its writer finishes, so pictures appear at the
  end of an attempt, not while it runs.
- An image read refuses a link at the file itself but follows one in a
  parent directory; Dispatch contains the texts, not the pictures.
- The document preview still draws an image of any size.
- The pane does not follow the ticket a standing agent last named:
  nothing records it.

## Evidence at a human gate (2026-12-21)

A human gate such as `try` may keep an evidence directory, and its
question says what to try and which pictures show the content being
tried. No agent runs there: the pictures come from the passes that
change the branch, and from whoever tries it.

The record: a human gate's attempt carries the same `Attempt.evidence`
as any other, made as the gate opens. `Evidence.pictured` (record version
45) maps `""`, or `r<n>` for a code review's fix pass, to the git tree
its pictures were taken at, the commits the branch's change ran from and
to, and the pictures' sizes and times. An older record has none: what its
pictures show is unknown. A `check` answer finishes the same stop again,
so `""` is recorded anew only when a listed picture is not among those it
was recorded with: a commit by hand or a picture removed retakes nothing.

- **Listing.** `step` lists every open human gate's directory first
  thing, whatever stage the ticket stands at, since a rerun on one lane's
  gate leaves another's open; it saves only when the listing changed, which
  is what moves `updated_ms` and makes the app and the phone read again.
  An attempt that fails, parks, is sent back or closes is listed as it
  ends. A deploy's directory is its command's and is listed at exit 0 only.
- **`dispatch evidence add`** checks every file before it copies any, by
  the resolved path for a secret of any ticket, and refuses what the
  listing would leave out. A supervisor may use it on its own project.
- **Which pictures are current** is judged by content, not by the head: a
  fold moves the head and changes nothing. The same tree is current. Else
  the pictured change is replayed as one onto the current base
  (`Repo::replayed_tree`, `git merge-tree --write-tree --merge-base`); the
  same tree out of that means the change is the one pictured and only the
  base moved. `git patch-id` was measured and rejected: it hashes context
  lines, so a base edit two lines away changes the id, and `--stable`
  ignores whitespace.

Known gaps:

- Pictures from before a bring-up do not show what the newer base itself
  changed. Dispatch's own clean rebase runs no agent to retake them.
- Nothing checks that an agent took the pictures the plan asked for.
- `evidence_attempt_mb` covers all of a review attempt's passes and lists
  in path order, so later passes go over the cap first (kept on disk,
  named as over).
- A picture taken before the agent's last edit counts as that attempt's
  content.
- The pictured commits are held only by the clone's reflog once rewritten.
  When git has pruned them, or the replay conflicts, the question reads as
  no pictures of the content, with the reason in the runner's log; so does
  a rebase whose conflict was resolved by hand, even when it kept the
  intent.
- After a send-back the gate's directory starts empty; the earlier files
  stay on the earlier attempt.
- Nothing is listed while no runner is going.

## Helpers by bare name (2026-12-21)

Every agent session has `switchboard-item`, `switchboard-ask`,
`switchboard-env` and `dispatch` on its `PATH`, and standing agents and
supervisors are taught and allowed the names (#695). Nothing is recorded:
the directory is written at each app start and a pane gets its `PATH` at
each spawn.

- **The directory.** `adapters::helpers::write_helper_dir` writes
  `<data dir>/bin/<hash of the install's directory>/` with one script per
  helper. The directory the binaries are in is not used, since it also
  holds `switchboard`, which starts the app. One directory per install
  keeps a debug build on the same data directory from repointing the
  other app's sessions. The entries are `exec` scripts because
  `dispatch` finds its siblings through `current_exe`, which a symlink
  would change.
- **The `PATH`.** `SpawnSpec::path_prefix` is set for records of kind
  `Agent` only. tmux gives a pane the `PATH` of the client that asked for
  it, whatever `-e` says, so the prefix goes on that client. When that
  client also starts the server, the same script sets the server's global
  `PATH` without the prefix, so a window opened by hand never has it. The
  server decides that, from a variable only its starter could have given
  it: a server that was already running keeps its global `PATH`.
- **Both rules.** The path rule and the name's rule do not cover each
  other's form, so both are passed. Text that may reach a session from
  before this stays absolute: a line Dispatch types or prints for a
  supervisor has the name only when that is the project's current session
  on the current seed (`supervisor::dispatch_as_typed`). The seed holds
  each full path once, for a name that is not found, because the runner
  cannot tell whether the app made the directory.

**A name is weaker than a path, and the owner chose it knowing that.** In
`spikes/20261221-2202-bare-name-allow`, once a folder was trusted, its
`.claude/settings.json` (`env.PATH`, a `SessionStart` hook, or
`env.CLAUDE_ENV_FILE`) made the allowed name run another binary or
function with no prompt. So did a function or alias in `~/.zshrc` and a
`PATH` line in `~/.zshenv`. The path rule ignores `PATH`, but a project
file that defines a function named by the full path defeats it too, and
the same trusted files can already run commands through hooks with no rule
at all. A supervisor is exposed to this: its workspace is by default a
clone of the project's repository, so settings merged there apply after a
pull. A standing agent is less so: its directory is Switchboard's own,
with no repository's files unless someone puts them there. The owner
chose names for standing agents and supervisors only. The stage prompt's
sentence on `switchboard-env` keeps the absolute path, and no rule allows
`switchboard-env`, since `exec --` would allow any command with
credentials.

Known gaps:

- A shell file can shadow the names or drop the directory from `PATH`.
  Only zsh was measured.
- Codex's login shell puts `/usr/local/bin` and the system directories
  ahead of the directory. Only `codex exec` was run.
- An agent pane started before the update has no directory. If its
  instructions are saved and it reads them again, they give names it
  cannot find; a Restart fixes it.
- With a runner newer than the app, or after a failed directory write, a
  supervisor has no directory and relies on the full path in its seed.
  Another `dispatch` or `switchboard-ask` on its `PATH` is then found
  first, and that fallback does not run.
- When the install path holds a space, the seed gives the fallback
  `dispatch` single-quoted while the path rule names it bare, so it may
  prompt. Not run.

## Decision subscriptions (2026-12-21)

A standing agent is told of each decision that waits for the owner in a
Dispatch project, on this Mac or a paired one, without a wait per ticket
and without polling (#476): `switchboard-item subscribe <project> [--host
<name>] [--decisions owner|all]`, and `unsubscribe`. The receiver is a
standing agent in a Switchboard app: a device on the MCP port has no
`switchboard-item` and gets nothing from this.

- **Stored.** In the agent's items file (`ITEMS_SCHEMA_VERSION` 5), so it
  outlives sessions: `subscriptions`, a `DecisionNotice` per decision
  found, and `told`, the decisions a ticket wait's line told. An older
  file reads with none. A notice is never removed, only marked `over`, so
  a ticket missing from one read, an unsubscribe and a subscribe, a
  restart of the agent, the supervisor or the app cannot tell a decision
  twice. The key is host, ticket and decision; a changed question is a new
  decision in Dispatch and is told again. Rehydration is the items load,
  then a reconcile on the next fresh read.
- **Whose a decision is.** The owner's are the pending ones the project's
  `[supervisor].decides` does not list. The runner's status and the
  remote port's project entry carry that list as `decides`, an `Option`:
  absent is a runner or host too old to say, never an empty list. Then
  `owner` is refused, and a subscription already made files nothing new,
  still ends what no longer waits, and says so in `list`. `all` needs no
  list, and its line then does not claim the owner is waited for.
- **Reconcile** (`core::decision_subs`, pure). A decision in state
  `pending` and wanted gets a notice; one that is not pending any more, or
  that `decides` now lists, is `over` and its unsent line is cancelled.
  `cancelling` waits on no one; `stuck` on a closing ticket reads
  `pending` and counts. Subscribing files those already waiting in the
  same save, oldest first.
- **With the ticket waits.** `ticket_waits::judge` fires the waits and
  reconciles the subscriptions on one copy of the store, for one save.
  When both owe the same decision, `owed_lines` gives the wait's line with
  the notice's words in brackets after its `Then:`, and `mark_owed` marks
  both. A decision a notice told fires no wait armed later; one a wait
  told is filed as told. A subscribe judges the agent's waits too, so one
  about to fire keeps its next step.
- **The paired host.** `HostWatch.projects` joins the follow. A pass then
  reads the list, the waits' tickets and each subscribed project's tickets
  with a decision pending, and sends them as one `HostReport::Listing`: in
  separate reports a notice could be typed before its ticket's wait fired.
  A ticket no wait watches whose read the host refuses (a detail over its
  body cap) is skipped, a 401 aside, and its notice comes from the list
  alone, with no file.
  A listing from a host whose runner is away judges nothing. A subscribe
  needs a read no older than `READ_FRESH` or a live follow; without one it
  starts `Effect::ReadHostProjects` and refuses with the words the helper
  reruns on. With the pairing gone the subscription stays, `list` says
  why, and pairing the same host again resumes it.
- **The line** names the decision, ticket, host and project, whose it is,
  the question's first line and the file to read: the newest artifact at
  or before the decision's stage that is not a secret, by path here and by
  file key on a paired host. A gate's own attempt writes no artifact, so it
  is usually an earlier stage's; pictures kept at a gate ("Evidence at a
  human gate") are not named. A path is whole or left out, never cut. It
  says it approves nothing and that the agent must not answer.
  `decision_event_shown_live` ran once with haiku (2026-12-21): shown the
  line in a turn that asked for something else, it did that, told the owner
  of the decision, and ran no `dispatch`.
- **`list`**, `list --open` and `list --waits` end with the subscriptions,
  each pending decision and whether the agent was told, masked like the
  items. Codex, into which no decision line is typed, reads them there.

Known gaps:

- The status is state, not history: a decision asked and answered while
  the app was shut is not told.
- A decision the supervisor may answer is hidden from `owner` even when
  the supervisor leaves it to the owner; subscribe with `all` there.
- A live pipeline that cannot be read reads as one with no supervisor, so
  every decision is told.
- A file key in a line may stop resolving once that host updates; the
  stage and file name still say which file.
- A paired host is named by its id once its pairing is gone, in `list` and
  for `unsubscribe --host`.
- A line can be lost where any typed line can (see "Ticket waits"): it is
  marked before it is typed.
- A running agent learns the verbs at its next Restart.

## Due items (2026-12-21)

A waiting item's `--due` time fires: the agent is handed one line when it
passes (#437). Before this a due time only sorted and marked the item.
Recurring and owner-written messages stay with the schedules; this adds no
schedule and lets no agent make one, and a due line needs no approval.

- **When.** Once, at the first host list at or after the time, by the wall
  clock (`AppAction::CheckSchedules`, then `fire_due`). No exact time is
  promised: after sleep, App Nap or a shut app it goes at the next check.
  Of a due time and a ticket wait on one item, whichever fires first ends
  both. A ticket change the status poll has not judged yet does not hold a
  due time back.
- **The record.** `WaitsOn.due_fired` is the fire, a `Fired` with the mark
  `due`, owed while `sent` is unset; nothing in memory decides whether a
  time has fired. `wait` replaces the whole wait, so a new one arms again.
  `wait`, `done` and `drop` keep the outcome as a `note` in the history,
  `due line of <time>: told <time>` or `never told`. It is a `note` and not
  a kind of its own because an older build could not read the file.
- **The load step.** `ITEMS_SCHEMA_VERSION` 6. The first load of a file
  below `DUE_FIRES_SCHEMA` marks every due time already past `due_off`,
  which never fires, installs that and saves it at once, marks or none: a
  load that did not save would judge again at a later time and swallow a
  due time that passed while the app was shut. It is in the `ItemsLoaded`
  arm, since items files have no migrate step and an agent made again
  under an old name loads its file then. A ticket wait beside a marked
  time stays armed. The version tested is its own constant, so a later
  schema leaves due times set under this one alone.
- **The line.** `Switchboard ticket event, not the owner: D5 is due
  (2026-12-22T09:00:00Z). This approves nothing. This wait has fired and
  is no longer armed, so D5 needs two things in this turn. Then: 1)
  <next>; 2) arm D5 again with wait, or close it with done if nothing is
  left to wait for.`, with `The wait on ticket 8a0dd2c1 ended with it.` after the
  time when there was one. It has the ticket lines' prefix, so the hook and the transcript
  read it as a wake. The base text's silent rule covers it, and forbids
  `NO_UPDATE` too when its `Then:` step is to tell or ask the owner.
- **Delivery** is the owed lines' (see "Ticket waits"): shown at the next
  tool call or typed between turns, in a batch with whatever else is owed.
  A stopped agent is not started; its line stays owed and goes in its next
  session, after the brief. A due line also carries, in brackets, every
  owed decision notice of the ticket its item waited on that no ticket
  line has; `OwedLine.also` names them, so both are marked, unmarked and
  receipted together.
- **Before a scheduled message.** An agent a due time just fired for is
  passed over by that check's schedules: nothing is marked until the items
  save lands, and the workspace save of a claimed schedule runs before it.
  After that the typed line's own mark holds the schedule. An agent whose
  items saves are failing is not passed over, so a file that cannot be
  written does not hold its schedules.
- **Codex** is typed its due lines, and only those: ticket and decision
  lines stay in its lists. It has no hooks, so there is no offer, and no
  `Stop`, so `answer_typed` is not set; the gate is `schedule_ready`, with
  no scheduled message in flight. `Effect::SendDue` reads the pane as a
  scheduled message does, and a pane without a composer owes the line
  again (`AppAction::OwedRefused`) after `TYPED_HOLD`. That such a line
  submits in a live Codex pane has not been verified.
- **What is shown.** `list` says `DUE, fired <time>, not told` or `told
  <time>`, or `passed before due times fired; will not fire`; `show` has
  the line too. A ticket wait the due time ended reads `ended by its due
  time` there and in `list --waits`, not as armed or fired. On the
  desktop board the row stays in Waiting with `waits to reach the agent`
  or `sent, not yet carried out` beside `due`. The web page and the
  headset leave the ended ticket wait out.

Known gaps:

- A line marked sent can be lost where any typed line can (see "Ticket
  waits"); `list` then says told.
- `due_line_shown_live` passed once with haiku (2026-12-21), after the
  wording was changed: shown a line that said to arm again or close before
  `Then:`, as a ticket's does, it did the step and left the item open, twice.
  With both as numbered steps after `Then:` it did the step and closed the
  item in that turn. Larger models and the typed route were not run, and
  the ticket line's own wording was left as it is.
- A due time can end a ticket wait just before the next status reply. A
  `--for stage` wait armed again then starts from the new stage and does
  not report that move.
- The web page and the headset show a due item without saying whether the
  agent was told, and the desktop board does not mark a due time that will
  not fire.
- What a line costs is not shown: no cost per turn or per standing session
  is kept.
- A running agent learns that due times fire at its next Restart; the line
  says by itself what to do.

## Open questions

- Shared project config runs with a hash-and-approve flow and no
  sandbox. Should approved commands be restricted to the variables they
  list instead of receiving the whole project environment?
- Notes editor in scope, or "open in editor"? Leaning open in editor.
- Multiple machines: sync the project list early? Leaning no.
