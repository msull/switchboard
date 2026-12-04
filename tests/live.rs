//! Tests that run the real agents and Ghostty. All `#[ignore]`d; each
//! costs a few cents or opens a window. Run one with
//!
//! ```sh
//! cargo test --locked --test live -- --ignored claude_live --nocapture
//! cargo test --locked --test live -- --ignored codex_live --nocapture
//! cargo test --locked --test live -- --ignored ghostty_live --nocapture
//! cargo test --locked --test live -- --ignored owner_message_live --nocapture
//! cargo test --locked --test live -- --ignored item_helper_live --nocapture
//! ```
//!
//! `item_helper_live` starts an interactive haiku session in a tmux pane
//! on a private `switchboard-test-*` socket, in a throwaway directory
//! under the already trusted `$HOME/code_repos`, with the flags a standing
//! launch carries (`--allowedTools "Bash(<abs>/switchboard-item:*)"`), and
//! a first prompt asking it to run a stub `switchboard-item` as a plain
//! command. It asserts the stub ran and the pane shows no permission
//! prompt: what the `-p` spike `20261204-0135-item-helper-allow` could not
//! measure for an interactive pane.
//!
//! `owner_message_live` sends one owner-channel message, headed as
//! Dispatch types it into a supervisor's pane, to a one-turn haiku
//! session, and asserts the transcript holds it as one user turn that
//! the port's `ask_reply` finds and reads as answered. It checks the
//! header and the reply read on the Claude Code version installed; the
//! pane's between-turns typing is the delivery tests' fake's.
//!
//! `claude_live` runs, from a temp cwd with a temp data dir:
//!
//! ```sh
//! SWITCHBOARD_RECORD_ID=<uuid> SWITCHBOARD_DATA_DIR=<tmp> \
//!   claude -p "reply with pong" --max-turns 1 --model haiku \
//!   --session-id <uuid> --settings <tmp>/claude-hooks.json
//! ```
//!
//! and asserts the hook log carries `SessionStart`, `PromptSubmitted`,
//! `Stopped`, `SessionEnded` with the record and session ids, and that
//! the computed transcript path is the one Claude actually wrote.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use switchboard::adapters::agents::Agents;
use switchboard::adapters::ghostty::MacOpener;
use switchboard::adapters::hooks::{HookLog, WakeSocket, write_hook_settings};
use switchboard::core::{AgentKind, RecordId, ResumeHandle};
use switchboard::ports::agent::AgentLauncher;
use switchboard::ports::events::{EventKind, EventSource};
use switchboard::ports::opener::Opener;
use switchboard::ports::transcript::TranscriptReader as _;

/// A nested Claude session inherits `CLAUDE*` variables that turn off
/// transcript saving in the child (spike 03), so scrub them.
fn scrub_claude_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("CLAUDE") {
            cmd.env_remove(k);
        }
    }
}

