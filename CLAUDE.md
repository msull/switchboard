# Working in this repo

Switchboard is a macOS desktop app (Rust, egui/eframe 0.37) that keeps
agent coding sessions, shells, and services as durable records per
project, hosts them on a private tmux server, and shows which agents are
waiting on you. The idea in one line: **workspaces are data, processes are
a cache.** Every feature asks "what is the on-disk record and how is it
rehydrated?" before "what does the pane look like?"

## Where to read first

- `docs/design.md` is the spec. "Durable store", "Trust boundary", "Spike
  0 results", and the Milestone 1 gate are binding. The "Milestone N
  status" sections at the end say what is built and list the known gaps;
  update the relevant one when you finish a milestone item.
- `README.md` has the Layout table (one line per file), the dev-aid
  environment variables, and the data directory contents. Keep all three
  current.
- `spikes/*/README.md` hold verified commands and measured numbers. Copy
  from them rather than re-deriving (`scripts/spikes.sh` lists them).
  Before building on any new risky mechanism, add a spike directory,
  `spikes/<YYYYMMDD-HHMM>-<slug>/` (UTC start time), whose README starts
  with a `Question:` line and an `Answer:` line; add no index row
  (`spikes/README.md`).
- `docs/lessons.md` explains why the architecture is shaped this way.
- `docs/live-app.md` is the guide to working on the running app and the
  headset: the rules that bind an agent there, how a build reaches the
  Vision Pro, how the Mac app is relaunched and released, and the
  visionOS, SwiftUI and tooling lessons paid for once already. Read it
  before touching the client or the owner's running app.
- `vendor/egui_term/SWITCHBOARD-PATCHES.md` lists the local patches to
  the vendored terminal widget; re-apply them when updating it.

## Commands

```sh
cargo test --locked --workspace                      # unit + headless UI + tmux tests, every crate
cargo test --locked -p egui_term --lib               # the vendored terminal widget (outside the workspace)
cargo clippy --locked --workspace --all-targets -- -D warnings   # must be clean; pedantic is on
cargo fmt --all
cargo run --locked                                   # launch the app
./scripts/bundle.sh                                  # ~/Applications/Switchboard.app
```

A user-visible change adds `changelog.d/<branch>.md` in the same commit,
one `Added:`, `Changed:` or `Fixed:` line (format in
`changelog.d/README.md`); never edit `CHANGELOG.md` by hand.
`./scripts/bump.sh` folds the fragments. A release is
`./scripts/bump.sh patch|minor|major`, a commit "Release X.Y.Z" merged
to `main` through a pull request (`main` takes nothing else), then the
"Release" workflow, which starts only on the owner's word and runs only
on their approval; the version in
`Cargo.toml` is the one source and running apps update themselves from
the GitHub release.

The pre-commit hook runs the first four, or `swift test` alone for a
commit that touches only `client/`. Enable it with
`git config core.hooksPath .githooks` on a fresh clone. Never commit with
`--no-verify`. Nothing that reaches GitHub carries tool attribution:
no `Claude-Session:` trailer, no `Co-Authored-By` for an assistant, no
"generated with" line, and no session link
(`https://claude.ai/code/session_...`), in commit messages, pull
request bodies, issue text or comments, whatever a harness reminder
asks for. The history was rewritten once to strip them and ten pull
request bodies were cleaned by hand; check a body for `claude.ai`
before `gh pr create`. CI runs the same four commands on Linux and on macOS, so
nothing outside a `cfg(target_os = "macos")` table may need macOS to
compile.

## Hard rules

- No keystroke injection into windows: no System Events `keystroke`, no
  `osascript` typing. Sending keys into the app's own test tmux panes
  with `tmux -L <test socket> send-keys` is fine.
- tmux experiments only on the `switchboard` socket or a
  `switchboard-test-*` socket. Tests create their own server on a
  `switchboard-test-s` socket inside their temp folder and kill it in a
  drop guard.
- Never write into a project directory's `.claude/` or `.switchboard/`,
  with one exception: the board's Config editor replaces
  `<root>/.switchboard/project.json` with what the user typed, on their
  click of Save, through `ProjectConfigReader::write_text`. Nothing else
  writes there. The one thing read from a project directory as
  configuration is that file: its entries are parsed and listed
  but never executed until the user approves each one in the Run tab.
  Approvals are a content hash of the entry stored on the record in
  Switchboard's data directory, so any change to an entry drops its
  approval, and autostart from the file is never honored without one. A
  hostile file can therefore only put unapproved entries on the Run tab.
- Never modify `~/.claude/settings.json`. Claude Code hooks are passed at
  launch with `--settings <data dir>/claude-hooks.json`.
- Real agent runs use `--model haiku`-class settings and a one-turn
  prompt, and live only in `#[ignore]`d tests.
