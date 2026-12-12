//! Restarting a ticket: put it at its stage, or an earlier one, under a
//! fresh copy of the project's live pipeline. The restart rides on a
//! park, so everything running is read back as gone before anything
//! moves; then the branches go back to the heads recorded as the ticket
//! entered the stage, or stay where they are when nothing after the
//! target can have moved them or they are at their base; the later work
//! is discarded, and the stage asks before any agent of it runs again,
//! unless the restart gave a note, which is the answer. A ticket from
//! pull requests goes back only when no branch would move.
//! The target may be a stage only the live file has, when every live
//! stage before it was run.
//!
//! A gate-only stage's command is taken not to commit, so its attempt
//! never makes a reset needed. A commit such a command does make is kept
//! on the branch and recorded in the entry the restart writes.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};

use crate::after::AfterKind;
use crate::pipeline::{Gate, Lane, Pipeline, StageKind};
use crate::scheduler::{
    REFRESH, RESOLUTION, Runner, previous_notes, rework_key, tree_branch, tree_pr,
};
use crate::ticket::{
    Attempt, AttemptKind, AttemptState, DecisionState, HeadReset, LaneAtEntry, Restart,
    RestartIntent, RestartMode, StageEntry, Ticket, TicketState,
};

/// The start of the reason a restart cancels a completed attempt with;
/// the target stage follows, then `: ` and the restart's note when it
/// gave one.
pub const DISCARDED_BY: &str = "discarded by restart at ";

/// The start of the reason a keep restart, or a gate's `rerun`, cancels
/// a later stage's completed attempt with. Such an attempt is run again
/// when the ticket reaches its stage, without a `rerun` question: the
/// work it judged is still on the branch, built on.
pub const SUPERSEDED_BY: &str = "superseded by ";

/// The rework note a keep restart without a note leaves for the target's
/// agent, so that it is launched; the keep prompt recognizes it and
/// does not quote it as a note from the user.
pub(crate) const KEEP_WITHOUT_NOTE: &str =
    "restarted to build on the work already on the branch, without a note";

/// A `dispatch restart` command line, after the verb: the ticket first,
/// then the stage, the mode, `--dry-run` and the note in any order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartArgs {
    pub ticket: String,
    pub stage: Option<String>,
    /// `--note <text>` or `--file <path>`, as `(flag, value)`.
    pub note: Option<(String, String)>,
    pub mode: Option<RestartMode>,
    pub dry_run: bool,
}

/// `args` read as a restart's arguments, the verb left off. `Err` is the
/// usage error: a flag given twice, `--keep` with `--discard`, `--note`
/// with `--file`, a flag without its value, or a second stage.
pub fn parse_args(args: &[&str]) -> Result<RestartArgs, String> {
    let Some((ticket, rest)) = args.split_first() else {
        return Err("restart needs a ticket".to_owned());
    };
    if ticket.starts_with("--") {
        return Err("restart needs a ticket before its flags".to_owned());
    }
    let mut out = RestartArgs {
        ticket: (*ticket).to_owned(),
        stage: None,
        note: None,
        mode: None,
        dry_run: false,
    };
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            flag @ ("--keep" | "--discard") => {
                let mode = if flag == "--keep" {
                    RestartMode::Keep
                } else {
                    RestartMode::Discard
                };
                match out.mode {
                    Some(m) if m == mode => return Err(format!("{flag} is given twice")),
                    Some(_) => {
                        return Err(
                            "--keep and --discard are each other's opposite; give one".to_owned()
                        );
                    }
                    None => out.mode = Some(mode),
                }
            }
            "--dry-run" => {
                if out.dry_run {
                    return Err("--dry-run is given twice".to_owned());
                }
                out.dry_run = true;
            }
            flag @ ("--note" | "--file") => {
                if out.note.is_some() {
                    return Err("one --note or --file, not two".to_owned());
                }
                let Some(value) = rest.get(i + 1) else {
                    return Err(format!("{flag} needs a value"));
                };
                out.note = Some((flag.to_owned(), (*value).to_owned()));
                i += 1;
            }
            flag if flag.starts_with("--") => return Err(format!("restart takes no {flag}")),
            stage => {
                if out.stage.is_some() {
                    return Err(format!("restart takes one stage; {stage} is a second"));
                }
                out.stage = Some(stage.to_owned());
            }
        }
        i += 1;
    }
    Ok(out)
}

/// What a restart would do, read without writing anything: the stage
/// it stands at and the one it goes to, and for each mode asked (both,
/// on a ranged restart that named none) what it would cancel and reset,
/// or why it is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartPlan {
    pub ticket: String,
    pub from: String,
    pub to: String,
    pub ranged: bool,
    /// The stages whose work is run again, in order.
    pub runs_again: Vec<String>,
    /// `None` for a same-stage restart, which has no mode.
    pub options: Vec<(Option<RestartMode>, Result<Outcome, String>)>,
    /// A restart is held on the ticket already, so the apply checks
    /// again and this is advisory.
    pub held: bool,
}

/// One mode's result: the completed attempts it cancels, as `(stage,
/// n)`, and the branches it moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub cancelled: Vec<(String, u32)>,
    pub resets: Vec<PlannedReset>,
}

/// A branch a discard restart would move: its key (`root` or the lane),
/// the head it is at, and the head it goes back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedReset {
    pub key: String,
    pub from: String,
    pub to: String,
}

impl std::fmt::Display for RestartPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "restart {} at {} from {}",
            self.ticket, self.to, self.from
        )?;
        if !self.runs_again.is_empty() {
            writeln!(f, "  runs again: {}", self.runs_again.join(", "))?;
        }
        for (mode, outcome) in &self.options {
            let (label, verb) = match mode {
                Some(RestartMode::Keep) => (
                    "--keep: keeps every branch where it is and builds on it",
                    "supersedes",
                ),
                Some(RestartMode::Discard) => (
                    "--discard: puts the branches back to the heads the ticket entered with",
                    "discards",
                ),
                None => ("same stage", "discards"),
            };
            writeln!(f, "  {label}")?;
            match outcome {
                Err(why) => writeln!(f, "    refused: {why}")?,
                Ok(o) => {
                    if o.cancelled.is_empty() {
                        writeln!(f, "    {verb} no completed attempt")?;
                    } else {
                        let named: Vec<String> = o
                            .cancelled
                            .iter()
                            .map(|(s, n)| format!("{s}/{n}"))
                            .collect();
                        writeln!(f, "    {verb} {}", named.join(", "))?;
                    }
                    for r in &o.resets {
                        writeln!(
                            f,
                            "    resets {} {} → {}",
                            r.key,
                            crate::events::short(&r.from),
                            crate::events::short(&r.to)
                        )?;
                    }
                    if *mode == Some(RestartMode::Discard) && o.resets.is_empty() {
                        writeln!(f, "    moves no branch")?;
                    }
                }
            }
        }
        if self.held {
            writeln!(
                f,
                "  a restart is held on this ticket; this is advisory, and the apply checks again"
            )?;
        }
        Ok(())
    }
}

/// A restart that passed its checks: the live file and where the
/// ticket stands in each copy.
struct Checked {
    /// The live file's text, written as the new copy.
    text: String,
    new: Pipeline,
    /// The stage the ticket stands at, by name.
    from: String,
    /// The stage it is put at, by name.
    to: String,
    /// The first stage of the ticket's copy whose work is discarded:
    /// `to` itself, or the stage after a live-only `to`.
    target_old: usize,
    /// `to`'s index in the live file.
    target_new: usize,
    /// `to` is earlier than the current stage, or only the live file has
    /// it: the work from `target_old` on is discarded, and the branches
    /// are reset where needed.
    ranged: bool,
    /// The stages whose work is discarded, by name: from `target_old` on
    /// in the ticket's copy for a ranged restart, the current stage alone
    /// for a plain one.
    range: Vec<String>,
    /// The newest entry recorded for `target_old` on a ranged restart:
    /// the heads the branches go back to and the lane state put back.
    entry: Option<StageEntry>,
    /// The branches of a ranged restart and the head each goes back to;
    /// empty for a plain one and a keep one.
    targets: Vec<Target>,
    /// Keeps the branches: nothing is reset, the later work is superseded
    /// rather than discarded. Never true for a same-stage restart, which
    /// has no range to keep.
    keep: bool,
}

