# Changelog

Every user-visible change lands as a fragment in `changelog.d/`, not
as a line here (format in `changelog.d/README.md`). `scripts/bump.sh`
folds the fragments, with anything left under Unreleased, into a
section for the next version with the date, and `scripts/release.sh`
publishes that section as the release notes. The format follows
[Keep a Changelog](https://keepachangelog.com) and the versions follow
[Semantic Versioning](https://semver.org).

## [Unreleased]

## [0.33.0] - 2026-12-21

### Added

- A standing agent is told once when a waiting item's due time passes; a stopped agent is not started and hears it in its next session, and due times already past at the update stay quiet.
- `[supervisor] relays` lists the paired devices that carry the owner's word; their messages to the supervisor are headed as relayed for the owner, and `dispatch check` warns when the list and the guidance disagree. This changes the heading, not what Claude Code's permission check allows.
- A standing agent can subscribe to a project with `switchboard-item subscribe`, on this Mac or a paired one, and is told of each decision waiting for the owner.
- A Dispatch try gate quotes the plan's "To try" section, says which pictures show the content being tried, and takes more with dispatch evidence add; code review fix passes and rebasers keep pictures too.
- a pipeline stage may set counts = false so a ticket waiting there holds no slot; a ticket moved back to agent work without a slot (a gate's rerun, a fixer at ready) now waits for a free one instead of starting over the limit.
- a side pane with a Dispatch project's tickets, from this Mac or a paired one, showing each attempt's pictures and texts; larger pictures and attempt heads need the paired Mac updated.

### Changed

- A new supervisor's seed tells it to run each `dispatch` call as its own plain command.
- Standing agents and supervisors now run switchboard-item, switchboard-ask and dispatch by name instead of by full path, and every agent session has these and switchboard-env on its PATH; restart a standing agent or start a fresh supervisor to get the shorter instructions.

### Fixed

- A standing agent now sees a fired ticket wait at its next tool call instead of only when its turn ends, and several that fired arrive together as one line.
- A paired device is refused a dot-env file whatever the case of its name, in file reads, diffs and ticket files; a diff covers one file only.

## [0.32.0] - 2026-12-18

### Added

- A session's own window has the two side panes, with their toggles, bars, chooser and Cmd+Shift+H and Cmd+Shift+L; a file path clicked there opens in the window's own panes.
- dispatch check warns of a stage whose command gate has no command for a lane or context it can run in, naming the stage and the lane, and the stage a like gate came from.
- dispatch check warns, one line per set, when a stage names an environment set that is not granted to the Dispatch runner, and says when the runner's grants could not be read.

### Changed

- The question at a human gate after a code review lists the points the fixer skipped under a fix note, and says whether a rerun with a note can send one back.
- The Switchboard pipeline and the Orchard example pipelines name a model for every agent and supervisor, so none of them follows the machine default.

### Fixed

- Pressing Escape in a working set's "Sessions active in the last" hours field now puts the old hours back instead of saving what you typed.
- A note given with accept at a review question is now refused, with a line saying to accept without one or use fix or more, instead of being taken and read by nothing; the routes shown for the decision say accept takes no note.
- A paired device or the web page no longer receives the pins of Dispatch's worker projects and sessions in a working set, unless it asks with scope=all.
- A ticket command sent again from the same device while the first is still under way no longer reaches the runner twice and gets the first one's reply; a different answer, another device's, or the Mac's own in the meantime is refused as in_flight.
- The remote port's file and diff routes now percent-decode each path segment once, so a file with a space or a non-ASCII name can be asked for; a literal % must be sent as %25, and an encoded slash, an empty or dot segment (docs//a.md, docs/./a.md, a.md/) and a NUL are refused.
- On the web page, going Back and reopening the same session while "Earlier turns" was loading no longer merges the late turns into the reopened session or leaves it away from the newest turn.
- A disabled primary button, such as Send on the items card, now reads as disabled with a legible label, and the card's footer wraps inside a narrow pane clear of the message box.
- The edited files list names the right file when a shell write follows two `cd`s on one line and the second is relative.
- A host key that is in the Keychain but cannot be used no longer clears every paired device: the identity and pairings are kept, the Remote devices dialog says the port is not listening and why, and a "New identity…" button, behind a confirmation, is the way out.
- A session started over the control socket is given environment sets only by the Dispatch runner, and only sets granted to it; any other request that names sets is refused with the set and the grant command to run.
- With two conversations in one window, such as a session and another session in a side pane, each now stays where you scroll it instead of one being sent back toward its start on every frame.
- A git fetch or push that Dispatch runs is now stopped and counted as failed when it stalls, or after five minutes at most, instead of holding the runner for as long as the connection stays open.

## [0.31.0] - 2026-12-17

### Added

- Codex sessions and standing agents now show when they need approval or an answer. Their cards and waiting counts update on desktop, web and headset. Older sessions keep the quiet-pane fallback.
- Schedule one-time or recurring messages to standing agents and manage them from Schedules in the desktop sidebar.

### Changed

- The remote port and switchboard-mcp use the aws-lc-rs cryptography library and offer post-quantum key exchange; existing host keys are unchanged and new ones are still P-256.

### Fixed

- A session's launch token and secret environment values can no longer be read from the tmux server; running sessions are cleaned up when the app starts.

## [0.30.1] - 2026-12-17

### Changed

- A held Dispatch session starts under its project, ticket and stage (and lane, for a per-lane stage in a pipeline with several) instead of the operator's name, and an agent operator's `args` take the placeholders a stage prompt has, plus `{stage}`, `{project.name}` and `{issue.ref}`.

### Fixed

- A Dispatch command gate given by `like` now runs on agent and gate-only stages instead of failing with "no checks command"; an `argv` or `per_lane` beside `like` is ignored, and `dispatch check` warns about it.
- A short session id given to switchboard-mcp now costs a request or two instead of one per project, once the host is updated.
- The edited files list shows the right file when a shell write's path has a space, and no longer lists a path it cannot work out.
- A Dispatch clone no longer takes its source session's Remote Control name.
- Under zsh, a session whose name or argument is a single word starting with `=` now launches with it unchanged; before, the word was expanded or the launch failed.

## [0.30.0] - 2026-12-17

### Added

- Read Codex conversations, progress updates, tool calls and results in sessions and working sets, including token counts and files changed by successful patches.
- Create Codex or Claude Code standing agents from the rail with the Items pane open. Filter to Needs you and draft decisions in Codex for review before sending.
- Read Codex conversations in the web and visionOS clients and switch back to the terminal for approvals.

### Fixed

- Find Codex rollouts under CODEX_HOME, skip subagent rollouts and look up a missing transcript path on resume.

## [0.29.0] - 2026-12-16

### Added

- Open a standing agent's Items board beside its session, filter to Needs you and preview an answer before sending. Next waiting moves between carousel cards that need attention.

### Changed

- Dispatch puts tickets and decisions together, with project and state filters and a separate Runner & console tab.
- Search Settings by task with Cmd+, and open worktree settings directly from Dispatch. Both desktop themes use clearer selection and waiting indicators.
- The desktop app has a new look in both themes: a sans face for controls with the serif kept for headings and reading, teal for interaction and coral for what waits on you (they were cyan and magenta), and rounder corners.

### Fixed

- A draft note for one Dispatch ticket no longer appears on another ticket with the same decision ID.
- A standing agent's items no longer stop loading on the headset and web page when the list grows large; the oldest closed items are left out first and counted.
- The web page asks the host for much less while sessions work, waits and says so when told to slow down, and no longer shares a paired device's request limit with others on the same machine.
- The session view no longer re-wraps or jumps late each time the conversation updates; "Updating…" shows only for a read that takes more than a second.

## [0.28.0] - 2026-12-14

### Added

- The web page shows a standing agent's items in a folded section under the reply box, and a paired device with control can answer them there.
- The web page has a Back at the bottom of an open session and of an open ticket, which lands at the top of the list.

### Changed

- Each open item on a standing agent's items card now has a border of its own, so where one item ends and the next starts shows on a quick scroll.
- The web page draws an agent's answers as Markdown (headings, lists, code, quotes, links and tables), keeps a code block's sideways scroll while a session works, and says when a turn was cut.
- The Orchard example pipelines open a pull request against `{base.branch}`, tell the supervisor to choose `--keep` or `--discard` on a restart to an earlier stage and not to merge a `--base` ticket unasked, and no longer count a deploy as done when "No changes to deploy" comes with a failed stack update.

### Fixed

- Claude Code's auto mode setup offer no longer swallows the next prompt: new sessions have it turned off, and Switchboard types nothing into a pane showing it and names the dialog instead.

## [0.27.0] - 2026-12-12

### Added

- The web page has a Tickets section listing Dispatch's tickets, with each pending decision's question and options, read only.
- The web page has a Pins view that lists the files pinned in your sets, by path and project.
- The app keeps a log in ~/Library/Logs/Switchboard (two files of 10 MB at most), and Settings has Reveal log.
- The plan reviewer is given the owner's notes and reports each point; a point not done keeps the plan review from converging, and the finalize question lists what was not done or not reported.
- `dispatch decide`, `dispatch show`, the `answered` event and the Dispatch page say which points a fix note selected, or that all points were passed.
- A Dispatch pipeline can name a command to run when a ticket is parked and when it is closed (`[after]`); a failure shows in `dispatch show` and undoes neither. With a close command, a hand `dispatch close` returns `closing` and the runner finishes it.
- A `SWITCHBOARD_SCRIPT` line `screenshot <file>` writes the main window's own rendered frame to a PNG, with no screen or Screen Recording grant needed.
- A window-size <w> <h> line for SWITCHBOARD_SCRIPT sets the main window's outer size for that run (dev aid).
- The app logs which Keychain item it is about to read at startup, so a start stuck behind a password prompt can be explained.
- Dev script lines take names in double quotes, and there are new lines to place a file card, set a working set's pane widths and dismiss the local network notice.
- A standing Claude Code agent can ask for Remote Control at every launch, under its own name (standing.new, standing.remote-control, or the script lines); its card shows that it is requested.

### Changed

- The pipeline guide says which shell starts a service, that `setup`, gates and command reviewers start no login shell, and how to set up a Node version manager inside a command.
- The pipeline guide and examples say which `[policy]` keys a `.pr.toml` reads for itself, and what `trust_folders` does: Claude Code asks once per clone, and after a yes a pull request's own hooks run unasked.
- A note given with `finalize` or `continue` is now accepted when a plan review follows, and it also opens the prompt of the first later agent stage, though no code review holds that stage's work to it.
- Under a review fix note that names no point number, the fixer can skip the points the note leaves out, with a reason; they are closed, listed in the next review or rerun question, the summary and `dispatch show`, and can be sent back by id.
- Dispatch takes a note on `proceed` or `done` when a later agent stage can read it, and on a `refresh` or merge `recheck` for the rebaser a conflict starts, and says who reads it.
- A review that fails because its agent never started a turn now says when the session last reported, what it waited on and when its pane started.

### Fixed

- Dispatch brings lanes up on a machine with no git identity, and a rebase that fails for another reason than a conflict now asks with git's message instead of starting a rebaser.
- Dispatch refuses an answer to a question whose branch has moved since it was asked, naming both heads and what to do next, instead of accepting it and parking the ticket later.
- Rerunning a failed plan review starts from the copy its planner had already revised, unless a round was cut short, and the rerun question says which plan it will review.
- Arming a wait on a ticket on a paired host now takes one command: it waits up to 5 seconds for the ticket to be read instead of asking to be run again.
- A session's header stays on one row whenever the buttons it shows fit, including on a 1512-point window and its carousel cards.
- In a working set's carousel, a standing agent's items card with a question or to-do for you is now marked on the strip, and next-waiting (Y) stops on it.
- A clicked file link no longer replaces a session, items or edited files kept in a closed side pane.
- On a narrow working-set card the action row wraps instead of drawing "Terminal" over "View" and "Dismiss question".
- A dev script no longer cuts a set name to its first word when adding a card, and a failing set-secret line no longer logs the secret.
- Escape now cancels renaming a session or a working set and keeps the old name.
- After a rerun from try, a Dispatch ticket's squashed commit keeps its own message instead of taking the later fix commit's.
- A clone killed for waiting on a terminal prompt now parks its ticket with that reason even on a busy machine, instead of failing to remove its half-made job directory.
- The test suite no longer leaves tmux socket files behind; scripts/clean-test-sockets.sh removes the stale ones already there.

## [0.26.0] - 2026-12-11

### Added

- A working set's carousel has a toggle at each end of its strip that opens or closes the left or right side pane, shows whether it is open, and names the key.
- A session view has the carousel's two resizable side panes (a document, another session of the project, its edited files, a standing agent's items), toggled from the ends of its header or with Cmd+Shift+H and Cmd+Shift+L, and a file link in the session opens in one at its line.

### Changed

- Light mode now tells the page, panes, cards and message panels apart, and its muted text meets WCAG AA.
- The session view leaves the conversation more height: Stop agent sits with the header's actions, the commands and services row and the directory and id move under a More menu, the set's name, layout switch, count and strip share one row on a carousel, and the message panel opens shorter.
- the message panel's Prompt Box is one compact row (listening, Undo, Clear, Clean up, More, Send), so the panel opens shorter and the conversation gets more of the window.

### Fixed

- The main window's title bar is no longer see-through on newer macOS.

## [0.25.0] - 2026-12-10

### Added

- A working set can be shown as a carousel: one card at full size with a strip of every card and two resizable side panes for a document, another session, the files the shown session edited, or a standing agent's items.

### Changed

- on the headset, a Markdown file in a side pane, a board tile or a file window is drawn as a document, with headings, lists, task boxes, code blocks, quotes and tables, where it showed the source with only bold and links read. A button in its bar shows the source by line.

## [0.24.0] - 2026-12-10

### Added

- on the headset, a board can be shown as a carousel: one session at full size as the card its own window shows, side panes included, with the neighbours' edges in view and a strip of every tile above it. The board's window takes a session window's tall shape as the carousel is chosen. A tap in the strip or on a neighbour, or a sideways swipe on the card, moves along the board.
- on the headset, a standing agent's card offers its items in either side pane: what needs you with each option and what it does, what is answered and what is waiting. Options are chosen by a tap and sent together as the line you would type.
- on the headset, a paired game controller drives a board's carousel: the D-pad moves between tiles, LB and RB open and close the side panes, Y goes to the next session waiting on you, X deletes a word from the prompt, B starts a new paragraph in it, either trigger is held to dictate to the session shown, and either stick scrolls the conversation or the last response (held all the way over to leave the end of a conversation, pressed in to go back to it).
- on the headset, a standing agent that is not running has a Restart button on its card, which starts it in a fresh session after a confirmation. The host needs this version too; an older one says so.

### Changed

- on the headset, dragging a tile on a board's grid no longer moves the other tiles under it. A mark shows the gap it will go into: before the tile under your finger from its left half, after it from its right.

## [0.23.0] - 2026-12-09

### Added

- A working set can hold an active document card: a file path in a session card's answer or a standing agent's items loads into it, or opens in the document view when the set has none.

### Changed

- The Switchboard pipeline's supervisor answers the try gate on the owner's word, takes a message from the shepherd session as the owner's word and no other sender's, and runs each dispatch command plain from the binary's full path.

### Fixed

- A standing agent's NO_UPDATE reply to a ticket-event line is hidden like any other wake's, and the line shows as a System row in the turn before instead of a new turn (old conversations renumber); a running agent learns the new base-text sentence at its next Restart.

## [0.22.0] - 2026-12-07

### Added

- The Items card opens an item's detail and history in place, lists closed items, and marks an open item amended since you last opened it.
- `dispatch close --allow-untracked` closes a ticket whose only changes are untracked files, copying them under the ticket's directory first; close and restart refusals now list files by tree with their status.
- dispatch take --base starts a ticket from a branch, an open pull request or a commit, per lane; its diffs, questions and pull request are read against that base, and Dispatch asks before following a force push or a merged base.
- A standing agent can wait on a ticket that runs on another Mac (switchboard-item wait --on-ticket with --host), after you pair that Mac in Settings under Paired hosts.

### Changed

- Agents reading Dispatch through switchboard-mcp get replies that fit: open tickets one line each, events since a sequence, waits for a decision, stage or finish, long files in parts, screenshots as pictures, and plan review round files (also listed on the headset).

### Fixed

- Removing a ticket's tree no longer deletes untracked files when git is set to `status.showUntrackedFiles=no`.

## [0.21.0] - 2026-12-07

### Added

- Switchboard says when programs under a tmux server left from an earlier run may have lost local network access, what restarting it costs, and warns of this before an update.
- Settings can restart the tmux server: it lists what will end first, starts approved autostart services again, and resumes no agent.
- The Local network dialog's "Restart tmux server…" opens the same confirmation when the server was left from an earlier run.
- Standing agents can read an item back with its history, keep a long markdown detail on it, amend an open item, list closed items or search them, and export them, with secret values masked in everything they read.
- A standing agent can wait on a Dispatch ticket on this machine (`switchboard-item wait <key> --on-ticket <ticket>`); Switchboard types one line into its session when the ticket asks a decision, parks or closes, and keeps the wait across sessions and restarts.
- The items card takes a message to send with your answers, and every question has an "other" choice for answering in your own words; restart a standing agent so it learns both.

### Changed

- ask_supervisor says what became of a message (queued and why, typed, delivered, answered, dropped or withdrawn), the reply can be read later by id, a queued message can be withdrawn, and brief says whether the supervisor is running, idle or busy.
- A `dispatch` command that writes a record now refuses when the running runner is a different version, and says how to restart the runner.
- on the headset, a file link tapped in a card asks where to open it, as a web link does: the left pane, the right pane, or a window of its own. A link that names a line scrolls to it in a pane too.

### Fixed

- A supervisor's answer is no longer missed when Claude Code records the owner message as pasted text, which left the message delivered with no reply.
- Dispatch no longer passes a pull request while a job is being rerun or a workflow run on its head is not green, reads the checks once more before the merge question, asks rather than starting a fixer for a cancelled or timed-out job, and lists the checks it read in `dispatch show`.
- a host with a few hundred closed Dispatch tickets could no longer be reached from the headset or by an agent's `tickets` tool: its ticket list had grown past the port's 1 MiB reply cap ("the reply is over the port's body cap"). The list now carries only the decisions still open (a ticket read alone keeps them all) and leaves out the oldest closed tickets, saying how many, before it would pass the cap. The headset also stays connected to a host that refuses its ticket list and says so on the Tickets page.

## [0.20.0] - 2026-12-07

### Added

- `dispatch restart <ticket> <stage>` takes `--keep`, which runs the stage's agent again on the branches as they are, with the note opening its prompt, and then every later stage again without asking; `--discard`, which puts the branches back as before and now keeps each discarded head under `refs/dispatch/restart/`; and `--dry-run`, which shows what each would do and changes nothing.

### Changed

- A restart to an earlier stage that names neither `--keep` nor `--discard` is now refused when it would discard an agent's completed work or move a branch, with what each mode would do; one that would do neither goes ahead as before.

### Fixed

- A human gate's `rerun` now runs the stages between its target and the gate again, so a code review between them reviews the new work before the gate asks again.

## [0.19.0] - 2026-12-04

### Added

- Items card: choose answers on several items and send them together as one line, "d5 file, d6 no"; a send mid-turn waits until the agent is between turns, and an agent picks up the new instructions at its next Restart.

## [0.18.1] - 2026-12-04

### Fixed

- A ranged restart is no longer held by the clean worktree of a lane the ticket did not choose.

## [0.18.0] - 2026-12-04

### Added

- A standing agent keeps what waits on you as items it writes with switchboard-item, and a working-set card lists them by state, shows due times, and lets you answer a question by tapping an option.

### Changed

- A note given with a Dispatch answer now goes to the next agent and to the code reviewers, who hold the branch to it, or is refused with the alternative when no agent would read it; the answer, `show` and the Dispatch page say where the note goes.

## [0.17.1] - 2026-12-03

### Changed

- Dispatch fetches a pull-request ticket's branches and moves them to the pull request's new head when a resume, a rerun answer or a restart starts a stage, records both heads in the event log and in dispatch show, and says in dispatch show and the brief when the pull request has moved on; a force push still parks the ticket, now naming both heads.

### Fixed

- A note on a review question's fix answer now reaches the fixer as its scope, ahead of the findings, passing only the points it names by number; on a pull request a fix commit outside the reviewed files fails the round with the files named.

## [0.17.0] - 2026-11-30

### Added

- A standing Claude Code agent can answer a background wake that has nothing to report with NO_UPDATE; the previous reply stays, and the conversation on the Mac and web page shows a "no update" count. Existing agents learn this at their next Restart.
- Recent sessions sets have pills to choose which kinds of session they show and to hide Dispatch's unattended sessions; hiding is on by default, so sets you already have change on upgrade (the runner leaves at once, while other sessions Dispatch made earlier stay until they go quiet for the set's window; restart the Dispatch runner so that new ones are marked).
- on the headset, a web page can sit in either side pane of a card, on a board as a tile, or in a window of its own: the system's web view, with back, forward and reload, so a page a session serves on the network renders as it does in Safari. A typed address or a page opened before is chosen in a pane's chooser, a web link tapped in a card asks where to open it (left pane, right pane, its own window or Safari), a link dragged from another app drops onto a pane or a board, and a page is pinned to a board from its bar or the board's Add page.

### Fixed

- switchboard-mcp no longer waits 20 seconds on each address that does not answer a connection: it tries IPv4 first, gives each connect 3 seconds, and after a tool call moves the stored address that answered to the front.
- Restarting a running Claude Code standing agent now sends the new session its brief, with no "new conversation" notice; late events from a replaced session no longer move a card back to it or reverse a Discard or its Undo.
- A repository's first clone no longer stops Dispatch: other tickets keep moving, the waiting ticket and dispatch health say what is being cloned, and a restarted runner waits for or cleans up an earlier clone instead of starting a second one (a clone that would need a terminal prompt now fails with its reason).

## [0.16.0] - 2026-11-24

### Added

- on the headset, the Files pane has a button that clears the files that match the base again, such as those left from an earlier branch; one that changes again comes back, and the choice is kept per session.
- on the headset, either side of a card can hold the edited files, a file or another session, so one file can stay pinned on one side with the other free; the chooser lists the newest files the session wrote in any project, the files opened on the headset before, and, typed into its box, the files of every project on the host. The host serves that search at `files/find?q=`.

### Changed

- on the headset, side panes turn in 20 degrees by default (was 30); a card with its angle already set keeps it.
- on the headset, the side slot's chooser offers only running sessions unless asked for the ended ones, this project's first and the last active first, with a box that filters sessions and documents by name.
- a file a session wrote or named in another project of the host is now listed and linked for a paired device, and opens from that project; before, only files under the session's own project root were.

### Fixed

- on the headset, a code file and a diff fill their window's width instead of wrapping every line narrow; only a line longer than the window wraps.

## [0.15.1] - 2026-11-10

### Changed

- The example Switchboard pipeline keeps a facts-stage spike in the attempt's evidence directory, where the planner cites it and the implementer's first commit lands it under spikes/, so the facts stage never runs the pre-commit build; and it gains the owner's try stage, a human gate between code review and the pull request.

### Fixed

- The host now advertises itself to paired devices through the system's own Bonjour service instead of a second one of its own, so discovery no longer clashes with macOS and the record is dropped when the app quits or crashes.

## [0.15.0] - 2026-11-09

### Added

- switchboard-mcp, an MCP server in the bundle that lets an agent session watch and drive paired Switchboard hosts: a project brief, an owner channel to a project's supervisor, decisions, and runs of approved commands.
- Standing agents, Claude Code or Codex sessions with instructions, notes, a ledger and a hand-off in a directory of their own, that Restart into a fresh session and show when their instructions changed.

### Fixed

- Dispatch restart no longer refuses a ticket because a lane's repo URL changed host within the same provider (for example Bitbucket's SSH host), and a refusal now names the lane field that differs with both values.
- Typing no longer stalls while Switchboard waits on tmux; polls and sent messages run off the UI thread, and messages to one session arrive in the order sent.
- A session opens at the end of its current conversation, and says when it is loading or updating.

