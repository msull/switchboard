//! Dev aid: `SWITCHBOARD_SCRIPT=<file>` dispatches one action per line
//! after startup, so the real app can be put into a known state without
//! clicking. The README's Dev aids section lists every line.
//! Blank lines and `#` comments are ignored; unknown lines are logged.
//! A name, path or value with spaces goes in double quotes: a word that
//! starts with `"` runs to the next `"` followed by whitespace or the
//! line's end. There is no escape, and any other `"` is an ordinary
//! character. A line's free-text tail keeps its quotes (see `words`).

use std::path::PathBuf;

use crate::app::SwitchboardApp;
use crate::core::{
    AgentKind, AppAction, EnvVar, KindGroup, Launch, PinTarget, ProjectId, RecordId, SecretScope,
    SessionKind, SetId, SetRule, SideTab, SpaceId,
};
use crate::ports::controller::ControllerEvent;

pub fn run(app: &mut SwitchboardApp, text: &str) {
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words = words(line);
        if let Err(e) = step(app, &words) {
            // The line can hold message text, which the log file keeps;
            // the developer running the script still sees it on stderr.
            eprintln!("switchboard script: {}", report(&words, line, &e));
            log::warn!("{}", log_text(n + 1, &words));
        }
    }
}

/// What the log keeps of a failed line: its number and command word.
fn log_text(number: usize, words: &[&str]) -> String {
    let command = words.first().copied().unwrap_or("");
    format!("script: line {number} ({command}) failed; the line and its error are on stderr")
}

/// A line cut into words. A word that starts with `"` and has a `"`
/// followed by whitespace or the line's end is one word, spaces kept;
/// any other `"` is an ordinary character, and there is no escape.
/// Quotes are taken off the words before the line's free-text tail
/// (`tail_start`); the tail's words keep theirs, so `sh -c "sleep 1"`
/// reaches the shell as written. Inside a quoted stretch of a tail, runs
/// of spaces are kept rather than collapsed.
fn words(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        let end = quoted_len(rest)
            .unwrap_or_else(|| rest.find(char::is_whitespace).unwrap_or(rest.len()));
        out.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    let tail = out.first().map_or(0, |first| tail_start(first));
    for word in out.iter_mut().take(tail) {
        let w: &str = word;
        if w.len() >= 2 && w.starts_with('"') && w.ends_with('"') {
            *word = &w[1..w.len() - 1];
        }
    }
    out
}

/// The length of the quoted word `s` starts with, quotes included: from
/// its opening `"` to the first `"` followed by whitespace or the end.
fn quoted_len(s: &str) -> Option<usize> {
    let body = s.strip_prefix('"')?;
    let mut from = 0;
    while let Some(i) = body[from..].find('"') {
        let close = from + i;
        let after = &body[close + 1..];
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            return Some(close + 2);
        }
        from = close + 1;
    }
    None
}

/// The index of the first word of a line's free-text tail, which keeps
/// its quotes; a line without a tail has every word unquoted.
fn tail_start(first: &str) -> usize {
    match first {
        "review-object" => 1,
        "send" | "review-file" | "show-message" | "item-open" | "item-message" => 2,
        "new-service" | "item-other" | "item-detail" | "item-done" => 3,
        _ => usize::MAX,
    }
}

/// The warning for a line that failed. A `set-secret` line holds a
/// secret, and its error may quote it, so neither is logged.
fn report(words: &[&str], line: &str, err: &str) -> String {
    if words.first() == Some(&"set-secret") {
        return "set-secret failed (line not logged, it holds a secret): \
                set-secret <project> <name> <value>"
            .to_owned();
    }
    format!("{line}: {err}")
}

/// The first words of the lines `settings_step` takes.
const SETTINGS_WORDS: &[&str] = &[
    "set-env",
    "set-secret",
    "dotenv",
    "environment",
    "config",
    "env-setup",
    "pairing",
    "pairing-agent",
    "remote-devices",
    "paired-hosts",
    "remote-listen",
    "restart-tmux-server",
];

/// The working-set width the script's set lines use, in grid units.
const COLUMNS: u32 = 24;

/// A copy of the project's environment to change and send back.
fn project_env(app: &SwitchboardApp, id: ProjectId) -> crate::core::ProjectEnv {
    app.core()
        .workspace(id)
        .map(|w| w.project.env.clone())
        .unwrap_or_default()
}

fn project(app: &SwitchboardApp, name: &str) -> Result<(ProjectId, PathBuf), String> {
    app.core()
        .workspaces()
        .iter()
        .find(|w| w.project.name == name)
        .map(|w| (w.project.id, w.project.root.clone()))
        .ok_or_else(|| format!("no project {name}"))
}

fn session(app: &SwitchboardApp, name: &str) -> Result<RecordId, String> {
    app.core()
        .workspaces()
        .iter()
        .flat_map(|w| &w.sessions)
        .find(|s| s.name == name)
        .map(|s| s.id)
        .ok_or_else(|| format!("no session {name}"))
}

fn new_session(
    app: &mut SwitchboardApp,
    proj: &str,
    name: &str,
    kind: SessionKind,
    launch: Launch,
) -> Result<(), String> {
    let (project, cwd) = project(app, proj)?;
    app.dispatch(AppAction::NewSession {
        project,
        name: name.to_owned(),
        kind,
        cwd,
        launch,
        outputs: Vec::new(),
    });
    Ok(())
}

/// The lines `working_set_step` handles, kept out of `step` for length.
const EXTRA_LINES: &[&str] = &[
    "switchboard",
    "working-set",
    "new-working-set",
    "clone-working-set",
    "rename-working-set",
    "delete-working-set",
    "add-to-working-set",
    "add-file-to-working-set",
    "add-document-to-working-set",
    "arrange",
    "show-message",
    "clone-session",
    "discard-to",
    "undo-discard",
    "open-terminal",
    "update-check",
    "lan-refused",
    "dismiss-lan-notice",
    "prompt-box",
    "prompt-ai-row",
    "prompt-toast",
    "theme",
    "sleep",
    "standing-new",
    "standing-restart",
    "standing-remote-control",
    "item-open",
    "item-other",
    "item-message",
    "item-detail",
    "item-done",
    "item-unfold",
    "item-closed",
    "add-items-to-working-set",
    "set-layout",
    "carousel-pane-document",
    "carousel-pane-edited",
    "carousel-pane-tickets",
    "session-pane-document",
    "session-pane-edited",
    "session-pane-tickets",
    "pane-ticket",
    "activate-card",
    "place-file-card",
    "set-pane-widths",
];