/// A branch a ranged restart moves: its key in `StageEntry::heads`, its
/// tree, the branch checked out there, and the head it goes back to,
/// which is its current head when no reset is needed.
struct Target {
    key: String,
    dir: PathBuf,
    branch: String,
    to: String,
}

/// How `target` is read for changes: the root as the ticket's tree with
/// the lanes in `nested` (by key) read on their own and kept out of it,
/// a lane on its own.
fn read_as<'a>(
    target: &'a Target,
    nested: &[(String, PathBuf)],
) -> (Option<&'a std::path::Path>, Vec<(String, PathBuf)>) {
    if target.key == "root" {
        (Some(target.dir.as_path()), nested.to_vec())
    } else {
        (None, vec![(target.key.clone(), target.dir.clone())])
    }
}

impl Runner {
    /// Put a ticket at `stage` (its current one when `None`) under a
    /// fresh copy of the project's live pipeline. Checked before
    /// anything is written; then the intent is saved with `Parking`, and
    /// the park sequence applies it once every process is read back as
    /// gone, now or on a later pass. The ticket comes back as it stands:
    /// active with the restart applied, still parking, or parked with
    /// why the restart is held.
    ///
    /// A `note` is for the stage's next agent: the apply sends the
    /// discarded attempt back with it, so the agent runs again with the
    /// note and without a `rerun` question. A restart held already keeps
    /// its note when this one gives none and goes to the same stage.
    ///
    /// `mode` matters only for a ranged restart. `Keep` leaves every
    /// branch where it is; `Discard` puts them back. With neither, a
    /// ranged restart that would cancel an agent's completed work or
    /// move a branch is refused with what each mode would do; one that
    /// would do neither goes ahead as a discard. A held restart carried
    /// on keeps its mode, and is refused another once it reset a branch.
    pub fn restart(
        &mut self,
        ticket: &str,
        stage: Option<&str>,
        note: Option<&str>,
        mode: Option<RestartMode>,
        now_ms: u64,
    ) -> Result<Ticket> {
        self.transaction(|r| {
            let mut t = r.load_ticket(ticket)?;
            refuse_unrestartable(&t)?;
            // A supervisor never restarts a ticket mid-deploy: the restart
            // would run it again over a half-applied deploy. The owner may.
            if r.actor.is_some()
                && let Some((_, running)) =
                    crate::runner_cmd::mid_apply(std::slice::from_ref(&t), |t| r.pipeline_of(t))?
            {
                bail!("ticket {ticket} is running `{running}`; restart it when that stage ends");
            }
            let old = r.pipeline_of(&t)?;
            let to = target_name(&t, &old, stage);
            let ranged = to != target_name(&t, &old, None);
            let same_held = t
                .restart
                .as_ref()
                .filter(|i| target_name(&t, &old, i.stage.as_deref()) == to)
                .cloned();
            let mode = if ranged {
                match (mode, &same_held) {
                    (Some(m), Some(intent)) => {
                        let held = intent.mode.unwrap_or(RestartMode::Discard);
                        if m != held && !intent.reset.is_empty() {
                            bail!(
                                "ticket {ticket}: a restart at {to} has already reset {}; finish it with `dispatch restart {ticket} {to}`, or close the ticket",
                                joined(&intent.reset)
                            );
                        }
                        Some(m)
                    }
                    (Some(m), None) => Some(m),
                    (None, Some(intent)) => Some(intent.mode.unwrap_or(RestartMode::Discard)),
                    (None, None) => {
                        let plan = r.plan_of(&t, &old, stage, note, None)?;
                        // Refused in every mode: no mode would help. The
                        // plan is built here to see that; `check_restart`
                        // below runs again on purpose for the mode chosen.
                        if let Some(why) = refused_in_every_mode(&plan) {
                            bail!("{why}");
                        }
                        if needs_choice(&t, &plan) {
                            bail!(
                                "{plan}a ranged restart that would discard an agent's work or move a branch needs a mode: add --keep or --discard"
                            );
                        }
                        Some(RestartMode::Discard)
                    }
                }
            } else {
                None
            };
            let keep = mode == Some(RestartMode::Keep);
            let checked = r.check_restart(&t, &old, stage, keep)?;
            if note.is_some() {
                check_note(&t, &checked)?;
            }
            let mut kept_note = None;
            let carried = match &t.restart {
                Some(intent) => {
                    let earlier = target_name(&t, &old, intent.stage.as_deref());
                    if earlier == checked.to {
                        kept_note.clone_from(&intent.note);
                        intent.reset.clone()
                    } else if intent.reset.is_empty() {
                        Vec::new()
                    } else {
                        bail!(
                            "ticket {ticket}: a restart at {earlier} has already reset {}; finish it with `dispatch restart {ticket} {earlier}`, or close the ticket",
                            joined(&intent.reset)
                        );
                    }
                }
                None => Vec::new(),
            };
            t.restart = Some(RestartIntent {
                stage: stage.map(str::to_owned),
                made_ms: now_ms,
                reset: carried,
                note: note.map(str::to_owned).or(kept_note),
                mode,
            });
            let mut ps = r.load_project(&t.project)?;
            let before = ps.clone();
            let parked = r.park_by(
                &mut t,
                &mut ps,
                &format!("restarting at {}", checked.to),
                r.actor.clone(),
                now_ms,
            );
            if ps != before {
                r.save_project(&ps)?;
            }
            parked?;
            Ok(t)
        })
    }

    /// What `dispatch restart` with these arguments would do, read and
    /// never written: each mode's cancellations and resets, or why it is
    /// refused. A ranged restart that names no mode is shown in both.
    /// Advisory for a ticket with a restart held or still parking: the
    /// apply checks everything again.
    pub fn restart_plan(
        &self,
        ticket: &str,
        stage: Option<&str>,
        note: Option<&str>,
        mode: Option<RestartMode>,
    ) -> Result<RestartPlan> {
        let t = self.load_ticket(ticket)?;
        refuse_unrestartable(&t)?;
        let old = self.pipeline_of(&t)?;
        self.plan_of(&t, &old, stage, note, mode)
    }

    fn plan_of(
        &self,
        t: &Ticket,
        old: &Pipeline,
        stage: Option<&str>,
        note: Option<&str>,
        mode: Option<RestartMode>,
    ) -> Result<RestartPlan> {
        let Some(from) = old.stages.get(t.stage).map(|s| s.name.clone()) else {
            bail!("ticket {} is past its last stage", t.id);
        };
        let to = target_name(t, old, stage);
        let ranged = to != from;
        let modes: Vec<Option<RestartMode>> = match (ranged, mode) {
            (false, _) => vec![None],
            (true, Some(m)) => vec![Some(m)],
            (true, None) => vec![Some(RestartMode::Keep), Some(RestartMode::Discard)],
        };
        let mut runs_again = Vec::new();
        let mut options = Vec::new();
        for m in modes {
            let keep = m == Some(RestartMode::Keep);
            let outcome = match self.check_restart(t, old, stage, keep) {
                Err(e) => Err(format!("{e:#}")),
                Ok(c) => {
                    let noted = match note {
                        Some(_) => check_note(t, &c).map_err(|e| format!("{e:#}")),
                        None => Ok(()),
                    };
                    if runs_again.is_empty() {
                        if !c.range.contains(&c.to) {
                            runs_again.push(c.to.clone());
                        }
                        runs_again.extend(c.range.iter().cloned());
                    }
                    noted.map(|()| self.outcome(t, old, &c))
                }
            };
            options.push((m, outcome));
        }
        Ok(RestartPlan {
            ticket: t.id.clone(),
            from,
            to,
            ranged,
            runs_again,
            options,
            held: t.restart.is_some(),
        })
    }

