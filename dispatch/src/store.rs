//! The data directory: where records live and how they are written.
//! Every write is a temp file, fsync, `.bak` of the previous version, and
//! a rename, under one writer lock shared by the runner and the commands.
//! The lock covers a whole read-modify-write, so the runner's pass and a
//! command from the terminal never interleave on a record. Slow external
//! work inside a step (a tree removal) runs with the lock let go, and the
//! record is read again under the lock before the next write.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::ticket::{ProjectState, Ticket};

/// The format of a ticket or project record this build reads and
/// writes. A record carries it as `version`; one written before records
/// carried a version reads as 0 and is brought up by `migrate`. A
/// record above it was written by a newer `dispatch` and is refused
/// both ways, so this build never drops fields it does not know.
pub const RECORD_VERSION: u32 = 45;

/// A lock file held while this lives: the writer lock, the runner's
/// claim, or a ticket's close.
#[derive(Debug)]
pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file would release it too; saying so keeps the
        // release at the drop, not at whatever closes last.
        let _ = self.0.unlock();
    }
}

/// Where Dispatch keeps everything. `DISPATCH_DATA_DIR` overrides the
/// default under Application Support.
#[derive(Debug, Clone)]
pub struct DataDir {
    pub root: PathBuf,
}

/// Settings of a data directory, at `<data>/settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Where tickets' trees go; `~` is expanded when read.
    pub worktrees: Option<PathBuf>,
}

/// `~/.dispatch/worktrees`, when there is a home.
#[must_use]
fn default_worktrees_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".dispatch").join("worktrees"))
}

/// A leading `~` as the home directory, as a shell would read it.
#[must_use]
pub fn expand_home(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if text == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    path.to_path_buf()
}

/// Why a path is not safe to hand to a repository's tooling: any
/// whitespace or shell-special character in it, since a task that
/// interpolates its own location into a shell string splits there.
#[must_use]
pub fn shell_unsafe(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let bad: Vec<char> = text
        .chars()
        .filter(|c| c.is_whitespace() || "'\"$`\\;&|<>(){}[]*?!#".contains(*c))
        .collect();
    if bad.is_empty() {
        return None;
    }
    let shown: String = bad
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "{} holds {shown}; a repository's own tooling may split a command there",
        path.display()
    ))
}

impl DataDir {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `DISPATCH_DATA_DIR`, else `~/Library/Application Support/Dispatch`.
    pub fn from_env() -> Result<Self> {
        if let Some(dir) = std::env::var_os("DISPATCH_DATA_DIR") {
            return Ok(Self::new(dir));
        }
        let dirs =
            directories::ProjectDirs::from("", "", "Dispatch").context("no home directory")?;
        Ok(Self::new(dirs.data_dir()))
    }

    #[must_use]
    pub fn pipeline(&self, project: &str) -> PathBuf {
        self.root.join("pipelines").join(format!("{project}.toml"))
    }

    /// The project's pipeline for tickets taken from pull requests.
    #[must_use]
    pub fn pr_pipeline(&self, project: &str) -> PathBuf {
        self.root
            .join("pipelines")
            .join(format!("{project}.pr.toml"))
    }

    #[must_use]
    pub fn ticket_file(&self, id: &str) -> PathBuf {
        self.root.join("tickets").join(format!("{id}.json"))
    }

    /// A ticket's counts cache, beside its files.
    #[must_use]
    pub fn usage_file(&self, id: &str) -> PathBuf {
        self.ticket_dir(id).join("usage.json")
    }

    /// The ticket's own directory: its pipeline copy and every attempt's
    /// artifacts.
    #[must_use]
    pub fn ticket_dir(&self, id: &str) -> PathBuf {
        self.root.join("tickets").join(id)
    }

    /// Dispatch's own clone of a project's repository.
    #[must_use]
    pub fn repo_dir(&self, project: &str) -> PathBuf {
        self.root.join("repos").join(project)
    }

    /// The job directory of the clone that makes `repo_dir` (a
    /// [`Self::repo_dir`] or [`Self::lane_repo_dir`]): one per directory,
    /// so tickets of one project share it. A status directory, not a
    /// record.
    #[must_use]
    pub fn clone_job_dir(&self, repo_dir: &Path) -> PathBuf {
        let name = repo_dir.file_name().unwrap_or_default();
        self.root.join(crate::clone::CLONES_DIR).join(name)
    }

    /// Dispatch's own clone of a lane's repository, for a lane with a
    /// repository of its own.
    #[must_use]
    pub fn lane_repo_dir(&self, project: &str, lane: &str) -> PathBuf {
        self.repo_dir(&format!("{project}@{lane}"))
    }

    /// Where tickets' trees go unless a pipeline says otherwise: the
    /// `worktrees` setting, else `~/.dispatch/worktrees`. Never under
    /// the data directory itself, whose path on macOS holds a space
    /// that a repository's own tooling may not survive.
    #[must_use]
    pub fn worktrees_dir(&self) -> PathBuf {
        if let Some(dir) = self.settings().worktrees {
            return dir;
        }
        default_worktrees_dir().unwrap_or_else(|| self.root.join("worktrees"))
    }

    #[must_use]
    fn settings_file(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    /// The directory's own settings; absent or unreadable reads as
    /// defaults.
    #[must_use]
    fn settings(&self) -> Settings {
        read_json(&self.settings_file()).unwrap_or_default()
    }

    pub fn write_settings(&self, settings: &Settings) -> Result<()> {
        write_json(&self.settings_file(), settings)
    }

    #[must_use]
    pub fn project_file(&self, project: &str) -> PathBuf {
        self.root.join("projects").join(format!("{project}.json"))
    }

    /// A project's supervisor files: its seed and its hand-off. Its
    /// workspace lives under the worktrees root, whose path is safe for
    /// a repository's tooling.
    #[must_use]
    pub fn supervisor_dir(&self, project: &str) -> PathBuf {
        self.root.join("projects").join(project).join("supervisor")
    }

    /// Every ticket file, in no particular order.
    pub fn ticket_files(&self) -> Result<Vec<PathBuf>> {
        let dir = self.root.join("tickets");
        let mut files = Vec::new();
        match fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    if path.extension().is_some_and(|e| e == "json") {
                        files.push(path);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context(format!("read {}", dir.display())),
        }
        files.sort();
        Ok(files)
    }

    /// Take the writer lock, waiting for whoever holds it. Every
    /// read-modify-write of a record happens under it, from the runner
    /// and the commands alike, so two of them never interleave.
    ///
    /// The holder writes `pid <n>: <command>` into the lock file, and a
    /// wait over two seconds logs one line naming it, to stderr, so a
    /// command stuck behind the runner says why.
    pub fn lock(&self) -> Result<Lock> {
        self.lock_noting(Duration::from_secs(2), |holder| {
            log::info!("waiting for the writer lock (held by {holder})");
        })
    }

    /// `lock`, calling `note` with the holder's line once if the wait
    /// passes `after`. The holder is read when the note is made, not
    /// when the wait begins: the runner takes the lock again at every
    /// ticket, so an earlier read would often name a holder long gone.
    /// One blocking `lock`, never a `try_lock` loop, which would starve
    /// behind a runner that lets go and takes it again in microseconds.
    fn lock_noting(
        &self,
        after: Duration,
        note: impl FnOnce(&str) + Send + 'static,
    ) -> Result<Lock> {
        let path = self.root.join("lock");
        let file = open_lock(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let (taken, waiting) = std::sync::mpsc::channel::<()>();
                let noter = std::thread::spawn(move || {
                    if let Err(RecvTimeoutError::Timeout) = waiting.recv_timeout(after) {
                        // A handle of its own: the lock's is write-only.
                        let text = fs::read_to_string(&path).unwrap_or_default();
                        let holder = text.lines().next().unwrap_or("").trim();
                        note(if holder.is_empty() {
                            "an unknown process"
                        } else {
                            holder
                        });
                    }
                });
                let locked = file.lock().context("take the writer lock");
                let _ = taken.send(());
                let _ = noter.join();
                locked?;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).context("take the writer lock");
            }
        }
        note_holder(&file);
        Ok(Lock(file))
    }

    /// The close of ticket `id`, held by one finisher at a time, or
    /// `None` at once when another holds it. A close lets the writer
    /// lock go while it removes trees, and this keeps a second finisher
    /// (a pass, another `dispatch close`) out of that gap. A lock file
    /// in the ticket's directory, not a record; the kernel drops it with
    /// the process.
    pub fn claim_close(&self, id: &str) -> Result<Option<Lock>> {
        try_lock_at(&self.ticket_dir(id).join("closing.lock"))
    }

    /// Run `f` holding the writer lock.
    pub fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock = self.lock()?;
        let result = f();
        drop(lock);
        result
    }

    /// Become the one runner for this directory, or fail at once if
    /// another `dispatch run` holds it. Held for the process's life.
    pub fn claim_runner(&self) -> Result<Lock> {
        let path = self.root.join("runner.lock");
        try_lock_at(&path)?
            .with_context(|| format!("another dispatch run holds {}", path.display()))
    }
}

/// The lock file at `path`, created with its directory if missing.
/// Never truncated on open: the writer lock's holder owns its contents
/// (`note_holder`), and a waiter reads them.
fn open_lock(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

/// The lock at `path` taken without waiting, or `None` when another
/// holds it.
fn try_lock_at(path: &Path) -> Result<Option<Lock>> {
    let file = open_lock(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("lock {}", path.display()))
        }
    }
}

