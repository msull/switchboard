//! JSON store under the private data directory. See the design's
//! "Durable store": one file per project, atomic writes with `.bak`,
//! an OS-held single-writer lock, validation on load.
//!
//! Layout under the data directory:
//!
//! ```text
//! <dir>/lock                              advisory lock, held while running
//! <dir>/projects/<project uuid>.json      current record
//! <dir>/projects/<project uuid>.json.bak  previous record
//! <dir>/projects/<project uuid>.json.tmp  write in flight (never read)
//! ```

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use uuid::Uuid;

use crate::core::{ProjectId, SCHEMA_VERSION, Settings, VIEWS_SCHEMA_VERSION, Views, Workspace};
use crate::ports::store::{Loaded, Store, StoreError};

/// Store backed by JSON files. Construct with [`JsonStore::new`], then
/// call [`Store::lock`] before saving; saves are refused otherwise.
#[derive(Debug)]
pub struct JsonStore {
    dir: PathBuf,
    /// The open lock file. `Drop` unlocks it, and the kernel releases it
    /// when the process dies, so a crash never leaves a stale lock.
    /// `None` until `lock()` succeeds.
    lock: Option<File>,
}

impl JsonStore {
    /// A store rooted at `dir`. Nothing is created until the first lock
    /// or save.
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, lock: None }
    }

    /// The platform data directory for Switchboard:
    /// `~/Library/Application Support/Switchboard` on macOS.
    pub fn default_dir() -> Result<PathBuf, StoreError> {
        ProjectDirs::from("", "", "Switchboard")
            .map(|d| d.data_dir().to_path_buf())
            .ok_or_else(|| StoreError::Io("no home directory for the data dir".into()))
    }

    fn projects_dir(&self) -> PathBuf {
        self.dir.join("projects")
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    fn views_path(&self) -> PathBuf {
        self.dir.join("views.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join("lock")
    }

    fn record_path(&self, id: ProjectId) -> PathBuf {
        self.projects_dir().join(format!("{}.json", id.0))
    }

    fn backup_path(path: &Path) -> PathBuf {
        with_suffix(path, "bak")
    }

    fn temp_path(path: &Path) -> PathBuf {
        with_suffix(path, "tmp")
    }

    /// Read one record, preferring the current file and falling back to
    /// `.bak`. The notice is `Some` whenever the current file was
    /// unusable, so the UI can say so even when recovery worked.
    fn load_record(path: &Path, expected: ProjectId) -> (Option<Workspace>, Option<StoreError>) {
        let detail = match read_record(path, expected) {
            Ok(ws) => return (Some(ws), None),
            Err(detail) => detail,
        };
        match read_record(&Self::backup_path(path), expected) {
            Ok(ws) => (
                Some(ws),
                Some(StoreError::Corrupt {
                    path: path.to_path_buf(),
                    recovered: true,
                    detail,
                }),
            ),
            Err(backup_detail) => (
                None,
                Some(StoreError::Corrupt {
                    path: path.to_path_buf(),
                    recovered: false,
                    detail: format!("{detail}; backup: {backup_detail}"),
                }),
            ),
        }
    }
}

impl Drop for JsonStore {
    fn drop(&mut self) {
        // A process spawned on another thread holds a duplicate of the
        // descriptor until its exec, so closing alone can leave the
        // lock held past this drop. Unlocking releases every duplicate.
        if let Some(file) = &self.lock {
            let _ = file.unlock();
        }
    }
}

impl Store for JsonStore {
    fn lock(&mut self) -> Result<bool, StoreError> {
        if self.lock.is_some() {
            return Ok(true);
        }
        ensure_dir(&self.dir)?;
        let path = self.lock_path();
        let file = open_private(&path, false)?;
        match file.try_lock() {
            Ok(()) => {
                self.lock = Some(file);
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(io_err("lock", &path, &e)),
        }
    }

    fn load_all(&self) -> Result<Loaded, StoreError> {
        let mut loaded = Loaded {
            settings: self.load_settings(),
            views: self.load_views(),
            ..Loaded::default()
        };
        let dir = self.projects_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(loaded),
            Err(e) => return Err(io_err("read", &dir, &e)),
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();

        for path in paths {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let Ok(id) = Uuid::parse_str(stem) else {
                loaded.notices.push(StoreError::Corrupt {
                    path,
                    recovered: false,
                    detail: "file name is not a project id".into(),
                });
                continue;
            };
            let (workspace, notice) = Self::load_record(&path, ProjectId(id));
            loaded.workspaces.extend(workspace);
            loaded.notices.extend(notice);
        }
        Ok(loaded)
    }

    fn save(&self, workspace: &Workspace) -> Result<(), StoreError> {
        if self.lock.is_none() {
            return Err(StoreError::Locked);
        }
        if workspace.schema_version > SCHEMA_VERSION {
            return Err(StoreError::Io(format!(
                "refusing to write schema version {} (this build understands {SCHEMA_VERSION})",
                workspace.schema_version
            )));
        }
        let json = serde_json::to_vec_pretty(workspace)
            .map_err(|e| StoreError::Io(format!("serialize: {e}")))?;

        let path = self.record_path(workspace.project.id);
        Self::write_atomic(&self.projects_dir(), &path, &json, true)
    }

    fn delete(&self, id: ProjectId) -> Result<(), StoreError> {
        if self.lock.is_none() {
            return Err(StoreError::Locked);
        }
        let dir = self.projects_dir();
        if !dir.exists() {
            return Ok(());
        }
        let path = self.record_path(id);
        remove_if_present(&path)?;
        remove_if_present(&Self::backup_path(&path))?;
        remove_if_present(&Self::temp_path(&path))?;
        sync_dir(&dir)
    }

    fn save_settings(&self, settings: &Settings) -> Result<(), StoreError> {
        if self.lock.is_none() {
            return Err(StoreError::Locked);
        }
        let json = serde_json::to_vec_pretty(settings)
            .map_err(|e| StoreError::Io(format!("serialize: {e}")))?;
        Self::write_atomic(&self.dir, &self.settings_path(), &json, false)
    }

    fn save_views(&self, views: &Views) -> Result<(), StoreError> {
        self.save_views_as(views, VIEWS_SCHEMA_VERSION)
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.clone()
    }
}

impl JsonStore {
    /// [`Store::save_views`] for a build that understands views up
    /// to `understands`; a parameter so a test can play an older build.
    fn save_views_as(&self, views: &Views, understands: u32) -> Result<(), StoreError> {
        if self.lock.is_none() {
            return Err(StoreError::Locked);
        }
        if views.schema_version > understands {
            return Err(StoreError::Io(format!(
                "refusing to write views schema version {} (this build understands {understands})",
                views.schema_version
            )));
        }
        let json = serde_json::to_vec_pretty(views)
            .map_err(|e| StoreError::Io(format!("serialize: {e}")))?;
        Self::write_atomic(&self.dir, &self.views_path(), &json, true)
    }

    /// The one way a file in the store is written. The whole of it goes
    /// to a temp file that is fsynced before it takes the real name, so a
    /// crash mid-write can only leave a stray `.tmp`, which loads ignore
    /// and the next save overwrites. With `backup`, the file it replaces
    /// becomes `.bak` first. The directory is synced last.
    pub(crate) fn write_atomic(
        dir: &Path,
        path: &Path,
        bytes: &[u8],
        backup: bool,
    ) -> Result<(), StoreError> {
        ensure_dir(dir)?;
        let tmp = Self::temp_path(path);
        let mut file = open_private(&tmp, true)?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| io_err("write", &tmp, &e))?;
        drop(file);
        if backup {
            match fs::rename(path, Self::backup_path(path)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err("back up", path, &e)),
            }
        }
        fs::rename(&tmp, path).map_err(|e| io_err("rename", &tmp, &e))?;
        sync_dir(dir)
    }

    /// The arranged views. An unreadable file is logged and the app
    /// starts with none, like the preferences; a file from a newer
    /// build is kept as it is (its version is remembered, and saving
    /// at that version is refused) so nothing of it is lost.
    fn load_views(&self) -> Views {
        self.load_views_as(VIEWS_SCHEMA_VERSION)
    }

    /// [`Self::load_views`] for a build that understands views up to
    /// `understands`; a parameter so a test can play an older build.
    fn load_views_as(&self, understands: u32) -> Views {
        let path = self.views_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Views::default(),
            Err(e) => {
                log::warn!("{}: {e}; starting without views", path.display());
                return Views::default();
            }
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("{}: {e}; starting without views", path.display());
                return Views::default();
            }
        };
        // v1 sets had no id; serde's default gives each a fresh one.
        let version = value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if version > u64::from(understands) {
            log::warn!(
                "{}: schema version {version} is newer than this build understands; views are not shown",
                path.display()
            );
            #[allow(clippy::cast_possible_truncation)]
            return Views {
                schema_version: version as u32,
                sets: Vec::new(),
                spaces: Vec::new(),
                ..Views::default()
            };
        }
        match serde_json::from_value::<Views>(value) {
            Ok(mut views) => {
                views.schema_version = understands;
                views
            }
            Err(e) => {
                log::warn!("{}: {e}; starting without views", path.display());
                Views::default()
            }
        }
    }

    /// The settings file alone, for what must be known before the app
    /// exists: where the main window opens. Preferences are not worth a
    /// recovery notice: an unreadable file is logged and the defaults
    /// apply.
    #[must_use]
    pub fn load_settings(&self) -> Settings {
        let path = self.settings_path();
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("{}: {e}; using default settings", path.display());
                Settings::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => {
                log::warn!("{}: {e}; using default settings", path.display());
                Settings::default()
            }
        }
    }
}