    /// What a checked restart cancels and resets, read from the record
    /// and the branches' heads; a reset the held intent already did is
    /// not listed again.
    fn outcome(&self, t: &Ticket, old: &Pipeline, c: &Checked) -> Outcome {
        let stages = if c.keep {
            keep_range(old, c)
        } else {
            c.range.clone()
        };
        let cancelled = completed_in(t, &stages, None, c.entry.as_ref());
        let done: Vec<&str> = t
            .restart
            .iter()
            .flat_map(|i| i.reset.iter().map(|h| h.key.as_str()))
            .collect();
        let mut resets = Vec::new();
        for target in c.targets.iter().filter(|x| !done.contains(&x.key.as_str())) {
            if let Ok(Some(head)) = self.git.branch_head(&target.dir, &target.branch)
                && head != target.to
            {
                resets.push(PlannedReset {
                    key: target.key.clone(),
                    from: head,
                    to: target.to.clone(),
                });
            }
        }
        Outcome { cancelled, resets }
    }

    /// Everything a restart is refused for, read before anything is
    /// written: the live file, the stage named, the lanes and project
    /// unchanged, and for a ranged restart the heads to reset to.
    ///
    /// A keep restart moves nothing, so it is not refused for a project
    /// that works in place, for heads it cannot reset to, or for a pull
    /// request whose branches moved.
    fn check_restart(
        &self,
        t: &Ticket,
        old: &Pipeline,
        stage: Option<&str>,
        keep: bool,
    ) -> Result<Checked> {
        let path = if t.source.is_pull_request() {
            self.data.pr_pipeline(&t.project)
        } else {
            self.data.pipeline(&t.project)
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("the live pipeline {} cannot be read", path.display()))?;
        let new = Pipeline::parse(&text)
            .with_context(|| format!("the live pipeline {} does not parse", path.display()))?;
        if let Err(e) = new.validate_for_take() {
            bail!("the live pipeline {}: {e}", path.display());
        }
        if new.project.name != t.project {
            bail!(
                "the live pipeline {} names project {}, not {}",
                path.display(),
                new.project.name,
                t.project
            );
        }
        let Some(from) = old.stages.get(t.stage).map(|s| s.name.clone()) else {
            bail!("ticket {} is past its last stage", t.id);
        };
        let to = stage.map_or_else(|| from.clone(), str::to_owned);
        let (target_old, target_new, live_only) = locate(t, old, &new, &from, &to)?;
        for lane in &t.lanes {
            let Some(live) = new.lane(&lane.name) else {
                bail!(
                    "the live pipeline drops lane {}, which this ticket has",
                    lane.name
                );
            };
            let Some(mine) = old.lane(&lane.name) else {
                bail!(
                    "this ticket's own pipeline has no lane {}, so the live one cannot be compared with it",
                    lane.name
                );
            };
            if let Some(difference) = lane_difference(mine, live) {
                bail!("the live pipeline changes lane {}: {difference}", lane.name);
            }
        }
        let (a, b) = (&old.project, &new.project);
        if (&a.repo, &a.base, &a.remote, &a.worktrees)
            != (&b.repo, &b.base, &b.remote, &b.worktrees)
        {
            bail!("the live pipeline changes the project's repo, base, remote or worktrees");
        }
        if new.cuts_worktrees() && !t.source.is_pull_request() {
            check_branches(t, old, &new)?;
        }
        let ranged = target_old < t.stage || live_only;
        let mut targets = Vec::new();
        let mut range = vec![from.clone()];
        let mut entry = None;
        let keep = keep && ranged;
        if ranged {
            range = old.stages[target_old..]
                .iter()
                .map(|s| s.name.clone())
                .collect();
        }
        if ranged && !keep {
            if !old.cuts_worktrees() {
                bail!("the project works in place, so there is no branch to reset to {to}");
            }
            entry = latest_entry(t, &old.stages[target_old].name).cloned();
            let found = self.reset_targets(t, old, &to, &range, entry.as_ref());
            // Someone else's branches are never moved: a pull-request
            // ticket goes back only when every branch already stands
            // where the restart would put it.
            if t.source.is_pull_request() {
                let moved = match &found {
                    Ok(found) => self.unmoved(found, &to).err(),
                    Err(why) => Some(why.clone()),
                };
                if let Some(why) = moved {
                    bail!("{} ({why})", pr_refusal(t));
                }
            }
            targets = found.map_err(anyhow::Error::msg)?;
        }
        Ok(Checked {
            text,
            new,
            from,
            to,
            target_old,
            target_new,
            ranged,
            range,
            entry,
            targets,
            keep,
        })
    }

    /// The restart a park carried, applied once every process is read
    /// back as gone. A check the live file now fails, or a branch git
    /// will not move, parks the ticket with why and keeps the intent:
    /// `dispatch restart` again carries it on, from the resets already
    /// saved.
    pub(crate) fn apply_restart(&mut self, t: &mut Ticket, now_ms: u64) -> Result<()> {
        let Some(intent) = t.restart.clone() else {
            return Ok(());
        };
        let old = match self.pipeline_of(t) {
            Ok(p) => p,
            Err(e) => {
                return self.hold_restart(t, intent.stage.as_deref(), &format!("{e:#}"), now_ms);
            }
        };
        let to = target_name(t, &old, intent.stage.as_deref());
        let keep = intent.mode == Some(RestartMode::Keep);
        let mut checked = match self.check_restart(t, &old, intent.stage.as_deref(), keep) {
            Ok(c) => c,
            Err(e) => return self.hold_restart(t, Some(&to), &format!("{e:#}"), now_ms),
        };
        let targets = std::mem::take(&mut checked.targets);
        let left_out = unchosen_lanes(t, &old);
        if let Some(why) = self.reset_heads(t, targets, &left_out, now_ms)? {
            return self.hold_restart(t, Some(&to), &why, now_ms);
        }
        // Every lane is chosen again below and asked about afresh, so a
        // lane left detached as not chosen goes back on its branch first.
        // It comes last of what can hold the restart, so a held one never
        // leaves a lane attached that the record still says is not chosen.
        if lanes_again(&old, &checked)
            && let Err(why) = self.attach_lanes(t, &old)
        {
            return self.hold_restart(t, Some(&to), &why, now_ms);
        }
        let before = t.pipeline_file.clone();
        let after = self
            .data
            .ticket_dir(&t.id)
            .join(format!("pipeline.{}.toml", t.restarts.len() + 2));
        crate::store::atomic_write(&after, checked.text.as_bytes())?;
        let reset = t
            .restart
            .as_ref()
            .map(|i| i.reset.clone())
            .unwrap_or_default();
        let discarded = if checked.keep {
            supersede(t, &old, &checked, intent.note.as_deref())
        } else {
            discard(t, &old, &checked, intent.note.as_deref())
        };
        if let Some(note) = &intent.note {
            send_back_with(t, &checked.to, note);
        } else if checked.keep && checked.new.stages[checked.target_new].kind() == StageKind::Agent
        {
            // The agent runs again on what is there, told so.
            send_back_with(t, &checked.to, KEEP_WITHOUT_NOTE);
        }
        let setup_again = setup_changed(t, &old, &checked.new);
        if let Some(entry) = &checked.entry {
            // The tree's head goes back only when the entry read it, and
            // its bring-up, with the base of each repo-less lane it moved,
            // must keep describing the head it has.
            let tree_reset = entry.heads.contains_key("root");
            for lane in &mut t.lanes {
                if let Some(at) = entry.lanes.get(&lane.name) {
                    if tree_reset || old.lane(&lane.name).is_some_and(|p| p.repo.is_some()) {
                        lane.base_sha.clone_from(&at.base_sha);
                    }
                    lane.refreshed.clone_from(&at.refreshed);
                    lane.conflict.clone_from(&at.conflict);
                }
            }
            if tree_reset {
                t.tree_refreshed.clone_from(&entry.tree_refreshed);
            }
            restore_bases(t, &old, entry, tree_reset);
        }
        remap(t, &old, &checked);
        t.pipeline_file.clone_from(&after);
        t.pipeline_fingerprint = Pipeline::fingerprint(&checked.text);
        t.restarts.push(Restart {
            at_ms: now_ms,
            from: checked.from.clone(),
            to: checked.to.clone(),
            before,
            after,
            discarded,
            reset,
            setup_again,
            note: intent.note.clone(),
            mode: checked.ranged.then_some(if checked.keep {
                RestartMode::Keep
            } else {
                RestartMode::Discard
            }),
        });
        t.restart = None;
        t.state = TicketState::Active;
        t.state_by = None;
        // A keep restart moves no branch, so the entry the ticket first
        // took the stage with still names the heads a later discard
        // goes back to.
        if checked.ranged && !checked.keep {
            self.record_entry(t, now_ms);
        }
        log::warn!(
            "ticket {} restarted at {} from {}",
            t.id,
            checked.to,
            checked.from
        );
        self.save_ticket(t, now_ms)
    }