## [0.14.0] - 2026-11-09

### Added

- a Send button on the keys panel's top row, and the panel is slightly narrower.
- on the headset, a card window of its own has side panes that move with it: on the left the files the session edited, with the lines added and removed since the branch split from the default branch (or since the session started) and a diff window for each; on the right a slot for a document the session wrote or a second session to work beside it. The panes turn in toward you and scale with the window, each card keeps its panes, angle and sizes (set in a new Card settings sheet), and the header's rarer buttons move behind a ⋯ menu, with the keys panel button beside the message box. The host serves the list and the diffs at `sessions/{id}/files` and `sessions/{id}/diff/{base}/{path}`.

### Changed

- a chunk dictated from a device that ends in the spoken send, such as "fix the test computer send", now sends its words without the phrase; the trigger anywhere else in a chunk is still dictation.

### Fixed

- on the headset, one microphone serves every window, so the keys panel can stop dictation started in a card; a spoken send now stops dictation, as the Send button does.
- on the headset, a failed read no longer empties an open conversation, and a conversation that was cleared comes back on the next change without changing tabs.

## [0.13.1] - 2026-11-06

### Fixed

- A prompt sent by voice from a device now reaches its session while the host Mac is locked or the window is hidden; before, it vanished from the draft without being delivered.

## [0.13.0] - 2026-11-06

