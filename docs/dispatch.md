# Dispatch

A system that sits on top of Switchboard the way Switchboard sits on top
of tmux and Prompt Box. This is its design, with three real pipelines
written by hand to test the vocabulary. The choices behind it are
collected at the end, under "Design choices".

The idea in one line, moved up a level: **tickets are data, sessions are
a cache.** Switchboard keeps sessions and files durable on top of tmux
and shows which agents are waiting. Dispatch keeps tickets, attempts,
decisions and resource holds durable on top of Switchboard, and shows
which tickets are waiting on you.

## The boundary

Switchboard stays the console and the process host. Dispatch is the
scheduler and the policy. Dispatch knows nothing about tmux,
transcripts, hooks, or panes; it only ever says "make a project at this
root in this space", "start a plan review with this definition", "send
this prompt", and asks "which sessions are waiting, what state is this
run in, what did this command exit with". Switchboard knows nothing
about tickets, GitHub, worktrees, or what "ready" means.

That mirrors Switchboard and Prompt Box: Prompt Box knows nothing about
sessions, Switchboard nothing about the voice runtime, and the join is
one small port (`PromptSink`). The join here is a **control port**: a
Unix socket beside the wake socket with a narrow wire contract (see
"Control port"). Dispatch is a separate process talking over it. One
process owns each data directory, and you can always drop into the real
window and see every card, because Dispatch draws nothing of its own.

Dispatch's own state lives in its own data directory
(`~/Library/Application Support/Dispatch`), one record per ticket,
written the way Switchboard writes records (temp file, fsync, `.bak`,
rename) under a single-writer lock file. Slow external work inside a
runner step, such as removing a closed ticket's tree, runs with that
lock let go, and the record is read again before the next write. It
never writes into a repository's own dot-directories; only the agents
commit code. Same hard rule as Switchboard.

Workspaces in Switchboard are a presentation boundary, not a filesystem
boundary: two tickets' agents can read each other's worktrees. Dispatch
does not pretend otherwise. Isolation between tickets is that each has
its own worktree and branch, and that an operator's guidance names the
worktree it may touch.

Invariant: Dispatch runs only commands written in a pipeline file in
its own data directory, never a command a repository declares, the way
Switchboard never runs a project's `project.json` entries without the
user's approval of each. What a pipeline's command then calls inside
the repository is the repository's code, running with the user's
authority; Dispatch reduces that exposure rather than removing it. The
trees it hands that code live under `~/.dispatch/worktrees` (the
`dispatch worktrees` setting; a pipeline may name its own), never under
the data directory, whose path on macOS holds a space that a
repository's tooling may not survive, and a root holding whitespace or
a shell-special character is refused at `take`.

With `[policy] confine = true`, the pipeline commands Dispatch runs as
its own children (a lane's setup, command gates, a review round's
checks and command reviewers) run in a sandbox that allows writes only
to:

- every tree of the ticket, and the primary tree;
- for a deploy of a lane's base and its setup, the project's base
  tree;
- the attempt or round directory the command reports into;
- the lane's `writable` paths, where its tools keep their caches
  (`~/.cargo`, `~/.cache/uv`, `~/.npm`); a root-context command gets
  those of every lane whose tree it has (the ticket's lanes, and a lane
  at `.` even before lanes are chosen);
- a base set that is always allowed: the system temp directory, the
  devices a shell and a pty need (`/dev/null`, `/dev/tty`, `/dev/fd`,
  `/dev/ptmx`, `/dev/ttys*`), and a linked worktree's own git directory
  (`<clone>/.git/worktrees/<name>`, which holds its index), never the
  clone's shared `.git`.

Reads are not limited. `network = "deny"` (the policy's, or a command
gate's own) closes connections off the machine and keeps loopback, so
a test that talks to a local database still runs. A denied write fails
the command with `EPERM`, and the check's log (`checks.log` for a gate,
the `stderr` file for a reviewer) starts with a header naming what the
command could write and ends with the kernel's `deny(1) file-write-…
<path>` lines for it, when they have reached the unified log by the
time the command exits (the script asks twice, a second apart; the
kernel writes them on its own time). A denied setup parks the ticket with the same
header and lines in the reason. A project that works in place (`root`)
is protected less: its tree is the user's own checkout, and that is
writable. On macOS the mechanism is `sandbox-exec`; on any other
platform the command runs unconfined and its header says
`dispatch: unconfined (no sandbox on this platform)`.
`spikes/11-gate-sandbox/README.md` has the profile and what real
toolchains need: `setuid` programs such as `/bin/ps` cannot start
inside it, and creating a keychain fails, so a suite that does either
cannot be confined. Agents' panes and `serve` services are not
confined; they run in Switchboard.

## Objects

- **Ticket.** The unit of work. Its identity is its source identity
  (below) plus a Dispatch id. The record holds the source snapshot, the
  pipeline name and version it was taken under, the lanes, the current
  stage, every attempt, every decision, the resource holds, the queue
  rank, and the usage counted so far.
- **Source identity.** For a GitHub source, the repository and issue
  number. For a task file, a hash of the task line's text with the
  marker removed and whitespace normalised; moving the line does not
  make a new ticket, editing its text does. A ticket is taken once per
  identity in a project; another project on the same repository may
  take the same issue. The text as it was when taken is
  kept on the record, so what an operator was told is always known.
- **Lane.** One repository the ticket touches: a worktree, a branch,
  and the Switchboard project made for it. A lane with no worktree
  directory works in place on a branch and holds a repository lock
  (below) for as long as the ticket owns files there.
- **Root context.** Every ticket also has a Switchboard project at the
  pipeline's root, used before lanes exist and for joined stages. For
  a single-repository pipeline it is the repository; for Orchard it is
  the workspace directory. Agents run there before any branch is cut
  and are told to write nothing but their notes.
- **Pipeline.** Per project, a list of stages. A stage names an
  operator, a prompt, which context it runs in (the root, each lane,
  or all lanes joined), and a gate that says when it is done. When a
  ticket is taken, the pipeline file is copied whole into the ticket's
  directory, and the ticket runs from that copy until it finishes or is
  restarted (`dispatch restart`, below); editing the project's file
  changes only tickets taken afterwards and tickets restarted after the
  edit. A stage added to the file (a `decisions` gate after `lanes`)
  reaches a ticket already in flight only through `dispatch restart
  <ticket> <stage>`, which a project that works in place refuses (a
  ranged restart needs a branch to reset), so there it reaches only
  tickets taken afterwards.
  Reviewer definitions are installed into Switchboard under
  `Dispatch: <operator>@<content hash>`, so an edited definition is a
  new name and a run in flight keeps looking up the one it started
  with. Switchboard drops a `Dispatch: ` definition on the next install or
  launch once no unfinished run names it, so its settings hold the
  in-flight ones and the newest. A finished review whose definition is
  gone refuses a further note or handoff.
- **Attempt.** One run of one stage in one context. Every launch,
  gate command, file, and result belongs to an attempt, which is why
  a restart can tell what was already done. A failed or abandoned
  attempt stays on the record; a new one is only made by a decision.
  Attempts come in three kinds, with different completion rules:
  *agent* (one fresh session and a named output), *workflow* (a
  Switchboard review run, complete when finalized), and *gate-only*
  (no session: a command, an external fact, or a decision).
- **Operation.** One request to Switchboard, with its own id, kept in
  a ledger on the ticket record: what was asked, when, and the reply.
  An attempt owns several operations (a project, a session, a
  command). The operation id is the correlation field: Switchboard
  stores it on whatever record the request made, and answers
  `find {op}` with it, so recovery never depends on notes text.
- **Gate.** How a stage is known to be done. Three kinds:
  - *command*: a command run once for the attempt, in a named
    context, exiting zero; the result is bound to the commit it ran
    against;
  - *external*: a fact read back from Switchboard or a provider (a
    review run's state, a PR's checks at a head revision);
  - *human*: a decision with an answer.
- **Operator.** A named role: an agent kind and model class, guidance,
  a budget, and a definition of done. A reviewer operator is a
  complete Switchboard `WorkflowDefinition` (the prompt templates and
  the no-feedback sentinel), installed into Switchboard under a
  prefixed name when the pipeline is loaded.
- **Decision.** A point where a human would normally answer. Each has
  an id, the ticket and stage, the options, an operator's
  recommendation when there is one, and a state: pending, answered
  (with the answer, who gave it, and when), or cancelled. Answers
  arrive through `dispatch decide`. Every decision is logged whether
  you took it or the policy did.
- **Resource.** Something only one ticket can hold at a time: a shared
  test stack, an in-place repository. Holds are on the ticket record,
  taken under the writer lock, and survive both processes restarting.
- **Queue.** An ordered list of tickets per project, on a Dispatch
  record, reordered by `dispatch queue`. Dispatch takes from the top
  whenever a slot is free.

## Records and recovery

Dispatch never asks Switchboard to do anything it has not first written
down. The sequence for every operation is: append it to the ledger with
a fresh operation id and state `sent`; send the request with that id;
append the reply. Every port command that creates something takes the
operation id and stores it on the record it makes (a field on the
session record, the project, the space, the working set, the workflow
run, and on the run's reviewer and planner sessions), and Switchboard
persists that record before it runs the effect that launches anything.
That ordering is a requirement on the port, not a hope: the port's
tests assert it.

On start, Dispatch reads every ticket, then reconciles each operation
in the ledger with no reply against Switchboard's `find {op}`:

- Not in the operations log, for a creation: the log entry is
  written before any effect, so an absent entry means nothing ran.
  The operation is `lost`, the attempt fails, and the stage is retried
  only through a decision. For the other command classes, see the
  port: idempotent ones are sent again, non-replayable ones become a
  decision, except a nudge, which is recorded before it is sent and is
  neither repeated nor asked about; see the control port.
- In the log but the record removed: someone removed it in the
  window, which is allowed; Dispatch-owned records carry a visible
  "Dispatch" mark and their notes say which ticket they serve, but
  nothing stops a removal. The attempt is failed as `removed by hand`
  and a decision shows it. Any pane the removal killed is treated as
  stopped without completion evidence.
- Found: the record exists, which proves persistence, not launch.
  Dispatch reads the record's own state (host liveness, last exit,
  the run's state) and records the operation as whatever that says:
  `launched` if a pane exists or existed, `failed` if the record is
  there but the launch never happened (Switchboard's own reconcile
  marks a record whose pane never appeared). A review run found in
  `Starting` with no planner clone is waited on while `op.status`
  says `in progress`, and failed once it says `interrupted`.

A live session is observed, never resumed, never sent to. A session that
is gone is judged by the attempt's completion evidence (below), never by
the mere presence of a file. A check or command reviewer a previous
runner left running is stopped by its recorded process group before the
gate runs again, before a lost reviewer fails its round (so a rerun
never starts beside it), or before its attempt is cancelled (see
"Runner children"). Resource holds are read
back from the records; nothing is released on restart. Switchboard's own
restart is covered by the same reads: every record the port made is an
ordinary Switchboard record that its reconcile treats like any other,
and launches nothing.

Closing a ticket is a sequence from a saved intent, as parking is.
`dispatch close` (or the port's `close`, or the page's Close) refuses
while an attempt is open (park first, so the cancellation sequence
runs) or a tree has changes, before anything is written; the preflight
reads each lane with a repository of its own on its own terms and the
ticket's tree with those lanes left out, since a clean nested lane is
untracked content in the outer tree. The refusal lists the files on one
line, grouped by worktree (`lane backend (/path): src/a.rs (modified),
notes.txt (untracked); tree (/path): ...`), each with its status in
words (`untracked`, `unmerged`, `staged`, `modified`, or `staged,
modified`), tracked changes first and at most ten per tree, the rest
counted; a control character in a name prints as `?`. When every change
is untracked it says the owner can run `dispatch close <ticket>
--allow-untracked`. That flag, the owner's alone (see "The actor"),
lets the close through when every change in every tree is untracked:
each such tree's files are copied to
`tickets/<id>/untracked/<now_ms>/tree/` or `.../lanes/<name>/`, relative
paths kept, directories `0700`, a symlink made again as a link and a
nested repository copied whole; only once every file copied are they
deleted from the tree, which is then removed, still unforced. The copy's
directory is saved as `close.untracked_kept` before anything is deleted,
`close` prints it, and it stays until a person deletes it: neither the
evidence sweep nor `--drop-evidence` touches it. A failed copy is taken
away again and the tree kept. A tracked change, even one made after the
copy, still refuses the removal (`--allow-untracked covers untracked
files only`). Ignored files do not count and go with the tree, as do
empty directories and FIFOs, which status never lists. The flag is kept
on the intent as `close.allow_untracked`, so a later pass finishing the
close copies too; a closing ticket only gains it (and one whose trees
were already kept has them tried again), and a retry on a
closed ticket takes the latest call's value, so the page's Remove trees
or an agent's plain `close` never copies under an earlier flag. The
removal runs with `-c status.showUntrackedFiles=normal`: with that key
set to `no` in a repository, git's own check would delete untracked
files without refusing. Then the ticket is written
`closing` and moved from the project's `queue` to its `closing` list.
`dispatch close` goes on to run the rest itself; the port's `close`
answers with the ticket `closing` right there, because the rest asks
Switchboard's control socket, and Switchboard's page is waiting on the
reply on the thread that answers it. Every pass runs the rest from the
flags on the record until it is done: unanswered requests resolved (a launch Switchboard is still
working on holds the close until it answers, and recovery parking the
ticket does not undo the intent to close), every process read back as gone,
the pipeline's `[after] close` command run and waited for, when it has
one, pending decisions cancelled, the session unmarked once Switchboard
answers, each lane with a repository of its own removed from its clone
with `git worktree remove` and then the ticket's tree, never forced,
the card taken off the set by a `set.sync` on the project's record,
and only then `closed`. The branch, the ticket's directory, the
record and its Switchboard projects stay. A later take of the same issue
deletes a kept branch that has nothing beyond its base, and asks
`reuse | fresh | park` about one that has commits (see Decisions);
`dispatch close` lists the branches it keeps. A ticket past its last stage
closes the same way; there a refusal by git does not hold the close,
it is recorded as the trees kept, with git's refusal and the tree's
files listed as above, and `close` on the closed ticket tries the
removal again (with `--allow-untracked`, copying untracked files
aside first). A closing ticket starts nothing, cuts no
tree, cannot be resumed, and counts against neither `slots` nor
`waiting_on_me`, on the page as in the scheduler: the runner reports
its pending decisions as `cancelling`, and recovery on a closing
ticket fails a lost launch without parking it or asking. A card left on the
set with nothing else to show (a close stopped before the project was
saved) is cleared on the next pass under that ticket's ledger.

Restarting a ticket is the way to give it a fixed pipeline. `dispatch
restart <ticket> [<stage>]` puts the ticket at its current stage, or at
an earlier one named, under a fresh copy of the project's live file
(`<project>.pr.toml` for a ticket from pull requests). It is checked
before anything is written, and refused for a closing or closed ticket
(that is a retake), for one still parking, for a live file that is
missing, does not parse, names another project, lacks the stage, adds a
stage before it that the ticket never ran (the refusal says to restart
at that stage, for a ticket that can take a ranged restart), drops one
of the ticket's lanes, or changes a lane's `path`, `repo`, `base` or
`remote` or the project's `repo`, `base`, `remote` or `worktrees`, and
for a stage after the current one. A lane's `repo` counts as unchanged
when the live URL names the same repository (the same `owner/name`) on
another host of the same provider, such as Bitbucket's
`ssh.bitbucket.org` for `bitbucket.org`, however the URL is spelled; a
change of provider is refused. The refusal names each differing lane
field with its old and new values, any user or password removed from a
URL. The project's `repo` stays strict: it is compared as text on the
pipeline's `project` table, not through that same-repository reading. A
stage only the live file has may be the target when every live stage before it was run and the first
live stage after it that the ticket has is its current stage or an
earlier one: the ticket is put there, and the work from that following
stage on is discarded, as for an earlier stage. When the live file
lacks the current stage itself (renamed, say), the refusal says so
rather than calling the target later. Then the intent is saved on the
ticket together with `parking`, and the park sequence runs: open
attempts cancelled, every process read back as gone. Only then, on that call or a later pass, does
the restart apply; until it does, `dispatch restart` says the runner
finishes it. Stages are mapped by name into the new copy, which is
written beside the old ones as `pipeline.<n>.toml`; the first copy is
never rewritten. A stage named earlier than the current one discards
the later work: every completed attempt from that stage on is
cancelled as discarded, with its decisions and the stages' decisions
(an answered `lanes` question too, which chooses every lane again), and
each branch (the ticket's tree, and each lane with a repository of its
own) is reset with `git reset --keep` to the head it had as the ticket
last advanced into that stage, with the lane's base, bring-up record
and conflict put back as they were then. A ticket records those heads
on every advance (`entered`). A reset is only needed when something
after the target can have moved a branch: an agent, workflow or review
attempt in the discarded range, in any state (a failed or cancelled
agent may have committed), or a rebaser after the entry. Without a
recorded head, a branch is left where it is when nothing after the
target can have moved it, or when it has no commits beyond its base and
a clean tree; otherwise the restart is refused, and the refusal names
the branch and says whether it moved, has uncommitted changes, is
mid-rebase, is off its branch, or could not be read; uncommitted
changes are listed by worktree and status as a close's refusal lists
them, the ticket's tree called `root`. This rests on an
assumption: a gate-only stage's command is taken not to commit, so its
attempt does not count, and a commit such a command does make is kept
and recorded in the new entry. A ranged restart is refused for a
project that works in place. A ticket from pull requests reviews
someone else's branches, which are never reset: its ranged restart goes
ahead only when every branch it would move already stands at its target
head, so nothing moves, and is refused, naming the branch that moved,
otherwise (a tester that committed, or a push picked up at a gate since
the entry). A branch moved by hand between the command and the apply
holds the restart with the same refusal. Each
branch is checked (on its branch, not mid-rebase, clean) before any
moves, and each reset is saved as it lands; a refused one parks the ticket with git's reason and
the intent kept, `resume` refuses while a restart is held, and
`dispatch restart` again carries it on. A restart at the current stage
discards that stage's completed attempts too, gate-only ones included,
and keeps the stage as brought up, so no bring-up runs. A lane whose
`setup` differs between the copies runs it again: before its next
agent, and before the checks a `check` answer starts, where a failing
setup fails the checks (with `check` offered again) rather than parking.
No agent of the stage launches until its `rerun` question is answered,
unless the restart gave `--note`: the note is the answer, so the agent
launches without asking and `check` is not offered; restart without a
note to run the checks on the same work. Without a note, an attempt
that failed at its checks, an agent attempt cancelled or
discarded with its checks started, and a code review cancelled mid-check
before its rewrite are offered `rerun | check | park`, so `check` runs
the new gate on the same head; any other attempt, a finished code
review included, is offered `rerun | park`.

A restart to an earlier stage takes a mode. `--discard` is the reset
described above. `--keep` leaves every branch where it is: no head is
reset, no entry is written (a later `--discard` still goes back to the
heads the ticket first entered the stage with), and it is allowed on a
ticket from pull requests whose branches moved and in a project that
works in place, since it moves nothing. Every completed attempt in the
range is cancelled as `superseded by restart at <stage>`, except the
`lanes` gate's, whose answer stands with every lane as chosen, since
the work kept was built on it; a restart that should choose the lanes
again is `--discard`. The target's agent is sent back with the note, or
without one with "restarted to build on the work already on the
branch", and its first prompt opens with a paragraph: the note, that
the branch already holds the earlier work, the previous attempt's notes
and each superseded later stage's notes or review summary, and, where
the stage after a folding code review has a commit limit, to amend the
last commit or add a `fixup!` commit rather than a plainly named one
(`Fold` keeps a plainly named commit as its own; `One` squashes every
commit). Each later stage then runs again when the ticket reaches it,
without a `rerun` question; a human gate asks its question again. A
restart to an earlier stage that names neither mode is refused when its
discard would cancel a completed agent, review or workflow attempt or
move a branch, or is itself refused; the refusal lists what each mode
would do and says to add `--keep` or `--discard`. One that would do
neither goes ahead as a discard. A held restart carried on keeps its
mode, and once it has reset a branch another mode is refused.
`--dry-run` prints the same listing for the mode named, or both, and
writes nothing; with a restart held it says it is advisory, since the
apply checks again. Before a discard moves a branch, its head is kept
under `refs/dispatch/restart/<ticket>/<asked ms>-<root or lane>` (the
reflog alone keeps an unreachable commit for about 30 days); a ref
that cannot be written holds the restart with nothing moved, and the
reset names the ref. Nothing pushes these refs.

`dispatch restart <ticket> [<stage>] --note <text>` (or `--file
<path>`, read as `decide --file` reads one) hands the target stage's
next agent a note, as a human gate's send-back does: each context the
stage ran in gets the note, followed by where that context's latest
attempt left its notes, and the prompt of the next attempt carries it.
A note is refused before anything is written at a stage that runs no
agent, and at one that has not run on the ticket. A restart held across
passes keeps its note; `dispatch restart` again replaces it when it
gives one and keeps it when it gives none. A completed attempt the
restart discards at the target stage quotes the note in its
cancellation reason, so a park before the agent launches loses nothing
there: the `rerun` answer after the resume puts it back. A failed
attempt, or one the restart's own park cancelled, keeps its own reason,
so such a park drops the note and `dispatch restart` gives it again.
Attempts at later stages in the range carry no note. The note survives a detour through `deploy` too. A parked ticket
holds nothing, so at `try` its stack is taken again and `deploy` runs
again behind `rerun`, since another ticket may have deployed in
between; an active ticket keeps its holds through the restart, except
one a secret was made under, which the park behind the restart deletes,
so that ticket deploys again as well. A gate-only stage opens its
watch or question again at once, and after a ranged restart the reset
branches are brought up on re-entry, as on any stage entry. Failures
under an earlier copy do not count against `max_reruns`.

Ticket and project records carry a `version`. Every read goes through
`store::read_ticket` and `store::read_project`, which refuse a record
from a newer `dispatch` and bring an older one up through
`store::migrate`; every write stamps the current version and refuses
to write over a newer one. Version 2 adds a ledger operation's
`settled` flag, which older records had only as recovery's verdict in
`error`; the migration reads it from those words. Version 3 adds a
lane's `pushed`, the head a refresh last pushed, which older records
never had and read as absent. Version 4 adds a code review attempt's
`carried_from` and `rework`, and a lane's `refreshed` gains `commits`,
`notes` and `at_ms`, all read as absent in older records; a send-back
note now lives on the attempt. Version 5 adds a code review attempt's
`rewrite`, absent in older records. Version 6 adds a review round's
`dirty_since_ms`, the time a pass first found the tree dirty after the
response settled, absent in older records; a round caught mid-wait
starts its clock on the first pass after the upgrade. Version 7 adds an
attempt's and a round's `nudges`, empty in older records. Version 8
adds a gate run's `group`, the check's process group as started, and
an attempt's `orphans_killed`, both absent in older records. Version 9 adds
a lane's `conflict`, a rebase that stopped and has not been brought up,
and the `conflict` and `after` of a lane's `refreshed`, the conflict a
bring-up resolved and the head it reached; all are absent in older
records, so a bring-up recorded before the upgrade gets no resolution
review.
Version 10 adds a rewrite's `stale` and `message`, empty and absent in
older records.
Version 11 adds a conflict's `at_ms`, 0 in older records. Version 12
adds a ticket's `restarts`, `restart` and `entered`, empty and absent in
older records. Version 13 adds a project's `supervisor`, a decision's
`refusals`, a ticket's `state_by` and its source's `taken_by`, all
empty or absent in older records.
Version 14 adds a ticket's `holds` and `services`, empty in older
records.
Version 15 adds an attempt's `secret` and `forgotten`, empty in older
records. Version 16 adds a gate run's `lost_since_ms`, absent in older
records. Version 17 adds a project's `supervision.refusals`, empty in
older records. Version 18 adds a reviewer run's `group`, a command
reviewer's process group as started, and an orphan kill's `reviewer`,
the command reviewer it stopped (absent for the checks); both are absent
in older records, so a command reviewer started before the upgrade and
lost to a restart is failed with nothing killed.
Version 19 adds an attempt's `revisions`, the plan review rounds the
owner opened with a `revise` answer to `finalize`, each
`{round, by, at_ms}`; empty in older records.
Version 20 adds a ticket's `tree_refreshed`, the tree's last bring-up
to the project's base, and a stage entry's `tree_refreshed`, the
ticket's as the stage was entered; both are absent in older records.
Version 21 adds a project's `base_tree`, absent in older records.
Version 27 adds an attempt's `evidence` and a close's `closed_ms` and
`drop_evidence`, absent in older records.
Version 29 adds a service record's `pointed_at`, the record of each
lane its `serve.env` names that it was launched against; empty in
older records.
Version 30 adds a service record's `process`, the process of the
lane's `serve` list it runs, and `group`, its pane's process group as
read while it ran; both are absent in older records.
Version 35 adds a restart's and a restart intent's `mode` (`keep` or
`discard`) and a head reset's `saved_as`, the ref its old head was kept
under; all are absent in older records, and a ranged intent without a
mode applies as a discard.
Version 39 adds a ticket's and a stage entry's `bases`, the bases
`take --base` recorded (see "A ticket on another base"); they are empty
in older records, which every context reads as its pipeline's base.
Version 40 adds a rewrite's `author`, the commit a `one` rewrite left;
it is absent in older records, whose folds a later `one` fold does not
recognise.
Version 43 adds a ticket's `park_command` and `park_held` and its close
progress's `command`, the runs of the pipeline's `[after]` commands;
they are absent in older records, which ran none. A build that would
drop them refuses the record, or it would start a command again.
Version 45 adds `pictured` to an attempt's `evidence`, the content its
pictures show; it is empty in older records, whose pictures' content is
unknown.

A runner cannot read a record that a newer build wrote at a higher
record version, and one record it cannot read takes its whole `status`
down. The command line does not try to tell whether the two builds'
record versions differ: a command of its that writes a record is refused
while the running runner is another app version: `take`, `decide`,
`park`, `resume`, `close`, `subscribe`, `unsubscribe`, `restart` without
`--dry-run`, `report` with `--refresh`, `queue <project> <ticket>...`,
`worktrees <path|--migrate>` and
`supervisor <project> --fresh|--resume|--kill`. The version is
`runner.json`'s `build`, compared with this command's as `health`'s
build line compares them; a blank build is another version. "Running" is
a connect to `dispatch.sock`, which every runner binds before its first
pass: only "not found" and "refused" mean no runner, and a connect that
fails any other way keeps the refusal. The refusal names both versions,
says nothing was written, and names `dispatch runner restart` (by full
path for a supervisor that is past or whose seed is stale), and for a
runner started in a terminal the `dispatch run` to stop first with the
pid `runner.json` last recorded; a caller who may not restart the runner
is told to ask the owner. It exits 1 before the command reads a `--file`
or calls Switchboard, and no flag overrides it. Reads are never refused,
and neither are `run`, which `runner.lock` already stops, and the
`runner` verbs, which are how it is fixed. The app's verbs and the MCP
`decide` need no check: they send a request over `dispatch.sock`, and
the runner writes with its own build.

A project's record (`projects/<project>.json`) holds, besides its
space, set and queue, its supervisor (see "Supervisor"): `supervisor`
is `{project, workspace, current, past, intent, op, error}`. `current`
is `{session, seed_hash, created_ms, model}`, where `session` is
Switchboard's record id, never a resume handle; `past` keeps every
session it replaced, each with `replaced_ms` and why (`fresh` or
`kill: <reason>`); `intent` is a fresh asked for through the port and
not yet carried out; `op` is the one request to Switchboard in flight
for it, written before it is sent and its reply after, as a ticket's
ledger is, and recovered at start the same way. A ticket's `state_by`
says who made its last park, resume or close and its source's
`taken_by` who took it: `supervisor`, or absent for the owner and for
Dispatch itself.

The project's `base_tree` is where a deploy of a lane's base runs,
recorded the first time the tree is made (`base-<project>` under the
worktree root). The recorded path wins from then on, so a deploy
running there keeps its cwd when the root moves. Nothing rebuilds it at
start: the next base deploy adds a missing tree again at that path,
first dropping a stale entry with `git worktree remove`, never
`prune`. `dispatch worktrees --migrate` moves it under the new root as
it moves a ticket's tree, and leaves it, saying so under the project's
name, while a base deploy runs in it or when the project's pipeline
names its own `worktrees`.

### The event log and the runner's status

Two files in the data directory are logs and status, not records, and
neither goes through `migrate`.

`events.jsonl` is the event log the supervising commands read
(`dispatch events`, `dispatch wait`). Each line is one JSON object,
`{"v":1,"seq":N,"at_ms":…,"ticket":…,"project":…,"stage":…,"kind":…,"text":…}`,
with `attempt`, `decision`, `head`, `url`, `voids`, `by`, `conflicts`
and `actor` when they apply. `actor` is `supervisor` on a `taken`,
`parking`, `resumed`, `closing`, `answered` or `refused` a supervisor
session caused, and absent for the owner; the text of the first four
ends `(by supervisor)`. `refused` is a supervisor's answer to a
decision outside its `decides`, saved on the decision, which still
waits, unless the running runner is another version; then the command
gets the version refusal and nothing is saved. `by` and `conflicts` are only on
`refreshed`: `conflicts` is 0 for `git`, and is absent for a `rebaser`,
`hand` or `stopped` bring-up with no conflict recorded.
There is one writer, `store::write_ticket_stamped`, at the one place a
ticket is written (`Runner::save_ticket`, `decide`, `request_park` and
`resume`): it reads the record being replaced, diffs it against the
new one (`events::between`), appends what changed and syncs it, and
only then writes the record. Ledger entries, settle counts, polls and
`updated_ms` make no event, so the runner's several saves per pass
stay quiet. The same writer moves `updated_ms` only on a change other
than poll bookkeeping (settle counts, idle-poll counters, a pull
request's `checked_ms`), so every write that logs an event moves it,
and a record equal to the one on disk is not written at all. The
`seq` is global, taken from the file's last complete line under the
writer lock; a torn last line is closed with a newline and skipped by
readers.

The order with the record's rename makes a crash between the two a
duplicate, never a miss: the event is on disk, the record is not, and
the next pass does the transition again and logs it again. A write
that fails without a crash (a full disk, a permission change) appends
a `void` naming the seqs it had appended, and readers drop those. If
the `void` cannot be appended either, the record's error is still the
one returned and the withdrawn events stand; `wait` confirms every
match against the record, so it never returns one. A match whose
write may still be in flight, appended but not yet renamed in, is
held until the record bears it out, passes its write, or its `void`
is read. An append that
fails refuses the record's write, since the transition would
otherwise never be logged. Text is built from record fields only (ids,
heads, stage names, a decision's question and options, a failure's
reason), capped at 512 bytes. The log is never rotated, and tickets
written before it existed have events from their next transition on.

`runner.json` is `dispatch run`'s status, replaced after every pass:
its pid, start, last pass and how long it took, the last success and
latency of a call to Switchboard, the failures of calls to Switchboard
and the PR providers in the last hour (time, ticket, the error's
text), and per ticket the last time the runner got on with it (a call
for it that succeeded, or a step that finished without an error).
`dispatch health` reads it, never taking `runner.lock`, and folds the
failures that repeat for one ticket with one error into one line with a
count (`--verbose` lists each).

The "never resume automatically" rule holds on both sides. New
launches happen because the scheduler finds a runnable ticket at the
top of a queue with a free slot, which is the same thing it would have
done had it not restarted, and never because it wants to finish an
interrupted attempt.

## Stage semantics

- A stage runs in one of three contexts. `root` is the root context.
  `each` runs once per lane, in parallel, and the ticket advances when
  every lane's gate passes. `joined` runs once in the root context
  with every lane's worktree path and head commit named in the prompt,
  after every lane's agent has stopped and every worktree is clean; a
  dirty worktree is a decision.
- An *agent* stage names an operator and the artifacts it `writes`.
  Every attempt is a fresh Switchboard session in the stage's
  context, with the ticket's earlier artifacts named in the prompt.
  Fresh per attempt costs more and keeps each stage honest about what
  is on disk. Ordinary stage operators are Claude Code: its Stop hook
  is the only completion signal Switchboard has that means "the agent
  finished its turn". Codex takes part only as a workflow reviewer,
  where the workflow reads the file it writes.
- **Artifacts are named and per attempt.** A stage's `writes` lists
  artifact names; each expands in the prompt to a path
  `<ticket>/<stage>/<attempt>/<context>/<name>.md` under Dispatch's
  data directory. `{inputs.<name>}` is the artifact of that name from
  the most recent completed attempt that wrote it, among this lane's
  attempts and those of stages that run in one context, so PTA's
  `render` reads `{inputs.plan}` written by `draft`, and Switchboard's
  `implement` reads the `plan` that its own lane's review finalized.
  A new attempt cannot find a stale file already settled, and parallel
  `each` attempts never share a file. Earlier artifacts are read-only
  inputs; a stage that changes one writes its own copy.
  `{inputs.<stage>.<name>}` names the artifact of the latest completed
  attempt of that stage: in this lane, when the stage runs per lane
  (`each`, or more than one lane), and unset when this lane has none.
  A root or joined stage that names a file only a per-lane stage
  writes, through either form, is refused when the pipeline loads. An
  agent session also gets each input its prompt or its operator's
  guidance names as an environment variable set to the path (never
  the contents), on every spawn including a resume:
  `DISPATCH_INPUT_<NAME>` for `{inputs.<name>}` and
  `DISPATCH_INPUT_<STAGE>_<NAME>` for `{inputs.<stage>.<name>}`.
- **A secret artifact lives only through its hold.** A gate-only
  command stage may mark an artifact `secret` (a generated test
  user's credentials, say). Dispatch never reads it: the port refuses
  to serve it, `show`, the report and the event log list its name
  only, and Switchboard's ticket page draws it as a label with no
  button. The attempt directory is made 0700 before the command runs
  and the file 0600 after it exits 0. The file is deleted, and a
  `forgotten` event logged with the reason (`<resource> released`,
  `attempt failed`, `attempt cancelled`, `attempt replaced`, `parked`
  or `closed`), when the ticket leaves the
  run of stages its stage's `needs` resource covers (a later run of
  the same resource makes it again), when a newer
  attempt of the stage completes or its attempt fails or is cancelled,
  and when the ticket parks or closes. A restart rides on a park, so it
  deletes the secret too, and lets go of the hold the secret was made
  under: the restarted ticket retakes it, which asks to run the range's
  earlier stages again (the one that writes the secret among them)
  before anything reads it. An attempt whose command still runs is
  never swept. Once deleted, `{inputs.<name>}` no longer
  renders it. A stage writing a secret must print nothing secret:
  everything it prints goes to its readable `checks` log.
- **A review is a copy.** A *workflow* stage copies the reviewed
  artifact into its own attempt directory and starts the run on the
  copy, so the workflow's round files (derived from the plan path) are
  distinct per attempt and the original attempt's file is the
  auditable snapshot. The planner clone's history names the original
  file, so every prompt sent to it names the copy and says to edit
  only that. The copy after finalization is the review stage's `plan`
  artifact. A rerun after a failed or cancelled attempt looks back
  through this stage's ended attempts in the context, newest first,
  and copies the first one's copy that holds either an owner `revise`
  (its `Revision` past round 1 with that round's file still beside
  the copy, whether or not a restart has since cancelled the answer;
  or a rerun that carried such a revise as its round 1) or a
  round the planner answered (a `response-n` file) with no round cut
  short: a feedback file asking for changes with no response to it. A
  feedback file opening with the review's "nothing further" line asked
  the planner nothing and is not cut short, unless it reports an
  owner's note `not done`. With none, the plan stage's
  output is copied; a plan stage rerun since the failure is newer and
  wins. A review a restart discarded or superseded (a reason starting
  `discarded by restart at` or `superseded by`), and every review
  before it, is never carried: it had completed and stopped the scan,
  and the restart must not lift that. Nor is a review copied from a
  plan a restart discarded. An open review the restart's park
  cancelled is carried like a parked one, so to start over from a
  fresh plan, restart at the plan stage. An edit half-finished when
  the planner's response was written may be carried. The owner's
  revise text, and any note given with the `rerun` answer, become the
  rerun's round 1 (`plan.feedback-1.md`, sent as `workflow.start`'s
  `owner_round`): the planner answers it before the reviewer reads the
  plan, so the objection reaches the reviewer whether or not the failed
  run's edit landed in the copy. A copy carried for the planner's
  rounds alone opens with the reviewer, or with the note when one was
  given. The rerun clones the failed run's planner while its transcript
  reads, else the plan stage's session, and records the copied attempt
  in `carried_from`. The rerun question says which copy a rerun
  reviews, and when the asked attempt's own copy is left because a
  round was cut short.
- **Completion is evidence, recorded.** An agent attempt is complete
  when Switchboard has reported the session's Stop event (or a zero
  exit) *and* the artifact exists and has settled; both facts are
  written on the attempt when seen. A Stop while the card reads
  `working` is a turn ended, not the work (background agents or a
  tool still at it), so the attempt is held, neither failed nor
  completed, whatever the artifact says. A Stop that listed
  background work or a wakeup holds the same way while Switchboard's
  view of the session gives a `held_until_ms` still ahead (the
  wakeup's time plus thirty seconds but no more than 65 minutes after
  the Stop, or thirty minutes after the Stop
  for background work, a recurring cron or one it cannot read); the
  attempt records the hold, which `dispatch show` prints, and a
  failure after it ends names what the Stop still listed. A stop with
  no file fails once the pane has sat idle at its prompt, unheld, for
  about thirty seconds in a row (`STOP_IDLE_POLLS`; any other card
  starts the count again) or the pane exits. A card that reads idle is not a stop on its own:
  for a Codex session Switchboard shows a quiet pane as idle after
  twenty seconds, which can be an agent thinking. For Claude Code,
  `idle` follows a Stop, and only after one does it count toward the
  grace. A settled file with a running session waits. A stop with no
  file fails only after that grace; a nonzero exit, or a session gone
  with no recorded stop, fails the attempt at once. Recovery applies
  the same rule: a missing session is finished only if the stop and
  the settle were recorded before the crash.
- **Stalls.** Switchboard's stall notice is for workflow runs only.
  For agent attempts the port's `session` query reports how long the
  pane has been quiet, and Dispatch raises a decision at its own
  stall threshold. That read model is new work on the port.
- A *gate-only* stage (`lanes`, `deploy`, `ready`, `merge`) has no
  session; its attempt is the gate's own result, and its prompt
  fields (`{inputs.deploy.commit}`) are what the gate recorded. A
  `lane:<name>` stage whose lane the ticket did not choose is skipped,
  unless it has `without_lane = "base"` (below). A skipped stage
  records nothing, and a template naming its field renders as
  `unknown (deploy skipped)`.
- **A deploy of a lane's base.** `without_lane = "base"` on a
  gate-only command stage in `lane:<name>` (its gate `in` that lane)
  makes a ticket that did not choose the lane deploy the lane's base
  branch instead of skipping: the stage takes its `needs` as any deploy
  does, and its attempt runs as `<name>@base` in the project's base
  tree, a detached worktree of the project's clone at `<remote>/<base>`
  with the lane's own clone detached at its base at the lane's `path`
  inside, laid out as a ticket's tree is. Right before each start the
  tree is fetched and moved to what the remotes have now and the lane's
  `setup` runs there, every time, since the base moves between uses.
  The command gets `DISPATCH_LANE=<name>` and `DISPATCH_BRANCH=<the
  lane's base>`, and its head is the deployed commit, so
  `{inputs.deploy.commit}` and `tried` name it. The tree is shared by
  every ticket and pipeline of the project: a start waits, asking
  nothing, while another ticket's base deploy runs there, and a tree
  with changes fails the attempt with a `rerun` question naming them,
  since Dispatch never resets it. Validation refuses the key on any
  other stage, in a project that works in place (`root`), and where a
  lane is named `<name>@base`.
