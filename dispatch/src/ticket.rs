//! The records: a ticket with its lanes, attempts, decisions and ledger,
//! and the per-project state (the workspace and set in Switchboard, the
//! queue). Plain data; the scheduler changes it, the store writes it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use switchboard_control::{Body, Class, Reply};

use crate::events::short;
use crate::history::Commits;

/// The prefix of a manual ticket's label for each `take --lane`: the
/// lanes it names, which the `lanes` decision takes as hints.
pub const MANUAL_LANE_LABEL: &str = "lane:";

/// Where a ticket came from, as it was when taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSnapshot {
    /// `github`, `task-file` or `manual`.
    pub kind: String,
    /// `<repo>#<number>` for GitHub; a hash of the line for a task file.
    /// A ticket is taken once per identity in a project; another
    /// project on the same repository may take it too.
    pub identity: String,
    pub number: Option<u64>,
    pub title: String,
    pub body: String,
    pub url: Option<String>,
    pub labels: Vec<String>,
    pub taken_at_ms: u64,
    /// For a ticket taken from someone else's work: the pull requests,
    /// one per lane. Empty for an issue.
    #[serde(default)]
    pub pull_requests: Vec<PullRequestSource>,
    /// Who took it: `supervisor`, or `None` for the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_by: Option<String>,
    /// The tracker's key for a manual ticket (`ABC-123`), as `--key`
    /// gave it; `None` for a manual ticket taken without one and for
    /// every other source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl SourceSnapshot {
    /// Whether the ticket reviews pull requests rather than doing work
    /// of its own: its lanes are their branches and nothing pushes.
    #[must_use]
    pub fn is_pull_request(&self) -> bool {
        !self.pull_requests.is_empty()
    }

    /// Whether the ticket was typed in with `take --title`, not read
    /// from a tracker.
    #[must_use]
    pub fn is_manual(&self) -> bool {
        self.kind == "manual"
    }

    /// What names a manual ticket: the key it was taken with or, without
    /// one, its own id, which take copies into `identity`. `None` for any
    /// other source.
    #[must_use]
    pub fn manual_name(&self) -> Option<&str> {
        self.is_manual()
            .then(|| self.key.as_deref().unwrap_or(&self.identity))
    }

    /// How a listing names the source: `#12` for an issue, for pull
    /// requests `pr <lane>/<n>` joined by `+`, as `take` spells them, so
    /// a PR and an issue with the same number never read alike, and for
    /// a manual ticket its key or, without one, its id.
    #[must_use]
    pub fn label(&self) -> String {
        if self.is_pull_request() {
            let prs: Vec<String> = self
                .pull_requests
                .iter()
                .map(|pr| format!("{}/{}", pr.lane, pr.number))
                .collect();
            format!("pr {}", prs.join("+"))
        } else if self.is_manual() {
            self.manual_name().unwrap_or_default().to_owned()
        } else {
            format!("#{}", self.number.unwrap_or(0))
        }
    }

    /// How prose names the ticket: `#12` for anything with a number, as
    /// a pull request's title and notes always have, and the label for a
    /// manual ticket, which has none.
    #[must_use]
    pub fn reference(&self) -> String {
        if self.is_manual() {
            self.label()
        } else {
            format!("#{}", self.number.unwrap_or(0))
        }
    }
}

/// One pull request a ticket was taken from, in the lane whose
/// repository it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestSource {
    pub lane: String,
    pub provider: String,
    pub repo: String,
    pub number: u64,
    pub url: String,
    /// The PR's own branch.
    pub branch: String,
    /// The branch it goes into.
    #[serde(default)]
    pub base: String,
    /// The remote of Dispatch's clone it is fetched from: the lane's
    /// own, or one of the pipeline's named `remotes` (a mirror).
    #[serde(default)]
    pub remote: String,
    /// The branch the lane checks out: `pr/<n>` from a GitHub pull
    /// ref (so a fork's PR works), the PR's own branch elsewhere.
    #[serde(default)]
    pub local: String,
    /// Its head when taken; never rewritten, the moves since are in
    /// `moves`.
    pub head: String,
    pub title: String,
    /// What the last git fetch of the remote found the branch at, and
    /// nothing else: never a provider's reading.
    #[serde(default)]
    pub seen: Option<HeadReading>,
    /// What the provider last said the head was, for a pull request it
    /// called open. Kept apart from `seen` because on a mirror the
    /// provider's head and the fetched branch need not agree.
    #[serde(default)]
    pub reported: Option<HeadReading>,
    /// Every fast-forward of the lane to a new head, oldest first.
    #[serde(default)]
    pub moves: Vec<HeadMove>,
}

/// A head as read at a moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadReading {
    pub head: String,
    /// When it was read, in milliseconds.
    pub at_ms: u64,
}

/// A pull request's lane fast-forwarded to a new head, before a stage
/// started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadMove {
    /// The stage whose start it came before.
    pub stage: String,
    /// The head before the move.
    pub from: String,
    /// The head after it.
    pub to: String,
    /// When it moved, in milliseconds.
    pub at_ms: u64,
}

impl PullRequestSource {
    /// The head the ticket's lane stands at: the last move's, else the
    /// head when taken.
    #[must_use]
    pub fn ticket_head(&self) -> &str {
        self.moves.last().map_or(&self.head, |m| &m.to)
    }

    /// Whether the last fetch found the branch somewhere other than the
    /// ticket's head. Only `seen` is compared: a provider's head is not
    /// a git head on every provider.
    #[must_use]
    pub fn moved_on(&self) -> bool {
        self.seen
            .as_ref()
            .is_some_and(|s| s.head != self.ticket_head())
    }

    /// The branch the lane is on.
    #[must_use]
    pub fn local(&self) -> &str {
        if self.local.is_empty() {
            &self.branch
        } else {
            &self.local
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneRecord {
    pub name: String,
    pub worktree: PathBuf,
    pub branch: String,
    /// The Switchboard project for this lane, once made.
    pub project: Option<String>,
    /// Whether the issue's work runs here: every lane's tree is cut, the
    /// `lanes` decision says which ones the stages use.
    #[serde(default = "yes")]
    pub chosen: bool,
    /// The lane's setup ran, once, before the first stage that serves
    /// the lane or runs in it.
    #[serde(default)]
    pub setup_done: bool,
    /// The commit the lane was cut from, or the base it was last
    /// brought up to: what a code review diffs against.
    #[serde(default)]
    pub base_sha: Option<String>,
    /// The last time the branch was brought up to a moved base: told
    /// to the next agent, since its plan was written against `from`.
    #[serde(default)]
    pub refreshed: Option<Refreshed>,
    /// The last head a refresh pushed to the lane's branch: what the
    /// remote holds until an attempt records a later head, so the next
    /// refresh's lease is on Dispatch's own push.
    #[serde(default)]
    pub pushed: Option<PushedHead>,
    /// A rebase onto a moved base that stopped on a conflict and has not
    /// been brought up yet: the head that was reviewed, kept while a
    /// rebaser or a hand rebase works, so the bring-up can say what the
    /// resolution changed.
    #[serde(default)]
    pub conflict: Option<RefreshConflict>,
    /// The lane's worktree is removed from its clone: the ticket closed.
    /// The path stays, so a reader can still say where the work was.
    #[serde(default)]
    pub removed: bool,
}

/// A base that moved under a branch, and the branch brought up to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refreshed {
    /// The base the branch sat on; empty when it was not recorded and
    /// could not be read from the branch.
    pub from: String,
    pub to: String,
    /// The branch had commits of its own, so it was rebased rather
    /// than moved: the next code review checks the rebase.
    #[serde(default)]
    pub commits: bool,
    /// The rebaser's notes, when this bring-up followed a rebaser.
    #[serde(default)]
    pub notes: Option<PathBuf>,
    /// When it was recorded: tells a rebaser for an earlier move apart
    /// from one for this move. 0 is a record from before the field, after
    /// which no rebaser's notes are attached.
    #[serde(default)]
    pub at_ms: u64,
    /// The conflict this bring-up resolved, when the branch was rewritten
    /// by a rebaser or by hand after the rebase stopped; `None` for a
    /// clean rebase.
    #[serde(default)]
    pub conflict: Option<RefreshConflict>,
    /// The head the branch was brought up to.
    #[serde(default)]
    pub after: Option<String>,
}

/// A rebase of a lane's branch that stopped on a conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshConflict {
    /// The branch's head when the rebase first stopped: the last head a
    /// review read.
    pub before: String,
    /// The base the branch sat on; empty when it was not recorded.
    pub from: String,
    /// The base it would not rebase onto, the latest one tried.
    pub to: String,
    /// The branch's commits whose replay onto `to` conflicts, oldest
    /// first; empty when they could not be read.
    #[serde(default)]
    pub commits: Vec<String>,
    /// The index of the pipeline stage it was last seen at, and at the
    /// bring-up the stage of the bring-up: what decides whether a code
    /// review still reads it.
    #[serde(default)]
    pub stage: usize,
    /// When the rebase first stopped: only a rebaser started at or after
    /// it worked on this conflict. 0 is a record from before the field.
    #[serde(default)]
    pub at_ms: u64,
}

/// A head pushed to a lane's branch, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushedHead {
    pub head: String,
    pub at_ms: u64,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AttemptKind {
    Agent,
    Workflow,
    GateOnly,
    /// A code review stage's attempt: rounds of reviewers and an
    /// implementer, then the stage's checks.
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum AttemptState {
    /// Requests are going out; nothing observed yet.
    Starting,
    Running,
    Complete,
    Failed {
        reason: String,
    },
    /// Stopped by Dispatch (the ticket parked, a rerun replaced it, or
    /// a later gate sent the work back). Nothing is asked when it stops;
    /// as a context's latest attempt after a resume, it is asked about
    /// again with a `rerun` decision that quotes the reason.
    Cancelled {
        reason: String,
    },
}

/// How an artifact has looked on the last polls; settled after
/// `SETTLE_POLLS` in a row unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settle {
    pub mtime_ms: u64,
    pub len: u64,
    pub polls: u32,
}

/// Polls an artifact must look the same for before it counts as written.
pub const SETTLE_POLLS: u32 = 3;

/// How long an implementer's tree may stay dirty after its response
/// settled while its session still runs: a commit whose pre-commit hook
/// runs the whole test suite takes minutes, and the response can settle
/// before it lands. Five minutes, from the first pass that found the
/// tree dirty.
pub const DIRTY_WAIT_MS: u64 = 300_000;

/// Polls a stopped agent may sit idle at its prompt without its
/// artifact before it counts as finished without it: about thirty
/// seconds at one poll a second. A card that reads anything but idle
/// (background agents still working, a question to the user) starts
/// the count again, and so does a poll while the app holds the stop
/// for the background work or wakeup it listed (`held_until_ms`).
pub const STOP_IDLE_POLLS: u32 = 30;

/// Polls a held stage's session may sit idle at its prompt, after a
/// turn it was seen to start, before its gate is asked with no Stop
/// seen: the same grace as `STOP_IDLE_POLLS`. A Stop asks at once; this
/// covers a turn that ends without one (an interrupt, or hooks off).
pub const HELD_IDLE_POLLS: u32 = STOP_IDLE_POLLS;

/// A held attempt's next `polls_since_stop` after one poll, given the
/// last value `prev`, whether the session was `at_work` (working, or
/// asking to trust the folder) and whether its card was `idle`. `0`
/// until the session has been seen at work, which keeps a fresh pane's
/// idle prompt from counting; then `1` plus the idle polls since it
/// last was at anything but idle. Any other card (still starting, a
/// question) starts the count again.
#[must_use]
pub fn held_polls_after(prev: u32, at_work: bool, idle: bool) -> u32 {
    if at_work {
        1
    } else if prev == 0 {
        0
    } else if idle {
        prev + 1
    } else {
        1
    }
}

/// One run of one stage in one context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub stage: String,
    pub n: u32,
    /// `root`, a lane's name, or `joined`.
    pub context: String,
    pub kind: AttemptKind,
    #[serde(flatten)]
    pub state: AttemptState,
    /// The Switchboard project the attempt ran in.
    pub project: Option<String>,
    pub session: Option<String>,
    pub run: Option<String>,
    /// Artifact name to its path under the ticket directory.
    pub artifacts: BTreeMap<String, PathBuf>,
    pub settle: BTreeMap<String, Settle>,
    /// The Stop the agent reported, once seen.
    pub stop_at_ms: Option<u64>,
    /// Polls in a row the stopped agent has sat idle at its prompt with an
    /// artifact still missing; any other card starts the count again. At
    /// `STOP_IDLE_POLLS` the attempt failed.
    ///
    /// A held stage's attempt counts differently, by `held_polls_after`:
    /// past `HELD_IDLE_POLLS` its gate is asked, and a relaunch sets it
    /// to `0`.
    #[serde(default)]
    pub polls_since_stop: u32,
    /// The head commit of the context's tree when the attempt completed.
    pub head: Option<String>,
    /// The stage's command gate, once the agent stopped and it started.
    #[serde(default)]
    pub gate: Option<GateRun>,
    /// The pull request a `pr-checks` gate is bound to, once looked up.
    #[serde(default)]
    pub pr: Option<PullRequestRecord>,
    /// A code review attempt's rounds, first to last.
    #[serde(default)]
    pub rounds: Vec<ReviewRound>,
    /// A `review-cap` answer of `more`: one review pass past the cap
    /// is allowed.
    #[serde(default)]
    pub extra_pass: bool,
    /// Asking about it again offers `check` too: its last failure was at
    /// the stage's checks, or a restart cancelled it with its checks
    /// started and, for a code review, before its rewrite.
    #[serde(default)]
    pub failed_at_checks: bool,
    /// Its last failure was the rewrite of its commits, with the branch
    /// at the reviewed head, so asking about it again offers `keep` too.
    #[serde(default)]
    pub failed_at_rewrite: bool,
    /// For a code review attempt, the earlier attempt of the same stage
    /// and context it continues: that attempt's last reviewed state, its
    /// settled and open points, are this one's start.
    /// For a plan review rerun, the failed attempt whose revised copy it
    /// copied; it opens with the owner's round from it when the owner
    /// revised that copy, else with the reviewer.
    /// Written when the attempt is made and never changed.
    #[serde(default)]
    pub carried_from: Option<(String, u32)>,
    /// The note the user sent a code review attempt's stage back with,
    /// taken off `Ticket::rework` when the attempt started: the first
    /// fix pass is given it.
    #[serde(default)]
    pub rework: Option<String>,
    /// The history rewrite a code review attempt made as it completed:
    /// written as intent (`after` unset) before git writes anything.
    #[serde(default)]
    pub rewrite: Option<Rewrite>,
    /// When each nudge was sent into the agent's session after it
    /// stopped with a dirty tree, in ms. Pushed before the send, so a
    /// restart never sends one twice.
    #[serde(default)]
    pub nudges: Vec<u64>,
    /// Check groups a previous runner left running for this attempt,
    /// signalled by a later one before the checks ran again or the
    /// attempt was cancelled.
    #[serde(default)]
    pub orphans_killed: Vec<OrphanKill>,
    /// The artifact names that are secret, from the ticket's copy of the
    /// stage when the attempt was made; never changed afterwards, so a
    /// reader knows what never to read without the pipeline.
    #[serde(default)]
    pub secret: BTreeSet<String>,
    /// Each secret artifact whose file was deleted, and why. The path
    /// stays in `artifacts`, so the name is still listed.
    #[serde(default)]
    pub forgotten: BTreeMap<String, Forgotten>,
    /// A plan review's rounds the owner opened with a `revise` answer to
    /// `finalize`, first to last. Pushed before `workflow.object` is
    /// sent and popped when Switchboard refuses it.
    #[serde(default)]
    pub revisions: Vec<Revision>,
    /// A merge watch's hold behind another lane's merge (`merge_after`),
    /// and once released, how its question was asked.
    #[serde(default)]
    pub waits: Option<MergeWait>,
    /// Sessions whose artifact is missing but whose last Stop listed
    /// background work or a wakeup the app still holds them for, keyed
    /// by session id; what `show` says keeps the attempt open. Removed
    /// before each poll reads the session and written back by
    /// `hold_if_held` while the hold lasts.
    #[serde(default)]
    pub held: BTreeMap<String, Held>,
    /// The evidence directory the stage declared, when it keeps one.
    #[serde(default)]
    pub evidence: Option<Evidence>,
    /// A plan review's sessions by role (`reviewer`, `planner`), as its
    /// workflow run named them: the run, not the ticket, holds them, so
    /// a report read offline finds them here.
    #[serde(default)]
    pub run_sessions: BTreeMap<String, RunSession>,
    /// A plan review's "nothing further" line, from the definition it
    /// ran with: a last feedback file opening with it is a converged
    /// round, not one cut short. `None`, as every record written before
    /// it was kept, reads as `NO_FEEDBACK_LINE`.
    #[serde(default)]
    pub no_feedback: Option<String>,
    /// `claude` or `codex`: the kind of operator an agent attempt
    /// launched, so a report tells a Codex agent from a missing Claude
    /// one without the pipeline.
    #[serde(default)]
    pub agent: Option<String>,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
}