/// Parse a raw JSON document into the current `Workspace` shape. Older
/// schema versions are upgraded here; add a step per version bump.
///
/// # Errors
/// A version this build does not understand, or a document that does not
/// match its declared version.
pub fn migrate(value: serde_json::Value) -> Result<Workspace, String> {
    let version = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "missing schema_version".to_string())?;
    match version {
        // v2 to v24 added optional fields and variants only (v8: the
        // project's space; v9: the control port's operation id, the
        // outside waiting reason, the pending-launch mark and the last
        // stop time; v10: a session's launcher environment; v11: when a
        // round's agents were asked, and a failed run; v12: a project's
        // and a session's environment sets, and a session's launch-token
        // hash; v13: whether a round is the owner's objection; v14: a
        // session's own ask; v15: an ask's kind and pending answer; v16:
        // a session's pending work at its last stop; v17: when a prompt
        // last began a session's turn; v18: a session's standing state;
        // v19: the conversations a launch replaced; v20: a standing
        // agent's run of silent replies and when it last replied; v21:
        // what Dispatch said a session or a run is for; v22: the owner's
        // notes a run's reviewer is given; v23: whether a standing agent
        // asks for Remote Control, and whether its last launch did; v24:
        // scheduled standing agent messages), so an
        // older document reads with their defaults; it is written back at
        // the current version.
        1..=24 => serde_json::from_value(value)
            .map(|mut w: Workspace| {
                w.schema_version = SCHEMA_VERSION;
                w
            })
            .map_err(|e| format!("schema v{version}: {e}")),
        v if v > u64::from(SCHEMA_VERSION) => Err(format!(
            "schema version {v} is newer than this build understands ({SCHEMA_VERSION})"
        )),
        v => Err(format!("unknown schema version {v}")),
    }
}

/// Read and validate one file. Every failure is a string because the
/// caller turns it into a `Corrupt` notice.
fn read_record(path: &Path, expected: ProjectId) -> Result<Workspace, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let workspace = migrate(value)?;
    if workspace.project.id != expected {
        return Err(format!(
            "project id {} does not match file name",
            workspace.project.id.0
        ));
    }
    Ok(workspace)
}

/// `foo.json` -> `foo.json.<suffix>`; keeping `.json` in the name makes
/// the file's origin obvious in a directory listing.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

fn io_err(what: &str, path: &Path, e: &std::io::Error) -> StoreError {
    StoreError::Io(format!("{what} {}: {e}", path.display()))
}

/// Create `dir` (and parents) readable only by the owner.
fn ensure_dir(dir: &Path) -> Result<(), StoreError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    // `#[cfg(unix)]` compiles the block only on unix targets; elsewhere
    // the directory gets the platform default permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|e| io_err("create", dir, &e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // `mode` above is subject to the umask and skipped for a directory
        // that already existed, so set it explicitly as well.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| io_err("chmod", dir, &e))?;
    }
    Ok(())
}

/// Open (creating if needed) a file readable and writable only by the
/// owner. `truncate` discards existing content.
fn open_private(path: &Path, truncate: bool) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(|e| io_err("open", path, &e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| io_err("chmod", path, &e))?;
    }
    Ok(file)
}

/// Flush a directory's entries so a rename survives a power loss.
fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| io_err("sync", dir, &e))
}