/// The lines `review_step` handles.
const REVIEW_LINES: &[&str] = &[
    "review-plan",
    "show-review",
    "review-file",
    "review-continue",
    "review-object",
    "review-finalize",
    "show-artifact",
    "show-dispatch",
    "dispatch-runner-start",
    "dispatch-runner-stop",
    "dispatch-runner-restart",
    "show-ticket",
    "close-ticket",
    "ticket-tab",
    "ticket-diff",
    "pop-out",
    "close-pop-out",
    "files-root",
    "zoom",
    "place-pop-out",
    "place-card",
];

/// The rule-set lines `rule_set_step` handles.
const RULE_SET_LINES: &[&str] = &[
    "new-recent-set",
    "set-hours",
    "running-only",
    "card-scale",
    "dismiss-from-set",
    "show-unattended",
    "show-kind",
];

/// Rule sets: make one, change its hours, its running-only toggle, its
/// card size or its filters, dismiss a session from it.
fn rule_set_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        // A rule set of the sessions active in the last `hours`, in the
        // active workspace, named by the rest of the line if given.
        ["new-recent-set", hours, name @ ..] => {
            let hours: u32 = hours.parse().map_err(|_| "bad hours")?;
            let name = (!name.is_empty()).then(|| name.join(" "));
            app.dispatch(AppAction::NewRuleSet {
                name,
                rule: SetRule::recent(hours),
            });
        }
        // A set's name may hold spaces ("Recent sessions 2"), so it is
        // every word between the line's first and last.
        ["set-hours", name @ .., hours] if !name.is_empty() => {
            let set = working_set(app, &name.join(" "))?;
            let hours: u32 = hours.parse().map_err(|_| "bad hours")?;
            app.dispatch(AppAction::SetRuleHours { set, hours });
        }
        ["running-only", name @ .., on_off] if !name.is_empty() => {
            let set = working_set(app, &name.join(" "))?;
            let on = on_off_word(on_off)?;
            app.dispatch(AppAction::SetRuleRunningOnly { set, on });
        }
        // `on` lists Dispatch's unattended sessions, unlighting the
        // set's Hide pill.
        ["show-unattended", name @ .., on_off] if !name.is_empty() => {
            let set = working_set(app, &name.join(" "))?;
            let show = on_off_word(on_off)?;
            app.dispatch(AppAction::SetRuleShowUnattended { set, show });
        }
        ["show-kind", name @ .., kind, on_off] if !name.is_empty() => {
            let set = working_set(app, &name.join(" "))?;
            let kind = match *kind {
                "agents" => KindGroup::Agents,
                "shells" => KindGroup::Shells,
                "services" => KindGroup::Services,
                "commands" => KindGroup::Commands,
                _ => return Err("bad kind: agents|shells|services|commands".into()),
            };
            let show = on_off_word(on_off)?;
            app.dispatch(AppAction::SetRuleKindShown { set, kind, show });
        }
        ["card-scale", name @ .., percent] if !name.is_empty() => {
            let set = working_set(app, &name.join(" "))?;
            let scale: u32 = percent.parse().map_err(|_| "bad percent")?;
            app.dispatch(AppAction::SetRuleCardScale { set, scale });
        }
        ["dismiss-from-set", name @ .., record] if !name.is_empty() => {
            let set = working_set(app, &name.join(" "))?;
            let record = session(app, record)?;
            app.dispatch(AppAction::DismissFromSet { set, record });
        }
        _ => return Err(format!("unknown line: {}", w.join(" "))),
    }
    Ok(())
}

fn on_off_word(word: &str) -> Result<bool, String> {
    match word {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("bad on|off".into()),
    }
}

/// The workspace lines `space_step` handles, and the controller's.
const SPACE_LINES: &[&str] = &[
    "new-workspace",
    "workspace",
    "workspace-global",
    "move-project",
    "move-working-set",
    "controller",
];

/// Workspaces: make one, work in one, move a project or set into one.
/// Names may have spaces: the rest of the line is the name. Also
/// `controller <event>`, a controller input as if it had arrived.
fn space_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["new-workspace", name @ ..] => app.dispatch(AppAction::NewSpace(name.join(" "))),
        ["workspace", name @ ..] => {
            let id = space(app, &name.join(" "))?;
            app.dispatch(AppAction::ShowSpace(id));
        }
        // No name resolves to the global space, so a real workspace may
        // be called anything and nothing can be moved into global.
        ["workspace-global"] => app.dispatch(AppAction::ShowSpace(SpaceId::GLOBAL)),
        ["move-project", p, name @ ..] => {
            let (pid, _) = project(app, p)?;
            let id = space(app, &name.join(" "))?;
            app.dispatch(AppAction::MoveProjectToSpace(pid, id));
        }
        ["controller", line] => {
            let event =
                ControllerEvent::parse(line).ok_or_else(|| format!("controller: {line}"))?;
            app.dispatch(AppAction::Controller(event));
        }
        ["move-working-set", set, name @ ..] => {
            let set = working_set(app, set)?;
            let id = space(app, &name.join(" "))?;
            app.dispatch(AppAction::MoveSetToSpace(set, id));
        }
        _ => return Err(format!("unknown line: {}", w.join(" "))),
    }
    Ok(())
}