#[test]
#[ignore = "runs claude with --model haiku; costs a fraction of a cent"]
fn claude_live() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cwd = tmp.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let hook_bin = Path::new(env!("CARGO_BIN_EXE_switchboard-hook"));
    let settings = write_hook_settings(&data_dir, hook_bin).unwrap();
    let socket = WakeSocket::bind(&data_dir).unwrap();

    let agents = Agents::detect(&data_dir);
    assert!(agents.available(AgentKind::ClaudeCode), "claude not found");
    let record = RecordId::new();
    let launch = agents
        .prepare_launch(AgentKind::ClaudeCode, record, "switchboard-live", &cwd)
        .unwrap();
    let Some(ResumeHandle::ClaudeCode { session_id, .. }) = launch.resume.clone() else {
        panic!("no Claude handle");
    };
    assert_eq!(launch.argv[6], settings.to_string_lossy());

    // The real launch is interactive; `-p` with a one-turn prompt is the
    // cheap stand-in. Same argv otherwise.
    let mut cmd = Command::new(&launch.argv[0]);
    cmd.args([
        "-p",
        "reply with pong",
        "--max-turns",
        "1",
        "--model",
        "haiku",
    ])
    .args(&launch.argv[1..])
    .current_dir(&cwd)
    .envs(launch.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    scrub_claude_env(&mut cmd);
    println!("running: {cmd:?}");
    let out = cmd.output().expect("run claude");
    println!("stdout: {}", String::from_utf8_lossy(&out.stdout));
    println!("stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "claude exited {}", out.status);

    let mut log = HookLog::new(&data_dir);
    let events = log.poll();
    for e in &events {
        println!(
            "event: {:?} record={:?} session={:?}",
            e.kind, e.record_id, e.provider_session_id
        );
    }
    let kinds: Vec<&EventKind> = events.iter().map(|e| &e.kind).collect();
    assert!(kinds.contains(&&EventKind::SessionStart));
    assert!(kinds.contains(&&EventKind::PromptSubmitted));
    assert!(kinds.iter().any(|k| matches!(k, EventKind::Stopped { .. })));
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, EventKind::SessionEnded { .. }))
    );
    for e in &events {
        assert_eq!(e.record_id, Some(record));
        assert_eq!(
            e.provider_session_id.as_deref(),
            Some(session_id.to_string().as_str())
        );
    }
    assert!(socket.take_woken(), "hook helper did not poke the socket");
    log.checkpoint();

    let handle = launch.resume.unwrap();
    let computed = agents.transcript_path(&handle).unwrap();
    let reported = events[0]
        .transcript_path
        .clone()
        .expect("transcript_path in event");
    println!("computed transcript: {}", computed.display());
    println!("reported transcript: {}", reported.display());
    assert_eq!(computed, reported);
    assert!(agents.transcript_exists(&handle));

    let resume = agents
        .prepare_resume(&handle, record, "switchboard-live", &cwd)
        .unwrap();
    println!("resume argv: {:?}", resume.argv);
}

#[test]
#[ignore = "runs codex exec once; uses the Codex account"]
fn codex_live() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cwd = tmp.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let agents = Agents::detect(&data_dir);
    assert!(agents.available(AgentKind::Codex), "codex not found");
    let record = RecordId::new();
    let launch = agents
        .prepare_launch(AgentKind::Codex, record, "switchboard-live", &cwd)
        .unwrap();
    assert!(launch.resume.is_none());

    let since = SystemTime::now() - Duration::from_secs(1);
    let mut cmd = Command::new(&launch.argv[0]);
    cmd.args([
        "exec",
        "--skip-git-repo-check",
        "-s",
        "read-only",
        "reply with the single word pong",
    ])
    .current_dir(&cwd)
    .envs(launch.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    println!("running: {cmd:?}");
    let out = cmd.output().expect("run codex");
    println!("stdout: {}", String::from_utf8_lossy(&out.stdout));
    println!("stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "codex exited {}", out.status);

    let handle = agents
        .discover(AgentKind::Codex, &cwd, since)
        .unwrap()
        .expect("a rollout for this cwd");
    println!("discovered: {handle:?}");
    assert!(agents.transcript_exists(&handle));
    let resume = agents
        .prepare_resume(&handle, record, "switchboard-live", &cwd)
        .unwrap();
    println!("resume argv: {:?}", resume.argv);
    assert_eq!(resume.argv[1], "resume");
}

#[test]
#[ignore = "opens a Ghostty window for two seconds and raises it"]
fn ghostty_live() {
    let opener = MacOpener::detect();
    assert!(opener.ghostty.is_some(), "Ghostty not found");
    let title = format!("switchboard-test-{}", std::process::id());
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(opener.raise_terminal(&title), Ok(false));
    opener
        .open_terminal(&title, &["sleep".into(), "2".into()], tmp.path())
        .unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(opener.raise_terminal(&title), Ok(true));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        opener.raise_terminal(&title),
        Ok(false),
        "window should be gone"
    );
}

