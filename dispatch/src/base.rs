//! A ticket taken on a base other than its pipeline's (`take --base`):
//! the spellings take accepts, where a context's base is read, and the
//! verdict on a recorded base that moved, merged or went away. Pure: the
//! scheduler reads git and the provider and hands the readings in.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::pipeline::{Lane, Pipeline};
use crate::ticket::{BaseKind, PullRequestSource, Ticket, TicketBase};

/// The decision asked when a recorded base moved, merged or went away.
pub const BASE: &str = "base";

/// The key of the tree and of every lane without a repository of its
/// own: they share the tree's branch, so they share one base.
pub const ROOT: &str = "root";

/// The prefix of a commit base: `--base commit:<sha>`.
const COMMIT: &str = "commit:";

/// The key a lane's base is recorded under: its name for a lane with a
/// repository of its own, else `root`.
#[must_use]
pub fn key_of(lane: &Lane) -> &str {
    if lane.repo.is_some() {
        &lane.name
    } else {
        ROOT
    }
}

/// The key for a context named by lane, or the tree's for none.
#[must_use]
pub fn key_for<'a>(p: &'a Pipeline, lane: Option<&'a str>) -> &'a str {
    lane.and_then(|l| p.lane(l)).map_or(ROOT, key_of)
}

/// The branch the pipeline gives a key: a lane's own `base` (its
/// project's when it pins a commit, since a pull request needs a
/// branch), or the project's for `root`.
#[must_use]
pub fn pipeline_branch(p: &Pipeline, lane: Option<&Lane>) -> String {
    match lane {
        Some(l) if l.repo.is_some() && p.lane_pin(l).is_none() => p.lane_base(l).to_owned(),
        _ => p.project.base.clone(),
    }
}

/// The remote a key's base lives on.
#[must_use]
pub fn remote_of<'a>(p: &'a Pipeline, lane: Option<&'a Lane>) -> &'a str {
    match lane {
        Some(l) if l.repo.is_some() => p.lane_remote(l),
        _ => &p.project.remote,
    }
}

/// The base recorded for a lane's key, if take recorded one.
#[must_use]
pub fn recorded<'a>(t: &'a Ticket, lane: &Lane) -> Option<&'a TicketBase> {
    t.bases.get(key_of(lane))
}

/// What a recorded base is cut from and brought up to: the commit for
/// `Commit`, else `<remote>/<name>`.
#[must_use]
pub fn start_of(p: &Pipeline, lane: Option<&Lane>, base: &TicketBase) -> String {
    match base.kind {
        BaseKind::Commit => base.name.clone(),
        BaseKind::Branch | BaseKind::Pr => format!("{}/{}", remote_of(p, lane), base.name),
    }
}

/// What a lane starts from: its recorded base, else the pipeline's
/// (`Pipeline::lane_start` for a lane with a repository, the project's
/// base for any other).
#[must_use]
pub fn lane_start(t: &Ticket, p: &Pipeline, lane: &Lane) -> String {
    match recorded(t, lane) {
        Some(base) => start_of(p, Some(lane), base),
        None if lane.repo.is_some() => p.lane_start(lane),
        None => format!("{}/{}", p.project.remote, p.project.base),
    }
}

/// What the tree starts from: the `root` base, else the project's.
#[must_use]
pub fn tree_start(t: &Ticket, p: &Pipeline) -> String {
    t.bases.get(ROOT).map_or_else(
        || format!("{}/{}", p.project.remote, p.project.base),
        |b| start_of(p, None, b),
    )
}

/// The branch a context's pull request goes into, `{base.branch}`: the
/// recorded branch, else the pipeline's. A commit base has no branch,
/// so it is the pipeline's too.
#[must_use]
pub fn pr_branch(t: &Ticket, p: &Pipeline, lane: Option<&str>) -> String {
    let def = lane.and_then(|l| p.lane(l));
    match t.bases.get(key_for(p, lane)) {
        Some(b) if b.follows() => b.name.clone(),
        _ => pipeline_branch(p, def),
    }
}