/// The plan review lines, kept out of `step` for length.
fn review_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["pop-out", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::PopOut(id));
        }
        ["close-pop-out", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::ClosePopout(id));
        }
        ["files-root", p, rel] => {
            let (id, _) = project(app, p)?;
            let dir = (*rel != ".").then(|| PathBuf::from(rel));
            app.dispatch(AppAction::SetFileRoot(id, dir));
        }
        ["zoom", percent, monitor @ ..] => {
            let percent = percent.parse().map_err(|_| "zoom: percent".to_owned())?;
            app.dispatch(AppAction::SetMonitorZoom(monitor.join(" "), percent));
        }
        // A session's card on the named set, in grid units.
        ["place-card", set, name, left, top, width, height] => {
            let set = working_set(app, set)?;
            let id = session(app, name)?;
            let num = |v: &str| v.parse::<u32>().map_err(|_| format!("place-card: {v}"));
            app.dispatch(AppAction::PlacePin {
                set,
                target: PinTarget::Session(id),
                rect: crate::core::GridRect {
                    x: num(left)?,
                    y: num(top)?,
                    w: num(width)?,
                    h: num(height)?,
                },
            });
        }
        ["place-pop-out", name, left, top, width, height] => {
            let id = session(app, name)?;
            let num = |v: &str| v.parse::<i32>().map_err(|_| format!("place-pop-out: {v}"));
            let frame = crate::core::WindowFrame {
                x: num(left)?,
                y: num(top)?,
                w: num(width)?,
                h: num(height)?,
                monitor: String::new(),
            };
            app.dispatch(AppAction::PopoutMoved(id, frame));
        }
        ["review-plan", name, path] => {
            let source = session(app, name)?;
            app.dispatch(AppAction::StartWorkflow {
                source,
                plan: PathBuf::from(path),
                definition: crate::core::BUILTIN_WORKFLOW.into(),
            });
        }
        ["show-review"] => {
            let id = newest_review(app)?;
            app.dispatch(AppAction::ShowWorkflow(id));
        }
        ["show-dispatch"] => app.dispatch(AppAction::ShowDispatch),
        ["dispatch-runner-start"] => app.dispatch(AppAction::DispatchRunnerStart),
        ["dispatch-runner-stop"] => app.dispatch(AppAction::DispatchRunnerStop),
        ["dispatch-runner-restart"] => app.dispatch(AppAction::DispatchRunnerRestart),
        ["show-ticket", id] => app.dispatch(AppAction::ShowTicket((*id).to_owned())),
        ["close-ticket", id] => close_ticket(app, id)?,
        ["ticket-tab", id, tab] => ticket_tab(app, id, tab)?,
        ["ticket-diff", id, lane, path] => ticket_diff(app, id, lane, path)?,
        ["review-continue"] => {
            let id = newest_review(app)?;
            app.dispatch(AppAction::ContinueWorkflow(id));
        }
        ["review-object", text @ ..] => review_object(app, &text.join(" "))?,
        ["review-finalize"] => {
            let id = newest_review(app)?;
            app.dispatch(AppAction::FinalizeWorkflow(id));
        }
        ["review-file", which, text @ ..] => {
            let id = newest_review(app)?;
            let run = app.core().workflow(id).ok_or("no review")?;
            let round = run.current().ok_or("no round")?;
            let path = match *which {
                "feedback" => round.feedback.clone(),
                "response" => round.response.clone(),
                _ => return Err("review-file feedback|response".into()),
            };
            let body = format!("{}\n", text.join(" "));
            std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        ["show-artifact", name, index] => {
            let id = session(app, name)?;
            let index: usize = index.parse().map_err(|_| "bad index")?;
            app.ui_state
                .run_modes
                .insert(id, crate::ui::runs::RunCardMode::Artifact(index));
        }
        _ => return Err("unknown review line".into()),
    }
    Ok(())
}

/// The ticket's Changes tab with one file's diff open under its row.
fn ticket_diff(app: &mut SwitchboardApp, id: &str, lane: &str, path: &str) -> Result<(), String> {
    ticket_tab(app, id, "changes")?;
    app.ui_state
        .ticket_diff_open
        .insert((id.to_owned(), lane.to_owned()), path.to_owned());
    Ok(())
}

/// The ticket's page with its close confirmation open. The dialog
/// stands only while the core has the ticket and offers its close, and
/// the script runs before the first frame has asked Dispatch for
/// anything, so the status is fetched here first. With the Dispatch
/// window open, the page goes there, where the dialog is drawn.
fn close_ticket(app: &mut SwitchboardApp, id: &str) -> Result<(), String> {
    if !app.await_dispatch_status(std::time::Duration::from_secs(10)) {
        return Err("no status from Dispatch".into());
    }
    if app.core().settings().dispatch_window.is_some() {
        app.ui_state.dispatch_window_ticket = Some(id.to_owned());
    } else {
        app.dispatch(AppAction::ShowTicket(id.to_owned()));
    }
    let window = app.ui_state.dispatch_window_ticket.as_deref();
    if !app.core().close_dialog_stands(id, window) {
        return Err(format!("ticket {id} is not offered a close"));
    }
    app.ui_state.confirm_close_ticket = Some(id.to_owned());
    Ok(())
}

/// The ticket's page on one of its tabs. Like `close-ticket`, the
/// status is fetched first, since the script runs before any frame has
/// asked Dispatch for it.
fn ticket_tab(app: &mut SwitchboardApp, id: &str, tab: &str) -> Result<(), String> {
    let tab = crate::ui::ticket::TicketTab::parse(tab)
        .ok_or("ticket-tab <id> timeline|issue|plan|notes|review|changes|usage")?;
    if !app.await_dispatch_status(std::time::Duration::from_secs(10)) {
        return Err("no status from Dispatch".into());
    }
    if app.core().settings().dispatch_window.is_some() {
        app.ui_state.dispatch_window_ticket = Some(id.to_owned());
    } else {
        app.dispatch(AppAction::ShowTicket(id.to_owned()));
    }
    app.ui_state.dispatch_ticket_tabs.insert(id.to_owned(), tab);
    Ok(())
}

/// The owner's objection to the newest review, as its next round.
fn review_object(app: &mut SwitchboardApp, text: &str) -> Result<(), String> {
    let id = newest_review(app)?;
    let rounds = app.core().workflow(id).ok_or("no review")?.rounds.len();
    // `ObjectWorkflow` names its round and the core refuses any but the
    // next, as it would a stale request from Dispatch; the script names
    // the next one rather than deciding it.
    app.dispatch(AppAction::ObjectWorkflow {
        run: id,
        round: u32::try_from(rounds + 1).map_err(|e| e.to_string())?,
        text: text.to_owned(),
    });
    Ok(())
}

fn newest_review(app: &SwitchboardApp) -> Result<crate::core::WorkflowId, String> {
    app.core()
        .workflows()
        .max_by_key(|r| r.created)
        .map(|r| r.id)
        .ok_or_else(|| "no plan review".to_owned())
}

fn space(app: &SwitchboardApp, name: &str) -> Result<SpaceId, String> {
    app.core()
        .spaces()
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.id)
        .ok_or_else(|| format!("no workspace {name}"))
}

fn working_set(app: &SwitchboardApp, name: &str) -> Result<SetId, String> {
    app.core()
        .working_sets()
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.id)
        .ok_or_else(|| format!("no working set {name}"))
}

/// The set named by the rest of a line, if any is.
fn set_name(words: &[&str]) -> Option<String> {
    (!words.is_empty()).then(|| words.join(" "))
}

fn add_to_set(
    app: &mut SwitchboardApp,
    name: Option<&str>,
    target: PinTarget,
) -> Result<(), String> {
    let set = match name {
        Some(name) => Some(working_set(app, name)?),
        None => app.core().working_sets().first().map(|s| s.id),
    };
    match set {
        Some(set) => app.dispatch(AppAction::AddToWorkingSet {
            set,
            target,
            columns: COLUMNS,
        }),
        None => app.dispatch(AppAction::NewWorkingSet {
            name: None,
            clone_of: None,
            with: Some(target),
            columns: COLUMNS,
        }),
    }
    Ok(())
}

/// A session and one of its turns, with that turn's prompt (empty when
/// the conversation is not loaded yet).
fn turn_of(
    app: &SwitchboardApp,
    name: &str,
    turn: &str,
) -> Result<(RecordId, usize, String), String> {
    let id = session(app, name)?;
    let before: usize = turn.parse().map_err(|_| "bad turn number")?;
    let prompt = app
        .conversations
        .get(id)
        .and_then(|c| c.turns.iter().find(|t| t.n == before))
        .map(|t| t.user.clone())
        .unwrap_or_default();
    Ok((id, before, prompt))
}

