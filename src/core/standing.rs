//! Standing agents: agent records whose identity is a directory under
//! `<data dir>/standing/`, which holds their instructions and the notes,
//! ledger and hand-off they keep. Restart is a kill and a fresh launch
//! in the same directory, never a resume, so the files are the memory.
//!
//! The launch prompt is owed to every new session (`brief_pending`).
//! Claude Code gets it typed into the pane on the first of two releases:
//! the new session's `SessionStart` (when no trust question is showing)
//! or the owner's answer to the trust question. Codex has no hooks, and
//! its rollout id exists only after a first prompt, so its prompt rides
//! the command line.

use std::path::Path;
use std::time::SystemTime;

use super::action::{AppAction, AppCore, Clock, Effect, Out};
use super::model::{Activity, AgentKind, Launch, RecordId, SessionKind, SessionRecord, Standing};
use super::ticket_waits::EVENT_PREFIX;
use crate::ports::events::{EventKind, SessionEvent};
use crate::ports::standing::PreparedStanding;

/// The data directory's folder that holds the standing agents.
pub const STANDING_DIR: &str = "standing";

/// The name of the project that holds the standing agents.
pub const STANDING_PROJECT: &str = "Standing agents";

/// The longest a standing agent's name may be.
const NAME_MAX: usize = 64;

/// The line between Switchboard's base text and the owner's.
pub const INSTRUCTIONS_MARKER: &str =
    "<!-- The owner's instructions follow. Switchboard rewrites everything above this line. -->";

/// How a standing agent keeps its memory, said once so the instructions
/// file and the launch prompt cannot disagree. One line, because the
/// prompt is typed into the pane and a newline would submit it early.
const CONVENTION: &str = "This directory is your memory, and nothing else carries over between sessions: append a dated line to ledger.md as each piece of work goes, keep notes.md current with what you know and are working on, and rewrite handoff.md when a piece of work ends, saying where things stand and what comes next.";

/// The whole reply a Claude Code standing agent gives to a wake that has
/// nothing for the owner. Matched exactly, after trimming, and only on a
/// turn an injected prompt opened, so the word in prose is never hidden.
pub const SILENT_REPLY: &str = "NO_UPDATE";

/// What Switchboard writes above the marker in the instructions file.
/// `item_helper` is `switchboard-item` as the agent types it, by name or
/// by absolute path, when it is installed; the items paragraph is
/// written only then.
#[must_use]
pub fn base_instructions(agent: AgentKind, item_helper: Option<&Path>) -> String {
    // Only Claude Code reports general injected turns. Switchboard's
    // scheduled messages carry their own rule for either agent.
    let silent = if agent == AgentKind::ClaudeCode {
        format!(
            "\nWhen a turn was opened by something other than a person's message (a background task's or monitor's notification, a scheduled wake, a subagent's report) and there is nothing the owner needs to know, reply with exactly {SILENT_REPLY} and nothing else. Never reply that way to a person's message, or when something changed, failed or needs a decision. Switchboard hides such a reply, so put nothing the owner needs earlier in that turn. A ticket event's line, starting \"{EVENT_PREFIX}\", is such a turn: do its Then step and arm the wait again or close the item first, then reply with {SILENT_REPLY} alone; never reply that way when the event needs the owner (a decision, a failure, a park) or its Then step is to tell or ask the owner. A line about a decision of a project you subscribe to has no Then step and no wait to arm again: it always needs the owner, so tell them, and never reply {SILENT_REPLY} to it. That is for a line that opens a turn: one shown beside a tool result during a turn does not change what that turn is, so in a turn a person opened never reply that way because of it.\n"
        )
    } else {
        String::new()
    };
    let items = item_helper.map_or_else(String::new, |helper| items_paragraph(agent, helper));
    format!(
        "# Standing agent\n\nYou are a standing agent run by Switchboard ({}). You are restarted into fresh sessions in this directory and never resumed.\n\n{CONVENTION}\n\nAt the start of a session read notes.md, handoff.md and the last 40 lines of ledger.md. If any is missing, say which and wait for the owner.\n{silent}{items}",
        agent.label()
    )
}

