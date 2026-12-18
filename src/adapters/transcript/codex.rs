//! A Codex rollout contains both model input and the conversation shown
//! to the owner. Read human and agent messages from the display events.
//! Raw model messages duplicate them and may also contain instructions,
//! injected context and images. Prefer completed command and patch events
//! over the JavaScript that dispatched them. Older rollouts need the calls.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use super::{
    Activity, ActivityKind, Conversation, DETAIL_CAP, HashMap, Path, SystemTime, ToolDetail, Turn,
    Usage, Value, activity, cap, num, parse_time, short, str_field,
};

pub(super) fn read(
    path: &Path,
    rollout_id: &str,
    mask: &dyn Fn(&str) -> String,
    standing: bool,
) -> Result<Conversation, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    let mut rollout = Rollout::default();
    // Read one line at a time. Base64 images and tool results can dwarf
    // the actual conversation. A partial UTF-8 tail is normal during a write.
    loop {
        bytes.clear();
        if reader
            .read_until(b'\n', &mut bytes)
            .map_err(|e| e.to_string())?
            == 0
        {
            break;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let payload = &row["payload"];
        let at = str_field(&row, "timestamp").and_then(parse_time);
        rollout.chat.start = rollout.chat.start.or(at);
        rollout.chat.end = at.or(rollout.chat.end);
        match str_field(&row, "type") {
            Some("session_meta") => {
                if str_field(payload, "session_id")
                    .or_else(|| str_field(payload, "id"))
                    .is_some_and(|id| id != rollout_id)
                {
                    return Err("Codex rollout belongs to another session".into());
                }
                rollout.chat.version = str_field(payload, "cli_version").map(mask);
                rollout.chat.branch = str_field(&payload["git"], "branch").map(mask);
            }
            Some("turn_context") => {
                if let Some(model) = str_field(payload, "model").map(mask)
                    && rollout.chat.model.as_ref() != Some(&model)
                {
                    rollout.chat.model = Some(model);
                    rollout.chat.last_usage = None;
                }
            }
            Some("event_msg") => rollout.event(payload, at, mask),
            Some("response_item") => rollout.tool(payload, at, mask),
            _ => {}
        }
    }
    // Retain indices until all parallel results have arrived.
    for turn in &mut rollout.chat.turns {
        turn.activity
            .retain(|row| row.kind != ActivityKind::Tool || row.detail.is_some());
        turn.tools = turn
            .activity
            .iter()
            .filter(|a| a.kind == ActivityKind::Tool)
            .count();
        turn.errors = turn.activity.iter().filter(|a| a.error).count();
    }
    if standing && !rollout.silent.is_empty() {
        rollout.fold_scheduled();
    }
    Ok(rollout.chat)
}

#[derive(Default)]
struct Rollout {
    chat: Conversation,
    /// Original turn numbers. Rollbacks and parallel calls need these
    /// indices intact until the entire rollout has been read.
    silent: HashSet<usize>,
    /// A call may finish after another call, or a steering prompt.
    calls: HashMap<String, (usize, usize)>,
    script: Script,
}

/// An exec and its waits can wrap several operations with unrelated ids.
/// Suppress the wrapper rows only when the rollout records the work itself.
#[derive(Default)]
struct Script {
    rows: Vec<(usize, usize)>,
    structured: bool,
}

impl Rollout {
    fn fold_scheduled(&mut self) {
        for mut turn in std::mem::take(&mut self.chat.turns) {
            if self.silent.contains(&turn.n)
                && super::is_silent_reply(&turn.final_text)
                && let Some(previous) = self.chat.turns.last_mut()
            {
                previous.activity.append(&mut turn.activity);
                previous.changed_files.append(&mut turn.changed_files);
                previous.tools += turn.tools;
                previous.errors += turn.errors;
                previous.assistant_msgs += turn.assistant_msgs;
                previous.thinking += turn.thinking;
                let run = previous.silent.get_or_insert_default();
                run.count += 1;
                run.last = turn.end;
            } else {
                turn.n = self.chat.turns.len() + 1;
                self.chat.turns.push(turn);
            }
        }
    }

