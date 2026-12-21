//! `switchboard-hook` as Claude Code runs it, against the real offer
//! files and log reader: a finished tool call of a standing agent's main
//! thread shows its owed lines once, and every other call prints nothing.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use switchboard::adapters::hooks::HookLog;
use switchboard::adapters::owed::OwedFiles;
use switchboard::core::RecordId;
use switchboard::ports::events::{EventKind, EventSource as _};
use switchboard::ports::owed::{OwedOffer, OwedOffers as _};

/// The helper's stdout for `event` with `payload` on stdin.
fn hook(data_dir: &Path, record: Option<RecordId>, event: &str, payload: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_switchboard-hook"));
    cmd.arg(event)
        .env("SWITCHBOARD_DATA_DIR", data_dir)
        .env_remove("SWITCHBOARD_RECORD_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if let Some(id) = record {
        cmd.env("SWITCHBOARD_RECORD_ID", id.0.to_string());
    }
    let mut child = cmd.spawn().expect("run the hook");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write the payload");
    let out = child.wait_with_output().expect("the hook ends");
    assert!(out.status.success());
    String::from_utf8(out.stdout).expect("utf-8")
}

#[test]
fn a_claim_prints_the_context_alone_once_and_logs_the_receipt() {
    let dir = tempfile::tempdir().expect("temp dir");
    let files = OwedFiles::new(dir.path());
    let id = RecordId::new();
    let main = r#"{"session_id":"s1","tool_name":"Bash","tool_input":{"command":"ls"}}"#;
    let sub = r#"{"session_id":"s1","agent_id":"a06","tool_name":"Bash"}"#;
    let offer = OwedOffer {
        receipt: "ticket:D1:1700000009000".into(),
        text: "Switchboard ticket event, not the owner: D1 ticket t1 parked: \"stuck\". Then: look at it"
            .into(),
    };
    assert_eq!(hook(dir.path(), Some(id), "PostToolUse", main), "");
    files.offer(id, Some(&offer));
    // Each would lose the line, or show it to nobody.
    assert_eq!(hook(dir.path(), Some(id), "PostToolUse", sub), "");
    assert_eq!(hook(dir.path(), Some(id), "Stop", main), "");
    assert_eq!(hook(dir.path(), None, "PostToolUse", main), "");
    let other = RecordId::new();
    assert_eq!(hook(dir.path(), Some(other), "PostToolUse", main), "");

    let out = hook(dir.path(), Some(id), "PostToolUseFailure", main);
    println!("{out}");
    assert_eq!(
        out,
        r#"{"hookSpecificOutput":{"hookEventName":"PostToolUseFailure","additionalContext":"Switchboard ticket event, not the owner: D1 ticket t1 parked: \"stuck\". Then: look at it"}}"#
    );
    assert!(
        files.take_back(id),
        "the claim stands until the app drops it"
    );
    assert_eq!(hook(dir.path(), Some(id), "PostToolUse", main), "");

    let shown: Vec<_> = HookLog::new(dir.path())
        .poll()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::OwedShown { receipt } => Some((e.record_id, receipt)),
            _ => None,
        })
        .collect();
    assert_eq!(shown, [(Some(id), offer.receipt)]);
}
