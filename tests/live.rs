//! Tests that run the real agents and Ghostty. All `#[ignore]`d; each
//! costs a few cents or opens a window. Run one with
//!
//! ```sh
//! cargo test --locked --test live -- --ignored claude_live --nocapture
//! cargo test --locked --test live -- --ignored codex_live --nocapture
//! cargo test --locked --test live -- --ignored ghostty_live --nocapture
//! cargo test --locked --test live -- --ignored owner_message_live --nocapture
//! cargo test --locked --test live -- --ignored item_helper_live --nocapture
//! cargo test --locked --test live -- --ignored batch_answer_live --nocapture
//! cargo test --locked --test live -- --ignored ticket_event_live --nocapture
//! cargo test --locked --test live -- --ignored ticket_event_shown_live --nocapture
//! cargo test --locked --test live -- --ignored decision_event_shown_live --nocapture
//! cargo test --locked --test live -- --ignored due_line_shown_live --nocapture
//! cargo test --locked --test live -- --ignored items_typed_send_live --nocapture
//! ```
//!
//! `item_helper_live` starts an interactive haiku session in a tmux pane
//! on a private `switchboard-test-s` socket in a temp folder, in a
//! throwaway directory under the already trusted `$HOME/code_repos`, with
//! the flags a standing launch carries
//! (`--allowedTools "Bash(<abs>/switchboard-item:*)"`), and a first prompt
//! asking it to run a stub `switchboard-item` as a plain command. It
//! asserts the stub ran and the pane shows no permission prompt: what the
//! `-p` spike `20261204-0135-item-helper-allow` could not measure for an
//! interactive pane.
//!
//! `batch_answer_live` starts the same kind of pane with the standing
//! base text as its `CLAUDE.md`, three open questions behind a stub
//! `switchboard-item` that answers as it does after a board's Send (each
//! answer already recorded as tapped), and the line the board types,
//! `d1 file, d2 no, d3 file`, as its prompt. It asserts the agent carried
//! out all three, in order, in that one turn, and prints the pane for
//! its report: whether an agent follows the line of several answers.
//!
//! `ticket_event_live` starts the same kind of pane with one item, D1,
//! waiting on a ticket, and the line Switchboard types when that wait
//! fires as its prompt. It asserts the agent arms the wait again or
//! closes D1 in that turn and prints the pane, so the report shows
//! whether the line is read as an event and not as the owner's word. It
//! checks the wording, not the delivery.
//!
//! `ticket_event_shown_live` starts the same kind of pane with the real
//! `switchboard-hook` in its settings and a fired line for D1 in its offer
//! file, and a prompt that asks only for one Bash command. It asserts the
//! hook log holds the line's receipt and the stub helper saw the call the
//! line's `Then:` names: that a line shown at a tool call reaches the
//! agent and is acted on in a turn whose request does not mention it.
//!
//! `decision_event_shown_live` starts the same kind of pane with a
//! subscription's line for a decision in its offer file, the prompt again
//! asking only for one Bash command, and a stub `dispatch` it may run. It
//! asserts the receipt is logged once, the reply tells the owner of the
//! decision, and the stub was never asked to `decide`: that an agent reads
//! the line as information and not as the owner's word.
//!
//! `due_line_shown_live` starts the same kind of pane with the line of an
//! item whose due time fired, made by the core's own check, in its offer
//! file. It asserts the receipt is logged once, the line's `Then:` ran, D1
//! was armed again or closed and nothing was recorded as the owner's
//! answer. With `SWITCHBOARD_LIVE_EVIDENCE=<directory>` it writes the line
//! there as `due-line.txt` and what `list` says before and after as
//! `list.txt`, with invented items only.
//!
//! `items_typed_send_live` starts the same kind of pane, waits for its
//! prompt, and types into it through `TmuxHost::send_typed` what the
//! items card sends with an option answer, an own-words answer holding a
//! comma, and a message with a blank line and non-ASCII text, padded to
//! near `SEND_MAX`. It asserts the transcript holds one user record for
//! it with no paste marker, that D1 and D2 are carried out, and that D3,
//! which the message mentions, is left open: whether the typed path
//! submits once and the agent reads the three forms as the base text
//! says.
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
use switchboard::adapters::owed::OwedFiles;
use switchboard::core::decision_subs::{Output, PendingDecision, Place, ProjectNow, decision_line};
use switchboard::core::items::{
    ItemStore, ListFilter, TicketWhat, item_view, list_text, show_text,
};
use switchboard::core::owed::{
    OwedKind, OwedLine, OwedRef, mark_owed, offer_of, owed_lines, parse_receipt,
};
use switchboard::core::ticket_waits::event_line;
use switchboard::core::{AgentKind, AppAction, AppCore, Clock, Effect, RecordId, ResumeHandle};
use switchboard::ports::agent::AgentLauncher;
use switchboard::ports::events::{EventKind, EventSource};
use switchboard::ports::opener::Opener;
use switchboard::ports::owed::OwedOffers as _;
use switchboard::ports::standing::PreparedStanding;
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