    fn event(&mut self, p: &Value, at: Option<SystemTime>, mask: &dyn Fn(&str) -> String) {
        match str_field(p, "type").unwrap_or_default() {
            "user_message" => self.prompt(mask(str_field(p, "message").unwrap_or_default()), at),
            "agent_message" => {
                self.answer(p, mask(str_field(p, "message").unwrap_or_default()), at);
            }
            "item_completed" => {
                let item = &p["item"];
                match str_field(item, "type").unwrap_or_default() {
                    "CommandExecution" => self.completed(item, command(item, at, mask)),
                    "FileChange" => self.patch(item, at, mask),
                    "UserMessage" | "user_message" => self.prompt(mask(&content(item)), at),
                    "AgentMessage" | "agent_message" => self.answer(item, mask(&content(item)), at),
                    _ => {}
                }
            }
            "patch_apply_end" => self.patch(p, at, mask),
            "task_complete" | "turn_complete" => {
                if let Some(turn) = self.chat.turns.last_mut() {
                    turn.end = at.or(turn.end);
                    if let Some(answer) =
                        str_field(p, "last_agent_message").filter(|s| !s.is_empty())
                        && turn.final_text.is_empty()
                    {
                        let answer = mask(answer);
                        if turn.activity.last().and_then(|a| a.text.as_ref()) == Some(&answer) {
                            turn.activity.pop();
                        } else {
                            turn.assistant_msgs += 1;
                        }
                        turn.final_text = answer;
                    }
                    // Steering prompts open their own turn, so a person
                    // joining a scheduled task keeps the reply visible.
                    if super::is_scheduled_wake(&turn.user)
                        && super::is_silent_reply(&turn.final_text)
                    {
                        self.silent.insert(turn.n);
                    }
                }
                self.calls.clear();
                self.script = Script::default();
            }
            "turn_aborted" => {
                if let Some(turn) = self.chat.turns.last_mut() {
                    turn.end = at.or(turn.end);
                    turn.activity.push(activity(
                        ActivityKind::System,
                        "Turn interrupted".into(),
                        at,
                    ));
                }
                self.calls.clear();
                self.script = Script::default();
            }
            "thread_rolled_back" => {
                let n = usize::try_from(num(p, "num_turns")).unwrap_or(usize::MAX);
                self.chat
                    .turns
                    .truncate(self.chat.turns.len().saturating_sub(n));
                self.silent.retain(|n| *n <= self.chat.turns.len());
                self.calls.clear();
                self.script = Script::default();
                self.chat.last_usage = None;
            }
            "token_count" => self.usage(&p["info"]),
            "task_started" | "turn_started" => {
                self.chat.context_limit = budget(p).or(self.chat.context_limit);
            }
            _ => {}
        }
    }

    fn prompt(&mut self, text: String, at: Option<SystemTime>) {
        self.chat.turns.push(Turn {
            n: self.chat.turns.len() + 1,
            at,
            user: if text.trim().is_empty() {
                "[Attachment]".into()
            } else {
                text
            },
            ..Turn::default()
        });
    }

    fn answer(&mut self, p: &Value, text: String, at: Option<SystemTime>) {
        let Some(turn) = self.chat.turns.last_mut() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        turn.assistant_msgs += 1;
        demote_answer(turn);
        turn.end = at.or(turn.end);
        if p["phase"] == "commentary" {
            note(turn, text, at);
        } else {
            turn.final_text = text;
        }
    }