### Added

- `dispatch take <project> --title <text> (--body <text> | --body-file <path>) [--key <id>] [--lane <name>]...` takes a ticket typed on the command line for a project whose pipeline has `[source] kind = "manual"`; `--key` names the branch through the template's `{key}` and shows on the ticket's row, and a manual pipeline's branch templates must use `{key}`.
- A lane the ticket did not choose is now served for testing from its own tree, detached at its base, when a stage lists it in services, so a frontend-only ticket can use {services.backend}; a lane with its own repository may pin its base to a commit written `commit:<sha>`.

### Fixed

- A held stage in the joined context can be answered proceed when the project's lanes are separate repositories; the lane trees are checked on their own instead of showing as untracked in the ticket's tree.
- A lane's setup now finishes before the stage that serves the lane or runs in it starts, and the investigator's root stage sets up every lane first; a setup that fails parks the ticket.

## [0.12.1] - 2026-11-02

### Changed

- A release is published by the "Release" workflow on GitHub, run by hand from main after the bump commit merges; the bundle is signed with the hardened runtime and notarized, so a download opens without a Gatekeeper warning.
- The Orchard example pipeline settles the investigation's open questions in a facts stage before the plan, reviews the plan in two rounds (premises, then cuts), and names a model on each planning and code operator, as the plan trial found worked.