fn remove_if_present(path: &Path) -> Result<(), StoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err("remove", path, &e)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::core::{
        Activity, AgentKind, AskKind, CardLayout, Launch, Project, RecordId, ResumeHandle,
        SessionKind, SessionRecord, SpaceId,
    };

    fn workspace(name: &str) -> Workspace {
        let id = ProjectId::new();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let session = |name: &str, kind: SessionKind, launch: Launch| SessionRecord {
            id: RecordId::new(),
            project: id,
            name: name.into(),
            kind,
            cwd: PathBuf::from("/tmp/proj"),
            launch,
            env_profile: None,
            created: now,
            last_seen: now,
            notes: String::new(),
            resume: None,
            autostart: false,
            layout: CardLayout::default(),
            activity: Activity::Unknown,
            activity_reason: None,
            last_event_at: None,
            last_exit: None,
            not_resumable: false,
            scrollback: None,
            source: None,
            approved_hash: None,
            discard: None,
            runs: Vec::new(),
            outputs: Vec::new(),
            op: None,
            waiting_on: None,
            pending_launch: false,
            last_stop_at: None,
            last_prompt_at: None,
            pending_at_stop: None,
            env: Vec::new(),
            env_sets: Vec::new(),
            token_hash: None,
            standing: None,
            replaced: Vec::new(),
            dispatch_role: None,
            asking: None,
        };
        let mut agent = session(
            "claude",
            SessionKind::Agent(AgentKind::ClaudeCode),
            Launch::Argv(vec!["claude".into(), "--model".into(), "haiku".into()]),
        );
        agent.resume = Some(ResumeHandle::ClaudeCode {
            session_id: Uuid::new_v4(),
            transcript: Some(PathBuf::from("/tmp/transcript.jsonl")),
        });
        let mut shell = session("shell", SessionKind::Shell, Launch::Shell);
        shell.layout.order = 1;
        Workspace {
            schema_version: SCHEMA_VERSION,
            project: Project {
                id,
                name: name.into(),
                root: PathBuf::from("/tmp/proj"),
                tags: vec!["rust".into()],
                notes: "notes".into(),
                pinned: vec![PathBuf::from("README.md")],
                env: crate::core::ProjectEnv::default(),
                shown: Vec::new(),
                created: now,
                last_active: now,
                space: SpaceId::DEFAULT,
                op: None,
                env_sets: Vec::new(),
            },
            sessions: vec![agent, shell],
            workflows: Vec::new(),
        }
    }

    fn locked_store(dir: &Path) -> JsonStore {
        let mut store = JsonStore::new(dir.to_path_buf());
        assert_eq!(store.lock(), Ok(true));
        store
    }

    fn record_path(store: &JsonStore, ws: &Workspace) -> PathBuf {
        store.record_path(ws.project.id)
    }

    #[test]
    fn settings_round_trip_and_default_when_absent() {
        use crate::core::ThemeMode;
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        assert_eq!(store.load_all().unwrap().settings, Settings::default());
        let settings = Settings {
            theme: ThemeMode::Dark,
            exclusive: true,
            editor: "zed".into(),
            env: Vec::new(),
            files_open: true,
            side_tab: crate::core::SideTab::Run,
            last_view: crate::core::SavedView::Board(crate::core::ProjectId::new()),
            open_terminal_on_launch: true,
            check_for_updates: false,
            ..Settings::default()
        };
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_all().unwrap().settings, settings);
        assert!(!dir.path().join("settings.json.tmp").exists());
    }

    #[test]
    fn a_settings_file_from_before_the_update_switch_checks_for_updates() {
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"theme":"Dark","open_terminal_on_launch":true}"#,
        )
        .unwrap();
        let settings = store.load_all().unwrap().settings;
        assert!(settings.open_terminal_on_launch, "the file was read");
        assert!(settings.check_for_updates);
    }

    #[test]
    fn views_round_trip_default_when_absent_and_a_newer_file_is_kept() {
        use crate::core::{GridRect, PinTarget, PinnedItem, RecordId, WorkingSet};
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        assert_eq!(store.load_all().unwrap().views, Views::default());
        let mut views = Views::default();
        views.sets.push(WorkingSet {
            id: crate::core::SetId::new(),
            name: "Working Set".into(),
            space: SpaceId::DEFAULT,
            items: vec![PinnedItem {
                target: PinTarget::Session(RecordId::new()),
                rect: GridRect {
                    x: 1,
                    y: 2,
                    w: 10,
                    h: 8,
                },
            }],
            op: None,
            rule: None,
            dismissed: Vec::new(),
            running_only: false,
            card_scale: WorkingSet::default_card_scale(),
            active_document: None,
            ..WorkingSet::default()
        });
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
        // A second save keeps the previous file as the backup.
        store.save_views(&views).unwrap();
        assert!(dir.path().join("views.json.bak").exists());
        // A v1 file (sets without ids) reads, each set getting an id.
        std::fs::write(
            dir.path().join("views.json"),
            "{\"schema_version\": 1, \"sets\": [{\"name\": \"Old\", \"items\": []}]}",
        )
        .unwrap();
        let old = store.load_all().unwrap().views;
        assert_eq!(old.schema_version, VIEWS_SCHEMA_VERSION);
        assert_eq!(old.sets[0].name, "Old");
        // A file from a newer build: nothing shown, and saving over it
        // is refused so it is not lost.
        std::fs::write(
            dir.path().join("views.json"),
            format!(
                "{{\"schema_version\": {}, \"sets\": []}}",
                VIEWS_SCHEMA_VERSION + 1
            ),
        )
        .unwrap();
        let newer = store.load_all().unwrap().views;
        assert_eq!(newer.schema_version, VIEWS_SCHEMA_VERSION + 1);
        assert!(newer.sets.is_empty());
        assert!(store.save_views(&newer).is_err());
    }

    fn set_in(space: SpaceId) -> crate::core::WorkingSet {
        use crate::core::{GridRect, PinTarget, PinnedItem, RecordId, WorkingSet};
        WorkingSet {
            id: crate::core::SetId::new(),
            name: "Working Set".into(),
            space,
            items: vec![PinnedItem {
                target: PinTarget::Session(RecordId::new()),
                rect: GridRect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 8,
                },
            }],
            op: None,
            rule: None,
            dismissed: Vec::new(),
            running_only: false,
            card_scale: WorkingSet::default_card_scale(),
            active_document: None,
            ..WorkingSet::default()
        }
    }

    #[test]
    fn a_rule_set_round_trips_and_a_v5_set_reads_as_a_hand_set() {
        use crate::core::{Dismissal, RecordId, SetRule};
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        let mut set = set_in(SpaceId::DEFAULT);
        set.items.clear();
        set.rule = Some(SetRule::recent(24));
        set.dismissed.push(Dismissal {
            record: RecordId::new(),
            at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000),
        });
        views.sets.push(set);
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("views.json")).unwrap()).unwrap();
        assert_eq!(
            written["sets"][0]["rule"],
            serde_json::json!({
                "kind": "recent",
                "hours": 24,
                "show_unattended": false,
                "hidden": {"agents": false, "shells": false, "services": false, "commands": false},
            })
        );
        std::fs::write(
            dir.path().join("views.json"),
            "{\"schema_version\": 5, \"sets\": [{\"name\": \"Old\", \"items\": []}]}",
        )
        .unwrap();
        let old = store.load_all().unwrap().views;
        assert_eq!(old.sets[0].rule, None);
        assert!(old.sets[0].dismissed.is_empty());
    }

    #[test]
    fn a_carousel_round_trips_and_a_v10_set_reads_as_a_grid() {
        use crate::core::{
            ActiveDocument, CardPanes, Pane, PaneContent, ProjectId, SetLayout, WorkingSet,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        let mut set = set_in(SpaceId::DEFAULT);
        let card = set.items[0].target.clone();
        set.layout = SetLayout::Carousel;
        set.shown = Some(card.clone());
        set.left_permille = 300;
        set.right_permille = 420;
        set.panes.push(CardPanes {
            card,
            left: Pane {
                open: true,
                content: Some(PaneContent::Document(ActiveDocument {
                    project: ProjectId::new(),
                    path: PathBuf::from("/work/a.md"),
                })),
                line: None,
            },
            right: Pane {
                open: false,
                content: Some(PaneContent::Edited),
                line: None,
            },
        });
        views.sets.push(set);
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("views.json")).unwrap()).unwrap();
        assert_eq!(written["schema_version"], VIEWS_SCHEMA_VERSION);
        assert_eq!(written["sets"][0]["layout"], "carousel");
        assert_eq!(written["sets"][0]["panes"][0]["right"]["content"], "edited");
        std::fs::write(
            dir.path().join("views.json"),
            "{\"schema_version\": 10, \"sets\": [{\"name\": \"Old\", \"items\": []}]}",
        )
        .unwrap();
        let old = store.load_all().unwrap().views;
        assert_eq!(old.sets[0].layout, SetLayout::Grid);
        assert_eq!(old.sets[0].shown, None);
        assert!(old.sets[0].panes.is_empty());
        assert_eq!(
            (old.sets[0].left_permille, old.sets[0].right_permille),
            (
                WorkingSet::default_bar_permille(),
                WorkingSet::default_bar_permille()
            )
        );
    }

    #[test]
    fn an_active_document_round_trips_and_a_v9_set_reads_without_one() {
        use crate::core::{ActiveDocument, GridRect, PinTarget, PinnedItem, ProjectId};
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        let mut set = set_in(SpaceId::DEFAULT);
        set.items.push(PinnedItem {
            target: PinTarget::ActiveDocument,
            rect: GridRect {
                x: 10,
                y: 0,
                w: 10,
                h: 10,
            },
        });
        set.active_document = Some(ActiveDocument {
            project: ProjectId::new(),
            path: "/work/own/plan.md".into(),
        });
        views.sets.push(set);
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
        std::fs::write(
            dir.path().join("views.json"),
            r#"{"schema_version": 9, "sets": [{"name": "Old", "items": []}]}"#,
        )
        .unwrap();
        let old = store.load_all().unwrap().views;
        assert_eq!(old.sets[0].active_document, None);
        assert_eq!(old.schema_version, VIEWS_SCHEMA_VERSION);
    }

    #[test]
    fn a_rule_sets_toggle_and_scale_round_trip_and_a_v6_set_reads_with_defaults() {
        use crate::core::SetRule;
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        let mut set = set_in(SpaceId::DEFAULT);
        set.items.clear();
        set.rule = Some(SetRule::recent(24));
        set.running_only = true;
        set.card_scale = 150;
        views.sets.push(set);
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
        std::fs::write(
            dir.path().join("views.json"),
            r#"{"schema_version": 6, "sets": [{"name": "R", "rule": {"kind": "recent", "hours": 24}}]}"#,
        )
        .unwrap();
        let old = store.load_all().unwrap().views;
        assert!(!old.sets[0].running_only);
        assert_eq!(old.sets[0].card_scale, 100);
        store.save_views(&old).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("views.json")).unwrap()).unwrap();
        assert_eq!(
            written["schema_version"],
            serde_json::json!(crate::core::VIEWS_SCHEMA_VERSION)
        );
    }

    #[test]
    fn a_v7_rule_set_reads_with_the_default_filters_and_saves_as_current() {
        use crate::core::SetRule;
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        std::fs::write(
            dir.path().join("views.json"),
            r#"{"schema_version": 7, "sets": [{"name": "R", "rule": {"kind": "recent", "hours": 24}}]}"#,
        )
        .unwrap();
        let old = store.load_all().unwrap().views;
        assert_eq!(old.sets[0].rule, Some(SetRule::DEFAULT));
        assert_eq!(old.schema_version, VIEWS_SCHEMA_VERSION);
        store.save_views(&old).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("views.json")).unwrap()).unwrap();
        assert_eq!(
            written["schema_version"],
            serde_json::json!(VIEWS_SCHEMA_VERSION)
        );
    }

    #[test]
    fn a_rule_sets_filters_round_trip_and_a_partial_hidden_reads_the_rest_as_shown() {
        use crate::core::{HiddenKinds, KindGroup, SetRule};
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        let mut set = set_in(SpaceId::DEFAULT);
        set.items.clear();
        let mut hidden = HiddenKinds::default();
        hidden.set(KindGroup::Shells, true);
        hidden.set(KindGroup::Commands, true);
        set.rule = Some(SetRule::Recent {
            hours: 48,
            show_unattended: true,
            hidden,
        });
        views.sets.push(set);
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
        std::fs::write(
            dir.path().join("views.json"),
            r#"{"schema_version": 8, "sets": [{"name": "R", "rule": {"kind": "recent", "hours": 24, "hidden": {"services": true}}}]}"#,
        )
        .unwrap();
        let read = store.load_all().unwrap().views;
        let Some(SetRule::Recent {
            show_unattended,
            hidden,
            ..
        }) = read.sets[0].rule
        else {
            panic!("{:?}", read.sets[0].rule);
        };
        assert!(!show_unattended);
        assert_eq!(
            KindGroup::ALL.map(|g| hidden.hides(g)),
            [false, false, true, false]
        );
    }

    #[test]
    fn a_global_set_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        views.spaces.push(crate::core::Space::default_space());
        views.sets.push(set_in(SpaceId::GLOBAL));
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
    }

    #[test]
    fn views_from_the_previous_version_read_unchanged_and_save_as_current() {
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        views.spaces.push(crate::core::Space::default_space());
        views.sets.push(set_in(SpaceId::DEFAULT));
        views.schema_version = VIEWS_SCHEMA_VERSION - 1;
        std::fs::write(
            dir.path().join("views.json"),
            serde_json::to_vec(&views).unwrap(),
        )
        .unwrap();
        let loaded = store.load_all().unwrap().views;
        assert_eq!(loaded.schema_version, VIEWS_SCHEMA_VERSION);
        assert_eq!(loaded.sets, views.sets);
        assert_eq!(loaded.spaces, views.spaces);
        store.save_views(&loaded).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("views.json")).unwrap()).unwrap();
        assert_eq!(
            written["schema_version"].as_u64(),
            Some(u64::from(VIEWS_SCHEMA_VERSION))
        );
    }

    #[test]
    fn a_v11_views_file_reads_with_no_session_panes() {
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        std::fs::write(
            dir.path().join("views.json"),
            "{\"schema_version\": 11, \"sets\": [], \"spaces\": []}",
        )
        .unwrap();
        let loaded = store.load_all().unwrap().views;
        assert_eq!(loaded.schema_version, VIEWS_SCHEMA_VERSION);
        assert!(loaded.session_panes.is_empty());
        assert_eq!(loaded.session_left_permille, 250);
        assert_eq!(loaded.session_right_permille, 250);
    }

    #[test]
    fn a_v12_views_file_reads_and_a_tickets_pane_saves_only_its_source() {
        use crate::core::{CardPanes, Pane, PaneContent, PinTarget, RecordId, TicketsSource};
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let path = dir.path().join("views.json");
        let mut old = Views::default();
        old.session_panes.push(CardPanes {
            card: PinTarget::Session(RecordId::new()),
            left: Pane {
                open: true,
                content: Some(PaneContent::Items("ops".into())),
                line: None,
            },
            right: Pane::default(),
        });
        let mut old = serde_json::to_value(&old).unwrap();
        old["schema_version"] = 12.into();
        std::fs::write(&path, old.to_string()).unwrap();
        let mut views = store.load_all().unwrap().views;
        assert_eq!(views.schema_version, VIEWS_SCHEMA_VERSION);
        assert_eq!(
            views.session_panes[0].left.content,
            Some(PaneContent::Items("ops".into()))
        );
        let host = uuid::Uuid::from_u128(5);
        views.session_panes.push(CardPanes {
            card: PinTarget::Session(RecordId::new()),
            left: Pane {
                open: true,
                content: Some(PaneContent::Tickets(TicketsSource {
                    host: Some(host),
                    project: "Orchard".into(),
                })),
                line: None,
            },
            right: Pane::default(),
        });
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            written["session_panes"][1]["left"]["content"],
            serde_json::json!({ "tickets": { "host": host, "project": "Orchard" } }),
            "a host and a project, and no ticket"
        );
    }

    #[test]
    fn session_panes_their_bars_and_a_line_round_trip() {
        use crate::core::{
            ActiveDocument, CardPanes, Pane, PaneContent, PinTarget, ProjectId, RecordId,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views {
            session_left_permille: 310,
            session_right_permille: 405,
            ..Views::default()
        };
        views.session_panes.push(CardPanes {
            card: PinTarget::Session(RecordId::new()),
            left: Pane {
                open: true,
                content: Some(PaneContent::Edited),
                line: None,
            },
            right: Pane {
                open: true,
                content: Some(PaneContent::Document(ActiveDocument {
                    project: ProjectId::new(),
                    path: PathBuf::from("/work/src/main.rs"),
                })),
                line: Some(42),
            },
        });
        store.save_views(&views).unwrap();
        assert_eq!(store.load_all().unwrap().views, views);
    }

    /// A build from before the global space would move a global set
    /// into a real space and prune its cards; the version keeps it from
    /// reading, and so from rewriting, views.json. Only views.json:
    /// that build still moves projects out of their spaces (design.md,
    /// "The downgrade is not lossless").
    #[test]
    fn an_older_build_neither_reads_nor_overwrites_views_with_a_global_set() {
        let dir = tempfile::tempdir().unwrap();
        let store = locked_store(dir.path());
        let mut views = Views::default();
        views.spaces.push(crate::core::Space::default_space());
        views.sets.push(set_in(SpaceId::GLOBAL));
        store.save_views(&views).unwrap();
        let path = dir.path().join("views.json");
        let before = std::fs::read(&path).unwrap();
        let older = VIEWS_SCHEMA_VERSION - 1;
        let seen = store.load_views_as(older);
        assert!(seen.sets.is_empty() && seen.spaces.is_empty());
        assert!(store.save_views_as(&seen, older).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn round_trips_a_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("alpha");
        store.save(&ws).unwrap();

        let loaded = store.load_all().unwrap();
        assert_eq!(loaded.workspaces, vec![ws]);
        assert!(loaded.notices.is_empty());
    }

    #[test]
    fn empty_store_loads_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = JsonStore::new(tmp.path().join("missing"));
        assert_eq!(store.load_all().unwrap(), Loaded::default());
    }

    #[test]
    fn writes_are_refused_without_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let store = JsonStore::new(tmp.path().to_path_buf());
        assert_eq!(store.save(&workspace("a")), Err(StoreError::Locked));
        assert_eq!(store.delete(ProjectId::new()), Err(StoreError::Locked));
    }

    #[test]
    fn save_refuses_newer_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let mut ws = workspace("a");
        ws.schema_version = SCHEMA_VERSION + 1;
        assert!(matches!(store.save(&ws), Err(StoreError::Io(_))));
        assert!(!record_path(&store, &ws).exists());
    }

    #[test]
    fn second_save_keeps_previous_in_bak() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let first = workspace("first");
        store.save(&first).unwrap();
        let mut second = first.clone();
        second.project.name = "second".into();
        store.save(&second).unwrap();

        let path = record_path(&store, &first);
        let current = read_record(&path, first.project.id).unwrap();
        let backup = read_record(&JsonStore::backup_path(&path), first.project.id).unwrap();
        assert_eq!(current, second);
        assert_eq!(backup, first);
        assert!(!JsonStore::temp_path(&path).exists());
    }

    #[test]
    fn truncated_file_recovers_from_bak_with_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("a");
        store.save(&ws).unwrap();
        store.save(&ws).unwrap();
        let path = record_path(&store, &ws);
        let full = fs::read(&path).unwrap();
        fs::write(&path, &full[..full.len() / 2]).unwrap();

        let loaded = store.load_all().unwrap();
        assert_eq!(loaded.workspaces, vec![ws]);
        assert_eq!(loaded.notices.len(), 1);
        assert!(matches!(
            &loaded.notices[0],
            StoreError::Corrupt { path: p, recovered: true, .. } if *p == path
        ));
        // Recovery is read-only: the damaged file is left for the user.
        assert_eq!(fs::read(&path).unwrap().len(), full.len() / 2);
    }

    #[test]
    fn corrupt_file_and_bak_are_skipped_with_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("a");
        store.save(&ws).unwrap();
        store.save(&ws).unwrap();
        let path = record_path(&store, &ws);
        fs::write(&path, b"{").unwrap();
        fs::write(JsonStore::backup_path(&path), b"").unwrap();

        let loaded = store.load_all().unwrap();
        assert!(loaded.workspaces.is_empty());
        assert_eq!(loaded.notices.len(), 1);
        assert!(matches!(
            &loaded.notices[0],
            StoreError::Corrupt {
                recovered: false,
                ..
            }
        ));
        assert!(path.exists(), "load never deletes");
    }

    #[test]
    fn newer_schema_version_is_corrupt_not_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("a");
        store.save(&ws).unwrap();
        let path = record_path(&store, &ws);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["schema_version"] = serde_json::json!(99);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let loaded = store.load_all().unwrap();
        assert!(loaded.workspaces.is_empty());
        assert!(matches!(
            &loaded.notices[0],
            StoreError::Corrupt { recovered: false, detail, .. } if detail.contains("99")
        ));
    }

    #[test]
    fn id_mismatch_is_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("a");
        store.save(&ws).unwrap();
        let other = store.record_path(ProjectId::new());
        fs::copy(record_path(&store, &ws), &other).unwrap();

        let loaded = store.load_all().unwrap();
        assert_eq!(loaded.workspaces, vec![ws]);
        assert_eq!(loaded.notices.len(), 1);
        assert!(matches!(
            &loaded.notices[0],
            StoreError::Corrupt { path: p, recovered: false, .. } if *p == other
        ));
    }

    /// A spawned child shares the open lock file until its exec; the drop
    /// must release the lock anyway.
    #[test]
    fn drop_releases_the_lock_while_a_duplicate_is_open() {
        let tmp = tempfile::tempdir().unwrap();
        let first = locked_store(tmp.path());
        let duplicate = first.lock.as_ref().unwrap().try_clone().unwrap();
        drop(first);
        let mut second = JsonStore::new(tmp.path().to_path_buf());
        assert_eq!(second.lock(), Ok(true));
        drop(duplicate);
    }

    #[test]
    fn lock_is_exclusive_across_stores() {
        let tmp = tempfile::tempdir().unwrap();
        let first = locked_store(tmp.path());
        let mut second = JsonStore::new(tmp.path().to_path_buf());
        assert_eq!(second.lock(), Ok(false));
        assert_eq!(second.save(&workspace("a")), Err(StoreError::Locked));

        drop(first);
        assert_eq!(second.lock(), Ok(true));
        assert_eq!(second.lock(), Ok(true), "locking again is a no-op");
        let mut third = JsonStore::new(tmp.path().to_path_buf());
        assert_eq!(third.lock(), Ok(false));
    }

    #[test]
    fn delete_removes_file_and_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("a");
        store.save(&ws).unwrap();
        store.save(&ws).unwrap();
        let path = record_path(&store, &ws);
        assert!(JsonStore::backup_path(&path).exists());

        store.delete(ws.project.id).unwrap();
        assert!(!path.exists());
        assert!(!JsonStore::backup_path(&path).exists());
        assert!(store.load_all().unwrap().workspaces.is_empty());
        store.delete(ws.project.id).unwrap();
    }

    #[test]
    fn stale_tmp_is_ignored_and_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("a");
        let path = record_path(&store, &ws);
        ensure_dir(&store.projects_dir()).unwrap();
        fs::write(JsonStore::temp_path(&path), b"half-written garbage").unwrap();

        assert_eq!(store.load_all().unwrap(), Loaded::default());
        store.save(&ws).unwrap();
        assert!(!JsonStore::temp_path(&path).exists());
        assert_eq!(store.load_all().unwrap().workspaces, vec![ws]);
    }

    #[test]
    fn written_file_declares_schema_version() {
        let tmp = tempfile::tempdir().unwrap();
        let store = locked_store(tmp.path());
        let ws = workspace("a");
        store.save(&ws).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(record_path(&store, &ws)).unwrap()).unwrap();
        assert_eq!(value["schema_version"], serde_json::json!(SCHEMA_VERSION));
    }

    #[cfg(unix)]
    #[test]
    fn files_and_dirs_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("nested").join("Switchboard");
        let store = locked_store(&dir);
        let ws = workspace("a");
        store.save(&ws).unwrap();
        store.save(&ws).unwrap();

        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&store.projects_dir()), 0o700);
        assert_eq!(mode(&store.lock_path()), 0o600);
        let path = record_path(&store, &ws);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&JsonStore::backup_path(&path)), 0o600);
    }

    #[test]
    fn default_dir_ends_with_app_name() {
        // macOS keeps the case; the XDG layout on Linux lowercases it.
        let dir = JsonStore::default_dir().unwrap();
        let leaf = dir.file_name().unwrap().to_string_lossy().to_lowercase();
        assert_eq!(leaf, "switchboard", "{}", dir.display());
    }

    #[test]
    fn v1_records_load_without_a_reason_and_newer_are_refused() {
        let mut w = workspace("v1");
        w.schema_version = 1;
        let mut value = serde_json::to_value(&w).unwrap();
        for s in value["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("activity_reason");
        }
        for s in value["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("source");
            s.as_object_mut().unwrap().remove("approved_hash");
        }
        let loaded = migrate(value.clone()).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.activity_reason.is_none()));
        assert!(loaded.sessions.iter().all(|s| s.source.is_none()));

        value["schema_version"] = serde_json::json!(u64::from(SCHEMA_VERSION) + 1);
        assert!(migrate(value).unwrap_err().contains("newer"));
    }

    #[test]
    fn v15_records_read_with_nothing_pending_at_stop() {
        let mut w = workspace("v15");
        w.schema_version = 15;
        let mut value = serde_json::to_value(&w).unwrap();
        assert!(!value["sessions"].as_array().unwrap().is_empty());
        for s in value["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("pending_at_stop");
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.pending_at_stop.is_none()));
    }

    #[test]
    fn v16_records_read_with_no_prompt_time() {
        let mut w = workspace("v16");
        w.schema_version = 16;
        let mut value = serde_json::to_value(&w).unwrap();
        assert!(!value["sessions"].as_array().unwrap().is_empty());
        for s in value["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("last_prompt_at");
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.last_prompt_at.is_none()));
    }

    #[test]
    fn v17_records_read_as_not_standing_and_a_standing_record_round_trips() {
        let mut w = workspace("v17");
        w.schema_version = 17;
        let mut value = serde_json::to_value(&w).unwrap();
        assert!(!value["sessions"].as_array().unwrap().is_empty());
        for s in value["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("standing");
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.standing.is_none()));

        let mut w = workspace("standing");
        w.sessions[0].standing = Some(crate::core::Standing {
            seed_hash: Some("abc".into()),
            restart_count: 3,
            handoff_at: Some(w.sessions[0].created + Duration::from_mins(2)),
            brief_pending: true,
            ..Default::default()
        });
        let loaded = migrate(serde_json::to_value(&w).unwrap()).unwrap();
        assert_eq!(loaded, w);
    }

    #[test]
    fn v18_records_read_with_nothing_replaced_and_a_replaced_id_round_trips() {
        let mut w = workspace("v18");
        w.schema_version = 18;
        let mut value = serde_json::to_value(&w).unwrap();
        assert!(!value["sessions"].as_array().unwrap().is_empty());
        for s in value["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("replaced");
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.replaced.is_empty()));

        let mut w = workspace("replaced");
        w.sessions[0].replaced = vec![uuid::Uuid::new_v4()];
        let loaded = migrate(serde_json::to_value(&w).unwrap()).unwrap();
        assert_eq!(loaded, w);
    }

    #[test]
    fn v20_records_and_runs_read_unmarked_and_both_marks_round_trip() {
        use crate::core::DispatchRole;
        let mut w = workspace("v20");
        w.schema_version = 20;
        w.workflows.push(crate::core::WorkflowRun {
            id: crate::core::WorkflowId::new(),
            project: w.project.id,
            definition: crate::core::BUILTIN_WORKFLOW.into(),
            source: w.sessions[0].id,
            plan: PathBuf::from("/tmp/proj/plan.md"),
            planner: None,
            reviewer: w.sessions[0].id,
            rounds: Vec::new(),
            state: crate::core::RunState::AwaitingFeedback,
            cap: 4,
            cleaned: false,
            created: w.project.created,
            updated: w.project.created,
            op: None,
            dispatch_role: None,
            owner_notes: None,
        });
        let mut value = serde_json::to_value(&w).unwrap();
        for s in value["sessions"].as_array_mut().unwrap() {
            assert!(s.as_object_mut().unwrap().remove("dispatch_role").is_some());
        }
        let run = value["workflows"][0].as_object_mut().unwrap();
        assert!(run.remove("dispatch_role").is_some());
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.dispatch_role.is_none()));
        assert_eq!(loaded.workflows[0].dispatch_role, None);

        let mut w = loaded;
        w.sessions[0].dispatch_role = Some(DispatchRole::Unattended);
        w.sessions[1].dispatch_role = Some(DispatchRole::Attended);
        w.workflows[0].dispatch_role = Some(DispatchRole::Unattended);
        let value = serde_json::to_value(&w).unwrap();
        assert_eq!(value["sessions"][0]["dispatch_role"], "unattended");
        assert_eq!(migrate(value).unwrap(), w);
    }

    #[test]
    fn v21_runs_read_without_owner_notes_and_the_notes_round_trip() {
        let mut w = workspace("v21");
        w.schema_version = 21;
        w.workflows.push(crate::core::WorkflowRun {
            id: crate::core::WorkflowId::new(),
            project: w.project.id,
            definition: crate::core::BUILTIN_WORKFLOW.into(),
            source: w.sessions[0].id,
            plan: PathBuf::from("/tmp/proj/plan.md"),
            planner: None,
            reviewer: w.sessions[0].id,
            rounds: Vec::new(),
            state: crate::core::RunState::AwaitingFeedback,
            cap: 2,
            cleaned: false,
            created: w.project.created,
            updated: w.project.created,
            op: None,
            dispatch_role: None,
            owner_notes: None,
        });
        let value = serde_json::to_value(&w).unwrap();
        assert!(value["workflows"][0].get("owner_notes").is_none());
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert_eq!(loaded.workflows[0].owner_notes, None);

        let mut w = loaded;
        w.workflows[0].owner_notes = Some(crate::core::OwnerNotes {
            first: "N1".into(),
            round: "N1 again".into(),
        });
        assert_eq!(migrate(serde_json::to_value(&w).unwrap()).unwrap(), w);
    }

    #[test]
    fn v8_records_read_with_no_operation_and_nothing_waiting() {
        let mut w = workspace("v8");
        w.schema_version = 8;
        let mut value = serde_json::to_value(&w).unwrap();
        value["project"].as_object_mut().unwrap().remove("op");
        for s in value["sessions"].as_array_mut().unwrap() {
            let s = s.as_object_mut().unwrap();
            for field in ["op", "waiting_on", "pending_launch", "last_stop_at"] {
                s.remove(field);
            }
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.project.op.is_none());
        assert!(loaded.sessions.iter().all(|s| {
            s.op.is_none()
                && s.waiting_on.is_none()
                && !s.pending_launch
                && s.last_stop_at.is_none()
        }));
    }

    #[test]
    fn v9_records_read_with_no_launcher_environment() {
        let mut w = workspace("v9");
        w.schema_version = 9;
        let mut value = serde_json::to_value(&w).unwrap();
        assert!(!value["sessions"].as_array().unwrap().is_empty());
        for s in value["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("env");
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.env.is_empty()));
    }

    #[test]
    fn v10_runs_read_with_no_asked_times() {
        let mut w = workspace("v10");
        w.schema_version = 10;
        let (feedback, response) = crate::core::round_paths(Path::new("/tmp/proj/plan.md"), 1);
        w.workflows.push(crate::core::WorkflowRun {
            id: crate::core::WorkflowId::new(),
            project: w.project.id,
            definition: crate::core::BUILTIN_WORKFLOW.into(),
            source: w.sessions[0].id,
            plan: PathBuf::from("/tmp/proj/plan.md"),
            planner: None,
            reviewer: w.sessions[0].id,
            rounds: vec![crate::core::Round {
                n: 1,
                feedback,
                response,
                verdict: None,
                user_feedback: None,
                responded: false,
                snapshot: false,
                feedback_asked: None,
                response_asked: None,
                objection: false,
            }],
            state: crate::core::RunState::AwaitingFeedback,
            cap: 4,
            cleaned: false,
            created: w.project.created,
            updated: w.project.created,
            op: None,
            dispatch_role: None,
            owner_notes: None,
        });
        let mut value = serde_json::to_value(&w).unwrap();
        for r in value["workflows"][0]["rounds"].as_array_mut().unwrap() {
            let r = r.as_object_mut().unwrap();
            assert!(r.remove("feedback_asked").is_some());
            assert!(r.remove("response_asked").is_some());
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        let round = &loaded.workflows[0].rounds[0];
        assert_eq!((round.feedback_asked, round.response_asked), (None, None));
    }

    #[test]
    fn v12_rounds_read_as_no_objection() {
        let mut w = workspace("v12");
        w.schema_version = 12;
        let (feedback, response) = crate::core::round_paths(Path::new("/tmp/proj/plan.md"), 1);
        w.workflows.push(crate::core::WorkflowRun {
            id: crate::core::WorkflowId::new(),
            project: w.project.id,
            definition: crate::core::BUILTIN_WORKFLOW.into(),
            source: w.sessions[0].id,
            plan: PathBuf::from("/tmp/proj/plan.md"),
            planner: None,
            reviewer: w.sessions[0].id,
            rounds: vec![crate::core::Round {
                n: 1,
                feedback,
                response,
                verdict: Some(crate::core::Verdict::Changes),
                user_feedback: Some("mine".into()),
                responded: true,
                snapshot: false,
                feedback_asked: None,
                response_asked: None,
                objection: false,
            }],
            state: crate::core::RunState::Converged,
            cap: 4,
            cleaned: false,
            created: w.project.created,
            updated: w.project.created,
            op: None,
            dispatch_role: None,
            owner_notes: None,
        });
        let mut value = serde_json::to_value(&w).unwrap();
        let round = value["workflows"][0]["rounds"][0].as_object_mut().unwrap();
        assert!(round.remove("objection").is_some());
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(!loaded.workflows[0].rounds[0].objection);
    }

    #[test]
    fn v11_records_read_with_no_environment_sets_and_no_token() {
        let mut w = workspace("v11");
        w.schema_version = 11;
        let mut value = serde_json::to_value(&w).unwrap();
        assert!(
            value["project"]
                .as_object_mut()
                .unwrap()
                .remove("env_sets")
                .is_some()
        );
        for s in value["sessions"].as_array_mut().unwrap() {
            let s = s.as_object_mut().unwrap();
            assert!(s.remove("env_sets").is_some());
            assert!(s.remove("token_hash").is_some());
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.project.env_sets.is_empty());
        assert!(
            loaded
                .sessions
                .iter()
                .all(|s| s.env_sets.is_empty() && s.token_hash.is_none())
        );
    }

    #[test]
    fn v13_records_read_with_no_ask() {
        let mut w = workspace("v13");
        w.schema_version = 13;
        let mut value = serde_json::to_value(&w).unwrap();
        for s in value["sessions"].as_array_mut().unwrap() {
            assert!(s.as_object_mut().unwrap().remove("asking").is_some());
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(loaded.sessions.iter().all(|s| s.asking.is_none()));
    }

    #[test]
    fn v14_asks_read_as_notes_with_no_answer() {
        let mut w = workspace("v14");
        w.schema_version = 14;
        let mut value = serde_json::to_value(&w).unwrap();
        let at = serde_json::to_value(SystemTime::UNIX_EPOCH).unwrap();
        for s in value["sessions"].as_array_mut().unwrap() {
            s["asking"] = serde_json::json!({ "message": "which?", "at": at });
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(!loaded.sessions.is_empty());
        for s in &loaded.sessions {
            let ask = s.asking.as_ref().unwrap();
            assert_eq!(ask.message, "which?");
            assert_eq!(ask.kind, AskKind::Note);
            assert_eq!(ask.answer, None);
        }
    }

    #[test]
    fn v18_standing_reads_with_no_silent_run() {
        let mut w = workspace("v18");
        w.schema_version = 18;
        for s in &mut w.sessions {
            s.standing = Some(crate::core::model::Standing::default());
        }
        let mut value = serde_json::to_value(&w).unwrap();
        for s in value["sessions"].as_array_mut().unwrap() {
            let standing = s["standing"].as_object_mut().unwrap();
            assert!(standing.remove("silent").is_some());
            assert!(standing.remove("replied_at").is_some());
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(!loaded.sessions.is_empty());
        for s in &loaded.sessions {
            let standing = s.standing.as_ref().unwrap();
            assert_eq!(standing.silent, None);
            assert_eq!(standing.replied_at, None);
        }
    }

    #[test]
    fn v20_silent_run_round_trips() {
        let mut w = workspace("v20");
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(7);
        for s in &mut w.sessions {
            s.standing = Some(crate::core::model::Standing {
                silent: Some(crate::core::model::SilentRun {
                    count: 3,
                    last: Some(at),
                }),
                replied_at: Some(at),
                ..Default::default()
            });
        }
        let value = serde_json::to_value(&w).unwrap();
        assert_eq!(value["schema_version"], serde_json::json!(SCHEMA_VERSION));
        let loaded = migrate(value).unwrap();
        assert!(!loaded.sessions.is_empty());
        for s in &loaded.sessions {
            let standing = s.standing.as_ref().unwrap();
            assert_eq!(standing.silent.as_ref().unwrap().count, 3);
            assert_eq!(standing.replied_at, Some(at));
        }
    }

    #[test]
    fn v22_standing_reads_without_remote_control_and_both_marks_round_trip() {
        let mut w = workspace("v22");
        w.schema_version = 22;
        for s in &mut w.sessions {
            s.standing = Some(crate::core::model::Standing::default());
        }
        let mut value = serde_json::to_value(&w).unwrap();
        for s in value["sessions"].as_array_mut().unwrap() {
            let standing = s["standing"].as_object_mut().unwrap();
            assert!(standing.remove("remote_control").is_some());
            assert!(standing.remove("remote_control_launched").is_some());
        }
        let loaded = migrate(value).unwrap();
        assert_eq!(loaded.schema_version, SCHEMA_VERSION);
        assert!(!loaded.sessions.is_empty());
        for s in &loaded.sessions {
            let standing = s.standing.as_ref().unwrap();
            assert!(!standing.remote_control);
            assert!(!standing.remote_control_launched);
        }

        let mut w = workspace("remote");
        w.sessions[0].standing = Some(crate::core::model::Standing {
            remote_control: true,
            remote_control_launched: true,
            ..Default::default()
        });
        let loaded = migrate(serde_json::to_value(&w).unwrap()).unwrap();
        assert_eq!(loaded, w);
    }
}
