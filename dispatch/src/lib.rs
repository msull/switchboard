//! Dispatch: tickets (a GitHub issue, a task line) driven through a
//! per-project pipeline of stages on top of Switchboard, which it talks to
//! only over the control port. Tickets are data, sessions are a cache:
//! every request to Switchboard is written to the ticket's ledger before
//! it is sent, so a restart can find what was already made.
//!
//! Layering:
//! - `pipeline`: the TOML file, parsed and validated; pure.
//! - `check`: `dispatch check`, one pipeline file checked as a take
//!   would check it, with every problem listed.
//! - `ticket`: the records (ticket, attempt, decision, ledger); pure.
//! - `history`: which commits a code review's fix rounds fold into, as
//!   plans; pure.
//! - `store`: the data directory, atomic writes, the writer lock; the
//!   one ticket write, which logs its events first.
//! - `events`: what a ticket write changed, as events (pure), and the
//!   log file they are appended to, read and waited on.
//! - `health`: the runner's call counters and `runner.json`, beside
//!   `store`, and the check of both sockets.
//! - `report`: how a ticket went, from its record and round files;
//!   pure.
//! - `usage`: tokens by model and time in turns, counted from the
//!   transcripts its sessions wrote and cached beside the ticket.
//! - `port`, `git`, `github`, `bitbucket`: the outside world behind
//!   traits with fakes.
//! - `clone`: a repository's first clone, run off the pass: its job
//!   directory, read by `git`, `health` and the ticket views.
//! - `template`: prompt fields filled from a map; pure.
//! - `scheduler`: one step of one ticket; decides from a probe of the
//!   world, then acts through the traits.
//! - `review`: the code review stage's rounds, stepped by the scheduler.
//! - `pictures`: evidence at a human gate, and which pictures show the
//!   content being tried; called by the scheduler and `review`.
//! - `restart`: a ticket put at a stage under a fresh copy of the live
//!   pipeline, applied by the park sequence.
//! - `services`: a stage's resource holds and served lanes, stepped by
//!   the scheduler.
//! - `recover`: the ledger reconciled against Switchboard at start.
//! - `view`: the queue's working set, redrawn whole.
//! - `supervisor`: a project's supervisor session: its seed, its flags,
//!   which commands it may run, and the runner's making and replacing of
//!   it.
//! - `subscribe`: the tickets a supervisor follows, and the runner's
//!   delivery of their events into its pane.
//! - `brief`: a project's brief and a ticket's report, built from the
//!   records, for the command line and the port alike.
//! - `serve`: Dispatch's own port, tickets as views and the commands.

// Tests assert emptiness with `assert!` throughout; the rest of the
// crate is held to the lint.
#![cfg_attr(test, allow(clippy::assert_is_empty))]

pub mod after;
pub mod base;
pub mod bitbucket;
pub mod branch;
pub mod brief;
pub mod check;
mod child;
pub mod clone;
mod confine;
pub mod events;
pub mod git;
pub mod github;
pub mod health;
pub mod history;
mod pictures;
pub mod pipeline;
pub mod port;
pub mod recover;
pub mod report;
pub mod restart;
pub mod review;
pub mod runner_cmd;
pub mod scheduler;
pub mod scope;
pub mod serve;
pub mod services;
pub mod store;
pub mod subscribe;
pub mod supervisor;
pub mod template;
pub mod ticket;
pub mod usage;
pub mod view;

/// The app version this binary was built from, stamped by `build.rs`
/// from the app's `Cargo.toml`.
pub const VERSION: &str = env!("SWITCHBOARD_VERSION");

/// This process's build: `VERSION` and its executable as `stat` shows
/// it now. A runner reads it once at its start, since after an update
/// the path names the new file. Blank but for the version when the
/// executable cannot be read.
#[must_use]
pub fn own_build() -> dispatch_control::BuildId {
    std::env::current_exe()
        .ok()
        .and_then(|exe| dispatch_control::BuildId::of_exe(&exe, VERSION))
        .unwrap_or_else(|| dispatch_control::BuildId {
            version: VERSION.to_owned(),
            ..dispatch_control::BuildId::default()
        })
}

/// Milliseconds since the epoch, the one time format the records use.
#[must_use]
pub fn epoch_ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A command that makes no sense for what it names: `main` prints the
/// message alone, not the usage, and exits 64 as for a command line it
/// cannot read.
#[derive(Debug)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

/// The first line of the feedback file Dispatch writes for the owner's
/// objection to a finished plan review: for the agents and for anyone
/// reading the file. Who wrote a round is read off the attempt's
/// `revisions`, never off this line.
pub const OWNER_ROUND_HEADING: &str = "# The owner's objection";

/// Whether `answer` to decision `name` is refused without a note: the
/// note is what the answer sends on.
#[must_use]
pub fn needs_note(name: &str, answer: &str) -> bool {
    matches!((name, answer), ("finalize", "revise"))
}

