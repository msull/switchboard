//! Git, for the lanes: Dispatch's clones and their fetches, a worktree
//! per ticket, branch heads and merge bases, rebases and pushes, whether
//! a tree is clean, commits replayed into a folded history and a branch
//! moved onto it. Fixed argv only; nothing from a ticket is spliced into a
//! command line.

use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::child::{child_command, command};
use crate::clone::{self, CloneJob, CloneState};
use crate::history::{self, Commit, Group};
use crate::ticket::CheckGroup;

/// What a pipeline command may touch. The adapter turns this into the
/// platform's mechanism; the scheduler never sees a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confine {
    /// Directories the command may write under, besides the base set
    /// the adapter always allows (the system temp directory, the
    /// devices a shell needs, a linked worktree's own git directory).
    pub writable: Vec<PathBuf>,
    /// Whether the command may reach off this machine. Loopback stays
    /// open under `Deny`, so a test can talk to a service it started.
    pub network: Network,
}

/// Whether a confined command may open connections off this machine,
/// as a pipeline spells it: `allow` or `deny`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// Any connection.
    #[default]
    Allow,
    /// Loopback only.
    Deny,
}

pub trait Repo: Send {
    /// A clone of `url` at `dir`, started off the pass if it is not
    /// there yet: `Waiting` while a clone runs, `Ready` once `dir` is
    /// complete. `job` is the clone's job directory (`crate::clone`).
    /// It spawns, reads and renames; it never waits on a clone that runs.
    /// A clone it kills (stopped, or with a job file it could not write)
    /// makes it wait up to `KILLED_GROUP_WAIT` for that process group to
    /// be gone.
    fn ensure_clone(&mut self, url: &str, dir: &Path, job: &Path) -> Result<CloneState>;
    /// `core.hooksPath=.githooks` stored in the clone at `dir` when its
    /// checkout has a `.githooks` directory and the clone has no value of
    /// its own, so a commit in any of its worktrees runs that worktree's
    /// copy of the project's hooks.
    fn enable_hooks(&mut self, dir: &Path) -> Result<()>;
    /// `git fetch <remote> --prune` in `dir`, so a cut starts from what
    /// the remote has now. Stopped, and an error, when it stalls or takes
    /// longer than the runner allows one network call.
    fn fetch(&mut self, dir: &Path, remote: &str) -> Result<()>;
    /// `remote` in `dir` points at `url`: added, or its URL set.
    fn ensure_remote(&mut self, dir: &Path, remote: &str, url: &str) -> Result<()>;
    /// A GitHub pull request's head fetched from `remote` in `dir` as
    /// `<remote>/pr/<number>`, whichever fork it comes from. Limited as
    /// `fetch` is.
    fn fetch_pull(&mut self, dir: &Path, remote: &str, number: u64) -> Result<()>;
    /// `git worktree add <dir> -b <branch> <start>` in `repo`, where
    /// `start` is a ref like `origin/main`.
    fn worktree_add(&mut self, repo: &Path, dir: &Path, branch: &str, start: &str) -> Result<()>;
    /// Whether `refs/heads/<branch>` exists in `repo`.
    fn branch_exists(&self, repo: &Path, branch: &str) -> Result<bool>;
    /// Commits on `branch` that `start` does not have, read locally.
    fn branch_ahead(&self, repo: &Path, branch: &str, start: &str) -> Result<u64>;
    /// `git branch -D <branch>`: only for a branch with nothing beyond its
    /// start. Git refuses one checked out in a worktree, and so does this.
    fn delete_branch(&mut self, repo: &Path, branch: &str) -> Result<()>;
    /// `git branch -m <from> <to>`, never `-M`: an existing `to` is refused.
    fn rename_branch(&mut self, repo: &Path, from: &str, to: &str) -> Result<()>;
    /// `git worktree add <dir> <branch>`: the existing branch at its head.
    fn worktree_checkout(&mut self, repo: &Path, dir: &Path, branch: &str) -> Result<()>;
    /// `git checkout <branch>` inside the existing tree at `dir`: a lane
    /// left detached put back on its branch. Git refuses when a local
    /// change would be overwritten, and so does this.
    fn checkout_branch(&mut self, dir: &Path, branch: &str) -> Result<()>;
    /// The commit `rev` names in `dir`.
    fn rev_parse(&self, dir: &Path, rev: &str) -> Result<String>;
    /// The merge base of `a` and `b` in `dir`.
    fn merge_base(&self, dir: &Path, a: &str, b: &str) -> Result<String>;
    /// A worktree of `repo` at `dir` on `branch` as `remote` has it,
    /// tracking it: someone else's branch, checked out to be looked at.
    /// A local branch of that name left by an earlier ticket is reset
    /// to the remote's.
    fn worktree_track(&mut self, repo: &Path, dir: &Path, branch: &str, remote: &str)
    -> Result<()>;
    /// Whether `dir` is a finished worktree of `repo` with `branch`
    /// checked out: the same common git directory, that branch, a tree.
    fn is_worktree_of(&self, repo: &Path, dir: &Path, branch: &str) -> Result<bool>;
    fn head(&self, dir: &Path) -> Result<String>;
    fn is_clean(&self, dir: &Path) -> Result<bool>;
    /// Whether `dir` has a rebase stopped part way, of either backend.
    fn rebase_in_progress(&self, dir: &Path) -> Result<bool>;
    /// The commit `branch` names when it is what `dir` has checked out;
    /// `None` when `HEAD` is detached (a stopped rebase, a hand
    /// `checkout --detach`) or on another branch.
    fn branch_head(&self, dir: &Path, branch: &str) -> Result<Option<String>>;
    /// Commits `onto` has that `HEAD` at `dir` does not. It counts from
    /// `HEAD`, so it is the branch's count only when `branch_head`
    /// returned `Some`.
    fn behind(&self, dir: &Path, onto: &str) -> Result<u64>;
    /// `git rebase <onto>` at `dir`, made as Dispatch when git has no
    /// committer identity. A stop, on a conflict or for another reason,
    /// is aborted and leaves the tree as it was; `Err` is a rebase
    /// already in progress or git not running at all.
    fn rebase_onto(&mut self, dir: &Path, onto: &str) -> Result<Rebased>;
    /// `git rebase --onto <onto> <from>` at `dir`: only the commits of
    /// `from..HEAD` are replayed, so a base's own commits stay behind
    /// after it was squashed, rebased or force-pushed. A stop is aborted
    /// as `rebase_onto`'s is.
    fn rebase_from(&mut self, dir: &Path, onto: &str, from: &str) -> Result<Rebased>;
    /// Whether `a` is an ancestor of `b` (or the same commit) in `dir`:
    /// `git merge-base --is-ancestor`.
    fn is_ancestor(&self, dir: &Path, a: &str, b: &str) -> Result<bool>;
    /// The commits of `base..head` whose replay onto `onto` conflicts,
    /// oldest first, read without touching the tree or any ref: each
    /// commit is merged onto the result of the one before, so once one
    /// conflicts the rest are read against a tree with its markers.
    fn conflicting_commits(
        &self,
        dir: &Path,
        base: &str,
        head: &str,
        onto: &str,
    ) -> Result<Vec<String>>;
    /// The files a merge of `head` and `onto` conflicts in, read the way
    /// a provider decides whether a pull request can merge, without
    /// touching the tree or any ref; empty when it merges cleanly.
    fn conflicting_files(&self, dir: &Path, head: &str, onto: &str) -> Result<Vec<String>>;
    /// `git push --force-with-lease` of `branch` to `remote` from `dir`,
    /// replacing the remote branch only while it is at `expected`. Limited
    /// as `fetch` is; a push that was stopped is an error, and whether it
    /// reached the remote is not known.
    fn push_with_lease(
        &mut self,
        dir: &Path,
        remote: &str,
        branch: &str,
        expected: &str,
    ) -> Result<Push>;
    /// Bytes free on the volume holding `dir`, for the preflight that
    /// keeps a full disk from failing an attempt.
    fn free_bytes(&self, dir: &Path) -> Result<u64>;
    /// Whether `port` can be bound on this machine: on `0.0.0.0`, on
    /// `127.0.0.1`, and on `[::1]` when IPv6 is up. A dev server bound
    /// to any of them, or to the wildcard, makes it busy.
    fn port_free(&self, port: u16) -> bool;
    /// Whether something on `localhost:<port>` answers `GET <path>` with
    /// an HTTP status line, whatever the status.
    fn answers_http(&self, port: u16, path: &str) -> bool;
    /// Move a worktree of `repo` from `from` to `to`, git's own records
    /// of it included.
    fn worktree_move(&mut self, repo: &Path, from: &Path, to: &Path) -> Result<()>;
    /// Re-point `repo` at its worktree now at `dir`, after the tree was
    /// moved by something other than git (a parent directory moved).
    fn worktree_repair(&mut self, repo: &Path, dir: &Path) -> Result<()>;
    /// `git worktree remove <dir>` in `repo`, never forced: git refuses a
    /// tree with modified or untracked files, and so does this, whatever
    /// the repository's `status.showUntrackedFiles` says (with `no`, git's
    /// own check would delete untracked files). Ignored files, empty
    /// directories and FIFOs, which status never lists, go with the tree.
    /// A directory deleted by hand is removed from the clone's records
    /// the same way, and one git no longer lists as a worktree is
    /// success. Never `git worktree prune`: that would also forget every
    /// other tree whose directory is missing right now, such as one on a
    /// volume that is not mounted. The branch stays.
    fn worktree_remove(&mut self, repo: &Path, dir: &Path) -> Result<()>;
    /// A worktree of `repo` at `dir` with `HEAD` detached at `commit`:
    /// `git worktree add --detach` when `dir` is not one of `repo`'s
    /// trees (an entry whose directory is gone is removed first), else
    /// `git checkout --detach` in it, which git refuses when a local
    /// change would be overwritten. Never creates a branch.
    fn worktree_detached(&mut self, repo: &Path, dir: &Path, commit: &str) -> Result<()>;
    /// What `git status` reports in `dir`, every untracked file listed
    /// on its own, as paths relative to `dir`. A nested repository is
    /// reported once at its own path. Read-only.
    fn changes(&self, dir: &Path) -> Result<Vec<PathBuf>>;
    /// `changes` with each path's two-letter status code. Read-only.
    fn status(&self, dir: &Path) -> Result<Vec<Change>>;
    /// The `origin` remote of the repository holding `dir`, if it has one.
    fn remote_url(&self, dir: &Path) -> Result<Option<String>>;
    /// What the branch at `dir` adds over `base`: the commits, one per
    /// line, then the files changed, for a person to read.
    fn summary(&self, dir: &Path, base: &str) -> Result<String>;
    /// Run `argv` in `dir` with `env` set; nonzero exit is an error.
    fn run(&mut self, dir: &Path, argv: &[String], env: &[(String, String)]) -> Result<()>;
    /// `run` under `confine`. `Ok` is the header line saying what the
    /// command ran under (an empty `argv` runs nothing, as with `run`,
    /// and still gets the header); an `Err` starts with it, then the
    /// command's stderr, which ends with any writes the sandbox refused.
    fn run_confined(
        &mut self,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        confine: &Confine,
    ) -> Result<String>;
    /// Start a check (a command gate) in `dir` as a child of the runner,
    /// in its own process group so a kill reaches its descendants, its
    /// output appended to `log`, under `key` for polling. Nothing from a
    /// template reaches the command line; values go in `env`. A
    /// non-empty `outer` (`switchboard-env exec --`) is put in front of
    /// the command as it is spawned.
    fn start_check(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        outer: &[String],
    ) -> Result<()>;
    /// `start_check` under `confine`: the log starts with a header line
    /// saying what the check runs under, and a failed check's log ends
    /// with any writes the sandbox refused. `outer` goes outside the
    /// confinement, so it can reach Switchboard's socket while the
    /// command itself stays confined.
    #[allow(clippy::too_many_arguments)]
    fn start_check_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        confine: &Confine,
        outer: &[String],
    ) -> Result<()>;
    /// `None` while the check runs, `Some(Ok(code))` once it exited, and
    /// `Some(Err)` for a check this runner never started, or one it can
    /// no longer wait on. A check this runner started stays its own after
    /// an error, so `adopt_check` answers `Known` for it and `kill_check`
    /// still stops it; only a previous runner's check can be adopted.
    fn poll_check(&mut self, key: &str) -> Option<Result<i32>>;
    /// A command reviewer: like a check, with stdout and stderr kept
    /// apart, since the stdout is its findings.
    fn start_reviewer(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
    ) -> Result<()>;
    /// `start_reviewer` under `confine`; the header and any refused
    /// writes go to `stderr`, so the findings on `stdout` stay clean.
    #[allow(clippy::too_many_arguments)]
    fn start_reviewer_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
        confine: &Confine,
    ) -> Result<()>;
    /// Kill a running check or reviewer and its descendants, if this
    /// runner started it. A check already killed gets no second signal;
    /// `escalate_check` is the step-up.
    fn kill_check(&mut self, key: &str);
    /// After `kill_check` or an `adopt_check` that answered `Killed`:
    /// true once nothing of the check is left (its process group has no
    /// member) or this runner neither started nor adopted it (a restart
    /// lost it). False while the check or anything in its group still
    /// runs.
    fn check_gone(&mut self, key: &str) -> bool;
    /// SIGKILL to the group of a check `kill_check` stopped, sent once and
    /// only if the group still has a member; the group is forgotten after.
    fn escalate_check(&mut self, key: &str);
    /// SIGKILL to the whole group of a check this runner started or an
    /// `adopt_check` took up, the leader reaped if it is this runner's
    /// child, and then a short blocking wait for the group to empty.
    /// True once it is empty, or when this runner holds nothing under
    /// `key`; false when members are still there after the wait. Unlike
    /// `kill_check` and `escalate_check`, it returns only after the wait,
    /// so the caller may record the command as ended.
    fn destroy_check(&mut self, key: &str) -> bool;
    /// The process group of a check or reviewer this runner started.
    fn check_group(&self, key: &str) -> Option<CheckGroup>;
    /// A check or command reviewer a previous runner started and left
    /// running, signalled by its recorded group if it is still ours.
    /// `vouched` says the caller holds a kill of this group by an
    /// earlier runner of this ticket younger than the stop limit, which
    /// lets a leaderless group be killed again: a pgid cannot be reused
    /// while any member lives, and that kill proved the group ours. The
    /// one hole is the group emptying, its id going to a new leader
    /// that exits and leaves members, all within the limit. A leader
    /// whose start time `ps` cannot read counts as gone here.
    fn adopt_check(&mut self, key: &str, group: &CheckGroup, vouched: bool) -> Adopted;
    /// Whether a group a previous runner started may still be running a
    /// command of ours; sends no signal. A gate-only command lost to a
    /// restart is waited for through this, never stopped.
    fn group_running(&self, key: &str, group: &CheckGroup) -> bool;
    /// The process group `pid` leads, with its start time, so a later
    /// `group_running` can tell the group from one that reused the id;
    /// `None` when the process is gone or its start time unreadable.
    fn group_of(&self, pid: u32) -> Option<CheckGroup>;
    /// The commits of `base..head` in `dir`, oldest first.
    fn commits(&self, dir: &Path, base: &str, head: &str) -> Result<Vec<Commit>>;
    /// The tree `rev` names in `dir`.
    fn tree(&self, dir: &Path, rev: &str) -> Result<String>;
    /// The change `base..head` replayed as one onto `onto`, read without
    /// touching the tree or any ref: the tree that leaves, `None` when it
    /// conflicts. Two changes are the same when their replays onto one
    /// commit give one tree, which `git patch-id` cannot say: it hashes
    /// context lines, and ignores whitespace.
    fn replayed_tree(
        &self,
        dir: &Path,
        base: &str,
        head: &str,
        onto: &str,
    ) -> Result<Option<String>>;
    /// `groups` built as new commits on `onto`, in the object database
    /// only: the new head is returned and nothing moves. Each group's
    /// commit keeps the author and committer of its `author_of`. A pick
    /// that does not apply is an error naming it.
    fn replay(&mut self, dir: &Path, onto: &str, groups: &[Group]) -> Result<String>;
    /// The branch checked out at `dir` moved from `old` to `new`, and
    /// refused when it is not at `old` or `dir` has no branch checked
    /// out. The index and files are left alone: the caller moves only
    /// between heads with the same tree.
    fn set_head(&mut self, dir: &Path, new: &str, old: &str) -> Result<()>;
    /// The branch checked out at `dir` reset to `to` with `git reset
    /// --keep`: refused when `dir` has no branch checked out, when its
    /// head is not `expected_from`, or when git would lose a change in
    /// the tree. Local; nothing is fetched or pushed.
    fn reset_branch(&mut self, dir: &Path, to: &str, expected_from: &str) -> Result<()>;
    /// The ref `name` in the repository at `dir` set to `commit`, so the
    /// commit stays reachable after its branch moves away: a no-op when
    /// the ref already names it. Local; nothing is fetched or pushed.
    fn keep_ref(&mut self, dir: &Path, name: &str, commit: &str) -> Result<()>;
    /// Whether `remote`'s copy of the branch checked out at `dir`, as
    /// last fetched or pushed, holds a commit of `base..head`. No fetch.
    fn published(&self, dir: &Path, remote: &str, base: &str, head: &str) -> Result<bool>;
    /// The size of `base..head` in `dir`: its commits, and the files and
    /// lines its diff changes. Read in Dispatch's clone, which outlives
    /// the ticket's trees.
    fn range_size(&self, dir: &Path, base: &str, head: &str) -> Result<RangeSize>;
    /// The files the tree at `head` differs in from the tree at `base`,
    /// in `dir`, with rename detection off so a rename lists its old
    /// path and its new one. Read-only.
    fn changed_files(&self, dir: &Path, base: &str, head: &str) -> Result<Vec<String>>;
    /// The names among `names` that neither the diff of `rev` against its
    /// parent nor the tree at `head` has, as `history::occurs` and
    /// `history::is_path` judge them. Read-only.
    fn absent(&self, dir: &Path, rev: &str, head: &str, names: &[String]) -> Result<Vec<String>>;
}

/// How big a range of commits is, as a report shows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct RangeSize {
    /// Commits in `base..head`.
    pub commits: u32,
    /// Files the range's diff changes.
    pub files: u32,
    /// Lines the diff adds.
    pub insertions: u32,
    /// Lines the diff removes.
    pub deletions: u32,
}

/// `git diff --shortstat`'s line read as numbers: ` 3 files changed, 10
/// insertions(+), 2 deletions(-)`, any part of which may be absent.
fn parse_shortstat(line: &str) -> (u32, u32, u32) {
    let mut out = (0, 0, 0);
    for part in line.split(',') {
        let mut words = part.split_whitespace();
        let Some(n) = words.next().and_then(|n| n.parse().ok()) else {
            continue;
        };
        match words.next() {
            Some(w) if w.starts_with("file") => out.0 = n,
            Some(w) if w.starts_with("insertion") => out.1 = n,
            Some(w) if w.starts_with("deletion") => out.2 = n,
            _ => {}
        }
    }
    out
}

/// What `adopt_check` found under a recorded group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adopted {
    /// This runner already holds the key: nothing to adopt.
    Known,
    /// Nothing of ours is left under the id, or nothing there can be
    /// shown to be ours (its leader started at another time, or is gone
    /// or could not be read and the caller did not vouch for the
    /// group); the record's group can go.
    Gone,
    /// Ours and still running: TERM sent to the group, which
    /// `check_gone` and `escalate_check` now follow under `key`.
    Killed,
}

/// What a leased push did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// The remote branch moved to the local head.
    Pushed,
    /// The remote branch was already at the local head; git wrote
    /// nothing and did not check the lease.
    UpToDate,
    /// The lease refused it: the remote branch is not at `expected`, or
    /// does not exist.
    Refused,
}

/// The `git` on the PATH, and the checks this runner has started.
#[derive(Debug, Default)]
pub struct GitCli {
    checks: std::collections::HashMap<String, std::process::Child>,
    /// Checks killed whose process group may still have members, by key:
    /// the group id, which is the killed child's pid.
    killed: std::collections::HashMap<String, u32>,
    /// Clones this runner spawned, by the directory they make. An entry
    /// stays until its job is taken up or fails, after the wrapper is
    /// reaped too: the rest of its group may outlive it.
    clones: std::collections::HashMap<PathBuf, std::process::Child>,
    /// Arguments put after `--quiet` on every clone: none, but for a
    /// test that holds one with an upload-pack of its own.
    clone_extra: Vec<String>,
    /// How long a fetch or a push may take.
    net: NetLimits,
    /// The process groups of the fetches and pushes it stopped; it exists
    /// only so tests can check that each group is gone.
    #[cfg(test)]
    stopped: Vec<u32>,
}

/// How long a git call to a remote may take. A field of `GitCli`, so a
/// test sets its own.
#[derive(Debug, Clone, Copy)]
struct NetLimits {
    /// How long a connection may stay silent before git or ssh gives up
    /// by itself. Neither sees every stall: a TLS handshake that is never
    /// answered is one they miss.
    stall: Duration,
    /// How long the whole call may take, the reading of what it printed
    /// included: the one limit that always holds.
    cap: Duration,
    /// Between TERM and KILL. Git removes its lock files on TERM; one
    /// left by a KILL fails the next fetch.
    grace: Duration,
}

impl Default for NetLimits {
    fn default() -> Self {
        Self {
            stall: Duration::from_secs(60),
            cap: Duration::from_secs(300),
            grace: Duration::from_secs(5),
        }
    }
}

/// Whether process group `pgid` has a member. Signal 0 delivers nothing;
/// `kill` succeeds only if some process in the group could be signalled.
/// A command, not a syscall, since the crate forbids `unsafe`.
pub(crate) fn group_alive(pgid: u32) -> bool {
    command("kill")
        .args(["-0", "--", &format!("-{pgid}")])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// When process `pid` started, as `ps` prints it with the locale and the
/// zone fixed, so every runner on the machine prints the same text for
/// the same process; `None` if there is no such process or `ps` could
/// not say.
pub(crate) fn leader_started(pid: u32) -> Option<String> {
    let out = command("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

impl GitCli {
    /// A clone into `job`'s staging directory spawned, and its
    /// `job.json` written.
    fn start_clone(&mut self, url: &str, dir: &Path, job: &Path) -> Result<()> {
        clone::remove_job(job)?;
        clone::make_job_dir(job)?;
        let err = std::fs::File::create(clone::stderr_file(job))
            .with_context(|| format!("create {}", clone::stderr_file(job).display()))?;
        let ssh = ssh_command(job);
        let child = clone_command(url, job, &ssh, &self.clone_extra)
            .stderr(err)
            .spawn()
            .with_context(|| format!("start a clone of {url}"))?;
        let pid = child.id();
        self.clones.insert(dir.to_path_buf(), child);
        let written = clone::write_job(
            job,
            &CloneJob {
                pid,
                started: leader_started(pid),
                ours: true,
                since_ms: crate::epoch_ms(std::time::SystemTime::now()),
            },
        );
        if let Err(e) = written {
            self.discard_clone(pid, dir, job);
            return Err(e.context("write the clone's job"));
        }
        log::info!("{}: cloning {url} (process group {pid})", dir.display());
        Ok(())
    }

    /// A clone whose wrapper wrote `exit`: on 0 marked complete and
    /// moved to `dir`, else its job removed and git's stderr returned.
    fn take_up(&mut self, dir: &Path, job: &Path) -> Result<CloneState> {
        // The wrapper writes `exit` as its last act, so this wait ends
        // at once.
        self.reap(dir);
        let status = clone::read_exit(job).unwrap_or_default();
        if status != "0" {
            let said = clone::stderr_tail(job);
            clone::remove_job(job)?;
            bail!("git clone exited {status}: {said}");
        }
        let staging = clone::staging(job);
        std::fs::write(clone::marker(&staging), "")
            .with_context(|| format!("mark {}", staging.display()))?;
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&staging, dir)
            .with_context(|| format!("move {} to {}", staging.display(), dir.display()))?;
        clone::remove_job(job)?;
        log::info!("{}: cloned", dir.display());
        // The project's `.githooks` become the clone's hooks path only
        // now, so no hook from the fetched tree ran during the clone.
        self.enable_hooks(dir)?;
        Ok(CloneState::Ready)
    }

    /// This runner's clone child for `dir` waited for, if it holds one.
    fn reap(&mut self, dir: &Path) {
        if let Some(mut child) = self.clones.remove(dir) {
            let _ = child.wait();
        }
    }

    /// A clone's group killed and its job removed, warning (naming the
    /// job) on what could not be done. The wrapper is reaped before the
    /// wait because on Linux an unreaped child still counts as a member
    /// of its group. The removal waits for the group to be gone: `kill`
    /// only sends, and a `git clone` still dying keeps writing into
    /// `repo/`, which fails the removal (spike
    /// `20261212-1227-clone-kill-race`). It is tried even when the wait
    /// runs out.
    fn discard_clone(&mut self, pid: u32, dir: &Path, job: &Path) {
        kill_group(pid);
        self.reap(dir);
        if !wait_group_gone(pid, KILLED_GROUP_WAIT) {
            log::warn!(
                "{}: the killed clone's process group {pid} outlived {} ms; removing its job anyway",
                job.display(),
                KILLED_GROUP_WAIT.as_millis()
            );
        }
        if let Err(e) = clone::remove_job(job) {
            log::warn!(
                "{}: the killed clone's job is left for the next look: {e:#}",
                job.display()
            );
        }
    }

    /// Forget every killed group that is now empty, so an entry nothing
    /// reads back (a reviewer, a failed round's checks) does not outlive
    /// its group by more than one port call.
    fn sweep_killed(&mut self) {
        self.killed.retain(|_, pgid| group_alive(*pgid));
    }

    /// A check's spawn, confined or not: its output appended to `log`,
    /// the header first when it is confined, and `outer` in front of
    /// whatever confines it.
    #[allow(clippy::too_many_arguments)]
    fn spawn_check(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        confine: Option<&Confine>,
        outer: &[String],
    ) -> Result<()> {
        if argv.is_empty() {
            bail!("a check with no command");
        }
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .with_context(|| format!("open {}", log.display()))?;
        let argv = with_header(argv, confine, &mut out)?;
        let argv: Vec<String> = outer.iter().cloned().chain(argv).collect();
        let err = out.try_clone()?;
        self.spawn(key, dir, &argv, env, out, err)
    }

    /// A reviewer's spawn, confined or not: the header, when confined,
    /// goes to `stderr`.
    #[allow(clippy::too_many_arguments)]
    fn spawn_reviewer(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
        confine: Option<&Confine>,
    ) -> Result<()> {
        if argv.is_empty() {
            bail!("a reviewer with no command");
        }
        let out = std::fs::File::create(stdout)
            .with_context(|| format!("create {}", stdout.display()))?;
        let mut err = std::fs::File::create(stderr)
            .with_context(|| format!("create {}", stderr.display()))?;
        let argv = with_header(argv, confine, &mut err)?;
        self.spawn(key, dir, &argv, env, out, err)
    }

    /// `argv` in `dir` as the leader of its own process group, kept under
    /// `key` for polling.
    fn spawn(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        out: std::fs::File,
        err: std::fs::File,
    ) -> Result<()> {
        let (program, rest) = argv
            .split_first()
            .expect("spawn_check and spawn_reviewer refuse an empty argv");
        let mut cmd = child_command(program, env);
        cmd.args(rest)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(err)
            .process_group(0);
        let child = cmd
            .spawn()
            .with_context(|| format!("start {program} in {}", dir.display()))?;
        self.checks.insert(key.to_owned(), child);
        Ok(())
    }
}

/// `argv` as it is spawned under `confine`, its header line written to
/// `to` first; `argv` unchanged when there is no `confine`.
fn with_header(
    argv: &[String],
    confine: Option<&Confine>,
    to: &mut std::fs::File,
) -> Result<Vec<String>> {
    use std::io::Write as _;
    let Some(confine) = confine else {
        return Ok(argv.to_vec());
    };
    let (wrapped, header) = crate::confine::wrap(argv, confine)?;
    writeln!(to, "{header}")?;
    Ok(wrapped)
}

/// A `core.hooksPath` that names no directory, so a git call carrying it
/// runs no hook.
const NO_HOOKS: &str = "/nonexistent/switchboard-no-hooks";

/// A `git` command with the caller's own `GIT_*` variables removed: run
/// from a hook, those point at the hook's repository, not ours. It also
/// runs no hook: a project's hooks are for the agent's and the owner's
/// commits, and Dispatch's own worktree adds, rebases, ref moves and
/// pushes would otherwise fire its `post-checkout`, `pre-rebase`,
/// `reference-transaction` and `pre-push`.
fn git() -> Command {
    let mut cmd = command("git");
    cmd.args(["-c", &format!("core.hooksPath={NO_HOOKS}")]);
    remove_git_env(&mut cmd);
    cmd
}

/// The caller's own `GIT_*` variables removed from `cmd`.
fn remove_git_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
}

/// The wrapper a clone runs under: git's exit status is written to the
/// file named by `$0` (a temp file, then a rename), so a runner that did
/// not spawn the clone, and cannot wait on it, still learns how it ended.
const CLONE_WRAPPER: &str = r#""$@"; s=$?; printf %s "$s" > "$0.tmp" && mv "$0.tmp" "$0""#;

/// The clone of `url` into `job`'s staging directory, under the wrapper,
/// as the leader of its own process group, so it outlives a stopped
/// runner and a later one can adopt it. It cannot wait on a terminal
/// prompt: git's own is off, and ssh runs `ssh` (the configured
/// `core.sshCommand` when there is one) in batch mode, so ssh asks for
/// nothing, not even through `SSH_ASKPASS`. Git's own askpass program
/// and its credential helpers still work.
fn clone_command(url: &str, job: &Path, ssh: &str, extra: &[String]) -> Command {
    let mut cmd = command("sh");
    cmd.arg("-c")
        .arg(CLONE_WRAPPER)
        .arg(clone::exit_file(job))
        .args(["git", "-c", &format!("core.hooksPath={NO_HOOKS}")])
        .args(["clone", "--quiet"])
        .args(extra)
        .arg(url)
        .arg(clone::staging(job));
    remove_git_env(&mut cmd);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", format!("{ssh} -o BatchMode=yes"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .process_group(0);
    cmd
}

/// The `core.sshCommand` git would use, read from `dir`, else `ssh`.
fn ssh_command(dir: &Path) -> String {
    git()
        .args(["config", "--get", "core.sshCommand"])
        .current_dir(dir)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ssh".to_owned())
}

/// Whether process group `pgid` has a member stopped (state `T`), as
/// one that opened `/dev/tty` from the background is.
fn group_stopped(pgid: u32) -> bool {
    let Ok(out) = command("ps")
        .args(["-A", "-o", "pgid=,state="])
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).lines().any(|l| {
        let mut f = l.split_whitespace();
        f.next().and_then(|g| g.parse::<u32>().ok()) == Some(pgid)
            && f.next().is_some_and(|st| st.starts_with('T'))
    })
}

/// `kill -KILL -- -<pgid>`.
fn kill_group(pgid: u32) {
    let _ = command("kill")
        .args(["-KILL", "--", &format!("-{pgid}")])
        .stderr(std::process::Stdio::null())
        .output();
}

/// `kill -TERM -- -<pgid>`.
fn term_group(pgid: u32) {
    let _ = command("kill")
        .args(["-TERM", "--", &format!("-{pgid}")])
        .stderr(Stdio::null())
        .output();
}