/// A plan review's "nothing further" line when the attempt recorded
/// none. Mirrors Switchboard's `NO_FEEDBACK_LINE` (Dispatch does not
/// link the app): a change there is carried over here.
pub const NO_FEEDBACK_LINE: &str = "No further feedback.";

/// What `Ticket::revised_copy` reads beside a plan review's copy, so a
/// caller with no disk can say what is there.
pub trait ReviewFiles {
    /// The file's text, lossily decoded; `None` when it cannot be read.
    /// Existence is `is_some()`.
    fn read(&self, path: &Path) -> Option<String>;
    /// The round numbers with a feedback or a response file beside
    /// `copy`, ascending.
    fn rounds(&self, copy: &Path) -> Vec<u32>;
}

/// `ReviewFiles` on the disk.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiskFiles;

impl ReviewFiles for DiskFiles {
    fn read(&self, path: &Path) -> Option<String> {
        if !path.is_file() {
            return None;
        }
        std::fs::read(path)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    fn rounds(&self, copy: &Path) -> Vec<u32> {
        crate::report::plan_file_numbers(copy)
    }
}

/// A failed or cancelled plan review attempt's copy a rerun starts
/// from, as `Ticket::revised_copy` finds it: one the owner revised, or
/// one its planner revised in an answered round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisedCopy {
    /// The attempt whose revision this is: the attempt itself, or the
    /// one a rerun carried the owner's revise from.
    pub from: u32,
    /// The attempt's copy.
    pub copy: PathBuf,
    /// The owner's text the copy was revised with; `None` when it is
    /// carried for its planner's answered rounds alone.
    pub owner: Option<OwnerText>,
}

/// The owner's `revise` behind a `RevisedCopy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerText {
    /// Who answered `revise`.
    pub by: String,
    /// The round the owner's text opened.
    pub round: u32,
    /// That round's file beside the copy, holding the owner's text.
    pub text_file: PathBuf,
}

/// One session of a plan review's workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSession {
    /// The Switchboard record id.
    pub session: String,
    /// `claude` or `codex`, from the session view's kind; empty when
    /// the record was gone before it was asked.
    pub agent: String,
}

/// One transcript a ticket's session wrote, as Switchboard named it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptRef {
    /// `claude` or `codex`, from the session view's kind.
    pub agent: String,
    /// The provider's session id (`SessionView.resume_id`).
    pub provider_id: String,
    /// The main transcript file; `None` from an app too old to say.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// When Dispatch first saw it, in ms.
    pub seen_ms: u64,
}

/// The evidence directory a stage declared: made before the launch, or
/// as a human gate opens; listed once the writer finished, at each fix
/// pass of a code review, and on every pass while a human gate is open;
/// removed by the sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Evidence {
    /// The name the stage gave it: `{name}` in the prompt.
    pub name: String,
    /// Under the attempt directory, made mode 0700.
    pub dir: PathBuf,
    /// Sorted by `rel`; readers take this and never walk the directory,
    /// so the page, `show` and `report` agree, after a sweep too.
    pub files: Vec<EvidenceFile>,
    /// Relative paths kept on disk but not listed: over a cap.
    pub over_cap: Vec<String>,
    /// When and why the directory was removed; the listing stays.
    pub swept: Option<Forgotten>,
    /// The content the pictures in it show, by who took them: `""` for
    /// the whole attempt, `r<n>` for a code review's fix pass, whose
    /// pictures are in the subdirectory of that name. Absent when no
    /// picture was kept, or by a record older than the field.
    pub pictured: BTreeMap<String, Pictured>,
}

/// The content of the branch when an attempt's pictures were taken.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pictured {
    /// The git tree of `head`: the same content under another commit (a
    /// fold, a squash) has the same tree.
    pub tree: String,
    /// The merge base with what the lane starts from, so the branch's own
    /// change can be compared after a rebase; `None` when unreadable.
    pub base: Option<String>,
    pub head: String,
    /// The pictures as listed then, which a retake is told against.
    pub files: Vec<EvidenceFile>,
}

/// One regular file in an evidence directory, as listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EvidenceFile {
    /// The path under the evidence directory.
    pub rel: String,
    pub bytes: u64,
    pub modified_ms: u64,
}

/// Why a stopped agent's missing artifact is not yet counted against it:
/// its last Stop listed work still in flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// Background task kinds, then `wakeup` or `recurring wakeup`.
    pub pending: Vec<String>,
    /// The earliest one-shot wakeup's fire time, in ms.
    pub wakeup_at_ms: Option<u64>,
    /// When the app stops holding it, in ms.
    pub until_ms: u64,
}

/// A lane's merge question held until another lane merges and, when
/// the pipeline says so, that merge's base pipeline passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeWait {
    /// The lane waited on.
    pub lane: String,
    pub until: WaitUntil,
    /// The step named, for `Deploy`; `None` is the whole run.
    #[serde(default)]
    pub step: Option<String>,
    /// The lane's merge commit, once merged.
    #[serde(default)]
    pub commit: Option<String>,
    /// The base run as a checks word: `pending`, `none`, `error: <why>`.
    #[serde(default)]
    pub run: Option<String>,
    /// When this wait, for this lane and `until`, began.
    pub since_ms: u64,
    /// Set once the hold ends: how the merge question was asked. From
    /// then on this attempt never holds again, and the base run is not
    /// read again for it.
    #[serde(default)]
    pub released: Option<Released>,
}

/// What a merge wait waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitUntil {
    /// The lane's pull request to merge.
    Merge,
    /// The base pipeline on its merge commit.
    Deploy,
}

/// How a held merge question was asked once the hold ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Released {
    /// The clause the question was asked with.
    pub clause: String,
    /// Asked "merge it there"; false for a "but" clause.
    pub plain: bool,
}

impl MergeWait {
    /// Whether the hold is still on.
    #[must_use]
    pub fn holds(&self) -> bool {
        self.released.is_none()
    }

    /// What a held wait waits for, as the `waits` event says it.
    #[must_use]
    pub fn describe(&self) -> String {
        match (self.until, &self.step) {
            (WaitUntil::Merge, _) => format!("{}'s merge", self.lane),
            (WaitUntil::Deploy, None) => format!("{}'s base pipeline", self.lane),
            (WaitUntil::Deploy, Some(step)) => {
                format!("{}'s base pipeline past {step:?}", self.lane)
            }
        }
    }
}

/// An owner's round of a plan review. Past round 1 it is an objection
/// to the finished review, from a `revise`; round 1 is what a rerun
/// opened with: a carried objection, the `rerun` note, or both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub round: u32,
    /// Who answered `revise`, as the decision's `by` says it: `you` or
    /// `supervisor`.
    pub by: String,
    pub at_ms: u64,
}

/// A secret artifact's file deleted, or an evidence directory removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forgotten {
    /// When the file was deleted, in ms.
    pub at_ms: u64,
    /// Why: for a secret, `"<resource> released"`, `"attempt failed"`,
    /// `"attempt cancelled"`, `"attempt replaced"`, `"parked"` or
    /// `"closed"`; for evidence, `"kept <n> days after close"` or
    /// `"dropped at close"`.
    pub why: String,
}

/// `Rewrite::skipped` when the branch is already on the remote.
pub const PUBLISHED: &str = "the branch is published";

/// `Rewrite::skipped` when the user answered `keep` to a failed rewrite.
pub const KEPT_BY_HAND: &str = "the user kept them after the rewrite failed";

/// A code review attempt's rewrite of its branch's commits, from the
/// head its checks passed at to one with the same tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rewrite {
    /// `fold` or `one`; `keep` writes no record.
    pub mode: Commits,
    /// The head the checks passed at: the branch before the rewrite.
    pub before: String,
    /// The head the rewrite produced. On a complete attempt the branch
    /// is here; on a failed one the branch is back at `before`.
    #[serde(default)]
    pub after: Option<String>,
    /// Commits ahead of the base before the rewrite.
    #[serde(default)]
    pub from: u32,
    /// Commits ahead of the base after it.
    #[serde(default)]
    pub to: u32,
    /// Why history was left as it was: [`PUBLISHED`] or [`KEPT_BY_HAND`],
    /// a clause that reads after "commits kept:".
    #[serde(default)]
    pub skipped: Option<String>,
    /// The folded commits whose messages name something neither their
    /// own diff nor the tree at the folded head has; the attempt asks
    /// about them before it completes.
    #[serde(default)]
    pub stale: Vec<StaleMessage>,
    /// What became of the stale messages once the user answered.
    #[serde(default)]
    pub message: Option<MessageFix>,
    /// The author name, email and raw date of the commit a `one`
    /// rewrite leaves: what a later fold knows it by once a bring-up has
    /// given it another SHA.
    #[serde(default)]
    pub author: Option<String>,
    pub at_ms: u64,
}

impl Rewrite {
    /// What became of the stale messages, as a clause: `None` while
    /// nothing is stale or the question is open.
    #[must_use]
    pub fn message_outcome(&self) -> Option<String> {
        if self.stale.is_empty() {
            return None;
        }
        let m = self.message.as_ref()?;
        // A rewording that landed and then still named something leaves
        // the branch at `to`: what an accept keeps is the reworded message.
        Some(match (m.answer.as_str(), &m.to, &m.failed) {
            (answer, Some(to), failed) => {
                let moved = format!("rewritten, {} → {}", short(&m.from), short(to));
                match (failed, answer) {
                    (None, _) => moved,
                    (Some(why), "accept") => format!("{moved}, but {why}; kept as rewritten"),
                    (Some(why), _) => format!("{moved}, but {why}"),
                }
            }
            ("accept", None, Some(why)) => format!("rewrite failed: {why}; kept as written"),
            ("accept", None, None) => "kept as written".to_owned(),
            (_, None, Some(why)) => format!("rewrite failed: {why}"),
            (_, None, None) => "being rewritten".to_owned(),
        })
    }

    /// Every name the stale messages lack, deduped in commit order.
    #[must_use]
    pub fn stale_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for n in self.stale.iter().flat_map(|s| &s.names) {
            if !names.contains(n) {
                names.push(n.clone());
            }
        }
        names
    }
}

/// A folded commit whose message names something that neither its own
/// diff nor the tree at the folded head has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleMessage {
    /// Its position in `base..after`, oldest first.
    pub index: u32,
    pub subject: String,
    /// The backticked names it lacks, in message order.
    pub names: Vec<String>,
}

/// What became of a rewrite's stale messages once the user answered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageFix {
    /// `accept` or `rewrite`.
    pub answer: String,
    /// The folded head the question was about.
    pub from: String,
    /// Saved before the rewriter's `session.new` is sent, so a lost or
    /// not yet applied reply never sends a second one.
    #[serde(default)]
    pub launched: bool,
    /// The rewriter's session, once its reply is applied.
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub stop_at_ms: Option<u64>,
    /// Counted as `Attempt::polls_since_stop` is, for the rewriter and
    /// its files.
    #[serde(default)]
    pub polls_since_stop: u32,
    /// Each output file's settling, by path.
    #[serde(default)]
    pub settle: BTreeMap<String, Settle>,
    /// Saved before git writes the reworded commits.
    #[serde(default)]
    pub moving: bool,
    /// The head carrying the new messages, once the branch moved there.
    #[serde(default)]
    pub to: Option<String>,
    /// Why `rewrite` ended without a clean result; the question is then
    /// asked again with `accept | park` only.
    #[serde(default)]
    pub failed: Option<String>,
    pub at_ms: u64,
}