/// What becomes of a note given with an answer, by the arm of the
/// runner's answer loop that acts on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteUse {
    /// The answer's own action carries the note to an agent: a revision,
    /// a rerun or send-back, a review's fix pass.
    Read,
    /// The answer moves the ticket on and its action reads no note; the
    /// note goes forward to the stages after the gate, if any reads it.
    Forward,
    /// The answer reads the pull request or the base again; a rebaser
    /// reads the note, if what follows starts one on a conflict.
    Rebase,
    /// The ticket parks; no agent reads the note.
    Park,
    /// Nothing reads the note.
    Unread,
}

/// What becomes of a note given with `answer` to decision `name`. The
/// arms follow `act_on_answers` in the scheduler, in its order, since
/// that is where a note is read; a new answer there needs a line here.
/// `accept` at a review question is `Unread`: it closes the round's
/// points and starts no fix pass, so a note on it would have no reader.
#[must_use]
#[allow(clippy::match_same_arms)] // the loop's order, arm for arm
pub fn note_use(name: &str, answer: &str) -> NoteUse {
    use NoteUse::{Forward, Park, Read, Rebase, Unread};
    match (name, answer) {
        ("lanes", _)
        | ("rerun", "check" | "keep" | "accept")
        | ("pr" | crate::base::BASE, "recheck")
        | ("review-code" | "review-cap" | dispatch_control::RESOLUTION, "accept") => Unread,
        // `refresh`, and a merge decision under whatever name the
        // pipeline gives it.
        (_, "recheck") => Rebase,
        ("finalize", "finalize") | ("paused", "continue") => Forward,
        ("finalize", "revise") => Read,
        ("review-code" | "review-cap" | dispatch_control::RESOLUTION, "fix" | "more") => Read,
        ("message", "accept" | "rewrite") => Unread,
        (_, "proceed" | "done") => Forward,
        (_, "rerun") => Read,
        (_, "park") => Park,
        _ => Unread,
    }
}