/// The pull request spec of a `--base` value spelled `pr <spec>`;
/// `None` for any other value.
#[must_use]
pub fn pr_spec(arg: &str) -> Option<&str> {
    arg.strip_prefix("pr ").map(str::trim)
}

/// The bases a take records, by key, from its `--base` values. A `pr
/// <spec>` value is read through `read_pr`, which refuses a pull request
/// that is not open. A value equal to the lane's pipeline base records
/// nothing, so a take without `--base` and one that names the pipeline's
/// own base make the same record.
pub fn parse(
    p: &Pipeline,
    args: &[String],
    mut read_pr: impl FnMut(&str) -> Result<PullRequestSource>,
) -> Result<BTreeMap<String, TicketBase>> {
    let mut every: Option<TicketBase> = None;
    let mut by_lane: BTreeMap<String, TicketBase> = BTreeMap::new();
    for arg in args {
        let (lane, base) = if let Some(spec) = pr_spec(arg) {
            if spec.contains(':') {
                bail!(
                    "--base pr {spec}: a base pull request must be on the lane's own remote, since a pull request can only be opened against a branch there"
                );
            }
            let pr = read_pr(spec)?;
            (
                Some(pr.lane.clone()),
                TicketBase::new(BaseKind::Pr, &pr.branch, Some(pr.number)),
            )
        } else {
            let (lane, value) = match arg.split_once('=') {
                Some((lane, value)) if p.lane(lane).is_some() => (Some(lane.to_owned()), value),
                _ => (None, arg.as_str()),
            };
            let base = value_base(p, lane.as_deref(), value)?;
            (lane, base)
        };
        match lane {
            Some(lane) => {
                if p.lane(&lane).is_none() {
                    let names: Vec<&str> = p.lanes.iter().map(|l| l.name.as_str()).collect();
                    bail!(
                        "--base: the pipeline has no lane {lane:?}; its lanes are {}",
                        names.join(", ")
                    );
                }
                if by_lane.insert(lane.clone(), base).is_some() {
                    bail!("--base names lane {lane} twice");
                }
            }
            None => {
                if every.replace(base).is_some() {
                    bail!(
                        "--base without a lane is given twice; name each lane as <lane>=<branch>"
                    );
                }
            }
        }
    }
    let mut bases: BTreeMap<String, TicketBase> = BTreeMap::new();
    let mut root: Option<(&str, &TicketBase)> = None;
    for lane in &p.lanes {
        let Some(base) = by_lane.get(&lane.name).or(every.as_ref()) else {
            continue;
        };
        if lane.repo.is_none() {
            match root {
                Some((other, had)) if (had.kind, &had.name) != (base.kind, &base.name) => bail!(
                    "--base: lanes {other} and {} share the project's branch, so they take one base, not {} and {}",
                    lane.name,
                    had.label(),
                    base.label()
                ),
                Some(_) => {}
                None => root = Some((&lane.name, base)),
            }
        }
        if base.kind != BaseKind::Commit && base.name == pipeline_branch(p, Some(lane)) {
            continue;
        }
        if base.kind == BaseKind::Commit && p.lane_pin(lane) == Some(base.name.as_str()) {
            continue;
        }
        bases.insert(key_of(lane).to_owned(), base.clone());
    }
    Ok(bases)
}

