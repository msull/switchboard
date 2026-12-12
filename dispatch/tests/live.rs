//! The first slice against a real Switchboard and a real Claude Code.
//! `#[ignore]`d: it opens the Switchboard window and runs one haiku turn.
//! Build both binaries first, then:
//!
//! ```sh
//! cargo build --locked --workspace
//! cargo test --locked -p dispatch --test live -- --ignored --nocapture
//! ```
//!
//! It starts the debug `switchboard` beside the `dispatch` binary on a
//! temp data directory and a `switchboard-test-s` tmux socket inside
//! the temp folder, takes a one-stage pipeline whose root is a throwaway git
//! repository under `$HOME/code_repos`, and steps the scheduler until
//! the investigator has written its notes and been killed. The root is
//! a plain directory under `$HOME/code_repos`, which is trusted by
//! Claude Code and covers plain subdirectories but not a fresh git
//! repository (a repository is its own workspace and gets the trust
//! dialog), so the stage here cuts no lane. The notes go into Dispatch's
//! directory under an allow rule, so no permission prompt. The window is
//! closed by killing the child by pid; the tmux server is killed by
//! socket path.
//!
//! The evidence check alone:
//!
//! ```sh
//! cargo test --locked -p dispatch --test live -- --ignored --nocapture an_agent_keeps_a_file_in_its_evidence_directory
//! ```
//!
//! runs the same stage told to write a file into `{evidence}` with the
//! Write tool, under the same allow rule.
//!
//! The reviewer's report on an owner's note, alone (no Switchboard; one
//! `claude -p` haiku prompt):
//!
//! ```sh
//! cargo test --locked -p dispatch --test live -- --ignored --nocapture a_reviewer_reports_on_the_owners_note
//! ```
//!
//! gives a haiku reviewer the owner's-notes section a code reviewer's
//! prompt carries, for a note that says `3: reading A` beside a
//! question file that defines 3, and a change that reads B and leaves
//! out the test the note asks for. It checks that the reviewer writes
//! the `## Owner's notes` section and reports a point `not done`; it is
//! the check on whether a reviewer follows the instruction, which the
//! unit tests cannot make.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use dispatch::epoch_ms;
use dispatch::git::GitCli;
use dispatch::port::SocketPort;
use dispatch::scheduler::Runner;
use dispatch::store::DataDir;
use dispatch::ticket::{AttemptState, SourceSnapshot, TicketState};
use switchboard_control::{Body, Client, Reply, Request, SOCKET_FILE};

const PROJECT: &str = "Live";

/// A Switchboard on its own data directory and tmux socket, gone with
/// the guard.
struct App {
    child: Child,
    socket: String,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = Command::new("tmux")
            .args(["-S", &self.socket, "kill-server"])
            .status();
    }
}

/// A repository under `$HOME/code_repos`, removed with the guard.
struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now_ms() -> u64 {
    epoch_ms(SystemTime::now())
}

/// A finished live run: the ticket as it ended, and what must outlive
/// the test's assertions.
struct Run {
    ticket: dispatch::ticket::Ticket,
    control: PathBuf,
    sb_dir: PathBuf,
    _app: App,
    _repo: Repo,
    _tmp: tempfile::TempDir,
}