- **Command gates run once, on a clean tree.** After the agent stops,
  Dispatch requires the context's tree clean, records its head commit,
  and asks Switchboard to run the gate as a command record named for
  the attempt. The exit code is read back; then head and cleanliness
  are checked again, and the result is bound to that head only if
  both are unchanged. A dirty tree before or after is a decision, not
  a result. A dirty tree after the agent is first a nudge: one line
  typed into the same session, telling the agent to commit or revert
  and stop, up to the stage's `on_dirty`; only a later stop that is
  still dirty, or a nudge never answered within the idle grace, is the
  decision, which says how many nudges came before it. A gate is never
  run on a polling tick, and never before the agent has stopped, so it
  cannot pass on the untouched base.
- **A held stage is the owner's to work in.** An agent stage with a
  human gate (`gate = { kind = "human", decision = "built" }`) launches
  its session as any agent stage does and then holds it open: no Stop,
  idle grace or missing artifact completes or fails it. The first of
  its `writes` is the running note, kept in the attempt's directory
  under Dispatch's data directory and never in the repository; the
  launch prompt tells the agent that the owner will talk to it over
  many turns, to keep the note current (what is being built, what is
  decided, what is left), and to commit its work, since Dispatch
  commits nothing for it. The gate's decision is asked at the
  session's first Stop, with the mark, as any decision is. A turn that
  ends with no Stop (an interrupt, or hooks off) asks once the card
  has sat idle for `HELD_IDLE_POLLS` polls in a row (about thirty
  seconds, the same grace as `STOP_IDLE_POLLS`) after the session was
  seen at work; an idle card before any turn was seen counts nothing,
  so a fresh pane never asks at launch, and a turn short enough to
  fall between two polls arms nothing without its Stop. The count is
  on the record, so a runner restart keeps it. Its options are
  `proceed`, `relaunch`, `rerun` and `park`. `proceed` is the owner's
  word, so it needs no Stop: it is refused, and asked again with the
  reason first, while the running note does not exist or the tree is
  not clean (in the joined context, each lane with a repository of
  its own nested in the ticket's tree is read on its own terms, so a
  clean lane does not count as untracked content of the tree, while a
  lane without one stays part of the tree's status); otherwise the
  head is recorded on the attempt, it completes, every other question
  on it is withdrawn, the mark comes off and the session is closed,
  and the next stage starts. Nothing is typed into the session on any
  of these paths. `rerun` with a note
  runs the held stage itself again, not the stage before it: the
  attempt is cancelled once its session is confirmed stopped, and the
  next attempt is new, with a new note and the owner's note (and the
  old note's path) in its prompt. `relaunch` closes the session if it
  is still there and starts a fresh one on the same attempt, branch and
  note, told to read the note first; it is asked again at the new
  session's first Stop. A session that is gone (the pane closed or
  exited, or the machine restarted) fails nothing: it raises a
  `relaunch` decision with `relaunch` and `park`, and nothing is
  relaunched until the owner says. A `proceed` given before or after
  the session went still completes, since the note and the tree are on
  disk. A Codex operator is refused for a held stage, since Codex
  reports no Stop to ask at.
- **Evidence carries the heads it depends on.** A per-lane result (a
  lane's checks, its `pr-checks`) records that lane's head only; a
  joined result (a deploy, the tester's report, a `tried` answer)
  records every lane's head. So while `implement` runs, the backend's
  checks finishing before the frontend commits is ordinary progress:
  the frontend's later commit touches no backend result. An `each`
  stage completes when every lane's own result is bound to its own
  final head, and a joined stage starts only at that barrier, with
  every lane's agent stopped.
- **A moved head parks the ticket.** After a result exists, movement
  of a head it depends on, by an agent or by a push from your own
  machine, voids that result and everything after it. The ticket is
  parked with one decision that lists the voided stages and asks to
  rerun from the earliest. The answer authorises those attempts; no
  paid rerun happens without it. Before any rerun starts, the
  cancellation sequence retires the superseded attempts, so an old
  and a replacement attempt never run together. For Orchard a push after
  `tried` lists `implement`'s checks, `deploy`, `try` and `tried`;
  there is no path from a moved head to `merge` on old evidence.
- Failure is a decision, never a retry. A gate that fails, an agent
  that stalls (Switchboard already marks it), a review at its cap, a
  branch that no longer merges, a lost launch: each becomes a decision
  with the suggested next step. Nothing loops silently. A nudge is not
  a retry: it is bounded by `on_dirty`, recorded on the attempt,
  logged as a `nudged` event, and spends no attempt and no
  `max_reruns`.
- Prompts are text and take template values verbatim. Commands never
  do: a command is a fixed argv from the pipeline file, and template
  values reach it as environment variables (`DISPATCH_TICKET`,
  `DISPATCH_LANE`, `DISPATCH_BRANCH`, and so on),
  never spliced into shell source.

## Decisions

A decision is a record, not a message. The ticket's current session
(or, when there is none, a placeholder session Dispatch keeps per
ticket: a shell in the root context whose notes carry the pending
decision) is marked waiting through the control port, so the Dock
count, the rail, and the working set all show it. The text and the
options go into that session's notes with `SetSessionNotes`. The
answer is given with:

```
dispatch decide <ticket> <decision> <answer> [--note ... | --file <path>]
```

and read back by the scheduler. `dispatch decisions` lists what is
pending. A choice card in Switchboard can replace the command later
without changing the record.

Three answers are good only at the head they were asked at, and
`decide` refuses them when the context's tree has moved since:
`fix`, `accept` or `more` to a `review-code`, `review-cap` or
`resolution` question whose last round has findings (asked at that
round's head); `accept` or `rewrite` to `message` (asked at the
rewritten head); and `keep` to the `rerun` question of a failed
rewrite (asked at the head its checks passed at). The refusal names
both heads in full and exits 1; nothing is written, so the decision
still waits, with no refusal entry and no event. `park` and every
other answer are taken at any head. Nothing asks a review question
again in place, so the route the refusal names for the review
questions and `message` is: answer `park` (it parks the whole ticket,
every lane), once `dispatch status` reads `parked` run `dispatch
resume <ticket>`, then answer the new `rerun` question with `rerun`,
a new paid review. That review is not the only paid run on the way: a
plain `resume` also reruns, unasked, what the park cancelled mid-run,
other lanes included; `dispatch resume <ticket> --no-rerun` asks about
those instead, and only the CLI has it (a resume from the app or a
device always reruns them). A `resolution` question is the exception
to the new `rerun`: if the resume brings its lane up to a moved base
again, none is asked; a conflict resolved in that bring-up is reviewed
unasked, and a clean bring-up gets no resolution review. For `keep` the refusal names `rerun` on
the same decision, which starts again from the branch as it is. Only
the lane's local `HEAD` is read: a commit that is only on the remote
is not seen, here or by the runner. When the pipeline, the tree or
the head cannot be read, `decide` takes the answer and the runner
compares again when it acts on it; a head that moves after an answer
was taken still parks the ticket there, naming both heads.

Two kinds of human gate are kept apart:

- *permission*: "may Dispatch do this" (cut these lanes, spend past
  budget, run this deploy). The answer authorises the next attempt.
- *confirmation*: "you did this" (merged, published, looked at the
  stack). The gate completes when Dispatch can verify it where it can
  (the PR is merged, read from the provider) and otherwise when you
  say so. An automatic answer to a confirmation gate is never allowed;
  the dial for those has only `ask`.

The dial per decision kind is `ask` or `auto`. `recommend` (surface it
with the operator's answer preselected, taken after a delay) is named
so the file format has room for it, but is not designed here: it needs
a persisted deadline and a restart rule, and nothing in the first
slices wants it. Everything starts at `ask`.

Every session, service and command Dispatch makes for a ticket is
listed on the ticket record from creation until Dispatch removes it,
whichever attempt made it. An agent's pane is killed as soon as its
attempt's completion evidence is recorded, so nothing of a finished
stage keeps running, and the record stays for viewing.

Rejecting a decision cancels the ticket's current attempt, and so does
`dispatch park <ticket> [--reason <text>]`, which writes the same intent
by command rather than by an answer (the reason defaults to "parked by
hand"; a closing or closed ticket is a usage error, exit 64) and leaves
the rest to the runner's next pass, since the checks are its children.
Cancelling is a sequence, not a flag: write the intent on the record,
with every open decision on the ticket cancelled in the same write:
a pending one, an answer not yet acted on (a `rerun` still waiting for
a slot), an acted `rerun` whose replacement has not launched, and a
gate's send-back note no attempt has carried yet (the resume asks
`rerun` about that context, quoting the note, and answered `rerun`
the note goes back into the next attempt's prompt);
clear the session's waiting mark and read it back; pause any review
run (`workflow.pause`) so its tick cannot start a round; kill
everything on the ticket's process list that is still alive, including
a service started for an earlier stage; read each back until
Switchboard reports it gone; for an in-place lane, confirm the tree is
clean; run the pipeline's `[after] park` command, when it has one,
and wait for it to end (see "Commands after a park and a close"); and
only then release the holds and move the ticket to `parked`, where you
can requeue or close it. Releasing a hold at the
end of a stage runs the same check over the ticket's whole process
list, not the current attempt's. If any writer cannot be confirmed
gone or the tree cannot be made clean, the holds stay and a decision
says why.

### Commands after a park and a close

A pipeline's `[after]` table names a `park` and a `close` command
(guide §8). Each runs as the ticket's own command, as a root-context
check does: in its tree, or the project's `root` for a pipeline that
works in place, else in its log directory; with `DISPATCH_TICKET`,
`DISPATCH_BRANCH` when every lane is on one branch, `DISPATCH_TREE`,
and `DISPATCH_WORKTREES` (`<lane>=<path>` lines), the last two set even
when empty; confined, when `confine` is on, to the ticket's trees, its
log directory and the `writable` of each lane at `.` or with a tree cut
for the ticket. In place no tree is cut, so there is no
`DISPATCH_BRANCH` and `DISPATCH_WORKTREES` is empty. Its log is
`tickets/<id>/after/<park|close>-<ms>/command.log`.

`park` runs once a park has stopped everything, before `parked`;
`parking_intent` clears the record, so each park runs it once. A
restart that applies runs none. A restart held (a reset git refuses,
say) writes `parking` with `park_held` instead of `parked` when there
is a `park` command, and the next pass runs it and writes `parked`
with the holds kept; a second restart is refused meanwhile. `close`
runs after a close's processes and services are stopped and before
its secrets are forgotten, its holds released and its trees removed.
`worktrees --migrate` skips a ticket whose `park` command has not
ended.

Only the stepping runner starts or polls one, since only the process
that spawned a check can read its exit: `dispatch close` and `dispatch
restart` run the finishers inline, and with a command to run they come
back `closing` or `parking` for the runner's next pass. The record is
saved before the spawn and its process group after it, so a command is
never started twice. A non-zero exit or a spawn error is recorded as
`failed` and the park or close completes. At 10 minutes the group is
sent SIGKILL and waited for (`timed out after 10 minutes`). A command
whose runner restarted is `lost with a runner restart; it may have
run`; one whose recorded group still runs is waited for as a lost
deploy is, and killed at the limit, except a group whose leader has
exited, which cannot be proved ours and is left. `dispatch show` prints
`park command:` and `close command:` lines, and the port's ticket view
carries both as `park_command` and `close_command`.

A cancelled decision cannot be answered, and a parked ticket counts
nothing against `waiting_on_me`. A `parking` record whose decisions
are still pending has them cancelled on the next pass; a `parked` one
keeps them until it is resumed or closed. The resume is itself the
answer for each context's latest attempt that the park it ends
cancelled mid-run: its reason is the park's (or the park's with what
its checks did past the limit), its end is logged after the park's
`parking` event (an earlier park with the same reason is asked about,
as is everything when the log has no such event), its
stage is an agent, code review or workflow stage, or a resolution
review the resolution loop would still launch, and no question about
it was withdrawn or answered `park` by that park. Each is recorded, in
the resume's own write, as a `rerun` decision answered by `resume`,
which the runner acts on as it does a hand answer, waiting for a slot.
A cancelled rebaser is not one: the next pass reads its lane again.
About every other failed or cancelled latest attempt, including one
that was waiting on a question when the park came, the resumed ticket
asks again under a new decision id, quoting the attempt's own reason
and offering what the failure first offered (`check` too after failed
checks). Asking launches nothing, so it does not wait for a slot.
`dispatch resume <ticket> --no-rerun` answers nothing and asks about
all of them. The `resumed` event names the reruns and comes before
their decision events.

A repository's first clone (the project's or a lane's) runs off the
runner's pass, so other tickets are stepped meanwhile. A ticket's clones
are made one at a time, and nothing is fetched or cut until all of them
are complete. The ticket stays active, and its card and `dispatch
status` read `waiting for the clone of the tree` or `waiting for the
clone of lane <name>`. The clone itself holds no slot, and a ticket that
cannot take a step (no slot, the decision limit, a disk hold) still has
its running clone taken up and the next one started, while the cut and
the first stage wait as before. A clone that fails parks the ticket with
git's reason, and `resume` tries again. A restarted runner waits for a
clone still running and finishes or cleans up one that ended. A clone
cannot prompt, so ssh needs an agent or a keychain and https a
credential helper or an askpass program. `dispatch health` prints a line
for each clone in progress. See "A first clone off the runner's pass" in
the [design](design.md).

A ticket that takes an issue again after a close finds the closed
ticket's branches in Dispatch's clones under its own name, since a close
keeps them. Before anything is cut, every clone is fetched and looked
at: a kept branch with nothing beyond its base (`<remote>/<base>`) is
only a name, and is deleted; one with commits is asked about once for
the whole cut, as the `branch` decision under the `cut` pseudo-stage,
naming each repository whose branch has commits and how many. `reuse`
checks the branch out at its head and goes on from that work (a lane's
recorded base is where the branch forked, so a code review diffs only
its own commits); `fresh` renames it to
`<branch>.closed-<yyyymmdd>` (`-2`, `-3`, … until the name is free in
every clone with commits, so each is renamed to the one name the
question gives) and cuts a new one; `park` parks the ticket and leaves
the branch with commits as it is. A branch the cut cannot read or
delete parks the ticket with git's error. The `decisions` dial never
answers this question, since both `reuse` and `fresh` change git
state. While it is pending the ticket stays active and held at the
cut, counted as waiting on you, rather than parked, so that the answer
is acted on; nothing is fetched or launched until then. An answer is
spent by the cut that uses it: a `reuse` or `fresh` whose cut fails
(git refuses a branch still checked out in a closed ticket's kept
tree) is withdrawn with the parking, and a resume asks again under a
new id, as it does after `park`.
A directory already at a tree's place is adopted as before and not
looked at, and a pull request's branch is reset by `-B` as before.

A pending decision holds its stage in the context it is about: one
about a lane's attempt holds that lane only, so another lane's first
launch or authorised rerun goes ahead, and one about no attempt holds
every context.

Merge is a confirmation decision as well as an external fact: when a
ticket reaches `merge`, a pending decision is made, the current
session is marked waiting, and it counts against `waiting_on_me`.
`pr-merged` resolves it without your answer when the provider reports
the merge; answering it `merged` by hand is refused until the provider
agrees (its options are `recheck`, which sends the ticket back through
the `pr-checks` stage before it to bring the branch up and read the
checks again, and `park`).
A lane whose merge waits on another lane's (`merge_after`, under "Merge
order") has no merge decision until that wait ends.

A human gate on a gate-only stage other than `lanes` (an `inspect`
stage after `implement`, before anything is pushed or a PR opened) is
one permission decision per context: the question names the branch and
its head, what it adds over its base (the commits and the files
changed; past 6 files, the first 6, a count of the rest and git's
totals line, while the ticket page's Changes tab lists them all), the
tree to open and the latest notes, each notes file with its first line
of text under it (control characters made spaces, at most 200
characters; a secret artifact is never read). `proceed`
completes the attempt bound to the head. `rerun` with a note sends
that context back: the gate's attempt and the nearest earlier agent
stage's result for that context are cancelled, the ticket stands at
that stage again, and the note goes at the end of the next attempt's
prompt as what the user said, with the path of the cancelled attempt's
notes when it wrote any; other contexts keep their results. A gate
whose context that stage never ran in (a root gate after a `joined`
tester) sends back every context the stage completed. The services of
the stage it returns to are stopped and started again, with a fresh
`before` on a new port, before its agent launches. The stages between
that stage and the gate are superseded in the contexts sent back and
the gate's own: their completed attempts are cancelled as `superseded
by rerun from <gate>`, their services stopped, and each runs again on
the new head, without a `rerun` question, before the gate asks again
(a code review between them reviews the new work). A `rerun` answer to
an agent stage's `rerun` question carries its own note the same way,
and without one, the note that sent the attempt back. A gate with
`confirm = true` is "you did this": its answers are `done` and `park`,
and it is never answered automatically. When the nearest earlier agent
stage stands in the same hold run as the gate, for a resource the gate
`needs` (`try` and `tried` on one stack), it also offers `rerun`,
which sends the ticket back as a permission gate's does: the stack is
still held, so nothing is deployed again and the hold is never let go.
A `published`-style gate after a `release` needs nothing and has no
`rerun`.

What follows a merge on your side (a rebundle, a mirror
backup) is outside Dispatch's definition of done and is named in the
decision's text as a reminder, not verified.

A human gate may carry its own `question`, which is asked after the
default one above, following a blank line: the branch, its diff, the
tree, the notes with their first lines and what is deployed all stay,
so the question is asked about what they show. A question that names
`{inputs.notes}` for a sentence of its own repeats the path the notes
line already shows. There is no key yet for a gate that wants only its
own text. A `question` on the built-in `lanes` gate, which builds its
own question, is refused when the file loads. It is a template
like a prompt, rendered for the context when the gate asks and frozen
on the decision, so a `{decisions.<name>}` inside it shows what was
answered before the gate asked. A git read that fails for the branch
line or the diff leaves that line out and is logged, and the gate
still asks. Its options stay `proceed`, `rerun` and `park` (or a confirm
gate's), and `rerun` with a note still sends the context back to the
nearest earlier agent stage. A human gate of the file reads no dial
(the built-in `lanes` gate is the one that does): it always asks,
unless a supervisor whose `decides` names its decision answers it. Its answer and the note given with it are the prompt variables
`{decisions.<name>}` and `{decisions.<name>.note}` for every stage
after it (the table below), which is how a lead's answers to the open
decisions in an investigator's notes reach the planner:

```toml
[[stages]]
name = "decisions"
gate = { kind = "human", decision = "decisions", question = "Open decisions are in {inputs.notes}. Answer each in the note, or proceed with none to take the recommendations." }
```

A file that sets a dial other than `ask` for a human gate's decision is
refused at take and at restart, naming the stage, so the owner does not
believe the gate automated.

A human gate on an agent stage holds that stage's session open for the
owner ("A held stage" under "Stage semantics"). Its decision is the
same permission decision with one more option, `relaunch`, and its
question is the gate's (the default lines and the gate's own
`question`) followed by the running note's path and what each answer
does; a refused `proceed` is asked again as a new decision whose first
line is why. A held stage whose session is gone asks the `relaunch`
decision, answered `relaunch` or `park`. The `relaunch` and `rerun`
answers are marked acted by the action that carries them out (the
launch request, the confirmed stop), so a restart in between acts on
them once.

## The pipeline file

One file per project, TOML, in Dispatch's data directory (a repository
may keep a copy to install from, as this one does at
`pipelines/Switchboard.toml`; Dispatch reads only the data directory's). [Writing a pipeline file](dispatch-pipeline-guide.md)
builds one up step by step, with what each key buys and costs.

`dispatch check <project>` reads the project's `<project>.toml` and
`<project>.pr.toml`, whichever exist, or `dispatch check <path>` one
file, and applies every rule a take applies to the file alone: the
parse, `validate`, the take-only rules, the project name it is stored
under (for the project form), and that a `.pr.toml` name goes with a
`pull-request` source and no other name does. It lists every problem
rather than the first, though a TOML syntax or type error stops the
parse and is the only one; it warns of keys the parser drops, which a
take ignores. It exits 1 on any error and 0 otherwise, and writes
nothing. A take's refusal of a worktree root a shell would split
depends on the host and is left to the take. A supervisor may check
its own project by name, never a path.

When a file names environment sets (on an operator a stage runs, the
policy's rebaser and fixer included, or on a stage, a command gate's
included), `dispatch check` asks Switchboard which are granted to the
runner (`env.runner`) and warns, once per set, of each that is not,
with the `switchboard-env grant --runner <set>` to run in the setup
window: Switchboard refuses a launch naming a set the runner lacks.
When the grants cannot be read (no socket, no runner record, or an
older app), one warning says the sets were not checked. These are
warnings, so the exit code is unchanged; a file naming no sets asks
nothing.

```toml
version = 1

[project]
name = "..."                  # Switchboard project name
repo = "git@..."              # the repository: Dispatch keeps its own clone under its data
                              # directory, fetches it before every cut, and cuts each ticket's
                              # worktree from <remote>/<base>; the user's checkout is never used
root = "/path"                # instead of repo: work in place in this directory, no branch
base = "main"                 # the branch tickets branch from (default main)
remote = "origin"             # (default origin)
worktrees = "/path"           # where this project's trees go (~ expands); omitted: the `dispatch worktrees` setting, default ~/.dispatch/worktrees
space = "..."                 # the Switchboard workspace every ticket's project goes in
remotes = { github = "git@github.com:..." }   # mirrors a pull request may be taken from, by remote name
branch = "{type}/{key}-{slug}" # the template a ticket's branch is named by (see "Branch names"); omitted: dispatch/{number}-{slug}
branch_key = '\b([A-Z]+-[0-9]+)\b'   # for {key}: a regular expression on the issue title, one capture group or one named `key`
branch_type = "feat"          # for {type} when the issue has no `type:` label

[source]
kind = "github" | "task-file" | "manual" | "pull-request"   # manual: see "Tickets typed in"; pull-request: see "Tickets from pull requests"
repo = "owner/name"           # github: the repository issues come from
label = "dispatch"            # github, required: the label that marks an issue as handed over
lane_hints = { "area:backend" = "backend" }   # github: issue labels that suggest an answer to the lanes decision
path = "task-list.md"         # task-file: the file of task lines, relative to the root
marker = "@dispatch"          # task-file: a task line carrying this is handed over

[[lanes]]
name = "..."
path = "relative/to/tree"     # "." for a single-repo project
repo = "git@..."              # a repository of its own (a workspace of several): cloned by
                              # Dispatch too, cut as a worktree at path inside the ticket's tree
base = "main"                 # omitted: the project's; on a lane with a repo, "commit:<sha>" pins a commit the lane is cut from and never moved off
remotes = { github = "git@github.com:..." }   # this lane's mirrors, as the project's
setup = ["cmd", "args"]       # run once, before the first stage that serves or runs in the lane (a root or joined stage: every chosen lane, or every lane before the lanes decision); a failure parks
writable = ["~/.cargo"]       # under [policy] confine: extra paths the lane's setup, gates, checks and command reviewers may write
merge_after = ["backend"]     # lanes whose pull requests merge first: this lane's merge question waits for them (see "Merge order")
merge_after_deploy = true     # also wait for the base pipeline on their merge commit: true until it finishes, or a step's name ("Deploy to dev") until it passes
branch = "{type}/{key}"       # only on a lane with its own repo: its branch template, over the project's
serve = { argv = ["npm", "start"], env = { PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }
                              # how a stage's `services` run this lane: {port} is filled in argv, env values and url; env holds
                              # literals and {port} only (it is on the command line), url is what the agent is told,
                              # ready.http a path probed until it answers
serve = [ { name = "web", argv = ["npm", "start"], env = { PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } },
          { name = "worker", argv = ["npm", "run", "worker"] } ]
                              # or a list of named processes, each its own service session after one before: the
                              # first's url is the agent's; url and ready are optional after it (no ready: up once
                              # running; no url and no {port} in argv or env: no port); one that exits fails the lane;
                              # {services.<lane>} and {ports.<lane>} of a listed lane are its first process's

[[resources]]
name = "..."
count = 1

[operators.<name>]
kind = "claude" | "codex" | "command"
args = ["--model", "sonnet"]  # extra flags for the agent's command line; each may name a prompt's fields
                              # ({issue.ref}, {stage}; the table below) and stays one argument
guidance = "..."
budget_usd = 0.0              # per ticket across the operator's attempts; 0 means the project default
argv = ["cmd", "args"]        # kind = "command" only: local tooling a code review stage runs as a reviewer
in = "lane"                   # or "root"; where the command runs
env = ["aws-dev"]             # kind = "claude" only: Switchboard environment sets granted to this operator's sessions (see below)

[operators.<name>.review]     # present on a reviewer: a complete Switchboard definition;
                              # Dispatch renders {worktree}, {branch}, {project.root} and
                              # {inputs.*} into these templates before installing, since the
                              # reviewer works in the attempt directory, not the repository
reviewer = "codex"            # or "claude": the operator's args go on the reviewer's command
                              # line. A Claude Code reviewer runs in the ticket's tree with an
                              # allow rule for the attempt directory; Codex, which writes only
                              # in its cwd, runs in the attempt directory and is told the tree
review_first = "..."
review_round = "..."
respond = "..."
respond_to_user = "..."
handoff = "..."
no_feedback = "..."
cap = 4

[[stages]]
name = "..."
operator = "..."              # present: an agent stage; absent with a review operator: a workflow stage; absent: gate-only
review = "..."                # a workflow stage: the reviewer operator, which has an [operators.<name>.review] table
subject = "plan"              # a workflow stage: the artifact it reviews, written by an earlier stage
manifest = "manifest"         # an artifact Dispatch parses and checks as the stage settles (see "Manifests")
release = "kb"                # an in-place lane, by name, whose hold ends with this stage (see "Pipeline: PTA")
context = "root" | "each" | "joined" | ["front"]
writes = ["notes"]            # artifact names; each expands as {notes}, {plan}, ...
writes = ["seed", { name = "personas", secret = true }]   # a gate-only command stage: the command writes each to $DISPATCH_WRITES_<NAME>; a secret one needs a [[resources]] entry in needs
writes = ["notes", { name = "evidence", dir = true }]    # one evidence directory: {evidence} and $DISPATCH_WRITES_EVIDENCE are its path; listed at completion, removed evidence_keep_days after close (see "Evidence directories")
prompt = "..."                # templates: {issue.number} {issue.title} {task.text} {lane} {lane.merge_after} {lanes} {lanes.all} {branch} {worktree} {project.root} {inputs.<artifact>} {decisions.<name>} {decisions.<name>.note}; the full list is the table below
gate = { kind = "command", argv = ["..."], in = "root" | "lane" | "lane:<name>" }
     | { kind = "command", per_lane = { <lane> = ["..."] }, in = "lane" }   # a lane not named runs argv; `dispatch check` warns of a lane or context with no command
     | { kind = "command", like = "implement" }   # an earlier stage's command gate by reference: an agent or gate-only stage always runs it, a code review reuses that stage's passing result at the head it accepted; argv and per_lane beside like are ignored, and `dispatch check` warns
     | { kind = "command", argv = ["..."], network = "allow" | "deny" }   # under confine: this gate's network over the policy's; a like gate takes the named gate's
     | { kind = "external", check = "review-finalized" | "pr-checks" | "pr-merged" }
     | { kind = "external", check = "pr-checks", checks = "none" }   # a repository with no CI: a PR at the head is enough
     | { kind = "external", check = "pr-checks" | "pr-merged", provider = "github" | "bitbucket" }   # overrides the provider read from the lane's remote
     | { kind = "external", check = "pr-merged", decision = "merge" }   # the pending decision while it waits; absent, `merge`
     | { kind = "human", decision = "...", confirm = true }
     | { kind = "human", decision = "...", question = "..." }   # asked in place of the default question; a template, rendered when the gate asks
     # on an agent stage, a human gate holds its session open for the owner until proceed (see "A held stage"): refused with confirm, on a workflow stage, with a codex operator, or with no file in writes (the first is the running note)
on_dirty = { nudge = 1 } | "ask"   # an agent stage with a command gate, or a code review stage's implementer: overrides the policy's
without_lane = "base"         # a gate-only command stage in lane:<name>: when the ticket did not choose the lane, run it on the lane's base from the project's base tree
counts = false                # any stage: a ticket at it holds no slot, whatever runs or is held there (see "Resources and slots")
services = ["frontend"]       # lanes with a serve, started for this stage if the ticket cut them; needs a [[resources]] entry in needs and [policy] ports
before = { frontend = ["npm", "run", "link-env"] }   # per served lane: run before its service starts, after the lane's setup finished; idempotent; keys among services
needs = ["resource name"]     # held over each run of consecutive stages that name it, released at its end and retaken at the next; a workflow stage only last in a run; never a code review stage (refused at take and restart)
reviewers = ["style", "lint"] # present: a code review stage (see "The code review stage"); operators, run at once each round
implementer = "implementer"   # the claude operator that addresses a round's findings, fresh each round
cap = 3                       # review passes before the findings left are a question
review_prompt = "..."         # optional templates; see the section for the defaults and their variables
fix_prompt = "..."
no_feedback = "No findings."
style_rounds = 2              # from this round, a round with only style points converges (live)
commits = "keep"              # "fold": fix rounds fold into the commits they amend; "one": one commit; at completion, tree unchanged
env = ["aws-dev"]             # Switchboard environment sets: added to the stage's agents' after their operator's; on a command gate, the gate runs under switchboard-env (see below)

[policy]
slots = 1                     # tickets with a running attempt or a held resource, not counting those at a stage with counts = false; read live from <project>.toml on every pass, not from a ticket's copy
waiting_on_me = 2             # pending decisions across the project before nothing new starts; live as well
ports = [3100, 3199]          # the range services' ports are allocated from, each tested free before use; required by a stage with services
rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.50, 4.0, 0.10], ... }   # $ per million tokens: input, output, 5m cache write, 1h cache write, cache read ([input, output] prices the cache at zero); read live from <project>.toml, each row replacing the built-in default for its model
decisions = { lanes = "ask", finalize = "ask", merge = "ask", budget = "ask", review-code = "ask", resolution = "ask" }
trust_folders = false         # true: Claude Code's folder trust question is answered for agent stages' agents (held, rebaser and fixer included), not for a review stage's sessions; it is asked once per clone, not once per worktree; read from the ticket's copy
max_reruns = 3                # failed attempts a stage may collect in one context before the ticket parks instead of asking again
on_dirty = { nudge = 1 } | "ask"   # an agent that stops with a dirty tree is nudged in its session up to N times, each after a stop, before the question; "ask" asks at once. Read from the ticket's copy; a copy without the key, including one taken before the key existed, nudges once
min_free_gb = 10              # free space on the worktrees' volume below which nothing new starts; live, like slots
refresh = true                # each lane's branch is brought up to its base when a stage begins; a stage holding a resource past the first stage of its run, a gate-only stage and one that serves lanes are not refreshed; a conflict goes to the rebaser; and the ticket's tree at every stage but a gate-only one
rebaser = "rebaser"           # the operator that rebases a PR that conflicts with its base, cloned from the lane's implementer; absent, a conflict is a question
max_rebases = 2               # rebases one PR may get before the conflict is a question
resolution_reviewer = "correctness"  # the one reviewer of a conflict's resolution brought up after the last code review stage; absent, that stage's first reviewer that is not `style`
fixer = "fixer"               # the operator that fixes a PR whose checks are red at the tree's head, cloned the same way; absent, red checks are a question
max_fixes = 2                 # fixes one PR may get before red checks are a question
confine = false               # true: setup, command gates, review checks and command reviewers run sandboxed (see the start of this document); absent, off
network = "allow"             # or "deny": under confine, whether those commands reach off this machine; loopback stays open
evidence_file_mb = 25         # an evidence file larger than this is kept on disk but not listed; read from the ticket's copy
evidence_attempt_mb = 200     # one attempt's listed evidence stops at this total; the rest is kept but not listed
evidence_keep_days = 30       # days after a ticket closes before the runner removes its evidence directories; read from the ticket's copy

[supervisor]                  # read only from the live <project>.toml (see "Supervisor")
guidance = "..."              # what it is for; the seed opens with it; required
read = ["CLAUDE.md"]          # files to read first, relative to its workspace
setup = ["git", "clone", "git@...", "."]   # or [[supervisor.setup]] argv = [...] entries; absent, git clone <repo> .
model = "sonnet"              # the session's --model
decides = ["finalize", "rerun"]   # decisions it may answer: Dispatch's own, or one a gate of this file asks
merges = false                # true: it merges a green, clean pull request itself
may = ["runner", "restart"]   # capabilities beyond decisions; never written empty
relays = ["laptop"]           # paired devices whose owner-channel messages are headed as relayed for the owner; a label only (docs/remote-client.md §4.6); never written empty
```

An agent stage needs no `gate` line: "the agent stopped and every
artifact it writes settled" is the default, described under "Stage
semantics". A workflow stage names the artifact it reviews with
`subject`.

`writes` takes a name or a table `{ name, secret = true }`. A gate-only
stage may write only with a command gate of its own (`argv` or
`per_lane`; not `like`, since the command has to write this stage's
files, not the named stage's): the command must leave each file at the
path it is given, or its exit 0 fails the attempt and asks `rerun`. The
one exception is an evidence directory alone at a human gate other than
`lanes`: it needs no command and may run per lane. Validation refuses:
`checks` in a gate-only stage's `writes` (it is the command's own log);
`writes` on a gate-only stage that runs per lane (`each`, or `lanes`
naming more than one), since a reader takes the stage's newest artifact
whichever lane wrote it; `commit` as a name anywhere
(`{inputs.<stage>.commit}` already means the head); two names in the
pipeline that make the same variable name (`a-b` and `a_b` are both
`A_B`); and `secret = true` on any stage but a gate-only one, on `plan`,
`notes`, `summary` or `checks` (which Dispatch reads itself), on a stage
whose `needs` names no `[[resources]]` entry, or on an artifact a later
review stage names as its `subject`.

A command gate runs with `DISPATCH_TICKET`, `DISPATCH_LANE` and
`DISPATCH_BRANCH` (in a lane context), `DISPATCH_STAGE`,
`DISPATCH_CONTEXT`, `DISPATCH_TREE`, `DISPATCH_HEAD` and `DISPATCH_BASE`,
the commit the context sits on (its lane's `base_sha`), when known. A gate-only
command stage's command also gets `DISPATCH_WRITES_<NAME>` for each
artifact it writes: the name upper-cased with anything not a letter or
digit as `_`. Nothing names the environment it deploys to; a pipeline
that needs one puts it in its own argv
(`argv = ["sh", "-c", "inv personas --env my-dev > \"$DISPATCH_WRITES_PERSONAS\""]`).
An agent session gets `DISPATCH_INPUT_<NAME>` for each `{inputs.<name>}`
its prompt or guidance names, and `DISPATCH_INPUT_<STAGE>_<NAME>` for
each `{inputs.<stage>.<name>}` (`{inputs.try-setup.personas}` is
`DISPATCH_INPUT_TRY_SETUP_PERSONAS`), since the two forms can mean
different files. A pipeline whose names would put two inputs on one
variable (stage `plan` writing `notes` beside an artifact `plan-notes`,
both `DISPATCH_INPUT_PLAN_NOTES`) is refused when it loads. A stage
that writes a secret must print nothing secret, since its output is the
`checks` log anyone can read.

`env` names Switchboard environment sets: named groups of variables
and secrets the owner keeps in Switchboard, never in the pipeline
file. A name matches `[a-z0-9][a-z0-9-]*`. A session's sets are its
operator's `env`, then its stage's, each once, in that order; a code
review's reviewers get their operator's only, and its implementer and
message rewriter get the stage's too. Dispatch sends the names with the
launch (on a clone as well, as the cloning operator's own) and appends
one sentence to the prompt: commands that need credentials run through
`<path>/switchboard-env exec -- <command>`, the `switchboard-env` beside
the `dispatch` executable (in the app bundle, `Contents/MacOS`). With
none there, the attempt fails with "switchboard-env not found beside
dispatch". Switchboard attaches a launch's sets only when they are
granted to the runner itself (`switchboard-env grant --runner <set>`)
and the request carries the runner's proof (see the wire list); any
other launch naming sets is refused, and `dispatch check` warns of a
set the runner lacks. Validation refuses `env` on an operator that is not
`claude` (Codex's sandbox may not reach Switchboard's socket), on an
agent stage whose operator is not `claude`, on a workflow stage, and on
a gate-only stage without a command gate. A set that does not exist is
not caught here: `switchboard-env exec` refuses it when it runs.

On a command gate (a gate-only stage's, an agent stage's, or a code
review stage's checks), `env` wraps the argv as
`<path>/switchboard-env exec -- <argv>`, outside any confinement, and
gives the gate the runner's `SWITCHBOARD_RECORD_TOKEN`. The gate then
gets the variables of the sets granted to the runner's own record, the
`Dispatch runner` service, which the owner grants with
`switchboard-env grant --runner <set>`. The stage's `env` names decide
only that the gate is wrapped; the runner's grants decide what it gets.
A runner started by hand rather than from the Dispatch overview has no
record, and fails such a gate with "stage <s> needs credentials (env),
but this runner has no Switchboard record: start it from the Dispatch
overview". No other child of the runner (a gate without `env`, a setup
command, a command reviewer, a service's `before`) sees the token.

The templates of a prompt, and of an agent operator's `args`, are these
keys, plus a stage's `writes` names (`{notes}`, `{plan}`); the review
and code review variables are described where they are used, and `args`
do not take them. A key that is not set reaches the agent as written.
In `args` a value's control characters and line separators become
spaces, and an arg that a value would turn into a flag stops the launch
(the guide's [Filling an operator's args](dispatch-pipeline-guide.md#filling-an-operators-args)).

| Template | Renders |
|---|---|
| `{ticket}` | the ticket id |
| `{issue.number}`, `{issue.title}`, `{issue.body}`, `{issue.url}` | the source issue |
| `{issue.key}` | a manual ticket's `--key`, or its ticket id when taken without one; empty for any other source |
| `{issue.ref}` | how Dispatch names the ticket, whatever its source: `#12` for an issue or a pull request, a manual ticket's key or id; never empty |
| `{stage}` | the stage the prompt or args are for; `refresh` for a rebaser bringing a branch up to its base, in its guidance and in any args it takes (one cloned from an earlier session takes none) |
| `{project.name}` | the pipeline's `[project] name` |
| `{task.text}`, `{task.context}` | the source as a task (title, body) |
| `{project.root}` | the ticket's tree, or the project root for a pipeline that works in place |
| `{worktree}`, `{branch}`, `{lane}` | the context's tree, branch and lane (`{branch}` only where a branch is cut: a lane, or the root of a pipeline with a `repo`; `{lane}` only in a lane context) |
| `{lane.merge_after}` | in a lane whose merge waits on others the ticket chose (`merge_after`): "This lane merges after backend, once backend's base pipeline has finished. Dispatch holds its merge question until then; state the dependency in the first line of your notes." Empty everywhere else, so a `pr` stage's prompt can name it in every lane |
| `{lanes}` | the lanes the ticket chose, comma-separated in pipeline order; every lane before the `lanes` decision, so `investigate` sees them all |
| `{lanes.all}` | every lane of the pipeline, comma-separated in pipeline order |
| `{inputs.<artifact>}` | the path from the newest completed attempt that wrote it, among this lane's and those of stages that run in one context; `$DISPATCH_INPUT_<ARTIFACT>` |
| `{inputs.<stage>.<artifact>}` | the path from the latest completed attempt of `<stage>`, in this lane when `<stage>` runs per lane; `$DISPATCH_INPUT_<STAGE>_<ARTIFACT>`. A root or joined stage naming a per-lane stage's artifact is refused |
| `{inputs.<stage>.commit}` | the head that same attempt's gate recorded (a deploy's commit); refused in the same case |
| `{decisions.<name>}` | the answer to decision `<name>` (`proceed`), for every decision a gate of the pipeline or Dispatch itself asks: the newest answered one this context sees (a root gate's from every lane, a per-lane gate's in its own lane), so an answer given after a `rerun` or a restart takes over; empty while there is none. `service` (a service that would not start) and `stuck` (a stop past its limit) read the newest answer on the whole ticket, not this context's, so a prompt can show an earlier stop's `wait`. A name no gate and nothing in Dispatch asks is refused when a ticket takes the file; a ticket's copy already running is not checked again |
| `{decisions.<name>.note}` | the note given with that answer, as typed (braces in it are not read as fields); empty when it had none |

A command-gated stage's `checks` log and a code review's `summary`
count as artifacts it writes, for both the refusal and the variable
names. The refusal reads every template rendered with the stage's
inputs: the prompt, the guidance of its operator, reviewers and
implementer, a code review's `review_prompt` and `fix_prompt`, a
workflow reviewer's templates, and, for a `pr-checks` or `pr-merged`
gate, the guidance of the policy's `rebaser` (and of its `fixer` for
`pr-checks`).

### Branch names

A ticket's branch is `dispatch/{number}-{slug}` unless `[project]
branch` names a template. A lane with its own `repo` may name its own
`branch` over the project's; any other lane shares the ticket's tree
and so its one branch, and a `branch` on it is refused when the file
is read. The template has four fields and nothing else:

- `{number}`: the issue's number, `0` for a source without one.
- `{slug}`: the title, lowercased, non-word runs as one hyphen, at
  most 40 characters; with `{key}` in the template, the text the key
  matched is taken out of the title first, so the key is not repeated.
  An empty slug takes the hyphen before it with it.
- `{key}`: what `branch_key`'s one capture group, or its group named
  `key`, matched in the issue title. `branch_key` is required by a
  template that uses `{key}`; there is no built-in pattern.
- `{type}`: the value of the issue's first `type:` label (only GitHub
  issues have labels), else `branch_type`.

`{key}` and `{type}` are reduced to `[A-Za-z0-9._-]` (any other
character a hyphen, no leading `-` or `.`, no trailing `.`), and the
whole name is checked against git's branch-name rules.

**Rendered at take, recorded at cut.** A take renders the tree's name
and each own-repo lane's from the issue and the file it is taken
under, and refuses with the template, the field and the value when one
cannot be made: no key in the title, no type label and no
`branch_type`, a value with nothing left after sanitising, or a name
git would refuse. There is no fallback to the default name. The cut
renders the same names again from the ticket's own copy of the file,
so an edit of the live file after the take does not reach them, and
records each on the lane; everything after reads the record. A
`dispatch restart` installs the live file only when it renders the
same name for every context already cut, and refuses one that would
rename a branch: close and retake to change the template. A context
not yet cut takes the new name.

A manual ticket (see "Tickets typed in") has no number and brings its
key with it. `{key}` is its `--key`, sanitised as above, never a match
in the title, so the slug is the whole title, and a manual pipeline's
template may use `{key}` without `branch_key` (one set is allowed and
unused). `{type}` is `branch_type` only. A template that uses
`{number}` refuses the take. With no template the name is
`dispatch/manual-<key>`; with no template, or one that uses `{key}`,
and no `--key`, it is `dispatch/manual-<ticket id>`.

A ticket from pull requests keeps their branches, and a
`kind = "pull-request"` pipeline that sets any of the branch keys is
refused. A retake looks for a kept branch only under the name the
current template gives: one an earlier template named is left as it
is.

A runner older than these keys ignores them and names the branch
`dispatch/{number}-{slug}`; update the runner before adding them.

### Evidence directories

`{ name = "evidence", dir = true }` in `writes` gives an agent stage,
a gate-only command stage, a code review stage or a human gate other
than `lanes`, one directory for files it produced beside its artifacts
(screenshots, logs). Dispatch makes
`tickets/<id>/<stage>/<n>/<context>/<name>/`, mode 0700, before the
launch. An agent is told its path as `{<name>}` in the prompt and as
`DISPATCH_WRITES_<NAME>` in its session, which Switchboard keeps on
the session record, so a resume keeps it; a gate-only command gets
the same variable. The directory is not an artifact: it never gates
completion, an empty one is fine, and it is not an input of any other
stage.

While the writer settles, the directory counts as one more file whose
size is its regular files' total and whose time is the newest of
theirs, so a screenshot still being written holds completion. When it
finishes, the regular files under it are listed on the attempt
(`evidence.files`, each with its path under the directory, size and
time), sorted by path, by a walk that never follows a symlink and
skips links, FIFOs, sockets and devices. A file over
`evidence_file_mb`, and every file once the listed total would pass
`evidence_attempt_mb`, stays on disk but goes to `evidence.over_cap`,
with a warning in the runner's log. The listing is what the ticket
page, `show`, `report` and `dispatch evidence <ticket> [<stage>]`
read; no reader walks the directory. The `tried` question names
the count beside the notes it came with (`· evidence: 3 files`).

A human gate's directory is listed on every pass while its attempt is
open, whatever stage the ticket stands at, and saved only when the
listing changed; any attempt but a gate-only command's is also listed as
it fails or is cancelled. A code review's fix pass writes to
`<name>/r<n>/`, listed on the review attempt when the pass is fixed, and
a rebaser or CI fixer gets a directory when the code review stage
declares one. `evidence.pictured` records, for each of those that kept a
picture (key `""` for a whole attempt, `r<n>` for a fix pass), the tree,
base and head it was taken at, which the human gate's question compares
with the content being tried, and the pictures' sizes and times, by which
a retake is told ("Evidence at a human gate" in
`docs/design.md`).

Validation refuses two evidence directories on one stage, one that is
also `secret`, one named `commit`, `plan`, `notes`, `summary` or
`checks`, one on a stage whose operator is `codex` (its sandbox writes
only inside its cwd) or on a workflow stage or the `lanes` gate, one
beside a file artifact on a human gate or a code review stage, one whose
variable name is a file artifact's, and any template that names it as
`{inputs.<name>}` or `{inputs.<stage>.<name>}`.

The runner sweeps once a day: a closed ticket's directories are
removed `evidence_keep_days` after `close.closed_ms`, read from the
ticket's copy (the default when the copy no longer reads). A ticket
closed before close times were kept gets its `updated_ms` as
`closed_ms` the first time the sweep sees it. Each directory is
removed first and then marked `evidence.swept` (`{at_ms, why}`, why
`kept N days after close` or `dropped at close`), which logs an
`evidence-swept` event; the listing stays. `dispatch close <ticket>
--drop-evidence` removes them as the close finishes (the flag is kept
on the close intent as `close.drop_evidence`, so a close finished by a
later pass still drops them), and on a ticket already closed removes
them at once. It never touches the untracked files a `close
--allow-untracked` copied under `tickets/<id>/untracked/`.
Switchboard's ticket page offers Open only for documents and images (`png jpg jpeg gif webp heic pdf csv tsv txt md
json log mp4 mov`), since a file an agent wrote carries no quarantine
flag; every file gets Reveal. The port reads an evidence file inline
only up to 768 KiB, the bound on every ticket file.

### Pipeline: Switchboard

Single repository, GitHub issues, deployable only in the sense of
"merge and rebundle". Ready means a PR with checks green at its head.

```toml
version = 1

[project]
name = "Switchboard"
repo = "git@github.com:msull/switchboard.git"
base = "main"
space = "Dispatch · Switchboard"

[source]
kind = "github"
repo = "msull/switchboard"
label = "dispatch"            # marking an issue with it is the handover

[[lanes]]
name = "repo"
path = "."
setup = ["cargo", "fetch", "--locked"]
writable = ["~/.cargo", "/tmp"]   # cargo's registry; the tests' tmux sockets and short paths under /tmp

[operators.investigator]
kind = "claude"
guidance = "Read CLAUDE.md, docs/design.md and docs/lessons.md first. Find the code the issue touches, name the files, and say what the on-disk record and rehydration would be before what the pane looks like. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Write the plan the way docs/design.md sections are written: the record, the signals, the actions and effects, the UI, the tests. One commit, README and design status updated, the app runs at every step."

[operators.reviewer]
kind = "codex"
guidance = "Hold the plan to the layering in src/lib.rs and the hard rules in CLAUDE.md."
[operators.reviewer.review]
reviewer = "codex"
review_first = "The plan at {plan} is for the repository at {worktree}, on branch {branch}. Review it against that repository's CLAUDE.md and docs/design.md: no keystroke injection, no writes into a project's dot-directories, additive contract, schema bump for any serialized change. Write numbered objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan} (for the repository at {worktree}). Re-read the plan, reply to each point at {feedback}, and if you are satisfied write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. The plan under review is the copy at {plan}: edit that file and only that file, leaving the earlier plan untouched, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the finalized plan on the branch. cargo test --locked, cargo clippy --locked --all-targets -- -D warnings, cargo fmt --all. Commit messages carry no tool attribution. Open a PR with gh and write its number to your notes."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nInvestigate and write your findings to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }   # one lane: auto below