/// How a standing agent keeps what waits on the owner. The helper runs
/// unprompted only as a plain command: an allow rule must match every
/// part of a compound one, so a `cd`, a pipe, `&&` or `;` is not covered.
fn items_paragraph(agent: AgentKind, helper: &Path) -> String {
    let h = helper.display();
    let tap = if agent == AgentKind::ClaudeCode {
        " The owner may also answer by choosing options on Switchboard's board, which records the chosen answers and types them into this session for them as one message, between your turns. A to-do they tap done arrives as a line such as \"d98 done\": the owner did it, so close it with done. Below that line, or alone when no option was chosen, a line such as \"d7 other: ship it, but not on Friday\" is the owner's answer to D7 in their own words. Everything after \"other: \" to the end of that line, commas included, answers that item only and is not an option word. The board has recorded it: run answer for it only if list does not show it answered. A line starting \"Owner message: \" begins the owner's own message, which runs to the end of what they sent. It is a message to you, not an answer to any item, even where it looks like one."
    } else {
        " The owner can draft replies from the board and edit them in chat. These are ordinary messages. The board has not recorded an answer yet. A line such as \"d98 done\" means the owner completed that to-do. Close it with done. In a line such as \"d7 other: ship it, but not on Friday\", everything after \"other: \" to the end of that line is the owner's answer for that item alone. Record it with answer."
    };
    let arrives = if agent == AgentKind::ClaudeCode {
        format!(
            "When the wait fires, Switchboard gives this session one line starting \"{EVENT_PREFIX}\": typed between your turns, or shown beside a tool result during one. Either way it is part of your work, even though nobody's request mentions it; in a turn the owner started, finish their request first and then act on it. It is not the owner and approves nothing. Several events may come in one numbered line, oldest first: handle each of them. Do what the line says after Then:, if it has one, then arm the wait again for the next gate or close the item."
        )
    } else {
        format!(
            "No ticket line is typed into this session when a ticket wait fires: run {h} list --waits at the start of each turn to find fired waits, then do what each fired line says after Then:, if it has one, and arm the wait again or close the item. Only a due time is typed here: one line starting \"{EVENT_PREFIX}\", which is not the owner and approves nothing. Several may come in one numbered line: handle each of them, and arm each wait again or close its item."
        )
    };
    let waits = format!(
        "\n\nWaiting on a Dispatch ticket: {h} wait D97 --on-ticket <ticket> [--for decision|stage|done|failed] [--host <name>] --then \"<next step>\". --host names a Mac the owner paired in Settings > Paired hosts, by its name; without it the ticket is on this machine. Switchboard keeps the wait across sessions and restarts, so run no dispatch wait of your own and re-arm nothing at a session's start. An arm on another host can take a few seconds while the ticket is read; if it still answers that it is reading the ticket and to run the same command again, run it again. --for decision (the default) fires when the ticket asks a decision, stage when it moves to another stage, done when it closes with every stage done, failed when it parks or closes short of that; decision and stage also fire on a park or a close, and a ticket the runner no longer lists ends any wait. A done or failed wait that ends the other way fires too, with a line that says not to do its --then. A failed attempt shows as a rerun decision, which --for decision catches and --for failed does not until the ticket parks. A wait fires once, never twice for the same gate. {arrives} {h} list --waits shows each ticket wait, armed or fired with its line. --on is only a note and never fires.\n\nWaiting on a time: --due fires once, at the first check at or after it, so expect no exact time, and its line comes to this session as a fired wait's does. With --on-ticket on the same item, whichever comes first ends both. A session that is not running is not started for it: the next one is told. {h} list shows when it fired and whether you were told."
    );
    let told = if agent == AgentKind::ClaudeCode {
        "arrives as such a line, once"
    } else {
        "is in that list, and no decision line is typed into this session"
    };
    let subscriptions = format!(
        "\n\nEvery decision of a Dispatch project: {h} subscribe <project> [--host <name>] [--decisions owner|all], and {h} unsubscribe <project> [--host <name>] to end it. Switchboard keeps the subscription across sessions, so subscribe once. Each decision that waits for the owner, those already waiting included, {told}. owner (the default) leaves out the decisions the project's supervisor may answer; all has every one. Such a line has no Then: and no wait to arm again. It is not the owner's word and approves nothing: tell the owner what is asked and what to read, and never answer the decision yourself. {h} list ends with the subscriptions, each decision still pending and whether you were told."
    );
    let detail_max = super::items::DETAIL_MAX;
    format!(
        "\n## Items\n\nAnything that waits on the owner (a question, a decision, something only they can do) or on a time or an event is an item, kept with {h} and never only in your notes. Run it as a plain command, with no cd, pipe, && or ; around it, so it runs without a permission prompt. Each call prints a key such as D97 or a one-line refusal.\n\n- {h} open \"<title>\" --option \"<word>|<what it does>\" [--option ...] [--recommend <word>] [--body <text>] [--link <url>] [--detail-file <path>] asks the owner a question; --todo instead of options makes it something the owner does.\n- {h} sub D97 \"<title>\" [same flags] opens a child of D97.\n- {h} answer D97 \"<the owner's words>\" records the owner's answer.\n- {h} wait D97 [--on-ticket <ticket>] [--due <RFC 3339 time>] [--on \"<event>\"] --then \"<next step>\" [--authorized] says what D97 waits on and what you do then.\n- {h} done D97 [--note <text>], {h} drop D97 [--note <text>] and {h} note D97 \"<text>\" close or annotate it. Close with --note saying what was done.\n- {h} amend D97 [--title <text>] [--body <text>] [--detail-file <path>] [--option \"<word>|<what it does>\" ...] [--recommend <word>] changes an open item; its options cannot change while an answer to it is recorded and not yet carried out.\n- {h} list [--open|--due] shows the items; due ones are marked DUE. {h} list --closed [--since <YYYY-MM-DD>] [--search <text>] shows closed ones, and {h} list --search <text> searches them all.\n- {h} show D97 prints one item: the owner's answer and how it was given, whether it was carried out, its history and its detail. Run it before acting on a late answer.\n- {h} export [--since <YYYY-MM-DD>] [--json] prints every item. An export holds the owner's words and your text, with only environment-set secrets masked: treat it as private, and ask the owner before it goes anywhere public.{waits}{subscriptions}\n\nAnything longer than one line goes in a file passed with --detail-file, which keeps up to {detail_max} characters of markdown on the item; do not put line breaks in --body.\n\nAsk the owner with the item's key and its option words, and put the key in your message. A line from the owner that is a key and an option word, such as \"d97 merge\", answers that item: record it with answer, unless the tool says it is already recorded, and then carry it out and close or move the item. A line of several, such as \"d5 file, d6 no, d7 file\", answers each item it names, each on its own and in the order given: record each with answer (unless the tool says it is already recorded), carry them all out in this one turn and report once; an item whose state has moved since is not acted on, and the others still are. The line is the same whether the owner tapped or typed it. Option words have no spaces or commas.{tap} If a permission prompt appears for {h}, tell the owner: a rule in their own settings is asking.\n"
    )
}