/// One round of a code review: every reviewer read `base..head`, then
/// the findings were addressed by a fresh implementer (or there were
/// none, or the user accepted them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRound {
    pub n: u32,
    /// The lane's base when the round began: the commit the branch was
    /// cut from, or the base a refresh moved it onto since.
    pub base: String,
    /// The branch's head every reviewer read.
    pub head: String,
    pub reviewers: Vec<ReviewerRun>,
    #[serde(flatten)]
    pub state: RoundState,
    /// The aggregated findings, once every reviewer finished.
    pub feedback: Option<PathBuf>,
    /// Open points after aggregation: new findings plus points kept
    /// from earlier rounds.
    #[serde(default)]
    pub open_points: u32,
    /// The user authorised the fix pass (or the dial did).
    #[serde(default)]
    pub fix_authorised: bool,
    /// The implementer's session, once started.
    pub implementer: Option<String>,
    pub response: Option<PathBuf>,
    /// The head after the implementer committed.
    pub head_after: Option<String>,
    #[serde(default)]
    pub stop_at_ms: Option<u64>,
    /// Counted as `Attempt::polls_since_stop` is, for the implementer
    /// and its response: at `STOP_IDLE_POLLS` the round failed.
    #[serde(default)]
    pub polls_since_stop: u32,
    #[serde(default)]
    pub settle: Option<Settle>,
    /// Passes that found the tree dirty after the response settled, kept
    /// for the record and so the wait is logged once; it bounds nothing,
    /// `dirty_since_ms` does.
    #[serde(default)]
    pub dirty_polls: u32,
    /// When a pass first found the tree dirty after the response
    /// settled; the wait is bounded by `DIRTY_WAIT_MS` from here.
    #[serde(default)]
    pub dirty_since_ms: Option<u64>,
    /// When each nudge was sent into the implementer's session after it
    /// stopped with a dirty tree, in ms; each round starts at none.
    #[serde(default)]
    pub nudges: Vec<u64>,
    /// The owner's note on the answer that authorised this round's fix
    /// pass (`fix`, or `more` at the cap), trimmed; `None` when there
    /// was none. It is the fix pass's scope: it opens the fixer's
    /// prompt, and the points it names are the only ones passed.
    #[serde(default)]
    pub fix_note: Option<String>,
    /// The files a pull request's fix commit touched outside the
    /// reviewed diff and the note's scope; empty when the check passed
    /// or did not run. Kept after `accept` as the record of what was
    /// accepted.
    #[serde(default)]
    pub out_of_scope: Vec<String>,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
}

impl ReviewRound {
    /// Words in a round's failure reason that mark it a file-check
    /// failure; `out_of_scope` alone outlives `accept`, so it cannot.
    pub const SCOPE_REASON: &'static str = "outside the reviewed diff";

    /// Whether the round failed at the file check: a fix commit outside
    /// the reviewed diff, and not a later failure of the same round.
    #[must_use]
    pub fn failed_at_scope(&self) -> bool {
        !self.out_of_scope.is_empty()
            && matches!(&self.state, RoundState::Failed { reason } if reason.contains(Self::SCOPE_REASON))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "round_state", rename_all = "kebab-case")]
pub enum RoundState {
    /// Reviewers are running.
    Reviewing,
    /// No open point: the head is accepted; the stage's checks next.
    Converged,
    /// Open points, waiting for the fix pass to be authorised.
    Findings,
    /// The implementer is addressing the points.
    Fixing,
    /// The implementer committed; the checks at the new head next,
    /// then the next round.
    Fixed,
    /// The user accepted the reviewed head with findings left.
    Accepted,
    Failed {
        reason: String,
    },
}

/// One reviewer in one round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerRun {
    pub name: String,
    /// `claude`, `codex` or `command`.
    pub kind: String,
    pub dir: PathBuf,
    /// Where its findings go: the file an agent writes, a command's
    /// stdout.
    pub feedback: PathBuf,
    pub session: Option<String>,
    /// The intent to start a command was written before it ran.
    #[serde(default)]
    pub launched: bool,
    #[serde(default)]
    pub stop_at_ms: Option<u64>,
    /// Counted as `Attempt::polls_since_stop` is, for this reviewer and
    /// its feedback: at `STOP_IDLE_POLLS` the reviewer failed.
    #[serde(default)]
    pub polls_since_stop: u32,
    #[serde(default)]
    pub settle: Option<Settle>,
    pub result: Option<ReviewerResult>,
    /// A command reviewer's process group as started, so a runner that
    /// restarts while it runs can stop it before the round fails.
    /// Cleared when a later runner finds the group gone; never read
    /// once `result` is set.
    #[serde(default)]
    pub group: Option<CheckGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "kebab-case")]
pub enum ReviewerResult {
    /// Nothing to report (the sentinel, or a command's exit 0).
    Clean,
    Findings,
    Failed {
        reason: String,
    },
}

/// A command gate run for an attempt: started on a clean tree at a
/// head, its exit bound to that head only if the tree is unchanged
/// after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRun {
    /// The head the check ran against.
    pub head: String,
    pub argv: Vec<String>,
    /// Where the check's output goes.
    pub log: PathBuf,
    pub started_ms: u64,
    pub exit: Option<i32>,
    /// The check's process group as started, so a runner that restarts
    /// while it runs can stop it, or wait for it when it is a gate-only
    /// command. Cleared when a later runner finds the group gone or the
    /// owner answers `released`; never read once `exit` is set.
    #[serde(default)]
    pub group: Option<CheckGroup>,
    /// When a runner first found this gate-only command lost to a
    /// restart with its group still running. Saved so the stop limit
    /// counts across further restarts before `stuck` is asked; cleared
    /// with `group`.
    #[serde(default)]
    pub lost_since_ms: Option<u64>,
    /// It ran under `switchboard-env exec`, so its child could read the
    /// granted sets' values; the remote port withholds the attempt's
    /// images, which it cannot mask.
    #[serde(default)]
    pub env: bool,
}

/// A check's or command reviewer's process group as started, so a
/// later runner can tell whether what it finds under the id is the
/// same group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckGroup {
    /// The group id, which is the leader's pid.
    pub pgid: u32,
    /// The leader's start time as `ps -o lstart=` printed it (under
    /// `LC_ALL=C`, `TZ=UTC`) right after the spawn. A pid is reused once
    /// its group is empty, and a reused one starts at another time.
    pub leader_started: String,
}

/// A check group a previous runner left running, signalled by this one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanKill {
    /// The group id signalled, which was the orphan leader's pid.
    pub pgid: u32,
    /// The orphan leader's start time, copied from its `CheckGroup`:
    /// with `pgid` it names one group, since a pid comes back once its
    /// group is empty.
    pub leader_started: String,
    /// The head the orphan was checking.
    pub head: String,
    /// When the group got its first TERM: the stop limit counts from it
    /// across restarts while the leader lives, before the group gets
    /// SIGKILL.
    pub at_ms: u64,
    /// The command reviewer the group ran, by name; `None` is the
    /// checks. A reviewer's `head` is its round's.
    #[serde(default)]
    pub reviewer: Option<String>,
}

/// A pull request as a gate last read it: which one, where, the head
/// it was at, and what its checks said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRecord {
    pub provider: String,
    pub repo: String,
    pub number: u64,
    pub url: String,
    pub head: String,
    /// `pending`, `passed`, `failed: <names>`, `none`, `merged`,
    /// `closed`, or `error: <why>`.
    pub checks: String,
    /// When it was last read; zero after a `recheck` answer, so the
    /// next pass reads it without waiting out the poll interval.
    pub checked_ms: u64,
    /// When lookups started failing, until one succeeds.
    #[serde(default)]
    pub error_since_ms: Option<u64>,
    /// The commit the pull request merged as, from the reading that saw
    /// it merged.
    #[serde(default)]
    pub merge_commit: Option<String>,
    /// Every check and workflow run the last reading at this head saw,
    /// with each check seen earlier at the head and absent now kept as
    /// `missing`, so a rerun job that drops out for a moment holds the
    /// pass. Empty for another head.
    #[serde(default)]
    pub checks_read: Vec<CheckRead>,
}

/// One check, commit status or workflow run as a reading of a pull
/// request's checks saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRead {
    pub name: String,
    /// The workflow of a check; empty for a commit status and for a run.
    #[serde(default)]
    pub workflow: String,
    /// What triggered it: `push`, `pull_request`; empty for a commit
    /// status.
    #[serde(default)]
    pub event: String,
    /// A workflow run, not one of its checks.
    #[serde(default)]
    pub run: bool,
    /// The provider's word, lower case: `success`, `cancelled`,
    /// `queued`; `missing` for a name read earlier at this head.
    pub conclusion: String,
}

impl CheckRead {
    /// Whether two entries name the same check: gh keeps one entry per
    /// workflow, name and event, so a name alone would hide a rerun job
    /// behind a green namesake.
    #[must_use]
    pub fn same_check(&self, other: &Self) -> bool {
        self.run == other.run
            && self.workflow == other.workflow
            && self.name == other.name
            && self.event == other.event
    }
}

impl Attempt {
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(self.state, AttemptState::Starting | AttemptState::Running)
    }

    /// Who answered the owner's round a plan review rerun opened with:
    /// its round 1 revision.
    #[must_use]
    pub fn round_one_by(&self) -> String {
        self.revisions
            .iter()
            .find(|r| r.round == 1)
            .map(|r| r.by.clone())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DecisionKind {
    /// "May Dispatch do this": the answer authorises the next attempt.
    Permission,
    /// "You did this": never answered automatically.
    Confirmation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum DecisionState {
    Pending,
    Answered {
        answer: String,
        note: Option<String>,
        by: String,
        at_ms: u64,
        /// The runner has acted on the answer.
        acted: bool,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: String,
    pub stage: String,
    /// The decision kind from the pipeline (`lanes`, `finalize`, ...).
    pub name: String,
    pub kind: DecisionKind,
    pub question: String,
    pub options: Vec<String>,
    pub recommendation: Option<String>,
    /// The attempt the decision is about, as `(stage, n)`, if one.
    #[serde(default)]
    pub attempt: Option<(String, u32)>,
    #[serde(flatten)]
    pub state: DecisionState,
    pub made_ms: u64,
    /// Answers a supervisor gave that its `decides` did not allow; the
    /// decision still waits on the owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<Refusal>,
}

/// A supervisor's answer, or command, refused because it is the owner's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// Who answered: `supervisor`.
    pub by: String,
    /// The answer or command it gave, which was not applied: a
    /// decision's answer, or `runner restart` on a project's record.
    pub answer: String,
    /// When, in Unix ms.
    pub at_ms: u64,
}

impl Decision {
    #[must_use]
    pub fn pending(&self) -> bool {
        self.state == DecisionState::Pending
    }

    /// A `rerun` answer to a `rerun` question, acted on: the replaced
    /// attempt is confirmed gone and its replacement may launch.
    #[must_use]
    pub fn acted_rerun(&self) -> bool {
        self.name == "rerun"
            && matches!(
                &self.state,
                DecisionState::Answered { answer, acted: true, .. } if answer == "rerun"
            )
    }

    /// The answer given and not yet acted on.
    #[must_use]
    pub fn unacted_answer(&self) -> Option<&str> {
        match &self.state {
            DecisionState::Answered {
                answer,
                acted: false,
                ..
            } => Some(answer),
            _ => None,
        }
    }
}

/// The decision asked when a service's stop is not confirmed within
/// the stop limit: answered `wait` or `released`, and asked even while
/// the ticket parks or closes.
pub const STUCK: &str = "stuck";

/// The decision asked when a held stage's session is gone: answered
/// `relaunch`, which starts a fresh session on the same attempt and
/// running note, or `park`.
pub const RELAUNCH: &str = "relaunch";

/// One request to Switchboard: written before it is sent, its reply
/// written after. `reply: None` after a restart is what recovery
/// resolves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Operation {
    pub op: String,
    pub kind: String,
    /// `creation`, `idempotent`, `non-replayable`.
    pub class: String,
    /// The attempt it belongs to, as `(stage, n)`, if any.
    pub attempt: Option<(String, u32)>,
    /// What the request was for (`session`, `run`, `root-project`,
    /// `space`, `set`, ...), which is how its reply's records are
    /// applied, now or in recovery. `lane-project:<lane>` is no longer
    /// sent but is still applied from older ledgers.
    #[serde(default)]
    pub intent: String,
    pub sent_ms: u64,
    /// The request itself, so an idempotent one whose reply was lost can
    /// be sent again as the same operation.
    #[serde(default)]
    pub body: Option<Body>,
    pub reply: Option<Reply>,
    /// The socket failed before a reply came; recovery decides. Once it
    /// has, this is its verdict in words, for the reader only.
    pub error: Option<String>,
    /// Its reply was lost and it may not be sent again, so the user was
    /// asked what to do; recovery leaves it to that question.
    #[serde(default)]
    pub asked: bool,
    /// Recovery gave its verdict on this unanswered operation, and a
    /// later pass must not recover it again (a lost send would raise
    /// its decision twice).
    #[serde(default)]
    pub settled: bool,
}

impl Operation {
    /// A request about to be sent, with no reply yet: what a ledger
    /// writes before the call.
    #[must_use]
    pub fn new(
        op: String,
        body: &Body,
        attempt: Option<(String, u32)>,
        intent: &str,
        sent_ms: u64,
    ) -> Self {
        let class = match body.class() {
            Class::Creation => "creation",
            Class::Idempotent => "idempotent",
            Class::NonReplayable => "non-replayable",
            Class::Query => "query",
        };
        Self {
            op,
            kind: body.kind(),
            class: class.into(),
            attempt,
            intent: intent.into(),
            sent_ms,
            body: Some(body.clone()),
            reply: None,
            error: None,
            asked: false,
            settled: false,
        }
    }

    /// Whether recovery still has to resolve it.
    #[must_use]
    pub fn unresolved(&self) -> bool {
        self.reply.is_none() && !self.asked && !self.settled
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum TicketState {
    Active,
    /// Stopping: open attempts are cancelled and the ticket's processes
    /// killed; `Parked` once Switchboard reports every one gone.
    Parking {
        reason: String,
    },
    /// Stopped with a reason; requeue or close by hand.
    Parked {
        reason: String,
    },
    /// Closing: the intent is written, and the sequence (decisions
    /// cancelled, processes gone, the session unmarked, the trees
    /// removed, the card off the set) runs from it on every pass until
    /// it is done. Nothing starts in a closing ticket.
    Closing {
        reason: String,
    },
    /// Every stage done, or closed by hand.
    Closed {
        reason: String,
    },
}

impl TicketState {
    /// The state as a person reads it: `active`, or `<state>: <reason>`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Active => "active".to_owned(),
            Self::Parking { reason } => format!("parking: {reason}"),
            Self::Parked { reason } => format!("parked: {reason}"),
            Self::Closing { reason } => format!("closing: {reason}"),
            Self::Closed { reason } => format!("closed: {reason}"),
        }
    }
}

/// What a close has done so far. Each flag is set and saved right after
/// its step is read back, so a close cut short resumes from the first
/// step not yet done.
// One flag per step of the sequence, each read back on its own; a state
// machine would lose which steps a cut-short close already did.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloseProgress {
    /// Every pending decision is cancelled.
    pub decisions_cancelled: bool,
    /// Switchboard answered `session.waiting off` for the current
    /// session, or the ticket has none.
    pub waiting_cleared: bool,
    /// The ticket's tree is removed from the project's clone.
    pub tree_removed: bool,
    /// Why a removal was refused, when one was and the close went on
    /// without it; the tree is still there.
    pub trees_kept: Option<String>,
    /// The working set was synced without this ticket.
    pub card_cleared: bool,
    /// When the ticket became `Closed`: the evidence sweep counts its
    /// keep days from here. A ticket closed before it was recorded gets
    /// its `updated_ms` the first time the sweep sees it.
    pub closed_ms: Option<u64>,
    /// Remove the evidence directories as the close finishes, asked
    /// for with `close --drop-evidence`.
    pub drop_evidence: bool,
    /// Copy a tree's untracked files aside and remove it, when they are
    /// all that stands in the way: asked for with `close
    /// --allow-untracked`. Saved with the intent, so a later pass that
    /// finishes the close sees it; on a closed ticket it is what the
    /// latest `close` said, so a plain retry never inherits it.
    pub allow_untracked: bool,
    /// Each directory a removal copied untracked files into, saved
    /// before any original is deleted. Kept until a person deletes it:
    /// neither the evidence sweep nor `--drop-evidence` touches it.
    pub untracked_kept: Vec<PathBuf>,
    /// The pipeline's `[after] close` command, once started: the close
    /// waits for it before removing the trees.
    pub command: Option<CommandRun>,
}