    /// The ticket parked with why its restart cannot apply now; the
    /// intent stays for `dispatch restart` to carry on. `to` is `None`
    /// when no pipeline is readable to name the current stage from.
    fn hold_restart(
        &mut self,
        t: &mut Ticket,
        to: Option<&str>,
        why: &str,
        now_ms: u64,
    ) -> Result<()> {
        let reason = match to {
            Some(to) => format!("restart at {to} held: {why}"),
            None => format!("restart held: {why}"),
        };
        // A park command still to run holds the ticket at `parking`;
        // the next pass runs it and writes `parked`.
        let command = self
            .pipeline_of(t)
            .is_ok_and(|p| p.after.argv(AfterKind::Park).is_some());
        if command {
            log::warn!("ticket {} parking for its park command: {reason}", t.id);
            t.state = TicketState::Parking { reason };
            t.park_held = true;
        } else {
            log::warn!("ticket {} parked: {reason}", t.id);
            t.state = TicketState::Parked { reason };
        }
        self.save_ticket(t, now_ms)
    }

    /// Each branch whose head differs from its target's moved back to
    /// it, with `git reset --keep`: every one checked (on its branch, not
    /// mid-rebase, clean) before any moves, then each reset saved on the
    /// intent as it lands, so a restart cut short never moves a branch
    /// twice. `left_out` is the unchosen lanes' worktrees, kept out of
    /// the tree's read unread. `Some(why)` when the restart must hold.
    fn reset_heads(
        &mut self,
        t: &mut Ticket,
        targets: Vec<Target>,
        left_out: &[PathBuf],
        now_ms: u64,
    ) -> Result<Option<String>> {
        let done: Vec<String> = t
            .restart
            .as_ref()
            .map(|i| i.reset.iter().map(|h| h.key.clone()).collect())
            .unwrap_or_default();
        let nested: Vec<(String, PathBuf)> = targets
            .iter()
            .filter(|x| x.key != "root")
            .map(|x| (x.key.clone(), x.dir.clone()))
            .collect();
        let mut moves: Vec<(Target, String)> = Vec::new();
        for target in targets.into_iter().filter(|x| !done.contains(&x.key)) {
            let current = match self.git.branch_head(&target.dir, &target.branch) {
                Ok(Some(head)) => head,
                Ok(None) => {
                    return Ok(Some(format!(
                        "{} is not on its branch {}",
                        target.dir.display(),
                        target.branch
                    )));
                }
                Err(e) => return Ok(Some(format!("{e:#}"))),
            };
            if current == target.to {
                continue;
            }
            if t.source.is_pull_request() {
                return Ok(Some(pr_refusal(t)));
            }
            if matches!(self.git.rebase_in_progress(&target.dir), Ok(true)) {
                return Ok(Some(format!("{} is mid-rebase", target.dir.display())));
            }
            // A clean nested lane is untracked content in the ticket's
            // tree, so the tree is read with those lanes left out. An
            // unchosen one is never reset, so it is not read at all.
            let (tree, lanes) = read_as(&target, &nested);
            let changed = crate::git::dirty(&*self.git, tree, &lanes, left_out)?;
            if !changed.is_empty() {
                return Ok(Some(format!(
                    "changes in {}",
                    crate::git::listing(&changed, "root")
                )));
            }
            moves.push((target, current));
        }
        let made_ms = t.restart.as_ref().map_or(now_ms, |i| i.made_ms);
        for (target, current) in moves {
            // The discarded head is kept under a ref of its own first, so
            // it outlives the reflog; nothing moves when it cannot be.
            let saved = format!("refs/dispatch/restart/{}/{made_ms}-{}", t.id, target.key);
            if let Err(e) = self.git.keep_ref(&target.dir, &saved, &current) {
                return Ok(Some(format!(
                    "{}'s head {current} cannot be kept as {saved}: {e:#}",
                    target.key
                )));
            }
            if let Err(e) = self.git.reset_branch(&target.dir, &target.to, &current) {
                return Ok(Some(format!("{e:#}")));
            }
            log::info!(
                "ticket {} {} reset from {current} to {}",
                t.id,
                target.key,
                target.to
            );
            if let Some(intent) = &mut t.restart {
                intent.reset.push(HeadReset {
                    key: target.key.clone(),
                    from: current,
                    to: target.to.clone(),
                    saved_as: Some(saved),
                });
            }
            self.save_ticket(t, now_ms)?;
        }
        Ok(None)
    }

    /// The branches a ranged restart to `to` moves, and the head each
    /// goes back to: the ticket's tree, and each lane with a repository
    /// of its own (a lane that is a path in the tree shares the tree's
    /// branch). `range` is the stages whose work is discarded and
    /// `entry` the heads recorded as the ticket entered the first of
    /// them. A reset is only needed when something after the target can
    /// have moved a branch, so for each branch:
    ///
    /// 1. the entry's head for it, when the entry has one;
    /// 2. else its current head, when no attempt can have moved it: no
    ///    agent, workflow or review attempt in the range in any state (a
    ///    failed or cancelled agent may have committed), and no rebaser
    ///    after the entry (any rebaser, without one);
    /// 3. else its current head, when it is on its branch, not
    ///    mid-rebase, has no commits beyond its base and a clean tree;
    /// 4. else the restart is refused.
    ///
    /// A gate-only attempt is assumed not to commit: its stage runs no
    /// agent, but its command gate runs the user's command in the lane
    /// tree, and nothing stops that command from committing. A commit it
    /// does make is kept and recorded in the entry the restart writes.
    /// `Err` is the refusal.
    fn reset_targets(
        &self,
        t: &Ticket,
        old: &Pipeline,
        to: &str,
        range: &[String],
        entry: Option<&StageEntry>,
    ) -> Result<Vec<Target>, String> {
        // Each branch with the base its own commits are counted from.
        let mut branches: Vec<(Target, String)> = Vec::new();
        if let Some(tree) = &t.tree {
            let recorded = t
                .lanes
                .iter()
                .filter(|l| !l.removed && old.lane(&l.name).is_some_and(|p| p.repo.is_none()))
                .find_map(|l| l.base_sha.clone());
            let base = recorded.unwrap_or_else(|| crate::base::tree_start(t, old));
            branches.push((
                Target {
                    key: "root".to_owned(),
                    dir: tree.clone(),
                    branch: tree_branch(t, old, tree_pr(t, old)).map_err(|e| format!("{e:#}"))?,
                    to: String::new(),
                },
                base,
            ));
        }
        // A lane not chosen never ran a stage, so it has no head to put
        // back, and it sits detached at its base, which every check
        // below would refuse.
        for lane in t.lanes.iter().filter(|l| !l.removed && l.chosen) {
            if let Some(p) = old.lane(&lane.name).filter(|l| l.repo.is_some()) {
                let base = lane
                    .base_sha
                    .clone()
                    .unwrap_or_else(|| crate::base::lane_start(t, old, p));
                branches.push((
                    Target {
                        key: lane.name.clone(),
                        dir: lane.worktree.clone(),
                        branch: lane.branch.clone(),
                        to: String::new(),
                    },
                    base,
                ));
            }
        }
        let may_have_moved = t.attempts.iter().any(|a| {
            let in_range = range.contains(&a.stage) && a.kind != AttemptKind::GateOnly;
            let rebaser = entry.map_or(a.stage == REFRESH || a.stage == RESOLUTION, |e| {
                after_entry(a, e)
            });
            in_range || rebaser
        });
        let nested: Vec<(String, PathBuf)> = branches
            .iter()
            .filter(|(x, _)| x.key != "root")
            .map(|(x, _)| (x.key.clone(), x.dir.clone()))
            .collect();
        let left_out = unchosen_lanes(t, old);
        let mut out = Vec::new();
        for (mut target, base) in branches {
            if let Some(head) = entry.and_then(|e| e.heads.get(&target.key)) {
                target.to.clone_from(head);
                out.push(target);
                continue;
            }
            let unrecorded = format!(
                "no head is recorded for {to} on this ticket and {}",
                target.key
            );
            let current = match self.git.branch_head(&target.dir, &target.branch) {
                Ok(Some(head)) => head,
                Ok(None) => {
                    return Err(format!(
                        "{unrecorded} is not on its branch {}; check it out, or restart at the current stage",
                        target.branch
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "{unrecorded}'s head cannot be read ({e:#}); restart at the current stage"
                    ));
                }
            };
            if may_have_moved {
                self.at_base(&target, &base, &nested, &left_out, &unrecorded)?;
            }
            target.to = current;
            out.push(target);
        }
        Ok(out)
    }

