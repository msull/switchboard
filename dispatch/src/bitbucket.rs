//! Pull requests on Bitbucket Cloud, read through its REST API with
//! `curl`. Only reads: Dispatch never opens, approves or merges a PR
//! here. The account token comes from `BITBUCKET_EMAIL` and
//! `BITBUCKET_API_TOKEN` in the runner's environment, else from
//! `<data dir>/env` (`NAME=value` lines, mode 0600); it goes to `curl`
//! on stdin, never on a command line or into a log.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::child::command;
use crate::github::{CheckReading, Checks, PullRequest, PullRequests};
use crate::ticket::CheckRead;

const API_ROOT: &str = "https://api.bitbucket.org/2.0";

/// `workspace/repo` from the ways a Bitbucket remote is written, or
/// `None` for a remote on another host.
#[must_use]
pub fn bitbucket_repo(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@bitbucket.org:")
        .or_else(|| url.strip_prefix("ssh://git@bitbucket.org/"))
        .or_else(|| url.strip_prefix("git@ssh.bitbucket.org:"))
        .or_else(|| url.strip_prefix("ssh://git@ssh.bitbucket.org/"))
        .or_else(|| {
            url.strip_prefix("https://")
                .and_then(|r| r.split_once("bitbucket.org/").map(|(_, r)| r))
        })
        .or_else(|| url.strip_prefix("bitbucket.org/"))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.split('/');
    let (ws, name) = (parts.next()?, parts.next()?);
    if ws.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{ws}/{name}"))
}

/// The Bitbucket Cloud API as `curl` reaches it.
#[derive(Debug)]
pub struct Bitbucket {
    /// Where credentials are read from when the environment has none.
    pub env_file: PathBuf,
}

impl Bitbucket {
    #[must_use]
    pub fn new(env_file: PathBuf) -> Self {
        Self { env_file }
    }

    /// `(email, token)`, from the environment or the env file.
    fn credentials(&self) -> Result<(String, String)> {
        let from_env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        if let (Some(email), Some(token)) =
            (from_env("BITBUCKET_EMAIL"), from_env("BITBUCKET_API_TOKEN"))
        {
            return Ok((email, token));
        }
        let text = std::fs::read_to_string(&self.env_file).with_context(|| {
            format!(
                "BITBUCKET_EMAIL and BITBUCKET_API_TOKEN are not in the environment, and {} cannot be read",
                self.env_file.display()
            )
        })?;
        let mut email = None;
        let mut token = None;
        for line in text.lines() {
            let line = line.trim().trim_start_matches("export ");
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                match k.trim() {
                    "BITBUCKET_EMAIL" => email = Some(v),
                    "BITBUCKET_API_TOKEN" => token = Some(v),
                    _ => {}
                }
            }
        }
        match (email, token) {
            (Some(e), Some(t)) if !e.is_empty() && !t.is_empty() => Ok((e, t)),
            _ => bail!(
                "{} names no BITBUCKET_EMAIL and BITBUCKET_API_TOKEN",
                self.env_file.display()
            ),
        }
    }

    /// GET a URL as the account; the response body.
    fn get(&self, url: &str) -> Result<Vec<u8>> {
        let (email, token) = self.credentials()?;
        let mut child = command("curl")
            .args([
                "-sS",
                "--fail-with-body",
                "--max-time",
                "30",
                "--config",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("run curl")?;
        {
            let mut stdin = child.stdin.take().context("curl's stdin")?;
            // curl's config quoting: backslashes and quotes in the value
            // are escaped, and nothing here is logged.
            let user = format!("{email}:{token}")
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            writeln!(stdin, "url = \"{url}\"")?;
            writeln!(stdin, "user = \"{user}\"")?;
            writeln!(stdin, "header = \"Accept: application/json\"")?;
        }
        let out = child.wait_with_output().context("wait for curl")?;
        if !out.status.success() {
            let body = String::from_utf8_lossy(&out.stdout);
            let detail = serde_json::from_str::<ApiError>(&body)
                .ok()
                .and_then(|e| e.error.map(|e| e.message))
                .unwrap_or_else(|| String::from_utf8_lossy(&out.stderr).trim().to_owned());
            bail!("bitbucket {}: {detail}", url.trim_start_matches(API_ROOT));
        }
        Ok(out.stdout)
    }
}

#[derive(Deserialize)]
struct ApiError {
    error: Option<ApiMessage>,
}

#[derive(Deserialize)]
struct ApiMessage {
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default = "Vec::new")]
    values: Vec<T>,
}