/// A branch or `commit:<sha>` value, checked.
fn value_base(p: &Pipeline, lane: Option<&str>, value: &str) -> Result<TicketBase> {
    if let Some(sha) = value.strip_prefix(COMMIT) {
        if sha.len() < 7 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("--base {value}: a commit is at least 7 hex digits");
        }
        return Ok(TicketBase::new(BaseKind::Commit, sha, None));
    }
    if value.is_empty() {
        bail!("--base is empty");
    }
    if value.starts_with('-') {
        bail!("--base {value}: a branch does not start with -");
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("--base {value:?} holds a space or a control character");
    }
    let def = lane.and_then(|l| p.lane(l));
    let mut remotes: Vec<&str> = vec![&p.project.remote];
    remotes.extend(p.project.remotes.keys().map(String::as_str));
    for l in &p.lanes {
        if lane.is_none() || def.is_some_and(|d| d.name == l.name) {
            remotes.push(p.lane_remote(l));
            remotes.extend(l.remotes.keys().map(String::as_str));
        }
    }
    if let Some(remote) = remotes.iter().find(|r| {
        value
            .strip_prefix(**r)
            .is_some_and(|rest| rest.starts_with('/'))
    }) {
        bail!(
            "--base {value}: name the branch without its remote ({})",
            &value[remote.len() + 1..]
        );
    }
    Ok(TicketBase::new(BaseKind::Branch, value, None))
}

/// The base's own pull request, as the provider told it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// Not merged (open, closed, or none at all), or not looked for.
    NotMerged,
    /// It merged into `into`, from `head`.
    Merged {
        number: u64,
        into: String,
        head: String,
    },
    /// The provider could not be read.
    Unreadable(String),
}

/// What the stage-start refresh, or the merge watch, read about a
/// recorded branch or pull-request base.
#[derive(Debug, Clone)]
pub struct Reading<'a> {
    pub base: &'a TicketBase,
    /// The lane's `base_sha`.
    pub base_sha: Option<&'a str>,
    /// The branch the pipeline gives the context.
    pub pipeline_base: &'a str,
    /// What `<remote>/<name>` names after a fetch with `--prune`; `None`
    /// once the branch is deleted.
    pub head: Option<&'a str>,
    /// The base's own pull request.
    pub lookup: Lookup,
    /// The branch the ticket's own pull request goes into, if it has one.
    pub ticket_pr_base: Option<&'a str>,
    /// Whether `base_sha` is still under `head`: false after a force
    /// push dropped or rewrote it. True when either is unknown.
    pub ancestor: bool,
}

/// What a reading calls for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Bring the branch up as now (a fast-forward, or nothing moved).
    Follow,
    /// The base merged and the provider already moved the ticket's pull
    /// request to where it merged: record the move as the provider's and
    /// bring up without asking.
    Retarget { into: String },
    /// Ask `base`.
    Ask(Asked),
}

/// A `base` question to ask: why, what `move` moves to, the answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub why: Why,
    /// The branch `move` records; `None` when `move` is not offered.
    pub offer: Option<String>,
    pub options: &'static [&'static str],
}

/// Why a `base` question is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// The base merged into `into`; its branch is still there.
    Merged { number: u64, into: String },
    /// The base merged into `into` and its branch is deleted.
    MergedGone { number: u64, into: String },
    /// The branch is deleted and whether it merged could not be read.
    GoneUnread(String),
    /// The branch is deleted and it did not merge.
    Gone,
    /// The branch was force-pushed: `base_sha` is no longer under it.
    ForcePush { from: String, to: String },
}