    // The totals are cumulative snapshots, including repeated snapshots
    // on rate limit updates. Cached input is a subset of input in Codex.
    fn usage(&mut self, info: &Value) {
        self.chat.context_limit = budget(info).or(self.chat.context_limit);
        if let Some(last) = info.get("last_token_usage").filter(|v| v.is_object()) {
            self.chat.last_usage = Some(tokens(last));
        }
        let Some(total) = info.get("total_token_usage").filter(|v| v.is_object()) else {
            return;
        };
        let now = tokens(total);
        let old = self.chat.usage;
        if let Some(model) = &self.chat.model {
            *self.chat.models.entry(model.clone()).or_default() += Usage {
                input: now.input.saturating_sub(old.input),
                cache_read: now.cache_read.saturating_sub(old.cache_read),
                output: now.output.saturating_sub(old.output),
                cache_create: 0,
            };
        }
        self.chat.usage = now;
    }

    fn completed(&mut self, item: &Value, row: Activity) {
        // Direct tools share an id with their completion. In code mode
        // only the surrounding exec/wait pair has the outer call id.
        let direct = str_field(item, "id")
            .or_else(|| str_field(item, "call_id"))
            .and_then(|id| self.calls.remove(id));
        if let Some((t, i)) = direct
            && !self.script.rows.contains(&(t, i))
        {
            self.chat.turns[t].activity[i] = row;
            return;
        }
        for (t, i) in self.script.rows.drain(..) {
            self.chat.turns[t].activity[i].detail = None;
        }
        self.script.structured = true;
        if let Some(turn) = self.chat.turns.last_mut() {
            demote_answer(turn);
            turn.activity.push(row);
        }
    }