/// The local network lines. `lan-refused <target> reached|failed` is a
/// refused connect as `switchboard-mcp` would report it: whether
/// `/usr/bin/nc` reached the target or failed too. `dismiss-lan-notice`
/// hides the notice's toast for this run; Settings keeps the finding.
fn lan_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["lan-refused", target, control] => {
            let control = match *control {
                "reached" => true,
                "failed" => false,
                _ => return Err("bad control: reached|failed".into()),
            };
            app.dispatch(AppAction::LanRefused {
                target: (*target).to_owned(),
                control,
            });
        }
        ["dismiss-lan-notice"] => app.dispatch(AppAction::DismissLanNotice),
        _ => return Err("lan-refused <target> reached|failed | dismiss-lan-notice".into()),
    }
    Ok(())
}

/// The lines `card_step` takes.
const CARD_LINES: &[&str] = &[
    "add-items-to-working-set",
    "add-document-to-working-set",
    "set-layout",
    "carousel-pane-document",
    "carousel-pane-edited",
    "carousel-pane-tickets",
    "session-pane-document",
    "session-pane-edited",
    "session-pane-tickets",
    "pane-ticket",
    "activate-card",
    "place-file-card",
    "set-pane-widths",
];

/// The Prompt Box editor of the session called `name`, for the
/// `prompt-ai-row` and `prompt-toast` dev lines.
fn prompt_of<'a>(
    app: &'a mut SwitchboardApp,
    name: &str,
) -> Result<&'a mut promptbox::Editor, String> {
    let id = session(app, name)?;
    app.prompt_editor(id)
        .ok_or_else(|| format!("{name} has no prompt"))
}

/// The working-set lines (show it, put a session on it by name, put a
/// file on it by project and relative path), the message dialog, the
/// theme, and sleep: what did not fit in `step`.
fn working_set_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["switchboard"] => app.dispatch(AppAction::ShowSwitchboard),
        ["open-terminal", on] => {
            app.dispatch(AppAction::SetOpenTerminalOnLaunch(*on == "on"));
        }
        ["update-check", on] => app.dispatch(AppAction::SetCheckForUpdates(*on == "on")),
        ["lan-refused" | "dismiss-lan-notice", ..] => lan_step(app, w)?,
        ["prompt-box", on] => app.dispatch(AppAction::SetPromptBox(*on == "on")),
        ["prompt-ai-row", name, on] => prompt_of(app, name)?.show_ai_row = *on == "on",
        // The crate has no public toast setter, so the toast comes from
        // Copy through its own path ("Copied", or "Nothing to copy").
        ["prompt-toast", name] => {
            prompt_of(app, name)?.dispatch(promptbox::core::AppAction::CopyPrompt);
        }
        ["clone-session", name, turn] => {
            let (id, before, prompt) = turn_of(app, name, turn)?;
            app.dispatch(AppAction::CloneSession { id, before, prompt });
        }
        ["discard-to", name, turn] => {
            let (id, before, prompt) = turn_of(app, name, turn)?;
            app.dispatch(AppAction::DiscardTo { id, before, prompt });
        }
        ["undo-discard", name] => {
            let id = session(app, name)?;
            app.dispatch(AppAction::UndoDiscard(id));
        }
        ["sleep", secs] => {
            let secs: u64 = secs.parse().map_err(|_| "bad sleep")?;
            std::thread::sleep(std::time::Duration::from_secs(secs));
            app.poll_now();
        }
        ["theme", mode] => app.dispatch(AppAction::SetTheme(match *mode {
            "dark" => crate::core::ThemeMode::Dark,
            "light" => crate::core::ThemeMode::Light,
            _ => crate::core::ThemeMode::Auto,
        })),
        // `working-set` alone shows the first set (made if none);
        // with a name, that set.
        ["working-set"] => match app.core().working_sets().first() {
            Some(set) => app.dispatch(AppAction::ShowWorkingSet(set.id)),
            None => app.dispatch(AppAction::NewWorkingSet {
                name: None,
                clone_of: None,
                with: None,
                columns: COLUMNS,
            }),
        },
        ["working-set", name] => {
            let id = working_set(app, name)?;
            app.dispatch(AppAction::ShowWorkingSet(id));
        }
        ["new-working-set", name] => app.dispatch(AppAction::NewWorkingSet {
            name: Some((*name).to_owned()),
            clone_of: None,
            with: None,
            columns: COLUMNS,
        }),
        ["clone-working-set", name] => {
            let id = working_set(app, name)?;
            app.dispatch(AppAction::NewWorkingSet {
                name: None,
                clone_of: Some(id),
                with: None,
                columns: COLUMNS,
            });
        }
        ["rename-working-set", name, to] => {
            let set = working_set(app, name)?;
            app.dispatch(AppAction::RenameWorkingSet {
                set,
                name: (*to).to_owned(),
            });
        }
        ["delete-working-set", name] => {
            let id = working_set(app, name)?;
            app.dispatch(AppAction::DeleteWorkingSet(id));
        }
        ["arrange", on] => app.ui_state.arrange.on = *on == "on",
        // The message dialog with `text` (`\n` for a line break), raw
        // or rendered.
        ["show-message", mode, text @ ..] => {
            app.ui_state.raw_message = Some(text.join(" ").replace("\\n", "\n"));
            app.ui_state.message_view = if *mode == "rendered" {
                crate::ui::dialogs::MessageView::Rendered
            } else {
                crate::ui::dialogs::MessageView::Raw
            };
        }
        // Onto the named set, or the first one (made if none).
        // A set's name may hold spaces, quoted or not: the rest of the line.
        ["add-to-working-set", n, set @ ..] => {
            let id = session(app, n)?;
            add_to_set(app, set_name(set).as_deref(), PinTarget::Session(id))?;
        }
        ["add-file-to-working-set", p, rel, set @ ..] => {
            let (id, _) = project(app, p)?;
            add_to_set(
                app,
                set_name(set).as_deref(),
                PinTarget::File(id, PathBuf::from(rel)),
            )?;
        }
        [word, ..] if word.starts_with("standing-") => standing_step(app, w)?,
        [word, ..] if word.starts_with("item-") => item_step(app, w)?,
        [word, ..] if CARD_LINES.contains(word) => card_step(app, w)?,
        _ => return Err(format!("unknown line: {}", w.join(" "))),
    }
    Ok(())
}