/// Who holds the writer lock, written into the lock file by its holder:
/// `pid <n>: <command>`. `flock` is advisory, so the contents are free.
/// No fsync: it is a hint for a waiter, and a failed write loses only
/// that.
fn note_holder(file: &File) {
    use std::os::unix::fs::FileExt as _;
    let mut args = std::env::args();
    let program = args
        .next()
        .map(|a| {
            Path::new(&a)
                .file_name()
                .map_or(a.clone(), |n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    let command: Vec<String> = std::iter::once(program).chain(args).collect();
    let line = format!("pid {}: {}\n", std::process::id(), command.join(" "));
    let _ = file.set_len(0);
    let _ = file.write_all_at(line.as_bytes(), 0);
}

/// Whether `atomic_write` flushes to the device. Only
/// `skip_fsync_for_tests` clears it; an atomic because test binaries
/// write from many threads, and `Relaxed` because nothing else
/// synchronises on it.
static FLUSH: AtomicBool = AtomicBool::new(true);

/// Tests only: `atomic_write` skips its two device flushes from now on,
/// in this process. The temp file, `.bak` link and rename still run, so
/// the write path and its fallback read stay covered; only durability
/// across a power cut is given up, which no test exercises.
pub fn skip_fsync_for_tests() {
    FLUSH.store(false, Ordering::Relaxed);
}

/// Write `bytes` to `path` so a crash leaves either the old file or the
/// new one, never a torn one and never none: temp file, fsync, the
/// previous version linked as `.bak` (the primary stays in place until
/// the rename replaces it), rename, directory fsync. A test process can
/// skip both fsyncs with `skip_fsync_for_tests`.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("a path with a parent")?;
    fs::create_dir_all(dir)?;
    let tmp = with_suffix(path, "tmp");
    {
        let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        file.write_all(bytes)?;
        if FLUSH.load(Ordering::Relaxed) {
            file.sync_all()?;
        }
    }
    if path.exists() {
        let bak = with_suffix(path, "bak");
        match fs::remove_file(&bak) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", bak.display())),
        }
        fs::hard_link(path, &bak).with_context(|| format!("keep {}", bak.display()))?;
    }
    fs::rename(&tmp, path)?;
    if FLUSH.load(Ordering::Relaxed)
        && let Ok(d) = File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Whether a record exists in either its primary or its backup.
#[must_use]
pub fn record_exists(path: &Path) -> bool {
    path.exists() || with_suffix(path, "bak").exists()
}

/// Read a JSON record, falling back to its `.bak` when the file is
/// unreadable.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
        }
        Err(e) => {
            let bak = with_suffix(path, "bak");
            match fs::read(&bak) {
                Ok(bytes) => serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", bak.display())),
                Err(_) => Err(e).with_context(|| format!("read {}", path.display())),
            }
        }
    }
}

/// A ticket record, its version checked and migrated to this build's.
pub fn read_ticket(path: &Path) -> Result<Ticket> {
    read_record(path)
}

/// A project's state record, its version checked and migrated.
pub fn read_project(path: &Path) -> Result<ProjectState> {
    read_record(path)
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let value: Value = read_json(path)?;
    let version = value.get("version").and_then(Value::as_u64).unwrap_or(0);
    if version > u64::from(RECORD_VERSION) {
        bail!(
            "{} is version {version}, written by a newer dispatch; update this one",
            path.display()
        );
    }
    serde_json::from_value(migrate(value)).with_context(|| format!("parse {}", path.display()))
}

/// Step a record up one version at a time to `RECORD_VERSION`.
#[must_use]
pub fn migrate(mut value: Value) -> Value {
    let mut version = value.get("version").and_then(Value::as_u64).unwrap_or(0);
    while version < u64::from(RECORD_VERSION) {
        // 0 to 1: records gain a version; the fields added with it
        // (a ticket's close progress, a lane's `removed`, a project's
        // `closing`) arrive from their serde defaults, and no existing
        // field changes meaning.
        //
        // 1 to 2: a ledger operation gains `settled`, which before was
        // read off recovery's verdict in `error`.
        //
        // 2 to 3: a lane gains `pushed`, absent until a refresh pushes,
        // which its serde default gives.
        //
        // 3 to 4: a code review attempt gains `carried_from` and
        // `rework`, and a lane's `refreshed` gains `commits`, `notes` and
        // `at_ms`, all from their serde defaults. A review attempt's
        // send-back note now lives on the attempt, so a build that would
        // drop those fields must refuse the record; an attempt started
        // before still finds its note on the ticket.
        //
        // 4 to 5: a code review attempt gains `rewrite`, absent until it
        // rewrites its commits, which its serde default gives. Nothing is
        // transformed; a build that would drop it on its next write must
        // refuse the record.
        //
        // 5 to 6: a review round gains `dirty_since_ms`, absent until a
        // pass finds the tree dirty after the response, which its serde
        // default gives. Nothing is transformed; a build that would drop
        // it on its next write must refuse the record.
        //
        // 6 to 7: an attempt and a review round gain `nudges`, empty
        // until a dirty stop is nudged, which their serde default gives.
        // Nothing is transformed; a build that would drop them on its
        // next write must refuse the record, or a restart would send a
        // nudge already sent.
        //
        // 7 to 8: a gate run gains `group` and an attempt gains
        // `orphans_killed`, absent and empty from their serde defaults.
        // Nothing is transformed; a build that would drop the group on
        // its next write must refuse the record, or a restart would
        // leave the check's process group running again.
        //
        // 8 to 9: a lane gains `conflict`, and its `refreshed` gains
        // `conflict` and `after`, all absent until a rebase stops on a
        // conflict, which their serde defaults give. Nothing is
        // transformed; a build that would drop them on its next write
        // must refuse the record, or a conflicted bring-up would lose the
        // review of its resolution.
        //
        // 9 to 10: a rewrite gains `stale` and `message`, from their serde
        // defaults; nothing is transformed. A build that would drop them
        // on its next write must refuse the record, or a restart would
        // complete an attempt whose messages were still being asked
        // about, or launch a second rewriter.
        //
        // 10 to 11: a conflict gains `at_ms`, 0 from its serde default,
        // which reads as a record from before it. Nothing is transformed;
        // a build that would drop it on its next write must refuse the
        // record, or a bring-up would credit a rebaser from before the
        // conflict.
        //
        // 11 to 12: a ticket gains `restarts`, `restart` and `entered`,
        // empty and absent from their serde defaults; nothing is
        // transformed. A build that would drop them on its next write
        // must refuse the record, or a restart cut short would be
        // forgotten with a branch half reset, and a ranged restart would
        // lose the heads it resets to.
        //
        // 12 to 13: a project gains `supervisor`, a decision `refusals`,
        // a ticket `state_by` and its source `taken_by`, all empty or
        // absent from their serde defaults; nothing is transformed. A
        // build that would drop them on its next write must refuse the
        // record, or a project would forget its supervisor session and
        // the request in flight for it.
        //
        // 13 to 14: a ticket gains `holds` and `services`, both empty from
        // their serde defaults. Nothing is transformed; a build that would
        // drop them on its next write must refuse the record, or a hold
        // would vanish and a second ticket deploy over it.
        //
        // 14 to 15: an attempt gains `secret` and `forgotten`, both empty
        // from their serde defaults. Nothing is transformed; a build that
        // would drop them on its next write must refuse the record, or a
        // secret artifact would be read, or its deletion forgotten and
        // its name offered to a later prompt again.
        //
        // 15 to 16: a gate run gains `lost_since_ms`, absent from its
        // serde default. Nothing is transformed; a build that would drop
        // it on its next write must refuse the record, or a restart would
        // lose how long the wait on a lost command has run.
        //
        // 16 to 17: a project's supervision gains `refusals`, empty from
        // its serde default. Nothing is transformed; a build that would
        // drop it on its next write must refuse the record, or a refused
        // runner command would be forgotten.
        //
        // 17 to 18: a reviewer run gains `group` and an orphan kill gains
        // `reviewer`, both absent from their serde defaults. Nothing is
        // transformed; a build that would drop the reviewer's group on its
        // next write must refuse the record, or a restart would leave the
        // reviewer's process group running again.
        //
        // 18 to 19: an attempt gains `revisions`, empty from its serde
        // default. Nothing is transformed; a build that would drop them
        // on its next write must refuse the record, or an owner's round
        // would read as the reviewer's and its points be counted.
        //
        // 19 to 20: a ticket and a stage entry gain `tree_refreshed`,
        // absent from its serde default. Nothing is transformed. A build
        // that would drop it on its next write must refuse the record, or
        // the tree's bring-up would be logged again as a new event, and a
        // restart would leave it describing a head the tree no longer has.
        //
        // 20 to 21: a project gains `base_tree`, absent from its serde
        // default. Nothing is transformed. A build that would drop it on
        // its next write must refuse the record, or the next deploy of a
        // lane's base after the worktree root moved would build a second
        // tree and leave the first registered in the clones.
        //
        // 21 to 22: a pull request record gains `merge_commit` and an
        // attempt `waits`, both absent from their serde defaults. Nothing
        // is transformed. A build that would drop them on its next write
        // must refuse the record, or a lane's wait would be logged again,
        // a released merge question asked again, and a merged lane's
        // commit lost.
        //
        // 22 to 23: a restart intent and a restart gain `note`, absent
        // from its serde default. Nothing is transformed. A build that
        // would drop it on its next write must refuse the record, or a
        // held restart would lose the owner's note for the next agent.
        //
        // 23 to 24: a project's supervision gains `subscriptions`,
        // `delivery`, `delivery_waits` and `delivery_waits_ms`, empty and
        // absent from their serde defaults. Nothing is transformed. A
        // build that would drop them on its next write must refuse the
        // record, or a supervisor would stop hearing of its tickets, and
        // a delivery whose reply was lost would be typed again under a
        // new op.
        //
        // 24 to 25: a project gains `view_op`, absent from its serde
        // default. Nothing is transformed. A build that would drop it on
        // its next write must refuse the record, or a `set.new` whose
        // reply was lost would be sent again and make a second set.
        //
        // 25 to 26: an attempt gains `held`, absent from its serde
        // default. Nothing is transformed. A build that would drop it
        // must refuse the record, or `show` would lose why an attempt is
        // open.
        //
        // 26 to 27: an attempt gains `evidence`, and a close gains
        // `closed_ms` and `drop_evidence`, absent from their serde
        // defaults. Nothing is transformed. A build that would drop them
        // must refuse the record, or a swept directory would be listed
        // again and a drop asked for at close would be lost.
        //
        // 27 to 28: a ticket gains `transcripts`, and an attempt gains
        // `run_sessions` and `agent`, empty and absent from their serde
        // defaults. Nothing is transformed. A build that would drop them
        // must refuse the record, or a report would lose the transcripts
        // that a `/clear` or a removed session record no longer names.
        //
        // 28 to 29: a service record gains `pointed_at`, empty from its
        // serde default. Nothing is transformed. A build that would drop
        // it must refuse the record, or a restart would not notice that a
        // service was launched against a lane's address that is gone.
        //
        // 29 to 30: a service record gains `process` and `group`, absent
        // from their serde defaults. Nothing is transformed. A build that
        // would drop them must refuse the record, or a restart would
        // forget which process of a lane's `serve` list a record runs,
        // and the process group its stop must find empty.
        //
        // 30 to 31: a ticket's source gains `key`, absent from its serde
        // default, which is what every ticket taken before was: one with
        // no tracker key. Nothing is transformed.
        //
        // 31 to 32: a project's supervision gains `asks` and its
        // delivery gains `ask`, empty and absent from their serde
        // defaults. Nothing is transformed. A build that would drop them
        // must refuse the record, or a queued owner message would be
        // lost, or one already typed typed again.
        //
        // 32 to 33: a review round gains `fix_note` and `out_of_scope`,
        // absent and empty from their serde defaults. Nothing is
        // transformed. A build that would drop them must refuse the
        // record, or a restart would lose the scope a fix pass was told
        // and the files a failed round named.
        //
        // 33 to 34: a pull request source gains `seen`, `reported` and
        // `moves`, and a ticket `pr_sync_due`, all from their serde
        // defaults; no existing field changes meaning. A build that
        // would drop them must refuse the record, or a lane's moves to
        // a new head would be forgotten and `head` read as where it is.
        //
        // 34 to 35: a restart and its intent gain `mode`, and a head
        // reset `saved_as`, all absent from their serde defaults; an
        // intent without a mode applies as a discard, which is what it
        // always was. Nothing is transformed. A build that would drop
        // them must refuse the record, or a keep restart would be read
        // as a discard and reset the branches it was told to keep.
        //
        // 35 to 36: an owner-channel message gains the states `typed`,
        // `dropped` and `withdrawn`, and `device`, `to`, `resume`,
        // `transcript`, `mark`, `typed_ms`, `settled_ms` and `reason`,
        // all absent from their serde defaults; a message without `to`
        // goes to the current supervisor, as it always did. Nothing is
        // transformed. An older build must refuse the record: it cannot
        // parse the new states, and dropping `to` would type a message
        // into a later supervisor than the one it was sent to.
        //
        // 36 to 37: a pull request record gains `checks_read`, empty
        // from its serde default. Nothing is transformed. A build that
        // would drop it must refuse the record, or it would forget the
        // checks seen at a head that hold a pass while one is rerun.
        //
        // 37 to 38: a close progress gains `allow_untracked` and
        // `untracked_kept`, off and empty from their serde defaults.
        // Nothing is transformed. A build that would drop them must
        // refuse the record, or it would forget where a close copied a
        // tree's untracked files.
        //
        // 38 to 39: a ticket and its stage entries gain `bases`, empty
        // from their serde default: every context on the pipeline's base,
        // as before. Nothing is transformed. A build that would drop
        // them must refuse the record, or a ticket taken on another base
        // would be refreshed, diffed and merged against the default
        // branch.
        //
        // 39 to 40: a rewrite gains `author`, absent from its serde
        // default: a fold made before reads as unrecognised, and a later
        // `one` fold takes its lead as before. Nothing is transformed. A
        // build that would drop it must refuse the record, or a rerun's
        // fold would take the later commit's message again.
        //
        // 40 to 41: a plan review attempt gains `no_feedback`, absent
        // from its serde default, which reads as the built-in "nothing
        // further" line. Nothing is transformed. A build that would drop
        // it must refuse the record, or a custom line's converged round
        // would read as cut short and its copy would not be carried.
        //
        // 41 to 42: a ledger operation's `workflow.start` body gains
        // `owner_notes`, absent from its serde default. Nothing is
        // transformed. A build that would drop it must refuse the
        // record, or a held round (first line "No further feedback.", a
        // `not done` under it) would read to its `cut_round` as
        // answered, and `finalize` would no longer list the report.
        //
        // 42 to 43: a ticket gains `park_command` and `park_held`, and its
        // close progress gains `command`, all absent from their serde
        // defaults. Nothing is transformed. A build that would drop them
        // must refuse the record, or a runner would start a pipeline's
        // `[after]` command a second time.
        //
        // 43 to 44: a ticket gains `slot_given_up`, false, and `slot_wait`,
        // absent, from their serde defaults. Nothing is transformed. A
        // build that would drop them must refuse the record, or a ticket
        // carrying a resource off a `counts = false` stage would read as
        // having a slot it was never given.
        //
        // 44 to 45: an attempt's evidence gains `pictured`, empty from its
        // serde default: what an older record's pictures show is unknown.
        // Nothing is transformed. A build that would drop it must refuse
        // the record, or a try question would say nothing of pictures
        // that show the content being tried.
        if version == 1 {
            settle_from_verdicts(&mut value);
        }
        version += 1;
        if let Some(record) = value.as_object_mut() {
            record.insert("version".into(), version.into());
        }
    }
    value
}

