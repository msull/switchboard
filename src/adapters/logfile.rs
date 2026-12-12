//! The host's log file. An app started from Finder, the Dock or a login
//! item has stderr on `/dev/null`, so every line the stderr logger
//! prints is also appended to a file: `~/Library/Logs/Switchboard/` for
//! the installed app, where Console finds it, or the data directory for
//! a test or dev instance.
//!
//! The file takes exactly what stderr takes (the same `RUST_LOG`
//! filter). It is capped at `CAP` bytes with one backup, so it never
//! holds more than twice that.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// The most bytes one file holds before it is moved to the backup.
pub const CAP: u64 = 10_000_000;

/// The most bytes of one line kept in the file; the rest is cut.
pub const LINE_CAP: usize = 64 * 1024;

/// The file's name, in either location.
pub const FILE_NAME: &str = "Switchboard.log";

/// Where the log goes, or `None` when there is no home to put it in.
///
/// `log_file` (`SWITCHBOARD_LOG_FILE`) wins when it is not empty.
/// Otherwise `data_dir` (`SWITCHBOARD_DATA_DIR`) decides: unset is the
/// installed app; a directory other than `default_dir` is a test
/// instance and logs beside its data. The default directory is the
/// installed app only when the binary is `bundled`: every pane carries
/// the variable, so a bare `cargo run` from one has it set to the
/// default too, and must not write into the installed app's log.
#[must_use]
pub fn choose(
    log_file: Option<OsString>,
    data_dir: Option<PathBuf>,
    default_dir: Option<&Path>,
    home: Option<&Path>,
    bundled: bool,
) -> Option<PathBuf> {
    if let Some(file) = log_file.filter(|f| !f.is_empty()) {
        return Some(PathBuf::from(file));
    }
    let installed = || home.map(|h| h.join("Library/Logs/Switchboard").join(FILE_NAME));
    match data_dir {
        None => installed(),
        // `Path` equality compares components, so a trailing slash on
        // the variable still matches.
        Some(dir) if bundled && default_dir == Some(dir.as_path()) => installed(),
        Some(dir) => Some(dir.join(FILE_NAME)),
    }
}

/// `Switchboard.log` becomes `Switchboard.1.log`; a name without an
/// extension gets `.1` on the end.
#[must_use]
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_stem().map(OsString::from).unwrap_or_default();
    name.push(".1");
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    path.with_file_name(name)
}

/// A log file that is moved to its backup once a line would take it past
/// its cap, and reopened when someone else moved or deleted it.
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    cap: u64,
    file: File,
}

impl RotatingFile {
    /// Opens (creating it and its directory) the file at `path` for
    /// appending, owner-only.
    pub fn open(path: PathBuf, cap: u64) -> io::Result<Self> {
        let file = open_append(&path)?;
        Ok(Self { path, cap, file })
    }

