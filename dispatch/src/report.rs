//! How a ticket went, from its record and the round files beside its
//! attempts: time per stage, the plan's size and review, the code
//! review's points, fix passes, rebases and the size of what reached
//! the PR. Pure: files are read through the caller's `read`, and git's
//! answer comes in as `range`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use dispatch_control::{AttemptUsage, Tokens, add_models};

use crate::git::RangeSize;
use crate::pipeline::{Pipeline, Rate};
use crate::review::{
    LEFT_HEADING, open_points_of, point_text, reviewer_of, section_points, unqualified,
};
use crate::scheduler::{REFRESH, lane_files};
use crate::ticket::{AttemptKind, DecisionState, Ticket};

/// One pipeline stage's time: from its first attempt's start to its
/// last one's end (now, for one still open), and the time its
/// decisions waited on the user, shown apart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StageTime {
    /// The stage's name.
    pub stage: String,
    /// Its attempts, reruns included.
    pub attempts: u32,
    /// First start to last end, the waiting included.
    pub ms: u64,
    /// The time its answered decisions waited on the user.
    pub waiting_ms: u64,
    /// Nudges typed into its agents' sessions, its rounds' included.
    pub nudges: u32,
    /// Tokens its sessions spent, by model.
    pub tokens: BTreeMap<String, Tokens>,
}

/// One round of a review: the points it raised that no earlier round
/// of the same work did (`None` when its file could not be read), and
/// the record's own open count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RoundReport {
    /// The round's number, from 1.
    pub n: u32,
    /// Points no earlier round raised; `None` when the file was unread.
    pub new: Option<u32>,
    /// Points open at the round, as the record counts them.
    pub open: u32,
}

/// One review attempt's rounds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReviewReport {
    /// The review's stage.
    pub stage: String,
    /// The attempt's number within it.
    pub attempt: u32,
    /// Its rounds, in order.
    pub rounds: Vec<RoundReport>,
}

/// One plan's size, labelled with its lane when the plan stage runs
/// per lane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PlanSize {
    /// The lane it was written in; none for a plan written once.
    pub lane: Option<String>,
    /// Its length in lines.
    pub lines: u32,
    /// Its size in bytes.
    pub bytes: u64,
}

/// How one ticket went, or (from `total`) several added up, for
/// `dispatch report`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TicketReport {
    /// The ticket's id; empty in a total.
    pub id: String,
    /// The ticket's project; empty in a total.
    pub project: String,
    /// The source's title; empty in a total.
    pub title: String,
    /// The ticket's state, as `list` shows it; empty in a total.
    pub state: String,
    /// Each pipeline stage, in order.
    pub stages: Vec<StageTime>,
    /// The plan's length in lines, summed over its lanes' plans when
    /// the plan stage runs per lane, when there is one.
    pub plan_lines: Option<u32>,
    /// The plan's size in bytes, summed over its lanes' plans when the
    /// plan stage runs per lane, when there is one.
    pub plan_bytes: Option<u64>,
    /// Each plan it could read, one per lane when the plan stage runs
    /// per lane; empty in a total.
    pub plans: Vec<PlanSize>,
    /// Each plan review attempt, its rounds from the round files.
    pub plan_reviews: Vec<ReviewReport>,
    /// Plan review rounds across every attempt.
    pub plan_rounds: u32,
    /// Points the plan review's round files list.
    pub plan_points: u32,
    /// Each code review attempt.
    pub code_reviews: Vec<ReviewReport>,
    /// Code review rounds across every attempt.
    pub code_rounds: u32,
    /// Distinct points: a point carried open through later rounds, or
    /// into a rerun, counts once.
    pub code_points: u32,
    /// `code_points` by the reviewer that raised each.
    pub code_points_by_reviewer: BTreeMap<String, u32>,
    /// A round's file could not be read, so `code_points` may be short.
    pub code_incomplete: bool,
    /// Code review rounds an implementer worked on.
    pub fix_passes: u32,
    /// Rebaser runs, plus each lane's last bring-up that no rebaser
    /// did: a floor, since a lane keeps only its last bring-up.
    pub rebases: u32,
    /// The last pull request an attempt bound to.
    pub pr_url: Option<String>,
    /// Commits at the PR: git's count, else the last rewrite's.
    pub commits: Option<u32>,
    /// Git's answer for the PR's range, when it had one.
    pub range: Option<RangeSize>,
    /// How many tickets a total adds up; 1 for a ticket.
    pub tickets: u32,
    /// Answered decisions by who answered: `you`, `supervisor`,
    /// `dispatch`, `resume`.
    pub answered_by: BTreeMap<String, u32>,
    /// Evidence files listed, across every attempt, as recorded when
    /// each writer finished; a swept directory still counts.
    pub evidence_files: u32,
    /// Their size in bytes.
    pub evidence_bytes: u64,
    /// Each attempt's sessions with their tokens and time; empty in a
    /// total.
    pub usage: Vec<AttemptUsage>,
    /// Tokens across every session, by model.
    pub tokens: BTreeMap<String, Tokens>,
    /// Sessions only timed: Codex, or a command reviewer.
    pub not_counted: u32,
    /// Claude sessions with no transcript recorded or read.
    pub not_found: u32,
    /// Sessions whose kind neither the record nor the pipeline says.
    pub kind_unknown: u32,
    /// What `tokens` cost at the default rates and the project's own.
    /// `of` leaves it empty; the caller prices it with the project's rates.
    pub cost: Cost,
}

/// What a ticket's tokens cost at a rate table, in millionths of a
/// dollar: whole numbers keep `TicketReport` `Eq` and make a total
/// exact.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Cost {
    /// The priced models' total.
    pub micro_usd: u64,
    /// Models priced.
    pub priced: u32,
    /// Models with tokens and no rate, named.
    pub unpriced: Vec<String>,
    /// Models priced from a two-field row that also hold cache tokens,
    /// whose cache is counted at zero, named.
    pub partial: Vec<String>,
}

/// What a figure from `price` leaves out, printed under it: a
/// transcript's rows carry none of these modifiers, and per-model
/// totals cannot be split into Haiku's per-request prompt tiers.
pub const ESTIMATE_NOTE: &str = "estimate at list API rates, standard speed: no fast-mode, batch or US-only premium; Haiku 5.5 prompts over 100k priced at the lower tier";