/// The carousel: a set's layout, the shown card, and a side pane of it
/// opened with a document or the shown session's edited files. The
/// carousel's pane lines work on the set on screen, else the first, except
/// `set-pane-widths`, which takes a named set; the session lines work on
/// the named session's own view.
fn carousel_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["set-layout", layout, name @ ..] => {
            let layout = match *layout {
                "grid" => crate::core::SetLayout::Grid,
                "carousel" => crate::core::SetLayout::Carousel,
                other => return Err(format!("grid or carousel, got {other}")),
            };
            let set = match name.first() {
                Some(_) => working_set(app, &name.join(" "))?,
                None => shown_set(app)?,
            };
            app.dispatch(AppAction::SetSetLayout { set, layout });
        }
        ["carousel-pane-document", side, p, rel] => {
            let (project, root) = project(app, p)?;
            pane_content(
                app,
                slot(side)?,
                crate::core::PaneContent::Document(crate::core::ActiveDocument {
                    project,
                    path: root.join(rel),
                }),
            )?;
        }
        ["carousel-pane-edited", side] => {
            pane_content(app, slot(side)?, crate::core::PaneContent::Edited)?;
        }
        // A session view's own pane, whether or not it is on screen.
        ["session-pane-document", name, side, p, rel] => {
            let record = session(app, name)?;
            let (project, root) = project(app, p)?;
            app.dispatch(AppAction::SetSessionPaneContent {
                record,
                slot: slot(side)?,
                content: Some(crate::core::PaneContent::Document(
                    crate::core::ActiveDocument {
                        project,
                        path: root.join(rel),
                    },
                )),
            });
        }
        ["session-pane-edited", name, side] => {
            let record = session(app, name)?;
            app.dispatch(AppAction::SetSessionPaneContent {
                record,
                slot: slot(side)?,
                content: Some(crate::core::PaneContent::Edited),
            });
        }
        // The named set's pane widths, in thousandths of the view's width
        // as stored; the core keeps them in range.
        ["set-pane-widths", set, left, right] => {
            let set = working_set(app, set)?;
            let num = |v: &str| {
                v.parse::<u32>()
                    .map_err(|_| format!("set-pane-widths: {v}"))
            };
            let (left, right) = (num(left)?, num(right)?);
            for (slot, permille) in [
                (crate::core::PaneSlot::Left, left),
                (crate::core::PaneSlot::Right, right),
            ] {
                app.dispatch(AppAction::SetCarouselBar {
                    set,
                    slot,
                    permille,
                });
            }
        }
        // The session named becomes the shown card of the set on screen.
        ["activate-card", name] => {
            let id = session(app, name)?;
            let set = shown_set(app)?;
            app.dispatch(AppAction::ActivateCard {
                set,
                target: PinTarget::Session(id),
            });
        }
        _ => return Err(format!("unknown line: {}", w.join(" "))),
    }
    Ok(())
}

/// The tickets side panes: one opened on the shown card or on a named
/// session's own view, and the ticket a project's panes show.
fn tickets_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        // A Dispatch project's tickets on this Mac. The script runs before
        // any frame asked Dispatch for its status, so it is fetched first.
        ["carousel-pane-tickets", side, project @ ..] if !project.is_empty() => {
            let content = tickets_of(app, &project.join(" "))?;
            pane_content(app, slot(side)?, content)?;
        }
        ["session-pane-tickets", name, side, project @ ..] if !project.is_empty() => {
            let record = session(app, name)?;
            let content = tickets_of(app, &project.join(" "))?;
            app.dispatch(AppAction::SetSessionPaneContent {
                record,
                slot: slot(side)?,
                content: Some(content),
            });
        }
        // The ticket the project's panes show, as a click in the list.
        ["pane-ticket", project @ .., ticket] if !project.is_empty() => {
            app.dispatch(AppAction::PickPaneTicket {
                source: crate::core::TicketsSource {
                    host: None,
                    project: project.join(" "),
                },
                ticket: Some((*ticket).to_owned()),
                on_screen: Vec::new(),
            });
        }
        _ => return Err(format!("unknown line: {}", w.join(" "))),
    }
    Ok(())
}

/// The pane content for this Mac's Dispatch project called `project`.
fn tickets_of(app: &mut SwitchboardApp, project: &str) -> Result<crate::core::PaneContent, String> {
    if !app.await_dispatch_status(std::time::Duration::from_secs(10)) {
        return Err("no status from Dispatch".into());
    }
    if !app.core().pane_projects().iter().any(|p| p == project) {
        return Err(format!("no Dispatch project {project}"));
    }
    Ok(crate::core::PaneContent::Tickets(
        crate::core::TicketsSource {
            host: None,
            project: project.to_owned(),
        },
    ))
}

fn slot(word: &str) -> Result<crate::core::PaneSlot, String> {
    match word {
        "left" => Ok(crate::core::PaneSlot::Left),
        "right" => Ok(crate::core::PaneSlot::Right),
        other => Err(format!("left or right, got {other}")),
    }
}

/// The working set on screen, else the first.
fn shown_set(app: &SwitchboardApp) -> Result<SetId, String> {
    if let crate::core::View::WorkingSet(set) = app.core().view() {
        return Ok(set);
    }
    app.core()
        .working_sets()
        .first()
        .map(|s| s.id)
        .ok_or_else(|| "no working set".to_owned())
}

/// Open the shown card's pane `slot` with `content`.
fn pane_content(
    app: &mut SwitchboardApp,
    slot: crate::core::PaneSlot,
    content: crate::core::PaneContent,
) -> Result<(), String> {
    let set = shown_set(app)?;
    let card = app
        .core()
        .active_card(set)
        .ok_or_else(|| "the set has no card".to_owned())?;
    app.dispatch(AppAction::SetPaneContent {
        set,
        card,
        slot,
        content: Some(content),
    });
    Ok(())
}

/// Cards beyond a session's: a standing agent's items or the set's
/// active document onto the named set or the first, and a file's card
/// placed on a named set.
fn card_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        [
            "set-layout"
            | "carousel-pane-document"
            | "carousel-pane-edited"
            | "session-pane-document"
            | "session-pane-edited"
            | "activate-card"
            | "set-pane-widths",
            ..,
        ] => carousel_step(app, w),
        [
            "carousel-pane-tickets" | "session-pane-tickets" | "pane-ticket",
            ..,
        ] => tickets_step(app, w),
        ["place-file-card", set, p, rel, rect @ ..] => place_file_card(app, set, p, rel, rect),
        ["add-items-to-working-set", agent, set @ ..] => {
            let name = crate::core::items::agent_key(agent);
            add_to_set(
                app,
                set_name(set).as_deref(),
                PinTarget::StandingItems(name),
            )
        }
        ["add-document-to-working-set", set @ ..] => {
            add_to_set(app, set_name(set).as_deref(), PinTarget::ActiveDocument)
        }
        _ => Err(format!("unknown line: {}", w.join(" "))),
    }
}