    /// Whether every branch already stands at the head a restart would
    /// put it at, so a restart to `to` moves nothing. `Err` names the
    /// first that does not.
    fn unmoved(&self, targets: &[Target], to: &str) -> Result<(), String> {
        for target in targets {
            match self.git.branch_head(&target.dir, &target.branch) {
                Ok(Some(head)) if head == target.to => {}
                Ok(Some(_)) => return Err(format!("{} moved since {to}", target.key)),
                Ok(None) => {
                    return Err(format!(
                        "{} is not on its branch {}",
                        target.key, target.branch
                    ));
                }
                Err(e) => return Err(format!("{}'s head cannot be read: {e:#}", target.key)),
            }
        }
        Ok(())
    }

    /// Whether a branch with no recorded head may stay where it is
    /// although something after the target can have moved it: not
    /// mid-rebase, no commits beyond `base`, and a clean tree. `nested`
    /// is the chosen lanes with repositories of their own, `left_out` the
    /// unchosen ones, kept out of the tree's read unread; `unrecorded`
    /// starts each refusal. `Err` is the refusal, naming which check
    /// failed.
    fn at_base(
        &self,
        target: &Target,
        base: &str,
        nested: &[(String, PathBuf)],
        left_out: &[PathBuf],
        unrecorded: &str,
    ) -> Result<(), String> {
        match self.git.rebase_in_progress(&target.dir) {
            Ok(false) => {}
            Ok(true) => {
                return Err(format!(
                    "{unrecorded} is mid-rebase; finish or abort the rebase, or restart at the current stage"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "{unrecorded} cannot be read for a rebase in progress ({e:#}); restart at the current stage"
                ));
            }
        }
        match self.git.commits(&target.dir, base, "HEAD") {
            Ok(c) if c.is_empty() => {}
            Ok(_) => {
                return Err(format!(
                    "{unrecorded} has moved from its base; restart at the current stage, or close and retake"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "{unrecorded}'s commits beyond its base cannot be read ({e:#}); restart at the current stage"
                ));
            }
        }
        // A clean nested lane is untracked content in the ticket's
        // tree, so the tree is read with those lanes left out. An
        // unchosen one is never reset, so it is not read at all.
        let (tree, lanes) = read_as(target, nested);
        let changed =
            crate::git::dirty(&*self.git, tree, &lanes, left_out).map_err(|e| format!("{e:#}"))?;
        if !changed.is_empty() {
            return Err(format!(
                "{unrecorded} has uncommitted changes in {}; clean the tree, or restart at the current stage",
                crate::git::listing(&changed, "root")
            ));
        }
        Ok(())
    }

    /// What each branch stands at as the ticket enters its current
    /// stage, pushed onto `entered`; the caller saves. Heads are read
    /// from the trees, which is local and cheap; one that cannot be read
    /// is left out with a log line and fails nothing now. A later ranged
    /// restart to this stage then keeps that branch where it is if
    /// nothing after the stage can have moved it or it is at its base,
    /// and is refused for it otherwise. A project that works in place
    /// has no branches to record.
    pub(crate) fn record_entry(&self, t: &mut Ticket, now_ms: u64) {
        let Some(tree) = t.tree.clone() else {
            return;
        };
        let names = crate::events::stage_names(t);
        let Some(stage) = names.get(t.stage).cloned() else {
            return;
        };
        let mut heads = BTreeMap::new();
        let mut read = |key: &str, dir: &std::path::Path| match self.git.head(dir) {
            Ok(head) => {
                heads.insert(key.to_owned(), head);
            }
            Err(e) => log::info!(
                "ticket {} entering {stage}: {key}'s head unreadable: {e:#}",
                t.id
            ),
        };
        read("root", &tree);
        let mut lanes = BTreeMap::new();
        for lane in t.lanes.iter().filter(|l| !l.removed) {
            read(&lane.name, &lane.worktree);
            lanes.insert(
                lane.name.clone(),
                LaneAtEntry {
                    base_sha: lane.base_sha.clone(),
                    refreshed: lane.refreshed.clone(),
                    conflict: lane.conflict.clone(),
                },
            );
        }
        t.entered.push(StageEntry {
            stage,
            at_ms: now_ms,
            heads,
            lanes,
            tree_refreshed: t.tree_refreshed.clone(),
            bases: t.bases.clone(),
        });
    }
}

/// Where `to` stands in each copy: its index in the ticket's copy (the
/// stage after it when only the live file has it), its index in the
/// live file, and whether only the live file has it. Refused when it
/// comes after the current stage `from` (or, for a live-only `to`, when
/// the live file lacks `from` and the stage after `to` is later than
/// it), or a stage before it in the live file was never run.
fn locate(
    t: &Ticket,
    old: &Pipeline,
    new: &Pipeline,
    from: &str,
    to: &str,
) -> Result<(usize, usize, bool)> {
    let in_old = old.stages.iter().position(|s| s.name == to);
    let Some(target_new) = new.stages.iter().position(|s| s.name == to) else {
        if in_old.is_none() {
            bail!("{to} is not a stage of ticket {}'s pipeline", t.id);
        }
        bail!("the live pipeline has no stage {to}");
    };
    // When the live file renamed or dropped the current stage, the
    // follower of a live-only `to` can land after it without `to` being
    // later; say what is actually missing.
    let after = || {
        if new.stages.iter().any(|s| s.name == from) {
            format!("{to} comes after the current stage {from}; a restart only goes back")
        } else {
            format!("the live pipeline has no stage {from}, the ticket's current stage")
        }
    };
    // A stage only the live file has stands where the first live
    // stage after it that the ticket ran stands.
    let live_only = in_old.is_none();
    let target_old = match in_old {
        Some(i) => i,
        None => new.stages[target_new + 1..]
            .iter()
            .find_map(|s| old.stages.iter().position(|o| o.name == s.name))
            .ok_or_else(|| anyhow::anyhow!(after()))?,
    };
    if target_old > t.stage {
        bail!("{}", after());
    }
    let ran: Vec<&str> = old.stages[..target_old]
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    if let Some(added) = new.stages[..target_new]
        .iter()
        .find(|s| !ran.contains(&s.name.as_str()))
    {
        // A restart at the added stage is ranged, so it is pointed
        // at only for a ticket that can take one.
        let advice = if can_range(t, old) {
            format!("; restart it at {} to run it", added.name)
        } else {
            String::new()
        };
        bail!(
            "the live pipeline adds {} before {to}, which this ticket never ran{advice}",
            added.name
        );
    }
    Ok((target_old, target_new, live_only))
}

