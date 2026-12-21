//! The code review stage: several reviewers read a lane's branch at
//! once, their findings are gathered into one numbered file, a fresh
//! implementer addresses them on the branch, the stage's checks run at
//! the new head, and the next round reads that; until no point is open
//! or the cap is reached. Every head a round read, every reviewer's
//! completion and every check's exit is on the attempt's round record,
//! bound to the head it was made at.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use switchboard_control::{self as wire, Body, Reply};

use crate::events::{names_list, short};
use crate::history::{self, Commits};
use crate::pictures::pass_flags;
use crate::pipeline::{Gate, OperatorKind, Pipeline, Stage, env_sets};
use crate::scheduler::{
    Ask, DirtyStep, GateStop, NO_SUCH_SESSION, Owner, RESOLUTION, Runner, SendBack, SocketDown,
    arg_vars, asks_again, busy, checks_env, confine_for, dirty_step, env_for, find_attempt,
    find_attempt_mut, gate_network, guidance_prelude, held_in, hold_if_held, idle_polls,
    lane_gate_command, lane_plans, latest_attempt, make_evidence, may_rerun, new_attempt, next_n,
    note_transcript, operator_args, primary_tree, record_of, rework_key, sent_back, session_kind,
    settle_file, still_listed, stopped_after_nudges, vars_for,
};
use crate::scope;
use crate::template::Vars;
use crate::ticket::{
    Attempt, AttemptKind, AttemptState, DIRTY_WAIT_MS, DecisionKind, GateRun, KEPT_BY_HAND,
    MessageFix, PUBLISHED, ProjectState, RefreshConflict, Refreshed, ReviewRound, ReviewerResult,
    ReviewerRun, Rewrite, RoundState, STOP_IDLE_POLLS, StaleMessage, Ticket,
};

/// What a reviewer writes when it has nothing to report, unless the
/// stage says otherwise.
pub const NO_FINDINGS: &str = "No findings.";

/// The reviewer prompt a stage gets when it gives none.
const REVIEW_PROMPT: &str = "Review branch {branch} in {worktree}: the commits {base}..{head} (see git diff {base} {head}). Write your findings to {feedback} as a Markdown list, one point per line starting with \"- \", each naming the file and saying why it matters. If you find nothing, write exactly this line alone: {no_feedback}. Change nothing in {worktree}.";

/// The addition when earlier rounds left points open.
const REVIEW_CARRY: &str = "Points still open from earlier rounds are listed at {previous_feedback} with the implementer's answers at {previous_response}. For each open point write a line \"withdraw <id>\" if the answer satisfies you, or \"keep <id>: why\" if it does not.";

/// The addition to round 1 of an attempt that continues an earlier one.
const REVIEW_CARRIED: &str = "An earlier attempt of this review (attempt {carried_n}) reviewed this branch at {old_head} through round {through}. These points were settled there; do not raise them again:\n{settled}\nThese are still open:\n{open}\n{scope} For each open point write a line \"withdraw <id>\" if the change settles it, or \"keep <id>: why\" if it does not.";

/// The mark on a carried open point whose fix no round has read.
const UNCHECKED_FIX: &str = "(answered fixed; check the fix)";

/// What a carried round reads when the branch moved since.
const REVIEW_CARRIED_RANGE: &str =
    "Review the change from {old_head} to {head} ({range}) and the open points only.";

/// What a carried round reads when the branch did not move since.
const REVIEW_CARRIED_STILL: &str = "The branch has not moved since; review the open points only.";

/// The addition to the first review after the branch was rebased.
const REVIEW_REBASED: &str = "The base moved from {from} to {to} (git log {from}..{to}) and the branch was rebased onto it. Check explicitly that both sides of every conflicted hunk are present and that the base's additions in {from}..{to} are unchanged by the branch.";

/// The rebase check when the base the branch moved from was not recorded.
const REVIEW_REBASED_UNKNOWN: &str = "The branch was rebased onto {to} from a base that was not recorded. Check explicitly that both sides of every conflicted hunk are present and that the base's additions the rebase brought in are unchanged by the branch.";

/// What a resolution review reads: the branch as it was last reviewed
/// against the branch brought up after the conflict, commit by commit.
const REVIEW_RESOLUTION: &str = "Branch {branch} in {worktree} was reviewed at {before} over {from}, then rebased onto {to}, and the rebase had conflicts in {commits}. Read only the resolution: git range-diff {from}..{before} {to}..{after}. Check that both sides of every conflicted hunk are present, that nothing the reviewed branch did was dropped, and that the base's additions in {from}..{to} are unchanged.";

/// The resolution review when the base the reviewed branch sat on was
/// not recorded and could not be read.
const REVIEW_RESOLUTION_UNKNOWN: &str = "Branch {branch} in {worktree} was reviewed at {before}, then rebased onto {to}, and the rebase had conflicts in {commits}. The base it sat on was not recorded; compare {before} and {after} commit by commit. Check that both sides of every conflicted hunk are present, that nothing the reviewed branch did was dropped, and that the base's additions the rebase brought in are unchanged.";

/// Where a resolution reviewer writes, worded as `REVIEW_PROMPT` says it.
const REVIEW_RESOLUTION_WRITE: &str = "Write your findings to {feedback} as a Markdown list, one point per line starting with \"- \", each naming the file and saying why it matters. If you find nothing, write exactly this line alone: {no_feedback}. Change nothing in {worktree}.";

/// The addition when a plan has a decisions section; `{which}` is
/// "The plan", or "The <lane> plan" when there are several.
const REVIEW_DECIDED: &str = "{which} at {plan} settled these decisions:\n\n{decisions}";

/// What follows the decisions, once, when any plan has some.
const REVIEW_DECIDED_SCOPE: &str = "A point that contests one of them is out of scope for this review: write it as \"- decided: <the decision>: why\" and it is listed as found but not done.";

/// The addition when a plan has no decisions section.
const REVIEW_UNDECIDED: &str = "{which} at {plan} lists no decisions.";

/// The addition every agent reviewer gets.
const REVIEW_STYLE: &str = "Start a point that is only about wording, naming, comments or layout with \"style: \". Style points do not hold the review open after its early rounds.";

/// The reviewer whose untagged points are style points.
pub(crate) const STYLE_REVIEWER: &str = "style";

/// The round file's section of style points a converged round leaves.
pub(crate) const LEFT_HEADING: &str = "Left to the merge";

/// The round file's section of points that contest the plan.
const DECIDED_HEADING: &str = "Found but not done";

/// The round file's section of what reviewers said of the round that
/// is not a point.
const NOTES_HEADING: &str = "Reviewer notes";

/// The section, of a reviewer's feedback, a round file and a summary,
/// where each point of the owner's notes is reported done, not done or
/// not checked. Not points: a `not done` is raised in Points as well.
/// The parser lives in the wire crate, which the app shares.
pub use switchboard_control::owner_notes::HEADING as OWNER_NOTES_HEADING;
pub(crate) use switchboard_control::owner_notes::point_text;
pub use switchboard_control::owner_notes::{NoteLine, NoteStatus, note_lines};
use switchboard_control::owner_notes::{
    is_heading as is_owner_heading, parse_note_line, section_items as owner_section_items,
};

/// What the round file says of its owner's-notes section.
const OWNER_NOTES_INTRO: &str =
    "Each point of the owner's notes, as a reviewer found it on the branch; not points.";

/// The round file's section of the previous round's points that the
/// owner's fix note kept from the fix pass: closed, not open.
pub(crate) const SKIPPED_HEADING: &str = "Left out by the fix note";

/// The summary's section of the points the fixer skipped under a fix
/// note that names no number.
pub(crate) const FIXER_SKIPPED_HEADING: &str = "Skipped by the fixer under the fix note";

/// What the skipped section says of its points.
const SKIPPED_INTRO: &str = "The owner's note kept the fix pass from these; they are not open.";

/// What reviewers from round 2 are told of the points the owner's fix
/// notes closed.
const REVIEW_CLOSED: &str = "The owner's fix note closed these points; do not raise them again:";

/// The fixer's leave to skip, under a fix note that names no number.
const FIX_MAY_SKIP: &str = "If the note leaves a point out of this pass, you may answer it `- <id>: skipped <the words of the note you relied on, and why they cover it>` and leave it alone. This is a third answer beside those asked for below. Skip only what the note leaves out; dispute a point you think is wrong. A skip with no reason leaves the point open.";

/// The most numbered points a question lists before pointing at the
/// file for the rest.
const LISTED_POINTS: usize = 20;

/// The implementer prompt a stage gets when it gives none.
const FIX_PROMPT: &str = "Reviewers of branch {branch} in {worktree} left points at {feedback}. Address each one on the branch: fix it, or dispute it with your reasons. Commit so the tree is clean. Then write {response}, answering every point by its id, one line each: \"- <id>: fixed <what>\" or \"- <id>: disputed <why>\".";

/// The prompt of the agent that rewords folded commit messages.
const MESSAGE_PROMPT: &str = "Folded commits on {branch} in {worktree} carry messages naming things the code no longer has; {input} lists them. For each, write the whole new commit message to the file it names, so it matches the commit's diff (`git show <rev>`). Do not commit, amend or change any file in the tree.";

/// Where a replay and a move of the branch left it.
enum Swap {
    /// The branch is at this new head, with the tree proven unchanged.
    Moved(String),
    /// The branch is where it was: nothing moved, or the move was
    /// undone. `built` is the replayed head, when the replay made one.
    Refused {
        built: Option<String>,
        reason: String,
    },
    /// The move could not be undone and the ticket parked; the
    /// replayed head.
    Parked(String),
}

/// A reviewer's or an implementer's session view, or why there is none
/// this pass.
enum Seen {
    View(Box<wire::SessionView>),
    Gone,
    Unknown,
}

impl Runner {
    /// One pass over a code review stage: every context's attempt
    /// polled or started, the ticket advanced when all are complete.
    pub(crate) fn review_stage(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        now_ms: u64,
    ) -> Result<()> {
        let Some(contexts) = self.contexts_or_park(t, ps, p, stage, now_ms)? else {
            return Ok(());
        };
        let mut all_complete = true;
        for (ctx, cwd, lane) in contexts {
            let last = latest_attempt(t, &stage.name, &ctx).cloned();
            match last {
                Some(a) if a.state == AttemptState::Complete => {}
                Some(a) if a.is_open() => {
                    all_complete = false;
                    self.poll_review(t, ps, p, stage, &a, &cwd, lane.as_deref(), now_ms)?;
                }
                Some(a) => {
                    all_complete = false;
                    let held = held_in(t, &stage.name, &ctx);
                    let sent_back = sent_back(t, stage, &ctx);
                    if !held && (may_rerun(t, &a) || sent_back) {
                        self.start_review(t, ps, p, stage, &ctx, &cwd, lane.as_deref(), now_ms)?;
                    } else if asks_again(t, &a, sent_back) {
                        self.ask_rerun(t, ps, &a, now_ms)?;
                    }
                }
                None => {
                    all_complete = false;
                    if !held_in(t, &stage.name, &ctx) {
                        self.start_review(t, ps, p, stage, &ctx, &cwd, lane.as_deref(), now_ms)?;
                    }
                }
            }
            if !t.active() {
                return Ok(());
            }
        }
        if all_complete {
            self.advance(t, now_ms)?;
        }
        Ok(())
    }