impl Cost {
    /// The `cost:` line's text: the figure and what it leaves out, or
    /// why there is none.
    #[must_use]
    pub fn label(&self) -> String {
        let mut missing = Vec::new();
        if !self.unpriced.is_empty() {
            missing.push(format!("no rate for {}", self.unpriced.join(", ")));
        }
        if !self.partial.is_empty() {
            missing.push(format!("cache not priced for {}", self.partial.join(", ")));
        }
        match (self.priced, missing.is_empty()) {
            (0, true) => "none counted".to_owned(),
            (0, false) => format!("not priced: {}", missing.join("; ")),
            (_, true) => format!("{} estimate", self.dollars()),
            (_, false) => format!(
                "{} estimate, partial: {}",
                self.dollars(),
                missing.join("; ")
            ),
        }
    }

    /// `micro_usd` to the cent: `$18.42`.
    #[must_use]
    pub fn dollars(&self) -> String {
        let cents = self.micro_usd.saturating_add(5_000) / 10_000;
        format!("${}.{:02}", cents / 100, cents % 100)
    }

    /// Whether some model's tokens, or its cache, went unpriced.
    #[must_use]
    pub fn short(&self) -> bool {
        !self.unpriced.is_empty() || !self.partial.is_empty()
    }
}

/// The built-in rates, dollars per million tokens as `[input, output,
/// cache_write_5m, cache_write_1h, cache_read]`, copied from
/// <https://platform.claude.com/docs/en/about-claude/pricing> as read on
/// 2026-10-27. Haiku 5.5 is its prompts-up-to-100k tier. A project's
/// `[policy] rates` row replaces its model's row here.
#[must_use]
pub fn default_rates() -> BTreeMap<String, Rate> {
    [
        ("claude-haiku-5-5", [0.10, 0.50, 0.125, 0.20, 0.01]),
        ("claude-sonnet-5-5", [2.0, 10.0, 2.50, 4.0, 0.10]),
        ("claude-opus-5-5", [4.0, 20.0, 5.0, 8.0, 0.20]),
    ]
    .into_iter()
    .map(|(model, [input, output, five_min, hour, read])| {
        (
            model.to_owned(),
            Rate {
                input,
                output,
                cache: Some([five_min, hour, read]),
            },
        )
    })
    .collect()
}

/// The defaults with the project's rows laid over them, a row replacing
/// the default for its model only. Model ids match exactly.
#[must_use]
pub fn rates_with(project: &BTreeMap<String, Rate>) -> BTreeMap<String, Rate> {
    let mut rates = default_rates();
    rates.extend(project.iter().map(|(m, r)| (m.clone(), *r)));
    rates
}

/// What `tokens` cost at `rates`. A rate in dollars per million tokens
/// is millionths of a dollar per token, so each model's sum is
/// `micro_usd` directly, rounded once.
#[must_use]
pub fn price(tokens: &BTreeMap<String, Tokens>, rates: &BTreeMap<String, Rate>) -> Cost {
    let mut cost = Cost::default();
    for (model, t) in tokens {
        let cached = t.cache_write + t.cache_read;
        if t.input + t.output + cached == 0 {
            continue;
        }
        let Some(r) = rates.get(model) else {
            cost.unpriced.push(model.clone());
            continue;
        };
        let [five_min, hour, read] = r.cache.unwrap_or_default();
        if r.cache.is_none() && cached > 0 {
            cost.partial.push(model.clone());
        }
        // `cache_write` includes the hour's part.
        let sum = per_token(t.input, r.input)
            + per_token(t.output, r.output)
            + per_token(t.cache_write.saturating_sub(t.cache_write_1h), five_min)
            + per_token(t.cache_write_1h, hour)
            + per_token(t.cache_read, read);
        cost.micro_usd += to_micro(sum);
        cost.priced += 1;
    }
    cost
}

#[allow(clippy::cast_precision_loss)]
fn per_token(n: u64, rate: f64) -> f64 {
    n as f64 * rate
}

// A sum past `u64::MAX` micro-dollars saturates, and a negative rate
// prices at zero.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn to_micro(sum: f64) -> u64 {
    sum.round().max(0.0) as u64
}

/// The plan review's round files beside `subject`: `<stem>.feedback-<n>.md`.
/// Mirrors Switchboard's `core::workflow::round_paths`, which names the
/// files the review writes (Dispatch does not link the app): a rename
/// there is carried over here.
#[must_use]
pub fn round_file(subject: &Path, n: u32) -> PathBuf {
    beside(subject, "feedback", n)
}

/// The plan review round numbers whose feedback file is beside
/// `subject`, ascending. Listed rather than counted up from 1: a round
/// sent from the app's notes box writes no file, and every round after
/// it still has one.
#[must_use]
pub fn plan_round_numbers(subject: &Path) -> Vec<u32> {
    let dir = subject.parent().unwrap_or_else(|| Path::new("/"));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    round_numbers(subject, names.iter().map(String::as_str))
}

/// The `n`s of the names `<stem>.feedback-<n>.md` among `names`, the
/// file names in `subject`'s directory, ascending.
#[must_use]
pub fn round_numbers<'a>(subject: &Path, names: impl IntoIterator<Item = &'a str>) -> Vec<u32> {
    numbers(subject, &["feedback"], names)
}

/// The plan review round numbers with a feedback or a response file
/// beside `subject`, ascending: a round the notes box opened has only
/// its response, and a round cut short only its feedback.
#[must_use]
pub fn plan_file_numbers(subject: &Path) -> Vec<u32> {
    let dir = subject.parent().unwrap_or_else(|| Path::new("/"));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    file_numbers(subject, names.iter().map(String::as_str))
}

/// `plan_file_numbers` over `names`, the file names in `subject`'s
/// directory.
#[must_use]
pub fn file_numbers<'a>(subject: &Path, names: impl IntoIterator<Item = &'a str>) -> Vec<u32> {
    numbers(subject, &["feedback", "response"], names)
}

/// The `n`s of the names `<stem>.<suffix>-<n>.md` among `names`, for
/// any of `suffixes`, ascending and without repeats.
fn numbers<'a>(
    subject: &Path,
    suffixes: &[&str],
    names: impl IntoIterator<Item = &'a str>,
) -> Vec<u32> {
    let stem = subject
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefixes: Vec<String> = suffixes.iter().map(|x| format!("{stem}.{x}-")).collect();
    let mut ns: Vec<u32> = names
        .into_iter()
        .filter_map(|name| {
            prefixes
                .iter()
                .find_map(|p| name.strip_prefix(p.as_str()))?
                .strip_suffix(".md")?
                .parse()
                .ok()
        })
        .collect();
    ns.sort_unstable();
    ns.dedup();
    ns
}

