//! A repository's first clone, made off the runner's pass: its job
//! directory under `<data>/clones/<name>/` and what the git adapter,
//! `dispatch health` and the ticket views read from it.
//!
//! A clone can take many minutes, so the runner spawns it and polls it
//! instead of waiting on it. The job directory is a status file like
//! `runner.json`, not a versioned record: `job.json` names the process,
//! `repo/` is the staging clone, `exit` is git's exit status written by
//! the wrapper the runner spawns, and `stderr` is what git said. A later
//! runner cannot wait on a child it did not spawn, so the `exit` file is
//! how it learns how a clone it adopted ended.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::pipeline::Pipeline;
use crate::store::{self, DataDir};
use crate::ticket::Ticket;

/// The directory under the data directory that holds one job directory
/// per clone in progress.
pub const CLONES_DIR: &str = "clones";
/// The job's process, as JSON.
pub const JOB_FILE: &str = "job.json";
/// git's exit status, written by the wrapper.
pub const EXIT_FILE: &str = "exit";
/// git's stderr.
pub const STDERR_FILE: &str = "stderr";
/// The staging clone, renamed into `repos/` once complete.
pub const STAGING_DIR: &str = "repo";
/// The file under a clone's `.git` that says this build finished it.
pub const MARKER: &str = "dispatch-cloned";

/// The process a clone runs as. No URL: it may carry a credential.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CloneJob {
    /// For a clone this runner's code spawned (`ours`), the process
    /// group id, which is the `sh` wrapper's pid, not git's; for one
    /// found by its command line, that process's pid.
    pub pid: u32,
    /// When `pid` started, as `ps` prints it; `None` when it could not
    /// be read at the time.
    pub started: Option<String>,
    /// Whether Dispatch spawned it in its own group. A found clone is
    /// never signalled: it is not proven ours.
    pub ours: bool,
    /// When the job was written, in milliseconds since the epoch.
    pub since_ms: u64,
}

/// Where a clone stands after one look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneState {
    /// The clone is complete at its directory.
    Ready,
    /// A clone is running; ask again on a later pass.
    Waiting,
}

/// `job.json` in `job`.
#[must_use]
pub fn job_file(job: &Path) -> PathBuf {
    job.join(JOB_FILE)
}

/// The `exit` file in `job`.
#[must_use]
pub fn exit_file(job: &Path) -> PathBuf {
    job.join(EXIT_FILE)
}

/// The `stderr` file in `job`.
#[must_use]
pub fn stderr_file(job: &Path) -> PathBuf {
    job.join(STDERR_FILE)
}

/// The staging clone in `job`.
#[must_use]
pub fn staging(job: &Path) -> PathBuf {
    job.join(STAGING_DIR)
}

/// The marker of a clone at `dir` that this build finished.
#[must_use]
pub fn marker(dir: &Path) -> PathBuf {
    dir.join(".git").join(MARKER)
}