/// The verdict on a recorded branch or pull-request base, first match
/// wins (see `docs/design.md`, "A ticket on a base of its own").
#[must_use]
pub fn verdict(r: &Reading<'_>) -> Verdict {
    // A long-lived branch that merged once and moved on is not read as
    // merged: the pull request counts only while the branch is gone or
    // still at the head that merged.
    let merged = match &r.lookup {
        Lookup::Merged { number, into, head }
            if r.base.kind == BaseKind::Pr || r.head.is_none_or(|h| same_commit(h, head)) =>
        {
            Some((*number, into.clone()))
        }
        _ => None,
    };
    if let Some((number, into)) = merged {
        // A merge answered `keep` stays kept while the branch exists,
        // whatever the ticket's pull request goes into.
        let held = r.base.kept == Some(number) && r.head.is_some();
        if !held && r.ticket_pr_base == Some(into.as_str()) && into != r.base.name {
            return Verdict::Retarget { into };
        }
        if r.head.is_some() {
            if r.base.kept != Some(number) {
                return Verdict::Ask(Asked {
                    why: Why::Merged {
                        number,
                        into: into.clone(),
                    },
                    offer: Some(into),
                    options: &["move", "keep", "park"],
                });
            }
        } else {
            return Verdict::Ask(Asked {
                why: Why::MergedGone {
                    number,
                    into: into.clone(),
                },
                offer: Some(into),
                options: &["move", "park"],
            });
        }
    }
    let Some(head) = r.head else {
        if let Lookup::Unreadable(e) = &r.lookup {
            return Verdict::Ask(Asked {
                why: Why::GoneUnread(e.clone()),
                offer: None,
                options: &["recheck", "park"],
            });
        }
        return Verdict::Ask(Asked {
            why: Why::Gone,
            offer: Some(r.pipeline_base.to_owned()),
            options: &["move", "recheck", "park"],
        });
    };
    if !r.ancestor && r.base.leaving.as_deref() != r.base_sha {
        return Verdict::Ask(Asked {
            why: Why::ForcePush {
                from: r.base_sha.unwrap_or_default().to_owned(),
                to: head.to_owned(),
            },
            offer: Some(r.base.name.clone()),
            options: &["move", "park"],
        });
    }
    Verdict::Follow
}

/// The `base` question: what happened and what each answer does.
/// `context` is `<stage> (<lane>)`, `remote` the base's remote, and
/// `commits` how many commits of the ticket's own a `move` replays.
#[must_use]
pub fn question(
    context: &str,
    base: &TicketBase,
    asked: &Asked,
    remote: &str,
    commits: Option<u64>,
) -> String {
    let label = base.label();
    let own = match commits {
        Some(1) => "the ticket's 1 commit".to_owned(),
        Some(n) => format!("the ticket's {n} commits"),
        None => "the ticket's commits".to_owned(),
    };
    let park = " `park` parks.";
    let push = "; a pull request already open is pushed, and you are asked if it is still against";
    match &asked.why {
        Why::Merged { into, .. } => format!(
            "{context}: the base {label} merged into {into}. `move` records {into} as this base and rebases {own} onto {remote}/{into}, leaving the base's own commits behind (they are in {into}){push} {}. `keep` stays on {} and does not ask about this merge again.{park}",
            base.name, base.name
        ),
        Why::MergedGone { into, .. } => format!(
            "{context}: the base {label} merged into {into} and its branch is deleted. `move` records {into} as this base and rebases {own} onto {remote}/{into}, leaving the base's own commits behind (they are in {into}){push} {}.{park}",
            base.name
        ),
        Why::GoneUnread(e) => format!(
            "{context}: the base {label} is deleted from {remote}, and whether it merged could not be read ({e}). It may have merged into another branch, so nothing is moved; `recheck` reads it again.{park}"
        ),
        Why::Gone => {
            let to = asked.offer.as_deref().unwrap_or_default();
            format!(
                "{context}: the base {label} is deleted from {remote} and did not merge. `move` records {to} as this base and rebases {own} onto {remote}/{to}, dropping the base's own commits, which are not known to be in {to}. `recheck` reads it again (push the branch back first).{park}"
            )
        }
        Why::ForcePush { from, to } => format!(
            "{context}: the base {label} was force-pushed from {} to {}, so the commit the ticket sits on is no longer on it. `move` rebases {own} onto {remote}/{} at {}, replaying only the ticket's own commits.{park}",
            crate::events::short(from),
            crate::events::short(to),
            base.name,
            crate::events::short(to)
        ),
    }
}