/// `place-file-card <set> <project> <path> <left> <top> <width>
/// <height>`: the file's card on the set, added if it is not there, at
/// that rect in grid units. The core refuses a rect that overlaps
/// another card, or any place on a rule set, without a word, so the set
/// is read back to say so.
fn place_file_card(
    app: &mut SwitchboardApp,
    set: &str,
    p: &str,
    rel: &str,
    rect: &[&str],
) -> Result<(), String> {
    const USAGE: &str = "place-file-card <set> <project> <path> <left> <top> <width> <height>";
    let set = working_set(app, set)?;
    let (project, _) = project(app, p)?;
    let num = |v: &str| {
        v.parse::<u32>()
            .map_err(|_| format!("place-file-card: {v}"))
    };
    let [left, top, width, height] = rect else {
        return Err(USAGE.into());
    };
    let rect = crate::core::GridRect {
        x: num(left)?,
        y: num(top)?,
        w: num(width)?,
        h: num(height)?,
    };
    let target = PinTarget::File(project, PathBuf::from(rel));
    // A no-op when the card is already there, so the line also moves it.
    app.dispatch(AppAction::AddToWorkingSet {
        set,
        target: target.clone(),
        columns: COLUMNS,
    });
    app.dispatch(AppAction::PlacePin {
        set,
        target: target.clone(),
        rect,
    });
    let want = crate::core::grid::clamp(rect);
    let placed = app
        .core()
        .working_set(set)
        .is_some_and(|s| s.items.iter().any(|i| i.target == target && i.rect == want));
    if placed {
        Ok(())
    } else {
        Err(format!("{rel} could not be placed there"))
    }
}

/// `show-file <session> <path> [line]`: open a file as if the session's
/// agent had named it, a relative path under the session's directory.
fn show_file(app: &mut SwitchboardApp, n: &str, path: &str, line: &[&str]) -> Result<(), String> {
    let record = session(app, n)?;
    let cwd = app
        .core()
        .session(record)
        .map(|s| s.cwd.clone())
        .unwrap_or_default();
    let line = match line {
        [] => None,
        [l] => Some(l.parse().map_err(|_| format!("bad line {l}"))?),
        _ => return Err("show-file <session> <path> [line]".into()),
    };
    app.dispatch(AppAction::ShowFileRef {
        record,
        path: cwd.join(path),
        line,
    });
    Ok(())
}

/// The items lines, kept out of `working_set_step` for length.
fn item_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["item-open", rest @ ..] => item_open(app, rest),
        ["item-detail" | "item-done", ..] => item_change(app, w),
        ["item-unfold" | "item-closed", ..] => item_fold(app, w),
        ["item-other" | "item-message", ..] => item_draft(app, w),
        _ => Err("unknown item line".into()),
    }
}

/// An items card's drafts, as if typed: `item-other <agent> <key>
/// <text>` chooses "other" on a row and fills it; `item-message <agent>
/// <text>` fills the message box, `\n` for a line break.
fn item_draft(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    use crate::core::items::{OWN_CHOICE, agent_key, normal_key};
    match w {
        ["item-other", agent, key, text @ ..] => {
            let draft = (agent_key(agent), normal_key(key));
            app.ui_state
                .item_staged
                .insert(draft.clone(), OWN_CHOICE.to_owned());
            app.ui_state.item_own.insert(draft, text.join(" "));
        }
        ["item-message", agent, text @ ..] => {
            app.ui_state
                .item_messages
                .insert(agent_key(agent), text.join(" ").replace("\\n", "\n"));
        }
        _ => return Err("item-other <agent> <key> <text> | item-message <agent> <text>".into()),
    }
    Ok(())
}

/// `item-open <agent> <title> | <word>=<consequence> ...`: an item on
/// the agent's board as `switchboard-item open` would make it, saved
/// through the items port and installed. No option makes a to-do.
fn item_open(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    use switchboard_control::{ItemCall, ItemOptionView};
    const USAGE: &str = "item-open <agent> <title> | <word>=<consequence> ...";
    // The agent is one word, quoted if it has spaces; the rest is the
    // title and the options.
    let [agent, rest @ ..] = w else {
        return Err(USAGE.into());
    };
    if agent.contains('|') {
        return Err(USAGE.into());
    }
    let line = rest.join(" ");
    let mut parts = line.split('|').map(str::trim);
    let title = parts.next().unwrap_or("");
    if title.is_empty() {
        return Err(USAGE.into());
    }
    let options: Vec<ItemOptionView> = parts
        .map(|p| {
            let (word, consequence) = p.split_once('=').unwrap_or((p, ""));
            ItemOptionView {
                word: word.trim().to_owned(),
                consequence: consequence.trim().to_owned(),
                recommended: false,
            }
        })
        .collect();
    let agent = crate::core::items::agent_key(agent);
    let call = ItemCall::Open {
        parent: None,
        title: title.to_owned(),
        body: String::new(),
        todo: options.is_empty(),
        options,
        links: Vec::new(),
        detail: String::new(),
    };
    item_apply(app, agent, call)
}

/// One call applied to `agent`'s items as `switchboard-item` would
/// make it, saved through the items port and installed.
fn item_apply(
    app: &mut SwitchboardApp,
    agent: String,
    call: switchboard_control::ItemCall,
) -> Result<(), String> {
    let store = app
        .core()
        .standing_items(&agent)
        .cloned()
        .ok_or_else(|| format!("no items read for {agent}"))?;
    let (store, _key) = crate::core::items::apply(&store, call, std::time::SystemTime::now())?;
    let result = app.services().items.save(&agent, &store);
    app.dispatch(AppAction::ItemsSaved {
        agent,
        store,
        result,
        then: crate::core::items::ItemsThen::Nothing,
    });
    Ok(())
}

/// The agent's own changes: `item-detail <agent> <key> <text>` amends
/// the detail (`\n` for a line break); `item-done <agent> <key> [note]`
/// closes the item.
fn item_change(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    use switchboard_control::ItemCall;
    let (agent, call) = match w {
        ["item-detail", agent, key, text @ ..] => (
            agent,
            ItemCall::Amend {
                key: (*key).to_owned(),
                title: None,
                body: None,
                detail: Some(text.join(" ").replace("\\n", "\n")),
                options: Vec::new(),
                recommend: None,
            },
        ),
        ["item-done", agent, key, note @ ..] => (
            agent,
            ItemCall::Done {
                key: (*key).to_owned(),
                note: (!note.is_empty()).then(|| note.join(" ")),
            },
        ),
        _ => {
            return Err("item-detail <agent> <key> <text> | item-done <agent> <key> [note]".into());
        }
    };
    item_apply(app, crate::core::items::agent_key(agent), call)
}