/// The response to plan review round `n` beside `subject`:
/// `<stem>.response-<n>.md`, mirrored as `round_file` is.
#[must_use]
pub fn response_file(subject: &Path, n: u32) -> PathBuf {
    beside(subject, "response", n)
}

/// `<stem>.<suffix>-<n>.md` beside `subject`: one place for the shape
/// both round names share.
fn beside(subject: &Path, suffix: &str, n: u32) -> PathBuf {
    let stem = subject
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    subject.with_file_name(format!("{stem}.{suffix}-{n}.md"))
}

/// The pull request a report sizes: the last attempt with one, its
/// lane (the attempt's context, else the only lane), the lane's base
/// and the PR's head.
#[must_use]
pub fn pr_range(t: &Ticket) -> Option<(String, String, String)> {
    let a = t.attempts.iter().rev().find(|a| a.pr.is_some())?;
    let pr = a.pr.as_ref()?;
    let lane = t
        .lanes
        .iter()
        .find(|l| l.name == a.context)
        .or_else(|| (t.lanes.len() == 1).then(|| &t.lanes[0]))?;
    Some((lane.name.clone(), lane.base_sha.clone()?, pr.head.clone()))
}

/// The report of one ticket. `p` is its pipeline, which says whether
/// the plan was written once per lane. `stages` are its pipeline's
/// stage names in order; `read` reads a round file or the plan;
/// `rounds` lists the plan review round numbers beside a reviewed copy
/// (`plan_round_numbers`); `range`
/// is git's size of the PR's range when it could be read; `usage` is
/// each attempt's sessions as `usage::of` counted them; `now_ms` ends a
/// stage still open.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn of(
    t: &Ticket,
    p: Option<&Pipeline>,
    stages: &[String],
    read: &dyn Fn(&Path) -> Option<String>,
    rounds: &dyn Fn(&Path) -> Vec<u32>,
    range: Option<RangeSize>,
    usage: Vec<AttemptUsage>,
    now_ms: u64,
) -> TicketReport {
    let mut r = TicketReport {
        id: t.id.clone(),
        project: t.project.clone(),
        title: t.source.title.clone(),
        state: t.state.label(),
        tickets: 1,
        ..TicketReport::default()
    };
    for d in &t.decisions {
        if let DecisionState::Answered { by, .. } = &d.state {
            *r.answered_by.entry(by.clone()).or_default() += 1;
        }
    }
    for name in stages {
        let mine: Vec<_> = t.attempts_of(name).collect();
        let start = mine.iter().map(|a| a.started_ms).min();
        let end = mine.iter().map(|a| a.ended_ms.unwrap_or(now_ms)).max();
        let waiting_ms = t
            .decisions
            .iter()
            .filter(|d| &d.stage == name)
            .filter_map(|d| match &d.state {
                DecisionState::Answered { at_ms, .. } => Some(at_ms.saturating_sub(d.made_ms)),
                _ => None,
            })
            .sum();
        let nudges: usize = mine
            .iter()
            .map(|a| a.nudges.len() + a.rounds.iter().map(|x| x.nudges.len()).sum::<usize>())
            .sum();
        let mut tokens = BTreeMap::new();
        for a in usage.iter().filter(|a| &a.stage == name) {
            add_models(&mut tokens, &a.models);
        }
        r.stages.push(StageTime {
            stage: name.clone(),
            attempts: u32::try_from(mine.len()).unwrap_or(u32::MAX),
            ms: start.zip(end).map_or(0, |(s, e)| e.saturating_sub(s)),
            waiting_ms,
            nudges: u32::try_from(nudges).unwrap_or(u32::MAX),
            tokens,
        });
    }
    let rolled = crate::usage::view(&t.id, usage);
    r.tokens = rolled.models;
    r.not_counted = rolled.not_counted;
    r.not_found = rolled.not_found;
    r.kind_unknown = rolled.kind_unknown;
    r.usage = rolled.attempts;
    for (lane, _, path) in lane_files(t, p, "plan") {
        if let Some(text) = read(path) {
            r.plans.push(PlanSize {
                lane: lane.map(str::to_owned),
                lines: u32::try_from(text.lines().count()).unwrap_or(u32::MAX),
                bytes: text.len() as u64,
            });
        }
    }
    if !r.plans.is_empty() {
        r.plan_lines = Some(r.plans.iter().fold(0, |n, x| n.saturating_add(x.lines)));
        r.plan_bytes = Some(r.plans.iter().map(|x| x.bytes).sum());
    }
    plan_review(t, read, rounds, &mut r);
    code_review(t, read, &mut r);
    r.rebases = rebases(t);
    for ev in t.attempts.iter().filter_map(|a| a.evidence.as_ref()) {
        r.evidence_files = r
            .evidence_files
            .saturating_add(u32::try_from(ev.files.len()).unwrap_or(u32::MAX));
        r.evidence_bytes += ev.files.iter().map(|f| f.bytes).sum::<u64>();
    }
    r.pr_url = t
        .attempts
        .iter()
        .rev()
        .find_map(|a| a.pr.as_ref().map(|pr| pr.url.clone()));
    r.range = range;
    r.commits = range.map(|g| g.commits).or_else(|| {
        t.attempts.iter().rev().find_map(|a| {
            a.rewrite
                .as_ref()
                .filter(|w| w.after.is_some())
                .map(|w| w.to)
        })
    });
    r
}

/// The plan review rounds of every workflow attempt, from the feedback
/// files beside its reviewed copy. The owner's objection is a round,
/// but its lines are not the reviewer's points.
fn plan_review(
    t: &Ticket,
    read: &dyn Fn(&Path) -> Option<String>,
    rounds: &dyn Fn(&Path) -> Vec<u32>,
    r: &mut TicketReport,
) {
    for a in t
        .attempts
        .iter()
        .filter(|a| a.kind == AttemptKind::Workflow)
    {
        let Some(subject) = a.artifacts.values().next() else {
            continue;
        };
        let mut found = Vec::new();
        for n in rounds(subject) {
            let Some(text) = read(&round_file(subject, n)) else {
                continue;
            };
            if a.revisions.iter().any(|x| x.round == n) {
                found.push(RoundReport {
                    n,
                    new: None,
                    open: 0,
                });
                continue;
            }
            let points = text
                .lines()
                .filter(|l| !l.starts_with(char::is_whitespace) && point_text(l).is_some())
                .count();
            let points = u32::try_from(points).unwrap_or(u32::MAX);
            found.push(RoundReport {
                n,
                new: Some(points),
                open: points,
            });
            r.plan_points += points;
        }
        r.plan_rounds += u32::try_from(found.len()).unwrap_or(u32::MAX);
        r.plan_reviews.push(ReviewReport {
            stage: a.stage.clone(),
            attempt: a.n,
            rounds: found,
        });
    }
}

