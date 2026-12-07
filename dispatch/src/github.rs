//! Issues and pull requests, through the `gh` CLI. Only reads: Dispatch
//! never comments on, labels or closes an issue, and never merges.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::child::command;
use crate::ticket::{CheckRead, SourceSnapshot};

pub trait Issues: Send {
    fn fetch(&self, repo: &str, number: u64, now_ms: u64) -> Result<SourceSnapshot>;
}

/// The `gh` CLI: `gh issue view` for issues, `gh pr` for pull requests
/// and their checks.
#[derive(Debug, Default)]
pub struct Gh;

/// A pull request as a gate reads it: which commit it proposes, and
/// whether it is still open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    /// The head commit the PR is at now.
    pub head: String,
    /// `open`, `merged` or `closed`.
    pub state: String,
    /// Whether it can merge as it stands: `clean`, `conflicting`, or
    /// `None` where the provider does not say.
    pub mergeable: Option<String>,
    /// The branch it comes from.
    pub branch: String,
    /// The branch it goes into.
    pub base: String,
    pub title: String,
    /// The commit it merged as, once merged and where the provider says.
    pub merge_commit: Option<String>,
}

/// What a PR's checks say, taken together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checks {
    /// The repository reports no checks at all for the PR.
    None,
    Pending,
    Passed,
    /// The names of the checks that failed.
    Failed(Vec<String>),
}

/// One reading of a PR's checks: the verdict, and every check and
/// workflow run it was made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReading {
    pub checks: Checks,
    pub read: Vec<CheckRead>,
}

/// One row of `gh pr checks --json name,bucket,state,workflow,event`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CheckRow {
    #[serde(default)]
    pub name: String,
    /// gh's bucket: `pass`, `fail`, `pending`, `skipping`, `cancel`.
    #[serde(default)]
    pub bucket: String,
    /// The provider's state, upper case: `SUCCESS`, `CANCELLED`.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub workflow: String,
    #[serde(default)]
    pub event: String,
}

/// One workflow run on a head, from `actions/runs?head_sha=`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct WorkflowRun {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub workflow_id: u64,
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub run_number: u64,
    /// `queued`, `in_progress`, `completed`.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
}

/// A PR's checks and its head's workflow runs taken together. A check
/// failed or cancelled is red; anything not yet green, a check or a
/// run, waits; then a run that ended other than green is red even with
/// no check of its own (a run that never started its jobs makes none).
/// That last sits below the wait because a rerun's first reading can
/// still show the old run, completed. No checks at all is `None`.
#[must_use]
pub fn judge_checks(rows: &[CheckRow], runs: &[WorkflowRun]) -> CheckReading {
    // Only the newest run of a workflow and event counts, as gh keeps
    // only the newest check: a reopened PR's older cancelled run is
    // not the head's verdict.
    let mut newest: Vec<&WorkflowRun> = Vec::new();
    for run in runs {
        match newest
            .iter_mut()
            .find(|r| r.workflow_id == run.workflow_id && r.event == run.event)
        {
            Some(kept) if kept.run_number < run.run_number => *kept = run,
            Some(_) => {}
            None => newest.push(run),
        }
    }
    let mut read: Vec<CheckRead> = rows
        .iter()
        .map(|r| CheckRead {
            name: r.name.clone(),
            workflow: r.workflow.clone(),
            event: r.event.clone(),
            run: false,
            conclusion: r.state.to_ascii_lowercase(),
        })
        .collect();
    read.extend(newest.iter().map(|r| CheckRead {
        name: r.name.clone(),
        workflow: String::new(),
        event: r.event.clone(),
        run: true,
        conclusion: r.conclusion.clone().unwrap_or_else(|| r.status.clone()),
    }));
    let failed: Vec<String> = rows
        .iter()
        .filter(|r| matches!(r.bucket.as_str(), "fail" | "cancel"))
        .map(|r| r.name.clone())
        .collect();
    let red_runs: Vec<String> = newest
        .iter()
        .filter(|r| {
            !matches!(
                r.conclusion.as_deref(),
                Some("success" | "neutral" | "skipped")
            )
        })
        .map(|r| r.name.clone())
        .collect();
    let waiting = rows
        .iter()
        .any(|r| !matches!(r.bucket.as_str(), "pass" | "skipping"))
        || newest.iter().any(|r| r.status != "completed");
    let checks = if !failed.is_empty() {
        Checks::Failed(failed)
    } else if waiting {
        Checks::Pending
    } else if !red_runs.is_empty() {
        Checks::Failed(red_runs)
    } else if rows.is_empty() {
        Checks::None
    } else {
        Checks::Passed
    };
    CheckReading { checks, read }
}

