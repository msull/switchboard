# Switchboard

**A macOS console for agent coding sessions.** Switchboard keeps every
Claude Code and Codex session, shell, dev server and command you start
as a durable record per project, hosts the processes on a private tmux
server, and shows on one board which agents are waiting on you.

<picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/grid-dark.png"><img src="assets/readme/grid-light.png" alt="A working set as a grid of eight cards from three projects: one agent waiting on you with its question shown, two working, one idle, a plan document, two shells and a running service."></picture>

Quit the app, update it, or reboot the Mac: every project comes back
with its sessions by name, their scrollback, your notes, and a one-click
resume of the agent's conversation. Workspaces are data; running
processes are a cache of them.

## What it does

- **Sessions that come back.** Each agent session, shell, command and
  service is a JSON record: directory, command line, environment,
  resume handle, scrollback, notes. Launching Switchboard reconciles the
  records with what is still alive in tmux and reattaches; nothing is
  started on its own except approved services, and no agent is ever
  resumed without your click.
- **A board of who is waiting.** Claude Code hooks mark a session the
  moment it stops for a permission, a question or a rate limit, and the
  board sorts those to the top across every project; a session that
  finished its turn reads as idle. A session can also ask you a
  structured question with `switchboard-ask` and get the answer back as
  its next prompt.
- **Working sets, as a grid or a carousel.** Pin sessions, files and a
  live document card from any project onto a grid for the task at hand,
  or step through them one at full size with a document, a second
  session or the files the session edited in the panes beside it. A
  rule set fills itself, such as "active in the last 24 hours".
- **Files beside the sessions.** A file browser and preview for the
  project tree, with git status, Markdown and PDF rendering, diffs of
  what a session changed, and links from the conversation to the files
  the agent wrote about.
- **Standing agents.** Long-lived Claude Code or Codex sessions with
  instructions, notes and a hand-off in a directory of their own. Each
  keeps what waits on you as items: questions you answer by picking an
  option, to-dos, and waits on a Dispatch ticket, on this Mac or a
  paired one.
- **Commands and services with a trust boundary.** A project's
  `.switchboard/project.json` declares its commands and services, so an
  agent can write them, but nothing runs until you approve each entry,
  and any change drops the approval.
- **Environment sets and secrets.** Variables and AWS profiles grouped
  into sets, secrets kept in the Keychain, and values delivered to
  processes at spawn or through `switchboard-env`, never on a command
  line or in a record. Secrets are not left in tmux's environment.
- **Dispatch.** A separate scheduler that runs GitHub, Bitbucket or
  hand-typed tickets through pipelines of agent stages, plan and code
  review rounds, human gates, served lanes and deploys, using
  Switchboard as its process host. Example pipelines are in
  `pipelines/examples/`, and `dispatch check` validates one before a
  ticket runs (`docs/dispatch.md`).
- **Remote clients.** A visionOS app and a dependency-free web page
  browse the sessions of several hosts over a pinned-TLS port and send
  prompts; the web page also lists Dispatch's tickets with each pending
  decision, read only; the headset also opens the files an agent names and pins
  live tiles onto boards. The Swift client core is built to be reused
  by an iPadOS app, which does not exist yet
  (`docs/remote-client.md`, `client/`, `web/`).
- **An MCP server.** `switchboard-mcp`, in the bundle, lets an agent
  session watch and drive paired hosts: a project brief, a channel to a
  project's supervisor, decisions, and runs of approved commands.