/// One run of an `[after]` command. Saved before the spawn, so a crash
/// between the two leaves a record that is never started again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRun {
    pub argv: Vec<String>,
    pub log: PathBuf,
    pub started_ms: u64,
    /// Its process group, so a later runner can wait on it or kill it.
    #[serde(default)]
    pub group: Option<CheckGroup>,
    /// When it ended (exited, failed to start, was killed at the limit
    /// or was found lost); `None` while it may run.
    #[serde(default)]
    pub ended_ms: Option<u64>,
    /// Why it failed; `None` once ended is exit 0.
    #[serde(default)]
    pub failed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    /// The record's format; see `store::RECORD_VERSION`. A record
    /// written before records carried one reads as 0.
    #[serde(default)]
    pub version: u32,
    pub id: String,
    pub project: String,
    pub source: SourceSnapshot,
    pub pipeline_fingerprint: String,
    /// The newest copy of the pipeline: the one taken with the ticket,
    /// or the one its last restart wrote.
    pub pipeline_file: PathBuf,
    pub lanes: Vec<LaneRecord>,
    /// The ticket's own tree: a worktree of the project's repository on
    /// the ticket's branch. Lanes of their own repositories sit inside
    /// it. None until cut, and for a project that works in place.
    #[serde(default)]
    pub tree: Option<PathBuf>,
    /// The tree's last bring-up to the project's base, for a ticket none
    /// of whose chosen lanes lives on the tree's branch.
    #[serde(default)]
    pub tree_refreshed: Option<Refreshed>,
    /// Index of the current stage in the newest pipeline copy.
    pub stage: usize,
    pub attempts: Vec<Attempt>,
    pub decisions: Vec<Decision>,
    pub ledger: Vec<Operation>,
    /// Every Switchboard session made for this ticket, until removed.
    pub processes: Vec<String>,
    /// The Switchboard project for the root context, once made.
    pub root_project: Option<String>,
    /// What the user said when sending a stage's work back from a
    /// later human gate, by `<stage>/<context>`, until the next attempt
    /// of that stage takes it into its prompt.
    #[serde(default)]
    pub rework: BTreeMap<String, String>,
    /// The stage whose start last brought the lanes up to their bases;
    /// a refresh runs once per stage entry.
    #[serde(default)]
    pub refreshed_stage: Option<usize>,
    /// A pull-request ticket's branches are to be fetched and brought up
    /// to the pull request before its stage starts: set by a resume, a
    /// `rerun` answer or a restart, cleared once every lane is fetched.
    /// On the record so a runner restarted in between still fetches.
    #[serde(default)]
    pub pr_sync_due: bool,
    #[serde(flatten)]
    pub state: TicketState,
    /// Who made the last park, resume or close: `supervisor`, or `None`
    /// for the owner and for Dispatch itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_by: Option<String>,
    /// How far a close has got.
    #[serde(default)]
    pub close: CloseProgress,
    /// Every restart, oldest first.
    #[serde(default)]
    pub restarts: Vec<Restart>,
    /// A restart asked for and not yet applied; it rides on `Parking`.
    #[serde(default)]
    pub restart: Option<RestartIntent>,
    /// The pipeline's `[after] park` command of the latest park, once
    /// started. Cleared by each park's intent, so each park runs it once.
    #[serde(default)]
    pub park_command: Option<CommandRun>,
    /// A held restart is waiting on its park command before the ticket
    /// reads `parked`. Cleared by each park's intent.
    #[serde(default)]
    pub park_held: bool,
    /// What each branch stood at as the ticket advanced into a stage,
    /// oldest first; the newest entry for a stage name is the one a
    /// ranged restart resets to.
    #[serde(default)]
    pub entered: Vec<StageEntry>,
    /// The resources the ticket holds. The record is the authority:
    /// another ticket's hold is read from its record, under the writer
    /// lock, when one is to be taken.
    #[serde(default)]
    pub holds: Vec<Hold>,
    /// The lanes served for its stages, every record kept once stopped.
    #[serde(default)]
    pub services: Vec<ServiceRecord>,
    /// Every transcript its sessions wrote, by Switchboard record id,
    /// oldest first: a `/clear` adds one rather than replacing it, and
    /// the list outlives the session's record.
    #[serde(default)]
    pub transcripts: BTreeMap<String, Vec<TranscriptRef>>,
    /// The base each context was taken on with `take --base`, by key:
    /// a lane's name for a lane with a repository of its own, `root` for
    /// the tree and every lane without one, which share its branch. An
    /// absent key is the pipeline's base. On the ticket, not the lane,
    /// since take saves it before any lane exists.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bases: BTreeMap<String, TicketBase>,
    /// Set while what the ticket holds does not count: it has stood at a
    /// `counts = false` stage, or waits for a resource whose holder has
    /// this set, and has not been given a slot since.
    #[serde(default)]
    pub slot_given_up: bool,
    /// Why the ticket is waiting for a slot, when it is.
    #[serde(default)]
    pub slot_wait: Option<SlotWait>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// A start the runner held back because the project's `slots` were all
/// taken. Recorded, not derived: at a gate-only stage an open attempt
/// with a deferred fixer looks the same as one still being watched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SlotWait {
    /// The stage's own work; recomputed by every pass.
    Start,
    /// A fixer or rebaser a pull-request read asked for at `stage` in
    /// these contexts; kept between reads.
    Remedy {
        stage: usize,
        contexts: std::collections::BTreeSet<String>,
    },
}

/// A restart applied: the ticket put at a stage under a fresh copy of
/// the live pipeline, the later work discarded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restart {
    /// When it applied: the write that saved it, and its event's time.
    pub at_ms: u64,
    /// The stage the ticket stood at.
    pub from: String,
    /// The stage it stands at now: `from` unless a stage was named.
    pub to: String,
    /// The copy earlier attempts ran under.
    pub before: PathBuf,
    /// The copy this restart wrote.
    pub after: PathBuf,
    /// The attempts it discarded, as `(stage, n)`.
    #[serde(default)]
    pub discarded: Vec<(String, u32)>,
    /// The branches it moved back.
    #[serde(default)]
    pub reset: Vec<HeadReset>,
    /// The lanes whose setup changed, so it runs again.
    #[serde(default)]
    pub setup_again: Vec<String>,
    /// The note `--note` or `--file` gave for the stage's next agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Whether a ranged restart kept the branches or put them back;
    /// `None` for a same-stage restart, or one applied before modes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<RestartMode>,
}

/// What a ranged restart does with the later work: `Keep` leaves every
/// branch where it is and runs the target's agent again on top of it;
/// `Discard` puts the branches back to the heads the ticket entered the
/// target with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartMode {
    Keep,
    Discard,
}

/// A restart asked for and not yet applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartIntent {
    /// The stage named, or `None` for the current one.
    pub stage: Option<String>,
    /// When it was asked. Nothing reads it: it is there for whoever
    /// opens the record of a held restart and wants to know how long it
    /// has been held.
    pub made_ms: u64,
    /// Resets already done, saved one by one, so a cut-short apply
    /// carries on rather than moving a branch twice.
    #[serde(default)]
    pub reset: Vec<HeadReset>,
    /// The note `--note` or `--file` gave, for the next agent of the
    /// target stage.
    /// It is put on `Ticket::rework` when the restart applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The mode asked for. `None` on a same-stage restart, and on a
    /// ranged intent saved before modes, which applies as `Discard`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<RestartMode>,
}

/// One branch moved back by a restart: `root` for the ticket's tree, a
/// lane's name for a lane with a repository of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadReset {
    /// `root` or the lane's name.
    pub key: String,
    /// The head the branch was at before the reset, a commit and not a
    /// stage name, unlike `Restart::from`.
    pub from: String,
    /// The head it was reset to: the one recorded at the stage's entry.
    pub to: String,
    /// The ref written at `from` before the reset, so the discarded
    /// commits stay reachable after the reflog expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_as: Option<String>,
}

/// `root abc1234 → def5678`: how the CLI, the view and an error show it.
impl std::fmt::Display for HeadReset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} → {}",
            self.key,
            short(&self.from),
            short(&self.to)
        )
    }
}

/// What each branch stood at as the ticket advanced into a stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageEntry {
    /// The stage advanced into, by name.
    pub stage: String,
    /// When the ticket advanced into it.
    pub at_ms: u64,
    /// Heads by key: `root` for the ticket's tree, a lane's name for
    /// each lane not removed. A head that could not be read is absent.
    #[serde(default)]
    pub heads: BTreeMap<String, String>,
    /// Each lane's own fields at entry, by lane name.
    #[serde(default)]
    pub lanes: BTreeMap<String, LaneAtEntry>,
    /// The ticket's `tree_refreshed` then.
    #[serde(default)]
    pub tree_refreshed: Option<Refreshed>,
    /// The ticket's `bases` then, so a discard puts the base's name back
    /// with the head and `base_sha` it goes with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bases: BTreeMap<String, TicketBase>,
}

/// What a recorded base names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BaseKind {
    /// A branch of the context's own remote.
    Branch,
    /// An open pull request's head branch, on the context's own remote.
    Pr,
    /// A commit, which never moves.
    Commit,
}

/// A base a context was taken on, other than the pipeline's: where it
/// is cut, what it is brought up to, and what its diffs, questions and
/// pull request are read against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketBase {
    pub kind: BaseKind,
    /// The branch, without the remote, or the commit for `Commit`.
    pub name: String,
    /// The pull request's number, for `Pr`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// The branch a pending `base` question's `move` goes to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer: Option<String>,
    /// The base commit the owner (a `move` answer) or the provider (a
    /// retarget) agreed to leave: the next bring-up rebases off it
    /// without asking, then clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaving: Option<String>,
    /// The number of a merged pull request answered `keep`: that merge
    /// is not asked about again while the branch exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<u64>,
}

impl TicketBase {
    /// A base as take records it.
    #[must_use]
    pub fn new(kind: BaseKind, name: &str, pr: Option<u64>) -> Self {
        Self {
            kind,
            name: name.to_owned(),
            pr,
            offer: None,
            leaving: None,
            kept: None,
        }
    }

    /// Whether it is a branch that can move or merge: not a commit.
    #[must_use]
    pub fn follows(&self) -> bool {
        self.kind != BaseKind::Commit
    }

    /// How a person reads it: `feature-x`, `feature-x (PR #12)`,
    /// `commit 1a2b3c4d`.
    #[must_use]
    pub fn label(&self) -> String {
        match (self.kind, self.pr) {
            (BaseKind::Commit, _) => format!("commit {}", short(&self.name)),
            (BaseKind::Pr, Some(n)) => format!("{} (PR #{n})", self.name),
            _ => self.name.clone(),
        }
    }
}

/// The lane fields that describe its head at a stage entry, restored
/// with it by a ranged restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneAtEntry {
    /// The lane's `base_sha` then.
    #[serde(default)]
    pub base_sha: Option<String>,
    /// The lane's `refreshed` then.
    #[serde(default)]
    pub refreshed: Option<Refreshed>,
    /// The lane's `conflict` then.
    #[serde(default)]
    pub conflict: Option<RefreshConflict>,
}