/// Every ledger operation whose `error` is one of recovery's verdicts
/// marked settled. A project record has no ledger and is left alone.
fn settle_from_verdicts(value: &mut Value) {
    use crate::recover::{HARMLESS, INTERRUPTED, LOST, NOT_REPEATED, REMOVED};
    let Some(ledger) = value.get_mut("ledger").and_then(Value::as_array_mut) else {
        return;
    };
    for op in ledger.iter_mut().filter_map(Value::as_object_mut) {
        let verdict = op
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| [LOST, INTERRUPTED, REMOVED, NOT_REPEATED, HARMLESS].contains(&e));
        op.insert("settled".into(), verdict.into());
    }
}

/// The format of a ticket's `usage.json` this build reads and writes;
/// one written by a newer `dispatch` is refused, as a record is.
pub const USAGE_VERSION: u32 = 1;

/// A ticket's counts cache: the transcripts' rows read so far. Absent
/// reads as empty.
pub fn read_usage(path: &Path) -> Result<crate::usage::Cache> {
    if !record_exists(path) {
        return Ok(crate::usage::Cache::default());
    }
    let cache: crate::usage::Cache = read_json(path)?;
    refuse_newer_usage(path, cache.version)?;
    Ok(cache)
}

/// A counts cache a newer dispatch wrote is neither read nor written
/// over, as `refuse_newer` does for a record.
fn refuse_newer_usage(path: &Path, version: u32) -> Result<()> {
    if version > USAGE_VERSION {
        bail!(
            "{} is version {version}, written by a newer dispatch; update this one",
            path.display()
        );
    }
    Ok(())
}

/// Write a ticket's counts cache stamped with this build's version,
/// refusing one read from a newer build.
pub fn write_usage(path: &Path, cache: &crate::usage::Cache) -> Result<()> {
    refuse_newer_usage(path, cache.version)?;
    let stamped = crate::usage::Cache {
        version: USAGE_VERSION,
        ..cache.clone()
    };
    write_json(path, &stamped)
}

/// Write a ticket record stamped with this build's version; one read
/// from a newer build is refused rather than written back without the
/// fields it carried. The caller's copy is left as it was.
pub fn write_ticket(path: &Path, t: &Ticket) -> Result<()> {
    refuse_newer("ticket", &t.id, t.version)?;
    let stamped = Ticket {
        version: RECORD_VERSION,
        ..t.clone()
    };
    write_json(path, &stamped)
}

/// Write a ticket the runner changed, with `updated_ms` moved to
/// `now_ms` only when the record changed in more than poll bookkeeping
/// (`same_but_polls`). The kept or moved time is left in `t`, so a
/// second save in the same pass compares against what was written. A
/// record equal to the one on disk is not written at all: no events, no
/// fsync, no `.bak`. It may stay at an older `version` on disk, which
/// is harmless because readers migrate on read. Any other record goes
/// through `write_logged`, which logs its events first. This is the one
/// ticket write that logs events, so every runner save goes through it.
///
/// Every change `events::between` logs is to a field that is not poll
/// bookkeeping, so a write that logs an event always moves `updated_ms`
/// to its `at_ms`. `events::wait` holds a replayed event until the
/// record's `updated_ms` passes it, and depends on that. The caller
/// holds the writer lock.
pub fn write_ticket_stamped(data: &DataDir, t: &mut Ticket, now_ms: u64) -> Result<()> {
    refuse_newer("ticket", &t.id, t.version)?;
    let path = data.ticket_file(&t.id);
    if !record_exists(&path) {
        t.updated_ms = now_ms;
        return write_logged(data, None, t, now_ms).map(drop);
    }
    let old = read_ticket(&path)?;
    t.updated_ms = if same_but_polls(&old, t) {
        old.updated_ms
    } else {
        now_ms
    };
    let as_on_disk = Ticket {
        version: old.version,
        ..t.clone()
    };
    if as_on_disk == old {
        return Ok(());
    }
    let logged = write_logged(data, Some(&old), t, now_ms)?;
    debug_assert!(
        logged == 0 || t.updated_ms == now_ms,
        "ticket {}: a write that logs an event must move updated_ms",
        t.id
    );
    Ok(())
}

/// Whether two tickets differ only in poll bookkeeping: the settle
/// counts and idle-poll counters of an attempt, its rewriter, rounds
/// and reviewers, a pull request's `checked_ms`, and `updated_ms` and
/// `version` themselves. Nothing on the page reads these, and
/// `events::between` logs none of them.
#[must_use]
pub fn same_but_polls(a: &Ticket, b: &Ticket) -> bool {
    quiet(a) == quiet(b)
}

/// A copy of `t` with every poll bookkeeping field cleared.
fn quiet(t: &Ticket) -> Ticket {
    let mut q = t.clone();
    q.version = 0;
    q.updated_ms = 0;
    for a in &mut q.attempts {
        a.settle.clear();
        a.polls_since_stop = 0;
        if let Some(m) = a.rewrite.as_mut().and_then(|r| r.message.as_mut()) {
            m.settle.clear();
            m.polls_since_stop = 0;
        }
        if let Some(pr) = &mut a.pr {
            pr.checked_ms = 0;
        }
        for round in &mut a.rounds {
            round.settle = None;
            round.polls_since_stop = 0;
            round.dirty_polls = 0;
            for rv in &mut round.reviewers {
                rv.settle = None;
                rv.polls_since_stop = 0;
            }
        }
    }
    q
}