/// The card's folds, as if clicked, marking nothing seen:
/// `item-unfold <agent> <key>` opens a row's detail and history;
/// `item-closed <agent>` shows the closed list.
fn item_fold(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    use crate::core::items::{agent_key, normal_key};
    match w {
        ["item-unfold", agent, key] => {
            app.ui_state
                .item_unfolded
                .insert((agent_key(agent), normal_key(key)));
        }
        ["item-closed", agent] => {
            app.ui_state
                .item_closed
                .insert(agent_key(agent), crate::ui::items::CLOSED_PAGE);
        }
        _ => return Err("item-unfold <agent> <key> | item-closed <agent>".into()),
    }
    Ok(())
}

/// The standing agents' lines, kept out of `step` for length.
fn standing_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["standing-schedules"] => app.ui_state.open_schedules(),
        ["standing-new", n, rest @ ..] => {
            const USAGE: &str = "standing-new <name> [claude|codex] [remote-control]";
            let (rest, remote_control) = match rest {
                [head @ .., "remote-control"] => (head, true),
                _ => (rest, false),
            };
            // `codex remote-control` reaches the core, which refuses it.
            let agent = match rest {
                [] | ["claude"] => AgentKind::ClaudeCode,
                ["codex"] => AgentKind::Codex,
                _ => return Err(USAGE.into()),
            };
            app.dispatch(AppAction::NewStanding {
                name: (*n).to_owned(),
                agent,
                instructions: None,
                launch_flags: Vec::new(),
                remote_control,
            });
        }
        ["standing-restart", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::RestartSession(id));
        }
        ["standing-remote-control", n, state @ ("on" | "off")] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::SetStandingRemoteControl {
                id,
                on: *state == "on",
            });
        }
        _ => {
            return Err("standing-new <name> [claude|codex] [remote-control] \
                 | standing-restart <name> | standing-remote-control <name> on|off"
                .into());
        }
    }
    Ok(())
}

/// The main window's outer size from a `window-size <w> <h>` line: two
/// positive whole numbers of points.
fn window_size(w: &str, h: &str) -> Result<(i32, i32), String> {
    let side = |v: &str| v.parse::<i32>().ok().filter(|v| *v > 0);
    side(w)
        .zip(side(h))
        .ok_or_else(|| "window-size <w> <h>".to_owned())
}

/// The request from a `screenshot <file>` line. Every line runs before
/// the first frame, so a second one would take the same picture.
fn screenshot(app: &SwitchboardApp, path: &str) -> Result<crate::screenshot::Pending, String> {
    if app.ui_state.screenshot.is_some() {
        return Err("one screenshot line per script".into());
    }
    let path = PathBuf::from(path);
    crate::screenshot::check_path(&path)?;
    Ok(crate::screenshot::Pending::new(path))
}

fn step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["add-project", name, root] => app.dispatch(AppAction::AddProject {
            name: (*name).to_owned(),
            root: PathBuf::from(root),
        }),
        ["new-shell", p, n] => new_session(app, p, n, SessionKind::Shell, Launch::Shell)?,
        ["new-claude", p, n] => new_session(
            app,
            p,
            n,
            SessionKind::Agent(AgentKind::ClaudeCode),
            Launch::Shell,
        )?,
        ["new-codex", p, n] => new_session(
            app,
            p,
            n,
            SessionKind::Agent(AgentKind::Codex),
            Launch::Shell,
        )?,
        ["new-service", p, n, cmd @ ..] => new_session(
            app,
            p,
            n,
            SessionKind::Service,
            Launch::Command {
                command: cmd.join(" "),
                shell: "/bin/zsh".into(),
            },
        )?,
        ["show-board", p] => {
            let (id, _) = project(app, p)?;
            app.dispatch(AppAction::ShowBoard(id));
        }
        ["show-document", p, rel] => {
            let (id, root) = project(app, p)?;
            app.dispatch(AppAction::ShowDocument(id, root.join(rel)));
        }
        ["show-file", n, path, line @ ..] => show_file(app, n, path, line)?,
        ["files", on] => app.dispatch(AppAction::SetFilesOpen(*on == "on")),
        ["side-position", at] => app.dispatch(AppAction::SetSideLeft(*at == "left")),
        ["terminal", on] => app.ui_state.terminal_open = *on == "on",
        ["window-size", w, h] => app.ui_state.window_size = Some(window_size(w, h)?),
        ["screenshot", path] => app.ui_state.screenshot = Some(screenshot(app, path)?),
        ["screenshot", ..] => return Err("screenshot <file>".into()),
        ["select-file", p, rel] => {
            let (id, root) = project(app, p)?;
            app.ui_state.files.entry(id).or_default().selected = Some(root.join(rel));
        }
        [first, ..] if SETTINGS_WORDS.contains(first) => settings_step(app, w)?,
        ["show-session", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::ShowSession(id));
        }
        ["return", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::ReturnToSession(id));
        }
        ["send", n, text @ ..] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::SendInput {
                id,
                text: text.join(" "),
            });
        }
        ["interrupt", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::Interrupt(id));
        }
        ["approve", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::ApproveDefinition(id));
        }
        ["revoke", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::RevokeApproval(id));
        }
        ["side", tab] => app.dispatch(AppAction::SetSideTab(match *tab {
            "run" => SideTab::Run,
            "notes" => SideTab::Notes,
            _ => SideTab::Files,
        })),
        ["kill", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::KillSession(id));
        }
        ["remove", n] => {
            let id = session(app, n)?;
            app.dispatch(AppAction::RemoveSession(id));
        }
        [first, ..] if REVIEW_LINES.contains(first) => review_step(app, w)?,
        [first, ..] if SPACE_LINES.contains(first) => space_step(app, w)?,
        [first, ..] if RULE_SET_LINES.contains(first) => rule_set_step(app, w)?,
        [first, ..] if EXTRA_LINES.contains(first) => working_set_step(app, w)?,
        _ => return Err("unknown line".into()),
    }
    Ok(())
}