#[derive(Deserialize)]
struct PrRow {
    id: u64,
    #[serde(default)]
    state: String,
    #[serde(default)]
    source: Source,
    #[serde(default)]
    links: Links,
    #[serde(default)]
    destination: Source,
    #[serde(default)]
    title: String,
    #[serde(default)]
    merge_commit: Option<Commit>,
}

impl PrRow {
    fn pull_request(&self) -> PullRequest {
        PullRequest {
            number: self.id,
            url: self
                .links
                .html
                .as_ref()
                .map(|h| h.href.clone())
                .unwrap_or_default(),
            head: self
                .source
                .commit
                .as_ref()
                .map(|c| c.hash.clone())
                .unwrap_or_default(),
            state: match self.state.as_str() {
                "OPEN" => "open".to_owned(),
                "MERGED" => "merged".to_owned(),
                _ => "closed".to_owned(),
            },
            mergeable: None,
            branch: self
                .source
                .branch
                .as_ref()
                .map(|b| b.name.clone())
                .unwrap_or_default(),
            base: self
                .destination
                .branch
                .as_ref()
                .map(|b| b.name.clone())
                .unwrap_or_default(),
            title: self.title.clone(),
            merge_commit: self
                .merge_commit
                .as_ref()
                .map(|c| c.hash.clone())
                .filter(|h| !h.is_empty()),
        }
    }
}

#[derive(Deserialize, Default)]
struct Source {
    #[serde(default)]
    commit: Option<Commit>,
    #[serde(default)]
    branch: Option<Branch>,
}