### Fixed

- pulldown-cmark 0.13.6 (RUSTSEC-2026-0433) and clipboard-win 5.4.3 (5.4.1 was yanked) in the lockfile.

## [0.12.0] - 2026-10-30

### Added

- A served lane's serve.env can name another lane the same stage serves, {services.backend} for its URL or {ports.backend} for its port; Dispatch starts that lane first, waits until it answers, and restarts the dependent if the lane is served again.
- A pipeline can set a branch template, such as {type}/{key}-{slug}, so a lane's branch follows the repository's naming convention; the default dispatch/{number}-{slug} is unchanged.
- A Dispatch lane's serve can be a list of named processes (a web process and a worker), each in its own service session; the tester gets the first one's URL once all are up, and a stop that leaves a process behind asks you; `dispatch status` lists each process, with "(no address)" for one that has no URL.
- `dispatch check <project|file>` validates a pipeline file without taking a ticket, listing every problem it finds and exiting 1 if there is an error.

### Changed

- egui 0.37: code highlighting takes the new default colours, and text fields and code blocks have a little more inner padding.
- Dispatch expands `{port}` in a lane's `serve.argv` as well as in `serve.env` and `serve.url`, so a tool that takes its port only as a flag needs no `sh -c` wrapper; an argv element that held the literal text `{port}` now receives the port number.