    /// A new attempt of the stage in a context, and its first round.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_review(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        ctx: &str,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let project = match self.ensure_project(t, ps, p, now_ms) {
            Ok(id) => id,
            Err(e) if e.is::<SocketDown>() => return Err(e),
            Err(e) => {
                return self.park(t, ps, &format!("stage {}: {e:#}", stage.name), now_ms);
            }
        };
        if !self.ensure_setup(t, ps, p, cwd, now_ms)? {
            return Ok(());
        }
        let n = next_n(t, &stage.name);
        let dir = self.attempt_dir(t, &stage.name, n, ctx)?;
        let evidence = make_evidence(stage, &dir)?;
        let mut attempt = new_attempt(
            &stage.name,
            n,
            ctx,
            AttemptKind::Review,
            AttemptState::Running,
            BTreeMap::new(),
            now_ms,
        );
        attempt.project = Some(project);
        attempt.evidence = evidence;
        // A note from a later human gate goes to the first implementer
        // of this attempt, not to the reviewers. It leaves the ticket
        // now, so it does not keep the context sent back, and a note a
        // fix pass has used is not given to the next attempt. A
        // resolution review takes no note and carries nothing: a rerun
        // reviews the same resolution afresh.
        if stage.name != RESOLUTION {
            attempt.rework = t
                .rework
                .remove(&rework_key(&stage.name, ctx))
                .or_else(|| unspent_note(t, &stage.name, ctx, n));
            if !attempt.rework.as_deref().is_some_and(starts_over) {
                attempt.carried_from = carry_source(t, &stage.name, ctx, n);
            }
        }
        t.attempts.push(attempt);
        self.save_ticket(t, now_ms)?;
        self.open_round(t, ps, p, stage, &(stage.name.clone(), n), cwd, lane, now_ms)
    }

    /// The base a lane's review diffs against: resolved once at the
    /// cut and kept on the lane; a lane cut before that was recorded
    /// gets it from the merge base now, and keeps it.
    pub(crate) fn base_of(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<String> {
        let Some(i) = lane.and_then(|l| t.lanes.iter().position(|x| x.name == l)) else {
            // A tree on a recorded base sits where its repo-less lanes
            // were cut or last brought up: the merge base with the
            // recorded branch would count a merged base's commits again.
            if t.bases.contains_key(crate::base::ROOT)
                && let Some(sha) = t
                    .lanes
                    .iter()
                    .filter(|l| !l.removed && p.lane(&l.name).is_some_and(|d| d.repo.is_none()))
                    .find_map(|l| l.base_sha.clone())
            {
                return Ok(sha);
            }
            return self
                .git
                .merge_base(cwd, &crate::base::tree_start(t, p), "HEAD");
        };
        if let Some(sha) = &t.lanes[i].base_sha {
            return Ok(sha.clone());
        }
        let def = p.lane(&t.lanes[i].name);
        let upstream = def.map_or_else(
            || format!("{}/{}", p.project.remote, p.project.base),
            |l| crate::base::lane_start(t, p, l),
        );
        let sha = self.git.merge_base(cwd, &upstream, "HEAD")?;
        t.lanes[i].base_sha = Some(sha.clone());
        self.save_ticket(t, now_ms)?;
        Ok(sha)
    }

    /// A round opened: the tree clean at a head that is where the last
    /// round left it, the base and head on the record, every reviewer
    /// started.
    #[allow(clippy::too_many_arguments)]
    fn open_round(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let (stage_name, n) = key.clone();
        if !self.tree_clean(t, p, cwd, lane)? {
            let reason = format!(
                "the tree at {} is not clean when a review round would start",
                cwd.display()
            );
            return self.fail_attempt(t, ps, &stage_name, n, &reason, now_ms);
        }
        let head = self.git.head(cwd)?;
        let base = self.base_of(t, p, cwd, lane, now_ms)?;
        let a = record_of(t, &key.0, key.1).clone();
        if let Some(prev) = a.rounds.last() {
            let expected = prev.head_after.clone().unwrap_or_else(|| prev.head.clone());
            if expected != head {
                return self.park(
                    t,
                    ps,
                    &format!(
                        "stage {stage_name} ({}): the branch moved from {expected} to {head} by something other than the implementer; the review's evidence is history",
                        a.context
                    ),
                    now_ms,
                );
            }
        }
        let round_n = u32::try_from(a.rounds.len()).unwrap_or(u32::MAX) + 1;
        let rdir = self
            .attempt_dir(t, &stage_name, n, &a.context)?
            .join(format!("r{round_n}"));
        let mut reviewers = Vec::new();
        for name in &stage.reviewers {
            let op = &p.operators[name];
            let dir = rdir.join(name);
            std::fs::create_dir_all(&dir)?;
            let feedback = dir.join("feedback.md");
            reviewers.push(ReviewerRun {
                name: name.clone(),
                kind: op.kind.word().into(),
                dir,
                feedback,
                session: None,
                launched: false,
                stop_at_ms: None,
                polls_since_stop: 0,
                settle: None,
                result: None,
                group: None,
            });
        }
        log::info!(
            "ticket {} {stage_name}/{} review round {round_n} at {head} over {base}",
            t.id,
            a.context
        );
        let attempt = record_of(t, &key.0, key.1);
        attempt.gate = None;
        for r in &reviewers {
            attempt
                .artifacts
                .insert(format!("r{round_n}/{}", r.name), r.feedback.clone());
        }
        attempt.rounds.push(ReviewRound {
            n: round_n,
            base,
            head,
            reviewers,
            state: RoundState::Reviewing,
            feedback: None,
            open_points: 0,
            fix_authorised: false,
            implementer: None,
            response: None,
            head_after: None,
            stop_at_ms: None,
            polls_since_stop: 0,
            settle: None,
            dirty_polls: 0,
            dirty_since_ms: None,
            nudges: Vec::new(),
            fix_note: None,
            out_of_scope: Vec::new(),
            started_ms: now_ms,
            ended_ms: None,
        });
        self.save_ticket(t, now_ms)?;
        for name in stage.reviewers.clone() {
            self.launch_reviewer(t, ps, p, stage, key, round_n, &name, cwd, lane, now_ms)?;
            if !t.active() {
                return Ok(());
            }
        }
        Ok(())
    }

    /// One reviewer started: an agent in a session (Claude Code in the
    /// tree with the reviewer directory writable, Codex in that
    /// directory), or a command as a child of the runner with its
    /// intent recorded first.
    #[allow(clippy::too_many_arguments)]
    fn launch_reviewer(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        key: &(String, u32),
        round_n: u32,
        name: &str,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let op = p.operators[name].clone();
        let a = record_of(t, &key.0, key.1).clone();
        let Some(round) = a.rounds.iter().find(|r| r.n == round_n).cloned() else {
            return Ok(());
        };
        let Some(r) = round.reviewers.iter().find(|r| r.name == name).cloned() else {
            return Ok(());
        };
        if r.session.is_some() || r.launched || r.result.is_some() {
            return Ok(());
        }
        if op.kind == OperatorKind::Command {
            let dir = if op.run_in == "root" {
                primary_tree(t, p).unwrap_or_else(|| cwd.to_path_buf())
            } else {
                cwd.to_path_buf()
            };
            let mut env = env_for(
                t,
                lane,
                lane.and_then(|l| t.lanes.iter().find(|x| x.name == l))
                    .map(|l| l.branch.as_str()),
            );
            env.push(("DISPATCH_BASE".to_owned(), round.base.clone()));
            env.push(("DISPATCH_HEAD".to_owned(), round.head.clone()));
            env.push(("DISPATCH_TREE".to_owned(), cwd.display().to_string()));
            // The intent is on disk before anything runs: a restart
            // that finds it with no result fails the reviewer rather
            // than starting a second copy.
            reviewer_mut(t, key, round_n, name).launched = true;
            self.save_ticket(t, now_ms)?;
            let check_key = reviewer_key(t, key, round_n, name);
            let stderr = r.dir.join("stderr");
            let started = match confine_for(t, p, lane, &[&r.dir], None) {
                Some(confine) => self.git.start_reviewer_confined(
                    &check_key,
                    &dir,
                    &op.argv,
                    &env,
                    &r.feedback,
                    &stderr,
                    &confine,
                ),
                None => {
                    self.git
                        .start_reviewer(&check_key, &dir, &op.argv, &env, &r.feedback, &stderr)
                }
            };
            // Recorded so a restarted runner can stop it before a rerun.
            reviewer_mut(t, key, round_n, name).group = self.git.check_group(&check_key);
            if let Err(e) = started {
                reviewer_mut(t, key, round_n, name).result = Some(ReviewerResult::Failed {
                    reason: format!("could not start: {e:#}"),
                });
            }
            return self.save_ticket(t, now_ms);
        }
        let project = a.project.clone().unwrap_or_default();
        let (prompt, args) = match self.texts_of(t, p, stage, &a, &round, &r, cwd, lane, &op) {
            Ok(texts) => texts,
            Err(reason) => {
                reviewer_mut(t, key, round_n, name).result = Some(ReviewerResult::Failed {
                    reason: format!("could not start: {reason}"),
                });
                return self.save_ticket(t, now_ms);
            }
        };
        let (launch, session_cwd) = reviewer_launch(&op, args, &r.dir, cwd);
        let notes = format!(
            "Dispatch ticket {} · {} {} · stage {} attempt {} · round {round_n} reviewer {name}",
            t.id,
            t.source.reference(),
            t.source.title,
            key.0,
            key.1
        );
        let reply = self.send(
            t,
            ps,
            Some(key.clone()),
            &format!("reviewer:{round_n}:{name}"),
            Body::SessionNew {
                project,
                name: name.to_owned(),
                session_kind: session_kind(op.kind),
                cwd: session_cwd,
                launch,
                prompt: Some(prompt),
                notes,
                env: BTreeMap::new(),
                env_sets: env_sets(Some(&op), None),
                replaces: None,
                dispatch_role: Some(wire::DispatchRole::Unattended),
                proof: None,
            },
            now_ms,
        )?;
        if let Reply::Failed { reason } = reply {
            reviewer_mut(t, key, round_n, name).result = Some(ReviewerResult::Failed {
                reason: format!("could not start: {reason}"),
            });
            self.save_ticket(t, now_ms)?;
        }
        Ok(())
    }

    /// The reviewer's prompt: the operator's guidance, then the stage's
    /// review template (or the default), with the round's base and
    /// head, the tree, the plan and the earlier rounds' open points;
    /// then what a carried attempt settled and left open, the rebase to
    /// check, the plan's decisions and how to tag a style point.
    #[allow(clippy::too_many_arguments)]
    fn reviewer_prompt(
        t: &Ticket,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        r: &ReviewerRun,
        cwd: &Path,
        lane: Option<&str>,
    ) -> Result<String> {
        let mut vars = vars_for(t, p, lane);
        vars.set("base", round.base.clone())
            .set("head", round.head.clone())
            .set("worktree", cwd.display().to_string())
            .set("feedback", r.feedback.display().to_string())
            .set(
                "no_feedback",
                stage
                    .no_feedback
                    .clone()
                    .unwrap_or_else(|| NO_FINDINGS.to_owned()),
            );
        let plans = lane_plans(t, p, lane);
        if let Some(plan) = plan_value(&plans) {
            vars.set("plan", plan);
        }
        let previous = a.rounds.iter().rev().find(|x| x.n < round.n);
        let carried = previous.is_some_and(|x| x.open_points > 0);
        if let Some(prev) = previous {
            vars.set(
                "previous_feedback",
                prev.feedback
                    .as_ref()
                    .map(|f| f.display().to_string())
                    .unwrap_or_default(),
            )
            .set(
                "previous_response",
                prev.response
                    .as_ref()
                    .map(|f| f.display().to_string())
                    .unwrap_or_default(),
            );
        }
        let mut prompt = guidance_prelude(&p.operators[&r.name].guidance, &vars)?;
        prompt.push_str(
            &vars.render_checked(stage.review_prompt.as_deref().unwrap_or(REVIEW_PROMPT))?,
        );
        if round.n == 1
            && let Some(carry) = carry_of(t, a, &no_feedback_of(stage))
        {
            prompt.push_str("\n\n");
            prompt.push_str(&carried_text(&carry, round));
        }
        if carried {
            prompt.push_str("\n\n");
            prompt.push_str(&vars.render(REVIEW_CARRY));
        }
        if let Some(closed) = closed_text(t, a, round) {
            prompt.push_str("\n\n");
            prompt.push_str(&closed);
        }
        if let Some(moved) = rebase_to_check(t, a, round, lane) {
            prompt.push_str("\n\n");
            prompt.push_str(&rebased_text(moved));
        }
        if let Some(decided) = decided_text(&plans, &vars) {
            prompt.push_str("\n\n");
            prompt.push_str(&decided);
        }
        if let Some(owner) = owner_notes_text(t, p, &vars, lane, &stage.name, &r.name) {
            prompt.push_str("\n\n");
            prompt.push_str(&owner);
        }
        prompt.push_str("\n\n");
        prompt.push_str(REVIEW_STYLE);
        Ok(prompt)
    }

    /// An agent reviewer's whole prompt, `prompt_text` and the sentence
    /// for its operator's environment sets, and its operator's filled
    /// `args`; the reason it cannot start when any is refused.
    #[allow(clippy::too_many_arguments)]
    fn texts_of(
        &self,
        t: &Ticket,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        r: &ReviewerRun,
        cwd: &Path,
        lane: Option<&str>,
        op: &crate::pipeline::Operator,
    ) -> std::result::Result<(String, Vec<String>), String> {
        let mut prompt = self
            .prompt_text(t, p, stage, a, round, r, cwd, lane)
            .map_err(|err| format!("{err:#}"))?;
        // A reviewer is granted its operator's sets only: the stage's
        // are for its implementer and its checks.
        self.with_env_sentence(&mut prompt, &env_sets(Some(op), None))?;
        let args = review_args(t, p, &stage.name, lane, &r.name, op)?;
        Ok((prompt, args))
    }

    /// An agent reviewer's prompt: `reviewer_prompt`, or for a resolution
    /// review `resolution_prompt` over the lane's last bring-up and its
    /// conflict, with the fork point of the reviewed head from the new
    /// base standing in for a base that was not recorded.
    #[allow(clippy::too_many_arguments)]
    fn prompt_text(
        &self,
        t: &Ticket,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        r: &ReviewerRun,
        cwd: &Path,
        lane: Option<&str>,
    ) -> Result<String> {
        if a.stage != RESOLUTION {
            return Self::reviewer_prompt(t, p, stage, a, round, r, cwd, lane);
        }
        // A resolution attempt starts only for a bring-up with a conflict.
        let moved = lane
            .and_then(|l| t.lanes.iter().find(|x| x.name == l))
            .and_then(|l| l.refreshed.as_ref());
        let Some(moved) = moved else {
            return Self::reviewer_prompt(t, p, stage, a, round, r, cwd, lane);
        };
        let Some(conflict) = moved.conflict.as_ref() else {
            return Self::reviewer_prompt(t, p, stage, a, round, r, cwd, lane);
        };
        let from = if conflict.from.is_empty() {
            self.git
                .merge_base(cwd, &conflict.before, &conflict.to)
                .ok()
        } else {
            Some(conflict.from.clone())
        };
        Self::resolution_prompt(t, p, moved, conflict, from.as_deref(), round, r, cwd, lane)
    }

    /// A resolution reviewer's prompt: the operator's guidance, what the
    /// conflict was and the one range to read (from `from`, the base the
    /// reviewed head sat on, when it is known), the rebaser's notes when
    /// there are some, where to write and how to tag a style point.
    #[allow(clippy::too_many_arguments)]
    fn resolution_prompt(
        t: &Ticket,
        p: &Pipeline,
        moved: &Refreshed,
        conflict: &RefreshConflict,
        from: Option<&str>,
        round: &ReviewRound,
        r: &ReviewerRun,
        cwd: &Path,
        lane: Option<&str>,
    ) -> Result<String> {
        let mut vars = vars_for(t, p, lane);
        vars.set("worktree", cwd.display().to_string())
            .set("feedback", r.feedback.display().to_string())
            .set("no_feedback", NO_FINDINGS)
            .set("before", conflict.before.clone())
            .set("to", conflict.to.clone())
            .set(
                "after",
                moved.after.clone().unwrap_or_else(|| round.head.clone()),
            )
            .set("commits", conflicted_commits(&conflict.commits))
            .set("from", from.unwrap_or_default());
        let mut prompt = guidance_prelude(&p.operators[&r.name].guidance, &vars)?;
        prompt.push_str(&vars.render(if from.is_some() {
            REVIEW_RESOLUTION
        } else {
            REVIEW_RESOLUTION_UNKNOWN
        }));
        if let Some(notes) = &moved.notes {
            let _ = write!(prompt, " The rebaser's notes are at {}.", notes.display());
        }
        prompt.push_str("\n\n");
        prompt.push_str(&vars.render(REVIEW_RESOLUTION_WRITE));
        prompt.push_str("\n\n");
        prompt.push_str(REVIEW_STYLE);
        Ok(prompt)
    }

    /// An open attempt, by its last round's state.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn poll_review(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let Some(round) = a.rounds.last().cloned() else {
            // The attempt was written and the runner stopped before its
            // first round: open it now.
            return self.open_round(t, ps, p, stage, &key, cwd, lane, now_ms);
        };
        match round.state {
            RoundState::Reviewing => {
                self.poll_reviewers(t, ps, p, stage, a, &round, cwd, lane, now_ms)
            }
            RoundState::Findings => {
                if round.fix_authorised {
                    self.start_fix(t, ps, p, stage, &key, &round, cwd, lane, now_ms)
                } else {
                    Ok(())
                }
            }
            RoundState::Fixing => self.poll_fix(t, ps, p, stage, a, &round, cwd, lane, now_ms),
            RoundState::Fixed | RoundState::Converged | RoundState::Accepted => {
                // A rewrite whose intent was saved and whose end was not:
                // the checks passed, and the branch may have moved since.
                if let Some(r) = a.rewrite.as_ref().filter(|r| r.after.is_none()) {
                    let before = r.before.clone();
                    self.resume_rewrite(t, ps, p, stage, a, &before, cwd, lane, now_ms)
                } else if a.stage == RESOLUTION && round.head_after.is_none() {
                    // Nothing changed since the head the stage's own
                    // checks or the bring-up left, so nothing runs.
                    self.finish_review(t, &key, &round.head, now_ms)
                } else if a.rewrite.as_ref().is_some_and(|r| !r.stale.is_empty()) {
                    // The rewrite landed and its messages name what the
                    // code lacks: the question, or the rewording, holds
                    // the attempt open.
                    self.poll_message(t, ps, p, stage, a, cwd, lane, now_ms)
                } else if a.gate.is_some() {
                    self.poll_checks(t, ps, p, stage, a, &round, cwd, lane, now_ms)
                } else {
                    self.start_checks(t, ps, p, stage, a, &round, cwd, lane, now_ms)
                }
            }
            RoundState::Failed { .. } => Ok(()),
        }
    }

    /// Every reviewer not finished looked at; when all are, the round
    /// is judged: a failed reviewer fails the attempt (its siblings
    /// retired first), a changed tree voids the round, and otherwise
    /// the findings are gathered and the round converges or asks.
    #[allow(clippy::too_many_arguments)]
    fn poll_reviewers(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        // Once a reviewer failed, its siblings are the round stop's: it
        // retires their sessions and kills their commands, so a poll
        // would fail them for that, as exited or lost to a restart.
        let failing = round
            .reviewers
            .iter()
            .any(|r| matches!(r.result, Some(ReviewerResult::Failed { .. })));
        for r in &round.reviewers {
            if failing || r.result.is_some() {
                continue;
            }
            if r.kind == "command" {
                self.poll_command_reviewer(t, a, &key, round, r, now_ms)?;
            } else {
                self.poll_agent_reviewer(t, ps, &key, round.n, r, now_ms)?;
            }
        }
        self.save_ticket(t, now_ms)?;
        let round = record_of(t, &key.0, key.1)
            .rounds
            .iter()
            .find(|x| x.n == round.n)
            .cloned()
            .expect("the round exists");
        if !self.fail_round_if_a_reviewer_did(t, ps, &key, &round, now_ms)? {
            return Ok(());
        }
        if round.reviewers.iter().any(|r| r.result.is_none()) {
            return Ok(());
        }
        let head = self.git.head(cwd)?;
        if !self.tree_clean(t, p, cwd, lane)? || head != round.head {
            let reason = format!(
                "round {}: the tree at {} changed while the reviewers read it (head {} then {head}); the round's evidence is void",
                round.n,
                cwd.display(),
                round.head
            );
            return self.fail_round(t, ps, &key, round.n, &reason, now_ms);
        }
        let Aggregated {
            text,
            open,
            left,
            decided,
        } = self.judge(t, stage, a, &round);
        let path = round
            .reviewers
            .first()
            .and_then(|r| r.dir.parent())
            .map_or_else(|| cwd.join("feedback.md"), |d| d.join("feedback.md"));
        std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
        let attempt = record_of(t, &key.0, key.1);
        attempt
            .artifacts
            .insert(format!("r{}/feedback", round.n), path.clone());
        let r = attempt
            .rounds
            .iter_mut()
            .find(|x| x.n == round.n)
            .expect("the round exists");
        r.feedback = Some(path.clone());
        r.open_points = open;
        if open == 0 {
            let mut tally = if left.is_empty() {
                String::new()
            } else {
                format!(", {} left to the merge", left.len())
            };
            if !decided.is_empty() {
                let _ = write!(tally, ", {} found but not done", decided.len());
            }
            log::info!(
                "ticket {} {}/{} round {} converged at {head}{tally}",
                t.id,
                key.0,
                a.context,
                round.n
            );
            set_round_state(t, &key, round.n, RoundState::Converged, now_ms);
            return self.save_ticket(t, now_ms);
        }
        set_round_state(t, &key, round.n, RoundState::Findings, now_ms);
        self.ask_about_findings(t, ps, p, stage, a, &round, open, &path, now_ms)
    }

    /// A round's findings gathered and judged: the points open coming
    /// into it (the previous round's, or a carried attempt's for its
    /// first round), and the live `style_rounds` against the round's
    /// number counted on from the carried attempt's rounds.
    fn judge(&self, t: &Ticket, stage: &Stage, a: &Attempt, round: &ReviewRound) -> Aggregated {
        let carry = carry_of(t, a, &no_feedback_of(stage));
        let (earlier, skipped) = if round.n > 1 {
            let previous = a.rounds.iter().rev().find(|x| x.n < round.n);
            let mut earlier = carried_points(previous);
            if let Some(previous) = previous {
                earlier.extend(
                    answered_reopened(t, a, previous)
                        .into_iter()
                        .filter(|(_, _, answer)| *answer == Answer::Open)
                        .map(|(id, text, _)| (id, text)),
                );
            }
            (earlier, skipped_points(previous))
        } else {
            (
                carry.as_ref().map(|c| c.open.clone()).unwrap_or_default(),
                Vec::new(),
            )
        };
        let counted = round.n + carry.as_ref().map_or(0, |c| c.through);
        let style_rounds = self.live_style_rounds(t, stage);
        aggregate(
            t,
            stage,
            &a.context,
            round,
            (&earlier, &skipped),
            counted,
            style_rounds,
        )
    }

    /// The stage's `style_rounds` from the project's live pipeline file
    /// (the pull-request one for a ticket taken from a pull request),
    /// so an edit takes effect at the next round; the ticket's copy
    /// when the file cannot be read or no longer has the stage.
    fn live_style_rounds(&self, t: &Ticket, stage: &Stage) -> u32 {
        let path = if t.source.pull_requests.is_empty() {
            self.data.pipeline(&t.project)
        } else {
            self.data.pr_pipeline(&t.project)
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| Pipeline::parse(&text).ok())
            .and_then(|p| p.stages.into_iter().find(|s| s.name == stage.name))
            .map_or_else(|| stage.style_rounds(), |s| s.style_rounds())
    }

    /// A failed reviewer fails the attempt, once its siblings are
    /// retired (true when nothing failed, or the failure is recorded).
    /// False while siblings are still being retired.
    fn fail_round_if_a_reviewer_did(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: &(String, u32),
        round: &ReviewRound,
        now_ms: u64,
    ) -> Result<bool> {
        let failed: Vec<String> = round
            .reviewers
            .iter()
            .filter_map(|r| match &r.result {
                Some(ReviewerResult::Failed { reason }) => Some(format!("{}: {reason}", r.name)),
                _ => None,
            })
            .collect();
        if !failed.is_empty() {
            // The siblings go first, so nothing of the round keeps
            // running once it reads as failed.
            let others: Vec<String> = round
                .reviewers
                .iter()
                .filter(|r| r.result.is_none())
                .filter_map(|r| r.session.clone())
                .collect();
            let retired = self.retire_processes(t, ps, &others, now_ms)?;
            // In the same pass as the sessions, so an orphaned sibling
            // gets its TERM and its clock while they are retired.
            let a = record_of(t, &key.0, key.1).clone();
            let gate = self.stop_gate(t, &a, now_ms)?;
            let reviewers = self.stop_review_commands(t, &a, now_ms)?;
            let over = match gate.and(reviewers) {
                GateStop::Waiting => return Ok(false),
                GateStop::Gone => None,
                GateStop::OverLimit(s) => Some(s),
            };
            if !retired {
                return Ok(false);
            }
            self.kill_review_commands(t, &a);
            set_round_state(
                t,
                key,
                round.n,
                RoundState::Failed {
                    reason: failed.join("; "),
                },
                now_ms,
            );
            let mut reason = format!("round {}: reviewer {}", round.n, failed.join("; reviewer "));
            if let Some(s) = over {
                reason = format!("{reason}; {s}");
            }
            self.fail_attempt(t, ps, &key.0, key.1, &reason, now_ms)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Findings at a head: at the cap, the cap question; otherwise the
    /// fix pass by the dial, or the round question.
    #[allow(clippy::too_many_arguments)]
    fn ask_about_findings(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        open: u32,
        path: &Path,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let head = round.head.clone();
        let passes = u32::try_from(a.rounds.len()).unwrap_or(u32::MAX);
        let cap = stage.review_cap() + u32::from(a.extra_pass);
        let short: String = head.chars().take(8).collect();
        if key.0 == RESOLUTION {
            return self.ask_about_resolution(t, ps, p, a, round, open, path, now_ms);
        }
        if passes >= cap {
            let question = format!(
                "{} ({}): round {} of {cap} left {open} point(s) open at {short} (findings at {}). accept takes the reviewed head as it is; more is one fix pass, the checks, then one more review pass; park stops.{}{}",
                key.0,
                a.context,
                round.n,
                path.display(),
                numbered_listing(path, "more"),
                skipped_listing(&skips_of(t, a, round.n), Some("more"))
            );
            return self.ensure_decision(
                t,
                ps,
                Ask {
                    stage: &key.0,
                    name: "review-cap",
                    kind: DecisionKind::Permission,
                    question,
                    options: &["accept", "more", "park"],
                    recommendation: None,
                    attempt: Some(key.clone()),
                },
                now_ms,
            );
        }
        if p.dial("review-code") == "auto" {
            record_of(t, &key.0, key.1)
                .rounds
                .iter_mut()
                .find(|x| x.n == round.n)
                .expect("the round exists")
                .fix_authorised = true;
            return self.save_ticket(t, now_ms);
        }
        let question = format!(
            "{} ({}): round {} found {open} point(s) at {short} (findings at {}). fix starts a fresh implementer on them; accept takes the head as it is; park stops.{}{}",
            key.0,
            a.context,
            round.n,
            path.display(),
            numbered_listing(path, "fix"),
            skipped_listing(&skips_of(t, a, round.n), Some("fix"))
        );
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &key.0,
                name: "review-code",
                kind: DecisionKind::Permission,
                question,
                options: &["fix", "accept", "park"],
                recommendation: None,
                attempt: Some(key.clone()),
            },
            now_ms,
        )
    }

    /// A resolution review's findings: fixed without asking only when
    /// its own dial says `auto`, since a `review-code` dial set to fix
    /// on its own was set for a review of the whole branch. There is no
    /// cap and no `more`: the review is one pass.
    #[allow(clippy::too_many_arguments)]
    fn ask_about_resolution(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        a: &Attempt,
        round: &ReviewRound,
        open: u32,
        path: &Path,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        if p.dial(RESOLUTION) == "auto" {
            round_of(t, &key, round.n).fix_authorised = true;
            return self.save_ticket(t, now_ms);
        }
        let short: String = round.head.chars().take(8).collect();
        let question = format!(
            "{} ({}): the review of the conflict's resolution found {open} point(s) at {short} (findings at {}). fix starts a fresh implementer on them, then the checks, and the stage goes on; accept takes the head as it is; park stops.{}{}",
            key.0,
            a.context,
            path.display(),
            numbered_listing(path, "fix"),
            skipped_listing(&skips_of(t, a, round.n), Some("fix"))
        );
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &key.0,
                name: RESOLUTION,
                kind: DecisionKind::Permission,
                question,
                options: &["fix", "accept", "park"],
                recommendation: None,
                attempt: Some(key.clone()),
            },
            now_ms,
        )
    }

    /// A command reviewer's child: still running, exited, or lost with
    /// a runner that restarted (its recorded group stopped first, then
    /// failed, never started again). Until the group is gone the result
    /// stays unset, so no rerun starts beside it in the same tree.
    fn poll_command_reviewer(
        &mut self,
        t: &mut Ticket,
        a: &Attempt,
        key: &(String, u32),
        round: &ReviewRound,
        r: &ReviewerRun,
        now_ms: u64,
    ) -> Result<()> {
        let round_n = round.n;
        if !r.launched {
            return Ok(());
        }
        let check_key = reviewer_key(t, key, round_n, &r.name);
        let result = match self.git.poll_check(&check_key) {
            None => return Ok(()),
            Some(Err(err)) => {
                let stopped = match &r.group {
                    Some(group) => {
                        let owner = Owner::Reviewer {
                            round: round_n,
                            name: &r.name,
                        };
                        self.stop_child(t, a, &check_key, Some(group), &round.head, owner, now_ms)?
                    }
                    None => GateStop::Gone,
                };
                match stopped {
                    GateStop::Waiting => return Ok(()),
                    GateStop::Gone => ReviewerResult::Failed {
                        reason: format!("lost: {err:#}"),
                    },
                    GateStop::OverLimit(clause) => ReviewerResult::Failed {
                        reason: format!("lost: {err:#}; {clause}"),
                    },
                }
            }
            Some(Ok(0)) => ReviewerResult::Clean,
            Some(Ok(1)) => {
                let out = std::fs::read_to_string(&r.feedback).unwrap_or_default();
                if out.trim().is_empty() {
                    ReviewerResult::Failed {
                        reason: "exited 1 with nothing on stdout".into(),
                    }
                } else {
                    ReviewerResult::Findings
                }
            }
            Some(Ok(code)) => ReviewerResult::Failed {
                reason: format!(
                    "exited {code}; stderr at {}",
                    r.dir.join("stderr").display()
                ),
            },
        };
        log::info!(
            "ticket {} {}/{} round {round_n} reviewer {}: {result:?}",
            t.id,
            key.0,
            key.1,
            r.name
        );
        reviewer_mut(t, key, round_n, &r.name).result = Some(result);
        Ok(())
    }

    /// An agent reviewer: Claude Code is done on its Stop with the
    /// feedback file settled; Codex, which reports no Stop, when the
    /// file is there and settled. A session gone or exited without the
    /// file is a failed reviewer, never an approval. A finished
    /// reviewer's session is killed.
    fn poll_agent_reviewer(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: &(String, u32),
        round_n: u32,
        r: &ReviewerRun,
        now_ms: u64,
    ) -> Result<()> {
        let Some(session) = r.session.clone() else {
            return Ok(());
        };
        record_of(t, &key.0, key.1).held.remove(&session);
        let view = match self.seen(t, &session, now_ms)? {
            Seen::View(v) => *v,
            Seen::Gone => {
                reviewer_mut(t, key, round_n, &r.name).result = Some(ReviewerResult::Failed {
                    reason: "session gone".into(),
                });
                return Ok(());
            }
            Seen::Unknown => return Ok(()),
        };
        let no_feedback = stage_no_feedback(t, key);
        let record = record_of(t, &key.0, key.1);
        let rm = record
            .rounds
            .iter_mut()
            .find(|x| x.n == round_n)
            .and_then(|x| x.reviewers.iter_mut().find(|x| x.name == r.name))
            .expect("the reviewer exists");
        if let Some(stop) = view.last_stop_at_ms {
            rm.stop_at_ms = Some(stop);
        }
        let running = view.liveness == wire::Liveness::Running;
        let present = rm.feedback.is_file();
        let stopped = rm.stop_at_ms.is_some()
            || matches!(view.liveness, wire::Liveness::Exited { code: Some(0) });
        let claude = rm.kind == "claude";
        if claude && !stopped {
            if !running {
                rm.result = Some(ReviewerResult::Failed {
                    reason: format!("{:?} before finishing", view.liveness),
                });
            }
            return Ok(());
        }
        // Codex reports no Stop and has no hook-driven card, so only a
        // Claude reviewer is held by a busy one.
        if claude && busy(&view) {
            rm.polls_since_stop = 0;
            return Ok(());
        }
        if !present {
            let (holds, polls) = (&mut record.held, &mut rm.polls_since_stop);
            if claude && hold_if_held(holds, &session, &view, now_ms, polls) {
                return self.save_ticket(t, now_ms);
            }
            if claude {
                rm.polls_since_stop = idle_polls(&view, rm.polls_since_stop);
            }
            if !running || (claude && rm.polls_since_stop >= STOP_IDLE_POLLS) {
                rm.result = Some(ReviewerResult::Failed {
                    reason: format!("stopped without writing feedback{}", still_listed(&view)),
                });
            }
            return Ok(());
        }
        if !settle_file(&rm.feedback, &mut rm.settle)? {
            return Ok(());
        }
        // The owner's-notes section beside the sentinel is a report,
        // not a finding.
        let text = without_owner_notes(&std::fs::read_to_string(&rm.feedback).unwrap_or_default());
        rm.result = Some(if text.trim() == no_feedback {
            ReviewerResult::Clean
        } else {
            ReviewerResult::Findings
        });
        log::info!(
            "ticket {} {}/{} round {round_n} reviewer {} done",
            t.id,
            key.0,
            key.1,
            r.name
        );
        self.save_ticket(t, now_ms)?;
        if running {
            self.send(
                t,
                ps,
                Some(key.clone()),
                "kill",
                Body::SessionKill { session },
                now_ms,
            )?;
        }
        Ok(())
    }

    /// A session's view, or that Switchboard says it is gone, or that
    /// the query failed for a reason that says nothing about it.
    /// A view's transcript is noted on `t`, so every polled session's
    /// `/clear` is seen while it runs.
    fn seen(&mut self, t: &mut Ticket, session: &str, now_ms: u64) -> Result<Seen> {
        Ok(match self.session_view(session)? {
            Ok(v) => {
                note_transcript(t, session, &v, now_ms);
                Seen::View(Box::new(v))
            }
            Err(reason) if reason == NO_SUCH_SESSION => Seen::Gone,
            Err(reason) => {
                log::warn!("session {session}: query failed: {reason}; asking again");
                Seen::Unknown
            }
        })
    }

    /// A fresh implementer on the round's findings.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn start_fix(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        key: &(String, u32),
        round: &ReviewRound,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        if round.implementer.is_some() {
            return Ok(());
        }
        let name = stage.implementer.clone().unwrap_or_default();
        let op = p.operators[&name].clone();
        let a = record_of(t, &key.0, key.1).clone();
        let rdir = round
            .feedback
            .as_ref()
            .and_then(|f| f.parent())
            .map_or_else(|| cwd.to_path_buf(), Path::to_path_buf);
        let response = rdir.join("response.md");
        let feedback = match Self::fix_points(t, key, round, &rdir) {
            Ok(feedback) => feedback,
            Err(e) => {
                let reason = format!("round {}: the implementer could not start: {e:#}", round.n);
                return self.fail_round(t, ps, key, round.n, &reason, now_ms);
            }
        };
        let files = Files {
            feedback: feedback.as_ref().map(|(path, _)| path.as_path()),
            response: &response,
            chosen: feedback.as_ref().and_then(|(_, chosen)| chosen.as_deref()),
        };
        let mut prompt = match Self::fix_prompt(t, p, stage, &a, round, cwd, lane, &files, &op) {
            Ok(prompt) => prompt,
            Err(e) => {
                let reason = format!("round {}: the implementer could not start: {e:#}", round.n);
                return self.fail_round(t, ps, key, round.n, &reason, now_ms);
            }
        };
        let pictures = pass_flags(&a, round.n, &response, op.kind, &mut prompt)?;
        let sets = env_sets(Some(&op), Some(stage));
        let rendered = self
            .with_env_sentence(&mut prompt, &sets)
            .and_then(|()| review_args(t, p, &key.0, lane, &name, &op));
        let mut args = match rendered {
            Ok(args) => args,
            Err(reason) => {
                let reason = format!(
                    "round {}: the implementer could not start: {reason}",
                    round.n
                );
                return self.fail_round(t, ps, key, round.n, &reason, now_ms);
            }
        };
        args.extend(op.kind.write_flags(&rdir));
        args.extend(pictures);
        let launch = if args.is_empty() {
            wire::Launch::Shell
        } else {
            wire::Launch::Argv(args)
        };
        let attempt = record_of(t, &key.0, key.1);
        attempt
            .artifacts
            .insert(format!("r{}/response", round.n), response.clone());
        let r = attempt
            .rounds
            .iter_mut()
            .find(|x| x.n == round.n)
            .expect("the round exists");
        r.response = Some(response);
        r.state = RoundState::Fixing;
        let notes = format!(
            "Dispatch ticket {} · {} {} · stage {} attempt {} · round {} implementer",
            t.id,
            t.source.reference(),
            t.source.title,
            key.0,
            key.1,
            round.n
        );
        let reply = self.send(
            t,
            ps,
            Some(key.clone()),
            &format!("implementer:{}", round.n),
            Body::SessionNew {
                project: a.project.unwrap_or_default(),
                name,
                session_kind: session_kind(op.kind),
                cwd: cwd.to_path_buf(),
                launch,
                prompt: Some(prompt),
                notes,
                env: BTreeMap::new(),
                env_sets: sets,
                replaces: None,
                dispatch_role: Some(wire::DispatchRole::Unattended),
                proof: None,
            },
            now_ms,
        )?;
        if let Reply::Failed { reason } = reply {
            let reason = format!(
                "round {}: the implementer could not start: {reason}",
                round.n
            );
            return self.fail_round(t, ps, key, round.n, &reason, now_ms);
        }
        self.unmark(t, ps, now_ms)
    }

    /// The points the fix pass is given: when the round's fix note
    /// selects some, `fix-points.md` beside the response, holding only
    /// theirs, registered as `r<n>/fix-points`, with the numbers; the
    /// whole round file otherwise. `None` for a round with no feedback.
    fn fix_points(
        t: &mut Ticket,
        key: &(String, u32),
        round: &ReviewRound,
        rdir: &Path,
    ) -> Result<Option<(PathBuf, Option<Vec<u32>>)>> {
        let Some(feedback) = round.feedback.clone() else {
            return Ok(None);
        };
        let points = numbered_points(&std::fs::read_to_string(&feedback).unwrap_or_default());
        let count = points.len();
        let Some(chosen) = chosen_points(round, &points) else {
            log::info!(
                "ticket {} {}/{} round {}: the fix pass is given the whole of {}",
                t.id,
                key.0,
                key.1,
                round.n,
                feedback.display()
            );
            return Ok(Some((feedback, None)));
        };
        let numbers = numbers_text(&chosen);
        let mut out = format!(
            "# Points {numbers} of round {}, as the owner's fix note chose them\n\nEvery other point of {} is out of scope for this pass.\n\n",
            round.n,
            feedback.display()
        );
        for p in points.iter().filter(|p| chosen.contains(&p.n)) {
            let _ = writeln!(out, "{}. {}", p.n, p.line);
        }
        let path = rdir.join("fix-points.md");
        std::fs::write(&path, out).with_context(|| format!("write {}", path.display()))?;
        record_of(t, &key.0, key.1)
            .artifacts
            .insert(format!("r{}/fix-points", round.n), path.clone());
        log::info!(
            "ticket {} {}/{} round {}: the fix pass is given points {numbers} of {count}",
            t.id,
            key.0,
            key.1,
            round.n
        );
        Ok(Some((path, Some(chosen))))
    }

    /// The implementer's prompt: the scope block (the owner's fix note,
    /// a note the user sent the stage back with, which points it is
    /// given, and on a pull request which files it may touch), then the
    /// operator's guidance and the stage's fix template (or the
    /// default).
    #[allow(clippy::too_many_arguments)]
    fn fix_prompt(
        t: &mut Ticket,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        cwd: &Path,
        lane: Option<&str>,
        files: &Files<'_>,
        op: &crate::pipeline::Operator,
    ) -> Result<String> {
        let mut vars = vars_for(t, p, lane);
        vars.set("base", round.base.clone())
            .set("head", round.head.clone())
            .set("worktree", cwd.display().to_string())
            .set(
                "feedback",
                files
                    .feedback
                    .map(|f| f.display().to_string())
                    .unwrap_or_default(),
            )
            .set("response", files.response.display().to_string());
        let plans = lane_plans(t, p, lane);
        if let Some(plan) = plan_value(&plans) {
            vars.set("plan", plan);
        }
        let guidance = guidance_prelude(&op.guidance, &vars)?;
        let body = vars.render_checked(stage.fix_prompt.as_deref().unwrap_or(FIX_PROMPT))?;
        // Taken only now that nothing can fail: an error above leaves a
        // legacy `t.rework` note for the next run. A record from
        // `RECORD_VERSION` 2 or earlier keeps the note there rather than
        // on the attempt.
        let rework = if round.n == 1 {
            a.rework
                .clone()
                .or_else(|| t.rework.remove(&rework_key(&a.stage, &a.context)))
        } else {
            None
        };
        let mut prompt = scope_block(
            round.fix_note.as_deref(),
            rework.as_deref(),
            files.chosen,
            t.source.is_pull_request(),
            takes_skips(round),
            &reopened(t, a, round),
        );
        prompt.push_str(&guidance);
        prompt.push_str(&body);
        Ok(prompt)
    }

    /// The implementer: done on its Stop with `response.md` settled and
    /// the tree clean and committed; then its session is killed and
    /// the checks at the new head are next.
    #[allow(clippy::too_many_arguments)]
    fn poll_fix(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let Some(session) = round.implementer.clone() else {
            return Ok(());
        };
        record_of(t, &key.0, key.1).held.remove(&session);
        let view = match self.seen(t, &session, now_ms)? {
            Seen::View(v) => *v,
            Seen::Gone => {
                let reason = format!("round {}: the implementer's session is gone", round.n);
                return self.fail_round(t, ps, &key, round.n, &reason, now_ms);
            }
            Seen::Unknown => return Ok(()),
        };
        let ticket_id = t.id.clone();
        let record = record_of(t, &key.0, key.1);
        let rm = record
            .rounds
            .iter_mut()
            .find(|x| x.n == round.n)
            .expect("the round exists");
        if let Some(stop) = view.last_stop_at_ms {
            rm.stop_at_ms = Some(stop);
        }
        let running = view.liveness == wire::Liveness::Running;
        let stopped =
            stopped_after_nudges(&view, rm.stop_at_ms, &rm.nudges, &mut rm.polls_since_stop);
        if !stopped {
            if running {
                return self.save_ticket(t, now_ms);
            }
            let reason = format!(
                "round {}: the implementer {:?} before finishing",
                round.n, view.liveness
            );
            return self.fail_round(t, ps, &key, round.n, &reason, now_ms);
        }
        let Some(response) = rm.response.clone() else {
            return Ok(());
        };
        if busy(&view) {
            rm.polls_since_stop = 0;
            return self.save_ticket(t, now_ms);
        }
        if !response.is_file() {
            let (holds, polls) = (&mut record.held, &mut rm.polls_since_stop);
            if hold_if_held(holds, &session, &view, now_ms, polls) {
                return self.save_ticket(t, now_ms);
            }
            rm.polls_since_stop = idle_polls(&view, rm.polls_since_stop);
            if rm.polls_since_stop >= STOP_IDLE_POLLS || !running {
                let reason = format!(
                    "round {}: the implementer stopped without writing {}{}",
                    round.n,
                    response.display(),
                    still_listed(&view)
                );
                return self.fail_round(t, ps, &key, round.n, &reason, now_ms);
            }
            return self.save_ticket(t, now_ms);
        }
        if !settle_file(&response, &mut rm.settle)? {
            return self.save_ticket(t, now_ms);
        }
        if !self.tree_clean(t, p, cwd, lane)? {
            // A commit whose hook is still running leaves the tree
            // dirty for minutes after the response settles; while the
            // session lives the round waits for it, within a bound.
            let rm = round_of(t, &key, round.n);
            if running && waits_for_commit(rm, &ticket_id, &key.0, &a.context, now_ms) {
                return self.save_ticket(t, now_ms);
            }
            return self.dirty_fix(t, ps, stage, a, round.n, session, running, cwd, now_ms);
        }
        let head = self.git.head(cwd)?;
        let live = running.then(|| session.clone());
        if self.failed_scope_check(t, ps, &key, round, cwd, &head, live, now_ms)? {
            return Ok(());
        }
        record_of(t, &key.0, key.1).gate = None;
        let r = round_of(t, &key, round.n);
        r.head_after = Some(head.clone());
        r.state = RoundState::Fixed;
        self.keep_pass_pictures(t, p, &key, round.n, cwd, lane);
        log::info!(
            "ticket {} {}/{} round {} fixed; head {head}; checks next",
            t.id,
            key.0,
            a.context,
            round.n
        );
        self.save_ticket(t, now_ms)?;
        if running {
            self.send(
                t,
                ps,
                Some(key.clone()),
                "kill",
                Body::SessionKill { session },
                now_ms,
            )?;
        }
        Ok(())
    }

    /// A pull request's fix commit checked against the reviewed files;
    /// no other ticket has this check. True when the round failed, for
    /// files outside them or for a listing error, since the check never
    /// passes by failing to run. On files outside, the commit is
    /// recorded and the implementer's session, when `live`, killed as a
    /// fixed round's is.
    #[allow(clippy::too_many_arguments)]
    fn failed_scope_check(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: &(String, u32),
        round: &ReviewRound,
        cwd: &Path,
        head: &str,
        live: Option<String>,
        now_ms: u64,
    ) -> Result<bool> {
        if !t.source.is_pull_request() {
            return Ok(false);
        }
        let out = match self.outside_scope(cwd, round, head) {
            Ok(out) if out.is_empty() => return Ok(false),
            Ok(out) => out,
            Err(e) => {
                let reason = format!(
                    "round {}: the fix commit's files could not be listed: {e:#}",
                    round.n
                );
                self.fail_round(t, ps, key, round.n, &reason, now_ms)?;
                return Ok(true);
            }
        };
        let r = round_of(t, key, round.n);
        r.head_after = Some(head.to_owned());
        r.out_of_scope.clone_from(&out);
        self.save_ticket(t, now_ms)?;
        if let Some(session) = live {
            self.send(
                t,
                ps,
                Some(key.clone()),
                "kill",
                Body::SessionKill { session },
                now_ms,
            )?;
        }
        self.fail_scope(t, ps, key, round.n, &out, now_ms)?;
        Ok(true)
    }

    /// The files the fix commit touched that neither the reviewed diff
    /// (`base..head` of the round) nor the round's fix note covers. A
    /// rework note is never the check's scope. A fix commit that merges
    /// the base branch in lists every file the merge brought, so it
    /// fails the round; the owner keeps it with `accept`.
    fn outside_scope(&self, cwd: &Path, round: &ReviewRound, head: &str) -> Result<Vec<String>> {
        let reviewed = self.git.changed_files(cwd, &round.base, &round.head)?;
        let made = self.git.changed_files(cwd, &round.head, head)?;
        Ok(scope::outside(&made, &reviewed, round.fix_note.as_deref()))
    }

    /// The implementer left the tree dirty past the commit wait: a nudge
    /// into its session while the stage's `on_dirty` has one left for a
    /// stop, else the round fails.
    #[allow(clippy::too_many_arguments)]
    fn dirty_fix(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        stage: &Stage,
        a: &Attempt,
        round_n: u32,
        session: String,
        running: bool,
        cwd: &Path,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let on_dirty = self.pipeline_of(t)?.on_dirty(stage);
        let rm = round_of(t, &key, round_n);
        let step = dirty_step(
            on_dirty,
            &rm.nudges,
            rm.stop_at_ms,
            rm.polls_since_stop,
            running,
            now_ms,
        );
        let suffix = match step {
            DirtyStep::Nudge { at_ms, k, of } => {
                rm.nudges.push(at_ms);
                // The next stop gets the commit wait afresh.
                rm.dirty_since_ms = None;
                rm.dirty_polls = 0;
                rm.polls_since_stop = 0;
                let sent =
                    self.send_nudge(t, ps, key.clone(), &a.context, session, (k, of), now_ms);
                match sent? {
                    None => return Ok(()),
                    Some(failed) => failed,
                }
            }
            DirtyStep::Fail(suffix) => suffix,
        };
        let reason = format!(
            "round {round_n}: the implementer left the tree at {} dirty{suffix}",
            cwd.display()
        );
        self.fail_round(t, ps, &key, round_n, &reason, now_ms)
    }

    /// The stage's checks at the round's current head: after a fix, or
    /// at an accepted head to complete the stage. An accepted head's
    /// checks are reused from the stage the gate names by `like` when
    /// that stage ran the same command at this clean head and passed.
    #[allow(clippy::too_many_arguments)]
    fn start_checks(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let Some(gate @ Gate::Command { .. }) = p.command_gate(stage) else {
            return self.fail_attempt(t, ps, &key.0, key.1, "no command gate", now_ms);
        };
        let Some(argv) = lane_gate_command(gate, lane).cloned() else {
            let reason = format!("no checks command for context {}", a.context);
            return self.fail_attempt(t, ps, &key.0, key.1, &reason, now_ms);
        };
        // A setup a restart changed runs before the checks, as a command
        // gate's does, and a failure fails the checks.
        if let Some(reason) = self.run_setup(t, p, cwd, now_ms)? {
            return self.fail_checks(t, ps, &key.0, key.1, &reason, now_ms);
        }
        if !self.tree_clean(t, p, cwd, lane)? {
            let reason = format!(
                "the tree at {} is not clean before the checks",
                cwd.display()
            );
            return self.fail_checks(t, ps, &key.0, key.1, &reason, now_ms);
        }
        let head = self.git.head(cwd)?;
        let expected = round
            .head_after
            .clone()
            .unwrap_or_else(|| round.head.clone());
        if head != expected {
            return self.park(
                t,
                ps,
                &format!(
                    "stage {} ({}): the branch moved from {expected} to {head} by something other than the implementer",
                    key.0, a.context
                ),
                now_ms,
            );
        }
        if let Some(like) = checks_reused_from(t, p, stage, a, round, lane, &head) {
            log::info!(
                "ticket {} {}/{} checks reused from {like} at {head}",
                t.id,
                key.0,
                a.context
            );
            return self.complete_review(t, ps, p, stage, &key, cwd, lane, &head, now_ms);
        }
        let round_dir = round.reviewers.first().and_then(|r| r.dir.parent());
        let log = round_dir.map_or_else(|| cwd.join("checks.log"), |d| d.join("checks.log"));
        let mut env = checks_env(
            t,
            lane,
            lane.and_then(|l| t.lanes.iter().find(|x| x.name == l))
                .map(|l| l.branch.as_str()),
            a,
            cwd,
            &head,
        );
        let outer = match self.gate_env(stage, &mut env) {
            Ok(outer) => outer,
            Err(reason) => return self.fail_checks(t, ps, &key.0, key.1, &reason, now_ms),
        };
        let check_key = checks_key(t, &key, round.n);
        let extra: Vec<&Path> = round_dir.into_iter().collect();
        let started = match confine_for(t, p, lane, &extra, gate_network(p, stage)) {
            Some(confine) => self
                .git
                .start_check_confined(&check_key, cwd, &argv, &env, &log, &confine, &outer),
            None => self
                .git
                .start_check(&check_key, cwd, &argv, &env, &log, &outer),
        };
        if let Err(e) = started {
            let reason = format!("the checks could not start: {e:#}");
            return self.fail_attempt(t, ps, &key.0, key.1, &reason, now_ms);
        }
        log::info!(
            "ticket {} {}/{} round {} checks started at {head}",
            t.id,
            key.0,
            a.context,
            round.n
        );
        let attempt = record_of(t, &key.0, key.1);
        attempt.gate = Some(GateRun {
            head,
            argv,
            log: log.clone(),
            started_ms: now_ms,
            exit: None,
            group: self.git.check_group(&check_key),
            lost_since_ms: None,
            env: !outer.is_empty(),
        });
        attempt
            .artifacts
            .insert(format!("r{}/checks", round.n), log);
        self.save_ticket(t, now_ms)
    }

    /// The checks' exit, bound to the head only if the tree is still
    /// clean at it: after a fix, the next round opens; at an accepted
    /// head, the stage completes. A lost child (a restart) starts again
    /// on the same clean head, as a command gate does.
    #[allow(clippy::too_many_arguments)]
    fn poll_checks(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        round: &ReviewRound,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let Some(gate) = a.gate.clone() else {
            return Ok(());
        };
        let check_key = checks_key(t, &key, round.n);
        let code = match self.git.poll_check(&check_key) {
            None => return Ok(()),
            Some(Ok(code)) => code,
            Some(Err(e)) => {
                // What a previous runner left running is stopped before
                // the checks start again in the same tree.
                if let GateStop::Waiting = self.stop_gate(t, a, now_ms)? {
                    return Ok(());
                }
                log::warn!(
                    "ticket {} {}/{} checks lost ({e:#}); starting again",
                    t.id,
                    key.0,
                    a.context
                );
                record_of(t, &key.0, key.1).gate = None;
                let a = record_of(t, &key.0, key.1).clone();
                return self.start_checks(t, ps, p, stage, &a, round, cwd, lane, now_ms);
            }
        };
        let clean = self.tree_clean(t, p, cwd, lane)?;
        let head = self.git.head(cwd)?;
        if let Some(g) = &mut record_of(t, &key.0, key.1).gate {
            g.exit = Some(code);
        }
        if !clean || head != gate.head {
            let reason = format!(
                "the tree at {} changed while the checks ran (head {} then {head})",
                cwd.display(),
                gate.head
            );
            return self.fail_checks(t, ps, &key.0, key.1, &reason, now_ms);
        }
        if code != 0 {
            let reason = crate::scheduler::checks_reason(code, &gate.log);
            return self.fail_checks(t, ps, &key.0, key.1, &reason, now_ms);
        }
        log::info!(
            "ticket {} {}/{} round {} checks passed at {head}",
            t.id,
            key.0,
            a.context,
            round.n
        );
        // A resolution review is one pass: its fix, checked, completes
        // it with no second reviewer.
        if round.state == RoundState::Fixed && a.stage != RESOLUTION {
            record_of(t, &key.0, key.1).gate = None;
            self.save_ticket(t, now_ms)?;
            return self.open_round(t, ps, p, stage, &key, cwd, lane, now_ms);
        }
        self.complete_review(t, ps, p, stage, &key, cwd, lane, &head, now_ms)
    }

    /// The round and the attempt failed for one reason; the rerun
    /// question follows.
    fn fail_round(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: &(String, u32),
        round_n: u32,
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        set_round_state(
            t,
            key,
            round_n,
            RoundState::Failed {
                reason: reason.to_owned(),
            },
            now_ms,
        );
        self.fail_attempt(t, ps, &key.0, key.1, reason, now_ms)
    }

    /// The stage's checks passed at `head`: the commits are rewritten
    /// as the stage says, their messages are checked, and the attempt
    /// completes at the head that leaves.
    #[allow(clippy::too_many_arguments)]
    fn complete_review(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        head: &str,
        now_ms: u64,
    ) -> Result<()> {
        let Some(head) = self.rewrite_commits(t, ps, p, stage, key, cwd, lane, head, now_ms)?
        else {
            return Ok(());
        };
        self.check_messages(t, ps, p, key, cwd, lane, &head, now_ms)
    }

    /// The summary written and the attempt complete at `head`.
    fn finish_review(
        &mut self,
        t: &mut Ticket,
        key: &(String, u32),
        head: &str,
        now_ms: u64,
    ) -> Result<()> {
        let a = record_of(t, &key.0, key.1).clone();
        let path = self
            .attempt_dir(t, &key.0, key.1, &a.context)?
            .join("summary.md");
        let carry = carry_of(t, &a, &stage_no_feedback(t, key));
        let skips = skips_of(t, &a, u32::MAX);
        std::fs::write(&path, summary_of(&a, carry.as_ref(), head, &skips))
            .with_context(|| format!("write {}", path.display()))?;
        let attempt = record_of(t, &key.0, key.1);
        attempt.artifacts.insert("summary".into(), path);
        attempt.head = Some(head.to_owned());
        attempt.state = AttemptState::Complete;
        attempt.ended_ms = Some(now_ms);
        if let Some(r) = attempt.rounds.last_mut() {
            r.ended_ms = Some(now_ms);
        }
        log::info!("ticket {} {}/{} complete at {head}", t.id, key.0, key.1);
        self.save_ticket(t, now_ms)
    }

    /// A `keep` answer to a failed rewrite: the attempt completes at the
    /// head its checks passed at, with the history as it is. Nothing runs
    /// again, so each thing the checks proved is checked to still hold.
    /// `decide` refuses a moved head first, through `asked_head`, which
    /// mirrors the guards here: change them together.
    pub(crate) fn keep_history(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(key) = attempt.cloned() else {
            return Ok(());
        };
        // An attempt that is no longer the failed rewrite the question
        // was about: the answer was overtaken.
        let Some(a) = find_attempt(t, &key.0, key.1)
            .filter(|a| matches!(a.state, AttemptState::Failed { .. }))
            .cloned()
        else {
            return Ok(());
        };
        let Some(before) = a.rewrite.as_ref().map(|r| r.before.clone()) else {
            return Ok(());
        };
        let Some(cwd) = crate::scheduler::tree_of(t, p, &a.context) else {
            return self.park(
                t,
                ps,
                &format!(
                    "stage {} ({}): keep was answered but the context has no tree",
                    key.0, a.context
                ),
                now_ms,
            );
        };
        // The branch must be where the checks passed, or keeping it
        // keeps something nobody checked: it parks, as a stale review
        // answer does.
        let head = self.git.head(&cwd)?;
        if head != before {
            return self.park(
                t,
                ps,
                &format!(
                    "stage {} ({}): keep was answered for head {before} but the branch is at {head}; the answer is stale",
                    key.0, a.context
                ),
                now_ms,
            );
        }
        // The rewrite runs only after the checks pass; that is read
        // from the record, since nothing is run again here.
        let lane = t
            .lanes
            .iter()
            .any(|l| l.name == a.context)
            .then(|| a.context.clone());
        let own = a
            .gate
            .as_ref()
            .is_some_and(|g| g.head == before && g.exit == Some(0));
        let passed = own
            || p.stages
                .iter()
                .find(|s| s.name == a.stage)
                .zip(a.rounds.last())
                .is_some_and(|(stage, round)| {
                    checks_reused_from(t, p, stage, &a, round, lane.as_deref(), &before).is_some()
                });
        if !passed {
            return self.park(
                t,
                ps,
                &format!(
                    "stage {} ({}): keep was answered but the checks did not pass at {before}",
                    key.0, a.context
                ),
                now_ms,
            );
        }
        // A tree changed since is not what the checks saw. The branch
        // is still at the reviewed head, so `keep` stays on offer for
        // once the tree is cleaned.
        if !self.tree_clean(t, p, &cwd, lane.as_deref())? {
            let reason = format!(
                "the tree at {} is not clean, so the commits at {before} cannot be kept",
                cwd.display()
            );
            return self.fail_rewrite(t, ps, &key.0, key.1, &reason, now_ms);
        }
        if let Some(r) = &mut record_of(t, &key.0, key.1).rewrite {
            r.skipped = Some(KEPT_BY_HAND.to_owned());
            r.after = Some(before.clone());
        }
        log::info!(
            "ticket {} {}/{} commits kept by hand at {before}",
            t.id,
            key.0,
            a.context
        );
        self.finish_review(t, &key, &before, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// The branch's commits at `before` rewritten as the stage's
    /// `commits` says, on a clean tree, into a head with the same tree,
    /// and the branch moved there only while it is still at `before`.
    /// The head the attempt completes at, or `None` when the attempt
    /// failed (or the ticket parked) instead. A branch the remote
    /// already holds is left as it is.
    #[allow(clippy::too_many_arguments)]
    fn rewrite_commits(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        before: &str,
        now_ms: u64,
    ) -> Result<Option<String>> {
        let mode = stage.commits();
        if mode == Commits::Keep {
            return Ok(Some(before.to_owned()));
        }
        if !self.tree_clean(t, p, cwd, lane)? {
            let reason = format!(
                "the tree at {} is not clean when its commits would be rewritten",
                cwd.display()
            );
            self.fail_attempt(t, ps, &key.0, key.1, &reason, now_ms)?;
            return Ok(None);
        }
        let base = self.base_of(t, p, cwd, lane, now_ms)?;
        let commits = match self.git.commits(cwd, &base, before) {
            Ok(c) => c,
            Err(e) => {
                let reason = format!("the commits since {base} could not be read: {e:#}");
                self.fail_attempt(t, ps, &key.0, key.1, &reason, now_ms)?;
                return Ok(None);
            }
        };
        let from = count(commits.len());
        let mut record = Rewrite {
            mode,
            before: before.to_owned(),
            after: None,
            from,
            to: from,
            skipped: None,
            stale: Vec::new(),
            message: None,
            author: None,
            at_ms: now_ms,
        };
        if self.is_published(t, p, cwd, lane, key, &base, before)? {
            log::info!(
                "ticket {} {}/{} commits kept at {before}: {PUBLISHED}",
                t.id,
                key.0,
                key.1
            );
            record.after = Some(before.to_owned());
            record.skipped = Some(PUBLISHED.to_owned());
            record_of(t, &key.0, key.1).rewrite = Some(record);
            return Ok(Some(before.to_owned()));
        }
        let context = record_of(t, &key.0, key.1).context.clone();
        let ranges = fix_ranges(t, &key.0, &context);
        let planned = match mode {
            Commits::One => {
                let folded = folded_authors(t, &context);
                history::one_plan(&commits, &base, &ranges, &folded)
            }
            Commits::Fold | Commits::Keep => history::fold_plan(&commits, &base, &ranges),
        };
        let groups = match planned {
            Ok(g) => g,
            Err(e) => {
                // On the attempt, so a `keep` answer knows the head the
                // checks passed at.
                record_of(t, &key.0, key.1).rewrite = Some(record);
                self.fail_rewrite(t, ps, &key.0, key.1, &format!("{e:#}"), now_ms)?;
                return Ok(None);
            }
        };
        // A one-commit branch replays nothing below and is recorded too,
        // so its commit still leads after a rerun.
        if mode == Commits::One {
            record.author = groups
                .first()
                .and_then(|g| commits.iter().find(|c| c.sha == g.author_of))
                .map(|c| c.author.clone())
                .filter(|a| !a.is_empty());
        }
        if history::is_identity(&commits, &groups) {
            record.after = Some(before.to_owned());
            record_of(t, &key.0, key.1).rewrite = Some(record);
            return Ok(Some(before.to_owned()));
        }
        // The intent goes on the record before git writes anything, so a
        // restart knows a move may have landed.
        record.to = count(groups.len());
        record_of(t, &key.0, key.1).rewrite = Some(record);
        self.save_ticket(t, now_ms)?;
        self.replay_and_move(t, ps, p, key, cwd, lane, &base, before, &groups, now_ms)
    }

    /// `groups` replayed onto `base` and the branch moved from `before`
    /// to the result, proven to have the same tree before and after the
    /// move; moved back if it does not. The new head, or `None` when the
    /// attempt failed (or the ticket parked).
    #[allow(clippy::too_many_arguments)]
    fn replay_and_move(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        base: &str,
        before: &str,
        groups: &[history::Group],
        now_ms: u64,
    ) -> Result<Option<String>> {
        let swap = self.replay_and_swap(t, ps, p, key, cwd, lane, base, before, groups, now_ms)?;
        let built = match &swap {
            Swap::Moved(after) | Swap::Parked(after) => Some(after.clone()),
            Swap::Refused { built, .. } => built.clone(),
        };
        if let Some(after) = built
            && let Some(r) = &mut record_of(t, &key.0, key.1).rewrite
        {
            r.after = Some(after);
        }
        match swap {
            Swap::Moved(after) => {
                if let Some(r) = find_attempt(t, &key.0, key.1).and_then(|a| a.rewrite.as_ref()) {
                    log::info!(
                        "ticket {} rewrote {before} → {after} ({}, {} → {} commits)",
                        t.id,
                        r.mode.as_str(),
                        r.from,
                        r.to
                    );
                }
                Ok(Some(after))
            }
            Swap::Refused { reason, .. } => {
                self.fail_rewrite(t, ps, &key.0, key.1, &reason, now_ms)?;
                Ok(None)
            }
            Swap::Parked(_) => {
                self.save_ticket(t, now_ms)?;
                Ok(None)
            }
        }
    }

    /// `groups` replayed onto `base` and the branch moved from `from` to
    /// the result only while it is still at `from`, the tree proven the
    /// same before and after the move, and the move undone if it is not.
    /// Writes no record.
    #[allow(clippy::too_many_arguments)]
    fn replay_and_swap(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        base: &str,
        from: &str,
        groups: &[history::Group],
        now_ms: u64,
    ) -> Result<Swap> {
        let after = match self.git.replay(cwd, base, groups) {
            Ok(a) => a,
            Err(e) => {
                return Ok(Swap::Refused {
                    built: None,
                    reason: format!("{e:#}; the branch stays at {from}"),
                });
            }
        };
        let want = self.git.tree(cwd, from)?;
        let got = self.git.tree(cwd, &after)?;
        if got != want {
            return Ok(Swap::Refused {
                reason: format!(
                    "the rewritten head {after} has tree {got}, not {want} as {from} has; the branch stays at {from}"
                ),
                built: Some(after),
            });
        }
        if let Err(e) = self.git.set_head(cwd, &after, from) {
            return Ok(Swap::Refused {
                reason: format!("the branch could not be moved from {from} to {after}: {e:#}"),
                built: Some(after),
            });
        }
        let head = self.git.head(cwd)?;
        let clean = self.tree_clean(t, p, cwd, lane)?;
        let tree = self.git.tree(cwd, "HEAD")?;
        if head != after || !clean || tree != want {
            let problem = format!(
                "after the move from {from} to {after} the tree at {} reads head {head}, tree {tree}{}",
                cwd.display(),
                if clean { "" } else { ", not clean" }
            );
            if let Err(e) = self.git.set_head(cwd, from, &after) {
                self.park(
                    t,
                    ps,
                    &format!(
                        "stage {} ({}): {problem}, and the branch could not be moved back to {from}: {e:#}",
                        key.0,
                        cwd.display()
                    ),
                    now_ms,
                )?;
                return Ok(Swap::Parked(after));
            }
            return Ok(Swap::Refused {
                reason: format!("{problem}; the branch is back at {from}"),
                built: Some(after),
            });
        }
        Ok(Swap::Moved(after))
    }

    /// Whether the branch at `cwd` is on the remote already: a refresh
    /// pushed it, a pull request was looked up for it, or the remote's
    /// copy of the branch holds a commit of `base..head` (an agent's
    /// push records nothing else).
    #[allow(clippy::too_many_arguments)]
    fn is_published(
        &self,
        t: &Ticket,
        p: &Pipeline,
        cwd: &Path,
        lane: Option<&str>,
        key: &(String, u32),
        base: &str,
        head: &str,
    ) -> Result<bool> {
        let record = lane.and_then(|l| t.lanes.iter().find(|x| x.name == l));
        let context = find_attempt(t, &key.0, key.1).map(|a| a.context.as_str());
        if record.is_some_and(|l| l.pushed.is_some())
            || t.attempts
                .iter()
                .any(|a| Some(a.context.as_str()) == context && a.pr.is_some())
        {
            return Ok(true);
        }
        let remote = lane
            .and_then(|l| p.lane(l))
            .map_or(p.project.remote.as_str(), |l| p.lane_remote(l));
        self.git.published(cwd, remote, base, head)
    }

    /// A rewrite whose intent was saved before a restart: the branch is
    /// still at `before` (the move never landed) and the rewrite runs
    /// again; or it is at another head with the same clean tree (the
    /// move landed and the save did not) and the attempt completes
    /// there; or anything else fails the attempt.
    #[allow(clippy::too_many_arguments)]
    fn resume_rewrite(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        before: &str,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let head = self.git.head(cwd)?;
        if head == before {
            log::info!(
                "ticket {} {}/{} rewrite at {before} never moved the branch; rewriting again",
                t.id,
                key.0,
                a.context
            );
            return self.complete_review(t, ps, p, stage, &key, cwd, lane, before, now_ms);
        }
        let clean = self.tree_clean(t, p, cwd, lane)?;
        let tree = self.git.tree(cwd, "HEAD")?;
        let want = self.git.tree(cwd, before)?;
        if clean && tree == want {
            log::info!(
                "ticket {} {}/{} rewrite from {before} landed at {head}",
                t.id,
                key.0,
                a.context
            );
            if let Some(r) = &mut record_of(t, &key.0, key.1).rewrite {
                r.after = Some(head.clone());
            }
            return self.check_messages(t, ps, p, &key, cwd, lane, &head, now_ms);
        }
        let reason = format!(
            "the rewrite from {before} was interrupted and the tree at {} is at head {head}, tree {tree}{}, not {want}",
            cwd.display(),
            if clean { "" } else { ", not clean" }
        );
        self.fail_attempt(t, ps, &key.0, key.1, &reason, now_ms)
    }

    /// A rewrite that moved the branch to `head`: each folded commit
    /// that absorbed a fix has its message checked against its own diff
    /// and the tree. The attempt completes when no name is missing, and
    /// asks `message` otherwise. A read error is logged and the attempt
    /// completes as it would have: the check is a backstop, and failing
    /// to read it must not hold back a history that is correct.
    #[allow(clippy::too_many_arguments)]
    fn check_messages(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        head: &str,
        now_ms: u64,
    ) -> Result<()> {
        let Some(r) = find_attempt(t, &key.0, key.1).and_then(|a| a.rewrite.clone()) else {
            return self.finish_review(t, key, head, now_ms);
        };
        if r.skipped.is_some() || r.before == head {
            return self.finish_review(t, key, head, now_ms);
        }
        let stale = match self.stale_messages(t, p, key, cwd, lane, &r, head, now_ms) {
            Ok(stale) => stale,
            Err(e) => {
                log::warn!(
                    "ticket {} {}/{}: the folded messages could not be checked: {e:#}",
                    t.id,
                    key.0,
                    key.1
                );
                Vec::new()
            }
        };
        if stale.is_empty() {
            return self.finish_review(t, key, head, now_ms);
        }
        log::info!(
            "ticket {} {}/{} folded messages at {head} name what the code lacks: {}",
            t.id,
            key.0,
            key.1,
            stale
                .iter()
                .map(|s| names_list(&s.names))
                .collect::<Vec<_>>()
                .join("; ")
        );
        if let Some(r) = &mut record_of(t, &key.0, key.1).rewrite {
            r.stale = stale;
        }
        self.save_ticket(t, now_ms)?;
        self.ask_message(t, ps, p, key, now_ms)
    }

    /// The folded commits at `head` whose messages name what neither
    /// their diff nor the tree has. The groups are planned again from
    /// the history at `before`, which gives the groups that were
    /// replayed; only a group that absorbed a fix is read.
    #[allow(clippy::too_many_arguments)]
    fn stale_messages(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        r: &Rewrite,
        head: &str,
        now_ms: u64,
    ) -> Result<Vec<StaleMessage>> {
        let base = self.base_of(t, p, cwd, lane, now_ms)?;
        let commits = self.git.commits(cwd, &base, &r.before)?;
        let context = record_of(t, &key.0, key.1).context.clone();
        let ranges = fix_ranges(t, &key.0, &context);
        let groups = match r.mode {
            Commits::One => {
                history::one_plan(&commits, &base, &ranges, &folded_authors(t, &context))?
            }
            Commits::Fold | Commits::Keep => history::fold_plan(&commits, &base, &ranges)?,
        };
        let n = groups.len();
        let mut stale = Vec::new();
        for (i, g) in groups.iter().enumerate() {
            if g.picks.len() < 2 {
                continue;
            }
            let names = history::checked_names(&commits, g);
            if names.is_empty() {
                continue;
            }
            let rev = format!("{head}~{}", n - 1 - i);
            let missing = self.git.absent(cwd, &rev, head, &names)?;
            if !missing.is_empty() {
                stale.push(StaleMessage {
                    index: count(i),
                    subject: g.message.lines().next().unwrap_or("").trim().to_owned(),
                    names: missing,
                });
            }
        }
        Ok(stale)
    }

    /// The `message` question about the stale messages: `rewrite |
    /// accept | park`, or `accept | park` once a rewrite failed. A
    /// `message` dial of `auto` accepts without asking, since `rewrite`
    /// spends an agent run.
    fn ask_message(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        now_ms: u64,
    ) -> Result<()> {
        let attempt = record_of(t, &key.0, key.1).clone();
        let Some(rewrite) = attempt.rewrite else {
            return Ok(());
        };
        let Some(after) = rewrite.after.clone() else {
            return Ok(());
        };
        let failed = rewrite.message.as_ref().and_then(|m| m.failed.clone());
        if failed.is_none() && p.dial("message") == "auto" {
            if let Some(r) = &mut record_of(t, &key.0, key.1).rewrite {
                r.message = Some(MessageFix {
                    answer: "accept".into(),
                    from: after.clone(),
                    at_ms: now_ms,
                    ..MessageFix::default()
                });
            }
            log::info!(
                "ticket {} {}/{} folded messages kept as written: the message dial is auto",
                t.id,
                key.0,
                attempt.context
            );
            return self.finish_review(t, key, &after, now_ms);
        }
        let at = short(&after);
        let listed = rewrite
            .stale
            .iter()
            .map(|stale| {
                let back = rewrite.to.saturating_sub(1).saturating_sub(stale.index);
                format!(
                    "\"{}\" ({at}~{back}) names {}",
                    stale.subject,
                    names_list(&stale.names)
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let (question, options): (String, &[&str]) = match &failed {
            None => (
                format!(
                    "{} ({}): folded commit messages name what neither the commit nor the tree at {at} has: {listed}. git show <rev> reads a commit. rewrite starts an agent to reword them with the tree unchanged; accept keeps them as written; park stops.",
                    key.0, attempt.context
                ),
                &["rewrite", "accept", "park"],
            ),
            Some(why) => (
                format!(
                    "{} ({}): rewording the folded commit messages failed: {why}. They name what neither the commit nor the tree at {at} has: {listed}. accept keeps them as they are; park stops.",
                    key.0, attempt.context
                ),
                &["accept", "park"],
            ),
        };
        self.ensure_decision(
            t,
            ps,
            Ask {
                stage: &key.0,
                name: "message",
                kind: DecisionKind::Permission,
                question,
                options,
                recommendation: None,
                attempt: Some(key.clone()),
            },
            now_ms,
        )
    }

    /// An attempt held open by stale messages, by what was answered and
    /// how far the rewording got.
    #[allow(clippy::too_many_arguments)]
    fn poll_message(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        a: &Attempt,
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let key = (a.stage.clone(), a.n);
        let Some(rewrite) = a.rewrite.clone() else {
            return Ok(());
        };
        let Some(m) = rewrite.message.clone() else {
            return self.ask_message(t, ps, p, &key, now_ms);
        };
        if m.answer == "accept" {
            let after = rewrite.after.unwrap_or(rewrite.before);
            self.finish_review(t, &key, &after, now_ms)?;
            return self.unmark(t, ps, now_ms);
        }
        if m.failed.is_some() {
            return self.ask_message(t, ps, p, &key, now_ms);
        }
        if m.moving {
            return match m.to {
                Some(to) => self.message_landed(t, ps, p, &key, cwd, lane, &to, now_ms),
                None => self.resume_message(t, ps, p, &key, cwd, lane, now_ms),
            };
        }
        if !m.launched {
            return self.start_message(t, ps, p, stage, &key, cwd, lane, now_ms);
        }
        // Launched and its reply not applied yet: the ledger entry's
        // reply, now or through recovery, records the session. Nothing
        // is sent again.
        let Some(session) = m.session else {
            return Ok(());
        };
        self.poll_rewriter(t, ps, p, &key, cwd, lane, &session, now_ms)
    }

    /// The rewriter started on the stale messages: its input written,
    /// `launched` saved before the send, so a lost reply never sends a
    /// second one.
    #[allow(clippy::too_many_arguments)]
    fn start_message(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        stage: &Stage,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let attempt = record_of(t, &key.0, key.1).clone();
        let name = stage.implementer.clone().unwrap_or_default();
        let Some(op) = p.operators.get(&name).cloned() else {
            let reason = format!("the stage's implementer {name:?} is not an operator");
            return self.message_failed(t, ps, p, key, &reason, now_ms);
        };
        let dir = self.message_dir(t, key)?;
        let input = match self.message_input(t, p, key, cwd, lane, &dir, now_ms)? {
            Ok(input) => input,
            Err(reason) => return self.message_failed(t, ps, p, key, &reason, now_ms),
        };
        if let Some(m) = record_of(t, &key.0, key.1)
            .rewrite
            .as_mut()
            .and_then(|r| r.message.as_mut())
        {
            m.launched = true;
        }
        self.save_ticket(t, now_ms)?;
        let mut args = match review_args(t, p, &key.0, lane, &name, &op) {
            Ok(args) => args,
            Err(reason) => {
                let reason = format!("the rewriter could not start: {reason}");
                return self.message_failed(t, ps, p, key, &reason, now_ms);
            }
        };
        args.extend(op.kind.write_flags(&dir));
        let launch = if args.is_empty() {
            wire::Launch::Shell
        } else {
            wire::Launch::Argv(args)
        };
        let mut vars = vars_for(t, p, lane);
        vars.set("worktree", cwd.display().to_string())
            .set("input", input.display().to_string());
        let mut prompt = match guidance_prelude(&op.guidance, &vars) {
            Ok(prompt) => prompt,
            Err(e) => {
                let reason = format!("the rewriter could not start: {e:#}");
                return self.message_failed(t, ps, p, key, &reason, now_ms);
            }
        };
        prompt.push_str(&vars.render(MESSAGE_PROMPT));
        let sets = env_sets(Some(&op), Some(stage));
        if let Err(reason) = self.with_env_sentence(&mut prompt, &sets) {
            let reason = format!("the rewriter could not start: {reason}");
            return self.message_failed(t, ps, p, key, &reason, now_ms);
        }
        let notes = format!(
            "Dispatch ticket {} · {} {} · stage {} attempt {} · message rewriter",
            t.id,
            t.source.reference(),
            t.source.title,
            key.0,
            key.1
        );
        let reply = self.send(
            t,
            ps,
            Some(key.clone()),
            "message",
            Body::SessionNew {
                project: attempt.project.unwrap_or_default(),
                name,
                session_kind: session_kind(op.kind),
                cwd: cwd.to_path_buf(),
                launch,
                prompt: Some(prompt),
                notes,
                env: BTreeMap::new(),
                env_sets: sets,
                replaces: None,
                dispatch_role: Some(wire::DispatchRole::Unattended),
                proof: None,
            },
            now_ms,
        )?;
        if let Reply::Failed { reason } = reply {
            let reason = format!("the rewriter could not start: {reason}");
            return self.message_failed(t, ps, p, key, &reason, now_ms);
        }
        self.unmark(t, ps, now_ms)
    }

    /// The rewriter's `input.md` in `dir`: each stale commit with its
    /// message, the names it lacks and the file its new message goes
    /// to, then the rounds' responses and the plan. Every file is put
    /// on the attempt's artifacts. `Err` is why it cannot be written.
    #[allow(clippy::too_many_arguments)]
    fn message_input(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        dir: &Path,
        now_ms: u64,
    ) -> Result<std::result::Result<std::path::PathBuf, String>> {
        let attempt = record_of(t, &key.0, key.1).clone();
        let Some(rewrite) = attempt.rewrite.clone() else {
            return Ok(Err("the attempt has no rewrite".into()));
        };
        let from = rewrite
            .message
            .as_ref()
            .map_or_else(|| rewrite.before.clone(), |m| m.from.clone());
        let base = self.base_of(t, p, cwd, lane, now_ms)?;
        let commits = match self.git.commits(cwd, &base, &from) {
            Ok(c) => c,
            Err(e) => return Ok(Err(format!("the folded commits could not be read: {e:#}"))),
        };
        let mut input = format!(
            "# Folded commit messages to reword\n\nThe branch is at {from}. Each commit below has a message naming something that neither its own diff nor the tree has. Write its whole new message to the file named, so it says what the commit's diff does. Change nothing else.\n"
        );
        let mut outputs = Vec::new();
        for stale in &rewrite.stale {
            let index = stale.index as usize;
            let Some(commit) = commits.get(index) else {
                return Ok(Err(format!(
                    "commit {index} of the folded history is not in {base}..{from}"
                )));
            };
            let out = dir.join(format!("{}.txt", short(&commit.sha)));
            let rev = format!("{from}~{}", commits.len() - 1 - index);
            let _ = write!(
                input,
                "\n## `{rev}` {}\n\nIts message now:\n\n```\n{}\n```\n\nIt names {}, which neither `git show {rev}` nor the tree has.\n\nWrite the new message to {}\n",
                stale.subject,
                commit.message.trim_end(),
                names_list(&stale.names),
                out.display()
            );
            outputs.push((short(&commit.sha).to_owned(), out));
        }
        let responses: Vec<String> = attempt
            .rounds
            .iter()
            .filter_map(|round| round.response.as_ref())
            .filter(|f| f.is_file())
            .map(|f| format!("- {}", f.display()))
            .collect();
        if !responses.is_empty() {
            let _ = write!(
                input,
                "\nWhat the review's fixers answered, round by round:\n\n{}\n",
                responses.join("\n")
            );
        }
        input.push_str(&plan_lines(&lane_plans(t, p, lane)));
        let path = dir.join("input.md");
        std::fs::write(&path, input).with_context(|| format!("write {}", path.display()))?;
        let artifacts = &mut record_of(t, &key.0, key.1).artifacts;
        artifacts.insert("message/input".into(), path.clone());
        for (sha8, out) in outputs {
            artifacts.insert(format!("message/{sha8}"), out);
        }
        Ok(Ok(path))
    }

    /// The rewriter: done on its Stop with every output file settled;
    /// then its session is killed, the folded commits are replayed one
    /// for one with the new messages, and the branch moves there with
    /// the tree proven unchanged.
    #[allow(clippy::too_many_arguments)]
    fn poll_rewriter(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        session: &str,
        now_ms: u64,
    ) -> Result<()> {
        record_of(t, &key.0, key.1).held.remove(session);
        let view = match self.seen(t, session, now_ms)? {
            Seen::View(v) => *v,
            Seen::Gone => {
                return self.message_failed(
                    t,
                    ps,
                    p,
                    key,
                    "the rewriter's session is gone",
                    now_ms,
                );
            }
            Seen::Unknown => return Ok(()),
        };
        let outputs: Vec<std::path::PathBuf> = record_of(t, &key.0, key.1)
            .artifacts
            .iter()
            .filter(|(k, _)| k.starts_with("message/") && *k != "message/input")
            .map(|(_, f)| f.clone())
            .collect();
        let record = record_of(t, &key.0, key.1);
        let m = record
            .rewrite
            .as_mut()
            .and_then(|r| r.message.as_mut())
            .expect("the message record exists");
        if let Some(stop) = view.last_stop_at_ms {
            m.stop_at_ms = Some(stop);
        }
        let running = view.liveness == wire::Liveness::Running;
        let stopped = stopped_after_nudges(&view, m.stop_at_ms, &[], &mut m.polls_since_stop);
        if !stopped {
            if running {
                return self.save_ticket(t, now_ms);
            }
            let reason = format!("the rewriter {:?} before finishing", view.liveness);
            return self.message_failed(t, ps, p, key, &reason, now_ms);
        }
        if busy(&view) {
            m.polls_since_stop = 0;
            return self.save_ticket(t, now_ms);
        }
        if let Some(missing) = outputs.iter().find(|f| !f.is_file()) {
            let (holds, polls) = (&mut record.held, &mut m.polls_since_stop);
            if hold_if_held(holds, session, &view, now_ms, polls) {
                return self.save_ticket(t, now_ms);
            }
            m.polls_since_stop = idle_polls(&view, m.polls_since_stop);
            if m.polls_since_stop >= STOP_IDLE_POLLS || !running {
                let reason = format!(
                    "the rewriter stopped without writing {}{}",
                    missing.display(),
                    still_listed(&view)
                );
                return self.message_failed(t, ps, p, key, &reason, now_ms);
            }
            return self.save_ticket(t, now_ms);
        }
        let mut settled = true;
        for f in &outputs {
            let name = f.display().to_string();
            let mut settle = m.settle.get(&name).cloned();
            settled &= settle_file(f, &mut settle)?;
            if let Some(settle) = settle {
                m.settle.insert(name, settle);
            }
        }
        if !settled {
            return self.save_ticket(t, now_ms);
        }
        let from = m.from.clone();
        // The rewriter's work is over, whatever comes of it.
        self.kill_rewriter(t, ps, key, now_ms)?;
        let head = self.git.head(cwd)?;
        let clean = self.tree_clean(t, p, cwd, lane)?;
        if !clean || head != from {
            let context = record_of(t, &key.0, key.1).context.clone();
            return self.park(
                t,
                ps,
                &format!(
                    "stage {} ({context}): the commit messages were being reworded at {from} but the branch is at {head}{}",
                    key.0,
                    if clean { "" } else { " with the tree not clean" }
                ),
                now_ms,
            );
        }
        let (base, groups) = match self.reworded(t, p, key, cwd, lane, &from, now_ms)? {
            Ok(rebuilt) => rebuilt,
            Err(reason) => return self.message_failed(t, ps, p, key, &reason, now_ms),
        };
        message_of(t, key).moving = true;
        self.save_ticket(t, now_ms)?;
        self.swap_messages(t, ps, p, key, cwd, lane, &base, &from, &groups, now_ms)
    }

    /// The reworded commits replayed and the branch moved to them.
    #[allow(clippy::too_many_arguments)]
    fn swap_messages(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        base: &str,
        from: &str,
        groups: &[history::Group],
        now_ms: u64,
    ) -> Result<()> {
        match self.replay_and_swap(t, ps, p, key, cwd, lane, base, from, groups, now_ms)? {
            Swap::Moved(new) => self.message_landed(t, ps, p, key, cwd, lane, &new, now_ms),
            // Not through `fail_rewrite`: its `keep` assumes the branch
            // is at `before`, and it is at the folded head.
            Swap::Refused { reason, .. } => self.message_failed(t, ps, p, key, &reason, now_ms),
            Swap::Parked(_) => Ok(()),
        }
    }

    /// The folded history at `from` as one single-pick group per commit,
    /// each with its own message, or the rewriter's for a stale one; and
    /// the base it sits on. `Err` is why it cannot be.
    #[allow(clippy::too_many_arguments)]
    fn reworded(
        &mut self,
        t: &mut Ticket,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        from: &str,
        now_ms: u64,
    ) -> Result<std::result::Result<(String, Vec<history::Group>), String>> {
        let base = self.base_of(t, p, cwd, lane, now_ms)?;
        let commits = match self.git.commits(cwd, &base, from) {
            Ok(c) => c,
            Err(e) => return Ok(Err(format!("the folded commits could not be read: {e:#}"))),
        };
        let Some(r) = find_attempt(t, &key.0, key.1).and_then(|a| a.rewrite.clone()) else {
            return Ok(Err("the attempt has no rewrite".into()));
        };
        if count(commits.len()) != r.to {
            return Ok(Err(format!(
                "{base}..{from} has {} commits, not the {} the fold made",
                commits.len(),
                r.to
            )));
        }
        let dir = self.message_dir(t, key)?;
        let mut groups = Vec::with_capacity(commits.len());
        for (i, c) in commits.iter().enumerate() {
            let message = if r.stale.iter().any(|s| s.index as usize == i) {
                let path = dir.join(format!("{}.txt", short(&c.sha)));
                let text = match std::fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(e) => return Ok(Err(format!("{} could not be read: {e}", path.display()))),
                };
                if text.lines().next().is_none_or(|l| l.trim().is_empty()) {
                    return Ok(Err(format!(
                        "the rewriter wrote no subject line to {}",
                        path.display()
                    )));
                }
                text.trim_end().to_owned()
            } else {
                c.message.clone()
            };
            groups.push(history::Group {
                picks: vec![c.sha.clone()],
                message,
                author_of: c.sha.clone(),
            });
        }
        Ok(Ok((base, groups)))
    }

    /// The reworded head the branch moved to: on the record, the
    /// rewriter's session killed if it still runs, and the new messages
    /// checked as the folded ones were. The attempt completes there, or
    /// asks `accept | park` with the branch left at `head`.
    #[allow(clippy::too_many_arguments)]
    fn message_landed(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        head: &str,
        now_ms: u64,
    ) -> Result<()> {
        let from = {
            let m = message_of(t, key);
            m.to = Some(head.to_owned());
            m.from.clone()
        };
        if let Some(r) = &mut record_of(t, &key.0, key.1).rewrite {
            r.after = Some(head.to_owned());
        }
        log::info!(
            "ticket {} {}/{} messages reworded {from} → {head}",
            t.id,
            key.0,
            key.1
        );
        self.kill_rewriter(t, ps, key, now_ms)?;
        let groups = match self.reworded(t, p, key, cwd, lane, &from, now_ms)? {
            Ok((_, groups)) => groups,
            Err(reason) => return self.message_failed(t, ps, p, key, &reason, now_ms),
        };
        let Some(rewrite) = find_attempt(t, &key.0, key.1).and_then(|a| a.rewrite.clone()) else {
            return Ok(());
        };
        let mut still: Vec<String> = Vec::new();
        for stale in &rewrite.stale {
            let Some(group) = groups.get(stale.index as usize) else {
                continue;
            };
            let back = rewrite.to.saturating_sub(1).saturating_sub(stale.index);
            let rev = format!("{head}~{back}");
            match self
                .git
                .absent(cwd, &rev, head, &history::backticked(&group.message))
            {
                Ok(missing) => {
                    for name in missing {
                        if !still.contains(&name) {
                            still.push(name);
                        }
                    }
                }
                Err(e) => log::warn!(
                    "ticket {} {}/{}: the reworded messages could not be checked: {e:#}",
                    t.id,
                    key.0,
                    key.1
                ),
            }
        }
        if !still.is_empty() {
            let reason = format!("the rewritten message still names {}", names_list(&still));
            return self.message_failed(t, ps, p, key, &reason, now_ms);
        }
        self.finish_review(t, key, head, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// A rewording whose `moving` was saved before a restart, read as
    /// `resume_rewrite` reads a rewrite: the branch still at the folded
    /// head (the move never landed) swaps again; another head with the
    /// same clean tree is where it landed; anything else fails the
    /// attempt. The folded head is `message.from`, which never changes.
    #[allow(clippy::too_many_arguments)]
    fn resume_message(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        cwd: &Path,
        lane: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let from = message_of(t, key).from.clone();
        let head = self.git.head(cwd)?;
        if head == from {
            log::info!(
                "ticket {} {}/{} rewording at {from} never moved the branch; again",
                t.id,
                key.0,
                key.1
            );
            let (base, groups) = match self.reworded(t, p, key, cwd, lane, &from, now_ms)? {
                Ok(rebuilt) => rebuilt,
                Err(reason) => return self.message_failed(t, ps, p, key, &reason, now_ms),
            };
            return self.swap_messages(t, ps, p, key, cwd, lane, &base, &from, &groups, now_ms);
        }
        let clean = self.tree_clean(t, p, cwd, lane)?;
        let tree = self.git.tree(cwd, "HEAD")?;
        let want = self.git.tree(cwd, &from)?;
        if clean && tree == want {
            log::info!(
                "ticket {} {}/{} rewording from {from} landed at {head}",
                t.id,
                key.0,
                key.1
            );
            return self.message_landed(t, ps, p, key, cwd, lane, &head, now_ms);
        }
        let reason = format!(
            "the rewording of the messages at {from} was interrupted and the tree at {} is at head {head}, tree {tree}{}, not {want}",
            cwd.display(),
            if clean { "" } else { ", not clean" }
        );
        self.fail_attempt(t, ps, &key.0, key.1, &reason, now_ms)
    }

    /// The rewording ended without a clean result: the rewriter killed
    /// if it still runs, the reason on the record, and `accept | park`
    /// asked. A second agent run is never spent unless the user says.
    fn message_failed(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        p: &Pipeline,
        key: &(String, u32),
        reason: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.kill_rewriter(t, ps, key, now_ms)?;
        let m = message_of(t, key);
        m.failed = Some(reason.to_owned());
        m.moving = false;
        log::warn!(
            "ticket {} {}/{} rewording the messages failed: {reason}",
            t.id,
            key.0,
            key.1
        );
        self.save_ticket(t, now_ms)?;
        self.ask_message(t, ps, p, key, now_ms)
    }

    /// The rewriter's session killed, if it has one that still runs.
    fn kill_rewriter(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        key: &(String, u32),
        now_ms: u64,
    ) -> Result<()> {
        let Some(session) = find_attempt(t, &key.0, key.1)
            .and_then(|a| a.rewrite.as_ref())
            .and_then(|r| r.message.as_ref())
            .and_then(|m| m.session.clone())
        else {
            return Ok(());
        };
        if let Seen::View(v) = self.seen(t, &session, now_ms)?
            && v.liveness == wire::Liveness::Running
        {
            self.send(
                t,
                ps,
                Some(key.clone()),
                "kill",
                Body::SessionKill { session },
                now_ms,
            )?;
        }
        Ok(())
    }

    /// Where the rewriter's input and output files go: the attempt's
    /// `message` directory, made.
    fn message_dir(&self, t: &Ticket, key: &(String, u32)) -> Result<std::path::PathBuf> {
        let context = find_attempt(t, &key.0, key.1)
            .map(|a| a.context.clone())
            .unwrap_or_default();
        let dir = self
            .attempt_dir(t, &key.0, key.1, &context)?
            .join("message");
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// An answer to `message`: `accept` completes the attempt with the
    /// messages as they are, `rewrite` starts the rewriter on the next
    /// pass. A head that moved since the question makes the answer
    /// stale: `decide` refuses it first, through `asked_head`, which
    /// mirrors the guards here (change them together), and one that
    /// moves after the answer parks the ticket with the two heads named.
    pub(crate) fn message_answer(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        answer: &str,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(key) = attempt.cloned() else {
            return Ok(());
        };
        let Some(a) = find_attempt(t, &key.0, key.1)
            .filter(|a| a.is_open())
            .cloned()
        else {
            return Ok(());
        };
        let Some(r) = a.rewrite.clone().filter(|r| !r.stale.is_empty()) else {
            return Ok(());
        };
        let Some(after) = r.after.clone() else {
            return Ok(());
        };
        let cwd =
            crate::scheduler::tree_of(t, &self.pipeline_of(t)?, &a.context).unwrap_or_default();
        let head = self.git.head(&cwd)?;
        if head != after {
            return self.park(
                t,
                ps,
                &format!(
                    "stage {} ({}): message was answered for head {after} but the branch is at {head}; the answer is stale",
                    key.0, a.context
                ),
                now_ms,
            );
        }
        let rewrite = record_of(t, &key.0, key.1)
            .rewrite
            .as_mut()
            .expect("the rewrite exists");
        if answer == "accept" {
            match &mut rewrite.message {
                Some(m) => m.answer = "accept".into(),
                None => {
                    rewrite.message = Some(MessageFix {
                        answer: "accept".into(),
                        from: after.clone(),
                        at_ms: now_ms,
                        ..MessageFix::default()
                    });
                }
            }
            self.finish_review(t, &key, &after, now_ms)?;
        } else {
            rewrite.message = Some(MessageFix {
                answer: "rewrite".into(),
                from: after,
                at_ms: now_ms,
                ..MessageFix::default()
            });
            self.save_ticket(t, now_ms)?;
        }
        self.unmark(t, ps, now_ms)
    }

    /// An answer to a round's question, on the attempt's last round:
    /// `fix` authorises the fix pass, `accept` takes the reviewed head
    /// (the checks run at it next), `more` at the cap authorises one
    /// fix pass and one review pass beyond it. The note on a `fix` or
    /// `more` is kept on the round as its fix pass's scope; `accept`
    /// starts no pass to read one, so `decide` refuses a note with it and
    /// that arm reads no note. A head that moved since the question makes
    /// the answer stale: `decide` refuses it first, through `asked_head`,
    /// which mirrors the guards here (change them together), and one that
    /// moves after the answer parks the ticket with the two heads named,
    /// as any unexpected movement does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn review_answer(
        &mut self,
        t: &mut Ticket,
        ps: &mut ProjectState,
        name: &str,
        answer: &str,
        note: Option<&str>,
        attempt: Option<&(String, u32)>,
        now_ms: u64,
    ) -> Result<()> {
        let Some(key) = attempt.cloned() else {
            return Ok(());
        };
        let Some(a) = find_attempt(t, &key.0, key.1).cloned() else {
            return Ok(());
        };
        let Some(round) = a.rounds.last().cloned() else {
            return Ok(());
        };
        if round.state != RoundState::Findings {
            log::warn!(
                "ticket {} {}/{}: {name} answered {answer} but round {} is not waiting",
                t.id,
                key.0,
                key.1,
                round.n
            );
            return Ok(());
        }
        let cwd =
            crate::scheduler::tree_of(t, &self.pipeline_of(t)?, &a.context).unwrap_or_default();
        let head = self.git.head(&cwd)?;
        if head != round.head {
            return self.park(
                t,
                ps,
                &format!(
                    "stage {} ({}): {name} was answered for head {} but the branch is at {head}; the answer is stale",
                    key.0, a.context, round.head
                ),
                now_ms,
            );
        }
        let attempt = record_of(t, &key.0, key.1);
        let r = attempt
            .rounds
            .iter_mut()
            .find(|x| x.n == round.n)
            .expect("the round exists");
        let note = note
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        match answer {
            "fix" => {
                r.fix_authorised = true;
                r.fix_note = note;
            }
            "more" => {
                r.fix_authorised = true;
                r.fix_note = note;
                attempt.extra_pass = true;
            }
            _ => r.state = RoundState::Accepted,
        }
        self.save_ticket(t, now_ms)?;
        self.unmark(t, ps, now_ms)
    }

    /// Every command reviewer and check of the attempt that this runner
    /// started and that may still run, killed.
    pub(crate) fn kill_review_commands(&mut self, t: &Ticket, a: &Attempt) {
        let key = (a.stage.clone(), a.n);
        for round in &a.rounds {
            for r in &round.reviewers {
                if r.kind == "command" && r.launched && r.result.is_none() {
                    self.git
                        .kill_check(&reviewer_key(t, &key, round.n, &r.name));
                }
            }
            if a.gate.as_ref().is_some_and(|g| g.exit.is_none()) {
                self.git.kill_check(&checks_key(t, &key, round.n));
            }
        }
    }
}

/// The `(context, head)` an answer to the question `name` is good for;
/// `None` for an answer the runner would ignore and for every answer
/// not bound to a head (`park` among them, which must stay possible at
/// any head). It must match the guards of `review_answer`,
/// `message_answer` and `keep_history`, so that `decide` refuses a
/// moved head only where the runner would park.
pub(crate) fn asked_head(
    t: &Ticket,
    name: &str,
    answer: &str,
    attempt: Option<&(String, u32)>,
) -> Option<(String, String)> {
    let (stage, n) = attempt?;
    let a = find_attempt(t, stage, *n)?;
    let head = match (name, answer) {
        ("review-code" | "review-cap" | RESOLUTION, "fix" | "accept" | "more") => {
            let round = a.rounds.last()?;
            (round.state == RoundState::Findings).then(|| round.head.clone())?
        }
        ("message", "accept" | "rewrite") => {
            let r = a.rewrite.as_ref().filter(|r| !r.stale.is_empty())?;
            a.is_open().then(|| r.after.clone())??
        }
        ("rerun", "keep") => {
            if !matches!(a.state, AttemptState::Failed { .. }) {
                return None;
            }
            a.rewrite.as_ref()?.before.clone()
        }
        _ => return None,
    };
    Some((a.context.clone(), head))
}

/// What a fix pass is given to read and write: the points (the
/// whole round file, or the note's selection of it, with the numbers
/// chosen) and the response file.
struct Files<'a> {
    feedback: Option<&'a Path>,
    response: &'a Path,
    chosen: Option<&'a [u32]>,
}

/// Point numbers as a sentence names them: `1, 3 and 5`.
fn numbers_text(ns: &[u32]) -> String {
    let all: Vec<String> = ns.iter().map(u32::to_string).collect();
    match all.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// What opens a fix prompt, ahead of everything else: the owner's fix
/// note and a send-back note verbatim, the leave to skip points when
/// the note names no number (`may_skip`), the closed points the note
/// sends back, what the selection means, and on a pull request which
/// files a commit may touch. Empty when there is none of these.
fn scope_block(
    fix_note: Option<&str>,
    rework: Option<&str>,
    chosen: Option<&[u32]>,
    pull_request: bool,
    may_skip: bool,
    sent_back: &[FixSkip],
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(note) = fix_note {
        parts.push(format!(
            "{note}\n\nThat is the owner's note on the review's findings, and it is the scope of this fix pass: where anything below disagrees with it, the note wins."
        ));
    }
    if may_skip {
        parts.push(FIX_MAY_SKIP.to_owned());
    }
    if !sent_back.is_empty() {
        let lines: Vec<String> = sent_back
            .iter()
            .map(|s| format!("- {}: {}", s.id, s.text))
            .collect();
        parts.push(format!(
            "The owner sends these back; fix each and answer it `- <id>: fixed <what>`:\n{}",
            lines.join("\n")
        ));
    }
    if let Some(note) = rework {
        parts.push(format!(
            "The user looked at the previous attempt and sent it back: {note}"
        ));
    }
    if let Some(ns) = chosen {
        parts.push(format!(
            "Only points {} are given to you; every other point is out of scope: leave it alone.",
            numbers_text(ns)
        ));
    }
    if pull_request {
        parts.push("This is someone else's branch: change only the files the review read, plus any the fix note names; a commit that touches another file fails the round.".to_owned());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", parts.join("\n\n"))
    }
}

/// A round judged: the round file's text, the points that hold it
/// open, the style points left to the merge and the points that contest
/// the plan (each as its listed line).
struct Aggregated {
    text: String,
    open: u32,
    left: Vec<String>,
    decided: Vec<String>,
}

/// How a point counts towards convergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    /// Wording, naming, comments or layout: holds the early rounds only.
    Style,
    /// Contests the plan's decisions: never open, listed as not done.
    Decided,
    /// Holds the round open.
    Other,
}

/// A point's tag, by its text's case-insensitive prefix.
fn tag_of(text: &str) -> Tag {
    let text = text.trim_start().to_ascii_lowercase();
    if text.starts_with("style:") {
        Tag::Style
    } else if text.starts_with("decided:") {
        Tag::Decided
    } else {
        Tag::Other
    }
}

/// Whether a reviewer's line declares that every point it has left is
/// wording, so the round can close: a note about the round, not a
/// point. The declaration's clause must end at "wording" (or "wording
/// is left") and hold no "not", "except" or "but", and only a closing
/// remark such as "the round can close on it" may follow it, so a real
/// point never hides behind the declaration. A line quoting code names
/// something to change, so it is a point.
fn declares_wording(text: &str) -> bool {
    let text = text.trim();
    let text = match text.get(..6) {
        Some(tag) if tag.eq_ignore_ascii_case("style:") => &text[6..],
        _ => text,
    };
    let text = text.trim().to_ascii_lowercase();
    if text.contains('`') {
        return false;
    }
    let (first, rest) = text.split_once([';', '.', ',', ':']).unwrap_or((&text, ""));
    let words: Vec<&str> = first.split_whitespace().collect();
    let ends_at_wording = words
        .iter()
        .rposition(|w| *w == "wording")
        .is_some_and(|i| {
            words[i + 1..]
                .iter()
                .all(|w| matches!(*w, "is" | "left" | "remains" | "remaining"))
        });
    let declares = ends_at_wording
        && !words.iter().any(|w| matches!(*w, "not" | "except" | "but"))
        && (first.contains("left") || first.contains("remain"))
        && [
            "every point",
            "every remaining point",
            "points left",
            "remaining points",
            "only wording",
            "all wording",
        ]
        .iter()
        .any(|p| first.contains(p));
    let rest = rest.trim_matches(|c: char| c.is_whitespace() || matches!(c, ';' | '.' | ',' | ':'));
    let rest = rest
        .strip_prefix("so ")
        .or_else(|| rest.strip_prefix("and "))
        .unwrap_or(rest);
    // The reviewer may phrase the close however it likes ("on it", "on
    // them", "now"); only an instruction after the declaration keeps the
    // line a point, and an instruction does not talk about closing.
    declares
        && (rest.is_empty()
            || ((rest.starts_with("the round can close") || rest.starts_with("it can close"))
                && !rest.contains("rename")
                && !rest.contains("fix")))
}

/// A point's tag, with an untagged point from the reviewer named
/// `style` counted as style: convergence must not depend on that
/// reviewer remembering the prefix.
fn class_of(reviewer: &str, text: &str) -> Tag {
    match tag_of(text) {
        Tag::Other if reviewer == STYLE_REVIEWER => Tag::Style,
        tag => tag,
    }
}

/// The reviewer a point id names: `r2/style-1` and `a1/r2/style-1` are
/// both `style`'s.
pub(crate) fn reviewer_of(id: &str) -> &str {
    let last = id.rsplit('/').next().unwrap_or(id);
    last.rsplit_once('-').map_or(last, |(name, _)| name)
}

/// The findings of a round gathered into one file: every reviewer's
/// points with its name and a stable id, then the points open coming
/// into the round (`earlier`) that no reviewer withdrew, and apart from
/// them the points the previous fix note left out (`skipped`), which
/// count as neither open nor raised. A point that
/// contests the plan is never open; when every point left is style and
/// the round, counted as `counted`, has reached `style_rounds`, they
/// are left to the merge and the round converges.
fn aggregate(
    t: &Ticket,
    stage: &Stage,
    ctx: &str,
    round: &ReviewRound,
    (earlier, skipped): (&[Listed], &[Listed]),
    counted: u32,
    style_rounds: u32,
) -> Aggregated {
    let no_feedback = no_feedback_of(stage);
    let (points, withdrawn, kept, notes) = collect_points(round, &no_feedback);
    let carried: Vec<&(String, String)> = earlier
        .iter()
        .filter(|(id, _)| !withdrawn.contains(id))
        .collect();
    let (decided, raised): (Vec<_>, Vec<_>) = points
        .into_iter()
        .partition(|(_, _, text)| tag_of(text) == Tag::Decided);
    let classes: Vec<Tag> = raised
        .iter()
        .map(|(_, r, text)| class_of(r, text))
        .chain(
            carried
                .iter()
                .map(|(id, text)| class_of(reviewer_of(id), text)),
        )
        .collect();
    let style = classes.iter().filter(|c| **c == Tag::Style).count();
    let blocking = classes.len() - style;
    let to_merge = blocking == 0 && style > 0 && counted >= style_rounds;
    let raised_lines: Vec<String> = raised
        .iter()
        .map(|(id, r, text)| format!("{id} ({r}): {text}"))
        .collect();
    let carried_lines: Vec<String> = carried
        .iter()
        .map(|(id, text)| carried_line(id, text, &kept))
        .collect();
    let decided_lines: Vec<String> = decided
        .iter()
        .map(|(id, r, text)| format!("{id} ({r}): {text}"))
        .collect();
    let (open, left) = if to_merge {
        (
            0,
            raised_lines.iter().chain(&carried_lines).cloned().collect(),
        )
    } else {
        (classes.len(), Vec::new())
    };
    let note_lines: Vec<String> = notes
        .iter()
        .map(|(r, text)| format!("{r}: {text}"))
        .collect();
    let skips: Vec<String> = skipped.iter().map(|(i, x)| format!("{i}: {x}")).collect();
    let mut out = String::new();
    let _ = writeln!(out, "# Review round {} — {} ({ctx})\n", round.n, stage.name);
    let branch = t
        .lanes
        .iter()
        .find(|l| l.name == ctx)
        .map(|l| l.branch.clone())
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "Branch {branch} at {}, over {}.\n",
        round.head, round.base
    );
    if open == 0 && left.is_empty() && decided_lines.is_empty() && skips.is_empty() {
        let _ = writeln!(out, "{no_feedback}");
    } else {
        if open == 0 {
            let _ = writeln!(out, "No open point.");
        } else {
            section(&mut out, "Points", None, &raised_lines);
            section(
                &mut out,
                "Still open from earlier rounds",
                None,
                &carried_lines,
            );
        }
        section(&mut out, LEFT_HEADING, None, &left);
        section(
            &mut out,
            DECIDED_HEADING,
            Some(
                "These contest the plan's decisions; they are out of scope for this review and not for the fix pass.",
            ),
            &decided_lines,
        );
        section(&mut out, SKIPPED_HEADING, Some(SKIPPED_INTRO), &skips);
    }
    closing_sections(&mut out, round, &note_lines);
    Aggregated {
        text: out,
        open: u32::try_from(open).unwrap_or(u32::MAX),
        left,
        decided: decided_lines,
    }
}

/// A round file's sections that are not points, written whatever the
/// round found: the reviewers' report on the owner's notes and what
/// they said of the round.
fn closing_sections(out: &mut String, round: &ReviewRound, note_lines: &[String]) {
    section(
        out,
        OWNER_NOTES_HEADING,
        Some(OWNER_NOTES_INTRO),
        &owner_report(round),
    );
    section(
        out,
        NOTES_HEADING,
        Some("Not points: what a reviewer said of the round."),
        note_lines,
    );
}

/// A point as an id and its text.
type Listed = (String, String);

/// A section of a round file, written only when it lists something.
fn section(out: &mut String, title: &str, intro: Option<&str>, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
    let _ = writeln!(out, "## {title}\n");
    if let Some(intro) = intro {
        let _ = writeln!(out, "{intro}\n");
    }
    for line in lines {
        let _ = writeln!(out, "- {line}");
    }
}

/// A point still open from an earlier round, with who kept it and why.
fn carried_line(id: &str, text: &str, kept: &[(String, String, String)]) -> String {
    let why: Vec<String> = kept
        .iter()
        .filter(|(k, _, _)| k == id)
        .map(|(_, r, w)| {
            if w.is_empty() {
                r.clone()
            } else {
                format!("{r}: {w}")
            }
        })
        .collect();
    if why.is_empty() {
        format!("{id}: {text}")
    } else {
        format!("{id}: {text} (kept by {})", why.join("; "))
    }
}

/// Each reviewer's points (id, reviewer, text), the ids withdrawn,
/// the ids kept with who kept them and why, and each reviewer's notes
/// (reviewer, text): lines declaring that every point left is wording.
type Points = (
    Vec<(String, String, String)>,
    Vec<String>,
    Vec<(String, String, String)>,
    Vec<(String, String)>,
);

fn collect_points(round: &ReviewRound, no_feedback: &str) -> Points {
    let mut points: Vec<(String, String, String)> = Vec::new();
    let mut withdrawn: Vec<String> = Vec::new();
    let mut kept: Vec<(String, String, String)> = Vec::new();
    let mut notes: Vec<(String, String)> = Vec::new();
    for r in &round.reviewers {
        if r.result != Some(ReviewerResult::Findings) {
            continue;
        }
        let text = without_owner_notes(&std::fs::read_to_string(&r.feedback).unwrap_or_default());
        if text.trim() == no_feedback {
            continue;
        }
        let mut k = 0;
        let mut listed = false;
        // The file's text without its declarations, for a file that
        // lists nothing: a declaration must not swallow the prose
        // beside it.
        let mut prose = String::new();
        for raw in text.lines() {
            let line = raw.trim();
            let said = point_text(line).unwrap_or_else(|| line.to_owned());
            if declares_wording(&said) {
                notes.push((r.name.clone(), said));
                continue;
            }
            prose.push_str(raw);
            prose.push('\n');
            // Reviewers write their lines as list items as often as
            // not; a bulleted `withdraw` or `keep` is the same ruling.
            let ruling = line
                .strip_prefix("- ")
                .or_else(|| line.strip_prefix("* "))
                .map_or(line, str::trim);
            if let Some(id) = ruling.strip_prefix("withdraw ") {
                withdrawn.push(id.trim().to_owned());
                listed = true;
            } else if let Some(rest) = ruling.strip_prefix("keep ") {
                let (id, why) = rest.split_once(':').unwrap_or((rest, ""));
                kept.push((id.trim().to_owned(), r.name.clone(), why.trim().to_owned()));
                listed = true;
            } else if let Some(point) = point_text(line) {
                k += 1;
                points.push((
                    format!("r{}/{}-{k}", round.n, r.name),
                    r.name.clone(),
                    point,
                ));
                listed = true;
            }
        }
        if !listed && !prose.trim().is_empty() {
            points.push((
                format!("r{}/{}-1", round.n, r.name),
                r.name.clone(),
                prose.trim().replace('\n', " "),
            ));
        }
    }
    (points, withdrawn, kept, notes)
}

/// A reviewer's feedback without its owner's-notes section: what is
/// read for points and for the no-findings sentinel. The section runs
/// to the next heading.
fn without_owner_notes(text: &str) -> String {
    let mut inside = false;
    let mut out = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            inside = is_owner_heading(t);
        }
        if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Every reviewer's owner's-notes lines for the round file, each
/// written `<id> (<reviewer>): <status>: <text>` whatever tag the
/// reviewer gave it, so two reviewers' `N1` stay apart. A reviewer with
/// no findings may still report on the notes.
fn owner_report(round: &ReviewRound) -> Vec<String> {
    round
        .reviewers
        .iter()
        .filter(|r| {
            matches!(
                r.result,
                Some(ReviewerResult::Findings | ReviewerResult::Clean)
            )
        })
        .flat_map(|r| {
            let text = std::fs::read_to_string(&r.feedback).unwrap_or_default();
            owner_section_items(&text)
                .into_iter()
                .map(|item| {
                    let n = parse_note_line(&item);
                    let id = if n.id.is_empty() { "?" } else { &n.id };
                    match n.status {
                        Some(status) => format!("{id} ({}): {}: {}", r.name, status.word(), n.text),
                        None => format!("{id} ({}): {}", r.name, n.text),
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// What the previous round left open: its points the implementer
/// disputed (or did not answer).
fn carried_points(previous: Option<&ReviewRound>) -> Vec<(String, String)> {
    points_answered(previous, Answer::Open)
}

/// What the previous round's fix note left out: closed, listed apart.
fn skipped_points(previous: Option<&ReviewRound>) -> Vec<(String, String)> {
    points_answered(previous, Answer::Skipped)
}

/// The previous round's points answered `want`.
fn points_answered(previous: Option<&ReviewRound>, want: Answer) -> Vec<(String, String)> {
    previous
        .map(answered_points)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, _, answer)| *answer == want)
        .map(|(id, text, _)| (id, text))
        .collect()
}

/// How a round's fix pass left one of its open points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// The response answers it as fixed.
    Fixed,
    /// Closed by the owner's fix note: a numbered selection kept it
    /// from the fix pass, or, under a note that names no number, the
    /// fixer answered it `skipped` with a reason (`fixer_skip`).
    Skipped,
    /// Disputed, unanswered, or no fix pass yet.
    Open,
}

/// The point numbers the round's fix note selects of `points`; `None`
/// when it selects all of them. The fixer's file and the skipped marks
/// both read it, so they cannot disagree.
fn chosen_points(round: &ReviewRound, points: &[Numbered]) -> Option<Vec<u32>> {
    let count = u32::try_from(points.len()).unwrap_or(u32::MAX);
    match round.fix_note.as_deref().map(|n| scope::selected(n, count)) {
        Some(scope::Selection::Selected(ns)) => Some(ns),
        _ => None,
    }
}

/// How the fix pass reads `note` over a round of `count` open points,
/// said in one line: the points it selects, or that every point
/// passes; then any numbers beyond the count; then, on a pull request,
/// the file-shaped words the note names, which the file check reads
/// only after the fix commit exists.
#[must_use]
pub fn fix_line(note: &str, count: u32, pull_request: bool) -> String {
    let mut line = match scope::selected(note, count) {
        scope::Selection::Selected(ns) if ns.len() == 1 => {
            format!("fix note selects point {} of {count}", ns[0])
        }
        scope::Selection::Selected(ns) => {
            format!(
                "fix note selects points {} of {count}",
                runs(&ns).join(", ")
            )
        }
        scope::Selection::Whole if count == 1 => {
            "fix note names no clear selection: the only point passed".to_owned()
        }
        scope::Selection::Whole => {
            format!("fix note names no clear selection: all {count} points passed")
        }
    };
    let past = scope::beyond(note, count);
    if !past.is_empty() {
        let rs = runs(&past);
        let verb = if past.len() == 1 { "is" } else { "are" };
        let _ = write!(line, "; {} {verb} beyond the count", and_list(&rs));
    }
    if pull_request {
        let files = scope::named_files(note);
        if !files.is_empty() {
            const SHOWN: usize = 5;
            let mut names = files.iter().take(SHOWN).cloned().collect::<Vec<_>>();
            if files.len() > SHOWN {
                names.push(format!("{} more", files.len() - SHOWN));
            }
            let _ = write!(line, "; names {}, checked after the fix", and_list(&names));
        }
    }
    line
}

/// Ascending numbers as runs: three or more consecutive ones as `a-b`,
/// so a note naming `1-500` stays short.
fn runs(ns: &[u32]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < ns.len() {
        let mut j = i;
        while j + 1 < ns.len() && ns[j + 1] == ns[j] + 1 {
            j += 1;
        }
        if j - i >= 2 {
            out.push(format!("{}-{}", ns[i], ns[j]));
        } else {
            out.extend(ns[i..=j].iter().map(u32::to_string));
        }
        i = j + 1;
    }
    out
}

/// `a`, `a and b`, `a, b and c`.
fn and_list(items: &[String]) -> String {
    match items.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// For a decision whose `fix` or `more` note scopes a fix pass: the
/// trimmed note, whether the runner has acted on the answer, and when it
/// was given. `None` for any other decision.
fn scopes_fix(d: &crate::ticket::Decision) -> Option<(&str, bool, u64)> {
    let crate::ticket::DecisionState::Answered {
        answer,
        note,
        at_ms,
        acted,
        ..
    } = &d.state
    else {
        return None;
    };
    if !matches!(d.name.as_str(), "review-code" | "review-cap" | RESOLUTION)
        || !matches!(answer.as_str(), "fix" | "more")
    {
        return None;
    }
    let note = note.as_deref().map(str::trim).filter(|n| !n.is_empty())?;
    Some((note, *acted, *at_ms))
}

/// The line `fix_line` says for an answered decision's note, read over
/// the round it scopes; `None` for any other decision. A decision
/// names its attempt but no round, so an unacted answer reads the
/// attempt's last round while it waits, and an acted one the round that
/// was last when it was given, only if the note reached that round: an
/// answer the runner ignored or found stale put no note anywhere.
#[must_use]
pub fn answered_fix(t: &Ticket, d: &crate::ticket::Decision) -> Option<String> {
    let (note, acted, at_ms) = scopes_fix(d)?;
    let (stage, n) = d.attempt.as_ref()?;
    let a = find_attempt(t, stage, *n)?;
    let round = if acted {
        a.rounds
            .iter()
            .rev()
            .find(|r| r.started_ms <= at_ms)
            .filter(|r| r.fix_note.as_deref() == Some(note))?
    } else {
        a.rounds
            .last()
            .filter(|r| r.state == RoundState::Findings)?
    };
    (round.open_points > 0).then(|| fix_line(note, round.open_points, t.source.is_pull_request()))
}

/// A round's fix note and the line `fix_line` says for it: the note the
/// round took, or, for the attempt's last round while it waits, the
/// note of an answer the runner has not acted on yet.
#[must_use]
pub fn round_fix(t: &Ticket, a: &Attempt, round: &ReviewRound) -> Option<(String, String)> {
    if round.open_points == 0 {
        return None;
    }
    let note = if let Some(n) = &round.fix_note {
        n.clone()
    } else {
        let last = a.rounds.last().is_some_and(|r| r.n == round.n);
        if !last || round.state != RoundState::Findings {
            return None;
        }
        t.decisions
            .iter()
            .filter(|d| d.attempt.as_ref() == Some(&(a.stage.clone(), a.n)))
            .filter_map(scopes_fix)
            .find(|(_, acted, _)| !acted)?
            .0
            .to_owned()
    };
    let line = fix_line(&note, round.open_points, t.source.is_pull_request());
    Some((note, line))
}

/// A gathered round's open points, each with how its fix pass left it.
/// A point is skipped when it is not answered fixed and either the
/// round's fix note, read again over the round's numbered points,
/// selected others, or the fixer skipped it under a note that names no
/// number (`fixer_skip`). Empty for a round with no feedback.
fn answered_points(round: &ReviewRound) -> Vec<(String, String, Answer)> {
    let Some(feedback) = &round.feedback else {
        return Vec::new();
    };
    let answered = round
        .response
        .as_ref()
        .map(|r| std::fs::read_to_string(r).unwrap_or_default())
        .unwrap_or_default();
    let points = numbered_points(&std::fs::read_to_string(feedback).unwrap_or_default());
    let chosen = chosen_points(round, &points);
    points
        .into_iter()
        .map(|p| {
            let answer = if claims_fixed(&answered, &p.id) {
                Answer::Fixed
            } else if chosen.as_ref().is_some_and(|ns| !ns.contains(&p.n))
                || fixer_skip(round, &answered, &p.id).is_some()
            {
                Answer::Skipped
            } else {
                Answer::Open
            };
            (p.id, p.text, answer)
        })
        .collect()
}

/// Whether a round's fixer may skip points: the owner's fix note names
/// no number at all (`scope::names_no_number`), so it leaves points out
/// in words Dispatch cannot read as a selection. A note naming a number
/// selects, or is in doubt, and a fixer under it skips nothing. The
/// fixer's prompt and the reader of its answers both ask this, so they
/// cannot disagree.
fn takes_skips(round: &ReviewRound) -> bool {
    round
        .fix_note
        .as_deref()
        .is_some_and(scope::names_no_number)
}

/// The reason the fixer gave for skipping point `id` in `response`,
/// when the skip counts: the round takes skips, its fix pass finished
/// (`head_after`) and did not fail at the file check. A pass that
/// failed closes nothing.
fn fixer_skip(round: &ReviewRound, response: &str, id: &str) -> Option<String> {
    if !takes_skips(round) || round.head_after.is_none() || round.failed_at_scope() {
        return None;
    }
    response.lines().find_map(|l| skip_reason(l, id))
}

/// The reason on a response line `- <id>: skipped <reason>`: what
/// follows `skipped` (a whole word) and any `:`, `-`, dash or `,`. `None`
/// for a line about another point, or with no letter or digit left,
/// since a skip with no reason leaves the point open.
fn skip_reason(line: &str, id: &str) -> Option<String> {
    let l = line.trim().trim_start_matches("- ");
    let rest = l.strip_prefix(id)?.trim_start_matches(':').trim();
    let after = rest.strip_prefix("skipped")?;
    if after.starts_with(char::is_alphanumeric) {
        return None;
    }
    let reason = after
        .trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '-' | ',' | '\u{2013}' | '\u{2014}')
        })
        .trim();
    reason
        .chars()
        .any(char::is_alphanumeric)
        .then(|| reason.to_owned())
}

/// A point a fix note closed: the fixer skipped it, with its reason, or
/// a numbered selection left it out, with an empty one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FixSkip {
    pub id: String,
    pub text: String,
    pub reason: String,
}

/// The numbered points of a round the fixer skipped and did not also
/// answer `fixed`, as `answered_points` reads them.
fn round_skips(round: &ReviewRound) -> Vec<FixSkip> {
    if !takes_skips(round) {
        return Vec::new();
    }
    let Some(feedback) = &round.feedback else {
        return Vec::new();
    };
    let response = read_or_empty(round.response.as_deref());
    numbered_points(&std::fs::read_to_string(feedback).unwrap_or_default())
        .into_iter()
        .filter(|p| !claims_fixed(&response, &p.id))
        .filter_map(|p| {
            fixer_skip(round, &response, &p.id).map(|reason| FixSkip {
                id: p.id,
                text: p.text,
                reason,
            })
        })
        .collect()
}

/// A round's skips for `dispatch show`: `<id>: <reason>` each.
#[must_use]
pub fn skipped_lines(round: &ReviewRound) -> Vec<String> {
    round_skips(round)
        .into_iter()
        .map(|s| format!("{}: {}", s.id, s.reason))
        .collect()
}

/// A file's text, or empty when there is none or it cannot be read.
fn read_or_empty(path: Option<&Path>) -> String {
    path.map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .unwrap_or_default()
}

/// The points the fixer skipped in attempt `a` before round `before`,
/// and in the attempts it carries, their ids qualified: a skip the
/// next attempt closed is still the owner's to see. Rounds are walked
/// in order, and a point a later round's note sends back, or its
/// response answers `fixed`, is dropped before that round's own are
/// added.
pub(crate) fn skips_of(t: &Ticket, a: &Attempt, before: u32) -> Vec<FixSkip> {
    closed_of(t, a, before, false)
}

/// `skips_of`, and with `numbered` also the points of `a`'s own
/// earlier rounds a numbered selection left out (with no reason).
fn closed_of(t: &Ticket, a: &Attempt, before: u32, numbered: bool) -> Vec<FixSkip> {
    let mut out: Vec<FixSkip> = a
        .carried_from
        .as_ref()
        .and_then(|(stage, m)| find_attempt(t, stage, *m).map(|src| (src, *m)))
        .map(|(src, m)| {
            skips_of(t, src, u32::MAX)
                .into_iter()
                .map(|s| FixSkip {
                    id: qualify(m, &s.id),
                    ..s
                })
                .collect()
        })
        .unwrap_or_default();
    for r in a.rounds.iter().filter(|r| r.n < before) {
        let response = read_or_empty(r.response.as_deref());
        out.retain(|s| !claims_fixed(&response, &s.id) && !asked_back(r, &s.id));
        let left_out = numbered
            .then(|| answered_points(r))
            .into_iter()
            .flatten()
            .filter(|(_, _, answer)| *answer == Answer::Skipped)
            .map(|(id, text, _)| FixSkip {
                id,
                text,
                reason: String::new(),
            });
        // The fixer's own entry comes first, so its reason is kept.
        for s in round_skips(r).into_iter().chain(left_out) {
            if !out.iter().any(|o| o.id == s.id) {
                out.push(s);
            }
        }
    }
    out
}

/// Whether the round's fix note sends the closed point `id` back.
fn asked_back(round: &ReviewRound, id: &str) -> bool {
    round
        .fix_note
        .as_deref()
        .is_some_and(|note| scope::sends_back(note, id))
}

/// The fixer's earlier skips the round's fix note sends back: open
/// again, and the round's fixer is handed them.
fn reopened(t: &Ticket, a: &Attempt, round: &ReviewRound) -> Vec<FixSkip> {
    skips_of(t, a, round.n)
        .into_iter()
        .filter(|s| asked_back(round, &s.id))
        .collect()
}

/// The round's reopened points, each with how its fix pass left it. Only
/// `fixed` settles one: the note asked for it, so a skip does not.
fn answered_reopened(
    t: &Ticket,
    a: &Attempt,
    round: &ReviewRound,
) -> Vec<(String, String, Answer)> {
    let response = read_or_empty(round.response.as_deref());
    reopened(t, a, round)
        .into_iter()
        .map(|s| {
            let answer = if claims_fixed(&response, &s.id) {
                Answer::Fixed
            } else {
                Answer::Open
            };
            (s.id, s.text, answer)
        })
        .collect()
}

/// What a round's reviewers are told is closed by the owner's fix
/// notes: the fixer's skips so far (`skips_of`) and the points of the
/// attempt's earlier rounds a numbered selection left out. `None` for
/// round 1: a carried attempt's round 1 hears of settled points through
/// the carry text.
fn closed_text(t: &Ticket, a: &Attempt, round: &ReviewRound) -> Option<String> {
    if round.n <= 1 {
        return None;
    }
    let closed: Vec<String> = closed_of(t, a, round.n, true)
        .into_iter()
        .map(|s| format!("- {}: {}", s.id, s.text))
        .collect();
    (!closed.is_empty()).then(|| format!("{REVIEW_CLOSED}\n{}", closed.join("\n")))
}

/// The fixer's skips for a question, after its numbered points: each
/// with its reason, at most `LISTED_POINTS`, then how to send one back:
/// in the note of `answer` when the question offers a fix, else that
/// this question cannot. Empty when there are none.
pub(crate) fn skipped_listing(skips: &[FixSkip], answer: Option<&str>) -> String {
    let Some(first) = skips.first() else {
        return String::new();
    };
    let mut out = skipped_rows(skips);
    match answer {
        Some(answer) => {
            let _ = write!(
                out,
                "\n\nTo send one back, ask for it by id in the note (naming it is not enough): {answer} --note \"also fix {}\".",
                first.id
            );
        }
        None => {
            let _ = write!(
                out,
                "\n\n`check` and `rerun` do not send one back; ask for it by id (\"also fix {}\") in the note of a later `fix` or `more`, if a review question comes.",
                first.id
            );
        }
    }
    out
}

/// The fixer's skips for a human gate after a finished review: the
/// points, a line about those carried from an earlier review (a rerun
/// may have had one fixed, which no round answered), then what `back`
/// says of sending one back. Empty when there are none.
pub(crate) fn gate_skipped_listing(skips: &[FixSkip], back: &SendBack) -> String {
    if skips.is_empty() {
        return String::new();
    }
    let mut out = skipped_rows(skips);
    if skips.iter().any(|s| unqualified(&s.id).is_some()) {
        out.push_str(
            "\nA point whose id starts with `a<number>/` was skipped in an earlier review, and may have been fixed since by what a rerun asked for.",
        );
    }
    out.push_str("\n\n");
    match back {
        SendBack::Reviewed(target) => {
            let _ = write!(
                out,
                "`rerun` with a note sends one back, to `{target}`, and code review runs again after it. The note must say the point in words (\"also fix <what the point says>\"): that agent is given the note, not the review's points, so an id alone tells it nothing."
            );
        }
        SendBack::NoReview => out.push_str(
            "Sending one back is not offered here: `rerun` does not go to an agent whose work a code review reads again.",
        ),
        SendBack::NoRerun => out.push_str("Sending one back is not offered here."),
    }
    out
}

/// The heading over the fixer's skips and each with its reason, at most
/// `LISTED_POINTS`.
fn skipped_rows(skips: &[FixSkip]) -> String {
    let cut = |s: &str| {
        let head: String = s.chars().take(100).collect();
        if s.chars().count() > 100 {
            format!("{head}…")
        } else {
            head
        }
    };
    let mut out =
        String::from("\n\nSkipped by the fixer under the fix note (closed, not numbered):");
    for s in skips.iter().take(LISTED_POINTS) {
        let _ = write!(
            out,
            "\n{}: {}\n  because: {}",
            s.id,
            cut(&s.text),
            cut(&s.reason)
        );
    }
    if skips.len() > LISTED_POINTS {
        let _ = write!(
            out,
            "\nand {} more in `dispatch show`",
            skips.len() - LISTED_POINTS
        );
    }
    out
}

/// What a `rerun` question about a review attempt adds: every skip of
/// it and of the attempts it carries. Empty for any other attempt.
pub(crate) fn rerun_skips(t: &Ticket, stage: &str, n: u32) -> String {
    find_attempt(t, stage, n)
        .filter(|a| a.kind == AttemptKind::Review)
        .map(|a| skipped_listing(&skips_of(t, a, u32::MAX), None))
        .unwrap_or_default()
}

/// Whether a response answers point `id` as fixed.
fn claims_fixed(response: &str, id: &str) -> bool {
    response.lines().any(|l| {
        let l = l.trim().trim_start_matches("- ");
        l.starts_with(id)
            && l[id.len()..]
                .trim_start_matches(':')
                .trim()
                .starts_with("fixed")
    })
}

/// The point ids and texts an aggregated feedback file holds open:
/// every section before the points left to the merge, those found but
/// not done, and the reviewers' notes.
pub(crate) fn open_points_of(text: &str) -> Vec<(String, String)> {
    numbered_points(text)
        .into_iter()
        .map(|p| (p.id, p.text))
        .collect()
}

/// One open point of a round file with the number the owner names it
/// by: its place among the open points, from 1, raised then carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Numbered {
    pub n: u32,
    pub id: String,
    pub text: String,
    /// The point's whole line, without its list marker.
    pub line: String,
}

/// The open points of a round file, numbered in the order its Points
/// and Still open sections list them; the scan stops at the first
/// section that holds nothing open.
pub(crate) fn numbered_points(text: &str) -> Vec<Numbered> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if [
            LEFT_HEADING,
            DECIDED_HEADING,
            SKIPPED_HEADING,
            OWNER_NOTES_HEADING,
            NOTES_HEADING,
        ]
        .iter()
        .any(|h| line == format!("## {h}"))
        {
            break;
        }
        if let Some((id, text)) = listed_point(line) {
            out.push(Numbered {
                n: u32::try_from(out.len() + 1).unwrap_or(u32::MAX),
                id,
                text,
                line: line.trim_start_matches("- ").to_owned(),
            });
        }
    }
    out
}