/// How the live file's `new` differs from the ticket's `old` in where
/// the lane lives and what it branches from: each differing field as
/// `<field> <old> to <new>`, joined with "; ", or `None` when a restart
/// may keep the lane's worktree. `path` is a filesystem path and shown
/// as is; the URL fields have any user or password removed. A `repo`
/// that names the same repository on another host of the same provider
/// is no difference: the clone already made is still that repository.
fn lane_difference(old: &Lane, new: &Lane) -> Option<String> {
    fn shown(v: Option<&String>) -> String {
        v.map_or_else(|| "none".to_owned(), |s| without_userinfo(s))
    }
    let mut out = Vec::new();
    if old.path != new.path {
        out.push(format!(
            "path {} to {}",
            old.path.display(),
            new.path.display()
        ));
    }
    let same_repo = match (&old.repo, &new.repo) {
        (Some(a), Some(b)) => same_repository(a, b),
        (a, b) => a == b,
    };
    if !same_repo {
        out.push(format!(
            "repo {} to {}",
            shown(old.repo.as_ref()),
            shown(new.repo.as_ref())
        ));
    }
    for (field, a, b) in [
        ("base", &old.base, &new.base),
        ("remote", &old.remote, &new.remote),
    ] {
        if a != b {
            out.push(format!(
                "{field} {} to {}",
                shown(a.as_ref()),
                shown(b.as_ref())
            ));
        }
    }
    (!out.is_empty()).then(|| out.join("; "))
}

/// The bases a discard puts back with the heads and `base_sha` they
/// describe, from the stage entry: a lane with a repository always, the
/// tree's (`root`) when the tree was reset.
fn restore_bases(t: &mut Ticket, old: &Pipeline, entry: &StageEntry, tree_reset: bool) {
    let keys: std::collections::BTreeSet<String> =
        t.bases.keys().chain(entry.bases.keys()).cloned().collect();
    for key in keys {
        let restored = if key == crate::base::ROOT {
            tree_reset
        } else {
            old.lane(&key).is_some_and(|p| p.repo.is_some())
        };
        if !restored {
            continue;
        }
        match entry.bases.get(&key) {
            Some(b) => {
                t.bases.insert(key, b.clone());
            }
            None => {
                t.bases.remove(&key);
            }
        }
    }
}