#[derive(Deserialize)]
struct Branch {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct Commit {
    #[serde(default)]
    hash: String,
}

#[derive(Deserialize, Default)]
struct Links {
    #[serde(default)]
    html: Option<Href>,
}

#[derive(Deserialize)]
struct Href {
    #[serde(default)]
    href: String,
}

#[derive(Deserialize)]
struct StatusRow {
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
}

/// The PR for a branch from a `pullrequests` page: an open one first,
/// else the newest of the rest. Bitbucket reports the source commit as
/// a short hash.
fn parse_prs(json: &[u8]) -> Result<Option<PullRequest>> {
    let page: Page<PrRow> = serde_json::from_slice(json).context("parse bitbucket's json")?;
    let row = page
        .values
        .iter()
        .find(|r| r.state == "OPEN")
        .or_else(|| page.values.iter().max_by_key(|r| r.id));
    Ok(row.map(PrRow::pull_request))
}

/// One pull request as its own page gives it.
fn parse_pr(json: &[u8]) -> Result<PullRequest> {
    let row: PrRow = serde_json::from_slice(json).context("parse bitbucket's json")?;
    Ok(row.pull_request())
}

/// The commit statuses on a PR's head, taken together.
fn parse_statuses(json: &[u8]) -> Result<Checks> {
    let page: Page<StatusRow> = serde_json::from_slice(json).context("parse bitbucket's json")?;
    if page.values.is_empty() {
        return Ok(Checks::None);
    }
    let failed: Vec<String> = page
        .values
        .iter()
        .filter(|s| matches!(s.state.as_str(), "FAILED" | "STOPPED"))
        .map(|s| s.name.clone())
        .collect();
    if !failed.is_empty() {
        return Ok(Checks::Failed(failed));
    }
    if page.values.iter().any(|s| s.state == "INPROGRESS") {
        return Ok(Checks::Pending);
    }
    Ok(Checks::Passed)
}

/// The commit statuses on a PR's head, as `parse_statuses` judges
/// them, and each one read.
fn parse_status_reading(json: &[u8]) -> Result<CheckReading> {
    let checks = parse_statuses(json)?;
    let page: Page<StatusRow> = serde_json::from_slice(json).context("parse bitbucket's json")?;
    let read = page
        .values
        .into_iter()
        .map(|s| CheckRead {
            name: s.name,
            workflow: String::new(),
            event: String::new(),
            run: false,
            conclusion: s.state.to_ascii_lowercase(),
        })
        .collect();
    Ok(CheckReading { checks, read })
}

#[derive(Deserialize)]
struct PipelineRow {
    #[serde(default)]
    uuid: String,
    #[serde(default)]
    target: PipelineTarget,
}

#[derive(Deserialize, Default)]
struct PipelineTarget {
    #[serde(default)]
    commit: Option<Commit>,
}

#[derive(Deserialize)]
struct StepRow {
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: StepState,
}

#[derive(Deserialize, Default)]
struct StepState {
    #[serde(default)]
    name: String,
    #[serde(default)]
    result: Option<StepResult>,
}

#[derive(Deserialize)]
struct StepResult {
    #[serde(default)]
    name: String,
}

/// The newest pipeline on `commit` from a page of pipelines, newest
/// first: its `uuid`. The page gives the full hash and a pull request
/// the short one, so either may be a prefix of the other.
fn parse_pipeline_on(json: &[u8], commit: &str) -> Result<Option<String>> {
    let page: Page<PipelineRow> = serde_json::from_slice(json).context("parse bitbucket's json")?;
    Ok(page
        .values
        .into_iter()
        .find(|p| {
            p.target
                .commit
                .as_ref()
                .is_some_and(|c| crate::github::same_commit(&c.hash, commit))
        })
        .map(|p| p.uuid))
}

/// The step named `step` from a pipeline's steps: passed once completed
/// successfully, failed once completed otherwise, pending before.
fn parse_step(json: &[u8], step: &str) -> Result<Checks> {
    let page: Page<StepRow> = serde_json::from_slice(json).context("parse bitbucket's json")?;
    let Some(row) = page.values.iter().find(|r| r.name == step) else {
        return Ok(Checks::None);
    };
    if row.state.name != "COMPLETED" {
        return Ok(Checks::Pending);
    }
    match row.state.result.as_ref().map(|r| r.name.as_str()) {
        Some("SUCCESSFUL") => Ok(Checks::Passed),
        _ => Ok(Checks::Failed(vec![row.name.clone()])),
    }
}

#[derive(Deserialize)]
struct DiffstatPage {
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    values: Vec<DiffstatRow>,
}

#[derive(Deserialize)]
struct DiffstatRow {
    #[serde(default)]
    status: String,
}

/// Whether a pull request's `diffstat` marks any path as a conflict,
/// read through `get` from `url` and following `next`: `None` for a page
/// that cannot be parsed. A page that cannot be fetched is an error.
fn diffstat_conflicts(
    url: String,
    mut get: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<Option<bool>> {
    let mut url = Some(url);
    let mut pages = 0;
    while let Some(next) = url.take() {
        let Ok(page) = serde_json::from_slice::<DiffstatPage>(&get(&next)?) else {
            return Ok(None);
        };
        let conflict = page.values.iter().any(|r| {
            matches!(
                r.status.as_str(),
                "merge conflict" | "local deleted" | "remote deleted"
            )
        });
        if conflict {
            return Ok(Some(true));
        }
        pages += 1;
        url = page.next.filter(|_| pages < DIFFSTAT_PAGES);
    }
    Ok(Some(false))
}

/// An open pull request with what its `diffstat` says about merging
/// it. A `diffstat` that could not be fetched or read leaves it unknown
/// rather than failing the reading of the PR.
fn with_diffstat(mut pr: PullRequest, conflicts: Result<Option<bool>>) -> PullRequest {
    pr.mergeable = match conflicts {
        Ok(Some(true)) => Some("conflicting".to_owned()),
        Ok(Some(false)) => Some("clean".to_owned()),
        Ok(None) => {
            log::warn!("PR #{}: its diffstat could not be parsed", pr.number);
            None
        }
        Err(e) => {
            log::warn!("PR #{}: its diffstat could not be read: {e:#}", pr.number);
            None
        }
    };
    pr
}

/// The most `diffstat` pages followed for one pull request.
const DIFFSTAT_PAGES: usize = 20;

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

impl Bitbucket {
    /// An open pull request with its `mergeable` read from its
    /// `diffstat`; any other as it is.
    fn with_mergeable(&self, repo: &str, pr: PullRequest) -> PullRequest {
        if pr.state != "open" {
            return pr;
        }
        let url = format!(
            "{API_ROOT}/repositories/{repo}/pullrequests/{}/diffstat?pagelen=500&fields=next,values.status",
            pr.number
        );
        let conflicts = diffstat_conflicts(url, |url| self.get(url));
        with_diffstat(pr, conflicts)
    }
}

impl PullRequests for Bitbucket {
    fn find(&self, repo: &str, branch: &str) -> Result<Option<PullRequest>> {
        let q = encode(&format!("source.branch.name=\"{branch}\""));
        let url = format!(
            "{API_ROOT}/repositories/{repo}/pullrequests?q={q}&state=OPEN&state=MERGED&state=DECLINED&state=SUPERSEDED&pagelen=50"
        );
        let pr = parse_prs(&self.get(&url)?)?;
        Ok(pr.map(|pr| self.with_mergeable(repo, pr)))
    }

    fn by_number(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let url = format!("{API_ROOT}/repositories/{repo}/pullrequests/{number}");
        let pr = parse_pr(&self.get(&url)?)?;
        Ok(self.with_mergeable(repo, pr))
    }

    fn checks(&self, repo: &str, number: u64, _head: &str) -> Result<CheckReading> {
        let url =
            format!("{API_ROOT}/repositories/{repo}/pullrequests/{number}/statuses?pagelen=100");
        parse_status_reading(&self.get(&url)?)
    }

    fn commit_run(&self, repo: &str, commit: &str, step: Option<&str>) -> Result<Checks> {
        let Some(step) = step else {
            let url = format!(
                "{API_ROOT}/repositories/{repo}/commit/{}/statuses?pagelen=100",
                encode(commit)
            );
            return parse_statuses(&self.get(&url)?);
        };
        // The newest pipelines, matched to the commit here rather than
        // by a query on the target.
        let url = format!("{API_ROOT}/repositories/{repo}/pipelines/?sort=-created_on&pagelen=50");
        let Some(uuid) = parse_pipeline_on(&self.get(&url)?, commit)? else {
            return Ok(Checks::None);
        };
        let url = format!(
            "{API_ROOT}/repositories/{repo}/pipelines/{}/steps/?pagelen=100",
            encode(&uuid)
        );
        parse_step(&self.get(&url)?, step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bitbucket_remote_is_read_in_every_spelling_and_others_are_not() {
        for url in [
            "git@bitbucket.org:example-co/orchard-backend.git",
            "https://bitbucket.org/example-co/orchard-backend.git",
            "https://me@bitbucket.org/example-co/orchard-backend",
            "ssh://git@bitbucket.org/example-co/orchard-backend.git",
            "git@ssh.bitbucket.org:example-co/orchard-backend.git",
            "ssh://git@ssh.bitbucket.org/example-co/orchard-backend",
        ] {
            assert_eq!(
                bitbucket_repo(url).as_deref(),
                Some("example-co/orchard-backend")
            );
        }
        assert_eq!(bitbucket_repo("git@github.com:msull/switchboard.git"), None);
    }

    #[test]
    fn a_pull_request_page_gives_the_open_one_with_its_short_head() {
        let json = br#"{"values":[
            {"id":3,"state":"DECLINED","source":{"commit":{"hash":"aaaaaaaaaaaa"}},"links":{"html":{"href":"https://bitbucket.org/w/r/pull-requests/3"}}},
            {"id":7,"state":"OPEN","source":{"commit":{"hash":"fa62f3f78577"}},"links":{"html":{"href":"https://bitbucket.org/w/r/pull-requests/7"}}}
        ]}"#;
        let pr = parse_prs(json).unwrap().unwrap();
        assert_eq!(
            (pr.number, pr.state.as_str(), pr.head.as_str()),
            (7, "open", "fa62f3f78577")
        );
        assert_eq!(pr.url, "https://bitbucket.org/w/r/pull-requests/7");
        let merged = br#"{"values":[{"id":2,"state":"MERGED","source":{"commit":{"hash":"bb"}}}]}"#;
        assert_eq!(parse_prs(merged).unwrap().unwrap().state, "merged");
        assert!(parse_prs(br#"{"values":[]}"#).unwrap().is_none());
    }

    #[test]
    fn statuses_read_as_none_pending_passed_or_failed_by_name() {
        assert_eq!(parse_statuses(br#"{"values":[]}"#).unwrap(), Checks::None);
        let pending = br#"{"values":[{"name":"build","state":"INPROGRESS"},{"name":"lint","state":"SUCCESSFUL"}]}"#;
        assert_eq!(parse_statuses(pending).unwrap(), Checks::Pending);
        let failed = br#"{"values":[{"name":"build","state":"FAILED"},{"name":"lint","state":"SUCCESSFUL"}]}"#;
        assert_eq!(
            parse_statuses(failed).unwrap(),
            Checks::Failed(vec!["build".into()])
        );
        let passed = br#"{"values":[{"name":"build","state":"SUCCESSFUL"}]}"#;
        assert_eq!(parse_statuses(passed).unwrap(), Checks::Passed);
    }

    #[test]
    fn a_merged_pull_request_gives_its_merge_commit_from_the_list_and_by_number() {
        let list = br#"{"values":[{"id":12,"state":"MERGED","title":"Add x","source":{"branch":{"name":"feature/x"},"commit":{"hash":"0a1b2c3d4e5f"}},"destination":{"branch":{"name":"main"},"commit":{"hash":"9f8e7d6c5b4a"}},"merge_commit":{"hash":"5e6f7a8b9c0d"},"links":{"html":{"href":"https://bitbucket.org/example-co/orchard-backend/pull-requests/12"}}}]}"#;
        let pr = parse_prs(list).unwrap().unwrap();
        assert_eq!(pr.merge_commit.as_deref(), Some("5e6f7a8b9c0d"));
        let one = br#"{"id":12,"state":"MERGED","merge_commit":{"hash":"5e6f7a8b9c0d"}}"#;
        assert_eq!(
            parse_pr(one).unwrap().merge_commit.as_deref(),
            Some("5e6f7a8b9c0d")
        );
        let open = br#"{"id":13,"state":"OPEN","merge_commit":null}"#;
        assert_eq!(parse_pr(open).unwrap().merge_commit, None);
    }

    #[test]
    fn a_named_step_is_read_from_the_pipeline_on_the_commit() {
        let pipelines = br#"{"values":[
            {"uuid":"{11111111-2222-3333-4444-555555555555}","target":{"ref_name":"main","commit":{"hash":"aaaaaaaaaaaabbbbbbbbbbbbccccccccccccdddd"}}},
            {"uuid":"{66666666-7777-8888-9999-000000000000}","target":{"ref_name":"main","commit":{"hash":"5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f"}}}
        ]}"#;
        assert_eq!(
            parse_pipeline_on(pipelines, "5e6f7a8b9c0d")
                .unwrap()
                .as_deref(),
            Some("{66666666-7777-8888-9999-000000000000}")
        );
        assert_eq!(parse_pipeline_on(pipelines, "123456789abc").unwrap(), None);
        let steps = br#"{"values":[
            {"name":"Build","state":{"name":"COMPLETED","result":{"name":"SUCCESSFUL"}}},
            {"name":"Deploy to dev","state":{"name":"IN_PROGRESS"}},
            {"name":"Deploy to prod","state":{"name":"COMPLETED","result":{"name":"FAILED"}}}
        ]}"#;
        assert_eq!(parse_step(steps, "Build").unwrap(), Checks::Passed);
        assert_eq!(parse_step(steps, "Deploy to dev").unwrap(), Checks::Pending);
        assert_eq!(
            parse_step(steps, "Deploy to prod").unwrap(),
            Checks::Failed(vec!["Deploy to prod".into()])
        );
        assert_eq!(parse_step(steps, "Smoke").unwrap(), Checks::None);
    }

    /// `diffstat_conflicts` over `pages`, served in order whatever URL
    /// is asked for, with the URLs asked for.
    fn conflicts_over(pages: &[&[u8]]) -> (Result<Option<bool>>, Vec<String>) {
        let mut asked = Vec::new();
        let mut served = pages.iter();
        let read = diffstat_conflicts("first".into(), |url| {
            asked.push(url.to_owned());
            served
                .next()
                .map(|p| p.to_vec())
                .ok_or_else(|| anyhow::anyhow!("no page"))
        });
        (read, asked)
    }

    #[test]
    fn a_diffstat_reads_conflicting_on_any_conflicted_path_and_clean_otherwise() {
        for status in ["merge conflict", "local deleted", "remote deleted"] {
            let json = format!(r#"{{"values":[{{"status":"modified"}},{{"status":"{status}"}}]}}"#);
            let (read, _) = conflicts_over(&[json.as_bytes()]);
            assert_eq!(read.unwrap(), Some(true), "{status}");
        }
        let (read, asked) = conflicts_over(&[
            br#"{"values":[{"status":"modified"},{"status":"added"}],"next":"page2"}"#,
            br#"{"values":[{"status":"merge conflict"}],"next":"page3"}"#,
        ]);
        assert_eq!(read.unwrap(), Some(true), "found on the second page");
        assert_eq!(asked, ["first", "page2"], "and read no further");
        let (read, _) = conflicts_over(&[br#"{"values":[]}"#]);
        assert_eq!(read.unwrap(), Some(false));
        let (read, _) = conflicts_over(&[b"<html>"]);
        assert_eq!(read.unwrap(), None);
        let (read, _) = conflicts_over(&[br#"{"values":[],"next":"page2"}"#]);
        assert!(read.is_err(), "a page that cannot be fetched");
    }

    #[test]
    fn a_pull_request_is_unknown_to_merge_until_its_diffstat_is_read() {
        let json = br#"{"id":7,"state":"OPEN","source":{"commit":{"hash":"fa62f3f78577"}}}"#;
        let pr = parse_pr(json).unwrap();
        assert_eq!(pr.mergeable, None);
        let clean = with_diffstat(pr.clone(), Ok(Some(false)));
        assert_eq!(clean.mergeable.as_deref(), Some("clean"));
        let conflicting = with_diffstat(pr.clone(), Ok(Some(true)));
        assert_eq!(conflicting.mergeable.as_deref(), Some("conflicting"));
        // A failed diffstat leaves the PR readable, its merge unknown.
        let failed = with_diffstat(pr.clone(), Err(anyhow::anyhow!("bitbucket: 409")));
        assert_eq!((failed.number, failed.mergeable), (7, None));
        let garbled = with_diffstat(pr, Ok(None));
        assert_eq!(garbled.mergeable, None);
    }

    #[test]
    fn credentials_come_from_the_env_file_when_the_environment_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("env");
        std::fs::write(
            &file,
            "export BITBUCKET_EMAIL=\"me@example.com\"\nBITBUCKET_API_TOKEN=tok'en\n",
        )
        .unwrap();
        let bb = Bitbucket::new(file);
        // The test environment has no Bitbucket variables set.
        assert!(std::env::var("BITBUCKET_API_TOKEN").is_err());
        let (email, token) = bb.credentials().unwrap();
        assert_eq!(
            (email.as_str(), token.as_str()),
            ("me@example.com", "tok'en")
        );
        let none = Bitbucket::new(dir.path().join("missing"));
        assert!(
            none.credentials()
                .unwrap_err()
                .to_string()
                .contains("cannot be read")
        );
    }
}