/// The numbered open points of the round file at `path`, for a
/// question: one line each, at most `LISTED_POINTS`, then the way a
/// fix note limits the pass, in the note of `answer`, the answer the
/// question offers for a fix pass. Empty when the file lists none.
fn numbered_listing(path: &Path, answer: &str) -> String {
    let points = numbered_points(&std::fs::read_to_string(path).unwrap_or_default());
    if points.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\nOpen points, by number:");
    for p in points.iter().take(LISTED_POINTS) {
        let text: String = p.text.chars().take(100).collect();
        let more = if p.text.chars().count() > 100 {
            "…"
        } else {
            ""
        };
        let _ = write!(
            out,
            "\n{} {} ({}): {text}{more}",
            p.n,
            p.id,
            reviewer_of(&p.id)
        );
    }
    if points.len() > LISTED_POINTS {
        let _ = write!(
            out,
            "\nand {} more in feedback.md",
            points.len() - LISTED_POINTS
        );
    }
    let _ = write!(
        out,
        "\n\n{answer} --note \"take points 1 and 3; skip the rest\" limits the pass; the note is the fixer's scope."
    );
    out
}

/// What a try gate's question adds from a code review's summary at
/// `path`: the owner's-notes points reported `not done`, then, apart,
/// those `not checked` with the reviewer's reason. Each list at most
/// `LISTED_POINTS`, then the file; a list with nothing is left out. Not
/// a gate: the answers stay as they are.
pub(crate) fn owner_notes_listing(path: &Path) -> String {
    let lines = note_lines(&std::fs::read_to_string(path).unwrap_or_default());
    let mut out = String::new();
    for (status, title) in [
        (NoteStatus::NotDone, "Owner's notes not done:"),
        (NoteStatus::NotChecked, "Owner's notes not checked:"),
    ] {
        let of: Vec<&NoteLine> = lines.iter().filter(|n| n.status == status).collect();
        if of.is_empty() {
            continue;
        }
        let _ = write!(out, "\n\n{title}");
        for n in of.iter().take(LISTED_POINTS) {
            let _ = write!(out, "\n{}", n.line);
        }
        if of.len() > LISTED_POINTS {
            let _ = write!(
                out,
                "\nand {} more in {}",
                of.len() - LISTED_POINTS,
                path.display()
            );
        }
    }
    out
}