/// Whether two remote URLs name one repository: the same provider and
/// the same `owner/name`, however the URL is spelled (SSH, scp-like or
/// HTTPS, with or without user, port or `.git`). A URL that is not a
/// remote (a local path) names only itself.
fn same_repository(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (repo_identity(a), repo_identity(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// A remote URL as (`scheme://` or empty, authority, rest), where rest
/// starts at the `/` or `:` that begins the path; `None` for a local
/// path or a bare name, which has no authority.
fn split_remote(url: &str) -> Option<(&str, &str, &str)> {
    if let Some((scheme, rest)) = url.split_once("://") {
        let end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        return Some((&url[..scheme.len() + 3], authority, path));
    }
    match (url.find(':'), url.find('/')) {
        // scp-like: a colon before any slash.
        (Some(c), slash) if slash.is_none_or(|s| c < s) => Some(("", &url[..c], &url[c..])),
        _ => None,
    }
}

/// The provider and path a remote URL names, or `None` for one that is
/// not a remote. Bitbucket's SSH and HTTPS hosts are one provider, as
/// `guess_provider` has it; any other host is its own.
fn repo_identity(url: &str) -> Option<(String, String)> {
    let (_, authority, rest) = split_remote(url)?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host
        .split_once(':')
        .map_or(host, |(h, _)| h)
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let path = rest.trim_matches(|c| c == '/' || c == ':');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() < 2 || segments.iter().any(|s| s.is_empty()) {
        return None;
    }
    // `guess_provider` does not read a URL with a port, so only the one
    // provider with several hosts is taken from it; any other is its host.
    let provider = if matches!(host.as_str(), "bitbucket.org" | "ssh.bitbucket.org")
        && crate::scheduler::guess_provider(url) == "bitbucket"
    {
        "bitbucket".to_owned()
    } else {
        host
    };
    Some((provider, path.to_owned()))
}

/// `url` with any user and password removed, for a message that may be
/// stored: a refusal at apply becomes the ticket's parked reason.
fn without_userinfo(url: &str) -> String {
    match split_remote(url) {
        Some((scheme, authority, rest)) => {
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            format!("{scheme}{host}{rest}")
        }
        None => url.to_owned(),
    }
}

/// The stage a restart goes to, by name: the one named, else the
/// current one.
fn target_name(t: &Ticket, p: &Pipeline, stage: Option<&str>) -> String {
    stage.map_or_else(
        || {
            p.stages
                .get(t.stage)
                .map_or_else(String::new, |s| s.name.clone())
        },
        str::to_owned,
    )
}

/// The newest entry recorded for `stage`.
fn latest_entry<'t>(t: &'t Ticket, stage: &str) -> Option<&'t StageEntry> {
    t.entered.iter().rev().find(|e| e.stage == stage)
}

/// Whether a ticket can take a ranged restart: its project cuts
/// worktrees, so there are branches to reset, and the branches are its
/// own, not a pull request's. A pull-request ticket may still take one
/// that moves nothing, but that is not one to point at.
fn can_range(t: &Ticket, old: &Pipeline) -> bool {
    old.cuts_worktrees() && !t.source.is_pull_request()
}

/// The worktrees of the lanes a ranged restart leaves alone: not
/// removed, not chosen, with a repository of their own (a lane without
/// one is a path in the tree, not a nested worktree). Such a lane is
/// never reset, so the tree's cleanliness check leaves it out unread.
fn unchosen_lanes(t: &Ticket, p: &Pipeline) -> Vec<PathBuf> {
    t.lanes
        .iter()
        .filter(|l| !l.removed && !l.chosen && p.lane(&l.name).is_some_and(|x| x.repo.is_some()))
        .map(|l| l.worktree.clone())
        .collect()
}

/// Why a pull-request ticket's ranged restart is refused.
fn pr_refusal(t: &Ticket) -> String {
    format!(
        "ticket {} reviews someone else's branches; restart it at its current stage",
        t.id
    )
}

/// A note is refused where it would reach no agent: at a stage that
/// runs none, or one with no attempt on this ticket to replace.
fn check_note(t: &Ticket, c: &Checked) -> Result<()> {
    let to = &c.to;
    if c.new.stages[c.target_new].kind() != StageKind::Agent {
        bail!("a note reaches only an agent stage's prompt; {to} runs none");
    }
    if !t.attempts.iter().any(|a| &a.stage == to) {
        bail!("{to} has not run on this ticket; a note goes to the attempt it replaces");
    }
    Ok(())
}

/// Each context `to` ran in sent back with `note`, as a human gate's
/// send-back does: its `rework` entry is the note and where that
/// context's latest attempt left its notes, so the next agent launches
/// with both and is not asked `rerun` first.
fn send_back_with(t: &mut Ticket, to: &str, note: &str) {
    let mut latest: BTreeMap<&str, &Attempt> = BTreeMap::new();
    for a in t.attempts.iter().filter(|a| a.stage == to) {
        let slot = latest.entry(a.context.as_str()).or_insert(a);
        if a.n > slot.n {
            *slot = a;
        }
    }
    let entries: Vec<(String, String)> = latest
        .into_iter()
        .map(|(ctx, a)| {
            let mut text = note.to_owned();
            if let Some(previous) = previous_notes(t, a) {
                text.push_str(&previous);
            }
            (rework_key(to, ctx), text)
        })
        .collect();
    t.rework.extend(entries);
}

/// A rebaser or a resolution review started after the entry: it worked
/// on a branch a reset to the entry moves away from.
fn after_entry(a: &Attempt, e: &StageEntry) -> bool {
    (a.stage == REFRESH || a.stage == RESOLUTION) && a.started_ms >= e.at_ms
}

/// The completed attempts in the range cancelled, so nothing reads them
/// as done; their decisions and the range's cancelled; `lanes` asked
/// again when it is in the range; and on a plain restart the attempts
/// whose checks may be run again under the new copy flagged so their
/// question offers `check`. Returns the attempts discarded. The reason
/// of the target stage's attempts quotes `note`, so a `rerun` answer
/// after a park can put it back; a later stage's agent was not sent
/// back, so its reason carries none.
fn discard(t: &mut Ticket, old: &Pipeline, c: &Checked, note: Option<&str>) -> Vec<(String, u32)> {
    let range = &c.range;
    let plain = format!("{DISCARDED_BY}{}", c.to);
    let noted = note.map(|note| format!("{plain}: {note}"));
    let discarded = cancel_completed(t, range, None, c.entry.as_ref(), |a| match &noted {
        Some(noted) if a.stage == c.to => noted.clone(),
        _ => plain.clone(),
    });
    if !c.ranged {
        let mut contexts: Vec<String> = t
            .attempts
            .iter()
            .filter(|a| a.stage == c.from)
            .map(|a| a.context.clone())
            .collect();
        contexts.sort();
        contexts.dedup();
        for ctx in contexts {
            let Some(a) = t
                .attempts
                .iter_mut()
                .filter(|a| a.stage == c.from && a.context == ctx)
                .max_by_key(|a| a.n)
            else {
                continue;
            };
            if !matches!(a.state, AttemptState::Cancelled { .. }) {
                continue;
            }
            let was_complete = discarded.contains(&(a.stage.clone(), a.n));
            // A finished review's fold and summary are done; checks that
            // pass would rewrite its commits again, so it gets no `check`.
            a.failed_at_checks |= match a.kind {
                AttemptKind::Agent => a.gate.is_some(),
                AttemptKind::Review => !was_complete && a.gate.is_some() && a.rewrite.is_none(),
                AttemptKind::Workflow | AttemptKind::GateOnly => false,
            };
        }
    }
    cancel_decisions_on(t, range);
    if lanes_again(old, c) {
        for lane in &mut t.lanes {
            lane.chosen = true;
        }
    }
    t.rework
        .retain(|key, _| !range.iter().any(|s| key.starts_with(&rework_key(s, ""))));
    discarded
}

/// A keep restart's cancellations: the completed attempts of its range,
/// less the `lanes` gate's stage, superseded, so each is run again
/// without a question when the ticket reaches its stage; the decisions
/// about them and on those stages cancelled; their notes dropped. The
/// `lanes` answer stands, since the work kept was built on it. The
/// target's attempts quote `note` as a discard does, so a `rerun` answer
/// after a park can put it back. Returns the attempts superseded.
fn supersede(
    t: &mut Ticket,
    old: &Pipeline,
    c: &Checked,
    note: Option<&str>,
) -> Vec<(String, u32)> {
    let stages = keep_range(old, c);
    let plain = format!("{SUPERSEDED_BY}restart at {}", c.to);
    let noted = note.map(|note| format!("{DISCARDED_BY}{}: {note}", c.to));
    let superseded = cancel_completed(t, &stages, None, None, |a| match &noted {
        Some(noted) if a.stage == c.to => noted.clone(),
        _ => plain.clone(),
    });
    cancel_decisions_on(t, &stages);
    t.rework
        .retain(|key, _| !stages.iter().any(|s| key.starts_with(&rework_key(s, ""))));
    superseded
}

/// A keep restart's range without the `lanes` gate's stage.
fn keep_range(old: &Pipeline, c: &Checked) -> Vec<String> {
    let lanes = lanes_stage(old);
    c.range
        .iter()
        .filter(|s| lanes.as_ref() != Some(*s))
        .cloned()
        .collect()
}

/// The stage whose human gate asks the `lanes` question, if any.
fn lanes_stage(old: &Pipeline) -> Option<String> {
    old.stages
        .iter()
        .find(|s| matches!(&s.gate, Some(Gate::Human { decision, .. }) if decision == "lanes"))
        .map(|s| s.name.clone())
}

/// The completed attempts of `stages`, in `contexts` when given, and any
/// rebaser or resolution review started after `entry`, as `(stage, n)`.
/// What a restart or a gate's `rerun` cancels; read alone, what a
/// preview lists.
#[must_use]
pub fn completed_in(
    t: &Ticket,
    stages: &[String],
    contexts: Option<&[String]>,
    entry: Option<&StageEntry>,
) -> Vec<(String, u32)> {
    t.attempts
        .iter()
        .filter(|a| a.state == AttemptState::Complete && covered(a, stages, contexts, entry))
        .map(|a| (a.stage.clone(), a.n))
        .collect()
}

fn covered(
    a: &Attempt,
    stages: &[String],
    contexts: Option<&[String]>,
    entry: Option<&StageEntry>,
) -> bool {
    let in_range = stages.contains(&a.stage) && contexts.is_none_or(|c| c.contains(&a.context));
    in_range || entry.is_some_and(|e| after_entry(a, e))
}

/// `completed_in` applied: each such attempt cancelled with the reason
/// `reason_of` gives it, and every decision about one cancelled with
/// it, so nothing reads it as done or waits on its question. Returns
/// the attempts cancelled.
pub fn cancel_completed(
    t: &mut Ticket,
    stages: &[String],
    contexts: Option<&[String]>,
    entry: Option<&StageEntry>,
    reason_of: impl Fn(&Attempt) -> String,
) -> Vec<(String, u32)> {
    let mut cancelled = Vec::new();
    for a in &mut t.attempts {
        if a.state == AttemptState::Complete && covered(a, stages, contexts, entry) {
            let reason = reason_of(a);
            a.state = AttemptState::Cancelled { reason };
            cancelled.push((a.stage.clone(), a.n));
        }
    }
    for d in &mut t.decisions {
        if d.state != DecisionState::Cancelled
            && d.attempt.as_ref().is_some_and(|k| cancelled.contains(k))
        {
            d.state = DecisionState::Cancelled;
        }
    }
    cancelled
}

/// Every decision on one of `stages` cancelled: a restart through them
/// asks each again when the ticket gets there.
fn cancel_decisions_on(t: &mut Ticket, stages: &[String]) {
    for d in &mut t.decisions {
        if d.state != DecisionState::Cancelled && stages.contains(&d.stage) {
            d.state = DecisionState::Cancelled;
        }
    }
}

/// Why `plan` is refused when every one of its modes is, else `None`.
fn refused_in_every_mode(plan: &RestartPlan) -> Option<&str> {
    let mut whys = plan.options.iter().map(|(_, o)| o.as_ref().err());
    let first = whys.next()??;
    whys.all(|w| w.is_some()).then_some(first.as_str())
}

/// Whether a ranged restart named no mode where it must: its discard is
/// refused, or would cancel the completed work of an agent (an agent,
/// review or workflow attempt), or move a branch.
fn needs_choice(t: &Ticket, plan: &RestartPlan) -> bool {
    plan.options.iter().any(|(m, o)| {
        *m == Some(RestartMode::Discard)
            && match o {
                Err(_) => true,
                Ok(o) => {
                    !o.resets.is_empty()
                        || o.cancelled.iter().any(|(stage, n)| {
                            t.attempts.iter().any(|a| {
                                &a.stage == stage && a.n == *n && a.kind != AttemptKind::GateOnly
                            })
                        })
                }
            }
    })
}

/// The resets of a held restart, for a refusal.
fn joined(reset: &[HeadReset]) -> String {
    let done: Vec<String> = reset.iter().map(ToString::to_string).collect();
    done.join(", ")
}

/// The ticket states no restart is taken in: closing or closed (a
/// retake), and still parking without a restart of its own.
fn refuse_unrestartable(t: &Ticket) -> Result<()> {
    let ticket = &t.id;
    match &t.state {
        TicketState::Closing { .. } | TicketState::Closed { .. } => bail!(
            "ticket {ticket} is {}; that is a retake: close it and take the issue again",
            t.state.label()
        ),
        TicketState::Parking { .. } if t.restart.is_none() || t.park_held => {
            bail!("ticket {ticket} is still parking; try again when it is parked")
        }
        _ => Ok(()),
    }
}

/// Whether the restart's range holds the `lanes` gate, so every lane is
/// chosen again until it is answered afresh.
fn lanes_again(old: &Pipeline, c: &Checked) -> bool {
    !c.keep
        && old.stages.iter().any(|s| {
            c.range.contains(&s.name)
                && matches!(&s.gate, Some(Gate::Human { decision, .. }) if decision == "lanes")
        })
}

/// The lanes whose `setup` differs between the copies, marked to run it
/// again before their next agent or checks.
fn setup_changed(t: &mut Ticket, old: &Pipeline, new: &Pipeline) -> Vec<String> {
    let mut again = Vec::new();
    for lane in t.lanes.iter_mut().filter(|l| !l.removed) {
        let before = old.lane(&lane.name).map(|l| &l.setup);
        let after = new.lane(&lane.name).map(|l| &l.setup);
        if before != after {
            lane.setup_done = false;
            again.push(lane.name.clone());
        }
    }
    again
}

/// Every stage index on the ticket moved into the new copy by name: the
/// current stage, the stage last brought up (kept on a plain restart so
/// no bring-up runs; cleared on a ranged one so the reset branches are
/// brought up on re-entry), and each recorded conflict's stage. A
/// conflict whose stage is gone from the new copy, or in the discarded
/// range, is dropped, so no resolution review is started on a stale
/// index.
fn remap(t: &mut Ticket, old: &Pipeline, c: &Checked) {
    let names: Vec<&str> = old.stages.iter().map(|s| s.name.as_str()).collect();
    let moved = |i: usize, drop_range: bool| -> Option<usize> {
        if drop_range && c.ranged && !c.keep && i >= c.target_old {
            return None;
        }
        let name = names.get(i)?;
        c.new.stages.iter().position(|s| s.name == *name)
    };
    let fix = |conflict: &mut Option<crate::ticket::RefreshConflict>| {
        if let Some(k) = conflict {
            match moved(k.stage, true) {
                Some(i) => k.stage = i,
                None => *conflict = None,
            }
        }
    };
    for lane in &mut t.lanes {
        fix(&mut lane.conflict);
        if let Some(r) = &mut lane.refreshed {
            fix(&mut r.conflict);
        }
    }
    for entry in &mut t.entered {
        for lane in entry.lanes.values_mut() {
            fix(&mut lane.conflict);
            if let Some(r) = &mut lane.refreshed {
                fix(&mut r.conflict);
            }
        }
    }
    // A keep restart reset nothing, so the bring-up still describes
    // the head, as on a plain restart.
    t.refreshed_stage = if c.ranged && !c.keep {
        None
    } else {
        t.refreshed_stage.and_then(|i| moved(i, false))
    };
    // A same-stage restart starts its stage on what the pull requests
    // have now; a ranged one puts nothing of theirs anywhere.
    if !c.ranged && t.source.is_pull_request() {
        t.pr_sync_due = true;
    }
    t.stage = c.target_new;
}

/// A live file's branch names for `t`, against what the cut already
/// recorded: a template that cannot render for the ticket is refused as
/// a take would refuse it, and so is one that names a branch already cut
/// differently, since the branch, its pushes and its pull request all go
/// by the recorded name. A context not yet cut takes the new name.
fn check_branches(t: &Ticket, old: &Pipeline, new: &Pipeline) -> Result<()> {
    let names = crate::branch::names(new, &t.source)
        .map_err(|e| anyhow::anyhow!("the live pipeline: {e:#}"))?;
    for (lane, name) in names {
        let (what, was) = match lane {
            None => {
                if t.tree.is_none() {
                    continue;
                }
                ("the tree".to_owned(), tree_branch(t, old, None)?)
            }
            Some(lane) => {
                let Some(l) = t.lanes.iter().find(|l| l.name == lane) else {
                    continue;
                };
                (format!("lane {lane}"), l.branch.clone())
            }
        };
        if was != name {
            bail!(
                "the live pipeline names {what}'s branch {name}, but it was cut as {was}; close and retake to change the branch template"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_flags_come_in_any_order_after_the_ticket() {
        let a = parse_args(&["t1", "--keep", "implement", "--note", "x y", "--dry-run"]).unwrap();
        assert_eq!(
            a,
            RestartArgs {
                ticket: "t1".into(),
                stage: Some("implement".into()),
                note: Some(("--note".into(), "x y".into())),
                mode: Some(RestartMode::Keep),
                dry_run: true,
            }
        );
        let a = parse_args(&["t1", "implement"]).unwrap();
        assert_eq!(
            (a.stage.as_deref(), a.mode, a.dry_run),
            (Some("implement"), None, false)
        );
        let a = parse_args(&["t1", "--file", "n.md", "--discard"]).unwrap();
        assert_eq!(a.stage, None);
        assert_eq!(a.mode, Some(RestartMode::Discard));
        for bad in [
            &["t1", "--keep", "--discard"][..],
            &["t1", "--keep", "--keep"],
            &["t1", "a", "b"],
            &["t1", "--note"],
            &["t1", "--note", "x", "--file", "y"],
            &["--keep", "t1"],
            &["t1", "--force"],
            &[],
        ] {
            assert!(parse_args(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_remote_is_read_as_its_provider_and_path_in_every_spelling() {
        let docs = Some(("github.com".to_owned(), "example-org/docs".to_owned()));
        for url in [
            "git@github.com:example-org/docs.git",
            "ssh://git@github.com:22/example-org/docs.git",
            "https://user:token@github.com/example-org/docs",
            "https://GitHub.com/example-org/docs.git/",
        ] {
            assert_eq!(repo_identity(url), docs, "{url}");
        }
        for url in [
            "/srv/git/docs",
            "./docs",
            "../docs.git",
            "git@github.com:docs.git",
            "docs",
            "vendor.d/team/docs",
        ] {
            assert_eq!(repo_identity(url), None, "{url}");
        }
    }

    #[test]
    fn bitbucket_hosts_are_one_repository_and_other_providers_are_not() {
        let old = "git@bitbucket.org:example-org/docs.git";
        assert!(same_repository(
            old,
            "git@ssh.bitbucket.org:example-org/docs.git"
        ));
        assert!(same_repository(
            old,
            "ssh://git@ssh.bitbucket.org/example-org/docs"
        ));
        assert!(same_repository(
            old,
            "https://bitbucket.org/example-org/docs.git"
        ));
        assert!(!same_repository(
            old,
            "git@ssh.bitbucket.org:example-org/other.git"
        ));
        assert!(!same_repository(old, "git@github.com:example-org/docs.git"));
        assert!(!same_repository(
            old,
            "https://git.example.com/bitbucket.org/example-org/docs.git"
        ));
        assert!(!same_repository(
            old,
            "https://notbitbucket.org/example-org/docs.git"
        ));
        assert!(same_repository("/srv/git/docs", "/srv/git/docs"));
        assert!(!same_repository("/srv/git/docs", "/srv/git/docs.git"));
        assert!(!same_repository(
            "vendor.d/team/docs",
            "vendor.d/team/docs.git"
        ));
    }

    #[test]
    fn credentials_are_removed_from_a_shown_url() {
        assert_eq!(
            without_userinfo("https://user:token@bitbucket.org/example-org/docs.git"),
            "https://bitbucket.org/example-org/docs.git"
        );
        assert_eq!(
            without_userinfo("git@ssh.bitbucket.org:example-org/docs.git"),
            "ssh.bitbucket.org:example-org/docs.git"
        );
        assert_eq!(without_userinfo("/srv/git/docs"), "/srv/git/docs");
    }
}