/// The read-back of the ticket's pull request: it goes into `got`, not
/// the recorded `want`. `provider` decides how the fix is spelled.
#[must_use]
pub fn wrong_base_question(
    context: &str,
    number: u64,
    got: &str,
    want: &str,
    provider: &str,
) -> String {
    let fix = if provider == "github" {
        format!("change it with `gh pr edit {number} --base {want}`")
    } else {
        format!("change its destination branch to {want} on the provider")
    };
    format!(
        "{context}: PR #{number} goes into {got}, but this ticket's base is {want}; {fix}, then answer recheck. The attempt does not pass while they differ. `park` parks."
    )
}

/// The read-back of a closed pull request whose base is a deleted
/// branch: it cannot be retargeted or reopened onto another base.
#[must_use]
pub fn closed_on_deleted_question(
    context: &str,
    number: u64,
    got: &str,
    want: &str,
    branch: &str,
    remote: &str,
) -> String {
    format!(
        "{context}: PR #{number} was closed with its base {got} deleted, and a closed pull request's base cannot be changed. The rebased branch was not pushed: push it with `git push --force-with-lease {remote} {branch}`, open a new pull request against {want}, then answer recheck. `park` parks."
    )
}

/// Whether two hashes name one commit; a provider may report a short one.
fn same_commit(a: &str, b: &str) -> bool {
    let n = a.len().min(b.len());
    n >= 7 && a[..n].eq_ignore_ascii_case(&b[..n])
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIPELINE: &str = r#"
version = 1

[project]
name = "demo"
repo = "git@github.com:o/demo.git"
space = "Demo"

[source]
kind = "manual"

[[lanes]]
name = "web"
path = "web"

[[lanes]]
name = "docs"
path = "docs"

[[lanes]]
name = "api"
path = "api"
repo = "git@github.com:o/api.git"
base = "develop"

[operators.implementer]
kind = "claude"

[[stages]]
name = "implement"
operator = "implementer"
prompt = "x"
"#;

    fn pipeline() -> Pipeline {
        Pipeline::parse(PIPELINE).unwrap()
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn no_pr(_: &str) -> Result<PullRequestSource> {
        bail!("no provider in this test")
    }

    fn pr(lane: &str, n: u64, branch: &str) -> PullRequestSource {
        PullRequestSource {
            lane: lane.into(),
            provider: "github".into(),
            repo: "o/api".into(),
            number: n,
            url: String::new(),
            branch: branch.into(),
            base: "develop".into(),
            remote: "origin".into(),
            local: format!("pr/{n}"),
            head: "h".into(),
            title: String::new(),
            seen: None,
            reported: None,
            moves: Vec::new(),
        }
    }

    #[test]
    fn no_base_records_nothing_and_the_pipeline_base_records_nothing() {
        let p = pipeline();
        assert!(parse(&p, &[], no_pr).unwrap().is_empty());
        assert_eq!(parse(&p, &args(&["main"]), no_pr).unwrap().len(), 1);
        assert!(
            parse(&p, &args(&["api=develop", "web=main"]), no_pr)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_unqualified_branch_applies_to_every_lane_and_a_lane_value_overrides_it() {
        let p = pipeline();
        let b = parse(&p, &args(&["feature-x"]), no_pr).unwrap();
        assert_eq!(b[ROOT].name, "feature-x");
        assert_eq!(b["api"].name, "feature-x");
        let b = parse(&p, &args(&["feature-x", "api=commit:1a2b3c4d"]), no_pr).unwrap();
        assert_eq!(b["api"].kind, BaseKind::Commit);
        assert_eq!(b["api"].name, "1a2b3c4d");
        assert_eq!(b[ROOT].kind, BaseKind::Branch);
    }

    #[test]
    fn text_before_an_equals_that_is_no_lane_is_part_of_the_branch() {
        let p = pipeline();
        let b = parse(&p, &args(&["x=y"]), no_pr).unwrap();
        assert_eq!(b[ROOT].name, "x=y");
    }

    #[test]
    fn the_pr_form_names_its_lane_and_applies_only_there() {
        let p = pipeline();
        let b = parse(&p, &args(&["pr api/12"]), |spec| {
            assert_eq!(spec, "api/12");
            Ok(pr("api", 12, "feature-y"))
        })
        .unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b["api"].kind, BaseKind::Pr);
        assert_eq!(b["api"].pr, Some(12));
        assert_eq!(b["api"].label(), "feature-y (PR #12)");
    }

    #[test]
    fn refusals() {
        let p = pipeline();
        for (given, says) in [
            (&["a", "b"][..], "given twice"),
            (&["api=a", "api=b"][..], "twice"),
            (&["web=a", "docs=b"][..], "share the project's branch"),
            (&["a", "docs=b"][..], "share the project's branch"),
            (&[""][..], "empty"),
            (&["-x"][..], "does not start with -"),
            (&["a b"][..], "space"),
            (&["origin/feature-x"][..], "without its remote"),
            (&["commit:xyz"][..], "hex"),
            (&["pr origin:api/3"][..], "own remote"),
        ] {
            let e = parse(&p, &args(given), no_pr).unwrap_err().to_string();
            assert!(e.contains(says), "{given:?}: {e}");
        }
        let e = parse(&p, &args(&["pr nope/3"]), |_| Ok(pr("nope", 3, "b")))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no lane"), "{e}");
    }

    #[test]
    fn two_lanes_of_the_tree_with_one_base_are_one_record() {
        let p = pipeline();
        let b = parse(&p, &args(&["web=f", "docs=f"]), no_pr).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[ROOT].name, "f");
    }

    fn base(kind: BaseKind) -> TicketBase {
        TicketBase::new(kind, "feature-x", (kind == BaseKind::Pr).then_some(12))
    }

    fn reading(b: &TicketBase) -> Reading<'_> {
        Reading {
            base: b,
            base_sha: Some("cut00001"),
            pipeline_base: "main",
            head: Some("cut00001"),
            lookup: Lookup::NotMerged,
            ticket_pr_base: None,
            ancestor: true,
        }
    }

    fn merged(head: &str) -> Lookup {
        Lookup::Merged {
            number: 12,
            into: "main".into(),
            head: head.into(),
        }
    }

    fn options(v: &Verdict) -> &'static [&'static str] {
        match v {
            Verdict::Ask(a) => a.options,
            _ => &[],
        }
    }

    #[test]
    fn a_fast_forward_and_nothing_moved_are_followed() {
        let b = base(BaseKind::Branch);
        assert_eq!(verdict(&reading(&b)), Verdict::Follow);
        let r = Reading {
            head: Some("newhead1"),
            ..reading(&b)
        };
        assert_eq!(verdict(&r), Verdict::Follow);
    }

    #[test]
    fn a_merge_the_provider_retargeted_is_recorded_without_a_question() {
        let b = base(BaseKind::Pr);
        let r = Reading {
            head: None,
            lookup: merged("cut00001"),
            ticket_pr_base: Some("main"),
            ..reading(&b)
        };
        assert_eq!(
            verdict(&r),
            Verdict::Retarget {
                into: "main".into()
            }
        );
    }

    #[test]
    fn a_merge_with_the_branch_still_there_offers_keep() {
        let b = base(BaseKind::Pr);
        let r = Reading {
            lookup: merged("cut00001"),
            ..reading(&b)
        };
        assert_eq!(options(&verdict(&r)), &["move", "keep", "park"]);
        let mut kept = base(BaseKind::Pr);
        kept.kept = Some(12);
        let r = Reading {
            lookup: merged("cut00001"),
            ..reading(&kept)
        };
        assert_eq!(verdict(&r), Verdict::Follow);
        let r = Reading {
            lookup: merged("cut00001"),
            ticket_pr_base: Some("main"),
            ..reading(&kept)
        };
        assert_eq!(verdict(&r), Verdict::Follow, "kept, not retargeted");
        // Deleted after a keep: asked again, with no keep.
        let r = Reading {
            head: None,
            lookup: merged("cut00001"),
            ..reading(&kept)
        };
        assert_eq!(options(&verdict(&r)), &["move", "park"]);
    }

    #[test]
    fn a_merged_and_deleted_base_offers_the_branch_it_merged_into() {
        let b = base(BaseKind::Branch);
        let r = Reading {
            head: None,
            lookup: Lookup::Merged {
                number: 7,
                into: "stack-2".into(),
                head: "cut00001".into(),
            },
            ..reading(&b)
        };
        let Verdict::Ask(a) = verdict(&r) else {
            panic!("asks")
        };
        assert_eq!(a.offer.as_deref(), Some("stack-2"));
        assert_eq!(a.options, &["move", "park"]);
    }

    #[test]
    fn a_deleted_base_that_could_not_be_read_offers_no_move() {
        let b = base(BaseKind::Branch);
        let r = Reading {
            head: None,
            lookup: Lookup::Unreadable("gh failed".into()),
            ..reading(&b)
        };
        let Verdict::Ask(a) = verdict(&r) else {
            panic!("asks")
        };
        assert_eq!(a.options, &["recheck", "park"]);
        assert_eq!(a.offer, None);
    }

    #[test]
    fn a_deleted_base_that_did_not_merge_offers_the_pipeline_base() {
        let b = base(BaseKind::Branch);
        let r = Reading {
            head: None,
            ..reading(&b)
        };
        let Verdict::Ask(a) = verdict(&r) else {
            panic!("asks")
        };
        assert_eq!(a.offer.as_deref(), Some("main"));
        assert_eq!(a.options, &["move", "recheck", "park"]);
        let q = question("implement (web)", &b, &a, "origin", Some(2));
        assert!(q.contains("not known to be in main"), "{q}");
    }

    #[test]
    fn a_force_push_asks_unless_the_move_was_agreed() {
        let pushed = base(BaseKind::Branch);
        // A dropped commit leaves the behind count at 0; ancestry tells.
        let read = Reading {
            head: Some("parent01"),
            ancestor: false,
            ..reading(&pushed)
        };
        let v = verdict(&read);
        assert_eq!(options(&v), &["move", "park"]);
        let Verdict::Ask(asked) = v else { panic!() };
        let q = question("implement (web)", &pushed, &asked, "origin", Some(3));
        assert!(q.contains("3 commits"), "{q}");
        let mut agreed = base(BaseKind::Branch);
        agreed.leaving = Some("cut00001".into());
        let r = Reading {
            head: Some("parent01"),
            ancestor: false,
            ..reading(&agreed)
        };
        assert_eq!(verdict(&r), Verdict::Follow);
    }

    #[test]
    fn a_long_lived_branch_that_moved_on_after_a_merge_is_not_merged() {
        let b = base(BaseKind::Branch);
        let r = Reading {
            head: Some("later001"),
            lookup: merged("cut00001"),
            ..reading(&b)
        };
        assert_eq!(verdict(&r), Verdict::Follow);
    }

    #[test]
    fn a_closed_pull_request_on_a_deleted_base_says_it_cannot_be_moved() {
        let q = closed_on_deleted_question("pr (web)", 4, "feature-x", "main", "t/1", "origin");
        assert!(q.contains("cannot be changed"), "{q}");
        assert!(q.contains("git push --force-with-lease origin t/1"), "{q}");
        assert!(q.contains("against main"), "{q}");
    }

    #[test]
    fn the_read_back_names_gh_only_on_github() {
        let q = wrong_base_question("pr (web)", 4, "main", "feature-x", "github");
        assert!(q.contains("gh pr edit 4 --base feature-x"), "{q}");
        let q = wrong_base_question("pr (web)", 4, "main", "feature-x", "bitbucket");
        assert!(!q.contains("gh "), "{q}");
        assert!(q.contains("destination branch"), "{q}");
    }
}