/// What a plan review's `finalize` question adds when its run carried
/// the owner's notes, from the last round the reviewer wrote beside the
/// reviewed `copy` (an owner's objection is not one): its `not done`
/// and `not checked` points, saying so when the planner answered that
/// round afterwards, or that the round carries no report. Empty when
/// every point it reports is done.
pub(crate) fn plan_notes_report(copy: &Path) -> String {
    let last = crate::report::plan_round_numbers(copy)
        .into_iter()
        .rev()
        .map(|n| (n, crate::report::round_file(copy, n)))
        .map(|(n, file)| (n, std::fs::read_to_string(&file).unwrap_or_default(), file))
        .find(|(_, text, _)| !text.trim_start().starts_with(crate::OWNER_ROUND_HEADING));
    let Some((n, text, file)) = last else {
        return format!(
            "\n\nOwner's notes: no review round was written, so nothing shows the plan was checked against them: {}",
            copy.display()
        );
    };
    if note_lines(&text).is_empty() {
        return format!(
            "\n\nOwner's notes: the last review round carries no report (`## {OWNER_NOTES_HEADING}`), so nothing shows the plan was checked against them: {}",
            file.display()
        );
    }
    let listing = owner_notes_listing(&file);
    let response = crate::report::response_file(copy, n);
    if listing.is_empty() || !response.is_file() {
        return listing;
    }
    format!(
        "\n\nThese are as review round {n} found them; the planner answered afterwards ({}), so the copy may differ.{listing}",
        response.display()
    )
}