### Fixed

- On the headset, the boards under the session grid take the room there is instead of two rows and a scrollbar.

## [0.11.0] - 2026-10-30

### Added

- A pipeline's agent stage can carry a human gate that holds its session open while you work in it; answering proceed checks the running note and a clean tree, records the head and sends the branch on to review, and relaunch starts a fresh session on the same note.

## [0.10.0] - 2026-10-29

### Added

- The remote port serves any text file under a project's root, not only pinned ones, and each turn of a conversation names the files the agent wrote about, so a paired device can open them.
- On the headset, a file the agent names in a conversation is a link, and a tap opens it in its own window at the line named.
- Pin boards on the headset: a window of live tiles of sessions and files from any host, equal in size in a grid of two, three or four across, reordered by dragging a tile's bar, and saved, so a board opened again after a relaunch shows the same tiles in the same order; a pin button on every card and file window, and the boards listed in the main window in place of the hosts' working sets.

### Changed

- On the headset a new session card opens in portrait, 580 by 900 points, rather than wider than tall.

## [0.9.0] - 2026-10-27

### Added

- The web page shows a command or service session's runs, with the output of the one you pick and the names of the files it produced.

### Changed

- Update checks now run once a day at a spread-out time instead of hourly, send the last ETag so an unchanged release is not downloaded again, wait a day after a rate limit or server error instead of retrying, and a failed background check no longer takes an offered update off the screen.
- While the window is hidden, Switchboard checks tmux every 5 seconds instead of every second (hook events still update at once), and no longer runs `hostname` to name a new server identity.
- A pull request's branch is folded into one commit with the implementation's message.
- dispatch report prices a ticket's tokens as a labelled dollar estimate (cache included, models with no rate named) and brief shows each open ticket's running estimate; [policy] rates now takes five fields per model and overrides a built-in default table.