/// The command line's usage, printed on a usage error (exit 64).
pub const USAGE: &str = "usage:
  dispatch take <project> <issue-number>   make a ticket from an issue and queue it
  dispatch take <project> pr <lane>/<n>... a ticket from someone's pull requests, one per lane,
                                           on <project>.pr.toml; the lane may be left off with one lane
  dispatch take <project> --title <text> (--body <text> | --body-file <path>) [--key <id>] [--lane <name>]...
                                           a ticket typed in, for a pipeline with [source] kind = \"manual\";
                                           --key names its branch through {key}, --lane hints its lanes
                                           either form takes --base <branch> | <lane>=<branch> | commit:<sha>
                                           | <lane>=commit:<sha> | pr <lane>/<n>, repeated: a base of its own
  dispatch run [--once]                    drive every ticket (once, or until stopped)
  dispatch runner stop|start|restart       stop or start the runner the app runs; restart waits for the new pid
  dispatch decide <ticket> <decision> <answer> [--note <text> | --file <path>]
                                           on a review's fix, the note is the fix pass's scope:
                                           fix --note \"take points 1 and 3; skip the rest\"
  dispatch decisions                       what waits on you
  dispatch status                          every ticket, its stage and state
  dispatch check <project|file>            list every problem in a pipeline file (exit 1 on an error)
  dispatch queue <project> [<ticket>...]   show, or reorder, a project's queue
  dispatch park <ticket> [--reason <text>]  a ticket's work stopped, its questions withdrawn; resume brings it back
  dispatch resume <ticket> [--no-rerun]    a parked ticket back to active; what the park cancelled runs again
  dispatch close <ticket> [--reason <text>] [--drop-evidence] [--allow-untracked]
                                           a ticket closed, its trees removed (its branches are kept; close lists them);
                                           --drop-evidence removes its evidence now rather than days after;
                                           --allow-untracked (the owner's) copies untracked files aside and removes the trees
  dispatch restart <ticket> [<stage>] [--keep | --discard] [--dry-run] [--note <text> | --file <path>]
                                           a ticket at its stage, or an earlier one, under the live pipeline; at an
                                           earlier stage --keep builds on the branches as they are and runs every later
                                           stage again, --discard puts the branches back and discards the later work (one
                                           is needed when there is work to lose); --dry-run shows what each would do; a
                                           note goes to the stage's next agent, which runs without asking
  dispatch worktrees [<path>] [--migrate]  where tickets' trees go (default ~/.dispatch/worktrees);
                                           with a path, set it; --migrate moves idle tickets' trees there

Supervising (see docs/dispatch-agent-guide.md):
  dispatch brief <project>                 the project at a glance: tickets, what waits, recent events, the hand-off
  dispatch supervisor <project> [--fresh [--setup] | --resume | --kill [--reason <text>]]
                                           the project's supervisor session: show it, start a new one,
                                           resume it, or kill it
  dispatch events [--since <seq>] [--follow [--timeout <secs>]] [--ticket <id>]... [--project <name>] [--json]
                                           what happened, from the event log; with --timeout, exit 0
                                           once something printed, 2 when nothing came
  dispatch wait <ticket> [--for decision|stage|pr|closed|move|any] [--since <seq>] [--timeout <secs>] [--json]
                                           block until it happens: exit 0 matched,
                                           2 timed out, 3 the ticket parked or closed
  dispatch subscribe <ticket> [--for move] [--since <seq>]
                                           the runner types the ticket's moves into the supervisor's pane
                                           once it is idle; from the log's tail unless --since
  dispatch unsubscribe <ticket>            stop that
  dispatch subscriptions <project>         each subscription, what it has not delivered, and why it waits
  dispatch show <ticket> [--json]          one ticket: stage, lanes, attempts, decisions, files
  dispatch evidence <ticket> [<stage>]     the files each attempt kept in its evidence directory
  dispatch evidence add <ticket> [--lane <name>] <file>...
                                           copy files into the open human gate's evidence directory
  dispatch report <ticket> [--refresh] [--json]
                                           how a ticket went, tokens by model included;
                                           --refresh asks Switchboard for transcripts not yet recorded
  dispatch report --project <name> [--since YYYY-MM-DD] [--refresh] [--json]
  dispatch tail <ticket> [--lines N]       what its running agents' panes show
  dispatch health [--timeout <secs>] [--stale <secs>] [--verbose] [--json]
                                           is the runner alive and getting on (exit 1 if not);
                                           repeated failures folded; --verbose lists each

Data: $DISPATCH_DATA_DIR (default ~/Library/Application Support/Dispatch).
Switchboard: $SWITCHBOARD_DATA_DIR/control.sock (default Switchboard's).
While `run` is up it serves the same commands on <data>/dispatch.sock.";

#[cfg(test)]
mod tests {
    /// The agent guide is the CLI's contract: every verb the usage
    /// lists is in it.
    #[test]
    fn every_verb_in_the_usage_is_in_the_agent_guide() {
        let guide = include_str!("../../docs/dispatch-agent-guide.md");
        let verbs: Vec<&str> = super::USAGE
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("dispatch "))
            .filter_map(|rest| rest.split_whitespace().next())
            .collect();
        assert!(verbs.len() >= 16, "{verbs:?}");
        for verb in verbs {
            assert!(
                guide.contains(&format!("dispatch {verb}")),
                "the guide never names `dispatch {verb}`"
            );
        }
    }

    /// Every option list Dispatch builds, each answer classified: a new
    /// answer, or a new list, shows here as a row to decide.
    #[test]
    fn every_answer_dispatch_offers_has_a_note_use() {
        use super::NoteUse::{Forward, Park, Read, Rebase, Unread};
        use super::note_use;
        let table: &[(&str, &[(&str, super::NoteUse)])] = &[
            (
                "finalize",
                &[("finalize", Forward), ("revise", Read), ("park", Park)],
            ),
            ("paused", &[("continue", Forward), ("park", Park)]),
            (
                "rerun",
                &[
                    ("rerun", Read),
                    ("check", Unread),
                    ("keep", Unread),
                    ("accept", Unread),
                    ("park", Park),
                ],
            ),
            ("pr", &[("recheck", Unread), ("park", Park)]),
            ("refresh", &[("recheck", Rebase), ("park", Park)]),
            ("merge", &[("recheck", Rebase), ("park", Park)]),
            ("landed", &[("recheck", Rebase), ("park", Park)]),
            (
                "base",
                &[
                    ("move", Unread),
                    ("keep", Unread),
                    ("recheck", Unread),
                    ("park", Park),
                ],
            ),
            (
                "branch",
                &[("reuse", Unread), ("fresh", Unread), ("park", Park)],
            ),
            ("lanes", &[("web, api", Unread), ("park", Unread)]),
            (
                "review-cap",
                &[("accept", Unread), ("more", Read), ("park", Park)],
            ),
            (
                "review-code",
                &[("fix", Read), ("accept", Unread), ("park", Park)],
            ),
            (
                "resolution",
                &[("fix", Read), ("accept", Unread), ("park", Park)],
            ),
            (
                "message",
                &[("rewrite", Unread), ("accept", Unread), ("park", Park)],
            ),
            ("lost-send", &[("rerun", Read), ("park", Park)]),
            ("stuck", &[("wait", Unread), ("released", Unread)]),
            ("service", &[("retry", Unread), ("park", Park)]),
            ("relaunch", &[("relaunch", Unread), ("park", Park)]),
            (
                "deploy-ok",
                &[
                    ("proceed", Forward),
                    ("rerun", Read),
                    ("park", Park),
                    ("relaunch", Unread),
                ],
            ),
            (
                "tried",
                &[("done", Forward), ("rerun", Read), ("park", Park)],
            ),
        ];
        for (name, answers) in table {
            for (answer, want) in *answers {
                assert_eq!(note_use(name, answer), *want, "{name} {answer}");
            }
        }
    }
}