/// Pull requests on a hosted repository, found by branch.
pub trait PullRequests: Send {
    /// The PR whose head is `branch`, if one exists in any state.
    fn find(&self, repo: &str, branch: &str) -> Result<Option<PullRequest>>;
    /// The PR with this number; an error when there is none.
    fn by_number(&self, repo: &str, number: u64) -> Result<PullRequest>;
    /// The checks on a PR at `head`, as a whole, and what they were
    /// read from.
    fn checks(&self, repo: &str, number: u64, head: &str) -> Result<CheckReading>;
    /// What ran on a commit (a merge commit on the base): every run
    /// taken together, or with `step` only the run or step of that name.
    /// `Checks::None` until anything has reported.
    fn commit_run(&self, repo: &str, commit: &str, step: Option<&str>) -> Result<Checks>;
}

/// `owner/name` from the ways a GitHub remote is written, or `None`
/// for a remote on another host.
#[must_use]
pub fn github_repo(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("github.com/"))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

#[derive(Deserialize)]
struct PrRow {
    number: u64,
    #[serde(default)]
    url: String,
    #[serde(rename = "headRefOid", default)]
    head: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    mergeable: String,
    #[serde(rename = "headRefName", default)]
    branch: String,
    #[serde(rename = "baseRefName", default)]
    base: String,
    #[serde(default)]
    title: String,
    #[serde(rename = "mergeCommit", default)]
    merge_commit: Option<Oid>,
}

#[derive(Deserialize)]
struct Oid {
    #[serde(default)]
    oid: String,
}

impl PrRow {
    fn pull_request(&self) -> PullRequest {
        PullRequest {
            number: self.number,
            url: self.url.clone(),
            head: self.head.clone(),
            state: self.state.to_ascii_lowercase(),
            mergeable: match self.mergeable.as_str() {
                "CONFLICTING" => Some("conflicting".to_owned()),
                "MERGEABLE" => Some("clean".to_owned()),
                _ => None,
            },
            branch: self.branch.clone(),
            base: self.base.clone(),
            title: self.title.clone(),
            merge_commit: self
                .merge_commit
                .as_ref()
                .map(|c| c.oid.clone())
                .filter(|c| !c.is_empty()),
        }
    }
}

const PR_FIELDS: &str =
    "number,url,headRefOid,state,mergeable,headRefName,baseRefName,title,mergeCommit";

#[derive(Deserialize)]
struct CheckRuns {
    #[serde(default)]
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CheckRun {
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
}

/// A commit's check runs taken together, or with `step` the runs of
/// that name only: pending while any of them runs.
fn parse_check_runs(json: &[u8], step: Option<&str>) -> Result<Checks> {
    let page: CheckRuns = serde_json::from_slice(json).context("parse gh's json")?;
    let runs: Vec<&CheckRun> = page
        .check_runs
        .iter()
        .filter(|r| step.is_none_or(|s| r.name == s))
        .collect();
    if runs.is_empty() {
        return Ok(Checks::None);
    }
    // A fast failure is not the run's end: a wait for the whole run
    // would release on a lint while the deploy still runs.
    if runs.iter().any(|r| r.status != "completed") {
        return Ok(Checks::Pending);
    }
    let failed: Vec<String> = runs
        .iter()
        .filter(|r| {
            r.status == "completed"
                && !matches!(
                    r.conclusion.as_deref(),
                    Some("success" | "neutral" | "skipped")
                )
        })
        .map(|r| r.name.clone())
        .collect();
    if !failed.is_empty() {
        return Ok(Checks::Failed(failed));
    }
    Ok(Checks::Passed)
}

#[derive(Deserialize)]
struct RunsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    workflow_runs: Vec<WorkflowRun>,
}