### Fixed

- The web page no longer leaves a gap in "Earlier turns" when the conversation grew meanwhile, no longer shows the previous session's "Earlier turns" button or error after a switch, and no longer rereads the open conversation when another session printed.
- A question an agent asked you now stays on its card when a review round, a response or a hand-off compaction is sent to it, instead of vanishing when the agent starts the turn.
- A rebase that conflicted at the ready stage of a ticket with an open pull request is now reviewed before its checks are read, and a fix from that review is pushed to the pull request.
- A runner older than the app or its CLI is now named by `dispatch health` and `dispatch brief`, restarted by the app when no attempt is open (or offered otherwise), and a prompt naming a `{decisions.*}` value the runner did not set fails the attempt instead of reaching the agent as written.
- The Mac app now gives macOS a reason for its Local Network request and names the _switchboard._tcp service, so the first prompt after this update carries Switchboard's own text, and the Automation prompt says it uses System Events to bring a session's Ghostty window to the front.
- A window saved on a larger display setup no longer aborts the app at launch; windows now open inside their display and under the GPU surface limit.
- TLS dependencies (rustls, rustls-webpki, webpki-roots) updated for published security advisories.
- A panic on a background thread no longer takes down the window through a poisoned lock, and a content read that panics reports failed instead of stopping the worker.
- The web page's reply box no longer clears text you type while a send is in flight; it removes only the text that was sent.
- dispatch's plan review failure after the app reports a run gone now says whether the app dropped the run, never heard of it (another instance or data directory), or could not say, and lists the sessions recorded for the run.
- The `pr` stage refuses a branch holding more commits than its pipeline declares (a stage with `keeps_commit` keeps its own).