- **Voice and keyboard.** Prompt Box is embedded for dictating into the
  focused session, and every view is driven from the keyboard (the full
  table is under [Keys](#keys)).
- **Notarized, self-updating releases.** A signed and notarized bundle
  on GitHub Releases; a running app checks once a day, shows the notes
  under "What's new", and swaps itself in.

## Codex on the desktop

Start a Codex session in a project or choose **+ Standing agent** in the
rail. For a standing agent, leave **Codex** selected, give it a name and
optional instructions, then choose **Start agent**. Its Items pane opens
alongside the conversation. Try asking it to put a decision with two
options on your board.

- **Read the conversation.** Once Codex writes its local rollout, the
  session and working-set views show prompts, progress, tool details
  and answers. Use the terminal for sign-in, folder trust or approvals.
  On the web, choose **Terminal** to see a pending approval, then switch
  back to **Conversation**. Switchboard looks under `$CODEX_HOME/sessions`
  or `~/.codex/sessions`.
- **Reply from Items.** Choose **Needs you** to focus on open decisions.
  Select answers, then choose **Draft in Codex**. Your choices go at
  the end of the agent's current draft. Review the message and send it
  when ready. Items stay open until the agent records your answers.
  Restart existing standing agents to pick up the new instructions.
- **Spot a blocked turn.** When Codex reports an approval or a question,
  the card says **Waiting on you** and joins the waiting list. Open the
  terminal to respond. A quiet turn can still show **Working**, and
  a finished turn goes **Idle** immediately. If the pane predates this
  update or Codex sends no status, 20 seconds of silence still means
  **Idle**. No Codex configuration changes are needed.

## Desktop workflow

- Open **Schedules** in the sidebar and choose **New schedule**. Pick a
  standing agent, write the message, and set the first local date and time.
  Send once, hourly, daily, on weekdays, or weekly. For example, on Friday
  at 15:00 ask “What shipped this week and which decisions still need me?”
  The board shows the next send and the last delivery. You can pause,
  resume, edit, or delete a schedule. Resuming an overdue task makes it
  eligible immediately.
- Switchboard adds `Switchboard scheduled wake:` and a short reply
  instruction at delivery. For a routine check with nothing to report,
  the agent can reply with exactly `NO_UPDATE`. The standing conversation
  keeps the previous answer visible. Changes, failures, and decisions
  should always be reported.
- Switchboard waits for the existing session to be ready. It never launches
  an agent for a schedule. After downtime it sends one missed occurrence
  and keeps the original cadence. Sent means the message reached the pane.
  Check the chat before retrying a failed or unconfirmed delivery.
- A standing agent can also wait on a time of its own: an item it files
  with a due time is handed back to it once when that time passes, at the
  next check, and needs no approval from you. The **Items** board says
  whether the agent has been told. A stopped agent is not started for it;
  its next session is told.

- In a standing agent's session or carousel, click **Items** to open its
  board beside the conversation. The count tells you how many items need
  you. If both panes have content, choose which one to replace.
- Select **Needs you** to work through the open questions. Pick an answer
  to see its effect. You can change the filter and add a message before
  clicking **Send**. In the carousel, **Next waiting** jumps to the next
  card asking for attention.
- **Dispatch** opens on **Tickets**. Pick a project to narrow both the
  queue and its decisions. Filter the queue by words or state while
  keeping the project's questions in view. **Runner & console** keeps
  the same filters when you return.
- Open **Settings** from the rail or press **Cmd+,** in the main window.
  Search for a setting like “trigger word”, “worktrees” or “log” to
  find its section. The Settings button on Dispatch goes straight to
  the worktree location.

## A look around

**A working set as a carousel.** One session at full size, with the diff of
what it edited on one side and its plan document on the other.

<picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/carousel-dark.png"><img src="assets/readme/carousel-light.png" alt="A working set as a carousel: the strip of cards along the top, one agent session at full size, the diff of the file it edited in the left pane and its plan document in the right."></picture>

**A project's board.** Its agents, shells and services, with the file
browser and a preview beside them.

<picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/board-dark.png"><img src="assets/readme/board-light.png" alt="A project board: three agent sessions, two shells and three services as cards, with the file tree and a preview of a source file on the right."></picture>

## How it works

Every feature asks "what is the on-disk record and how is it
rehydrated?" before "what does the pane look like?". Records live in
`~/Library/Application Support/Switchboard/`, one file per project,
written atomically with a `.bak`. Processes run in tmux sessions on a
private server (`tmux -L switchboard`), never your default one, and the
app embeds a terminal over each pane or hands it to Ghostty. Startup is
a reconcile, never a launch.

The Rust core is deterministic: no egui, no threads, no I/O, no wall
clock. Everything enters as an action and leaves as an effect, which
makes the timing-sensitive parts testable without sleeping. Outside
capabilities are ports with a real adapter and a fake each. The design
record is `docs/design.md`; why it is shaped this way is
`docs/lessons.md`.

## Install

Switchboard runs on macOS and needs `tmux` 3.2 or newer, Ghostty for
agent windows, and `claude` and/or `codex` on `PATH`.

```sh
brew install tmux
dir=$(mktemp -d)             # an empty folder, so the next line's pattern matches one zip
gh release download -R msull/switchboard -p 'Switchboard-*.zip' -D "$dir"
ditto -x -k "$dir"/Switchboard-*.zip ~/Applications
open ~/Applications/Switchboard.app
```

The bundle is signed and notarized, so a copy downloaded in a browser
opens as well. The app tells you at the bottom of the window when tmux
is missing. From then on the app updates itself from GitHub
Releases. Each Mac makes its own identity and key on first launch, so a
second Mac is a second host to the remote clients, never a copy of the
first.

## Build from source

Needs Rust 1.95 or newer and `cmake` (the embedded Prompt Box builds
whisper.cpp).

```sh
cargo run --locked          # launch a dev build
./scripts/bundle.sh         # a signed bundle in ~/Applications/Switchboard.app
```

Prompt Box is a git dependency pinned by revision. If cargo cannot
fetch it because a git `insteadOf` rule turns the URL into ssh, run
with `CARGO_NET_GIT_FETCH_WITH_CLI=true` (or set
`net.git-fetch-with-cli` in `~/.cargo/config.toml`). A bare `cargo run`
binary has no `Info.plist`, so macOS shows no usage text for the
microphone, the local network or Automation; the bundle carries all
three.

## Develop

```sh
cargo test --locked --workspace                      # unit, headless UI and tmux tests, every crate
cargo test --locked -p egui_term --lib               # the vendored terminal widget (outside the workspace)
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all
git config core.hooksPath .githooks                  # once: the pre-commit hook runs the four above
```

CI runs the same four on Linux and on macOS, plus `cargo deny` and the
web page's browser test. Further suites, not in the hook:

```sh
(cd client && swift test)                            # the Swift client's packages (the hook runs this alone for a client-only commit)
(cd client && scripts/sim.sh run)                    # the visionOS app on the simulator (see client/README.md)
./scripts/test-times.sh                              # every test timed serially; fails past the 5 s per-test budget
cargo deny check                                     # licences and advisories (cargo install --locked cargo-deny)
cargo test --test live -- --ignored --nocapture      # one cheap claude, codex and Ghostty run each (spends money)
cargo test --test gate -- --ignored --nocapture      # the Milestone 1 gate items that need real agents
(cd tests/browser && npm ci && npx playwright install chromium)   # once, then:
cargo test --locked --test remote -- --ignored the_page_works_in_a_real_browser --nocapture
```

The test budget is no test over 5 s and the workspace under two minutes
locally. The slowest tests hold still on purpose (windows in which
nothing may happen). Measure on a quiet machine: another checkout
running its tests makes every file operation wait behind its device
flushes.

Working in this repo is described in `CLAUDE.md` (layering, hard rules,
how to add a feature) and `docs/live-app.md` (the running app and the
headset). The sections below are the reference: configuring a project,
releases, the dev-aid environment variables, the keys, the data
directory, and the source layout.

## Documentation

| Document | What it holds |
| --- | --- |
| `docs/design.md` | The spec: durable store, trust boundary, milestones and their status |
| `docs/lessons.md` | Why the architecture is shaped this way |
| `docs/live-app.md` | Working on the running app and the headset: relaunching, releases, test instances from ssh, throwaway hosts, lessons |
| `docs/dispatch.md` | Dispatch's design and the pipeline file reference |
| `docs/dispatch-pipeline-guide.md` | Writing a pipeline file, step by step, with `pipelines/examples/` |
| `docs/dispatch-agent-guide.md` | The command-line guide for agents that take tickets |
| `docs/remote-client.md` | The remote port, the web page and the visionOS and iPadOS client |
| `client/README.md` | Building and driving the Swift client |
| `spikes/*/README.md` | A question and its answer for each risky mechanism (`scripts/spikes.sh` lists them) |
| `CHANGELOG.md` | Every released user-visible change, also shown in the app under "What's new" |

## Configuring a project

A project can declare its commands and services in
`<root>/.switchboard/project.json`, so an agent working in the project
can set them up for you:

```json
{
  "version": 1,
  "commands": [
    { "name": "rebundle", "command": "./scripts/bundle.sh" },
    { "name": "lint", "command": "cargo clippy", "cwd": "crates/app", "env": ["RUSTFLAGS"] },
    { "name": "report", "command": "make report", "output": ["out/report.pdf", "out/*.md"] }
  ],
  "services": [
    { "name": "web", "command": "npm run dev", "autostart": true }
  ],
  "show": ["manager", "orchard-backend"]
}
```

`show` lists folders under the root that the file side lists even when
the root's `.gitignore` hides them, such as sub-repositories checked out
inside a workspace directory. Each is walked as its own tree: its own
`.gitignore` applies, the root's does not. Entries must be relative
paths without `..`; others are skipped with a warning.

Names are 1 to 64 characters and unique across both lists; `cwd` is
relative to the project root and may not use `..`; `env` lists the
variable names the command expects (values come from the project's
environment, never from this file); `output` is a glob pattern or a
list of them, relative to the command's directory, naming the files a
run produces: those written during the run are listed on the command's
card and page afterwards, with a Markdown or PDF file shown in place.
An entry with an unknown field or
a bad value is skipped with a warning that names it; the rest still
load. The file is limited to 64 KiB and must not be a symlink.

Nothing in the file runs until you approve the entry in the Run tab,
where you see the command, its directory, and the variables it asks
for. Any change to an entry drops its approval; `autostart` is honored
only for approved services. The board's Config button opens the file
for editing, with the options listed beside it and the parse result shown
as you type; Save is the only time Switchboard writes into
`.switchboard/`.

## Releases and updates

```sh
./scripts/bundle.sh          # installs ~/Applications/Switchboard.app
./scripts/bump.sh minor      # the next version into Cargo.toml, Cargo.lock and CHANGELOG.md, folding changelog.d/
./scripts/release.sh         # publishes the committed version as a GitHub release (--dry-run: build and zip only)
./scripts/icon.sh            # regenerates the icons from assets/Switchboard.svg and assets/vision/*.svg
```

The bundle carries the binaries side by side in `Contents/MacOS`:
`switchboard`, `switchboard-hook` and `switchboard-item` (which the app
locates next to its own executable; a standing agent is taught and
allowed the latter only when it is there), `switchboard-env` and
`switchboard-ask` (which Dispatch locates next to its own),
`switchboard-mcp` (the MCP server an agent session runs) and
`dispatch`. Every agent session has `switchboard-item`,
`switchboard-ask`, `switchboard-env` and `dispatch` on its `PATH`,
through the `bin/` directory below; your shells, commands and services
do not. Raising a Ghostty
window needs Accessibility, and macOS ties that grant to the code
signature, and the Keychain ties its per-item "always allow" to the
signer's Team ID. The script signs with `CODESIGN_IDENTITY`, else the
first "Developer ID Application" identity (has a Team ID, so Keychain
items stay allowed across rebuilds), else a "Switchboard Dev" or "Prompt
Box Dev" certificate from Keychain Access (keeps the Accessibility grant,
but the Keychain asks for its items again after each build), else ad-hoc
(the grant is reset each rebuild). A signed build uses the hardened
runtime with `assets/Switchboard.entitlements` (Apple Events and the
microphone), which notarization requires, so a local bundle runs under
the same rules as a release. The bundle's `Info.plist` gives macOS
the usage text for Automation (System Events), the microphone and the
Local Network, and names the `_switchboard._tcp` Bonjour service; a bare
`cargo run` binary has no `Info.plist` and so carries none of that text.
`scripts/icon.sh` renders the SVG with AppKit into
`assets/Switchboard.icns` for Finder and `assets/icon-256.rgba`, which
`src/main.rs` embeds for the Dock, and the three layers of the visionOS
icon (`assets/vision/*.svg`, the same drawing split for the headset's
parallax and circular mask) into the client's asset catalog.

Releases are numbered by [semantic versioning](https://semver.org) and
listed in `CHANGELOG.md`; the version in `Cargo.toml` is the one source,
and it reaches the binary (`env!("CARGO_PKG_VERSION")`, shown in
Settings → System & updates), the bundle's `Info.plist` and the host's
`/info` reply (the headset shows it beside each host). A release is
three steps, the last of which runs on GitHub:

```sh
./scripts/bump.sh minor          # or patch, major, or X.Y.Z: Cargo.toml, Cargo.lock, changelog.d/ into CHANGELOG.md
git commit -am "Release 0.3.0"   # after a look at the diff; lands on main through a pull request
gh workflow run release          # once that is on main: builds, signs, notarizes, tags v0.3.0, publishes
```

Every user-visible change adds a fragment, `changelog.d/<branch>.md`,
as it lands (format in `changelog.d/README.md`), so concurrent branches
never edit the same lines of `CHANGELOG.md`; the bump folds the
fragments into the new version's section and removes them. `main` takes
pull requests only (a repository ruleset), so the bump commit is a pull
request like any other, and merging it publishes nothing. The "Release"
workflow (`.github/workflows/release.yml`) is run by hand, from `main`
only, and waits for the owner's approval of the `release` environment,
which holds the signing identity and the notarization key; it then runs
`scripts/release.sh` exactly as a Mac would. That script builds the
bundle through `bundle.sh` into a staging directory, zips it with
`ditto` (a plain `zip` would lose the signature), has Apple notarize
the zip and staples the ticket to the bundle, writes the zip's SHA-256
as a file of its own, tags the commit `v<version>` and attaches both to
a GitHub release whose notes are the changelog's section. It refuses a
dirty tree, a version without a changelog section, and a tag that
exists. The workflow's `dry_run` input stops before the tag and leaves
the zip as a workflow artifact.

A running Switchboard checks the repository's latest release
(`core::updates`, the `adapters::updates::GitHubReleases` source over
`ureq`) thirty seconds after launch and once a day, unless Settings → System & updates → "Check
for updates automatically" is off; then only "Check for updates" looks. A newer version
is a notice and an "Update" item on the rail: the click downloads the
zip to `$TMPDIR/switchboard-update`, checks it against the published
SHA-256, unpacks it with `ditto`, verifies the bundle's signature with
`codesign` and requires its Team ID to equal the running app's (so the
Accessibility and Keychain grants keyed on the signature survive), and
then offers "Restart to update": a helper script waits for the process
to exit, moves the old bundle to `.Switchboard.app.previous` beside it,
copies the new one in and relaunches it, putting the old one back if the
copy fails (its output is in `$TMPDIR/switchboard-update/swap.log`). A
bare `cargo run` binary, an unsigned bundle or one outside a writable
directory refuses to install and says so. A pre-release tag or one that
does not parse is never offered.

Settings → System & updates → "What's new" opens the changelog the binary was built with
(`core::changelog`), from the running version down. While a newer
release is on offer, its notes come first, marked not installed, read
from the release body with the install footer dropped; the sections
between the running version and that one appear after the update.

## Dev aids

- `SWITCHBOARD_DATA_DIR=<dir>`: use another data directory (keep the path
  short; the wake socket path has a 104-byte limit). The app sets it in
  every pane it spawns, so `switchboard-env` in a shell asks the
  instance that launched it.
- `SWITCHBOARD_RECORD_TOKEN`: set by the app in the pane it starts
  (not in a window or split opened by hand), beside
  `SWITCHBOARD_RECORD_ID`, and new at every spawn. `switchboard-env
  exec` sends it with `env.resolve`; the record keeps only its SHA-256.
  To try `switchboard-env` by hand, run it in a shell the app launched,
  after `env-setup unlock` (or Settings → Connections → Unlock environment
  setup) for the setup commands. `switchboard-ask` sends it too, with
  `session.ask`; `switchboard-ask "a question"` in a shell the app
  launched marks that shell's card as waiting on you, and
  `switchboard-ask --clear` takes the mark off. A Claude Code session
  may add `--confirm`, `--choice "<option>"` (once per option) or
  `--text`; the owner answers on the card, and the answer comes back
  as the session's next prompt, `Owner answered "<question>": <answer>`,
  once its turn has ended.
- `SWITCHBOARD_TMUX_SOCKET=<name or path>`: use another tmux socket. A
  value containing `/` is a socket path (`tmux -S`), a relative one taken
  from the directory the app was launched in, 103 bytes at most on macOS
  once absolute; anything else is a name under tmux's default directory
  (`-L`).
- `SWITCHBOARD_REMOTE_PORT=<port>`: bind the remote port there instead
  of the port in `identity.json`, so two instances can run on one
  machine; `0` picks a free one. The port answers `/api/v1/info` to
  anyone and every other read to a paired device; pair one from the
  Settings → Connections → Remote devices dialog, and read with the token it
  was given (`curl --insecure` trusts any certificate; a real client
  pins the key hash the dialog shows):
  `curl -sk -H "Authorization: Bearer <token>" https://127.0.0.1:43187/api/v1/waiting`.
  The Swift client's command-line browser does the pinned version:
  `client/README.md`; the dialog's "Copy invite" puts the QR code's
  text, the page's URL with the code and key in its fragment, on the
  clipboard, so `switchboard-remote pair "$(pbpaste)"` pairs it, and
  opening it in a browser loads the port's web page (`web/`), which
  pairs into a cookie. Script lines `remote-listen lan <port>` and
  `pairing <code>` put an instance on the network with a window open;
  `pairing-agent <code>` opens a control window for an agent.
- `SWITCHBOARD_MCP_DIR=<dir>`: where `switchboard-mcp` keeps the hosts
  it is paired with (default `~/.config/switchboard-mcp`, mode 0700):
  `hosts.json` (mode 0600; each host's name, addresses, server id,
  pinned key hash, scope, when it paired, whether it needs pairing
  again, and its bearer token in plain text, which any process of this
  user can read). `switchboard-mcp` is an MCP server an agent session
  runs as a stdio child (`claude mcp add switchboard -- <path>/switchboard-mcp`);
  it reads and drives paired hosts through their remote port. Pair it
  with a host by opening a control pairing window there with Agent
  ticked, then `switchboard-mcp pair <name> --address <host:port>
  --spki <key> --code <code>`; `switchboard-mcp hosts` lists the paired
  hosts and `switchboard-mcp forget <name>` drops one. When an address
  other than the first listed one answers a tool call, it moves to the
  front of the host's `addresses`. When no address answers and one was
  refused with "No route to host", which is how macOS refuses a program
  the local network, a `switchboard-mcp` on macOS inside a Switchboard
  pane runs `/usr/bin/nc -z` on it as a control and tells the app on
  `control.sock` with the pane's launch token (`session.lan-refused`),
  both at most once a minute; the tool's result is the same either way.
  Anywhere else it does neither. A
  Codex session reports nothing, since Codex does not pass the pane's
  variables to its MCP children.
- `DISPATCH_DATA_DIR=<dir>`: where the Dispatch page looks for
  `dispatch.sock` and where its console opens (the `dispatch` binary
  reads the same variable). Tickets' trees go under
  `~/.dispatch/worktrees` regardless, or wherever `dispatch worktrees
  <path>` (also on the Dispatch page) points; the setting is
  `<dir>/settings.json`. `<dir>/events.jsonl` is the event log
  `dispatch events` and `wait` read, and `<dir>/runner.json` the
  runner's status after its last pass, which `dispatch health` reads.
  `<dir>/clones/<name>/` (mode 0700) is a repository's first clone in
  progress (`job.json`, the staging `repo/`, git's `exit` and `stderr`),
  a status directory, not a record; it is removed once the clone is
  moved to `<dir>/repos/<name>`, which then holds
  `.git/dispatch-cloned`.
  `<dir>/lock` is the writer lock, with a line naming its holder, and
  `<dir>/tickets/<id>/closing.lock` is held by whichever `dispatch` is
  finishing that ticket's close; both are lock files, not records.
  `<dir>/tickets/<id>/<stage>/<n>/<context>/<name>/` (mode 0700) holds a
  stage's evidence files; a human gate's takes files by hand or from
  `dispatch evidence add` while the gate is open, and a code review's
  holds one `r<n>/` per fix pass. It is removed `evidence_keep_days` after the
  ticket closes, or at close with `--drop-evidence`.
  `<dir>/tickets/<id>/after/<park|close>-<ms>/command.log` is the
  output of a pipeline's `[after]` command, one directory per run.
  `<dir>/tickets/<id>/usage.json` caches the token counts, model names
  and timestamps read from the ticket's sessions' transcripts, never
  their content, so `report` and the Usage tab keep them after Claude
  Code deletes the transcripts.
  `<dir>/projects/<project>/supervisor/` holds a project's supervisor
  files: `seed.md`, the prompt its session starts from, `handoff.md`,
  which the session keeps, and `handoff.<stamp>.md`, each earlier
  hand-off kept when a fresh session replaced it. The supervisor works
  in `supervisor-<project>` under the worktrees root. The project's
  record `<dir>/projects/<project>.json` keeps the supervisor's sessions
  and, in `supervision.refusals`, the last 20 commands it was refused
  for want of a `may` capability, and in `supervision.asks` the
  owner-channel messages an agent sent the supervisor: at most 20 queued
  for the runner to type into its pane, then `typed`, `delivered`,
  `dropped` or `withdrawn`. A message's text is cleared when it settles
  (the last three), and a settled one is kept seven days.
  The overview's Start runs `dispatch run` as the app's `runner`
  service in that directory, and the runner reaches this app through its
  own `SWITCHBOARD_DATA_DIR`, so a dev instance should point
  `DISPATCH_DATA_DIR` at a throwaway directory before Start. A `cargo
  run` finds a runner to start only once `cargo build -p dispatch` has
  put `dispatch` beside the app binary; otherwise Start is refused.
- `SWITCHBOARD_SCRIPT=<file>`: run actions at startup, one per line, so
  the app can be put into a known state without clicking. A name, path
  or value with spaces goes in double quotes (`new-working-set
  "Seasonal prices"`): a word that starts with `"` runs to the next `"`
  followed by a space or the line's end, with no escape, and any other
  `"` is an ordinary character. A line's free-text tail (`send`'s text,
  `new-service`'s command, `review-object`, `review-file`,
  `show-message` and the `item-*` texts) keeps its quotes as typed. See
  `src/script.rs` for the lines (`add-project`, `new-shell`, `new-claude`,
  `new-codex`, `new-service`, `show-board`, `show-session`, `show-document`,
  `show-file`, `files`, `side-position`, `terminal`, `select-file`,
  `window-size <w> <h>` (the main window's outer size in points, title
  bar included, fitted to the display; for this run only, and the run
  saves no main window frame),
  `screenshot <file>` (an absolute path, quoted if it has spaces; one per
  script; refused under a `.claude` or `.switchboard` folder or with no
  parent folder. Writes a PNG of the main window's own rendered pixels,
  with no title bar or shadow, unlike `screencapture -l`, and needs no
  screen or Screen Recording grant, so it works with the screen locked.
  Taken about 3 s after the first frame, so after every script line, but
  not after slower work those lines started. Success is the stderr line
  `screenshot written to <path> (<w>x<h>)`; a failure, such as no
  picture within 10 s, says so and leaves any older file at the path
  untouched),
  `set-env`, `set-secret`, `dotenv`, `environment`, `config`,
  `env-setup unlock|lock`, `restart-tmux-server` (the confirmation),
  `restart-tmux-server confirm` (restarts the server and waits for the old
  one to exit), `restart-tmux-server unlock|lock` (the control port's
  `host.restart` window), `pairing <code>|close`, `pairing-agent <code>`, `remote-devices`, `paired-hosts`,
  `remote-listen lan|loopback <port>`,
  `send`, `interrupt`, `return`, `kill`, `remove`, `approve`, `revoke`, `side`,
  `switchboard`, `working-set`, `new-working-set`, `clone-working-set`,
  `rename-working-set`, `delete-working-set`, `new-recent-set`,
  `set-hours`, `running-only`, `card-scale`, `dismiss-from-set`, `show-unattended`,
  `show-kind`, `add-to-working-set`,
  `add-file-to-working-set`, `add-document-to-working-set [set]` (the
  set's active document card, onto the named set or the first),
  `set-layout grid|carousel [set]` (the set on screen, or the first,
  when no set is named), `carousel-pane-document left|right <project>
  <relative path>` and `carousel-pane-edited left|right` (the shown
  card's pane on the set on screen, or the first, opened with that),
  `session-pane-document <session> left|right <project> <relative path>`
  and `session-pane-edited <session> left|right` (that session view's
  own pane opened with that),
  `carousel-pane-tickets left|right <project>` and
  `session-pane-tickets <session> left|right <project>` (the same, with
  the tickets of this Mac's Dispatch project of that name),
  `pane-ticket <project> <ticket id>` (the ticket that project's panes
  show, as a click in their list),
  `activate-card <session>` (that session becomes the shown card),
  `place-file-card <set> <project> <path> <left> <top> <width> <height>`
  (a file's card on the set, added if it is not there, at that rect in
  grid units; an error when the rect is taken),
  `set-pane-widths <set> <left> <right>` (the set's carousel pane
  widths, in thousandths of the view's width, kept to 0 to 1000),
  `arrange`, `show-message`, `clone-session`,
  `discard-to`, `undo-discard`, `review-plan`, `show-review`,
  `show-dispatch`, `dispatch-runner-start`, `dispatch-runner-stop`, `dispatch-runner-restart`,
  `show-ticket`, `close-ticket`, `ticket-tab` (`<id>` and one of
  `timeline`, `issue`, `plan`, `notes`, `review`, `changes`, `usage`), `ticket-diff`,
  `review-file`, `review-continue`, `review-object`, `review-finalize`, `show-artifact`,
  `pop-out`, `close-pop-out`, `files-root`, `zoom`, `place-pop-out`,
  `place-card`, `new-workspace`, `workspace`, `workspace-global`,
  `move-project`, `move-working-set`, `controller`,
  `open-terminal`, `update-check on|off`, `lan-refused <host:port>
  reached|failed` (a refused connect as `switchboard-mcp` reports it),
  `dismiss-lan-notice` (the local network notice's toast, for this run;
  Settings keeps the finding),
  `prompt-box`, `prompt-ai-row <session> on|off` (the session's Prompt
  Box shows or hides its AI row, as More's "Ask the AI" does),
  `prompt-toast <session>` (the session's Prompt Box runs Copy, which
  raises a toast: "Nothing to copy" on an empty prompt, else "Copied"
  with the prompt on the clipboard), `theme`, `sleep`,
  `standing-schedules` (open the scheduled messages board),
  `standing-new <name> [claude|codex] [remote-control]`,
  `standing-restart <name>`, `standing-remote-control <name> on|off`
  (the agent asks for Remote Control from its next launch),
  `item-open <agent> <title> | <word>=<consequence> ...` (an item on a
  standing agent's board, a to-do when no option is given, saved as
  `switchboard-item open` would save it), `add-items-to-working-set
  <agent> [set]`, `item-other <agent> <key> <text>` ("other" chosen on
  an items card row with its text filled in), `item-message <agent>
  <text>` (the items card's message box, `\n` for a line break),
  `item-detail <agent> <key> <text>` (the agent amends the item's
  detail, `\n` for a line break), `item-done <agent> <key> [note]` (the
  agent closes it), `item-unfold <agent> <key>` (the row's detail and
  history open on the card, nothing marked seen), `item-closed <agent>`
  (the card's closed list shown)).
- `SWITCHBOARD_CONTROLLER=<device>`: the nunchuk's serial port (default: the
  `/dev/cu.usbmodem*` whose USB product name is Feather or MagTag, waited
  for if absent; no other board is ever opened, since a port that never answers
  blocks the process in the kernel at exit).
- `SWITCHBOARD_TMUX=<path>`: tmux binary to use.
- `RUST_LOG=switchboard=debug`: verbose logging, on stderr and in the
  log file alike. A filter broader than the default also puts
  dependencies' debug and trace lines in the file, which nobody has
  checked for what they carry.
- `SWITCHBOARD_LOG_FILE=<path>`: write the log file there instead (see
  "The log file" under Data directory; the backup is `<name>.1.<ext>`).
- `SWITCHBOARD_BROWSER_SHOTS=<dir>`: makes `tests/browser/page.mjs` (the
  ignored `the_page_works_in_a_real_browser`) save pictures of the items
  board it unfolds, at 390 and 1280 px wide (`items-board-390.png`,
  `items-board-1280.png`), into that directory. Unset, it saves none.

## Keys

Every binding in the main window, the pop-out windows and the
carousel:

- Anywhere: Cmd+K the quick-switcher, Cmd+0 the switchboard, Cmd+1..9
  a project's board, Esc back (once nothing has focus; in a rename
  field Esc cancels the rename), Cmd+=, Cmd++ and Cmd+- zoom.
- In the main window, Cmd+, opens Settings.
- Board and session: Cmd+B Files, Cmd+R Run, Cmd+N Notes (session
  only).
- Session: Cmd+Shift+P its own window, Cmd+. Escape to the agent,
  Cmd+T the raw pane, Cmd+Shift+H the left pane and Cmd+Shift+L the
  right pane (also the two toggles at the ends of the header's first
  row; no other carousel key); in the message box Enter or Cmd+Enter
  sends and Shift+Enter is a new line.
- Session window: Cmd+W closes it, Cmd+., Cmd+T, Cmd+Shift+H,
  Cmd+Shift+L and Cmd+B, Cmd+R, Cmd+N as in the main window.
- Working set grid, with nothing focused: H, J, K, L or the arrows move
  the selection, I or Enter the card's "Send a line" field, O opens the
  card, V listens into it.
- Working set carousel: previous card H or Left (nothing focused) and
  Cmd+[ (anywhere, a text field or terminal focused too); next card L
  or Right and Cmd+]; left pane Cmd+Shift+H; right pane Cmd+Shift+L
  (also the two toggles at the ends of the strip);
  next card waiting Y and Cmd+Shift+Y; I or Enter the shown card's
  message box, O and V as on the grid. J, K, Up and Down do nothing.
  Moving between cards re-attaches the shown session's terminal, as
  moving between session views does. The table is `CAROUSEL_KEYS` in
  `src/ui/mod.rs`.
- Dialogs: Escape closes, Enter confirms (Cmd+Enter in the plan review
  dialog).

## Data directory

Data lives in `~/Library/Application Support/Switchboard/`: one JSON file
per project under `projects/` (with a `.bak` of the previous version;
approvals of defined commands live inside these records),
`launch.log` (what the last launch loaded and chose for the main
window's frame, for a launch with no terminal to log to),
`operations.log` and `control.sock` (the control port: every command
another process sent, its reply, and the socket it came in on; see
`docs/dispatch.md`; its `host.restart` restarts the tmux server only
within five minutes of the owner choosing Allow from the control port in
the Restart tmux server confirmation, and once),
`identity.json` (the remote port's identity: the server id, its display
name, the self-signed certificate and its key hash, and whether the
port listens on the local network and on which port; the certificate's
private key is in the Keychain) and `devices.json` (the devices paired
with this host: name, scope, when paired and last seen, and the SHA-256
of each bearer token, never the token; see `docs/remote-client.md`),
`paired-hosts.json` (the hosts this Mac paired with as a read device,
for ticket waits on them: id, name, addresses, scope, and whether the
pairing broke; each pairing's token and the key it is pinned to are one
Keychain item, `remote-host-token:<token_id>`, never in the file),
`settings.json` (theme, the active workspace, editor, global variables, file
side shown next to sessions and its tab, the directory each project's
file side starts at when narrowed, the screen to reopen on, the
Prompt Box switch and its trigger word, model, captions, the screen
its caption bar and preview panel appear on, whether updates are
checked for on a schedule and when the last check was answered with the
`ETag` and the release it described, the sessions open in
windows of their own and where each window sits, where the main
window sits, the zoom of each display, the workflow round cap and the
user's workflow definitions, and the environment sets: each set's
variables, which of them are secret, and its AWS method),
`views.json` (schema v13: the workspaces, and the working sets: each
one's name, workspace, which sessions, files, items cards and active
document card are on it, the file that active document card follows
(kept while the card is off), and where each card sits on its grid;
whether it is drawn as a grid or a carousel, the card the carousel
shows, each card's two side panes (open or closed, and what each
shows: a document, another session, the shown session's edited files,
a standing agent's items or a Dispatch project's tickets, by the paired
host's id and the project's name alone, and for a document the line a
link named) and the two bars' places as thousandths of the view's width;
each session view's own two side panes, kept apart from any set's, and
one pair of bar places for every session view,
with a `.bak`; a set made in the global
workspace, "Everywhere", is in no real workspace and may hold cards
from all of them; a rule set stores its rule, such as "active in the
last 24 hours", with its filters (whether it hides Dispatch's
unattended sessions, and which session kinds it hides), the sessions
dismissed from it, whether it shows only running sessions, and its
card size instead of cards),
the
`tmux.conf`, `claude-hooks.json` (passed to Claude Code
with `--settings`; besides the hooks it turns off the auto mode setup,
see below), `events.log` (the hook event log; a
`UserPromptSubmit` line carries `injected`, never the prompt; a `Stop`
line carries `tasks` and `crons`, kinds and schedules only; a
`SessionStart` line carries `source`, what began it; a tool call's line
carries `shown`, the ids of the owed lines shown beside its result),
`bin/<hash>/` (scripts that run `switchboard-item`, `switchboard-ask`,
`switchboard-env` and `dispatch` from the install the hash names,
rewritten at every start and put first on the `PATH` agent sessions are
given),
`owed/` (at most one file per Claude Code standing agent: the ticket
event and due lines it has not been told yet, a wait's `--then` text among them
and unmasked, for the hook helper to show at its next tool call; removed
once claimed or withdrawn), `crons/` (one file per Claude Code session: a hash of each cron prompt
the last `Stop` listed, never the text; removed when the session starts
or ends, and swept after a day),
`wake.sock`, and
`scrollback/` (one `<host>-r<n>.vt` per run of a command or service,
the last 20 runs kept), `renders/` (first pages of PDFs shown on cards,
rasterized by Quick Look), `workflows/<run>/round-<n>/` (copies of
the plan, feedback, and response at the end of each review round), and
`standing/<name>/` (a standing agent's directory: its `CLAUDE.md` or
`AGENTS.md`, Switchboard's base text above a marker line and the owner's
instructions below it, with a `.bak` of the last save or of the
base text's rewrite at a Restart; and the
`notes.md`, `ledger.md` and `handoff.md` the agent keeps, which
Switchboard never reads; removing the agent leaves the directory), and
`standing-items/<name>.json` (a standing agent's items, by its
lower-case name, with a `.bak` of the last save: what waits on the owner
or on a time, an event or a Dispatch ticket (with the line a ticket
wait or a due time fired with and when the agent was told), each with its history and an optional long
detail of up to 16,000 characters, and the Dispatch projects the agent
subscribes to with every decision found there and when it was told,
written only through `switchboard-item`'s calls, a tap on the board, a
ticket wait or a due time firing, a subscribed project's decisions and the owner opening an amended item on the card, which records how much of
its history they have seen; done and dropped
items stay in it; removing the agent keeps it, and an agent
made again under the name finds it). Sessions run
on a private tmux server (`tmux -L switchboard`), never on your default
one. The server outlives the app; a server left from an earlier run
may have lost local network access for the programs under it (macOS
charges it to the app that started the server), so the app says so at
start, with what restarting the server would end and a button that opens
the restart's confirmation. Nothing is written into a project directory except what the Config
editor saves on your click. Secret values live in the login Keychain,
never in these files, under the accounts `global/<VAR>`,
`project/<id>/<VAR>` and `set/<name>/<VAR>` (an environment set's), and
`remote-key:<server id>` (the remote port's private key, as PEM; one
that is there but cannot be used is kept, with every pairing, until you
make a new identity in the Remote devices dialog).

### Claude Code's auto mode setup offer

Claude Code can end a turn with "Teach auto mode about your
environment?", a menu with Yes highlighted. A line typed into it is
lost and its Enter accepts the offer. `claude-hooks.json` carries
`"skillOverrides": {"auto-mode-setup": "off"}`, which turns the offer
and the `/auto-mode-setup` command off for every session the app
launches or resumes from now on; a pane already running may not pick
it up. For sessions started outside the app, or to be sure of running
ones, add the same `skillOverrides` entry to the account's
`~/.claude/settings.json` yourself, or pick "Don't show again" in the
offer (which keeps the command). `"disableAutoMode": "disable"` there
removes auto mode altogether. The app never writes that file. To run
`/auto-mode-setup` on purpose, run it from a terminal.

Should the dialog show anyway, the app reads a Claude Code pane before
it types into it and types nothing, neither text nor Enter, while the
dialog is there: a send is refused naming it, a queued answer, held
items or a ticket line waits until it is gone, and a plan review round
fails at once by name. Cancel it in the pane with Esc.

### The log file

Every line the app logs to stderr (`RUST_LOG`, else `switchboard=info`)
is also appended to a file, since an app started from Finder, the Dock
or a login item has stderr on `/dev/null`. Settings → System & updates → Reveal log shows
it in Finder. Where it goes, decided once at startup:

| `SWITCHBOARD_DATA_DIR` | Binary | File |
| --- | --- | --- |
| unset | either | `~/Library/Logs/Switchboard/Switchboard.log` (Console lists it) |
| not the default directory | either | `<data dir>/Switchboard.log` |
| the default directory | in a `.app` bundle | `~/Library/Logs/Switchboard/Switchboard.log` |
| the default directory | bare (`cargo run`) | `<data dir>/Switchboard.log`, not the installed app's log |

`SWITCHBOARD_LOG_FILE` overrides all of these. Every pane carries
`SWITCHBOARD_DATA_DIR`, which is why the default directory alone does
not mean the installed app. Each line is `[<UTC>Z LEVEL target]
message`, cut at 64 KiB. At 10 MB the file moves to `Switchboard.1.log`
(replacing the older one) and a new one starts, so it never holds more
than 20 MB. Mode 0600. Lines carry names, ids, paths and error text,
never a secret value; a find's query, a script line and a `list-panes`
line are left out. A `views.json`, `settings.json`, `devices.json` or
`identity.json` that does not parse is logged with the parser's message,
which can quote a string from it. A file that cannot be opened leaves
the app logging to stderr only, and says so there.

## Layout

```
src/main.rs              launcher: wires real adapters, opens the window
src/bin/switchboard-hook.rs  helper Claude Code hooks call (std only); reports a prompt as injected (a notification, a reminder, a hand-back, a ticket event's line) by its start, never logging the text; at a finished or failed tool call of the main thread claims the agent's offer in `owed/` by rename and prints it as `additionalContext`, the one thing it ever prints
src/bin/switchboard-env.rs   runs one child with a session's environment sets, resolved over the control port with its launch token; the sets' setup commands (std and the wire crate only)
src/bin/switchboard-item.rs  a standing agent's items: open a question with option words or a to-do (`open`, `sub` for a child), with a long detail read from `--detail-file`, record the owner's typed answer, say what an item waits on (a time, which fires once, a note of an event, or a Dispatch ticket with `--on-ticket` and `--for`, on this Mac or on a paired one with `--host`) and what follows, amend, close, annotate and list them (open, due, closed or searched, and `--waits` for ticket waits), `subscribe` to a Dispatch project's decisions, `show` one with its history and `export` them all, over the control port with its launch token; prints the key, a one-line refusal, a list, an item or an export, every read masked by the app, says when an older app dropped a detail, and reruns an arm or a subscription on a paired host while it is being read (std and the wire crate only)
src/bin/switchboard-ask.rs   marks the session it runs in as asking the owner a one-line question, or a confirm, a choice or a line of text whose answer comes back as its next prompt, or clears it, over the control port with its launch token (std and the wire crate only)
src/lib.rs               module tree and the layering rules
src/core/
  model.rs               durable data model (Project, SessionRecord, ResumeHandle, CardState)
  action.rs              AppAction, Effect, Clock, AppCore::dispatch, read model for the UI
  reconcile.rs           StoreLoaded / HostListed: card states, autostart services, spawn specs; the tmux server restart, what it ends (`restart_cost`, which the local network dialog's counts read too) and its refusal
  sessions.rs            launch, idempotent return, resume preflight, Codex serialization
  standing.rs            standing agents: a record per `<data dir>/standing/<name>/`, Restart as a fresh launch there after the base text is brought up to date, the launch prompt owed to each new session and released by its `SessionStart` or the trust answer (Codex's on its command line), the stale marker, the Remote Control request (`--remote-control=<name>` at each launch of a Claude Code agent) and its chip (`standing_remote_control`), `standing.*` on the control port; a Claude Code agent's turn state, so a wake answered `NO_UPDATE` is silent, its run, and the held list time (`listed_at`); the base text names a ticket event's line as such a wake
  schedules.rs           standing agent schedules, recurrence and delivery after the workspace save
  items.rs               a standing agent's items: the record (`ItemStore`, `ITEMS_SCHEMA_VERSION`), one pure rule per `switchboard-item` call (keys that only go up, a child needs an open parent, no close over an open child, one answer, a wait needs a time, an event or a ticket), a Send of several answers, answers in the owner's own words (`tap_own`, `typed_own`) and a message, recorded in one save before it is typed, held until the agent is between turns and joined with a later Send (`HeldSend`), and refused whole when one part cannot go (`item_send`, `item_send_blocked`, `item_tap_gate`, `item_agent_gate`, `typed_batch`, `SEND_MAX`), the board's groups and "other" choice (`item_board`), the closed list (`closed_items`), the card's history lines (`card_history`), the amended mark and its seen count (`amended_since_seen`, `ItemSeen`), `amend` with its history line, the detail cut (`DETAIL_MAX`), the helper's reads rendered from masked views (`list_text`, `show_text`, `export_text`, `export_json`), the remote read fitted under the body cap (`fit_items_reply`, `ITEMS_BODY_BUDGET`: the oldest closed items left out and counted, then open ones shortened and marked), the `op` on `ItemsThen::Send`, through which a failed save answers the remote port's `standing.answer` (the action itself is in `core/control.rs`), the wire view
  grid.rs                Working Set placement: default card sizes, first free spot, overlap, minimum size, the card a step away, a rule set's card size at its scale and flowed layout
  controller.rs          the hand controller's meaning: the selected card per working set (on a carousel the shown card, saved on the set; steps along the strip), Z's radial menu, the session C holds open
  carousel.rs            the side panes of a working set's carousel and of a session view (`PaneHolder`): the panes' and card's widths (`widths`, `MIN_PANE`, `MIN_CARD`, `BAR`; the right pane folds first), the panes' actions for either holder (a session already drawn refused), the measured width per holder, next waiting card in strip order, a file link into a document or empty pane at its line (`pane_for_link`), the edited files' diffs held per session and path
  definitions.rs         .switchboard/project.json entries -> records; hash-keyed approval
  dialog.rs              Claude Code's auto mode setup dialog in a pane's text (`shows_auto_mode_dialog`, `AUTO_MODE_DIALOG_TITLE`): its footer at the bottom or above a live input box, and one of its two screens' own strings in the block a column-0 rule opens
  env.rs                 environment resolution for a new session: global variables, opted-in .env files, the project's own; secrets by account name
  file_refs.rs           file paths in an agent's prose as links: finder, rewrite given which name a file, per-message cache; the files a conversation's tool calls wrote (`written_files`)
  events.rs              hook events -> record activity (matched by record id, ordered by time; a replaced conversation's late events ignored)
  workflow.rs            plan review runs: reviewer and planner rounds as a state machine over records
  control.rs             the control port's commands run quietly under an operation id; read models in the wire's shapes; `ready_for_prompt`, the one verdict `session.prompt` and a view's `prompt_refusal` share
  remote.rs              the remote port's state: the host's identity and paired devices as loaded, the pairing window with its code, scope, agent mark and failure counts per source address (three lock an address out until the window is reopened), a device's scope and revocation, and why the host's key cannot be used (`RemoteKeyProblem`) while it holds; `invite_url`, the page's URL with the code, key and id in its fragment that the QR carries
  paired_hosts.rs        the hosts this Mac paired with: the Paired hosts dialog's lookup and pairing, Remove and a broken pairing ending their waits, which host a wait names (`--host`, case ignored) and the read an arm needs (`READ_FRESH`, refused with a rerun until it lands), the follows kept to the armed waits, the subscriptions and the open tickets panes, the card's chips, each pairing's standing as Settings says it and the 10-minute notice (`HOST_SILENCE`)
  lan.rs                 whether programs under the tmux server may have lost local network access: a server that outlived its app, a refused connect `switchboard-mcp` reported (proven when `/usr/bin/nc` got through), the dialog's words with what a server restart would end and whether it offers one, and the update's warning; transient, never on a record
  updates.rs             the app's version and its update: the scheduled check, daily, with jitter (off when the setting says so), a newer release offered, downloaded on a click and installed on another; semantic versions, pre-releases never offered
  changelog.rs           the CHANGELOG.md this binary was built with, compiled in, as sections of titled groups; a found release's notes the same way with the release footer dropped; the sections at or below the running version
  ticket_pane.rs         the Dispatch tickets side pane: the tickets held per host, which one each pane shows, its attempts as groups with what is new, and the files read for them, a few at a time
  ticket_waits.rs        ticket waits: arming one on a ticket the runner lists on this host, or one a paired host has with `--host`, `told` carried over so a gate never fires twice, firing on a fresh status (`fires`: a pending decision, a stage, a park, a close, a ticket gone) with one save per agent, the one-line event the agent is handed (`owed.rs`), noted when typed so its injected echo clears the marks it set; `is_event_line`, the rule that tells the line by its prefix; `judge`, which reconciles the subscriptions in the same save; an item's due time fired at a host list, which ends a ticket wait beside it as that ends the due time (`fire_due`, `due_line`); the notice when the runner is silent for 30 s with a wait armed or a subscription here; `list --waits`
  decision_subs.rs       decision subscriptions: a standing agent told of each decision that waits in a Dispatch project here or on a paired host: whose a decision is (`decides`), the reconcile of a fresh read with the notices kept, the file to read and the line, subscribe and unsubscribe with their refusals, and the section `list` ends with
  owed.rs                lines owed to a standing agent, a ticket wait's, a due time's and a subscription's decision, a decision told in the same line as the wait on its ticket: `owed_lines`, `mark_owed` (the one place `sent` is set or cleared), several as one line within `BATCH_BYTES`, the offer the hook helper shows at the next tool call kept true after every action, its receipt, and the typing between turns after any answer or held line, never with the launch brief owed, the offer taken back first; a Codex agent's due lines alone, typed with no offer
  tickets.rs             Dispatch's tickets as the remote port says them: each ticket's summary with its standing worded as the Mac's page words it, its decisions, and alone its body, attempts and lanes (the checks log listed once, plan review round files found beside each review's copy as `PlanRound`s); one value for the port's fingerprint and its replies; and whether an attempt ran with grants (its checks, or a session that holds sets)
  revision.rs            the read-model fingerprints behind the remote port's revision: every exported view hashed with its time-derived fields held still, and the `changed`/`removed` diff between two passes (and a record's runs as the `runs` collection)
  diff.rs                a changed file's diff as held per ticket, lane and path, when a re-read is due, which unchanged runs fold
  dispatch.rs            Dispatch as the app shows it: the runner's last status as views, decisions answered as calls, a ticket's events and full view read once per change and its timeline, a project's supervisor chip, the console session; the stale-runner rule (an older build is restarted once no attempt is open, else named and offered Restart)
  window_fit.rs          a saved window frame fitted before a window is asked for it: to its display's visible frame and to 8192 device pixels a side; the first launch's frame from the primary display; the dev script's `window-size` request as a fitted frame
  tests.rs               state-transition tests for the core
src/ports/               traits: store, host, events, evidence (a picture off this Mac's disk, for the tickets pane), agent, opener, transcript, secrets, project_config, standing (a standing agent's directory: prepare, inspect, read and write its instructions, refresh their base text), items (a standing agent's items file: load, save), owed (`owed.rs`: a standing agent's offer file: offer, take back, drop a claim), round_files, artifacts, changes (a branch's commits and files over its base, one file's diff), controller, control (the operations log), dispatch (Dispatch's port), remote (the identity and paired-device files, and the Bonjour advertisement), paired_hosts (`paired_hosts.rs`: the hosts this Mac paired with as a read device, their file, and the link that looks one up, pairs, reads a ticket or a project's decisions and follows events), updates (the release source: the newest release, its bundle fetched and checked, the swap arranged)
src/adapters/
  store.rs               JSON store: atomic writes, .bak, flock
  updates.rs             GitHub Releases over `ureq`: the latest release parsed from the API by a conditional (`If-None-Match`), size-capped request that follows redirects only to two pinned hosts, the zip staged under `$TMPDIR/switchboard-update` and checked against its `.sha256` asset, unpacked with `ditto`, verified with `codesign` and pinned to the running app's Team ID; the swap helper that replaces the bundle after exit and relaunches, keeping the old one aside
  tmux.rs                tmux process host on the private socket; a multi-line send pasted, or typed with its line breaks as keys (`send_typed`, `typed_body`); the launch token and secrets removed from the session environment and kept out of the message log (`spawn_script`, `hide_env`)
  helpers.rs             the directory of helper commands on an agent session's `PATH` (`write_helper_dir`): one per install under <data dir>/bin/, a script per helper that `exec`s the binary beside the app's own
  hooks.rs               append-first event log + socket wake-up + hook settings JSON
  control.rs             the control port: operations.log (append-only, synced) and control.sock (one thread per connection, requests handed to the frame)
  remote.rs              the remote port: identity.json and devices.json, the certificate and its P-256 key, named rather than left to the library's default (`rcgen`), the pinned client a device uses, and the TLS listener (`rustls` on `aws-lc-rs`, one thread per connection, pools of 4 unauthenticated (3 per peer address, counted by a drop guard that frees the slot however the connection ends) and 12 paired, absolute deadlines before pairing (5 s handshake, 5 s head, 10 s body, enforced on each socket read beneath TLS) and the 30 s idle timeout after, every reply before pairing saying `Connection: close` and closing, per-address `/pair` and `/info` rate windows and, for other `/api/v1/` paths (600 a minute, the event stream aside), one per paired device whose live token the request carries (looked up among the hashes the frame publishes with `set_devices`) or else per address, over at most 256 of each, and the page's window, each 429 sent with `Retry-After` and counted for the frame's minute summary, the peer address on each request, requests handed to the frame 8 per pass, the page's files answered on the connection thread and the connection closed after each; a browser's `Cookie`, `Origin` and `Host` kept on the request, extra reply headers such as `Set-Cookie`, and `no-store` and `nosniff` on every JSON reply); a connection the frame accepts an upgrade on becomes a WebSocket subscriber (`tungstenite`, non-blocking, fed from a queue of 256, `resync_required` then the close on overflow); a subscriber's own text frames (`watch`, `unwatch`) and its end go to the frame as `SubscriberFrame`s; the request head read under an 8 KiB bound, a subscriber's inbound frame under 16 KiB
  paired_hosts.rs        paired-hosts.json (atomic write, a newer file never written over) and the link's threads: a lookup under no trust, a pairing pinned to the key the owner compared (token and pin in one Keychain item), one-shot reads of a ticket, the ticket list, a project's decisions or a file, and a pinned `/api/v1/events` WebSocket per followed host (30 s pings, dead after 75 s, backoff 1 s to 30 s) that reads the listing, each watched or shown ticket and those of a subscribed project with a decision pending on every event and reconnect
  web.rs                 the remote port's web page: the three files of `web/` built in by path and type, the content security policy and the headers every page file carries
  bonjour.rs             `_switchboard._tcp` through mDNSResponder (`DNSServiceRegister`) while the remote port is on the local network (macOS; a stub elsewhere): the display name with a short id suffix, TXT `v`, `name`, `id`; an advertisement equal to the one in force is not registered again
  dnssd.rs               the FFI to `dns_sd.h` (macOS only, the one module allowed `unsafe`): the TXT record in wire form and a worker thread that owns the `DNSServiceRef`, polls its socket, and deallocates it on withdraw and on drop
  dispatch.rs            the Dispatch port's client over <Dispatch data dir>/dispatch.sock, reconnecting after an error; the `dispatch` beside the app's binary; `build_on_disk`, the `dispatch` file a restart would run
  displays.rs            the attached displays with their backing scale (promptbox's screen list, `NSScreen` on macOS; empty elsewhere)
  dock.rs                Dock badge with the waiting-session count (macOS)
  controller.rs          the nunchuk over USB serial: a thread owns the port, reconnects, hands events over a channel
  files.rs               project file index: gitignore-aware scan, lazy children, fuzzy match; the existing file a path an agent typed names; `open_pinned`, the descriptor walk the remote port reads a pinned file through (no symlink followed, a FIFO refused, dotenv refused, the version from the inode, change time and size)
  git.rs                 branches, change counts, per-path status; finds repos one or two dirs down; a branch's commits and numstat over its base, one file's diff (`GitChanges`); a working copy against its branch point or the session's start, its counts and one file's diff, untracked files counted whole (`WorkingChanges`)
  diff.rs                one file's `git diff` read into numbered hunks, changed words marked with `similar`
  keychain.rs            secrets as generic-password items in the login Keychain (tests use a temp keychain)
  logfile.rs             the log file: where it goes (`choose`), the 10 MB file with one backup that reopens when moved or deleted (`RotatingFile`), the logger writing stderr and the file alike (`Tee`), `install` from `main`
  evidence.rs            the tickets pane's pictures: a regular file, never through a link, capped, read on a thread, with its pixel size from the header
  dotenv.rs              .env parser (opt-in per project) and .env.example names
  project_config.rs      reads and validates .switchboard/project.json (capped, no symlinks)
  standing.rs            standing agents' directories under <data dir>/standing/: the instructions file written through the store's atomic path (capped, no symlinks, only a direct child of the root), its base text rewritten above the marker on Restart with the owner's bytes kept, its hash, and `handoff.md`'s modified time
  items.rs               standing agents' items files under <data dir>/standing-items/: one per lower-case name, written through the store's atomic path with a `.bak`, read falling back to it, a newer version never written over, no symlinks, only a direct child of the root
  owed.rs                standing agents' offer files under <data dir>/owed/, 0600 in a 0700 directory: written only while no claim (`.taken`) stands, taken back before their lines are typed
  round_files.rs         round files on disk: a workflow's probed, snapshotted into the data dir and deleted; the names in a directory listed, which finds a ticket's plan review rounds
  codex_status.rs        live OSC 7501 activity from the current pane’s raw scrollback on the host read lane
  scrollback.rs          read the pipe-pane stream back as plain text (cold sessions); the masked tail with its overlap and the log's version for the remote port
  artifacts.rs           a run's declared outputs: glob under the cwd, modified since the run began
  agents.rs              Claude Code / Codex launch, resume, preflight, discovery
  transcript/codex.rs    Codex rollout events, paired tools and context usage
  transcript.rs          provider routing and Claude Code transcript (JSONL) -> Conversation turns and token totals per model, one per `message.id`, `<synthetic>` skipped; `read_masked` runs the mask over every text before the parser's caps; `read_standing` folds a standing agent's wakes that ended in `NO_UPDATE` into the turn before, by the records' `turnOrigin` or a ticket event's line, which both reads show as a System row on the turn before; the file a Bash call writes is read from its command's first line, split as the shell splits words
  ghostty.rs             open, reveal, Ghostty window launch and raise
  fakes.rs               test doubles for every port, and `test_tmux_socket`
src/app.rs               SwitchboardApp: owns core + adapters; runs effects; polls events and asks `hostwork` for host polls and pane writes, draining its answers each `logic` pass; answers control-port queries (`session.screen` with the project's secret values redacted); serves the remote port (the file and diff routes' path segments percent-decoded once and checked as decoded (`decoded_relative_path`), the views on the frame, a screen through the content worker with the policy resolved on the frame, the watch set, the revision per content key, and the control scope's `send`, `resume`, `trust`, a command's `run` and a new project below the home directory through the control socket's `serve` so the op is the idempotency key; for a device the owner paired as an agent, the owner channel to a supervisor and its decisions, closes and parks stamped `mcp:<device>`; a project's brief and a ticket's report from Dispatch, masked; a browser's token as the cookie named for the server id, a cookie-only write or upgrade held to the page's `Origin`, `/pair` with `transport: "cookie"`, and `/me`)
src/hostwork.rs          the host work off the frame: a read lane (host lists, with the tmux server's pid while one is flagged as outliving its app, and pane captures) and a write lane (every pane write, in order; text into a Claude Code pane is preceded by a read, and nothing is written while it shows the auto mode setup dialog), each one thread and a FIFO channel, and a server shutdown on a thread of its own; answers wait on a channel for `logic`
src/cadence.rs           when the frame loop ticks and polls: every call and once a second while visible, every 5 s while hidden, a hook wake reading the event log at once and listing the host at most once a second (pure, times injected)
src/content.rs           the app's content caches and the port's content worker: parsed transcripts with the handle and file time each was read at (`ConversationCache`), read by the views through `DrawCtx`; `ContentWorker`, the one thread that reads content for a device (a pane's full window hashed as the source version; a Claude Code or Codex transcript parsed masked and kept on the worker by handle, file version and policy, served as a page of turns by number with the head of each tool call's text, as one turn whole, or as the last response, the three sharing one key; a run's log tail with the overlap that masks a value on the window's edge; a pinned file whole, cached by its version; a session's edited files with their counts against the checkout's base, made once per transcript version, and one file's diff, masked line by line; a ticket's text handed over as JSON, masked in every string before it is serialized under the union of its holders' policies, cached by its input and policy) and polls the watched keys every two seconds; the policy resolved on the worker from what the frame hands it (`PolicySpec`, `resolve_policy`), cached per spec; `redact`, the content keys, the policy with its fingerprint, the page, turn, tail and file caps, the versions and the watch set's bounds (128 keys, a minute idle); a path under another project's root placed there (`Roots::place`), and the search over every project's files (`files.find`), each root's listing kept half a minute; `percent_decoded`, which reads back a search's text and a path's segments
src/screenshot.rs        the dev script's `screenshot <file>` line: waits for the main window to settle, asks egui for its own frame, writes it as a PNG through a temporary sibling, gives up after 10 s
src/script.rs            SWITCHBOARD_SCRIPT dev aid
src/sync.rs              `lock_recover`: takes a mutex poisoned by another thread's panic back, logs the site once and clears the poison
src/ui/
  mod.rs                 UiState, draw loop (collect actions, then dispatch; the first frame makes the main window opaque so its title bar is not see-through), keyboard, side panel tabs
  prompt_box.rs          the Prompt Box editor per agent session (the message panel, in the crate's compact layout, opening at the height for three lines of prompt), one voice runtime bound to one of them; the draft a device reads, its tools and its dictation
  theme.rs               the look: color tokens per theme, Source Serif 4, type scale, shared widgets (dot, kicker, buttons; a disabled primary at full opacity in neutral colours)
  rail.rs                left project rail (brand, All sessions, Dispatch with its pending decisions, projects with dots, Go to, Settings); a session's neighbours beside it; its list scrolls between a fixed head and Go to / Settings
  switcher.rs            searchable Settings window and the toasts (notice, host error, the local network notice)
  updates.rs             the version and the update's state in Settings → System & updates, its What's new button, and the rail's item while a release waits on a click
  lan.rs                 the local network notice: a main-window toast that does not expire, "Local network…" in Settings → Connections while there is a finding, and the dialog with the core's words and, for a server that outlived its app, a button that opens the restart confirmation
  whats_new.rs           the What's new dialog: a found release's notes marked not installed, then the built-in changelog from the running version down
  board.rs               one project's board: run bar, agent and shell cards, command and service rows, pinned documents, notes
  files.rs               Files tab of the side panel: lazy tree (from the project root or a directory chosen as its top), fuzzy finder, bottom preview pane, right-click hand-offs
  run.rs                 Run tab of the side panel: commands and services, definitions, approval, last run
  runs.rs                a command or service as runs: the kicker (exit, duration, when), the card body with output or an artifact, the page with run history
  notes.rs               Notes tab of the side panel: the session's notes, edited in place
  runbar.rs              one button per command and service, under the board strip, and listed in the session header's More menu
  document.rs            read-only preview: Markdown, text, images, a PDF's first page; full view and the side pane's body
  markdown.rs            Markdown: prose through egui_commonmark, tables laid out here with content-sized columns
  palette.rs             quick-switcher (Cmd+K) over projects and sessions
  popout.rs              a session in a window of its own: the page, its two side panes and the side panel in a viewport, frame saved on settle; the Dispatch window the same way
  zoom.rs                Cmd+= and Cmd+- per window, remembered per display; a pop-out's pass runs at its display's zoom
  env.rs                 Environment dialog: variables, secrets, .env opt-in, masked preview
  remote.rs              Remote devices dialog: the host's name, id, key and address, the pairing window with its QR code (the invite URL; a Mac-only port says so), what a browser's pairing trusts, the paired devices with scope and Revoke; while the host's key cannot be used, why the port is not listening and "New identity…" behind a confirmation
  hosts.rs               Paired hosts dialog: each pairing with its state and Remove (asked once, it ends the waits), and the form to look a host up by address, compare its key, and pair with its code
  config.rs              project config editor: .switchboard/project.json as text, options listed, parse shown
  workflow.rs            plan review: the Review plan dialog, the run's page (rounds, plan with diff, feedback beside response, controls), the feedback block pinned under the header
  dispatch.rs            the Dispatch page: a searchable queue and a decision inbox (filtered together by project), each project's supervisor chip (Open, Resume, Trust, Fresh behind a confirmation), and the Runner & console tab; Pop out; an older-build label and Restart button on the runner row
  diff.rs                a changed file's diff on the ticket page: highlighted hunks beside a line-number gutter, changed rows tinted, folds, a new-side number opens the file; the same hunks bare for a carousel's edited-files pane (`plain`)
  ticket.rs              one ticket's page: header, pending decisions pinned, tabs for timeline, issue, plan with its review rounds, notes, code review, branch changes read on a thread with a file's diff under its row, and usage (tokens by model, then each attempt's sessions with their time, read from the runner once per change of the ticket); the owner's feedback on a pending finalize pinned above the plan
  cards.rs               the one card for every entry kind, the card grid, pinned document cards
  session.rs             session view: header (the pane toggles at the ends of its first row, title, actions with Stop agent, toggles, More with the directory, id and commands; one row when what it shows fits), embedded terminal or conversation + message box
  switchboard.rs         every session across projects, waiting first
  schedules.rs           desktop board for scheduled messages and their delivery status
  items.rs               a standing agent's board in a card or side pane, filtered to Needs you or showing all items: Needs you, Answered (a fired ticket wait's line with whether it reached the agent), Waiting (due ones marked, with whether a fired due line reached the agent, a ticket wait with a chip while the runner does not answer, an event as a note that never fires), each open item in them a bordered card of its own, then Done today in plain rows, every row folding open to its markdown detail and history (an amended row marked until opened, which marks it seen), closed items newest first 50 at a time, options chosen (a to-do's `done` the same way), an "other" with a one-line answer in the owner's words, and a message box, sent together by `Send N answers` (`+ message`, or `Send message` alone), a choice kept while its option is disabled and Send disabled, with the reason, for whatever the core would refuse, the buttons wrapping in a narrow pane with their height reserved, and a note while a send is held for the agent to be between turns
  working_set.rs         a working set: the user's grid of session, file and active document cards from any project, or a rule set's cards with its hours field, filter pills and dismiss controls, a card's action row wrapping on a narrow card; the Grid | Carousel switch
  carousel.rs            a working set as a carousel: one top row (a toggle for each pane at its ends, name, Grid | Carousel, count, the strip of cards with the shown one lit and a waiting session or items card marked, Next waiting, the set's More), the shown card at full size (a session's page) between the shared panes
  panes.rs               the side panes either side of a card, shared by the carousel and the session view: the measured widths, a side pane each way in a region of its own (a document, marked and scrolled once to a link's line, another session without its raw pane, the shown agent's edited files with a diff, a standing agent's items, or the chooser), the pane toggles, the draggable bars, the folded-pane note
  ticket_pane.rs         the Dispatch tickets side pane: the project's tickets, the shown one's open question, each attempt's pictures and texts, a picture at its own size, and the chooser's part
  card_links.rs          file path links on a working set's cards (a session's rendered answer, an items card's bodies and detail): the cards' own link cache by card and text, dotenv files never linked, a click sent as `OpenFileLink`
  dialogs.rs             add project / create session dialogs, the full-message and links-in-message dialogs, the tmux server restart confirmation
assets/fonts/            Source Serif 4 (Regular, Semibold, Italic; OFL), embedded by theme.rs
web/                     the remote port's web page, no build step and no dependency: `index.html`, `app.css`, `app.js` (pair from the invite URL's fragment into a cookie, list sessions live by default and waiting first, narrowed by state, kind, project and a name search and sorted four ways, the choices kept in `localStorage`, a Claude Code or Codex session's conversation by turn with earlier turns on request, each answer drawn as Markdown by `app.js`'s own reader (elements made one by one, links only to `http`/`https`) with a cut turn said so, kept turns left in place across a refresh so a code block keeps its sideways scroll, a command's or service's runs with the chosen run's output and its files by name, or any other session's screen, a reply under `control`, a Back at the top and at the bottom of a session and of a ticket (the bottom one landing at the top of the list), a Pins section listing the file pins of every space's sets by path and project through `spaces` and `spaces/{id}/sets`, polling hastened by the events socket, whose frames ask only for what they are about: list reloads at least 3 s apart and further on a host with many projects, the open session read alone at most once a second, and after a 429 nothing until the host's `Retry-After` has passed, said on one line while what is drawn stays; a Tickets section listing Dispatch's tickets by project with the closed ones folded, and a ticket's pending decisions with their options and the files each is about by name, read only and read by the poll only when `/waiting` moved; a standing agent's items board under the reply box, folded until opened with the fold kept per agent in `localStorage`, its open items as cards grouped Needs you, Answered and Waiting, with how many closed items a long reply left out beside `Done today`, each item's detail drawn as Markdown, options chosen with their consequence printed, an "other" answered in the owner's own words, and `Send N answers` through `standing/{name}/items/answer` for a `control` device not paired as an agent (any other sees the options as text), redrawn without moving a kept card so an answer being typed keeps its focus; its routes in one table the host test reads), and `app.test.js` (its pure parts under `node --test`, the Markdown reader's hostile inputs among them, run by `adapters::web`'s tests: without node they fail on CI and print `SKIPPED:` elsewhere)
tests/ui.rs              headless flows via egui_kittest with fakes
tests/control.rs         the control port over a real socket with fakes: ops on records, logged replies, interrupted launches, a non-replayable command logged before it runs and answered `interrupted` on a retry, a pane's screen with secrets named
tests/remote.rs          the remote port over a real TLS listener with fakes (the control scope: a read device refused by name, a send typed once per op and a repeat answered from the log, a resume launching once, trust answering the folder question once, the bad bodies; a conversation paged by turn, from `last` or `before` a held turn, a page carrying the head of a tool result and the turn alone carrying it whole, its last response at the conversation's revision, a shell refused, a watched conversation moving as the transcript grows; a command's runs, a run's output masked, a missing run refused, a watched run output moving as the log grows; a file's and a diff's path percent-decoded once per segment, an encoded slash, dot segment or NUL refused): /info to anyone, pairing with the host's key and code, a token that reads every view, a pairing that asks for a scope getting no more than the window's, a ticket read's decision with its head, revocation, scope, the allowlist, bounded strings, a redacted screen, a missing key remaking the identity, the Keychain item named in the log before the key is read, Bonjour following the listen preference, the events socket (`hello`, `changed` and `removed` from the diff, a rename and a trust question with no save, ten quiet passes emitting nothing, the event and the snapshot at one revision, overflow and revocation closing the socket), watched screens (`watch` answered `watching`, the poll emitting `changed` when a pane or its policy moves and nothing while it holds still, two reads of one text at one revision, the cap evicting the least recently read, `unwatch`, a closed socket and a revocation dropping their watches), stalled strangers filling only their address's share, a fresh paired connection beside two of them, every reply to a stranger closing its connection while a paired one stays open, a head with no newline closed early with no reply, an oversize frame ending a subscription, `/ops/{op}`, the fingerprint pass timed, the web page (its files and headers to anyone, its route table served, a browser's pairing into a cookie named per host, two hosts' cookies kept apart, the `Origin` rule on writes and upgrades, `/me` and the revoked-cookie inference, a page load freeing its slot, the page's rate window, a 429 carrying `Retry-After`, a paired device still answered while its address is over the limit, until it is revoked, the page's ticket routes served), a ticket command repeated while the first is under way (sent once, the first's reply shared, any other refused `in_flight`, the next one sent after a failure, a lost connection or the timeout, a timed-out one's late reply not given to its repeat), and the client fixtures (`client/Fixtures`, rewritten with `SWITCHBOARD_WRITE_FIXTURES=1`); the agent routes: a brief masked with a project's secret, the owner channel refused to a non-agent device (one that claimed to be an agent included), a read agent, a project with no supervisor and no runner, an ask read queued then delivered then answered with the reply masked, an agent's decision and park reaching Dispatch with its name, a report, a run refused for an agent, a running command and an unapproved entry and then run with its output masked and its op answered from the log, a project added only below a folder of the home directory; a standing agent's items answered by a control device (recorded as tapped, typed once, a repeat of the op answered from the log, a new op refused as already answered) and by nothing else (a read device, an agent device `owner_only`, `standing.answer` on the control socket)
tests/logfile.rs         the real `logfile::install()` in a child process with a fake `HOME`: the start line under `Library/Logs` with no data dir, in the data dir for another one and for the default one from a bare binary; only `main.rs` installs it and no test runs the app
tests/paired_hosts.rs    two apps over real TLS, one paired with the other as a read device: lookup and pairing, an arm refused then armed on the rerun, a restart that keeps the wait and fires it with the decision's head, the host down and back on its port, revocation and a remade key ending the wait, a tickets pane reading the other’s list, ticket and files without moving a wait, and a subscription telling each decision once
tests/fixtures/          a small real Claude Code transcript and synthetic Codex rollouts for parser tests
tests/browser/           the browser half of `tests/remote.rs`'s ignored `the_page_works_in_a_real_browser`: `page.mjs` drives the web page in headless Chromium step by step as the host answers (a host that says to slow down: the page stops, keeps what is drawn and catches up without a reload, a first load of sixty projects refused partway twice included; the Tickets section: read only, host markup shown as text, idle reads, a failed listing and a lost poll recovered, an answered decision, no runner; answers drawn as Markdown with markup as text, a cut turn said so and sideways scroll kept across a redraw; a standing agent's items board folded with its count, an own-words answer keeping focus, caret and text while items are amended and added, Send recording the answers and typing one line, the fold kept across a reload, and a read device's board with no controls; with `SWITCHBOARD_BROWSER_SHOTS` set, pictures of the board), with Playwright pinned in `package.json` and `package-lock.json`
tests/mcp.rs             switchboard-mcp's library over a pipe pair against the real remote port with fakes: both handshakes, the tool list with no send, an unknown tool as a JSON-RPC error and a failing call as `isError`, pairing and every read tool with the token only in a 0600 file in a 0700 directory, a rotated key marking the host for pairing again, an old host without `owner_channel` named too old, `wait` on a session and a ticket and its timeout over one shared socket, `run` of an approved command with its exit and output and an unapproved one refused, `resume` only with `confirm`, `ask_supervisor` to the answer, and the stored address that answered moved ahead of one that cannot be dialed
tests/live.rs            ignored: real claude / codex / Ghostty runs, an owner-channel message to a one-turn haiku session read back as answered, and a ticket event shown at a tool call and acted on, and a decision line shown in a turn that asked for something else
tests/gate.rs            Milestone 1 gate: real store, tmux, hooks; agents ignored
tests/hook_shown.rs      `switchboard-hook` run as Claude Code runs it against a real offer file: the context alone on stdout, once, its receipt in the log, and nothing for a subagent's call, another event or no record id
tests/changelog_fold.rs  scripts/fold-changelog.sh on a scratch changelog: the old insertion with no fragments, the groups' order, Unreleased lines kept, fragments removed, a bad line changing nothing
tests/spikes_script.rs   scripts/spikes.sh on a scratch spikes/: both lines printed, numbered spikes before dated ones, a spike lacking the lines still listed, spikes/README.md skipped
tests/clean_sockets_script.rs  scripts/clean-test-sockets.sh on a scratch `TMUX_TMPDIR`: a stale test socket removed; a live server's socket, a stale `switchboard` socket and a regular file kept; no directory is nothing to do
scripts/test-times.sh    every test's time, serially, through libtest's `--report-time`; the slowest ten, each binary's total, the 5 s budget
scripts/ci-apt.sh        CI's apt step: the two Linux packages the build links that the runner image lacks, from the image's own lists first, each call bounded by `timeout` and retried
scripts/ci-test.sh       CI's test step: the workspace, then one retry of the failed tests, warning `flaky:` for each that passes on it
scripts/bump.sh          the next version into Cargo.toml and Cargo.lock, and the changelog fragments and Unreleased section dated under it
scripts/fold-changelog.sh  the fold bump.sh runs: `changelog.d/` fragments grouped Added, Changed, Fixed into a new version section of CHANGELOG.md, then removed; every line checked before anything is written
scripts/spikes.sh        every spike as directory, question and answer, read from the first two lines of its README; numbered spikes first
scripts/clean-test-sockets.sh  manual: removes stale `switchboard-test*` sockets from tmux's default directory, only those whose probe answers `no server running on`; kills no server
.github/workflows/ci.yml  CI on every pull request and non-docs push to main (caches saved from main only, so branches never evict them): `check` (Linux, the hook's commands with `ci-test.sh`), `msrv` (the tests on 1.95), `deny` (`cargo deny`: advisories apart from bans, licenses and sources), `browser` (the web page in headless Chromium on Linux, the `#[ignore]`d test run with `--ignored`, advisory); actions pinned to a commit
.github/workflows/macos.yml  the `macos` job: the hook's commands on a macOS runner, `--no-fail-fast`, the only job compiling the `cfg(target_os = "macos")` code and the only one with tmux; once a week and by hand, never on a pull request or a push
.github/workflows/release.yml  the `release` job, run by hand from `main` only and gated on the owner's approval of the `release` environment (signing identity, notarization key): a throwaway keychain, then `scripts/release.sh`; `dry_run` stops before the tag and uploads the zip as an artifact
.github/dependabot.yml   weekly update pull requests for the cargo lockfile (minor and patch grouped), the workflow's actions and `tests/browser`'s npm lockfile, each release offered only once it is a week old; the spikes are left out
deny.toml                `cargo deny`'s configuration: the licences the lockfile may use, git sources limited to promptbox, and the ignored advisories, each an unmaintained crate with no safe upgrade and a reason; unmaintained transitive crates count (`unmaintained = "all"`)
pipelines/Switchboard.toml  this project's own Dispatch pipeline, the plan trial's result: haiku investigates, a sonnet facts stage settles the open questions with web search or a spike, a sonnet plan with a two-round review, then implement, code review and the pull request; a supervisor block for a Mac that runs the released app. Installed by copying it to `pipelines/Switchboard.toml` in Dispatch's data directory (a ticket runs the copy it froze at take); parsed and validated by a test in dispatch/src/pipeline.rs
pipelines/examples/Orchard.toml  a multi-lane pipeline with one queued local resource, the shape the client pipeline grew into under the guide's Orchard names: three lanes, two of them served, a decisions gate, a facts stage before the plan with a two-round plan review, the plan trial's models per operator, two reviewers and a fixer, a deploy check read at inspect, deploy, try and tried holding the stack, evidence, a supervisor block; the file to copy to another machine for work of that shape, with the names to change listed at its top
pipelines/examples/Orchard.pr.toml  its companion for someone else's pull requests, one per lane: an investigator reads them and ends with a QUEUE line, two reviewers whose findings are a question, a deploy check, then the inspect gate as the decision to queue on the stack, which deploy, try and tried hold; nothing in it pushes
pipelines/examples/Orchard.held.toml  a held build under the same names: deploy to my-dev, then an agent stage with a human gate whose session stays open while the owner works in it, asked `built` at its first stop; `proceed` checks the running note and a clean tree and records the head, then code review with its own checks, the pull request, ready and merge; its frontend's `serve` is the list form, a web process and a worker; parsed and validated by a test in dispatch/src/pipeline.rs
scripts/release.sh       the signed, notarized bundle and its SHA-256 attached to a GitHub release tagged `v<version>`, with the changelog section as notes; what the app updates itself from; run by the Release workflow, or from a Mac as the fallback
assets/Switchboard.entitlements  what the hardened runtime lets a signed bundle do: Apple Events (System Events raises a Ghostty window) and the microphone
CHANGELOG.md             every released user-visible change by version; written only by a bump
changelog.d/             one fragment per branch, `<branch>.md`, of `Added:`, `Changed:` or `Fixed:` lines, folded into CHANGELOG.md by a bump (`README.md` there has the format)
mcp/                     switchboard-mcp, an MCP server an agent session runs on stdio to watch and drive paired hosts through their remote port (std, rustls, tungstenite; no app): `pin.rs` the pinned TLS client, a copy of `pinned_client` in `src/adapters/remote.rs` (a fix to one goes to the other), `http.rs` one HTTPS exchange over it (also the app's, for paired hosts: every stored address tried before a key mismatch is reported), telling a request that went out unanswered from one never sent, dialing each stored address's results IPv4 first (unscoped IPv6 link-local dropped) with a 3 s connect timeout and saying which stored address answered, `lan.rs` a connect that failed whole after a dial refused with `EHOSTUNREACH` told to the app as `session.lan-refused` with `/usr/bin/nc`'s answer as the control (macOS, inside a pane, once a minute), `config.rs` the paired hosts in a private `hosts.json`, `events.rs` one shared event subscription per host for `wait`, `run` and `ask_supervisor`, `shape.rs` the ticket replies fitted to a tool result (compact filtered `tickets`, a trimmed `ticket` and one attempt's files a page at a time, `ticket_events` since a seq, `ticket_file` windows, and `judge` for a ticket `wait` by kind), `tools.rs` the tools (reads, `wait`, `new_session`, `run` of approved commands, `decide`, `close_ticket`, `ask_supervisor` with its receipt, `ask_status` and `withdraw_ask`, `dispatch report|park`, `resume` behind `confirm`, `add_project`; session ids or a unique prefix; no raw send, no shell), `server.rs` the JSON-RPC loop answering `initialize` and `server/discover`, an image as an image block, `pair.rs` and `main.rs` the `pair`, `hosts` and `forget` commands
client/                  the Swift client (docs/remote-client.md §7): `SwitchboardProtocol` (the wire views as Codable, qualified refs, the envelope, the event frame and resource keys), `SwitchboardTransport` (HTTPS and the events WebSocket with the SPKI-pinning delegate, Bonjour browsing), `SwitchboardClientCore` (known servers, credentials, one connection actor per host that subscribes before it snapshots and reconciles events by revision, holds reference-counted screen watches that are resent after a reconnect, the unified store), `SwitchboardUI` (SwiftUI browser and server views), the `switchboard-remote` command-line browser, tests, `Fixtures/` shared with `tests/remote.rs`, and the apps: `project.yml` (xcodegen writes the git-ignored Xcode project from it), `Apps/SwitchboardVision/` (the visionOS entry, thin over `SwitchboardUI`: the main window with list, grid and focus layouts and the filters, the card window group, the prompt window and the keys panel placed as the virtual keyboard is), `scripts/sim.sh` (build, run and screenshot on the simulator), `scripts/device.sh` (build, install and launch on a paired headset); docs/live-app.md is the guide to working on the live app and the headset
control/                 switchboard-control: the control port's wire contract (`session.run` starts a new run of a runnable command, requests, replies, views, a session's transcript path among them; `session.resume` resumes an agent without a terminal and never launches fresh; `session.prompt` types a prompt only into a Claude Code agent between turns, else fails naming why) and a blocking client; `owner_notes.rs` parses the `## Owner's notes` section of a reviewer's file for both the app and Dispatch; std + serde only
dispatch-control/        dispatch-control: the wire contract of Dispatch's own port (a project's brief as a view, an agent's owner-channel message to a supervisor and where it stands, park, a ticket's report, a decide or close stamped with an agent's `by`, tickets as views, a ticket's events after a cursor, decide, queue, take, resume, close, worktrees, a project's supervisor and `supervisor-fresh`, a ticket's `usage`: tokens by model and each session's time), how a bring-up reads, the build a runner started with (`BuildId`) and whether it is stale against the file on disk (`stale`), and a blocking client; std + serde only
dispatch/                the `dispatch` binary (docs/dispatch.md; docs/dispatch-agent-guide.md is the command-line guide for agents that take tickets; docs/dispatch-pipeline-guide.md builds a pipeline file up step by step, every TOML block in it checked by a test; docs/dispatch-pipeline-improvements.md is the open list of pipeline changes drawn from tickets run so far): a ticket scheduler that drives Switchboard over the control port and never links the app
  build.rs               stamps the app's version from its `Cargo.toml` into the binary as `SWITCHBOARD_VERSION`, the version a runner records as its build
  src/main.rs            CLI: take, run, runner, decide, decisions, status, check, queue, park, resume, close, restart (with `--keep`, `--discard`, `--dry-run`), worktrees, supervisor; for a supervising agent, brief (with each subscription's undelivered lines), subscribe, unsubscribe, subscriptions, events (with `--follow --timeout`), wait, show, evidence (and `evidence add`, files copied into the open human gate's directory), report, tail and health (usage errors, and a command the ticket's state never allows, exit 64); a supervisor session's command checked against what it may run first; `close` takes `--reason`, `--drop-evidence` and `--allow-untracked` in any order and prints where untracked files were copied
  src/events.rs          the event log `events.jsonl`: what a ticket write changed (`between`, pure), appended and synced before the record's rename, a `void` for a write that failed; a bring-up's `by` and `conflicts` as the scheduler derives them; read, followed, and waited on with each match checked against the record, and held while its write is in flight; `next_burst`, the settled burst a wait and a delivery share; `line`, `clock` and `decide_hint`, how a line prints
  src/report.rs          how a ticket went, pure: stage time, the plan per lane, plan and code review points counted by id, fix passes, rebases, the PR's size, tokens by model per stage and ticket from `usage`
  src/usage.rs           tokens by model and time in turns per session, from Claude Code's transcripts: `scan` (one message per `message.id`, subagents folded in), `sessions_of` (every session a ticket names, with its window and kind), `attribute`; the `usage.json` cache rescanned with no lock held and merged by `read_ms` under it
  src/health.rs          the runner's call counters and the build it started with, written as `runner.json` after every pass (also read by `dispatch runner` and `brief`), and the `health` check of that file and both sockets, repeated failures folded, with a line naming a runner older than the CLI and app that leaves `ok` alone, a line per clone in progress (its process group or pid) that leaves `ok` alone too, and the check that refuses a command that writes a record beside a running runner of another version (`writes`, `mismatch`)
  src/runner_cmd.rs      `dispatch runner stop|start|restart`: refused while a ticket runs a deploy, asked of the app over the control port under the writer lock, then waited for in `runner.json`; a wait that times out prints `health`'s lines, the build line among them
  src/serve.rs           Dispatch's port on <data>/dispatch.sock while `run` is up: the records as views (a per-lane plan once per lane), the commands the CLI has, a ticket's usage from its cache brought up to date, one handler under one lock
  src/check.rs           `dispatch check <project|file>`: which files an argument names, the rules a take adds for a file's name (`.pr.toml` and a pull-request source go together) and its project, the warning for each environment set a stage names that the runner is not granted (asked with `env.runner`), and the report as printed; nothing written
  src/pipeline.rs        the TOML pipeline file, parsed in full and validated (a served lane's env naming another lane of its stage, without a cycle, and the order a stage's services start in; `Pipeline::check`: every problem rather than the first, and `unknown_keys`, the keys serde drops, as warnings); fingerprint of the copy a ticket runs; how many commits the stage after a folding code review allows
  src/ticket.rs          the ticket record: source, lanes (with a conflict seen and not yet brought up, and their last bring-up, `Refreshed`: whether the branch had commits, when, the rebaser's notes, the conflict it resolved and the head it reached), attempts (with their checks' head and exit, the attempt a review carries and its send-back note, the history rewrite a review attempt made, the agent kind it launched (`Attempt.agent`) and a plan review's sessions by role (`Attempt.run_sessions`)), decisions, each session's transcripts as Switchboard named them (`Ticket.transcripts`, `TranscriptRef`), operation ledger, a close's progress (`CloseProgress`, with `allow_untracked` and the `untracked_kept` directories its files were copied to), restarts with the heads recorded at each stage entry, the tree's last bring-up, also kept at each stage entry, the bases `take --base` recorded (`Ticket.bases`, `TicketBase`), also kept at each stage entry, holds and the services a ticket runs, whether it gave up its slot and what waits for one (`SlotWait`), who took, parked, resumed or closed it and the supervisor's refused answers and refused commands; the per-project queue and closing list, the project's supervisor (`Supervision`, with its `Subscription`s and the `Delivery` in flight) and its base tree
  src/scheduler.rs       the runner: every repository cloned, one at a time and off the pass, before anything is fetched or cut, a ticket waiting on a clone polling it without a slot; the slot limit, asked again where an agent starts, with a `counts = false` stage outside it; each lane's setup finished before the first stage that serves or runs in it (a root stage before the lanes decision sets up every cut lane), a failure parking; stage executors (agent, gate-only lanes, gate-only command stages (a deploy), review workflow), completion evidence, decisions, ledgered sends, parking, closing and restarting as sequences (a deploy lost to a restart waited for, never signalled); bringing a lane up to its moved base, recorded with the rebaser's notes, a rebase that fails for another reason than a conflict held on a `refresh` question with git's message and no rebaser; bringing the ticket's tree up to its base when no chosen lane lives on its branch; a deploy stage whose lane the ticket did not choose deploys the lane's base from the project's shared detached tree; a lane with a repository of its own detached at its base (a branch or a pinned commit) while not chosen and checked out on its branch again once chosen; a conflicted bring-up after the last code review gets one resolution review; who brought a lane up and how many commits conflicted; resource holds (taken before a lane is brought up; only the first stage of a `needs` run brings lanes up) and services stepped through src/services.rs; a retake's kept branches deleted or asked about at the cut; a provider lagging Dispatch's own push waited on, not asked about; the stage after a folding code review refused before its agent starts when the branch holds more commits than the pipeline allows; a code review's fix outside a pull request's reviewed files kept by `accept`; a close refused with the trees' files listed by status, or, with `--allow-untracked` and only untracked files, those copied under `tickets/<id>/untracked/<now_ms>/` before the unforced removal
  src/services.rs        resource holds taken on entering each `needs` run (taken again past its first stage, the run's deploy and tester are asked about again) and released the pass after leaving it; who holds it and from which stage; a stage's services, a lane after the lanes its env names and after its setup finished: the lane's before, a free port, a Switchboard service session, the readiness probe; a lane the ticket did not choose served too, from its own tree, when it has a repository of its own; a lane naming one served again is restarted against its new address; stopped when the ticket leaves the resource's run, parks or closes, with the `stuck` question past the stop limit; a `retry` restarts only those confirmed stopped
  src/review.rs          the code review stage: rounds of several reviewers over a lane's branch, a fresh implementer per round, checks at every accepted head; a rerun carries the last attempt's settled and open points; style and the plan's decisions (every lane's, for a joined review) do not hold a round open; a reviewer's line that every point left is wording is a note, not a point; folds the fix rounds into the commits they amend as it completes, or keeps them when the user answers `keep` to a failed fold; checks each folded message's backticked names against the commit and the tree, and asks `rewrite | accept | park` when one is gone, a rewrite rewording the folded commits with the tree unchanged; the one-pass resolution review (docs/dispatch.md, "The code review stage"); the round questions list the open points numbered, a `fix` note opens the fixer's prompt and, when it names points, the fixer gets only theirs in `fix-points.md` and the rest close as left out; on a pull request a fix commit outside the reviewed files fails the round with `rerun accept park`; says which points a fix note selected; under a note that names no number the fixer may answer `skipped <reason>`, which closes the point, lists it in the next review and `rerun` questions, the question of a human gate after the review (with what a rerun there does for it), the summary and `show`, and a later note asking for it by id sends it back
  src/pictures.rs        evidence at a human gate and which pictures show the content being tried: an open gate's directory listed on every pass, `evidence add`, the git tree each pass's pictures were taken at, and the gate question's lines on where pictures go, the plan's "To try" section and which pictures are current
  src/scope.rs           the owner's note on a review's `fix` read as the fix pass's scope, pure: which numbered points it selects (anything in doubt selects every point), which files outside the reviewed diff it lets a commit touch, and the files a pull request's fix touched outside both; also the numbers a note names past the point count, the path-shaped words it names, whether it names no number at all, and whether it asks for a closed point back by id
  src/brief.rs           `dispatch brief` built as a view and rendered, so the command line and the port's `brief` agree; `report --json`'s one-ticket report beside it
  src/subscribe.rs       a supervisor's subscriptions on the project's record: `subscribe`, `unsubscribe`, what each has not delivered; the runner's own subscription at `take` and on each pass to every Active ticket not yet followed (`subscribe_active`), from the tail or one before a waiting `decision` line; the runner's pass that types every subscribed ticket's settled burst (`events::next_burst`) into `supervisor.current`'s pane through `session.prompt` once the session view's `prompt_refusal` is empty, the delivery written first and resent under its op after a lost reply, why it waits kept on the record; an agent's owner-channel message (`supervisor_ask`, `ask_status`, `withdraw_ask`) queued on the record and typed before any burst, headed `Owner message <id> (from <by>)`, marked `typed` by the reply and `delivered` once its header is in the transcript (`reached_prompt`), dropped if its supervisor is replaced or killed first
  src/supervisor.rs      a project's supervisor session from the live `[supervisor]` table: its seed and the hash that says it is stale, its launch flags, who runs a command (`SWITCHBOARD_RECORD_ID`) and what a supervisor may run (`SUPERVISOR_VERBS`) and where the owner answers what it may not (`OWNER_ROUTES`), the capabilities a table's `may` gives (`runner` and `restart`) and the refusal kept on the project's record without one (only logged when the running runner is another version); the runner's fresh (workspace setup, seed, the old session killed and kept, the hand-off rotated), kill and resume through a ledgered request on the project's record
  src/restart.rs         `dispatch restart`: a ticket put at its stage or an earlier one under a fresh copy of the live pipeline, applied by the park sequence; branches reset to the heads recorded at stage entry, heads needed only for branches that moved; a stage only the live file has may be the target; later work discarded, changed setup run again; a lane not chosen never a reset target, and every detached lane put back on its branch before a restart across the `lanes` gate; a pull-request ticket ranged only when no branch moved; a lane `repo` naming the same repository on another host of its provider accepted, a refusal naming each differing lane field with both values (credentials removed); a note for the next agent; `--keep` (nothing reset, later work superseded and run again unasked, the `lanes` answer kept) or `--discard` (each old head kept under `refs/dispatch/restart/` before the reset), a bare ranged restart refused when it would discard an agent's work or move a branch, and `--dry-run` (`restart_plan`) printing what each mode would do; `parse_args` for the CLI and the supervisor check
  src/recover.rs         unanswered ledger operations resolved by class through find and op.status; nothing launched twice; and the project's queue-set request, a lost `set.new` found and a lost `set.sync` superseded by a redraw
  src/view.rs            the `Dispatch · <project>` working set, one card per queued ticket, redrawn through set.sync; its requests on the project's record
  src/store.rs           Dispatch's data directory, flock, atomic writes; versioned `read_ticket`/`read_project` through `migrate`; `read_usage`/`write_usage` for a ticket's `usage.json`, versioned apart by `USAGE_VERSION`; `write_ticket_stamped`, the one ticket write, which logs its events first, moves `updated_ms` only on a change other than poll bookkeeping and skips an equal record
  src/git.rs             clones started off the pass in their own process group, unable to prompt, and polled (staged under `clones/`, marked complete, adopted or cleaned up after a restart; a killed clone's group waited for before its job is removed; a clone nothing recorded is waited on and never signalled); a clone given the project's `.githooks` as its `core.hooksPath`; worktrees and heads through fixed argv, running no hook itself (a branch pushed only with a lease; a worktree removed, never forced; a detached worktree; `changes`, `is_clean_beside` for a clean-tree check beside nested lanes, and `tree_changes` for a tree's own dirt, its nested lanes left out), a stage's checks as child processes polled by key (confined, when the pipeline says so, through `Confine`), commits replayed with `merge-tree`/`commit-tree`, a branch rebased onto its base, or with `--onto` from the commit it sits on (always the merge backend, committed as Dispatch when git has no identity, a stop told apart as a conflict or another failure with git's message), whether one commit is an ancestor of another (`is_ancestor`), the commits whose rebase conflicts and the files a merge with the base conflicts in read the same way, a branch moved by compare-and-swap, a branch reset by a restart after its old head is kept under a ref (`keep_ref`), a detached tree put back on its branch, whether the remote already holds a branch's commits, and whether a port is free and answers HTTP; a kept branch read, deleted or renamed out of a retake's way; a range's commits and diff size for a report; the files two trees differ in, renames as both paths (`changed_files`); which names a commit's diff and a tree lack (`absent`); with a fake; `status` with each path's code (`Change`), `dirty` and its one-line `listing` by worktree, untracked files copied out and deleted (`copy_out`, `remove_listed`), and a worktree removal that refuses untracked files whatever `status.showUntrackedFiles` says; network calls in a pass limited (`NetLimits`) and stopped by process group
  src/confine.rs         a pipeline command's confinement: the seatbelt profile and wrapper built everywhere, used on macOS; elsewhere the command runs unconfined and says so
  src/child.rs           the one place a runner child's `Command` is built, with the launch token removed
  src/clone.rs           a repository's first clone run off the pass: its job directory (`job.json`, staging `repo/`, `exit`, `stderr`), the process-line matcher for a clone nothing recorded, the liveness rule, the `waiting for the clone of …` text and `health`'s clone lines
  src/history.rs         which commits a code review's fix rounds fold into: pure plans for `fold` and `one` (whose message is the implementation's, or the commit an earlier `one` left); the backticked names a folded message is checked for, and how a name is found in a diff or a tree
  src/github.rs          issues and pull requests through gh, with fakes; a pull request's checks read with its head's workflow runs (`judge_checks`); a merged pull request's merge commit and the check runs on it (the base pipeline)
  src/bitbucket.rs       pull requests on Bitbucket Cloud through curl (remotes on `bitbucket.org` or `ssh.bitbucket.org`), conflicts read from the pull request's diffstat, the merge commit and the base pipeline's statuses or a named step on it; credentials from the environment or <data>/env (NAME=value lines, mode 0600, never logged)
  src/port.rs            the Port trait over the control socket client; the connection remade after any error, a timeout included; `path()` names the socket for `health`
  src/after.rs           a pipeline's `[after]` commands: `park` before a park reads parked and `close` before a close removes the trees, started and polled only by the stepping runner, recorded before the spawn, killed at 10 minutes, a lost one recorded and never run again
  src/base.rs            a ticket on a base of its own (`take --base`): the spellings parsed into `Ticket.bases`, where a context's base is read, and the pure verdict on a recorded branch that moved, merged or went away, with its `base` questions
  src/branch.rs          a ticket's branch name from the pipeline's template (`{number}`, `{slug}`, `{key}`, `{type}`): rendered at take, which it refuses when a field has no value, sanitised, and checked against git's branch-name rules; the default `dispatch/<number>-<slug>` without one
  src/template.rs        `{a.b}` substitution for prompts and agent operators' args; `render_checked` refuses a pipeline template naming a `{decisions.*}` the runner did not set, which fails the attempt rather than reach the agent as written
  tests/first_slice.rs   the acceptance table against an in-memory Switchboard (tests/support)
  tests/supervisor.rs    a project's supervisor made, replaced, killed, resumed and recovered against the in-memory Switchboard; through the CLI with `SWITCHBOARD_RECORD_ID` set, what a supervisor may and may not run, and a write refused beside a runner of another version; subscriptions delivered into its pane: held until settled, resent under the op after a lost reply, waiting on a busy or prompted pane, parks once, closes ending them, an older app, a Fresh inheriting the backlog
  tests/base.rs          a ticket on a base of its own against real git and a local origin: cut at the base, a fast-forward followed, a force push and a squash-merged, deleted base asked about and moved with only the ticket's commits, a `--discard` back to before the move, a missing branch parked; one `move` across two lanes of the tree, and with two lanes of their own repositories an answer acting only on the base its question names
  tests/check.rs         `dispatch check` as a command: exit 1 with every problem on stdout and the data directory unchanged, 0 for an example, 64 with no argument
  tests/live.rs          ignored: the first stage against a real Switchboard and a haiku agent
  tests/sandbox.rs       ignored, macOS: a confined gate's refused write fails the attempt and is named in checks.log
vendor/egui_term/        embedded terminal widget (Harzu/egui_term @ 31bbc7ab, egui 0.37; see SWITCHBOARD-PATCHES.md)
firmware/nunchuk/        CircuitPython for the Feather that reports the nunchuk's buttons and stick
docs/research/           answers to one research question each, every claim cited to a file and line
spikes/                  Spike 0 evidence and later spikes, one directory each (named by UTC date, time and slug; the older ones numbered); spikes/README.md says how, scripts/spikes.sh lists them
```

## Architecture and testing

The flow for any feature: the UI dispatches an `AppAction`; the core
updates its state and returns `Effect`s; the app runs each effect through
an adapter and dispatches the result as another action. Add a capability by
adding a port trait, a real adapter, a fake, and an `Effect` variant. The
core never touches egui, threads, files, or the network.

Everything enters `AppCore::dispatch(action, clock)` and leaves as effects,
so core tests are plain state-transition tests with an explicit clock and
no sleeping. Adapters get their own tests where they have logic. UI tests
run the real `eframe::App` headlessly with fake adapters, find widgets by
label, and advance frames with `harness.run_steps(2)`: one frame to
process the click, one to render its result.

A test that waits on a real process (a tmux pane, a child process, a
thread's result) polls to a deadline through its file's helper
(`poll_on` in the tmux adapter, `holds_within`, `poll_to`, `wait_until`
and `hold` in `tests/gate.rs`, `frames_until` in `tests/ui.rs`, `poll_to` in
Dispatch's `git.rs`) and never sleeps a fixed time before an assert.
A confined check's exit gets the longer `poll_within` deadline in
`git.rs`, because the sandbox wrapper's `log show` queries ride on it.
Dispatch's integration tests skip the device flush
(`store::skip_fsync_for_tests`) and move time with `Env::wait` rather
than stepping through it. A test that says something does not wait for
slow work holds that work at a gate and asserts the order, never a
duration.

Tests that hit real services (a model, a paid API) go in their own
`tests/*.rs` file, marked `#[ignore]`, with the command to run them
documented here.

### Secrets

Local secrets go in `.env` (ignored by git). Read them from the app at
startup; never bake them into the binary or commit them.

## License

MIT, see `LICENSE`.