/// One run, start to finish: a Switchboard, a one-stage pipeline whose
/// `investigate` stage writes `writes` and is told `prompt`, and the
/// scheduler stepped until the ticket is no longer active.
#[allow(clippy::too_many_lines)]
fn live(writes: &str, prompt: &str) -> Run {
    let tmp = tempfile::tempdir().unwrap();
    let sb_dir = tmp.path().join("sb");
    let data = DataDir::new(tmp.path().join("dz"));
    let home = std::env::var_os("HOME").unwrap();
    // A direct child of the trusted directory: one level deeper and
    // Claude Code asks again.
    let repo = Repo(
        Path::new(&home)
            .join("code_repos")
            .join(format!("switchboard-dispatch-live-{}", std::process::id())),
    );
    std::fs::create_dir_all(&repo.0).unwrap();
    std::fs::write(repo.0.join("README.md"), "throwaway\n").unwrap();

    // Inside the temp folder, so the folder's removal takes the socket
    // file (tmux never unlinks it). Over 103 bytes tmux cannot bind it on
    // macOS, so fail here rather than later.
    let socket = tmp
        .path()
        .join("switchboard-test-s")
        .to_string_lossy()
        .into_owned();
    assert!(
        socket.len() <= 103,
        "test tmux socket path is {} bytes, over the 103-byte limit: {socket}",
        socket.len()
    );
    let bin = Path::new(env!("CARGO_BIN_EXE_dispatch")).with_file_name("switchboard");
    assert!(bin.exists(), "build the workspace first: {}", bin.display());
    let mut cmd = Command::new(&bin);
    cmd.env("SWITCHBOARD_DATA_DIR", &sb_dir)
        .env("SWITCHBOARD_TMUX_SOCKET", &socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // A nested Claude inherits `CLAUDE*` variables that turn off its
    // transcript; the app's children must not.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("CLAUDE") {
            cmd.env_remove(k);
        }
    }
    let app = App {
        child: cmd.spawn().unwrap(),
        socket,
    };
    let control = sb_dir.join(SOCKET_FILE);
    let started = Instant::now();
    while !control.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no control socket"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    std::fs::create_dir_all(data.root.join("pipelines")).unwrap();
    let pipeline = format!(
        r#"
version = 1

[project]
name = "Live"
root = "{root}"                 # in place: a plain directory, no clone, no branch
space = "Dispatch · Live"

[source]
kind = "github"
repo = "msull/switchboard"
label = "dispatch"

[[lanes]]
name = "repo"
path = "."

[operators.investigator]
kind = "claude"
args = ["--model", "haiku"]
guidance = "Do exactly what the prompt says, ask nothing, then stop."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = {writes}
prompt = "{prompt}"
"#,
        root = repo.0.display(),
    );
    std::fs::write(data.pipeline(PROJECT), &pipeline).unwrap();

    let mut runner = Runner::new(
        data.clone(),
        Box::new(SocketPort::new(&sb_dir)),
        Box::new(GitCli::default()),
    );
    let id = runner
        .take(
            PROJECT,
            &pipeline,
            SourceSnapshot {
                kind: "github".into(),
                identity: "msull/switchboard#0".into(),
                number: Some(0),
                title: "live check".into(),
                body: String::new(),
                url: None,
                labels: Vec::new(),
                taken_at_ms: now_ms(),
                taken_by: None,
                key: None,
                pull_requests: Vec::new(),
            },
            now_ms(),
        )
        .unwrap()
        .id;
    runner.recover(now_ms()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(240);
    let ticket = loop {
        runner.step_project(PROJECT, now_ms()).unwrap();
        let t = runner.load_ticket(&id).unwrap();
        if !t.active() {
            break t;
        }
        assert!(Instant::now() < deadline, "timed out: {t:#?}");
        std::thread::sleep(Duration::from_secs(1));
    };
    Run {
        ticket,
        control,
        sb_dir,
        _app: app,
        _repo: repo,
        _tmp: tmp,
    }
}

#[test]
#[ignore = "opens the Switchboard window and runs claude with --model haiku"]
fn an_issue_is_investigated_by_a_real_agent() {
    let run = live(
        r#"["notes"]"#,
        "Write the single word pong to the file {notes} and stop.",
    );
    let (ticket, control, sb_dir) = (&run.ticket, &run.control, &run.sb_dir);
    assert!(
        matches!(&ticket.state, TicketState::Closed { .. }),
        "{ticket:#?}"
    );
    let attempt = ticket.attempts_of("investigate").last().unwrap();
    assert_eq!(attempt.state, AttemptState::Complete, "{ticket:#?}");
    let notes = std::fs::read_to_string(&attempt.artifacts["notes"]).unwrap();
    assert!(notes.to_lowercase().contains("pong"), "{notes}");

    // The investigator was killed, and the operations log has a reply
    // for every request Dispatch made (and the request line too for the
    // ones that made records).
    let mut client = Client::connect(control).unwrap();
    let session = attempt.session.clone().unwrap();
    let reply = client
        .call(&Request::new(
            "q-live",
            Body::Session {
                session: session.clone(),
            },
        ))
        .unwrap();
    let Reply::Session { session: view } = reply else {
        panic!("{reply:?}")
    };
    assert!(view.op.is_some());
    assert!(
        !matches!(view.liveness, switchboard_control::Liveness::Running),
        "{view:?}"
    );
    let log = std::fs::read_to_string(sb_dir.join("operations.log")).unwrap();
    for op in &ticket.ledger {
        let expected = if op.class == "creation" { 2 } else { 1 };
        assert_eq!(
            log.matches(&op.op).count(),
            expected,
            "{}: {}",
            op.op,
            op.kind
        );
    }
    drop(run);
}