/// The environment, pairing, remote port and tmux server restart lines,
/// split out of `step` for length.
fn settings_step(app: &mut SwitchboardApp, w: &[&str]) -> Result<(), String> {
    match w {
        ["set-env", p, pair] => {
            let (id, _) = project(app, p)?;
            let (name, value) = pair
                .split_once('=')
                .ok_or_else(|| format!("set-env wants NAME=VALUE, got {pair}"))?;
            let mut env = project_env(app, id);
            env.vars.retain(|v| v.name != name);
            env.vars.push(EnvVar {
                name: name.into(),
                value: value.into(),
                secret: false,
            });
            app.dispatch(AppAction::SetProjectEnv(id, env));
        }
        ["set-secret", p, name, value] => {
            let (id, _) = project(app, p)?;
            let mut env = project_env(app, id);
            env.vars.retain(|v| v.name != *name);
            env.vars.push(EnvVar {
                name: (*name).into(),
                value: String::new(),
                secret: true,
            });
            app.dispatch(AppAction::SetProjectEnv(id, env));
            app.dispatch(AppAction::StoreSecret {
                scope: SecretScope::Project(id),
                name: (*name).into(),
                value: (*value).into(),
            });
        }
        ["dotenv", p, on] => {
            let (id, _) = project(app, p)?;
            let mut env = project_env(app, id);
            env.load_dotenv = *on == "on";
            app.dispatch(AppAction::SetProjectEnv(id, env));
        }
        ["environment", p] => {
            let (id, _) = project(app, p)?;
            app.ui_state.env_dialog =
                crate::ui::env::EnvDraft::project(app.core(), app.services(), id);
        }
        ["config", p] => {
            let (id, _) = project(app, p)?;
            app.ui_state.config_dialog =
                crate::ui::config::ConfigDraft::read(app.core(), app.services(), id);
        }
        ["env-setup", verb @ ("unlock" | "lock")] => {
            app.dispatch(AppAction::SetEnvSetup {
                open: *verb == "unlock",
            });
        }
        ["restart-tmux-server"] => app.ui_state.confirm_host_restart = true,
        // Waits for the old server to exit, so later lines see the result.
        ["restart-tmux-server", "confirm"] => {
            app.dispatch(AppAction::RestartHost);
            app.settle_host();
        }
        ["restart-tmux-server", verb @ ("unlock" | "lock")] => {
            app.dispatch(AppAction::SetHostRestartUnlock {
                open: *verb == "unlock",
            });
        }
        ["pairing", "close"] => app.dispatch(AppAction::ClosePairing),
        ["pairing", code] => app.dispatch(AppAction::OpenPairing {
            code: (*code).to_owned(),
            scope: crate::ports::remote::Scope::Read,
            agent: false,
        }),
        // `pairing-agent ABCD2345` opens a control window for an agent.
        ["pairing-agent", code] => app.dispatch(AppAction::OpenPairing {
            code: (*code).to_owned(),
            scope: crate::ports::remote::Scope::Control,
            agent: true,
        }),
        ["remote-devices"] => {
            app.ui_state.remote_dialog = Some(crate::ui::remote::RemoteDraft::open(app.core()));
        }
        ["paired-hosts"] => {
            app.ui_state.hosts_dialog = Some(crate::ui::hosts::HostsDraft::default());
        }
        // `remote-listen lan 43187` puts the port on the local network.
        ["remote-listen", place, port] => {
            let lan = match *place {
                "lan" => true,
                "loopback" => false,
                other => return Err(format!("remote-listen: {other} is not lan or loopback")),
            };
            let port = port
                .parse()
                .map_err(|e| format!("remote-listen: port {port}: {e}"))?;
            app.dispatch(AppAction::SetRemoteListen { lan, port });
        }
        _ => return Err(format!("unknown environment line: {}", w.join(" "))),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{log_text, report, tail_start, words};

    #[test]
    fn bare_words_split_on_whitespace() {
        assert_eq!(words("new-shell  demo\tsh"), ["new-shell", "demo", "sh"]);
    }

    #[test]
    fn a_quoted_name_is_one_word_without_its_quotes() {
        assert_eq!(
            words(r#"new-working-set "Seasonal prices""#),
            ["new-working-set", "Seasonal prices"]
        );
        assert_eq!(
            words(r#"place-card "a set" "my shell" 0 0 8 6"#),
            ["place-card", "a set", "my shell", "0", "0", "8", "6"]
        );
        assert_eq!(
            words(r#"set-env demo "NAME=a b""#),
            ["set-env", "demo", "NAME=a b"]
        );
        assert_eq!(words(r#"working-set """#), ["working-set", ""]);
    }

    #[test]
    fn other_quotes_are_ordinary_characters() {
        assert_eq!(
            words(r#"working-set "Seasonal prices"#),
            ["working-set", "\"Seasonal", "prices"]
        );
        assert_eq!(words(r#"working-set ""#), ["working-set", "\""]);
        assert_eq!(
            words(r#"set-env demo a="b c""#),
            ["set-env", "demo", "a=\"b", "c\""]
        );
        // A `"` not followed by whitespace does not close the word.
        assert_eq!(words(r#"working-set "a"b c""#), ["working-set", "a\"b c"]);
    }

    #[test]
    fn a_tail_keeps_its_quotes_and_its_spaces() {
        assert_eq!(
            words(r#"send "my s" say "a  b""#),
            ["send", "my s", "say", "\"a  b\""]
        );
        assert_eq!(
            words(r#"new-service p "web server" sh -c "sleep 1""#),
            ["new-service", "p", "web server", "sh", "-c", "\"sleep 1\""]
        );
    }

    #[test]
    fn each_tail_starts_where_its_line_says() {
        assert_eq!(words(r#"review-object "x""#), ["review-object", "\"x\""]);
        for first in [
            "send",
            "review-file",
            "show-message",
            "item-open",
            "item-message",
        ] {
            let line = format!(r#"{first} "a b" "c""#);
            assert_eq!(words(&line), [first, "a b", "\"c\""], "{first}");
        }
        for first in ["new-service", "item-other", "item-detail", "item-done"] {
            let line = format!(r#"{first} "a b" "c" "d""#);
            assert_eq!(words(&line), [first, "a b", "c", "\"d\""], "{first}");
        }
        assert_eq!(tail_start("place-card"), usize::MAX);
    }

    #[test]
    fn the_log_keeps_a_failed_line_number_and_command_only() {
        for line in [
            r#"send 4b1e "hello there, private words""#,
            "set-secret demo TOKEN hunter2",
        ] {
            let out = log_text(7, &words(line));
            for secret in ["hello", "private", "hunter2", "TOKEN", "demo", "4b1e"] {
                assert!(!out.contains(secret), "{out}");
            }
            assert!(out.contains("line 7"), "{out}");
        }
        assert!(log_text(3, &words("send x y")).contains("(send)"));
    }

    #[test]
    fn a_failed_set_secret_line_logs_no_part_of_its_value() {
        for line in [
            "set-secret demo TOKEN hunter2",
            r#"set-secret demo TOKEN "hunter2 hunter2""#,
            "set-secret demo TOKEN hunter2 extra",
        ] {
            let w = words(line);
            let out = report(
                &w,
                line,
                &format!("unknown environment line: {}", w.join(" ")),
            );
            assert!(!out.contains("hunter2"), "{out}");
            assert!(out.contains("set-secret <project> <name> <value>"), "{out}");
        }
        let line = "working-set nothing";
        assert_eq!(
            report(&words(line), line, "no working set nothing"),
            "working-set nothing: no working set nothing"
        );
    }
}