/// How long a killed group is waited for, before a clone's job is
/// removed or a stopped network call returns: about nine times the
/// longest wait measured under load (220 ms; spike `20261212-1227-clone-kill-race`).
const KILLED_GROUP_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether process group `pgid` has no member left within `limit`,
/// polled every 10 ms.
fn wait_group_gone(pgid: u32, limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if !group_alive(pgid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The pid of a live `git clone` into `dir` or `staging` that nothing
/// recorded, from the process listing.
fn unrecorded_clone(dir: &Path, staging: &Path) -> Result<Option<u32>> {
    let out = command("ps")
        .args(["-A", "-ww", "-o", "pid=,args="])
        .output()
        .context("list processes")?;
    if !out.status.success() {
        bail!(
            "listing processes exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| clone::clone_line_pid(l, dir, staging)))
}

/// Whether a clone at `dir` with no marker, and no clone running into
/// it, is complete: `HEAD` names a commit, a local branch exists, or a
/// worktree is registered. Only a clone git answers no to on all three
/// has nothing Dispatch made in it. `Err` when git cannot read it.
fn legacy_complete(dir: &Path) -> Result<bool> {
    let git_dir = dir.join(".git");
    let heads = output(git().arg("--git-dir").arg(&git_dir).args([
        "for-each-ref",
        "--count=1",
        "refs/heads",
    ]))
    .with_context(|| format!("git cannot read the clone at {}", dir.display()))?;
    if !heads.is_empty() {
        return Ok(true);
    }
    let head = git()
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["rev-parse", "--verify", "-q", "HEAD"])
        .output()
        .with_context(|| format!("git in {}", dir.display()))?;
    match head.status.code() {
        Some(0) => return Ok(true),
        Some(1) => {}
        _ => bail!(
            "git cannot read the clone at {}: {}",
            dir.display(),
            String::from_utf8_lossy(&head.stderr).trim()
        ),
    }
    Ok(std::fs::read_dir(git_dir.join("worktrees")).is_ok_and(|mut d| d.next().is_some()))
}

/// `git -C <dir>`, as `git` makes it.
fn git_in(dir: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = git();
    cmd.arg("-C").arg(dir);
    cmd
}

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().with_context(|| format!("run {cmd:?}"))?;
    if !out.status.success() {
        bail!(
            "{cmd:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// How a git call to a remote ended.
#[derive(Debug)]
enum Ran {
    /// Git exited by itself, whatever its status.
    Done(Output),
    /// It was still running when its time ran out, and was stopped.
    Stopped {
        stderr: Vec<u8>,
        /// The process group it led.
        pgid: u32,
    },
}

/// `cmd`, a git call to a remote, set up to give up by itself when the
/// connection goes silent, and to ask for nothing: git's own prompt is
/// off and ssh runs in batch mode, as for a clone (`clone_command`). It
/// leads a process group of its own, so the helpers it starts can be
/// stopped with it. `ssh` is the ssh command git would use.
fn limit_network(cmd: &mut Command, limits: &NetLimits, ssh: &str) {
    // A zero would turn each of these settings off.
    let stall = limits.stall.as_secs().max(1);
    // `ConnectTimeout` covers a server that never sends its banner,
    // `ServerAlive*` one that goes silent after it; neither covers both
    // (spike `20261218-2326-fetch-stall`).
    let alive = (stall / 4).max(1);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            format!(
                "{ssh} -o BatchMode=yes -o ConnectTimeout={stall} \
                 -o ServerAliveInterval={alive} -o ServerAliveCountMax=4"
            ),
        )
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1000")
        .env("GIT_HTTP_LOW_SPEED_TIME", stall.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
}

/// What a child prints on one pipe, read on a thread of its own so a
/// full pipe never blocks the child. The thread ends at the pipe's end,
/// or at the first thing it reads after this is dropped.
struct PipeReader {
    chunks: Receiver<Vec<u8>>,
    got: Vec<u8>,
    ended: bool,
}

impl PipeReader {
    fn new(mut pipe: impl std::io::Read + Send + 'static) -> Self {
        let (tx, chunks) = channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self {
            chunks,
            got: Vec::new(),
            ended: false,
        }
    }

    /// Takes in what was read so far; whether the pipe has ended. A
    /// bounded number of chunks, so a child that prints without end cannot
    /// hold the caller here past its limit.
    fn poll(&mut self) -> bool {
        for _ in 0..1024 {
            if self.ended {
                break;
            }
            match self.chunks.try_recv() {
                Ok(chunk) => self.got.extend(chunk),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.ended = true,
            }
        }
        self.ended
    }
}

/// `done` asked every 10 ms until it holds or `limit` has passed;
/// whether it held.
fn held_within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The process group `child` leads stopped: TERM, up to `grace` for it to
/// go, then KILL and up to `KILLED_GROUP_WAIT`. Reaps `child`. A child
/// the kernel will not let go of is left behind rather than waited on.
fn stop_group(child: &mut std::process::Child, grace: Duration) {
    let pgid = child.id();
    let mut gone = || matches!(child.try_wait(), Ok(Some(_))) && !group_alive(pgid);
    term_group(pgid);
    if held_within(grace, &mut gone) {
        return;
    }
    kill_group(pgid);
    if !held_within(KILLED_GROUP_WAIT, gone) {
        log::warn!("process group {pgid} is still there after a KILL");
    }
}

/// `cmd`, a git call to a remote, run under `limits`; `ssh` as for
/// `limit_network`. The cap covers git's exit and the end of both its
/// pipes, since a helper that outlives git can hold one open. When it
/// passes, the group is stopped, and the pipes get `KILLED_GROUP_WAIT`
/// more: a process that left the group may still hold one, and its reader
/// is then left to end by itself. Git's own exit status counts when it
/// had exited before the cap.
fn network_output(mut cmd: Command, limits: &NetLimits, ssh: &str) -> Result<Ran> {
    limit_network(&mut cmd, limits, ssh);
    let deadline = Instant::now() + limits.cap;
    let mut child = cmd.spawn().context("start git")?;
    let pgid = child.id();
    let mut stdout = PipeReader::new(child.stdout.take().context("git's stdout")?);
    let mut stderr = PipeReader::new(child.stderr.take().context("git's stderr")?);
    let mut pause = Duration::from_millis(10);
    // Whether the group may still hold a member we own. Once git is reaped
    // and the group is seen empty, its id is free for a stranger's group,
    // so it is never signalled after that.
    let mut group_left = true;
    let status = loop {
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(e) => {
                stop_group(&mut child, limits.grace);
                return Err(e).context("wait for git");
            }
        };
        if let Some(status) = status {
            // Both are polled before they are combined: `&&` would skip
            // the second whenever the first is still open, and its pipe
            // would fill.
            let out_done = stdout.poll();
            let err_done = stderr.poll();
            if out_done && err_done {
                return Ok(Ran::Done(Output {
                    status,
                    stdout: stdout.got,
                    stderr: stderr.got,
                }));
            }
            group_left = group_left && group_alive(pgid);
            // `group_alive` starts a process, so a pipe held open for
            // long is asked about less and less often.
            pause = (pause * 2).min(Duration::from_millis(200));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break status;
        }
        std::thread::sleep(pause.min(left));
    };
    if group_left {
        stop_group(&mut child, limits.grace);
    }
    held_within(KILLED_GROUP_WAIT, || {
        let out_done = stdout.poll();
        let err_done = stderr.poll();
        out_done && err_done
    });
    Ok(match status {
        Some(status) => Ran::Done(Output {
            status,
            stdout: stdout.got,
            stderr: stderr.got,
        }),
        None => Ran::Stopped {
            stderr: stderr.got,
            pgid,
        },
    })
}

/// The last three lines git printed before it was stopped, in brackets
/// after a space; empty when it printed none.
fn last_lines(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(" ({})", lines[lines.len().saturating_sub(3)..].join("; "))
}

/// The error for `what`, a git call to a remote that exited by itself
/// and did not do its work. It names the call, not the command: that
/// would put the ssh command and the limits in front of git's message.
fn network_failure(what: &str, out: &Output) -> anyhow::Error {
    anyhow::anyhow!(scrub_userinfo(&format!(
        "{what} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// `text` with the `user[:password]@` of every URL in it removed: git
/// repeats a remote's URL in its errors.
fn scrub_userinfo(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + "://".len());
        clean.push_str(before);
        let host_end = after
            .find(|c: char| c == '/' || c == '\'' || c == '"' || c.is_whitespace())
            .unwrap_or(after.len());
        let user_end = after[..host_end].rfind('@').map_or(0, |i| i + 1);
        rest = &after[user_end..];
    }
    clean.push_str(rest);
    clean
}

/// How a rebase Dispatch ran ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rebased {
    /// The branch sits on the new base.
    Done,
    /// It stopped with unmerged files; it was aborted.
    Conflict,
    /// Git stopped for another reason (a commit it could not write, a
    /// file in the way): the last lines it printed. It was aborted.
    Failed(String),
}

/// The identity a commit Dispatch writes itself carries, and a rebase's
/// committer when git has none of its own.
const DISPATCH_NAME: &str = "dispatch";
/// The email beside `DISPATCH_NAME`.
const DISPATCH_EMAIL: &str = "dispatch@localhost";

/// What a failed `git rebase` printed, for a log line or a question:
/// the last few lines that are not blank and not a `hint:`. Under the
/// merge backend a failed pick ends in hints that push git's own error
/// out of any tail, and they advise continuing a rebase Dispatch aborts.
fn rebase_message(stderr: &str, status: std::process::ExitStatus) -> String {
    let lines: Vec<&str> = stderr
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("hint:"))
        .collect();
    if lines.is_empty() {
        return format!("git rebase exited {status}");
    }
    lines[lines.len().saturating_sub(10)..].join("; ")
}

impl GitCli {
    /// `git <args>` in `dir`, a call to a remote, under this runner's
    /// limits. `what` names it for a log line and an error.
    fn network(&mut self, dir: &Path, what: &str, args: &[&str]) -> Result<Ran> {
        let mut cmd = git_in(dir);
        cmd.args(args);
        let ran = network_output(cmd, &self.net, &ssh_command(dir))
            .with_context(|| scrub_userinfo(what))?;
        if let Ran::Stopped { pgid, .. } = &ran {
            log::warn!(
                "{}: {} timed out after {:?}; process group {pgid} was stopped",
                dir.display(),
                scrub_userinfo(what),
                self.net.cap
            );
            #[cfg(test)]
            self.stopped.push(*pgid);
        }
        Ok(ran)
    }

    /// A fetch through `network`, an error unless git says it worked.
    fn network_fetch(&mut self, dir: &Path, what: &str, args: &[&str]) -> Result<()> {
        match self.network(dir, what, args)? {
            Ran::Done(out) if out.status.success() => Ok(()),
            Ran::Done(out) => Err(network_failure(what, &out)),
            Ran::Stopped { stderr, .. } => bail!(scrub_userinfo(&format!(
                "{what} timed out after {:?} and was stopped{}; if the next fetch reports a lock file, it is left for you to remove",
                self.net.cap,
                last_lines(&stderr)
            ))),
        }
    }

    /// `git rebase <args>` at `dir`, aborted when it stops.
    fn rebase(&self, dir: &Path, args: &[&str]) -> Result<Rebased> {
        // A rebase someone else began is theirs: starting another would
        // fail, and aborting on that failure would throw their work away.
        if self.rebase_in_progress(dir)? {
            bail!("a rebase is already in progress at {}", dir.display());
        }
        let mut cmd = git_in(dir);
        // A replayed pick is written as the committer, and a machine with
        // no identity (a bare CI runner, `user.useConfigOnly`) cannot
        // write one. A machine that has one keeps it: the env pair would
        // override `user.*` and `committer.*` alike.
        let ident = git_in(dir)
            .args(["var", "GIT_COMMITTER_IDENT"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("git var GIT_COMMITTER_IDENT")?;
        if !ident.success() {
            log::info!(
                "{}: git has no committer identity; the rebase commits as {DISPATCH_NAME} <{DISPATCH_EMAIL}>",
                dir.display()
            );
            cmd.env("GIT_COMMITTER_NAME", DISPATCH_NAME)
                .env("GIT_COMMITTER_EMAIL", DISPATCH_EMAIL);
        }
        // `--merge` over a clone's own `rebase.backend=apply`, which stops
        // on an intentionally empty commit and leaves `HEAD` detached when
        // a pick cannot be written. `--no-rerere-autoupdate` keeps a
        // replayed resolution's unmerged entries, which tell a conflict
        // from any other stop.
        let out = cmd
            .args(["rebase", "--merge", "--no-rerere-autoupdate"])
            .args(args)
            .output()
            .context("git rebase")?;
        if out.status.success() {
            return Ok(Rebased::Done);
        }
        // Read before the abort, which clears the index.
        let unmerged = git_in(dir)
            .args(["ls-files", "-u"])
            .output()
            .is_ok_and(|o| !o.stdout.is_empty());
        // `output`, not `status`: a rebase that never started makes the
        // abort print "no rebase in progress" into the runner's pane.
        let _ = git_in(dir).args(["rebase", "--abort"]).output();
        if unmerged {
            return Ok(Rebased::Conflict);
        }
        Ok(Rebased::Failed(rebase_message(
            &String::from_utf8_lossy(&out.stderr),
            out.status,
        )))
    }
}

impl Repo for GitCli {
    fn ensure_clone(&mut self, url: &str, dir: &Path, job: &Path) -> Result<CloneState> {
        // `.git` is never the test for a clone this code makes: it is
        // there from the start. The marker is written only on success.
        if clone::marker(dir).exists() {
            clone::remove_job(job)?;
            // A clone made before Dispatch set the hooks path gets it now.
            // Best effort: a clone that works must still be cut from.
            let _ = self.enable_hooks(dir);
            return Ok(CloneState::Ready);
        }
        // Reaped first, so a finished child is not read as a live group.
        if let Some(child) = self.clones.get_mut(dir) {
            let _ = child.try_wait();
        }
        if clone::exit_file(job).exists() {
            return self.take_up(dir, job);
        }
        if let Some(j) = clone::read_job(job) {
            if clone::alive(&j) {
                if j.ours && group_stopped(j.pid) {
                    // A job that cannot be removed now is removed by the
                    // next call for this directory; the reason the
                    // ticket parks with stays the prompt.
                    self.discard_clone(j.pid, dir, job);
                    bail!(
                        "the clone stopped waiting on a terminal prompt (a passphrase, a host key or a password) and was killed; \
                         a clone runs with no terminal, so use an ssh agent, a keychain or a credential helper"
                    );
                }
                return Ok(CloneState::Waiting);
            }
            // The wrapper may have written `exit` since the first look.
            if clone::exit_file(job).exists() {
                return self.take_up(dir, job);
            }
            clone::remove_job(job)?;
            let mine = self.clones.contains_key(dir);
            self.reap(dir);
            if mine {
                // Not cleaned up and started again: a clone killed over
                // and over would restart in a loop.
                bail!("the clone ended with no exit status (was its process group killed?)");
            }
            log::info!(
                "{}: an earlier clone (pid {}) ended with no exit status; its job is removed",
                dir.display(),
                j.pid
            );
        }
        if let Some(pid) = unrecorded_clone(dir, &clone::staging(job))? {
            // Not proven ours, and its group may be a shell's: waited
            // on, never signalled.
            log::info!(
                "{}: a clone nothing recorded is running (pid {pid}); waiting for it",
                dir.display()
            );
            clone::make_job_dir(job)?;
            clone::write_job(
                job,
                &CloneJob {
                    pid,
                    started: leader_started(pid),
                    ours: false,
                    since_ms: crate::epoch_ms(std::time::SystemTime::now()),
                },
            )?;
            return Ok(CloneState::Waiting);
        }
        if dir.join(".git").exists() {
            if legacy_complete(dir)? {
                std::fs::write(clone::marker(dir), "")
                    .with_context(|| format!("mark {}", dir.display()))?;
                let _ = self.enable_hooks(dir);
                return Ok(CloneState::Ready);
            }
            log::info!(
                "{}: an unfinished clone with nothing checked out or branched; removed to clone again",
                dir.display()
            );
            std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))?;
        } else if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
            bail!("{} exists, is not empty and is not a clone", dir.display());
        }
        self.start_clone(url, dir, job)?;
        Ok(CloneState::Waiting)
    }

    fn enable_hooks(&mut self, dir: &Path) -> Result<()> {
        if !dir.join(".git").exists() {
            return Ok(());
        }
        // The clone's checkout is never updated, so a `.githooks` added
        // upstream after the clone shows only in the fetched default branch.
        let on_default = git_in(dir)
            .args(["cat-file", "-e", "origin/HEAD:.githooks"])
            .output()
            .with_context(|| format!("git in {}", dir.display()))?
            .status
            .success();
        if !on_default && !dir.join(".githooks").is_dir() {
            return Ok(());
        }
        // `--local` reads the stored value, not the `-c` override `git()`
        // adds; an owner's own setting is kept.
        let stored = git_in(dir)
            .args(["config", "--local", "--get", "core.hooksPath"])
            .output()
            .with_context(|| format!("git in {}", dir.display()))?;
        if stored.status.success() {
            return Ok(());
        }
        // Relative, so each linked worktree resolves it against its own
        // top level and runs its own checked-out hooks.
        output(git_in(dir).args(["config", "--local", "core.hooksPath", ".githooks"]))?;
        Ok(())
    }

    fn fetch(&mut self, dir: &Path, remote: &str) -> Result<()> {
        self.network_fetch(
            dir,
            &format!("fetch of {remote}"),
            &["fetch", "--quiet", "--prune", remote],
        )
    }

    fn ensure_remote(&mut self, dir: &Path, remote: &str, url: &str) -> Result<()> {
        let known = git_in(dir)
            .args(["remote", "get-url", remote])
            .output()
            .with_context(|| format!("git in {}", dir.display()))?;
        let verb = if known.status.success() {
            "set-url"
        } else {
            "add"
        };
        output(git_in(dir).args(["remote", verb, remote, url]))?;
        Ok(())
    }

    fn fetch_pull(&mut self, dir: &Path, remote: &str, number: u64) -> Result<()> {
        self.network_fetch(
            dir,
            &format!("fetch of pull request {number} from {remote}"),
            &[
                "fetch",
                "--quiet",
                remote,
                &format!("+refs/pull/{number}/head:refs/remotes/{remote}/pr/{number}"),
            ],
        )
    }

    fn worktree_add(&mut self, repo: &Path, dir: &Path, branch: &str, start: &str) -> Result<()> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        output(
            git_in(repo)
                .args(["worktree", "add"])
                .arg(dir)
                .args(["-b", branch, start]),
        )?;
        Ok(())
    }

    fn branch_exists(&self, repo: &Path, branch: &str) -> Result<bool> {
        // A nonzero exit means the ref is absent, not that git failed.
        let out = git_in(repo)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .with_context(|| format!("git in {}", repo.display()))?;
        Ok(out.status.success())
    }

    fn branch_ahead(&self, repo: &Path, branch: &str, start: &str) -> Result<u64> {
        let count = output(git_in(repo).args([
            "rev-list",
            "--count",
            &format!("{start}..refs/heads/{branch}"),
        ]))?;
        count
            .parse()
            .with_context(|| format!("rev-list --count printed {count:?}"))
    }

    fn delete_branch(&mut self, repo: &Path, branch: &str) -> Result<()> {
        output(git_in(repo).args(["branch", "-D", branch]))?;
        Ok(())
    }

    fn rename_branch(&mut self, repo: &Path, from: &str, to: &str) -> Result<()> {
        output(git_in(repo).args(["branch", "-m", from, to]))?;
        Ok(())
    }

    fn worktree_checkout(&mut self, repo: &Path, dir: &Path, branch: &str) -> Result<()> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        output(git_in(repo).args(["worktree", "add"]).arg(dir).arg(branch))?;
        Ok(())
    }

    fn checkout_branch(&mut self, dir: &Path, branch: &str) -> Result<()> {
        output(git_in(dir).args(["checkout", "--quiet", branch]))?;
        Ok(())
    }

    fn worktree_track(
        &mut self,
        repo: &Path,
        dir: &Path,
        branch: &str,
        remote: &str,
    ) -> Result<()> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        output(git_in(repo).args(["worktree", "add"]).arg(dir).args([
            "--track",
            "-B",
            branch,
            &format!("{remote}/{branch}"),
        ]))?;
        Ok(())
    }

    fn rev_parse(&self, dir: &Path, rev: &str) -> Result<String> {
        output(git_in(dir).args(["rev-parse", "--verify", rev]))
    }

    fn merge_base(&self, dir: &Path, a: &str, b: &str) -> Result<String> {
        output(git_in(dir).args(["merge-base", a, b]))
    }

    fn is_worktree_of(&self, repo: &Path, dir: &Path, branch: &str) -> Result<bool> {
        if !tree_of(repo, dir)? {
            return Ok(false);
        }
        let head = output(git_in(dir).args(["rev-parse", "--abbrev-ref", "HEAD"]))?;
        Ok(head == branch)
    }

    fn head(&self, dir: &Path) -> Result<String> {
        output(git_in(dir).args(["rev-parse", "HEAD"]))
    }

    fn is_clean(&self, dir: &Path) -> Result<bool> {
        let status = output(git_in(dir).args(["status", "--porcelain"]))?;
        Ok(status.is_empty())
    }

    fn rebase_in_progress(&self, dir: &Path) -> Result<bool> {
        // `--git-path` answers relative to `dir` in a main checkout and
        // absolute in a linked worktree; `join` takes both.
        for state in ["rebase-merge", "rebase-apply"] {
            let path = output(git_in(dir).args(["rev-parse", "--git-path", state]))?;
            if dir.join(path.trim()).exists() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn branch_head(&self, dir: &Path, branch: &str) -> Result<Option<String>> {
        let out = git_in(dir)
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .with_context(|| format!("git symbolic-ref in {}", dir.display()))?;
        match out.status.code() {
            Some(0) => {}
            // Detached.
            Some(1) => return Ok(None),
            _ => bail!(
                "git symbolic-ref in {} exited {}: {}",
                dir.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
        let full = format!("refs/heads/{branch}");
        if String::from_utf8_lossy(&out.stdout).trim() != full {
            return Ok(None);
        }
        output(git_in(dir).args(["rev-parse", &full])).map(Some)
    }

    fn behind(&self, dir: &Path, onto: &str) -> Result<u64> {
        let out = output(git_in(dir).args(["rev-list", "--count", &format!("HEAD..{onto}")]))?;
        out.trim()
            .parse()
            .with_context(|| format!("rev-list printed {out:?}"))
    }

    fn rebase_onto(&mut self, dir: &Path, onto: &str) -> Result<Rebased> {
        self.rebase(dir, &[onto])
    }

    fn rebase_from(&mut self, dir: &Path, onto: &str, from: &str) -> Result<Rebased> {
        self.rebase(dir, &["--onto", onto, from])
    }

    fn is_ancestor(&self, dir: &Path, a: &str, b: &str) -> Result<bool> {
        let status = git_in(dir)
            .args(["merge-base", "--is-ancestor", a, b])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("git merge-base --is-ancestor")?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!(
                "git merge-base --is-ancestor {a} {b} failed in {}",
                dir.display()
            ),
        }
    }

    fn conflicting_commits(
        &self,
        dir: &Path,
        base: &str,
        head: &str,
        onto: &str,
    ) -> Result<Vec<String>> {
        let picks =
            output(git_in(dir).args(["rev-list", "--reverse", &format!("{base}..{head}")]))?;
        // A fixed identity, so a clone with no `user.name` can still
        // write the throwaway commits; no ref ever names them.
        let env = [
            ("GIT_AUTHOR_NAME", DISPATCH_NAME),
            ("GIT_AUTHOR_EMAIL", DISPATCH_EMAIL),
            ("GIT_COMMITTER_NAME", DISPATCH_NAME),
            ("GIT_COMMITTER_EMAIL", DISPATCH_EMAIL),
        ];
        let mut tip = onto.to_owned();
        let mut conflicting = Vec::new();
        for pick in picks.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let mut cmd = git_in(dir);
            cmd.args(["merge-tree", "--write-tree", "--merge-base"])
                .arg(format!("{pick}^"))
                .args([tip.as_str(), pick]);
            let out = cmd.output().with_context(|| format!("run {cmd:?}"))?;
            match out.status.code() {
                Some(0) => {}
                Some(1) => conflicting.push(pick.to_owned()),
                _ => bail!(
                    "{cmd:?} exited {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            }
            // Written even with conflict markers in it.
            let stdout = String::from_utf8_lossy(&out.stdout);
            let tree = stdout
                .lines()
                .next()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .with_context(|| format!("{cmd:?} printed no tree"))?
                .to_owned();
            tip = commit_tree(dir, &tree, &tip, "dispatch: conflict probe", &env)?;
        }
        Ok(conflicting)
    }

    fn conflicting_files(&self, dir: &Path, head: &str, onto: &str) -> Result<Vec<String>> {
        let mut cmd = git_in(dir);
        cmd.args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            onto,
            head,
        ]);
        let out = cmd.output().with_context(|| format!("run {cmd:?}"))?;
        match out.status.code() {
            Some(0) => Ok(Vec::new()),
            // The tree id, then one conflicted path per line up to the
            // blank line that would open the messages.
            Some(1) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let mut files: Vec<String> = Vec::new();
                for line in stdout.lines().skip(1) {
                    let line = line.trim();
                    if line.is_empty() {
                        break;
                    }
                    if !files.iter().any(|f| f == line) {
                        files.push(line.to_owned());
                    }
                }
                Ok(files)
            }
            _ => bail!(
                "{cmd:?} exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
    }

    fn push_with_lease(
        &mut self,
        dir: &Path,
        remote: &str,
        branch: &str,
        expected: &str,
    ) -> Result<Push> {
        let refname = format!("refs/heads/{branch}");
        let spec = format!("{refname}:{refname}");
        let what = format!("push of {branch} to {remote}");
        let lease = format!("--force-with-lease={refname}:{expected}");
        let out = match self.network(dir, &what, &["push", "--porcelain", &lease, remote, &spec])? {
            Ran::Done(out) => out,
            Ran::Stopped { stderr, .. } => bail!(scrub_userinfo(&format!(
                "{what} timed out after {:?} and was stopped{}; whether it reached the remote is unknown",
                self.net.cap,
                last_lines(&stderr)
            ))),
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        // Porcelain lines are `<flag>\t<from>:<to>\t<summary>`; the flag
        // says what happened to the ref whatever the exit status.
        let line = stdout
            .lines()
            .map(|l| l.split('\t').collect::<Vec<_>>())
            .find(|fields| fields.get(1) == Some(&spec.as_str()));
        let ok = out.status.success();
        match line.as_deref() {
            Some(["=", ..]) if ok => Ok(Push::UpToDate),
            Some(["+" | " " | "*", ..]) if ok => Ok(Push::Pushed),
            Some(["!", _, summary, ..]) if summary.contains("(stale info)") => Ok(Push::Refused),
            _ => Err(network_failure(&what, &out)),
        }
    }

    fn free_bytes(&self, dir: &Path) -> Result<u64> {
        // `df -k` is on every macOS and Linux; its last line is the
        // volume, and the fourth column is 1K blocks available.
        let out = output(command("df").arg("-k").arg(dir))?;
        let line = out.lines().last().context("df printed nothing")?;
        let avail: u64 = line
            .split_whitespace()
            .nth(3)
            .and_then(|s| s.parse().ok())
            .with_context(|| format!("df line not understood: {line:?}"))?;
        Ok(avail.saturating_mul(1024))
    }

    fn port_free(&self, port: u16) -> bool {
        use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
        // std binds with SO_REUSEADDR, under which a specific address
        // binds beside a wildcard listener; each family's wildcard and
        // loopback are tried, which together see every shape a dev
        // server binds in (spike 11).
        let v4 = [Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST]
            .iter()
            .all(|ip| TcpListener::bind((*ip, port)).is_ok());
        let v6_up = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok();
        v4 && (!v6_up || TcpListener::bind((Ipv6Addr::LOCALHOST, port)).is_ok())
    }

    fn answers_http(&self, port: u16, path: &str) -> bool {
        use std::io::{Read as _, Write as _};
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
        use std::time::{Duration, Instant};
        let hosts = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ];
        let Some(mut stream) = hosts.iter().find_map(|ip| {
            TcpStream::connect_timeout(&SocketAddr::new(*ip, port), Duration::from_millis(200)).ok()
        }) else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let request = format!("GET {path} HTTP/1.0\r\nHost: localhost:{port}\r\n\r\n");
        if stream.write_all(request.as_bytes()).is_err() {
            return false;
        }
        let mut got = Vec::new();
        let mut buf = [0u8; 64];
        while got.len() < 5 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
                return false;
            }
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return false,
                Ok(n) => got.extend_from_slice(&buf[..n]),
            }
        }
        got.starts_with(b"HTTP/")
    }

    fn worktree_move(&mut self, repo: &Path, from: &Path, to: &Path) -> Result<()> {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        output(git_in(repo).args(["worktree", "move"]).arg(from).arg(to))?;
        Ok(())
    }

    fn remote_url(&self, dir: &Path) -> Result<Option<String>> {
        let out = git_in(dir)
            .args(["remote", "get-url", "origin"])
            .output()
            .context("run git")?;
        if !out.status.success() {
            return Ok(None);
        }
        let url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Ok((!url.is_empty()).then_some(url))
    }

    fn summary(&self, dir: &Path, base: &str) -> Result<String> {
        let range = format!("{base}..HEAD");
        let log = output(git_in(dir).args(["log", "--oneline", "--no-decorate", &range]))?;
        // git translates the totals line, which the inspect question
        // reads to cut a long stat.
        let stat = output(
            git_in(dir)
                .env("LC_ALL", "C")
                .args(["diff", "--stat", &range]),
        )?;
        Ok(format!("{log}\n{stat}").trim().to_owned())
    }

    fn worktree_repair(&mut self, repo: &Path, dir: &Path) -> Result<()> {
        output(git_in(repo).args(["worktree", "repair"]).arg(dir))?;
        Ok(())
    }

    fn worktree_remove(&mut self, repo: &Path, dir: &Path) -> Result<()> {
        // A missing directory still goes through `remove`, which drops
        // only this tree's entry from the clone. Git cannot resolve a
        // missing path's symlinks to match its record, so the deepest
        // part that exists is resolved here.
        let dir = resolved(dir);
        // git's own check runs `status` with no `-u`, so a repository set
        // to hide untracked files would have them deleted unasked.
        let out = git_in(repo)
            .args([
                "-c",
                "status.showUntrackedFiles=normal",
                "worktree",
                "remove",
            ])
            .arg(&dir)
            .output()
            .with_context(|| format!("git in {}", repo.display()))?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if stderr.contains("is not a working tree") {
            return Ok(());
        }
        bail!("{} not removed: {stderr}", dir.display())
    }

    fn worktree_detached(&mut self, repo: &Path, dir: &Path, commit: &str) -> Result<()> {
        if dir.is_dir() && tree_of(repo, dir)? {
            output(git_in(dir).args(["checkout", "--quiet", "--detach", commit]))?;
            return Ok(());
        }
        if !dir.exists() {
            // An entry left by a tree deleted by hand would make `add`
            // refuse the path; `remove` drops only that entry.
            self.worktree_remove(repo, dir)?;
        }
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        output(
            git_in(repo)
                .args(["worktree", "add", "--quiet", "--detach"])
                .arg(dir)
                .arg(commit),
        )?;
        Ok(())
    }

    fn changes(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        Ok(self.status(dir)?.into_iter().map(|c| c.path).collect())
    }

    fn status(&self, dir: &Path) -> Result<Vec<Change>> {
        // Not `output`: it trims, and a record's status column may
        // begin with a space.
        let mut cmd = git_in(dir);
        cmd.args(["status", "--porcelain=v1", "-z", "--untracked-files=all"]);
        let out = cmd.output().with_context(|| format!("run {cmd:?}"))?;
        if !out.status.success() {
            bail!(
                "{cmd:?} exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(parse_status_z(&out.stdout))
    }

    fn run(&mut self, dir: &Path, argv: &[String], env: &[(String, String)]) -> Result<()> {
        let Some((program, rest)) = argv.split_first() else {
            return Ok(());
        };
        let mut cmd = child_command(program, env);
        cmd.args(rest).current_dir(dir);
        output(&mut cmd)?;
        Ok(())
    }

    fn run_confined(
        &mut self,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        confine: &Confine,
    ) -> Result<String> {
        let Some((program, _)) = argv.split_first() else {
            return Ok(crate::confine::header(confine));
        };
        let (wrapped, header) = crate::confine::wrap(argv, confine)?;
        let mut cmd = child_command(&wrapped[0], env);
        cmd.args(&wrapped[1..]).current_dir(dir);
        let out = cmd
            .output()
            .with_context(|| format!("{header}: run {program}"))?;
        // Built from the status and stderr alone: the wrapped command's
        // own text is the reporting script and the profile, which would
        // bury the stderr and its deny lines.
        if !out.status.success() {
            bail!(
                "{header}: {argv:?} exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(header)
    }

    fn start_check(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        outer: &[String],
    ) -> Result<()> {
        self.spawn_check(key, dir, argv, env, log, None, outer)
    }

    fn start_check_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        confine: &Confine,
        outer: &[String],
    ) -> Result<()> {
        self.spawn_check(key, dir, argv, env, log, Some(confine), outer)
    }

    fn start_reviewer(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
    ) -> Result<()> {
        self.spawn_reviewer(key, dir, argv, env, stdout, stderr, None)
    }

    fn start_reviewer_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
        confine: &Confine,
    ) -> Result<()> {
        self.spawn_reviewer(key, dir, argv, env, stdout, stderr, Some(confine))
    }

    fn kill_check(&mut self, key: &str) {
        self.sweep_killed();
        if let Some(mut child) = self.checks.remove(key) {
            // Every check and reviewer leads its own group, so the TERM
            // reaches its descendants; the leader itself is killed and
            // reaped outright so no zombie keeps its pid.
            let pgid = child.id();
            let _ = command("kill")
                .args(["-TERM", "--", &format!("-{pgid}")])
                .output();
            let _ = child.kill();
            let _ = child.wait();
            if group_alive(pgid) {
                self.killed.insert(key.to_owned(), pgid);
            }
        }
    }

    fn check_gone(&mut self, key: &str) -> bool {
        self.sweep_killed();
        if let Some(child) = self.checks.get_mut(key) {
            if matches!(child.try_wait(), Ok(None)) {
                return false;
            }
            // Exited, but what it started may still run in its group.
            let pgid = child.id();
            self.checks.remove(key);
            if !group_alive(pgid) {
                return true;
            }
            self.killed.insert(key.to_owned(), pgid);
        }
        match self.killed.get(key) {
            Some(&pgid) if group_alive(pgid) => false,
            Some(_) => {
                self.killed.remove(key);
                true
            }
            None => true,
        }
    }

    fn escalate_check(&mut self, key: &str) {
        self.sweep_killed();
        // Probed just before the signal: a group id with a live member
        // cannot have been handed to anyone else. A group this runner
        // did not start is here either because `adopt_check` found its
        // leader alive with the recorded start time, or because it was
        // leaderless and a fresh `orphans_killed` entry vouched for it;
        // in both cases `group_alive`, probed just before the SIGKILL,
        // shows a member still holds the id, so it has not been handed
        // on since.
        if let Some(pgid) = self.killed.remove(key)
            && group_alive(pgid)
        {
            let _ = command("kill")
                .args(["-KILL", "--", &format!("-{pgid}")])
                .output();
        }
    }

    fn destroy_check(&mut self, key: &str) -> bool {
        let (pgid, child) = match self.checks.remove(key) {
            Some(child) => (child.id(), Some(child)),
            None => match self.killed.remove(key) {
                Some(pgid) => (pgid, None),
                None => return true,
            },
        };
        // The group id cannot have been handed on: either the leader is
        // this runner's unreaped child, or `adopt_check` just proved the
        // group ours and `killed` is swept of groups with no member.
        kill_group(pgid);
        if let Some(mut child) = child {
            let _ = child.wait();
        }
        wait_group_gone(pgid, KILLED_GROUP_WAIT)
    }

    fn poll_check(&mut self, key: &str) -> Option<Result<i32>> {
        let Some(child) = self.checks.get_mut(key) else {
            return Some(Err(anyhow::anyhow!(
                "no such check in this runner (it restarted)"
            )));
        };
        match child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => {
                self.checks.remove(key);
                Some(Ok(status.code().unwrap_or(-1)))
            }
            // The child is kept: it is still this runner's to kill.
            Err(e) => Some(Err(anyhow::anyhow!("waiting on the check: {e}"))),
        }
    }

    fn check_group(&self, key: &str) -> Option<CheckGroup> {
        let pgid = self.checks.get(key)?.id();
        Some(CheckGroup {
            pgid,
            leader_started: leader_started(pgid)?,
        })
    }

    fn adopt_check(&mut self, key: &str, group: &CheckGroup, vouched: bool) -> Adopted {
        self.sweep_killed();
        if self.checks.contains_key(key) || self.killed.contains_key(key) {
            return Adopted::Known;
        }
        if !group_alive(group.pgid) {
            return Adopted::Gone;
        }
        // A live leader with the recorded start time proves the group
        // ours. A leader with another start time proves the pid reused,
        // vouched or not. A gone or unreadable leader proves nothing by
        // itself, so the group is left alone unless the caller vouches
        // for it with a kill of its own younger than the stop limit,
        // which a pgid cannot outlive while a member lives.
        let started = leader_started(group.pgid);
        if started.is_none() && vouched {
            log::info!(
                "{key}: group {}: leader gone, vouched for by this ticket's kill within the stop limit; killed again",
                group.pgid
            );
        } else if started.as_deref() != Some(group.leader_started.as_str()) {
            log::warn!(
                "{key}: group {} is led by {}, not a process started {}; left alone",
                group.pgid,
                started.map_or_else(
                    || "no process whose start time could be read".to_owned(),
                    |s| format!("a process started {s}")
                ),
                group.leader_started
            );
            return Adopted::Gone;
        }
        let _ = command("kill")
            .args(["-TERM", "--", &format!("-{}", group.pgid)])
            .output();
        self.killed.insert(key.to_owned(), group.pgid);
        Adopted::Killed
    }

    fn group_running(&self, _key: &str, group: &CheckGroup) -> bool {
        if !group_alive(group.pgid) {
            return false;
        }
        // The reverse of `adopt_check`'s rule for a leader whose start
        // time cannot be read. There a wrong guess signals someone else's
        // group; here the only action is waiting. A deploy shell's leader
        // can exit while its children keep applying, and a group id is
        // not reused while the group has a member, so a live group with
        // no readable leader is taken as still ours. A wrong guess costs
        // a wait, which the `stuck` question bounds. Only a leader that
        // started at another time proves the id reused.
        leader_started(group.pgid).is_none_or(|s| s == group.leader_started)
    }

    fn group_of(&self, pid: u32) -> Option<CheckGroup> {
        Some(CheckGroup {
            pgid: pid,
            leader_started: leader_started(pid)?,
        })
    }

    fn commits(&self, dir: &Path, base: &str, head: &str) -> Result<Vec<Commit>> {
        let out = output(git_in(dir).args([
            "log",
            "--reverse",
            "--date=raw",
            "--format=%H%x00%P%x00%an <%ae> %ad%x00%B%x1e",
            &format!("{base}..{head}"),
        ]))?;
        Ok(parse_log(&out))
    }

    fn tree(&self, dir: &Path, rev: &str) -> Result<String> {
        output(git_in(dir).args(["rev-parse", "--verify", &format!("{rev}^{{tree}}")]))
    }

    fn replayed_tree(
        &self,
        dir: &Path,
        base: &str,
        head: &str,
        onto: &str,
    ) -> Result<Option<String>> {
        merge_from(dir, base, onto, head)
    }

    fn replay(&mut self, dir: &Path, onto: &str, groups: &[Group]) -> Result<String> {
        let mut tip = onto.to_owned();
        for group in groups {
            let Some(leader) = group.picks.first() else {
                continue;
            };
            let who = output(git_in(dir).args([
                "show",
                "-s",
                "--date=raw",
                "--format=%an%x00%ae%x00%ad%x00%cn%x00%ce",
                &group.author_of,
            ]))?;
            let fields: Vec<&str> = who.split('\0').collect();
            let [an, ae, ad, cn, ce] = fields[..] else {
                bail!("git show printed {who:?} for {}", group.author_of);
            };
            let env = [
                ("GIT_AUTHOR_NAME", an),
                ("GIT_AUTHOR_EMAIL", ae),
                ("GIT_AUTHOR_DATE", ad),
                ("GIT_COMMITTER_NAME", cn),
                ("GIT_COMMITTER_EMAIL", ce),
            ];
            // Picks after the first are applied on throwaway commits, so
            // each three-way merge has a commit on both sides.
            let mut working = tip.clone();
            let mut tree = String::new();
            for (i, pick) in group.picks.iter().enumerate() {
                tree = merge_pick(dir, &working, pick, leader)?;
                if i + 1 < group.picks.len() {
                    working = commit_tree(dir, &tree, &working, "dispatch: fold", &env)?;
                }
            }
            tip = commit_tree(dir, &tree, &tip, &group.message, &env)?;
        }
        Ok(tip)
    }

    fn set_head(&mut self, dir: &Path, new: &str, old: &str) -> Result<()> {
        // `update-ref HEAD` follows the symbolic ref to the branch; on a
        // detached head it would move HEAD alone.
        output(git_in(dir).args(["symbolic-ref", "-q", "HEAD"]))
            .with_context(|| format!("{} has no branch checked out", dir.display()))?;
        output(git_in(dir).args([
            "update-ref",
            "-m",
            "dispatch: rewrite commits",
            "HEAD",
            new,
            old,
        ]))?;
        Ok(())
    }

    fn reset_branch(&mut self, dir: &Path, to: &str, expected_from: &str) -> Result<()> {
        // On a detached head the reset would move HEAD alone and leave
        // the branch where it was.
        output(git_in(dir).args(["symbolic-ref", "-q", "HEAD"]))
            .with_context(|| format!("{} has no branch checked out", dir.display()))?;
        let head = output(git_in(dir).args(["rev-parse", "HEAD"]))?;
        if head != expected_from {
            bail!("{} is at {head}, not {expected_from}", dir.display());
        }
        output(git_in(dir).args(["reset", "-q", "--keep", to]))?;
        Ok(())
    }

    fn keep_ref(&mut self, dir: &Path, name: &str, commit: &str) -> Result<()> {
        output(git_in(dir).args(["update-ref", "-m", "dispatch: restart", name, commit]))
            .with_context(|| format!("write {name} in {}", dir.display()))?;
        Ok(())
    }

    fn published(&self, dir: &Path, remote: &str, base: &str, head: &str) -> Result<bool> {
        let branch = output(git_in(dir).args(["symbolic-ref", "--short", "HEAD"]))?;
        let remote_ref = format!("refs/remotes/{remote}/{branch}");
        let known = git_in(dir)
            .args(["rev-parse", "--verify", "-q", &remote_ref])
            .output()
            .context("run git rev-parse")?;
        if !known.status.success() {
            return Ok(false);
        }
        let Ok(meet) = output(git_in(dir).args(["merge-base", &remote_ref, head])) else {
            return Ok(false);
        };
        let base =
            output(git_in(dir).args(["rev-parse", "--verify", &format!("{base}^{{commit}}")]))?;
        if meet == base {
            return Ok(false);
        }
        let status = git_in(dir)
            .args(["merge-base", "--is-ancestor", &base, &meet])
            .status()
            .context("run git merge-base")?;
        Ok(status.success())
    }

    fn range_size(&self, dir: &Path, base: &str, head: &str) -> Result<RangeSize> {
        let commits =
            output(git_in(dir).args(["rev-list", "--count", &format!("{base}..{head}")]))?
                .parse()
                .context("a commit count")?;
        let stat = output(git_in(dir).args(["diff", "--shortstat", base, head]))?;
        let (files, insertions, deletions) = parse_shortstat(&stat);
        Ok(RangeSize {
            commits,
            files,
            insertions,
            deletions,
        })
    }

    fn changed_files(&self, dir: &Path, base: &str, head: &str) -> Result<Vec<String>> {
        // `--no-renames` is explicit: `diff.renames` in a config would
        // turn detection back on, and a rename out of the reviewed files
        // must be caught by its old path.
        let listing =
            output(git_in(dir).args(["diff", "--name-only", "--no-renames", "-z", base, head]))?;
        Ok(listing
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn absent(&self, dir: &Path, rev: &str, head: &str, names: &[String]) -> Result<Vec<String>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let diff = output(git_in(dir).args([
            "diff",
            "-U0",
            "--no-color",
            "--no-ext-diff",
            &format!("{rev}^"),
            rev,
        ]))?;
        let listing = output(git_in(dir).args(["ls-tree", "-r", "--name-only", "-z", head]))?;
        let paths: Vec<&str> = listing.split('\0').filter(|p| !p.is_empty()).collect();
        let mut missing = Vec::new();
        for name in names {
            let path = history::is_path(name, &paths);
            if history::occurs(&diff, name, path) {
                continue;
            }
            let suffix = format!("/{name}");
            if path && paths.iter().any(|p| *p == name || p.ends_with(&suffix)) {
                continue;
            }
            if !grep_occurs(dir, head, name, path)? {
                missing.push(name.clone());
            }
        }
        Ok(missing)
    }
}

/// Whether `name` occurs, as `history::occurs` judges it, on a line of
/// the tree at `head`. `-e` keeps a name like `--flag` from being read
/// as an option; exit 1 is no line.
fn grep_occurs(dir: &Path, head: &str, name: &str, path: bool) -> Result<bool> {
    let mut cmd = git_in(dir);
    cmd.args(["grep", "-F", "-I", "-h", "--no-color", "-e", name]);
    if let Some(last) = history::segment(name, path) {
        cmd.args(["-e", last]);
    }
    cmd.args([head, "--"]);
    let out = cmd.output().with_context(|| format!("run {cmd:?}"))?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| history::occurs(l, name, path))),
        Some(1) => Ok(false),
        _ => bail!(
            "{cmd:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// `pick` applied on `onto` as a cherry-pick would, by a three-way
/// merge with its parent as the base: the resulting tree.
fn merge_pick(dir: &Path, onto: &str, pick: &str, leader: &str) -> Result<String> {
    if let Some(tree) = merge_from(dir, &format!("{pick}^"), onto, pick)? {
        return Ok(tree);
    }
    let subject = output(git_in(dir).args(["show", "-s", "--format=%s", pick])).unwrap_or_default();
    bail!("folding {pick} \"{subject}\" into {leader} conflicts");
}

/// `base..head` merged onto `onto` in the object database only: the
/// resulting tree, `None` when it conflicts.
fn merge_from(dir: &Path, base: &str, onto: &str, head: &str) -> Result<Option<String>> {
    let mut cmd = git_in(dir);
    cmd.args([
        "merge-tree",
        "--write-tree",
        "--merge-base",
        base,
        onto,
        head,
    ]);
    let out = cmd.output().with_context(|| format!("run {cmd:?}"))?;
    match out.status.code() {
        Some(0) => {}
        Some(1) => return Ok(None),
        _ => bail!(
            "{cmd:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .next()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .map(Some)
        .with_context(|| format!("{cmd:?} printed no tree"))
}

/// A commit of `tree` on `parent` with `message`, through `commit-tree`
/// rather than `commit`, so no hook runs; `env` sets who made it.
fn commit_tree(
    dir: &Path,
    tree: &str,
    parent: &str,
    message: &str,
    env: &[(&str, &str)],
) -> Result<String> {
    use std::io::Write as _;
    let mut cmd = git_in(dir);
    cmd.args(["commit-tree", tree, "-p", parent, "-F", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Set after `git()` removed the caller's `GIT_*`, so these stay.
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().with_context(|| format!("run {cmd:?}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(message.as_bytes())?;
        stdin.write_all(b"\n")?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "{cmd:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The commits in `git log --date=raw
/// --format=%H%x00%P%x00%an <%ae> %ad%x00%B%x1e` output.
fn parse_log(text: &str) -> Vec<Commit> {
    text.split('\x1e')
        .map(|entry| entry.trim_start_matches('\n'))
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let mut fields = entry.splitn(4, '\0');
            let sha = fields.next()?.trim().to_owned();
            let parents = fields.next()?.split_whitespace().count();
            let author = fields.next()?.trim().to_owned();
            let message = fields.next().unwrap_or("").trim().to_owned();
            Some(Commit {
                sha,
                parents: u32::try_from(parents).unwrap_or(u32::MAX),
                message,
                author,
            })
        })
        .collect()
}

/// Whether `dir` is the top of a worktree of `repo`: the same common
/// git directory, and `dir` itself rather than a directory inside one.
fn tree_of(repo: &Path, dir: &Path) -> Result<bool> {
    // `rev-parse` answers relative to the directory git was given.
    let show = |where_: &Path, what: &str| -> Result<Option<PathBuf>> {
        let out = git_in(where_)
            .args(["rev-parse", what])
            .output()
            .with_context(|| format!("git in {}", where_.display()))?;
        if !out.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Ok(where_.join(text).canonicalize().ok())
    };
    let (Some(common), Some(repo_common), Some(top)) = (
        show(dir, "--git-common-dir")?,
        show(repo, "--git-common-dir")?,
        show(dir, "--show-toplevel")?,
    ) else {
        return Ok(false);
    };
    Ok(common == repo_common && top == dir.canonicalize()?)
}

/// `dir` with its deepest existing ancestor's symlinks resolved, and
/// the missing rest appended as written.
fn resolved(dir: &Path) -> PathBuf {
    for base in dir.ancestors() {
        if let Ok(real) = base.canonicalize() {
            let rest = dir.strip_prefix(base).unwrap_or(Path::new(""));
            return if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
        }
    }
    dir.to_path_buf()
}

/// The entries of `git status --porcelain=v1 -z` output: each record is
/// `XY <path>`, and a rename or copy (`R` or `C` in either column) is
/// followed by its original path, which is skipped. The `/` git puts
/// after a nested repository goes. A path is the bytes git wrote, not a
/// lossy decoding, so a name that is not UTF-8 still opens the file.
fn parse_status_z(bytes: &[u8]) -> Vec<Change> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut found = Vec::new();
    let mut records = bytes.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let (Some(&[x, y]), Some(mut path)) = (record.get(..2), record.get(3..)) else {
            continue;
        };
        while let [rest @ .., b'/'] = path {
            path = rest;
        }
        found.push(Change {
            code: [x, y],
            path: PathBuf::from(std::ffi::OsStr::from_bytes(path)),
        });
        if [x, y].iter().any(|c| matches!(c, b'R' | b'C')) {
            records.next();
        }
    }
    found
}

/// One entry of `git status`: its two-letter code (`XY`, index then
/// worktree) and its path relative to the tree it was read in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub code: [u8; 2],
    pub path: PathBuf,
}

/// The codes git gives a path with a merge conflict.
const UNMERGED: [&[u8; 2]; 7] = [b"DD", b"AU", b"UD", b"UA", b"DU", b"AA", b"UU"];

impl Change {
    /// Whether git does not track the path at all (`??`).
    #[must_use]
    pub fn untracked(&self) -> bool {
        &self.code == b"??"
    }

    /// The status in words, for a person: `untracked`, `unmerged`,
    /// `staged`, `modified`, or `staged, modified` (staged, then
    /// changed again).
    #[must_use]
    pub fn words(&self) -> &'static str {
        if self.untracked() {
            return "untracked";
        }
        if UNMERGED.contains(&&self.code) {
            return "unmerged";
        }
        match (self.code[0] != b' ', self.code[1] != b' ') {
            (true, true) => "staged, modified",
            (true, false) => "staged",
            _ => "modified",
        }
    }
}

/// What stands in one worktree, as `dirty` reads it: `lane` names a
/// lane with a repository of its own, `None` is the ticket's tree.
/// Paths in `changes` are relative to `dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyTree {
    pub lane: Option<String>,
    pub dir: PathBuf,
    pub changes: Vec<Change>,
}

/// The most files `listing` names in one tree; the rest are counted.
pub const LISTED: usize = 10;

/// Each worktree in `lanes` (a lane with a repository of its own,
/// nested in `tree`, by name) read on its own terms, then `tree` with
/// those lanes and the ones in `left_out` kept out. A `left_out` lane
/// is never read itself, so what is in it is not asked about at all: a
/// ranged restart leaves an unchosen lane this way, as it never resets
/// one. Only a tree with a change is returned; one whose directory is
/// gone is skipped, since its removal only drops git's record of it.
pub fn dirty(
    git: &dyn Repo,
    tree: Option<&Path>,
    lanes: &[(String, PathBuf)],
    left_out: &[PathBuf],
) -> Result<Vec<DirtyTree>> {
    let mut found = Vec::new();
    for (name, lane) in lanes {
        if !lane.exists() {
            continue;
        }
        let changes = git.status(lane)?;
        if !changes.is_empty() {
            found.push(DirtyTree {
                lane: Some(name.clone()),
                dir: lane.clone(),
                changes,
            });
        }
    }
    if let Some(tree) = tree
        && tree.exists()
    {
        let nested: Vec<&Path> = lanes
            .iter()
            .map(|(_, l)| l)
            .chain(left_out)
            .filter_map(|lane| lane.strip_prefix(tree).ok())
            .collect();
        let changes: Vec<Change> = git
            .status(tree)?
            .into_iter()
            .filter(|c| !nested.iter().any(|lane| c.path.starts_with(lane)))
            .collect();
        if !changes.is_empty() {
            found.push(DirtyTree {
                lane: None,
                dir: tree.to_path_buf(),
                changes,
            });
        }
    }
    Ok(found)
}

/// `trees` for a person, on one line: `lane backend (/path): src/a.rs
/// (modified), notes.txt (untracked), and 3 more; tree (/path): ...`,
/// the ticket's tree called `label`. Tracked changes come first in each
/// tree, so the cut at `LISTED` never hides what made a close refuse.
/// A control character in a name prints as `?`.
#[must_use]
pub fn listing(trees: &[DirtyTree], label: &str) -> String {
    let mut groups = Vec::new();
    for t in trees {
        let mut changes: Vec<&Change> = t.changes.iter().collect();
        changes.sort_by_key(|c| c.untracked());
        let mut named: Vec<String> = changes
            .iter()
            .take(LISTED)
            .map(|c| format!("{} ({})", printable(&c.path), c.words()))
            .collect();
        if changes.len() > LISTED {
            named.push(format!("and {} more", changes.len() - LISTED));
        }
        let head = t
            .lane
            .as_ref()
            .map_or_else(|| label.to_owned(), |n| format!("lane {n}"));
        groups.push(format!(
            "{head} ({}): {}",
            printable(&t.dir),
            named.join(", ")
        ));
    }
    groups.join("; ")
}

/// `path` as text that cannot break a line or a terminal.
fn printable(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Each of `paths` (relative to `from`, as `status` lists them) copied
/// to the same place under `to`, which must not exist yet. A symlink is
/// made again as a link, whatever it points at; a directory (a nested
/// repository is listed as one) is copied whole; a regular file with
/// its permission bits. Anything else is an error, as is a destination
/// already there, so an earlier copy is never written over. Directories
/// made are closed to other users: an untracked file may be a secret.
pub fn copy_out(from: &Path, to: &Path, paths: &[PathBuf]) -> Result<()> {
    if let Some(parent) = to.parent() {
        private_dirs().recursive(true).create(parent)?;
    }
    private_dirs()
        .create(to)
        .with_context(|| format!("making {}", to.display()))?;
    for path in paths {
        let dest = to.join(path);
        if let Some(parent) = dest.parent() {
            private_dirs().recursive(true).create(parent)?;
        }
        copy_entry(&from.join(path), &dest)?;
    }
    Ok(())
}

fn private_dirs() -> std::fs::DirBuilder {
    use std::os::unix::fs::DirBuilderExt as _;
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b
}

fn copy_entry(from: &Path, to: &Path) -> Result<()> {
    let meta =
        std::fs::symlink_metadata(from).with_context(|| format!("reading {}", from.display()))?;
    if std::fs::symlink_metadata(to).is_ok() {
        bail!("{} is already there", to.display());
    }
    let kind = meta.file_type();
    if kind.is_symlink() {
        let target = std::fs::read_link(from)?;
        std::os::unix::fs::symlink(&target, to)
            .with_context(|| format!("linking {}", to.display()))?;
    } else if kind.is_dir() {
        private_dirs()
            .create(to)
            .with_context(|| format!("making {}", to.display()))?;
        for entry in std::fs::read_dir(from)? {
            let name = entry?.file_name();
            copy_entry(&from.join(&name), &to.join(&name))?;
        }
    } else if kind.is_file() {
        std::fs::copy(from, to)
            .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    } else {
        bail!("{} is not a file, a directory or a link", from.display());
    }
    Ok(())
}

/// Each of `paths` (relative to `from`) deleted: a directory with all
/// it holds, anything else as an entry. One already gone is skipped.
pub fn remove_listed(from: &Path, paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        let full = from.join(path);
        let gone = match std::fs::symlink_metadata(&full) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&full),
            Ok(_) => std::fs::remove_file(&full),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => Err(e),
        };
        gone.with_context(|| format!("removing {}", full.display()))?;
    }
    Ok(())
}