[[stages]]
name = "plan"
operator = "planner"
context = "each"
writes = ["plan"]
prompt = "Using {inputs.notes}, write a plan for issue #{issue.number} to {plan}."

[[stages]]
name = "review"
review = "reviewer"
context = "each"
subject = "plan"
# A Switchboard plan review on a copy of the plan: the plan attempt's
# session is the source. Done when the run is finalized, which is the
# `finalize` decision below unless the dial says auto. Writes `plan`.
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "The plan at {inputs.plan} was reviewed and finalized. Implement it on branch {branch}, then open a PR against main and write its number to {notes}."
gate = { kind = "command", argv = ["sh", "-c", "cargo test --locked && cargo clippy --locked --all-targets -- -D warnings && cargo fmt --all -- --check"], in = "lane" }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }   # at the branch head; pending is waiting, not failure

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }   # pending on you until GitHub says merged; rebundle is yours

[policy]
slots = 1
waiting_on_me = 2
rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.50, 4.0, 0.10], "claude-opus-5-5" = [4.0, 20.0, 5.0, 8.0, 0.20], "gpt-5-codex" = [1.25, 10.0] }
decisions = { lanes = "auto", finalize = "ask", budget = "ask" }
confine = false              # its tests start /bin/ps (setuid) and make a keychain, which the sandbox refuses
```

`lanes = "auto"` is safe here because there is only one lane; the
decision is trivial and asking would be noise. The merge gate is a
confirmation the provider resolves, so it has no dial, but it is a
pending decision while it waits so the ticket shows as waiting on you.

### Pipeline: PTA

No repository remote, no deploy, no CI. A local git repository of
guides, templates and small scripts run through `inv`. Tickets are
lines of `task-list.md`, and most of them need you (a phone call, a
vote). Dispatch's use is the ones that are writing: a draft, a flyer, a
guide skeleton. Ready means a committed draft or a rendered PDF for you
to look at. Nothing is ever sent.

```toml
version = 1

[project]
name = "PTA"
root = "/Users/sully/Documents/SBPTA"
space = "Dispatch · PTA"

[source]
kind = "task-file"
path = "task-list.md"
marker = "@dispatch"          # a task line carrying this is handed over; Dispatch never edits the file

[[lanes]]
name = "kb"
path = "."
base = "main"                 # in place, on a branch per ticket; the repository is a resource

[operators.writer]
kind = "claude"
guidance = "Follow CLAUDE.md: extract only facts present in the sources, mark the rest _TBD_ with an Open Questions bullet, cite sources at the bottom, keep file names lowercase-hyphenated, never rename or move files. Commit what you produce on the ticket's branch; nothing else."

[operators.reviewer]
kind = "codex"
guidance = "Check every fact against the cited source."
[operators.reviewer.review]
reviewer = "codex"
review_first = "Review the draft at {plan}; the sources and notable-people.md are in the repository at {project.root}. Anything not traceable to a cited source is an objection. Names and contacts must match notable-people.md. Write objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The writer answered at {response} and updated the draft at {plan} (sources in {project.root}). Re-read it, reply at {feedback}, and if you are satisfied write exactly this line alone: {no_feedback}"
respond = "Feedback on the draft is at {feedback}. The draft under review is the copy at {plan}: edit that file and only that file, leaving the earlier draft untouched, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The draft at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 3

[[stages]]
name = "draft"
operator = "writer"
context = "each"
writes = ["plan"]
# The draft is the reviewable subject, so it is written to {plan}: a
# markdown file in the ticket's directory, whatever it will become.
prompt = "Task: {task.text}\n\nContext: {task.context}\n\nWrite the draft the task asks for (a guide, a template, flyer copy, or a mail) as markdown to {plan}. List the sources you used at its foot."

[[stages]]
name = "review"
review = "reviewer"
context = "each"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "render"
operator = "writer"
context = "each"
writes = ["manifest"]
manifest = "manifest"         # Dispatch parses and validates this artifact (see "Manifests")
prompt = "The draft at {inputs.plan} is final. Put it in the repository where CLAUDE.md says it belongs. A flyer or handout is rendered with the matching inv task; a mail is saved with inv mail-draft. Commit on {branch} with a message naming the task. Never send. Write to {manifest} one line per deliverable: `file: <path relative to the repository>` for each file you produced, `draft: <subject line>` for a mail in Drafts."
# Verified, not performed: the tree is clean and the branch is ahead
# of its base. The manifest's own checks are Dispatch's, not shell's.
gate = { kind = "command", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && test \"$(git rev-list --count \"$DISPATCH_BASE..$DISPATCH_BRANCH\")\" -gt 0"], in = "lane" }
release = "kb"                # the repository hold ends here, after the manifest's files are copied out and the base checked out

[[stages]]
name = "ready"
context = "each"
gate = { kind = "human", decision = "published", confirm = true }   # shows the copied deliverables and the Drafts subject; you send or post, then say so

[policy]
slots = 1
waiting_on_me = 3
rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.50, 4.0, 0.10], "gpt-5-codex" = [1.25, 10.0] }
decisions = { lanes = "auto", finalize = "ask", budget = "ask" }
```

What this pipeline showed: a source that is a file rather than an
issue tracker, a lane that works in place, a reviewable subject that is
the deliverable itself, and a "ready" that is a human act Dispatch
cannot verify. The in-place lane means the repository is a resource:
a ticket holds it from `draft` through `render`, and `release` names
where the hold ends. Before releasing, Dispatch copies the manifest's
files into the attempt directory, so the PDF you are asked to post
still exists after the next ticket checks out its own branch, and
checks out the lane's base so the next ticket starts where it expects.
Three finished drafts can therefore wait for you while the next
ticket writes. A mail in Drafts cannot be verified from here; the
decision shows the subject line the writer recorded. The `marker` on a task line is the only thing
Dispatch reads from the project as configuration, which matches
Switchboard's rule for `.switchboard/project.json`.

### Pipeline: Orchard

The hard case, and the one the vocabulary was shaped for. Facts from
`~/code_repos/orchard` (its `CLAUDE.md`, `guides/ENVIRONMENTS_GUIDE.md`,
`guides/COLLABORATION_GUIDE.md`, the backend `tasks/`):

- The root is a planning workspace (`example-org/orchard-workspace`), and
  the issues live there with a label scheme (`type:`, `area:`,
  `priority:`, `status:`). The application repositories are separate
  git repositories nested under it: `orchard-backend` (integration branch
  `main`), `orchard-frontend` (`dev`; `master` is production),
  `orchard-admin` (`master`). Bitbucket is the origin; GitHub mirrors
  exist. PRs go through `tools/bb.py`, which squashes on merge.
- "Ready for the test environment" pre-merge means `my-dev`: one
  personal backend stack, deployed from any branch by
  `aws-vault exec -n orchard-dev -- uv run inv deploy -f` from
  `orchard-backend` with that env linked. Last deploy wins. The link is
  a per-checkout cache file, so a fresh worktree is unlinked until
  `inv link-env --env-name my-dev` runs in it. The frontends have no
  per-branch environment; a branch is tried against `my-dev` with
  `npm run link-env` and a local `npm start`. Shared `dev` deploys
  itself on merge to `main` and is post-merge, so it is not a gate.
- Machine checks: backend `uv run inv lint` and `uv run inv pytest`;
  frontend `npm ci --legacy-peer-deps` then
  `CI=true npm test -- --watchAll=false`; admin `npm test`. Bitbucket
  Pipelines runs tests on PRs but has no lint gate, and the GitHub
  mirrors have no CI, so `pr-checks` here reads Bitbucket through
  `bb.py` rather than `gh`.
- A PR is ready only with a self-contained body, an updated backend
  `CHANGELOG.md` "Unreleased" entry, a What's New entry for every
  user-visible frontend change, tests listed in the body, and no
  session-link attribution of any kind.
- Nothing in the repos locks an environment. Two tickets deploying to
  `my-dev` would overwrite each other, which is exactly what a
  resource with `count = 1` prevents.

The block below is the pipeline as this section first wrote it. What
it grew into on the client project, under the same names, is
`pipelines/examples/Orchard.toml`: a decisions gate before lanes, a
facts stage after them that settles the investigation's open questions
with web search and the lanes' own code and tests (from the plan
trial; it commits nothing, since every lane commit goes into a pull
request), a two-round plan review of premises then cuts, a model named
on each planning and code operator, two
reviewers and a fixer on `review-code` with `commits = "one"`, a deploy
check whose verdict the `inspect` gate shows, an evidence directory and
an env set on `try`, a `pr` stage of its own, a supervisor block, a
rebaser and a CI fixer. That file is the one to copy to another
machine; this block is the one to read for why each mechanism exists.

```toml
version = 1

[project]
name = "Orchard"
repo = "git@github.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "github"
repo = "example-org/orchard-workspace"
label = "dispatch"
# area: labels are the suggested answer to the lanes decision.
lane_hints = { "area:backend" = "backend", "area:frontend" = "frontend", "area:admin" = "admin" }

[[lanes]]
name = "backend"
path = "orchard-backend"
repo = "git@bitbucket.org:example-co/orchard-backend.git"
base = "main"
setup = ["sh", "-c", "uv sync && uv run inv link-env --env-name my-dev"]
writable = ["~/.cache/uv"]    # measured: uv's cache; link-env writes only inside the tree

[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]
writable = ["~/.npm"]         # npm's cache; not yet measured under the sandbox
# A service Dispatch starts for a stage that asks. PORT is a port
# Dispatch allocates per ticket; the URL is what the tester is told.
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }

[[lanes]]
name = "admin"
path = "orchard-admin"
repo = "git@bitbucket.org:example-co/orchard-admin.git"
base = "master"
setup = ["npm", "ci", "--legacy-peer-deps"]
writable = ["~/.npm"]
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }

[[resources]]
name = "my-dev"
count = 1

[operators.investigator]
kind = "claude"
guidance = "Read the root CLAUDE.md, guides/ENVIRONMENTS_GUIDE.md and each repository's CLAUDE.md. Name the files, the endpoints and the screens the issue touches. Say which lanes it needs and why; that is a decision the human sees. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Write the plan as plans/YYYYMMDD-name.md is written: per lane, the change, the tests, the CHANGELOG or What's New entry, and how it is tried on my-dev."

[operators.reviewer]
kind = "codex"
guidance = "Hold the plan to COLLABORATION_GUIDE."
[operators.reviewer.review]
reviewer = "codex"
review_first = "The plan at {plan} is for the repository at {worktree}, on branch {branch}. Review it against that repository's guides/COLLABORATION_GUIDE.md: branch naming, self-contained PR body, changelog entries, 100% coverage on new frontend components, no attribution lines. Check the backend and frontend halves agree on the API. Write objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan} (for the repository at {worktree}). Re-read the plan, reply at {feedback}, and if you are satisfied write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. The plan under review is the copy at {plan}: edit that file and only that file, leaving the earlier plan untouched, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the lane's part of the finalized plan on branch {branch} in this worktree only. Run the lane's checks before every commit. Never run bb.py promote or any deploy. Guidance is advisory: the deploy this pipeline performs is Dispatch's, not yours."

[operators.lane-implementer]  # `implement` only: it holds my-dev, so it may deploy and serve its own lane
kind = "claude"
args = ["--allowedTools", "Bash(aws-vault exec -n orchard-dev -- uv run inv deploy:*)", "--allowedTools", "Bash(npm start:*)"]
guidance = "Implement the lane's part of the finalized plan on branch {branch} in this worktree only. Run the lane's checks before every commit. Never run bb.py promote. You may deploy and serve your own lane while you implement; what you deploy is never kept, and the deploy stage deploys the branch again. Run any deploy in the foreground and stop any dev server you started before you finish."

[operators.code-reviewer]
kind = "claude"
guidance = "Hold the lane's branch to its repository's guides/COLLABORATION_GUIDE.md and the finalized plan."

[operators.tester]
kind = "claude"
guidance = "The backend branch is already deployed to my-dev; the commit is in your prompt. Do not deploy. The frontend worktree is linked to my-dev and already being served at the address in your prompt; do not start another. Exercise the change with the tools/e2e probes or curl. Write what worked and what did not, with the commands and their output, to {notes}."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nInvestigate and write findings, including the lanes needed, to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }   # which worktrees to cut; the label hints and the notes are shown

[[stages]]
name = "plan"
operator = "planner"
context = "joined"
writes = ["plan"]
prompt = "Using {inputs.notes}, write one plan covering the lanes {lanes} of ticket #{issue.number} to {plan}."

[[stages]]
name = "review"
review = "reviewer"
context = "joined"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "lane-implementer"
context = "each"
needs = ["my-dev"]        # its own run: let go when every lane's attempt completes, so `review-code` never holds the stack
prompt = "The plan at {inputs.plan} is final. Implement the {lane} part on {branch}. You hold my-dev while you work: as the backend implementer you may deploy your lane to it as often as you like; as a frontend implementer, serve your lane and test it against whatever the backend implementer deployed last, or the previous deployment. Nothing you deploy is kept."
gate = { kind = "command", in = "lane", per_lane = { backend = ["sh", "-c", "uv run inv lint && uv run inv pytest"], frontend = ["sh", "-c", "CI=true npm test -- --watchAll=false"], admin = ["sh", "-c", "CI=true npm test"] } }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["code-reviewer"]
implementer = "implementer"   # never deploys: this stage holds nothing
gate = { kind = "command", like = "implement" }

[[stages]]
name = "deploy"
context = "lane:backend"
without_lane = "base"         # when the ticket did not choose the backend lane, deploy the backend's base
needs = ["my-dev"]
# Dispatch deploys, once, after linking again so the target cannot be
# whatever a previous checkout left; the deployed commit is recorded
# on the attempt. It needs AWS, so under confine with the network
# denied it keeps its own. The wrapper asks for MFA, which no pane can
# answer: the owner runs it once by hand, and that session covers the
# implementers' deploys and this one while it lasts.
gate = { kind = "command", in = "lane:backend", network = "allow", argv = ["sh", "-c", "uv run inv link-env --env-name my-dev && aws-vault exec -n orchard-dev -- uv run inv deploy -f"] }

[[stages]]
name = "try"
operator = "tester"
context = "joined"
needs = ["my-dev"]
services = ["frontend", "admin"]   # each served chosen or not (a lane not chosen from its own tree at its base); owned by the ticket until `tried` ends
before = { frontend = ["npm", "run", "link-env"], admin = ["npm", "run", "link-env"] }
writes = ["notes"]
prompt = "my-dev is running backend commit {inputs.deploy.commit}. The frontend: {services.frontend}. The admin frontend: {services.admin}. A lane this ticket did not choose is served as its base has it. Try ticket #{issue.number} end to end and report to {notes}."

[[stages]]
name = "tried"
needs = ["my-dev"]        # still held: what you are looking at must stay deployed
gate = { kind = "human", decision = "tried", confirm = true }   # the tester's evidence (its notes' first line) and the deployed commit are shown; `rerun` tests again on the same deploy

[[stages]]
name = "ready"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Open the PR with bb.py create: self-contained body, tests listed, changelog and What's New entries present. Write the PR id to {notes}."
gate = { kind = "external", check = "pr-checks", provider = "bitbucket" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", provider = "bitbucket", decision = "merge" }   # pending on you until Bitbucket says merged; backup.py is yours

[policy]
slots = 2                    # two tickets in flight; only one can hold my-dev
waiting_on_me = 2
ports = [3100, 3199]         # for services; one per service per ticket, tested free before use
rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.50, 4.0, 0.10], "claude-opus-5-5" = [4.0, 20.0, 5.0, 8.0, 0.20], "gpt-5-codex" = [1.25, 10.0] }
decisions = { lanes = "ask", finalize = "ask", budget = "ask" }
confine = false              # on once its gates have passed confined; the setup has (spikes/11-gate-sandbox)
```

What this pipeline showed, and what it added to the vocabulary:

- **Lanes with a `base` and a `setup`.** Each repository has its own
  integration branch and install step. The backend's setup also links
  the worktree to `my-dev`, and the deploy gate links again right
  before deploying, so the target is established twice and never
  inherited from another checkout.
- **`joined` stages.** Plan and review happen once per ticket across
  lanes; implementation happens per lane. That distinction did not
  exist until a multi-repo project needed it.
- **`lane:backend` as a context**, and a stage that is skipped when
  the ticket did not choose its lane, unless it falls back to the
  lane's base. Orchard's deploy does: a frontend-only ticket is tried
  against the backend's `main` as the remote has it, deployed from the
  project's base tree, and the `tried` decision names that commit.
- **Services are Dispatch's.** A stage's `services` name lanes; each
  is served whether or not the ticket chose it, since a lane not being
  worked on is still needed for testing. Every lane with a repository
  of its own is cut at the start; once the `lanes` decision is
  answered, a lane not chosen has its tree detached at its base (its
  remote's branch, or the commit its `base` pins) and is served from
  there, its branch kept; a lane chosen again later is checked out on
  its branch again, and a git refusal either way parks the ticket with
  git's message. A frontend-only ticket's frontend therefore reaches
  the backend by `{services.backend}` in its `serve.env`, with no
  companion process. A lane with no repository of its own is a path
  in the ticket's one tree, which holds the chosen work, so not chosen
  it is not served, and a template field for it renders as
  `not served (no <lane> lane)`. Each served lane's `setup` runs once
  in its own tree before anything of it is served, and a failure parks
  the ticket with the setup's reason. For each served lane, in order:
  the `before` command runs as a child of the runner, with its log in the ticket
  directory, and must exit zero (it must also be safe to run again:
  one lost to a runner restart is started again, and a retry or a
  send-back runs it anew); Dispatch allocates a port from the policy's
  `ports` range, testing that it binds before choosing it, so a server
  you started by hand on the default port is simply not chosen; the
  service is a Switchboard service session made with `session.new`,
  launched through the login shell as `env <serve.env> <serve.argv>`
  with `{port}` filled in (that shell is a non-interactive login
  shell, which reads no `.zshrc` or `.bashrc` of its own accord and
  must be POSIX-compatible), so `serve.env` must hold no secrets (the
  argv is kept on the record and the pane's command line); and
  readiness is the `ready` probe answering on that URL within its
  limit. A `serve` list starts each process in its own session after
  the one `before`, each with its own port where it has an address,
  and the lane is served once every process is; the agent is given the
  first process's URL. A `before` failure, no free port, or a probe that never
  answers is a decision before the tester is launched; in a list, one
  process failing, or exiting once served, stops the others and asks
  once. The tester is
  told each URL and not to start a server of its own. Services live on
  the ticket record until the last stage of the run holding the
  resource ends.
- **One authoritative deploy.** The implementers may deploy their
  lane while they work, and nothing they deploy is kept. Dispatch runs
  the deploy that counts as a command gate, records the commit, and
  the tester is told the commit and told not to deploy. The `tried`
  decision shows the tester's evidence file and that commit, so what
  you look at is what was tested.
- **A resource held in two runs.** `needs` on consecutive stages is
  one hold from the first to the last of the run; `implement` is a run
  of its own, and `deploy` to `tried` is another. Losing it in the
  middle of a run would let a second ticket overwrite the stack while
  you are looking, which is why holds are on the record and not in
  memory. It is not held through `review-code` between them: a review
  takes hours, and every other ticket would wait through it, so a code
  review stage may not name a resource at all. That stage is what
  makes two runs: with nothing between them, `implement` to `tried`
  would be one.
- **`lane_hints`.** The issue's `area:` labels and the investigator's
  notes are shown with the lanes decision. It still starts at `ask`.
- **Guidance is advisory.** Nothing in Dispatch stops an agent from
  running a deploy. Only the implement operator is allowed one, while
  its ticket holds `my-dev`; the others are told not to, and the
  deploy the tester and `tried` read is Dispatch's own. If that is not
  enough the next step is an environment the agent's credentials
  cannot reach, not more guidance.
- **A count is not an environment.** Raising `my-dev` to 2 would
  need a second stack to exist and each ticket bound to one (a
  `link-env` name per hold, and the frontend linked to match). The
  mechanism is a resource with instances rather than a count, and it
  waits for the day a second stack exists.

## Manifests

A stage that names a `manifest` artifact has it parsed by Dispatch
when it settles, before the stage's gate runs, and the parse is part
of completion. The format is one entry per line: `file: <path>` for a
regular file, relative to the lane's root and staying inside it after
resolving, or `draft: <text>` for something outside the repository
that only a human can find. Anything else is a parse error. The rules
fail closed: an unreadable or empty manifest, a line that matches
neither form, a `file:` path that is missing, not a regular file, or
outside the root, or a manifest with no valid entry at all, each fail
the attempt with the line named. Dispatch then copies every `file:`
entry into the attempt directory under its relative path, so two
deliverables with the same basename in different directories stay
apart, fsyncs the copies and records them on the attempt as the
`deliverable` artifact, and only then runs the gate, restores the
base, and releases the hold. The tests for the parser are: unreadable,
empty, missing file, draft-only (valid), a line in neither form, a
path escaping the root, and two entries sharing a basename.

## The code review stage

A stage with `reviewers` reviews the branch a lane's `implement`
produced, with several reviewers at once, and has a fresh implementer
address what they say, in rounds, until no point is open or the cap
is reached. It sits after `implement` and before `inspect`. It is a
fourth stage kind (`StageKind::Review`, `AttemptKind::Review`), not
the plan review's workflow: the subject is a branch, there are many
reviewers, and the implementer is a fresh agent per round.

**Reviewers** are operators. A Claude Code reviewer runs in the lane's
tree with its reviewer directory as its one allowed write target; a
Codex reviewer runs in that directory and is told the tree; a
`kind = "command"` operator is local tooling run as a child of the
runner in the lane (or `in = "root"`), with its stdout as its
feedback. Reviewers are read-only by detection: the round records the
head and cleanliness at its start and end, and any change voids it.

**The base** is the commit the lane was cut from, resolved once at the
cut into `LaneRecord.base_sha` (a lane cut before that existed gets
it from the merge base on the stage's first pass, and keeps it). It is
never resolved again: the shared clone's remote refs move whenever
another ticket fetches. Each round records `base` and `head` before
any reviewer starts, and the reviewers are pointed at exactly that
range.

**One round.** The tree must be clean at a head that is where the
previous round left it (its `head_after`, or its `head` when nothing
was fixed); any other movement parks the ticket with both heads named.
Every reviewer starts. A Claude reviewer is complete on its Stop with
its feedback file settled, and is held like any agent while its card
still reads `working` after the Stop: it fails for a missing file only
after the same idle grace, so a sibling is never killed early; Codex
on the file present and settled (it reports no Stop; gone or exited
without the file is a failure); a command on exit: 0 is nothing to
report (its output is diagnostic), 1 with output is findings, 1 with
nothing on stdout or any other exit is a failure. A finished agent's
session is killed. A failed reviewer fails the round into the ordinary
`rerun` question, its siblings retired first. When every reviewer is
done and the tree is still clean at the recorded head, the findings
are gathered into `feedback.md` under the round: one
`- <id> (<reviewer>): <text>` line per point,
ids `r<round>/<reviewer>-<n>`, then the points earlier rounds left
open that no reviewer withdrew. A reviewer's file that is exactly the
sentinel (`No findings.`, or the stage's `no_feedback`) contributes
nothing; otherwise each `- `, `* ` or `1. ` line is a point, and a
file with no list is one point. A reviewer's line saying every point it
has left is wording ("Every point left is wording; the round can close
on it.") is a note, not a point: it takes no id and is listed under
`## Reviewer notes`. The declaration must end at "wording" (or
"wording is left") with no "not", "except" or "but" in it, and only a
closing remark such as "the round can close on it", "the round can
close" or "it can close" may follow it; anything else, or a line
quoting code, makes the line a point again. Carried points: the
previous round's points the implementer marked `disputed` (or did not
answer) stay open under their original id unless a reviewer in the new
pass wrote `withdraw <id>` (bare or as a list item); `keep <id>: why`
keeps one with the reason shown.