    fn patch(&mut self, item: &Value, at: Option<SystemTime>, mask: &dyn Fn(&str) -> String) {
        let Some(turn) = self.chat.turns.last_mut() else {
            return;
        };
        let status = str_field(item, "status");
        let ok = item["success"]
            .as_bool()
            .unwrap_or(status == Some("completed"))
            && !matches!(status, Some("failed" | "declined"));
        let mut lines = Vec::new();
        if let Some(changes) = item["changes"].as_object() {
            for (path, change) in changes {
                let Some(kind @ ("add" | "update" | "delete")) = str_field(change, "type") else {
                    continue;
                };
                let path = mask(path);
                lines.push(format!("{kind} {path}"));
                if ok {
                    turn.changed_files.push(PathBuf::from(path));
                }
                if let Some(moved) = str_field(change, "move_path").map(mask) {
                    lines.push(format!("move to {moved}"));
                    if ok {
                        turn.changed_files.push(PathBuf::from(moved));
                    }
                }
            }
        }
        let summary = lines.first().map_or("Patch", String::as_str);
        let more = if lines.len() > 1 {
            format!(" (+{})", lines.len() - 1)
        } else {
            String::new()
        };
        let result = [
            status.unwrap_or(if ok { "completed" } else { "failed" }),
            str_field(item, "stdout").unwrap_or_default(),
            str_field(item, "stderr").unwrap_or_default(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        let mut row = activity(
            ActivityKind::Tool,
            format!("{}{}", short(summary, 120), more),
            at,
        );
        row.error = !ok;
        row.detail = Some(ToolDetail {
            name: "FileChange".into(),
            input: cap(&lines.join("\n"), DETAIL_CAP),
            result: cap(&mask(&result), DETAIL_CAP),
            path: None,
        });
        self.completed(item, row);
    }

    fn tool(&mut self, p: &Value, at: Option<SystemTime>, mask: &dyn Fn(&str) -> String) {
        let kind = str_field(p, "type").unwrap_or_default();
        let id = str_field(p, "call_id");
        if matches!(kind, "function_call_output" | "custom_tool_call_output") {
            if let Some((t, i)) = id.and_then(|id| self.calls.remove(id)) {
                attach_result(&mut self.chat.turns[t], i, p, mask);
            }
            return;
        }
        let n = self.chat.turns.len();
        let Some(turn) = self.chat.turns.last_mut() else {
            return;
        };
        let (name, input) = match kind {
            "function_call" => (
                str_field(p, "name").unwrap_or("Tool"),
                str_field(p, "arguments").unwrap_or_default().to_owned(),
            ),
            "custom_tool_call" => (
                str_field(p, "name").unwrap_or("Tool"),
                str_field(p, "input").unwrap_or_default().to_owned(),
            ),
            "web_search_call" => ("Web search", p["action"].to_string()),
            _ => return,
        };
        demote_answer(turn);
        let script = matches!(name, "exec" | "wait");
        if name != "wait" {
            self.script = Script::default();
        }
        if script {
            if self.script.structured {
                return;
            }
            self.script.rows.push((n - 1, turn.activity.len()));
        }
        let name = mask(name);
        let mut args = serde_json::from_str::<Value>(&input).unwrap_or_default();
        let input = if args.is_object() {
            mask_json(&mut args, mask);
            mask(&args.to_string())
        } else {
            mask(&input)
        };
        let summary = str_field(&args, "cmd")
            .or_else(|| str_field(&args, "query"))
            .or_else(|| {
                input
                    .lines()
                    .find_map(|line| line.strip_prefix("*** Update File: "))
            })
            .unwrap_or(&input);
        let mut row = activity(
            ActivityKind::Tool,
            format!("{name}  {}", short(&mask(summary), 120)),
            at,
        );
        row.detail = Some(ToolDetail {
            name,
            input: cap(&input, DETAIL_CAP),
            result: String::new(),
            path: None,
        });
        if let Some(id) = id {
            self.calls
                .insert(id.to_owned(), (n - 1, turn.activity.len()));
        }
        turn.activity.push(row);
    }
}

// JSON escaping can hide a quote or backslash in a configured secret.
fn mask_json(value: &mut Value, mask: &dyn Fn(&str) -> String) {
    match value {
        Value::String(s) => *s = mask(s),
        Value::Array(a) => a.iter_mut().for_each(|v| mask_json(v, mask)),
        Value::Object(o) => o.values_mut().for_each(|v| mask_json(v, mask)),
        _ => {}
    }
}

fn command(item: &Value, at: Option<SystemTime>, mask: &dyn Fn(&str) -> String) -> Activity {
    let args = item["command"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let cmd = match args.as_slice() {
        [_, "-c" | "-lc", script, ..] => mask(script),
        [] => "Command".into(),
        _ => mask(&args.join(" ")),
    };
    let input = if let Some(cwd) = str_field(item, "cwd") {
        format!("{}\n{cmd}", mask(cwd))
    } else {
        cmd.clone()
    };
    let code = item["exit_code"].as_i64();
    let status = str_field(item, "status").unwrap_or_default();
    let mut row = activity(ActivityKind::Tool, short(&cmd, 120), at);
    row.error = code.is_some_and(|n| n != 0) || matches!(status, "failed" | "declined");
    let result = str_field(item, "aggregated_output").unwrap_or_default();
    let outcome = code.map_or_else(|| mask(status), |n| format!("Exit {n}"));
    row.detail = Some(ToolDetail {
        name: "CommandExecution".into(),
        input: cap(&input, DETAIL_CAP),
        result: cap(&format!("{outcome}\n{}", mask(result)), DETAIL_CAP),
        path: None,
    });
    row
}

fn budget(p: &Value) -> Option<u64> {
    p["model_context_window"].as_u64().filter(|n| *n > 0)
}

fn tokens(v: &Value) -> Usage {
    let input = num(v, "input_tokens");
    let cached = num(v, "cached_input_tokens").min(input);
    Usage {
        input: input - cached,
        output: num(v, "output_tokens"),
        cache_read: cached,
        cache_create: 0,
    }
}

fn content(item: &Value) -> String {
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| str_field(part, "text"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn note(turn: &mut Turn, text: String, at: Option<SystemTime>) {
    let mut row = activity(ActivityKind::Text, short(&text, 140), at);
    row.text = Some(text);
    turn.activity.push(row);
}

fn demote_answer(turn: &mut Turn) {
    if !turn.final_text.is_empty() {
        let text = std::mem::take(&mut turn.final_text);
        note(turn, text, turn.end);
    }
}

fn attach_result(turn: &mut Turn, index: usize, p: &Value, mask: &dyn Fn(&str) -> String) {
    if turn.activity[index].detail.is_none() {
        return;
    }
    let out = &p["output"];
    let text = match out {
        Value::String(s) => mask(s),
        Value::Array(_) => mask(
            &out.as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| str_field(part, "text"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => mask(&out.to_string()),
    };
    let parsed = serde_json::from_str::<Value>(&text).unwrap_or_default();
    let status = parsed["metadata"]["exit_code"].as_i64().or_else(|| {
        text.lines().take(6).find_map(|l| {
            l.strip_prefix("Process exited with code ")?
                .parse::<i64>()
                .ok()
        })
    });
    let row = &mut turn.activity[index];
    row.error = status.is_some_and(|code| code != 0)
        || text.starts_with("apply_patch verification failed")
        || text.starts_with("Script failed");
    if let Some(detail) = &mut row.detail {
        // Custom tools wrap the readable result in a JSON envelope.
        let body = if parsed["metadata"].is_object() {
            str_field(&parsed, "output").unwrap_or(&text)
        } else {
            &text
        };
        detail.result = cap(&mask(body), DETAIL_CAP);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::adapters::transcript::AgentTranscripts;
    use crate::core::{ResumeHandle, file_refs};
    use crate::ports::transcript::TranscriptReader;

    fn handle(path: &Path) -> ResumeHandle {
        ResumeHandle::Codex {
            rollout_id: "ops-thread".into(),
            transcript: Some(path.into()),
        }
    }

    #[test]
    fn code_mode_shows_completed_operations_once_and_only_lists_applied_edits() {
        let h = handle(Path::new("tests/fixtures/codex-code-mode.jsonl"));
        let c = AgentTranscripts.read_standing(&h).unwrap();
        let t = &c.turns[0];
        assert_eq!((t.activity.len(), t.tools, t.errors), (3, 3, 2));
        assert_eq!(t.activity[0].line, "cargo test importer");
        let cmd = t.activity[0].detail.as_ref().unwrap();
        assert!(cmd.input.contains("/work/release"));
        assert!(cmd.result.contains("Exit 101"));
        assert!(cmd.result.contains("one failing assertion"));
        assert!(t.activity[0].error);
        assert_eq!(t.activity[1].line, "update /work/release/notes.md");
        assert!(!t.activity[1].error);
        assert!(t.activity[2].error);
        assert_eq!(
            file_refs::written_files(&c, Path::new("/elsewhere")),
            vec![Path::new("/work/release/notes.md")]
        );
        assert!(!format!("{t:?}").contains("tools."));
    }

    #[test]
    fn mixed_rollout_preserves_legacy_scripts_and_uses_structured_results_when_available() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(br#"{"type":"event_msg","payload":{"type":"user_message","message":"go"}}
{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"old","input":"legacy()"}}
{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"old","output":[{"type":"input_text","text":"Script failed"}]}}
{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"patch","input":"edit()"}}
{"type":"event_msg","payload":{"type":"patch_apply_end","success":true,"changes":{"/work/a":{"type":"add"},"/work/b":{"type":"delete"}}}}
{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"patch","output":[{"type":"input_text","text":"Script completed"}]}}
{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"new","input":"parallel()"}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"a","command":["git","status"],"exit_code":0,"status":"completed"}}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"b","command":["false"],"exit_code":1,"status":"completed"}}}
{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"new","output":[{"type":"input_text","text":"Script completed"}]}}
"#).unwrap();
        let c = AgentTranscripts.read(&handle(file.path())).unwrap();
        let t = &c.turns[0];
        assert_eq!((t.tools, t.errors), (4, 2));
        assert!(t.activity[0].line.contains("legacy()"));
        assert!(t.activity[0].error);
        assert_eq!(t.activity[2].line, "git status");
        assert!(t.activity[3].error);
        let files = file_refs::written_files(&c, Path::new("/"));
        assert_eq!(files.len(), 2);
        assert!(files.contains(&"/work/a".into()));
        assert!(files.contains(&"/work/b".into()));
    }

    #[test]
    fn escaped_secrets_are_masked_in_decoded_arguments_and_summaries() {
        use serde_json::json;
        let secret = r#"secret"with\slash"#;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let prompt = json!({"type":"event_msg","payload":{"type":"user_message","message":"go"}});
        writeln!(file, "{prompt}").unwrap();
        for key in ["cmd", "query"] {
            let args = json!({(key):format!("find {secret}")});
            let row = json!({"type":"response_item","payload":{
                "type":"function_call","name":"lookup","arguments":args.to_string()
            }});
            writeln!(file, "{row}").unwrap();
        }
        let c = AgentTranscripts
            .read_masked(&handle(file.path()), &|s| s.replace(secret, "***"))
            .unwrap();
        assert_eq!(c.turns[0].tools, 2);
        for row in &c.turns[0].activity {
            assert_eq!(row.line, "lookup  find ***");
            assert!(row.detail.as_ref().unwrap().input.contains("find ***"));
        }
        assert!(!format!("{c:?}").contains("secret"));
    }

    #[test]
    fn reads_messages_once_and_joins_parallel_tools_and_edits() {
        let h = handle(Path::new("tests/fixtures/codex-small.jsonl"));
        let c = AgentTranscripts.read(&h).unwrap();
        assert_eq!(AgentTranscripts.read_standing(&h).unwrap(), c);
        assert_eq!(c.turns.len(), 2);
        assert!(!format!("{c:?}").contains("INTERNAL ONLY"));
        let first = &c.turns[0];
        assert_eq!(first.assistant_msgs, 2);
        assert_eq!(first.tools, 3);
        assert_eq!(first.errors, 0);
        assert_eq!(first.activity[0].kind, ActivityKind::Text);
        let a = first.activity[1].detail.as_ref().unwrap();
        let b = first.activity[2].detail.as_ref().unwrap();
        assert!(a.result.contains("18 passed"));
        assert!(b.result.contains("## main"));
        assert!(first.final_text.starts_with("All 18"));
        assert_eq!(c.turns[1].user, "What still needs my attention?");
        assert!(c.turns[1].final_text.contains("**D1**"));
        assert_eq!(c.context_tokens(), Some(28_000));
        assert_eq!(c.context_limit, Some(272_000));
        assert_eq!(c.usage.input, 28_000);
        assert_eq!(c.usage.cache_read, 45_000);
        assert_eq!(c.models["gpt-5-codex"], c.usage);
        assert_eq!(
            file_refs::written_files(&c, Path::new("/project")),
            vec![Path::new("/project/handoff.md")]
        );
        assert!(AgentTranscripts.clone_all(&h).is_err());
    }

    #[test]
    fn reads_through_an_incomplete_tail_and_observes_the_next_write() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(
            br#"{"type":"event_msg","payload":{"type":"user_message","message":"go"}}
"#,
        )
        .unwrap();
        file.write_all(br#"{"type":"event_msg","payload":{"type":"agent_message","message":""#)
            .unwrap();
        file.write_all(b"\xc3").unwrap();
        let h = handle(file.path());
        let first = AgentTranscripts.version(&h).unwrap();
        let c = AgentTranscripts.read(&h).unwrap();
        assert!(c.turns[0].final_text.is_empty());
        file.write_all(b"\xa9\"}}\n").unwrap();
        assert_ne!(AgentTranscripts.version(&h).unwrap(), first);
        let c = AgentTranscripts.read(&h).unwrap();
        assert_eq!(c.turns[0].final_text, "é");
    }

    #[test]
    fn masks_before_truncation_and_never_shows_private_context() {
        use serde_json::json;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let long = format!("{}private-value", "z".repeat(DETAIL_CAP - 8));
        for row in [
            json!({"type":"event_msg","payload":{"type":"user_message","message":"private-value"}}),
            json!({"type":"response_item","payload":{
                "type":"function_call","call_id":"a","name":"read","arguments":long
            }}),
            json!({"type":"response_item","payload":{
                "type":"function_call_output","call_id":"a","output":long
            }}),
            json!({"type":"event_msg","payload":{
                "type":"agent_message","message":"private-value"
            }}),
        ] {
            writeln!(file, "{row}").unwrap();
        }
        let h = handle(file.path());
        let c = AgentTranscripts
            .read_standing_masked(&h, &|s| s.replace("private-value", "***"))
            .unwrap();
        assert_eq!(c.turns[0].user, "***");
        assert_eq!(c.turns[0].final_text, "***");
        assert!(!format!("{c:?}").contains("private"));
    }

    #[test]
    fn scheduled_codex_wakes_fold_only_after_completion_and_only_on_standing_reads() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let h = handle(file.path());
        let task = crate::core::schedules::wake_prompt("check status");
        let user = |text: &str| serde_json::json!({"type":"user_message","message":text});
        let complete =
            |text: &str| serde_json::json!({"type":"task_complete","last_agent_message":text});
        let mut append = |payload: Value| {
            writeln!(
                file,
                "{}",
                serde_json::json!({"type":"event_msg","payload":payload})
            )
            .unwrap();
        };
        append(user("watch"));
        append(complete("Watching."));
        append(user(&task));
        append(serde_json::json!({"type":"agent_message","message":"NO_UPDATE"}));
        assert_eq!(AgentTranscripts.read_standing(&h).unwrap().turns.len(), 2);
        append(complete("NO_UPDATE"));
        append(user(&task));
        append(complete("Build failed."));
        append(user(&task));
        append(user("what happened?"));
        append(complete("NO_UPDATE"));
        let plain = AgentTranscripts.read(&h).unwrap();
        assert_eq!(plain.turns.len(), 5);
        let c = AgentTranscripts.read_standing(&h).unwrap();
        assert_eq!(c.turns.len(), 4);
        assert_eq!(c.turns[0].final_text, "Watching.");
        assert_eq!(c.turns[0].silent.as_ref().unwrap().count, 1);
        assert_eq!(c.turns[1].final_text, "Build failed.");
        assert_eq!(c.turns[3].n, 4);
        assert_eq!(c.turns[3].final_text, "NO_UPDATE");
    }

    #[test]
    fn failure_rollback_and_repeated_usage_snapshots() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(
            br#"{"type":"event_msg","payload":{"type":"user_message","message":"one"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"bad","arguments":"{}"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"bad","output":"Process exited with code 1\nOutput:failed"}}
{"type":"event_msg","payload":{"type":"turn_aborted"}}
{"type":"event_msg","payload":{"type":"user_message","message":"removed"}}
{"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":1}}
{"type":"turn_context","payload":{"model":"first"}}
{"type":"event_msg","payload":{"type":"user_message","message":"retry"}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"output_tokens":15}}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"output_tokens":15}}}}
{"type":"turn_context","payload":{"model":"second"}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"output_tokens":20}}}}
{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"done"}}
"#,
        )
        .unwrap();
        let c = AgentTranscripts.read(&handle(file.path())).unwrap();
        assert_eq!(c.turns.len(), 2);
        assert_eq!(c.turns[0].errors, 1);
        assert_eq!(c.turns[1].user, "retry");
        assert_eq!(c.turns[1].final_text, "done");
        assert_eq!(c.usage.output, 20);
        assert_eq!(c.models["first"].output, 15);
        assert_eq!(c.models["second"].output, 5);
    }

    #[test]
    fn refuses_a_rollout_bound_to_another_id() {
        let path = Path::new("tests/fixtures/codex-small.jsonl");
        assert!(read(path, "other", &str::to_owned, false).is_err());
    }
}