/// A resource this ticket holds over a run of consecutive stages that
/// name it in `needs`, from the run's first stage to its last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub resource: String,
    /// The stage it was taken at, or the stage of another run a
    /// send-back carried it to.
    pub stage: String,
    pub taken_ms: u64,
}

/// A lane, or one process of a lane's `serve` list, served for a stage:
/// its `before`, its port, its Switchboard service session, and how far
/// it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRecord {
    pub lane: String,
    /// 1 for the first record of this stage and lane on the ticket, then
    /// one more per retry or re-entry: it names the record's ledger
    /// intent and its `before` check key.
    pub n: u32,
    /// The stage that started it.
    pub stage: String,
    /// The last stage it lives through: the end of the starting stage's
    /// `needs` range.
    pub until: String,
    /// The lane's `before` command, run as a child of the runner; its
    /// head is the lane's when it started.
    #[serde(default)]
    pub before: Option<GateRun>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub url: Option<String>,
    /// The `session.new` operation, copied from the ledger entry under
    /// this record's intent.
    #[serde(default)]
    pub op: Option<String>,
    /// The session it made, also on `Ticket::processes`, so parking and
    /// closing kill it with the rest.
    #[serde(default)]
    pub session: Option<String>,
    #[serde(flatten)]
    pub state: ServiceState,
    /// When the record was made, and again when its launch was sent:
    /// the readiness limit counts from the launch.
    pub started_ms: u64,
    #[serde(default)]
    pub ready_ms: Option<u64>,
    /// When a stop first found the record still to stop; the stop limit
    /// counts from here, and a `wait` answer resets it. Also set by a
    /// send-back, which restarts the service.
    #[serde(default)]
    pub stopping_ms: Option<u64>,
    /// What the stop found still alive when it asked `stuck`; a
    /// `released` answer records it as what the user stopped.
    #[serde(default)]
    pub stuck_on: Option<String>,
    /// What the user said was stopped by hand (a `released` answer to
    /// `stuck`), when the stop was not confirmed by the runner.
    #[serde(default)]
    pub released: Option<String>,
    /// For each lane this service's `serve.env` named, the `n` of that
    /// lane's record it was launched against; empty when it names none.
    /// A later record of the lane means the address is stale.
    #[serde(default)]
    pub pointed_at: BTreeMap<String, u32>,
    /// The process of the lane's `serve` list this record runs; `None`
    /// for the single table.
    #[serde(default)]
    pub process: Option<String>,
    /// The pane's process group, read once while its session runs: a
    /// stop is not confirmed while the group has a member, which is how
    /// a process that left its pane alive is seen.
    #[serde(default)]
    pub group: Option<CheckGroup>,
}

/// How far a served lane got. Tagged `service_state` so it reads apart
/// from the ticket's and the attempts' flattened `state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "service_state", rename_all = "kebab-case")]
pub enum ServiceState {
    /// The lane's `before` runs, or is about to.
    Before,
    /// The launch is sent; the readiness probe has not answered yet.
    Starting,
    Ready,
    Failed {
        reason: String,
    },
    /// Its `before` exited, its session is gone and removed, and its
    /// port binds again; or the user said so.
    Stopped,
}

impl ServiceState {
    /// The state as a word, with a failure's reason.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Before => "before".to_owned(),
            Self::Starting => "starting".to_owned(),
            Self::Ready => "ready".to_owned(),
            Self::Failed { reason } => format!("failed: {reason}"),
            Self::Stopped => "stopped".to_owned(),
        }
    }
}

impl ServiceRecord {
    /// The ledger intent its launch is sent under.
    #[must_use]
    pub fn intent(&self) -> String {
        format!("service:{}:{}:{}", self.stage, self.label(), self.n)
    }

    /// Whether it is a record of `process` (`None` for the single table)
    /// of `lane` in `stage`, whatever its state.
    #[must_use]
    pub fn is_for(&self, stage: &str, lane: &str, process: Option<&str>) -> bool {
        self.stage == stage && self.lane == lane && self.process.as_deref() == process
    }

    /// The lane, or `lane/process` for a process of a `serve` list: what
    /// tells two records of one lane apart in their keys, card and logs.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.process {
            None => self.lane.clone(),
            Some(p) => format!("{}/{p}", self.lane),
        }
    }
}

impl Ticket {
    /// The head something made in `lane` at `ms` was made at, when the
    /// lane's pull request has moved since: the `from` of the first
    /// move at or after `ms`. A move on the very millisecond something
    /// ended counts as after it: a stage's end and the next pass's
    /// sync can share a tick, and the stage ended first. `None` means it is current.
    #[must_use]
    pub fn head_when(&self, lane: &str, ms: u64) -> Option<&str> {
        self.source
            .pull_requests
            .iter()
            .filter(|pr| pr.lane == lane)
            .flat_map(|pr| &pr.moves)
            .filter(|m| m.at_ms >= ms)
            .min_by_key(|m| m.at_ms)
            .map(|m| m.from.as_str())
    }

    /// The name of the secret artifact at `file`, already canonical,
    /// when it is one of any attempt's: what Dispatch never reads.
    #[must_use]
    pub fn secret_at(&self, file: &Path) -> Option<&str> {
        self.attempts.iter().find_map(|a| {
            a.secret.iter().find_map(|name| {
                let path = a.artifacts.get(name)?;
                let path = path.canonicalize().unwrap_or_else(|_| path.clone());
                (path == file).then_some(name.as_str())
            })
        })
    }

    /// The indexes of the ledger's operations recovery still has to
    /// resolve.
    #[must_use]
    pub fn unsettled(&self) -> Vec<usize> {
        self.unsettled_where(|_| true)
    }

    /// `unsettled`, launches only: what parking and closing wait on,
    /// since a launch still in flight would bring up a session after
    /// they stopped everything.
    #[must_use]
    pub fn unsettled_creations(&self) -> Vec<usize> {
        self.unsettled_where(|o| o.class == "creation")
    }

    fn unsettled_where(&self, keep: impl Fn(&Operation) -> bool) -> Vec<usize> {
        self.ledger
            .iter()
            .enumerate()
            .filter(|(_, o)| keep(o) && o.unresolved())
            .map(|(i, _)| i)
            .collect()
    }

    /// The attempts of stage `stage`, latest numbers last.
    pub fn attempts_of<'a>(&'a self, stage: &'a str) -> impl Iterator<Item = &'a Attempt> + 'a {
        self.attempts.iter().filter(move |a| a.stage == stage)
    }

    /// The most recent completed attempt of any stage that wrote `name`.
    #[must_use]
    pub fn input(&self, name: &str) -> Option<&PathBuf> {
        self.input_with_stage(name).map(|(_, path)| path)
    }

    /// The same, with the stage whose attempt wrote it: a reader is told
    /// whose notes these are when a later stage wrote none.
    #[must_use]
    pub fn input_with_stage(&self, name: &str) -> Option<(&str, &PathBuf)> {
        self.input_where(name, |_| true)
    }

    /// The most recent completed attempt that wrote `name` among those
    /// `keep` accepts, with its stage: a lane's reader keeps only the
    /// attempts it can see.
    #[must_use]
    pub fn input_where(
        &self,
        name: &str,
        keep: impl Fn(&Attempt) -> bool,
    ) -> Option<(&str, &PathBuf)> {
        self.attempts
            .iter()
            .rev()
            .filter(|a| a.state == AttemptState::Complete && !a.forgotten.contains_key(name))
            .filter(|a| keep(a))
            .find_map(|a| a.artifacts.get(name).map(|p| (a.stage.as_str(), p)))
    }

    /// The copy a rerun of the failed or cancelled plan review attempt
    /// `a` starts from, if any. In order: none when a restart barred it
    /// (`carry_barred`); the owner's own `revise` with that round's file
    /// still beside the copy; a rerun that carried an owner's revise as
    /// its round 1, with that file in place; else the copy itself when
    /// at least one round was answered and none was cut short
    /// (`cut_round`). A refused or lost revise has no file, so it reads
    /// as not revised by the owner. Every reader of "revised" asks
    /// this, so the rerun, `show` and the question agree.
    #[must_use]
    pub fn revised_copy(&self, a: &Attempt, files: &dyn ReviewFiles) -> Option<RevisedCopy> {
        if !ended_review(a) {
            return None;
        }
        // A plan review attempt has one artifact: its copy.
        let copy = a.artifacts.values().next()?;
        files.read(copy)?;
        if self.carry_barred(a) {
            return None;
        }
        if let Some((from, owner)) = self.owner_text(a, files) {
            return Some(RevisedCopy {
                from,
                copy: copy.clone(),
                owner: Some(owner),
            });
        }
        let rounds = files.rounds(copy);
        let answered = rounds
            .iter()
            .any(|&n| files.read(&crate::report::response_file(copy, n)).is_some());
        (answered && cut_round(a, files).is_none()).then(|| RevisedCopy {
            from: a.n,
            copy: copy.clone(),
            owner: None,
        })
    }

    /// The owner's text the ended plan review `a` was revised with, and
    /// the attempt whose `revise` it was: `a`'s own, with the round file
    /// beside its copy, or one a rerun carried as its round 1 from an
    /// attempt that yields one itself. `a`'s own is a revision past
    /// round 1, which only a `revise` records; the decision is not
    /// asked, since a restart cancels it. A carried round 1 from an
    /// attempt carried for its planner's rounds is not one: that file
    /// is a reviewer's or a rerun note, never the owner's objection.
    #[must_use]
    pub fn owner_text(&self, a: &Attempt, files: &dyn ReviewFiles) -> Option<(u32, OwnerText)> {
        if !ended_review(a) {
            return None;
        }
        let copy = a.artifacts.values().next()?;
        let own = a
            .revisions
            .iter()
            .rev()
            .filter(|r| r.round > 1)
            .find_map(|r| {
                let file = crate::report::round_file(copy, r.round);
                files.read(&file).is_some().then(|| OwnerText {
                    by: r.by.clone(),
                    round: r.round,
                    text_file: file,
                })
            });
        if let Some(own) = own {
            return Some((a.n, own));
        }
        let (stage, from) = a.carried_from.as_ref()?;
        // `carried_from` always names an earlier attempt; the bound
        // keeps a damaged record from looping.
        if *from >= a.n {
            return None;
        }
        let source = self
            .attempts
            .iter()
            .find(|x| &x.stage == stage && x.n == *from)?;
        self.owner_text(source, files)?;
        let file = crate::report::round_file(copy, 1);
        files.read(&file)?;
        Some((
            *from,
            OwnerText {
                by: a.round_one_by(),
                round: 1,
                text_file: file,
            },
        ))
    }

    /// Whether a restart or a gate's `rerun` bars `a`'s copy from being
    /// carried. It does when `a`, or a later attempt writing the same
    /// subject, was cancelled by one (`cancelled_by_restart`): such an
    /// attempt had completed, and while it stood it stopped the scan for
    /// a copy to carry, so its cancelling must not lift that. It does
    /// too when one discarded the document `a` was copied from: the
    /// newest earlier attempt writing the subject that is not a review
    /// and had completed. An open review a restart's park cancelled is
    /// not barred by its own cancelling.
    #[must_use]
    fn carry_barred(&self, a: &Attempt) -> bool {
        let Some(subject) = a.artifacts.keys().next() else {
            return false;
        };
        let Some(at) = self
            .attempts
            .iter()
            .position(|x| x.stage == a.stage && x.n == a.n && x.context == a.context)
        else {
            return false;
        };
        let (earlier, from_a) = self.attempts.split_at(at);
        let writes = |x: &&Attempt| x.artifacts.contains_key(subject);
        let source = earlier
            .iter()
            .rev()
            .filter(writes)
            .filter(|x| x.kind != AttemptKind::Workflow)
            .find(|x| x.state == AttemptState::Complete || cancelled_by_restart(x));
        source.is_some_and(cancelled_by_restart)
            || from_a.iter().filter(writes).any(cancelled_by_restart)
    }

    /// The failed or cancelled plan review attempt of `stage` in `ctx`
    /// whose copy of `subject` a new review starts from, and what
    /// `revised_copy` says of it: newest first, stopping at the newest
    /// complete attempt that wrote `subject`, so a plan stage run after
    /// the failure wins. The rerun and its question both ask this.
    #[must_use]
    pub fn carried_review(
        &self,
        stage: &str,
        ctx: &str,
        subject: &str,
        files: &dyn ReviewFiles,
    ) -> Option<(&Attempt, RevisedCopy)> {
        self.attempts
            .iter()
            .rev()
            .take_while(|a| {
                !(a.state == AttemptState::Complete && a.artifacts.contains_key(subject))
            })
            .filter(|a| a.stage == stage && a.context == ctx && a.artifacts.contains_key(subject))
            .find_map(|a| self.revised_copy(a, files).map(|r| (a, r)))
    }

    /// `shown_where` with no filter.
    #[must_use]
    pub fn shown(&self, name: &str) -> Option<(&Attempt, &PathBuf)> {
        self.shown_where(name, |_| true)
    }

    /// `input_where` for a reader who wants the document as it stands: a
    /// workflow attempt still open counts too, since a review edits its
    /// copy in place until `finalize` is answered, and so does a failed
    /// one a rerun would start from (`revised_copy`): revised by the
    /// owner or in its planner's answered rounds. Display only; an
    /// agent is handed `input_where`'s complete files.
    #[must_use]
    pub fn shown_where(
        &self,
        name: &str,
        keep: impl Fn(&Attempt) -> bool,
    ) -> Option<(&Attempt, &PathBuf)> {
        self.attempts
            .iter()
            .rev()
            .filter(|a| !a.forgotten.contains_key(name))
            .filter(|a| {
                a.state == AttemptState::Complete
                    || (a.kind == AttemptKind::Workflow && a.is_open())
                    || self.revised_copy(a, &DiskFiles).is_some()
            })
            .filter(|a| keep(a))
            .find_map(|a| a.artifacts.get(name).map(|p| (a, p)))
    }

    #[must_use]
    pub fn pending_decisions(&self) -> Vec<&Decision> {
        self.decisions.iter().filter(|d| d.pending()).collect()
    }

    /// The pending decisions that wait on the user and count against
    /// the project's limit: while the ticket is closing, only a `stuck`
    /// question, which the close waits on; its other pending decisions
    /// are on their way to cancelled. Every count and every view reads
    /// this, so the rule lives in one place.
    #[must_use]
    pub fn waiting_on_you(&self) -> Vec<&Decision> {
        let closing = matches!(self.state, TicketState::Closing { .. });
        self.pending_decisions()
            .into_iter()
            .filter(|d| !closing || d.name == STUCK)
            .collect()
    }

    /// The session a card for this ticket should show: the latest
    /// attempt's, or none.
    #[must_use]
    pub fn current_session(&self) -> Option<&String> {
        self.attempts.iter().rev().find_map(|a| a.session.as_ref())
    }

    #[must_use]
    pub fn active(&self) -> bool {
        self.state == TicketState::Active
    }

    /// Whether `close` would start a close, as far as the record says:
    /// parked, or active with nothing open. A tree with changes is
    /// still refused when the close runs; that needs git to tell.
    #[must_use]
    pub fn closable(&self) -> bool {
        match self.state {
            TicketState::Parked { .. } => true,
            TicketState::Active => !self.attempts.iter().any(Attempt::is_open),
            _ => false,
        }
    }

    /// Whether `close` would try the removal of kept trees again: the
    /// ticket closed and a refusal kept them.
    #[must_use]
    pub fn trees_retryable(&self) -> bool {
        matches!(self.state, TicketState::Closed { .. }) && self.close.trees_kept.is_some()
    }

    /// A short id for the command line: eight hex characters.
    #[must_use]
    pub fn new_id() -> String {
        uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
    }
}