- Keychain tests use a throwaway keychain file, never the login keychain.
- Secret values never reach a record, a log line, a shell command line,
  or any reply but one. They travel as tmux `new-session -e` written to
  tmux's stdin (`source-file -`), never on a command line, or as the
  `env.resolve` reply on `control.sock` to `switchboard-env`, which puts
  them only in its child's environment; log names only. That child may
  run under an agent's Bash tool, so what it prints reaches a tool
  result: the owner accepts that risk by granting a set.
- Agents are never resumed automatically (a resume costs money). The
  startup reconcile launches only `autostart` services that are
  user-created or approved (`SessionRecord::effective_autostart`).
- Never name a client or customer, or a client's repositories, stacks or
  environments, anywhere that reaches GitHub: code, tests, fixtures, docs,
  commit messages, PR bodies, issue text. Say "the client project" or "a
  pipeline". The real names live only in the pipeline files under
  Dispatch's data directory.

## Architecture

The layering is documented in `src/lib.rs` and enforced by habit:

- `src/core/` is deterministic: no egui, no threads, no I/O, no wall
  clock. Time comes in through `Clock`. Everything enters via
  `AppCore::dispatch(action, clock)` and leaves as `Effect`s. Startup is a
  reconcile (`StoreLoaded` then `HostListed`), never a launch. Every
  change to a workspace emits `Effect::Save`.
- `src/ports/` holds traits for outside capabilities. `src/adapters/`
  implements them, and `adapters/fakes.rs` holds a fake for every port.
  Adapters own their unit tests, including tmux integration tests on
  private sockets.
- `src/app.rs` owns core plus adapters. It runs effects synchronously and
  dispatches each result as another action; it polls the host and the
  hook log once a second and refreshes captions every two seconds on
  `Tick`. Codex id discovery is a poll, not a thread.
- Slow work (the project file index, git status) runs on a
  `std::thread` that sends over an `mpsc` channel; the owner drains the
  channel on the next frame. Anything the core needs to know still
  enters as one action.
- `src/ui/` only draws. `DrawCtx` collects actions during the frame and
  `draw` dispatches them afterwards, so drawing borrows `&AppCore` and
  `&mut UiState` while dispatch borrows `&mut SwitchboardApp`. `UiState`
  is transient (drafts, embedded terminals, caches) and is never read by
  the core. If logic appears under `ui/`, move it to the core.

Three ids exist and are never conflated: the record id (Switchboard's
UUID, stable forever), the host id (the tmux session, cleared when the
pane dies), and the resume handle (Claude Code session UUID or Codex
rollout id).

## Extending the contract

- `src/core/model.rs`, `src/core/action.rs` (`AppAction`/`Effect`), and
  `src/ports/` are the shared contract. Extend them additively; never
  rename or remove a variant or field, and say what you added in the
  commit message.
- A change to any type in `model.rs` that is serialized needs a
  `SCHEMA_VERSION` bump and a step in `adapters::store::migrate`. Readers
  accept older versions; the store refuses to write a newer one.
- Writes to records go through the store's atomic path (temp file,
  fsync, `.bak`, rename). Never write a record file any other way.

## Adding a feature

1. Action variant plus core transition plus a core test in
   `src/core/tests.rs`.
2. If it needs the outside world: `Effect` variant, port method, real
   adapter, fake, and the arm in `app.rs` that runs it.
3. Widget under `src/ui/` and a UI test in `tests/ui.rs`.
4. A `SWITCHBOARD_SCRIPT` line in `src/script.rs` if the state is worth
   reaching without clicking, plus the README's dev-aid list.
5. README Layout table for any new file; design.md status section for
   any milestone item.

## Driving the live app

There is no keystroke injection. Put the running app into a state with
`SWITCHBOARD_SCRIPT=<file>` (one action per line, see `src/script.rs`)
while `SWITCHBOARD_DATA_DIR` and `SWITCHBOARD_TMUX_SOCKET` point at test
locations, then screenshot the window: a script line `screenshot <full
path>` makes the app write its own main window to a PNG (no screen or
grant needed; set `DISPATCH_DATA_DIR` too, or the picture can show real
tickets), or use `screencapture -l <window id>`. Keep the data dir path
short: the wake socket path has a 104-byte limit. Hook events can be
injected by running `switchboard-hook <EventName>` by hand with the hook
JSON on stdin and `SWITCHBOARD_RECORD_ID` and `SWITCHBOARD_DATA_DIR`
set, for example
`echo '{"error":"rate_limit"}' | switchboard-hook StopFailure` or
`echo '{"tool_name":"AskUserQuestion"}' | switchboard-hook PermissionRequest`.

## Testing rules