## [0.8.1] - 2026-10-26

### Fixed

- A paired device sees the screenshots of an attempt that ran with environment grants again (0.7.3 withheld them, which hid every tester screenshot); the attempt now says it ran with grants, so a client can label them.

## [0.8.0] - 2026-10-26

### Added

- Settings has a "Check for updates automatically" switch (on by default) that turns off the check at launch and the hourly one, and a "What's new" view that shows the changelog, with the newest release found above the running version's notes marked as not installed.

### Fixed

- A ticket's file reaches a device up to 256 KiB and its body up to 64 KiB instead of being cut at 4 KiB; a ticket file over 768 KiB is refused before it is read (evidence files, previously 1 MiB, now share that bound).
- An evidence image up to 700 KiB reaches a device whole instead of being cut at 3 KiB; an image that grew past the limit while being read is refused as too large.

## [0.7.3] - 2026-10-26

### Fixed

- A paired device no longer sees secret values in a ticket's check logs, evidence text, body or events, which are masked like a session's screen, and images from an attempt that ran with environment grants are withheld.
- The remote port no longer reads a request line or header without limit, so a stranger on the network cannot grow the app's memory; a paired device's WebSocket frame is capped at 16 KiB.
- The remote port no longer lets one stranger on the network hold every unauthenticated connection slot: each address gets three, a slow handshake, request or body is closed at its deadline, and a connection closes after any reply to someone not yet paired, so a paired device is no longer shut out.
- One device on the local network can no longer close your pairing window or use up the pairing limit for the others: wrong codes are counted per address, an address that sends three is locked out while the window stays open, and Remote devices shows who is locked out.

## [0.7.2] - 2026-10-25

### Changed

- A pipeline file that sets a decisions dial other than ask for a human gate's decision is now refused at take and restart, naming the stage; a human gate always asks, and a supervisor's decides is how to automate it.
- A commit made in a Dispatch lane now runs the project's .githooks (set once on the clone, existing clones included), while Dispatch's own git calls still run no hook.

### Fixed

- A pipeline prompt can name `{decisions.stuck}` and `{decisions.service}`, and a running ticket's pipeline copy is no longer re-checked for unknown decision names.

## [0.7.1] - 2026-10-25

### Changed

- Concurrent tickets no longer conflict on the changelog: each change is a file under changelog.d/ that scripts/bump.sh folds into the release section.

### Fixed

- A plan review rerun after a failed attempt starts from the owner's revised copy, sends the revise note and any rerun note to its first round, and says which copy it reviews in the rerun question, in show and on the Plan tab.
- Dispatch runner children started through git (and its hooks), gh, curl, df, ps and kill no longer inherit the runner's launch token.
- A review round no longer fails as "never started a turn" when its reviewer pane was relaunched on Continue and is still starting up; Continue no longer sends the ask a second time into that pane.
- A ticket taken from the command line is now followed by the project's supervisor from the moment it is taken, and an active ticket it was missing is picked up on the next pass, with a gate already waiting delivered once.

## [0.7.0] - 2026-10-25