/// Every point id and text an aggregated feedback file lists, in any
/// section.
fn listed_points_of(text: &str) -> Vec<(String, String)> {
    text.lines().filter_map(listed_point).collect()
}

/// The points one section of an aggregated feedback file lists, as
/// their id and their whole line.
pub(crate) fn section_points(text: &str, title: &str) -> Vec<(String, String)> {
    let heading = format!("## {title}");
    let mut inside = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("## ") {
            inside = line == heading;
        } else if inside && let Some((id, _)) = listed_point(line) {
            out.push((id, line.trim_start_matches("- ").to_owned()));
        }
    }
    out
}

/// One listed point of an aggregated feedback file: `- <id>: text` or
/// `- <id> (reviewer): text`.
fn listed_point(line: &str) -> Option<(String, String)> {
    let rest = line.trim().strip_prefix("- ")?;
    let (id, text) = rest.split_once(':')?;
    let id = id.split(" (").next().unwrap_or(id).trim();
    is_point_id(id).then(|| (id.to_owned(), text.trim().to_owned()))
}

/// A point id: `r<round>/<reviewer>-<k>`, or one carried from an
/// earlier attempt, `a<n>/r<round>/<reviewer>-<k>`.
fn is_point_id(id: &str) -> bool {
    let rest = unqualified(id).unwrap_or(id);
    rest.strip_prefix('r')
        .and_then(|r| r.split_once('/'))
        .is_some_and(|(n, name)| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && !name.is_empty()
        })
}