/// Write a ticket record and log what the write changes, given the
/// record it replaces; how many events it logged. `old` is diffed
/// against `t` (`events::between`), the events are appended and synced,
/// and only then is the record written, so a crash between the two
/// repeats a transition rather than losing it. A record write that
/// fails after the append is withdrawn with a `void` event naming the
/// appended seqs; if that append fails too, the record's error is still
/// the one returned and the events stand unwithdrawn. An append that
/// fails refuses the write, since the transition would otherwise never
/// be logged.
fn write_logged(data: &DataDir, old: Option<&Ticket>, t: &Ticket, at_ms: u64) -> Result<usize> {
    let path = data.ticket_file(&t.id);
    let mut events = crate::events::between(old, t, at_ms, &|| crate::events::stage_names(t));
    let log = crate::events::log_path(data);
    crate::events::append(&log, &mut events)?;
    let written = write_ticket(&path, t);
    if let Err(err) = &written
        && let Some(first) = events.first()
    {
        let seqs = events.iter().map(|ev| ev.seq).collect();
        if let Err(void) = crate::events::append_void(&log, first, seqs, &format!("{err:#}")) {
            log::error!(
                "ticket {}: its write failed and the events for it could not be withdrawn: {void:#}",
                t.id
            );
        }
    }
    written.map(|()| events.len())
}

/// The same for a project's state.
pub fn write_project(path: &Path, ps: &ProjectState) -> Result<()> {
    refuse_newer("project", &ps.name, ps.version)?;
    let stamped = ProjectState {
        version: RECORD_VERSION,
        ..ps.clone()
    };
    write_json(path, &stamped)
}