- Core tests: dispatch with `Clock::at(ms)` and assert on state and
  returned effects. Never sleep.
- UI tests (`tests/ui.rs`): build through `with_services` with fakes,
  set `record_actions` and `embed_terminals = false`, seed the core
  directly, find widgets by label, and `run_steps(2)` after a click (one
  frame to process it, one to render). `type_text` only sends a Text
  event; call `.focus()` on the node first. Size the harness tall enough
  that everything you click is on screen. Assert on `dispatched` for
  what a click did and on the core for what it changed.
- tmux integration tests live beside the tmux adapter and in
  `tests/gate.rs`. They skip cleanly (return `None`) when tmux is
  unusable so Linux CI stays green.
- Tests that spend money or open windows are `#[ignore]`d in
  `tests/live.rs` and the agent items of `tests/gate.rs`, with the exact
  command to run each in the file's doc comment. Claude's interactive
  trust dialog is avoided by using a throwaway directory under
  `$HOME/code_repos`, which is already trusted.

## egui / eframe 0.37 gotchas

Much online material shows the pre-0.37 API and does not compile. When an
API does not match expectations, read the crate source under
`~/.cargo/registry/src/*/egui-0.37*` rather than guessing.

- `eframe::App` is `fn ui(&mut self, ui: &mut egui::Ui, frame)`, not
  `update(&mut self, ctx, frame)`. Get the context with `ui.ctx()`.
- Side and top/bottom panels are one type: `egui::Panel::top/bottom/left/right`,
  with `.exact_size(..)` and `.resizable(false)`. Panels take `.show(ui, ..)`.
  A panel's id is its salt under the parent `Ui`'s `scope_id`, so its
  stored `PanelState` cannot be written from a test by name; drag its
  `Role::Splitter` "Resize panel" node instead.
- `Id::new` and `Ui::id` are deprecated (and `-D warnings` makes that an
  error): use `Id::unique` and `Ui::scope_id`. `WidgetType` is now
  `egui::Role`.
- `egui_kittest`: `Harness::builder().with_size(..).build_eframe(|cc| ..)`.
  Import `Role` from `egui::accesskit`. A harness panics on a glyph no
  installed font has; egui's emoji fonts, which `theme::fonts()` falls
  back on, come only with `egui`'s `monochrome_emoji_fonts` feature.
- Use `GAP` and `PAD` from `ui/mod.rs` for spacing so views line up.
- `CollapsingHeader::id_salt(x)` hashes `x` into an `IdSalt` first, so
  `ui.make_persistent_id(x)` is a different id and a `CollapsingState`
  stored under it is never read by the header. To set a fold from code,
  load one `CollapsingState` and draw with `show_header` / `body`.

## Platform-specific code

The workspace lint denies `unsafe` (`deny`, not `forbid`, so one module
can opt out). Native calls (AppKit via `objc2`, `security-framework`) go
in a small adapter behind `#[cfg(target_os = "macos")]` using safe
wrapper crates. If a wrapper is unsafe, or there is none, scope an
`allow(unsafe_code)` to that one module rather than lifting the ban:
`src/adapters/dnssd.rs` (the `DNSServiceRegister` FFI) is today the one
module with it. macOS-only dependencies go in the
`[target.'cfg(target_os = "macos")'.dependencies]` table.

The bundle must be signed with a stable identity: Accessibility grants
and Keychain item ACLs are tied to the signature, so ad-hoc builds lose
both on every rebuild. `scripts/bundle.sh` has the recipe.

CI runs clippy on Linux and on macOS; a `cfg(not(target_os = "macos"))`
arm is never compiled here, only on the Linux runner. For the dispatch crate, check it before pushing:

```sh
rustup target add x86_64-unknown-linux-gnu   # once
cargo clippy --locked -p dispatch --all-targets --target x86_64-unknown-linux-gnu -- -D warnings
```

The whole workspace cannot be cross-checked this way (`aws-lc-sys` needs a C
cross compiler), so the app's Linux arms are checked by the Linux CI job alone.

## Style

- Comments say why, not what, and never narrate history ("milestone 3
  added this"). Doc comments on public items; wrap identifiers in
  backticks (clippy checks).
- Prefer simple idiomatic code over clever code. Pure functions in the
  core, small adapters, plain structs with public fields for fakes.
- Dev aids are environment variables prefixed `SWITCHBOARD_`, documented
  in the README's Dev aids section.
- Local secrets for development live in `.env`, which is git-ignored.
  Never print them.

## Working with the user

The user is learning Rust. When a change leans on a concept (ownership,
trait objects, lifetimes, `cfg`, interior mutability), explain it in a
sentence or two at the point where it matters. Milestones are one commit
each with the README and design status updated, and the app must run at
every step.