/// An id's rest after its `a<n>/` qualifier, when it has one.
pub(crate) fn unqualified(id: &str) -> Option<&str> {
    let (q, rest) = id.split_once('/')?;
    let n = q.strip_prefix('a')?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(rest)
}

/// A point id as a later attempt names it: qualified with the attempt
/// it was raised in, since ids are unique only within an attempt. An id
/// carried twice keeps its first qualifier.
fn qualify(n: u32, id: &str) -> String {
    if unqualified(id).is_some() {
        id.to_owned()
    } else {
        format!("a{n}/{id}")
    }
}

/// What a new attempt of a code review continues: an earlier attempt of
/// the same stage and context whose rounds read the branch.
struct Carry {
    from: (String, u32),
    /// The last round of that attempt with gathered findings.
    through: u32,
    /// The base and head that round read.
    base: String,
    head: String,
    /// The points it left open, and those settled before, qualified.
    open: Vec<(String, String)>,
    settled: Vec<(String, String)>,
}

/// The attempt a new attempt `n` of a review in `ctx` carries: the
/// latest earlier one if any round of it gathered findings, otherwise
/// whatever that one carried, so a chain of failures points at the
/// attempt that holds the state.
fn carry_source(t: &Ticket, stage: &str, ctx: &str, n: u32) -> Option<(String, u32)> {
    let prev = previous_review(t, stage, ctx, n)?;
    if prev.rounds.iter().any(|r| r.feedback.is_some()) {
        Some((stage.to_owned(), prev.n))
    } else {
        prev.carried_from.clone()
    }
}

/// The review attempt of `stage` in `ctx` just before attempt `n`.
fn previous_review<'t>(t: &'t Ticket, stage: &str, ctx: &str, n: u32) -> Option<&'t Attempt> {
    t.attempts
        .iter()
        .filter(|a| {
            a.stage == stage && a.context == ctx && a.n < n && a.kind == AttemptKind::Review
        })
        .max_by_key(|a| a.n)
}

/// The note the attempt just before `n` was given and no fixer was:
/// it failed before its first fix pass. Only that attempt is looked at,
/// so a note a fixer spent is never given again.
fn unspent_note(t: &Ticket, stage: &str, ctx: &str, n: u32) -> Option<String> {
    let prev = previous_review(t, stage, ctx, n)?;
    if prev.rounds.iter().any(|r| r.response.is_some()) {
        return None;
    }
    prev.rework.clone()
}

/// A note that asks for the whole branch to be reviewed again.
fn starts_over(note: &str) -> bool {
    note.to_lowercase().contains("start over")
}

/// What attempt `a` carries, rebuilt from the carried attempt's round
/// files and records alone, so a restart reads the same.
fn carry_of(t: &Ticket, a: &Attempt, no_feedback: &str) -> Option<Carry> {
    let (stage, m) = a.carried_from.clone()?;
    let src = find_attempt(t, &stage, m)?;
    let last = src.rounds.iter().rev().find(|r| r.feedback.is_some())?;
    // A round after the last gathered one (the one that failed) may
    // still have withdrawn points.
    let withdrawn: Vec<String> = src
        .rounds
        .iter()
        .filter(|r| r.n > last.n)
        .flat_map(|r| collect_points(r, no_feedback).1)
        .collect();
    // A fix the attempt answered but no later round read is not
    // settled: the attempt may have failed on exactly that fix. Such a
    // point stays open, marked for its fix to be checked.
    // A point the fix note left out is closed, not carried.
    let open: Vec<(String, String)> = answered_points(last)
        .into_iter()
        .chain(answered_reopened(t, src, last))
        .filter(|(id, _, answer)| !withdrawn.contains(id) && *answer != Answer::Skipped)
        .map(|(id, text, answer)| {
            let text = if answer == Answer::Fixed {
                format!("{text} {UNCHECKED_FIX}")
            } else {
                text
            };
            (qualify(m, &id), text)
        })
        .collect();
    let mut settled = Vec::new();
    if let Some(before) = carry_of(t, src, no_feedback) {
        settled.extend(before.settled);
        settled.extend(before.open);
    }
    for path in src.rounds.iter().filter_map(|r| r.feedback.as_ref()) {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        settled.extend(
            listed_points_of(&text)
                .into_iter()
                .map(|(id, text)| (qualify(m, &id), text)),
        );
    }
    let mut seen: std::collections::BTreeSet<String> =
        open.iter().map(|(id, _)| id.clone()).collect();
    settled.retain(|(id, _)| seen.insert(id.clone()));
    Some(Carry {
        from: (stage, m),
        through: last.n,
        base: last.base.clone(),
        head: last.head.clone(),
        open,
        settled,
    })
}

/// The carried attempt's state, told to round 1's reviewers: self-
/// contained, since the old round files name the points without their
/// qualifier.
fn carried_text(c: &Carry, round: &ReviewRound) -> String {
    let list = |points: &[(String, String)]| {
        if points.is_empty() {
            "None.".to_owned()
        } else {
            points
                .iter()
                .map(|(id, text)| format!("- {id}: {text}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
    };
    let mut vars = Vars::default();
    vars.set("carried_n", c.from.1.to_string())
        .set("old_head", c.head.clone())
        .set("head", round.head.clone())
        .set("through", c.through.to_string())
        .set("settled", list(&c.settled))
        .set("open", list(&c.open));
    let range = if c.base == round.base {
        format!("git diff {} {}", c.head, round.head)
    } else {
        format!(
            "git range-diff {}..{} {}..{}, the branch was rebased since",
            c.base, c.head, round.base, round.head
        )
    };
    vars.set("range", range);
    let scope = if c.head == round.head {
        REVIEW_CARRIED_STILL.to_owned()
    } else {
        vars.render(REVIEW_CARRIED_RANGE)
    };
    vars.set("scope", scope);
    vars.render(REVIEW_CARRIED)
}

/// The lane's last bring-up, when this round is the first review of the
/// rebase it made: the branch had commits, the round reads the new
/// base, and no round with findings of this stage and context has read
/// that base before.
fn rebase_to_check<'t>(
    t: &'t Ticket,
    a: &Attempt,
    round: &ReviewRound,
    lane: Option<&str>,
) -> Option<&'t Refreshed> {
    let moved = t
        .lanes
        .iter()
        .find(|l| Some(l.name.as_str()) == lane)?
        .refreshed
        .as_ref()?;
    if !moved.commits || moved.to != round.base {
        return None;
    }
    let read_before = t
        .attempts
        .iter()
        .filter(|x| x.stage == a.stage && x.context == a.context && x.n <= a.n)
        .flat_map(|x| x.rounds.iter().map(move |r| (x.n, r)))
        .any(|(n, r)| !(n == a.n && r.n == round.n) && r.feedback.is_some() && r.base == moved.to);
    (!read_before).then_some(moved)
}

/// The rebase check, with the rebaser's notes when there are some.
fn rebased_text(moved: &Refreshed) -> String {
    let mut vars = Vars::default();
    vars.set("from", moved.from.clone())
        .set("to", moved.to.clone());
    let mut text = vars.render(if moved.from.is_empty() {
        REVIEW_REBASED_UNKNOWN
    } else {
        REVIEW_REBASED
    });
    if let Some(notes) = &moved.notes {
        let _ = write!(text, " The rebaser's notes are at {}.", notes.display());
    }
    text
}

/// `{plan}` for the plans a reader sees: the one path, or each lane's
/// path followed by its lane, on one line so it reads inside a sentence.
fn plan_value(plans: &[(Option<&str>, &PathBuf)]) -> Option<String> {
    match plans {
        [] => None,
        [(_, plan)] => Some(plan.display().to_string()),
        _ => Some(
            plans
                .iter()
                .map(|(lane, plan)| match lane {
                    Some(lane) => format!("{} ({lane})", plan.display()),
                    None => plan.display().to_string(),
                })
                .collect::<Vec<_>>()
                .join(", "),
        ),
    }
}

/// How a decisions block names its plan: plainly when it is the only
/// one, by its lane when there are several.
fn which_plan(label: Option<&str>, several: bool) -> String {
    match label {
        Some(lane) if several => format!("The {lane} plan"),
        _ => "The plan".to_owned(),
    }
}

/// The reviewer's decisions addition: one block per readable plan, in
/// lane order, then the scope rule once if any plan settled something.
/// Nothing when no plan can be read.
fn decided_text(plans: &[(Option<&str>, &PathBuf)], vars: &Vars) -> Option<String> {
    let several = plans.len() > 1;
    let mut blocks = Vec::new();
    let mut decided = false;
    for (lane, plan) in plans {
        let Ok(text) = std::fs::read_to_string(plan) else {
            continue;
        };
        let mut vars = vars.clone();
        vars.set("which", which_plan(*lane, several))
            .set("plan", plan.display().to_string());
        match decisions_section(&text) {
            Some(decisions) => {
                vars.set("decisions", decisions);
                blocks.push(vars.render(REVIEW_DECIDED));
                decided = true;
            }
            None => blocks.push(vars.render(REVIEW_UNDECIDED)),
        }
    }
    if blocks.is_empty() {
        return None;
    }
    if decided {
        blocks.push(REVIEW_DECIDED_SCOPE.to_owned());
    }
    Some(blocks.join("\n\n"))
}

/// What opens the owner's-notes section of a reviewer's prompt.
const REVIEW_OWNER_INTRO: &str =
    "The owner gave these notes with their answers. Hold the branch to them as requirements.";

/// How a reviewer reports on the owner's notes; `{name}` is its own.
const REVIEW_OWNER_REPORT: &str = "Resolve each point of each note against the question it answers and the files that question names, then judge it against the branch. After your points (after the no-findings line when you have none), write a heading `## Owner's notes` and under it one line a point, numbered by you N1, N2, ...: `- N1 ({name}): done: <what on the branch shows it>`, `- N1 ({name}): not done: <what is missing>`, or `- N1 ({name}): not checked: <why>`. A `not done` point is a correctness point: raise it in your points as well, as any other. Use `not checked` for a point you cannot judge from the branch (a reference you cannot resolve, a choice the plan already absorbed, a point about a measurement) and always give the reason; it is never a correctness point and is not raised in your points.";

/// The decisions a code review asks of its own rounds: their notes
/// scope the fix pass and are not requirements on the branch.
const REVIEW_OWN: [&str; 3] = ["review-code", "review-cap", crate::scheduler::RESOLUTION];

/// One owner's note as a code reviewer is given it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerNote {
    /// The decision's name.
    pub name: String,
    pub answer: String,
    /// The question as the owner was shown it.
    pub question: String,
    /// The files that question names, that exist.
    pub files: Vec<String>,
    pub note: String,
}

/// The owner's notes a reviewer at stage `stage` holds the work to:
/// each newest forward answer's non-blank note, from a gate before
/// `stage`, with the question it answers and the files that question
/// names, so a note that says `3: reading A` can be resolved. A note an
/// answer acts on itself (a `rerun`'s) steers that stage, not the
/// review, and a code review's own decisions scope its fix pass. Code
/// reviews and plan reviews share it.
pub(crate) fn forward_notes(
    t: &Ticket,
    p: &Pipeline,
    vars: &Vars,
    lane: Option<&str>,
    stage: &str,
) -> Vec<OwnerNote> {
    crate::scheduler::newest_answers(t, p, lane)
        .into_iter()
        .filter(|a| !a.note.trim().is_empty())
        .filter(|a| crate::note_use(&a.name, &a.answer) == crate::NoteUse::Forward)
        .filter(|a| p.later_stages(&a.stage).any(|s| s.name == stage))
        .filter(|a| !REVIEW_OWN.contains(&a.name.as_str()))
        .map(|a| OwnerNote {
            files: question_files(p, &a.stage, vars),
            name: a.name,
            answer: a.answer,
            question: a.question,
            note: a.note,
        })
        .collect()
}

/// A code reviewer's owner's-notes section; `None` with no note.
fn owner_notes_text(
    t: &Ticket,
    p: &Pipeline,
    vars: &Vars,
    lane: Option<&str>,
    stage: &str,
    reviewer: &str,
) -> Option<String> {
    let notes = forward_notes(t, p, vars, lane, stage);
    (!notes.is_empty()).then(|| owner_notes_section(&notes, reviewer))
}

/// The owner's-notes section of reviewer `reviewer`'s prompt: each note
/// with its question and files, then how to report on them.
#[must_use]
pub fn owner_notes_section(notes: &[OwnerNote], reviewer: &str) -> String {
    notes_section(
        notes,
        &BTreeSet::new(),
        REVIEW_OWNER_INTRO,
        REVIEW_OWNER_REPORT,
        reviewer,
    )
}

/// What opens the owner's-notes text a plan reviewer is given.
const PLAN_OWNER_INTRO: &str =
    "The owner gave these notes with their answers. Hold the plan to them as requirements.";

/// How a plan reviewer reports on the owner's notes; `{name}` is its
/// own. It comes after templates that say to write one line alone or
/// to raise nothing new, so it says it overrides them.
const PLAN_OWNER_REPORT: &str = "Resolve each point of each note against the question it answers and the files that question names, then judge it against the plan. This section is required in every round's file, and overrides any instruction above to write one line alone or to raise nothing new. Write your points (or the no-findings line) first, then a heading `## Owner's notes` and under it one line a point, numbered N1, N2, ...: `- N1 ({name}): done: <where the plan does it>`, `- N1 ({name}): not done: <what the plan leaves out>`, or `- N1 ({name}): not checked: <why>`. A `not done` point is a correctness point: raise it among your points too, in place of the no-findings line. Use `not checked` for a point you cannot judge from the plan, always with the reason; it is never a point.";

/// The owner's notes a plan review's reviewer `reviewer` is given, one
/// text for its first prompt and one for its later rounds, built from
/// the unrendered templates: a note a template already quotes
/// (`{decisions.<name>.note}`) is not given twice there, though its
/// question, files and report stay. `None` with no note.
#[must_use]
pub fn plan_owner_notes(
    notes: &[OwnerNote],
    review_first: &str,
    review_round: &str,
    reviewer: &str,
) -> Option<wire::OwnerNotes> {
    if notes.is_empty() {
        return None;
    }
    let text = |template: &str| {
        notes_section(
            notes,
            &crate::template::note_names(template),
            PLAN_OWNER_INTRO,
            PLAN_OWNER_REPORT,
            reviewer,
        )
    };
    Some(wire::OwnerNotes {
        first: text(review_first),
        round: text(review_round),
    })
}

/// An owner's-notes section: `intro`, each note with its question and
/// files (a note in `named` by a pointer to the instructions that quote
/// it), then `report` with `{name}` as `reviewer`.
fn notes_section(
    notes: &[OwnerNote],
    named: &BTreeSet<String>,
    intro: &str,
    report: &str,
    reviewer: &str,
) -> String {
    let mut out = String::from(intro);
    for a in notes {
        let _ = write!(
            out,
            "\n\nNote on `{}` (answered `{}`), given to this question:\n\n{}",
            a.name,
            a.answer,
            quoted(&a.question)
        );
        if !a.files.is_empty() {
            out.push_str("\n\nThe question names these files; the note's numbers and references refer to them, so read them:\n");
            for f in &a.files {
                let _ = write!(out, "\n- {f}");
            }
        }
        if named.contains(&a.name) {
            let _ = write!(
                out,
                "\n\nThe note is the text your instructions above quote from `{}`.",
                a.name
            );
        } else {
            let _ = write!(out, "\n\nThe note:\n\n{}", quoted(&a.note));
        }
    }
    let mut vars = Vars::default();
    vars.set("name", reviewer);
    out.push_str("\n\n");
    out.push_str(&vars.render(report));
    out
}