/// GitHub lists at most this many workflow runs for a query.
const RUNS_MAX_PAGES: u32 = 10;

impl Gh {
    /// `gh pr checks` as rows; none when the PR reports no checks.
    fn check_rows(repo: &str, number: u64) -> Result<Vec<CheckRow>> {
        let out = command("gh")
            .args(["pr", "checks", &number.to_string(), "--repo", repo])
            .args(["--json", "name,bucket,state,workflow,event"])
            .output()
            .context("run gh")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Failing checks make `gh` exit nonzero too, so only the message
        // tells a repository without CI from a lookup failure.
        if stderr.contains("no checks reported") {
            return Ok(Vec::new());
        }
        match serde_json::from_slice(&out.stdout) {
            Ok(rows) => Ok(rows),
            Err(_) if !out.status.success() => {
                bail!("gh pr checks {number} --repo {repo}: {}", stderr.trim())
            }
            Err(e) => Err(e).context("parse gh's json"),
        }
    }

    /// Every workflow run on `head`, page by page.
    fn head_runs(repo: &str, head: &str) -> Result<Vec<WorkflowRun>> {
        let mut runs = Vec::new();
        for page in 1..=RUNS_MAX_PAGES {
            let path =
                format!("repos/{repo}/actions/runs?head_sha={head}&per_page=100&page={page}");
            let out = command("gh")
                .args(["api", &path])
                .output()
                .context("run gh")?;
            if !out.status.success() {
                bail!(
                    "gh api repos/{repo}/actions/runs?head_sha={head}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            if !joined_runs(&mut runs, &out.stdout)? {
                break;
            }
        }
        Ok(runs)
    }
}

/// One page of workflow runs added to `runs`: whether another page
/// may follow.
fn joined_runs(runs: &mut Vec<WorkflowRun>, json: &[u8]) -> Result<bool> {
    let page: RunsPage = serde_json::from_slice(json).context("parse gh's json")?;
    let empty = page.workflow_runs.is_empty();
    runs.extend(page.workflow_runs);
    Ok(!empty && runs.len() < page.total_count)
}

impl PullRequests for Gh {
    fn find(&self, repo: &str, branch: &str) -> Result<Option<PullRequest>> {
        let out = command("gh")
            .args([
                "pr", "list", "--repo", repo, "--head", branch, "--state", "all",
            ])
            .args(["--json", PR_FIELDS])
            .output()
            .context("run gh")?;
        if !out.status.success() {
            bail!(
                "gh pr list --repo {repo} --head {branch}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let rows: Vec<PrRow> = serde_json::from_slice(&out.stdout).context("parse gh's json")?;
        // An open PR first; otherwise the newest of the rest.
        let row = rows
            .iter()
            .find(|r| r.state == "OPEN")
            .or_else(|| rows.iter().max_by_key(|r| r.number));
        Ok(row.map(PrRow::pull_request))
    }

    fn by_number(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let out = command("gh")
            .args(["pr", "view", &number.to_string(), "--repo", repo])
            .args(["--json", PR_FIELDS])
            .output()
            .context("run gh")?;
        if !out.status.success() {
            bail!(
                "gh pr view {number} --repo {repo}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let row: PrRow = serde_json::from_slice(&out.stdout).context("parse gh's json")?;
        Ok(row.pull_request())
    }

    fn checks(&self, repo: &str, number: u64, head: &str) -> Result<CheckReading> {
        let rows = Self::check_rows(repo, number)?;
        let runs = Self::head_runs(repo, head)?;
        Ok(judge_checks(&rows, &runs))
    }

    fn commit_run(&self, repo: &str, commit: &str, step: Option<&str>) -> Result<Checks> {
        let out = command("gh")
            .args([
                "api",
                &format!("repos/{repo}/commits/{commit}/check-runs?per_page=100"),
            ])
            .output()
            .context("run gh")?;
        if !out.status.success() {
            bail!(
                "gh api repos/{repo}/commits/{commit}/check-runs: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        parse_check_runs(&out.stdout, step)
    }
}

/// Pull requests a test hands out, shared with the test so it can move
/// them while the runner runs.
#[derive(Debug, Default)]
pub struct FakePullRequests {
    /// `(repo, branch)` to the PR there.
    pub prs: Vec<(String, String, PullRequest)>,
    /// `(repo, number)` to its checks; absent means `Checks::None`.
    /// Read with nothing in `read`, as a provider that names nothing.
    pub checks: Vec<(String, u64, Checks)>,
    /// `(repo, number, rows, runs)`: what `gh` would report, judged as
    /// `Gh` judges it. Takes the place of `checks` for that PR.
    pub heads: Vec<(String, u64, Vec<CheckRow>, Vec<WorkflowRun>)>,
    /// Every lookup fails with this message.
    pub fail: Option<String>,
    /// How many times a PR was looked for.
    pub looked: u32,
    /// `(repo, commit, checks)`: what ran on a commit, which may be
    /// written short; `<commit>#<step>` for one step. Absent means
    /// `Checks::None`.
    pub runs: Vec<(String, String, Checks)>,
    /// How many times a commit's run was read.
    pub run_reads: u32,
    /// `find` leaves `merge_commit` out, as a provider's list may; only
    /// `by_number` gives it.
    pub list_omits_merge_commit: bool,
}

impl PullRequests for Arc<Mutex<FakePullRequests>> {
    fn find(&self, repo: &str, branch: &str) -> Result<Option<PullRequest>> {
        let mut fake = self.lock().unwrap();
        fake.looked += 1;
        if let Some(why) = &fake.fail {
            bail!("{why}");
        }
        let omit = fake.list_omits_merge_commit;
        Ok(fake
            .prs
            .iter()
            .find(|(r, b, _)| r == repo && b == branch)
            .map(|(_, _, pr)| PullRequest {
                merge_commit: pr.merge_commit.clone().filter(|_| !omit),
                ..pr.clone()
            }))
    }

    fn by_number(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let fake = self.lock().unwrap();
        if let Some(why) = &fake.fail {
            bail!("{why}");
        }
        fake.prs
            .iter()
            .find(|(r, _, pr)| r == repo && pr.number == number)
            .map(|(_, _, pr)| pr.clone())
            .with_context(|| format!("no pull request {repo}#{number}"))
    }

    fn checks(&self, repo: &str, number: u64, _head: &str) -> Result<CheckReading> {
        let fake = self.lock().unwrap();
        if let Some(why) = &fake.fail {
            bail!("{why}");
        }
        if let Some((_, _, rows, runs)) = fake
            .heads
            .iter()
            .find(|(r, n, _, _)| r == repo && *n == number)
        {
            return Ok(judge_checks(rows, runs));
        }
        Ok(CheckReading {
            checks: fake
                .checks
                .iter()
                .find(|(r, n, _)| r == repo && *n == number)
                .map_or(Checks::None, |(_, _, c)| c.clone()),
            read: Vec::new(),
        })
    }

    fn commit_run(&self, repo: &str, commit: &str, step: Option<&str>) -> Result<Checks> {
        let mut fake = self.lock().unwrap();
        fake.run_reads += 1;
        if let Some(why) = &fake.fail {
            bail!("{why}");
        }
        Ok(fake
            .runs
            .iter()
            .find(|(r, key, _)| {
                let (at, named) = key.split_once('#').unwrap_or((key, ""));
                r == repo && same_commit(at, commit) && named == step.unwrap_or("")
            })
            .map_or(Checks::None, |(_, _, c)| c.clone()))
    }
}

/// Whether two hashes name the same commit, either one possibly short.
#[must_use]
pub fn same_commit(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

impl Issues for Gh {
    fn fetch(&self, repo: &str, number: u64, now_ms: u64) -> Result<SourceSnapshot> {
        let out = command("gh")
            .args(["issue", "view", &number.to_string(), "--repo", repo])
            .args(["--json", "number,title,body,url,labels"])
            .output()
            .context("run gh")?;
        if !out.status.success() {
            bail!(
                "gh issue view {number} --repo {repo}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let issue: Issue = serde_json::from_slice(&out.stdout).context("parse gh's json")?;
        Ok(SourceSnapshot {
            kind: "github".into(),
            identity: format!("{repo}#{}", issue.number),
            number: Some(issue.number),
            title: issue.title,
            body: issue.body,
            url: Some(issue.url),
            labels: issue.labels.into_iter().map(|l| l.name).collect(),
            taken_at_ms: now_ms,
            taken_by: None,
            key: None,
            pull_requests: Vec::new(),
        })
    }
}

/// Issues a test hands out.
#[derive(Debug, Default)]
pub struct FakeIssues {
    pub issues: Vec<(String, u64, String, String)>,
}

impl Issues for FakeIssues {
    fn fetch(&self, repo: &str, number: u64, now_ms: u64) -> Result<SourceSnapshot> {
        let (_, _, title, body) = self
            .issues
            .iter()
            .find(|(r, n, _, _)| r == repo && *n == number)
            .with_context(|| format!("no issue {repo}#{number}"))?;
        Ok(SourceSnapshot {
            kind: "github".into(),
            identity: format!("{repo}#{number}"),
            number: Some(number),
            title: title.clone(),
            body: body.clone(),
            url: Some(format!("https://github.com/{repo}/issues/{number}")),
            labels: vec!["dispatch".into()],
            taken_at_ms: now_ms,
            taken_by: None,
            key: None,
            pull_requests: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_request_reads_its_merge_commit_when_merged() {
        let merged = br#"{"number":145,"state":"MERGED","headRefName":"feature/x","mergeCommit":{"oid":"0a1b2c3d4e5f60718293a4b5c6d7e8f901234567"}}"#;
        let row: PrRow = serde_json::from_slice(merged).unwrap();
        assert_eq!(
            row.pull_request().merge_commit.as_deref(),
            Some("0a1b2c3d4e5f60718293a4b5c6d7e8f901234567")
        );
        let open = br#"{"number":146,"state":"OPEN","mergeCommit":null}"#;
        let row: PrRow = serde_json::from_slice(open).unwrap();
        assert_eq!(row.pull_request().merge_commit, None);
    }

    #[test]
    fn a_commits_check_runs_read_together_or_by_name() {
        let running = br#"{"total_count":2,"check_runs":[{"name":"check","status":"in_progress","conclusion":null},{"name":"msrv","status":"completed","conclusion":"success"}]}"#;
        assert_eq!(parse_check_runs(running, None).unwrap(), Checks::Pending);
        assert_eq!(
            parse_check_runs(running, Some("msrv")).unwrap(),
            Checks::Passed
        );
        assert_eq!(
            parse_check_runs(running, Some("deploy")).unwrap(),
            Checks::None
        );
        let failed = br#"{"total_count":2,"check_runs":[{"name":"check","status":"completed","conclusion":"failure"},{"name":"msrv","status":"completed","conclusion":"skipped"}]}"#;
        assert_eq!(
            parse_check_runs(failed, None).unwrap(),
            Checks::Failed(vec!["check".into()])
        );
        // A lint that failed fast while the deploy runs is not the end.
        let early = br#"{"total_count":2,"check_runs":[{"name":"lint","status":"completed","conclusion":"failure"},{"name":"deploy","status":"in_progress","conclusion":null}]}"#;
        assert_eq!(parse_check_runs(early, None).unwrap(), Checks::Pending);
        assert_eq!(
            parse_check_runs(early, Some("lint")).unwrap(),
            Checks::Failed(vec!["lint".into()])
        );
        let none = br#"{"total_count":0,"check_runs":[]}"#;
        assert_eq!(parse_check_runs(none, None).unwrap(), Checks::None);
    }

    fn row(name: &str, bucket: &str, state: &str) -> CheckRow {
        CheckRow {
            name: name.into(),
            bucket: bucket.into(),
            state: state.into(),
            workflow: "CI".into(),
            event: "pull_request".into(),
        }
    }

    fn run(id: u64, number: u64, status: &str, conclusion: Option<&str>) -> WorkflowRun {
        WorkflowRun {
            name: format!("wf{id}"),
            workflow_id: id,
            event: "pull_request".into(),
            run_number: number,
            status: status.into(),
            conclusion: conclusion.map(str::to_owned),
        }
    }

    #[test]
    fn a_cancelled_check_is_red_and_one_not_yet_green_waits() {
        let green = run(1, 1, "completed", Some("success"));
        let cancelled = [
            row("linux", "pass", "SUCCESS"),
            row("macos", "cancel", "CANCELLED"),
        ];
        let reading = judge_checks(&cancelled, std::slice::from_ref(&green));
        assert_eq!(reading.checks, Checks::Failed(vec!["macos".into()]));
        assert_eq!(reading.read[1].conclusion, "cancelled");
        assert!(reading.read[2].run);
        for waiting in [
            row("macos", "pending", "QUEUED"),
            row("macos", "whatever", "NEW_STATE"),
        ] {
            let rows = [row("linux", "pass", "SUCCESS"), waiting];
            assert_eq!(
                judge_checks(&rows, std::slice::from_ref(&green)).checks,
                Checks::Pending
            );
        }
        let rows = [row("linux", "pass", "SUCCESS")];
        let running = run(2, 1, "in_progress", None);
        assert_eq!(
            judge_checks(&rows, &[green.clone(), running.clone()]).checks,
            Checks::Pending
        );
        assert_eq!(
            judge_checks(&[], std::slice::from_ref(&run(2, 1, "queued", None))).checks,
            Checks::Pending,
            "a queued run with no check yet waits"
        );
        assert_eq!(judge_checks(&rows, &[green]).checks, Checks::Passed);
        assert_eq!(judge_checks(&[], &[]).checks, Checks::None);
    }

    #[test]
    fn a_run_that_failed_with_no_check_is_red() {
        let runs = [run(3, 1, "completed", Some("startup_failure"))];
        let reading = judge_checks(&[], &runs);
        assert_eq!(reading.checks, Checks::Failed(vec!["wf3".into()]));
        assert_eq!(reading.read[0].conclusion, "startup_failure");
    }

    #[test]
    fn only_the_newest_run_of_a_workflow_and_event_counts() {
        let rows = [row("linux", "pass", "SUCCESS")];
        let runs = [
            run(1, 4, "completed", Some("cancelled")),
            run(1, 5, "completed", Some("success")),
        ];
        let reading = judge_checks(&rows, &runs);
        assert_eq!(reading.checks, Checks::Passed);
        assert_eq!(reading.read.len(), 2);
        let mut push = run(1, 3, "completed", Some("failure"));
        push.event = "push".into();
        assert_eq!(
            judge_checks(&rows, &[runs[1].clone(), push]).checks,
            Checks::Failed(vec!["wf1".into()]),
            "another event's run is its own"
        );
    }

    #[test]
    fn run_pages_are_joined_until_the_count_is_in() {
        let mut runs = Vec::new();
        let first = br#"{"total_count":3,"workflow_runs":[{"name":"a","workflow_id":1,"event":"push","run_number":1,"status":"completed","conclusion":"success"},{"name":"b","workflow_id":2,"event":"push","run_number":1,"status":"completed","conclusion":"success"}]}"#;
        assert!(joined_runs(&mut runs, first).unwrap());
        let second = br#"{"total_count":3,"workflow_runs":[{"name":"c","workflow_id":3,"event":"push","run_number":1,"status":"queued","conclusion":null}]}"#;
        assert!(!joined_runs(&mut runs, second).unwrap());
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[2].name, "c");
        let mut more = Vec::new();
        let empty = br#"{"total_count":5,"workflow_runs":[]}"#;
        assert!(
            !joined_runs(&mut more, empty).unwrap(),
            "an empty page ends it"
        );
    }

    #[test]
    fn a_short_hash_names_the_same_commit_as_its_long_one() {
        assert!(same_commit("054d02d", "054d02d75414f015"));
        assert!(same_commit("054d02d75414f015", "054d02d"));
        assert!(!same_commit("054d02e", "054d02d75414f015"));
        assert!(!same_commit("", "054d02d"));
    }

    #[test]
    fn a_github_remote_is_read_in_every_spelling_and_others_are_not() {
        for url in [
            "git@github.com:example-org/widgets.git",
            "https://github.com/example-org/widgets",
            "https://github.com/example-org/widgets.git",
            "ssh://git@github.com/example-org/widgets.git",
        ] {
            assert_eq!(github_repo(url).as_deref(), Some("example-org/widgets"));
        }
        assert_eq!(
            github_repo("git@bitbucket.org:example-co/orchard-frontend.git"),
            None
        );
        assert_eq!(github_repo("https://github.com/msull"), None);
    }
}