    /// The file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `line` and a newline. A line is cut to `LINE_CAP` bytes
    /// (and to the cap) on a character boundary. A failure drops this
    /// line from the file only; it is never reported through `log`, which
    /// would call back in here.
    pub fn write_line(&mut self, line: &str) {
        let max = usize::try_from(self.cap.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .min(LINE_CAP);
        let mut text = cut(line, max).to_owned();
        text.push('\n');
        let _ = self.write(text.as_bytes());
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        // Another instance may have rotated the file, or the user deleted
        // it; the open handle would then write to a file nobody reads.
        let len = match fs::metadata(&self.path) {
            Ok(meta) if same_file(&meta, &self.file.metadata()?) => meta.len(),
            _ => {
                self.file = open_append(&self.path)?;
                self.file.metadata()?.len()
            }
        };
        let add = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if len > 0 && len.saturating_add(add) > self.cap {
            fs::rename(&self.path, backup_path(&self.path))?;
            self.file = open_append(&self.path)?;
        }
        self.file.write_all(bytes)
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    true
}

/// The longest prefix of `s` of at most `max` bytes that ends on a
/// character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// One file line: `[<UTC>Z LEVEL target] message`.
fn line(record: &log::Record<'_>) -> String {
    format!(
        "[{} {} {}] {}",
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        record.level(),
        record.target(),
        record.args()
    )
}

/// The process's logger: stderr as before, and the same lines in the
/// file. `log` keeps it as a trait object for the whole process, and
/// calls it from any thread through `&self`, so the file sits behind a
/// `Mutex`.
pub struct Tee {
    inner: env_logger::Logger,
    file: Mutex<RotatingFile>,
}

impl Tee {
    /// Tees what `inner`'s filter takes into `file` as well.
    #[must_use]
    pub fn new(inner: env_logger::Logger, file: RotatingFile) -> Self {
        Self {
            inner,
            file: Mutex::new(file),
        }
    }
}

impl log::Log for Tee {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        // `env_logger` filters inside its own `log`; the file must be
        // told the same answer.
        if !self.inner.matches(record) {
            return;
        }
        self.inner.log(record);
        // Not `sync::lock_recover`: it logs, and would come back here.
        self.file
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_line(&line(record));
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// The stderr logger as it always was: `RUST_LOG`, else
/// `switchboard=info`.
fn stderr_logger() -> env_logger::Logger {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("switchboard=info"))
        .build()
}

/// Installs the process's logger, once, from `main`. Returns the log
/// file's path when it opened; without it the app logs to stderr only.
pub fn install() -> Option<PathBuf> {
    let inner = stderr_logger();
    let max = inner.filter();
    let home = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
    let default_dir = super::store::JsonStore::default_dir().ok();
    let path = choose(
        std::env::var_os("SWITCHBOARD_LOG_FILE"),
        std::env::var_os("SWITCHBOARD_DATA_DIR").map(PathBuf::from),
        default_dir.as_deref(),
        home.as_deref(),
        super::updates::running_bundle().is_ok(),
    );
    let opened = path.map(|p| RotatingFile::open(p.clone(), CAP).map_err(|e| (p, e)));
    let (logger, kept, refusal): (Box<dyn log::Log>, _, _) = match opened {
        Some(Ok(file)) => {
            let path = file.path().to_path_buf();
            (Box::new(Tee::new(inner, file)), Some(path), None)
        }
        Some(Err((p, e))) => (
            Box::new(inner),
            None,
            Some(format!(
                "log file {}: {e}; logging to stderr only",
                p.display()
            )),
        ),
        None => (
            Box::new(inner),
            None,
            Some("log file: no home directory; logging to stderr only".to_owned()),
        ),
    };
    if log::set_boxed_logger(logger).is_err() {
        eprintln!("switchboard: a logger was already installed");
        return None;
    }
    log::set_max_level(max);
    if let Some(refusal) = refusal {
        log::warn!("{refusal}");
    }
    log::info!(
        "switchboard {} started (pid {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Log as _;

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn the_variable_wins_then_the_data_dir_decides() {
        let home = Path::new("/h");
        let default = Path::new("/h/Library/Application Support/Switchboard");
        let installed = PathBuf::from("/h/Library/Logs/Switchboard/Switchboard.log");
        let pick = |file: Option<&str>, dir: Option<&str>, bundled| {
            choose(
                file.map(OsString::from),
                dir.map(PathBuf::from),
                Some(default),
                Some(home),
                bundled,
            )
        };
        assert_eq!(
            pick(Some("/x/my.log"), Some("/t"), true),
            Some(PathBuf::from("/x/my.log"))
        );
        // Empty is unset.
        assert_eq!(pick(Some(""), None, true), Some(installed.clone()));
        for bundled in [true, false] {
            assert_eq!(pick(None, None, bundled), Some(installed.clone()));
            assert_eq!(
                pick(None, Some("/t/sb"), bundled),
                Some(PathBuf::from("/t/sb/Switchboard.log"))
            );
        }
        let default_str = default.to_str().unwrap();
        let slashed = format!("{default_str}/");
        for dir in [default_str, slashed.as_str()] {
            assert_eq!(
                pick(None, Some(dir), true),
                Some(installed.clone()),
                "{dir}"
            );
            assert_eq!(
                pick(None, Some(dir), false),
                Some(default.join("Switchboard.log")),
                "{dir}"
            );
        }
        assert_eq!(choose(None, None, Some(default), None, true), None);
    }

    #[test]
    fn the_backup_takes_one_before_the_extension() {
        assert_eq!(
            backup_path(Path::new("/a/Switchboard.log")),
            PathBuf::from("/a/Switchboard.1.log")
        );
        assert_eq!(
            backup_path(Path::new("/a/plain")),
            PathBuf::from("/a/plain.1")
        );
    }

    #[test]
    fn the_file_rotates_to_one_backup_within_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/er/Switchboard.log");
        let mut file = RotatingFile::open(path.clone(), 100).unwrap();
        for n in 0..40 {
            file.write_line(&format!("line {n:04} of the rotation test"));
        }
        let backup = dir.path().join("deep/er/Switchboard.1.log");
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        for p in [&path, &backup] {
            let len = fs::metadata(p).unwrap().len();
            assert!(len > 0 && len <= 100, "{} is {len}", p.display());
        }
        assert!(read(&path).contains("line 0039"));
    }

    #[test]
    fn a_long_line_is_cut_on_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Switchboard.log");
        let mut file = RotatingFile::open(path.clone(), 100).unwrap();
        file.write_line(&"é".repeat(200));
        let text = read(&path);
        assert!(text.len() <= 100, "{}", text.len());
        assert!(text.ends_with("é\n"));
        assert_eq!(cut(&"x".repeat(LINE_CAP + 10), LINE_CAP).len(), LINE_CAP);
    }

    #[test]
    fn a_deleted_file_or_directory_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/Switchboard.log");
        let mut file = RotatingFile::open(path.clone(), 1000).unwrap();
        file.write_line("before");
        fs::remove_file(&path).unwrap();
        file.write_line("after");
        assert_eq!(read(&path), "after\n");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
        file.write_line("again");
        assert_eq!(read(&path), "again\n");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Switchboard.log");
        RotatingFile::open(path.clone(), 1000).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_path_that_cannot_be_opened_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("a-file");
        fs::write(&blocker, "").unwrap();
        assert!(RotatingFile::open(blocker.join("Switchboard.log"), 1000).is_err());
        assert!(RotatingFile::open(dir.path().to_path_buf(), 1000).is_err());
    }

    #[test]
    fn the_tee_writes_what_the_filter_takes_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Switchboard.log");
        let inner = env_logger::Builder::new()
            .parse_filters("switchboard=info")
            .is_test(true)
            .build();
        let tee = Tee::new(inner, RotatingFile::open(path.clone(), 10_000).unwrap());
        let refused = format_args!("kept out");
        tee.log(
            &log::Record::builder()
                .args(refused)
                .level(log::Level::Debug)
                .target("switchboard::app")
                .build(),
        );
        let other = format_args!("not ours");
        tee.log(
            &log::Record::builder()
                .args(other)
                .level(log::Level::Warn)
                .target("wgpu_core")
                .build(),
        );
        let taken = format_args!("kept in");
        tee.log(
            &log::Record::builder()
                .args(taken)
                .level(log::Level::Info)
                .target("switchboard::app")
                .build(),
        );
        let text = read(&path);
        assert!(!text.contains("kept out"), "{text}");
        assert!(!text.contains("not ours"), "{text}");
        assert!(text.contains("Z INFO switchboard::app] kept in"), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
    }
}