/// `text` as a Markdown quote.
fn quoted(text: &str) -> String {
    text.trim()
        .lines()
        .map(|l| {
            if l.is_empty() {
                ">".to_owned()
            } else {
                format!("> {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The files a human gate's question template at `stage` names, as
/// `vars` resolves them, that exist. A decision Dispatch asks itself has
/// no template, and names none.
fn question_files(p: &Pipeline, stage: &str, vars: &Vars) -> Vec<String> {
    let Some(Gate::Human {
        question: Some(q), ..
    }) = p
        .stages
        .iter()
        .find(|s| s.name == stage)
        .and_then(|s| s.gate.as_ref())
    else {
        return Vec::new();
    };
    crate::template::input_names(q)
        .into_iter()
        .filter_map(|(stage, name)| {
            let key = match stage {
                Some(s) => format!("inputs.{s}.{name}"),
                None => format!("inputs.{name}"),
            };
            vars.0.get(&key).cloned()
        })
        .filter(|path| Path::new(path).exists())
        .collect()
}

/// The rewriter input's plan lines: the one plan, or each lane's.
/// Several plans come only from per-lane writers, so each carries its
/// lane; an unlabelled one is listed by path alone, as `plan_value` does.
fn plan_lines(plans: &[(Option<&str>, &PathBuf)]) -> String {
    match plans {
        [] => String::new(),
        [(_, plan)] => format!("\nThe plan: {}\n", plan.display()),
        _ => {
            let mut lines = "\nThe plans, one per lane:\n\n".to_owned();
            for (lane, plan) in plans {
                let _ = match lane {
                    Some(lane) => writeln!(lines, "- {lane}: {}", plan.display()),
                    None => writeln!(lines, "- {}", plan.display()),
                };
            }
            lines
        }
    }
}

/// The plan's decisions section: a heading of any level whose title,
/// after an optional number such as `2.`, starts with the word
/// "Decisions", through to the next heading of the same or a higher
/// level. Its body, without the heading.
fn decisions_section(plan: &str) -> Option<String> {
    let mut level = None;
    let mut fenced = false;
    let mut body = Vec::new();
    for line in plan.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        let heading = if fenced { None } else { heading_of(line) };
        match (level, heading) {
            (None, Some((lv, title))) if is_decisions(title) => {
                level = Some(lv);
                continue;
            }
            (Some(l), Some((lv, _))) if lv <= l => break,
            _ => {}
        }
        if level.is_some() {
            body.push(line);
        }
    }
    level.map(|_| body.join("\n").trim().to_owned())
}

/// A Markdown heading's level and title.
fn heading_of(line: &str) -> Option<(usize, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let title = line[hashes..].strip_prefix(' ')?;
    Some((hashes, title.trim()))
}

/// Whether a heading's title is a decisions section's.
fn is_decisions(title: &str) -> bool {
    let digits = title.chars().take_while(char::is_ascii_digit).count();
    let title = if digits > 0 {
        title[digits..]
            .strip_prefix('.')
            .unwrap_or(&title[digits..])
            .trim_start()
    } else {
        title
    };
    let lower = title.to_ascii_lowercase();
    lower
        .strip_prefix("decisions")
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
}

/// The rewrite's message record, which the caller knows exists.
fn message_of<'t>(t: &'t mut Ticket, key: &(String, u32)) -> &'t mut MessageFix {
    record_of(t, &key.0, key.1)
        .rewrite
        .as_mut()
        .and_then(|r| r.message.as_mut())
        .expect("the message record exists")
}

/// The fix rounds' `(head, head_after)` of every review attempt of
/// `stage` in `ctx`, so a carried rerun's earlier fixes still fold.
fn fix_ranges(t: &Ticket, stage: &str, ctx: &str) -> Vec<(String, String)> {
    t.attempts
        .iter()
        .filter(|a| a.stage == stage && a.context == ctx && a.kind == AttemptKind::Review)
        .flat_map(|a| &a.rounds)
        .filter_map(|r| Some((r.head.clone(), r.head_after.clone()?)))
        .collect()
}

/// The authors of the commits earlier `one` folds in `ctx` left on the
/// branch, so a later fold keeps the message one of them kept. A fold
/// counts once it moved the branch: completed at the head it built, or
/// stopped at its `message` question, which is asked only after the
/// move. A skipped fold or a refused replay does not; the running
/// attempt has neither a head nor stale messages yet. Attempt state is
/// no filter, since a rerun cancels the attempt and keeps the commit;
/// matching against the commits on the branch drops those gone since.
fn folded_authors(t: &Ticket, ctx: &str) -> Vec<String> {
    t.attempts
        .iter()
        .filter(|a| a.context == ctx && a.kind == AttemptKind::Review)
        .filter_map(|a| {
            let r = a.rewrite.as_ref()?;
            let after = r.after.as_ref()?;
            let landed = a.head.as_ref() == Some(after) || !r.stale.is_empty();
            (r.mode == Commits::One && r.skipped.is_none() && landed)
                .then(|| r.author.clone())
                .flatten()
        })
        .collect()
}

/// The stage the gate names by `like`, when its completed run of the
/// same command at `head` stands for attempt `a`'s checks: only at a
/// head `round` accepted. `round` is the attempt's last round.
pub(crate) fn checks_reused_from<'s>(
    t: &Ticket,
    p: &Pipeline,
    stage: &'s Stage,
    a: &Attempt,
    round: &ReviewRound,
    lane: Option<&str>,
    head: &str,
) -> Option<&'s str> {
    let Some(Gate::Command {
        like: Some(like), ..
    }) = &stage.gate
    else {
        return None;
    };
    let argv = p
        .command_gate(stage)
        .and_then(|g| lane_gate_command(g, lane))?;
    let accepting = matches!(round.state, RoundState::Converged | RoundState::Accepted);
    (accepting
        && t.attempts.iter().any(|x| {
            &x.stage == like
                && x.context == a.context
                && x.state == AttemptState::Complete
                && x.gate
                    .as_ref()
                    .is_some_and(|g| g.head == head && g.exit == Some(0) && &g.argv == argv)
        }))
    .then_some(like.as_str())
}

/// The commits a conflict names, as a resolution reviewer reads them.
fn conflicted_commits(commits: &[String]) -> String {
    let what = dispatch_control::commit_count(count(commits.len()));
    if commits.is_empty() {
        what
    } else {
        format!("{what} ({})", commits.join(", "))
    }
}

/// A length as a record's count.
fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The summary a completed code review attempt leaves: how it ended,
/// what it carried, the style points left to the merge, the points open
/// when it was accepted, the points that contest the plan, and the
/// points the fixer skipped under a fix note (`skips`).
fn summary_of(a: &Attempt, carry: Option<&Carry>, head: &str, skips: &[FixSkip]) -> String {
    let read = |r: &ReviewRound| {
        r.feedback
            .as_ref()
            .map(|f| std::fs::read_to_string(f).unwrap_or_default())
            .unwrap_or_default()
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Review summary — {} ({}), attempt {}\n",
        a.stage, a.context, a.n
    );
    let last = a.rounds.last();
    let k = last.map_or(0, |r| r.n);
    let accepted = last.is_some_and(|r| r.state == RoundState::Accepted);
    // Only a resolution review completes on a fixed round, with no
    // review of the fix.
    let fixed = last.is_some_and(|r| r.state == RoundState::Fixed);
    if fixed {
        let m = last.map_or(0, |r| r.open_points);
        let _ = writeln!(
            out,
            "Fixed at `{head}` after round {k}, {m} point(s); the checks passed."
        );
    } else if accepted {
        let m = last.map_or(0, |r| r.open_points);
        let _ = writeln!(
            out,
            "Accepted at `{head}` in round {k} with {m} point(s) open."
        );
    } else {
        let _ = writeln!(out, "Converged at `{head}` in round {k}.");
    }
    if let Some(r) = &a.rewrite {
        match (&r.skipped, &r.after) {
            (Some(why), _) => {
                let _ = writeln!(out, "Commits kept: {why}.");
            }
            (None, Some(after)) if *after != r.before => {
                let _ = if r.mode == Commits::One {
                    writeln!(
                        out,
                        "Squashed {} commits to one: `{}` → `{after}`.",
                        r.from, r.before
                    )
                } else {
                    writeln!(
                        out,
                        "Commits folded from {} to {}: `{}` → `{after}`.",
                        r.from, r.to, r.before
                    )
                };
            }
            _ => {}
        }
        if !r.stale.is_empty() {
            let outcome = r
                .message_outcome()
                .unwrap_or_else(|| "kept as written".to_owned());
            let _ = writeln!(
                out,
                "The folded message named {}, which neither the commit nor the tree has; {outcome}.",
                names_list(&r.stale_names())
            );
        }
    }
    if let Some(c) = carry {
        let _ = writeln!(
            out,
            "Carried from attempt {}, read through round {} at `{}`.",
            c.from.1, c.through, c.head
        );
    }
    let last_text = last.map(read).unwrap_or_default();
    let lines = |points: Vec<(String, String)>| -> Vec<String> {
        points.into_iter().map(|(_, line)| line).collect()
    };
    summary_section(
        &mut out,
        LEFT_HEADING,
        &lines(section_points(&last_text, LEFT_HEADING)),
    );
    if accepted {
        let open: Vec<String> = open_points_of(&last_text)
            .into_iter()
            .map(|(id, text)| format!("{id}: {text}"))
            .collect();
        summary_section(&mut out, "Open when accepted", &open);
    }
    let mut seen = std::collections::BTreeSet::new();
    let decided: Vec<String> = a
        .rounds
        .iter()
        .flat_map(|r| section_points(&read(r), DECIDED_HEADING))
        .filter(|(id, _)| seen.insert(id.clone()))
        .map(|(_, line)| line)
        .collect();
    summary_section(&mut out, DECIDED_HEADING, &decided);
    skips_summary(&mut out, skips);
    owner_summary(&mut out, &last_text);
    out
}

/// The points the fixer skipped under a fix note, each with its text
/// and reason; written only when there are some, so other summaries
/// read as before.
fn skips_summary(out: &mut String, skips: &[FixSkip]) {
    if !skips.is_empty() {
        let lines: Vec<String> = skips
            .iter()
            .map(|s| format!("{}: {} ({})", s.id, s.text, s.reason))
            .collect();
        summary_section(out, FIXER_SKIPPED_HEADING, &lines);
    }
}

/// Informational: the reviewers' report on the owner's notes, all three
/// outcomes, as the last round file wrote them; written only when there
/// is one, so a ticket with no note reads as before.
fn owner_summary(out: &mut String, last_text: &str) {
    let owner: Vec<String> = note_lines(last_text).into_iter().map(|n| n.line).collect();
    if !owner.is_empty() {
        summary_section(out, OWNER_NOTES_HEADING, &owner);
    }
}

/// A summary section; `None.` when it lists nothing.
fn summary_section(out: &mut String, title: &str, lines: &[String]) {
    let _ = writeln!(out, "\n## {title}\n");
    if lines.is_empty() {
        let _ = writeln!(out, "None.");
    }
    for line in lines {
        let _ = writeln!(out, "- {line}");
    }
}

/// The stage's sentinel for "no findings", from the stage the caller
/// holds.
fn no_feedback_of(stage: &Stage) -> String {
    stage
        .no_feedback
        .clone()
        .unwrap_or_else(|| NO_FINDINGS.to_owned())
}

/// Counts a poll with the tree still dirty after the response settled.
/// True while the round should keep waiting for the commit to land:
/// until `DIRTY_WAIT_MS` after the first dirty pass, which the round
/// records so a restarted runner keeps the same clock.
fn waits_for_commit(
    rm: &mut ReviewRound,
    ticket: &str,
    stage: &str,
    context: &str,
    now_ms: u64,
) -> bool {
    let since = *rm.dirty_since_ms.get_or_insert(now_ms);
    if now_ms.saturating_sub(since) >= DIRTY_WAIT_MS {
        return false;
    }
    if rm.dirty_polls == 0 {
        log::info!(
            "ticket {ticket} {stage}/{context} round {}: the tree is dirty after the response; waiting for a commit",
            rm.n
        );
    }
    rm.dirty_polls += 1;
    true
}

fn round_of<'a>(t: &'a mut Ticket, key: &(String, u32), round_n: u32) -> &'a mut ReviewRound {
    record_of(t, &key.0, key.1)
        .rounds
        .iter_mut()
        .find(|r| r.n == round_n)
        .expect("the round exists")
}

fn reviewer_mut<'a>(
    t: &'a mut Ticket,
    key: &(String, u32),
    round_n: u32,
    name: &str,
) -> &'a mut ReviewerRun {
    find_reviewer_mut(t, key, round_n, name).expect("the reviewer exists")
}

/// `reviewer_mut` for a caller holding a copy of the attempt, whose
/// record may be gone by the time it writes.
pub(crate) fn find_reviewer_mut<'a>(
    t: &'a mut Ticket,
    key: &(String, u32),
    round_n: u32,
    name: &str,
) -> Option<&'a mut ReviewerRun> {
    find_attempt_mut(t, &key.0, key.1)?
        .rounds
        .iter_mut()
        .find(|r| r.n == round_n)?
        .reviewers
        .iter_mut()
        .find(|r| r.name == name)
}

fn set_round_state(
    t: &mut Ticket,
    key: &(String, u32),
    round_n: u32,
    state: RoundState,
    now_ms: u64,
) {
    if let Some(r) = record_of(t, &key.0, key.1)
        .rounds
        .iter_mut()
        .find(|r| r.n == round_n)
    {
        let ended = matches!(
            state,
            RoundState::Converged | RoundState::Accepted | RoundState::Failed { .. }
        );
        r.state = state;
        if ended {
            r.ended_ms = Some(now_ms);
        }
    }
}

/// The stage's sentinel, read from the ticket's pipeline copy; the
/// default when the copy cannot be read. For callers that hold only
/// the attempt's key, not its `Stage`, such as the completion summary.
fn stage_no_feedback(t: &Ticket, key: &(String, u32)) -> String {
    std::fs::read_to_string(&t.pipeline_file)
        .ok()
        .and_then(|text| Pipeline::parse(&text).ok())
        .and_then(|p| {
            p.stages
                .iter()
                .find(|s| s.name == key.0)
                .and_then(|s| s.no_feedback.clone())
        })
        .unwrap_or_else(|| NO_FINDINGS.to_owned())
}

/// The key a command reviewer's child is polled under.
pub(crate) fn reviewer_key(t: &Ticket, key: &(String, u32), round_n: u32, name: &str) -> String {
    format!("{}/{}/{}/r{round_n}/{name}", t.id, key.0, key.1)
}

/// The key a round's checks are polled under.
pub(crate) fn checks_key(t: &Ticket, key: &(String, u32), round_n: u32) -> String {
    format!("{}/{}/{}/r{round_n}/checks", t.id, key.0, key.1)
}

/// A reply to a reviewer's or an implementer's `session.new`, applied
/// to its round: the intent names the round and the reviewer. A
/// `message` reply is the message rewriter's, applied to the rewrite.
pub(crate) fn apply_review_reply(t: &mut Ticket, intent: &str, made: &[wire::Made]) {
    let Some(op) = t.ledger.iter().rev().find(|o| o.intent == intent) else {
        return;
    };
    let Some(key) = op.attempt.clone() else {
        return;
    };
    let Some(id) = made
        .iter()
        .find(|m| m.kind == wire::RecordKind::Session)
        .map(|m| m.id.clone())
    else {
        return;
    };
    let Some(attempt) = find_attempt_mut(t, &key.0, key.1) else {
        return;
    };
    if let Some(rest) = intent.strip_prefix("reviewer:")
        && let Some((n, name)) = rest.split_once(':')
        && let Ok(n) = n.parse::<u32>()
        && let Some(round) = attempt.rounds.iter_mut().find(|r| r.n == n)
        && let Some(r) = round.reviewers.iter_mut().find(|r| r.name == name)
    {
        r.session = Some(id.clone());
        t.processes.push(id);
    } else if let Some(n) = intent.strip_prefix("implementer:")
        && let Ok(n) = n.parse::<u32>()
        && let Some(round) = attempt.rounds.iter_mut().find(|r| r.n == n)
    {
        round.implementer = Some(id.clone());
        t.processes.push(id);
    } else if intent == "message"
        && let Some(m) = attempt.rewrite.as_mut().and_then(|r| r.message.as_mut())
    {
        m.session = Some(id.clone());
        t.processes.push(id);
    }
}

/// The `args` of `op`, called `name`, filled for a session of the code
/// review stage `stage`. `Err` is why it cannot start.
fn review_args(
    t: &Ticket,
    p: &Pipeline,
    stage: &str,
    lane: Option<&str>,
    name: &str,
    op: &crate::pipeline::Operator,
) -> std::result::Result<Vec<String>, String> {
    let vars = arg_vars(t, p, stage, lane, &BTreeMap::new(), None);
    operator_args(name, op, &vars)
}