#[test]
#[ignore = "runs claude with --model haiku; costs a fraction of a cent"]
fn owner_message_live() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cwd = tmp.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let hook_bin = Path::new(env!("CARGO_BIN_EXE_switchboard-hook"));
    write_hook_settings(&data_dir, hook_bin).unwrap();
    let agents = Agents::detect(&data_dir);
    assert!(agents.available(AgentKind::ClaudeCode), "claude not found");
    let record = RecordId::new();
    let launch = agents
        .prepare_launch(AgentKind::ClaudeCode, record, "switchboard-live", &cwd)
        .unwrap();
    // As `dispatch::subscribe::ask_text` heads it.
    let id = "ask-00000000002a";
    let text = format!(
        "Owner message {id} (from mcp:live):\nAn orchestrating session, not the owner, asks; \
         answer in your next response.\nReply with the single word pong."
    );
    let mut cmd = Command::new(&launch.argv[0]);
    cmd.args(["-p", &text, "--max-turns", "1", "--model", "haiku"])
        .args(&launch.argv[1..])
        .current_dir(&cwd)
        .envs(launch.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    scrub_claude_env(&mut cmd);
    let out = cmd.output().expect("run claude");
    println!("stdout: {}", String::from_utf8_lossy(&out.stdout));
    assert!(out.status.success(), "claude exited {}", out.status);
    let handle = launch.resume.unwrap();
    let conversation = switchboard::adapters::transcript::ClaudeTranscripts
        .read(&handle)
        .unwrap();
    let typed: Vec<_> = conversation
        .turns
        .iter()
        .filter(|t| t.user.starts_with(&format!("Owner message {id} ")))
        .collect();
    assert_eq!(typed.len(), 1, "one user turn: {:?}", conversation.turns);
    let n = switchboard::content::ask_number(id).unwrap();
    let reply = switchboard::content::ask_reply(&conversation, n);
    println!("reply: {reply}");
    assert_eq!(reply["state"], "answered", "{reply}");
    assert!(reply["reply"].as_str().is_some_and(|r| !r.is_empty()));
}

/// Kills the private tmux server and removes the directory on drop.
struct LivePane {
    socket: String,
    dir: std::path::PathBuf,
}

impl Drop for LivePane {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
#[ignore = "runs interactive claude with --model haiku in tmux; costs a fraction of a cent"]
fn item_helper_live() {
    let home = std::env::var_os("HOME").expect("HOME");
    let dir = Path::new(&home)
        .join("code_repos")
        .join(format!("sb-item-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let pane = LivePane {
        socket: format!("switchboard-test-{}-item", std::process::id()),
        dir: dir.clone(),
    };
    let ran = dir.join("ran.txt");
    let helper = dir.join("bin/switchboard-item");
    std::fs::write(
        &helper,
        format!("#!/bin/sh\necho \"$*\" >> '{}'\necho D1\n", ran.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let claude = Agents::detect(&dir)
        .claude_bin
        .expect("claude not found")
        .to_string_lossy()
        .into_owned();
    let prompt = format!(
        "Run exactly this shell command once, as it is, then reply with the word done: {} list",
        helper.display()
    );
    let mut cmd = Command::new("tmux");
    cmd.args([
        "-L",
        &pane.socket,
        "new-session",
        "-d",
        "-x",
        "200",
        "-y",
        "50",
    ])
    .arg("-c")
    .arg(&dir)
    .args([
        claude.as_str(),
        "--model",
        "haiku",
        "--allowedTools",
        &format!("Bash({}:*)", helper.display()),
        "--",
        &prompt,
    ]);
    scrub_claude_env(&mut cmd);
    assert!(cmd.status().expect("tmux").success());
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let screen = || {
        let out = Command::new("tmux")
            .args(["-L", &pane.socket, "capture-pane", "-p"])
            .output()
            .expect("capture");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    while !ran.exists() && std::time::Instant::now() < deadline {
        let text = screen();
        assert!(
            !text.contains("Do you want to proceed"),
            "a permission prompt appeared:\n{text}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    let text = screen();
    println!("{text}");
    assert!(ran.exists(), "the helper did not run:\n{text}");
    assert_eq!(std::fs::read_to_string(&ran).unwrap().trim(), "list");
}