/// The first prompt of every standing session.
#[must_use]
pub fn launch_prompt(agent: AgentKind) -> String {
    format!(
        "You are a standing agent and this directory is yours. Read {} here if it is not already in your context, then notes.md, handoff.md and the last 40 lines of ledger.md in this directory. If any of them is missing, say which and wait for the owner. {CONVENTION}",
        agent.instructions_file()
    )
}

/// Where a Claude Code standing agent is in its turn, as far as its hook
/// events say. Only a turn an injected prompt opened, and no person
/// joined, may end in a silent reply (`spikes/29-silent-turn`): eligibility
/// is set by an injected prompt and never inferred from the absence of a
/// typed one, since a queued message can run with no hook of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    /// No turn is open.
    Between,
    /// An injected prompt opened the turn, and nobody has typed since.
    Wake,
    /// A person's prompt opened the turn.
    Person,
    /// A person typed into a turn already open; the message may still
    /// be queued and run as the next turn with no hook.
    Joined,
}

/// Whether a stop's last message is the silent reply.
#[must_use]
pub fn is_silent_reply(text: &str) -> bool {
    text.trim() == SILENT_REPLY
}

/// Whether `name` can be a standing agent's directory: one path
/// component of letters, digits, `-`, `_` and `.`, not starting with a
/// dot, so it can neither escape the standing root nor hide.
#[must_use]
pub fn valid_standing_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// What `StandingPrepared` carries beside the name and agent, kept
/// together so the functions it passes through stay short.
struct Prepared {
    launch_flags: Vec<String>,
    remote_control: bool,
    result: Result<PreparedStanding, String>,
}

/// The refusal for Remote Control on an agent other than Claude Code.
fn remote_control_refused(name: &str) -> String {
    format!("{name}: Remote Control is for Claude Code agents only")
}

/// What a standing agent's card says about Remote Control. Switchboard
/// only asks for it; whether it connected is not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteControlChip {
    /// Each launch asks for it.
    Requested,
    /// Turned on while the current session runs without it.
    AtNextLaunch,
    /// Turned off while the current session was launched with it.
    OffAtNextLaunch,
}

impl RemoteControlChip {
    /// The chip's text.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::Requested => "remote control requested",
            Self::AtNextLaunch => "remote control at next launch",
            Self::OffAtNextLaunch => "remote control off at next launch",
        }
    }

    /// The chip's hover text.
    #[must_use]
    pub fn hint(self) -> &'static str {
        match self {
            Self::Requested => {
                "Each launch asks Claude Code for Remote Control under the agent's name. \
                 Switchboard does not check whether it connected; the pane shows that"
            }
            Self::AtNextLaunch => "Turned on after this session started; Restart to use it",
            Self::OffAtNextLaunch => {
                "This session was launched with it; the next launch does not ask"
            }
        }
    }
}