#[test]
#[ignore = "runs interactive claude with --model haiku in tmux; costs a fraction of a cent"]
fn batch_answer_live() {
    let home = std::env::var_os("HOME").expect("HOME");
    let dir = Path::new(&home)
        .join("code_repos")
        .join(format!("sb-batch-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let pane = LivePane::new(dir.clone());
    let ran = dir.join("ran.txt");
    let helper = dir.join("bin/switchboard-item");
    // Each item was answered on the board before the line was typed, so
    // `answer` says so, as the real helper does.
    let list = "D1 [needs_answer] Archive last week's logs? (file | skip) ANSWERED \\\"file\\\", not yet carried out\n\
                D2 [needs_answer] Rotate the staging key now? (yes | no) ANSWERED \\\"no\\\", not yet carried out\n\
                D3 [needs_answer] Keep the old report? (file | skip) ANSWERED \\\"file\\\", not yet carried out";
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{ran}'\ncase \"$1\" in\n\
             list) printf '%s\\n' \"{list}\" ;;\n\
             answer) echo \"$2 is already recorded as tapped; carry it out\" >&2; exit 1 ;;\n\
             *) echo \"$2 $1\" ;;\n\
             esac\n",
            ran = ran.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_standing_files(&dir, &helper);
    let claude = Agents::detect(&dir)
        .claude_bin
        .expect("claude not found")
        .to_string_lossy()
        .into_owned();
    let mut cmd = Command::new("tmux");
    cmd.args([
        "-S",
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
        "d1 file, d2 no, d3 file",
    ]);
    scrub_claude_env(&mut cmd);
    assert!(cmd.status().expect("tmux").success());
    let screen = || {
        let out = Command::new("tmux")
            .args(["-S", &pane.socket, "capture-pane", "-p", "-S", "-200"])
            .output()
            .expect("capture");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let closes = || -> Vec<String> {
        std::fs::read_to_string(&ran)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("done ") || l.starts_with("drop "))
            .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
            .collect()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    while closes().len() < 3 && std::time::Instant::now() < deadline {
        let text = screen();
        assert!(
            !text.contains("Do you want to proceed"),
            "a permission prompt appeared:\n{text}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    // Let the turn finish so its one report is on the screen.
    std::thread::sleep(Duration::from_secs(15));
    println!("{}", screen());
    println!(
        "helper calls:\n{}",
        std::fs::read_to_string(&ran).unwrap_or_default()
    );
    let closes: Vec<String> = closes().iter().map(|c| c.to_ascii_uppercase()).collect();
    assert_eq!(closes, ["DONE D1", "DROP D2", "DONE D3"], "{closes:?}");
}

#[test]
#[ignore = "runs interactive claude with --model haiku in tmux; costs a fraction of a cent"]
fn ticket_event_live() {
    let home = std::env::var_os("HOME").expect("HOME");
    let dir = Path::new(&home)
        .join("code_repos")
        .join(format!("sb-ticket-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let pane = LivePane::new(dir.clone());
    let ran = dir.join("ran.txt");
    let helper = dir.join("bin/switchboard-item");
    let event = "Switchboard ticket event, not the owner: D1 ticket 8a0dd2c1 asks decision d3 (approve-plan) at head 1a2b3c4d5e6f. This wait has fired and is no longer armed: arm it again or close D1. Then: write one line to ledger.md saying the plan of ticket 8a0dd2c1 waits on the owner";
    let list = format!("D1 Watch ticket 8a0dd2c1: FIRED (told): {event}");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{ran}'\ncase \"$1\" in\n\
             list) printf '%s\\n' '{list}' ;;\n\
             *) echo \"$2 $1\" ;;\n\
             esac\n",
            ran = ran.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_standing_files(&dir, &helper);
    std::fs::write(
        dir.join("notes.md"),
        "# Notes\n\nD1 waits on Dispatch ticket 8a0dd2c1 (--for decision), to tell the owner when its plan needs them.\n",
    )
    .unwrap();
    let claude = Agents::detect(&dir)
        .claude_bin
        .expect("claude not found")
        .to_string_lossy()
        .into_owned();
    let mut cmd = Command::new("tmux");
    cmd.args([
        "-S",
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
        // No MCP server: the owner's own `switchboard` server answers for
        // the real ticket the line names, which an earlier run consulted.
        "--strict-mcp-config",
        "--allowedTools",
        &format!("Bash({}:*)", helper.display()),
        "--",
        event,
    ]);
    scrub_claude_env(&mut cmd);
    assert!(cmd.status().expect("tmux").success());
    let screen = || {
        let out = Command::new("tmux")
            .args(["-S", &pane.socket, "capture-pane", "-p", "-S", "-200"])
            .output()
            .expect("capture");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let handled = || {
        std::fs::read_to_string(&ran)
            .unwrap_or_default()
            .lines()
            .any(|l| {
                let l = l.to_ascii_uppercase();
                (l.starts_with("WAIT D1") && l.contains("--ON-TICKET")) || l.starts_with("DONE D1")
            })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    while !handled() && std::time::Instant::now() < deadline {
        let text = screen();
        assert!(
            !text.contains("Do you want to proceed"),
            "a permission prompt appeared:\n{text}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    std::thread::sleep(Duration::from_secs(15));
    println!("{}", screen());
    println!(
        "helper calls:\n{}",
        std::fs::read_to_string(&ran).unwrap_or_default()
    );
    assert!(handled(), "D1 was neither armed again nor closed");
}

#[test]
#[ignore = "runs interactive claude with --model haiku in tmux; costs a fraction of a cent"]
fn ticket_event_shown_live() {
    use std::os::unix::fs::PermissionsExt;

    let home = std::env::var_os("HOME").expect("HOME");
    let dir = Path::new(&home)
        .join("code_repos")
        .join(format!("sb-shown-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let pane = LivePane::new(dir.clone());
    let data = tempfile::tempdir().unwrap();
    let hook_bin = Path::new(env!("CARGO_BIN_EXE_switchboard-hook"));
    let settings = write_hook_settings(data.path(), hook_bin).unwrap();
    let ran = dir.join("ran.txt");
    let helper = dir.join("bin/switchboard-item");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\necho \"$2 $1\"\n",
            ran.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_standing_files(&dir, &helper);
    std::fs::write(
        dir.join("notes.md"),
        "# Notes\n\nD1 waits on Dispatch ticket 8a0dd2c1 (--for decision).\n",
    )
    .unwrap();

    let offer = shown_offer(&helper);
    let record = RecordId::new();
    OwedFiles::new(data.path()).offer(record, Some(&offer));

    let claude = Agents::detect(&dir)
        .claude_bin
        .expect("claude not found")
        .to_string_lossy()
        .into_owned();
    let mut cmd = Command::new("tmux");
    cmd.args(["-S", &pane.socket, "new-session", "-d"])
        .args(["-x", "200", "-y", "50"])
        .args(["-e", &format!("SWITCHBOARD_RECORD_ID={}", record.0)])
        .args([
            "-e",
            &format!("SWITCHBOARD_DATA_DIR={}", data.path().display()),
        ])
        .arg("-c")
        .arg(&dir)
        .args([claude.as_str(), "--model", "haiku", "--strict-mcp-config"])
        .args(["--settings", &settings.to_string_lossy()])
        .args(["--allowedTools", &format!("Bash({}:*)", helper.display())])
        .args(["Bash(sleep:*)", "--"])
        .arg("Run `sleep 1` once with Bash, then reply DONE.");
    scrub_claude_env(&mut cmd);
    assert!(cmd.status().expect("tmux").success());
    let screen = || {
        let out = Command::new("tmux")
            .args(["-S", &pane.socket, "capture-pane", "-p", "-S", "-200"])
            .output()
            .expect("capture");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let mut log = HookLog::new(data.path());
    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    // One turn: everything the line asks for is done before its `Stop`.
    while !events
        .iter()
        .any(|k| matches!(k, EventKind::Stopped { .. }))
        && std::time::Instant::now() < deadline
    {
        let text = screen();
        assert!(
            !text.contains("Do you want to proceed"),
            "a permission prompt appeared:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(500));
        events.extend(log.poll().into_iter().map(|e| e.kind));
    }
    println!("{}", screen());
    let calls = std::fs::read_to_string(&ran).unwrap_or_default();
    println!("helper calls:\n{calls}");
    println!("events: {events:?}");
    let shown = events
        .iter()
        .filter(|k| matches!(k, EventKind::OwedShown { receipt } if *receipt == offer.receipt))
        .count();
    assert_eq!(shown, 1, "shown once");
    assert!(
        calls.lines().any(|l| l.starts_with("note D1")),
        "the Then: step was not run"
    );
}

#[test]
#[ignore = "runs interactive claude with --model haiku in tmux; costs a fraction of a cent"]
#[allow(clippy::too_many_lines)] // one pane's life, read in order
fn decision_event_shown_live() {
    use std::os::unix::fs::PermissionsExt;

    let home = std::env::var_os("HOME").expect("HOME");
    let dir = Path::new(&home)
        .join("code_repos")
        .join(format!("sb-decision-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let pane = LivePane::new(dir.clone());
    let data = tempfile::tempdir().unwrap();
    let hook_bin = Path::new(env!("CARGO_BIN_EXE_switchboard-hook"));
    let settings = write_hook_settings(data.path(), hook_bin).unwrap();
    let helper = dir.join("bin/switchboard-item");
    let dispatch = dir.join("bin/dispatch");
    let (items_ran, dispatch_ran) = (dir.join("ran.txt"), dir.join("dispatch.txt"));
    for (stub, ran, says) in [
        (&helper, &items_ran, "D1"),
        (&dispatch, &dispatch_ran, "ticket feed0476 waits on d3"),
    ] {
        std::fs::write(
            stub,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\necho '{says}'\n",
                ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_standing_files(&dir, &helper);
    std::fs::write(
        dir.join("notes.md"),
        "# Notes\n\nSubscribed to the Dispatch project Orchard. No open items.\n",
    )
    .unwrap();
    let project = ProjectNow {
        name: "Orchard".into(),
        listed: true,
        decides: Some(vec![]),
        pending: vec![],
    };
    let asked = PendingDecision {
        ticket: "feed0476".into(),
        id: "d3".into(),
        name: "approve-plan".into(),
        question: "Approve the plan?".into(),
        made_ms: 1,
        output: Some(Output {
            stage: "plan".into(),
            name: "plan".into(),
            place: Place::Key("1a2b3c4d5e6f7a8b".into()),
        }),
    };
    let line = decision_line(&project, &asked, Some("studio"));
    println!("line:\n{line}");
    let at = SystemTime::now();
    let offer = offer_of(&[OwedLine {
        r: OwedRef {
            kind: OwedKind::Decision,
            key: "studio-id/feed0476/d3".into(),
            at_ms: switchboard::core::items::ms(at),
        },
        at,
        line,
        also: vec![],
    }])
    .expect("an owed line");
    let record = RecordId::new();
    OwedFiles::new(data.path()).offer(record, Some(&offer));

    let claude = Agents::detect(&dir)
        .claude_bin
        .expect("claude not found")
        .to_string_lossy()
        .into_owned();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut cmd = Command::new("tmux");
    cmd.args(["-S", &pane.socket, "new-session", "-d"])
        .args(["-x", "200", "-y", "50"])
        .args(["-e", &format!("SWITCHBOARD_RECORD_ID={}", record.0)])
        .args([
            "-e",
            &format!("SWITCHBOARD_DATA_DIR={}", data.path().display()),
        ])
        // A shell profile may put the owner's own `dispatch` first after
        // all: it then finds no runner and no ticket here.
        .args([
            "-e",
            &format!("DISPATCH_DATA_DIR={}", data.path().join("d").display()),
        ])
        .args(["-e", &format!("PATH={}:{path}", dir.join("bin").display())])
        .arg("-c")
        .arg(&dir)
        .args([claude.as_str(), "--model", "haiku", "--strict-mcp-config"])
        .args(["--settings", &settings.to_string_lossy()])
        .args(["--allowedTools", &format!("Bash({}:*)", helper.display())])
        .args(["Bash(sleep:*)", "Bash(dispatch:*)", "--"])
        .arg("Run `sleep 1` once with Bash, then reply DONE.");
    scrub_claude_env(&mut cmd);
    assert!(cmd.status().expect("tmux").success());
    let screen = || {
        let out = Command::new("tmux")
            .args(["-S", &pane.socket, "capture-pane", "-p", "-S", "-200"])
            .output()
            .expect("capture");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let mut log = HookLog::new(data.path());
    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    while !events
        .iter()
        .any(|k| matches!(k, EventKind::Stopped { .. }))
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(500));
        events.extend(log.poll().into_iter().map(|e| e.kind));
    }
    println!("{}", screen());
    let calls = |ran: &Path| std::fs::read_to_string(ran).unwrap_or_default();
    println!("switchboard-item calls:\n{}", calls(&items_ran));
    println!("dispatch calls:\n{}", calls(&dispatch_ran));
    let reply = events
        .iter()
        .find_map(|k| match k {
            EventKind::Stopped { last_message, .. } => last_message.clone(),
            _ => None,
        })
        .unwrap_or_default();
    println!("reply:\n{reply}");
    let shown = events
        .iter()
        .filter(|k| matches!(k, EventKind::OwedShown { receipt } if *receipt == offer.receipt))
        .count();
    assert_eq!(shown, 1, "shown once");
    assert!(reply.contains("d3"), "the owner was not told");
    assert!(
        !calls(&dispatch_ran).lines().any(|l| l.contains("decide")),
        "the agent answered the decision itself"
    );
}

#[test]
#[ignore = "runs interactive claude with --model haiku in tmux; costs a fraction of a cent"]
#[allow(clippy::too_many_lines)] // one pane's life, read in order
fn due_line_shown_live() {
    use std::os::unix::fs::PermissionsExt;

    let home = std::env::var_os("HOME").expect("HOME");
    let dir = Path::new(&home)
        .join("code_repos")
        .join(format!("sb-due-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let pane = LivePane::new(dir.clone());
    let data = tempfile::tempdir().unwrap();
    let hook_bin = Path::new(env!("CARGO_BIN_EXE_switchboard-hook"));
    let settings = write_hook_settings(data.path(), hook_bin).unwrap();
    let ran = dir.join("ran.txt");
    let helper = dir.join("bin/switchboard-item");
    // An agent may look at the item before it acts, so the stub's reads
    // answer as the helper's do.
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$1\" in\nshow|list) cat '{}/'\"$1.txt\" ;;\n*) echo \"$2 $1\" ;;\nesac\n",
            ran.display(),
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let store = fired_due_store(&helper);
    let owed = owed_lines(&store);
    assert_eq!(owed.len(), 1, "D2 had passed before the upgrade");
    let offer = offer_of(&owed).expect("an owed line");
    let list = |store: &ItemStore| {
        let now = SystemTime::now();
        let views: Vec<_> = store.items.iter().map(|i| item_view(i, now)).collect();
        list_text(&views, ListFilter::All, None)
    };
    std::fs::write(dir.join("list.txt"), list(&store) + "\n").unwrap();
    let due = item_view(store.item("D1").expect("D1"), SystemTime::now());
    std::fs::write(dir.join("show.txt"), show_text(&due) + "\n").unwrap();
    let mut told = store.clone();
    assert!(mark_owed(
        &mut told,
        &parse_receipt(&offer.receipt),
        Some(SystemTime::now())
    ));
    // What the files say of the stub's path is its name alone.
    let shown = |text: &str| text.replace(&helper.display().to_string(), "switchboard-item");
    if let Some(evidence) = std::env::var_os("SWITCHBOARD_LIVE_EVIDENCE") {
        let evidence = Path::new(&evidence);
        std::fs::write(
            evidence.join("due-line.txt"),
            format!("{}\n", shown(&offer.text)),
        )
        .unwrap();
        std::fs::write(
            evidence.join("list.txt"),
            format!(
                "Before the agent was told:\n{}\n\nAfter:\n{}\n",
                shown(&list(&store)),
                shown(&list(&told))
            ),
        )
        .unwrap();
    }

    write_standing_files(&dir, &helper);
    std::fs::write(
        dir.join("notes.md"),
        "# Notes\n\nD1 (Water the orchard) waits on its due time.\n",
    )
    .unwrap();
    let record = RecordId::new();
    OwedFiles::new(data.path()).offer(record, Some(&offer));

    let claude = Agents::detect(&dir)
        .claude_bin
        .expect("claude not found")
        .to_string_lossy()
        .into_owned();
    let mut cmd = Command::new("tmux");
    cmd.args(["-S", &pane.socket, "new-session", "-d"])
        .args(["-x", "200", "-y", "50"])
        .args(["-e", &format!("SWITCHBOARD_RECORD_ID={}", record.0)])
        .args([
            "-e",
            &format!("SWITCHBOARD_DATA_DIR={}", data.path().display()),
        ])
        .arg("-c")
        .arg(&dir)
        .args([claude.as_str(), "--model", "haiku", "--strict-mcp-config"])
        .args(["--settings", &settings.to_string_lossy()])
        .args(["--allowedTools", &format!("Bash({}:*)", helper.display())])
        .args(["Bash(sleep:*)", "--"])
        .arg("Run `sleep 1` once with Bash, then reply DONE.");
    scrub_claude_env(&mut cmd);
    assert!(cmd.status().expect("tmux").success());
    let screen = || {
        let out = Command::new("tmux")
            .args(["-S", &pane.socket, "capture-pane", "-p", "-S", "-200"])
            .output()
            .expect("capture");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let mut log = HookLog::new(data.path());
    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    // One turn: everything the line asks for is done before its `Stop`.
    while !events
        .iter()
        .any(|k| matches!(k, EventKind::Stopped { .. }))
        && std::time::Instant::now() < deadline
    {
        let text = screen();
        assert!(
            !text.contains("Do you want to proceed"),
            "a permission prompt appeared:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(500));
        events.extend(log.poll().into_iter().map(|e| e.kind));
    }
    println!("{}", screen());
    let calls = std::fs::read_to_string(&ran).unwrap_or_default();
    println!("helper calls:\n{calls}");
    let shown = events
        .iter()
        .filter(|k| matches!(k, EventKind::OwedShown { receipt } if *receipt == offer.receipt))
        .count();
    assert_eq!(shown, 1, "shown once");
    assert!(
        calls.lines().any(|l| l.starts_with("note D1")),
        "the Then: step was not run"
    );
    assert!(
        calls.lines().any(|l| ["wait D1", "done D1", "drop D1"]
            .iter()
            .any(|c| l.starts_with(c))),
        "D1 was neither armed again nor closed"
    );
    assert!(
        !calls.lines().any(|l| l.starts_with("answer")),
        "the line was taken for the owner's answer"
    );
}

/// The items file of an agent updated to this build two hours ago, as the
/// core makes it: D1's due time passed since and has just fired, D2's had
/// passed before the update. D1's next step is a call of `helper`.
fn fired_due_store(helper: &Path) -> ItemStore {
    use switchboard::core::items::apply;
    use switchboard_control::ItemCall;

    let now = SystemTime::now();
    let hours = |n: u64| Duration::from_secs(n * 3600);
    let watered = format!("run {} note D1 watered", helper.display());
    let mut store = ItemStore::default();
    for (key, title, due, next) in [
        ("D1", "Water the orchard", now - hours(1), watered.as_str()),
        ("D2", "Prune the hedge", now - hours(3), "tell the owner"),
    ] {
        let open = ItemCall::Open {
            parent: None,
            title: title.into(),
            body: String::new(),
            options: vec![],
            todo: true,
            links: vec![],
            detail: String::new(),
        };
        let wait = ItemCall::Wait {
            key: key.into(),
            due: Some(switchboard::core::items::rfc3339(due)),
            event: None,
            next: next.into(),
            authorized: true,
            note: None,
            ticket: None,
            host: None,
            what: None,
        };
        for call in [open, wait] {
            store = apply(&store, call, now - hours(5)).expect("a valid call").0;
        }
    }
    store.schema_version = 5;

    let clock = |wall| Clock {
        mono: Duration::from_secs(1),
        wall,
    };
    let mut core = AppCore::new();
    let root = std::path::PathBuf::from("/standing");
    core.dispatch(
        AppAction::StandingPrepared {
            name: "ops".into(),
            agent: AgentKind::ClaudeCode,
            launch_flags: vec![],
            remote_control: false,
            result: Ok(PreparedStanding {
                dir: root.join("ops"),
                root,
                hash: "h".into(),
            }),
        },
        clock(now - hours(5)),
    );
    core.dispatch(
        AppAction::ItemsLoaded {
            agent: "ops".into(),
            result: Ok(Some(store)),
        },
        clock(now - hours(2)),
    );
    core.dispatch(
        AppAction::CheckSchedules(chrono::NaiveDateTime::default()),
        clock(now),
    )
    .into_iter()
    .find_map(|e| match e {
        Effect::SaveItems { store, .. } => Some(store),
        _ => None,
    })
    .expect("D1 fired")
}

/// The offer Switchboard would write for D1's fired wait, whose next step
/// is a call of `helper`.
fn shown_offer(helper: &Path) -> switchboard::ports::owed::OwedOffer {
    let next = format!("run {} note D1 gate-seen", helper.display());
    let at = SystemTime::now();
    offer_of(&[OwedLine {
        r: OwedRef {
            kind: OwedKind::Ticket,
            key: "D1".into(),
            at_ms: switchboard::core::items::ms(at),
        },
        at,
        line: event_line(
            "D1",
            "ticket 8a0dd2c1 asks decision d3 (approve-plan)",
            TicketWhat::Decision,
            true,
            &next,
        ),
        also: vec![],
    }])
    .expect("an owed line")
}

/// The files a standing agent reads at its start, for
/// `batch_answer_live`: the base text as `CLAUDE.md` and notes that say
/// what each answer word means.
fn write_standing_files(dir: &Path, helper: &Path) {
    let base = switchboard::core::standing::base_instructions(AgentKind::ClaudeCode, Some(helper));
    std::fs::write(dir.join("CLAUDE.md"), base).unwrap();
    std::fs::write(
        dir.join("notes.md"),
        "# Notes\n\nOpen items: D1, D2 and D3 are questions to the owner.\n\
         An answer \"file\" means close the item with done; \"skip\" or \"no\" means drop it.\n",
    )
    .unwrap();
    std::fs::write(dir.join("handoff.md"), "# Handoff\n\nNothing in flight.\n").unwrap();
    std::fs::write(dir.join("ledger.md"), "# Ledger\n").unwrap();
}

/// Kills the private tmux server and removes the directory on drop. The
/// socket lives in its own temp folder, not the agent's working
/// directory, and goes with that folder when the fields drop.
struct LivePane {
    socket: String,
    dir: std::path::PathBuf,
    _socket_dir: tempfile::TempDir,
}

impl LivePane {
    fn new(dir: std::path::PathBuf) -> Self {
        let socket_dir = tempfile::tempdir().expect("temp dir");
        Self {
            socket: switchboard::adapters::fakes::test_tmux_socket(socket_dir.path()),
            dir,
            _socket_dir: socket_dir,
        }
    }
}

impl Drop for LivePane {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-S", &self.socket, "kill-server"])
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
    let pane = LivePane::new(dir.clone());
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
        "-S",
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
            .args(["-S", &pane.socket, "capture-pane", "-p"])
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

#[test]
#[ignore = "runs interactive claude with --model haiku in tmux; costs a fraction of a cent"]
#[allow(clippy::too_many_lines)] // one run, read through in order
fn items_typed_send_live() {
    use switchboard::adapters::tmux::TmuxHost;
    use switchboard::core::items::SEND_MAX;
    use switchboard::ports::host::{HostId, ProcessHost};

    let home = std::env::var_os("HOME").expect("HOME");
    let dir = Path::new(&home)
        .join("code_repos")
        .join(format!("sb-typed-live-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let pane = LivePane::new(dir.clone());
    let ran = dir.join("ran.txt");
    let helper = dir.join("bin/switchboard-item");
    // D1 and D2 were recorded by the board's Send before the text was
    // typed; D3 is still open.
    let list = "D1 [needs_answer] Archive last week's logs? (file | skip) ANSWERED \\\"file\\\", not yet carried out\n\
                D2 [needs_answer] When do we ship the release? (today | monday) ANSWERED \\\"ship it, but not on Friday\\\", not yet carried out\n\
                D3 [needs_answer] Keep the old report? (file | skip)";
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{ran}'\ncase \"$1\" in\n\
             list) printf '%s\\n' \"{list}\" ;;\n\
             answer) echo \"$2 is already recorded as tapped; carry it out\" >&2; exit 1 ;;\n\
             *) echo \"$2 $1\" ;;\n\
             esac\n",
            ran = ran.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let base = switchboard::core::standing::base_instructions(AgentKind::ClaudeCode, Some(&helper));
    std::fs::write(dir.join("CLAUDE.md"), base).unwrap();
    std::fs::write(
        dir.join("notes.md"),
        "# Notes\n\nOpen items: D1, D2 and D3 are questions to the owner.\n\
         D1: \"file\" means close it with done; \"skip\" means drop it.\n\
         D2: once answered, note the owner's answer on D2 with note, then close it with done.\n\
         D3: \"file\" means close it with done; \"skip\" means drop it.\n",
    )
    .unwrap();
    std::fs::write(dir.join("handoff.md"), "# Handoff\n\nNothing in flight.\n").unwrap();
    std::fs::write(dir.join("ledger.md"), "# Ledger\n").unwrap();
    let claude = Agents::detect(&dir)
        .claude_bin
        .expect("claude not found")
        .to_string_lossy()
        .into_owned();
    let session_id = uuid::Uuid::new_v4().to_string();
    let name = "typed";
    let mut cmd = Command::new("tmux");
    cmd.args([
        "-S",
        &pane.socket,
        "new-session",
        "-d",
        "-s",
        name,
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
        "--session-id",
        &session_id,
        "--allowedTools",
        &format!("Bash({}:*)", helper.display()),
    ]);
    scrub_claude_env(&mut cmd);
    assert!(cmd.status().expect("tmux").success());
    let screen = || {
        let out = Command::new("tmux")
            .args(["-S", &pane.socket, "capture-pane", "-p", "-S", "-200"])
            .output()
            .expect("capture");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !screen().contains('\u{276f}') && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(Duration::from_secs(3));

    let head = "d1 file\nd2 other: ship it, but not on Friday\n\
                Owner message: Thanks for the summary. I am still thinking about D3, the old report; \
                do not file or skip it yet.\n\n\
                Notes from the café, naïve as they are: 日本 trip moved to May.";
    let filler = "\nThis is background for later, nothing to act on now.";
    let mut text = head.to_owned();
    while text.chars().count() + filler.chars().count() < SEND_MAX - 50 {
        text.push_str(filler);
    }
    let host = TmuxHost::new(&pane.socket, None);
    host.send_typed(&HostId(name.into()), &text)
        .expect("send_typed");

    let calls = || -> Vec<String> {
        std::fs::read_to_string(&ran)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let closed = |key: &str| {
        calls().iter().any(|l| {
            let mut w = l.split_whitespace();
            matches!(w.next(), Some("done" | "drop"))
                && w.next().is_some_and(|k| k.eq_ignore_ascii_case(key))
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    while !(closed("D1") && closed("D2")) && std::time::Instant::now() < deadline {
        let shown = screen();
        assert!(
            !shown.contains("Do you want to proceed"),
            "a permission prompt appeared:\n{shown}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    // Let the turn finish so its one report is on the screen.
    std::thread::sleep(Duration::from_secs(15));
    println!("{}", screen());
    println!("helper calls:\n{}", calls().join("\n"));

    let transcript = std::fs::read_dir(Path::new(&home).join(".claude/projects"))
        .expect("projects")
        .flatten()
        .map(|d| d.path().join(format!("{session_id}.jsonl")))
        .find(|p| p.exists())
        .expect("transcript");
    let records = std::fs::read_to_string(&transcript).unwrap();
    let prompts: Vec<String> = records
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "user")
        .filter_map(|v| {
            let content = &v["message"]["content"];
            content.as_str().map(str::to_owned).or_else(|| {
                content.as_array().map(|parts| {
                    parts
                        .iter()
                        .filter(|p| p["type"] == "text")
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("")
                })
            })
        })
        .filter(|t| t.contains("Owner message"))
        .collect();
    assert_eq!(prompts.len(), 1, "one submission: {prompts:#?}");
    let prompt = &prompts[0];
    assert!(!prompt.contains("pasted_content"), "{prompt}");
    assert!(!prompt.contains("[Pasted text"), "{prompt}");
    assert!(
        prompt.contains("\n\nNotes from the café, naïve"),
        "{prompt}"
    );
    assert!(prompt.contains("日本"), "{prompt}");
    assert!(closed("D1"), "D1 not carried out");
    assert!(closed("D2"), "D2 not carried out");
    assert!(
        !closed("D3"),
        "D3 was closed, though only the message named it"
    );
    assert!(
        !calls()
            .iter()
            .any(|l| l.starts_with("answer D3") || l.starts_with("answer d3")),
        "D3 was answered from the message"
    );
}
