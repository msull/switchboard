//! The real `logfile::install()`, which can run once per process, so
//! each case re-runs this test binary on `child_installs_the_logger`
//! with a fake `HOME`. Nothing here touches the real `~/Library/Logs`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Set only in the child, which installs the logger and exits.
const CHILD: &str = "SWITCHBOARD_LOGFILE_TEST_CHILD";

#[test]
fn child_installs_the_logger() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let path = switchboard::adapters::logfile::install();
    println!("log file: {path:?}");
}

/// Runs the child with `home` as `HOME` and `data_dir`, if any, as
/// `SWITCHBOARD_DATA_DIR`. A suite run from a pane inherits that
/// variable, so every setting the choice reads is cleared first.
fn run_child(home: &Path, data_dir: Option<&Path>) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["child_installs_the_logger", "--exact", "--nocapture"])
        .env(CHILD, "1")
        .env("HOME", home)
        .env_remove("RUST_LOG")
        .env_remove("SWITCHBOARD_LOG_FILE")
        .env_remove("SWITCHBOARD_DATA_DIR")
        .env_remove("XDG_DATA_HOME");
    if let Some(dir) = data_dir {
        cmd.env("SWITCHBOARD_DATA_DIR", dir);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn start_line_in(path: &Path) {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let start = format!("switchboard {} started (pid ", env!("CARGO_PKG_VERSION"));
    assert!(text.contains(&start), "{text}");
    assert!(
        text.contains(" INFO switchboard::adapters::logfile] "),
        "{text}"
    );
}

/// `JsonStore::default_dir()` under `home`, as `directories` lays it out.
fn default_data_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Switchboard")
    } else {
        home.join(".local/share/switchboard")
    }
}

#[test]
fn without_a_data_dir_the_log_is_under_library_logs() {
    let home = tempfile::tempdir().unwrap();
    run_child(home.path(), None);
    start_line_in(&home.path().join("Library/Logs/Switchboard/Switchboard.log"));
}

#[test]
fn a_test_data_dir_keeps_its_own_log() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("sb-data");
    run_child(home.path(), Some(&data));
    start_line_in(&data.join("Switchboard.log"));
    assert!(!home.path().join("Library/Logs").exists());
}

#[test]
fn a_bare_binary_on_the_default_data_dir_keeps_its_own_log() {
    let home = tempfile::tempdir().unwrap();
    let data = default_data_dir(home.path());
    run_child(home.path(), Some(&data));
    start_line_in(&data.join("Switchboard.log"));
    assert!(!home.path().join("Library/Logs").exists());
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The suite never runs `main`, so it never writes a real log file; the
/// sink must stay installed from `main` alone to keep it that way.
#[test]
fn only_main_installs_the_log_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut src = Vec::new();
    rust_files(&root.join("src"), &mut src);
    let callers: Vec<_> = src
        .iter()
        .filter(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .contains("logfile::install(")
        })
        .map(|p| p.strip_prefix(root).unwrap().to_path_buf())
        .collect();
    assert_eq!(callers, vec![PathBuf::from("src/main.rs")]);

    let mut tests = Vec::new();
    rust_files(&root.join("tests"), &mut tests);
    let bin = concat!("CARGO_BIN_EXE_", "switchboard\"");
    for p in tests {
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains(bin), "{} runs the app", p.display());
    }
}