/// Whether `a` is a plan review attempt that ended without completing.
fn ended_review(a: &Attempt) -> bool {
    a.kind == AttemptKind::Workflow
        && matches!(
            a.state,
            AttemptState::Failed { .. } | AttemptState::Cancelled { .. }
        )
}

/// Whether a restart or a gate's `rerun` cancelled the completed `a`
/// (`DISCARDED_BY`, `SUPERSEDED_BY`).
fn cancelled_by_restart(a: &Attempt) -> bool {
    matches!(&a.state, AttemptState::Cancelled { reason }
        if reason.starts_with(crate::restart::DISCARDED_BY)
            || reason.starts_with(crate::restart::SUPERSEDED_BY))
}

/// The first round of the plan review `a` that was cut short: its
/// feedback asked for changes and the planner wrote no response. A
/// round whose feedback opens with the attempt's "nothing further"
/// line never asked the planner, so it is not one, unless it reports
/// an owner's note `not done`, which the app holds open as asking.
/// Rounds are listed, not counted, so a round the notes box opened,
/// with no feedback file, leaves the later ones seen; one of those cut
/// short is not.
#[must_use]
pub fn cut_round(a: &Attempt, files: &dyn ReviewFiles) -> Option<u32> {
    let copy = a.artifacts.values().next()?;
    let line = a.no_feedback.as_deref().unwrap_or(NO_FEEDBACK_LINE).trim();
    files.rounds(copy).into_iter().find(|&n| {
        if files.read(&crate::report::response_file(copy, n)).is_some() {
            return false;
        }
        files
            .read(&crate::report::round_file(copy, n))
            .is_some_and(|body| {
                first_line(&body) != line || switchboard_control::owner_notes::any_not_done(&body)
            })
    })
}

/// The first line with anything on it, trimmed, as Switchboard reads a
/// round file's verdict.
fn first_line(body: &str) -> &str {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

/// Per project: what Dispatch made in Switchboard for it, and the queue.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectState {
    /// The record's format; see `store::RECORD_VERSION`.
    pub version: u32,
    pub name: String,
    /// The Switchboard workspace named by the pipeline, once found or made.
    pub space: Option<String>,
    /// The queue's working set, once made.
    pub set: Option<String>,
    /// Ticket ids in the order they are taken from.
    pub queue: Vec<String>,
    /// Ids of the project's tickets that are closing: out of the queue,
    /// visited by every pass until their close is done.
    pub closing: Vec<String>,
    /// What the set last showed, so it is redrawn only on a change.
    pub shown: Vec<(String, String)>,
    /// The project's supervisor session and its workspace.
    pub supervisor: Supervision,
    /// The one request to Switchboard for the queue's working set
    /// (`set.new` or `set.sync`) in flight or last answered: this
    /// project's ledger for its view. Kept apart from `supervisor.op`,
    /// so a sync never waits on a Fresh, nor the reverse.
    pub view_op: Option<Operation>,
    /// The tree a deploy of a lane the ticket did not choose runs in:
    /// a detached worktree of the project's clone at its base, shared
    /// by every ticket and pipeline of the project. Recorded the first
    /// time it is made; from then on this path wins over the derived
    /// one, so a running deploy keeps its cwd when the root moves.
    pub base_tree: Option<PathBuf>,
}

/// A project's supervisor: where it works, the session now, the ones it
/// replaced, and the one request to Switchboard in flight for it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Supervision {
    /// The Switchboard project rooted at the workspace, made once.
    pub project: Option<String>,
    /// The workspace, recorded the first time it is set up.
    pub workspace: Option<PathBuf>,
    /// The session now, if one was made and not killed.
    pub current: Option<SupervisorRecord>,
    /// The sessions it replaced and the ones killed, oldest first.
    pub past: Vec<PastSupervisor>,
    /// Written by the port's `supervisor-fresh`; done and cleared by the
    /// runner.
    pub intent: Option<SupervisorIntent>,
    /// The one request to Switchboard in flight; this project's ledger.
    pub op: Option<Operation>,
    /// Why the last fresh, resume or kill failed, until one succeeds.
    pub error: Option<String>,
    /// Commands the supervisor was refused because its table does not
    /// allow them, newest last; only the last `REFUSALS_KEPT`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<Refusal>,
    /// Tickets whose events the runner types into the supervisor's pane.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subscriptions: Vec<Subscription>,
    /// The delivery written before it is sent and cleared by its reply.
    /// It is kept apart from `op` so a delivery never blocks a Fresh's
    /// creations, and the reverse.
    pub delivery: Option<Delivery>,
    /// Why the last delivery offered was not typed: the session's
    /// `prompt_refusal` or the failure, for `dispatch subscriptions`.
    /// Cleared by a typed delivery.
    pub delivery_waits: Option<String>,
    /// When `delivery_waits` last changed, or the app last refused
    /// `session.prompt` as unknown, in Unix ms.
    pub delivery_waits_ms: u64,
    /// Messages an orchestrating agent sent the supervisor through the
    /// owner channel, newest last. A queued one is kept until it is
    /// typed, dropped or withdrawn, and typed before any subscription
    /// burst; any other is kept for `ASK_RETAIN_MS`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<Ask>,
}

/// How many owner-channel messages may wait queued at once.
pub const ASKS_KEPT: usize = 20;

/// How long an owner-channel message that is no longer queued is kept,
/// from when it settled (else was typed): seven days. Dispatch cannot
/// tell when one was answered, so the clock covers all of them.
pub const ASK_RETAIN_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// One message to the supervisor through the owner channel: written
/// when it is accepted, typed into the pane when the supervisor is
/// ready, and confirmed once its header is seen in the supervisor's
/// transcript. The reply is not kept here: the transcript is its
/// durable copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    /// `ask-` and 12 hex digits; the pane sees it in the header.
    pub id: String,
    /// What the agent asked.
    pub text: String,
    /// Who sent it: `mcp:<device name>`.
    pub by: String,
    pub state: AskState,
    /// The supervisor session it was typed into, once typed.
    #[serde(default)]
    pub session: Option<String>,
    /// The delivery op it was typed under, once a delivery carries it.
    #[serde(default)]
    pub op: Option<String>,
    /// When it was accepted, in Unix ms.
    pub created_ms: u64,
    /// When its header was seen in the supervisor's transcript, in Unix
    /// ms; on a record from before `typed`, when it was typed.
    #[serde(default)]
    pub delivered_ms: Option<u64>,
    /// The sender's paired device id: only that device reads or
    /// withdraws it by id. `None` on a message from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The supervisor session it was accepted for. `None` (a message
    /// from before it was kept) means the current one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The conversation it was typed into: the resume handle the
    /// supervisor had when the delivery was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// That conversation's transcript file, read for the header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<std::path::PathBuf>,
    /// The transcript's length before the send: the header is looked
    /// for after it.
    #[serde(default)]
    pub mark: u64,
    /// When `session.prompt` answered that it was typed, in Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_ms: Option<u64>,
    /// When it became delivered, dropped or withdrawn, in Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_ms: Option<u64>,
    /// Why it was dropped, or why a typed one is not confirmed yet. A
    /// queued one's reason is read live, never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Ask {
    /// The supervisor session this message is for: `to`, else the
    /// project's current one.
    #[must_use]
    pub fn target<'a>(&'a self, current: Option<&'a str>) -> Option<&'a str> {
        self.to.as_deref().or(current)
    }

    /// When it stopped being queued, for the retention clock.
    #[must_use]
    pub fn settled_at(&self) -> Option<u64> {
        self.settled_ms.or(self.typed_ms).or(self.delivered_ms)
    }

    /// Mark it `state` at `now_ms` with `reason`, and drop its text: a
    /// settled message is kept only as a receipt.
    pub fn settle(&mut self, state: AskState, reason: Option<String>, now_ms: u64) {
        self.state = state;
        self.settled_ms = Some(now_ms);
        self.reason = reason;
        self.text.clear();
    }
}

/// Where an owner-channel message stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskState {
    /// Accepted, nothing typed yet; can be withdrawn.
    Queued,
    /// Keys sent to the supervisor's pane, not yet seen in its
    /// conversation; never typed again.
    Typed,
    /// Its header was seen in the supervisor's conversation.
    Delivered,
    /// The supervisor it was for was replaced or killed first.
    Dropped,
    /// The sender took it back while it was queued.
    Withdrawn,
}

impl AskState {
    /// The word the port and `brief` show.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Typed => "typed",
            Self::Delivered => "delivered",
            Self::Dropped => "dropped",
            Self::Withdrawn => "withdrawn",
        }
    }
}

/// One ticket a supervisor follows: the runner types its settled bursts
/// into the supervisor's pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// The ticket's id.
    pub ticket: String,
    /// The `--for` word; only `move` for now.
    pub what: String,
    /// The last seq delivered, or the log's tail when subscribed.
    pub since: u64,
    /// The Switchboard record id or `owner` that subscribed; for the
    /// reader only.
    pub by: String,
    /// When it was subscribed, in Unix ms.
    pub at_ms: u64,
    /// The supervisor already has the ticket's standing park: delivered,
    /// or standing when it subscribed. Cleared on a pass that reads the
    /// ticket as not parked. A park with no line of its own is made up
    /// from the record with seq 0 and the record's `updated_ms`, which
    /// every write moves, so neither its seq nor its time can mark it.
    pub park_seen: bool,
}

/// One delivery to the supervisor's pane, written before its
/// `session.prompt` is sent and settled by the reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    /// The request's op, sent again unchanged after a lost reply.
    pub op: String,
    /// The supervisor session it was typed into.
    pub session: String,
    /// What was typed: the header, each line, and the closing line.
    pub text: String,
    /// Each ticket in `text` and the highest seq of its lines there.
    pub through: Vec<(String, u64)>,
    /// Tickets whose close is in `text`: their subscription ends.
    pub closes: Vec<String>,
    /// Tickets whose park is in `text`: their `park_seen` is set.
    pub parks: Vec<String>,
    /// When it was written, in Unix ms.
    pub at_ms: u64,
    /// The owner-channel message this delivery types, instead of
    /// subscription lines; its settle marks the ask delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
}

/// How many refused commands a project's supervision keeps.
pub const REFUSALS_KEPT: usize = 20;

impl Supervision {
    /// Whether `session` is this project's supervisor, now or before.
    #[must_use]
    pub fn knows(&self, session: &str) -> bool {
        self.current.as_ref().is_some_and(|c| c.session == session)
            || self.past.iter().any(|p| p.session == session)
    }

    /// Whether the current session was seeded from something other than
    /// `table`; false with no session.
    #[must_use]
    pub fn seed_stale(&self, project: &str, table: &crate::pipeline::Supervisor) -> bool {
        self.current
            .as_ref()
            .is_some_and(|c| c.seed_hash != crate::supervisor::seed_hash(project, table))
    }
}

/// The supervisor session now. `session` is Switchboard's record id,
/// never a resume handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorRecord {
    /// Switchboard's record id of the session.
    pub session: String,
    /// The hash of the owner's inputs it was seeded from.
    pub seed_hash: String,
    /// When its `session.new` was sent, in Unix ms.
    pub created_ms: u64,
    /// The model its flags name, when the table set one.
    #[serde(default)]
    pub model: Option<String>,
}

/// A supervisor session that was replaced or killed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastSupervisor {
    /// Switchboard's record id of the session; still a supervisor's for
    /// the actor check.
    pub session: String,
    /// The hash it was seeded from.
    pub seed_hash: String,
    /// When it was asked for, in Unix ms.
    pub created_ms: u64,
    /// When it was killed or replaced, in Unix ms.
    pub replaced_ms: u64,
    /// `fresh`, or `kill: <reason>`.
    pub why: String,
}

/// What the runner is asked to do for the supervisor on its next pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SupervisorIntent {
    /// A new session, replacing the current one; the workspace is set
    /// up again only when it is missing.
    Fresh,
}

/// An active ticket with nothing on it, for tests.
#[cfg(test)]
pub(crate) fn blank() -> Ticket {
    Ticket {
        version: 0,
        id: "t".into(),
        project: "p".into(),
        source: SourceSnapshot {
            kind: "manual".into(),
            identity: "x".into(),
            pull_requests: Vec::new(),
            number: None,
            title: String::new(),
            body: String::new(),
            url: None,
            labels: vec![],
            taken_at_ms: 0,
            taken_by: None,
            key: None,
        },
        pipeline_fingerprint: String::new(),
        pipeline_file: PathBuf::new(),
        lanes: vec![],
        tree: None,
        stage: 0,
        attempts: vec![],
        decisions: vec![],
        ledger: vec![],
        processes: vec![],
        root_project: None,
        rework: BTreeMap::new(),
        refreshed_stage: None,
        pr_sync_due: false,
        tree_refreshed: None,
        state: TicketState::Active,
        state_by: None,
        close: CloseProgress::default(),
        restarts: vec![],
        restart: None,
        park_command: None,
        park_held: false,
        entered: vec![],
        holds: Vec::new(),
        services: Vec::new(),
        transcripts: BTreeMap::new(),
        bases: BTreeMap::new(),
        slot_given_up: false,
        slot_wait: None,
        created_ms: 0,
        updated_ms: 0,
    }
}