/// Rebaser runs, plus each lane's last bring-up when no rebaser of that
/// lane ended before it: a bring-up after a rebaser only records the
/// rebaser's work, already counted. A lane keeps only its last bring-up,
/// so earlier clean ones are not counted and this is a floor.
fn rebases(t: &Ticket) -> u32 {
    let rebasers = t.attempts_of(REFRESH).count();
    let clean = t
        .lanes
        .iter()
        .filter_map(|l| Some((l, l.refreshed.as_ref()?)))
        .filter(|(l, r)| {
            !t.attempts_of(REFRESH)
                .any(|a| a.context == l.name && a.ended_ms.is_some_and(|e| e <= r.at_ms))
        })
        .count();
    u32::try_from(rebasers + clean).unwrap_or(u32::MAX)
}

/// Code review points counted by id, never by summing `open_points`,
/// which counts a point again in every round it stays open.
fn code_review(t: &Ticket, read: &dyn Fn(&Path) -> Option<String>, r: &mut TicketReport) {
    // The ids each attempt has seen, so a rerun that carries from it
    // starts from them.
    let mut seen_by: BTreeMap<(String, u32), BTreeSet<String>> = BTreeMap::new();
    for a in t.attempts.iter().filter(|a| a.kind == AttemptKind::Review) {
        let mut seen = a
            .carried_from
            .as_ref()
            .and_then(|from| seen_by.get(from).cloned())
            .unwrap_or_default();
        let mut rounds = Vec::new();
        for round in &a.rounds {
            if round.implementer.is_some() {
                r.fix_passes += 1;
            }
            let text = round.feedback.as_deref().and_then(read);
            let new = text.map(|text| {
                let mut new = 0u32;
                let listed = open_points_of(&text)
                    .into_iter()
                    .chain(section_points(&text, LEFT_HEADING));
                for (id, _) in listed {
                    let id = unqualified(&id).unwrap_or(&id).to_owned();
                    if seen.insert(id.clone()) {
                        new += 1;
                        *r.code_points_by_reviewer
                            .entry(reviewer_of(&id).to_owned())
                            .or_default() += 1;
                    }
                }
                new
            });
            if new.is_none() {
                r.code_incomplete = true;
            }
            r.code_points += new.unwrap_or(0);
            rounds.push(RoundReport {
                n: round.n,
                new,
                open: round.open_points,
            });
        }
        r.code_rounds += u32::try_from(rounds.len()).unwrap_or(u32::MAX);
        r.code_reviews.push(ReviewReport {
            stage: a.stage.clone(),
            attempt: a.n,
            rounds,
        });
        seen_by.insert((a.stage.clone(), a.n), seen);
    }
}

/// Every ticket's numbers added up, as one row.
#[must_use]
pub fn total(reports: &[TicketReport]) -> TicketReport {
    let mut sum = TicketReport::default();
    let mut stages: BTreeMap<String, StageTime> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for r in reports {
        sum.tickets += r.tickets;
        for s in &r.stages {
            if !order.contains(&s.stage) {
                order.push(s.stage.clone());
            }
            let e = stages.entry(s.stage.clone()).or_insert_with(|| StageTime {
                stage: s.stage.clone(),
                ..StageTime::default()
            });
            e.attempts += s.attempts;
            e.nudges += s.nudges;
            e.ms += s.ms;
            e.waiting_ms += s.waiting_ms;
            add_models(&mut e.tokens, &s.tokens);
        }
        add_models(&mut sum.tokens, &r.tokens);
        sum.cost.micro_usd += r.cost.micro_usd;
        sum.cost.priced += r.cost.priced;
        union(&mut sum.cost.unpriced, &r.cost.unpriced);
        union(&mut sum.cost.partial, &r.cost.partial);
        sum.not_counted += r.not_counted;
        sum.not_found += r.not_found;
        sum.kind_unknown += r.kind_unknown;
        sum.plan_lines = add(sum.plan_lines, r.plan_lines);
        sum.plan_bytes = add(sum.plan_bytes, r.plan_bytes);
        sum.plan_rounds += r.plan_rounds;
        sum.plan_points += r.plan_points;
        sum.code_rounds += r.code_rounds;
        sum.code_points += r.code_points;
        for (who, n) in &r.code_points_by_reviewer {
            *sum.code_points_by_reviewer.entry(who.clone()).or_default() += n;
        }
        for (who, n) in &r.answered_by {
            *sum.answered_by.entry(who.clone()).or_default() += n;
        }
        sum.code_incomplete |= r.code_incomplete;
        sum.fix_passes += r.fix_passes;
        sum.rebases += r.rebases;
        sum.evidence_files += r.evidence_files;
        sum.evidence_bytes += r.evidence_bytes;
        sum.commits = add(sum.commits, r.commits);
        if let Some(g) = r.range {
            let s = sum.range.get_or_insert_with(RangeSize::default);
            s.commits += g.commits;
            s.files += g.files;
            s.insertions += g.insertions;
            s.deletions += g.deletions;
        }
    }
    sum.stages = order
        .into_iter()
        .filter_map(|name| stages.remove(&name))
        .collect();
    sum
}

/// `from`'s names not yet in `into`, appended in order.
fn union(into: &mut Vec<String>, from: &[String]) {
    for name in from {
        if !into.contains(name) {
            into.push(name.clone());
        }
    }
}

/// Every model's tokens added into one.
#[must_use]
pub fn all_models(models: &BTreeMap<String, Tokens>) -> Tokens {
    let mut all = Tokens::default();
    for t in models.values() {
        all.add(t);
    }
    all
}

fn add<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, None) => a,
        (None, b) => b,
    }
}