Points are tagged by their text. A point that starts with `style:`
(case-insensitive) is about wording, naming, comments or layout; so is
any untagged point from the reviewer named `style`, so convergence does
not depend on that reviewer remembering the prefix. A point that starts
with `decided:` contests the plan's decisions: it never counts as open
and is listed in the round file under `## Found but not done`, out of
scope for the review and for the fix pass. Every other point holds the
round open. From round `style_rounds` (default 2, read from the
project's live pipeline file each round, the `.pr.toml` for a ticket
taken from a pull request), a round whose open points are all style
converges at the head the reviewers read: no fix pass runs that no
reviewer would see, and the points go under `## Left to the merge`.
Before that round, style points reach the fixer like any other. A
round file's sections are `## Points`, `## Still open from earlier
rounds`, `## Left to the merge`, `## Found but not done` and
`## Reviewer notes`, each written only when it lists something; a round
with none open but some left or found says "No open point." first, and
one with nothing but notes is the sentinel followed by its notes. Only
the first two carry into the next round.

**A new attempt** of the stage in the same context (a `rerun`, or a
later gate's send-back) carries the latest earlier attempt whose rounds
gathered findings (`Attempt.carried_from`; an attempt that failed
before gathering any passes on what it carried). Its round 1 reviewers
are told the old attempt's last gathered round: the head it read, the
points settled there (not to be raised again) and the points still
open, and they read the change from that head to the new one (`git
diff`, or `git range-diff` when the base moved). A point the old
attempt's last fix pass answered `fixed` is still open, marked for its
fix to be checked, since no round read that fix and the attempt may
have failed on it. The open points are open coming into round 1
under ids qualified with the attempt they were raised in,
`a<n>/r<round>/<reviewer>-<k>`, since ids are unique only within an
attempt; an id carried twice keeps its first qualifier.
Rounds are numbered from 1 again, but for `style_rounds` a carried
attempt's round k counts as round N + k, N being the last round the old
attempt read; the cap is per attempt. A note that contains `start over`
(case-insensitive) gives a plain attempt that reviews the whole branch,
and the rerun question says so. A send-back note leaves `t.rework` when
the attempt starts and is kept on it (`Attempt.rework`) for its first
fix pass; an attempt that failed before any fix pass passes it on to
the very next attempt, and only to that one.

No open point converges the round: the stage's checks run at that
head (see below) and the stage completes bound to it. Open points at
a pass under the cap go by the `review-code` dial: `auto` starts the
fix pass; `ask` is a `review-code` question with `fix`, `accept`
(the head as it is, checks next) and `park`. At the cap (`cap`,
default 3, counting review passes) the question is `review-cap`:
`accept`, `more` (exactly one fix pass, the checks, then one more
review pass, after which the cap question is asked again if points
remain) or `park`; it has no dial. A head no reviewer has seen is
never offered. An answer given after the head moved from the round's
is refused at `decide`, naming both heads and the route (Decisions);
a head that moves after an answer was taken is stale when the runner
acts on it: the ticket parks with both heads named.

**The fix pass** is a fresh implementer session in the lane with the
plan, the branch and `feedback.md`, asked to address each point on the
branch and write `response.md` answering each by id (`fixed` or
`disputed`). It is complete on its Stop with the response settled and
the tree clean and committed; it is held by a busy card after its Stop
the same way, and a response still missing after the idle grace fails
the round. A
tree still dirty when the response settles is waited on for five
minutes from the first dirty pass while the session lives
(`DIRTY_WAIT_MS`, measured from the round's `dirty_since_ms`, so a
restart keeps the clock), because a commit
whose pre-commit hook runs the test suite lands that late (a lane runs
the project's `.githooks` because Dispatch sets `core.hooksPath` on
the clone; design choice 23); dirty past
that, the implementer is nudged in its session (up to the stage's
`on_dirty`), and its next stop gets the wait afresh; dirty past the
wait with the nudges spent or the last one unanswered, or with the
session gone, the round fails. Its head is
`head_after`, an authorised transition. Then
the stage's checks run at that head, and the next round opens there.

**The fix note is the fix pass's scope.** The three questions that
authorise a fix pass (`review-code`, `review-cap`, a resolution's) list
the open points numbered in `feedback.md`'s order, raised then carried
(at most 20 lines, then how many more), and say that `fix --note "take
points 1 and 3; skip the rest"` limits the pass. The note on `fix` or
`more` is kept on the round (`ReviewRound.fix_note`), so a restart
between the answer and the launch loses nothing, and it opens the
fixer's prompt verbatim, ahead of the operator's guidance and the
template; a send-back note that reaches the first fix pass opens it too
(it used to end it). `scope.rs` reads the note: a clause that names
points by number (`points 1, 3 and 5`, `2-4`, `#3`, `take 1 and 3`)
selects them, a negative word (`skip`, `except`, `not`, ...) leaves out
the numbers after it, and `fix everything except 4` leaves out 4. Any
doubt (`?`, `maybe`, `or`, a doubled negative, numbers beside
`everything`, no number in range) passes every point. When it selects,
`fix-points.md` beside `response.md` holds only those points' lines with
their numbers (artifact `r<n>/fix-points`) and is the fixer's
`{feedback}`; the prompt says every other point is out of scope. A
point the note left out and the response does not answer `fixed` is
closed: the next round lists it under "Left out by the fix note",
counted in neither its open points nor its numbering, and no rerun
carries it. Point numbers are derived from the file, never stored.

**The fixer may skip what an unnumbered note leaves out.** A note
that names no number at all (`scope::names_no_number`: no word,
split at whitespace, `,` and `;`, holds a digit unless it is a point id
such as `r1/lint-2`)
leaves points out in words Dispatch cannot read as a selection ("only
the error handling points"). Under such a note the fixer's prompt
says, after the note, that it may answer a point the note leaves out
`- <id>: skipped <the words of the note it relied on, and why they
cover it>`. The point is then closed, as one a numbered selection left
out, when the round's fix pass finished (`head_after` set) and did not
fail at a pull request's file check, the line carries a reason (a
letter or digit after `skipped` and any `:`, `-`, dash or `,`), and the
response does not also answer it `fixed`. A skip with no reason, any
`skipped` line under no note, a note naming a number ("skip 2, it is
wrong", "only point no.2", even "skip the 2 flaky tests") or a numbered
selection, and a skip in a pass that failed at the file check leave the
point open; `accept` on that failure makes the pass good and closes it.
Nothing is stored: skips and their reasons are read again from the
round's note, `head_after`, `out_of_scope`, `state`, `feedback.md` and
`response.md` (`review::skips_of`, which walks the carried attempts
too, qualifying their ids, and drops a skip a later round answers
`fixed`). The skips are listed, each with its text and reason, in the
next `review-code`, `review-cap` and resolution questions after the
numbered points (with how to send one back: `fix --note "also fix
<id>"`, or `more` on the cap question, whose numbered hint says `more
--note` too), in a `rerun` question (which says `check` and `rerun`
cannot send one back), in `summary.md` under "Skipped by the fixer
under the fix note", and in `dispatch show` as `skipped by the fixer:
<id>: <reason>` under the round (`ReviewRoundView.fix_skipped`). From
round 2, reviewers are told the points fix notes closed, the skips and
the numbered left-outs, and not to raise them again. **Sending one
back:** a later `fix` or `more` note that asks for a skipped point by id
(`scope::sends_back`: `fix`, `address`, `handle` or `take`, then the id,
with only other ids, `and`, `also`, `just` or `&` between, no negative
word reaching the verb and no `?`; "skip the naming ones, fix
r1/lint-2" asks, since `skip`, `leave`, `ignore`, `drop` and `exclude`
stop at a `,` or `and` after what they set aside, while "do not ..., fix"
does not ask) reopens it and hands the fixer its
text with the ask to fix it and answer it `fixed`. A note that only
mentions the id ("leave r1/lint-2 skipped") changes nothing. A
reopened point the fixer does not answer `fixed` is open in the next
round and in a rerun.

**The human gate after the review lists the skips too.** A review that
converges asks nothing, so the question of every human gate after it
lists the skips of the newest finished review, after the owner's notes
not done (`review::gate_skipped_listing`): each with its text and
reason, then what sending one back means there. That is worked out from
the stage a `rerun` at the gate goes to, the nearest agent stage before
it (a held gate's own stage), never from a stage's name
(`scheduler::send_back_at`):

- A code review stands between that agent and the gate (`implement`
  before `review-code` before `try`): a `rerun` with a note sends a
  point back and the review runs again after it. The note must say the
  point in words, because the agent is given the note and not the
  review's points.
- No code review stands between (a tester is the nearest agent), or no
  agent stage comes before the gate: sending one back is not offered.
- The gate does not offer `rerun` (a confirmation gate outside its
  agent's hold run): "Sending one back is not offered here.", with no
  word of `rerun`. The options and this line come from one decision.

A lane's gate lists its own lane's skips; a root or joined gate over a
per-lane review lists none, as with the owner's notes. With no skips
the question is unchanged.

A point sent back by a `rerun` and then fixed is still listed at the
next gate, as `a1/<id>`: no review round answered it, so nothing
records that it was fixed. When the list holds such a point, the
question says in one line that it was skipped in an earlier review and
may have been fixed since by what a rerun asked for. The line comes
from the `a<n>/` the id already carries; nothing is stored and nothing
is dropped from the list. Only a review that starts over, by "start
over" in the note of its own `rerun` question, carries no earlier
skips; those words in the gate's note reach the agent, not the review.

**The note's reading is said.** `dispatch decide` prints, under the
line that says the answer was taken, how the fix pass reads the note
over the round's open points (`review::fix_line`): `fix note selects
points 1, 3, 5 of 10` (`point 3 of 10` for one), or `fix note names no
clear selection: all 10 points passed` (`the only point passed` for a
round of one), which is also the line for a note that names neither a
point nor a file. Then `; 12 and 14-16 are beyond the count` when the
note names numbers no point has, and, on a ticket of pull requests,
`; names c.rs, checked after the fix` for the path-shaped words of
clauses with no negative word (at most five, then `and N more`): the
file check reads the fix commit, which does not exist yet, so the
names are listed by shape only and an extensionless name such as
`Makefile` is not listed though the check may still allow it. Runs of
three or more numbers read `a-b`. The same line is the `answered`
event's clause after the answer, `review-code by you: fix (<line>) —
<note>`, so a cut from the end reaches the note first; the port's
`DecisionView.fix_selection` and the Timeline's answered decision row;
and `dispatch show` under the round, `note: <note>` then the line, from
the answer until the round takes the note and for as long as it keeps
it. Nothing is stored: the line is derived from the decision's note
and the round's `open_points` each time it is read. A decision names
no round, so an answered one that has been acted on is read against
the round that was last when it was answered, and only when that
round took the note; an ignored or stale answer says no selection. A
note on `accept` is refused at `decide`, the question still waiting: no
fix pass would read it.

**A pull request's fix is checked against the reviewed files.** On a
ticket taken from pull requests, the prompt says the branch is someone
else's and only the reviewed files, plus any the fix note names, may
change. When the fix is committed, before the checks,
`git diff --name-only --no-renames base..head` of the round (what the
reviewers read) is compared with `head..head_after` (what the fix
changed; a tree diff, so a merge of the base shows the base's files and
a rename both paths). A file in neither the reviewed diff nor a clause
of the note that names it with no negative word fails the round with
every such file named (`ReviewRound.out_of_scope`); a listing error
fails it too. The question offers `rerun`, `accept` and `park`:
`accept` keeps the commit and runs the checks at it; `rerun` reviews
the branch as it is, so the owner resets the commit by hand first to
undo it. Dispatch resets nothing. A resume asks the same three.

**The checks** are the stage's own command gate, required. `like =
"implement"` names an earlier stage's command gate by reference: an
accepted head whose checks that stage already ran (same command, same
head, exit 0, the tree clean) is not checked twice; any other head,
and any other gate, runs. A failing check is the ordinary checks
question (`rerun`, `check`, `park`); `check` runs them again on the
same head. The rewrite after the checks pass has its own question,
`rerun | keep | park` (see "Clean commits"). A check lost to a runner
restart starts again on the same clean head, the one child that does,
once the orphan's group is gone or killed.

**Clean commits.** `commits` says what the stage does to the branch's
history once the checks pass at the head it completes at: `keep` (the
default) leaves the commits as the implementer and the fixers made
them; `fold` folds each fix round's commits into the commits they
amend; `one` makes the whole branch one commit, with the message and
author of the last commit that no fix round made and that is not a
`fixup!` or `squash!` commit (the first commit when every one is), and
each `squash!` body appended. A fixer's commits are all fix-round or
autosquash commits, so that is the implementation's last commit, not a
spike's before it. One exception: the oldest commit whose author
(name, email and raw date, which a rebase keeps while it changes the
sha) is the `author` an earlier `one` rewrite of a review attempt in
the same context recorded leads instead, so a rerun's commits fold
under the message that fold kept. A rewrite counts when it was not
skipped and either its attempt completed at its `after` or it found
stale messages (it moved the branch and stopped at its `message`
question); the attempt's state is not read, since a rerun cancels it
and keeps the commit, and a commit no longer on the branch matches
nothing. A `fixup!` or `squash!`
commit folds into its target the way git's autosquash finds it (the
subject, then a sha prefix, then a subject prefix; a `squash!` keeps
its body). Any other commit a fix round made, from that round's
reviewed head to its `head_after`, folds into the tip of the folded
history at the head that round reviewed. Every review attempt of the
stage in the context counts, so a carried rerun folds the earlier
attempt's fixes too; a round whose heads a refresh has since rebased
away drops out and its commits stay as they are. A merge among the
commits fails the attempt. The fixer convention that makes this
useful: commit with `git commit --fixup=<sha>` naming the
implementation commit the fix amends when that is clear, and a plain
commit otherwise.

The rewrite happens in the attempt's completion, never as a new launch
and never with a push. The tree must be clean; the new commits are
built with `git merge-tree` and `git commit-tree` (no hook runs), and
their tree must equal the tree the checks passed at before the branch
moves; the move is a compare-and-swap (`git update-ref HEAD <new>
<old>`); after it the head, a clean tree and the same tree are checked
again, and the branch is moved back if any fails. The checks are not
run again: the tree is identical. The rewrite's own failures (no plan,
such as a merge among the commits; a replay conflict; a different
tree; a refused move; a move undone because the tree read wrong after
it) fail the attempt with `rerun | keep | park`, the branch at the
reviewed head. `rerun` reviews the branch again and folds it the same
way, which usually fails the same way. `keep` completes the stage at
the reviewed head with the history as it is, recorded as `skipped =
"the user kept them after the rewrite failed"`, and runs nothing: it
parks if the branch has moved from the reviewed head or if the checks
did not pass there (the attempt's own, or the ones reused from the
`like` stage), and fails the attempt again with `rerun | keep | park`
if the tree is not clean, so `keep` works once it is cleaned. A move
undone because the move left the tree dirty usually leaves it dirty,
so clean the tree before answering `keep`. The attempt keeps
`failed_at_rewrite`, so a park and a resume ask `rerun | keep | park`
again. Any other failure of the completion fails the attempt with
`rerun | park`. The intent (`rewrite`
with no `after`) is saved before git writes anything: a restart that
finds the branch still at `before` rewrites again, one at another head
with the same clean tree completes there, and anything else fails. The
old commits stay reachable through the branch's reflog
(`gc.reflogExpireUnreachable`, 30 days by default). A tree dirty when
the checks start or finish keeps the checks question (`rerun | check |
park`): the checks did not run on what is in the tree, so running them
again is a fair answer, and the rewrite never starts. Only a tree the
rewrite itself finds dirty (after a restart) fails with `rerun |
park`.

A branch the remote already holds is not rewritten: the rewrite is
recorded with `skipped = "the branch is published"` and the history
left alone, since folding it would make the next ordinary push a
non-fast-forward. Published means the lane's `pushed` is set, an
attempt in the context has a pull request, or the remote-tracking ref
of the checked-out branch (`refs/remotes/<remote>/<branch>`, read
locally, no fetch) holds a commit of `base..head`. The ref is the
signal that matters: an agent's `git push` records nothing on the
ticket. A ref holding only commits of the base or older does not
count. A pull-request pipeline takes only `keep`.

**The commit count after the review.** The agent stage right after a
code review whose `commits` is `one`, or `fold` with a stage before it
that says `keeps_commit = true`, counts the branch's commits before
its agent starts: `git`'s commits from the lane's base to the head the
stage starts at, after any refresh, so a commit added after the
review by anyone is counted. The limit is one, plus one for each
`keeps_commit` stage. Over it, the attempt fails before any session
starts, with the count and each commit as `<short sha> <subject>` in
the reason, and asks `rerun | park` (no `keep`); amend or fold the
commits by hand in the lane and answer `rerun`, which counts again.
Within a limit above one, the prompt says how many commits the branch
carries by the pipeline's declaration, names the subjects of the
earlier ones, and asks for them under a `Commits` line in the body.
A review with `keep`, or `fold` with nothing kept, asked for its
commits to stay as units, and nothing is counted. `keeps_commit` is
refused on a code review stage, on a stage with no code review after
it, and alongside a later code review with `commits = "one"`, which
would fold the kept commit too.

**Folded messages.** A fold keeps the message of the commit a fix
folds into, so a review that renamed `old_name` to `new_name` can leave
a folded commit saying it adds `old_name`. Once a `fold` or `one`
rewrite has moved the branch, each folded commit that absorbed a fix
(a group of more than one commit) has its message checked: the names
it wraps in single backticks (outside fenced blocks; a trailing `()`
and a `:<line>` location dropped; only spans of `[A-Za-z0-9_-./:]` at
least three long that are not all digits or a sha) must each occur,
as a whole word, in the folded commit's diff (added or removed lines,
file headers), anywhere in the tree at the folded head, or, for a
path-like name, as a tree path or a path's suffix. A name with `::`,
or a `.` that is not path-like, also counts when its last segment
occurs. Prose is never read, and only names the check is sure are
missing are reported. The check backs up the fixers' `squash!`
convention and does not replace it: a name that a `squash!` commit's
body in the same group also names has been addressed and is not
asked about, and the squash bodies' own names are not checked. A
published branch, an identity fold and `keep` check nothing. A read
error is logged and the attempt completes as before: the check is a
backstop.

A stale message holds the attempt open with the branch at the folded
head, before the `pr` stage opens anything, and asks `message`:
`rewrite | accept | park`, naming each stale commit by subject and
`<head>~k` with the missing names. `accept` completes the stage at the
folded head with the messages as written. `rewrite` starts the stage's
`implementer` operator, with `message/input.md` in the attempt
directory listing each stale commit, its message, the missing names,
the rounds' `r<n>/response` files and the plan, and asking for each
new message in `message/<sha8>.txt` (the folded commit's first eight
characters); a Claude rewriter may write that directory. The agent
writes files only: it does not commit or amend. Once it stops with
every file settled, its session is killed and Dispatch replays the
folded commits one for one with the new messages, through the same
replay, tree-equality check and compare-and-swap move the fold uses,
so the tree is unchanged by construction and checked before and
after; no hook runs and nothing is pushed. The reworded messages are
checked again, and the attempt completes at the reworded head. A
rewriter that stops without a file, leaves an empty file or subject
line, or whose swap is refused asks again with `accept | park` only,
the branch where it was; a second agent run is never spent unless the
user chooses it. A tree that is dirty, or a head that moved, while the
rewriter ran parks with both heads named. An answer given after the
branch moved is refused at `decide` (Decisions); a branch that moves
after an answer was taken parks with both heads named. `launched` is saved before the rewriter's
`session.new`, so a lost reply is found again by recovery and never
sent twice; `moving` is saved before git writes the reworded commits,
and a restart reads it as a rewrite's intent is read, against
`message.from`: the branch still at the folded head swaps again,
another head with the same clean tree is where it landed, and anything
else fails the attempt. A `message` dial of `auto` accepts without
asking, since `rewrite` spends an agent run.

**Records.** One attempt per context per stage run, with `rounds` on
it: each round's base, head, reviewers (name, kind, session or launch
intent, completion, result), the aggregated feedback, the open point
count, the implementer's session, response and `head_after`, and its
state (`reviewing`, `findings`, `fixing`, `fixed`, `converged`,
`accepted`, `failed`), plus `carried_from` and `rework` (see "A new
attempt") and `rewrite` (see "Clean commits": the mode, `before`,
`after`, the commit counts `from` and `to`, `skipped`, and, from
"Folded messages", `stale` (each stale commit's index, subject and
missing names) and `message` (the answer, the folded head `from`,
`launched`, the rewriter's session and its settling, `moving`, the
reworded head `to`, and `failed`); once the branch moves to a reworded
head, `after` is that head; and for `one`, `author`, the author name,
email and raw date of the commit it leaves, read before any replay, so
a one-commit branch that replays nothing records it too). Artifacts
per round: each reviewer's file (`r<n>/<reviewer>`), `r<n>/feedback`,
`r<n>/response`, `r<n>/checks`, and for a rewording `message/input`
and `message/<sha8>`;
and once the attempt completes, `summary` (`summary.md` in the attempt
directory): how it ended (converged, or accepted with how many points
open), how its commits were folded or why they were kept, the names a
folded message carried and what became of it, what it
carried, the last round's points left to the merge, its
open points when accepted, and every round's points found but not
done.
The wire view carries `AttemptView.rounds`; the ticket page shows one
line per round. Nothing in Switchboard's `model.rs`, `AppAction` or
`Effect` changed: reviewers and implementers are ordinary sessions
over the existing port commands.

**Runner children.** A command reviewer's launch intent is written on
its record before it starts; a restart that finds the intent with no
result fails the reviewer, never starts a second copy and never kills
an unrelated process. Children run in their own process group and are
killed with it when the ticket parks or a rerun retires the attempt.
A check's group is recorded on its `GateRun` as the leader's pid and
its start time (`ps -o lstart=` under `LC_ALL=C`, `TZ=UTC`), and a
command reviewer's on its `ReviewerRun` the same way. A runner that
finds a running gate whose check it never started, on the next pass
that polls it or on a park or a close, looks at the recorded group; a
command reviewer is adopted the same way, on the poll that finds it
lost and on a park, a close or a failed round. No member left clears
the record; a live leader with another start time took a reused pid
and is left alone. A live leader with the recorded start time is ours,
and the group gets TERM, then SIGKILL past the stop limit, counted from
that group's first TERM across restarts. A gone leader, or one whose
start time `ps` could not read, proves nothing by itself (the id may
have gone to a new group whose leader exited), so its group is left
alone unless an `orphans_killed` entry for the same group is younger
than the stop limit: a pgid cannot be reused while a member lives, so
that entry vouches for it, and the group is killed again, with SIGKILL
at that entry's time plus the limit. A leader that dies of the TERM
(the usual `sh -c`) therefore no longer frees a member that ignored
it. The kill is recorded on the attempt's `orphans_killed` (with the
reviewer's name for a command reviewer) and logged as
`check-orphan-killed`; only then do the checks start again, the lost
reviewer fail its round, or the attempt read cancelled. A lost
reviewer's `Failed` waits for its group, so the `rerun` that would
start it again in the same tree, beside the old one and its build
locks, is not offered while it runs. Two gaps are left: a leaderless
group with no fresh entry (its leader exited before any restart, or
the entry is past the limit) is left running; and a crash between the
spawn and the save that records the group, one `fsync` long, leaves a
group no record names, which for a command reviewer is failed "lost"
with nothing killed.

**Validation** refuses: an unknown or repeated reviewer, a command
reviewer with no `argv`, a missing implementer or one that is not Claude
Code, `cap = 0`, a subject other than `branch`, no command gate,
`operator`, `review` or `writes` beside `reviewers` (an evidence
directory excepted), a project without branches, a command operator
anywhere but as a reviewer, and a `like` that names no earlier stage
with a command gate of its own, and `commits` on a stage without
reviewers, or other than `keep` in a pull-request pipeline (an unknown
value is a parse error).

**Templates.** `review_prompt` takes `{base}`, `{head}`, `{worktree}`,
`{feedback}`, `{no_feedback}`, `{plan}`, `{branch}` and the `{issue.*}`
values; when earlier points are open the reviewer is also told
`{previous_feedback}` and `{previous_response}` and how to withdraw
or keep each. `fix_prompt` takes `{feedback}`, `{response}`,
`{worktree}`, `{branch}`, `{plan}`. Operator guidance is rendered with
the same values and comes first. Four texts follow every agent
reviewer's template, whatever the stage's `review_prompt`: on round 1
of a carried attempt, the old attempt's settled and open points and the
range to read; on the first review of a rebase (below), the check of
it; when the ticket has a plan, its decisions section (a heading whose
title, after an optional number, starts with "Decisions") as settled,
with how to write a `decided:` point, or that the plan lists none (an
unreadable plan file adds nothing); and how to tag a `style:` point.
For a joined or root review over per-lane plans, `{plan}` is each
lane's plan path followed by its lane in parentheses, in pipeline
order, and the decisions text comes one block per lane.
A command reviewer gets no prompt: its points are untagged and hold the
round open.

Out of scope for this cut: reviewers seeing each other's points, a
workflow or a human as a reviewer, review of anything but a branch,
cross-lane review of a joined result, and releasing the slot while
every lane waits on a question (an open review attempt holds the
ticket's slot as any open attempt does).

## Resources and slots

- A hold is taken by writing it onto the ticket record under the
  writer lock, checked against every other ticket's holds. A
  resource may be named in several runs of consecutive stages; it is
  released when the last stage of a run completes and taken again at
  the start of the next run, and released when the ticket is cancelled
  or a decision rejects it, never on a restart. A code review stage
  may not name one: a `take` or a `dispatch restart` onto a file whose
  code review stage does is refused, while a ticket already running
  under such a copy runs on.
- The hold is taken before the stage's lanes are brought up to their
  base, so a ticket waiting for it starts nothing: no rebase, no
  rebaser, no `refresh` question. Only the first stage of a run brings
  the lanes up; a later stage of the run looks at what was deployed
  earlier in it. A hold at `implement` costs a slot like any other.
- A ticket waiting for a resource reads `my-dev, held by <id> (#n)
  from <stage>`, naming the stage the holder took it at, or the stage
  a send-back carried it to. Two tickets waiting
  for a `count = 1` resource, one at `implement` and one at `deploy`,
  race for it; the back half is not preferred.
- An in-place lane (no `worktrees`) is an implicit resource named for
  the repository path, held from the first stage in that lane to the
  stage whose `release` names it (the last stage in the lane when none
  does). Before a ticket takes it, the tree must be clean and on the
  lane's base; a dirty tree is a decision, not a stash. Releasing it
  is Dispatch checking out the base again, after copying whatever the
  ticket still needs out of the tree.
- A hold is released only after every writer that could touch the
  resource is confirmed stopped, by the cancellation sequence under
  "Decisions"; a deploy still running keeps `my-dev`, including one a
  runner restart lost. As built, a hold is released on the pass after
  the ticket leaves its range (an advance, a send-back, the pipeline's
  end), once the services it started there read back as gone: each
  `before` exited, each session killed and read back gone, each port
  binding again, and each session removed with `session.remove`. A park
  or a close releases the same way. A stop not confirmed within two
  minutes (`STOP_LIMIT_MS`) is a `stuck` decision with `wait` and
  `released`, asked even while the ticket parks or closes; only a
  `released` answer lets a hold go without the runner's confirmation. A
  stop that ends on its own after asking withdraws the question in the
  write that records it.
- A hold taken past the first stage of its run (a ticket parked at
  `try` or `tried`, then resumed) cannot trust what the run's earlier
  stages did: another ticket may have deployed since, and parking
  stopped the services the tester ran against. Every completed attempt
  of a stage earlier in the run containing the retake is cancelled,
  an earlier run of the same resource is left alone, and the ticket
  goes back to the earliest, where a `rerun` question asks before anything
  deploys or reads the old commit. Each later agent stage brings its
  services up again before asking the same, and a human gate in the
  run asks afresh, so `tried` is never asked with nothing served. A
  workflow stage cannot be sent back this way, so a pipeline file may
  put one only last in a `needs` run. A frontend-only ticket goes back
  to `deploy` when the deploy falls back to the backend's base, and to
  `try` when the stage has no `without_lane`.
- The in-place lane hold above is not built: a stage whose `needs`
  names a lane parks, saying so.
- Holds cover Dispatch tickets only. Dispatch cannot see a manual
  deploy to `my-dev`; `dispatch status` shows the holds so you can
  look before doing one by hand.
- A held stage (an agent stage with a human gate) keeps its slot and
  its resource for the whole hold: deploy and build both naming
  `my-dev` hold the stack from the deploy until the owner answers
  `proceed`, and its services stay up as long. From its first Stop its
  question also takes a `waiting_on_me` seat. After a park, `dispatch
  resume` retakes the hold and sends the ticket back to the start of
  its `needs` run with a `rerun` question, so the build starts a fresh
  attempt and a fresh note; the branch keeps its commits. With
  `counts = false` on the held stage it keeps the resource and the
  `waiting_on_me` seat, and no slot.
- `slots` counts tickets that have a running attempt or hold a
  resource. A ticket sitting at a human gate with no holds costs no
  slot, and neither does a gate-only stage (`lanes`, `ready`) or a
  ticket closing past its last stage: they launch nothing, so they
  run beside a full project. When `waiting_on_me` pending decisions exist in a project,
  nothing new is started there until one is answered; running attempts
  finish.
- A stage with `counts = false` is outside the limit: a ticket standing
  at it costs no slot, whatever is open or held there, and enters it
  with every slot taken. That is the whole stage, so an agent that runs
  at it runs over `slots`; a resource in the stage's `needs` is how to
  cap it. `waiting_on_me` and `min_free_gb` still apply. A stage that
  does not run for a ticket (a lane it did not choose) marks nothing.
  `dispatch status`, `dispatch brief` and the Dispatch page say `N of M
  slots in use, K waiting outside the limit`, the second part only when
  there are some.
- A resource carried off such a stage does not count until the ticket
  is given a slot. Until then the ticket queues with the resource in its
  hands: two tickets that each carry one take the one slot in turn. A
  resource the next stage does not name is let go while it waits, and
  services a send-back marked to stop are stopped.
- A ticket that holds one resource and waits for another, whose holder
  owes a slot, gives its own slot up until it can move, so the holder
  can take one and let go.
- **A ticket moved back to agent work from a point where it held no slot
  (a gate's `rerun`, a fixer at `ready`) now waits for a free slot
  instead of starting over the limit.** So do a rebaser and a resolution
  review at a stage that is entered without a slot. The answer is taken
  up at once; only the start waits. A ticket that had a slot when the
  pass began keeps it through its own answers.
- Such a ticket reads `waiting for a slot`, or `answered, waiting for a
  slot` when an answer is newer than its last agent. The freed slot goes
  by queue order, so a ticket sent back goes ahead of one taken after it.
  A fixer or rebaser held back at a pull request gate starts on the pass
  after a slot frees, without waiting out the poll interval; while the
  project is full the pull request is read no more often than before,
  and a pull request that turns green ends the wait. A lane whose
  rebaser is held back is fetched again when there is a slot, not on
  every pass.

## PR checks and merges

`pr-checks` is bound to a PR id, its repository and provider, and the
branch's head revision at the time of the check. Its readings are:
pending (wait), green at the head (pass), red at the head (a decision
with the failed check named), no PR or no checks configured (a
decision; a `none` reading within two minutes of the head's last move,
`PR_YOUNG_HEAD_MS`, is pending instead, since a provider attaches a
pushed head's checks a little after the push, and a push Dispatch made
counts as a head move), and any lookup error (retry with backoff, a
decision after an hour). Green at an older head is not green: a moved
head voids it along with every other result made against the old head
set, as described under "Stage semantics".

A provider can also lag a push itself and keep reporting the head from
before it. When the tree sits at the head Dispatch last pushed to the
lane's branch (the lane's `pushed`, recorded only once git said the
remote took it), a reading of another head is waited on for
`PR_PUSH_LAG_MS` (two minutes, so at least one more reading falls
inside it) rather than asked about, and that reading's `conflicting`
never starts the rebaser on a tree that was just rebased. Past the
grace the `pr` question names both heads and says either the provider
has not caught up or the branch moved since, and asks for the remote
to be compared with the tree: `pushed` is never cleared, so Dispatch
cannot tell the two apart. A push by hand or by an agent gets no
grace.
`pr-merged` reads the same PR and resolves the pending merge decision;
it never merges.

The provider is read from the lane's remote (the lane's `repo`, else
the project's, else the tree's own `origin` for a project named by
`root`): a `github.com` remote is read through `gh`, a
`bitbucket.org` remote through the Bitbucket Cloud API with `curl`
(the account token from `BITBUCKET_EMAIL` and `BITBUCKET_API_TOKEN`
in the runner's environment, else `<data dir>/env`, handed to curl on
stdin and never logged; Bitbucket reports a short head, which matches
the tree's by prefix); `provider` on the gate overrides the guess.
Another host parks the ticket saying so, as does a tree with no
remote at all, whose "ready" is a human gate (the PTA pipeline). A repository that runs no CI says `checks = "none"` on the
stage, and the gate then passes on an open PR whose head is the
tree's head, without reading checks; without it, a PR with no checks
is the decision above, every time. Every reading but pending and
green is one decision, `pr`, with `recheck` and `park`: the attempt is
never failed, since the work is done and the world around it is what
needs a look (open the PR, push the branch, fix the workflow), and
`recheck` reads again on the next pass instead of after the poll
interval of a minute. A merged PR passes whatever its checks say. The
PR is recorded on the attempt (provider, repository, number, url, the
head it was at, what its checks said, when) and shown on the ticket
page.

On GitHub a reading is two reads: `gh pr checks` (every check of
every workflow at the PR's last commit, gh keeping the newest entry
per workflow, name and event) and the workflow runs on the head
(`actions/runs?head_sha=`, every page, the newest run per workflow and
event). Neither is complete alone: a job behind `needs` has no check
until its dependency ends, a job being rerun is in neither check list
for a second or so after the rerun while every other check reads
green, and the run list can lag the checks by a few seconds
(`spikes/20261207-2020-rerun-checks`). In this order: a check failed
or cancelled is red; a check not yet green (queued, running, or in a
bucket gh does not name) or a run not completed waits; a run that
ended other than `success`, `neutral` or `skipped` is red even with no
check of its own (a `startup_failure`), below the wait because a
rerun's first reading can still show the old run; no checks at all is
none; otherwise green. Every run created for the head must be green;
the pipeline names no list of workflows. Bitbucket keeps its reading
of the statuses as it was, and the first of the two holds below is not
applied to it: posting a status again may rename it.

No one reading proves a pass, so two holds sit on top of it. Every
check this context's gate-only attempts read at the same head on the
same provider and repository is kept on the attempt's record
(`checks_read`, written by every reading while the head is the same
commit, kept through a failed lookup and a reading that finds no PR);
one that is absent from a reading is written back as `missing`, and
turns green, none, or a failure made only of runs into pending (a red
check stays red). An attempt sent back counts; one cancelled otherwise,
or started before the ticket's last `dispatch restart`, does not, so a
restart is the one thing that forgets a name. And green on a head that
moved under `PR_YOUNG_HEAD_MS` ago (counted from the attempt's start,
a `recheck` answer, or Dispatch's push) is recorded as `pending`, not
`passed`, since a supervisor merges on `passed`; a green `ready` takes
at least two minutes. A check seen once that never comes back (a
deleted run) holds the stage, shown as `missing`, until `dispatch
restart`.

Red checks at the tree's head go to the fixer only for the names with
a red check other than `cancelled` or `timed_out`: a cancelled or
timed-out job (a runner never acquired) is cured by a rerun on the
provider, not a change. When nothing else is red the reading is the
`pr` question, naming them: `PR #7 checks failed: macos; macos was
cancelled, and a rerun of the job on the provider is the usual cure:
rerun it there, then answer recheck`. Whether a job was cancelled is
read from its check: the run of an unacquired job concludes `failure`;
a run's own `cancelled` or `timed_out` counts only where no check has
its name. A question about a failure beside such a job (no fixer, a
spent `max_fixes`, or the one at `merge`) names both and what each
needs.

At `merge`, the checks are read once more before the merge question,
where a `pr-checks` stage precedes the watch and does not say
`checks = "none"`, and only while that question is not already asked.
First the PR's head is compared with the head that stage's latest
completed attempt passed at: a PR moved since (a push by hand) is not
read, and the merge question says so in place of "merge it there"
(`ready passed at <old> and the PR is now at <new>; bring the tree up
to it, then answer recheck.`), replacing one already asked. Its
`recheck` goes back through `ready` only once the tree is at the PR's
head; before that the same question is asked again, since a refresh
at `ready` would push the old tree with a lease on the new head. At
the same head the reading has the missing-check hold and no young-head
window: green asks the merge question and withdraws the attempt's `pr`
question, pending waits for the next poll, and red or none is the `pr`
question (no fixer); a lookup that fails is retried quietly for an
hour. What was read goes on the merge attempt's `checks_read`, its
`checks` staying `open`. A merge by hand withdraws a pending `pr`
question. `dispatch show` lists each attempt's `checks_read` under its
PR line: `<workflow> / <name> (<event>): <conclusion>`, and `workflow
<name> (<event>): <conclusion>` for a run; on a completed `ready` that
is the list it passed on.

A PR the provider reports as conflicting with its base (GitHub's
`mergeable`; on Bitbucket, any path of the pull request's `diffstat`
marked `merge conflict`, `local deleted` or `remote deleted`, read
once per reading of an open PR, a `diffstat` that cannot be read
leaving it unknown) is rebased rather than asked about when the
policy names a `rebaser`. At `merge` it goes back through the
`pr-checks` stage before it instead (below), so the checks are read
again after whatever rebases it; the rebaser runs at `merge` itself
only in a pipeline with no such stage. The rebaser is an agent
attempt of the same stage in the lane, made by `session.clone` from the lane's last
finished agent so it knows the change, told the PR, the base, the plan
and where its notes go, and asked to rebase, resolve, run the checks
and push with `--force-with-lease`. The gate's own attempt stays open
and reads the PR again once the rebaser has stopped and its notes
settled. The conflicting head is on the rebaser's attempt: a rebase
that leaves the PR at that head, a policy without a rebaser, and a
spent `max_rebases` are each a `pr` question with `recheck`. A
remedy's completion logs as `rebaser complete at <head>` or `fixer
complete at <head>`, never the bare `complete` of the stage's own
agent, so the log does not read as the stage finishing.

A branch does not wait for a PR to be brought up to date. With
`refresh` on (the default), each stage that launches something begins
by fetching the lane's base and, when the base moved since the lane's
`base_sha`, bringing the branch up to it: a branch with no commits of
its own simply moves, one with commits is rebased, and either way
`base_sha` becomes the new base and the next agent's prompt says the
base moved and names the range, so a plan written against the old
code is read with that in mind. When the provider reports an open
pull request for the lane's branch, a branch the refresh rewrote is
pushed with `--force-with-lease` on the head the lane's records last
saw (the newest attempt in its context that recorded one, or the
lane's `pushed`, the head a refresh last pushed, when that came
later), after the rebase or the rebaser, at whatever stage the refresh
runs; a lane without one pushes nothing, and a refused lease is left
to the `pr` question about the head. `ready` trusts the recorded push
while the provider catches up, as described under "PR checks and
merges". A rebase is made as Dispatch (`dispatch@localhost`, the
author kept) when git has no committer identity. One that stops on a
conflict is aborted, and the policy's `rebaser` is continued from the
lane's last finished agent,
told the base and the stage's checks, and asked to resolve without
pushing or, when a conflict's intent is unclear, to leave the branch
as it was and say why; the stage waits for it, reads the branch again
when it stops, and after `max_rebases` such attempts, or without a
rebaser, asks a `refresh` question with `recheck`. The rebaser's
attempts, and the `rerun` questions about them, carry the
pseudo-stage `refresh`, so no stage mistakes them for its own; the
`refresh` question carries the real stage, is named `refresh`, and
names the files the rebase conflicts in (`Repo::conflicting_files`,
`git merge-tree --name-only`) when they can be read.
Either holds the stage. A rebase that stops for another reason (no
unmerged files: a signing failure, say) is aborted too, but starts no
rebaser and records no conflict: the stage waits on a `refresh`
question carrying git's message, and `recheck` runs the rebase again.
A worktree with a rebase stopped part way
(`Repo::rebase_in_progress`, either backend), or whose `HEAD` is not
the lane's branch (`Repo::branch_head`), is not read at all, since
nothing read from `HEAD` there is the branch's: the stage waits on a
`refresh` question saying so, answered `recheck` once the owner has
finished, aborted or checked out by hand. A rebaser that fails holds
the stage on its `rerun` question, which says when it left the tree
mid-rebase; `rerun` reads the lane again rather than launching
another, so a hand-finished rebase is brought up, an aborted one
conflicts again, and one still stopped asks the `refresh` question. A
stage held on a lane is not marked refreshed, so a park and resume,
which withdraws the question, reads the lane again.

A lane on a recorded base (see "A ticket on another base") is read the
same way with three differences: the base is the recorded branch; the
refresh first reads whether that branch merged, went away or was
force-pushed, and asks a `base` question before anything moves when it
did; and a bring-up is `git rebase --onto <onto> <base_sha>`, so only
the ticket's own commits are replayed, with "already up" read by
ancestry rather than the behind count. The rebaser's and the rebase
remedy's prompts name that command.

A stage that holds a resource past the first stage of its `needs` run,
a gate-only stage and one that serves lanes are not refreshed: they
look at what was inspected or deployed earlier, and moving the branch
under them would not. The stage that opens a run is, once its hold is
taken: a ticket waiting for the hold starts no rebase, no rebaser and
no `refresh` question.

The ticket's own tree is brought up to the project's base at every
stage but a gate-only one, including those the lane rule above skips:
that rule keeps deployed lane code still, and services serve the
lanes' worktrees, not the tree. A ticket with a chosen lane on the
tree's branch (a lane with no `repo`) leaves the tree to that lane's
own refresh, and a bring-up moves the recorded base of every lane
with no `repo` along with the tree, so one chosen later starts from
where the tree sits. A tree with uncommitted changes outside its nested
lanes is left alone with a log line; changes inside a nested lane's own
worktree are that lane's. A tree with no commits of its own moves;
one with commits is rebased, and when that rebase conflicts git aborts
it (as it does a rebase that stops for another reason), the tree
stays where it was, a warning is logged, and the stage
runs: no rebaser and no question, since both are about lanes. A
bring-up is recorded as the ticket's `tree_refreshed` and logged as a
`refreshed` event naming `root`. A ranged restart puts the tree back at
its head at the stage's entry and `tree_refreshed` and the repo-less
lanes' `base_sha` back to what they were then (all only when that head
was read), and the stage brings the tree up again on re-entry.

A lane with no `base_sha` gets its fork point from the base as
`base_sha` while it is still behind, before anything moves, so the bring-up after a rebaser reads the old base; a lane not
behind whose fork point is the base itself never moved, and records
that as `base_sha` with no bring-up; one whose fork point cannot be
read has an unknown old base and records `from` empty. Each bring-up
is recorded on the lane (`LaneRecord.refreshed`) with `from`, `to`,
whether the branch had commits of its own (its head before the
bring-up was not the old `base_sha`, or, when that is unknown, not the
new base), when it was recorded, and, when it followed a rebaser
(nothing left behind), that rebaser's notes: the latest finished
`refresh` attempt in the lane started after the lane's previous
bring-up, none after a bring-up recorded before its time was. The
first code review round that reads the new base after a rebase with
commits is told to check it: both sides of every conflicted hunk
present, and the base's additions in `from..to` unchanged by the
branch (with an empty `from`, the additions the rebase brought in,
naming no range), with the rebaser's notes when there are some. A
later round or a rerun that already read that base is not told again.

A rebase that conflicts is recorded on the lane (`LaneRecord.conflict`)
before the rebaser starts or the question is asked: the head the branch
was at, which is the last head a review read, its base, the base it
would not rebase onto, the stage, and the branch's commits whose
replay conflicts (`Repo::conflicting_commits`: each commit merged with
`git merge-tree` onto the result of the one before, writing no ref;
empty when it cannot be read). A conflict seen again keeps its head and
base, since the stage is held and nothing has read the branch since, and
updates the rest. A stage that goes ahead without a bring-up (a tree
left alone) drops the record: the stage reads
and moves the branch, and a later rebase that conflicts records its own.
The bring-up moves it to `refreshed.conflict` when the branch was
rewritten since the rebase stopped (by the rebaser or by hand), with the
bring-up's stage, and records the head it reached as `refreshed.after`;
a branch git rebased untouched onto a newer base resolved nothing, and
the record is dropped. A bring-up with a conflict at a stage after the
pipeline's last code review stage, whether or not it pushed,
gets one resolution review before the stage runs: an ordinary `review`
attempt under the pseudo-stage `resolution`, shaped as the last code
review stage with one reviewer (the policy's `resolution_reviewer`,
else that stage's first that is not `style`), one pass, style points
left to the merge and the default `No findings.` sentinel. Its prompt
names the reviewed head and base, the new base and head, the
conflicting commits, and the one range to read, `git range-diff
<from>..<before> <to>..<after>` (with the base unknown, the fork point
of the reviewed head from the new base, or else a commit-by-commit
comparison), with the rebaser's notes. A clean review completes it at
the head with nothing run. Points are a `resolution` question, `fix |
accept | park`, auto only when the `resolution` dial says so (not the
`review-code` dial): `fix` is one fixer, the stage's checks and its
`commits` mode (a published branch keeps its commits), and the attempt
completes with no second reviewer; `accept` completes at the reviewed
head. A failed pass asks `rerun`, and a rerun reviews the same
resolution afresh, carrying nothing. A conflict brought up at or
before the last code review stage is read by that stage's rebase
check and gets no pass. A conflict at `ready` with an open PR is
reviewed too, though the bring-up has pushed the resolution already:
passing checks say nothing of whether a resolution kept both sides. The pass holds `ready` before
its checks are read, and a fix that passes the checks is pushed to the
PR with a lease on the head the bring-up pushed and recorded as the
lane's `pushed`, so `ready` reads a provider still at the old head as
lagging the push; with nothing pushed by the bring-up (no open PR, a
refused lease) there is no lease to give, and the head is left to the
`pr` question. A pass belongs to the bring-up it started at or after,
so a later one gets its own.

Pull-request tickets are someone else's branch and are never
refreshed; `lanes`, a human look and the merge watch launch nothing
and are not refreshed either.

The merge watch does notice a base that moves under it into a
conflict. On each reading of an open PR (once a minute) where the
`pr-checks` stage before it would refresh, it fetches the lane's base
and, when the base moved off the lane's `base_sha`, asks
`Repo::conflicting_files` whether a merge of the tree's head with it
conflicts, touching no tree or ref. A fetch or probe that fails is
logged and reads as no conflict, but like a provider that has not
decided (no `mergeable`) it leaves a pending merge decision as it was
asked, so a flaky fetch does not ask it again under a new id; a
provider reporting the PR `conflicting` is heard all the same. A
conflict found that way, or the provider reporting the PR
`conflicting`, sends the ticket back to that `pr-checks` stage
(`ready`) with the stage not yet refreshed: the merge attempts still
open and the last completed attempt of every stage from `ready` to the
watch are cancelled `sent back from merge: <why>`, the pending merge
decisions with them, and every context goes back at once. A lane whose
PR already merged (its merge attempt completed) is left out: its
passes stand, and the refresh neither rebases nor pushes it. `ready`'s
stage-start refresh then rebases, runs the rebaser on a conflict and
pushes with the lease; `ready` reads the checks, and the ticket
returns to `merge` with a new decision. A human gate between them asks
again about the new head. A base that moved cleanly is left alone,
since every trip costs a push and a CI run (and on some providers the
approvals); `recheck` on the merge decision sends it back regardless,
once it has read each PR the watch waits on again: one merged by hand
since the last reading is left to the next pass to close, and one that
cannot be read is named on the decision instead.

Nothing is sent back, and the merge decision names the conflict and
why instead, ending "Fix it there, then answer recheck", when the tree
of any chosen lane that has not merged, or of a `root` or `joined`
watch, is not clean (the refresh would leave it, and a rebaser would
be started into it), when the provider reports a conflict but the base
could not be fetched or probed (the refresh would fail the same
fetch), when a stage between `ready` and the watch is not gate-only
(it would run again, and spend), or when the last trip back left the
branch at the head it is at now (the previous merge attempt was sent
back and the tree's head is that attempt's PR head, so another trip
would change nothing). Nor does it, from a conflict or a `recheck`,
while any lane it would bring up has a PR pushed past the head `ready`
passed at and a tree not at that push: the refresh would overwrite it.
A `refresh` question is never asked at `merge`,
so the watch keeps polling and a PR merged by hand still closes the
ticket.

Red checks on the PR at the tree's head, other than a job the provider
cancelled or timed out (a question, above), are handled the same way by
the policy's `fixer`: cloned from the lane's last finished agent, told
the PR and the failed check names, how to read the failed run (`gh pr
checks`, `gh run view --log-failed`), and asked to fix the cause on
the branch, run the checks locally, commit and push. What failed is on
the fixer's attempt (`failed: <names>`), so a fix that leaves the PR
at the same head, no fixer, and a spent `max_fixes` are each a `pr`
question. Rebases and fixes are counted separately; each kind counts
only agents that ran.

### Merge order

A lane may name other lanes whose pull requests merge first:
`merge_after = ["backend"]` on the `frontend` lane. Its merge watch then
asks no `merge` question until `backend`'s watch completed (the provider
reported the merge). With `merge_after_deploy = true` it also waits for
the base's pipeline on that merge's commit to finish; with a step's name
(`merge_after_deploy = "Deploy to dev"`) only until that step passes.
The merge commit comes from the reading that saw the pull request
merged (GitHub's `mergeCommit`, Bitbucket's `merge_commit.hash`, read
by number when the list omits it) and is kept on the attempt's PR
record. The run on it is GitHub's check runs on the commit, or
Bitbucket's commit statuses, or for a step that step's state in the
newest pipeline on the commit (`PullRequests::commit_run`), read once a
minute with the watch's own reading of the PR. The order is static per
pipeline: every ticket that chose both lanes waits, and a lane the
ticket did not choose holds nothing. Validation refuses a name that is
not a lane, a lane naming itself, a cycle, `merge_after_deploy` without
`merge_after`, `merge_after` in a pipeline whose `pr-merged` stage is
not per lane, and a per-lane `pr-merged` stage that watches a waiting
lane but not every lane it names (the dependency's merge is read at the
waiting lane's own stage, so it would hold forever). Bitbucket's base
pipeline reads were never run against a real pipeline (spike 16), so
`merge_after_deploy` is refused where the pipeline file names Bitbucket
(a watching stage's `provider`, or the remote of either lane), and a
Bitbucket pull request found at run time ends the wait at once with a
"but": "<lane>'s base pipeline is on Bitbucket, where Dispatch does not
read it; check it there". GitHub's run reads `pending` while any check
run on the commit is unfinished, so a fast failure ends the wait only
once the whole run has.

While the wait holds, the attempt records it (`waits`: the lane, `merge`
or `deploy`, the step, the commit, the run's word, since when), any
merge question it had is cancelled, the session's waiting mark is
cleared when nothing else waits, and a `waits` event is logged when the
wait begins or moves on (`merge (frontend) waits for backend's merge`,
then `… backend's base pipeline`, or `… past "Deploy to dev"`). The PR
reading, a hand merge of the waiting lane, the conflict probe and the
trip back through `ready` all go on as before. The wait ends:

- plainly, once the lane merged and, when waited on, its run passed:
  "… is open at <head>; backend merged as <sha> and backend's base
  pipeline passed; merge it there.";
- with a "but", which asks without "merge it there": the run failed,
  ran past 60 minutes (`BASE_RUN_WAIT_MS`), reported nothing within two
  minutes of the merge (`PR_YOUNG_HEAD_MS`) or could not be read for an
  hour, no merge commit was reported, the lane's PR was closed without
  merging, or its merge watch failed. A watch cancelled by a trip back
  never ends the wait; the lane is simply not merged yet.

A release is recorded on the attempt with the question and is final
for it: the run is not read again, a restart asks the same question,
and the question's text does not change between passes. A plain release
carries to the lane's next attempt after a trip back while the lane
waited on is still merged as the same commit. `recheck` on a "but"
question clears it, so the run is read again on that attempt or on the
next one. `dispatch show` prints the ticket's `stages:` with each
external gate's check (`ready (pr-checks), merge (pr-merged)`), a
`merge order:` line when a chosen lane waits on another (`backend, then
frontend (after backend's base pipeline)`), and a line per held wait;
the ticket page labels a held attempt with what it waits for.

## Tickets typed in

A project whose pipeline has `[source] kind = "manual"` takes a
ticket typed on the command line rather than fetched from a tracker:

```
dispatch take Orchard --title "Export drops the last row" --body "..." --key ABC-123 --lane backend
dispatch take Orchard --title "Tidy the README" --body-file notes.md
```

`--title` and exactly one of `--body` and `--body-file` are required;
`--body-file` is read by the command, never by the runner. `--key` is
the tracker's key (`ABC-123`): it names the branch through the
template's `{key}` (see "Branch names"), fills `{issue.key}`, and is
the ticket's identity, so a second open ticket with the same key in
the project is refused until the first is closed. Keys compare as the
branch spells them, so `ABC/1` after `ABC-1` is refused too. A manual
pipeline's branch templates must use `{key}`, so two tickets never
share a branch. The key may not be empty or hold a space or a control
character. Without it the ticket's own
id is its identity, its key on the page and in `{issue.key}`, and the
id in its branch name. `--lane` may repeat; each names one of the
pipeline's lanes and is kept as a `lane:<name>` label, which the
`lanes` decision takes as its answer when the `lanes` dial is `auto`,
as it does a GitHub issue's `lane_hints`. With the dial anything else
the owner is asked, as for any ticket.

A manual ticket has no number and no URL: listings, the project's
name in Switchboard, session notes and the lanes question name it by
its key, or by its id without one, never `#0`. The ticket page's row
shows the key. A supervisor may take one on its own project with
`--body` only; `--body-file` is refused to it. The control socket's
`take` stays GitHub-only: a ticket is typed in from a shell.

## A ticket on another base

A ticket can start from a branch other than its pipeline's base, from
an open pull request's head, or from a commit:

```
dispatch take Orchard 104 --base feature-x
dispatch take Orchard 104 --base backend=feature-x --base frontend=commit:1a2b3c4d
dispatch take Orchard 104 --base pr backend/12
dispatch take Orchard --title "Stack on #12" --body "..." --base pr backend/12
```

An unqualified `--base` applies to every lane, and a `<lane>=` or `pr`
value overrides it for its lane; text before `=` that is no lane name is
part of the branch. `pr <lane>/<n>` (`pr <n>` with one lane) reads the
pull request, which must be open, and records its branch. The lanes
without a repository of their own share the tree's branch, so they take
one base; two different ones are refused, as are an unknown lane, a lane
named twice, an empty value, a leading `-`, a space, a `<remote>/`
prefix, a pull request on a mirror (`pr <remote>:...`: a pull request
can only be opened against a branch of the lane's own remote), and
`--base` with `take ... pr`. A value equal to the lane's pipeline base
records nothing. The branch is checked at the cut, after the fetch: a
missing one parks the ticket naming it, and a pull request whose head
is not `<remote>/<branch>` (a fork's, or one that moved) parks it too.
The repository is assumed to allow a pull request into any branch.

The record is `Ticket.bases`, by lane for a lane with a repository and
`root` for the tree; `dispatch show` prints `base feature-x (PR #12) at
1a2b3c4d` under each lane. The lane's `base_sha` is the commit it sits
on, and every range, review, summary and commit limit counts from it.
`{base.branch}` names the branch a pull request goes into: the recorded
branch, else the pipeline's (for a commit base or a pinned lane, the
pipeline's, since a pull request needs a branch; a pin off that branch
shows its extra commits in the pull request).

Each stage-start refresh, and each merge-watch poll, reads the base
(not with `refresh = false`). One `base` question is open at a time, and
its answer acts on the base it names; another context's is asked after:

- a fast-forward is followed;
- a force push (the commit the lane sits on is no longer on the branch)
  asks `base` with `move` (rebase only the ticket's commits onto the new
  head) and `park`;
- a merge asks `base` with `move` (record the branch it merged into and
  rebase only the ticket's commits onto it), `keep` (only while the
  branch exists: stay on it, and do not ask about that merge again) and
  `park`; when the provider already moved the ticket's pull request
  there, the move is recorded as the provider's and nothing is asked;
- a deleted branch that did not merge asks `move` (to the pipeline's
  base, dropping the base's commits, which are not known to be there),
  `recheck` and `park`; one whose merge could not be read asks only
  `recheck` and `park`, since it may have merged into a third branch.

At `pr-checks` and the merge watch the ticket's pull request is read
back: one going into another branch asks `base` (`recheck`, `park`),
naming `gh pr edit <n> --base <branch>` on GitHub and the destination
branch elsewhere, and the attempt does not pass until it is fixed. A
closed pull request whose base was deleted cannot be retargeted: the
question gives the push line and asks for a new one. At the merge watch
a base that moved sends the ticket back through `pr-checks` to be
brought up, or, where no refresh runs there, the merge question says
so. A merge question on a base branch other than the pipeline's always
names the branch it merges into. A `merge_after` is not implied by a
base, and nothing waits for the other ticket.

## Tickets from pull requests

The other kind of work: someone else's change, which the user tests,
reviews and signs off rather than makes. It is a ticket like any
other, on a second pipeline file per project, `<project>.pr.toml`,
whose `[source]` is `kind = "pull-request"` and whose lanes are the
project's. The queue, the slots and `waiting_on_me` are the project's,
shared with its issue tickets: `slots`, `waiting_on_me`, `min_free_gb`
and `rates` are read live from `<project>.toml` for both files' tickets
(a ticket's copy stands in only if that file cannot be read); every
other `[policy]` key comes from the ticket's copy of the file it was
taken from, so a `.pr.toml` states its own `trust_folders`,
`decisions`, `ports` and so on.

Folder trust is a choice for each machine. With `trust_folders =
false`, an agent started in a clone nobody has trusted waits at Claude
Code's folder trust question: no decision is raised, `dispatch` shows
nothing waiting, and it is answered in Switchboard ("Trust this
folder"). `true` does not reach a review stage's reviewers,
implementer or rewriter: in an untrusted clone they wait whatever the
key says, and are answered on the session's card. Claude Code
remembers a yes for the whole clone, and a `.pr.toml`'s tickets work in
the same clones as `<project>.toml`'s, so once any ticket or a person
has said yes there, a pull request's head runs its own hooks unasked.

```
dispatch take Orchard pr backend/123 frontend/45     # the lanes' own repositories
dispatch take Orchard pr github:backend/17           # a named mirror
dispatch take Switchboard pr 12                    # the lane may be left off when there is one
```

Each spec names a lane and a pull request number, and may name a
remote in front: without one the PR is read from the lane's own
repository, with one from that entry of the lane's (or the project's)
`remotes`, a mirror where collaborators without access to the main
host work. The provider is the remote's host, GitHub or Bitbucket,
and the PR must be open. One ticket carries one PR per lane; two lanes
that share the project's repository cannot each carry one. The
identity is the set of PRs with their providers, so a PR on a live
ticket is refused until that ticket closes. The snapshot records each
PR's lane, provider, repository, number, URL, branch, base, remote,
the branch the lane checks out, head and title; the ticket's title is
the first PR's. The head is the one taken and is never rewritten; each
PR also keeps `seen`, what the last git fetch of its branch found,
`reported`, what the provider last said the head of the open PR was
(the `pr-checks` and merge-watch readings, which are the only provider
reads), and `moves`, each fast-forward of the lane to a new head with
the stage it came before. The ticket's head is the last move's, else
the head taken. A cut that checks out a branch someone pushed to since
the take records that as a move before the first stage.

The lanes are the PRs' branches as their remote has them. The clone
gains the named remote when it is a mirror. On GitHub the checkout is
the pull ref, `refs/pull/<n>/head`, on a local branch `pr/<n>`, so a
PR from a fork works the same as one from the repository; on
Bitbucket it is the PR's branch itself. Either way the worktree
tracks the remote's ref (`git worktree add --track -B <local>
<remote>/<local>`), and later readings of the PR (its checks, its
merge) go by number to the provider it came from. A PR in a lane
without a repository of its own makes the tree itself that branch.
Lanes no PR is in are not cut. Nothing in this mode pushes: a pull-request
pipeline refuses a `rebaser` or `fixer` in its policy, and the
conflicting or red readings of `pr-checks` stay questions for the
author to act on.

The branches are brought up to what the remote has (fetch,
fast-forward) each time a human gate opens, and when a stage starts
after a resume, a `rerun` answer or a restart at the current stage
(`pr_sync_due` on the record, so a runner restarted in between still
does it). The fetch is the branch's own remote-tracking ref,
`<remote>/<local>`: the pull ref on GitHub, the branch on Bitbucket or
a mirror. A lane with an attempt open is left until it closes, since a
command gate fails and a review round parks when the tree moves under
it; an external gate (`pr-checks`, the merge watch) reads the provider
by number and fetches nothing. Each move is a `head-moved` event and a
line under the lane in `dispatch show`. A branch whose new tip is not
on top of the ticket's head, a force push, parks the ticket naming
both heads (`... was rewritten (a force push?): the ticket is at
<old>, the remote is at <new>`); a resume past it keeps the ticket at
the old head until the branch is rewritten again. New commits over a
tree that is not clean park with that said instead, and the branch is
not moved. Earlier stages are not run again after a move: their
attempts and answered decisions stay, and `show` marks them `made at
<old>`. `show` and the brief say when the last fetch found the PR
somewhere the ticket is not (`the pull request is at <new>, the
ticket at <old>`); `show` also prints what the provider reports when
it differs. Both read the record only.

The pipeline is the tail of an issue's: what runs on the branch (the
project's `deploy` and `try` stages, once built, bind to the PR head
like any command gate), an `inspect` human gate for the sign-off, and
`pr-merged` to watch the merge. The sign-off is recorded on the ticket
only: approval and feedback go to the provider by the user's hand for
now, and reviewers' notes, when the review stage gains a notes-only
mode, stay private to the user. The ticket closes when the provider
reports the merge, as an issue ticket does.

Later: a notes-only review stage before the sign-off; posting the
approval or a request for changes to the provider from the decision;
a PR that moves after sign-off asking again; reading a waiting or
parked ticket's PR on the provider's poll cadence, so a push shows
without a resume; `dispatch refresh`.

`pipelines/examples/Orchard.pr.toml` is that tail as the client project
runs it, under the Orchard names: an `investigate` stage first, whose
notes end with a `QUEUE: yes` or `QUEUE: no` line; `review-code` with
two reviewers whose findings are a question; `deploy-check`; `inspect`
as the decision to queue on the stack, with its own question; then
`deploy`, `try` and `tried` holding `my-dev`, `ready` with
`checks = "none"` and `merge`. It is the file to copy for reading
someone else's change across several repositories and trying it on one
shared stack.

## Budget

Budgets are reporting, not enforcement. Dispatch reads each session's
tokens by model from its Claude Code transcripts, counted from the
attempt's start so a cloned transcript's history is not counted twice,
and keeps the counts in the ticket's `usage.json` so they outlive the
transcripts. `dispatch report` and the ticket page's Usage tab show
them per session, attempt, stage and ticket, with each session's
active, asking and idle time. A session whose usage cannot be read is
shown as not found, not zero; a Codex or command session is shown as
not counted, with its span. `dispatch report <ticket> --refresh` (or
`--project <name> --refresh`) asks Switchboard once for the transcripts
of a ticket that ran before they were recorded.

`dispatch report` prices the counts as a dollar estimate beside the
tokens, recomputed from the cache each time; no price is stored.
Dispatch carries a dated default table for `claude-haiku-5-5`,
`claude-sonnet-5-5` and `claude-opus-5-5` at the list API rates, all
five token kinds. `[policy] rates` in the project's pipeline file, read
live like `slots`, overrides it per model: a row replaces the default
for that model only, and model ids match exactly (`claude-sonnet-5`
does not price `claude-sonnet-5-5`). A row is five numbers `[input,
output, cache_write_5m, cache_write_1h, cache_read]`, or two `[input,
output]`, which prices the cache at zero. A model with tokens and no
rate is named, and the figure is then partial; a model whose cache a
two-number row left unpriced is named as well. The estimate leaves out
the fast-mode, batch and US-only modifiers, which a transcript's rows
do not carry, and prices Haiku 5.5 at its lower tier for prompts up to
100k, so its figure there is a floor. `dispatch report --project` has a
cost column, and `dispatch brief` shows each open ticket's estimate so
far from the cache as it stands. Budgets are not wired: when they come,
crossing an operator's or the project's budget is a decision that
blocks the *next* launch for the ticket; it never stops a running
agent. Operator budgets are per ticket across the operator's
attempts.

## Control port

The one thing Switchboard has to grow. A Unix socket
`<data dir>/control.sock`, mode 0600, newline-delimited JSON, one
request per line, one reply per line. The wire contract is its own
small set of commands and queries, validated before anything reaches
the core; it is not the `AppAction` enum, which carries adapter results
and startup actions that nothing outside may send.

Every request carries an operation id `op`. Each command has one
terminal reply naming it: for a command that only changes records,
`persisted {ids}` or `failed {reason}`; for one that starts a process,
`launched {ids}` or `failed {reason}`, sent after the launch effect
has run, with the record persisted first. There are no intermediate
replies. Switchboard stores `op` on every record the command makes and
answers `find {op}` with those records and their state, which is both
the deduplication (a repeated `op` is answered from the records, not
acted on again) and the recovery query. `op.status {op}` answers
`unknown`, `in progress` (an effect of the operation is still
running), `interrupted` (Switchboard shut down with one running: it
marks the record with the pending effect before running it and clears
the mark after), or the terminal reply again.

Commands fall into three classes, and recovery treats each
differently:

- *Creations* (`project.add`, `session.new`, `service.new`,
  `command.run`, `space.new`, `set.new`, `workflow.start`) are found
  by `find {op}`. "Not found means nothing ran" holds for them because
  of the operations log, not a convention: before running any effect,
  Switchboard appends `{op, kind, ids, time}` to `<data
  dir>/operations.log` and persists the record; the log is
  append-only, and removing the record through the window never
  touches it. `find {op}` answers from the log first, so a record you
  removed by hand is reported as `made, removed` rather than absent.
  Only an `op` missing from the log means nothing ran.
- *Idempotent state* (`session.notes`, `session.waiting`,
  `session.kill`, `session.remove`, `workflow.pause`,
  `workflow.finalize`, `workflow.remove`) is recovered
  from the state itself: repeating one is harmless, so a lost reply
  is answered by sending it again. The queue set's `set.sync` is not
  repeated but superseded by a redraw of the current queue, whose
  layout may differ from the lost one's.
- *Non-replayable* (`session.send`, `session.resume`,
  `workflow.continue`, `workflow.object`, `host.restart`, which a repeat
  would end every session again, and `dispatch.runner` with `restart`, which a
  repeat would stop a second time; its `stop` and `start` are
  idempotent): a repeat
  can spend money twice. A lost reply to one is not repeated; it is a
  decision that shows what was sent and lets you look at the pane,
  asked once: the ledger entry is marked, recovery leaves it to your
  answer, and a `park` answer is acted on even with every slot taken.
  A lost reply to a nudge is the exception: it is neither repeated nor
  asked about, because it is recorded on the attempt before it is
  sent and bounded by `on_dirty`, and the idle grace ends the wait if
  it never arrived.

A failed reply to a query is judged by its words. Only `no such
session` or `no such run` means the record is gone, and only that fails
an attempt or reads a paused run as stopped; any other failed reply
(the app too busy to answer in time) or a socket error says nothing
about the record and is asked again on the next pass. A run reported
`paused` with `failed: true` (its agent stopped or exited without its
round file) fails the review attempt and asks `rerun`/`park`; a plain
`paused` asks `paused` (continue/park).

An operation whose status is `in progress` is waited for, not judged:
Dispatch restarting while Switchboard is still cloning a planner finds
a run in `Starting`, asks `op.status`, and waits. Only `interrupted`,
or `unknown` with the record present and no pane, makes the attempt
fail.

Commands:

- `project.add {space, name, root}` → `project`; `project.remove`;
  `project.rename {project, name}`; `project.root {project, root}` (the
  tree moved)
- `session.new {project, kind, cwd, launch, prompt?, notes,
  env_sets?, dispatch_role?, proof?}` →
  `session`; `session.send {session, text}`; `session.kill`;
  `session.remove`; `session.notes {session, text}`;
  `session.waiting {session, on: bool, reason}`;
  `session.trust {session}` (Claude Code's folder trust question,
  reported on the session view as `trust_question`, answered yes);
  `session.clone {source, name, prompt, notes, env_sets?,
  dispatch_role?, proof?}` →
  `session`: a Claude
  Code session whose conversation is a copy of `source`'s whole
  transcript, in its project and cwd, launched with `prompt`; the
  record exists (with the op) before the copy does, and a source with
  no transcript is refused; `session.resume {session}`: an agent's
  conversation resumed from its handle with no terminal opened, a
  running pane left alone, and a session with no handle or one marked
  not resumable refused rather than launched fresh
- `proof {session, token}` on `session.new` and `session.clone` is the
  runner's own record id and launch token, which `Runner::call` adds
  to a request that names `env_sets` as it goes out, so no ledger entry
  holds it. Switchboard attaches sets only with a proof for its
  `Dispatch runner` record and only sets granted to that record; any
  other request naming sets is refused whole, naming the set and the
  `switchboard-env grant` to run. A runner with no record sends no
  proof, and its launches with sets are refused.
- `dispatch_role` (`unattended` or `attended`) on those three marks the
  session made, or the run's planner, for Switchboard's Recent sessions
  filters (design.md, "Rule sets"); a clone takes the request's mark,
  never its source's. Dispatch sends one on every such request: a held
  stage's launch and relaunch and the supervisor are `attended`; every
  other stage agent, the conflict rebaser and PR fixer (fresh or
  cloned), reviewers, the round implementer, the message rewriter, lane
  services and its `workflow.start` are `unattended`. A new launch path
  chooses by whether the owner is meant to work in the session
- `standing.new {name, agent?, instructions?, launch_flags?,
  remote_control?}` →
  `session`: a standing agent in `<Switchboard data dir>/standing/<name>/`
  (`agent` is `claude`, the default, or `codex`), in the "Standing
  agents" project, launched with its launch prompt; `instructions`
  replaces the owner's part of its instructions file, and an existing
  file is kept when absent. `standing.restart {session}` kills it and
  starts a fresh session there (never a resume; non-replayable);
  `standing.remove {session}` kills it and removes the record, keeping
  the directory. Both refuse a session that is not a standing agent.
  `remote_control: true` asks Claude Code for Remote Control under the
  agent's name at every launch, and `standing.remote-control {session,
  on}` (idempotent) changes it for the next launch; both refuse it for
  Codex
- `host.restart` → `persisted`: restart the app's tmux server. Every
  session, shell, command and service ends, approved autostart services
  start again, and no agent is resumed. Refused unless the owner chose
  Allow from the control port in the app's Restart tmux server
  confirmation within five minutes, and then accepted once. A caller in
  a session on that server may be ended before it reads the reply; the
  operations log keeps a lost reply from being repeated
- `service.new {project, name, argv, env}` → `session`: a service
  record Dispatch owns, killed and removed by it; whether it is
  listening is Dispatch's probe, not Switchboard's reply. Not built:
  Dispatch makes its services with `session.new` (kind `service`, an
  argv launch carrying the port through `env`) and removes them with
  `session.remove` meanwhile
- `command.run {project, name, argv, env}` → `session`; the exit code
  is read back with `session.get`. Not built: a command gate and a
  service's `before` run as children of the runner meanwhile
- `space.new {name}` → `space`; `set.new {space, name}` → `set`
  (`space` may be the global workspace's fixed id,
  `00000000-0000-0000-0000-000000000002`, for a set that holds cards
  from every workspace; `project.add` refuses that id, since the global
  workspace holds no projects);
  `set.sync {set, items: [{target, rect}]}`: the set's pins become
  exactly this list, in one action: pins not listed are removed,
  listed ones placed or moved, and an overlap or a target outside the
  set's workspace fails the whole request without changing anything.
  Idempotent, so it is also how the queue view is redrawn.
- `workflow.definitions.install [definition]`;
  `workflow.start {source, plan, definition, owner_round?,
  dispatch_role?, owner_notes?}` → `run`
  with its reviewer session, and the planner clone once made; with
  `owner_round`, round 1 is that owner's objection, which the planner
  answers before the reviewer is first asked; `owner_notes`
  (`{first, round}`) is appended to the reviewer's first and later
  prompts, and a round reporting a note `not done` is held open;
  `workflow.pause {run}`; `workflow.continue {run}`;
  `workflow.object {run, round, text}` (the owner's objection to a
  converged or capped run, as round `round`, which must be the run's
  next; refused otherwise);
  `workflow.finalize {run}`; `workflow.remove {run}`
- `dispatch.runner {action: stop|start|restart}`: the Dispatch page's
  runner buttons. `stop` turns autostart off and kills the app's runner
  pane, and succeeds with nothing to stop; `start` launches it, queued
  behind a stop that is still letting go; `restart` kills without
  turning autostart off, so an app that dies before the new runner
  starts still brings it back. A runner the app did not start is an
  error for all three.

Queries:

- `projects {space?}`, `spaces`, `sets {space}`
- `sessions {project}`, `session {id}` (record, card state, activity,
  host liveness, last exit, the last Stop event's time, how long the
  pane has been quiet, notes, usage), `find {op}` (every record made
  by that operation, with the same state)
- `waiting`, `workflow {run}` (state, round, cap), `workflows
  {project}`
- `session.screen {session, lines}`: the last `lines` (40 by default,
  at most 200) of a running session's pane, with the values of its
  project's secrets replaced by their names (`<NAME>`), since the
  reply becomes another program's output; `not running` for a session
  that is not. An app from before it answers `bad request`, which
  `dispatch tail` reads as "update the app"
- `file.stat {path}` (the round-file probe, for a path under
  Dispatch's own directory)
- `env.runner` → `env-runner {sets}`: the names of the environment sets
  granted to the `Dispatch runner` record, `null` with no runner record;
  names only, for `dispatch check`

Every command from the port is quiet: it takes an explicit `space` or
`project`, never changes what the window shows (the core's "select the
new thing" step, including the review view that starting a workflow
opens, is skipped for it), and never opens a terminal window for a
launch whatever the open-terminal-on-launch setting says. That is one
`quiet` flag on the internal actions, additive.

Trust: anything that can write the socket can already write the data
directory. The port launches agents on request, which is the same
trust the script runner has. Switchboard's own restart still launches
nothing; every session the port made is an ordinary record afterwards.

## Supervisor

A project may have one supervisor: a long-lived Claude Code session
that watches its tickets and answers the decisions the owner lets it.
It comes from a table in the live `pipelines/<project>.toml` (never a
ticket's frozen copy, never `<project>.pr.toml`):

```toml
[supervisor]
guidance = "Keep the queue moving; the owner reviews code."
read = ["CLAUDE.md", "docs/design.md"]    # relative to the workspace
setup = ["git", "clone", "git@example.com:o/r.git", "."]
# or several: [[supervisor.setup]] argv = [...]
model = "sonnet"
decides = ["finalize", "rerun", "pr"]
merges = true      # it merges a green, clean pull request itself; false (default): it reports and the owner merges
may = ["runner", "restart"]   # capabilities beyond decisions; absent, they are the owner's
```

`decides` takes decision names: those Dispatch asks of its own accord
(`finalize`, `paused`, `rerun`, `pr`, `branch`, `lanes`, `refresh`,
`review-cap`, `review-code`, `message`, `resolution`, `lost-send`,
`service`) and those a gate of the same file asks (a human gate's
`decision`, an external gate's, and `merge` for a `pr-merged` gate that
names none).
An answer such as `recheck` is refused with the decisions that take it.
`stuck` is refused too: Dispatch asks it, and a template may name it,
but its answer `released` ends a wait the stop may not have confirmed,
so it is always the owner's.

A standing agent can tell the owner of the rest: `switchboard-item
subscribe <project>`, on the Mac this runner is on, or with `--host
<name>` on one paired with it, hands the agent a line for each pending
decision that `decides` does not list. So a gate named in `decides` is
hidden from it, even when the supervisor leaves the answer to the owner;
in such a project subscribe with `--decisions all`. The runner sends the
list in its status, and one too old to send it refuses the default. The
line approves nothing and the agent answers nothing: the owner decides by
the routes they have. `docs/design.md`, "Decision subscriptions".

`may` lists capabilities beyond decisions; today `runner` and
`restart`. `runner` lets the supervisor run `dispatch runner
stop|start|restart` and adds a seed section: after a merge that touches
`dispatch/`, rebundle, restart the runner, check `health` and report the
new pid. `restart` lets it run `dispatch restart <ticket> [<stage>]` on
its own project's tickets only, and adds a `## Restarts` seed section:
it restarts a ticket the owner named, or one handed to it whose pull
request at `merge` conflicts, and says in its report what it restarted
and why. The owner always has every capability. Without one, the
command is refused, and the refusal is saved on the project's record
(`supervision.refusals`, the last 20) and shown by `dispatch supervisor
<project>`, unless the running runner is another version; then it is
only logged. `dispatch run` stays the owner's whatever `may` says. Either
way a `stop` or `restart` of the runner is refused while a ticket has an
open attempt of a gate-only command stage (a deploy), since the kill
would cut its command short; a supervisor's `restart <ticket>` is
refused likewise while that ticket has an open attempt of a deploy
stage, since the restart would run it again over a half-applied deploy.
The owner's restart is not refused.
`dispatch runner` asks the app over the control port and waits up to a
minute for `runner.json` to show the change: the old pid gone for
`stop`, a pass written after the request by a live pid for `start` (a
killed runner passes no more, and one still recovering passes when it
is done), and a runner started after the request for `restart`. On
timeout it prints `health`'s lines and exits 1. A ticket with an open
attempt whose pipeline copy will not read refuses a `stop` or
`restart` too, since it cannot be told apart from a deploy.

`relays` lists paired devices by name, matched whole and by case against
the sender `mcp:<name>`: a message from a listed one is headed as relayed
for the owner rather than as not the owner's. It changes that heading
only, neither proving the sender nor allowing anything more
(`remote-client.md` §4.6). `dispatch check` warns of a listed name the
guidance never mentions, and of an `mcp:<name>` in the guidance that is
not listed.

**Where it lives.** `projects/<project>/supervisor/` in the data
directory holds `seed.md`, `handoff.md` and every earlier hand-off as
`handoff.<yyyymmdd-hhmmss>.md`. The workspace, the session's cwd, is
`supervisor-<project>` under the root a ticket's trees use (the
pipeline's `worktrees`, else the data directory's setting), refused if
a shell would split its path, as a ticket's tree is; it is recorded the
first time it is made, so moving the worktrees root does not orphan it.
Setup runs there when it is missing or `--setup` is given: the table's
argvs, else `git clone <repo> .` for a project with a `repo`, else
nothing. A setup that fails removes a workspace it made and leaves the
current supervisor as it was.

**The seed** is the guidance, how the supervisor works (the owner hands
it work in the session and it takes no initiative of its own; at start it
runs `brief`, compares it with the hand-off, arms a background watch per
ticket in flight and then waits; watches are background calls, never a
foreground loop; the hand-off is written with the Edit tool, never a
shell script), the `read` paths made absolute, what each listed
decision's answers do and that every other is the owner's, where the
owner answers those (the ticket page's buttons, or `dispatch decide`
from any shell but the supervisor's pane), that a command typed in its
pane, a `!` line included, is its own, that `merge` is answered
`recheck` or `park` and that no answer resolves it, that a merge order
declared with `merge_after` is enforced by Dispatch and to merge in it
(`MERGE_ORDER`), to type `dispatch` by name, with the full path of the
executable once for when the name is not found (allow rules cover both
forms, and a line Dispatch prints or types for a supervisor has the name
only while it is the current session on the current seed), "run
`dispatch brief <project>` first", the hand-off to keep current, and the
commands it works with. The session's first prompt is "Read `<seed.md>`
and do what it says". The seed is stale when a hash of the table, the
project's name, the commands' text and the merge paragraphs
(`MERGE_ORDER`, `MERGING_PRS`, `REPORTING_PRS`) no longer matches the
one the session was seeded with; the rendered seed's paths are left out,
since they differ between builds.

**The session** is made through the control port as a ticket's are, each
creation on the project's record before it is sent: the space, a
Switchboard project `Supervisor · <project>` rooted at the workspace
(made once), and a Claude session `Supervisor · <project> · <date>
<time>`, named with its start in the runner's local time so the dead
cards on that board can be told apart, with the model,
`--allowedTools Bash(<dispatch>:*)`, read and write rules for the
supervisor directory, and with `merges = true` rules for `gh pr view`,
`checks`, `diff` and `merge` and `git pull` and `log`, so a merging
supervisor is not stopped at the merge. `merges` also chooses the seed's
pull request paragraph. A merging one (`MERGING_PRS`) merges a lane's
pull request only when that lane's `merge` question says "merge it
there", reports a "but" question to the owner instead, holds off on a
`waits` event, and merges on `pr-checks passed` only when the ticket's
`stages:` in `dispatch show` have no `pr-merged` stage; it checks the
body is clean either way. A reporting one (`REPORTING_PRS`) reports and
stops for the owner, naming which pull request merges first. No settings
file is written: `--settings` already carries Switchboard's hooks.
`dispatch supervisor <project> --fresh [--setup]` (or Fresh on the
Dispatch page, through the port's intent) sets up, writes the seed,
kills the current session and keeps it in `past`, rotates the hand-off
under a single `## From the session of <date>` heading, which replaces
the ones earlier rotations left on top (a hand-off that is empty, or
holds only those headings, gets no heading), and makes the new one. Its
`session.new` carries `replaces`, the last session (current, or the last
in `past` when an earlier Fresh failed after its kill), so the new
session takes over the old one's hand-placed working-set pins at the
same place. `--resume` sends `session.resume`; `--kill [--reason]` kills
it and keeps it in `past`. Nothing resumes or starts a supervisor by
itself.

**The actor.** `dispatch` reads `SWITCHBOARD_RECORD_ID`, which the
supervisor's pane sets and its Bash tool inherits. When it names a
project's current or past supervisor, the command is that supervisor's:
it may read anything, `take` and `queue` on its own project, and
`decide`, `park`, `resume --no-rerun`, `close` and `evidence add` on its
own project's tickets, but not `close --allow-untracked`; a plain
`resume`, which reruns what the park cancelled, needs `rerun` in
`decides`. `run`, `restart` and `runner` (each unless `may` lists it),
`worktrees` with a path or `--migrate`, `supervisor --fresh`, `--resume`
and `--kill`, any verb not on the list, and any other project are
refused with exit 1. A `decide` on a name outside `decides` saves a
refusal on the decision and logs a `refused` event; the decision still
waits on the owner. The refusal names the owner's two routes: the
decision's buttons on the ticket page, or `dispatch decide` from any
shell but a supervisor's pane, a Switchboard shell session included. A
command typed in the supervisor's pane, the owner's own `!` line
included, inherits `SWITCHBOARD_RECORD_ID` and is the supervisor's. No
flag or variable makes it count as the owner. What a supervisor does is
stamped `supervisor`: the answer's `by`, `state_by`, `taken_by`, and the
events' `actor`.

**Subscriptions.** A supervisor does not watch: `dispatch subscribe
<ticket> [--since <seq>]` puts the ticket on the project's record
(`Supervision.subscriptions`, a cursor per ticket starting at the log's
tail), and each runner pass, after the supervisor's intent and before
the project's tickets, types what is due into `supervisor.current`'s
pane. The supervisor need not call it: `take` subscribes the new ticket
(`by` is `runner`, the cursor the log's tail, with or without a
supervisor seated), and each pass first subscribes every Active ticket
of the project that has no subscription. Such a ticket's cursor is the
log's tail, or one before the oldest `decision` line still waiting on
the user, so a gate opened before the ticket was followed is delivered
once with its `decide` line. A parked ticket is left until it resumes,
since one subscribed while parked would mark its standing park seen;
closing and closed ones are skipped. A ticket the supervisor
unsubscribes is followed again on the next pass. `subscribe` stays for
`--since`, which moves a cursor, and for a ticket the runner has not
reached yet. What is due per ticket is `events::next_burst`: what
`wait --for move` would return from the cursor, read with a stepped clock so the
pass never blocks, held while the burst may still grow (its last line
neither a decision nor an end, within `SETTLE_MS` of now, its first
within `SETTLE_CAP_MS`). Every subscribed ticket's burst goes in one
prompt, at most `DELIVERY_MAX_LINES` lines, headed `Dispatch
subscription: events on <tickets>`, with each line as `wait` prints it
and the `decide` line of a decision still pending. A delivered close
ends the subscription; a park does not. A park standing when the
subscription starts, or already delivered, is marked `park_seen`
rather than compared by time, since a park made up from the record
takes the record's `updated_ms`; the mark clears on a pass that reads
the ticket unparked.

The runner asks the app first (`session`, a query it does not log)
and sends only when the view's `prompt_refusal` is empty, so a busy
supervisor costs one query a pass and no write: `delivery_waits` is
written only when the reason changes, and `dispatch subscriptions
<project>` shows it. Then it writes the delivery (`Supervision.delivery`,
its op, session, text and the cursors it moves) and sends Switchboard's
`session.prompt`, which types only into a running Claude Code pane
between turns, with no trust question or permission prompt up, no
answer of the owner's waiting and no key typed into its embedded
terminal in the last minute, checked and typed in one step. A lost
reply is sent again under the same op, which the app answers from its
log without typing twice; a refusal clears the delivery and keeps the
cursors. An app that does not know `session.prompt` answers it as a
bad request, which typed nothing: the runner says to update the app
and tries again every `UNSUPPORTED_RETRY_MS`. A Fresh keeps the
subscriptions, and a delivery in flight to the replaced session is
dropped without a resend, its lines going to the new one. Nothing is
resumed for a delivery: a supervisor that is not running gets its
backlog when the owner resumes it.

The rule guards against a supervisor's mistakes, not against a hostile
agent, which can unset the variable. Gaps: a supervisor in a pane
outside Switchboard gets no deliveries and still follows the log with
`wait --for move`; setup runs
unconfined and under the writer lock, like a lane's; with a
non-default `DISPATCH_DATA_DIR` the supervisor's commands need the
variable set, which its allow rule does not cover; and a refused
`resume`, `restart`, `runner`, `worktrees` or `supervisor` is an exit
and a message, not an event, since no ticket carries it (a refused
`runner stop`, `start` or `restart`, and a refused `restart <ticket>`,
are kept on the project's record, unless the running runner is another
version, when they are only logged; a malformed `runner` or `restart` is
a usage error and is not).

## Surfacing

Everything you need to see goes through Switchboard, since the badge,
the rail count, working sets, the controller and the keys already
exist:

- All of a project's tickets live in one workspace, `Dispatch ·
  <project>`. Each lane is a project named `#<n> <lane>`, the root
  context a project named `#<n>`. Working sets only pin what is in
  their own workspace, so this is what makes the next point possible.
- One working set per project holds the current session of every
  ticket in flight or waiting, laid out in queue order, top to bottom.
  It is a view: Dispatch computes the whole layout from the queue and
  each ticket's current session and sends it as one `set.sync`, when
  a ticket's current session changes and when the queue is reordered,
  so a replaced card never leaves the old one behind and a swap of
  two positions never collides with itself. Its requests are the
  project's, on the project record, so a queue change never touches
  another ticket's record. The order of record is the
  queue on Dispatch's side, edited with `dispatch queue`, because a
  grid has no order of its own. A ticket card of Switchboard's own
  (one that stays put across a ticket's fresh sessions and shows its
  stage) would be better and is a later Switchboard feature, not a
  precondition.
- A pending decision marks the ticket's current session waiting
  through `session.waiting`, so the Dock count and the rail include
  it, and the decision text is in its notes.

The Dispatch page lists every ticket in one table: the numbered title
as the link, project, stage with its place in the pipeline, standing
(what the ticket waits on, or why it is not moving), and when it was
last written. A header sorts by its column and sorts the other way on
a second click; `Updated` starts newest first and the others the way
they read. Chips narrow it to tickets waiting on you, active, parked
or closed, and a word filter keeps only rows that contain every word
somewhere (number, title, project, stage, standing or labels), beside
the project chips. The last column acts: `Answer` on a ticket with a
decision pending, `Resume` on a parked one, `Open` on any. The order
and the narrowing are the core's (`AppCore::tickets_listed`), total
and stable across polls; the page only draws. Above the table the
decisions and agents waiting on you are cards; up to three stand open,
and a larger pile starts folded behind its count so the table stays on
the first screen. The fold is chosen when the first status arrives and
the user's clicks on it stand after that.

Dispatch also has a port of its own, so a reader can see tickets as
they are rather than through the sessions they made. While `dispatch
run` is up it serves `<data>/dispatch.sock` (wire crate
`dispatch-control`): `status` answers every project's queue and every
ticket as a view (stage names resolved, attempts, decisions, lanes,
artifact paths), `ticket` one in full (with its plan review's round
files and each lane's clone), `artifact` the text of a file under a
ticket's directory and nothing outside it (a file over 768 KiB,
`FILE_TEXT_MAX`, is refused before it is read, with its size in a
`too large (N bytes)` reason that `too_large_len` reads back; the
Mac's own ticket page shows that refusal in place of any text it held,
and a device gets it as `too_large`), `events` a ticket's lines
of the event log after a cursor (with the next cursor and the seqs a
`void` withdrew), and `decide`,
`queue`, `take`, `resume`, `close` and `worktrees` do exactly what the command
line does, through the same runner methods under the same writer lock.
`supervisor-fresh {project}` writes the intent for a new supervisor and
answers with the status at once; the runner's next pass does the work,
which asks the caller's own control socket. A project's view carries
`supervisor` when its live pipeline has the table: the session's id,
its age, whether its seed is stale, how many it replaced, a fresh
pending, and the last error. Switchboard's Dispatch
page is a client of this port and knows nothing of the records; a
runner on another machine looks the same through a forwarded socket.
The port is served only by the runner that holds `runner.lock`, so a
socket file left by a dead runner is never a live one.

## The first slice

The Switchboard pipeline only, and no autonomy. A command:

```
dispatch take switchboard <issue>
```

that makes the ticket record, the worktree, the workspace and the two
projects, runs `investigate` in the root context, takes the trivial
lanes decision, runs `plan` in the lane, and starts the review run
with the plan attempt's session as the source, then stops at the
`finalize` decision. You answer it with `dispatch decide`, which calls
`workflow.finalize`. That exercises the control port, the pipeline
file, the attempt records, one root and one lane context, the
default output gate, an external gate, and a human gate.

The second slice adds `implement`: an agent stage in every chosen
lane with a command gate. The gate is built as a child process of the
runner rather than a Switchboard command record for now (the port has
no per-record environment yet); its output goes to the attempt's
`checks.log`, shown on the ticket page as the `checks` artifact.

The third slice builds Orchard's deploy, `try` and `tried`. A gate-only
stage with a command gate (`deploy`) runs the command in its context's
clean tree as a child of the runner, as an agent stage's checks run,
and the head it ran at is the deployed commit, `{inputs.deploy.commit}`
to later prompts; a stage in a lane the ticket did not choose is
skipped and reads `unknown (deploy skipped)`, unless its
`without_lane = "base"` deploys the lane's base from the project's
base tree. A failure asks `rerun` or
`park`, and a deploy lost to a runner restart is that question, since
it may have run. A park, a close or a `rerun` answer waits for a lost
deploy's process group to empty, without signalling it, and asks
`stuck` (`wait` or `released`) once it has run past the stop limit.
`needs` are holds on the ticket record, taken on entering each run of
stages naming them under the writer lock against the other tickets'
records and released the pass after leaving that run; a ticket waiting for one asks nothing and
costs no slot, and one holding it costs a slot. `services` are
Switchboard service sessions made with `session.new` (an argv `env`
launch with the port), each after its `before` ran as a child of the
runner; the tester starts once each answers, told each URL, and they
are stopped (killed, port free, removed) when the ticket leaves the
run, parks or closes.

Acceptance, each as a test against a fake Switchboard on the socket
and one against the real one:

| Case | Expected |
|---|---|
| Issue to finalize decision | Two projects; four sessions (investigator, planner, the run's reviewer and planner clone), each carrying its operation id; one run; the decision names the review copy of the plan |
| Dispatch killed after `session.new` sent, before the reply written | On restart `find` returns the session; the attempt continues; no second launch |
| Same, and the session was removed in the window before Dispatch restarted | `find` answers `made, removed` from the log; the attempt fails as removed by hand; no second launch |
| Dispatch killed after `workflow.start` sent, before the reply written | On restart `find` returns the run and its sessions; the attempt continues |
| Dispatch killed before `session.new` sent | Attempt `lost`, a decision, no launch |
| Switchboard killed between persisting the reviewer and launching it | `find` returns the record with no pane; the attempt fails; a decision |
| Investigator killed after a partial notes file | No Stop recorded; the attempt fails; nothing advances |
| A review with one objection | The copy in the review attempt changes; the plan attempt's file does not |
| Dispatch restarts while the planner clone is still being made | `op.status` is `in progress`; Dispatch waits; the attempt continues |
| The implementer stops on a clean tree | The checks start at the tree's head in the lane with `DISPATCH_*` in their environment; the agent is killed; the attempt stays open until they exit; exit 0 binds the head and completes it |
| The checks fail | A failed attempt and a rerun decision with `rerun`, `check` and `park`; nothing retried on its own; a rerun is a fresh agent, `check` runs the checks again on the same attempt with no agent |
| The tree is dirty when the agent stops | No check runs and nothing is killed; one nudge is typed into the session, recorded on the attempt; a clean stop after it runs the checks at the tree's head (`a_dirty_implementer_is_nudged_and_its_clean_stop_runs_the_checks`) |
| The tree is still dirty at the stop after the nudge | A failed attempt and the rerun decision with `rerun`, `check` and `park`, saying `after 1 nudge` (`a_dirty_implementer_after_its_nudge_is_asked_after_1_nudge`) |
| The tree is dirty when the agent stops, under `on_dirty = "ask"` | No check runs and nothing is typed; a failed attempt and the same decision (`a_dirty_tree_after_the_agent_never_runs_the_checks`) |
| Dispatch restarts after a nudge | No second nudge; a clean stop after it runs the checks (`a_restart_after_a_nudge_sends_no_second_one`) |
| The reply to a nudge is lost | Not repeated and not asked about; with no stop after it, the idle grace ends in the rerun decision saying `no stop came after the last nudge` (`a_lost_nudge_reply_asks_nothing_and_the_idle_grace_ends_it`) |
| A nudge goes unanswered with nudges left | The question, not a second nudge (`an_unanswered_nudge_is_asked_about_even_with_nudges_left`); with `{ nudge = 2 }` and two dirty stops after nudges, the question says `after 2 nudges` (`two_nudges_answered_by_dirty_stops_then_the_question`) |
| The session ends after a nudge with no stop after it | Judged as the stop before the nudge left it: the rerun decision with `rerun`, `check` and `park`, saying `after 1 nudge; the session ended with no stop after the last nudge` (`a_nudged_session_that_ends_is_asked_about_at_its_checks`); a fixer's round fails the same way (`a_nudged_fixer_whose_pane_goes_fails_on_its_dirty_tree`) |
| A review's fold whose replay conflicts | A failed attempt and a rerun decision with `rerun`, `keep` and `park`, the branch at the reviewed head; `keep` completes the stage there with `skipped = "the user kept them after the rewrite failed"` and no check run (`a_fold_whose_replay_conflicts_is_kept_by_hand`) |
| Checks reused from `implement`, then the fold fails | `keep` completes the same way on the reused checks, with none run (`keep_after_reused_checks_completes_without_running_them`) |
| A move undone over a tree the move left dirty | `keep` fails the attempt again with `rerun`, `keep` and `park` while the tree is dirty; once the tree is cleaned, before or after that, `keep` completes at the reviewed head (`keep_after_a_move_back_on_a_tree_left_dirty_is_asked_again_and_kept_once_cleaned`, `keep_after_a_move_back_completes_once_the_tree_is_cleaned`) |
| `keep` with the branch moved since the question | Refused at `decide` naming both heads and `rerun`; nothing written, the decision still waits; `rerun` is taken and starts a new attempt (`keep_for_a_moved_branch_is_refused_and_rerun_is_taken`) |
| `keep` taken, then the branch moved before the runner acted | The ticket parks naming both heads; the attempt stays failed (`keep_with_the_branch_moved_after_the_answer_parks`) |
| `keep` on a tree dirtied since the question | A fresh rerun decision with `rerun`, `keep` and `park` (`keep_on_a_dirty_tree_is_asked_again`) |
| A ticket parked over a rewrite failure is resumed | The question offers `rerun`, `keep` and `park` (`a_parked_rewrite_failure_offers_keep_on_resume`) |
| A `one` review completes; the branch is brought up (another sha) and `inspect`'s `rerun` adds a commit (#566) | The next fold keeps the earlier fold's message and author, from a replayed fold or a one-commit branch, and from a fold parked at its `message` question then restarted at `implement` with the commits kept; a skipped rewrite, or one whose attempt ended at another head with no stale messages, is not recognised (`a_one_fold_after_a_rerun_keeps_the_message_the_earlier_fold_left`, `a_one_fold_of_a_single_commit_is_recognised_after_a_rerun`, `a_one_fold_left_at_its_message_question_is_recognised_after_a_restart`, `a_skipped_or_unlanded_one_fold_is_not_recognised`) |
| `message` answered with the branch moved since the question | `accept` and `rewrite` refused at `decide` naming both heads; the decision still waits; `park` is taken, and after `resume` a `rerun` question is asked (`a_message_answer_for_a_moved_branch_is_refused_and_park_resume_asks_rerun`) |
| `message` answered, then the branch moved before the runner acted | The ticket parks naming both heads (`a_message_answer_then_the_branch_moved_parks`) |
| A fold whose message names a name neither the folded commit nor the tree has | The attempt stays open at the folded head and asks `message` with `rewrite`, `accept` and `park`, naming the commit and the name (`a_folded_message_naming_a_removed_name_asks`) |
| A fold whose message's names all exist | The attempt completes at the folded head; nothing is asked (`a_folded_message_whose_names_all_exist_completes`) |
| `rewrite` answered | The implementer operator writes the new message to a file; the folded commits are replayed one for one with it, the tree unchanged, the branch moved, the rewriter killed, nothing pushed, and the stage completes at the reworded head (`rewrite_rewords_the_folded_commit_and_keeps_the_tree`) |
| `accept` answered | The stage completes at the folded head; the summary says the message was kept as written (`accept_keeps_the_folded_message`) |
| The rewriter stops without its file | Its session is killed and `message` is asked again with `accept` and `park` only; `accept` completes at the folded head (`a_message_rewrite_that_fails_asks_accept_or_park`) |
| The reworded message still names a name neither has | The branch stays at the reworded head and `message` is asked again with `accept` and `park`; `accept` completes there, the summary saying the rewording was kept as rewritten (`accept_after_a_rewording_that_still_names_it_keeps_the_rewording`) |
| A fixer's `squash!` body names the renamed name | Nothing is asked (`a_squash_fix_that_renames_the_name_asks_nothing`) |
| A stage fails past the policy's `max_reruns` in one context | The ticket parks with the count and the last reason; nothing is asked |
| Free space on the worktrees' volume is under the policy's `min_free_gb` | Nothing new starts and `status` says why; running attempts are still watched; the hold lifts on its own (`a_full_disk_holds_new_starts_until_space_is_back`) |
| `take` while a close removes a large tree | returns at once; the next pass drives it (`a_take_during_a_long_tree_removal_returns_at_once_and_runs_next_pass`) |
| `take` while the last stage's close removes the tree | The take returns at once and stays in the queue; the ticket closes with its tree removed (`a_take_while_the_last_stage_closes_the_ticket_is_kept`) |
| A pass reaches a ticket a hand close is removing trees for | The pass leaves it to the hand close, which removes each tree once (`a_pass_during_a_hand_close_leaves_the_removal_to_it`) |
| A second `dispatch close` while a retry removes kept trees | Refused with "its trees are being removed by another dispatch"; the first retry finishes (`a_second_retry_during_a_retry_is_turned_away`) |
| A retry of kept trees is cut off mid-removal | The ticket still reads `trees_kept` and the next `dispatch close` retries it (`a_retry_in_progress_keeps_its_trees_retryable`) |
| `decide` on a ticket whose trees are being removed | Refused without writing the record; the ticket closes (`a_decision_on_a_ticket_whose_trees_are_being_removed_is_refused`) |
| The writer lock cannot be taken back after a tree removal | Every later write in that transaction is refused, so nothing read before the gap is saved over what landed in it (`a_lock_not_taken_back_refuses_every_later_write_in_its_transaction`) |
| A ticket with two pending decisions is parked from one | The other is cancelled in the same write as the parking intent; the park answer reads acted; the session is unmarked before the ticket reads parked; none is pending, `waiting_on_me` no longer counts it, the cancelled one cannot be answered; a resume asks a fresh rerun per lane and launches nothing (`parking_cancels_every_pending_decision_and_a_resume_asks_afresh`) |
| The pass dies at the unmark after the parking intent | No decision is pending on disk; the next pass, without a restart, sends the same operation again and only then reads parked (`a_park_cut_off_after_its_intent_asks_nothing_and_unmarks_on_the_next_pass`) |
| An earlier waiting mark's reply was lost when the ticket parks | It is resolved under its own id before the unmark is sent; parked only with every waiting request answered, and a restart's recovery does not turn the mark back on (`an_unanswered_mark_is_resolved_before_the_unmark_and_stays_off_after_a_restart`) |
| Two lanes' questions after a resume, the pass cut off between them | The next pass asks the missing one and not the other again; an answered lane starts while the other lane's question is open (`a_pass_cut_off_between_two_lanes_finishes_asking_on_the_next_pass`) |
| A waiting request on the ledger has no body when the ticket parks | It cannot be sent again, so it is left unanswered and parking does not wait on it (`a_waiting_request_without_its_body_does_not_hold_parking`) |
| Every slot is taken when a ticket is resumed | Its rerun questions are asked anyway; nothing launches (`a_resumed_ticket_is_asked_again_with_every_slot_taken`) |
| Every slot is taken when a ticket with a body-less waiting request is resumed | That entry does not stall the re-ask: each lane gets a fresh rerun question; nothing launches (`a_resumed_ticket_with_a_dead_request_is_asked_again_with_every_slot_taken`) |
| Every slot is taken when a ticket with a lost reply to an unrepeatable request is resumed | One `lost-send` question, which holds its lane while the other lane is asked; asked once, not again on later passes or after its answer; `park` parks without a slot (`a_resumed_ticket_with_a_lost_unrepeatable_request_is_asked_once_and_parks_unslotted`) |
| A lane's `rerun` is answered with every slot taken, then the other lane's question is answered `park` | The waiting answer is cancelled with the parking intent; the resume asks both lanes afresh, and with slots free again the old answer launches nothing (`an_answer_waiting_for_a_slot_is_withdrawn_by_an_unslotted_park`) |
| Two lanes' `rerun` questions are answered `rerun` and `park` before one pass, with slots free | The `rerun` is acted on first, then the `park` cancels it with the parking intent before its replacement launches; the resume asks both lanes afresh and launches nothing (`a_rerun_acted_before_a_park_in_the_same_pass_launches_nothing`) |
| Two lanes' `inspect` questions are answered `rerun` with a note and `park` before one pass, with slots free | The send-back is acted on first, then the `park` drops its note with the parking intent before an implementer carries it; the resume asks `rerun` about that lane's sent-back attempt, quoting the note, and launches nothing; answered `rerun`, the new attempt's prompt ends with the note (`a_send_back_acted_before_a_park_in_the_same_pass_launches_nothing`) |
| A ticket parked over failed checks is resumed | The question offers `rerun`, `check` and `park` again; `check` passes on the same attempt with no agent (`a_resume_after_failed_checks_offers_check_again`) |
| A ticket parked over failed checks past `max_reruns` is resumed | The park asked nothing, but the resume's question still offers `rerun`, `check` and `park`: the attempt keeps that it failed at the checks (`a_resume_after_failed_checks_past_max_reruns_offers_check_again`) |
| A ticket parked at a question about its open attempt is resumed | The question quotes the attempt's own cancellation reason (`a_resume_after_a_cancelled_attempt_quotes_its_reason`) |
| A ticket is parked while its checks run | The checks are killed with their process group; the attempt stays open and the ticket `Parking` until they read back as gone, then cancelled; the resume reruns the attempt with no question, and its checks start only after the old ones were killed (`parking_during_checks_kills_them_before_the_attempt_reads_cancelled`) |
| `dispatch park` with an implementer running and a question about something else | The intent is written with the question cancelled; the next pass cancels the attempt with the reason, kills its session and reads `parked`; the log has `parking`, `parked` and `decision-cancelled` (`dispatch_park_stops_a_running_attempt_and_withdraws_an_unrelated_question`) |
| That ticket is resumed | A `rerun` answered by `resume` is recorded, nothing is pending, the second attempt launches, and `resumed` names `implement (repo)` (`a_resume_reruns_what_the_park_cancelled_without_asking`) |
| Two lanes, one failed before `dispatch park` and one running when it came, resumed | The running lane relaunches; the failed lane is asked `rerun` (`a_resume_reruns_the_cancelled_lane_and_asks_about_the_failed_one`) |
| The same ticket resumed with `--no-rerun` | A pending `rerun` quoting the park's reason; nothing launches (`a_resume_with_no_rerun_asks_as_before`) |
| A park whose checks outlived the limit is resumed | The reason carries the checks' suffix and the attempt still reruns (`a_resume_reruns_an_attempt_whose_checks_outlived_the_park`) |
| `dispatch park` on a closing or closed ticket | Exit 64 with the reason; one already parking or parked is refused with exit 1 (`park_on_a_closed_ticket_is_a_usage_error`) |
| A ticket is closed while its checks run | The same: the ticket stays `Closing` and the attempt open until the checks are gone, then `the ticket closed: …` and `Closed` (`closing_during_checks_kills_them_before_the_attempt_reads_cancelled`) |
| A parked ticket's checks ignore the kill | Two minutes after the kill the group gets SIGKILL and the ticket parks; the cancellation reason says the checks were still running and names them (`a_check_that_ignores_the_kill_does_not_hold_the_park_past_the_limit`) |
| The runner restarts while the checks run, then the ticket is parked | The lost check reads as gone; the attempt is cancelled on the first pass and nothing starts again (`parking_after_a_restart_reads_a_lost_check_as_gone`) |
| A ticket is closed during a code review round | Its command reviewers are killed before the attempt reads `the ticket closed: …` (`closing_during_a_review_round_kills_its_command_reviewers`) |
| The runner restarts while the checks run | The lost check starts again on the same head; no second agent (an agent stage's checks; a gate-only command is a question) |
| `ready` with the PR's checks pending, then green | A gate-only attempt per context, no agent; no PR is a `pr` decision (`recheck`, `park`); pending waits and reads the provider once a minute; green at the tree's head completes the attempt bound to that head |
| The PR is at another head, its checks are red, or it has no checks | A `pr` decision naming which; `recheck` reads again at once; the same attempt throughout; `checks = "none"` on the stage passes on the PR at the head alone |
| A second workflow's job reads cancelled, with a fixer in the policy | The `pr` question names it and the rerun cure; no fixer starts (`a_cancelled_job_in_another_workflow_is_a_question_not_a_fix`); a code failure beside it starts the fixer on the failure alone (`a_code_failure_beside_a_cancelled_job_is_fixed_alone`) |
| A job is queued at the first reading, or appears after a green one | `ready` waits; a green first reading inside the young-head window is recorded `pending` and the late job holds it (`a_job_queued_or_appearing_after_the_first_reading_holds_ready`) |
| A job seen at the head drops out while it is rerun, every other check green and its run still the failed one | `ready` holds with the job `missing` on the record and no fixer, across a runner restart; green passes, and the attempt names every check it read (`a_job_being_rerun_holds_ready_while_it_is_missing`); a namesake in another workflow or event does not hide it (`a_green_namesake_does_not_hide_a_missing_check`); the names outlive a failed read, a reading with no PR and a trip back from `merge`, and `dispatch restart` forgets them (`checks_seen_at_a_head_hold_until_a_restart`) |
| The checks at `merge`, before its question | Green asks it; a job that dropped out waits; none or red is the `pr` question with no fixer; a hand merge withdraws it (`the_checks_are_read_again_before_the_merge_question`) |
| A push by hand after `ready` passed | The merge question names both heads, reads no checks and says nothing of merging there; `recheck` with the tree behind sends nothing back and pushes nothing; with the tree at the new head it goes back through `ready` (`a_push_after_the_pass_is_named_at_merge_and_waits_for_the_tree`) |
| A cancelled job beside a code failure with no fix left, or a cancelled run with no check of its own | The `pr` question names the rerun cure for the cancelled job and `fix linux by hand` for the failure (`a_question_for_a_mixed_failure_keeps_the_rerun_cure`); the run alone is named with the same cure (`a_cancelled_run_with_no_check_names_the_rerun_cure`) |
| A Bitbucket status posted again under a new name | The old name is not held for as missing; green under the new name passes `ready` (`a_renamed_bitbucket_status_does_not_hold_ready`) |
| A push by hand while the checks at `merge` are red, then taken back with the checks running | The `pr` question about the old head is withdrawn for the merge question; with the checks pending nothing is asked and no session is marked waiting (`a_question_about_a_head_or_clause_that_is_gone_is_withdrawn`) |
| `recheck` on one lane's merge question while another lane's PR was pushed past its tree | Refused: the ticket stays at `merge`, nothing is pushed, and the question names that lane's PR head and tree (`a_hand_push_in_another_lane_holds_the_trip_back`) |
| The provider cannot be read | The error is recorded on the attempt and retried quietly for an hour, then a `pr` decision; a merged PR passes |
| `ready` with every slot taken by another ticket's agent | The PR is still read and the ticket still closes; a gate-only attempt holds no slot and the other agent keeps its own |
| A human gate (`inspect`) after `implement` | One gate-only attempt and one decision per lane, naming the branch and head, what it adds over its base, the tree and the notes; `proceed` completes it bound to the head; `park` stops |
| `rerun` with a note at `inspect` | That lane's `implement` result and the gate's attempt are cancelled, the ticket stands at `implement` again, a fresh implementer gets the note at the end of its prompt, other lanes are untouched, and `inspect` asks again on a new attempt when it is done |
| `merge` with the PR open | A confirmation decision with `recheck` and `park`, the session marked waiting; `merged` by hand is refused; the PR is read once a minute (`merge_waits_for_the_provider_and_refuses_a_hand_answer`) |
| `revise --note` at `finalize` | `<stem>.feedback-<n>.md` is written beside the reviewed copy, headed `# The owner's objection`, and `workflow.object` sent for round n; a `revised` event once it is accepted; `finalize` is asked again naming the new round count; no note is exit 64 with the decision still pending; a refusal removes the file and the revision and asks again; a lost reply, or the app too slow to answer, is a `lost-send` question; a second `revise` of an unopened round replaces the first's revision (`revise_writes_the_owners_round_and_sends_it_as_an_objection`, `a_refused_objection_is_undone_and_finalize_is_asked_again`, `a_lost_objection_keeps_its_round_and_asks_about_the_send`, `an_objection_the_app_was_slow_to_answer_keeps_its_round`, `a_second_objection_to_an_unopened_round_replaces_the_first`) |
| The user's own feedback round after the review converged | The pending `finalize` decision is cancelled and the session unmarked while the planner answers; when the run converges again a new decision names the new round count |
| The provider reports the PR conflicting at `merge` | The ticket goes back to `ready`, where the policy's rebaser starts in the lane, cloned from the implementer's session, with the PR, the base and the notes path in its prompt; when it stops `ready` reads the checks at its head, the ticket stands at `merge` again and, merged, closes; the rebaser's attempt still records `conflicting`, which its completion line names as the rebaser's (`a_conflicting_pr_is_rebased_by_a_clone_of_the_implementer`; the log text in `a_remedys_completion_names_its_role_and_head`) |
| The rebaser leaves the PR at the same head, or `max_rebases` is spent | A `pr` decision saying which at `ready`; no further rebaser runs, and the ticket does not return to `merge` (`a_rebase_that_changes_nothing_or_past_the_cap_is_a_question`) |
| The base moves under a ticket at `merge` and a merge with it conflicts | The ticket goes back to `ready`, which rebases and pushes once with the lease, reads the checks pending then green, and the ticket stands at `merge` with a new decision; `sent-back`, `refreshed`, `pushed`, `pr`, `pr-checks`, `stage` in order; a restart after the trip back's save still pushes once; a provider's short head leases on the full head `ready` read; when the rebase conflicts and the rebaser resolves it, a pipeline with a resolution reviewer reviews the resolution between the push and the checks (`a_conflicting_base_move_at_merge_is_refreshed_through_ready`, `a_restart_after_the_send_back_refreshes_once`, `the_lease_after_a_trip_back_uses_the_full_head`, `a_conflicting_base_move_at_merge_is_reviewed_through_ready`) |
| The base moves cleanly under a ticket at `merge` | Nothing is rebased or pushed and the same decision waits (`a_clean_base_move_at_merge_leaves_the_branch_alone`) |
| The trip back meets a conflict with no rebaser | `ready` asks its `refresh` question naming the file (`a_base_move_at_merge_the_rebaser_cannot_resolve_asks_refresh_naming_the_file`) |
| A conflict at `merge` with a tree that is not clean | No trip back and no rebaser; the merge decision names the tree, the file or the provider's word; `recheck` while it is still not clean says so again; once clean, `recheck` sends it back; in two lanes, the dirty one holds both (`a_dirty_tree_at_merge_asks_instead_of_looping`, `a_dirty_tree_with_a_conflicting_pr_at_merge_starts_no_rebaser`, `a_dirty_second_lane_holds_the_send_back_of_a_clean_one`); a `root` merge with only the provider's word checks the lane trees too (`a_dirty_tree_under_a_root_merge_asks_instead_of_looping`) |
| A lane whose `merge_after` lane has not merged | No merge question for it; one `waits` event; once the lane merges it asks, naming the merge commit and ending "merge it there"; a lane the ticket did not choose holds nothing (`a_lane_merges_after_the_lane_it_names`, `a_merge_order_is_ignored_for_a_lane_not_chosen`) |
| `merge_after_deploy` set | It waits while the base run on the merge commit is pending; passed asks plainly, failed asks with a "but"; a named step waits for that step alone (`a_lane_waits_for_the_base_pipeline_of_the_merge`, `a_named_step_releases_the_merge`) |
| The base run never appears, never ends, or no merge commit is reported | Each asks with its "but" clause, after two minutes, an hour, and at once (`a_base_run_that_never_appears_or_never_ends_asks`); a commit missing from the list is read by number (`a_merge_commit_missing_from_the_list_is_read_by_number`) |
| A released merge question | Stays asked under the same id whatever the run reads after, with no read and no second `waits` (`a_released_merge_question_stays_asked`); a plain one carries across a trip back (`a_plain_release_carries_across_a_send_back`); `recheck` on a "but" one reads the run again, through `ready`, on a refused trip, or with no `pr-checks` stage (`a_late_pipeline_after_recheck_gives_the_plain_question`) |
| While a lane waits | The lane waited on closed asks with a "but" (`a_dependency_closed_without_merging_releases_the_wait`); a hand merge closes the waiting lane (`a_waiting_lane_merged_by_hand_closes`); a restart holds again with no second event (`a_restart_while_waiting_holds_again`); a conflict still sends both lanes back, and back at `merge` it waits again (`a_conflict_while_waiting_still_goes_back`) |
| A lane's PR merged by hand, then the other lane's base moves into a conflict | Only the other lane goes back; the merged lane keeps its passes and is neither rebased nor pushed, its dirty tree holding nothing (`a_merged_lane_stays_merged_when_the_other_lane_is_sent_back`) |
| The probe's fetch fails while the merge decision names a conflict | The same decision stays pending (`a_failed_probe_keeps_the_pending_merge_decision`) |
| The provider says conflicting at `merge` but the trip back moves nothing | The second reading asks, naming the head the trip left; no second trip (`a_trip_back_that_leaves_the_head_asks_once`); a trip on which a rebaser moved the head is followed by another when the conflict returns (`a_second_base_move_after_a_rebaser_push_sends_back_again`) |
| The PR is merged by hand while a conflict is reported | The watch polls through its question and the ticket closes with the decision answered by Dispatch (`a_pr_merged_while_the_conflict_is_reported_closes_the_ticket`) |
| A stage between `ready` and `merge` | A human gate's pass is cancelled by the trip back and asked again about the rebased head; an agent stage there holds the trip and the merge decision names it (`a_gate_between_ready_and_merge_judges_the_new_head`, `an_agent_stage_between_ready_and_merge_holds_the_trip_back`) |
| `recheck` on the merge decision | The ticket goes back through `ready`, which reads the checks again, and stands at `merge` again (`merge_recheck_sends_the_ticket_back_through_ready`); answered after a merge by hand the watch has not read yet, the PR is read and the ticket closes with no trip back (`a_recheck_after_a_hand_merge_closes_without_a_trip_back`) |
| The base moved while a plan sat; implementation begins | The branch is brought up to the base, `base_sha` is the new base, the implementer is told the range; nothing but git ran (`a_plan_that_sat_is_implemented_on_a_branch_brought_up_to_its_base`) |
| The base moved after the PR was opened; `ready` begins | The branch is rebased and pushed once with a lease on the head last seen; `ready` reads the PR at the tree's head (`a_refresh_at_ready_pushes_the_rebased_branch_once_with_the_lease`, `a_refresh_at_ready_pushes_after_the_rebaser_resolves_it`) |
| The same, the remote moved meanwhile | The lease refuses the push; `ready` asks its `pr` question about the head (`a_refused_lease_at_ready_asks_the_pr_question`) |
| The same, the provider still reports the head from before the push | `ready` records the stale reading and waits; once the provider reports the pushed head its checks are read and no question is asked (`a_provider_that_lags_a_refresh_push_reaches_checks_without_a_question`) |
| The same, the provider still stale past `PR_PUSH_LAG_MS` | One `pr` question naming the pushed head and the provider's (`a_provider_still_stale_past_the_push_grace_asks_naming_the_push`) |
| The same, the stale reading says `conflicting` | No rebaser starts; past the grace it is the same `pr` question (`a_stale_conflicting_reading_after_a_refresh_push_starts_no_rebaser`) |
| The branch moved from elsewhere long after a refresh push | The `pr` question names both heads and says the provider lags or the branch moved (`a_branch_moved_long_after_a_refresh_push_asks_naming_both_heads`) |
| The same, with no pull request for the branch | Nothing is pushed; `ready` asks for a PR to be opened (`a_refresh_at_ready_without_a_pull_request_pushes_nothing`) |
| A stage begins and the rebase onto the moved base conflicts | The rebaser, a clone of the lane's last finished agent, is told the base and the checks; the stage waits, then reads the branch again (`a_conflicting_refresh_is_rebased_by_a_clone_of_the_lanes_last_agent`) |
| The same, with no rebaser in the policy | A `refresh` question with `recheck`, answered after a rebase by hand (`a_conflicting_refresh_without_a_rebaser_is_a_question`) |
| The base moved after `review-code`; the rebase at `pr` is clean | The branch is brought up; no reviewer starts and `pr` runs (`a_clean_refresh_at_pr_launches_no_reviewer`) |
| The rebase at `pr` conflicts and the rebaser resolves it | The reviewed head and the conflicting commits are on the lane before the rebaser starts; then one `resolution` reviewer reads the range-diff of the reviewed and the resolved branch, and `pr` waits; a clean answer completes it with nothing run (`a_conflicting_refresh_at_pr_is_reviewed_before_the_pr_opens`) |
| The resolution review finds points, with `review-code = "auto"` | A `resolution` question with `fix`, `accept` and `park`; `fix` is one fixer and the checks, no second reviewer; `accept` completes at the reviewed head (`a_resolution_pass_with_points_asks_fix_accept_park`) |
| The conflict was brought up at `implement` and the base has not moved since | `review-code`'s first round checks the rebase; no resolution review at `pr` (`a_conflict_before_review_code_gets_no_resolution_pass`) |
| The base moved after `review-code` and the PR; the rebase at `ready` conflicts and the rebaser resolves it | The bring-up pushes the resolution once with the lease, then one `resolution` reviewer reads it while `ready` waits with no reading of the checks; a clean answer lets `ready` read them; a fix that passes its checks is pushed with the lease on the brought-up head, keeps its commits, and a provider still at that head reads as lagging, not a question; `accept` pushes nothing more; with no open PR nothing is pushed, the pass still runs, and the fix is left to `ready`'s `pr` question; a restart once the pass has started keeps that one pass (`a_conflicted_bring_up_at_ready_is_reviewed_though_it_pushed`, `a_resolution_fix_at_ready_is_pushed_with_the_lease_on_the_brought_up_head`, `an_accepted_resolution_at_ready_pushes_nothing_more`, `a_resolution_fix_at_ready_with_no_open_pr_is_left_to_the_pr_question`, `a_resolution_fix_is_not_pushed_on_a_head_older_than_the_bring_up`, `a_restart_after_the_ready_push_starts_the_pass_once`) |
| A resolution fix on a branch the remote already holds | The commits are kept, the rewrite recorded as skipped (`a_resolution_fix_on_a_published_branch_keeps_its_commits`) |
| The resolution reviewer fails | A `rerun` question that says a rerun reviews the same resolution with a fresh reviewer; nothing launches while it waits (`a_failed_resolution_pass_asks_rerun_without_carry_wording`) |
| A hand rebase, then `recheck` | The same review, with no rebaser's notes (`a_hand_rebase_after_the_refresh_question_is_reviewed`) |
| The rebaser leaves the branch alone and a newer base rebases cleanly | The conflict is dropped; no review (`a_clean_rebase_after_an_aborted_rebaser_drops_the_conflict`) |
| A restart while the resolution reviewer runs | It is polled from the record; nothing launches again (`a_restart_mid_resolution_reattaches_the_reviewer`) |
| A stage begins while the tree has work in it | The lane is left alone this stage; nothing is rebased over someone's work (`a_refresh_leaves_a_tree_with_work_in_it_alone`) |
| The rebaser stops with the rebase stopped part way | Its `rerun` question says the tree is mid-rebase and holds `pr`; the lane's base, bring-up and conflict are untouched; `rerun` while still mid-rebase asks the `refresh` question and launches nothing (`a_rebaser_that_stops_mid_rebase_holds_the_stage`) |
| The owner finishes that rebase by hand and answers `rerun` | The lane is brought up from the branch, the conflict moves to the bring-up and is reviewed; no second rebaser (`a_hand_finished_rebase_after_a_stopped_rebaser_is_brought_up`) |
| A stage begins with the worktree's `HEAD` detached off its branch | A `refresh` question says it is not on the branch; nothing is rebased or recorded and the stage waits (`a_detached_worktree_is_held_not_brought_up`) |
| A park on the mid-rebase `refresh` question, then resume | The lane is read again and asked about again; `pr` still waits (`a_park_on_the_mid_rebase_question_asks_again_on_resume`) |
| A park on a stopped rebaser's `rerun` question, then resume | The mid-rebase `refresh` question is asked; `pr` still waits (`a_park_on_a_stopped_rebasers_rerun_asks_again_on_resume`) |
| A ticket with no recorded base at a stage start | A plain rebase onto the pipeline's base; no ancestry reading, no provider lookup, no `base` question (`without_a_recorded_base_the_stage_start_refresh_is_unchanged`) |
| A ticket with no recorded base at the merge watch | One lookup of its pull request a poll and the probe's fetch, as before (`without_a_recorded_base_the_merge_watch_is_unchanged`) |
| A ticket taken on a branch, which moves on | Cut at its head; the next stage rebases the ticket's commits onto the new one and `{base.branch}` names it (`a_ticket_is_cut_at_its_base_and_follows_a_fast_forward`) |
| The recorded base is not on the remote at the cut | The ticket parks naming it (`a_base_branch_the_origin_lacks_parks_at_the_cut`) |
| The recorded base is force-pushed | `base` with `move` and `park`; `move` leaves only the ticket's commits on the new head (`a_force_pushed_base_asks_and_move_leaves_only_the_tickets_commits`) |
| The recorded base merged and was deleted | `base` before anything moves; `move` records where it merged and rebases with `--onto` (`a_merged_and_deleted_base_asks_and_move_rebases_onto_where_it_merged`); with no provider to read it, `move` goes to the pipeline's base, and a `--discard` restores head, commit and name (`a_base_squashed_into_main_and_deleted_moves_to_main_with_the_tickets_commits_only`) |
| The recorded base merged and its branch is still there | `keep` is offered, and that merge is not asked about again (`a_merged_base_still_there_offers_keep_and_keep_holds`) |
| The base merged and the provider moved the pull request | The move is recorded and brought up, nothing asked (`a_provider_retarget_is_recorded_and_asks_nothing`) |
| The ticket's pull request goes into another branch | `base` with `recheck` and `park`; the attempt does not pass meanwhile (`a_pull_request_against_the_wrong_branch_asks_and_recheck_passes_once_fixed`, `a_pull_request_into_where_a_moved_on_base_once_merged_is_asked_about`) |
| The same, closed with that branch deleted | The question says its base cannot be changed (`a_closed_pull_request_on_a_deleted_branch_asks_for_a_new_one`) |
| The same, under a pending merge question | The merge question is withdrawn (`a_retarget_under_a_pending_merge_question_withdraws_it`) |
| The base merged while the ticket waits at `merge` | The merge question gives way to `base`; `move` goes back through `ready` (`a_base_merged_at_the_merge_watch_goes_back_through_pr_checks`) |
| A move agreed at `merge` where no refresh can make it | No trip back; the merge question says why (`a_move_no_refresh_can_make_is_said_in_the_merge_question`) |
| `refresh = false` | The merge watch reads no base (`without_refresh_the_merge_watch_does_not_read_the_base`) |
| Two lanes of the tree and one moved base | One question, and `move` brings both up (`one_move_brings_up_every_lane_of_the_tree_and_asks_once`) |
| Two lanes with bases of their own both move | One `base` question at a time, and its answer moves only the lane it names, a withdrawn question's offer included (`an_answer_moves_only_the_lane_its_question_names`, `a_withdrawn_questions_offer_is_not_taken_by_the_next_answer`) |
| The PR's checks are red at the tree's head and the policy names a `fixer` | The fixer starts in the lane, cloned from the implementer, with the PR and the failed check names in its prompt; no question; when it stops the gate reads again and green checks pass it |
| Red checks with no fixer, or `max_fixes` spent | A `pr` decision with `recheck` and `park` |
| The provider reports the merge | The attempt completes at the merged head, the decision reads as answered `merged` by `dispatch`, and the ticket goes on (closes) |
| The queue view after `plan` replaces `investigate`, and after two tickets swap places | One card per ticket, in order, no stale card, no overlap failure |
| Plan session has no transcript yet | `workflow.start` fails; the attempt is failed and a decision, not retried |
| Plan file from an earlier attempt exists | The new attempt's own path is empty, so nothing advances |
| `project.add` fails to save | `failed` reply; attempt failed; nothing else made |
| `slots` raised in the project's live pipeline file while a ticket waits on a copy that says one | The waiting ticket starts on the next pass; the limits are the live file's, a ticket's frozen copy standing in only when the live file is unreadable (`slots_come_from_the_live_pipeline_file_not_a_tickets_copy`) |
| A gate exits 127 | The `rerun` question says a command was not found, names the lane's `setup` and the runner's `PATH` as the cause, and says to fix the pipeline, run `dispatch restart <ticket>` and answer `check`, since checking again without a restart runs the old copy |
| The pipeline is fixed, the ticket restarted at its stage, `check` answered | The new setup and the new gate run on the same attempt, with no agent and no bring-up (`a_restart_at_the_current_stage_runs_the_fixed_setup_and_gate_on_check`) |
| A restart while the stage's checks ignore TERM | The ticket stays `parking` with the intent until they are gone, then the restart applies (`a_restart_waits_for_running_checks_then_applies`) |
| `dispatch restart` on a ticket still parking without a restart | Refused with "still parking"; nothing written (`a_restart_is_refused_while_still_parking`) |
| Git refuses a ranged restart's reset | The ticket parks with git's reason and the intent kept; `resume` is refused while it is held; `dispatch restart` again finishes it (`a_reset_refused_by_git_keeps_the_intent_and_resume_refuses`) |
| A ranged restart without entries, after an agent, with no branch moved | Goes ahead with no reset; the new entry records the current heads, and the rerun runs the edited prompt (`a_ranged_restart_without_heads_proceeds_when_no_branch_moved`) |
| The same, with the tree dirty or ahead of its base | Refused, naming `root` and its changed paths, or `root` as moved; nothing written (`a_ranged_restart_without_heads_is_refused_when_the_tree_moved`) |
| The same, with a lane's own repository ahead of its base | Refused, naming that lane and not the tree; nothing written (`a_ranged_restart_is_refused_when_a_lane_repo_moved_without_heads`) |
| A restart at a stage only the live file adds, before a failed gate-only stage | The ticket is put at it, nothing discarded, no branch reset; its agent runs in its lane (`a_restart_can_target_a_stage_only_the_live_file_has`) |
| A restart at the current stage when the live file adds a stage before it | Refused, naming the added stage and saying to restart at it (`a_restart_at_the_current_stage_names_the_stage_the_live_file_adds`) |
| The same on a ticket from pull requests | Refused without pointing at a ranged restart (`a_restart_at_the_current_stage_of_a_pull_request_ticket_does_not_point_at_a_ranged_restart`) |
| A restart at a live-only stage after a failed agent, without entries | The tree is read: refused while it is ahead of its base, then goes ahead with nothing discarded (`a_live_only_restart_after_a_failed_agent_reads_whether_the_tree_moved`) |
| A ranged restart of a ticket from pull requests | Refused, naming the branch, when one moved since the target's entry; nothing written and nothing reset. Once every branch stands at its entry head again it goes ahead and resets nothing (`a_ranged_restart_of_a_pull_request_ticket_goes_ahead_only_when_no_branch_moved`) |
| A pull-request ticket at `tried` restarted at `try` with `--note` | The hold is kept and `deploy` does not run again; the tester's attempt is discarded with its notes kept, its service gets a new record with a fresh `before`, and the next tester launches unasked with the note and the previous notes' path (`a_pull_request_ticket_restarts_at_try_from_tried_with_a_note`) |
| The same after the ticket parked | The stack is taken again, `deploy` runs again behind `rerun`, and the tester still gets the note (`a_parked_pull_request_ticket_restarted_at_try_redeploys_and_keeps_the_note`) |
| The same, active, with a secret written under the hold | The park deletes the secret and drops its hold; the hold is retaken, `deploy` runs again behind `rerun`, and the tester gets the note (`an_active_restart_at_try_redeploys_when_the_deploy_wrote_a_secret`) |
| A restart with `--note` at an agent stage whose attempt failed at its checks | No question offering `rerun`, `check` and `park`; the agent runs again with the note and the failed attempt's notes path (`a_restart_note_at_a_failed_agent_stage_reruns_the_agent_without_asking`) |
| A park after a noted restart, before the agent launches | The park takes the note off; the `rerun` answer after the resume puts it back from the discarded attempt's reason (`a_restart_note_survives_a_park_before_the_tester_launches`) |
| `--note` at a stage without an agent, or at one the ticket never ran | Refused; nothing written (`a_restart_note_at_a_stage_without_an_agent_is_refused`) |
| A held restart, the runner restarted, `dispatch restart` again | Without a note the first note is kept; with one it is replaced; the apply sends the stage back with it (`a_held_restart_keeps_its_note`) |
| A restart without a note, its `rerun` answered with one | The replacement is also told where the replaced attempt's notes are (`a_rerun_note_after_a_restart_points_at_the_previous_notes`) |
| A restart, `check` fails under the new copy, then a rerun fails, with `max_reruns = 1` | Two failures under the new copy: the ticket parks; failures under the old copy are not counted (`a_checked_attempt_failing_under_the_new_copy_counts_toward_max_reruns`, `failures_under_the_old_copy_do_not_count_toward_max_reruns`) |
| `status` and `queue` list a pull-request ticket | Its source reads `pr <lane>/<n>` (lanes joined by `+`), never `#<n>`, so it cannot be mistaken for the issue of that number; piping either command into `head` ends quietly |
| `take <project> pr <lane>/<n>...` | A ticket on `<project>.pr.toml` with one PR per named lane, refused for a closed PR, an unknown or repeated lane, an unknown remote, two lanes in one repository, or a PR already on a live ticket |
| A pull-request ticket's first pass | Each PR's lane is a worktree on the PR's branch tracking the remote (a GitHub PR from its pull ref on `pr/<n>`), chosen; no branch of Dispatch's own; lanes without a PR are not cut |
| `take .. pr <remote>:<lane>/<n>` on a mirror | The clone gains that remote, the lane is checked out from it, the question shows the PR's base there, and the merge is read from that provider by number |
| The sign-off gate opens on a pull-request ticket | Each branch is fetched first and fast-forwarded when the remote has new commits; a force push parks the ticket; `proceed` leads to `pr-merged`, and the merges close the ticket |
| A parked pull-request ticket is resumed after its author pushed | Before the stage's agents start, the pull ref is fetched and the lane fast-forwarded to the new tip; one move with both heads is on the source, one `head-moved` event is logged, and `show` prints both; a second pass moves nothing (`a_resumed_pull_request_ticket_moves_to_the_new_head_before_its_stage_starts`) |
| The same through a `rerun` answer: a sign-off sent back with a note, or a failed agent rerun | The agent starts again on the new head; a lane whose own sign-off is still open is left for later (`a_rerun_sent_back_from_a_sign_off_starts_the_agent_on_the_new_head`, `a_rerun_of_a_failed_agent_starts_it_on_the_new_head`) |
| A same-stage restart of a pull-request ticket after a push | The stage starts on the new head; a ranged restart is still refused (`a_same_stage_restart_starts_on_the_new_head_and_a_ranged_one_is_still_refused`) |
| A resume after a force push | Parks naming both heads; the lane and its moves are unchanged and `seen` is the rewritten tip; a resume past it runs the stage at the old head (`a_force_push_parks_naming_both_heads_and_a_resume_past_it_runs_at_the_old_head`) |
| A resume after a push, the tree not clean | Parks saying the tree is not clean, not a force push; nothing moved (`new_commits_over_a_tree_that_is_not_clean_park_without_blaming_a_force_push`) |
| A resume after a push to a mirror's branch | The mirror is fetched, no pull ref, and the lane is fast-forwarded to `<remote>/<branch>` (`a_mirrors_pull_request_moves_to_the_branch_its_remote_has`) |
| Earlier stages after a move | Not run again; `show` marks the deploy attempt and the repo lane's answered sign-off `made at <old>` (`earlier_stages_are_not_run_again_and_show_says_what_was_made_at_the_old_head`) |
| Two reviewers (one a command), no findings, `like = "implement"` at the same head | One pass; `implement`'s checks reused; the stage completes bound to the head; no implementer, no check run (`a_review_with_no_findings_completes_at_its_head_reusing_implements_checks`) |
| Reviewers object | `feedback.md` with each point's reviewer and id; `review-code` asks; `fix` starts a fresh implementer with the file; its commit is checked at the new head; round two opens there with the earlier file in the prompt (`findings_are_fixed_by_a_fresh_implementer_and_checked_at_the_new_head`) |
| A disputed point, no code change, the reviewer keeps it; the cap is reached | The point carries its original id, marked kept with the reason; fixed points close; `review-cap` offers accept, more, park; `accept` runs the checks at the reviewed head (not reused: a different head) and completes (`the_cap_offers_the_reviewed_head_and_accept_completes_at_it`) |
| A disputed point the reviewer withdraws; `review-code = "auto"` | No question; the fix pass runs; the point closes in pass two, which converges (`a_withdrawn_point_closes_and_the_auto_dial_fixes_without_asking`) |
| A rerun after three rounds and a failure | `carried_from` names the old attempt; round 1's reviewers are told the head it read through round 2, the settled points and the open ones under `a1/...` ids, and read only `git diff` since; the open point is still open in round 1's file and the settled one is not there (`a_rerun_review_carries_the_old_attempts_settled_and_open_points`) |
| A rerun after a fix pass answers `fixed` and its checks fail | The point is open in round 1 marked "check the fix", not settled (`a_rerun_after_a_failed_fix_carries_the_fixed_point_open`) |
| The same rerun noted "start over please" | No carry; the note is on the attempt, off the ticket, and opens the first fix pass's prompt; the rerun question names the phrase (`a_rerun_noted_start_over_reviews_the_whole_branch`) |
| Five points over two reviewers; `fix --note "take points 1, 3 and 5; skip the rest; do not touch the changelog"`; a restart before the launch | The question lists the points numbered; the note is on the round and opens the fixer's prompt; `{feedback}` is `fix-points.md` holding points 1, 3 and 5 only; the other two appear nowhere the fixer reads (`a_fix_note_naming_points_passes_only_those_and_opens_the_prompt`) |
| A fix note naming no point, or naming them in doubt | The whole `feedback.md`; the note still opens the prompt (`a_fix_note_without_a_clear_selection_passes_the_whole_file`) |
| `dispatch decide ... fix --note "take points 1, 3 and 5"` over five points | `decide` prints `fix note selects points 1, 3, 5 of 5`; `show` prints the note and the line under round 1 before the runner's pass and after (`decide_and_show_say_which_points_a_fix_note_selects`) |
| The same with "take 1 and 3 or maybe 2" | Both say `fix note names no clear selection: all 5 points passed` (`decide_and_show_say_a_doubtful_fix_note_passes_every_point`) |
| "also update c.rs" on a pull request's round, then on an issue's | The first names `c.rs, checked after the fix`; the second names no file (`a_fix_note_on_a_pull_request_names_its_files`) |
| `accept` with a note | Refused (exit 64), saying to accept without one or answer `fix` with it; the ticket file is unchanged, the question still waits, and `accept` without a note is taken (`an_accept_note_is_refused_and_the_question_still_waits`) |
| The fix answers the selected points `fixed` | Round two lists the other two under "Left out by the fix note", none open, none carried (`the_points_a_fix_note_left_out_are_listed_apart_and_not_carried`) |
| `fix --note "only the error handling points"`; the fixer fixes 1, 3, 5, skips 2 with a reason and 4 without | The prompt offers the skip; round two lists 2 under "Left out by the fix note" and carries 4; its reviewers are told not to raise 2; the cap question names 2 with its reason, unnumbered, and says `more --note`, never `fix --note` (`a_point_the_fixer_skips_under_an_unnumbered_note_is_closed_and_listed`) |
| The same response with no note, a numbered note, or "skip 2, it is wrong" | 2 and 4 stay open; the prompt offers no skip (`a_skip_without_an_unnumbered_note_leaves_the_point_open`) |
| Every point fixed or skipped | Round two converges with no question; `summary.md` and `show` list the skip with its reason (`a_converged_review_lists_the_fixers_skips_in_its_summary_and_show`) |
| A skip, then failed checks; park, resume, `rerun` | Both `rerun` questions name it with its reason and say they cannot send it back; the new attempt's summary lists it as `a1/...` (`a_skip_before_failed_checks_is_named_by_the_rerun_question_and_kept`) |
| A skip named in the cap question's `more` note | The fixer is handed its text; round three's reviewers are not told to drop it; its `fixed` answer takes it off the summary (`a_skipped_point_named_in_a_later_note_is_sent_back_to_the_fixer`) |
| A sent-back point the fixer disputes or leaves out | Open in round three, under "Still open from earlier rounds"; its reviewers are not told to drop it (`a_sent_back_point_the_fixer_does_not_fix_is_open_again`) |
| A skip in a pull request's fix outside the reviewed files | Not listed; `rerun` carries the point open; `accept` closes it and `show` lists it (`a_skip_in_a_fix_outside_the_reviewed_files_counts_only_once_accepted`) |
| A resolution fixer's skip | Listed in the resolution's summary (`a_resolution_fixers_skip_reaches_its_summary`) |
| A pull request's fix commit touches a file outside the reviewed diff | The round fails naming it, `out_of_scope` recorded, no checks; `rerun accept park`; a listing error fails the round too (`a_pull_requests_fix_outside_the_reviewed_files_fails_the_round`, `a_pull_requests_fix_whose_files_cannot_be_listed_fails_the_round`) |
| The same with a note naming the file, or forbidding it | "also update c.rs" lets it through and the checks start; "do not touch c.rs" does not (`a_fix_note_naming_the_extra_file_lets_it_through`) |
| `accept` on that question, after a park and resume | The resume asks `rerun accept park` again; `accept` runs the checks at the commit on the same attempt (`accepting_a_fix_outside_the_reviewed_files_runs_the_checks_at_it`) |
| Round 3 raises only a `style:` point | The round converges at the head the reviewers read with the point under "Left to the merge"; no fix pass; the checks run there and `summary.md` lists the point (`a_style_only_round_three_converges_and_leaves_the_point_to_the_merge`) |
| Round 3's style reviewer declares every point left is wording, then lists one `style:` point | The declaration is under `## Reviewer notes`, not a point; the one point is `r3/style-1` under "Left to the merge" and the only one in `summary.md` (`a_wording_declaration_is_a_note_and_the_round_leaves_one_point`) |
| Round 3's style reviewer writes only the declaration | The round converges with nothing left: the sentinel, then the note; the summary's "Left to the merge" is `None.` (`a_round_whose_only_style_feedback_is_the_declaration_converges_with_nothing_left`) |
| The plan has a "Decisions" section | The reviewers are given it as settled and not the rest of the plan; a `decided:` point holds nothing open and is listed as found but not done, in the round file and the summary (`the_plans_decisions_reach_the_reviewer_as_settled`) |
| The base moved under a branch with commits before `review-code` | The branch is rebased, `refreshed.commits` is set, round 1 is told to check the rebase, and a rerun at that base is not (`a_review_after_a_rebase_with_commits_checks_the_rebase`) |
| The same, on a lane with no recorded `base_sha` | The fork point is `from`, `commits` is set and the rebase is checked (`a_rebase_of_a_lane_without_a_recorded_base_is_checked`) |
| The same, on a lane with no recorded `base_sha` whose rebase conflicts and a rebaser resolves | The fork point read before the rebaser is `from`, not the new base (`a_rebaser_on_a_lane_without_a_recorded_base_keeps_its_fork_point`) |
| A lane with no recorded `base_sha` already caught up with commits | `from` is empty, `commits` is set and the rebase check names no range (`a_rebase_from_an_unknown_base_is_checked_without_a_range`) |
| The base moved under a branch with no commits | The branch moves; no rebase check (`a_review_after_a_clean_move_has_no_rebase_check`) |
| A command reviewer exits 2; an agent reviewer stops with no file | The round fails into `rerun`; the sibling session is killed first; neither is an approval (`a_failed_reviewer_fails_the_round_after_its_siblings_are_killed`) |
| An agent stops while its card still reads `working`, and writes its notes in a later turn | The attempt is held with no failure, no question and no kill; notes written mid-turn complete nothing until a Stop leaves the card idle (`a_stop_while_still_working_holds_the_attempt_until_the_notes_land`; idle without notes fails only after `STOP_IDLE_POLLS`: `a_stop_idle_without_notes_fails_after_the_grace`) |
| An agent stops idle with notes missing and its Stop listed a background agent, then writes them in a later turn | The attempt is held past the grace with no failure, question or kill, and `show` prints the hold; the later turn's notes and Stop complete it and drop the hold (`a_stop_listing_a_background_agent_holds_the_attempt_until_the_notes_land`) |
| A Stop listed a wakeup | Held until the wakeup's time and the grace are past; then the idle count runs from zero and fails it into `rerun` (`a_stop_listing_a_wakeup_holds_until_it_has_passed`) |
| A Stop listed background work that never ends | Held for the thirty-minute cap only; the failure ends `(still listed: shell)` (`a_background_hold_that_runs_out_fails_and_names_what_was_listed`) |
| The notes are present at a Stop that still holds | They settle and complete the attempt; no hold is kept (`notes_present_complete_while_the_stop_still_holds`) |
| A Claude reviewer or the round's implementer is held by what its Stop listed | No result, no rerun, no kill while held; its later write finishes the round, and feedback already present counts at once; a held reviewer whose session goes away fails and leaves no hold (`a_reviewer_held_by_its_stop_writes_later_and_completes_the_round`, `a_reviewers_feedback_present_counts_while_its_stop_holds`, `an_implementer_held_by_its_stop_keeps_its_round`, `a_held_reviewer_whose_session_is_gone_leaves_no_hold`) |
| A Claude reviewer stops busy and writes later | No result, no rerun, no sibling killed while it works; its later write and Stop finish the round (`a_reviewer_that_stops_busy_and_writes_later_completes_the_round`; the implementer the same: `an_implementer_that_stops_busy_keeps_its_round`) |
| A `workflow` query the app could not answer, or a socket timeout | The review attempt keeps running and the next pass reads the run; a park waits until the run is confirmed paused (`a_workflow_query_the_app_could_not_answer_leaves_the_attempt_running`, `parking_waits_while_the_app_cannot_say_the_run_paused`) |
| A `workflow` query answered `no such run` | The attempt fails; the reason says whether the app's operations log shows the run dropped, never heard of (another instance or data directory), or cannot say, and lists the sessions recorded for the run (`a_run_switchboard_no_longer_has_fails_the_attempt`, `a_run_the_app_never_logged_fails_naming_another_instance`, `a_run_gone_with_an_unreadable_log_says_so`) |
| A provider reads no checks within two minutes of a head move | The reading is recorded and the gate waits; past `PR_YOUNG_HEAD_MS` it is the `pr` question (`a_none_reading_soon_after_a_push_waits_then_asks`) |
| A decision marked a session that is no longer the ticket's newest (the `lanes` question's investigator, another lane's planner) | Answering clears every session the ledger still marks, so an agent held by the mark is given up on after the grace; a lost `waiting off` is sent again; a waiting request replaced by a later one is never sent after it (`an_answer_clears_every_mark_so_a_marked_agent_is_still_given_up_on`, `a_lost_unmark_is_sent_again_until_it_lands`, `a_replaced_waiting_request_is_never_sent_after_the_one_that_replaced_it`) |
| A command reviewer exits 1 with nothing on stdout | A failed reviewer (`a_command_reviewers_exit_codes_are_read_as_the_protocol_says`) |
| The tree is dirty when reviewers finish; the implementer leaves it dirty | The round's evidence is void, a `rerun` question naming the change; the fixer is nudged once past the commit wait, and a second dirty stop fails the round with `after 1 nudge` (`a_changed_tree_voids_the_round_and_a_dirty_implementer_fails_it`) |
| The implementer's response settles while its commit's hook still runs (the project's `.githooks`, which a lane runs through the clone's `core.hooksPath`) | The round waits for the tree while the session lives, then goes on from the committed head (`a_commit_that_lands_after_the_response_settles_is_not_a_dirty_tree`) |
| The head moved while `review-code` was pending | `fix` and `accept` refused at `decide`, the error naming both heads, `park`, `resume`, `rerun` and `--no-rerun`; the ticket file unchanged and nothing launches. `park` is taken at the moved head, the ticket parks, and after `resume` the `rerun` question's `rerun` reviews the new head (`a_review_answer_for_a_moved_head_is_refused_and_park_resume_rerun_reviews_it`) |
| `resolution` answered with the head moved since the question | `fix` refused at `decide`; `park` and `resume` bring a `rerun` question (`a_resolution_answer_for_a_moved_head_is_refused_and_park_resume_asks_rerun`) |
| A `review-code` answer taken, then the head moved before the runner acted | The answer is stale: the ticket parks with both heads named and nothing launches (`an_answer_for_a_moved_head_is_stale_and_parks_the_ticket`) |
| The runner lost a running command reviewer | Failed on the next pass, not started again (`a_lost_command_reviewer_is_failed_not_started_again`) |
| The socket fails mid-pass (Switchboard quit or restarted under the runner) | Nothing is parked; the pass ends with a log line and the next one goes on; the port remakes its connection and sends the request again, which the operations log makes safe |
| `close` on a parked ticket; on an active one with an open attempt; on a dirty tree; a ticket past its last stage | Each lane with its own repository, then the ticket's tree, is removed with `git worktree remove`; the branch, the ticket directory, the record and the Switchboard projects stay; the ticket leaves the queue and its card the set; pending decisions are cancelled and the session unmarked. Refused before anything is written while an attempt is open (park first) or a tree has changes, the files listed by worktree and status; `--allow-untracked` copies a tree's files aside when all are untracked and still refuses a tracked change (`closing_over_untracked_files_copies_them_aside_and_removes_the_trees`, `closing_over_untracked_files_still_refuses_a_modified_tracked_file`, `a_plain_retry_never_inherits_an_earlier_untracked_flag`). At the pipeline's end a refusal is recorded as the tree kept and the ticket still closes (`closing_by_hand_removes_the_lanes_then_the_tree_and_keeps_the_rest`, `a_close_is_refused_while_anything_runs_or_a_tree_has_changes`, `a_dirty_tree_at_the_pipelines_end_is_kept_and_removed_by_hand_later`) |
| The same issue taken again after a close, its kept branches in the clones | A kept branch with nothing beyond its base is deleted and the trees are cut; one with commits holds the ticket at the `cut`/`branch` question naming only that repository; `reuse` checks it out at its head, `fresh` renames it to `.closed-<yyyymmdd>` and cuts a new one, `park` parks (`a_retake_deletes_an_unmoved_kept_branch_and_cuts`, `a_retake_asks_about_a_kept_branch_with_commits`, `a_retake_with_one_moved_lane_of_three_deletes_the_others_and_names_only_it`, `fresh_renames_every_moved_branch_to_the_one_name_the_question_gave`); a cut that fails after `reuse` parks and a resume asks again (`a_reuse_whose_cut_fails_is_spent_and_a_resume_asks_again`); a kept branch git cannot read parks (`a_kept_branch_that_cannot_be_read_parks_the_retake`) |
| Dispatch killed at any point of a close | The ticket reads `closing` and starts nothing; the next pass finishes from the saved flags; nothing counts as done without its read-back (`a_close_cut_off_before_the_project_save_finishes_and_clears_the_set_once_answered` and its siblings) |
| User is viewing another workspace during the whole path | The window stays on it through every launch and the review start; no terminal window opens |
| A ticket reaches `deploy` in its backend lane | One gate-only attempt in that lane, no session, the command in the lane's clean tree with `DISPATCH_STAGE=deploy` and its log in `checks.log`; exit 0 binds the head and the tester is told that commit; the command ran once (`a_deploy_runs_once_at_the_lanes_clean_head_and_the_tester_is_told_the_commit`) |
| A frontend-only ticket reaches `deploy` | No attempt and no command; the tester reads `unknown (deploy skipped)`, and `tried` says the deploy was skipped and what is served (`a_deploy_for_a_lane_not_chosen_is_skipped_and_reads_as_skipped`) |
| The deploy exits 1 | A `rerun` question with `rerun` and `park`; parked and resumed, the question again and no second run; `rerun` runs attempt 2 with its own log (`a_failed_deploy_asks_rerun_or_park_and_a_resume_does_not_deploy_again_unasked`) |
| A ticket parked at `tried` is resumed | It takes `my-dev` again and goes back to `deploy`; the deploy's and the tester's attempts are cancelled; a `rerun` question, and no deploy until it is answered; after the deploy, `try` serves the frontend again and asks before the tester runs, and `tried` says what is served (`a_resume_past_the_deploy_asks_to_deploy_again_before_anything_reads_it`) |
| A frontend-only ticket reaches a deploy with `without_lane = "base"` | It holds `my-dev`; the project clone and the backend clone are detached at their bases in `base-Orchard` under the worktree root, recorded as the project's `base_tree`; `uv sync` runs there, confined; one check `backend@base` runs there with `DISPATCH_LANE=backend` and `DISPATCH_BRANCH=main`; exit 0 binds the base commit, which the tester and `tried` read; no lane of the ticket points into the base tree (`a_frontend_only_deploy_deploys_the_backend_base_and_the_tester_reads_its_commit`) |
| A second frontend-only ticket deploys after the backend's base moved | The same tree, moved to the new base, set up again (`a_second_base_deploy_reuses_the_tree_at_the_moved_base`) |
| The base tree has changes: in the lane's tree, or a stray file in the project's | No check; the attempt fails naming the path, with a `rerun` question; nothing is moved (`a_base_tree_with_changes_fails_the_deploy_with_a_rerun_question`) |
| A second ticket's base deploy while the first's runs (`count = 2`) | It starts nothing, asks nothing and moves nothing until the first exits (`a_base_deploy_waits_while_another_tickets_runs_in_the_tree`) |
| `worktrees --migrate` while a base deploy runs | The base tree stays, listed as skipped under the project; the exit binds there; a later migrate with nothing running moves it and the record follows (`a_running_base_deploy_keeps_its_tree_when_the_worktree_root_moves`) |
| `worktrees --migrate` moves the base tree but a lane clone cannot be re-pointed | The record follows the tree to its new place; the lane's failure is listed as skipped under the project (`a_moved_base_tree_is_recorded_where_it_went_when_a_lane_is_not_repointed`) |
| `worktrees --migrate` with the base tree deleted by hand | The project clone's and each lane clone's entries for the old place are removed and the record moves to the new root (`a_base_tree_deleted_by_hand_has_its_clone_entries_removed_when_migrated`) |
| A frontend-only ticket parked at `tried` after a base deploy is resumed | It goes back to `deploy` with a `rerun` question (`a_resume_past_a_base_deploy_asks_to_deploy_again`) |
| A frontend-only ticket parked at `tried` is resumed | It goes back to `try`, serves the frontend again and asks before the tester runs again (`a_resume_with_the_deploy_skipped_serves_again_and_asks_before_the_tester`) |
| The runner restarts while the deploy runs | The attempt fails "it may have run" and asks; nothing runs again; the hold stays (`a_deploy_lost_to_a_runner_restart_is_a_question_not_a_rerun`) |
| A ticket parks while its deploy runs | `parking` until the command exits, never killed; then `parked` with no hold (`parking_during_a_deploy_waits_for_it_to_exit_then_releases_the_hold`) |
| A park under a pipeline with `[after] park` | The command starts once, in the tree with `DISPATCH_TREE` and `DISPATCH_WORKTREES`, no lane; `parking` until it exits, then `parked` (`a_park_runs_its_command_once_in_the_tree_before_the_ticket_reads_parked`) |
| The park command under `confine` | It may write its log directory and the tree (`a_park_command_under_confine_may_write_its_log_directory`) |
| The park command exits 1 | `parked`, `exited 1` on the record and in the ticket view (`a_failed_park_command_is_recorded_and_the_ticket_parks`) |
| The park command runs past 10 minutes | Its group is killed, `timed out after 10 minutes`, `parked` (`a_park_command_past_the_limit_is_killed_and_the_park_completes`) |
| The runner restarts while the park command runs | Recorded lost and never started again; one whose group still runs is waited for, then adopted and killed at the limit (`a_park_command_lost_with_the_runner_is_recorded_and_not_started_again`, `a_lost_park_command_still_running_is_waited_for_then_killed_at_the_limit`) |
| `worktrees --migrate` while the park command runs | The ticket is skipped as running; once the command ends its tree moves (`a_tree_move_skips_a_ticket_whose_park_command_runs`) |
| `dispatch close` with an `[after] close` | Comes back `closing` with nothing started; the runner's pass starts it, the trees stay until it exits, then `closed` and removed (`a_hand_close_leaves_its_command_to_the_runner_and_keeps_the_trees_until_it_ends`) |
| The close command exits 3 | `closed`, the trees removed, `exited 3` recorded (`a_failed_close_command_is_recorded_and_the_close_completes`) |
| A close of a ticket with no tree | The command runs in its log directory, `DISPATCH_TREE` and `DISPATCH_WORKTREES` empty (`a_close_with_no_tree_runs_its_command_in_its_log_directory_with_empty_paths`) |
| A pipeline that works in place | Both commands run in the root (`an_in_place_pipeline_runs_its_commands_in_the_root`) |
| The pull request merges at the last stage, with an `[after] close` | `closing` with `every stage is done`, the `merge` decision answered `merged` by `dispatch`; the command starts once, the tree stays until it exits, then `closed` and removed (`a_merge_close_runs_its_command_once_and_keeps_the_tree_until_it_ends`) |
| A command gate fails past `max_reruns`, with an `[after] park` | No `rerun` question; `parking` with the `max_reruns` reason, the command starts once, then `parked` (`a_checks_failure_past_max_reruns_runs_the_park_command_once`) |
| A supervisor's `dispatch park` with an `[after] park` | `parking` by `supervisor` with nothing started; the runner's pass starts the command once, then `parked`, still by `supervisor` (`a_supervisors_park_runs_the_park_command_once`) |
| A supervisor's `dispatch close` with an `[after] close` | `closing` by `supervisor` with nothing started; the runner's pass starts the command once, the trees stay until it exits, then `closed` and removed (`a_supervisors_close_runs_the_close_command_once_and_keeps_the_trees_until_it_ends`) |
| A restart that applies, and one that is held | Straight through runs no park command; held, `parking` until the command exits with the holds kept and a second restart refused (`a_restart_straight_through_runs_no_park_command`, `a_held_restart_runs_its_park_command_and_keeps_its_holds`) |
| A ticket parks after a runner restart lost its deploy, whose group still runs | `parking` with `my-dev` held until the group empties, and nothing is ever signalled; a restart while parking keeps waiting (`parking_after_a_restart_waits_for_a_lost_deploy_and_never_signals_it`, `a_restart_while_parking_on_a_deploy_keeps_waiting`) |
| The lost deploy still runs at the stop limit | One `stuck` question; `wait` gives it another limit, `released` ends the wait, and still nothing is signalled; a group that empties withdraws the question (`a_lost_deploy_still_running_at_the_stop_limit_asks_stuck`, `a_lost_deploy_that_exits_withdraws_its_stuck`) |
| `rerun`, a park or a close at the "it may have run" question while the lost deploy still runs | No second deploy, no park and no close until the group empties: the trees, the secrets and the hold stay (`a_failed_lost_deploy_still_running_holds_the_park_and_the_rerun`, `a_close_at_the_rerun_question_waits_for_a_lost_deploy_still_running`, `a_close_from_parked_waits_for_a_lost_deploy_still_running`) |
| A stage in `lane:<x>` for a ticket without that lane chosen | No context and skipped; an `each` stage with nothing chosen still parks (`a_lane_context_skips_unchosen_lanes_but_each_still_parks_with_none`) |
| A second ticket reaches `deploy` while the first holds `my-dev` | It waits with no attempt, no question and no slot, and `status` says `waiting for my-dev, held by <id> (#n) from deploy`; when the first answers `tried`, its service is stopped and removed, the hold released, and the second deploys (`a_second_ticket_waits_for_the_resource_without_a_question_or_a_slot_then_takes_it_when_tried_ends`) |
| `implement` holds `my-dev` in a run of its own and a second ticket reaches it | The second waits at `implement` with no attempt, no question, no bring-up and no slot, reading `held by <id> (#42) from implement`; the first lets go when both lanes finish, and waits at `deploy` while the second implements, its implement attempts untouched; it deploys once the second finishes (`a_second_ticket_waits_at_implement_and_the_first_waits_again_at_deploy`) |
| A ticket parks while its implementers run, then resumes | The hold goes with the park; the resume retakes it at `implement` and reruns each lane, nothing earlier cancelled (`parking_at_implement_lets_go_and_a_resume_asks_rerun_there`) |
| The base moves while a ticket waits at `implement` | Nothing is rebased or asked while it waits; once it holds `my-dev` the lane is brought up before the implementers launch and the prompt says the base moved; a conflict is asked only then; `try` later does not rebase (`implement_brings_its_lanes_up_once_it_holds_the_stack`, `a_conflict_at_implement_is_asked_only_once_the_stack_is_held`) |
| A human gate holding `my-dev` after `deploy` answered `rerun` | The ticket is back at `implement` still holding `my-dev`, its hold now read as `from implement`, and lets go when it leaves (`a_send_back_into_implement_keeps_the_hold_and_names_implement`) |
| A ticket's copy holds `my-dev` at a code review stage | The ticket runs on; a `take` or a `dispatch restart` onto that file is refused (`a_review_stage_holding_a_resource_runs_on_in_a_ticket_already_taken`) |
| A two-run ticket parked at `tried` is resumed | It goes back to `deploy`, not `implement`; `implement` and `look` stand (`a_resume_at_tried_goes_back_to_deploy_not_implement`) |
| The implement operator names its own `--allowedTools` | They go on the launch ahead of the write rule for its notes (`the_implementers_own_allowed_tools_go_beside_its_write_rule`) |
| A park or a close while a service runs that survives its first kill and then leaves its port taken | The hold is kept until the session is gone and the port binds again; the session is removed before `parked` or `closed` (`parking_and_closing_release_the_hold_after_the_service_is_gone`) |
| A `refresh` question at the stage after `tried` | The service still stops and the hold goes, so another ticket takes it (`a_refresh_question_after_tried_does_not_keep_the_hold`) |
| A stage names a lane in `needs` | The ticket parks: the in-place hold is not built (`a_stage_needing_a_lane_parks_as_not_built`) |
| The runner restarts while a ticket holds `my-dev` | The hold is read back from the record and the other ticket still waits (`a_hold_survives_a_runner_restart`) |
| `slots = 1` with a ticket holding `my-dev` at `tried` | Another ticket's tester does not start; `status` counts one running (`a_ticket_holding_a_resource_costs_a_slot_and_status_agrees`) |
| `try` begins with the frontend chosen | Its `before` runs in the frontend tree; after exit 0 a service session on the first free port, launched as `$SHELL -lc 'exec "$@"' dispatch-service env BROWSER=none PORT=3100 npm start` in that tree; no tester until it answers; the tester is told the URL (`services_start_after_before_on_a_free_port_and_the_tester_is_told_the_url`) |
| A backend-only ticket at `try` | The frontend, not chosen, is detached at its base and served once from its own tree; the tester is given its URL (`a_lane_not_chosen_is_served_from_its_own_tree_and_the_tester_is_given_its_url`, `an_unchosen_repo_lane_is_detached_at_its_base_and_keeps_its_branch`) |
| A backend-only ticket at `try` whose frontend is a path in the tree | Nothing is served and the tester reads `not served (no frontend lane)` (`a_repo_less_lane_not_chosen_is_not_served_and_reads_so`) |
| A frontend-only ticket of three lanes, the frontend naming the backend and the backend the worker | Each is served once from its own tree, worker, backend, frontend; the frontend's launch carries `PROXY=<the backend's url>` (`a_frontend_only_ticket_reaches_the_backend_by_its_address`) |
| A lane chosen while detached; a lane git will not detach or check out | It is checked out on its branch; the ticket parks with git's message (`a_lane_chosen_while_detached_is_checked_out_on_its_branch_again`, `a_lane_git_will_not_detach_or_check_out_parks_the_ticket_with_gits_message`) |
| A served lane not chosen, with a `setup` | It runs once in the lane's tree before its `before`; a failure parks with the setup's reason and nothing is served (`a_served_unchosen_lane_runs_its_setup_before_its_before_once`, `a_served_unchosen_lane_whose_setup_fails_parks_the_ticket_with_the_setup_reason`) |
| A lane whose `base` is a commit | It is cut from the bare sha, never `origin/<sha>`; a sha the clone cannot read after the fetch parks naming it (`a_commit_pin_is_cut_from_the_sha_and_never_as_remote_slash_sha`, `an_unreadable_pin_parks_naming_it`) |
| A restart of a ticket with a detached lane; one across the `lanes` gate | The detached lane is not a reset target; across the gate every lane is checked out on its branch first and detached again once the lanes are chosen (`a_ticket_with_a_detached_unchosen_lane_can_be_restarted_to_an_earlier_stage`, `a_restart_across_the_lanes_gate_attaches_every_detached_lane_before_they_are_chosen_again`) |
| The first port is taken; every port is taken | The next port is used; with none free, a `service` question (`retry`, `park`) and nothing launched (`a_busy_port_is_skipped_and_no_free_port_is_a_question`) |
| The `before` exits 1 | A `service` question before any tester; `retry` makes record 2, whose `before` runs under its own key (`a_before_that_fails_is_a_question_before_the_tester_and_retry_runs_it_again`) |
| Two served lanes fail, one's port still taken when `retry` is answered | The confirmed one starts again; the other stays failed with its session, is stopped on, and is asked about once its port binds; never two records of it alive (`a_retry_leaves_a_failed_service_whose_stop_is_not_confirmed_to_its_stop`) |
| A park or a close while a `before` runs | It is waited for, never killed; `parking` or `closing` until it exits (`parking_and_closing_wait_for_a_running_before`) |
| A park whose service's port stays taken | No question before two minutes; then one `stuck` question naming the port and `lsof -i :3100`, pending in the view and kept by parking; `wait` is acted on and asks again after another limit; `released` removes the session, writes what was released, and parks with no hold (`a_park_held_by_a_busy_port_asks_stuck_and_released_parks_it`) |
| A `stuck` question asked while active, then the ticket parks | The intent to park withdraws it; a new one is asked while parking (`a_park_withdraws_a_stuck_question_asked_while_active_and_asks_afresh`) |
| A close whose `before` never exits | A `stuck` question answerable while the ticket reads `closing`; `released` kills the `before` and the ticket closes (`a_close_held_by_a_hung_before_asks_stuck_and_can_be_answered_while_closing`) |
| After `tried` the service's port stays taken | The hold stays and nothing of the next stage starts until `released`; then the other ticket takes it (`a_leaving_stop_past_the_limit_keeps_the_hold_until_answered`) |
| A `stuck` question is asked, then the port frees on its own, while active or parking | The question is cancelled with the stop; nothing is left pending, and a parking ticket parks (`a_stop_that_ends_on_its_own_after_stuck_withdraws_the_question`) |
| The runner stops between saving a service `starting` and writing its request | The launch is sent once on the next pass (`a_service_saved_but_never_sent_is_sent_once`) |
| The service never answers within `ready.within_secs` | Its session is killed and removed, then a `service` question; `retry` starts afresh (`a_probe_that_never_answers_is_a_question_and_the_service_is_stopped`) |
| `tried` answered, or parked | The service is killed, its port read free, its session removed, the hold released (`services_stop_when_tried_ends_and_on_park`) |
| `tried` answered `rerun` with a note | `tried` offered `done`, `rerun` and `park` and showed the notes' first line; the service is stopped and removed, record 2 runs `before` again and launches, the tester runs again only once it answers, with the note and attempt 1's notes path in its prompt; attempt 1's notes stay; nothing is deployed again; `my-dev` is held throughout; `tried` asks again (`a_tried_rerun_runs_the_tester_again_with_services_restarted_and_keeps_the_hold`) |
| The runner restarts while a `tried` rerun stops the service | One more service launch and one more tester, never two (`a_tried_rerun_cut_off_by_a_runner_restart_launches_once`) |
| A second ticket waits for `my-dev` while the first's `tried` is answered `rerun` | It waits through the rerun and takes `my-dev` only once `tried` is answered `done` (`a_ticket_queued_for_the_stack_waits_through_a_tried_rerun`) |
| A `tried` rerun whose service's port stays taken | One `stuck` question after the stop limit; no tester and no second record until it is answered (`a_tried_rerun_restart_past_the_stop_limit_asks_stuck`) |
| The reply to a service's `session.new` is lost | Recovery finds the session; it is on the record and the process list; nothing launches twice (`a_lost_service_reply_is_found_again_not_started_twice`) |

A human gate's answer and note are prompt variables, and a human gate
can carry its own question:

| Case | Expected |
|---|---|
| A `decisions` gate with a `question` between `lanes` and `plan`, answered `proceed` with a note | The question is the gate's own, with `{inputs.notes}` filled; the note, braces and all, is in the planner's prompt, its guidance and the review's first template (`a_human_gates_note_reaches_the_planner_and_the_review`) |
| The gate answered with no note; a decision never asked | Both render empty, nothing is left as written; a gate with no `question` asks the default (`a_gate_answered_without_a_note_renders_empty_and_asks_the_default`) |
| `dispatch restart <ticket> decisions` at the gate, then past it | The answered or pending decision is cancelled and the gate asks again from the live file; the next planner reads the newest note (`a_restart_at_the_gate_asks_again_and_the_plan_reads_the_new_note`) |
| A supervisor answers the gate | Refused unless its `decides` names `decisions`, then answered (`a_supervisor_answers_the_gate_only_when_it_decides_it`) |

`dispatch check` changes nothing and reports what a take would refuse:

| Case | Expected |
|---|---|
| A file with an unknown policy operator, stored under another project's name, and a key the parser drops | Exit 1; both errors and the warning listed, `2 errors, 1 warning`; the data directory unchanged (`a_broken_file_lists_every_problem_and_exits_one_changing_nothing`) |
| Two independent mistakes | Both reported; `parse` still reports the first (`check_reports_independent_mistakes_that_parse_stops_at_the_first_of`) |
| A stage that fails, or a stage name repeated | Reported once; the stages after it are not blamed for what it writes (`a_failed_or_repeated_stage_is_reported_once_and_not_again_by_later_stages`) |
| Every file in `pipelines/examples/` | No error and no warning (`every_example_in_pipelines_examples_checks_clean`) |
| A pipeline naming `dev` on an agent stage and `prod` on a command gate, the runner granted `dev` | One warning for `prod` with `switchboard-env grant --runner prod`, none for `dev`, no error (`a_set_the_runner_is_not_granted_is_one_warning_naming_the_grant`) |
| The runner's grants cannot be read | One warning saying the sets were not checked (same test, `the_runners_grants_are_read_or_the_reason_is_given`) |
| A pipeline naming no sets | Nothing asked, nothing added (`a_pipeline_naming_no_sets_asks_nothing`) |

A ticket typed in (`dispatch take <project> --title ...` on a manual
pipeline, see "Tickets typed in"):

| Case | Expected |
|---|---|
| A take with `--key ABC-123 --lane repo` | The record has `number: null`, the key, the key as identity and a `lane:repo` label; the pipeline copy and the queue entry are written; nothing is asked of Switchboard (`a_manual_take_writes_the_ticket_with_its_key_and_no_switchboard`) |
| The same key taken again | Refused while the first is open, taken once it is closed (same test) |
| A take with no key on a `{key}` template | Its identity is its ticket id and its branch `dispatch/manual-<id>` (`a_keyless_manual_take_is_known_by_its_own_id_in_its_branch`) |

Then, in order: `implement` with its command gate bound to a commit,
tested with one lane committing after another lane's checks finished;
`ready` and `merge` from GitHub and the human gate-only stage (built,
as above; a moved head is not yet voided); the code review stage
(`docs/review-stage-plan.md`); the queue and slots; the Orchard
pipeline with the deploy gate and the persisted `my-dev` hold (built,
as above; a head that moves after `tried` is not voided); the PTA
pipeline with its in-place hold; budget reporting; the `recommend`
dial.

## Design choices

1. **Dispatch is a separate process over a control socket**, not a
   library user of the switchboard crate and not a thread inside the
   app. Reason: one owner of each data directory and the window; the
   deterministic core makes the socket cheap.
2. **Pipelines are TOML in Dispatch's data directory**, one per
   project, never in the repository. Reason: the hard rule about
   dot-directories, and the config-editor precedent for the one
   exception.
3. **Three gate kinds** (command, external, human) plus the default
   output gate, and no step language.
4. **Fresh session per attempt, attempt-scoped files as the memory.**
   Costs more than continuing one session. Reason: each stage reads
   what is on disk, and a stale file can never pass a new gate.
5. **A reviewer operator is a full workflow definition**, installed
   into Switchboard under a `Dispatch: ` prefix on load. The planner
   is always Claude Code, because the workflow clones its transcript.
6. **The owner's objection is `revise` on `finalize`.** The workflow
   loops planner and reviewer; the human's interception point is the
   `finalize` decision, which shows the rounds. Answering it `revise`
   with a note (or `--file`) makes Dispatch write the note as the next
   round's feedback file beside the reviewed copy, headed `# The
   owner's objection`, record the round on the attempt's `revisions`,
   and send `workflow.object {run, round, text}`. The planner answers
   it, the reviewer re-reads the response, and `finalize` is asked
   again when the run converges or caps. A refusal removes the file and
   the revision, and the next pass asks `finalize` afresh; a lost reply,
   or the port's "the app did not answer in time" (the app still has
   the request), keeps both and is a `lost-send` question. A second
   `revise` of a round no send opened replaces its file and revision,
   so the round names who answered last. Plan rounds are listed
   from the directory, so a round from the app's notes box, which
   writes no file, leaves a gap rather than hiding the rounds after
   it.
7. **Confirmation gates have no dial.** Merge, publish and tried are
   verified where a provider can say so and otherwise answered by you.
8. **One workspace per project, not per ticket.** Reason: working sets
   only pin their own workspace, and one view of the queue is worth
   more than tickets hidden from each other, which was never a real
   boundary anyway.
9. **The queue is a Dispatch record edited by command**; the working
   set is a view of it. A Switchboard ticket card is later work.
10. **Dispatch owns the deploy**, as a command gate that links the
    environment right before deploying; agents are told not to, and
    that telling is advisory.
11. **Holds are per-record and never released on restart.** Manual
    deploys are outside them.
12. **Budgets report and block the next launch**; they never stop a
    running agent.
13. **`recommend` is named but not designed.**
14. **Correlation is an operation id stored on Switchboard's records
    and in an append-only operations log**, not a tag in notes.
    Reason: notes are editable, the review run makes sessions of its
    own, and a record can be removed in the window; the log is what
    makes "absent means never ran" true rather than assumed.
15. **Ordinary stage operators are Claude Code only.** Reason: its
    Stop hook is the one completion signal that means finished; idle
    is not.
16. **A review runs on a copy of the reviewed artifact.** Reason: the
    original stays auditable and the round files land in the review's
    own directory.
17. **Evidence carries the heads it depends on**, and a moved head
    voids everything after the earliest affected stage rather than
    only repeating `pr-checks`.
18. **Release is a sequence** that stops writers and confirms them
    gone; a hold that cannot be safely released stays held.
19. **Per-lane results bind to their own lane's head**, joined
    results to all; a moved head parks the ticket and the rerun is
    authorised by one decision.
20. **Servers an agent needs are started by Dispatch** through the
    port, never by the agent in its shell.
21. **Manifests are parsed by Dispatch**, fail closed, and their files
    are copied out before the checkout moves.
22. **A service is started only for a lane that was cut**, on a port
    Dispatch allocated and tested, and counts as up only when its
    readiness probe answers.
23. **A lane runs the project's own `.githooks`.** When a clone's
    checkout has a `.githooks` directory and the clone has no
    `core.hooksPath` of its own, Dispatch stores
    `core.hooksPath=.githooks` in it, after the clone and never on the
    clone's command line, so nothing from the fetched tree runs while
    cloning. The setting is per clone, so every lane worktree reads it,
    and relative, so each lane runs its own checked-out hooks; a PR
    lane runs whatever `.githooks` its branch carries, which the
    pipeline builds and tests anyway. A clone made earlier is repaired
    the next time a ticket or lane on it goes through `prepare`. The
    agent's and the owner's commits run the hooks, and a failing hook
    blocks them. Dispatch's own git calls (worktree adds, checkouts,
    rebases, ref moves, pushes) pass `-c core.hooksPath` to a missing
    directory and run none. The supervisor's default clone gets the
    setting; a custom `setup` is the owner's own and does not.
    Evidence: `spikes/25-hooks-path`.