/// `dirty`'s changes as absolute paths, for a caller that asks only
/// whether and where, with no lane left out. The plain `is_clean` cannot
/// answer this: a clean nested lane is untracked content in the outer
/// tree.
pub fn uncommitted(git: &dyn Repo, tree: Option<&Path>, lanes: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let named: Vec<(String, PathBuf)> = lanes.iter().map(|l| (String::new(), l.clone())).collect();
    Ok(dirty(git, tree, &named, &[])?
        .into_iter()
        .flat_map(|t| {
            let dir = t.dir;
            t.changes.into_iter().map(move |c| dir.join(c.path))
        })
        .collect())
}

/// Whether `tree` is clean once the lane worktrees in `lanes` (lanes
/// with a repository of their own, nested in it) are read on their own
/// terms: each lane must be clean, and so must the tree beside them. A
/// plain `is_clean` would count a clean nested lane as untracked
/// content. With no lanes, or with `tree` gone, it is `is_clean`, so a
/// vanished tree still errors instead of passing as `uncommitted` would.
pub fn is_clean_beside(git: &dyn Repo, tree: &Path, lanes: &[PathBuf]) -> Result<bool> {
    if lanes.is_empty() || !tree.exists() {
        return git.is_clean(tree);
    }
    Ok(uncommitted(git, Some(tree), lanes)?.is_empty())
}

/// Every change in `tree` that is not one of the worktrees in `lanes`
/// or inside one, as absolute paths. What is inside a nested lane is
/// that lane's repository's business, not the tree's.
pub fn tree_changes(git: &dyn Repo, tree: &Path, lanes: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let nested: Vec<&Path> = lanes
        .iter()
        .filter_map(|lane| lane.strip_prefix(tree).ok())
        .collect();
    Ok(git
        .changes(tree)?
        .into_iter()
        .filter(|c| !nested.iter().any(|lane| c.starts_with(lane)))
        .map(|c| tree.join(c))
        .collect())
}

/// A check the fake was asked to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedCheck {
    pub key: String,
    pub dir: PathBuf,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub log: PathBuf,
    /// What it was confined to, `None` when started unconfined.
    pub confine: Option<Confine>,
    /// What it was wrapped in outside any confinement
    /// (`switchboard-env exec --`); empty for none and for reviewers.
    pub outer: Vec<String>,
}

/// A point a fake call stops at until the test lets it go, so a test
/// can act while a slow call (a tree removal) is in progress. Both
/// waits panic after ten seconds: a test that never reaches its release
/// fails instead of passing late.
#[derive(Debug, Default)]
pub struct Gate {
    state: std::sync::Mutex<GateState>,
    changed: std::sync::Condvar,
}

#[derive(Debug, Default)]
struct GateState {
    entered: bool,
    released: bool,
}

impl Gate {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

    /// The call side: mark the gate entered, then wait for `release`.
    pub fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.entered = true;
        self.changed.notify_all();
        let (state, timeout) = self
            .changed
            .wait_timeout_while(state, Self::LIMIT, |s| !s.released)
            .unwrap();
        drop(state);
        assert!(!timeout.timed_out(), "a gate was never released");
    }

    /// The test side: wait until a call is stopped at the gate.
    pub fn wait_entered(&self) {
        let state = self.state.lock().unwrap();
        let (state, timeout) = self
            .changed
            .wait_timeout_while(state, Self::LIMIT, |s| !s.entered)
            .unwrap();
        drop(state);
        assert!(!timeout.timed_out(), "no call reached the gate");
    }

    /// Let every call at the gate, and every later one, through.
    pub fn release(&self) {
        self.state.lock().unwrap().released = true;
        self.changed.notify_all();
    }
}