/// The job in `job`, if `job.json` is there and reads.
#[must_use]
pub fn read_job(job: &Path) -> Option<CloneJob> {
    std::fs::read(job_file(job))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

/// `job.json` written atomically.
///
/// # Errors
/// When the file cannot be written.
pub fn write_job(job: &Path, j: &CloneJob) -> Result<()> {
    store::atomic_write(&job_file(job), &serde_json::to_vec_pretty(j)?)
}

/// git's exit status from the `exit` file, if the wrapper wrote it.
#[must_use]
pub fn read_exit(job: &Path) -> Option<String> {
    std::fs::read_to_string(exit_file(job))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// Whether `job` holds a clone not yet taken up: `job.json` present and
/// no `exit`. Files only: no process is looked at.
#[must_use]
pub fn pending(job: &Path) -> bool {
    job_file(job).exists() && !exit_file(job).exists()
}

/// A job directory made with only the owner able to read it, its
/// parent too.
///
/// # Errors
/// When a directory cannot be made.
pub fn make_job_dir(job: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(job)
        .with_context(|| format!("create {}", job.display()))
}

/// The job directory removed, whatever is in it; one already gone is
/// fine.
///
/// # Errors
/// When it is there and cannot be removed.
pub fn remove_job(job: &Path) -> Result<()> {
    match std::fs::remove_dir_all(job) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", job.display())),
    }
}

/// The last few KiB of git's stderr in `job`, trimmed.
#[must_use]
pub fn stderr_tail(job: &Path) -> String {
    const KEEP: usize = 4096;
    let bytes = std::fs::read(stderr_file(job)).unwrap_or_default();
    let from = bytes.len().saturating_sub(KEEP);
    String::from_utf8_lossy(&bytes[from..]).trim().to_owned()
}

/// The pid of a `ps -A -ww -o pid=,args=` line that is a `git clone`
/// into `dir` or `staging`: its arguments hold ` clone --quiet ` and end
/// with one of the two paths. A fetch, or a clone of another directory
/// whose name starts the same, does not match.
#[must_use]
pub fn clone_line_pid(line: &str, dir: &Path, staging: &Path) -> Option<u32> {
    let line = line.trim_start();
    let (pid, args) = line.split_once(char::is_whitespace)?;
    let pid = pid.parse().ok()?;
    let args = args.trim_end();
    if !args.contains(" clone --quiet ") {
        return None;
    }
    let ends_with = |p: &Path| args.ends_with(&format!(" {}", p.display()));
    (ends_with(dir) || ends_with(staging)).then_some(pid)
}

/// Whether the job's process is still there. For one of ours, its group
/// has a member and the leader is unreadable or started at the recorded
/// time (with no recorded time, membership alone decides); for a found
/// one, `pid` exists with the recorded start time.
#[must_use]
pub fn alive(j: &CloneJob) -> bool {
    let started = crate::git::leader_started(j.pid);
    if j.ours {
        crate::git::group_alive(j.pid)
            && match (&started, &j.started) {
                (Some(now), Some(then)) => now == then,
                _ => true,
            }
    } else {
        match (&started, &j.started) {
            (Some(now), Some(then)) => now == then,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

/// What an active ticket waits for while one of its repositories is
/// being cloned: `the clone of the tree` or `the clone of lane <name>`,
/// for the first context still to cut whose job is pending. `None` when
/// the ticket is not active, its pipeline cuts no worktrees, or no such
/// job is there.
#[must_use]
pub fn waiting_for(data: &DataDir, t: &Ticket, p: &Pipeline) -> Option<String> {
    if !t.active() || !p.cuts_worktrees() || p.project.repo.is_none() {
        return None;
    }
    crate::scheduler::clone_contexts(data, t, p)
        .ok()?
        .into_iter()
        .find(|(_, dir)| pending(&data.clone_job_dir(dir)))
        .map(|(what, _)| format!("the clone of {what}"))
}

/// One `dispatch health` line per job directory, from its files and the
/// liveness check, without taking a lock.
#[must_use]
pub fn health_lines(data: &DataDir, now_ms: u64) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(data.root.join(CLONES_DIR)) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.iter()
        .filter_map(|job| {
            let name = job.file_name()?.to_string_lossy().into_owned();
            health_line(&name, job, now_ms)
        })
        .collect()
}

fn health_line(name: &str, job: &Path, now_ms: u64) -> Option<String> {
    let j = read_job(job);
    if exit_file(job).exists() || j.as_ref().is_some_and(|j| !alive(j)) {
        return Some(format!("clone {name}: ended; the next poll takes it up"));
    }
    let j = j?;
    let secs = now_ms.saturating_sub(j.since_ms) / 1000;
    Some(if j.ours {
        format!(
            "clone {name}: in progress for {secs}s (process group {pid}; stop it with kill -- -{pid})",
            pid = j.pid
        )
    } else {
        format!(
            "clone {name}: in progress for {secs}s (pid {}, left by an earlier runner)",
            j.pid
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_line_matches_its_directory_and_nothing_else() {
        let dir = Path::new("/d/repos/P");
        let staging = Path::new("/d/clones/P/repo");
        let line = |args: &str| format!("  123 {args}");
        assert_eq!(
            clone_line_pid(&line("git clone --quiet u /d/repos/P"), dir, staging),
            Some(123)
        );
        assert_eq!(
            clone_line_pid(
                &line("git -c core.hooksPath=/x clone --quiet -u s u /d/clones/P/repo"),
                dir,
                staging
            ),
            Some(123)
        );
        // A lane's clone is another directory.
        assert_eq!(
            clone_line_pid(&line("git clone --quiet u /d/repos/P@lane"), dir, staging),
            None
        );
        // A fetch in the clone is not a clone.
        assert_eq!(
            clone_line_pid(
                &line("git -C /d/repos/P fetch --quiet --prune origin"),
                dir,
                staging
            ),
            None
        );
        assert_eq!(clone_line_pid("garbage", dir, staging), None);
    }

    #[test]
    fn a_data_path_with_a_space_matches() {
        let dir = Path::new("/Users/x/Library/Application Support/Dispatch/repos/P");
        let staging = Path::new("/s/repo");
        assert_eq!(
            clone_line_pid(
                "9 git clone --quiet https://h/p.git /Users/x/Library/Application Support/Dispatch/repos/P",
                dir,
                staging
            ),
            Some(9)
        );
    }

    #[test]
    fn pending_reads_files_only() {
        let root = tempfile::tempdir().unwrap();
        let job = root.path().join("j");
        assert!(!pending(&job));
        make_job_dir(&job).unwrap();
        write_job(
            &job,
            &CloneJob {
                pid: 1,
                started: None,
                ours: true,
                since_ms: 0,
            },
        )
        .unwrap();
        assert!(pending(&job));
        std::fs::write(exit_file(&job), "0").unwrap();
        assert!(!pending(&job));
        remove_job(&job).unwrap();
        remove_job(&job).unwrap();
        assert!(!job.exists());
    }
}