/// An agent reviewer's launch, with its filled `args`, and cwd: in the
/// tree with an allow rule for its round directory `dir`, or in `dir`
/// for a kind that writes only in its cwd.
fn reviewer_launch(
    op: &crate::pipeline::Operator,
    mut args: Vec<String>,
    dir: &Path,
    tree: &Path,
) -> (wire::Launch, std::path::PathBuf) {
    let cwd = if op.kind.reviews_in_tree() {
        args.extend(op.kind.write_flags(dir));
        tree.to_path_buf()
    } else {
        dir.to_path_buf()
    };
    let launch = if args.is_empty() {
        wire::Launch::Shell
    } else {
        wire::Launch::Argv(args)
    };
    (launch, cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::{Decision, DecisionState};

    #[test]
    fn a_fix_line_says_what_the_note_selects() {
        assert_eq!(
            fix_line("take points 1, 3 and 5", 10, false),
            "fix note selects points 1, 3, 5 of 10"
        );
        assert_eq!(
            fix_line("take point 3", 10, false),
            "fix note selects point 3 of 10"
        );
        assert_eq!(
            fix_line("take 1 and 3 or maybe 2", 10, false),
            "fix note names no clear selection: all 10 points passed"
        );
        assert_eq!(
            fix_line("be careful", 1, false),
            "fix note names no clear selection: the only point passed"
        );
        assert_eq!(
            fix_line("points 1-500", 10, false),
            "fix note names no clear selection: all 10 points passed; 11-500 are beyond the count"
        );
        assert_eq!(
            fix_line("points 1, 2, 3, 5, 12 and 14-16", 20, false),
            "fix note selects points 1-3, 5, 12, 14-16 of 20"
        );
        assert_eq!(
            fix_line("points 1, 12 and 14-16", 10, false),
            "fix note selects point 1 of 10; 12 and 14-16 are beyond the count"
        );
        assert_eq!(
            fix_line("points 2 and 12", 10, false),
            "fix note selects point 2 of 10; 12 is beyond the count"
        );
    }

    #[test]
    fn a_fix_line_names_files_on_a_pull_request_only() {
        assert_eq!(
            fix_line("take point 1; also update c.rs", 3, true),
            "fix note selects point 1 of 3; names c.rs, checked after the fix"
        );
        assert_eq!(
            fix_line("take point 1; also update c.rs", 3, false),
            "fix note selects point 1 of 3"
        );
        assert_eq!(
            fix_line("also update a.rs b.rs c.rs d.rs e.rs f.rs g.rs", 3, true),
            "fix note names no clear selection: all 3 points passed; names a.rs, b.rs, c.rs, d.rs, e.rs and 2 more, checked after the fix"
        );
    }

    #[test]
    fn the_decisions_section_is_found_by_its_heading() {
        let plan = "# Plan\n\n## Decisions\n\n1. Keep X.\n### Why\nBecause Y.\n## Tests\n- t1\n";
        assert_eq!(
            decisions_section(plan).as_deref(),
            Some("1. Keep X.\n### Why\nBecause Y.")
        );
        let numbered = "## 2. Decisions that must be made before starting (recommendations given)\n- D1\n# Next\n";
        assert_eq!(decisions_section(numbered).as_deref(), Some("- D1"));
        assert_eq!(
            decisions_section("## Decision for the human: which lane\n- a\n"),
            None
        );
        assert_eq!(
            decisions_section("## 3. Decision cancellation is not a thing\n- a\n"),
            None
        );
        assert_eq!(decisions_section("# Plan\n## Steps\n- s1\n"), None);
        let fenced = "## Decisions\n- D1\n```sh\n# not a heading\n```\n- D2\n## After\n";
        assert_eq!(
            decisions_section(fenced).as_deref(),
            Some("- D1\n```sh\n# not a heading\n```\n- D2")
        );
    }

    #[test]
    fn a_point_is_tagged_by_its_prefix_and_the_style_reviewer_by_default() {
        assert_eq!(tag_of("style: rename tmp"), Tag::Style);
        assert_eq!(tag_of("Style: rename tmp"), Tag::Style);
        assert_eq!(tag_of("DECIDED: D1 should be Z"), Tag::Decided);
        assert_eq!(tag_of("src/a.rs: unused import"), Tag::Other);
        assert_eq!(tag_of("a style: point in the middle"), Tag::Other);
        assert_eq!(class_of("style", "src/x.rs: too clever"), Tag::Style);
        assert_eq!(class_of("style", "decided: D1"), Tag::Decided);
        assert_eq!(class_of("lint", "style: wording"), Tag::Style);
        assert_eq!(class_of("lint", "src/a.rs: unused"), Tag::Other);
        assert_eq!(reviewer_of("r2/style-1"), "style");
        assert_eq!(reviewer_of("a1/r2/code-review-3"), "code-review");
    }

    #[test]
    fn point_ids_may_carry_an_attempt_qualifier_once() {
        assert!(is_point_id("r1/lint-1"));
        assert!(is_point_id("a3/r12/style-2"));
        assert!(!is_point_id("rename/this"));
        assert!(!is_point_id("r/lint-1"));
        assert!(!is_point_id("a/r1/lint-1"));
        assert!(!is_point_id("src/a.rs"));
        assert_eq!(qualify(1, "r1/lint-1"), "a1/r1/lint-1");
        assert_eq!(qualify(2, "a1/r1/lint-1"), "a1/r1/lint-1");
    }

    #[test]
    fn open_points_stop_at_the_merge_and_not_done_sections() {
        let text = "# Review round 3 — review-code (repo)\n\nBranch b at h, over b.\n\n## Points\n\n- r3/lint-1 (lint): src/a.rs: unused\n\n## Still open from earlier rounds\n\n- a1/r1/lint-2: src/b.rs: dead\n\n## Left to the merge\n\n- r3/style-1 (style): style: wording\n\n## Found but not done\n\nThese contest the plan's decisions.\n\n- r3/style-2 (style): decided: D1 should be Z\n";
        let ids = |points: Vec<(String, String)>| -> Vec<String> {
            points.into_iter().map(|(id, _)| id).collect()
        };
        assert_eq!(ids(open_points_of(text)), ["r3/lint-1", "a1/r1/lint-2"]);
        assert_eq!(
            ids(listed_points_of(text)),
            ["r3/lint-1", "a1/r1/lint-2", "r3/style-1", "r3/style-2"]
        );
        assert_eq!(
            section_points(text, LEFT_HEADING),
            [(
                "r3/style-1".to_owned(),
                "r3/style-1 (style): style: wording".to_owned()
            )]
        );
    }

    #[test]
    fn open_points_are_numbered_raised_then_carried_and_stop_at_the_skipped() {
        let text = "# Review round 2 — review-code (repo)\n\n## Points\n\n- r2/lint-1 (lint): src/a.rs: unused\n- r2/style-1 (style): src/c.rs: name\n\n## Still open from earlier rounds\n\n- r1/lint-2: src/b.rs: dead\n\n## Left out by the fix note\n\nThe owner's note kept the fix pass from these; they are not open.\n\n- r1/lint-3: src/d.rs: left\n";
        let numbered = numbered_points(text);
        let got: Vec<(u32, &str)> = numbered.iter().map(|p| (p.n, p.id.as_str())).collect();
        assert_eq!(got, [(1, "r2/lint-1"), (2, "r2/style-1"), (3, "r1/lint-2")]);
        assert_eq!(numbered[0].line, "r2/lint-1 (lint): src/a.rs: unused");
        assert_eq!(numbered[0].text, "src/a.rs: unused");
        let ids: Vec<String> = open_points_of(text).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["r2/lint-1", "r2/style-1", "r1/lint-2"]);
    }

    #[test]
    fn a_question_lists_twenty_numbered_points_then_the_count_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feedback.md");
        let mut text = String::from("## Points\n\n");
        for k in 1..=25 {
            let _ = writeln!(text, "- r1/lint-{k} (lint): point {k} {}", "x".repeat(150));
        }
        std::fs::write(&path, text).unwrap();
        let listing = numbered_listing(&path, "fix");
        assert!(
            listing.contains("\n1 r1/lint-1 (lint): point 1 "),
            "{listing}"
        );
        assert!(listing.contains("\n20 r1/lint-20 (lint)"), "{listing}");
        assert!(!listing.contains("r1/lint-21"), "{listing}");
        assert!(listing.contains("and 5 more in feedback.md"), "{listing}");
        assert!(listing.contains("fix --note"), "{listing}");
        let longest = listing.lines().map(|l| l.chars().count()).max().unwrap();
        assert!(longest < 160, "{listing}");
        std::fs::write(&path, "No findings.\n").unwrap();
        assert_eq!(numbered_listing(&path, "fix"), "");
    }

    #[test]
    fn the_scope_block_opens_with_the_notes_and_says_what_is_given() {
        assert_eq!(scope_block(None, None, None, false, false, &[]), "");
        let block = scope_block(
            Some("take points 1 and 3"),
            Some("start over"),
            Some(&[1, 3]),
            true,
            false,
            &[],
        );
        assert!(block.starts_with("take points 1 and 3\n\n"), "{block}");
        let rework = block.find("sent it back: start over").unwrap();
        let only = block.find("Only points 1 and 3 are given").unwrap();
        let branch = block.find("someone else's branch").unwrap();
        assert!(rework < only && only < branch, "{block}");
        assert!(block.ends_with("\n\n"), "{block}");
        assert!(
            scope_block(None, Some("rename tmp"), None, false, false, &[]).starts_with(
                "The user looked at the previous attempt and sent it back: rename tmp"
            ),
        );
    }

    #[test]
    fn the_scope_block_gives_leave_to_skip_and_sends_closed_points_back() {
        let back = [FixSkip {
            id: "r1/lint-2".into(),
            text: "src/a.rs:2: bravo".into(),
            reason: "the note keeps to error handling".into(),
        }];
        let block = scope_block(
            Some("only the error handling points; also fix r1/lint-2"),
            None,
            None,
            false,
            true,
            &back,
        );
        let leave = block.find("you may answer it `- <id>: skipped").unwrap();
        let sent = block
            .find("The owner sends these back; fix each and answer it `- <id>: fixed <what>`:\n- r1/lint-2: src/a.rs:2: bravo")
            .unwrap();
        assert!(leave < sent, "{block}");
        let plain = scope_block(Some("take points 1 and 3"), None, None, false, false, &[]);
        assert!(!plain.contains("skipped"), "{plain}");
        assert!(!plain.contains("sends these back"), "{plain}");
    }

    #[test]
    fn a_skip_counts_only_with_a_reason_and_its_own_id() {
        let id = "r1/lint-2";
        for (line, want) in [
            (
                "- r1/lint-2: skipped the note keeps to errors",
                Some("the note keeps to errors"),
            ),
            (
                "- r1/lint-2: skipped: \"only errors\" covers it",
                Some("\"only errors\" covers it"),
            ),
            (
                "- r1/lint-2: skipped \u{2014} naming is out",
                Some("naming is out"),
            ),
            ("- r1/lint-2: skipped", None),
            ("- r1/lint-2: skipped:", None),
            ("- r1/lint-2: skipped - ", None),
            ("- r1/lint-2: skippedx because", None),
            ("- r1/lint-20: skipped the note keeps to errors", None),
            ("- r1/lint-2: fixed it", None),
        ] {
            assert_eq!(skip_reason(line, id).as_deref(), want, "{line}");
        }
    }

    #[test]
    fn a_skip_needs_an_unnumbered_note_and_a_finished_fix_pass() {
        let dir = tempfile::tempdir().unwrap();
        let feedback = dir.path().join("feedback.md");
        std::fs::write(
            &feedback,
            "## Points\n\n- r1/lint-1 (lint): src/a.rs:1: alpha\n- r1/lint-2 (lint): src/a.rs:2: bravo\n",
        )
        .unwrap();
        let response = dir.path().join("response.md");
        std::fs::write(
            &response,
            "- r1/lint-1: skipped\n- r1/lint-2: skipped the note keeps to errors\n",
        )
        .unwrap();
        let mut round = ReviewRound {
            n: 1,
            base: "b".into(),
            head: "h".into(),
            reviewers: Vec::new(),
            state: RoundState::Fixed,
            feedback: Some(feedback),
            open_points: 2,
            fix_authorised: true,
            implementer: None,
            response: Some(response),
            head_after: Some("h2".into()),
            stop_at_ms: None,
            polls_since_stop: 0,
            settle: None,
            dirty_polls: 0,
            dirty_since_ms: None,
            nudges: Vec::new(),
            fix_note: Some("only the error handling points".into()),
            out_of_scope: Vec::new(),
            started_ms: 0,
            ended_ms: None,
        };
        assert_eq!(
            skipped_lines(&round),
            vec!["r1/lint-2: the note keeps to errors".to_owned()]
        );
        let answers: Vec<Answer> = answered_points(&round).into_iter().map(|x| x.2).collect();
        assert_eq!(answers, vec![Answer::Open, Answer::Skipped]);
        for note in [None, Some("skip 2, it is wrong"), Some("take points 1")] {
            round.fix_note = note.map(str::to_owned);
            assert!(skipped_lines(&round).is_empty(), "{note:?}");
        }
        round.fix_note = Some("only the error handling points".into());
        round.head_after = None;
        assert!(skipped_lines(&round).is_empty());
        round.head_after = Some("h2".into());
        round.out_of_scope = vec!["c.rs".into()];
        round.state = RoundState::Failed {
            reason: format!("c.rs is {}", ReviewRound::SCOPE_REASON),
        };
        assert!(skipped_lines(&round).is_empty());
    }

    #[test]
    fn a_skip_listing_says_how_to_send_one_back_in_the_offered_answer() {
        let skips = [FixSkip {
            id: "r1/lint-2".into(),
            text: "src/a.rs:2: bravo".into(),
            reason: "the note keeps to errors".into(),
        }];
        assert_eq!(skipped_listing(&[], Some("fix")), "");
        let more = skipped_listing(&skips, Some("more"));
        assert!(
            more.contains("\nr1/lint-2: src/a.rs:2: bravo\n  because: the note keeps to errors"),
            "{more}"
        );
        assert!(
            more.contains("more --note \"also fix r1/lint-2\""),
            "{more}"
        );
        assert!(!more.contains("fix --note"), "{more}");
        let rerun = skipped_listing(&skips, None);
        assert!(
            rerun.contains("`check` and `rerun` do not send one back"),
            "{rerun}"
        );
        assert!(rerun.contains("\"also fix r1/lint-2\""), "{rerun}");
    }

    #[test]
    fn a_gates_skip_listing_names_only_what_the_question_offers() {
        let skip = |id: String| FixSkip {
            id,
            text: "src/a.rs:2: bravo".into(),
            reason: "the note keeps to errors".into(),
        };
        let own = [skip("r1/lint-2".into())];
        let reviewed = SendBack::Reviewed("implement".into());
        assert_eq!(gate_skipped_listing(&[], &reviewed), "");
        let rows = "\n\nSkipped by the fixer under the fix note (closed, not numbered):\nr1/lint-2: src/a.rs:2: bravo\n  because: the note keeps to errors\n\n";
        assert_eq!(
            gate_skipped_listing(&own, &reviewed),
            format!(
                "{rows}`rerun` with a note sends one back, to `implement`, and code review runs again after it. The note must say the point in words (\"also fix <what the point says>\"): that agent is given the note, not the review's points, so an id alone tells it nothing."
            )
        );
        assert_eq!(
            gate_skipped_listing(&own, &SendBack::NoReview),
            format!(
                "{rows}Sending one back is not offered here: `rerun` does not go to an agent whose work a code review reads again."
            )
        );
        assert_eq!(
            gate_skipped_listing(&own, &SendBack::NoRerun),
            format!("{rows}Sending one back is not offered here.")
        );
        // One carried point is enough for the line, said once.
        let carried = [
            skip("a1/r1/lint-2".into()),
            skip("a1/r1/lint-3".into()),
            skip("r1/lint-1".into()),
        ];
        let listing = gate_skipped_listing(&carried, &SendBack::NoRerun);
        assert_eq!(
            listing
                .matches("was skipped in an earlier review, and may have been fixed since")
                .count(),
            1,
            "{listing}"
        );
        let many: Vec<FixSkip> = (0..LISTED_POINTS + 3)
            .map(|k| skip(format!("r1/lint-{k}")))
            .collect();
        let listing = gate_skipped_listing(&many, &reviewed);
        assert_eq!(listing.matches("because: ").count(), LISTED_POINTS);
        assert!(
            listing.contains("\nand 3 more in `dispatch show`\n\n`rerun` with"),
            "{listing}"
        );
    }

    #[test]
    fn a_line_declaring_every_point_left_is_wording_is_a_note() {
        for yes in [
            "Every point left is wording; the round can close on it.",
            "style: every point I have left is wording",
            "Only wording is left.",
            "All remaining points are wording.",
            "every point left is wording, so the round can close on it",
            "style: Every point left is wording; the round can close on them.",
            "every point left is wording; the round can close now",
        ] {
            assert!(declares_wording(yes), "{yes}");
        }
        for no in [
            "style: rename tmp",
            "style: the doc comment's wording on `free_name` is off",
            "the wording left in the README is stale",
            "style: every point left is wording; also rename tmp",
            "style: every point left is wording, but rename tmp to buf",
            "every point left is wording: rename tmp",
            "Every point left is wording except the unwrap in scheduler.rs poll_gate",
            "Not every point left is wording",
        ] {
            assert!(!declares_wording(no), "{no}");
        }
    }

    /// An investigation, a gate whose question names its notes, a plan
    /// and a code review with two reviewers.
    fn owner_pipeline() -> Pipeline {
        crate::pipeline::two_lanes(
            r#"
[operators.style]
kind = "claude"

[operators.correctness]
kind = "claude"

[[stages]]
name = "investigate"
operator = "agent"
writes = ["notes"]
prompt = "Write {notes}."

[[stages]]
name = "lead"
gate = { kind = "human", decision = "decisions", question = "The decisions are in {inputs.notes}; answer them by number." }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["style", "correctness"]
implementer = "agent"
no_feedback = "NO_FEEDBACK"
gate = { kind = "command", argv = ["true"] }
"#,
        )
    }

    fn answered(
        id: &str,
        stage: &str,
        name: &str,
        answer: &str,
        note: &str,
        at_ms: u64,
    ) -> Decision {
        Decision {
            id: id.into(),
            stage: stage.into(),
            name: name.into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: format!("Question of {name}:\n1. A or B?\n3. Read it?"),
            options: vec![answer.into(), "park".into()],
            recommendation: None,
            attempt: None,
            state: DecisionState::Answered {
                answer: answer.into(),
                note: Some(note.into()),
                by: "you".into(),
                at_ms,
                acted: true,
            },
            made_ms: 0,
            refusals: Vec::new(),
        }
    }

    fn owner_prompt(t: &Ticket, p: &Pipeline, dir: &Path) -> String {
        let a = new_attempt(
            "review-code",
            1,
            "A",
            AttemptKind::Workflow,
            AttemptState::Running,
            BTreeMap::new(),
            0,
        );
        let mut round = round_said(dir, "");
        round.n = 1;
        Runner::reviewer_prompt(
            t,
            p,
            &p.stages[2],
            &a,
            &round,
            &round.reviewers[0],
            dir,
            Some("A"),
        )
        .unwrap()
    }

    /// A plan reviewer's notes: a note its template already quotes is
    /// not given twice there, while its question and the report stay;
    /// the round text, whose template does not quote it, gives it whole.
    #[test]
    fn a_named_note_is_left_out_of_the_first_text_only() {
        let notes = vec![OwnerNote {
            name: "decisions".into(),
            answer: "proceed".into(),
            question: "Which way?".into(),
            files: Vec::new(),
            note: "1. Keep {the old flag}.".into(),
        }];
        assert_eq!(plan_owner_notes(&[], "a", "b", "reviewer"), None);
        let got = plan_owner_notes(
            &notes,
            "Lead: {decisions.decisions.note}. Review {plan}",
            "Again {plan}",
            "reviewer",
        )
        .unwrap();
        for text in [&got.first, &got.round] {
            assert!(text.starts_with(PLAN_OWNER_INTRO), "{text}");
            assert!(text.contains("> Which way?"), "{text}");
            assert!(text.contains("- N1 (reviewer): not done:"), "{text}");
            assert!(text.contains("overrides any instruction above"), "{text}");
        }
        assert!(!got.first.contains("Keep {the old flag}"), "{}", got.first);
        assert!(
            got.first
                .contains("The note is the text your instructions above quote from `decisions`."),
            "{}",
            got.first
        );
        assert!(
            got.round.contains("> 1. Keep {the old flag}."),
            "{}",
            got.round
        );
    }

    /// The `finalize` question's report: the last round the reviewer
    /// wrote, said to be before the planner's answer when one followed,
    /// or named as missing.
    #[test]
    fn the_plan_notes_report_reads_the_last_reviewer_round() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("plan.md");
        std::fs::write(&copy, "plan").unwrap();
        let report = plan_notes_report(&copy);
        assert!(report.contains("no review round was written"), "{report}");
        let first = crate::report::round_file(&copy, 1);
        std::fs::write(&first, "No further feedback.").unwrap();
        let report = plan_notes_report(&copy);
        assert!(
            report.contains("the last review round carries no report (`## Owner's notes`)"),
            "{report}"
        );
        assert!(report.ends_with(&first.display().to_string()), "{report}");
        std::fs::write(
            &first,
            "1. step 3\n\n## Owner's notes\n\n- N1 (reviewer): not done: step 3\n- N2 (reviewer): done: yes\n",
        )
        .unwrap();
        assert_eq!(
            plan_notes_report(&copy),
            "\n\nOwner's notes not done:\nN1 (reviewer): not done: step 3"
        );
        let response = crate::report::response_file(&copy, 1);
        std::fs::write(&response, "answered").unwrap();
        let report = plan_notes_report(&copy);
        assert!(
            report.starts_with(&format!(
                "\n\nThese are as review round 1 found them; the planner answered afterwards ({}), so the copy may differ.",
                response.display()
            )),
            "{report}"
        );
        // An owner's objection after it is not the reviewer's round.
        std::fs::write(
            crate::report::round_file(&copy, 2),
            format!("{}\n\nStep 3 deletes data.", crate::OWNER_ROUND_HEADING),
        )
        .unwrap();
        assert_eq!(plan_notes_report(&copy), report);
        // Every point done: nothing to add.
        std::fs::write(&first, "ok\n## Owner's notes\n- N1 (reviewer): done: yes\n").unwrap();
        assert_eq!(plan_notes_report(&copy), "");
    }

    #[test]
    fn a_reviewer_is_given_each_note_with_its_question_and_the_files_it_names() {
        let p = owner_pipeline();
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes.md");
        std::fs::write(&notes, "3. Reading A or B?").unwrap();
        let mut t = crate::ticket::blank();
        t.attempts.push(new_attempt(
            "investigate",
            1,
            "root",
            AttemptKind::Agent,
            AttemptState::Complete,
            BTreeMap::from([("notes".to_owned(), notes.clone())]),
            0,
        ));
        assert!(
            !owner_prompt(&t, &p, dir.path()).contains("Owner's notes"),
            "no note, no section"
        );
        t.decisions.push(answered(
            "d1",
            "lead",
            "decisions",
            "proceed",
            "3: reading A",
            5,
        ));
        t.decisions.push(answered(
            "d2",
            "investigate",
            "finalize",
            "finalize",
            "Add a done tap.",
            6,
        ));
        t.decisions
            .push(answered("d3", "lead", "lead", "park", "not this week", 7));
        t.decisions.push(answered(
            "d4",
            "review-code",
            "review-code",
            "fix",
            "take points 1 and 3",
            8,
        ));
        // A send-back note steers the stage it acts on, not the review.
        t.decisions
            .push(answered("d5", "lead", "lead", "rerun", "start over", 9));
        let prompt = owner_prompt(&t, &p, dir.path());
        assert!(!prompt.contains("start over"), "{prompt}");
        let at = |needle: &str| {
            prompt
                .find(needle)
                .unwrap_or_else(|| panic!("{needle}: {prompt}"))
        };
        assert!(at("Hold the branch to them as requirements.") < at("Note on `decisions`"));
        assert!(at("> Question of decisions:") < at("> 3: reading A"));
        assert!(
            at("the note's numbers and references refer to them")
                < at(&format!("- {}", notes.display()))
        );
        // Dispatch asks `finalize` itself: its question, and no file.
        assert!(at("Note on `finalize`") < at("> Add a done tap."));
        assert_eq!(
            prompt.matches("The question names these files").count(),
            1,
            "{prompt}"
        );
        assert!(!prompt.contains("not this week"), "a park's note: {prompt}");
        assert!(
            !prompt.contains("take points 1 and 3"),
            "the review's own: {prompt}"
        );
        assert!(prompt.contains("`- N1 (style): done:"), "{prompt}");
        assert!(
            prompt.contains("`- N1 (style): not checked: <why>`"),
            "{prompt}"
        );
        assert!(prompt.contains("never a correctness point"), "{prompt}");
        assert!(at("## Owner's notes") < at(REVIEW_STYLE));
        // A file the question names that is not there is left out.
        std::fs::remove_file(&notes).unwrap();
        let prompt = owner_prompt(&t, &p, dir.path());
        assert!(
            !prompt.contains("The question names these files"),
            "{prompt}"
        );
    }

    #[test]
    fn the_owner_s_notes_report_reaches_the_round_file_the_summary_and_the_try_question() {
        let p = owner_pipeline();
        let stage = &p.stages[2];
        let dir = tempfile::tempdir().unwrap();
        let mut round = round_said(
            dir.path(),
            "- The done tap is missing (src/a.rs).\n\n## Owner's notes\n\n- N1 (style): done: the test exists\n- N2 (style): not done: no done tap\n- N3: not checked: it is about a measurement\n- N4 (style): perhaps\n",
        );
        let other = dir.path().join("correctness.md");
        std::fs::write(
            &other,
            "NO_FEEDBACK\n\n### Owner's notes\n\n- N1 (correctness): done: fine\n",
        )
        .unwrap();
        let mut second = round.reviewers[0].clone();
        second.name = "correctness".into();
        second.feedback = other;
        second.result = Some(ReviewerResult::Clean);
        round.reviewers.push(second);
        let t = crate::ticket::blank();
        let agg = aggregate(&t, stage, "A", &round, (&[], &[]), 1, 2);
        assert_eq!(agg.open, 1, "{}", agg.text);
        let numbered = numbered_points(&agg.text);
        assert_eq!(numbered.len(), 1, "{}", agg.text);
        assert!(numbered[0].text.contains("done tap is missing"));
        let lines = note_lines(&agg.text);
        let shown: Vec<(&str, Option<&str>, NoteStatus)> = lines
            .iter()
            .map(|n| (n.id.as_str(), n.by.as_deref(), n.status))
            .collect();
        assert_eq!(
            shown,
            [
                ("N1", Some("style"), NoteStatus::Done),
                ("N2", Some("style"), NoteStatus::NotDone),
                ("N3", Some("style"), NoteStatus::NotChecked),
                ("N4", Some("style"), NoteStatus::NotChecked),
                ("N1", Some("correctness"), NoteStatus::Done),
            ],
            "{}",
            agg.text
        );
        assert_eq!(lines[3].text, "N4 (style): perhaps");
        assert_eq!(lines[2].text, "it is about a measurement");
        // The summary keeps all three outcomes, and the try question
        // lists the two that ask the owner to look.
        let feedback = dir.path().join("round.md");
        std::fs::write(&feedback, &agg.text).unwrap();
        round.feedback = Some(feedback);
        round.state = RoundState::Converged;
        let mut a = new_attempt(
            "review-code",
            1,
            "A",
            AttemptKind::Workflow,
            AttemptState::Complete,
            BTreeMap::new(),
            0,
        );
        a.rounds.push(round);
        let summary = summary_of(&a, None, "h", &[]);
        assert_eq!(note_lines(&summary), lines, "{summary}");
        let path = dir.path().join("summary.md");
        std::fs::write(&path, &summary).unwrap();
        assert_eq!(
            owner_notes_listing(&path),
            "\n\nOwner's notes not done:\nN2 (style): not done: no done tap\n\nOwner's notes not checked:\nN3 (style): not checked: it is about a measurement\nN4 (style): perhaps"
        );
    }

    #[test]
    fn a_round_whose_only_owner_lines_are_not_checked_opens_nothing() {
        let p = owner_pipeline();
        let dir = tempfile::tempdir().unwrap();
        let mut round = round_said(
            dir.path(),
            "NO_FEEDBACK\n\n## Owner's notes\n\n- N1 (style): not checked: the plan absorbed it\n",
        );
        round.reviewers[0].result = Some(ReviewerResult::Clean);
        let agg = aggregate(
            &crate::ticket::blank(),
            &p.stages[2],
            "A",
            &round,
            (&[], &[]),
            1,
            2,
        );
        assert_eq!(agg.open, 0, "{}", agg.text);
        assert!(numbered_points(&agg.text).is_empty());
        assert_eq!(note_lines(&agg.text).len(), 1, "{}", agg.text);
        assert!(!agg.text.contains("r1/style"), "{}", agg.text);
    }

    #[test]
    fn the_try_question_lists_at_most_so_many_and_leaves_an_empty_list_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("summary.md");
        let mut text = format!("## {OWNER_NOTES_HEADING}\n\n");
        for k in 1..=LISTED_POINTS + 3 {
            let _ = writeln!(text, "- N{k} (style): not done: missing {k}");
        }
        std::fs::write(&path, &text).unwrap();
        let listing = owner_notes_listing(&path);
        assert!(
            listing.starts_with("\n\nOwner's notes not done:\n"),
            "{listing}"
        );
        assert_eq!(listing.matches(": not done: ").count(), LISTED_POINTS);
        assert!(
            listing.ends_with(&format!("and 3 more in {}", path.display())),
            "{listing}"
        );
        assert!(!listing.contains("not checked"), "{listing}");
        std::fs::write(
            &path,
            format!("## {OWNER_NOTES_HEADING}\n\n- N1 (style): done: yes\n"),
        )
        .unwrap();
        assert_eq!(owner_notes_listing(&path), "");
    }

    fn round_said(dir: &std::path::Path, text: &str) -> ReviewRound {
        let feedback = dir.join("feedback.md");
        std::fs::write(&feedback, text).unwrap();
        ReviewRound {
            n: 3,
            base: "b".into(),
            head: "h".into(),
            reviewers: vec![ReviewerRun {
                name: "style".into(),
                kind: "claude".into(),
                dir: dir.to_owned(),
                feedback,
                session: None,
                launched: true,
                stop_at_ms: None,
                polls_since_stop: 0,
                settle: None,
                result: Some(ReviewerResult::Findings),
                group: None,
            }],
            state: RoundState::Reviewing,
            feedback: None,
            open_points: 0,
            fix_authorised: false,
            implementer: None,
            response: None,
            head_after: None,
            stop_at_ms: None,
            polls_since_stop: 0,
            settle: None,
            dirty_polls: 0,
            dirty_since_ms: None,
            nudges: Vec::new(),
            fix_note: None,
            out_of_scope: Vec::new(),
            started_ms: 0,
            ended_ms: None,
        }
    }

    #[test]
    fn a_lanes_reviewer_is_given_its_own_lanes_plan_and_decisions() {
        let p = crate::pipeline::two_lanes(
            r#"
[operators.style]
kind = "claude"

[[stages]]
name = "plan"
operator = "agent"
context = "each"
writes = ["plan"]
prompt = "Write {plan}."

[[stages]]
name = "review-code"
context = "each"
reviewers = ["style"]
implementer = "agent"
gate = { kind = "command", argv = ["true"] }
"#,
        );
        let dir = tempfile::tempdir().unwrap();
        let mut t = crate::ticket::blank();
        for lane in ["A", "B"] {
            let plan = dir.path().join(format!("plan-{lane}.md"));
            std::fs::write(&plan, format!("## Decisions\n\n- Keep {lane}.\n")).unwrap();
            t.attempts.push(new_attempt(
                "plan",
                1,
                lane,
                AttemptKind::Agent,
                AttemptState::Complete,
                BTreeMap::from([("plan".to_owned(), plan)]),
                0,
            ));
        }
        let a = new_attempt(
            "review-code",
            1,
            "A",
            AttemptKind::Workflow,
            AttemptState::Running,
            BTreeMap::new(),
            0,
        );
        let mut round = round_said(dir.path(), "");
        round.n = 1;
        let prompt = Runner::reviewer_prompt(
            &t,
            &p,
            &p.stages[1],
            &a,
            &round,
            &round.reviewers[0],
            dir.path(),
            Some("A"),
        )
        .unwrap();
        assert!(prompt.contains("plan-A.md"), "{prompt}");
        assert!(prompt.contains("Keep A."), "{prompt}");
        assert!(!prompt.contains("plan-B.md"), "{prompt}");
        assert!(!prompt.contains("Keep B."), "{prompt}");
    }

    #[test]
    fn a_joined_reviewer_and_fixer_are_given_every_lanes_plan() {
        let p = crate::pipeline::two_lanes(
            r#"
[operators.style]
kind = "claude"

[[stages]]
name = "plan"
operator = "agent"
context = "each"
writes = ["plan"]
prompt = "Write {plan}."

[[stages]]
name = "review-code"
context = "joined"
reviewers = ["style"]
implementer = "agent"
gate = { kind = "command", argv = ["true"] }
review_prompt = "Against {plan}."
fix_prompt = "Per {plan}."
"#,
        );
        let dir = tempfile::tempdir().unwrap();
        let mut t = crate::ticket::blank();
        for lane in ["A", "B"] {
            let plan = dir.path().join(format!("plan-{lane}.md"));
            let text = if lane == "A" {
                "## Decisions\n\n- Keep A.\n"
            } else {
                "## Steps\n\n- Do B.\n"
            };
            std::fs::write(&plan, text).unwrap();
            t.attempts.push(new_attempt(
                "plan",
                1,
                lane,
                AttemptKind::Agent,
                AttemptState::Complete,
                BTreeMap::from([("plan".to_owned(), plan)]),
                0,
            ));
            t.lanes.push(crate::ticket::chosen_lane(lane));
        }
        let a = new_attempt(
            "review-code",
            1,
            "joined",
            AttemptKind::Workflow,
            AttemptState::Running,
            BTreeMap::new(),
            0,
        );
        let mut round = round_said(dir.path(), "");
        round.n = 1;
        let (plan_a, plan_b) = (dir.path().join("plan-A.md"), dir.path().join("plan-B.md"));
        let listed = format!("{} (A), {} (B)", plan_a.display(), plan_b.display());
        let prompt = Runner::reviewer_prompt(
            &t,
            &p,
            &p.stages[1],
            &a,
            &round,
            &round.reviewers[0],
            dir.path(),
            None,
        )
        .unwrap();
        assert!(
            prompt.starts_with(&format!("Against {listed}.")),
            "{prompt}"
        );
        let settled = format!("The A plan at {} settled", plan_a.display());
        let undecided = format!("The B plan at {} lists no decisions.", plan_b.display());
        let at = |needle: &str| {
            prompt
                .find(needle)
                .unwrap_or_else(|| panic!("{needle}: {prompt}"))
        };
        assert!(at(&settled) < at("Keep A."), "{prompt}");
        assert!(at("Keep A.") < at(&undecided), "{prompt}");
        assert_eq!(prompt.matches("- decided: ").count(), 1, "{prompt}");
        let response = dir.path().join("response.md");
        let files = Files {
            feedback: round.feedback.as_deref(),
            response: &response,
            chosen: None,
        };
        let fix = Runner::fix_prompt(
            &mut t,
            &p,
            &p.stages[1],
            &a,
            &round,
            dir.path(),
            None,
            &files,
            &p.operators["agent"],
        )
        .unwrap();
        assert!(fix.starts_with(&format!("Per {listed}.")), "{fix}");
    }

    #[test]
    fn one_plan_reads_as_a_single_plan() {
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("plan.md");
        std::fs::write(&plan, "## Decisions\n\n- Keep X.\n").unwrap();
        let one = [(None, &plan)];
        let path = plan.display().to_string();
        assert_eq!(plan_value(&one).as_deref(), Some(path.as_str()));
        assert_eq!(
            decided_text(&one, &Vars::default()),
            Some(format!(
                "The plan at {path} settled these decisions:\n\n- Keep X.\n\nA point that contests one of them is out of scope for this review: write it as \"- decided: <the decision>: why\" and it is listed as found but not done."
            ))
        );
        // A lane's reader gets its plan unlabelled, but a label alone
        // does not rename it either.
        assert_eq!(
            decided_text(&[(Some("A"), &plan)], &Vars::default()),
            decided_text(&one, &Vars::default())
        );
        std::fs::write(&plan, "## Steps\n").unwrap();
        assert_eq!(
            decided_text(&one, &Vars::default()),
            Some(format!("The plan at {path} lists no decisions."))
        );
        let missing = dir.path().join("missing.md");
        assert_eq!(decided_text(&[(None, &missing)], &Vars::default()), None);
        assert_eq!(plan_lines(&one), format!("\nThe plan: {path}\n"));
        assert_eq!(plan_lines(&[]), "");
        assert_eq!(plan_value(&[]), None);
        let (a, b) = (PathBuf::from("/a.md"), PathBuf::from("/b.md"));
        assert_eq!(
            plan_lines(&[(Some("A"), &a), (Some("B"), &b)]),
            "\nThe plans, one per lane:\n\n- A: /a.md\n- B: /b.md\n"
        );
    }

    #[test]
    fn a_declaration_is_collected_as_a_note_and_takes_no_number() {
        let dir = tempfile::tempdir().unwrap();
        let declaration = "Every point left is wording; the round can close on it.";
        let note = vec![("style".to_owned(), declaration.to_owned())];
        let point = |text: &str| ("r3/style-1".to_owned(), "style".to_owned(), text.to_owned());

        let round = round_said(dir.path(), &format!("- {declaration}\n- style: x\n"));
        let (points, _, _, notes) = collect_points(&round, "NO_FEEDBACK");
        assert_eq!(points, [point("style: x")]);
        assert_eq!(notes, note);

        let round = round_said(dir.path(), &format!("{declaration}\n"));
        let (points, _, _, notes) = collect_points(&round, "NO_FEEDBACK");
        assert!(points.is_empty());
        assert_eq!(notes, note);

        let prose = "The doc comment on free_name says the wrong thing.";
        let round = round_said(dir.path(), &format!("{declaration}\n{prose}\n"));
        let (points, _, _, notes) = collect_points(&round, "NO_FEEDBACK");
        assert_eq!(points, [point(prose)]);
        assert_eq!(notes, note);
    }
}