/// What tests use: worktrees are directories made on the spot, heads are
/// set by the test, commands are recorded.
#[derive(Debug, Default)]
pub struct FakeRepo {
    /// Clones made (answered `Ready`): url, dir, one entry per call.
    pub clones: Vec<(String, PathBuf)>,
    /// Every `ensure_clone` call, by directory, held or not.
    pub clone_asks: Vec<PathBuf>,
    /// Directories whose clone is still running: `ensure_clone` writes a
    /// `job.json` and answers `Waiting`. Once a test removes one, the
    /// next call removes the job directory and is `Ready`.
    pub hold_clones: std::collections::BTreeSet<PathBuf>,
    /// The next `ensure_clone` fails with this, once, and removes the
    /// job directory, as a clone that exited nonzero does.
    pub fail_clone: Option<String>,
    /// Clones `enable_hooks` was called on.
    pub hooks_enabled: Vec<PathBuf>,
    /// Makes the next `enable_hooks` fail with this message.
    pub fail_hooks: Option<String>,
    pub fetched: Vec<(PathBuf, String)>,
    pub worktrees: Vec<(PathBuf, PathBuf, String, String)>,
    /// Worktrees of someone else's branch: repo, dir, branch, remote.
    pub tracked: Vec<(PathBuf, PathBuf, String, String)>,
    /// Remotes added or re-pointed: dir, name, url.
    pub remotes_set: Vec<(PathBuf, String, String)>,
    /// Pull request heads fetched: dir, remote, number.
    pub fetched_pulls: Vec<(PathBuf, String, u64)>,
    pub heads: std::collections::BTreeMap<PathBuf, String>,
    pub dirty: Vec<PathBuf>,
    /// Trees with a rebase stopped part way; their `HEAD` is detached,
    /// as git leaves it.
    pub mid_rebase: Vec<PathBuf>,
    /// Trees whose `HEAD` is detached off their branch.
    pub detached: Vec<PathBuf>,
    pub ran: Vec<(PathBuf, Vec<String>)>,
    /// Commands run confined: dir, argv, what they were confined to.
    pub ran_confined: Vec<(PathBuf, Vec<String>, Confine)>,
    /// The next `run` or `run_confined` fails with this, once.
    pub fail_run: Option<String>,
    pub fail_worktree: Option<String>,
    /// Every `fetch` fails with this while it is set.
    pub fail_fetch: Option<String>,
    /// Detached worktrees made or moved: repo, dir, commit.
    pub detached_trees: Vec<(PathBuf, PathBuf, String)>,
    /// The head a tree had when `worktree_detached` moved it, which
    /// `checkout_branch` puts back.
    pub heads_aside: std::collections::BTreeMap<PathBuf, String>,
    /// Trees put back on a branch by `checkout_branch`: dir, branch.
    pub checked_out: Vec<(PathBuf, String)>,
    /// The next `checkout_branch` fails with this, once.
    pub fail_checkout: Option<String>,
    /// Revisions `rev_parse` cannot read in any directory, as a commit
    /// the clone does not have.
    pub unreadable: Vec<String>,
    /// Worktrees moved: repo, from, to.
    pub moved: Vec<(PathBuf, PathBuf, PathBuf)>,
    /// The `origin` of a tree, for a project the pipeline names by `root`.
    pub remotes: std::collections::BTreeMap<PathBuf, String>,
    /// What a tree's branch adds over its base, as a test wrote it.
    pub summaries: std::collections::BTreeMap<PathBuf, String>,
    /// Trees whose summary over their base cannot be read.
    pub fail_summary: Vec<PathBuf>,
    /// Worktrees repaired: repo, dir.
    pub repaired: Vec<(PathBuf, PathBuf)>,
    /// Checks started.
    pub checks: Vec<StartedCheck>,
    /// Exit codes a test sets for a check by key; unset means running.
    pub check_exits: std::collections::BTreeMap<String, i32>,
    /// Checks and reviewers killed by key, one entry per call.
    pub killed_checks: Vec<String>,
    /// Checks whose kill is recorded but which keep running, as a check
    /// that ignores TERM would; only `escalate_check` removes them. Once
    /// killed, `poll_check` reads them as lost, as `GitCli` does a key
    /// its kill took out of its children.
    pub stubborn_checks: Vec<String>,
    /// Checks `escalate_check` was called on, by key.
    pub escalated_checks: Vec<String>,
    /// Keys of check groups a previous runner left running: `adopt_check`
    /// kills them and `check_gone` is false until a test removes them or
    /// `escalate_check` does.
    pub orphans: std::collections::BTreeSet<String>,
    /// What `group_of` answers for a pid, as a test set it; absent, a
    /// group led by the pid with a start time made from it.
    pub groups_of: std::collections::BTreeMap<u32, Option<CheckGroup>>,
    /// Keys `adopt_check` answered `Killed` for, one entry per answer.
    pub adopted: Vec<String>,
    /// Orphan keys whose leader is gone: `adopt_check` kills them only
    /// when vouched for, and otherwise leaves them in `left_alone`.
    pub leaderless: std::collections::BTreeSet<String>,
    /// Keys `adopt_check` answered `Killed` for under a vouch, one entry
    /// per answer.
    pub vouched: Vec<String>,
    /// Leaderless orphans `adopt_check` left alone: their members run
    /// on, and `check_gone` reads them as no longer this runner's.
    pub left_alone: std::collections::BTreeSet<String>,
    /// The group id the next check or reviewer gets; 0 reads as 4000. A
    /// test that wants a pid reused sets it back.
    pub next_pgid: u32,
    /// The group of each check or reviewer started, by key, as it
    /// started.
    pub groups: std::collections::BTreeMap<String, CheckGroup>,
    /// Checks and reviewers started, counted, so two groups under one
    /// group id still have different leader start times.
    pub starts: u32,
    /// Command reviewers started: the check record plus its stderr file.
    pub reviewers: Vec<(StartedCheck, PathBuf)>,
    /// What a tree's base resolves to; absent, `base0000`.
    pub bases: std::collections::BTreeMap<PathBuf, String>,
    /// Bytes free on the fake volume; `None` is plenty.
    pub free_bytes: Option<u64>,
    /// Commits a tree is behind its base, as a test set it; a rebase
    /// brings it to zero.
    pub behind: std::collections::BTreeMap<PathBuf, u64>,
    /// Trees whose rebase stops on a conflict.
    pub rebase_conflicts: Vec<PathBuf>,
    /// Trees whose rebase stops for another reason, with what git
    /// printed; checked after `rebase_conflicts`.
    pub rebase_failures: std::collections::BTreeMap<PathBuf, String>,
    /// What `conflicting_commits` lists for a tree; absent, nothing.
    pub conflicting: std::collections::BTreeMap<PathBuf, Vec<String>>,
    /// What `conflicting_files` lists for a tree; absent, nothing.
    pub conflicting_files: std::collections::BTreeMap<PathBuf, Vec<String>>,
    /// Rebases with `--onto` done: dir, onto, from. A conflict, the
    /// head after and the behind count follow `rebase_conflicts`,
    /// `rebase_heads` and `behind`, as for a plain rebase.
    pub rebased_from: Vec<(PathBuf, String, String)>,
    /// Pairs `(a, b)` where `a` is not an ancestor of `b`; any other
    /// pair is.
    pub not_ancestors: Vec<(String, String)>,
    /// Rebases done: dir, onto.
    pub rebased: Vec<(PathBuf, String)>,
    /// The head a successful rebase leaves in a tree; a tree not listed
    /// keeps its head.
    pub rebase_heads: std::collections::BTreeMap<PathBuf, String>,
    /// Leased pushes, refused or not: dir, remote, branch, expected.
    pub pushed: Vec<(PathBuf, String, String, String)>,
    /// Trees whose leased push is refused; any other is pushed.
    pub lease_stale: Vec<PathBuf>,
    /// What `changes` reports for a directory, as a test wrote it; a
    /// directory in `dirty` reports `.` besides.
    pub changes: std::collections::BTreeMap<PathBuf, Vec<PathBuf>>,
    /// The status code of a path listed in `changes`, keyed by its
    /// absolute path; one not here reads ` M`. A path coded `??` is
    /// reported only while it is on disk, and `worktree_remove` refuses
    /// a tree holding one, as git does.
    pub status_codes: std::collections::BTreeMap<PathBuf, [u8; 2]>,
    /// Directories `status` cannot read, as a worktree whose `.git` file
    /// is gone.
    pub fail_status: Vec<PathBuf>,
    /// Whether a directory with an entry in `changes` is also not
    /// clean, as `git status` would count it, so a nested lane listed
    /// there fails the plain check. Off, `is_clean` reads `dirty` alone.
    pub changes_dirty: bool,
    /// Worktrees removed, in order: repo, dir. A repeated removal of
    /// the same directory is recorded again.
    pub removed: Vec<(PathBuf, PathBuf)>,
    /// The next removal of this directory fails, once.
    pub fail_remove: Option<PathBuf>,
    /// The next repair of this directory fails, once.
    pub fail_repair: Option<PathBuf>,
    /// Trees whose merge base with anything cannot be read.
    pub no_merge_base: Vec<PathBuf>,
    /// What `commits` returns for a tree, whatever the range.
    pub commits: std::collections::BTreeMap<PathBuf, Vec<Commit>>,
    /// A commit's tree by sha; an unlisted sha is `tree0000`, so a
    /// replay has the same tree unless a test says otherwise.
    pub trees: std::collections::BTreeMap<String, String>,
    /// What `replayed_tree` answers by `(base, head, onto)`, `None` for a
    /// conflict; any other range is an error, as git's would be for a
    /// commit it has pruned.
    pub replayed_trees: std::collections::BTreeMap<(String, String, String), Option<String>>,
    /// The head `replay` returns for a tree; absent, `fold0001`.
    pub replay_heads: std::collections::BTreeMap<PathBuf, String>,
    /// Trees whose replay stops on a conflict.
    pub replay_conflicts: Vec<PathBuf>,
    /// Replays asked for: dir, onto, groups.
    pub replayed: Vec<(PathBuf, String, Vec<Group>)>,
    /// Heads moved: dir, new, old. A move is refused unless the tree's
    /// head is `old`, and a refused one is not recorded.
    pub head_sets: Vec<(PathBuf, String, String)>,
    /// Trees left dirty by the next head move, once.
    pub dirty_on_set: Vec<PathBuf>,
    /// Branches reset by a restart: dir, to, from. A refused reset is
    /// not recorded.
    pub resets: Vec<(PathBuf, String, String)>,
    /// The next `reset_branch` fails with this, once, as git refusing.
    pub fail_reset: Option<String>,
    /// Refs written by `keep_ref`: dir, name, commit.
    pub kept_refs: Vec<(PathBuf, String, String)>,
    /// The next `keep_ref` fails with this, once.
    pub fail_keep_ref: Option<String>,
    /// Branches the remote already holds: dir, base, head. Asked of any
    /// other range, a tree is not published.
    pub published: Vec<(PathBuf, String, String)>,
    /// Local branches per clone: (repo, branch) -> (head, commits beyond
    /// its start). `worktree_add` makes one at `("base0000", 0)`; a test
    /// moves one by editing it.
    pub branches: std::collections::BTreeMap<(PathBuf, String), (String, u64)>,
    /// Branches deleted: repo, branch.
    pub deleted_branches: Vec<(PathBuf, String)>,
    /// Branches renamed: repo, from, to.
    pub renamed_branches: Vec<(PathBuf, String, String)>,
    /// What `merge_base` answers in a clone, read before `bases`: a
    /// reused branch's fork point, which a test sets apart from the
    /// `start` that `rev_parse` resolves.
    pub fork_points: std::collections::BTreeMap<PathBuf, String>,
    /// Where a remote-tracking ref (`origin/pr/7`) stands, in every
    /// directory, read by `rev_parse` before anything else: a branch
    /// someone pushed to since it was taken. A `git merge --ff-only` of
    /// one moves the tree's head there. Absent, a tracked branch's ref
    /// stands at its worktree's head, as nobody pushed.
    pub upstream_tips: std::collections::BTreeMap<String, String>,
    /// `branch_ahead` fails with this, as a missing `<remote>/<base>`
    /// makes git fail.
    pub fail_ahead: Option<String>,
    /// What `range_size` answers by `(dir, base, head)`; any other range
    /// is an error, as git's would be for a clone without the commits.
    pub ranges: std::collections::BTreeMap<(PathBuf, String, String), RangeSize>,
    /// What `changed_files` answers by `(dir, base, head)`; any other
    /// range is an error.
    pub changed: std::collections::BTreeMap<(PathBuf, String, String), Vec<String>>,
    /// The names a tree lacks, whatever the rev and head; any other
    /// name is present.
    pub absent_names: std::collections::BTreeMap<PathBuf, Vec<String>>,
    /// Gates by method name; only `worktree_remove` honours one, and
    /// only through the shared `Arc<Mutex<FakeRepo>>`.
    pub gates: std::collections::BTreeMap<&'static str, std::sync::Arc<Gate>>,
    /// Ports something else holds: `port_free` refuses them.
    pub busy_ports: std::collections::BTreeSet<u16>,
    /// Ports where a server answers HTTP.
    pub answering: std::collections::BTreeSet<u16>,
}

impl FakeRepo {
    /// A rebase of `dir` once it was recorded: a conflict or a failure as
    /// the test set, else the head and behind count of a done one.
    fn fake_rebase(&mut self, dir: &Path) -> Rebased {
        if self.rebase_conflicts.iter().any(|d| d == dir) {
            return Rebased::Conflict;
        }
        if let Some(git) = self.rebase_failures.get(dir) {
            return Rebased::Failed(git.clone());
        }
        self.behind.remove(dir);
        if let Some(head) = self.rebase_heads.get(dir) {
            self.heads.insert(dir.to_path_buf(), head.clone());
        }
        Rebased::Done
    }

    #[allow(clippy::too_many_arguments)]
    fn record_check(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        confine: Option<Confine>,
        outer: &[String],
    ) -> Result<()> {
        std::fs::write(log, "checks ran\n")?;
        self.take_pgid(key);
        self.checks.push(StartedCheck {
            key: key.to_owned(),
            dir: dir.to_path_buf(),
            argv: argv.to_vec(),
            env: env.to_vec(),
            log: log.to_path_buf(),
            confine,
            outer: outer.to_vec(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_reviewer(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
        confine: Option<Confine>,
    ) -> Result<()> {
        if !stdout.exists() {
            std::fs::write(stdout, "")?;
        }
        std::fs::write(stderr, "")?;
        self.take_pgid(key);
        let started = StartedCheck {
            key: key.to_owned(),
            dir: dir.to_path_buf(),
            argv: argv.to_vec(),
            env: env.to_vec(),
            log: stdout.to_path_buf(),
            confine,
            outer: Vec::new(),
        };
        self.checks.push(started.clone());
        self.reviewers.push((started, stderr.to_path_buf()));
        Ok(())
    }

    /// One more start: the next group id and a start time of its own,
    /// recorded under `key`.
    fn take_pgid(&mut self, key: &str) {
        if self.next_pgid == 0 {
            self.next_pgid = 4000;
        }
        self.starts += 1;
        self.groups.insert(
            key.to_owned(),
            CheckGroup {
                pgid: self.next_pgid,
                leader_started: format!("fake-{}", self.starts),
            },
        );
        self.next_pgid += 1;
    }
}

impl Repo for FakeRepo {
    fn ensure_clone(&mut self, url: &str, dir: &Path, job: &Path) -> Result<CloneState> {
        self.clone_asks.push(dir.to_path_buf());
        if let Some(why) = self.fail_clone.take() {
            clone::remove_job(job)?;
            bail!("{why}");
        }
        if self.hold_clones.contains(dir) {
            if clone::read_job(job).is_none() {
                clone::make_job_dir(job)?;
                clone::write_job(
                    job,
                    &CloneJob {
                        pid: u32::MAX,
                        started: None,
                        ours: true,
                        since_ms: 0,
                    },
                )?;
            }
            return Ok(CloneState::Waiting);
        }
        clone::remove_job(job)?;
        std::fs::create_dir_all(dir)?;
        self.clones.push((url.to_owned(), dir.to_path_buf()));
        Ok(CloneState::Ready)
    }
    fn enable_hooks(&mut self, dir: &Path) -> Result<()> {
        if let Some(why) = self.fail_hooks.take() {
            bail!("{why}");
        }
        self.hooks_enabled.push(dir.to_path_buf());
        Ok(())
    }
    fn ensure_remote(&mut self, dir: &Path, remote: &str, url: &str) -> Result<()> {
        self.remotes_set
            .push((dir.to_path_buf(), remote.to_owned(), url.to_owned()));
        Ok(())
    }
    fn fetch_pull(&mut self, dir: &Path, remote: &str, number: u64) -> Result<()> {
        self.fetched_pulls
            .push((dir.to_path_buf(), remote.to_owned(), number));
        Ok(())
    }
    fn fetch(&mut self, dir: &Path, remote: &str) -> Result<()> {
        if let Some(e) = &self.fail_fetch {
            bail!("{e}");
        }
        self.fetched.push((dir.to_path_buf(), remote.to_owned()));
        Ok(())
    }
    fn worktree_add(&mut self, repo: &Path, dir: &Path, branch: &str, base: &str) -> Result<()> {
        if let Some(e) = &self.fail_worktree {
            bail!("{e}");
        }
        let key = (repo.to_path_buf(), branch.to_owned());
        if self.branches.contains_key(&key) {
            bail!("fatal: a branch named '{branch}' already exists");
        }
        self.branches.insert(key, ("base0000".into(), 0));
        std::fs::create_dir_all(dir)?;
        self.worktrees.push((
            repo.to_path_buf(),
            dir.to_path_buf(),
            branch.into(),
            base.into(),
        ));
        self.heads.insert(dir.to_path_buf(), "base0000".into());
        Ok(())
    }
    fn branch_exists(&self, repo: &Path, branch: &str) -> Result<bool> {
        Ok(self
            .branches
            .contains_key(&(repo.to_path_buf(), branch.to_owned())))
    }
    fn branch_ahead(&self, repo: &Path, branch: &str, _start: &str) -> Result<u64> {
        if let Some(e) = &self.fail_ahead {
            bail!("{e}");
        }
        Ok(self
            .branches
            .get(&(repo.to_path_buf(), branch.to_owned()))
            .map_or(0, |(_, n)| *n))
    }
    fn delete_branch(&mut self, repo: &Path, branch: &str) -> Result<()> {
        if let Some((_, dir, ..)) = self
            .worktrees
            .iter()
            .find(|(r, _, b, _)| r == repo && b == branch)
        {
            bail!(
                "error: cannot delete branch '{branch}' used by worktree at '{}'",
                dir.display()
            );
        }
        self.branches
            .remove(&(repo.to_path_buf(), branch.to_owned()))
            .with_context(|| format!("error: branch '{branch}' not found"))?;
        self.deleted_branches
            .push((repo.to_path_buf(), branch.to_owned()));
        Ok(())
    }
    fn rename_branch(&mut self, repo: &Path, from: &str, to: &str) -> Result<()> {
        let to_key = (repo.to_path_buf(), to.to_owned());
        if self.branches.contains_key(&to_key) {
            bail!("fatal: a branch named '{to}' already exists");
        }
        let entry = self
            .branches
            .remove(&(repo.to_path_buf(), from.to_owned()))
            .with_context(|| format!("error: refname refs/heads/{from} not found"))?;
        self.branches.insert(to_key, entry);
        self.renamed_branches
            .push((repo.to_path_buf(), from.to_owned(), to.to_owned()));
        Ok(())
    }
    fn worktree_checkout(&mut self, repo: &Path, dir: &Path, branch: &str) -> Result<()> {
        if let Some(e) = &self.fail_worktree {
            bail!("{e}");
        }
        let head = self
            .branches
            .get(&(repo.to_path_buf(), branch.to_owned()))
            .map(|(head, _)| head.clone())
            .with_context(|| format!("fatal: invalid reference: {branch}"))?;
        if let Some((_, other, ..)) = self
            .worktrees
            .iter()
            .find(|(r, _, b, _)| r == repo && b == branch)
        {
            bail!(
                "fatal: '{branch}' is already used by worktree at '{}'",
                other.display()
            );
        }
        std::fs::create_dir_all(dir)?;
        self.worktrees.push((
            repo.to_path_buf(),
            dir.to_path_buf(),
            branch.into(),
            branch.into(),
        ));
        self.heads.insert(dir.to_path_buf(), head);
        Ok(())
    }
    fn checkout_branch(&mut self, dir: &Path, branch: &str) -> Result<()> {
        if let Some(e) = self.fail_checkout.take() {
            bail!("{e}");
        }
        if self.dirty.iter().any(|d| d == dir) {
            bail!(
                "error: your local changes in {} would be overwritten by checkout",
                dir.display()
            );
        }
        self.detached.retain(|d| d != dir);
        if let Some(head) = self.heads_aside.remove(dir) {
            self.heads.insert(dir.to_path_buf(), head);
        }
        self.checked_out
            .push((dir.to_path_buf(), branch.to_owned()));
        Ok(())
    }
    fn worktree_track(
        &mut self,
        repo: &Path,
        dir: &Path,
        branch: &str,
        remote: &str,
    ) -> Result<()> {
        if let Some(e) = &self.fail_worktree {
            bail!("{e}");
        }
        std::fs::create_dir_all(dir)?;
        // Someone else's branch is at whatever it is at; a test that
        // cares sets `heads` afterwards.
        self.heads.insert(dir.to_path_buf(), "theirs00".into());
        self.tracked.push((
            repo.to_path_buf(),
            dir.to_path_buf(),
            branch.to_owned(),
            remote.to_owned(),
        ));
        Ok(())
    }
    fn is_worktree_of(&self, repo: &Path, dir: &Path, branch: &str) -> Result<bool> {
        Ok(self
            .worktrees
            .iter()
            .any(|(r, d, b, _)| r == repo && d == dir && b == branch))
    }
    fn head(&self, dir: &Path) -> Result<String> {
        self.heads
            .get(dir)
            .cloned()
            .with_context(|| format!("no fake head for {}", dir.display()))
    }
    fn is_clean(&self, dir: &Path) -> Result<bool> {
        let changed = self.changes_dirty && self.changes.get(dir).is_some_and(|c| !c.is_empty());
        Ok(!changed && !self.dirty.iter().any(|d| d == dir))
    }
    fn rebase_in_progress(&self, dir: &Path) -> Result<bool> {
        Ok(self.mid_rebase.iter().any(|d| d == dir))
    }
    fn branch_head(&self, dir: &Path, _branch: &str) -> Result<Option<String>> {
        if self
            .mid_rebase
            .iter()
            .chain(&self.detached)
            .any(|d| d == dir)
        {
            return Ok(None);
        }
        self.head(dir).map(Some)
    }

    fn free_bytes(&self, _dir: &Path) -> Result<u64> {
        Ok(self.free_bytes.unwrap_or(u64::MAX))
    }
    fn port_free(&self, port: u16) -> bool {
        !self.busy_ports.contains(&port)
    }
    fn answers_http(&self, port: u16, _path: &str) -> bool {
        self.answering.contains(&port)
    }
    fn behind(&self, dir: &Path, _onto: &str) -> Result<u64> {
        Ok(self.behind.get(dir).copied().unwrap_or(0))
    }
    fn rebase_onto(&mut self, dir: &Path, onto: &str) -> Result<Rebased> {
        if self.mid_rebase.iter().any(|d| d == dir) {
            bail!("a rebase is already in progress at {}", dir.display());
        }
        self.rebased.push((dir.to_path_buf(), onto.to_owned()));
        Ok(self.fake_rebase(dir))
    }
    fn rebase_from(&mut self, dir: &Path, onto: &str, from: &str) -> Result<Rebased> {
        if self.mid_rebase.iter().any(|d| d == dir) {
            bail!("a rebase is already in progress at {}", dir.display());
        }
        self.rebased_from
            .push((dir.to_path_buf(), onto.to_owned(), from.to_owned()));
        Ok(self.fake_rebase(dir))
    }
    fn is_ancestor(&self, _dir: &Path, a: &str, b: &str) -> Result<bool> {
        Ok(!self.not_ancestors.iter().any(|(x, y)| x == a && y == b))
    }
    fn conflicting_commits(
        &self,
        dir: &Path,
        _base: &str,
        _head: &str,
        _onto: &str,
    ) -> Result<Vec<String>> {
        Ok(self.conflicting.get(dir).cloned().unwrap_or_default())
    }
    fn conflicting_files(&self, dir: &Path, _head: &str, _onto: &str) -> Result<Vec<String>> {
        Ok(self.conflicting_files.get(dir).cloned().unwrap_or_default())
    }
    fn push_with_lease(
        &mut self,
        dir: &Path,
        remote: &str,
        branch: &str,
        expected: &str,
    ) -> Result<Push> {
        self.pushed.push((
            dir.to_path_buf(),
            remote.to_owned(),
            branch.to_owned(),
            expected.to_owned(),
        ));
        if self.lease_stale.iter().any(|d| d == dir) {
            return Ok(Push::Refused);
        }
        Ok(Push::Pushed)
    }
    fn worktree_move(&mut self, repo: &Path, from: &Path, to: &Path) -> Result<()> {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(from, to)?;
        let moved = |p: &Path| p.strip_prefix(from).map(|rest| to.join(rest)).ok();
        for (_, dir, _, _) in &mut self.worktrees {
            if let Some(new) = moved(dir) {
                *dir = new;
            }
        }
        self.heads = std::mem::take(&mut self.heads)
            .into_iter()
            .map(|(dir, head)| (moved(&dir).unwrap_or(dir), head))
            .collect();
        self.moved
            .push((repo.to_path_buf(), from.to_path_buf(), to.to_path_buf()));
        Ok(())
    }
    fn worktree_repair(&mut self, repo: &Path, dir: &Path) -> Result<()> {
        if self.fail_repair.as_deref() == Some(dir) {
            self.fail_repair = None;
            bail!("{} not repaired: the fake was told to fail", dir.display());
        }
        self.repaired.push((repo.to_path_buf(), dir.to_path_buf()));
        Ok(())
    }
    fn worktree_remove(&mut self, repo: &Path, dir: &Path) -> Result<()> {
        if self.fail_remove.as_deref() == Some(dir) {
            self.fail_remove = None;
            bail!("{} not removed: the fake was told to fail", dir.display());
        }
        if self.dirty.iter().any(|d| d == dir) {
            bail!("{} not removed: it has changes", dir.display());
        }
        let untracked = self.status_codes.iter().find(|(p, code)| {
            *code == b"??" && p.starts_with(dir) && std::fs::symlink_metadata(p).is_ok()
        });
        if let Some((path, _)) = untracked {
            bail!(
                "{} not removed: {} is untracked",
                dir.display(),
                path.display()
            );
        }
        self.removed.push((repo.to_path_buf(), dir.to_path_buf()));
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        self.worktrees.retain(|(_, d, _, _)| d != dir);
        self.heads.remove(dir);
        Ok(())
    }
    fn worktree_detached(&mut self, repo: &Path, dir: &Path, commit: &str) -> Result<()> {
        if self.dirty.iter().any(|d| d == dir) {
            bail!(
                "error: your local changes in {} would be overwritten by checkout",
                dir.display()
            );
        }
        std::fs::create_dir_all(dir)?;
        if !self.detached.iter().any(|d| d == dir) {
            self.detached.push(dir.to_path_buf());
            if let Some(head) = self.heads.get(dir).cloned() {
                self.heads_aside.insert(dir.to_path_buf(), head);
            }
        }
        self.heads.insert(dir.to_path_buf(), commit.to_owned());
        self.detached_trees
            .push((repo.to_path_buf(), dir.to_path_buf(), commit.to_owned()));
        Ok(())
    }
    fn changes(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        Ok(self.status(dir)?.into_iter().map(|c| c.path).collect())
    }
    fn status(&self, dir: &Path) -> Result<Vec<Change>> {
        if self.fail_status.iter().any(|d| d == dir) {
            bail!("fatal: not a git repository: {}", dir.display());
        }
        let mut found = Vec::new();
        for path in self.changes.get(dir).into_iter().flatten() {
            let full = dir.join(path);
            let code = self.status_codes.get(&full).copied().unwrap_or(*b" M");
            if &code == b"??" && std::fs::symlink_metadata(&full).is_err() {
                continue;
            }
            found.push(Change {
                code,
                path: path.clone(),
            });
        }
        if self.dirty.iter().any(|d| d == dir) {
            found.push(Change {
                code: *b" M",
                path: PathBuf::from("."),
            });
        }
        Ok(found)
    }
    fn remote_url(&self, dir: &Path) -> Result<Option<String>> {
        Ok(self.remotes.get(dir).cloned())
    }
    fn summary(&self, dir: &Path, _base: &str) -> Result<String> {
        if self.fail_summary.iter().any(|d| d == dir) {
            bail!("fatal: bad revision for {}", dir.display());
        }
        Ok(self.summaries.get(dir).cloned().unwrap_or_default())
    }
    fn run(&mut self, dir: &Path, argv: &[String], _env: &[(String, String)]) -> Result<()> {
        self.ran.push((dir.to_path_buf(), argv.to_vec()));
        if let Some(why) = self.fail_run.take() {
            bail!("{why}");
        }
        if let ["git", "merge", "--ff-only", rev] =
            argv.iter().map(String::as_str).collect::<Vec<_>>()[..]
            && let Some(tip) = self.upstream_tips.get(rev)
        {
            self.heads.insert(dir.to_path_buf(), tip.clone());
        }
        Ok(())
    }
    fn run_confined(
        &mut self,
        dir: &Path,
        argv: &[String],
        _env: &[(String, String)],
        confine: &Confine,
    ) -> Result<String> {
        self.ran_confined
            .push((dir.to_path_buf(), argv.to_vec(), confine.clone()));
        let header = crate::confine::header(confine);
        if let Some(why) = self.fail_run.take() {
            return Err(anyhow::anyhow!("{why}").context(header));
        }
        Ok(header)
    }
    fn start_check(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        outer: &[String],
    ) -> Result<()> {
        self.record_check(key, dir, argv, env, log, None, outer)
    }
    fn start_check_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        confine: &Confine,
        outer: &[String],
    ) -> Result<()> {
        self.record_check(key, dir, argv, env, log, Some(confine.clone()), outer)
    }
    fn start_reviewer_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
        confine: &Confine,
    ) -> Result<()> {
        self.record_reviewer(key, dir, argv, env, stdout, stderr, Some(confine.clone()))
    }
    fn poll_check(&mut self, key: &str) -> Option<Result<i32>> {
        if let Some(code) = self.check_exits.get(key) {
            return Some(Ok(*code));
        }
        let killed = self.stubborn_checks.iter().any(|k| k == key)
            && self.killed_checks.iter().any(|k| k == key);
        if !killed && self.checks.iter().any(|c| c.key == key) {
            None
        } else {
            Some(Err(anyhow::anyhow!("no such check in this runner")))
        }
    }
    fn start_reviewer(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
    ) -> Result<()> {
        self.record_reviewer(key, dir, argv, env, stdout, stderr, None)
    }
    fn kill_check(&mut self, key: &str) {
        if !self.stubborn_checks.iter().any(|k| k == key) {
            self.checks.retain(|c| c.key != key);
        }
        self.killed_checks.push(key.to_owned());
    }
    fn check_gone(&mut self, key: &str) -> bool {
        (!self.orphans.contains(key) || self.left_alone.contains(key))
            && (!self.checks.iter().any(|c| c.key == key) || self.check_exits.contains_key(key))
    }
    fn escalate_check(&mut self, key: &str) {
        self.checks.retain(|c| c.key != key);
        self.orphans.remove(key);
        self.escalated_checks.push(key.to_owned());
    }
    fn destroy_check(&mut self, key: &str) -> bool {
        self.checks.retain(|c| c.key != key);
        self.orphans.remove(key);
        self.killed_checks.push(key.to_owned());
        true
    }
    fn check_group(&self, key: &str) -> Option<CheckGroup> {
        if !self.checks.iter().any(|c| c.key == key) {
            return None;
        }
        self.groups.get(key).cloned()
    }
    fn adopt_check(&mut self, key: &str, _group: &CheckGroup, vouched: bool) -> Adopted {
        if self.checks.iter().any(|c| c.key == key) {
            Adopted::Known
        } else if !self.orphans.contains(key) {
            Adopted::Gone
        } else if self.leaderless.contains(key) && !vouched {
            self.left_alone.insert(key.to_owned());
            Adopted::Gone
        } else {
            self.left_alone.remove(key);
            self.adopted.push(key.to_owned());
            if vouched {
                self.vouched.push(key.to_owned());
            }
            Adopted::Killed
        }
    }
    fn group_running(&self, key: &str, _group: &CheckGroup) -> bool {
        self.orphans.contains(key)
    }
    fn group_of(&self, pid: u32) -> Option<CheckGroup> {
        if let Some(group) = self.groups_of.get(&pid) {
            return group.clone();
        }
        Some(CheckGroup {
            pgid: pid,
            leader_started: format!("started {pid}"),
        })
    }
    fn rev_parse(&self, dir: &Path, rev: &str) -> Result<String> {
        if self.unreadable.iter().any(|r| r == rev) {
            bail!("fatal: Needed a single revision");
        }
        if let Some(tip) = self.upstream_tips.get(rev) {
            return Ok(tip.clone());
        }
        if self
            .tracked
            .iter()
            .any(|(_, d, branch, remote)| d == dir && format!("{remote}/{branch}") == rev)
            && let Some(head) = self.heads.get(dir)
        {
            return Ok(head.clone());
        }
        Ok(self
            .bases
            .get(dir)
            .cloned()
            .unwrap_or_else(|| "base0000".into()))
    }
    fn merge_base(&self, dir: &Path, a: &str, _b: &str) -> Result<String> {
        if self.no_merge_base.iter().any(|d| d == dir) {
            bail!("no merge base in {}: the fake was told so", dir.display());
        }
        if let Some(fork) = self.fork_points.get(dir) {
            return Ok(fork.clone());
        }
        // A tracked branch nobody rewrote: its head is under the next.
        if self.tracked.iter().any(|(_, d, _, _)| d == dir) {
            return Ok(a.to_owned());
        }
        Ok(self
            .bases
            .get(dir)
            .cloned()
            .unwrap_or_else(|| "base0000".into()))
    }
    fn commits(&self, dir: &Path, _base: &str, _head: &str) -> Result<Vec<Commit>> {
        Ok(self.commits.get(dir).cloned().unwrap_or_default())
    }
    fn tree(&self, dir: &Path, rev: &str) -> Result<String> {
        let sha = if rev == "HEAD" {
            self.head(dir)?
        } else {
            rev.to_owned()
        };
        Ok(self
            .trees
            .get(&sha)
            .cloned()
            .unwrap_or_else(|| "tree0000".into()))
    }
    fn replayed_tree(
        &self,
        dir: &Path,
        base: &str,
        head: &str,
        onto: &str,
    ) -> Result<Option<String>> {
        self.replayed_trees
            .get(&(base.to_owned(), head.to_owned(), onto.to_owned()))
            .cloned()
            .with_context(|| format!("no {base}..{head} in {}", dir.display()))
    }
    fn replay(&mut self, dir: &Path, onto: &str, groups: &[Group]) -> Result<String> {
        self.replayed
            .push((dir.to_path_buf(), onto.to_owned(), groups.to_vec()));
        if self.replay_conflicts.iter().any(|d| d == dir) {
            let pick = groups
                .iter()
                .find_map(|g| g.picks.get(1))
                .cloned()
                .unwrap_or_default();
            bail!("folding {pick} into a commit conflicts: the fake was told so");
        }
        Ok(self
            .replay_heads
            .get(dir)
            .cloned()
            .unwrap_or_else(|| "fold0001".into()))
    }
    fn set_head(&mut self, dir: &Path, new: &str, old: &str) -> Result<()> {
        let head = self.head(dir)?;
        if head != old {
            bail!("{} is at {head}, not {old}", dir.display());
        }
        self.heads.insert(dir.to_path_buf(), new.to_owned());
        self.head_sets
            .push((dir.to_path_buf(), new.to_owned(), old.to_owned()));
        if let Some(i) = self.dirty_on_set.iter().position(|d| d == dir) {
            self.dirty_on_set.remove(i);
            self.dirty.push(dir.to_path_buf());
        }
        Ok(())
    }
    fn reset_branch(&mut self, dir: &Path, to: &str, expected_from: &str) -> Result<()> {
        if self
            .mid_rebase
            .iter()
            .chain(&self.detached)
            .any(|d| d == dir)
        {
            bail!("{} has no branch checked out", dir.display());
        }
        if self.dirty.iter().any(|d| d == dir) {
            bail!("{} has local changes the reset would lose", dir.display());
        }
        let head = self.head(dir)?;
        if head != expected_from {
            bail!("{} is at {head}, not {expected_from}", dir.display());
        }
        if let Some(why) = self.fail_reset.take() {
            bail!("{why}");
        }
        self.heads.insert(dir.to_path_buf(), to.to_owned());
        self.resets
            .push((dir.to_path_buf(), to.to_owned(), expected_from.to_owned()));
        Ok(())
    }
    fn keep_ref(&mut self, dir: &Path, name: &str, commit: &str) -> Result<()> {
        if let Some(why) = self.fail_keep_ref.take() {
            bail!("{why}");
        }
        let entry = (dir.to_path_buf(), name.to_owned(), commit.to_owned());
        if !self.kept_refs.contains(&entry) {
            self.kept_refs.push(entry);
        }
        Ok(())
    }
    fn published(&self, dir: &Path, _remote: &str, base: &str, head: &str) -> Result<bool> {
        Ok(self
            .published
            .iter()
            .any(|(d, b, h)| d == dir && b == base && h == head))
    }
    fn range_size(&self, dir: &Path, base: &str, head: &str) -> Result<RangeSize> {
        self.ranges
            .get(&(dir.to_path_buf(), base.to_owned(), head.to_owned()))
            .copied()
            .with_context(|| format!("no range {base}..{head} in {}", dir.display()))
    }
    fn changed_files(&self, dir: &Path, base: &str, head: &str) -> Result<Vec<String>> {
        self.changed
            .get(&(dir.to_path_buf(), base.to_owned(), head.to_owned()))
            .cloned()
            .with_context(|| format!("no range {base}..{head} in {}", dir.display()))
    }
    fn absent(&self, dir: &Path, _rev: &str, _head: &str, names: &[String]) -> Result<Vec<String>> {
        let lacks = self.absent_names.get(dir).cloned().unwrap_or_default();
        Ok(names
            .iter()
            .filter(|n| lacks.contains(n))
            .cloned()
            .collect())
    }
}

/// A fake repository shared with a test, so a runner can be replaced (a
/// restart) over the same heads and checks.
impl Repo for std::sync::Arc<std::sync::Mutex<FakeRepo>> {
    fn ensure_clone(&mut self, url: &str, dir: &Path, job: &Path) -> Result<CloneState> {
        self.lock().unwrap().ensure_clone(url, dir, job)
    }
    fn enable_hooks(&mut self, dir: &Path) -> Result<()> {
        self.lock().unwrap().enable_hooks(dir)
    }
    fn fetch(&mut self, dir: &Path, remote: &str) -> Result<()> {
        self.lock().unwrap().fetch(dir, remote)
    }
    fn ensure_remote(&mut self, dir: &Path, remote: &str, url: &str) -> Result<()> {
        self.lock().unwrap().ensure_remote(dir, remote, url)
    }
    fn fetch_pull(&mut self, dir: &Path, remote: &str, number: u64) -> Result<()> {
        self.lock().unwrap().fetch_pull(dir, remote, number)
    }
    fn worktree_add(&mut self, repo: &Path, dir: &Path, branch: &str, start: &str) -> Result<()> {
        self.lock().unwrap().worktree_add(repo, dir, branch, start)
    }
    fn branch_exists(&self, repo: &Path, branch: &str) -> Result<bool> {
        self.lock().unwrap().branch_exists(repo, branch)
    }
    fn branch_ahead(&self, repo: &Path, branch: &str, start: &str) -> Result<u64> {
        self.lock().unwrap().branch_ahead(repo, branch, start)
    }
    fn delete_branch(&mut self, repo: &Path, branch: &str) -> Result<()> {
        self.lock().unwrap().delete_branch(repo, branch)
    }
    fn rename_branch(&mut self, repo: &Path, from: &str, to: &str) -> Result<()> {
        self.lock().unwrap().rename_branch(repo, from, to)
    }
    fn worktree_checkout(&mut self, repo: &Path, dir: &Path, branch: &str) -> Result<()> {
        self.lock().unwrap().worktree_checkout(repo, dir, branch)
    }
    fn checkout_branch(&mut self, dir: &Path, branch: &str) -> Result<()> {
        self.lock().unwrap().checkout_branch(dir, branch)
    }
    fn rev_parse(&self, dir: &Path, rev: &str) -> Result<String> {
        self.lock().unwrap().rev_parse(dir, rev)
    }
    fn merge_base(&self, dir: &Path, a: &str, b: &str) -> Result<String> {
        self.lock().unwrap().merge_base(dir, a, b)
    }
    fn worktree_track(
        &mut self,
        repo: &Path,
        dir: &Path,
        branch: &str,
        remote: &str,
    ) -> Result<()> {
        self.lock()
            .unwrap()
            .worktree_track(repo, dir, branch, remote)
    }
    fn is_worktree_of(&self, repo: &Path, dir: &Path, branch: &str) -> Result<bool> {
        self.lock().unwrap().is_worktree_of(repo, dir, branch)
    }
    fn head(&self, dir: &Path) -> Result<String> {
        self.lock().unwrap().head(dir)
    }
    fn is_clean(&self, dir: &Path) -> Result<bool> {
        self.lock().unwrap().is_clean(dir)
    }
    fn rebase_in_progress(&self, dir: &Path) -> Result<bool> {
        self.lock().unwrap().rebase_in_progress(dir)
    }
    fn branch_head(&self, dir: &Path, branch: &str) -> Result<Option<String>> {
        self.lock().unwrap().branch_head(dir, branch)
    }
    fn behind(&self, dir: &Path, onto: &str) -> Result<u64> {
        self.lock().unwrap().behind(dir, onto)
    }
    fn rebase_onto(&mut self, dir: &Path, onto: &str) -> Result<Rebased> {
        self.lock().unwrap().rebase_onto(dir, onto)
    }
    fn rebase_from(&mut self, dir: &Path, onto: &str, from: &str) -> Result<Rebased> {
        self.lock().unwrap().rebase_from(dir, onto, from)
    }
    fn is_ancestor(&self, dir: &Path, a: &str, b: &str) -> Result<bool> {
        self.lock().unwrap().is_ancestor(dir, a, b)
    }
    fn conflicting_commits(
        &self,
        dir: &Path,
        base: &str,
        head: &str,
        onto: &str,
    ) -> Result<Vec<String>> {
        self.lock()
            .unwrap()
            .conflicting_commits(dir, base, head, onto)
    }
    fn conflicting_files(&self, dir: &Path, head: &str, onto: &str) -> Result<Vec<String>> {
        self.lock().unwrap().conflicting_files(dir, head, onto)
    }
    fn push_with_lease(
        &mut self,
        dir: &Path,
        remote: &str,
        branch: &str,
        expected: &str,
    ) -> Result<Push> {
        self.lock()
            .unwrap()
            .push_with_lease(dir, remote, branch, expected)
    }
    fn free_bytes(&self, dir: &Path) -> Result<u64> {
        self.lock().unwrap().free_bytes(dir)
    }
    fn port_free(&self, port: u16) -> bool {
        self.lock().unwrap().port_free(port)
    }
    fn answers_http(&self, port: u16, path: &str) -> bool {
        self.lock().unwrap().answers_http(port, path)
    }
    fn worktree_move(&mut self, repo: &Path, from: &Path, to: &Path) -> Result<()> {
        self.lock().unwrap().worktree_move(repo, from, to)
    }
    fn worktree_repair(&mut self, repo: &Path, dir: &Path) -> Result<()> {
        self.lock().unwrap().worktree_repair(repo, dir)
    }
    fn worktree_remove(&mut self, repo: &Path, dir: &Path) -> Result<()> {
        // The guard is dropped before the gate is passed: a gate that
        // blocked holding the mutex would freeze the test's own
        // `repo.lock()` while it acts in the gap.
        let gate = self.lock().unwrap().gates.get("worktree_remove").cloned();
        if let Some(gate) = gate {
            gate.pass();
        }
        self.lock().unwrap().worktree_remove(repo, dir)
    }
    fn worktree_detached(&mut self, repo: &Path, dir: &Path, commit: &str) -> Result<()> {
        self.lock().unwrap().worktree_detached(repo, dir, commit)
    }
    fn changes(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        self.lock().unwrap().changes(dir)
    }
    fn status(&self, dir: &Path) -> Result<Vec<Change>> {
        self.lock().unwrap().status(dir)
    }
    fn remote_url(&self, dir: &Path) -> Result<Option<String>> {
        self.lock().unwrap().remote_url(dir)
    }
    fn summary(&self, dir: &Path, base: &str) -> Result<String> {
        self.lock().unwrap().summary(dir, base)
    }
    fn run(&mut self, dir: &Path, argv: &[String], env: &[(String, String)]) -> Result<()> {
        self.lock().unwrap().run(dir, argv, env)
    }
    fn run_confined(
        &mut self,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        confine: &Confine,
    ) -> Result<String> {
        self.lock().unwrap().run_confined(dir, argv, env, confine)
    }
    fn start_check_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        confine: &Confine,
        outer: &[String],
    ) -> Result<()> {
        self.lock()
            .unwrap()
            .start_check_confined(key, dir, argv, env, log, confine, outer)
    }
    fn start_reviewer_confined(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
        confine: &Confine,
    ) -> Result<()> {
        self.lock()
            .unwrap()
            .start_reviewer_confined(key, dir, argv, env, stdout, stderr, confine)
    }
    fn start_check(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        log: &Path,
        outer: &[String],
    ) -> Result<()> {
        self.lock()
            .unwrap()
            .start_check(key, dir, argv, env, log, outer)
    }
    fn poll_check(&mut self, key: &str) -> Option<Result<i32>> {
        self.lock().unwrap().poll_check(key)
    }
    fn start_reviewer(
        &mut self,
        key: &str,
        dir: &Path,
        argv: &[String],
        env: &[(String, String)],
        stdout: &Path,
        stderr: &Path,
    ) -> Result<()> {
        self.lock()
            .unwrap()
            .start_reviewer(key, dir, argv, env, stdout, stderr)
    }
    fn kill_check(&mut self, key: &str) {
        self.lock().unwrap().kill_check(key);
    }
    fn check_gone(&mut self, key: &str) -> bool {
        self.lock().unwrap().check_gone(key)
    }
    fn escalate_check(&mut self, key: &str) {
        self.lock().unwrap().escalate_check(key);
    }
    fn destroy_check(&mut self, key: &str) -> bool {
        self.lock().unwrap().destroy_check(key)
    }
    fn check_group(&self, key: &str) -> Option<CheckGroup> {
        self.lock().unwrap().check_group(key)
    }
    fn adopt_check(&mut self, key: &str, group: &CheckGroup, vouched: bool) -> Adopted {
        self.lock().unwrap().adopt_check(key, group, vouched)
    }
    fn group_running(&self, key: &str, group: &CheckGroup) -> bool {
        self.lock().unwrap().group_running(key, group)
    }
    fn group_of(&self, pid: u32) -> Option<CheckGroup> {
        self.lock().unwrap().group_of(pid)
    }
    fn commits(&self, dir: &Path, base: &str, head: &str) -> Result<Vec<Commit>> {
        self.lock().unwrap().commits(dir, base, head)
    }
    fn replayed_tree(
        &self,
        dir: &Path,
        base: &str,
        head: &str,
        onto: &str,
    ) -> Result<Option<String>> {
        self.lock().unwrap().replayed_tree(dir, base, head, onto)
    }
    fn tree(&self, dir: &Path, rev: &str) -> Result<String> {
        self.lock().unwrap().tree(dir, rev)
    }
    fn replay(&mut self, dir: &Path, onto: &str, groups: &[Group]) -> Result<String> {
        self.lock().unwrap().replay(dir, onto, groups)
    }
    fn set_head(&mut self, dir: &Path, new: &str, old: &str) -> Result<()> {
        self.lock().unwrap().set_head(dir, new, old)
    }
    fn reset_branch(&mut self, dir: &Path, to: &str, expected_from: &str) -> Result<()> {
        self.lock().unwrap().reset_branch(dir, to, expected_from)
    }
    fn keep_ref(&mut self, dir: &Path, name: &str, commit: &str) -> Result<()> {
        self.lock().unwrap().keep_ref(dir, name, commit)
    }
    fn published(&self, dir: &Path, remote: &str, base: &str, head: &str) -> Result<bool> {
        self.lock().unwrap().published(dir, remote, base, head)
    }
    fn range_size(&self, dir: &Path, base: &str, head: &str) -> Result<RangeSize> {
        self.lock().unwrap().range_size(dir, base, head)
    }
    fn changed_files(&self, dir: &Path, base: &str, head: &str) -> Result<Vec<String>> {
        self.lock().unwrap().changed_files(dir, base, head)
    }
    fn absent(&self, dir: &Path, rev: &str, head: &str, names: &[String]) -> Result<Vec<String>> {
        self.lock().unwrap().absent(dir, rev, head, names)
    }
}

/// `yyyymmdd` of `ms` since the epoch, in UTC: the suffix a branch
/// renamed out of a retake's way carries.
#[must_use]
pub fn yyyymmdd(ms: u64) -> String {
    // Hinnant's `civil_from_days`, for days since 1970-01-01 (never
    // negative here, since `ms` is unsigned).
    let z = ms / 86_400_000 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}")
}