/// A record a newer dispatch wrote is never written over: this one would
/// drop the fields it does not know.
fn refuse_newer(what: &str, name: &str, version: u32) -> Result<()> {
    if version > RECORD_VERSION {
        bail!("{what} {name} is version {version}, written by a newer dispatch; update this one");
    }
    Ok(())
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_write(path, &bytes)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiter_notes_the_holder_once_after_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let held = data.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let waiter = {
            let data = data.clone();
            std::thread::spawn(move || {
                data.lock_noting(Duration::from_millis(50), move |holder| {
                    tx.send(holder.to_owned()).unwrap();
                })
                .unwrap()
            })
        };
        let holder = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            holder.starts_with(&format!("pid {}: ", std::process::id())),
            "{holder}"
        );
        drop(held);
        let lock = waiter.join().unwrap();
        // The sender went with the closure: one note, no more.
        assert!(rx.recv().is_err());
        drop(lock);
    }

    #[test]
    fn an_uncontended_lock_notes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let lock = data
            .lock_noting(Duration::ZERO, move |holder| {
                tx.send(holder.to_owned()).unwrap();
            })
            .unwrap();
        assert!(rx.recv().is_err());
        drop(lock);
    }

    #[test]
    fn a_write_keeps_the_previous_version_and_a_read_falls_back_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        write_json(&path, &vec![1]).unwrap();
        write_json(&path, &vec![1, 2]).unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), vec![1, 2]);
        assert!(path.with_file_name("t.json.bak").exists());
        assert!(!path.with_file_name("t.json.tmp").exists());
        fs::remove_file(&path).unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), vec![1]);
    }

    #[test]
    fn the_backup_holds_the_previous_write_and_counts_as_the_record() {
        // A hard link keeps the old bytes reachable as `.bak` while the
        // primary stays where it is; the rename swaps the new bytes in.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        write_json(&path, &vec![1]).unwrap();
        write_json(&path, &vec![2]).unwrap();
        write_json(&path, &vec![3]).unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), vec![3]);
        assert_eq!(
            read_json::<Vec<u32>>(&path.with_file_name("t.json.bak")).unwrap(),
            vec![2]
        );
        assert!(record_exists(&path));
        fs::remove_file(&path).unwrap();
        assert!(record_exists(&path), "the backup still counts");
    }

    /// A ticket as records were written before they carried a version.
    const TICKET_V0: &str = r#"{
  "id": "a1b2c3d4",
  "project": "Orchard",
  "source": {
    "kind": "github",
    "identity": "example-org/orchard#42",
    "number": 42,
    "title": "Asset report column missing",
    "body": "",
    "url": null,
    "labels": ["area:backend"],
    "taken_at_ms": 1000,
    "pull_requests": []
  },
  "pipeline_fingerprint": "f00d",
  "pipeline_file": "/d/tickets/a1b2c3d4/pipeline.toml",
  "lanes": [
    {
      "name": "backend",
      "worktree": "/wt/a1b2c3d4/orchard-backend",
      "branch": "dispatch/42-asset-report-column-missing",
      "project": null,
      "chosen": true,
      "setup_done": false,
      "base_sha": "base0000"
    }
  ],
  "tree": "/wt/a1b2c3d4",
  "stage": 1,
  "attempts": [],
  "decisions": [],
  "ledger": [],
  "processes": [],
  "root_project": null,
  "rework": {},
  "state": "parked",
  "reason": "parked by hand at decision lanes",
  "created_ms": 1000,
  "updated_ms": 2000
}"#;

    const PROJECT_V0: &str = r#"{
  "name": "Orchard",
  "space": "space-1",
  "set": "set-1",
  "queue": ["a1b2c3d4"],
  "shown": [["a1b2c3d4", "s-1"]]
}"#;

    #[test]
    fn a_record_without_a_version_migrates_to_this_one_and_is_written_back_as_it() {
        let dir = tempfile::tempdir().unwrap();
        let ticket = dir.path().join("t.json");
        let project = dir.path().join("p.json");
        fs::write(&ticket, TICKET_V0).unwrap();
        fs::write(&project, PROJECT_V0).unwrap();
        let t = read_ticket(&ticket).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.close, crate::ticket::CloseProgress::default());
        assert!(!t.lanes[0].removed);
        assert!(
            matches!(&t.state, crate::ticket::TicketState::Parked { reason } if reason.contains("lanes"))
        );
        let ps = read_project(&project).unwrap();
        assert_eq!(ps.version, RECORD_VERSION);
        assert!(ps.closing.is_empty());
        assert_eq!(ps.queue, ["a1b2c3d4"]);
        write_ticket(&ticket, &t).unwrap();
        write_project(&project, &ps).unwrap();
        for path in [&ticket, &project] {
            let value: Value = read_json(path).unwrap();
            assert_eq!(value["version"], RECORD_VERSION);
        }
    }

    #[test]
    fn a_version_twelve_project_reads_with_no_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p.json");
        fs::write(&project, PROJECT_V0.replacen('{', "{\"version\": 12,", 1)).unwrap();
        let ps = read_project(&project).unwrap();
        assert_eq!(ps.version, RECORD_VERSION);
        assert_eq!(ps.supervisor, crate::ticket::Supervision::default());
        assert_eq!(ps.queue, ["a1b2c3d4"]);
        let ticket = dir.path().join("t.json");
        fs::write(&ticket, TICKET_V0.replacen('{', "{\"version\": 12,", 1)).unwrap();
        let t = read_ticket(&ticket).unwrap();
        assert_eq!(t.state_by, None);
        assert_eq!(t.source.taken_by, None);
        assert!(t.decisions.iter().all(|d| d.refusals.is_empty()));
    }

    #[test]
    fn a_version_twenty_project_reads_with_no_base_tree() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p.json");
        fs::write(&project, PROJECT_V0.replacen('{', "{\"version\": 20,", 1)).unwrap();
        let ps = read_project(&project).unwrap();
        assert_eq!(ps.version, RECORD_VERSION);
        assert_eq!(ps.base_tree, None);
        assert_eq!(ps.queue, ["a1b2c3d4"]);
    }

    #[test]
    fn a_version_twenty_three_project_reads_with_no_subscriptions() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p.json");
        let text = PROJECT_V0.replacen(
            '{',
            r#"{"version": 23, "supervisor": {"current": {"session": "s-1", "seed_hash": "h", "created_ms": 1}},"#,
            1,
        );
        fs::write(&project, text).unwrap();
        let ps = read_project(&project).unwrap();
        assert_eq!(ps.version, RECORD_VERSION);
        assert!(ps.supervisor.subscriptions.is_empty());
        assert_eq!(ps.supervisor.delivery, None);
        assert_eq!(ps.supervisor.delivery_waits, None);
        assert_eq!(ps.supervisor.current.unwrap().session, "s-1");
    }

    #[test]
    fn a_version_thirty_one_project_reads_with_no_asks_and_a_newer_one_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p.json");
        let text = PROJECT_V0.replacen(
            '{',
            r#"{"version": 31, "supervisor": {"current": {"session": "s-1", "seed_hash": "h", "created_ms": 1}, "delivery": {"op": "o", "session": "s-1", "text": "x", "through": [], "closes": [], "parks": [], "at_ms": 2}},"#,
            1,
        );
        fs::write(&project, text).unwrap();
        let mut ps = read_project(&project).unwrap();
        assert_eq!(ps.version, RECORD_VERSION);
        assert!(ps.supervisor.asks.is_empty());
        assert_eq!(ps.supervisor.delivery.as_ref().unwrap().ask, None);
        write_project(&project, &ps).unwrap();
        let value: Value = read_json(&project).unwrap();
        assert!(value["supervisor"].get("asks").is_none());
        ps.version = RECORD_VERSION + 1;
        assert!(write_project(&project, &ps).is_err(), "never written back");
    }

    #[test]
    fn a_version_thirty_five_ask_reads_as_sent_to_the_current_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p.json");
        let text = PROJECT_V0.replacen(
            '{',
            r#"{"version": 35, "supervisor": {"current": {"session": "s-1", "seed_hash": "h", "created_ms": 1}, "asks": [{"id": "ask-0123456789ab", "text": "hi", "by": "mcp:x", "state": "queued", "created_ms": 2}, {"id": "ask-0123456789ac", "text": "yo", "by": "mcp:x", "state": "delivered", "session": "s-1", "created_ms": 3, "delivered_ms": 4}]},"#,
            1,
        );
        fs::write(&project, text).unwrap();
        let ps = read_project(&project).unwrap();
        assert_eq!(ps.version, RECORD_VERSION);
        let asks = &ps.supervisor.asks;
        assert_eq!(asks[0].state, crate::ticket::AskState::Queued);
        assert_eq!(asks[0].to, None);
        assert_eq!(asks[0].device, None);
        assert_eq!(asks[0].target(Some("s-1")), Some("s-1"));
        assert_eq!(asks[1].state, crate::ticket::AskState::Delivered);
        assert_eq!(asks[1].settled_at(), Some(4));
        write_project(&project, &ps).unwrap();
        let value: Value = read_json(&project).unwrap();
        assert!(value["supervisor"]["asks"][0].get("to").is_none());
        assert_eq!(read_project(&project).unwrap(), ps);
    }

    #[test]
    fn a_version_thirty_three_pull_request_ticket_reads_with_no_head_moves() {
        let dir = tempfile::tempdir().unwrap();
        let ticket = dir.path().join("t.json");
        let pr = r#""pull_requests": [{"lane": "backend", "provider": "github", "repo": "o/r", "number": 7, "url": "u", "branch": "their-work", "base": "main", "remote": "origin", "local": "pr/7", "head": "pr000007", "title": "t"}]"#;
        let text = TICKET_V0.replacen('{', "{\"version\": 33,", 1).replacen(
            r#""pull_requests": []"#,
            pr,
            1,
        );
        fs::write(&ticket, text).unwrap();
        let mut t = read_ticket(&ticket).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(!t.pr_sync_due);
        let source = &t.source.pull_requests[0];
        assert_eq!(
            (source.seen.as_ref(), source.reported.as_ref()),
            (None, None)
        );
        assert!(source.moves.is_empty());
        assert_eq!(source.ticket_head(), "pr000007");
        write_ticket(&ticket, &t).unwrap();
        let value: Value = read_json(&ticket).unwrap();
        assert_eq!(value["version"], RECORD_VERSION);
        assert_eq!(value["pr_sync_due"], false);
        assert_eq!(
            value["source"]["pull_requests"][0]["moves"],
            serde_json::json!([])
        );
        t.version = RECORD_VERSION + 1;
        assert!(write_ticket(&ticket, &t).is_err(), "never written back");
    }

    #[test]
    fn a_version_twenty_four_project_reads_with_no_view_op() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p.json");
        fs::write(&project, PROJECT_V0.replacen('{', "{\"version\": 24,", 1)).unwrap();
        let ps = read_project(&project).unwrap();
        assert_eq!(ps.version, RECORD_VERSION);
        assert_eq!(ps.view_op, None);
        assert_eq!(ps.queue, ["a1b2c3d4"]);
        write_project(&project, &ps).unwrap();
        let value: Value = read_json(&project).unwrap();
        assert_eq!(value["version"], RECORD_VERSION);
    }

    #[test]
    fn an_older_ledger_reads_recoverys_verdicts_as_settled() {
        let op = |error: &str| {
            format!(
                r#"{{"op": "o", "kind": "k", "class": "creation", "attempt": null, "sent_ms": 1, "reply": null, "error": {error}}}"#
            )
        };
        let ledger = format!(
            r#""ledger": [{}, {}, {}],"#,
            op(&format!("\"{}\"", crate::recover::INTERRUPTED)),
            op("\"socket closed\""),
            op("null")
        );
        for version in ["", "\"version\": 1,"] {
            let text = TICKET_V0.replacen(r#""ledger": [],"#, &ledger, 1).replacen(
                '{',
                &format!("{{{version}"),
                1,
            );
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.json");
            fs::write(&path, text).unwrap();
            let t = read_ticket(&path).unwrap();
            let settled: Vec<bool> = t.ledger.iter().map(|o| o.settled).collect();
            assert_eq!(settled, [true, false, false], "from {version:?}");
        }
    }

    #[test]
    fn a_version_three_record_migrates_to_four_and_keeps_its_note_on_the_ticket() {
        let attempt = r#"{"stage": "review-code", "n": 1, "context": "backend", "kind": "review", "state": "failed", "reason": "lint", "project": null, "session": null, "run": null, "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": null, "started_ms": 1000, "ended_ms": 2000}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 3,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            )
            .replacen(
                r#""rework": {},"#,
                r#""rework": {"review-code/backend": "rename tmp"},"#,
                1,
            )
            .replacen(
                r#""base_sha": "base0000""#,
                r#""base_sha": "main0002", "refreshed": {"from": "base0000", "to": "main0002"}"#,
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.rework["review-code/backend"], "rename tmp");
        let a = &t.attempts[0];
        assert_eq!((a.carried_from.clone(), a.rework.clone()), (None, None));
        let moved = t.lanes[0].refreshed.clone().unwrap();
        assert_eq!(
            (moved.commits, moved.notes.clone(), moved.at_ms),
            (false, None, 0)
        );
        t.attempts[0].carried_from = Some(("review-code".into(), 0));
        t.attempts[0].rework = Some("start over".into());
        t.lanes[0].refreshed = Some(crate::ticket::Refreshed {
            commits: true,
            notes: Some("/n.md".into()),
            at_ms: 5,
            ..moved
        });
        write_ticket(&path, &t).unwrap();
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_four_record_migrates_to_five_without_a_rewrite() {
        let attempt = r#"{"stage": "review-code", "n": 1, "context": "backend", "kind": "review", "state": "complete", "project": null, "session": null, "run": null, "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": "fix00002", "carried_from": null, "rework": null, "started_ms": 1000, "ended_ms": 2000}"#;
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 4,", 1).replacen(
            r#""attempts": [],"#,
            &format!(r#""attempts": [{attempt}],"#),
            1,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.attempts[0].rewrite, None);
        t.attempts[0].rewrite = Some(crate::ticket::Rewrite {
            mode: crate::history::Commits::Fold,
            before: "fix00002".into(),
            after: Some("fold0001".into()),
            from: 4,
            to: 2,
            skipped: None,
            stale: Vec::new(),
            message: None,
            author: None,
            at_ms: 3000,
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["attempts"][0]["rewrite"]["mode"], "fold");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_five_record_migrates_to_six_and_reads_no_dirty_clock() {
        let round = r#"{"n": 1, "base": "base0000", "head": "head0001", "reviewers": [], "round_state": "fixing", "feedback": null, "open_points": 2, "fix_authorised": true, "implementer": "s-9", "response": "/r.md", "head_after": null, "stop_at_ms": 1500, "polls_since_stop": 0, "settle": null, "dirty_polls": 4, "started_ms": 1000, "ended_ms": null}"#;
        let attempt = format!(
            r#"{{"stage": "review-code", "n": 1, "context": "backend", "kind": "review", "state": "running", "project": null, "session": null, "run": null, "artifacts": {{}}, "settle": {{}}, "stop_at_ms": null, "head": null, "carried_from": null, "rework": null, "rounds": [{round}], "started_ms": 1000, "ended_ms": null}}"#
        );
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 5,", 1).replacen(
            r#""attempts": [],"#,
            &format!(r#""attempts": [{attempt}],"#),
            1,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let rm = &t.attempts[0].rounds[0];
        assert_eq!((rm.dirty_since_ms, rm.dirty_polls), (None, 4));
        t.attempts[0].rounds[0].dirty_since_ms = Some(5_000);
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(
            read_ticket(&path).unwrap().attempts[0].rounds[0].dirty_since_ms,
            Some(5_000)
        );
    }

    #[test]
    fn a_version_six_record_migrates_to_seven_with_no_nudges() {
        let round = r#"{"n": 1, "base": "base0000", "head": "head0001", "reviewers": [], "round_state": "fixing", "feedback": null, "open_points": 2, "fix_authorised": true, "implementer": "s-9", "response": "/r.md", "head_after": null, "stop_at_ms": 1500, "polls_since_stop": 0, "settle": null, "dirty_polls": 0, "dirty_since_ms": null, "started_ms": 1000, "ended_ms": null}"#;
        let attempt = format!(
            r#"{{"stage": "review-code", "n": 1, "context": "backend", "kind": "review", "state": "running", "project": null, "session": null, "run": null, "artifacts": {{}}, "settle": {{}}, "stop_at_ms": null, "head": null, "carried_from": null, "rework": null, "rounds": [{round}], "started_ms": 1000, "ended_ms": null}}"#
        );
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 6,", 1).replacen(
            r#""attempts": [],"#,
            &format!(r#""attempts": [{attempt}],"#),
            1,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.attempts[0].nudges.is_empty());
        assert!(t.attempts[0].rounds[0].nudges.is_empty());
        t.attempts[0].nudges.push(4_000);
        t.attempts[0].rounds[0].nudges.push(5_000);
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["attempts"][0]["nudges"][0], 4_000);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_seven_record_migrates_to_eight_with_no_check_group() {
        let gate = r#"{"head": "head0001", "argv": ["make", "check"], "log": "/c.log", "started_ms": 1000, "exit": null}"#;
        let attempt = format!(
            r#"{{"stage": "implement", "n": 1, "context": "backend", "kind": "agent", "state": "running", "project": null, "session": null, "run": null, "artifacts": {{}}, "settle": {{}}, "stop_at_ms": null, "head": null, "gate": {gate}, "nudges": [], "started_ms": 1000, "ended_ms": null}}"#
        );
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 7,", 1).replacen(
            r#""attempts": [],"#,
            &format!(r#""attempts": [{attempt}],"#),
            1,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.attempts[0].gate.as_ref().unwrap().group, None);
        assert!(t.attempts[0].orphans_killed.is_empty());
        t.attempts[0].gate.as_mut().unwrap().group = Some(crate::ticket::CheckGroup {
            pgid: 4000,
            leader_started: "Sun Oct  4 10:00:00 2026".into(),
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["attempts"][0]["gate"]["group"]["pgid"], 4000);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_seventeen_record_migrates_with_no_reviewer_group() {
        let reviewer = r#"{"name": "lint", "kind": "command", "dir": "/r1/lint", "feedback": "/r1/lint/feedback.md", "session": null, "launched": true, "result": null}"#;
        let round = format!(
            r#"{{"n": 1, "base": "base0000", "head": "head0001", "reviewers": [{reviewer}], "round_state": "reviewing", "feedback": null, "implementer": null, "response": null, "started_ms": 1000, "ended_ms": null}}"#
        );
        let orphan =
            r#"{"pgid": 4000, "leader_started": "fake-1", "head": "head0001", "at_ms": 1500}"#;
        let attempt = format!(
            r#"{{"stage": "review", "n": 1, "context": "backend", "kind": "agent", "state": "running", "project": null, "session": null, "run": null, "artifacts": {{}}, "settle": {{}}, "stop_at_ms": null, "head": null, "gate": null, "rounds": [{round}], "orphans_killed": [{orphan}], "started_ms": 1000, "ended_ms": null}}"#
        );
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 17,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.attempts[0].rounds[0].reviewers[0].group, None);
        assert_eq!(t.attempts[0].orphans_killed[0].reviewer, None);
        t.attempts[0].rounds[0].reviewers[0].group = Some(crate::ticket::CheckGroup {
            pgid: 4001,
            leader_started: "Sun Oct  4 10:00:00 2026".into(),
        });
        t.attempts[0].orphans_killed[0].reviewer = Some("lint".into());
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(
            written["attempts"][0]["rounds"][0]["reviewers"][0]["group"]["pgid"],
            4001
        );
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_eighteen_record_migrates_with_no_revisions() {
        let attempt = r#"{"stage": "review", "n": 1, "context": "root", "kind": "workflow", "state": "complete", "project": null, "session": null, "run": "run-1", "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": null, "started_ms": 1000, "ended_ms": null}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 18,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.attempts[0].revisions.is_empty());
        t.attempts[0].revisions.push(crate::ticket::Revision {
            round: 2,
            by: "you".into(),
            at_ms: 2_000,
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["attempts"][0]["revisions"][0]["round"], 2);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_twenty_five_attempt_migrates_with_nothing_held() {
        let attempt = r#"{"stage": "investigate", "n": 1, "context": "root", "kind": "agent", "state": "running", "project": null, "session": "s-1", "run": null, "artifacts": {}, "settle": {}, "stop_at_ms": 1000, "head": null, "started_ms": 1000, "ended_ms": null}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 25,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.attempts[0].held.is_empty());
        t.attempts[0].held.insert(
            "s-1".into(),
            crate::ticket::Held {
                pending: vec!["shell".into()],
                wakeup_at_ms: None,
                until_ms: 2_000,
            },
        );
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["attempts"][0]["held"]["s-1"]["until_ms"], 2_000);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_twenty_six_record_migrates_with_no_evidence_or_close_time() {
        let attempt = r#"{"stage": "try", "n": 1, "context": "root", "kind": "agent", "state": "running", "project": null, "session": "s-1", "run": null, "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": null, "started_ms": 1000, "ended_ms": null}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 26,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.attempts[0].evidence, None);
        assert_eq!(t.close.closed_ms, None);
        assert!(!t.close.drop_evidence);
        t.attempts[0].evidence = Some(crate::ticket::Evidence {
            name: "evidence".into(),
            dir: "/x/evidence".into(),
            ..Default::default()
        });
        t.close.closed_ms = Some(5_000);
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["attempts"][0]["evidence"]["name"], "evidence");
        assert_eq!(written["close"]["closed_ms"], 5_000);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_forty_four_record_migrates_with_nothing_pictured() {
        let attempt = r#"{"stage": "try", "n": 1, "context": "root", "kind": "agent", "state": "running", "project": null, "session": "s-1", "run": null, "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": null, "evidence": {"name": "evidence", "dir": "/x/evidence", "files": [{"rel": "home.png", "bytes": 3, "modified_ms": 1000}], "over_cap": [], "swept": null}, "started_ms": 1000, "ended_ms": null}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 44,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let ev = t.attempts[0].evidence.as_mut().unwrap();
        assert_eq!(ev.files[0].rel, "home.png");
        assert!(ev.pictured.is_empty());
        ev.pictured.insert(
            "r1".into(),
            crate::ticket::Pictured {
                tree: "t1".into(),
                base: None,
                head: "h1".into(),
                files: Vec::new(),
            },
        );
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(
            written["attempts"][0]["evidence"]["pictured"]["r1"]["tree"],
            "t1"
        );
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_twenty_seven_record_migrates_with_no_transcripts_or_run_sessions() {
        let attempt = r#"{"stage": "review", "n": 1, "context": "root", "kind": "workflow", "state": "running", "project": null, "session": "s-1", "run": "r-1", "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": null, "started_ms": 1000, "ended_ms": null}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 27,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.transcripts.is_empty());
        assert!(t.attempts[0].run_sessions.is_empty());
        assert_eq!(t.attempts[0].agent, None);
        t.transcripts.insert(
            "s-1".into(),
            vec![crate::ticket::TranscriptRef {
                agent: "claude".into(),
                provider_id: "u-1".into(),
                path: Some("/c/u-1.jsonl".into()),
                seen_ms: 2_000,
            }],
        );
        t.attempts[0].run_sessions.insert(
            "planner".into(),
            crate::ticket::RunSession {
                session: "s-1".into(),
                agent: "claude".into(),
            },
        );
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["transcripts"]["s-1"][0]["provider_id"], "u-1");
        assert_eq!(
            written["attempts"][0]["run_sessions"]["planner"]["agent"],
            "claude"
        );
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_twenty_eight_service_migrates_pointed_at_nothing() {
        let service = r#"{"lane": "frontend", "n": 1, "stage": "try", "until": "try", "port": 3100, "url": "http://127.0.0.1:3100", "service_state": "ready", "started_ms": 1000, "ready_ms": 2000}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 28,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [], "services": [{service}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.services[0].pointed_at.is_empty());
        t.services[0].pointed_at.insert("backend".into(), 2);
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["services"][0]["pointed_at"]["backend"], 2);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn the_usage_cache_round_trips_and_a_newer_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t").join("usage.json");
        assert_eq!(read_usage(&path).unwrap(), crate::usage::Cache::default());
        let mut cache = crate::usage::Cache::default();
        cache.files.insert(
            "/c/a.jsonl".into(),
            crate::usage::FileUsage {
                size: 10,
                read_ms: 3,
                ..Default::default()
            },
        );
        write_usage(&path, &cache).unwrap();
        let read = read_usage(&path).unwrap();
        assert_eq!(read.version, USAGE_VERSION);
        assert_eq!(read.files, cache.files);
        // Written again, the first is kept as `.bak`, as a record's is.
        write_usage(&path, &read).unwrap();
        assert!(with_suffix(&path, "bak").exists());
        let newer = format!(r#"{{"version": {}, "files": {{}}}}"#, USAGE_VERSION + 1);
        fs::write(&path, newer).unwrap();
        let err = read_usage(&path).unwrap_err();
        assert!(format!("{err:#}").contains("newer dispatch"), "{err:#}");
    }

    #[test]
    fn a_version_twenty_one_record_migrates_with_no_merge_commit_or_wait() {
        let pr = r#"{"provider": "github", "repo": "o/p", "number": 7, "url": "u", "head": "abc", "checks": "merged", "checked_ms": 1000}"#;
        let attempt = format!(
            r#"{{"stage": "merge", "n": 1, "context": "docs", "kind": "gate-only", "state": "running", "project": null, "session": null, "run": null, "artifacts": {{}}, "settle": {{}}, "stop_at_ms": null, "head": null, "pr": {pr}, "started_ms": 1000, "ended_ms": null}}"#
        );
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 21,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.attempts[0].waits, None);
        assert_eq!(t.attempts[0].pr.as_ref().unwrap().merge_commit, None);
        t.attempts[0].pr.as_mut().unwrap().merge_commit = Some("feed1234".into());
        t.attempts[0].waits = Some(crate::ticket::MergeWait {
            lane: "repo".into(),
            until: crate::ticket::WaitUntil::Deploy,
            step: None,
            commit: Some("feed1234".into()),
            run: Some("pending".into()),
            since_ms: 2_000,
            released: None,
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["attempts"][0]["waits"]["until"], "deploy");
        assert_eq!(written["attempts"][0]["pr"]["merge_commit"], "feed1234");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_twenty_two_held_restart_migrates_with_no_note() {
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 22,", 1)
            .replacen(
                '{',
                "{\n  \"restart\": {\"stage\": \"try\", \"made_ms\": 1000, \"reset\": []},",
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let intent = t.restart.as_mut().unwrap();
        assert_eq!(intent.note, None);
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert!(written["restart"].get("note").is_none());
        assert_eq!(read_ticket(&path).unwrap(), t);
        t.restart.as_mut().unwrap().note = Some("seeded; scenarios 3-9 untried".into());
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["restart"]["note"], "seeded; scenarios 3-9 untried");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_nineteen_record_migrates_with_no_tree_refreshed() {
        let entry =
            r#"{"stage": "plan", "at_ms": 1000, "heads": {"root": "base0000"}, "lanes": {}}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 19,", 1)
            .replacen('{', &format!("{{\n  \"entered\": [{entry}],"), 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.tree_refreshed, None);
        assert_eq!(t.entered[0].tree_refreshed, None);
        let up = crate::ticket::Refreshed {
            from: "base0000".into(),
            to: "main0002".into(),
            commits: false,
            notes: None,
            at_ms: 2_000,
            conflict: None,
            after: Some("main0002".into()),
        };
        t.tree_refreshed = Some(up.clone());
        t.entered[0].tree_refreshed = Some(up);
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["tree_refreshed"]["to"], "main0002");
        assert_eq!(written["entered"][0]["tree_refreshed"]["from"], "base0000");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_eight_record_migrates_to_nine_with_no_conflict() {
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 8,", 1).replacen(
            r#""base_sha": "base0000""#,
            r#""base_sha": "main0002", "refreshed": {"from": "base0000", "to": "main0002", "commits": true, "notes": null, "at_ms": 1500}"#,
            1,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.lanes[0].conflict, None);
        let moved = t.lanes[0].refreshed.clone().unwrap();
        assert_eq!((moved.conflict, moved.after), (None, None));
        let conflict = crate::ticket::RefreshConflict {
            before: "head0001".into(),
            from: "base0000".into(),
            to: "main0003".into(),
            commits: vec!["pick0002".into()],
            stage: 6,
            at_ms: 0,
        };
        t.lanes[0].conflict = Some(conflict.clone());
        t.lanes[0].refreshed = Some(crate::ticket::Refreshed {
            conflict: Some(conflict),
            after: Some("rebased1".into()),
            ..moved
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["lanes"][0]["conflict"]["commits"][0], "pick0002");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_nine_rewrite_migrates_to_ten_with_nothing_stale() {
        let attempt = r#"{"stage": "review-code", "n": 1, "context": "backend", "kind": "review", "state": "complete", "project": null, "session": null, "run": null, "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": "fold0001", "carried_from": null, "rework": null, "rewrite": {"mode": "fold", "before": "fix00002", "after": "fold0001", "from": 4, "to": 2, "skipped": null, "at_ms": 3000}, "nudges": [], "orphans_killed": [], "started_ms": 1000, "ended_ms": 4000}"#;
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 9,", 1).replacen(
            r#""attempts": [],"#,
            &format!(r#""attempts": [{attempt}],"#),
            1,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let rewrite = t.attempts[0].rewrite.as_mut().unwrap();
        assert!(rewrite.stale.is_empty());
        assert_eq!(rewrite.message, None);
        rewrite.stale.push(crate::ticket::StaleMessage {
            index: 0,
            subject: "A".into(),
            names: vec!["old_name".into()],
        });
        rewrite.message = Some(crate::ticket::MessageFix {
            answer: "rewrite".into(),
            from: "fold0001".into(),
            launched: true,
            at_ms: 5000,
            ..crate::ticket::MessageFix::default()
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(
            written["attempts"][0]["rewrite"]["stale"][0]["names"][0],
            "old_name"
        );
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_ten_conflict_migrates_to_eleven_with_no_time() {
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 10,", 1).replacen(
            r#""base_sha": "base0000""#,
            r#""base_sha": "base0000", "conflict": {"before": "head0001", "from": "base0000", "to": "main0003", "commits": ["pick0002"], "stage": 6}"#,
            1,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let conflict = t.lanes[0].conflict.as_mut().unwrap();
        assert_eq!(conflict.at_ms, 0);
        conflict.at_ms = 2500;
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["lanes"][0]["conflict"]["at_ms"], 2500);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_eleven_ticket_migrates_to_twelve_with_no_restarts() {
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 11,", 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.restarts.is_empty() && t.entered.is_empty());
        assert_eq!(t.restart, None);
        t.restart = Some(crate::ticket::RestartIntent {
            stage: Some("plan".into()),
            made_ms: 5000,
            reset: vec![crate::ticket::HeadReset {
                key: "root".into(),
                from: "head0002".into(),
                to: "head0001".into(),
                saved_as: None,
            }],
            note: None,
            mode: None,
        });
        t.entered.push(crate::ticket::StageEntry {
            stage: "plan".into(),
            at_ms: 4000,
            heads: std::collections::BTreeMap::from([("root".into(), "head0001".into())]),
            lanes: std::collections::BTreeMap::new(),
            tree_refreshed: None,
            bases: std::collections::BTreeMap::new(),
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["restart"]["reset"][0]["to"], "head0001");
        assert!(
            written["restart"].get("mode").is_none()
                && written["restart"]["reset"][0].get("saved_as").is_none(),
            "absent fields are not written"
        );
        assert_eq!(written["entered"][0]["heads"]["root"], "head0001");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    /// A ranged intent from before modes reads with none, which the
    /// apply takes as a discard.
    #[test]
    fn a_version_thirty_four_restart_reads_without_a_mode() {
        let intent = r#""restart": {"stage": "plan", "made_ms": 5000, "reset": [{"key": "root", "from": "head0002", "to": "head0001"}]},"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 34,", 1)
            .replacen('{', &format!("{{\n  {intent}"), 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let intent = t.restart.unwrap();
        assert_eq!(intent.mode, None);
        assert_eq!(intent.reset[0].saved_as, None);
    }

    /// A pull request read before `checks_read` reads with none, so the
    /// next reading at its head starts the list.
    #[test]
    fn a_version_thirty_six_pull_request_reads_with_no_checks_read() {
        let attempt = r#"{"stage": "ready", "n": 1, "context": "root", "kind": "gate-only", "state": "running", "project": null, "session": null, "run": null, "artifacts": {}, "settle": {}, "stop_at_ms": null, "head": null, "started_ms": 1000, "ended_ms": null, "pr": {"provider": "github", "repo": "o/r", "number": 3, "url": "https://example.com/pr/3", "head": "head0001", "checks": "pending", "checked_ms": 5}}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 36,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let pr = t.attempts[0].pr.as_ref().unwrap();
        assert_eq!(pr.checks, "pending");
        assert!(pr.checks_read.is_empty());
    }

    /// A close progress written before `--allow-untracked` reads with
    /// the flag off and nothing copied aside.
    #[test]
    fn a_version_thirty_seven_close_reads_with_untracked_files_not_allowed() {
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 37,", 1)
            .replacen(
                '{',
                "{\n  \"close\": {\"trees_kept\": \"notes.txt\", \"drop_evidence\": true},",
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.close.drop_evidence);
        assert!(!t.close.allow_untracked);
        assert!(t.close.untracked_kept.is_empty());
    }

    #[test]
    fn a_version_thirty_eight_ticket_reads_with_no_bases() {
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 38,", 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.bases.is_empty());
        assert!(t.entered.iter().all(|e| e.bases.is_empty()));
        // An empty map is not written, so the record reads as before.
        write_ticket(&path, &t).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("\"bases\""));
    }

    #[test]
    fn a_version_thirty_nine_rewrite_reads_with_no_author() {
        let rewrite = r#"{"mode": "one", "before": "fix00002", "after": "fold0001", "from": 4, "to": 1, "at_ms": 3000}"#;
        let attempt = format!(
            r#"{{"stage": "review-code", "n": 1, "context": "backend", "kind": "review", "state": "complete", "project": null, "session": null, "run": null, "artifacts": {{}}, "settle": {{}}, "stop_at_ms": null, "head": "fold0001", "carried_from": null, "rework": null, "rewrite": {rewrite}, "started_ms": 1000, "ended_ms": 2000}}"#
        );
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 39,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let r = t.attempts[0].rewrite.as_ref().unwrap();
        assert_eq!(r.after.as_deref(), Some("fold0001"));
        assert_eq!(r.author, None);
    }

    #[test]
    fn a_ticket_base_round_trips() {
        use crate::ticket::{BaseKind, TicketBase};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        let mut t: Ticket = serde_json::from_str(TICKET_V0).unwrap();
        let mut base = TicketBase::new(BaseKind::Pr, "feature-x", Some(12));
        base.leaving = Some("abc".into());
        t.bases.insert("root".into(), base);
        write_ticket(&path, &t).unwrap();
        let read = read_ticket(&path).unwrap();
        assert_eq!(read.bases, t.bases);
    }

    #[test]
    fn a_version_fourteen_attempt_migrates_to_fifteen_with_no_secrets() {
        let attempt = r#"{"stage": "try-setup", "n": 1, "context": "root", "kind": "gate-only", "state": "complete", "project": null, "session": null, "run": null, "artifacts": {"personas": "/a/personas.md"}, "settle": {}, "stop_at_ms": null, "head": null, "started_ms": 1000, "ended_ms": 2000}"#;
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 14,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.attempts[0].secret.is_empty());
        assert!(t.attempts[0].forgotten.is_empty());
    }

    #[test]
    fn a_version_fifteen_gate_migrates_to_sixteen_with_no_lost_wait() {
        let gate = r#"{"head": "head0001", "argv": ["sh", "-c", "deploy"], "log": "/d.log", "started_ms": 1000, "exit": null, "group": {"pgid": 4000, "leader_started": "Sun Oct  4 10:00:00 2026"}}"#;
        let attempt = format!(
            r#"{{"stage": "deploy", "n": 1, "context": "root", "kind": "gate-only", "state": "running", "project": null, "session": null, "run": null, "artifacts": {{}}, "settle": {{}}, "stop_at_ms": null, "head": null, "gate": {gate}, "started_ms": 1000, "ended_ms": null}}"#
        );
        let text = TICKET_V0
            .replacen('{', "{\n  \"version\": 15,", 1)
            .replacen(
                r#""attempts": [],"#,
                &format!(r#""attempts": [{attempt}],"#),
                1,
            );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let gate = t.attempts[0].gate.as_mut().unwrap();
        assert_eq!(gate.lost_since_ms, None);
        assert_eq!(gate.group.as_ref().unwrap().pgid, 4000);
        gate.lost_since_ms = Some(5000);
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["attempts"][0]["gate"]["lost_since_ms"], 5000);
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_thirteen_ticket_migrates_to_fourteen_with_no_holds_or_services() {
        let text = TICKET_V0.replacen('{', "{\n  \"version\": 13,", 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, text).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(t.holds.is_empty() && t.services.is_empty());
        t.holds.push(crate::ticket::Hold {
            resource: "my-dev".into(),
            stage: "deploy".into(),
            taken_ms: 3000,
        });
        t.services.push(crate::ticket::ServiceRecord {
            lane: "frontend".into(),
            n: 1,
            stage: "try".into(),
            until: "tried".into(),
            before: None,
            port: Some(3100),
            url: Some("http://localhost:3100".into()),
            op: Some("a1b2c3d4-0001".into()),
            session: Some("s-9".into()),
            state: crate::ticket::ServiceState::Failed {
                reason: "the service exited".into(),
            },
            started_ms: 3000,
            ready_ms: None,
            stopping_ms: None,
            stuck_on: None,
            released: None,
            pointed_at: std::collections::BTreeMap::new(),
            process: None,
            group: None,
        });
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["version"], RECORD_VERSION);
        assert_eq!(written["holds"][0]["resource"], "my-dev");
        assert_eq!(written["services"][0]["service_state"], "failed");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_twenty_nine_service_reads_as_the_single_table_with_no_group() {
        let mut value: Value = serde_json::from_str(TICKET_V0).unwrap();
        value["version"] = 29.into();
        value["services"] = serde_json::json!([{
            "lane": "frontend",
            "n": 1,
            "stage": "try",
            "until": "tried",
            "port": 3100,
            "url": "http://localhost:3100",
            "session": "s-9",
            "service_state": "ready",
            "started_ms": 3000
        }]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, value.to_string()).unwrap();
        let t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        let rec = &t.services[0];
        assert_eq!((rec.process.as_deref(), rec.group.as_ref()), (None, None));
        assert_eq!(rec.label(), "frontend");
        assert_eq!(
            rec.intent(),
            "service:try:frontend:1",
            "its ledger entry still matches"
        );
    }

    #[test]
    fn a_version_forty_three_ticket_has_given_up_no_slot_and_waits_for_none() {
        let mut value: Value = serde_json::from_str(TICKET_V0).unwrap();
        value["version"] = 43.into();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, value.to_string()).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert!(!t.slot_given_up);
        assert_eq!(t.slot_wait, None);
        t.slot_given_up = true;
        t.slot_wait = Some(crate::ticket::SlotWait::Remedy {
            stage: 3,
            contexts: ["repo".to_owned()].into(),
        });
        write_ticket(&path, &t).unwrap();
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_version_thirty_record_migrates_with_no_key_and_is_otherwise_unchanged() {
        let mut value: Value = serde_json::from_str(TICKET_V0).unwrap();
        value["version"] = 30.into();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        fs::write(&path, value.to_string()).unwrap();
        let mut t = read_ticket(&path).unwrap();
        assert_eq!(t.version, RECORD_VERSION);
        assert_eq!(t.source.key, None);
        assert_eq!(t.source.identity, "example-org/orchard#42");
        assert_eq!(t.source.number, Some(42));
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert!(written["source"].get("key").is_none());
        t.source.key = Some("ABC-123".into());
        write_ticket(&path, &t).unwrap();
        let written: Value = read_json(&path).unwrap();
        assert_eq!(written["source"]["key"], "ABC-123");
        assert_eq!(read_ticket(&path).unwrap(), t);
    }

    #[test]
    fn a_record_from_a_newer_dispatch_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        let newer = TICKET_V0.replacen(
            '{',
            &format!("{{\n  \"version\": {},", RECORD_VERSION + 1),
            1,
        );
        fs::write(&path, &newer).unwrap();
        let e = read_ticket(&path).unwrap_err();
        assert!(e.to_string().contains("newer dispatch"), "{e:#}");
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);
        let t = serde_json::from_str::<Ticket>(&newer).unwrap();
        assert!(write_ticket(&path, &t).is_err(), "never written back");
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);
    }

    #[test]
    fn a_closing_ticket_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        let mut t: Ticket = serde_json::from_str(TICKET_V0).unwrap();
        t.state = crate::ticket::TicketState::Closing {
            reason: "closed by hand".into(),
        };
        t.close.decisions_cancelled = true;
        t.close.trees_kept = Some("has changes".into());
        t.lanes[0].removed = true;
        write_ticket(&path, &t).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""state": "closing""#), "{text}");
        let stamped = Ticket {
            version: RECORD_VERSION,
            ..t
        };
        assert_eq!(read_ticket(&path).unwrap(), stamped);
    }

    /// A ticket record for the logged write's tests, with no pipeline
    /// copy to name its stages.
    fn logged_ticket() -> Ticket {
        Ticket {
            version: RECORD_VERSION,
            id: "t1".into(),
            ..serde_json::from_str(TICKET_V0).unwrap()
        }
    }

    #[test]
    fn a_logged_write_refused_as_newer_appends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let mut t = Ticket {
            version: RECORD_VERSION + 1,
            ..logged_ticket()
        };
        assert!(write_ticket_stamped(&data, &mut t, 1).is_err());
        assert!(!crate::events::log_path(&data).exists());
        assert!(!data.ticket_file("t1").exists());
    }

    #[test]
    fn a_logged_write_that_fails_withdraws_its_events() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let mut t = logged_ticket();
        write_ticket_stamped(&data, &mut t, 1).unwrap();
        // A second write leaves a `.bak`, which still reads as the
        // record once the primary is broken below. An equal record is
        // skipped by the stamped write, so this one goes in plain.
        write_ticket(&data.ticket_file("t1"), &t).unwrap();
        t.decisions.push(crate::ticket::Decision {
            id: "d1".into(),
            stage: "plan".into(),
            name: "finalize".into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: "Finalize it?".into(),
            options: vec!["finalize".into()],
            recommendation: None,
            attempt: None,
            state: crate::ticket::DecisionState::Pending,
            made_ms: 2,
            refusals: Vec::new(),
        });
        // The record's place is a directory: the old record reads from
        // its backup, and the write fails after the append.
        let path = data.ticket_file("t1");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("x"), "x").unwrap();
        assert!(write_ticket_stamped(&data, &mut t, 2).is_err());
        let events = crate::events::read_since(&crate::events::log_path(&data), 0).unwrap();
        let kinds: Vec<_> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["taken", "decision", "void"]);
        assert_eq!(events[2].voids, [events[1].seq]);
        assert_eq!(
            crate::events::withdrawn(&events)
                .into_iter()
                .collect::<Vec<_>>(),
            [events[1].seq]
        );
    }

    /// `logged_ticket` with a running attempt that has a pull request
    /// and a review round with one reviewer, written once at 10.
    fn stamped_ticket(data: &DataDir) -> Ticket {
        use crate::ticket::{
            AttemptKind, AttemptState, PullRequestRecord, ReviewRound, ReviewerRun, RoundState,
        };
        let mut a = crate::scheduler::new_attempt(
            "plan",
            1,
            "root",
            AttemptKind::Agent,
            AttemptState::Running,
            std::collections::BTreeMap::new(),
            1,
        );
        a.pr = Some(PullRequestRecord {
            provider: "github".into(),
            repo: "o/r".into(),
            number: 3,
            url: "https://example.com/pr/3".into(),
            head: "head0001".into(),
            checks: "pending".into(),
            checked_ms: 5,
            error_since_ms: None,
            merge_commit: None,
            checks_read: Vec::new(),
        });
        a.rounds.push(ReviewRound {
            n: 1,
            base: "base0000".into(),
            head: "head0001".into(),
            reviewers: vec![ReviewerRun {
                name: "r".into(),
                kind: "claude".into(),
                dir: "/wt".into(),
                feedback: "/wt/feedback.md".into(),
                session: None,
                launched: false,
                stop_at_ms: None,
                polls_since_stop: 0,
                settle: None,
                result: None,
                group: None,
            }],
            state: RoundState::Reviewing,
            feedback: None,
            open_points: 0,
            fix_authorised: false,
            implementer: None,
            response: None,
            head_after: None,
            stop_at_ms: None,
            polls_since_stop: 0,
            settle: None,
            dirty_polls: 0,
            dirty_since_ms: None,
            nudges: Vec::new(),
            fix_note: None,
            out_of_scope: Vec::new(),
            started_ms: 1,
            ended_ms: None,
        });
        let mut t = logged_ticket();
        t.attempts.push(a);
        write_ticket_stamped(data, &mut t, 10).unwrap();
        t
    }

    fn logged_kinds(data: &DataDir) -> Vec<&'static str> {
        crate::events::read_since(&crate::events::log_path(data), 0)
            .unwrap()
            .iter()
            .map(|e| e.kind.as_str())
            .collect()
    }

    #[test]
    fn a_stamped_write_with_no_record_stamps_now() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let t = stamped_ticket(&data);
        assert_eq!(t.updated_ms, 10);
        assert_eq!(read_ticket(&data.ticket_file("t1")).unwrap().updated_ms, 10);
        assert_eq!(logged_kinds(&data), ["taken"]);
    }

    #[test]
    fn an_equal_stamped_write_keeps_its_time_and_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let mut t = stamped_ticket(&data);
        let path = data.ticket_file("t1");
        write_ticket_stamped(&data, &mut t, 20).unwrap();
        assert_eq!(t.updated_ms, 10);
        assert!(!with_suffix(&path, "bak").exists());
        assert_eq!(read_ticket(&path).unwrap().updated_ms, 10);
        assert_eq!(logged_kinds(&data), ["taken"]);
    }

    #[test]
    fn a_write_of_poll_bookkeeping_alone_lands_and_keeps_its_time() {
        let bumps: [fn(&mut Ticket); 5] = [
            |t| t.attempts[0].polls_since_stop += 1,
            |t| {
                t.attempts[0].settle.insert(
                    "plan".into(),
                    crate::ticket::Settle {
                        mtime_ms: 3,
                        len: 4,
                        polls: 1,
                    },
                );
            },
            |t| t.attempts[0].rounds[0].dirty_polls += 1,
            |t| t.attempts[0].rounds[0].reviewers[0].polls_since_stop += 1,
            |t| t.attempts[0].pr.as_mut().unwrap().checked_ms = 99,
        ];
        for (i, bump) in bumps.iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let data = DataDir::new(dir.path());
            let mut t = stamped_ticket(&data);
            bump(&mut t);
            write_ticket_stamped(&data, &mut t, 20).unwrap();
            assert_eq!(t.updated_ms, 10, "bump {i}");
            let back = read_ticket(&data.ticket_file("t1")).unwrap();
            assert_eq!(
                back,
                Ticket {
                    version: RECORD_VERSION,
                    ..t
                },
                "bump {i}"
            );
            assert_eq!(logged_kinds(&data), ["taken"], "bump {i}");
        }
    }

    #[test]
    fn a_new_decision_stamps_now_and_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let mut t = stamped_ticket(&data);
        t.attempts[0].polls_since_stop += 1;
        t.decisions.push(crate::ticket::Decision {
            id: "d1".into(),
            stage: "plan".into(),
            name: "finalize".into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: "Finalize it?".into(),
            options: vec!["finalize".into()],
            recommendation: None,
            attempt: None,
            state: crate::ticket::DecisionState::Pending,
            made_ms: 20,
            refusals: Vec::new(),
        });
        write_ticket_stamped(&data, &mut t, 20).unwrap();
        assert_eq!(t.updated_ms, 20);
        assert_eq!(read_ticket(&data.ticket_file("t1")).unwrap().updated_ms, 20);
        assert_eq!(logged_kinds(&data), ["taken", "decision"]);
    }

    #[test]
    fn only_one_runner_holds_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let first = data.claim_runner().unwrap();
        let second = data.claim_runner();
        assert!(second.is_err(), "{second:?}");
        assert!(
            second
                .unwrap_err()
                .to_string()
                .contains("another dispatch run"),
        );
        drop(first);
        data.claim_runner().unwrap();
    }

    #[test]
    fn writes_under_the_lock_are_listed_as_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        assert!(
            data.ticket_files().unwrap().is_empty(),
            "a fresh data directory has no tickets"
        );
        data.with_lock(|| write_json(&data.ticket_file("a1"), &1))
            .unwrap();
        data.with_lock(|| write_json(&data.ticket_file("b2"), &2))
            .unwrap();
        let names: Vec<String> = data
            .ticket_files()
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a1.json", "b2.json"]);
    }
}