impl AppCore {
    /// The standing agents' transitions, split out of `dispatch`.
    pub(super) fn standing_action(&mut self, action: AppAction, now: Clock, out: &mut Out) {
        match action {
            AppAction::NewStanding {
                name,
                agent,
                instructions,
                launch_flags,
                remote_control,
            } => self.new_standing(
                &name,
                agent,
                instructions,
                launch_flags,
                remote_control,
                out,
            ),
            AppAction::StandingPrepared {
                name,
                agent,
                launch_flags,
                remote_control,
                result,
            } => self.standing_prepared(
                &name,
                agent,
                Prepared {
                    launch_flags,
                    remote_control,
                    result,
                },
                now,
                out,
            ),
            AppAction::SetStandingRemoteControl { id, on } => {
                self.set_standing_remote_control(id, on, out);
            }
            AppAction::StandingSeen {
                id,
                hash,
                handoff_at,
            } => self.standing_seen(id, hash, handoff_at, out),
            AppAction::SaveStandingInstructions { id, text } => {
                let Some((agent, dir)) = self
                    .standing_record(id)
                    .map(|(agent, dir)| (agent, dir.to_path_buf()))
                else {
                    self.error("not a standing agent");
                    return;
                };
                out.push(Effect::WriteStandingInstructions {
                    id,
                    agent,
                    dir,
                    text,
                });
            }
            AppAction::StandingInstructionsWritten { id, result } => {
                let name = self.session_name(id);
                match result {
                    Ok(hash) => {
                        self.set_standing_seen(id, Some(hash));
                        self.info_about(
                            id,
                            format!("{name}: instructions saved; Restart to use them"),
                            now,
                        );
                    }
                    Err(e) => self.error_about(id, format!("{name}: instructions not saved: {e}")),
                }
            }
            AppAction::StandingBaseRefreshed { id, result } => match result {
                Ok(Some(hash)) => {
                    // The launch that follows uses this file, so it is
                    // both the seen and the launched one.
                    let seed = hash.clone();
                    self.set_standing_seen(id, Some(hash));
                    self.edit_session(id, out, |s| {
                        if let Some(standing) = &mut s.standing {
                            standing.seed_hash = Some(seed);
                        }
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    let name = self.session_name(id);
                    self.error_about(
                        id,
                        format!("{name}: instructions not brought up to date: {e}"),
                    );
                }
            },
            AppAction::RemoveStanding(id) => self.remove_standing(id, now, out),
            _ => unreachable!("not a standing action"),
        }
    }

    /// A standing record's agent kind and directory.
    fn standing_record(&self, id: RecordId) -> Option<(AgentKind, &Path)> {
        let record = self.session(id)?;
        record.standing.as_ref()?;
        match record.kind {
            SessionKind::Agent(agent) => Some((agent, record.cwd.as_path())),
            _ => None,
        }
    }

    /// The standing agent whose directory is called `name`, if any,
    /// removed ones still in their undo window included: the directory
    /// is the identity, and a macOS volume does not tell `Ops` from
    /// `ops`, so the names are compared without case.
    pub(super) fn standing_named(&self, name: &str) -> Option<RecordId> {
        let named = |s: &&SessionRecord| {
            s.standing.is_some()
                && s.cwd
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
        };
        self.workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .chain(self.trashed_sessions())
            .find(named)
            .map(|s| s.id)
    }

    fn new_standing(
        &mut self,
        name: &str,
        agent: AgentKind,
        instructions: Option<String>,
        launch_flags: Vec<String>,
        remote_control: bool,
        out: &mut Out,
    ) {
        let name = name.trim().to_owned();
        if !valid_standing_name(&name) {
            self.error(format!(
                "{name:?} cannot name a standing agent: use letters, digits, '-', '_' and '.'"
            ));
            return;
        }
        if remote_control && agent != AgentKind::ClaudeCode {
            self.error(remote_control_refused(&name));
            return;
        }
        if self.standing_named(&name).is_some() {
            self.error(format!("{name} is already a standing agent"));
            return;
        }
        if self
            .standing_ops
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(&name))
        {
            self.error(format!("{name} is already being made"));
            return;
        }
        if let Some(text) = self.host_unavailable("start", &name) {
            self.error(text);
            return;
        }
        // The record is made when the directory is ready, one action
        // later; the control port's operation has to follow it there.
        if let Some(op) = self.quiet_op.clone() {
            self.standing_ops.push((name.clone(), op));
        }
        out.push(Effect::PrepareStanding {
            name,
            agent,
            instructions,
            launch_flags,
            remote_control,
        });
    }

    /// Turn a standing agent's Remote Control request on or off. Nothing
    /// is killed or typed: the setting is read when the next launch is
    /// prepared.
    fn set_standing_remote_control(&mut self, id: RecordId, on: bool, out: &mut Out) {
        let name = self.session_name(id);
        let Some((agent, _)) = self.standing_record(id) else {
            self.error(format!("{name} is not a standing agent"));
            return;
        };
        if on && agent != AgentKind::ClaudeCode {
            self.error(remote_control_refused(&name));
            return;
        }
        let differs = self
            .session(id)
            .and_then(|s| s.standing.as_ref())
            .is_some_and(|st| st.remote_control != on);
        if differs {
            self.edit_session(id, out, |s| {
                if let Some(standing) = &mut s.standing {
                    standing.remote_control = on;
                }
            });
        }
    }

    fn standing_prepared(
        &mut self,
        name: &str,
        agent: AgentKind,
        prepared: Prepared,
        now: Clock,
        out: &mut Out,
    ) {
        let op = self
            .standing_ops
            .iter()
            .position(|(n, _)| n == name)
            .map(|i| self.standing_ops.remove(i).1);
        // The record is made under the command's operation, so the
        // control port owns it.
        let outer = std::mem::replace(&mut self.quiet_op, op.clone());
        let made = self.make_standing(name, agent, prepared, now, out);
        self.quiet_op = outer;
        let Some(op) = op else {
            if let Err(e) = made {
                self.error(e);
            }
            return;
        };
        // The command's outcome was written when it was asked for, with
        // nothing made; it is completed here, before the app reads it.
        let Some(outcome) = self.control_outcomes.iter_mut().find(|o| o.op == op) else {
            return;
        };
        match made {
            Ok(id) => {
                outcome.made.push(switchboard_control::Made {
                    kind: switchboard_control::RecordKind::Session,
                    id: id.0.to_string(),
                });
                out.push(Effect::LogOperation {
                    op,
                    kind: "standing.new".to_owned(),
                    ids: vec![id.0.to_string()],
                });
            }
            Err(error) => {
                outcome.error = Some(match outcome.error.take() {
                    Some(before) => format!("{before}; {error}"),
                    None => error,
                });
            }
        }
    }

    /// The record for a prepared directory, in the standing project
    /// (made on first use), launched with its brief.
    fn make_standing(
        &mut self,
        name: &str,
        agent: AgentKind,
        Prepared {
            launch_flags,
            remote_control,
            result,
        }: Prepared,
        now: Clock,
        out: &mut Out,
    ) -> Result<RecordId, String> {
        let prepared =
            result.map_err(|e| format!("could not prepare standing agent {name}: {e}"))?;
        if self.standing_named(name).is_some() {
            return Err(format!("{name} is already a standing agent"));
        }
        let existing = self
            .workspaces
            .iter()
            .find(|w| w.project.root == prepared.root)
            .map(|w| w.project.id);
        let project = if let Some(project) = existing {
            project
        } else {
            let space = self.add_project_space();
            self.add_project_record(
                STANDING_PROJECT.to_owned(),
                prepared.root.clone(),
                space,
                now,
                out,
            )
        };
        let id = self
            .add_record(
                project,
                name.to_owned(),
                SessionKind::Agent(agent),
                prepared.dir,
                Launch::Argv(launch_flags),
                now,
                out,
            )
            .ok_or_else(|| format!("could not make standing agent {name}"))?;
        self.edit_session(id, out, |s| {
            s.standing = Some(Standing {
                remote_control,
                ..Standing::default()
            });
        });
        // A remade agent under the same name finds its items.
        out.push(Effect::LoadItems {
            agent: crate::core::items::agent_key(name),
        });
        self.set_standing_seen(id, Some(prepared.hash));
        self.launch_standing(id, false, now, out);
        Ok(id)
    }

    /// A standing record's launch, first or restarted: the seen
    /// instructions become the launched ones, and the brief is owed.
    pub(super) fn launch_standing(
        &mut self,
        id: RecordId,
        restart: bool,
        now: Clock,
        out: &mut Out,
    ) {
        let Some((agent, _)) = self.standing_record(id) else {
            return;
        };
        let seen = self.standing_seen_hash(id).map(str::to_owned);
        self.edit_session(id, out, |s| {
            if let Some(standing) = &mut s.standing {
                standing.seed_hash = seen;
                standing.silent = None;
                if restart {
                    standing.restart_count += 1;
                }
            }
        });
        // A restarted agent gets this build's base text; its result is
        // dispatched before the launch below runs, so the new session
        // reads the new file. Only a Restart refreshes: a first launch
        // takes the file as `prepare` made or found it, so a kept one
        // learns of a newer base text at its next Restart.
        if restart && let Some(record) = self.session(id) {
            out.push(Effect::RefreshStandingBase {
                id,
                agent,
                dir: record.cwd.clone(),
            });
        }
        // A pane killed before its release leaves this set, which is
        // harmless: only the next launch's session can take it, and a
        // return by resume clears it.
        self.set_brief_pending(id, true, out);
        self.brief_sent.retain(|r| *r != id);
        self.first_prompts.retain(|(r, _)| *r != id);
        if agent == AgentKind::Codex {
            self.first_prompts.push((id, launch_prompt(agent)));
        }
        self.launch_fresh(id, now, out);
    }

    /// Type the owed launch prompt into the pane, once. Sent at a
    /// `SessionStart` the flag clears at once; sent with the answer to
    /// the trust question (`confirm`), the dialog may have eaten it, so
    /// the flag stays until the session shows a submitted prompt and the
    /// "brief not sent" chip can still say it never went in.
    pub(super) fn release_brief(&mut self, id: RecordId, confirm: bool, out: &mut Out) {
        let Some((agent, _)) = self.standing_record(id) else {
            return;
        };
        let owed = self
            .session(id)
            .and_then(|s| s.standing.as_ref())
            .is_some_and(|s| s.brief_pending);
        if !owed || self.brief_sent.contains(&id) {
            return;
        }
        let Some(host) = self.running_host(id) else {
            return;
        };
        // Still owed: a pane the restart is ending takes nothing.
        if self.host_restarting() {
            return;
        }
        if confirm {
            self.brief_sent.push(id);
        } else {
            self.set_brief_pending(id, false, out);
        }
        out.push(Effect::SendInput {
            host,
            text: launch_prompt(agent),
        });
        if !self.answer_typed.contains(&id) {
            self.answer_typed.push(id);
        }
    }

    /// A prompt was submitted in a session whose launch prompt went with
    /// the trust answer: it arrived, so it is no longer owed.
    pub(super) fn brief_confirmed(&mut self, id: RecordId, out: &mut Out) {
        if self.brief_sent.contains(&id) {
            self.brief_sent.retain(|r| *r != id);
            self.set_brief_pending(id, false, out);
        }
    }

    /// Set or clear the owed launch prompt on a standing record.
    pub(super) fn set_brief_pending(&mut self, id: RecordId, owed: bool, out: &mut Out) {
        self.edit_session(id, out, |s| {
            if let Some(standing) = &mut s.standing {
                standing.brief_pending = owed;
            }
        });
    }

    /// Whether `event` releases a Claude Code standing agent's launch
    /// prompt: it is the new session's own start (its id was set before
    /// the spawn), so the old pane's late events, a later `/clear` or
    /// `/resume`, and an event with no id never release it; and no trust
    /// question shows, whose answer releases it instead.
    pub(super) fn brief_due(&self, id: RecordId, event: &SessionEvent) -> bool {
        event.kind == EventKind::SessionStart
            && self.claude_brief_pending(id)
            && !self.brief_sent.contains(&id)
            && !self.prompted.contains(&id)
            && event.provider_session_id.as_deref().is_some_and(|p| {
                self.session(id)
                    .and_then(|s| s.resume.as_ref())
                    .is_some_and(|h| h.provider_id() == p)
            })
    }

    /// The brief is owed and this record is a Claude Code standing agent.
    pub(super) fn claude_brief_pending(&self, id: RecordId) -> bool {
        self.session(id).is_some_and(|s| {
            s.kind == SessionKind::Agent(AgentKind::ClaudeCode)
                && s.standing.as_ref().is_some_and(|st| st.brief_pending)
        })
    }

    /// The brief is owed and this record is a Codex standing agent.
    fn codex_brief_pending(&self, id: RecordId) -> bool {
        self.session(id).is_some_and(|s| {
            s.kind == SessionKind::Agent(AgentKind::Codex)
                && s.standing.as_ref().is_some_and(|st| st.brief_pending)
        })
    }

    /// A Codex standing agent's rollout bound, so its prompt reached it.
    pub(super) fn codex_brief_delivered(&mut self, id: RecordId, out: &mut Out) {
        if self.codex_brief_pending(id) {
            self.set_brief_pending(id, false, out);
        }
    }

    fn standing_seen(
        &mut self,
        id: RecordId,
        hash: Option<String>,
        handoff_at: Option<SystemTime>,
        out: &mut Out,
    ) {
        if self.standing_record(id).is_none() {
            return;
        }
        // A launch before the first poll had no hash to record; the
        // file as first seen is the one it was launched from.
        let unseeded = self
            .session(id)
            .and_then(|s| s.standing.as_ref())
            .is_some_and(|s| s.seed_hash.is_none());
        if unseeded && hash.is_some() {
            let seed = hash.clone();
            self.edit_session(id, out, |s| {
                if let Some(standing) = &mut s.standing {
                    standing.seed_hash = seed;
                }
            });
        }
        self.set_standing_seen(id, hash);
        let moved = self
            .session(id)
            .and_then(|s| s.standing.as_ref())
            .is_some_and(|s| s.handoff_at != handoff_at);
        if moved {
            self.edit_session(id, out, |s| {
                if let Some(standing) = &mut s.standing {
                    standing.handoff_at = handoff_at;
                }
            });
        }
    }

    fn set_standing_seen(&mut self, id: RecordId, hash: Option<String>) {
        self.standing_hashes.retain(|(r, _)| *r != id);
        if let Some(hash) = hash {
            self.standing_hashes.push((id, hash));
        }
    }

    pub(super) fn standing_seen_hash(&self, id: RecordId) -> Option<&str> {
        self.standing_hashes
            .iter()
            .find(|(r, _)| *r == id)
            .map(|(_, h)| h.as_str())
    }

    /// The record goes and the directory stays, so a standing agent made
    /// again under the same name finds its memory. A record already gone
    /// is removed, as far as the caller can tell.
    fn remove_standing(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        if self.session(id).is_none() {
            return;
        }
        if self.standing_record(id).is_none() {
            let name = self.session_name(id);
            self.error(format!("{name} is not a standing agent"));
            return;
        }
        self.kill_and_forget(id, out);
        self.standing_hashes.retain(|(r, _)| *r != id);
        self.first_prompts.retain(|(r, _)| *r != id);
        self.turns.retain(|(r, _)| *r != id);
        self.trash_session(id, now);
    }

    /// The control port's restart: only a standing agent's.
    pub(super) fn restart_standing(&mut self, id: RecordId, now: Clock, out: &mut Out) {
        if self.standing_record(id).is_none() {
            let name = self.session_name(id);
            self.error(format!("{name} is not a standing agent"));
            return;
        }
        self.restart_session(id, now, out);
    }

    /// Whether the instructions file changed since the agent's last
    /// launch, so a Restart is due. One whose file was not seen yet is
    /// not stale.
    #[must_use]
    pub fn standing_stale(&self, id: RecordId) -> bool {
        let Some(standing) = self.session(id).and_then(|s| s.standing.as_ref()) else {
            return false;
        };
        self.standing_seen_hash(id)
            .is_some_and(|seen| standing.seed_hash.as_deref() != Some(seen))
    }

    /// What the card says about Remote Control: the setting, and while
    /// a pane runs, whether it differs from what that pane was launched
    /// with. `None` when it is off and the pane was not launched with it.
    #[must_use]
    pub fn standing_remote_control(&self, id: RecordId) -> Option<RemoteControlChip> {
        let standing = self.session(id)?.standing.as_ref()?;
        let running = self.is_running(id);
        match (standing.remote_control, standing.remote_control_launched) {
            (true, false) if running => Some(RemoteControlChip::AtNextLaunch),
            (false, true) if running => Some(RemoteControlChip::OffAtNextLaunch),
            (true, _) => Some(RemoteControlChip::Requested),
            (false, _) => None,
        }
    }

    /// Whether the running session should have had its launch prompt
    /// by now and has not: for Claude Code, a hook has reported since
    /// the spawn and no trust question is showing; for Codex, discovery
    /// ended with no rollout bound.
    #[must_use]
    pub fn standing_brief_unsent(&self, id: RecordId) -> bool {
        let Some(record) = self.session(id) else {
            return false;
        };
        if !record.standing.as_ref().is_some_and(|s| s.brief_pending) || !self.is_running(id) {
            return false;
        }
        match record.kind {
            SessionKind::Agent(AgentKind::ClaudeCode) => {
                let spawned = self
                    .spawned_at
                    .iter()
                    .find(|(r, _)| *r == id)
                    .map(|(_, at)| *at);
                !self.prompted.contains(&id)
                    && record
                        .last_event_at
                        .is_some_and(|at| spawned.is_none_or(|s| at >= s))
            }
            SessionKind::Agent(AgentKind::Codex) => {
                !self.is_in_flight(id) && record.resume.is_none()
            }
            _ => false,
        }
    }

    /// Move a Claude Code standing agent's turn state on a hook event and
    /// say whether a `Stop` was silent: the turn was a wake nobody joined
    /// and its last message is exactly the silent reply. `activity` is
    /// the record's before the event, read when there is no state (after
    /// a restart): only an idle record can be between turns.
    fn advance_turn(
        &mut self,
        id: RecordId,
        kind: &EventKind,
        turn_open: bool,
        activity: Activity,
    ) -> bool {
        let tracked = self.session(id).is_some_and(|s| {
            s.standing.is_some() && s.kind == SessionKind::Agent(AgentKind::ClaudeCode)
        });
        if !tracked {
            return false;
        }
        let state = self.turn_state(id);
        let (next, silent) = match kind {
            // A notification delivered inside an open turn carries that
            // turn's prompt, so it never makes a person's turn a wake.
            EventKind::PromptInjected => match state {
                Some(TurnState::Between) => (Some(TurnState::Wake), false),
                None if activity == Activity::Idle => (Some(TurnState::Wake), false),
                other => (other, false),
            },
            EventKind::PromptSubmitted => match state {
                Some(TurnState::Wake | TurnState::Person | TurnState::Joined) => {
                    (Some(TurnState::Joined), false)
                }
                Some(TurnState::Between) | None => (Some(TurnState::Person), false),
            },
            EventKind::Stopped { last_message, .. } => {
                let silent = state == Some(TurnState::Wake)
                    && last_message.as_deref().is_some_and(is_silent_reply);
                // A person's message typed into the turn may still be
                // queued and run next with no hook: that run is theirs.
                let next = if state == Some(TurnState::Joined) {
                    TurnState::Person
                } else {
                    TurnState::Between
                };
                (Some(next), silent)
            }
            EventKind::StopFailed { .. } => (Some(TurnState::Between), false),
            EventKind::Notification { kind } if kind == "idle_prompt" => {
                (Some(TurnState::Between), false)
            }
            EventKind::SessionStart if !turn_open => (Some(TurnState::Between), false),
            EventKind::SessionEnded { .. } => (None, false),
            _ => (state, false),
        };
        self.turns.retain(|(r, _)| *r != id);
        if let Some(next) = next {
            self.turns.push((id, next));
        }
        silent
    }

    /// A hook event's part in a standing agent's run of silent replies:
    /// the turn state moves, a silent `Stop` adds to the run, a shown one
    /// ends it and becomes the reply time, and a person's prompt or a new
    /// session ends it too. Runs before the event's own edit, so the last
    /// stop and the activity are still the previous ones.
    pub(super) fn track_silence(
        &mut self,
        id: RecordId,
        event: &SessionEvent,
        turn_open: bool,
        out: &mut Out,
    ) {
        let Some(before) = self
            .session(id)
            .filter(|s| s.standing.is_some())
            .map(|s| s.activity)
        else {
            return;
        };
        let was_wake = self.turn_state(id) == Some(TurnState::Wake);
        let silent = self.advance_turn(id, &event.kind, turn_open, before);
        let opened = !was_wake && self.turn_state(id) == Some(TurnState::Wake);
        let at = event.at;
        self.edit_session(id, out, |s| {
            let last_stop = s.last_stop_at;
            let Some(standing) = &mut s.standing else {
                return;
            };
            match &event.kind {
                EventKind::Stopped { .. } if silent => {
                    let run = standing.silent.get_or_insert_default();
                    run.count += 1;
                    run.last = Some(at);
                }
                EventKind::Stopped { .. } => {
                    standing.silent = None;
                    standing.replied_at = Some(at);
                }
                EventKind::PromptSubmitted | EventKind::StopFailed { .. } => {
                    standing.silent = None;
                }
                EventKind::SessionStart if !turn_open => standing.silent = None,
                // The first wake after an upgrade has no reply time to
                // hold the row at; the last stop is that reply.
                EventKind::PromptInjected if opened && standing.replied_at.is_none() => {
                    standing.replied_at = last_stop;
                }
                _ => {}
            }
        });
    }

    pub(super) fn turn_state(&self, id: RecordId) -> Option<TurnState> {
        self.turns.iter().find(|(r, _)| *r == id).map(|(_, t)| *t)
    }

    /// The time lists order and age a standing agent's row by in place
    /// of its other times, while a wake runs or after a silent reply, so
    /// a wake with nothing to say does not move it: when it last replied.
    /// `None` when its own times apply, and always while its card waits
    /// on the owner.
    #[must_use]
    pub fn listed_at(&self, id: RecordId) -> Option<SystemTime> {
        let standing = self.session(id)?.standing.as_ref()?;
        if self.card_state(id) == super::CardState::WaitingOnYou {
            return None;
        }
        let held = self.turn_state(id) == Some(TurnState::Wake) || standing.silent.is_some();
        if held { standing.replied_at } else { None }
    }
}
