//! `scripts/clean-test-sockets.sh`, which removes stale `switchboard-test*`
//! sockets from tmux's default directory. Every run sets `TMUX_TMPDIR` on
//! the script's process to a temp folder, so the real directory is never
//! read.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use switchboard::adapters::tmux::TmuxHost;
use switchboard::ports::host::{HostId, ProcessHost, SpawnSpec};

/// `<tmp>/tmux-<uid>`, the directory the script reads under `TMUX_TMPDIR`.
fn tmux_dir(tmp: &Path) -> PathBuf {
    tmp.join(format!("tmux-{}", rustix::process::getuid().as_raw()))
}

fn run_script(tmp: &Path) -> Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/clean-test-sockets.sh");
    let out = Command::new("sh")
        .arg(script)
        .env("TMUX_TMPDIR", tmp)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "clean-test-sockets.sh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// A socket file with nothing listening: bound, then dropped.
fn stale_socket(path: &Path) {
    drop(UnixListener::bind(path).expect("bind a stale socket"));
    assert!(path.exists());
}

/// A live tmux server whose drop kills it, even when the test panics.
struct Live(TmuxHost);

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.0.kill_server();
    }
}

#[test]
fn removes_only_stale_test_sockets() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmux_dir(tmp.path());
    std::fs::create_dir(&dir).unwrap();
    // Bound before asking whether tmux is usable, so an over-long path
    // fails here instead of taking the skip below.
    let stale = dir.join("switchboard-test-x");
    stale_socket(&stale);
    let app = dir.join("switchboard");
    stale_socket(&app);
    let plain = dir.join("switchboard-test-f");
    std::fs::write(&plain, "not a socket").unwrap();

    let live_path = dir.join("switchboard-test-l");
    let live = Live(TmuxHost::new(&live_path.to_string_lossy(), None));
    if let Err(e) = live.0.probe() {
        eprintln!("skipping clean-sockets test: {e}");
        return;
    }
    if let Err(e) = live.0.smoke_test() {
        eprintln!("skipping clean-sockets test: cannot start a session here: {e}");
        return;
    }
    let id = HostId("held".into());
    live.0
        .spawn(&SpawnSpec {
            id: id.clone(),
            cwd: std::env::temp_dir(),
            command: Some(vec!["sleep".into(), "60".into()]),
            env: Vec::new(),
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        })
        .expect("start a session on the live server");

    let out = run_script(tmp.path());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("removed 1 "), "{stdout}");
    assert!(stdout.contains("kept 1,"), "{stdout}");

    assert!(!stale.exists(), "the stale test socket stayed");
    assert!(live_path.exists(), "the live server's socket went");
    assert!(
        live.0.list().unwrap().iter().any(|h| h.id == id),
        "the live server stopped answering"
    );
    assert!(app.exists(), "the app's socket name was touched");
    assert!(plain.exists(), "a regular file was removed");
}

#[test]
fn no_tmux_directory_is_nothing_to_do() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_script(tmp.path());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("nothing to clean"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}