/// A chosen lane `name` cut at `/wt/<name>`, for tests.
#[cfg(test)]
pub(crate) fn chosen_lane(name: &str) -> LaneRecord {
    LaneRecord {
        name: name.into(),
        worktree: PathBuf::from(format!("/wt/{name}")),
        branch: "dispatch/1-x".into(),
        project: None,
        chosen: true,
        setup_done: false,
        base_sha: None,
        refreshed: None,
        pushed: None,
        removed: false,
        conflict: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::new_attempt;

    fn manual(key: Option<&str>) -> SourceSnapshot {
        SourceSnapshot {
            identity: key.unwrap_or("9f8e7d6c").into(),
            key: key.map(str::to_owned),
            ..blank().source
        }
    }

    fn github(number: u64) -> SourceSnapshot {
        SourceSnapshot {
            kind: "github".into(),
            identity: format!("o/r#{number}"),
            number: Some(number),
            ..blank().source
        }
    }

    #[test]
    fn a_key_round_trips_and_a_snapshot_without_one_reads_none() {
        let keyed = manual(Some("ABC-123"));
        let json = serde_json::to_value(&keyed).unwrap();
        assert_eq!(json["key"], "ABC-123");
        let back: SourceSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(back, keyed);

        let keyless = manual(None);
        let json = serde_json::to_value(&keyless).unwrap();
        assert!(json.get("key").is_none(), "an absent key is not written");
        let mut old = json.clone();
        old.as_object_mut().unwrap().remove("key");
        let back: SourceSnapshot = serde_json::from_value(old).unwrap();
        assert_eq!(back.key, None);
        assert_eq!(back, keyless);
    }

    #[test]
    fn a_manual_ticket_is_named_by_its_key_or_its_id_and_never_hash_zero() {
        let keyed = manual(Some("ABC-123"));
        assert_eq!(keyed.manual_name(), Some("ABC-123"));
        assert_eq!(keyed.label(), "ABC-123");
        assert_eq!(keyed.reference(), "ABC-123");

        let keyless = manual(None);
        assert_eq!(keyless.manual_name(), Some("9f8e7d6c"));
        assert_eq!(keyless.label(), "9f8e7d6c");
        assert_eq!(keyless.reference(), "9f8e7d6c");

        let issue = github(42);
        assert_eq!(issue.manual_name(), None);
        assert_eq!(issue.label(), "#42");
        assert_eq!(issue.reference(), "#42");

        let pr = SourceSnapshot {
            pull_requests: vec![PullRequestSource {
                lane: "api".into(),
                provider: "github".into(),
                repo: "o/r".into(),
                number: 7,
                url: "u".into(),
                branch: "feature".into(),
                base: "main".into(),
                remote: String::new(),
                local: String::new(),
                head: "abc".into(),
                title: "t".into(),
                seen: None,
                reported: None,
                moves: Vec::new(),
            }],
            ..github(7)
        };
        assert_eq!(pr.manual_name(), None);
        assert_eq!(pr.label(), "pr api/7");
        assert_eq!(pr.reference(), "#7");
    }

    fn pr_source(lane: &str, moves: Vec<HeadMove>, seen: Option<&str>) -> PullRequestSource {
        PullRequestSource {
            lane: lane.into(),
            provider: "github".into(),
            repo: "o/r".into(),
            number: 7,
            url: "u".into(),
            branch: "feature".into(),
            base: "main".into(),
            remote: "origin".into(),
            local: "pr/7".into(),
            head: "aaa".into(),
            title: "t".into(),
            seen: seen.map(|h| HeadReading {
                head: h.into(),
                at_ms: 5,
            }),
            reported: None,
            moves,
        }
    }

    fn head_move(from: &str, to: &str, at_ms: u64) -> HeadMove {
        HeadMove {
            stage: "review".into(),
            from: from.into(),
            to: to.into(),
            at_ms,
        }
    }

    #[test]
    fn a_pull_requests_ticket_head_is_its_last_move_and_moved_on_compares_the_fetch() {
        let taken = pr_source("api", Vec::new(), None);
        assert_eq!(taken.ticket_head(), "aaa");
        assert!(!taken.moved_on(), "nothing fetched yet");
        assert!(!pr_source("api", Vec::new(), Some("aaa")).moved_on());
        assert!(pr_source("api", Vec::new(), Some("bbb")).moved_on());
        let moved = pr_source("api", vec![head_move("aaa", "bbb", 10)], Some("bbb"));
        assert_eq!(moved.ticket_head(), "bbb");
        assert!(!moved.moved_on());
        // A provider's reading is never compared with the ticket's head.
        let mut reported = pr_source("api", Vec::new(), Some("aaa"));
        reported.reported = Some(HeadReading {
            head: "ccc".into(),
            at_ms: 6,
        });
        assert!(!reported.moved_on());
    }

    #[test]
    fn head_when_names_the_head_before_the_first_move_after_the_moment() {
        let mut t = blank();
        t.source.pull_requests = vec![
            pr_source(
                "api",
                vec![head_move("aaa", "bbb", 10), head_move("bbb", "ccc", 20)],
                None,
            ),
            pr_source("web", vec![head_move("xxx", "yyy", 15)], None),
        ];
        assert_eq!(t.head_when("api", 5), Some("aaa"));
        assert_eq!(
            t.head_when("api", 10),
            Some("aaa"),
            "made on the move's tick: before it"
        );
        assert_eq!(t.head_when("api", 12), Some("bbb"));
        assert_eq!(t.head_when("api", 25), None, "current");
        assert_eq!(t.head_when("web", 12), Some("xxx"));
        assert_eq!(t.head_when("root", 1), None, "no pull request in that lane");
    }

    #[test]
    fn inputs_come_from_the_latest_completed_attempt_that_wrote_them() {
        let mut t = blank();
        let attempt = |stage: &str, n: u32, state: AttemptState, path: &str| Attempt {
            session: Some(format!("s-{stage}-{n}")),
            ..new_attempt(
                stage,
                n,
                "root",
                AttemptKind::Agent,
                state,
                BTreeMap::from([("plan".to_owned(), PathBuf::from(path))]),
                0,
            )
        };
        t.attempts
            .push(attempt("plan", 1, AttemptState::Complete, "/a1/plan.md"));
        t.attempts.push(attempt(
            "plan",
            2,
            AttemptState::Failed { reason: "x".into() },
            "/a2/plan.md",
        ));
        assert_eq!(t.input("plan"), Some(&PathBuf::from("/a1/plan.md")));
        assert_eq!(t.input("notes"), None);
        assert_eq!(t.current_session().unwrap(), "s-plan-2");
        assert_eq!(t.attempts_of("plan").count(), 2);
        assert_eq!(Ticket::new_id().len(), 8);
    }

    #[test]
    fn the_plan_shown_is_an_open_review_copy_but_an_input_never_is() {
        let mut t = blank();
        let attempt = |stage: &str, kind: AttemptKind, state: AttemptState, path: &str| {
            new_attempt(
                stage,
                1,
                "root",
                kind,
                state,
                BTreeMap::from([("plan".to_owned(), PathBuf::from(path))]),
                0,
            )
        };
        let shown = |t: &Ticket| t.shown("plan").map(|(a, p)| (a.stage.clone(), p.clone()));
        let at = |stage: &str, path: &str| Some((stage.to_owned(), PathBuf::from(path)));
        t.attempts.push(attempt(
            "plan",
            AttemptKind::Agent,
            AttemptState::Complete,
            "/plan/1/plan.md",
        ));
        t.attempts.push(attempt(
            "review-plan",
            AttemptKind::Workflow,
            AttemptState::Running,
            "/review/1/plan.md",
        ));
        assert_eq!(shown(&t), at("review-plan", "/review/1/plan.md"));
        assert_eq!(t.input("plan"), Some(&PathBuf::from("/plan/1/plan.md")));
        // A parked review's copy is not the plan going forward.
        for state in [
            AttemptState::Cancelled {
                reason: "parked".into(),
            },
            AttemptState::Failed { reason: "x".into() },
        ] {
            t.attempts[1].state = state;
            assert_eq!(shown(&t), at("plan", "/plan/1/plan.md"));
        }
        // A plan stage rerun after a finished review writes the newer file.
        t.attempts[1].state = AttemptState::Complete;
        assert_eq!(shown(&t), at("review-plan", "/review/1/plan.md"));
        t.attempts.push(attempt(
            "plan",
            AttemptKind::Agent,
            AttemptState::Complete,
            "/plan/2/plan.md",
        ));
        assert_eq!(shown(&t), at("plan", "/plan/2/plan.md"));
        // An open agent attempt is still not shown: only a review edits
        // its copy in place.
        t.attempts.push(attempt(
            "plan",
            AttemptKind::Agent,
            AttemptState::Running,
            "/plan/3/plan.md",
        ));
        assert_eq!(shown(&t), at("plan", "/plan/2/plan.md"));
        t.attempts.push(attempt(
            "review-plan",
            AttemptKind::Workflow,
            AttemptState::Starting,
            "/review/2/plan.md",
        ));
        assert_eq!(shown(&t), at("review-plan", "/review/2/plan.md"));
        assert_eq!(t.input("plan"), Some(&PathBuf::from("/plan/2/plan.md")));
        t.attempts[4].forgotten.insert(
            "plan".into(),
            Forgotten {
                at_ms: 1,
                why: "parked".into(),
            },
        );
        assert_eq!(shown(&t), at("plan", "/plan/2/plan.md"));
    }

    fn answered(name: &str, answer: &str, attempt: (&str, u32)) -> Decision {
        Decision {
            id: format!("d-{name}"),
            stage: attempt.0.into(),
            name: name.into(),
            kind: DecisionKind::Permission,
            question: String::new(),
            options: Vec::new(),
            recommendation: None,
            attempt: Some((attempt.0.into(), attempt.1)),
            state: DecisionState::Answered {
                answer: answer.into(),
                note: None,
                by: "you".into(),
                at_ms: 1,
                acted: true,
            },
            made_ms: 0,
            refusals: Vec::new(),
        }
    }

    fn revision(round: u32) -> Revision {
        Revision {
            round,
            by: "you".into(),
            at_ms: 1,
        }
    }

    /// `ReviewFiles` over a list of `(path, text)`.
    struct Files(Vec<(&'static str, &'static str)>);

    impl ReviewFiles for Files {
        fn read(&self, path: &Path) -> Option<String> {
            self.0
                .iter()
                .find(|(f, _)| Path::new(f) == path)
                .map(|(_, text)| (*text).to_owned())
        }

        fn rounds(&self, copy: &Path) -> Vec<u32> {
            let dir = copy.parent().unwrap_or_else(|| Path::new("/"));
            let names: Vec<String> = self
                .0
                .iter()
                .map(|(f, _)| Path::new(f))
                .filter(|f| f.parent() == Some(dir))
                .filter_map(|f| Some(f.file_name()?.to_str()?.to_owned()))
                .collect();
            crate::report::file_numbers(copy, names.iter().map(String::as_str))
        }
    }

    /// Each path holding some text that asks for changes.
    fn on_disk(paths: &[&'static str]) -> Files {
        Files(paths.iter().map(|p| (*p, "Change this.")).collect())
    }

    fn plan_review(n: u32, copy: &str, state: AttemptState) -> Attempt {
        new_attempt(
            "review-plan",
            n,
            "root",
            AttemptKind::Workflow,
            state,
            BTreeMap::from([("plan".to_owned(), PathBuf::from(copy))]),
            0,
        )
    }

    fn failed() -> AttemptState {
        AttemptState::Failed {
            reason: "review run gone".into(),
        }
    }

    #[test]
    fn a_failed_review_copy_is_revised_only_with_the_owners_round_on_disk() {
        let review = |n: u32, copy: &str| plan_review(n, copy, failed());
        let mut t = blank();
        let mut a = review(1, "/r/1/plan.md");
        a.revisions = vec![revision(2), revision(3)];
        t.decisions
            .push(answered("finalize", "revise", ("review-plan", 1)));
        // The latest round whose file is there counts.
        let found = t.revised_copy(
            &a,
            &on_disk(&[
                "/r/1/plan.md",
                "/r/1/plan.feedback-2.md",
                "/r/1/plan.feedback-3.md",
            ]),
        );
        assert_eq!(
            found,
            Some(RevisedCopy {
                from: 1,
                copy: "/r/1/plan.md".into(),
                owner: Some(OwnerText {
                    by: "you".into(),
                    round: 3,
                    text_file: "/r/1/plan.feedback-3.md".into(),
                }),
            })
        );
        // A refused or lost revise left no file: not revised.
        assert_eq!(t.revised_copy(&a, &on_disk(&["/r/1/plan.md"])), None);
        // A missing copy is not one to start from.
        assert_eq!(
            t.revised_copy(&a, &on_disk(&["/r/1/plan.feedback-3.md"])),
            None
        );
        // A restart cancels the answer; the revision still says it.
        let mut restarted = t.clone();
        restarted.decisions[0].state = DecisionState::Cancelled;
        assert_eq!(
            restarted.owner_text(&a, &on_disk(&["/r/1/plan.md", "/r/1/plan.feedback-3.md"])),
            Some((
                1,
                OwnerText {
                    by: "you".into(),
                    round: 3,
                    text_file: "/r/1/plan.feedback-3.md".into(),
                }
            ))
        );
        // A round 1 that carried nothing is a rerun's note.
        let mut noted = a.clone();
        noted.revisions = vec![revision(1)];
        assert_eq!(
            t.owner_text(
                &noted,
                &on_disk(&["/r/1/plan.md", "/r/1/plan.feedback-1.md"])
            ),
            None
        );
        // A rerun that carried the revise as its round 1, from an
        // attempt whose own round file is still there.
        t.attempts.push(a.clone());
        let mut b = review(2, "/r/2/plan.md");
        b.carried_from = Some(("review-plan".into(), 1));
        b.revisions = vec![revision(1)];
        let both = |extra: &[&'static str]| {
            let mut files = vec!["/r/1/plan.md", "/r/1/plan.feedback-3.md"];
            files.extend_from_slice(extra);
            on_disk(&files)
        };
        assert_eq!(
            t.revised_copy(&b, &both(&["/r/2/plan.md", "/r/2/plan.feedback-1.md"]))
                .and_then(|r| Some((r.from, r.owner?.round))),
            Some((1, 1))
        );
        assert_eq!(t.revised_copy(&b, &both(&["/r/2/plan.md"])), None);
        // Its source with no round file yields no owner text, so the
        // rerun's round 1 is not read as one.
        assert_eq!(
            t.revised_copy(
                &b,
                &on_disk(&["/r/1/plan.md", "/r/2/plan.md", "/r/2/plan.feedback-1.md"])
            ),
            None
        );
        // A note-only rerun has an owner round but carried nothing.
        b.carried_from = None;
        assert_eq!(
            t.revised_copy(&b, &both(&["/r/2/plan.md", "/r/2/plan.feedback-1.md"])),
            None
        );
        // An open review is not a failed one.
        a.state = AttemptState::Running;
        assert_eq!(
            t.revised_copy(&a, &on_disk(&["/r/1/plan.md", "/r/1/plan.feedback-3.md"])),
            None
        );
    }

    #[test]
    fn a_failed_review_with_an_answered_round_is_carried_unless_one_was_cut_short() {
        let t = blank();
        let a = plan_review(1, "/r/1/plan.md", failed());
        let carried = |files: Files| t.revised_copy(&a, &files);
        let automatic = Some(RevisedCopy {
            from: 1,
            copy: "/r/1/plan.md".into(),
            owner: None,
        });
        // An answered round, no owner revise, and round 2's prompt lost
        // before any feedback: carried.
        assert_eq!(
            carried(on_disk(&[
                "/r/1/plan.md",
                "/r/1/plan.feedback-1.md",
                "/r/1/plan.response-1.md",
            ])),
            automatic
        );
        // Round 2 asked for changes and the planner never answered: cut
        // short.
        let cut = on_disk(&[
            "/r/1/plan.md",
            "/r/1/plan.feedback-1.md",
            "/r/1/plan.response-1.md",
            "/r/1/plan.feedback-2.md",
        ]);
        assert_eq!(t.revised_copy(&a, &cut), None);
        assert_eq!(cut_round(&a, &cut), Some(2));
        // Converged with the default line: carried, the line is not a
        // cut-short round.
        let converged = Files(vec![
            ("/r/1/plan.md", "plan"),
            ("/r/1/plan.feedback-1.md", "Change this."),
            ("/r/1/plan.response-1.md", "Done."),
            ("/r/1/plan.feedback-2.md", "\n  No further feedback.  \n"),
        ]);
        assert_eq!(t.revised_copy(&a, &converged), automatic);
        // With a custom line, read from the attempt.
        let mut custom = a.clone();
        custom.no_feedback = Some("NOTHING MORE".into());
        let files = Files(vec![
            ("/r/1/plan.md", "plan"),
            ("/r/1/plan.feedback-1.md", "Change this."),
            ("/r/1/plan.response-1.md", "Done."),
            ("/r/1/plan.feedback-2.md", "NOTHING MORE\n"),
        ]);
        assert!(t.revised_copy(&custom, &files).is_some());
        // ... which the default line does not match.
        assert_eq!(t.revised_copy(&a, &files), None);
        // A round 1 that found nothing answered nothing: not carried.
        let nothing = Files(vec![
            ("/r/1/plan.md", "plan"),
            ("/r/1/plan.feedback-1.md", "No further feedback."),
        ]);
        assert_eq!(t.revised_copy(&a, &nothing), None);
        // Rounds past a gap are seen: a notes-box round 2 wrote only its
        // response, and round 3 was cut short.
        let gap = on_disk(&[
            "/r/1/plan.md",
            "/r/1/plan.response-1.md",
            "/r/1/plan.feedback-3.md",
        ]);
        assert_eq!(cut_round(&a, &gap), Some(3));
        assert_eq!(t.revised_copy(&a, &gap), None);
        // A round the app held on an owner's note `not done`, whatever
        // its first line, left unanswered: cut short, not converged.
        let held = Files(vec![
            ("/r/1/plan.md", "plan"),
            ("/r/1/plan.feedback-1.md", "Change this."),
            ("/r/1/plan.response-1.md", "Done."),
            (
                "/r/1/plan.feedback-2.md",
                "No further feedback.\n\n## Owner's notes\n\n- N1 (reviewer): not done: step 3\n",
            ),
        ]);
        assert_eq!(cut_round(&a, &held), Some(2));
        assert_eq!(t.revised_copy(&a, &held), None);
        let done = Files(vec![
            ("/r/1/plan.md", "plan"),
            ("/r/1/plan.feedback-1.md", "Change this."),
            ("/r/1/plan.response-1.md", "Done."),
            (
                "/r/1/plan.feedback-2.md",
                "No further feedback.\n\n## Owner's notes\n\n- N1 (reviewer): done: step 3\n",
            ),
        ]);
        assert_eq!(cut_round(&a, &done), None);
    }

    #[test]
    fn an_automatic_carry_is_never_read_as_the_owners_revise() {
        let mut t = blank();
        // A revise refused or lost: answered, no round file.
        let mut a = plan_review(1, "/r/1/plan.md", failed());
        a.revisions = vec![revision(2)];
        t.decisions
            .push(answered("finalize", "revise", ("review-plan", 1)));
        t.attempts.push(a.clone());
        let mut b = plan_review(2, "/r/2/plan.md", failed());
        b.carried_from = Some(("review-plan".into(), 1));
        t.attempts.push(b.clone());
        let files = on_disk(&[
            "/r/1/plan.md",
            "/r/1/plan.feedback-1.md",
            "/r/1/plan.response-1.md",
            "/r/2/plan.md",
            "/r/2/plan.feedback-1.md",
            "/r/2/plan.response-1.md",
        ]);
        // The first attempt is carried for its answered round, with no
        // owner.
        assert_eq!(t.revised_copy(&a, &files).map(|r| r.owner), Some(None));
        // Its failed rerun's `feedback-1` is the new reviewer's, not the
        // owner's: carried, with no owner.
        assert_eq!(
            t.revised_copy(&b, &files).map(|r| (r.from, r.owner)),
            Some((2, None))
        );
        assert_eq!(t.owner_text(&b, &files), None);
    }

    #[test]
    fn a_restart_bars_a_discarded_review_and_every_one_before_it() {
        let files = on_disk(&[
            "/r/1/plan.md",
            "/r/1/plan.feedback-1.md",
            "/r/1/plan.response-1.md",
            "/r/2/plan.md",
            "/r/2/plan.feedback-1.md",
            "/r/2/plan.response-1.md",
            "/r/3/plan.md",
            "/r/3/plan.feedback-1.md",
            "/r/3/plan.response-1.md",
        ]);
        let cancelled = |reason: &str| AttemptState::Cancelled {
            reason: reason.into(),
        };
        // An open review a restart's park cancelled is carried.
        let mut t = blank();
        let parked = plan_review(1, "/r/1/plan.md", cancelled("restarting at review-plan"));
        t.attempts.push(parked.clone());
        assert!(t.revised_copy(&parked, &files).is_some());
        // A completed one a restart discarded or superseded is not, and
        // neither is a failed one older than it.
        for reason in [
            "discarded by restart at review-plan",
            "discarded by restart at review-plan: redo it",
            "superseded by restart at plan",
            "superseded by rerun from implement",
        ] {
            let mut t = blank();
            let older = plan_review(1, "/r/1/plan.md", failed());
            let gone = plan_review(2, "/r/2/plan.md", cancelled(reason));
            let newer = plan_review(3, "/r/3/plan.md", failed());
            t.attempts = vec![older.clone(), gone.clone(), newer.clone()];
            assert_eq!(t.revised_copy(&gone, &files), None, "{reason}");
            assert_eq!(t.revised_copy(&older, &files), None, "{reason}");
            // A review run after the restart carries normally.
            assert!(t.revised_copy(&newer, &files).is_some(), "{reason}");
            assert_eq!(
                t.carried_review("review-plan", "root", "plan", &files)
                    .map(|(a, _)| a.n),
                Some(3)
            );
            t.attempts.pop();
            assert_eq!(
                t.carried_review("review-plan", "root", "plan", &files),
                None,
                "{reason}"
            );
        }
    }

    #[test]
    fn a_restart_that_discards_the_plan_bars_the_reviews_copied_from_it() {
        let files = on_disk(&[
            "/r/1/plan.md",
            "/r/1/plan.feedback-2.md",
            "/r/2/plan.md",
            "/r/2/plan.response-1.md",
        ]);
        let plan = |n, state| {
            new_attempt(
                "plan",
                n,
                "root",
                AttemptKind::Agent,
                state,
                BTreeMap::from([("plan".to_owned(), PathBuf::from("/plan.md"))]),
                0,
            )
        };
        let mut revised = plan_review(1, "/r/1/plan.md", failed());
        revised.revisions = vec![revision(2)];
        for reason in [
            "discarded by restart at plan",
            "superseded by restart at plan",
        ] {
            let mut t = blank();
            t.attempts = vec![plan(1, AttemptState::Complete), revised.clone()];
            assert!(t.revised_copy(&revised, &files).is_some());
            t.attempts[0].state = AttemptState::Cancelled {
                reason: reason.into(),
            };
            assert_eq!(t.revised_copy(&revised, &files), None, "{reason}");
            // Still barred while the new plan is being written.
            t.attempts.push(plan(2, failed()));
            assert_eq!(t.revised_copy(&revised, &files), None, "{reason}");
            // A review of the new plan carries normally.
            t.attempts[2].state = AttemptState::Complete;
            let next = plan_review(2, "/r/2/plan.md", failed());
            t.attempts.push(next.clone());
            assert!(t.revised_copy(&next, &files).is_some(), "{reason}");
        }
    }

    #[test]
    fn a_revised_failed_copy_is_shown_but_never_an_input() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("plan.md");
        let round = dir.path().join("plan.feedback-2.md");
        std::fs::write(&copy, "revised").unwrap();
        let mut t = blank();
        t.attempts.push(new_attempt(
            "plan",
            1,
            "root",
            AttemptKind::Agent,
            AttemptState::Complete,
            BTreeMap::from([("plan".to_owned(), PathBuf::from("/plan/1/plan.md"))]),
            0,
        ));
        let mut a = new_attempt(
            "review-plan",
            1,
            "root",
            AttemptKind::Workflow,
            AttemptState::Failed { reason: "x".into() },
            BTreeMap::from([("plan".to_owned(), copy.clone())]),
            0,
        );
        a.revisions = vec![revision(2)];
        t.attempts.push(a);
        t.decisions
            .push(answered("finalize", "revise", ("review-plan", 1)));
        let shown = |t: &Ticket| t.shown("plan").map(|(_, p)| p.clone());
        assert_eq!(shown(&t), Some(PathBuf::from("/plan/1/plan.md")));
        std::fs::write(&round, "# The owner's objection\n\nfix it\n").unwrap();
        assert_eq!(shown(&t), Some(copy));
        assert_eq!(t.input("plan"), Some(&PathBuf::from("/plan/1/plan.md")));
    }

    #[test]
    fn a_message_outcome_says_which_message_the_branch_keeps() {
        let fix = |answer: &str, to: Option<&str>, failed: Option<&str>| Rewrite {
            mode: Commits::Fold,
            before: "head0001".into(),
            after: Some("fold0001".into()),
            from: 2,
            to: 1,
            skipped: None,
            stale: vec![StaleMessage {
                index: 0,
                subject: "A".into(),
                names: vec!["old_name".into()],
            }],
            message: Some(MessageFix {
                answer: answer.into(),
                from: "fold0001".into(),
                to: to.map(Into::into),
                failed: failed.map(Into::into),
                ..MessageFix::default()
            }),
            author: None,
            at_ms: 1,
        };
        let outcome = |r: Rewrite| r.message_outcome().unwrap();
        let still = Some("the rewritten message still names `old_name`");
        assert_eq!(outcome(fix("rewrite", None, None)), "being rewritten");
        assert_eq!(
            outcome(fix("rewrite", Some("word0001"), None)),
            "rewritten, fold000 → word000"
        );
        assert_eq!(
            outcome(fix("accept", Some("word0001"), still)),
            "rewritten, fold000 → word000, but the rewritten message still names `old_name`; kept as rewritten"
        );
        assert_eq!(
            outcome(fix("accept", None, Some("no file"))),
            "rewrite failed: no file; kept as written"
        );
        assert_eq!(outcome(fix("accept", None, None)), "kept as written");
    }

    #[test]
    fn a_ticket_closes_by_hand_when_parked_or_active_with_nothing_open() {
        let mut t = blank();
        assert!(t.closable() && !t.trees_retryable());
        t.attempts.push(new_attempt(
            "plan",
            1,
            "root",
            AttemptKind::Agent,
            AttemptState::Running,
            BTreeMap::new(),
            0,
        ));
        assert!(!t.closable(), "an open attempt is parked first");
        t.state = TicketState::Parked {
            reason: "by hand".into(),
        };
        assert!(t.closable());
        for state in [
            TicketState::Parking {
                reason: String::new(),
            },
            TicketState::Closing {
                reason: String::new(),
            },
            TicketState::Closed {
                reason: String::new(),
            },
        ] {
            t.state = state;
            assert!(!t.closable(), "{:?}", t.state);
        }
        assert!(!t.trees_retryable(), "closed with its trees removed");
        t.close.trees_kept = Some("it has changes".into());
        assert!(t.trees_retryable());
    }
}