/// `YYYY-MM-DD` as milliseconds at its UTC midnight.
#[must_use]
pub fn parse_date(text: &str) -> Option<u64> {
    let mut parts = text.trim().splitn(3, '-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    u64::try_from(days).ok().map(|days| days * 86_400_000)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard
/// Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::scheduler::new_attempt;
    use crate::ticket::{
        Attempt, AttemptState, LaneRecord, PullRequestRecord, ReviewRound, ReviewerResult,
        ReviewerRun, Rewrite, RoundState,
    };

    fn files(map: &[(&str, &str)]) -> impl Fn(&Path) -> Option<String> {
        let map: BTreeMap<PathBuf, String> = map
            .iter()
            .map(|(p, t)| (PathBuf::from(p), (*t).to_owned()))
            .collect();
        move |p: &Path| map.get(p).cloned()
    }

    /// The round numbers `plan_round_numbers` would list among the
    /// paths of `map`.
    fn listed_in(map: &[(&str, &str)]) -> impl Fn(&Path) -> Vec<u32> {
        let paths: Vec<PathBuf> = map.iter().map(|(p, _)| PathBuf::from(p)).collect();
        move |subject: &Path| {
            round_numbers(
                subject,
                paths
                    .iter()
                    .filter(|p| p.parent() == subject.parent())
                    .filter_map(|p| p.file_name()?.to_str()),
            )
        }
    }

    fn none(_: &Path) -> Vec<u32> {
        Vec::new()
    }

    fn attempt(stage: &str, n: u32, kind: AttemptKind, started: u64, ended: u64) -> Attempt {
        Attempt {
            ended_ms: Some(ended),
            ..new_attempt(
                stage,
                n,
                "backend",
                kind,
                AttemptState::Complete,
                BTreeMap::new(),
                started,
            )
        }
    }

    fn round(n: u32, state: RoundState, open: u32, feedback: &str, fixed: bool) -> ReviewRound {
        ReviewRound {
            n,
            base: "base0000".into(),
            head: format!("head000{n}"),
            reviewers: ["correctness", "style"]
                .iter()
                .map(|name| ReviewerRun {
                    name: (*name).into(),
                    kind: "claude".into(),
                    dir: "/d".into(),
                    feedback: "/d/f.md".into(),
                    session: None,
                    launched: true,
                    stop_at_ms: None,
                    polls_since_stop: 0,
                    settle: None,
                    result: Some(ReviewerResult::Findings),
                    group: None,
                })
                .collect(),
            state,
            feedback: Some(feedback.into()),
            open_points: open,
            fix_authorised: fixed,
            implementer: fixed.then(|| "impl".to_owned()),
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

    fn lane() -> LaneRecord {
        LaneRecord {
            name: "backend".into(),
            worktree: "/wt".into(),
            branch: "dispatch/34-x".into(),
            project: None,
            chosen: true,
            setup_done: true,
            base_sha: Some("base0000".into()),
            refreshed: None,
            pushed: None,
            conflict: None,
            removed: false,
        }
    }

    fn stages() -> Vec<String> {
        ["plan", "review-plan", "implement", "review-code", "merge"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    }

    /// A ticket shaped like a small closed one: one plan point over two
    /// rounds, one style point in code review, folded to one commit.
    fn closed_ticket() -> Ticket {
        let mut t = crate::ticket::blank();
        t.lanes.push(lane());
        let mut plan = attempt("plan", 1, AttemptKind::Agent, 0, 1_000);
        plan.artifacts
            .insert("plan".into(), "/t/plan/plan.md".into());
        let mut review_plan = attempt("review-plan", 1, AttemptKind::Workflow, 1_000, 5_000);
        review_plan
            .artifacts
            .insert("plan".into(), "/t/review-plan/plan.md".into());
        let implement = attempt("implement", 1, AttemptKind::Agent, 5_000, 9_000);
        let mut code = attempt("review-code", 1, AttemptKind::Review, 9_000, 20_000);
        code.rounds = vec![
            round(1, RoundState::Fixed, 1, "/t/rc/r1.md", true),
            round(2, RoundState::Converged, 0, "/t/rc/r2.md", false),
        ];
        code.rewrite = Some(Rewrite {
            mode: crate::history::Commits::Fold,
            before: "head0002".into(),
            after: Some("fold0001".into()),
            from: 2,
            to: 1,
            skipped: None,
            stale: Vec::new(),
            message: None,
            author: None,
            at_ms: 20_000,
        });
        let mut merge = attempt("merge", 1, AttemptKind::GateOnly, 20_000, 30_000);
        merge.pr = Some(PullRequestRecord {
            provider: "github".into(),
            repo: "o/r".into(),
            number: 35,
            url: "https://example.com/pull/35".into(),
            head: "fold0001".into(),
            checks: "merged".into(),
            checked_ms: 0,
            error_since_ms: None,
            merge_commit: None,
            checks_read: Vec::new(),
        });
        t.attempts = vec![plan, review_plan, implement, code, merge];
        t
    }

    /// A conflicting rebase is one rebaser run and the bring-up after
    /// it, counted once; a lane brought up with no rebaser counts too.
    #[test]
    fn a_rebase_and_the_bring_up_after_it_count_once() {
        let mut t = closed_ticket();
        let refreshed = |at_ms| crate::ticket::Refreshed {
            from: "base0000".into(),
            to: "base0001".into(),
            commits: true,
            notes: None,
            at_ms,
            conflict: None,
            after: None,
        };
        let mut rebased = lane();
        rebased.refreshed = Some(refreshed(12_000));
        let mut clean = lane();
        clean.name = "frontend".into();
        clean.refreshed = Some(refreshed(15_000));
        t.lanes = vec![rebased, clean];
        t.attempts
            .push(attempt(REFRESH, 1, AttemptKind::Agent, 10_000, 11_000));
        let r = of(
            &t,
            None,
            &stages(),
            &files(&[]),
            &none,
            None,
            Vec::new(),
            99_000,
        );
        assert_eq!(r.rebases, 2);
    }

    const PLAN_ROUND_1: &str = "# Feedback\n\n1. Name the lock order.\n   - an indented aside\n";
    const CODE_ROUND_1: &str = "## Open\n\n- r1/style-1 (style): rename tmp\n";
    const CODE_ROUND_2: &str = "## Left to the merge\n\n- r1/style-1 (style): rename tmp\n";

    #[test]
    fn a_per_lane_plan_is_sized_per_lane_and_summed() {
        let p = crate::pipeline::two_lanes(
            r#"
[[stages]]
name = "plan"
operator = "agent"
context = "each"
writes = ["plan"]
prompt = "Write {plan}."
"#,
        );
        let mut t = crate::ticket::blank();
        for name in ["A", "B"] {
            t.lanes.push(LaneRecord {
                name: name.into(),
                ..lane()
            });
            t.attempts.push(new_attempt(
                "plan",
                1,
                name,
                AttemptKind::Agent,
                AttemptState::Complete,
                BTreeMap::from([("plan".to_owned(), PathBuf::from(format!("/{name}.md")))]),
                0,
            ));
        }
        let read = files(&[("/A.md", "a\nb\n"), ("/B.md", "c\n")]);
        let r = of(&t, Some(&p), &[], &read, &none, None, Vec::new(), 0);
        let size = |lane: &str, lines, bytes| PlanSize {
            lane: Some(lane.into()),
            lines,
            bytes,
        };
        assert_eq!(r.plans, [size("A", 2, 4), size("B", 1, 2)]);
        assert_eq!((r.plan_lines, r.plan_bytes), (Some(3), Some(6)));
        // A total keeps the sums and lists no lanes.
        let sum = total(&[r]);
        assert_eq!((sum.plan_lines, sum.plans.len()), (Some(3), 0));
    }

    #[test]
    fn a_closed_ticket_counts_plan_and_code_points_once_each() {
        let t = closed_ticket();
        let docs = [
            // The plan a later stage reads is the reviewed copy.
            ("/t/review-plan/plan.md", "# plan\nsteps\nmore\n"),
            ("/t/review-plan/plan.feedback-1.md", PLAN_ROUND_1),
            (
                "/t/review-plan/plan.feedback-2.md",
                "No further feedback.\n",
            ),
            ("/t/rc/r1.md", CODE_ROUND_1),
            ("/t/rc/r2.md", CODE_ROUND_2),
        ];
        let (read, listed) = (files(&docs), listed_in(&docs));
        let range = RangeSize {
            commits: 1,
            files: 3,
            insertions: 40,
            deletions: 2,
        };
        let r = of(
            &t,
            None,
            &stages(),
            &read,
            &listed,
            Some(range),
            Vec::new(),
            99_000,
        );
        assert_eq!((r.plan_lines, r.plan_bytes), (Some(3), Some(18)));
        assert_eq!(
            r.plans,
            [PlanSize {
                lane: None,
                lines: 3,
                bytes: 18
            }]
        );
        assert_eq!((r.plan_rounds, r.plan_points), (2, 1));
        assert_eq!((r.code_rounds, r.code_points), (2, 1));
        assert_eq!(
            r.code_points_by_reviewer,
            BTreeMap::from([("style".into(), 1)])
        );
        assert!(!r.code_incomplete);
        assert_eq!(r.fix_passes, 1);
        assert_eq!(r.commits, Some(1));
        assert_eq!(r.pr_url.as_deref(), Some("https://example.com/pull/35"));
        assert_eq!(r.stages[3].ms, 11_000);
        assert_eq!(
            pr_range(&t),
            Some(("backend".into(), "base0000".into(), "fold0001".into()))
        );

        let r = of(
            &t,
            None,
            &stages(),
            &read,
            &listed,
            None,
            Vec::new(),
            99_000,
        );
        assert_eq!(r.commits, Some(1), "the rewrite's count when git has none");
        assert_eq!(r.range, None);
    }

    /// A round from the app's notes box has no file and is skipped,
    /// and the owner's objection is a round with no reviewer points.
    #[test]
    fn plan_rounds_are_listed_past_a_gap_and_the_owners_round_has_no_points() {
        let mut t = closed_ticket();
        let review = t
            .attempts
            .iter_mut()
            .find(|a| a.kind == AttemptKind::Workflow)
            .unwrap();
        review.revisions.push(crate::ticket::Revision {
            round: 3,
            by: "you".into(),
            at_ms: 1,
        });
        let docs = [
            ("/t/review-plan/plan.md", "# plan\n"),
            ("/t/review-plan/plan.feedback-1.md", PLAN_ROUND_1),
            (
                "/t/review-plan/plan.feedback-3.md",
                "# The owner's objection\n\n1. Step 3 deletes data.\n2. And more.\n",
            ),
            ("/t/review-plan/plan.feedback-4.md", PLAN_ROUND_1),
            ("/t/review-plan/plan.feedback-x.md", PLAN_ROUND_1),
            ("/t/other.feedback-2.md", PLAN_ROUND_1),
        ];
        let r = of(
            &t,
            None,
            &stages(),
            &files(&docs),
            &listed_in(&docs),
            None,
            Vec::new(),
            99_000,
        );
        let rounds = &r.plan_reviews[0].rounds;
        assert_eq!(rounds.iter().map(|x| x.n).collect::<Vec<_>>(), [1, 3, 4]);
        assert_eq!((rounds[1].new, rounds[1].open), (None, 0));
        assert_eq!((r.plan_rounds, r.plan_points), (3, 2));
    }

    #[test]
    fn plan_round_numbers_are_read_off_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let subject = dir.path().join("plan.md");
        for name in [
            "plan.feedback-4.md",
            "plan.feedback-1.md",
            "plan.feedback-3.md",
            "plan.response-2.md",
            "notes.feedback-2.md",
        ] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        assert_eq!(plan_round_numbers(&subject), [1, 3, 4]);
        assert!(plan_round_numbers(&dir.path().join("gone/plan.md")).is_empty());
    }

    /// A point carried open through a later round, and into a rerun
    /// that continues the attempt, is still one point.
    #[test]
    fn a_carried_point_counts_once() {
        let mut t = crate::ticket::blank();
        t.lanes.push(lane());
        let mut first = attempt("review-code", 1, AttemptKind::Review, 0, 10);
        first.rounds = vec![
            round(1, RoundState::Fixed, 2, "/r1.md", true),
            round(2, RoundState::Fixed, 1, "/r2.md", true),
            round(3, RoundState::Converged, 0, "/r3.md", false),
        ];
        let mut rerun = attempt("review-code", 2, AttemptKind::Review, 20, 30);
        rerun.carried_from = Some(("review-code".into(), 1));
        rerun.rounds = vec![round(1, RoundState::Fixed, 1, "/a2r1.md", true)];
        t.attempts = vec![first, rerun];
        let read = files(&[
            (
                "/r1.md",
                "## Open\n\n- r1/style-1 (style): rename\n- r1/correctness-1 (correctness): race\n",
            ),
            ("/r2.md", "## Open\n\n- r1/style-1 (style): rename\n"),
            ("/r3.md", "No open points.\n"),
            ("/a2r1.md", "## Open\n\n- a1/r1/style-1 (style): rename\n"),
        ]);
        let r = of(&t, None, &stages(), &read, &none, None, Vec::new(), 50);
        assert_eq!(r.code_points, 2);
        assert_eq!(
            r.code_points_by_reviewer,
            BTreeMap::from([("correctness".into(), 1), ("style".into(), 1)])
        );
        let rounds = &r.code_reviews[0].rounds;
        assert_eq!((rounds[1].new, rounds[1].open), (Some(0), 1));
        assert_eq!(r.code_reviews[1].rounds[0].new, Some(0));
        let total = total(&[r.clone(), r]);
        assert_eq!((total.tickets, total.code_points), (2, 4));
    }

    /// A resolution review is code review work on the branch: its round,
    /// its point and its fix count in the totals, and it is listed under
    /// its own stage.
    #[test]
    fn a_resolution_pass_counts_in_the_code_review_totals() {
        let mut t = crate::ticket::blank();
        t.lanes.push(lane());
        let mut code = attempt("review-code", 1, AttemptKind::Review, 0, 10);
        code.rounds = vec![round(1, RoundState::Converged, 0, "/rc1.md", false)];
        let mut pass = attempt(crate::scheduler::RESOLUTION, 1, AttemptKind::Review, 20, 30);
        pass.rounds = vec![round(1, RoundState::Fixed, 1, "/res1.md", true)];
        t.attempts = vec![code, pass];
        let read = files(&[
            ("/rc1.md", "No open points.\n"),
            (
                "/res1.md",
                "## Open\n\n- r1/correctness-1 (correctness): the base's guard is gone\n",
            ),
        ]);
        let r = of(&t, None, &stages(), &read, &none, None, Vec::new(), 50);
        assert_eq!((r.code_rounds, r.code_points, r.fix_passes), (2, 1, 1));
        assert_eq!(
            r.code_points_by_reviewer,
            BTreeMap::from([("correctness".into(), 1)])
        );
        assert_eq!(r.code_reviews[1].stage, "resolution");
        assert_eq!(r.code_reviews[1].rounds[0].new, Some(1));
    }

    #[test]
    fn a_round_without_its_file_marks_the_count_incomplete() {
        let mut t = crate::ticket::blank();
        let mut a = attempt("review-code", 1, AttemptKind::Review, 0, 10);
        a.rounds = vec![round(1, RoundState::Fixed, 1, "/gone.md", true)];
        t.attempts = vec![a];
        let r = of(
            &t,
            None,
            &stages(),
            &files(&[]),
            &none,
            None,
            Vec::new(),
            50,
        );
        assert!(r.code_incomplete);
        assert_eq!(r.code_reviews[0].rounds[0].new, None);
    }

    #[test]
    fn answers_are_counted_by_who_gave_them() {
        let mut t = closed_ticket();
        let answered = |id: &str, by: &str| crate::ticket::Decision {
            id: id.into(),
            stage: "plan".into(),
            name: "finalize".into(),
            kind: crate::ticket::DecisionKind::Permission,
            question: String::new(),
            options: vec!["finalize".into()],
            recommendation: None,
            attempt: None,
            state: DecisionState::Answered {
                answer: "finalize".into(),
                note: None,
                by: by.into(),
                at_ms: 1,
                acted: true,
            },
            made_ms: 0,
            refusals: Vec::new(),
        };
        t.decisions = vec![
            answered("d1", "you"),
            answered("d2", "supervisor"),
            answered("d3", "supervisor"),
        ];
        let r = of(&t, None, &[], &|_| None, &none, None, Vec::new(), 0);
        assert_eq!(r.answered_by.get("you"), Some(&1));
        assert_eq!(r.answered_by.get("supervisor"), Some(&2));
        let sum = total(&[r.clone(), r]);
        assert_eq!(sum.answered_by.get("supervisor"), Some(&4));
    }

    fn tokens(output: u64) -> BTreeMap<String, Tokens> {
        BTreeMap::from([(
            "claude-opus-5-5".to_owned(),
            Tokens {
                output,
                messages: 1,
                ..Tokens::default()
            },
        )])
    }

    fn counted(stage: &str, output: u64, source: dispatch_control::UsageSource) -> AttemptUsage {
        AttemptUsage {
            stage: stage.into(),
            n: 1,
            context: "backend".into(),
            models: tokens(output),
            sessions: vec![dispatch_control::SessionUsage {
                role: "agent".into(),
                source,
                models: tokens(output),
                ..Default::default()
            }],
        }
    }

    /// Each stage carries its attempts' tokens by model, the ticket all
    /// of them, and the sessions without tokens are counted by source.
    #[test]
    fn usage_lands_on_its_stages_and_the_ticket_and_totals_add_it() {
        use dispatch_control::UsageSource;
        let t = closed_ticket();
        let usage = vec![
            counted("plan", 10, UsageSource::Transcript),
            counted("implement", 5, UsageSource::Record),
            AttemptUsage {
                sessions: vec![
                    dispatch_control::SessionUsage {
                        source: UsageSource::NotCounted,
                        ..Default::default()
                    },
                    dispatch_control::SessionUsage {
                        source: UsageSource::NotFound,
                        ..Default::default()
                    },
                ],
                ..counted("review-code", 0, UsageSource::KindUnknown)
            },
        ];
        let r = of(&t, None, &stages(), &files(&[]), &none, None, usage, 99_000);
        let stage = |name: &str| r.stages.iter().find(|s| s.stage == name).unwrap();
        assert_eq!(stage("plan").tokens["claude-opus-5-5"].output, 10);
        assert_eq!(stage("implement").tokens["claude-opus-5-5"].output, 5);
        assert!(stage("merge").tokens.is_empty());
        assert_eq!(r.tokens["claude-opus-5-5"].output, 15);
        assert_eq!((r.not_counted, r.not_found, r.kind_unknown), (1, 1, 0));
        assert_eq!(r.usage.len(), 3);
        let sum = total(&[r.clone(), r]);
        assert_eq!(sum.tokens["claude-opus-5-5"].output, 30);
        assert_eq!(sum.tokens["claude-opus-5-5"].messages, 6);
        let plan = sum.stages.iter().find(|s| s.stage == "plan").unwrap();
        assert_eq!(plan.tokens["claude-opus-5-5"].output, 20);
        assert_eq!((sum.not_counted, sum.not_found), (2, 2));
        assert_eq!(all_models(&sum.tokens).output, 30);
    }

    #[test]
    fn a_date_is_its_utc_midnight() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2026-10-04"), Some(1_791_072_000_000));
        assert_eq!(parse_date("2000-03-01"), Some(951_868_800_000));
        assert_eq!(parse_date("2026-13-01"), None);
        assert_eq!(parse_date("yesterday"), None);
    }

    fn counts(input: u64, output: u64, write: u64, write_1h: u64, read: u64) -> Tokens {
        Tokens {
            input,
            output,
            cache_write: write,
            cache_write_1h: write_1h,
            cache_read: read,
            messages: 1,
        }
    }

    fn models(rows: &[(&str, Tokens)]) -> BTreeMap<String, Tokens> {
        rows.iter().map(|(m, t)| ((*m).to_owned(), *t)).collect()
    }

    fn two(input: f64, output: f64) -> Rate {
        Rate {
            input,
            output,
            cache: None,
        }
    }

    #[test]
    fn a_five_field_row_prices_every_kind_and_the_five_minute_write_is_what_the_hour_leaves() {
        let t = models(&[(
            "claude-sonnet-5-5",
            counts(1_000_000, 1_000_000, 1_000_000, 400_000, 1_000_000),
        )]);
        let cost = price(&t, &default_rates());
        // 2 + 10 + 0.6 * 2.5 + 0.4 * 4 + 0.1 dollars.
        assert_eq!(cost.micro_usd, 15_200_000);
        assert_eq!(cost.priced, 1);
        assert!(cost.unpriced.is_empty() && cost.partial.is_empty());
    }

    #[test]
    fn a_two_field_row_counts_cache_at_zero_and_names_the_model_only_when_it_cached() {
        let rates = BTreeMap::from([
            ("m".to_owned(), two(3.0, 15.0)),
            ("n".to_owned(), two(3.0, 15.0)),
        ]);
        let t = models(&[
            ("m", counts(1_000_000, 1_000_000, 1_000_000, 0, 1_000_000)),
            ("n", counts(1_000_000, 0, 0, 0, 0)),
        ]);
        let cost = price(&t, &rates);
        assert_eq!(cost.micro_usd, 21_000_000);
        assert_eq!(cost.priced, 2);
        assert_eq!(cost.partial, ["m"]);
    }

    #[test]
    fn a_model_with_no_row_is_named_and_the_others_still_sum() {
        let t = models(&[
            ("claude-fable-5-1", counts(1_000, 1_000, 0, 0, 0)),
            ("claude-opus-5-5", counts(1_000_000, 0, 0, 0, 0)),
        ]);
        let cost = price(&t, &default_rates());
        assert_eq!(cost.micro_usd, 4_000_000);
        assert_eq!(cost.priced, 1);
        assert_eq!(cost.unpriced, ["claude-fable-5-1"]);

        let only = models(&[("claude-fable-5-1", counts(1_000, 1_000, 0, 0, 0))]);
        let cost = price(&only, &default_rates());
        assert_eq!(cost.priced, 0);
        assert_eq!(cost.micro_usd, 0);
    }

    #[test]
    fn a_project_row_replaces_its_models_default_only_and_ids_match_exactly() {
        let project = BTreeMap::from([
            ("claude-opus-5-5".to_owned(), two(15.0, 75.0)),
            ("claude-sonnet-5".to_owned(), two(3.0, 15.0)),
        ]);
        let rates = rates_with(&project);
        assert_eq!(rates["claude-opus-5-5"], two(15.0, 75.0));
        assert_eq!(
            rates["claude-sonnet-5-5"],
            default_rates()["claude-sonnet-5-5"]
        );
        assert_eq!(
            rates["claude-haiku-5-5"],
            default_rates()["claude-haiku-5-5"]
        );
        let t = models(&[("claude-sonnet-5-5", counts(1_000_000, 0, 0, 0, 0))]);
        assert_eq!(price(&t, &rates).micro_usd, 2_000_000);
    }

    #[test]
    fn the_defaults_are_the_three_current_models_with_five_fields_each() {
        let rates = default_rates();
        assert_eq!(
            rates.keys().collect::<Vec<_>>(),
            ["claude-haiku-5-5", "claude-opus-5-5", "claude-sonnet-5-5"]
        );
        assert!(rates.values().all(|r| r.cache.is_some()));
    }

    #[test]
    fn a_total_sums_the_cost_and_names_each_model_once() {
        let a = TicketReport {
            cost: Cost {
                micro_usd: 1_500_000,
                priced: 1,
                unpriced: vec!["claude-fable-5-1".into()],
                partial: vec![],
            },
            ..TicketReport::default()
        };
        let b = TicketReport {
            cost: Cost {
                micro_usd: 250_000,
                priced: 2,
                unpriced: vec!["claude-fable-5-1".into(), "x".into()],
                partial: vec!["y".into()],
            },
            ..TicketReport::default()
        };
        let sum = total(&[a, b]).cost;
        assert_eq!(sum.micro_usd, 1_750_000);
        assert_eq!(sum.priced, 3);
        assert_eq!(sum.unpriced, ["claude-fable-5-1", "x"]);
        assert_eq!(sum.partial, ["y"]);
    }

    #[test]
    fn a_cost_labels_each_shape() {
        let figure = Cost {
            micro_usd: 18_424_999,
            priced: 2,
            ..Cost::default()
        };
        assert_eq!(figure.label(), "$18.42 estimate");
        assert!(!figure.short());
        let partial = Cost {
            unpriced: vec!["claude-fable-5-1".into()],
            partial: vec!["claude-opus-5-5".into()],
            ..figure.clone()
        };
        assert_eq!(
            partial.label(),
            "$18.42 estimate, partial: no rate for claude-fable-5-1; cache not priced for claude-opus-5-5"
        );
        assert!(partial.short());
        let none_priced = Cost {
            unpriced: vec!["claude-fable-5-1".into()],
            ..Cost::default()
        };
        assert_eq!(
            none_priced.label(),
            "not priced: no rate for claude-fable-5-1"
        );
        assert_eq!(Cost::default().label(), "none counted");
        assert_eq!(
            Cost {
                micro_usd: 5_000,
                priced: 1,
                ..Cost::default()
            }
            .dollars(),
            "$0.01"
        );
    }
}