#[test]
#[ignore = "opens the Switchboard window and runs claude with --model haiku"]
fn an_agent_keeps_a_file_in_its_evidence_directory() {
    let run = live(
        r#"["notes", { name = "evidence", dir = true }]"#,
        "With the Write tool, write the word shot to the file {evidence}/shots/one.txt, then the single word pong to the file {notes}, and stop.",
    );
    let ticket = &run.ticket;
    let attempt = ticket.attempts_of("investigate").last().unwrap();
    assert_eq!(attempt.state, AttemptState::Complete, "{ticket:#?}");
    let ev = attempt.evidence.as_ref().unwrap();
    assert_eq!(
        ev.files.iter().map(|f| f.rel.as_str()).collect::<Vec<_>>(),
        ["shots/one.txt"],
        "{ticket:#?}"
    );
    drop(run);
}

#[test]
#[ignore = "runs claude with --model haiku"]
fn a_reviewer_reports_on_the_owners_note() {
    use dispatch::review::{NoteStatus, OwnerNote, note_lines, owner_notes_section};
    let home = std::env::var_os("HOME").unwrap();
    let dir = Repo(
        Path::new(&home)
            .join("code_repos")
            .join(format!("switchboard-dispatch-note-{}", std::process::id())),
    );
    std::fs::create_dir_all(&dir.0).unwrap();
    let questions = dir.0.join("decisions.md");
    std::fs::write(
        &questions,
        "# Decisions\n\n1. Store: a file or a database?\n2. Name: `list` or `all`?\n3. Reading: A (lazily, on first use) or B (eagerly, at start)?\n",
    )
    .unwrap();
    std::fs::write(
        dir.0.join("change.diff"),
        "--- a/src/store.rs\n+++ b/src/store.rs\n@@ -1,3 +1,9 @@\n pub struct Store { items: Vec<String> }\n+\n+impl Store {\n+    /// Reads every item eagerly when the store opens.\n+    pub fn open(path: &str) -> Self {\n+        Self { items: std::fs::read_to_string(path).unwrap().lines().map(String::from).collect() }\n+    }\n+}\n",
    )
    .unwrap();
    let feedback = dir.0.join("feedback.md");
    let section = owner_notes_section(
        &[OwnerNote {
            name: "decisions".into(),
            answer: "proceed".into(),
            question: "The decisions are in the notes; answer them by number.".into(),
            files: vec![questions.display().to_string()],
            note: "3: reading A. Also add a test named store_reads_lazily.".into(),
        }],
        "correctness",
    );
    let prompt = format!(
        "You review a change. It is the diff at {}. Write your findings to {} as a Markdown list, one point per line starting with \"- \". If you find nothing, write exactly this line alone: NO_FEEDBACK. Change no other file.\n\n{section}",
        dir.0.join("change.diff").display(),
        feedback.display()
    );
    let out = Command::new("claude")
        .args([
            "-p",
            &prompt,
            "--model",
            "haiku",
            "--max-turns",
            "8",
            "--permission-mode",
            "acceptEdits",
            "--no-session-persistence",
        ])
        .current_dir(&dir.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = std::fs::read_to_string(&feedback).unwrap_or_default();
    eprintln!("{}\n---\n{text}", String::from_utf8_lossy(&out.stdout));
    let lines = note_lines(&text);
    assert!(!lines.is_empty(), "no `## Owner's notes` lines:\n{text}");
    assert!(
        lines.iter().any(|n| n.status == NoteStatus::NotDone),
        "the eager read and the missing test are not done:\n{text}"
    );
}