/// `dispatch/<number>-<slug>`: the issue title, lowercased, non-word runs
/// as one hyphen, at most 40 characters.
#[must_use]
pub fn branch_name(number: u64, title: &str) -> String {
    let slug_text = slug(title);
    if slug_text.is_empty() {
        format!("dispatch/{number}")
    } else {
        format!("dispatch/{number}-{slug_text}")
    }
}

/// The title part of a branch name: lowercased ASCII alphanumerics,
/// non-word runs as one hyphen, at most 40 characters, no trailing hyphen.
/// Shared by [`branch_name`] and the branch templates so both agree.
#[must_use]
pub fn slug(title: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    slug.trim_end_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use switchboard_control::RECORD_TOKEN_ENV;

    use super::*;

    #[test]
    fn git_children_lose_the_record_token_and_the_callers_git_variables() {
        // `git()` removes only the `GIT_*` this process carries, and setting
        // one here would need `unsafe`, so check whichever it has (a run
        // from the pre-commit hook has some).
        let carried: Vec<_> = std::env::vars_os()
            .filter(|(k, _)| k.to_string_lossy().starts_with("GIT_"))
            .map(|(k, _)| k)
            .collect();
        for cmd in [git(), git_in("/")] {
            let envs: Vec<_> = cmd.get_envs().collect();
            assert!(
                envs.iter()
                    .any(|(k, v)| *k == RECORD_TOKEN_ENV && v.is_none())
            );
            for k in &carried {
                assert!(envs.iter().any(|(e, v)| e == k && v.is_none()));
            }
        }
    }

    #[test]
    fn a_child_never_inherits_the_record_token_unless_its_env_gives_it() {
        let dir = tempfile::tempdir().unwrap();
        let echo: Vec<String> = vec![
            "sh".into(),
            "-c".into(),
            "echo ${SWITCHBOARD_RECORD_TOKEN-unset}".into(),
        ];
        let mut cli = GitCli::default();
        let bare_log = dir.path().join("bare.log");
        cli.start_check("bare", dir.path(), &echo, &[], &bare_log, &[])
            .unwrap();
        let given_log = dir.path().join("given.log");
        let outer: Vec<String> = vec![
            "sh".into(),
            "-c".into(),
            "echo outer; exec \"$@\"".into(),
            "outer".into(),
        ];
        cli.start_check(
            "given",
            dir.path(),
            &echo,
            &[(RECORD_TOKEN_ENV.into(), "t0k".into())],
            &given_log,
            &outer,
        )
        .unwrap();
        assert_eq!(
            poll_to("the bare exit", || cli.poll_check("bare")).unwrap(),
            0
        );
        assert_eq!(
            poll_to("the given exit", || cli.poll_check("given")).unwrap(),
            0
        );
        assert_eq!(std::fs::read_to_string(&bare_log).unwrap(), "unset\n");
        assert_eq!(std::fs::read_to_string(&given_log).unwrap(), "outer\nt0k\n");
    }
    #[test]
    fn a_check_runs_as_a_child_with_its_output_in_the_log_and_is_lost_to_a_new_runner() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("gate.log");
        let mut cli = GitCli::default();
        cli.start_check(
            "k",
            dir.path(),
            &[
                "sh".into(),
                "-c".into(),
                "echo $DISPATCH_LANE; exit 3".into(),
            ],
            &[("DISPATCH_LANE".into(), "backend".into())],
            &log,
            &[],
        )
        .unwrap();
        let code = poll_to("the check's exit", || cli.poll_check("k")).unwrap();
        assert_eq!(code, 3);
        assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "backend");
        assert!(GitCli::default().poll_check("k").unwrap().is_err());
    }

    /// `poll_within` with a ten-second limit.
    fn poll_to<T>(what: &str, ready: impl FnMut() -> Option<T>) -> T {
        poll_within(what, std::time::Duration::from_secs(10), ready)
    }

    /// Polls `ready` every 25 ms until it gives a value; panics naming
    /// `what` once `limit` has passed. A deadline, not a count, so a loaded
    /// machine only makes the test slower.
    fn poll_within<T>(
        what: &str,
        limit: std::time::Duration,
        mut ready: impl FnMut() -> Option<T>,
    ) -> T {
        let deadline = std::time::Instant::now() + limit;
        loop {
            if let Some(value) = ready() {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never saw {what} within {} s",
                limit.as_secs()
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    /// The exit code of the confined check `key`. A check that fails exits
    /// only after the wrapper's `log show` queries and its `sleep 1`, which
    /// under the whole suite can pass `poll_to`'s ten seconds, so it waits 30.
    #[cfg(target_os = "macos")]
    fn confined_exit(cli: &mut GitCli, key: &str) -> i32 {
        let limit = std::time::Duration::from_secs(30);
        poll_within("the confined check's exit", limit, || cli.poll_check(key)).unwrap()
    }

    /// The pid a check's script wrote to `pid` in `dir`, once it has.
    fn written_pid(dir: &Path) -> u32 {
        poll_to("the check's pid", || {
            std::fs::read_to_string(dir.join("pid"))
                .ok()
                .and_then(|text| text.trim().parse().ok())
        })
    }

    /// `ps`'s number for `field` of `pid`, and what the call did, for the
    /// message of an assert on it. The panic on a value that does not
    /// parse carries `ps`'s status and output, so a failed read says
    /// whether `ps` or the value was wrong.
    fn ps_field(field: &str, pid: u32) -> (u32, String) {
        let call = format!("ps -o {field}= -p {pid}");
        let out = Command::new("ps")
            .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
            .output()
            .unwrap_or_else(|e| panic!("{call}: did not start: {e}"));
        let report = format!("{call}: {out:?}");
        let value = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("{report}: {e}"));
        (value, report)
    }

    fn alive(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn a_killed_check_takes_its_process_group_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut cli = GitCli::default();
        cli.start_check(
            "k",
            dir.path(),
            &[
                "sh".into(),
                "-c".into(),
                "sleep 30 & echo $! > pid; wait".into(),
            ],
            &[],
            &dir.path().join("gate.log"),
            &[],
        )
        .unwrap();
        let sleep = written_pid(dir.path());
        let (sh, parent_read) = ps_field("ppid", sleep);
        let (pgid, group_read) = ps_field("pgid", sleep);
        assert_eq!(
            pgid, sh,
            "the check leads its group; {parent_read}; {group_read}"
        );
        cli.kill_check("k");
        poll_to("the check gone", || cli.check_gone("k").then_some(()));
        assert!(!alive(sleep));
    }

    #[test]
    fn a_destroyed_check_leaves_no_group_before_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let mut cli = GitCli::default();
        cli.start_check(
            "k",
            dir.path(),
            &[
                "sh".into(),
                "-c".into(),
                "sleep 60 & echo $! > pid; wait".into(),
            ],
            &[],
            &dir.path().join("command.log"),
            &[],
        )
        .unwrap();
        let sleep = written_pid(dir.path());
        let pgid = cli.check_group("k").unwrap().pgid;
        assert!(cli.destroy_check("k"), "the group emptied within the wait");
        assert!(!group_alive(pgid));
        assert!(!alive(sleep));
        assert!(cli.poll_check("k").unwrap().is_err(), "no longer held");
        assert!(cli.destroy_check("k"), "nothing held reads as gone");
    }

    /// A `sleep` check started in one runner, its group as recorded, and
    /// its child handed to a thread that reaps it, as init reaps what a
    /// dead runner left. Forgetting the child instead would leave a
    /// killed leader a zombie of the test process, and `kill -0` reaches
    /// a zombie, so the group would never read as gone.
    fn orphaned_sleep(dir: &Path) -> CheckGroup {
        let mut previous = GitCli::default();
        previous
            .start_check(
                "k",
                dir,
                &["sleep".into(), "30".into()],
                &[],
                &dir.join("gate.log"),
                &[],
            )
            .unwrap();
        let group = previous.check_group("k").unwrap();
        let mut child = previous.checks.remove("k").unwrap();
        std::thread::spawn(move || child.wait());
        group
    }

    #[test]
    fn an_adopted_orphan_is_stopped_by_its_group() {
        let dir = tempfile::tempdir().unwrap();
        let group = orphaned_sleep(dir.path());
        let (pgid, read) = ps_field("pgid", group.pgid);
        assert_eq!(pgid, group.pgid, "{read}");
        let mut cli = GitCli::default();
        assert_eq!(cli.adopt_check("k", &group, false), Adopted::Killed);
        poll_to("the orphan gone", || cli.check_gone("k").then_some(()));
        assert!(!alive(group.pgid));
    }

    #[test]
    fn a_group_whose_leader_started_at_another_time_is_not_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let group = orphaned_sleep(dir.path());
        let other = CheckGroup {
            leader_started: "never".into(),
            ..group.clone()
        };
        let mut cli = GitCli::default();
        assert_eq!(cli.adopt_check("k", &other, false), Adopted::Gone);
        assert!(group_alive(group.pgid));
        assert!(cli.killed.is_empty());
        let _ = Command::new("kill")
            .args(["-KILL", &group.pgid.to_string()])
            .output();
        poll_to("the sleeper gone", || (!alive(group.pgid)).then_some(()));
    }

    #[test]
    fn a_group_whose_leader_is_gone_is_not_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let mut previous = GitCli::default();
        previous
            .start_check(
                "k",
                dir.path(),
                &["sh".into(), "-c".into(), "sleep 30 & echo $! > pid".into()],
                &[],
                &dir.path().join("gate.log"),
                &[],
            )
            .unwrap();
        let group = previous.check_group("k").unwrap();
        let sleep = written_pid(dir.path());
        let mut leader = previous.checks.remove("k").unwrap();
        leader.wait().unwrap();
        assert!(group_alive(group.pgid), "the sleep is left in the group");
        let mut cli = GitCli::default();
        assert_eq!(cli.adopt_check("k", &group, false), Adopted::Gone);
        assert!(alive(sleep));
        assert!(cli.killed.is_empty());
        let _ = Command::new("kill")
            .args(["-KILL", &sleep.to_string()])
            .output();
        poll_to("the sleeper gone", || (!alive(sleep)).then_some(()));
    }

    #[test]
    fn a_vouched_leaderless_group_is_killed_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut previous = GitCli::default();
        previous
            .start_check(
                "k",
                dir.path(),
                &["sh".into(), "-c".into(), "sleep 30 & echo $! > pid".into()],
                &[],
                &dir.path().join("gate.log"),
                &[],
            )
            .unwrap();
        let group = previous.check_group("k").unwrap();
        let sleep = written_pid(dir.path());
        let mut leader = previous.checks.remove("k").unwrap();
        leader.wait().unwrap();
        assert!(group_alive(group.pgid), "the sleep is left in the group");
        let mut cli = GitCli::default();
        assert_eq!(cli.adopt_check("k", &group, true), Adopted::Killed);
        poll_to("the sleeper gone", || (!alive(sleep)).then_some(()));
        poll_to("the group gone", || cli.check_gone("k").then_some(()));
    }

    #[test]
    fn an_empty_group_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut previous = GitCli::default();
        previous
            .start_check(
                "k",
                dir.path(),
                &["sleep".into(), "30".into()],
                &[],
                &dir.path().join("gate.log"),
                &[],
            )
            .unwrap();
        let group = previous.check_group("k").unwrap();
        previous.kill_check("k");
        poll_to("the check gone", || previous.check_gone("k").then_some(()));
        let mut cli = GitCli::default();
        assert_eq!(cli.adopt_check("k", &group, false), Adopted::Gone);
        assert!(!GitCli::default().group_running("k", &group));
    }

    #[test]
    fn a_group_whose_leader_exited_with_a_child_left_reads_running_and_is_not_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let mut previous = GitCli::default();
        previous
            .start_check(
                "k",
                dir.path(),
                &["sh".into(), "-c".into(), "sleep 30 & echo $! > pid".into()],
                &[],
                &dir.path().join("gate.log"),
                &[],
            )
            .unwrap();
        let group = previous.check_group("k").unwrap();
        let sleep = written_pid(dir.path());
        let mut leader = previous.checks.remove("k").unwrap();
        leader.wait().unwrap();
        let cli = GitCli::default();
        assert!(cli.group_running("k", &group));
        assert!(alive(sleep), "reading the group sends it nothing");
        let _ = Command::new("kill")
            .args(["-KILL", &sleep.to_string()])
            .output();
        poll_to("the sleeper gone", || (!alive(sleep)).then_some(()));
        assert!(!cli.group_running("k", &group));
    }

    #[test]
    fn a_group_led_by_a_process_started_at_another_time_reads_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let group = orphaned_sleep(dir.path());
        let cli = GitCli::default();
        assert!(cli.group_running("k", &group));
        let other = CheckGroup {
            leader_started: "never".into(),
            ..group.clone()
        };
        assert!(!cli.group_running("k", &other));
        assert!(alive(group.pgid));
        let _ = Command::new("kill")
            .args(["-KILL", &group.pgid.to_string()])
            .output();
        poll_to("the sleeper gone", || (!alive(group.pgid)).then_some(()));
    }

    #[test]
    fn a_second_kill_of_a_check_sends_nothing_and_only_escalate_does() {
        let dir = tempfile::tempdir().unwrap();
        let mut cli = GitCli::default();
        cli.start_check(
            "k",
            dir.path(),
            &[
                "sh".into(),
                "-c".into(),
                "sh -c 'trap \"\" TERM; echo ok > ready; sleep 30' & echo $! > pid; wait".into(),
            ],
            &[],
            &dir.path().join("gate.log"),
            &[],
        )
        .unwrap();
        let inner = written_pid(dir.path());
        // The outer shell writes `pid` before the inner one has run its
        // trap, so only `ready` says a TERM will be ignored.
        poll_to("the inner shell's trap", || {
            dir.path().join("ready").exists().then_some(())
        });
        cli.kill_check("k");
        cli.kill_check("k");
        assert!(alive(inner), "a second kill sends no KILL");
        assert!(!cli.check_gone("k"));
        cli.escalate_check("k");
        poll_to("the step-up reached the group", || {
            (!alive(inner)).then_some(())
        });
        assert!(!cli.killed.contains_key("k"));
        cli.escalate_check("k");
        assert!(!alive(inner));
        assert!(cli.killed.is_empty());
    }

    #[test]
    fn port_free_refuses_a_bound_port() {
        let cli = GitCli::default();
        let wildcard = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = wildcard.local_addr().unwrap().port();
        assert!(!cli.port_free(port), "a wildcard listener holds it");
        drop(wildcard);
        let loopback = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = loopback.local_addr().unwrap().port();
        assert!(!cli.port_free(port), "a loopback listener holds it");
        drop(loopback);
        // Another test's connection may take a freed port as its own
        // source port, so freedom is read over a few fresh ones.
        let freed = (0..5).any(|_| {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = l.local_addr().unwrap().port();
            drop(l);
            cli.port_free(port)
        });
        assert!(freed, "a port reads free once closed");
    }

    #[test]
    fn answers_http_reads_a_status_line() {
        use std::io::{Read as _, Write as _};
        let cli = GitCli::default();
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut buf = [0u8; 256];
            let n = stream.read(&mut buf).unwrap();
            let asked = String::from_utf8_lossy(&buf[..n]).into_owned();
            stream.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n").unwrap();
            asked
        });
        assert!(cli.answers_http(port, "/health"), "any status answers");
        assert!(
            serving
                .join()
                .unwrap()
                .starts_with("GET /health HTTP/1.0\r\n")
        );
        // Nothing listening: refused at once.
        assert!(!cli.answers_http(port, "/"));
        // A listener that never answers is given up on.
        let mute = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = mute.local_addr().unwrap().port();
        let started = std::time::Instant::now();
        assert!(!cli.answers_http(port, "/"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn branch_names_are_short_and_safe() {
        assert_eq!(
            branch_name(12, "Escape leaves the field, not the set!"),
            "dispatch/12-escape-leaves-the-field-not-the-set"
        );
        assert_eq!(branch_name(3, "???"), "dispatch/3");
        assert!(branch_name(4, &"word ".repeat(30)).len() <= "dispatch/4-".len() + 40);
    }

    #[test]
    fn the_real_git_cuts_a_worktree_and_reads_its_head() {
        let dir = tempfile::tempdir().unwrap();
        // The clone is the only checkout Dispatch touches.
        let repo = origin_and_clone(dir.path(), "p");
        let origin = dir.path().join("p-origin");
        let mut cli = GitCli::default();
        clone_now(&mut cli, origin.to_str().unwrap(), &repo)
            .expect("a second call finds the clone");
        cli.fetch(&repo, "origin").unwrap();
        let wt = dir.path().join("wt").join("t1");
        cli.worktree_add(&repo, &wt, "dispatch/1-x", "origin/main")
            .unwrap();
        assert!(cli.is_clean(&wt).unwrap());
        assert_eq!(cli.head(&wt).unwrap(), cli.head(&repo).unwrap());
        assert!(cli.is_worktree_of(&repo, &wt, "dispatch/1-x").unwrap());
        assert!(
            !cli.is_worktree_of(&repo, &wt, "main").unwrap(),
            "wrong branch"
        );
        let empty = dir.path().join("wt").join("t2");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(
            !cli.is_worktree_of(&repo, &empty, "dispatch/2-x").unwrap(),
            "no worktree"
        );
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        sh(&other, &["init", "-q", "-b", "dispatch/1-x"]);
        sh(&other, &["commit", "-q", "--allow-empty", "-m", "x"]);
        assert!(
            !cli.is_worktree_of(&repo, &other, "dispatch/1-x").unwrap(),
            "another repository"
        );
        std::fs::write(wt.join("f"), "x").unwrap();
        assert!(!cli.is_clean(&wt).unwrap());
        cli.run(&wt, &["true".to_owned()], &[]).unwrap();
        assert!(cli.run(&wt, &["false".to_owned()], &[]).is_err());
    }

    /// `git <args>` in `dir`, which must succeed. Through `git_in`, so a
    /// test run from a git hook, with the hook's `GIT_DIR` and
    /// `GIT_INDEX_FILE` set, works on the test's repository and never
    /// on the one being committed to.
    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = git_in(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The job directory a test's clone at `dir` uses: beside it, as
    /// `DataDir::clone_job_dir` puts it beside `repos/`.
    fn job_of(dir: &Path) -> PathBuf {
        dir.parent()
            .unwrap()
            .join(clone::CLONES_DIR)
            .join(dir.file_name().unwrap())
    }

    /// `ensure_clone` asked until it is `Ready`, as the runner's passes
    /// would, with a deadline.
    fn clone_now(cli: &mut GitCli, url: &str, dir: &Path) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while cli.ensure_clone(url, dir, &job_of(dir))? == CloneState::Waiting {
            assert!(
                std::time::Instant::now() < deadline,
                "the clone never finished"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(())
    }

    /// An origin with one commit on main, and Dispatch's clone of it.
    fn origin_and_clone(root: &Path, name: &str) -> PathBuf {
        let origin = root.join(format!("{name}-origin"));
        std::fs::create_dir_all(&origin).unwrap();
        sh(&origin, &["init", "-q", "-b", "main"]);
        sh(&origin, &["commit", "-q", "--allow-empty", "-m", "root"]);
        let clone = root.join(format!("{name}-clone"));
        let mut cli = GitCli::default();
        clone_now(&mut cli, origin.to_str().unwrap(), &clone).unwrap();
        clone
    }

    /// The hooks the origin in `hooked_origin_and_clone` carries: each
    /// appends its name and working directory to the log.
    const LOGGED_HOOKS: &[&str] = &[
        "pre-commit",
        "post-commit",
        "post-checkout",
        "reference-transaction",
        "pre-push",
        "pre-rebase",
        "post-rewrite",
    ];

    /// An origin whose tree carries `.githooks` with `LOGGED_HOOKS`
    /// writing to `log`, and Dispatch's clone of it.
    fn hooked_origin_and_clone(root: &Path, log: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let origin = root.join("h-origin");
        let hooks = origin.join(".githooks");
        std::fs::create_dir_all(&hooks).unwrap();
        sh(&origin, &["init", "-q", "-b", "main"]);
        for name in LOGGED_HOOKS {
            let path = hooks.join(name);
            let body = format!("#!/bin/sh\necho \"{name} $(pwd)\" >> '{}'\n", log.display());
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        sh(&origin, &["add", "."]);
        sh(&origin, &["commit", "-q", "-m", "hooks"]);
        let clone = root.join("h-clone");
        clone_now(&mut GitCli::default(), origin.to_str().unwrap(), &clone).unwrap();
        clone
    }

    /// The stored `core.hooksPath` of the clone at `dir`, if any.
    fn stored_hooks_path(dir: &Path) -> Option<String> {
        let out = git_in(dir)
            .args(["config", "--local", "--get", "core.hooksPath"])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// `git commit --allow-empty` in `dir` as an agent or the owner runs
    /// it: no override, so the clone's hooks run. The caller's `GIT_*`
    /// are dropped, as `git()` drops them, for a test run from a hook.
    fn plain_commit(dir: &Path) -> std::process::Output {
        let mut cmd = command("git");
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(k);
            }
        }
        cmd.arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["commit", "-q", "--allow-empty", "-m", "by hand"])
            .output()
            .unwrap()
    }

    fn read_log(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    #[test]
    fn a_fresh_clone_gets_the_hooks_path_when_the_tree_has_githooks() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("hooks.log");
        let clone = hooked_origin_and_clone(dir.path(), &log);
        assert_eq!(stored_hooks_path(&clone).as_deref(), Some(".githooks"));
        // Set after the clone, so no hook ran while cloning.
        assert_eq!(read_log(&log), "");
    }

    #[test]
    fn a_githooks_added_upstream_after_the_clone_is_found_on_the_default_branch() {
        let dir = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(dir.path(), "p");
        assert_eq!(stored_hooks_path(&clone), None);
        let origin = dir.path().join("p-origin");
        std::fs::create_dir_all(origin.join(".githooks")).unwrap();
        std::fs::write(origin.join(".githooks/pre-commit"), "#!/bin/sh\n").unwrap();
        sh(&origin, &["add", "."]);
        sh(&origin, &["commit", "-q", "-m", "hooks"]);
        let mut cli = GitCli::default();
        cli.fetch(&clone, "origin").unwrap();
        clone_now(&mut cli, origin.to_str().unwrap(), &clone).unwrap();
        assert_eq!(stored_hooks_path(&clone).as_deref(), Some(".githooks"));
    }

    #[test]
    fn enable_hooks_leaves_a_directory_that_is_no_clone_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".githooks")).unwrap();
        GitCli::default().enable_hooks(dir.path()).unwrap();
        assert!(!dir.path().join(".git").exists());
    }

    #[test]
    fn a_clone_without_githooks_gets_no_setting() {
        let dir = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(dir.path(), "p");
        assert_eq!(stored_hooks_path(&clone), None);
    }

    #[test]
    fn an_existing_clone_is_repaired_and_a_set_value_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("hooks.log");
        let clone = hooked_origin_and_clone(dir.path(), &log);
        let origin = dir.path().join("h-origin");
        let url = origin.to_str().unwrap();
        // A clone made before Dispatch set the path.
        sh(&clone, &["config", "--local", "--unset", "core.hooksPath"]);
        assert_eq!(stored_hooks_path(&clone), None);
        let mut cli = GitCli::default();
        clone_now(&mut cli, url, &clone).unwrap();
        assert_eq!(stored_hooks_path(&clone).as_deref(), Some(".githooks"));
        // The owner's own value is theirs.
        sh(
            &clone,
            &["config", "--local", "core.hooksPath", "elsewhere"],
        );
        clone_now(&mut cli, url, &clone).unwrap();
        assert_eq!(stored_hooks_path(&clone).as_deref(), Some("elsewhere"));
    }

    #[test]
    fn a_commit_in_a_lane_worktree_runs_the_projects_pre_commit() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("hooks.log");
        let clone = hooked_origin_and_clone(dir.path(), &log);
        let mut cli = GitCli::default();
        let lane = dir.path().join("wt").join("t1");
        cli.worktree_add(&clone, &lane, "dispatch/1-x", "main")
            .unwrap();
        let out = plain_commit(&lane);
        assert!(out.status.success(), "{out:?}");
        let lane = std::fs::canonicalize(&lane).unwrap();
        let text = read_log(&log);
        assert!(
            text.lines()
                .any(|l| l == format!("pre-commit {}", lane.display())),
            "{text}"
        );

        // The lane's own copy runs: one that fails blocks the commit.
        let before = sh(&lane, &["rev-parse", "HEAD"]);
        std::fs::write(lane.join(".githooks/pre-commit"), "#!/bin/sh\nexit 1\n").unwrap();
        let out = plain_commit(&lane);
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(sh(&lane, &["rev-parse", "HEAD"]), before);
    }

    #[test]
    fn dispatchs_own_git_calls_run_no_hook() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("hooks.log");
        let clone = hooked_origin_and_clone(dir.path(), &log);
        let origin = dir.path().join("h-origin");
        let mut cli = GitCli::default();
        assert_eq!(stored_hooks_path(&clone).as_deref(), Some(".githooks"));

        let lane = dir.path().join("wt").join("t1");
        cli.worktree_add(&clone, &lane, "dispatch/1-x", "main")
            .unwrap();
        let detached = dir.path().join("wt").join("d");
        let main = cli.head(&clone).unwrap();
        cli.worktree_detached(&clone, &detached, &main).unwrap();
        cli.worktree_detached(&clone, &detached, &main).unwrap();

        // A rebase that replays a pick onto a moved main.
        sh(&lane, &["commit", "-q", "--allow-empty", "-m", "work"]);
        sh(&origin, &["commit", "-q", "--allow-empty", "-m", "moved"]);
        cli.fetch(&lane, "origin").unwrap();
        assert_eq!(
            cli.rebase_onto(&lane, "origin/main").unwrap(),
            Rebased::Done
        );

        let head = cli.head(&lane).unwrap();
        let onto = cli.rev_parse(&lane, "origin/main").unwrap();
        cli.set_head(&lane, &onto, &head).unwrap();
        assert_eq!(
            cli.push_with_lease(&lane, "origin", "dispatch/1-x", "")
                .unwrap(),
            Push::Pushed
        );
        assert_eq!(read_log(&log), "");
    }

    #[test]
    fn the_real_git_pushes_with_a_lease_and_is_refused_when_the_remote_moved() {
        let dir = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(dir.path(), "p");
        let origin = dir.path().join("p-origin");
        let mut cli = GitCli::default();
        let origin_f = || {
            sh(&origin, &["rev-parse", "refs/heads/f"])
                .trim()
                .to_owned()
        };
        sh(&clone, &["checkout", "-q", "-b", "f"]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "one"]);
        sh(&clone, &["push", "-q", "origin", "f"]);
        let old = sh(&clone, &["rev-parse", "HEAD"]).trim().to_owned();

        sh(
            &clone,
            &["commit", "-q", "--amend", "--allow-empty", "-m", "two"],
        );
        let two = sh(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
        let push = cli.push_with_lease(&clone, "origin", "f", &old).unwrap();
        assert_eq!(push, Push::Pushed);
        assert_eq!(origin_f(), two);

        // Already there: git reports it up to date without checking the
        // lease, and writes nothing.
        let push = cli.push_with_lease(&clone, "origin", "f", &old).unwrap();
        assert_eq!(push, Push::UpToDate);
        assert_eq!(origin_f(), two);

        // Someone else moves the branch; the lease on what we last saw
        // refuses to overwrite it.
        let tree = sh(&origin, &["rev-parse", "refs/heads/f^{tree}"]);
        let theirs = sh(
            &origin,
            &[
                "commit-tree",
                "-p",
                "refs/heads/f",
                "-m",
                "theirs",
                tree.trim(),
            ],
        )
        .trim()
        .to_owned();
        sh(&origin, &["update-ref", "refs/heads/f", &theirs]);
        sh(
            &clone,
            &["commit", "-q", "--amend", "--allow-empty", "-m", "three"],
        );
        let push = cli.push_with_lease(&clone, "origin", "f", &two).unwrap();
        assert_eq!(push, Push::Refused);
        assert_eq!(origin_f(), theirs);

        // A branch the remote does not have is refused too.
        sh(&clone, &["branch", "g"]);
        let push = cli.push_with_lease(&clone, "origin", "g", &old).unwrap();
        assert_eq!(push, Push::Refused);
        let status = git_in(&origin)
            .args(["rev-parse", "--verify", "-q", "refs/heads/g"])
            .output()
            .unwrap()
            .status;
        assert!(!status.success());
    }

    #[test]
    fn the_real_git_makes_and_moves_a_detached_tree_and_no_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = origin_and_clone(dir.path(), "p");
        let first = commit(&repo, "f", "1\n", &["-m", "one"]);
        let second = commit(&repo, "f", "2\n", &["-m", "two"]);
        let branches = sh(&repo, &["branch", "--list"]);
        let mut cli = GitCli::default();
        let wt = dir.path().join("wt").join("base-P");
        cli.worktree_detached(&repo, &wt, &first).unwrap();
        assert_eq!(cli.head(&wt).unwrap(), first);
        assert_eq!(cli.branch_head(&wt, "main").unwrap(), None, "detached");
        cli.worktree_detached(&repo, &wt, &second).unwrap();
        assert_eq!(cli.head(&wt).unwrap(), second);
        assert_eq!(sh(&repo, &["branch", "--list"]), branches, "no branch made");
        // A change the move would overwrite is refused, and kept.
        std::fs::write(wt.join("f"), "mine\n").unwrap();
        cli.worktree_detached(&repo, &wt, &first).unwrap_err();
        assert_eq!(cli.head(&wt).unwrap(), second);
        assert_eq!(std::fs::read_to_string(wt.join("f")).unwrap(), "mine\n");
        // Deleted by hand: its entry is dropped and the tree made again.
        std::fs::remove_dir_all(&wt).unwrap();
        cli.worktree_detached(&repo, &wt, &first).unwrap();
        assert_eq!(cli.head(&wt).unwrap(), first);
    }

    #[test]
    fn the_real_git_puts_a_detached_tree_back_on_its_branch_unless_an_edit_is_in_the_way() {
        let dir = tempfile::tempdir().unwrap();
        let repo = origin_and_clone(dir.path(), "p");
        let first = commit(&repo, "f", "1\n", &["-m", "one"]);
        let second = commit(&repo, "f", "2\n", &["-m", "two"]);
        let mut cli = GitCli::default();
        let wt = dir.path().join("wt").join("lane");
        cli.worktree_add(&repo, &wt, "dispatch/1-x", &second)
            .unwrap();
        cli.worktree_detached(&repo, &wt, &first).unwrap();
        assert_eq!(cli.branch_head(&wt, "dispatch/1-x").unwrap(), None);
        cli.checkout_branch(&wt, "dispatch/1-x").unwrap();
        assert_eq!(
            cli.branch_head(&wt, "dispatch/1-x").unwrap(),
            Some(second.clone())
        );
        // An edit to a file the two commits differ in is refused, and kept.
        cli.worktree_detached(&repo, &wt, &first).unwrap();
        std::fs::write(wt.join("f"), "mine\n").unwrap();
        let err = format!(
            "{:#}",
            cli.checkout_branch(&wt, "dispatch/1-x").unwrap_err()
        );
        assert!(err.contains("would be overwritten"), "{err}");
        assert_eq!(cli.head(&wt).unwrap(), first);
        assert_eq!(std::fs::read_to_string(wt.join("f")).unwrap(), "mine\n");
    }

    #[test]
    fn the_fake_records_a_detached_tree_with_no_branch_head() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("base-P");
        let mut fake = FakeRepo::default();
        fake.worktree_detached(Path::new("/clone"), &wt, "abc")
            .unwrap();
        fake.worktree_detached(Path::new("/clone"), &wt, "def")
            .unwrap();
        assert!(wt.is_dir());
        assert_eq!(fake.branch_head(&wt, "main").unwrap(), None);
        assert_eq!(fake.head(&wt).unwrap(), "def");
        assert_eq!(fake.detached, std::slice::from_ref(&wt), "listed once");
        assert_eq!(
            fake.detached_trees,
            [
                (PathBuf::from("/clone"), wt.clone(), "abc".to_owned()),
                (PathBuf::from("/clone"), wt.clone(), "def".to_owned()),
            ]
        );
        fake.dirty.push(wt.clone());
        fake.worktree_detached(Path::new("/clone"), &wt, "abc")
            .unwrap_err();
    }

    #[test]
    fn status_reads_a_rename_in_either_column_and_says_each_code_in_words() {
        let found = parse_status_z(b" R b.txt\0a.txt\0?? n.txt\0");
        let paths: Vec<&Path> = found.iter().map(|c| c.path.as_path()).collect();
        assert_eq!(paths, [Path::new("b.txt"), Path::new("n.txt")]);
        let word = |code: &[u8; 2]| {
            Change {
                code: *code,
                path: PathBuf::new(),
            }
            .words()
        };
        assert_eq!(word(b"??"), "untracked");
        assert_eq!(word(b"UU"), "unmerged");
        assert_eq!(word(b"AA"), "unmerged");
        assert_eq!(word(b"M "), "staged");
        assert_eq!(word(b" M"), "modified");
        assert_eq!(word(b"AM"), "staged, modified");
        assert!(found[1].untracked());
        assert!(!found[0].untracked());
    }

    #[test]
    fn a_listing_groups_by_tree_puts_tracked_changes_first_and_counts_the_rest() {
        let change = |code: &[u8; 2], path: &str| Change {
            code: *code,
            path: PathBuf::from(path),
        };
        let mut many: Vec<Change> = (0..12).map(|i| change(b"??", &format!("u{i}"))).collect();
        many.push(change(b" M", "src/a.rs"));
        let trees = [
            DirtyTree {
                lane: Some("backend".into()),
                dir: PathBuf::from("/t/backend"),
                changes: vec![change(b"??", "bad\nname"), change(b"M ", "lib.rs")],
            },
            DirtyTree {
                lane: None,
                dir: PathBuf::from("/t"),
                changes: many,
            },
        ];
        assert_eq!(
            listing(&trees, "tree"),
            "lane backend (/t/backend): lib.rs (staged), bad?name (untracked); \
             tree (/t): src/a.rs (modified), u0 (untracked), u1 (untracked), u2 (untracked), \
             u3 (untracked), u4 (untracked), u5 (untracked), u6 (untracked), u7 (untracked), \
             u8 (untracked), and 3 more"
        );
    }

    #[test]
    fn the_real_removal_refuses_untracked_files_the_repository_hides() {
        let dir = tempfile::tempdir().unwrap();
        let repo = origin_and_clone(dir.path(), "p");
        sh(&repo, &["config", "status.showUntrackedFiles", "no"]);
        let mut cli = GitCli::default();
        let wt = dir.path().join("wt").join("t1");
        cli.worktree_add(&repo, &wt, "dispatch/1-x", "origin/main")
            .unwrap();
        std::fs::write(wt.join("notes.txt"), "mine").unwrap();
        let e = cli.worktree_remove(&repo, &wt).unwrap_err();
        assert!(format!("{e:#}").contains("not removed"), "{e:#}");
        assert_eq!(
            std::fs::read_to_string(wt.join("notes.txt")).unwrap(),
            "mine"
        );
        let status = cli.status(&wt).unwrap();
        assert_eq!(status.len(), 1);
        assert!(status[0].untracked());
    }

    #[test]
    fn untracked_files_copied_out_and_removed_let_the_unforced_removal_pass() {
        let dir = tempfile::tempdir().unwrap();
        let repo = origin_and_clone(dir.path(), "p");
        let mut cli = GitCli::default();
        let wt = dir.path().join("wt").join("t1");
        cli.worktree_add(&repo, &wt, "dispatch/1-x", "origin/main")
            .unwrap();
        std::fs::write(wt.join("a.txt"), "a").unwrap();
        std::fs::create_dir_all(wt.join("d")).unwrap();
        std::fs::write(wt.join("d").join("x.txt"), "x").unwrap();
        std::os::unix::fs::symlink("nowhere", wt.join("l")).unwrap();
        let nested = wt.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        sh(&nested, &["init", "-q"]);
        std::fs::write(nested.join("n.txt"), "n").unwrap();
        sh(&nested, &["add", "n.txt"]);
        sh(&nested, &["commit", "-q", "-m", "n"]);
        let status = cli.status(&wt).unwrap();
        assert!(status.iter().all(Change::untracked), "{status:?}");
        let mut paths: Vec<PathBuf> = status.into_iter().map(|c| c.path).collect();
        paths.sort();
        assert_eq!(
            paths,
            ["a.txt", "d/x.txt", "l", "nested"].map(PathBuf::from)
        );
        let aside = dir.path().join("aside").join("1").join("tree");
        copy_out(&wt, &aside, &paths).unwrap();
        assert_eq!(std::fs::read_to_string(aside.join("a.txt")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(aside.join("d/x.txt")).unwrap(), "x");
        assert_eq!(
            std::fs::read_link(aside.join("l")).unwrap(),
            Path::new("nowhere")
        );
        assert_eq!(
            std::fs::read_to_string(aside.join("nested/n.txt")).unwrap(),
            "n"
        );
        assert!(aside.join("nested/.git").is_dir());
        // A second copy into the same place is refused, not merged.
        assert!(copy_out(&wt, &aside, &paths).is_err());
        remove_listed(&wt, &paths).unwrap();
        cli.worktree_remove(&repo, &wt).unwrap();
        assert!(!wt.exists());

        // A tracked edit made after the copy still refuses the removal.
        let wt = dir.path().join("wt").join("t2");
        cli.worktree_add(&repo, &wt, "dispatch/2-x", "origin/main")
            .unwrap();
        std::fs::write(wt.join("kept.rs"), "1").unwrap();
        sh(&wt, &["add", "kept.rs"]);
        sh(&wt, &["commit", "-q", "-m", "kept"]);
        std::fs::write(wt.join("notes.txt"), "mine").unwrap();
        let paths: Vec<PathBuf> = cli
            .status(&wt)
            .unwrap()
            .into_iter()
            .map(|c| c.path)
            .collect();
        let aside = dir.path().join("aside").join("2").join("tree");
        copy_out(&wt, &aside, &paths).unwrap();
        remove_listed(&wt, &paths).unwrap();
        std::fs::write(wt.join("kept.rs"), "2").unwrap();
        assert!(cli.worktree_remove(&repo, &wt).is_err());
        assert_eq!(std::fs::read_to_string(wt.join("kept.rs")).unwrap(), "2");
    }

    #[test]
    fn the_real_git_removes_a_worktree_and_keeps_its_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = origin_and_clone(dir.path(), "p");
        let mut cli = GitCli::default();
        let wt = dir.path().join("wt").join("t1");
        cli.worktree_add(&repo, &wt, "dispatch/1-x", "origin/main")
            .unwrap();
        cli.worktree_remove(&repo, &wt).unwrap();
        assert!(!wt.exists());
        cli.rev_parse(&repo, "refs/heads/dispatch/1-x")
            .expect("the branch stays");
        cli.worktree_remove(&repo, &wt)
            .expect("a second removal finds it gone");
        // Deleted by hand: a success, and the clone forgets it, but not
        // another tree that is missing too (an unmounted volume).
        let gone = dir.path().join("wt").join("t2");
        let unmounted = dir.path().join("wt").join("t4");
        for (tree, branch) in [(&gone, "dispatch/2-x"), (&unmounted, "dispatch/4-x")] {
            cli.worktree_add(&repo, tree, branch, "origin/main")
                .unwrap();
            std::fs::remove_dir_all(tree).unwrap();
        }
        cli.worktree_remove(&repo, &gone).unwrap();
        let list = sh(&repo, &["worktree", "list", "--porcelain"]);
        // Match with the parent: the temp directory's random name can
        // hold "t2" on its own.
        assert!(!list.contains("wt/t2"), "{list}");
        assert!(list.contains("wt/t4"), "{list}");
        // An untracked file: git refuses, and the tree stays.
        let kept = dir.path().join("wt").join("t3");
        cli.worktree_add(&repo, &kept, "dispatch/3-x", "origin/main")
            .unwrap();
        std::fs::write(kept.join("notes.txt"), "mine").unwrap();
        let e = cli.worktree_remove(&repo, &kept).unwrap_err();
        assert!(e.to_string().contains("not removed"), "{e:#}");
        assert!(kept.join("notes.txt").exists());
    }

    #[test]
    fn the_real_git_reads_deletes_renames_and_checks_out_a_kept_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = origin_and_clone(dir.path(), "p");
        let mut cli = GitCli::default();
        let wt = dir.path().join("wt").join("t1");
        let branch = "dispatch/1-x";
        cli.worktree_add(&repo, &wt, branch, "origin/main").unwrap();
        cli.worktree_remove(&repo, &wt).unwrap();
        assert!(cli.branch_exists(&repo, branch).unwrap());
        assert_eq!(cli.branch_ahead(&repo, branch, "origin/main").unwrap(), 0);
        assert!(!cli.branch_exists(&repo, "dispatch/9-missing").unwrap());

        cli.delete_branch(&repo, branch).unwrap();
        cli.worktree_add(&repo, &wt, branch, "origin/main").unwrap();
        let old = commit(&wt, "f", "work\n", &["-m", "work"]);
        let e = cli.delete_branch(&repo, branch).unwrap_err();
        assert!(e.to_string().contains("worktree"), "{e:#}");
        cli.worktree_remove(&repo, &wt).unwrap();
        assert_eq!(cli.branch_ahead(&repo, branch, "origin/main").unwrap(), 1);

        sh(&repo, &["branch", "taken", "origin/main"]);
        assert!(cli.rename_branch(&repo, branch, "taken").is_err());
        cli.rename_branch(&repo, branch, "dispatch/1-x.closed")
            .unwrap();
        assert!(!cli.branch_exists(&repo, branch).unwrap());
        assert!(cli.branch_exists(&repo, "dispatch/1-x.closed").unwrap());

        cli.worktree_checkout(&repo, &wt, "dispatch/1-x.closed")
            .unwrap();
        assert_eq!(cli.head(&wt).unwrap(), old);
        assert!(
            cli.is_worktree_of(&repo, &wt, "dispatch/1-x.closed")
                .unwrap()
        );
    }

    #[test]
    fn yyyymmdd_is_the_utc_day() {
        assert_eq!(yyyymmdd(0), "19700101");
        assert_eq!(yyyymmdd(1_790_985_600_000), "20261003");
        assert_eq!(yyyymmdd(951_782_400_000), "20000229");
        assert_eq!(yyyymmdd(951_868_799_999), "20000229");
    }

    #[test]
    fn changes_reads_renames_and_spaces_from_the_nul_separated_status() {
        let dir = tempfile::tempdir().unwrap();
        let repo = origin_and_clone(dir.path(), "p");
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        sh(&repo, &["add", "a.txt"]);
        sh(&repo, &["commit", "-q", "-m", "a"]);
        sh(&repo, &["mv", "a.txt", "b.txt"]);
        std::fs::write(repo.join("with space.txt"), "x").unwrap();
        let mut found = GitCli::default().changes(&repo).unwrap();
        found.sort();
        assert_eq!(
            found,
            [PathBuf::from("b.txt"), PathBuf::from("with space.txt")]
        );
        assert_eq!(
            parse_status_z(b" M lead.rs\0R  new.rs\0old.rs\0?? nested/\0")
                .into_iter()
                .map(|c| c.path)
                .collect::<Vec<_>>(),
            [
                PathBuf::from("lead.rs"),
                PathBuf::from("new.rs"),
                PathBuf::from("nested")
            ]
        );
    }

    /// The ticket's tree and a lane of a second repository nested in it
    /// at `rel`, a path the outer repository does not ignore.
    fn nested(root: &Path, rel: &str) -> (PathBuf, PathBuf) {
        let mut cli = GitCli::default();
        let outer_clone = origin_and_clone(root, "outer");
        let lane_clone = origin_and_clone(root, "lane");
        let tree = root.join("wt").join("t");
        cli.worktree_add(&outer_clone, &tree, "dispatch/1-x", "origin/main")
            .unwrap();
        let lane = tree.join(rel);
        cli.worktree_add(&lane_clone, &lane, "dispatch/1-x", "origin/main")
            .unwrap();
        (tree, lane)
    }

    #[test]
    fn a_clean_nested_lane_passes_the_preflight_the_plain_status_would_fail() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, lane) = nested(dir.path(), "backend");
        let cli = GitCli::default();
        assert!(
            !cli.is_clean(&tree).unwrap(),
            "the lane is untracked content"
        );
        assert_eq!(cli.changes(&tree).unwrap(), [PathBuf::from("backend")]);
        let lanes = [lane.clone()];
        assert!(uncommitted(&cli, Some(&tree), &lanes).unwrap().is_empty());
        // Beside the lane: refused, naming that file and not the lane.
        std::fs::write(tree.join("stray.txt"), "x").unwrap();
        assert_eq!(
            uncommitted(&cli, Some(&tree), &lanes).unwrap(),
            [tree.join("stray.txt")]
        );
        std::fs::remove_file(tree.join("stray.txt")).unwrap();
        // Inside the lane: refused, naming the lane's file.
        std::fs::write(lane.join("todo.txt"), "x").unwrap();
        assert_eq!(
            uncommitted(&cli, Some(&tree), &lanes).unwrap(),
            [lane.join("todo.txt")]
        );
    }

    #[test]
    fn a_left_out_lane_is_kept_out_of_the_tree_read_and_never_read_itself() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        let chosen = tree.join("backend");
        let unchosen = tree.join("frontend");
        std::fs::create_dir_all(&chosen).unwrap();
        std::fs::create_dir_all(&unchosen).unwrap();
        let mut fake = FakeRepo::default();
        fake.changes.insert(
            tree.clone(),
            vec![
                PathBuf::from("backend"),
                PathBuf::from("frontend"),
                PathBuf::from("src/lib.rs"),
            ],
        );
        fake.changes
            .insert(chosen.clone(), vec![PathBuf::from("todo.txt")]);
        fake.changes
            .insert(unchosen.clone(), vec![PathBuf::from("wip.txt")]);
        let found: Vec<PathBuf> = dirty(
            &fake,
            Some(&tree),
            &[("backend".to_owned(), chosen.clone())],
            std::slice::from_ref(&unchosen),
        )
        .unwrap()
        .into_iter()
        .flat_map(|t| t.changes.into_iter().map(move |c| t.dir.join(c.path)))
        .collect();
        assert_eq!(found, [chosen.join("todo.txt"), tree.join("src/lib.rs")]);
        // Without the left-out list the unchosen lane is the tree's
        // untracked content, as the plain `uncommitted` reads it.
        assert!(
            uncommitted(&fake, Some(&tree), std::slice::from_ref(&chosen))
                .unwrap()
                .contains(&tree.join("frontend"))
        );
    }

    #[test]
    fn a_tree_is_clean_beside_its_nested_lanes_when_both_are() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, lane) = nested(dir.path(), "backend");
        let cli = GitCli::default();
        let lanes = [lane.clone()];
        assert!(is_clean_beside(&cli, &tree, &lanes).unwrap());
        assert_eq!(
            is_clean_beside(&cli, &tree, &[]).unwrap(),
            cli.is_clean(&tree).unwrap(),
            "with no lanes it is the plain check"
        );
        assert!(!is_clean_beside(&cli, &tree, &[]).unwrap());
        std::fs::write(tree.join("stray.txt"), "x").unwrap();
        assert!(!is_clean_beside(&cli, &tree, &lanes).unwrap());
        std::fs::remove_file(tree.join("stray.txt")).unwrap();
        std::fs::write(lane.join("todo.txt"), "x").unwrap();
        assert!(!is_clean_beside(&cli, &tree, &lanes).unwrap());
        std::fs::remove_dir_all(&tree).unwrap();
        assert!(cli.is_clean(&tree).is_err());
        assert!(
            is_clean_beside(&cli, &tree, &lanes).is_err(),
            "a vanished tree errors as the plain check does"
        );
    }

    #[test]
    fn a_lane_under_an_untracked_parent_is_named_at_its_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, lane) = nested(dir.path(), "packages/backend");
        let cli = GitCli::default();
        assert_eq!(
            cli.changes(&tree).unwrap(),
            [PathBuf::from("packages/backend")],
            "not packages/"
        );
        let lanes = [lane];
        assert!(uncommitted(&cli, Some(&tree), &lanes).unwrap().is_empty());
        std::fs::write(tree.join("packages").join("notes.txt"), "x").unwrap();
        assert_eq!(
            uncommitted(&cli, Some(&tree), &lanes).unwrap(),
            [tree.join("packages/notes.txt")],
            "the lane's path is taken out, nothing above or beside it"
        );
    }

    #[test]
    fn a_tree_deleted_by_hand_is_skipped_by_the_preflight_and_forgotten_on_removal() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, lane) = nested(dir.path(), "backend");
        let mut cli = GitCli::default();
        std::fs::remove_dir_all(&tree).unwrap();
        let lanes = [lane.clone()];
        assert!(uncommitted(&cli, Some(&tree), &lanes).unwrap().is_empty());
        let lane_clone = dir.path().join("lane-clone");
        let outer_clone = dir.path().join("outer-clone");
        cli.worktree_remove(&lane_clone, &lane).unwrap();
        cli.worktree_remove(&outer_clone, &tree).unwrap();
        for clone in [&lane_clone, &outer_clone] {
            let list = sh(clone, &["worktree", "list", "--porcelain"]);
            assert_eq!(list.matches("worktree ").count(), 1, "{list}");
        }
    }

    /// A worktree of a fresh clone on `dispatch/1-x`, and the commit it
    /// was cut at.
    fn cut(root: &Path) -> (PathBuf, String) {
        let repo = origin_and_clone(root, "p");
        let wt = root.join("wt").join("t1");
        GitCli::default()
            .worktree_add(&repo, &wt, "dispatch/1-x", "origin/main")
            .unwrap();
        let base = GitCli::default().head(&wt).unwrap();
        (wt, base)
    }

    /// `file` written with `text` and committed with `args` after
    /// `commit`; the new head.
    fn commit(dir: &Path, file: &str, text: &str, args: &[&str]) -> String {
        std::fs::write(dir.join(file), text).unwrap();
        sh(dir, &["add", file]);
        let mut all = vec!["commit", "-q"];
        all.extend_from_slice(args);
        sh(dir, &all);
        sh(dir, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    #[test]
    fn a_range_lists_its_files_with_a_rename_as_both_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let reviewed = commit(&wt, "r", "r1\n", &["-m", "R"]);
        // The base gains a file the branch then merges.
        sh(&wt, &["checkout", "-q", "-b", "side", &base]);
        commit(&wt, "m", "m1\n", &["-m", "M"]);
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        sh(&wt, &["merge", "-q", "--no-edit", "side"]);
        sh(&wt, &["mv", "r", "r2"]);
        sh(&wt, &["commit", "-q", "-m", "rename"]);
        let head = sh(&wt, &["rev-parse", "HEAD"]).trim().to_owned();
        let cli = GitCli::default();
        assert_eq!(
            cli.changed_files(&wt, &reviewed, &head).unwrap(),
            ["m", "r", "r2"]
        );
        // A config that turns rename detection on changes nothing.
        sh(&wt, &["config", "diff.renames", "true"]);
        assert_eq!(
            cli.changed_files(&wt, &reviewed, &head).unwrap(),
            ["m", "r", "r2"]
        );
        assert_eq!(cli.changed_files(&wt, &base, &reviewed).unwrap(), ["r"]);
        assert!(cli.changed_files(&wt, "nope", &head).is_err());
    }

    #[test]
    fn a_range_is_counted_in_commits_files_and_lines() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        commit(&wt, "a", "a1\na2\n", &["-m", "A"]);
        let head = commit(&wt, "b", "b1\n", &["-m", "B"]);
        let size = GitCli::default().range_size(&wt, &base, &head).unwrap();
        assert_eq!(
            size,
            RangeSize {
                commits: 2,
                files: 2,
                insertions: 3,
                deletions: 0
            }
        );
        assert!(GitCli::default().range_size(&wt, "nope", &head).is_err());
        assert_eq!(
            parse_shortstat(" 1 file changed, 2 deletions(-)"),
            (1, 0, 2)
        );
    }

    #[test]
    fn the_real_git_folds_fix_rounds_into_the_commits_they_amend() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let a = commit(&wt, "a", "a1\n", &["-m", "A", "-m", "why A"]);
        let b = commit(&wt, "b", "b1\n", &["-m", "B"]);
        let f1 = commit(&wt, "a", "a2\n", &["--fixup", &a]);
        let p = commit(&wt, "b", "b2\n", &["-m", "plain fix"]);
        let mut cli = GitCli::default();
        let tree_before = cli.tree(&wt, "HEAD").unwrap();
        let commits = cli.commits(&wt, &base, &p).unwrap();
        assert_eq!(
            commits.iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(),
            [a.as_str(), b.as_str(), f1.as_str(), p.as_str()]
        );
        assert_eq!(commits[0].message, "A\n\nwhy A");
        assert_eq!(commits[2].subject(), "fixup! A");
        let ranges = [(b.clone(), f1.clone()), (f1.clone(), p.clone())];
        let groups = crate::history::fold_plan(&commits, &base, &ranges).unwrap();
        let after = cli.replay(&wt, &base, &groups).unwrap();
        assert_eq!(cli.head(&wt).unwrap(), p, "a replay moves nothing");
        assert_eq!(cli.tree(&wt, &after).unwrap(), tree_before);
        cli.set_head(&wt, &after, &p).unwrap();
        assert_eq!(cli.head(&wt).unwrap(), after);
        assert!(cli.is_clean(&wt).unwrap());
        let count = sh(&wt, &["rev-list", "--count", &format!("{base}..HEAD")]);
        assert_eq!(count.trim(), "2");
        assert_eq!(
            sh(&wt, &["log", "-1", "--format=%B", "HEAD~1"]).trim(),
            "A\n\nwhy A"
        );
        assert_eq!(sh(&wt, &["show", "HEAD~1:a"]), "a2\n");
        assert_eq!(
            sh(&wt, &["diff", "--name-only", "HEAD~2", "HEAD~1"]).trim(),
            "a"
        );
        assert_eq!(sh(&wt, &["log", "-1", "--format=%s", "HEAD"]).trim(), "B");
        assert_eq!(sh(&wt, &["show", "HEAD:b"]), "b2\n");
        assert_eq!(cli.tree(&wt, "HEAD").unwrap(), tree_before);
        let reflog = sh(&wt, &["reflog", "--format=%H"]);
        assert!(
            reflog.contains(&p),
            "the old head stays reachable: {reflog}"
        );
    }

    /// A spike's commit, the implementation's and a fixer's `fixup!`:
    /// one commit with the implementation's message and author.
    #[test]
    fn the_real_git_squashes_to_one_commit_with_the_implementations_message() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        commit(&wt, "s", "s1\n", &["-m", "Spike", "-m", "why the spike"]);
        let a = commit(
            &wt,
            "a",
            "a1\n",
            &[
                "--author",
                "Ann <ann@example.com>",
                "-m",
                "A",
                "-m",
                "why A",
            ],
        );
        let head = commit(&wt, "a", "a2\n", &["--fixup", &a]);
        let mut cli = GitCli::default();
        let tree_before = cli.tree(&wt, "HEAD").unwrap();
        let commits = cli.commits(&wt, &base, &head).unwrap();
        let ranges = [(a.clone(), head.clone())];
        let groups = crate::history::one_plan(&commits, &base, &ranges, &[]).unwrap();
        let after = cli.replay(&wt, &base, &groups).unwrap();
        cli.set_head(&wt, &after, &head).unwrap();
        let count = sh(&wt, &["rev-list", "--count", &format!("{base}..HEAD")]);
        assert_eq!(count.trim(), "1");
        assert_eq!(sh(&wt, &["log", "-1", "--format=%B"]).trim(), "A\n\nwhy A");
        assert_eq!(
            sh(&wt, &["log", "-1", "--format=%an <%ae> %ad"]),
            sh(&wt, &["log", "-1", "--format=%an <%ae> %ad", &a])
        );
        assert_eq!(cli.tree(&wt, "HEAD").unwrap(), tree_before);
    }

    /// #566: a `one` fold's commit, rebased onto a moved base (a new
    /// sha), then a rerun's plain commit: the next fold, told the author
    /// read before the rebase, keeps the earlier message and author.
    #[test]
    fn the_real_git_keeps_an_earlier_folds_commit_leading_after_a_rebase() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let a = commit(
            &wt,
            "a",
            "a1\n",
            &[
                "--author",
                "Ann <ann@example.com>",
                "--date",
                "1700000000 -0800",
                "-m",
                "A (#428)",
                "-m",
                "why A",
            ],
        );
        let f = commit(&wt, "a", "a2\n", &["--fixup", &a]);
        let mut cli = GitCli::default();
        let commits = cli.commits(&wt, &base, &f).unwrap();
        let groups = crate::history::one_plan(&commits, &base, &[(a, f.clone())], &[]).unwrap();
        let folded = cli.replay(&wt, &base, &groups).unwrap();
        cli.set_head(&wt, &folded, &f).unwrap();
        let author = cli.commits(&wt, &base, &folded).unwrap()[0].author.clone();
        assert_eq!(author, "Ann <ann@example.com> 1700000000 -0800");
        // The base moves and the branch is brought up to it.
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let onto = commit(&wt, "m", "m1\n", &["-m", "moved"]);
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        sh(&wt, &["rebase", "-q", "--merge", &onto]);
        let rebased = cli.head(&wt).unwrap();
        assert_ne!(rebased, folded, "the rebase gave it another sha");
        let head = commit(
            &wt,
            "b",
            "b1\n",
            &["--author", "Bob <bob@example.com>", "-m", "B"],
        );
        let commits = cli.commits(&wt, &onto, &head).unwrap();
        let groups =
            crate::history::one_plan(&commits, &onto, &[], std::slice::from_ref(&author)).unwrap();
        assert_eq!(groups[0].author_of, rebased);
        let after = cli.replay(&wt, &onto, &groups).unwrap();
        cli.set_head(&wt, &after, &head).unwrap();
        let count = sh(&wt, &["rev-list", "--count", &format!("{onto}..HEAD")]);
        assert_eq!(count.trim(), "1");
        assert_eq!(
            sh(&wt, &["log", "-1", "--format=%B"]).trim(),
            "A (#428)\n\nwhy A"
        );
        assert_eq!(
            sh(&wt, &["log", "-1", "--date=raw", "--format=%an <%ae> %ad"]).trim(),
            author
        );
    }

    /// The change replayed on a moved base is the tree a clean rebase
    /// leaves, even with the base edited beside it, where `git patch-id`
    /// gives another id.
    #[test]
    fn the_real_git_replays_a_change_to_the_tree_a_clean_rebase_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, _) = cut(dir.path());
        let lines = |edits: &[(usize, &str)]| {
            (1..=12)
                .map(|n| {
                    let edit = edits.iter().find(|(at, _)| *at == n);
                    edit.map_or(format!("line {n}\n"), |e| format!("{}\n", e.1))
                })
                .collect::<Vec<_>>()
                .concat()
        };
        let base = commit(&wt, "f", &lines(&[]), &["-m", "file"]);
        commit(&wt, "f", &lines(&[(6, "ours")]), &["-m", "one"]);
        let head = commit(&wt, "g", "g\n", &["-m", "two"]);
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let onto = commit(&wt, "f", &lines(&[(9, "theirs")]), &["-m", "moved"]);
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        sh(&wt, &["rebase", "-q", "--merge", &onto]);
        let cli = GitCli::default();
        let replayed = cli.replayed_tree(&wt, &base, &head, &onto).unwrap();
        assert_eq!(replayed, Some(cli.tree(&wt, "HEAD").unwrap()));
        // A base that changed the same line conflicts.
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let clash = commit(&wt, "f", &lines(&[(6, "theirs")]), &["-m", "clash"]);
        assert_eq!(cli.replayed_tree(&wt, &base, &head, &clash).unwrap(), None);
        // A commit git does not have is an error, not a difference.
        let gone = "0123456789012345678901234567890123456789";
        assert!(cli.replayed_tree(&wt, &base, gone, &onto).is_err());
    }

    /// Two changes that differ only in whitespace, or only in a binary
    /// file, replay to different trees.
    #[test]
    fn the_real_git_tells_a_whitespace_and_a_binary_change_apart() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let onto = commit(&wt, "m", "m\n", &["-m", "moved"]);
        let cli = GitCli::default();
        for (file, one, two) in [("a", "a b\n", "a  b\n"), ("x.bin", "\0\u{1}", "\0\u{2}")] {
            let replay = |text: &str| {
                sh(&wt, &["checkout", "-q", "--detach", &base]);
                let head = commit(&wt, file, text, &["-m", "change"]);
                cli.replayed_tree(&wt, &base, &head, &onto)
                    .unwrap()
                    .unwrap()
            };
            assert_ne!(replay(one), replay(two), "{file}");
        }
    }

    /// The summary the inspect question shows names every commit's
    /// subject since the base, not only the last.
    #[test]
    fn the_summary_lists_every_subject_since_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        commit(&wt, "a", "a1\n", &["-m", "First subject"]);
        commit(&wt, "b", "b1\n", &["-m", "Second subject"]);
        let summary = GitCli::default().summary(&wt, &base).unwrap();
        assert!(summary.contains("First subject"), "{summary}");
        assert!(summary.contains("Second subject"), "{summary}");
    }

    #[test]
    fn the_real_git_refuses_a_conflicting_fold_and_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let a = commit(&wt, "a", "1\n", &["-m", "A"]);
        commit(&wt, "a", "2\n", &["-m", "B"]);
        let fixup = commit(&wt, "a", "3\n", &["--fixup", &a]);
        let mut cli = GitCli::default();
        let commits = cli.commits(&wt, &base, &fixup).unwrap();
        let groups = crate::history::fold_plan(&commits, &base, &[]).unwrap();
        let e = cli.replay(&wt, &base, &groups).unwrap_err().to_string();
        assert!(
            e.contains(&format!("folding {fixup} \"fixup! A\" into {a} conflicts")),
            "{e}"
        );
        assert_eq!(cli.head(&wt).unwrap(), fixup);
        assert!(cli.is_clean(&wt).unwrap());
    }

    /// Two branch commits over a base that moved: only the second
    /// touches what the base changed, so only it is listed, and nothing
    /// in the tree or its refs moves.
    #[test]
    fn the_real_git_lists_only_the_commits_whose_replay_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        commit(&wt, "a", "1\n", &["-m", "A"]);
        let b = commit(&wt, "shared", "branch\n", &["-m", "B"]);
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let onto = commit(&wt, "shared", "base\n", &["-m", "moved"]);
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        let cli = GitCli::default();
        let refs = sh(&wt, &["for-each-ref"]);
        let listed = cli.conflicting_commits(&wt, &base, &b, &onto).unwrap();
        assert_eq!(listed, vec![b.clone()]);
        assert_eq!(cli.head(&wt).unwrap(), b);
        assert!(cli.is_clean(&wt).unwrap());
        assert_eq!(sh(&wt, &["for-each-ref"]), refs, "no ref was written");
        assert!(
            cli.conflicting_commits(&wt, &base, &b, &base)
                .unwrap()
                .is_empty(),
            "onto its own base nothing conflicts"
        );
    }

    /// A base that moved under the branch: the file both changed is
    /// named, a change elsewhere is not, and nothing in the tree or its
    /// refs moves.
    #[test]
    fn the_real_git_names_the_files_a_merge_with_the_base_conflicts_in() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        commit(&wt, "a", "1\n", &["-m", "A"]);
        let b = commit(&wt, "shared", "branch\n", &["-m", "B"]);
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let onto = commit(&wt, "shared", "base\n", &["-m", "moved"]);
        let elsewhere = commit(&wt, "other", "base\n", &["-m", "elsewhere"]);
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let disjoint = commit(&wt, "other", "base\n", &["-m", "disjoint"]);
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        let cli = GitCli::default();
        let refs = sh(&wt, &["for-each-ref"]);
        assert_eq!(
            cli.conflicting_files(&wt, &b, &onto).unwrap(),
            vec!["shared".to_owned()]
        );
        assert_eq!(
            cli.conflicting_files(&wt, &b, &elsewhere).unwrap(),
            vec!["shared".to_owned()]
        );
        assert!(
            cli.conflicting_files(&wt, &b, &disjoint)
                .unwrap()
                .is_empty()
        );
        assert_eq!(cli.head(&wt).unwrap(), b);
        assert!(cli.is_clean(&wt).unwrap());
        assert_eq!(sh(&wt, &["for-each-ref"]), refs, "no ref was written");
    }

    /// A branch and a moved base that conflict on `shared`: the
    /// worktree on the branch, and the base's commit.
    fn diverged(root: &Path) -> (PathBuf, String) {
        let (wt, base) = cut(root);
        commit(&wt, "shared", "branch\n", &["-m", "B"]);
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let onto = commit(&wt, "shared", "base\n", &["-m", "moved"]);
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        (wt, onto)
    }

    /// `git rebase` with `args`, which must stop on the conflict.
    fn rebase_stops(dir: &Path, args: &[&str]) {
        let status = git_in(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "rebase"])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "{args:?} stopped");
    }

    /// A worktree whose branch has a commit adding `lane`, behind a base
    /// that changed another file: a rebase replays a pick with no
    /// conflict. The base's new commit.
    fn moved(root: &Path) -> (PathBuf, String) {
        let (wt, base) = cut(root);
        commit(&wt, "lane", "lane\n", &["-m", "lane"]);
        sh(&wt, &["checkout", "-q", "--detach", &base]);
        let onto = commit(&wt, "main", "main\n", &["-m", "moved"]);
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        (wt, onto)
    }

    /// The author and committer of `dir`'s `HEAD`, as `name <email>`.
    fn idents(dir: &Path) -> (String, String) {
        let out = sh(dir, &["log", "-1", "--format=%an <%ae>%n%cn <%ce>"]);
        let mut lines = out.lines().map(str::to_owned);
        (lines.next().unwrap(), lines.next().unwrap())
    }

    #[test]
    fn the_real_git_rebases_as_dispatch_when_git_has_no_identity() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, onto) = moved(dir.path());
        // Empty values over whatever the machine has: `git var` and a
        // replayed pick both refuse an empty name.
        for key in [
            "user.name",
            "user.email",
            "committer.name",
            "committer.email",
        ] {
            sh(&wt, &["config", "--local", key, ""]);
        }
        let mut cli = GitCli::default();
        assert_eq!(cli.rebase_onto(&wt, &onto).unwrap(), Rebased::Done);
        assert!(cli.is_ancestor(&wt, &onto, "HEAD").unwrap());
        assert_eq!(
            idents(&wt),
            (
                "t <t@t>".to_owned(),
                "dispatch <dispatch@localhost>".to_owned()
            )
        );
    }

    #[test]
    fn the_real_git_keeps_a_configured_committer() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, onto) = moved(dir.path());
        sh(&wt, &["config", "--local", "committer.name", "c"]);
        sh(&wt, &["config", "--local", "committer.email", "c@c"]);
        let mut cli = GitCli::default();
        assert_eq!(cli.rebase_onto(&wt, &onto).unwrap(), Rebased::Done);
        assert_eq!(idents(&wt), ("t <t@t>".to_owned(), "c <c@c>".to_owned()));
    }

    #[test]
    fn a_rebase_that_fails_without_a_conflict_says_why_and_is_aborted() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, onto) = moved(dir.path());
        let before = sh(&wt, &["rev-parse", "HEAD"]).trim().to_owned();
        // The format too: a global `ssh` or `x509` one signs with another
        // program than `gpg.program`.
        sh(&wt, &["config", "--local", "commit.gpgsign", "true"]);
        sh(&wt, &["config", "--local", "gpg.format", "openpgp"]);
        sh(&wt, &["config", "--local", "gpg.program", "false"]);
        let mut cli = GitCli::default();
        let Rebased::Failed(git) = cli.rebase_onto(&wt, &onto).unwrap() else {
            panic!("not a failure");
        };
        assert!(git.contains("sign"), "{git}");
        assert!(!git.contains("hint:"), "{git}");
        assert_eq!(
            cli.branch_head(&wt, "dispatch/1-x").unwrap(),
            Some(before),
            "checked out at its old head"
        );
        assert!(!cli.rebase_in_progress(&wt).unwrap());
    }

    #[test]
    fn a_rebase_keeps_an_empty_commit_under_the_apply_backend() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, onto) = moved(dir.path());
        sh(&wt, &["commit", "-q", "--allow-empty", "-m", "empty"]);
        sh(&wt, &["config", "--local", "rebase.backend", "apply"]);
        let mut cli = GitCli::default();
        assert_eq!(cli.rebase_onto(&wt, &onto).unwrap(), Rebased::Done);
        let count = sh(&wt, &["rev-list", "--count", &format!("{onto}..HEAD")]);
        assert_eq!(count.trim(), "2", "both commits kept");
    }

    #[test]
    fn a_conflict_is_told_apart_even_when_rerere_resolves_it() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, onto) = diverged(dir.path());
        let before = sh(&wt, &["rev-parse", "HEAD"]).trim().to_owned();
        let mut cli = GitCli::default();
        assert_eq!(cli.rebase_onto(&wt, &onto).unwrap(), Rebased::Conflict);
        assert_eq!(
            cli.branch_head(&wt, "dispatch/1-x").unwrap(),
            Some(before.clone())
        );
        assert!(!cli.rebase_in_progress(&wt).unwrap());

        // A resolution recorded by hand, then replayed by rerere.
        sh(&wt, &["config", "--local", "rerere.enabled", "true"]);
        sh(&wt, &["config", "--local", "rerere.autoupdate", "true"]);
        rebase_stops(&wt, &[&onto]);
        std::fs::write(wt.join("shared"), "resolved\n").unwrap();
        sh(&wt, &["add", "shared"]);
        sh(&wt, &["rerere"]);
        sh(&wt, &["rebase", "--abort"]);
        assert_eq!(cli.rebase_onto(&wt, &onto).unwrap(), Rebased::Conflict);
        assert_eq!(cli.branch_head(&wt, "dispatch/1-x").unwrap(), Some(before));
        assert!(!cli.rebase_in_progress(&wt).unwrap());
    }

    #[test]
    fn a_rebase_message_drops_hints_and_keeps_the_last_lines() {
        let status = std::process::Command::new("false").status().unwrap();
        let err = "error: one\r\nhint: do this\n\nfatal: two\n";
        assert_eq!(rebase_message(err, status), "error: one; fatal: two");
        let many = (0..12)
            .map(|n| format!("e{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            rebase_message(&many, status),
            "e2; e3; e4; e5; e6; e7; e8; e9; e10; e11"
        );
        assert!(rebase_message("hint: x\n", status).starts_with("git rebase exited"));
    }

    #[test]
    fn the_real_git_sees_a_stopped_rebase_of_either_backend() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, onto) = diverged(dir.path());
        let mut cli = GitCli::default();
        assert!(!cli.rebase_in_progress(&wt).unwrap());
        rebase_stops(&wt, &[&onto]);
        assert!(cli.rebase_in_progress(&wt).unwrap(), "rebase-merge");
        sh(&wt, &["rebase", "--abort"]);
        assert!(!cli.rebase_in_progress(&wt).unwrap());
        rebase_stops(&wt, &["--apply", &onto]);
        assert!(cli.rebase_in_progress(&wt).unwrap(), "rebase-apply");
        let err = cli.rebase_onto(&wt, &onto).unwrap_err();
        assert!(err.to_string().contains("already in progress"), "{err}");
        assert!(cli.rebase_in_progress(&wt).unwrap(), "left as it was");
        // A main checkout's `--git-path` is relative to it, not to the
        // process's directory.
        let main = dir.path().join("p-origin");
        commit(&main, "shared", "main\n", &["-m", "main"]);
        sh(&main, &["checkout", "-q", "-b", "side", "HEAD~1"]);
        commit(&main, "shared", "side\n", &["-m", "side"]);
        assert!(!cli.rebase_in_progress(&main).unwrap());
        rebase_stops(&main, &["main"]);
        assert!(cli.rebase_in_progress(&main).unwrap(), "a main checkout");
    }

    #[test]
    fn the_real_git_branch_head_is_none_off_the_branch() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, onto) = diverged(dir.path());
        let cli = GitCli::default();
        let tip = cli.head(&wt).unwrap();
        let branch = "dispatch/1-x";
        assert_eq!(cli.branch_head(&wt, branch).unwrap(), Some(tip.clone()));
        sh(&wt, &["checkout", "-q", "--detach", &onto]);
        assert_eq!(cli.branch_head(&wt, branch).unwrap(), None);
        assert_eq!(cli.behind(&wt, &onto).unwrap(), 0, "HEAD is not the branch");
        sh(&wt, &["checkout", "-q", branch]);
        rebase_stops(&wt, &[&onto]);
        assert_eq!(cli.branch_head(&wt, branch).unwrap(), None);
        sh(&wt, &["rebase", "--abort"]);
        sh(&wt, &["checkout", "-q", "-b", "other"]);
        assert_eq!(cli.branch_head(&wt, branch).unwrap(), None);
        assert_eq!(
            sh(&wt, &["rev-parse", branch]).trim(),
            tip,
            "the branch untouched"
        );
    }

    #[test]
    fn the_real_git_finds_a_name_absent_only_when_neither_diff_nor_tree_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, _) = cut(dir.path());
        commit(&wt, "gone.rs", "fn removed_name() {}\n", &["-m", "old"]);
        sh(&wt, &["rm", "-q", "gone.rs"]);
        sh(&wt, &["commit", "-q", "-m", "drop"]);
        std::fs::create_dir_all(wt.join("src")).unwrap();
        let a = commit(
            &wt,
            "src/lib.rs",
            "fn old_name() {}\nfn kept() {}\n",
            &["-m", "A"],
        );
        let fixup = commit(
            &wt,
            "src/lib.rs",
            "fn new_name() {}\nfn kept() {}\n",
            &["--fixup", &a],
        );
        let cli = GitCli::default();
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        // `A`'s own diff adds `old_name`, so judged on `A` it is present
        // although the fixup renamed it away.
        let asked = names(&[
            "old_name",
            "kept",
            "lib.rs",
            "src/lib.rs",
            "removed_name",
            "--nope",
            "Thing.kept",
            "gone.rs",
        ]);
        assert_eq!(
            cli.absent(&wt, &format!("{fixup}~1"), &fixup, &asked)
                .unwrap(),
            ["removed_name", "--nope", "gone.rs"],
            "a field is found by its last segment; a removed file in a tree of its kind is a path, absent"
        );
        let drop = format!("{fixup}~2");
        assert_eq!(
            cli.absent(
                &wt,
                &drop,
                &fixup,
                &names(&["removed_name", "old_name", "kept"])
            )
            .unwrap(),
            ["old_name"],
            "renamed away and not in this diff: absent; one the commit removed is in its diff, one in the tree is present"
        );
        assert!(cli.absent(&wt, &fixup, &fixup, &[]).unwrap().is_empty());
    }

    #[test]
    fn set_head_is_refused_when_the_branch_moved() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let one = commit(&wt, "a", "1\n", &["-m", "one"]);
        let mut cli = GitCli::default();
        assert!(
            cli.set_head(&wt, &base, &base).is_err(),
            "not at the old head"
        );
        assert_eq!(cli.head(&wt).unwrap(), one);
        sh(&wt, &["checkout", "-q", "--detach"]);
        let e = cli.set_head(&wt, &base, &one).unwrap_err();
        assert!(format!("{e:#}").contains("no branch checked out"), "{e:#}");
        assert_eq!(cli.head(&wt).unwrap(), one);
    }

    #[test]
    fn reset_branch_is_refused_when_the_branch_moved_the_tree_is_dirty_or_detached() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let one = commit(&wt, "a", "1\n", &["-m", "one"]);
        let mut cli = GitCli::default();
        assert!(
            cli.reset_branch(&wt, &base, &base).is_err(),
            "not at the expected head"
        );
        assert_eq!(cli.head(&wt).unwrap(), one);
        // A change to a file the reset would rewrite is kept by refusing.
        std::fs::write(wt.join("a"), "edited\n").unwrap();
        assert!(cli.reset_branch(&wt, &base, &one).is_err(), "dirty");
        assert_eq!(cli.head(&wt).unwrap(), one);
        sh(&wt, &["checkout", "-q", "--", "a"]);
        sh(&wt, &["checkout", "-q", "--detach"]);
        let e = cli.reset_branch(&wt, &base, &one).unwrap_err();
        assert!(format!("{e:#}").contains("no branch checked out"), "{e:#}");
        sh(&wt, &["checkout", "-q", "dispatch/1-x"]);
        cli.reset_branch(&wt, &base, &one).unwrap();
        assert_eq!(cli.head(&wt).unwrap(), base);
        assert!(cli.is_clean(&wt).unwrap());
    }

    #[test]
    fn keep_ref_holds_a_commit_its_branch_was_reset_away_from() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let one = commit(&wt, "a", "1\n", &["-m", "one"]);
        let mut cli = GitCli::default();
        let name = "refs/dispatch/restart/1/5000-docs-site";
        cli.keep_ref(&wt, name, &one).unwrap();
        cli.keep_ref(&wt, name, &one).unwrap();
        cli.reset_branch(&wt, &base, &one).unwrap();
        assert_eq!(
            output(git_in(&wt).args(["rev-parse", name])).unwrap(),
            one,
            "the ref still names the commit the branch left"
        );
        assert!(cli.keep_ref(&wt, "refs/dispatch/bad..name", &one).is_err());
    }

    #[test]
    fn the_fake_reset_branch_refuses_as_git_does() {
        let dir = PathBuf::from("/wt");
        let mut fake = FakeRepo::default();
        fake.heads.insert(dir.clone(), "head0002".into());
        assert!(fake.reset_branch(&dir, "head0001", "head0009").is_err());
        fake.dirty.push(dir.clone());
        assert!(fake.reset_branch(&dir, "head0001", "head0002").is_err());
        fake.dirty.clear();
        fake.detached.push(dir.clone());
        assert!(fake.reset_branch(&dir, "head0001", "head0002").is_err());
        fake.detached.clear();
        fake.mid_rebase.push(dir.clone());
        assert!(fake.reset_branch(&dir, "head0001", "head0002").is_err());
        fake.mid_rebase.clear();
        assert!(fake.resets.is_empty() && fake.head(&dir).unwrap() == "head0002");
        fake.reset_branch(&dir, "head0001", "head0002").unwrap();
        assert_eq!(fake.head(&dir).unwrap(), "head0001");
    }

    #[test]
    fn the_real_git_reads_a_branch_as_published_only_with_its_own_commits() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, base) = cut(dir.path());
        let cli = GitCli::default();
        assert!(
            !cli.published(&wt, "origin", &base, "HEAD").unwrap(),
            "no remote ref"
        );
        sh(&wt, &["push", "-q", "origin", "dispatch/1-x"]);
        assert!(
            !cli.published(&wt, "origin", &base, "HEAD").unwrap(),
            "the remote holds only the base"
        );
        let head = commit(&wt, "a", "1\n", &["-m", "one"]);
        assert!(
            !cli.published(&wt, "origin", &base, &head).unwrap(),
            "the commit is not pushed yet"
        );
        sh(&wt, &["push", "-q", "origin", "dispatch/1-x"]);
        assert!(cli.published(&wt, "origin", &base, &head).unwrap());
    }

    /// Whether this Mac has `sandbox-exec`; the confined tests skip
    /// without it.
    #[cfg(target_os = "macos")]
    fn sandbox_exec() -> bool {
        Path::new("/usr/bin/sandbox-exec").exists()
    }

    /// A tree under `$HOME`, outside the temp directory the sandbox
    /// always allows, so a write that lands in it was let through by
    /// the tree's own grant.
    #[cfg(target_os = "macos")]
    fn home_tree() -> tempfile::TempDir {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        let dir = tempfile::Builder::new()
            .prefix(".dispatch-tree-")
            .tempdir_in(home)
            .unwrap();
        assert!(
            !dir.path()
                .starts_with(std::env::temp_dir().canonicalize().unwrap())
        );
        dir
    }

    #[cfg(target_os = "macos")]
    fn confined_to(dir: &Path) -> Confine {
        Confine {
            writable: vec![dir.to_path_buf()],
            network: Network::Allow,
        }
    }

    /// What a confined check that writes inside its tree and then
    /// outside it leaves behind: the exit code, whether the outside
    /// write landed, the log's text and the outside path.
    #[cfg(target_os = "macos")]
    fn probe_write_outside(dir: &Path) -> (i32, bool, String, PathBuf) {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        let probe = home.join(format!(".dispatch-probe-{}", std::process::id()));
        let log = dir.join("checks.log");
        let mut cli = GitCli::default();
        cli.start_check_confined(
            "k",
            dir,
            &[
                "sh".into(),
                "-c".into(),
                "touch ok && touch \"$HOME/.dispatch-probe-$PROBE\"".into(),
            ],
            &[("PROBE".into(), std::process::id().to_string())],
            &log,
            &confined_to(dir),
            &[],
        )
        .unwrap();
        let code = confined_exit(&mut cli, "k");
        let exists = probe.exists();
        let _ = std::fs::remove_file(&probe);
        let text = std::fs::read_to_string(&log).unwrap();
        (code, exists, text, probe)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_confined_check_writes_its_tree_and_is_refused_outside_it() {
        if !sandbox_exec() {
            return;
        }
        let dir = home_tree();
        let (code, exists, text, _) = probe_write_outside(dir.path());
        assert_ne!(code, 0);
        assert!(dir.path().join("ok").exists());
        assert!(!exists, "the write outside the tree was refused");
        assert!(text.starts_with("dispatch: confined; writable "), "{text}");
        assert!(text.contains("Operation not permitted"), "{text}");
    }

    /// The kernel's `deny(1)` line reaches the unified log on its own
    /// time, and after a burst of refusals (the whole suite's confined
    /// checks at once) it lands after the reporting script's one retry,
    /// or not at all for a while. So the suite asserts only that the
    /// write was refused, and this test, run alone on a quiet machine,
    /// asserts that the log names what was refused:
    /// `cargo test --locked -p dispatch --lib a_failed_confined_check_names_the_refused_write -- --ignored`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "reads the kernel's sandbox line from the unified log, which lags under the whole suite"]
    fn a_failed_confined_check_names_the_refused_write() {
        if !sandbox_exec() {
            return;
        }
        let dir = home_tree();
        let (_, _, text, probe) = probe_write_outside(dir.path());
        let deny = format!("deny(1) file-write-create {}", probe.display());
        assert!(text.contains(&deny), "{text}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_confined_check_killed_by_a_signal_polls_as_minus_one() {
        if !sandbox_exec() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let argv: Vec<String> = vec!["sh".into(), "-c".into(), "kill -KILL $$".into()];
        let log = dir.path().join("checks.log");
        let mut cli = GitCli::default();
        cli.start_check_confined(
            "c",
            dir.path(),
            &argv,
            &[],
            &log,
            &confined_to(dir.path()),
            &[],
        )
        .unwrap();
        cli.start_check(
            "u",
            dir.path(),
            &argv,
            &[],
            &dir.path().join("bare.log"),
            &[],
        )
        .unwrap();
        let confined = confined_exit(&mut cli, "c");
        let bare = poll_to("the bare exit", || cli.poll_check("u")).unwrap();
        assert_eq!((confined, bare), (-1, -1));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(!text.contains("dispatch: sandbox:"), "{text}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_confined_check_that_exits_over_128_keeps_its_code() {
        if !sandbox_exec() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("checks.log");
        let mut cli = GitCli::default();
        cli.start_check_confined(
            "c",
            dir.path(),
            &["sh".into(), "-c".into(), "exit 255".into()],
            &[],
            &log,
            &confined_to(dir.path()),
            &[],
        )
        .unwrap();
        let code = confined_exit(&mut cli, "c");
        assert_eq!(code, 255);
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 1, "only the header: {text}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_confined_run_writes_its_tree_and_returns_the_header() {
        if !sandbox_exec() {
            return;
        }
        let dir = home_tree();
        let mut cli = GitCli::default();
        let header = cli
            .run_confined(
                dir.path(),
                &["touch".into(), "ok".into()],
                &[],
                &confined_to(dir.path()),
            )
            .unwrap();
        assert!(
            header.starts_with("dispatch: confined; writable "),
            "{header}"
        );
        assert!(dir.path().join("ok").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_confined_run_is_the_header_the_command_and_its_stderr() {
        if !sandbox_exec() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut cli = GitCli::default();
        let err = cli
            .run_confined(
                dir.path(),
                &["sh".into(), "-c".into(), "echo nope >&2; exit 3".into()],
                &[],
                &confined_to(dir.path()),
            )
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.starts_with("dispatch: confined; writable "), "{text}");
        assert!(text.ends_with("exited exit status: 3: nope"), "{text}");
        assert!(!text.contains("sandbox-exec"), "{text}");
    }

    /// An origin served through an upload-pack that waits for a gate
    /// file, so a clone of it runs until the test opens the gate. On
    /// drop the gate opens and every group the test noted is killed.
    struct Gated {
        _root: tempfile::TempDir,
        url: String,
        gate: PathBuf,
        /// Written by the upload-pack: git is running in the group.
        asked: PathBuf,
        script: PathBuf,
        dir: PathBuf,
        job: PathBuf,
        groups: Vec<u32>,
    }

    impl Gated {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let root = tempfile::tempdir().unwrap();
            let origin = root.path().join("origin");
            std::fs::create_dir_all(origin.join(".githooks")).unwrap();
            sh(&origin, &["init", "-q", "-b", "main"]);
            std::fs::write(origin.join(".githooks/pre-commit"), "#!/bin/sh\n").unwrap();
            sh(&origin, &["add", "."]);
            sh(&origin, &["commit", "-q", "-m", "root"]);
            let gate = root.path().join("gate");
            let asked = root.path().join("asked");
            let script = root.path().join("upload-pack.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nexec git upload-pack \"$@\"\n",
                    asked.display(),
                    gate.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let dir = root.path().join("repos").join("p");
            let job = root.path().join(clone::CLONES_DIR).join("p");
            Self {
                url: format!("file://{}", origin.display()),
                gate,
                asked,
                script,
                dir,
                job,
                groups: Vec::new(),
                _root: root,
            }
        }

        /// A runner whose clones go through the gated upload-pack.
        fn cli(&self) -> GitCli {
            GitCli {
                clone_extra: vec!["-u".into(), self.script.display().to_string()],
                ..GitCli::default()
            }
        }

        fn ensure(&mut self, cli: &mut GitCli) -> Result<CloneState> {
            let state = cli.ensure_clone(&self.url, &self.dir, &self.job);
            if let Some(j) = clone::read_job(&self.job)
                && j.ours
                && !self.groups.contains(&j.pid)
            {
                self.groups.push(j.pid);
            }
            state
        }

        fn open(&self) {
            std::fs::write(&self.gate, "").unwrap();
        }
    }

    impl Drop for Gated {
        fn drop(&mut self) {
            if std::thread::panicking() {
                // What a failed test left in each group, seen before the gate
                // opens. No `unwrap`: a second panic in a drop aborts the binary.
                if let Ok(out) = command("ps")
                    .args(["-A", "-ww", "-o", "pid=,ppid=,pgid=,state=,command="])
                    .output()
                {
                    let out = String::from_utf8_lossy(&out.stdout);
                    for pgid in &self.groups {
                        eprintln!("group {pgid}, asked={}", self.asked.exists());
                        let pgid = pgid.to_string();
                        for l in out.lines() {
                            if l.split_whitespace().nth(2) == Some(pgid.as_str()) {
                                eprintln!("  member {l}");
                            }
                        }
                    }
                }
            }
            let _ = std::fs::write(&self.gate, "");
            for pgid in &self.groups {
                kill_group(*pgid);
            }
        }
    }

    /// Polls `f` until it holds, failing after a deadline.
    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !f() {
            assert!(std::time::Instant::now() < deadline, "never: {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_clone_runs_off_the_pass_and_is_taken_up_when_it_ends() {
        let mut g = Gated::new();
        let mut cli = g.cli();
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        assert!(!g.dir.exists(), "staged, not at its place");
        let j = clone::read_job(&g.job).unwrap();
        assert!(j.ours);
        assert!(clone::pending(&g.job));
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        assert_eq!(clone::read_job(&g.job).unwrap().pid, j.pid, "one clone");
        g.open();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while g.ensure(&mut cli).unwrap() == CloneState::Waiting {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(clone::marker(&g.dir).exists());
        assert!(!g.job.exists());
        assert_eq!(stored_hooks_path(&g.dir).as_deref(), Some(".githooks"));
        assert!(cli.clones.is_empty(), "reaped");
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Ready);
    }

    #[test]
    fn a_restarted_runner_waits_for_the_clone_and_completes_it_from_its_exit() {
        let mut g = Gated::new();
        let mut first = g.cli();
        assert_eq!(g.ensure(&mut first).unwrap(), CloneState::Waiting);
        let pid = clone::read_job(&g.job).unwrap().pid;
        let mut second = g.cli();
        assert_eq!(g.ensure(&mut second).unwrap(), CloneState::Waiting);
        assert!(second.clones.is_empty(), "no second clone");
        assert_eq!(clone::read_job(&g.job).unwrap().pid, pid);
        // The clone ends with no runner polling it.
        g.open();
        until("the wrapper writes exit", || {
            clone::exit_file(&g.job).exists()
        });
        assert_eq!(g.ensure(&mut second).unwrap(), CloneState::Ready);
        assert!(clone::marker(&g.dir).exists());
        assert!(!g.job.exists());
        first.reap(&g.dir);
    }

    #[test]
    fn a_killed_clone_is_started_again_by_a_new_runner_and_fails_its_own() {
        let mut g = Gated::new();
        let mut first = g.cli();
        assert_eq!(g.ensure(&mut first).unwrap(), CloneState::Waiting);
        let pid = clone::read_job(&g.job).unwrap().pid;
        // A group signal can miss a child being forked, and the gated script
        // would then keep the group alive, so signal only once it is running.
        until("git reaches the upload-pack", || g.asked.exists());
        kill_term(pid);
        first.reap(&g.dir);
        until("the group is gone", || !group_alive(pid));
        assert!(
            !clone::exit_file(&g.job).exists(),
            "TERM takes the wrapper too, but it wrote exit {:?}",
            std::fs::read_to_string(clone::exit_file(&g.job)).unwrap_or_default()
        );
        // The first clone's file would let the next wait pass at once.
        std::fs::remove_file(&g.asked).unwrap();
        // Under a runner that did not spawn it: cleaned and started again.
        let mut second = g.cli();
        assert_eq!(g.ensure(&mut second).unwrap(), CloneState::Waiting);
        let again = clone::read_job(&g.job).unwrap().pid;
        assert_ne!(again, pid);
        // Under the runner that spawned it: an error, not a loop.
        until("git reaches the upload-pack again", || g.asked.exists());
        kill_term(again);
        let mut answer = Ok(CloneState::Waiting);
        until("the owner reports it", || {
            answer = g.ensure(&mut second);
            !matches!(answer, Ok(CloneState::Waiting))
        });
        let e = answer.unwrap_err().to_string();
        assert!(e.contains("no exit status"), "{e}");
        assert!(!g.job.exists());
        assert!(!g.dir.exists());
    }

    #[test]
    fn a_clone_whose_wrapper_ends_first_is_still_this_runners() {
        let mut g = Gated::new();
        let mut cli = g.cli();
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        let pid = clone::read_job(&g.job).unwrap().pid;
        until("git reaches the upload-pack", || g.asked.exists());
        command("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap();
        until("the wrapper ends", || {
            let wrapper = cli.clones.get_mut(&g.dir).unwrap();
            wrapper.try_wait().unwrap().is_some()
        });
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        kill_group(pid);
        until("the group is gone", || !group_alive(pid));
        let e = g.ensure(&mut cli).unwrap_err().to_string();
        assert!(e.contains("no exit status"), "{e}");
        assert!(cli.clones.is_empty());
        assert!(!g.job.exists());
    }

    fn kill_term(pgid: u32) {
        command("kill")
            .args(["-TERM", "--", &format!("-{pgid}")])
            .status()
            .unwrap();
    }

    #[test]
    fn a_bad_url_fails_with_gits_reason_and_leaves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("repos").join("p");
        let url = format!("file://{}", root.path().join("missing").display());
        let e = clone_now(&mut GitCli::default(), &url, &dir)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("git clone exited 128: "), "{e}");
        assert!(e.contains("missing"), "{e}");
        assert!(!dir.exists());
        assert!(!job_of(&dir).exists());
    }

    #[test]
    fn a_clone_stopped_on_a_prompt_is_killed_and_fails() {
        let mut g = Gated::new();
        let mut cli = g.cli();
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        let pid = clone::read_job(&g.job).unwrap().pid;
        command("kill")
            .args(["-STOP", "--", &format!("-{pid}")])
            .status()
            .unwrap();
        until("the group shows stopped", || group_stopped(pid));
        let e = g.ensure(&mut cli).unwrap_err().to_string();
        assert!(e.contains("terminal prompt"), "{e}");
        until("the group is gone", || !group_alive(pid));
        assert!(!g.job.exists());
        assert!(!g.dir.exists());
    }

    #[test]
    fn a_killed_group_is_waited_for_until_it_has_no_member() {
        let mut child = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let early = wait_group_gone(pid, std::time::Duration::from_millis(50));
        kill_group(pid);
        child.wait().unwrap();
        // Asserted after the kill, so a failure leaves no `sleep`.
        assert!(!early, "a live group is not gone");
        assert!(wait_group_gone(pid, std::time::Duration::from_secs(60)));
    }

    #[test]
    fn a_stopped_clone_whose_job_cannot_be_removed_still_fails_with_the_prompt_reason() {
        use std::os::unix::fs::PermissionsExt as _;
        let mut g = Gated::new();
        let mut cli = g.cli();
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        let pid = clone::read_job(&g.job).unwrap().pid;
        command("kill")
            .args(["-STOP", "--", &format!("-{pid}")])
            .status()
            .unwrap();
        until("the group shows stopped", || group_stopped(pid));
        // A directory whose entries cannot be unlinked: `remove_dir_all`
        // fails on it (needs a non-root user).
        let held = g.job.join("held");
        std::fs::create_dir_all(&held).unwrap();
        std::fs::write(held.join("f"), "").unwrap();
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o500)).unwrap();
        let answer = g.ensure(&mut cli);
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o700)).unwrap();
        let e = answer.unwrap_err().to_string();
        assert!(e.contains("terminal prompt"), "{e}");
        assert!(g.job.exists(), "the job could not be removed");
        // The next call for the directory cleans it up and starts again.
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        assert!(!held.exists());
    }

    #[test]
    fn a_clone_nothing_recorded_is_waited_on_and_never_signalled() {
        let mut g = Gated::new();
        std::fs::create_dir_all(g.dir.parent().unwrap()).unwrap();
        // Today's shape: a plain clone straight into the directory.
        let mut orphan = git()
            .args(["clone", "--quiet", "-u"])
            .arg(&g.script)
            .arg(&g.url)
            .arg(&g.dir)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        g.groups.push(orphan.id());
        let mut cli = GitCli::default();
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        let j = clone::read_job(&g.job).unwrap();
        assert!(!j.ours);
        assert_eq!(j.pid, orphan.id());
        assert!(!clone::staging(&g.job).exists(), "no second clone");
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Waiting);
        assert!(cli.clones.is_empty());
        assert!(matches!(orphan.try_wait(), Ok(None)), "not signalled");
        g.open();
        assert!(orphan.wait().unwrap().success());
        assert_eq!(g.ensure(&mut cli).unwrap(), CloneState::Ready);
        assert!(clone::marker(&g.dir).exists());
        assert!(!g.job.exists());
    }

    /// A clone of `origin` at `dir` cut short after its fetch: `.git`,
    /// the remote's refs, and `HEAD` with no commit, as SIGKILL leaves it.
    fn unfinished_clone(origin: &Path, dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        sh(dir, &["init", "-q", "-b", "main"]);
        sh(dir, &["remote", "add", "origin", origin.to_str().unwrap()]);
        sh(dir, &["fetch", "-q", "origin"]);
    }

    #[test]
    fn a_complete_clone_from_before_the_marker_is_accepted_and_marked() {
        let root = tempfile::tempdir().unwrap();
        origin_and_clone(root.path(), "p");
        let origin = root.path().join("p-origin");
        let dir = root.path().join("repos").join("old");
        std::fs::create_dir_all(root.path().join("repos")).unwrap();
        sh(
            &root.path().join("repos"),
            &["clone", "-q", origin.to_str().unwrap(), "old"],
        );
        let mut cli = GitCli::default();
        let state = cli
            .ensure_clone(origin.to_str().unwrap(), &dir, &job_of(&dir))
            .unwrap();
        assert_eq!(state, CloneState::Ready);
        assert!(clone::marker(&dir).exists());
    }

    #[test]
    fn an_unfinished_clone_is_replaced_and_a_used_one_is_kept() {
        let root = tempfile::tempdir().unwrap();
        origin_and_clone(root.path(), "p");
        let origin = root.path().join("p-origin");
        let url = origin.to_str().unwrap();
        let mut cli = GitCli::default();

        // SIGKILL-shaped: replaced by a full clone.
        let killed = root.path().join("repos").join("killed");
        unfinished_clone(&origin, &killed);
        std::fs::write(killed.join("sentinel"), "").unwrap();
        clone_now(&mut cli, url, &killed).unwrap();
        assert!(!killed.join("sentinel").exists(), "replaced");
        assert!(clone::marker(&killed).exists());
        assert!(cli.rev_parse(&killed, "HEAD").is_ok());

        // A local branch: something was made in it, so it is kept.
        let branched = root.path().join("repos").join("branched");
        unfinished_clone(&origin, &branched);
        sh(&branched, &["branch", "keep", "origin/main"]);
        std::fs::write(branched.join("sentinel"), "").unwrap();
        let state = cli
            .ensure_clone(url, &branched, &job_of(&branched))
            .unwrap();
        assert_eq!(state, CloneState::Ready);
        assert!(branched.join("sentinel").exists());

        // A worktree entry: kept too.
        let treed = root.path().join("repos").join("treed");
        unfinished_clone(&origin, &treed);
        let wt = root.path().join("wt");
        sh(
            &treed,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                wt.to_str().unwrap(),
                "origin/main",
            ],
        );
        std::fs::write(treed.join("sentinel"), "").unwrap();
        let state = cli.ensure_clone(url, &treed, &job_of(&treed)).unwrap();
        assert_eq!(state, CloneState::Ready);
        assert!(treed.join("sentinel").exists());

        // One git cannot read: an error, and nothing deleted.
        let broken = root.path().join("repos").join("broken");
        std::fs::create_dir_all(broken.join(".git")).unwrap();
        std::fs::write(broken.join("sentinel"), "").unwrap();
        let e = cli
            .ensure_clone(url, &broken, &job_of(&broken))
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot read"), "{e}");
        assert!(broken.join("sentinel").exists());
        assert!(broken.join(".git").exists());
    }

    #[test]
    fn a_marked_clone_of_an_origin_whose_head_dangles_stays_ready() {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        sh(&origin, &["init", "-q", "-b", "main"]);
        sh(&origin, &["commit", "-q", "--allow-empty", "-m", "root"]);
        sh(&origin, &["symbolic-ref", "HEAD", "refs/heads/nowhere"]);
        let dir = root.path().join("repos").join("p");
        let url = format!("file://{}", origin.display());
        let mut cli = GitCli::default();
        clone_now(&mut cli, &url, &dir).unwrap();
        assert!(clone::marker(&dir).exists());
        std::fs::write(dir.join("sentinel"), "").unwrap();
        let state = cli.ensure_clone(&url, &dir, &job_of(&dir)).unwrap();
        assert_eq!(state, CloneState::Ready);
        assert!(dir.join("sentinel").exists(), "not cloned again");
        assert!(!job_of(&dir).exists());
    }

    #[test]
    fn a_clone_cannot_prompt_and_keeps_the_configured_ssh() {
        let job = Path::new("/d/clones/p");
        let cmd = clone_command("u", job, "ssh -i /k/id", &[]);
        let env: std::collections::BTreeMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            env.get("GIT_SSH_COMMAND").map(String::as_str),
            Some("ssh -i /k/id -o BatchMode=yes")
        );
        assert!(!env.contains_key(RECORD_TOKEN_ENV));
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[2], "/d/clones/p/exit");
        assert_eq!(args.last().map(String::as_str), Some("/d/clones/p/repo"));

        let root = tempfile::tempdir().unwrap();
        sh(root.path(), &["init", "-q"]);
        sh(
            root.path(),
            &["config", "--local", "core.sshCommand", "my-ssh -i k"],
        );
        assert_eq!(ssh_command(root.path()), "my-ssh -i k");
    }

    /// Limits that stop a call early. The cap is below the stall, so only
    /// the cap can end it.
    const SHORT: NetLimits = NetLimits {
        stall: Duration::from_secs(30),
        cap: Duration::from_millis(600),
        grace: Duration::from_millis(200),
    };

    /// Long enough for a leader that exits at once to be seen to have
    /// exited before the cap, on a loaded machine too.
    const HELD: NetLimits = NetLimits {
        cap: Duration::from_secs(5),
        ..SHORT
    };

    /// Far above what any limit here adds up to, and far below how long
    /// the silent ends stay silent: it tells a stop from a hang.
    const NOT_HUNG: Duration = Duration::from_secs(40);

    fn limited(net: NetLimits) -> GitCli {
        GitCli {
            net,
            ..GitCli::default()
        }
    }

    /// A port of this machine that accepts every connection and never
    /// answers, until the test process ends.
    fn silent_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept() {
                held.push(stream);
            }
        });
        port
    }

    /// The lock files and half-written packs under `dir`.
    fn leftovers(dir: &Path, into: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                leftovers(&path, into);
            } else if name.starts_with("tmp_pack_") || path.extension().is_some_and(|e| e == "lock")
            {
                into.push(path);
            }
        }
    }

    /// A fetch of `origin` in `clone` under `SHORT` is stopped, leaves no
    /// process and no lock, and one after the remote is repointed works.
    fn assert_stopped_then_fetchable(root: &Path, clone: &Path) {
        let mut cli = limited(SHORT);
        let start = Instant::now();
        let e = cli.fetch(clone, "origin").unwrap_err().to_string();
        assert!(start.elapsed() < NOT_HUNG, "{:?}", start.elapsed());
        assert!(
            e.starts_with("fetch of origin timed out after 600ms and was stopped"),
            "{e}"
        );
        assert!(e.contains("it is left for you to remove"), "{e}");
        assert_eq!(cli.stopped.len(), 1);
        assert!(!group_alive(cli.stopped[0]));
        let mut left = Vec::new();
        leftovers(&clone.join(".git"), &mut left);
        assert!(left.is_empty(), "{left:?}");

        let origin = root.join("p-origin");
        sh(&origin, &["commit", "-q", "--allow-empty", "-m", "new"]);
        let mut cli = GitCli::default();
        cli.ensure_remote(clone, "origin", origin.to_str().unwrap())
            .unwrap();
        cli.fetch(clone, "origin").unwrap();
        assert_eq!(
            sh(clone, &["rev-parse", "origin/main"]),
            sh(&origin, &["rev-parse", "HEAD"])
        );
    }

    #[test]
    fn a_fetch_from_a_silent_http_server_is_stopped_and_the_clone_fetches_again() {
        let root = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(root.path(), "p");
        let url = format!("http://127.0.0.1:{}/x.git", silent_port());
        sh(&clone, &["remote", "set-url", "origin", &url]);
        assert_stopped_then_fetchable(root.path(), &clone);
    }

    /// `body` as an executable script at `path`.
    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `origin_and_clone`, the clone's remote over ssh through a fake
    /// `ssh` that runs `body`.
    fn clone_over_fake_ssh(root: &Path, body: &str) -> PathBuf {
        let clone = origin_and_clone(root, "p");
        let ssh = root.join("fake-ssh");
        script(&ssh, body);
        sh(
            &clone,
            &[
                "config",
                "--local",
                "core.sshCommand",
                ssh.to_str().unwrap(),
            ],
        );
        sh(
            &clone,
            &["remote", "set-url", "origin", "ssh://example.invalid/x.git"],
        );
        clone
    }

    #[test]
    fn a_fetch_over_an_ssh_that_never_answers_is_stopped_and_the_clone_fetches_again() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_over_fake_ssh(root.path(), "exec sleep 120");
        assert_stopped_then_fetchable(root.path(), &clone);
    }

    #[test]
    fn a_silent_http_server_ends_a_fetch_by_gits_own_stall_limit() {
        let root = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(root.path(), "p");
        let url = format!("http://127.0.0.1:{}/x.git", silent_port());
        sh(&clone, &["remote", "set-url", "origin", &url]);
        let mut cli = limited(NetLimits {
            stall: Duration::from_secs(1),
            cap: Duration::from_secs(60),
            ..SHORT
        });
        let e = cli.fetch(&clone, "origin").unwrap_err().to_string();
        assert!(e.starts_with("fetch of origin failed"), "{e}");
        assert!(e.contains("Operation too slow"), "{e}");
        assert!(cli.stopped.is_empty());
    }

    #[test]
    fn a_push_to_a_silent_server_is_stopped_with_its_outcome_unknown() {
        let root = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(root.path(), "p");
        let url = format!("http://127.0.0.1:{}/x.git", silent_port());
        sh(&clone, &["remote", "set-url", "origin", &url]);
        let mut cli = limited(SHORT);
        let start = Instant::now();
        let e = cli
            .push_with_lease(&clone, "origin", "main", "")
            .unwrap_err()
            .to_string();
        assert!(start.elapsed() < NOT_HUNG, "{:?}", start.elapsed());
        assert!(
            e.starts_with("push of main to origin timed out after 600ms and was stopped"),
            "{e}"
        );
        assert!(
            e.ends_with("whether it reached the remote is unknown"),
            "{e}"
        );
        assert_eq!(cli.stopped.len(), 1);
        assert!(!group_alive(cli.stopped[0]));
    }

    #[test]
    fn a_fetch_that_finishes_in_time_works_and_one_that_fails_says_so_briefly() {
        let root = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(root.path(), "p");
        let origin = root.path().join("p-origin");
        sh(&origin, &["commit", "-q", "--allow-empty", "-m", "new"]);
        let new = sh(&origin, &["rev-parse", "HEAD"]);
        sh(&origin, &["update-ref", "refs/pull/7/head", "HEAD"]);
        let mut cli = GitCli::default();
        cli.fetch(&clone, "origin").unwrap();
        assert_eq!(sh(&clone, &["rev-parse", "origin/main"]), new);
        cli.fetch_pull(&clone, "origin", 7).unwrap();
        assert_eq!(sh(&clone, &["rev-parse", "origin/pr/7"]), new);

        sh(
            &clone,
            &["config", "--local", "core.sshCommand", "ssh -i /k/id"],
        );
        let pull = cli.fetch_pull(&clone, "origin", 8).unwrap_err();
        let pull = pull.to_string();
        assert!(
            pull.starts_with("fetch of pull request 8 from origin failed (exit status: "),
            "{pull}"
        );
        let gone = root.path().join("gone");
        sh(
            &clone,
            &["remote", "set-url", "origin", gone.to_str().unwrap()],
        );
        let fetch = cli.fetch(&clone, "origin").unwrap_err().to_string();
        assert!(
            fetch.starts_with("fetch of origin failed (exit status: "),
            "{fetch}"
        );
        assert!(fetch.contains("gone"), "git's own message: {fetch}");
        let push = cli
            .push_with_lease(&clone, "origin", "main", "")
            .unwrap_err()
            .to_string();
        assert!(
            push.starts_with("push of main to origin failed (exit status: "),
            "{push}"
        );
        for text in [pull, fetch, push] {
            for part in ["GIT_", "/k/id", "hooksPath", "BatchMode"] {
                assert!(!text.contains(part), "{part} in {text}");
            }
        }
    }

    #[test]
    fn a_failed_network_call_names_no_credentials() {
        let root = tempfile::tempdir().unwrap();
        let clone = origin_and_clone(root.path(), "p");
        let silent = silent_port();
        // Bound and dropped, so nothing listens there.
        let closed = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        for (url, net) in [
            (
                format!("https://user:secret@127.0.0.1:{silent}/x.git"),
                SHORT,
            ),
            (
                format!("http://user:secret@127.0.0.1:{closed}/x.git"),
                NetLimits::default(),
            ),
        ] {
            sh(&clone, &["remote", "set-url", "origin", &url]);
            let mut cli = limited(net);
            let fetch = cli.fetch(&clone, "origin").unwrap_err();
            let push = cli
                .push_with_lease(&clone, "origin", "main", "")
                .unwrap_err();
            for e in [fetch, push] {
                let text = format!("{e:#}");
                assert!(text.contains("origin"), "{text}");
                assert!(!text.contains("secret"), "{text}");
                assert!(!text.contains("user:"), "{text}");
            }
        }
    }

    #[test]
    fn credentials_are_removed_from_every_url_in_a_text() {
        for (text, clean) in [
            ("to ssh://u@host/x", "to ssh://host/x"),
            (
                "unable to access 'https://u:p@host/x.git/': no",
                "unable to access 'https://host/x.git/': no",
            ),
            (
                "https://u:p@ss@one and http://t@two\nhttps://three/a@b",
                "https://one and http://two\nhttps://three/a@b",
            ),
            ("\"https://host\" me@here", "\"https://host\" me@here"),
            ("no address, git@host:x", "no address, git@host:x"),
            ("", ""),
        ] {
            assert_eq!(scrub_userinfo(text), clean);
        }
    }

    #[test]
    fn a_network_call_cannot_prompt_and_is_told_when_to_give_up() {
        let mut cmd = git_in("/d");
        cmd.args(["fetch", "origin"]);
        let args = |cmd: &Command| -> Vec<_> { cmd.get_args().map(ToOwned::to_owned).collect() };
        let before = args(&cmd);
        limit_network(&mut cmd, &NetLimits::default(), "ssh -i /k/id");
        assert_eq!(args(&cmd), before, "nothing goes in the argv");
        let env = |name: &str| {
            cmd.get_envs()
                .find(|(k, _)| *k == name)
                .and_then(|(_, v)| v)
                .map(|v| v.to_string_lossy().into_owned())
        };
        assert_eq!(env("GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        assert_eq!(
            env("GIT_SSH_COMMAND").as_deref(),
            Some(
                "ssh -i /k/id -o BatchMode=yes -o ConnectTimeout=60 \
                 -o ServerAliveInterval=15 -o ServerAliveCountMax=4"
            )
        );
        assert_eq!(env("GIT_HTTP_LOW_SPEED_LIMIT").as_deref(), Some("1000"));
        assert_eq!(env("GIT_HTTP_LOW_SPEED_TIME").as_deref(), Some("60"));
    }

    /// `sh -c <script>` in `dir`, standing in for git.
    fn fake_git(dir: &Path, script: &str) -> Command {
        let mut cmd = command("sh");
        cmd.args(["-c", script]).current_dir(dir);
        cmd
    }

    #[test]
    fn a_network_call_leads_its_own_group_and_its_output_is_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        // More than a pipe holds, on both.
        let cmd = fake_git(
            dir.path(),
            "ps -o pgid= -p $$ > pgid; echo $$ > pid; \
             head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2; exit 3",
        );
        let Ran::Done(out) = network_output(cmd, &NetLimits::default(), "ssh").unwrap() else {
            panic!("stopped");
        };
        assert_eq!(out.status.code(), Some(3));
        assert_eq!((out.stdout.len(), out.stderr.len()), (300_000, 300_000));
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("pgid").trim(), read("pid").trim());
    }

    #[test]
    fn a_network_call_that_ignores_term_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = fake_git(
            dir.path(),
            "trap '' TERM; echo one >&2; while :; do sleep 1; done",
        );
        let limits = NetLimits {
            cap: Duration::from_secs(2),
            ..SHORT
        };
        let start = Instant::now();
        let Ran::Stopped { stderr, pgid } = network_output(cmd, &limits, "ssh").unwrap() else {
            panic!("it never exits by itself");
        };
        assert!(start.elapsed() < NOT_HUNG, "{:?}", start.elapsed());
        assert!(!group_alive(pgid));
        assert_eq!(last_lines(&stderr), " (one)");
    }

    #[test]
    fn a_helper_that_outlives_git_and_holds_its_output_open_is_stopped_at_the_cap() {
        for code in [0, 3] {
            let dir = tempfile::tempdir().unwrap();
            let cmd = fake_git(
                dir.path(),
                &format!("echo $$ > group; sleep 120 & echo $! > pid; echo said; exit {code}"),
            );
            let start = Instant::now();
            let Ran::Done(out) = network_output(cmd, &HELD, "ssh").unwrap() else {
                panic!("git had exited by itself");
            };
            assert!(start.elapsed() < NOT_HUNG, "{:?}", start.elapsed());
            assert_eq!(out.status.code(), Some(code), "git's own status");
            assert_eq!(out.stdout, b"said\n");
            let group = std::fs::read_to_string(dir.path().join("group")).unwrap();
            assert!(!group_alive(group.trim().parse().unwrap()));
            assert!(!alive(written_pid(dir.path())));
        }
    }

    #[test]
    fn a_fetch_whose_ssh_leaves_a_helper_behind_fails_by_gits_own_status() {
        let root = tempfile::tempdir().unwrap();
        // The helper holds only stderr, so git sees the connection end
        // and exits, and the pipe outlives it.
        let clone = clone_over_fake_ssh(
            root.path(),
            &format!(
                "sleep 120 </dev/null >/dev/null & echo $! > '{}'\necho refused >&2\nexit 1",
                root.path().join("pid").display()
            ),
        );
        let mut cli = limited(HELD);
        let start = Instant::now();
        let e = cli.fetch(&clone, "origin").unwrap_err().to_string();
        assert!(start.elapsed() < NOT_HUNG, "{:?}", start.elapsed());
        assert!(e.starts_with("fetch of origin failed"), "{e}");
        assert!(e.contains("refused"), "{e}");
        assert!(!alive(written_pid(root.path())));
    }

    #[test]
    fn a_process_that_left_the_group_and_holds_the_output_open_is_not_waited_for() {
        /// Ends the process by its pid, whatever the test came to.
        struct Ended(u32);
        impl Drop for Ended {
            fn drop(&mut self) {
                let _ = Command::new("kill")
                    .args(["-KILL", &self.0.to_string()])
                    .status();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        // Job control puts a background job in a group of its own. `bash`,
        // since `dash` has none without a terminal.
        let mut cmd = command("bash");
        cmd.args([
            "-c",
            "set -m; sleep 120 & echo $! > pid; echo $$ > group; echo said",
        ])
        .current_dir(dir.path());
        let start = Instant::now();
        let ran = network_output(cmd, &HELD, "ssh").unwrap();
        let took = start.elapsed();
        let outside = written_pid(dir.path());
        let _ended = Ended(outside);
        assert!(took < NOT_HUNG, "{took:?}");
        let Ran::Done(out) = ran else {
            panic!("git had exited by itself");
        };
        assert!(out.status.success());
        assert_eq!(out.stdout, b"said\n");
        let (group, read) = ps_field("pgid", outside);
        assert_eq!(group, outside, "in a group of its own, alive: {read}");
        let led = std::fs::read_to_string(dir.path().join("group")).unwrap();
        assert!(!group_alive(led.trim().parse().unwrap()));
    }
}