### Added

- The web page's sessions list opens on live sessions in one list, each row naming its project, with a search box and a Filters button for state, kind, projects and sort; the choices are remembered in the browser, a line counts the waiting sessions the filters hide, and an ended session shows how long ago it was last seen.

## [0.6.1] - 2026-10-25

### Changed

- A human gate's own question now follows the branch, diff, tree, notes and deployed lines instead of replacing them, a branch or diff line git cannot read is left out instead of failing the gate, and a `question` on the `lanes` gate is refused when the pipeline file loads.

## [0.6.0] - 2026-10-24

### Added

- Dispatch hands a human gate's answer and note to later prompts as `{decisions.<name>}` and `{decisions.<name>.note}`, empty while unanswered, and a human gate can carry its own `question` in place of the default one, so a `decisions` stage after `lanes` puts the lead's answers in the planner's first prompt.
- The web page shows a Claude Code session's conversation, turn by turn with each turn's steps folded under it, and loads earlier turns on request; on a tablet the page reads in a centred column.

### Fixed

- A review round whose prompt never started a turn in the reviewer now fails after three minutes, so Dispatch offers a rerun, instead of waiting forever.
- A reply sent from a paired device, by its Send or the web page's, now answers a session's standing ask, as one typed in the app does; a tool's `session.send` still leaves it.

## [0.5.0] - 2026-10-24

### Added

- The headset has a keys panel: a small movable window placed where the virtual keyboard goes, showing the caret's line of the prompt, with a microphone, a peek that keeps the whole prompt open above the panel, the AI pass, punctuation, a line break, a paragraph break that closes the sentence, delete and delete word, caret moves and the host's undo and redo, pressed by touch, that edits the prompt of the session being worked on after dictation.
- The remote port serves a web page: pair a phone's browser from the pairing window's QR, see the waiting sessions, read the last response or screen and send a reply.

## [0.4.1] - 2026-10-21

- Dispatch takes an issue once per project rather than once across the data directory, so a second project on the same repository can take an issue the first already holds.

## [0.4.0] - 2026-10-21

### Added

- Dispatch reports each ticket's tokens by model and agent time, per attempt, stage and ticket, in `dispatch report` and a Usage tab on the ticket page.

### Fixed

- The session page's token count counts each message once, not once per content block, skips Claude Code's synthetic messages, and names each model when a session used more than one.

## [0.3.0] - 2026-10-19

### Added

- A session can be opened from the headset: a plus button on the Sessions tab, or "New session in this project" on a listed session, opens a Claude Code, Codex or shell session in a project on any connected host paired under the control scope, in the project's root or a directory under it, with a first message for an agent; the new session's window opens on the reply. The remote port takes `POST projects/{id}/sessions` for it and lists `create` among its capabilities.
- The remote port serves Dispatch's tickets: a listing with each ticket's standing and decisions, one ticket with its body, attempts and lanes, and under the control scope a decision answered or a parked ticket resumed. The headset gets a Tickets tab on it.
- The headset reads what each stage produced: every attempt lists its notes and other artifacts, its checks log, its review rounds' findings and responses and its evidence, each opened with a tap as text or as a picture; a ticket's timeline is read from the runner's event log; and a closable ticket can be closed. The ticket list is ordered last moved first, with a menu for the order (waiting first, newest, by project), the hosts, projects and states (closed hidden unless asked) and a "waiting on me" switch.

### Changed

- The headset's conversation view follows the end as a mode: it is held at the end, nothing growing under it can leave it behind, and a button at the right edge releases it for reading; the ellipsis at the foot returns it to following. Before, a new turn that began with a tool call could push the end off screen and switch following off, and the view could jump up to the turn it last held at the top.

### Fixed

- The headset's filter menu no longer jumps back to its top every couple of seconds while open: it is rebuilt only when a host or a session state it lists changes, not on every refresh.

## [0.2.1] - 2026-10-15

### Fixed

- A first launch on a display macOS reports at an odd scale (a Sidecar
  screen) no longer aborts before the window shows: the GPU's own
  texture limit is asked for instead of egui's 8192 (#185).

## [0.2.0] - 2026-10-15

### Added

- The app's version in the Settings menu, with a check for a newer
  release on GitHub twenty seconds after launch and hourly after that.
  A newer one is offered for download, checked against its published
  checksum and the running app's signing team, and installed on
  "Restart to update", which quits, swaps the bundle in place and
  relaunches.
- The headset pairs with a discovered host by its typed code, with the
  host's key shown for a check by eye, since visionOS gives an app no
  camera.
- `scripts/bump.sh` and `scripts/release.sh`: the version, this
  changelog and a GitHub release with the signed bundle and its
  checksum.
- The host's `/info` reply names the app's version, and the headset
  shows it beside each known host.

## [0.1.0] - 2026-10-14

### Added

- The remote port and the visionOS client: pairing with a pinned key,
  sessions and working sets from several hosts, live screens,
  conversations, run output, the draft and dictation into the host's
  editor, commands under the control scope.
- The first GitHub release, built by hand.
