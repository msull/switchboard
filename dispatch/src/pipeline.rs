//! The pipeline file: one TOML document per project, the whole schema of
//! `docs/dispatch.md` parsed and checked here, including the parts the
//! runner parks on rather than runs. A ticket runs from the copy taken
//! when it was made; the project's file only shapes tickets taken
//! afterwards.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use switchboard_control::valid_set_name;

use crate::NoteUse;
use crate::history::Commits;
use crate::scheduler::lane_gate_command;

/// What one file's text holds: problems that refuse it, and notes that
/// do not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// Every key path of `source` that is not in `parsed`: a key the parser
/// ignores (a misspelling, a key on the wrong table), which serde drops
/// without a word. A value the parser reshapes (`context`, `writes`,
/// `on_dirty`) is compared by presence alone. A key spelled with its
/// default (`false`, an empty list) is not reported: the serializer
/// leaves those out, so it is absent from `parsed` though the parser
/// read it.
#[must_use]
pub fn unknown_keys(source: &toml::Table, parsed: &toml::Table) -> Vec<String> {
    fn walk(source: &toml::Table, parsed: &toml::Table, at: &str, out: &mut Vec<String>) {
        for (key, value) in source {
            let path = format!("{at}{key}");
            let Some(back) = parsed.get(key) else {
                let is_default = match value {
                    toml::Value::Boolean(b) => !b,
                    toml::Value::Array(a) => a.is_empty(),
                    _ => false,
                };
                if !is_default {
                    out.push(path);
                }
                continue;
            };
            match (value, back) {
                (toml::Value::Table(s), toml::Value::Table(p)) => {
                    walk(s, p, &format!("{path}."), out);
                }
                (toml::Value::Array(s), toml::Value::Array(p)) => {
                    for (i, (s, p)) in s.iter().zip(p).enumerate() {
                        if let (toml::Value::Table(s), toml::Value::Table(p)) = (s, p) {
                            walk(s, p, &format!("{path}[{i}]."), out);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(source, parsed, "", &mut out);
    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pipeline {
    pub version: u32,
    pub project: ProjectSection,
    pub source: Source,
    #[serde(default)]
    pub lanes: Vec<Lane>,
    #[serde(default)]
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub operators: BTreeMap<String, Operator>,
    #[serde(default)]
    pub stages: Vec<Stage>,
    #[serde(default)]
    pub policy: Policy,
    /// The project's supervisor session, when it has one. Read only from
    /// the live `pipelines/<project>.toml`, never from a ticket's copy.
    #[serde(default)]
    pub supervisor: Option<Supervisor>,
    /// `[after]`: commands run when a ticket is parked and before a
    /// close removes its trees. Read from the ticket's copy. Not written
    /// when empty, so a pipeline without it hashes as it did before.
    #[serde(default, skip_serializing_if = "After::is_empty")]
    pub after: After,
}

/// `[after]`: one argv for each, run as the ticket's own command (no
/// lane) in its primary tree. A table, because a bare top-level key must
/// come before every table in TOML.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct After {
    /// Run once a park has stopped everything, before the ticket reads
    /// `parked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub park: Option<Vec<String>>,
    /// Run once a close has stopped everything, before its trees are
    /// removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<Vec<String>>,
}

impl After {
    /// Whether neither command is named.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.park.is_none() && self.close.is_none()
    }
}

/// `[supervisor]`: one long-lived agent per project that watches its
/// tickets and answers the decisions `decides` lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Supervisor {
    /// What the supervisor is for, in the owner's words; the seed opens
    /// with it.
    pub guidance: String,
    /// Files to read first, relative to the workspace.
    #[serde(default)]
    pub read: Vec<PathBuf>,
    /// What makes the workspace: one argv, or `[[supervisor.setup]]`
    /// entries for several. Absent, `git clone <repo> .` for a project
    /// with a `repo`, an empty directory for one with a `root`.
    #[serde(default)]
    pub setup: SupervisorSetup,
    /// `--model` for the session.
    #[serde(default)]
    pub model: Option<String>,
    /// The decisions the supervisor may answer; every other is the
    /// owner's.
    #[serde(default)]
    pub decides: Vec<String>,
    /// Whether the supervisor merges a ticket's pull request itself once
    /// its checks pass and its body is clean. True gives the session
    /// allow rules for `gh pr` and `git pull`; false (the default) has
    /// it report a green pull request and stop, so the owner merges.
    #[serde(default)]
    pub merges: bool,
    /// Capabilities beyond decisions that the supervisor may use; every
    /// other is the owner's. `runner`: stop, start and restart the
    /// runner the app runs; `restart`: `dispatch restart <ticket>
    /// [<stage>]` on the supervisor's own project's tickets, never while
    /// one runs a deploy. Not written when empty, so a
    /// table without it hashes into the seed as it did before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub may: Vec<String>,
    /// Paired device names whose owner-channel messages carry the owner's
    /// word. It picks the line those messages are headed with and nothing
    /// else. Not written when empty, so a table without it hashes into the
    /// seed as it did before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
}

/// `setup = [...]` (one argv, the shape of a lane's `setup`) or
/// `[[supervisor.setup]] argv = [...]` (several).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SupervisorSetup {
    One(Vec<String>),
    Many(Vec<SetupEntry>),
}

impl Default for SupervisorSetup {
    fn default() -> Self {
        Self::One(Vec::new())
    }
}

/// One command of a supervisor's setup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetupEntry {
    pub argv: Vec<String>,
}

impl SupervisorSetup {
    /// Every argv in order; empty when the table names none.
    #[must_use]
    pub fn argvs(&self) -> Vec<Vec<String>> {
        match self {
            Self::One(argv) if argv.is_empty() => Vec::new(),
            Self::One(argv) => vec![argv.clone()],
            Self::Many(entries) => entries.iter().map(|e| e.argv.clone()).collect(),
        }
    }
}

/// Answers that are easily mistaken for decisions in `decides`, with
/// the decisions that take them.
const ANSWERS: &[(&str, &str)] = &[
    ("recheck", "`pr`, `refresh` and `merge`"),
    ("continue", "`paused`"),
    ("keep", "`rerun`"),
    ("check", "`rerun`"),
    ("proceed", "a human gate's decision"),
    ("reuse", "`branch`"),
    ("fresh", "`branch`"),
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectSection {
    pub name: String,
    /// The repository's URL. Dispatch keeps its own clone of it under
    /// its data directory, fetched before every cut, and every ticket
    /// works in a worktree of that clone; the user's checkout is never
    /// touched. One of `repo` and `root`.
    #[serde(default)]
    pub repo: Option<String>,
    /// A directory to work in as it is, with no branch and no clone:
    /// for a project that is not a repository. One of `repo` and `root`.
    #[serde(default)]
    pub root: Option<PathBuf>,
    /// The branch tickets branch from, in the clone's `remote`.
    #[serde(default = "default_base")]
    pub base: String,
    #[serde(default = "default_remote")]
    pub remote: String,
    /// Where tickets' trees go; absent, Dispatch's own `worktrees`
    /// directory.
    #[serde(default)]
    pub worktrees: Option<PathBuf>,
    /// The Switchboard workspace every ticket's project goes in.
    pub space: String,
    /// Other places the repository lives (a mirror), by remote name,
    /// where a pull request may be taken from: `dispatch take .. pr
    /// <name>:<lane>/<n>`.
    #[serde(default)]
    pub remotes: BTreeMap<String, String>,
    /// The template a ticket's branch is named by, from the fields
    /// `{number}`, `{slug}`, `{key}` and `{type}`; absent,
    /// `dispatch/{number}-{slug}`. See [`crate::branch`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// A regular expression run on the issue title for `{key}`: its one
    /// capture group, or the group named `key`, is the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_key: Option<String>,
    /// `{type}` when the ticket has no `type:` label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_type: Option<String>,
}

fn default_base() -> String {
    "main".into()
}

fn default_remote() -> String {
    "origin".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Source {
    Github {
        repo: String,
        label: String,
        #[serde(default)]
        lane_hints: BTreeMap<String, String>,
    },
    TaskFile {
        path: PathBuf,
        marker: String,
    },
    Manual,
    /// Tickets are taken from pull requests named on the command line,
    /// one per lane; the pipeline reviews them and pushes nothing.
    PullRequest,
}

impl Source {
    /// The `kind` the pipeline file spells it with.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Source::Github { .. } => "github",
            Source::TaskFile { .. } => "task-file",
            Source::Manual => "manual",
            Source::PullRequest => "pull-request",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lane {
    pub name: String,
    /// Where the lane lives inside the ticket's tree; `.` for a
    /// single-repository project.
    pub path: PathBuf,
    /// A repository of the lane's own (a workspace of several): Dispatch
    /// clones it too and cuts the lane as a worktree of that clone at
    /// `path` inside the ticket's tree, so the layout matches a checkout.
    #[serde(default)]
    pub repo: Option<String>,
    /// The branch this lane branches from; absent, the project's. On a
    /// lane with a `repo` of its own, `commit:<sha>` pins a commit the
    /// lane is cut from and never moves off.
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub remote: Option<String>,
    /// Other places this lane's repository lives, by remote name; see
    /// the project's.
    #[serde(default)]
    pub remotes: BTreeMap<String, String>,
    /// Run once in a new worktree.
    #[serde(default)]
    pub setup: Vec<String>,
    /// What a stage that serves this lane runs: one process (a table) or
    /// a list of named ones.
    #[serde(default)]
    pub serve: Option<ServeSpec>,
    /// Paths this lane's setup, gates, checks and command reviewers may
    /// write besides the ticket's trees, when `[policy] confine` is on:
    /// the caches its tools fill (`~/.cargo`, `~/.cache/uv`, `~/.npm`).
    /// `~` is expanded.
    #[serde(default)]
    pub writable: Vec<PathBuf>,
    /// Lanes whose pull requests must merge before this lane's merge
    /// question is asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_after: Vec<String>,
    /// Also wait for the base's pipeline on each such lane's merge
    /// commit: `true` until it finishes, a step's name until that step
    /// passes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_after_deploy: Option<MergeAfterDeploy>,
    /// This lane's branch template, over the project's; only on a lane
    /// with its own `repo`, since the others share the ticket's tree and
    /// so its one branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// How much of a merged lane's base pipeline a `merge_after` waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MergeAfterDeploy {
    /// `true`: the whole run on the merge commit; `false` waits for the
    /// merge alone.
    Done(bool),
    /// The step of that name.
    Step(String),
}

/// What a lane's merge waits for of each `merge_after` lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeployWait<'a> {
    /// Its merge alone.
    Merge,
    /// The whole base run on its merge commit.
    Run,
    /// That step of the run.
    Step(&'a str),
}

impl Lane {
    /// What this lane's merge waits for after each `merge_after` lane
    /// merges.
    #[must_use]
    pub fn deploy_wait(&self) -> DeployWait<'_> {
        match &self.merge_after_deploy {
            None | Some(MergeAfterDeploy::Done(false)) => DeployWait::Merge,
            Some(MergeAfterDeploy::Done(true)) => DeployWait::Run,
            Some(MergeAfterDeploy::Step(step)) => DeployWait::Step(step),
        }
    }

    /// The lanes of `merge_after` among `chosen`, the lanes a ticket
    /// chose: one it did not choose holds nothing.
    #[must_use]
    pub fn merge_after_among(&self, chosen: &[&str]) -> Vec<&str> {
        self.merge_after
            .iter()
            .map(String::as_str)
            .filter(|d| chosen.contains(d))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Serve {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: String,
    pub ready: Ready,
}

impl Serve {
    /// Every field the `serve.env` values name, in key order.
    #[must_use]
    pub fn refs(&self) -> Vec<ServeRef> {
        self.env.values().flat_map(|v| ServeRef::parse(v)).collect()
    }

    /// The other lanes the `serve.env` values name, by URL or by port.
    #[must_use]
    pub fn named_lanes(&self) -> BTreeSet<String> {
        self.refs()
            .into_iter()
            .filter_map(|r| r.lane().map(str::to_owned))
            .collect()
    }
}

/// A field in braces in a `serve.env` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeRef {
    /// `{port}`: the lane's own port.
    Port,
    /// `{services.<lane>}`: that lane's URL.
    Url(String),
    /// `{ports.<lane>}`: that lane's port.
    PortOf(String),
    /// Anything else between braces, or a brace left open; validation
    /// refuses it. Holds the text as written (braces included for a
    /// closed field, the raw tail for an open one), since `token` hands
    /// it back to error messages and to the substitution.
    Unknown(String),
}

impl ServeRef {
    /// The fields of one `serve.env` value, in the order they appear.
    #[must_use]
    pub fn parse(value: &str) -> Vec<ServeRef> {
        let mut refs = Vec::new();
        let mut rest = value;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            let Some(close) = after.find('}') else {
                refs.push(ServeRef::Unknown(rest[open..].to_owned()));
                break;
            };
            let field = &after[..close];
            refs.push(if field == "port" {
                ServeRef::Port
            } else if let Some(lane) = field.strip_prefix("services.") {
                ServeRef::Url(lane.to_owned())
            } else if let Some(lane) = field.strip_prefix("ports.") {
                ServeRef::PortOf(lane.to_owned())
            } else {
                ServeRef::Unknown(format!("{{{field}}}"))
            });
            rest = &after[close + 1..];
        }
        refs
    }

    /// The lane it names, for a field of another lane.
    #[must_use]
    pub fn lane(&self) -> Option<&str> {
        match self {
            ServeRef::Url(l) | ServeRef::PortOf(l) => Some(l),
            ServeRef::Port | ServeRef::Unknown(_) => None,
        }
    }

    /// The text it stands for in a value.
    #[must_use]
    pub fn token(&self) -> String {
        match self {
            ServeRef::Port => "{port}".to_owned(),
            ServeRef::Url(l) => format!("{{services.{l}}}"),
            ServeRef::PortOf(l) => format!("{{ports.{l}}}"),
            ServeRef::Unknown(t) => t.clone(),
        }
    }
}

/// A lane's `serve`: the single table, one process, or a list of named
/// processes, each in its own service session. The list is ordered: the
/// first process's `url` is the one the tester is given.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ServeSpec {
    One(Serve),
    Many(Vec<Process>),
}

/// One process of a lane's `serve` list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Process {
    /// Unique in the lane; it names the process's session, record and
    /// log directory. `None` only for the single table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Where the process answers, with `{port}` in it; a process with
    /// no `url` and no `{port}` in its `argv` or `env` is given no port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The probe that says it is up; without one it is up once its
    /// session runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<Ready>,
}

impl ServeSpec {
    /// The lane's processes in order; the single table is one process
    /// with no name.
    #[must_use]
    pub fn processes(&self) -> Cow<'_, [Process]> {
        match self {
            Self::One(s) => Cow::Owned(vec![Process {
                name: None,
                argv: s.argv.clone(),
                env: s.env.clone(),
                url: Some(s.url.clone()),
                ready: Some(s.ready.clone()),
            }]),
            Self::Many(list) => Cow::Borrowed(list),
        }
    }

    /// Every field the processes' `env` values name, process by
    /// process.
    #[must_use]
    pub fn refs(&self) -> Vec<ServeRef> {
        self.processes().iter().flat_map(Process::refs).collect()
    }

    /// The other lanes any process's `env` names, by URL or by port:
    /// the lane starts after them all.
    #[must_use]
    pub fn named_lanes(&self) -> BTreeSet<String> {
        self.processes()
            .iter()
            .flat_map(Process::named_lanes)
            .collect()
    }
}

impl Process {
    /// The other lanes the `env` values name, by URL or by port.
    #[must_use]
    pub fn named_lanes(&self) -> BTreeSet<String> {
        self.refs()
            .into_iter()
            .filter_map(|r| r.lane().map(str::to_owned))
            .collect()
    }

    /// Every field the `env` values name, in key order.
    #[must_use]
    pub fn refs(&self) -> Vec<ServeRef> {
        self.env.values().flat_map(|v| ServeRef::parse(v)).collect()
    }

    /// Whether it is given a port: it has an address, or its command
    /// or environment names one.
    #[must_use]
    pub fn wants_port(&self) -> bool {
        self.url.is_some()
            || self.argv.iter().any(|a| a.contains("{port}"))
            || self.env.values().any(|v| v.contains("{port}"))
    }
}

/// A table or an array under one key. A visitor rather than an untagged
/// derive, so a field missing from either shape is reported by name
/// instead of as "did not match any variant".
impl<'de> Deserialize<'de> for ServeSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Shape;
        impl<'de> serde::de::Visitor<'de> for Shape {
            type Value = ServeSpec;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a serve table or a list of named processes")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<ServeSpec, A::Error> {
                Serve::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(ServeSpec::One)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> std::result::Result<ServeSpec, A::Error> {
                Vec::<Process>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(ServeSpec::Many)
            }
        }
        d.deserialize_any(Shape)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ready {
    pub http: String,
    pub within_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resource {
    pub name: String,
    #[serde(default = "one")]
    pub count: u32,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperatorKind {
    Claude,
    Codex,
    /// Not an agent: a fixed command from the pipeline file, run as a
    /// child of the runner. Only a code review stage's reviewer may be
    /// one (local tooling: a linter, a type checker).
    Command,
}

/// What each kind of agent needs from its launch. A new kind is one
/// variant here plus these answers; the scheduler asks, never matches.
impl OperatorKind {
    /// The kind as records spell it: `claude`, `codex` or `command`.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Command => "command",
        }
    }

    /// Whether a reviewer of this kind works in the ticket's tree, where
    /// the code is and where the tree's trust was already granted, or
    /// must sit in the attempt directory because it can only write
    /// there. Codex's sandbox writes inside its cwd alone.
    #[must_use]
    pub fn reviews_in_tree(self) -> bool {
        match self {
            Self::Claude | Self::Command => true,
            Self::Codex => false,
        }
    }

    /// Whether this kind is an agent in a Switchboard session at all.
    #[must_use]
    fn is_agent(self) -> bool {
        !matches!(self, Self::Command)
    }

    /// The flags that let this kind write into `dir` unasked when `dir`
    /// is outside its cwd. Claude Code writes elsewhere only under an
    /// allow rule for the path (an added directory still asks before
    /// creating a file); Codex has no such flag, so it is given `dir`
    /// as its cwd instead.
    #[must_use]
    pub fn write_flags(self, dir: &std::path::Path) -> Vec<String> {
        match self {
            Self::Claude => vec![
                "--allowedTools".into(),
                format!("Edit(//{}/**)", dir.display()),
            ],
            Self::Codex | Self::Command => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Operator {
    pub kind: OperatorKind,
    /// Extra flags for the agent's command line, such as a model. Each
    /// may name the fields a prompt may, and stays one argument.
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub guidance: String,
    #[serde(default)]
    pub budget_usd: f64,
    /// Present on a reviewer: a complete Switchboard workflow definition.
    #[serde(default)]
    pub review: Option<Review>,
    /// For `kind = "command"`: the fixed command, run in the lane (or
    /// `in = "root"`, the tree). Exit 0 is nothing to report, exit 1
    /// with output is findings, anything else is a failure.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(rename = "in", default = "default_run_in")]
    pub run_in: String,
    /// Switchboard environment sets granted to this operator's sessions,
    /// which `switchboard-env exec` resolves for the commands they run.
    /// Names only; Claude Code operators only.
    #[serde(default)]
    pub env: Vec<String>,
}

/// `operator`'s environment sets, then `stage`'s, each once in the order
/// first listed: what a session of that operator in that stage is
/// granted.
#[must_use]
pub fn env_sets(operator: Option<&Operator>, stage: Option<&Stage>) -> Vec<String> {
    let mut sets: Vec<String> = Vec::new();
    let names = operator
        .map(|o| o.env.as_slice())
        .unwrap_or_default()
        .iter()
        .chain(stage.map(|s| s.env.as_slice()).unwrap_or_default());
    for name in names {
        if !sets.contains(name) {
            sets.push(name.clone());
        }
    }
    sets
}

fn default_run_in() -> String {
    "lane".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub reviewer: OperatorKind,
    pub review_first: String,
    pub review_round: String,
    pub respond: String,
    pub respond_to_user: String,
    pub handoff: String,
    pub no_feedback: String,
    #[serde(default)]
    pub cap: Option<u32>,
}

/// Where a stage runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Context {
    /// The pipeline's root, before lanes exist or across them.
    #[default]
    Root,
    /// Once per lane the ticket cut.
    Each,
    /// Once in the root with every lane named.
    Joined,
    /// One named lane; skipped when the ticket did not choose it,
    /// unless the stage has `without_lane = "base"`.
    Lane(String),
    /// These lanes only.
    Lanes(Vec<String>),
}

impl<'de> Deserialize<'de> for Context {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            One(String),
            Many(Vec<String>),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::One(s) if s == "root" => Self::Root,
            Raw::One(s) if s == "each" => Self::Each,
            Raw::One(s) if s == "joined" => Self::Joined,
            Raw::One(s) => match s.strip_prefix("lane:") {
                Some(lane) => Self::Lane(lane.to_owned()),
                None => {
                    return Err(serde::de::Error::custom(format!(
                        "context {s:?}: expected root, each, joined, lane:<name> or a list of lanes"
                    )));
                }
            },
            Raw::Many(lanes) => Self::Lanes(lanes),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Gate {
    Command {
        #[serde(default)]
        argv: Option<Vec<String>>,
        #[serde(default)]
        per_lane: Option<BTreeMap<String, Vec<String>>>,
        #[serde(rename = "in", default = "default_run_in")]
        run_in: String,
        /// The name of an earlier stage whose command gate this one
        /// is, by reference: the same command, on any stage with a
        /// command gate. `argv` and `per_lane` beside it are ignored.
        /// Only a review stage reuses a result instead of running it.
        #[serde(default)]
        like: Option<String>,
        /// `allow` or `deny`: this gate's own network policy when it runs
        /// confined, over `[policy] network`. A gate given by `like`
        /// takes the referenced gate's.
        #[serde(default)]
        network: Option<crate::git::Network>,
    },
    External {
        check: String,
        #[serde(default)]
        provider: Option<String>,
        /// A pending decision while the fact is awaited.
        #[serde(default)]
        decision: Option<String>,
        /// For `pr-checks`: `"none"` when the repository runs no CI, so
        /// the gate passes on a PR at the head alone instead of asking
        /// about the missing checks every time.
        #[serde(default)]
        checks: Option<String>,
    },
    Human {
        decision: String,
        #[serde(default)]
        confirm: bool,
        /// The question asked after the default one (the branch, its
        /// diff, the tree, the notes and what is deployed), rendered as
        /// a prompt when the gate asks. Refused on the `lanes` gate,
        /// which asks its own.
        #[serde(default)]
        question: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage {
    pub name: String,
    /// Present: an agent stage.
    #[serde(default)]
    pub operator: Option<String>,
    /// Present: a workflow stage run by this reviewer operator.
    #[serde(default)]
    pub review: Option<String>,
    #[serde(default)]
    pub context: Context,
    /// The artifacts the stage writes; each name expands as `{name}` in
    /// the prompt. The file spells one as a name or as `{ name, secret }`.
    #[serde(default)]
    pub writes: Vec<Write>,
    /// The artifact a workflow stage reviews.
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub manifest: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub gate: Option<Gate>,
    #[serde(default)]
    pub needs: Vec<String>,
    #[serde(default)]
    pub release: Option<String>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub before: BTreeMap<String, Vec<String>>,
    /// Present: a code review stage; the operators that review the
    /// lane's branch, at once, each round.
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// The operator that addresses a round's findings on the branch;
    /// a fresh session each round.
    #[serde(default)]
    pub implementer: Option<String>,
    /// Review passes a code review stage may make before the findings
    /// left are a question; default 3.
    #[serde(default)]
    pub cap: Option<u32>,
    /// Templates for a code review stage; each has a default.
    #[serde(default)]
    pub review_prompt: Option<String>,
    #[serde(default)]
    pub fix_prompt: Option<String>,
    #[serde(default)]
    pub no_feedback: Option<String>,
    /// The round from which a round with only style points converges;
    /// default 2. Read from the live pipeline file each round.
    #[serde(default)]
    pub style_rounds: Option<u32>,
    /// What a code review stage does to the branch's commits as it
    /// completes; default `keep`. Read from the ticket's copy, so a
    /// ticket's mode never changes halfway.
    #[serde(default)]
    pub commits: Option<Commits>,
    /// This stage's commit stays its own commit of the branch: a later
    /// code review folds with `fold`, which leaves it a unit, and the
    /// stage after the review allows one more commit for it.
    #[serde(default)]
    pub keeps_commit: bool,
    /// What this stage's agent (a code review stage's implementer) gets
    /// when it stops with a dirty tree; absent, the policy's.
    #[serde(default)]
    pub on_dirty: Option<OnDirty>,
    /// Switchboard environment sets for this stage: added to its agents'
    /// own after their operator's, and on a command gate the reason the
    /// gate runs under `switchboard-env exec --` with the runner's
    /// grants. Names only.
    #[serde(default)]
    pub env: Vec<String>,
    /// What a `lane:<name>` gate-only command does when the ticket did
    /// not choose that lane; absent, the stage is skipped.
    #[serde(default)]
    pub without_lane: Option<WithoutLane>,
    /// `false`: a ticket at this stage holds none of the project's
    /// `slots`, whatever runs or is held there. An `Option`, so a
    /// written `true` survives the round trip `unknown_keys` compares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<bool>,
}

/// What a lane's deploy runs when the ticket did not choose the lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WithoutLane {
    /// Deploy the lane's base branch from the project's shared detached
    /// tree, so the stage holds its resource and a tester reads a commit.
    Base,
}

/// The context a deploy of `lane`'s base runs as. Validation refuses a
/// lane by this name in a pipeline that falls back to `lane`, so no
/// lookup of a ticket's lanes finds it.
#[must_use]
pub fn base_context(lane: &str) -> String {
    format!("{lane}@base")
}

/// One artifact a stage writes. A secret one is written by a gate-only
/// command, never read by Dispatch, and deleted when the stage's hold is
/// released.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WriteFile", into = "WriteFile")]
pub struct Write {
    /// The artifact's name: `{name}` in the prompt, `<name>.md` on disk.
    pub name: String,
    /// Written by a gate-only command only, never read by Dispatch, and
    /// deleted when the hold its stage needs is released.
    pub secret: bool,
    /// An evidence directory, not a file: `{name}` is a directory the
    /// writer fills, listed when it finishes and removed some days
    /// after the ticket closes. Read by no other stage.
    pub dir: bool,
}

impl Write {
    /// A plain, readable artifact.
    #[must_use]
    pub fn named(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            secret: false,
            dir: false,
        }
    }
}

/// `Write` as the file spells it: a name, or a table. A plain artifact
/// writes back as a name, so older copies of a pipeline read the same.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum WriteFile {
    Name(String),
    Table {
        name: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        secret: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dir: bool,
    },
}

impl From<WriteFile> for Write {
    fn from(file: WriteFile) -> Self {
        match file {
            WriteFile::Name(name) => Self {
                name,
                secret: false,
                dir: false,
            },
            WriteFile::Table { name, secret, dir } => Self { name, secret, dir },
        }
    }
}

impl From<Write> for WriteFile {
    fn from(w: Write) -> Self {
        if w.secret || w.dir {
            Self::Table {
                name: w.name,
                secret: w.secret,
                dir: w.dir,
            }
        } else {
            Self::Name(w.name)
        }
    }
}

/// The environment variable name for an artifact name: upper-cased,
/// with anything not a letter or digit as `_`.
#[must_use]
pub fn env_key(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Artifact names Dispatch reads itself, which therefore cannot be
/// secret.
const READ_BY_NAME: [&str; 4] = ["plan", "notes", "summary", "checks"];

/// Where a note given with an answer goes, as `Pipeline::note_route`
/// reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteRoute {
    /// The stages that read it, in file order; empty for a note no
    /// agent reads, which is accepted (a `park`).
    Goes(Vec<String>),
    /// Refused, with why and what to answer instead.
    Refused(String),
}

impl NoteRoute {
    /// The route as the port carries it, for a note with `answer`.
    #[must_use]
    pub fn view(&self, answer: &str) -> dispatch_control::NoteRouteView {
        match self {
            Self::Goes(stages) => dispatch_control::NoteRouteView {
                answer: answer.to_owned(),
                goes_to: stages.clone(),
                refusal: None,
            },
            Self::Refused(why) => dispatch_control::NoteRouteView {
                answer: answer.to_owned(),
                goes_to: Vec::new(),
                refusal: Some(why.clone()),
            },
        }
    }

    /// `note goes to: a, b`, `no agent reads this note`, or `None` for
    /// a refusal.
    #[must_use]
    pub fn clause(&self) -> Option<String> {
        match self {
            Self::Refused(_) => None,
            Self::Goes(stages) => Some(dispatch_control::goes_clause(stages)),
        }
    }
}

/// The one reader `NoteRoute::Goes` names for an answer whose own action
/// carries its note.
const NOTE_ACTED_ON: &str = "the stage it acts on";

/// Why a note on `accept` at review question `name` is refused, naming
/// the answers that do carry one, of those in `options`.
fn review_accept_refusal(name: &str, options: &[String]) -> String {
    let takes: Vec<String> = options
        .iter()
        .filter(|o| matches!(o.as_str(), "fix" | "more"))
        .map(|o| format!("`{o}`"))
        .collect();
    let alternative = if takes.is_empty() {
        String::new()
    } else {
        format!(
            ", or answer {} with the note when it is work to be done",
            takes.join(" or ")
        )
    };
    format!("no agent reads a note on `accept` at `{name}`; accept without one{alternative}")
}

/// Whether `answer` is a gate's answer that moves the ticket on to the
/// next stage, so its note is read by a later agent stage alone.
fn moves_on(answer: &str) -> bool {
    matches!(answer, "proceed" | "done")
}

/// Whether `stage` holds work to a forward note: a code review holds
/// the branch, a plan review the plan.
fn holds_to_note(stage: &Stage) -> bool {
    matches!(stage.kind(), StageKind::Review | StageKind::Workflow)
}

/// What a stage is, from which fields it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageKind {
    Agent,
    Workflow,
    GateOnly,
    /// Several reviewers of a branch and an implementer, in rounds.
    Review,
}

/// Every artifact a stage leaves for the stages after it: what it
/// writes, the `checks` log of a command gate, a code review's
/// `summary`, and a workflow's finalized copy of its subject.
fn produced(stage: &Stage) -> impl Iterator<Item = &str> {
    let checks = matches!(stage.gate, Some(Gate::Command { .. })).then_some("checks");
    let summary = (stage.kind() == StageKind::Review).then_some("summary");
    let subject = stage.subject.as_deref().filter(|_| stage.review.is_some());
    stage
        .write_names()
        .chain(checks)
        .chain(summary)
        .chain(subject)
}

/// Review passes a code review stage makes when the file says nothing.
pub const DEFAULT_REVIEW_CAP: u32 = 3;

/// The round from which a round with only style points converges when
/// the file says nothing.
pub const DEFAULT_STYLE_ROUNDS: u32 = 2;

impl Stage {
    #[must_use]
    pub fn kind(&self) -> StageKind {
        if !self.reviewers.is_empty() {
            StageKind::Review
        } else if self.operator.is_some() {
            StageKind::Agent
        } else if self.review.is_some() {
            StageKind::Workflow
        } else {
            StageKind::GateOnly
        }
    }

    /// An agent stage with a human gate: its session stays open for the
    /// owner to work in until they answer the gate, across any number of
    /// Stops.
    #[must_use]
    pub fn held(&self) -> bool {
        self.kind() == StageKind::Agent && matches!(self.gate, Some(Gate::Human { .. }))
    }

    /// The running note of a held stage: its first file artifact, kept
    /// current by every session the stage runs.
    #[must_use]
    pub fn running_note(&self) -> Option<&str> {
        self.write_names().next()
    }

    /// The stage runs in more than one lane context, so it writes one file
    /// per lane under each name.
    #[must_use]
    pub fn runs_per_lane(&self) -> bool {
        match &self.context {
            Context::Each => true,
            Context::Lanes(l) => l.len() > 1,
            Context::Root | Context::Joined | Context::Lane(_) => false,
        }
    }

    /// A gate-only stage whose gate is a command (a deploy).
    #[must_use]
    pub fn is_command_stage(&self) -> bool {
        self.kind() == StageKind::GateOnly && matches!(self.gate, Some(Gate::Command { .. }))
    }

    /// The lane whose base this stage runs when the ticket did not
    /// choose it: a `lane:<name>` stage with `without_lane`.
    #[must_use]
    pub fn fallback_lane(&self) -> Option<&str> {
        match (&self.context, self.without_lane) {
            (Context::Lane(l), Some(WithoutLane::Base)) => Some(l),
            _ => None,
        }
    }

    /// The names of the file artifacts the stage writes; an evidence
    /// directory is not one.
    pub fn write_names(&self) -> impl Iterator<Item = &str> {
        self.writes
            .iter()
            .filter(|w| !w.dir)
            .map(|w| w.name.as_str())
    }

    /// The name of the stage's evidence directory, if it keeps one.
    #[must_use]
    pub fn evidence_dir(&self) -> Option<&str> {
        self.writes.iter().find(|w| w.dir).map(|w| w.name.as_str())
    }

    /// The names of the stage's secret artifacts.
    pub fn secret_writes(&self) -> impl Iterator<Item = &str> {
        self.writes
            .iter()
            .filter(|w| w.secret)
            .map(|w| w.name.as_str())
    }

    /// Whether a ticket at this stage may hold one of the project's
    /// `slots`.
    #[must_use]
    pub fn counts_slot(&self) -> bool {
        self.counts != Some(false)
    }

    /// The review passes a code review stage may make.
    #[must_use]
    pub fn review_cap(&self) -> u32 {
        self.cap.unwrap_or(DEFAULT_REVIEW_CAP)
    }

    /// The round from which a round with only style points converges.
    #[must_use]
    pub fn style_rounds(&self) -> u32 {
        self.style_rounds.unwrap_or(DEFAULT_STYLE_ROUNDS)
    }

    /// What a code review stage does to the branch's commits.
    #[must_use]
    pub fn commits(&self) -> Commits {
        self.commits.unwrap_or_default()
    }
}

/// What an agent that stops with its tree not clean gets before the
/// question: `"ask"` puts the question at once; `{ nudge = N }` first
/// types a line into its session, up to N times, each after a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "OnDirtyFile", into = "OnDirtyFile")]
pub enum OnDirty {
    Ask,
    Nudge(u32),
}

impl Default for OnDirty {
    fn default() -> Self {
        Self::Nudge(1)
    }
}

/// `OnDirty` as the file spells it: a word or a table.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum OnDirtyFile {
    Word(String),
    Table { nudge: u32 },
}

impl TryFrom<OnDirtyFile> for OnDirty {
    type Error = String;

    fn try_from(file: OnDirtyFile) -> Result<Self, String> {
        match file {
            OnDirtyFile::Word(w) if w == "ask" => Ok(Self::Ask),
            OnDirtyFile::Word(w) => {
                Err(format!("on_dirty: {w:?} is not \"ask\" or {{ nudge = N }}"))
            }
            OnDirtyFile::Table { nudge: 0 } => {
                Err("on_dirty: nudge = 0 sends nothing; use \"ask\"".into())
            }
            OnDirtyFile::Table { nudge } => Ok(Self::Nudge(nudge)),
        }
    }
}

impl From<OnDirty> for OnDirtyFile {
    fn from(on: OnDirty) -> Self {
        match on {
            OnDirty::Ask => Self::Word("ask".into()),
            OnDirty::Nudge(nudge) => Self::Table { nudge },
        }
    }
}

/// Dollars per million tokens for one model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<f64>", into = "Vec<f64>")]
pub struct Rate {
    /// Input tokens.
    pub input: f64,
    /// Output tokens.
    pub output: f64,
    /// 5-minute write, 1-hour write, read. `None` for a two-field row,
    /// which prices the cache kinds at zero.
    pub cache: Option<[f64; 3]>,
}

impl TryFrom<Vec<f64>> for Rate {
    type Error = String;

    fn try_from(row: Vec<f64>) -> Result<Self, String> {
        match row[..] {
            [input, output] => Ok(Self {
                input,
                output,
                cache: None,
            }),
            [input, output, five_min, hour, read] => Ok(Self {
                input,
                output,
                cache: Some([five_min, hour, read]),
            }),
            _ => Err(format!(
                "a rate takes 2 numbers [input, output] or 5 [input, output, cache_write_5m, cache_write_1h, cache_read], not {}",
                row.len()
            )),
        }
    }
}

impl From<Rate> for Vec<f64> {
    fn from(r: Rate) -> Self {
        let mut row = vec![r.input, r.output];
        row.extend(r.cache.into_iter().flatten());
        row
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub slots: u32,
    pub waiting_on_me: u32,
    #[serde(default)]
    pub ports: Option<[u16; 2]>,
    /// Dollars per million tokens by model id, each row replacing the
    /// built-in default for its model. Read live, like `slots`.
    #[serde(default)]
    pub rates: BTreeMap<String, Rate>,
    /// Per decision kind: `ask`, `recommend` or `auto`.
    #[serde(default)]
    pub decisions: BTreeMap<String, String>,
    /// Answer Claude Code's folder trust question for an agent stage's
    /// attempt. Claude Code asks it once per clone, not per worktree.
    #[serde(default)]
    pub trust_folders: bool,
    /// How many failed attempts a stage may collect in one context
    /// before the ticket parks instead of asking for another run.
    #[serde(default = "default_max_reruns")]
    pub max_reruns: u32,
    /// Free space on the worktrees' volume, in GB, below which nothing
    /// new starts: a build or an agent on a full disk fails for nothing
    /// and costs the run. Read live, like `slots`.
    #[serde(default = "default_min_free_gb")]
    pub min_free_gb: u32,
    /// Bring a lane's branch up to its base when a stage begins, so a
    /// plan that sat is not implemented on stale code. A clean rebase
    /// is mechanical; a conflict goes to the `rebaser`.
    #[serde(default = "yes")]
    pub refresh: bool,
    /// The operator that rebases a branch whose PR conflicts with its
    /// base, cloned from the lane's implementer; absent, a conflict is
    /// a question.
    #[serde(default)]
    pub rebaser: Option<String>,
    /// How many rebases one PR may get before the conflict is a
    /// question instead.
    #[serde(default = "default_max_rebases")]
    pub max_rebases: u32,
    /// The operator that fixes a branch whose PR checks are red, cloned
    /// from the lane's last agent; absent, red checks are a question.
    #[serde(default)]
    pub fixer: Option<String>,
    /// How many fixes one PR may get before red checks are a question.
    #[serde(default = "default_max_fixes")]
    pub max_fixes: u32,
    /// What an agent that stops with a dirty tree gets before the
    /// question; a stage's own `on_dirty` overrides it. Read from the
    /// ticket's copy, like `max_reruns`.
    #[serde(default)]
    pub on_dirty: OnDirty,
    /// Run setup, command gates, review checks and command reviewers
    /// confined to the ticket's trees, the attempt directory and the
    /// lane's `writable` paths. Off when absent, so a ticket's copy
    /// taken before the key existed keeps running as it did.
    #[serde(default)]
    pub confine: bool,
    /// `allow` or `deny`: whether a confined command may reach off this
    /// machine. Loopback stays open either way. A command gate's own
    /// `network` overrides it.
    #[serde(default)]
    pub network: crate::git::Network,
    /// The reviewer of a conflict's resolution brought up after the last
    /// code review stage; absent, that stage's first reviewer that is
    /// not `style`.
    #[serde(default)]
    pub resolution_reviewer: Option<String>,
    /// An evidence file larger than this many MB is kept on disk but not
    /// listed. Read from the ticket's copy, like `max_reruns`.
    #[serde(default = "default_evidence_file_mb")]
    pub evidence_file_mb: u64,
    /// The files of one attempt's evidence listed until their total
    /// passes this many MB; the rest are kept but not listed.
    #[serde(default = "default_evidence_attempt_mb")]
    pub evidence_attempt_mb: u64,
    /// Days after a ticket closes before its evidence directories are
    /// removed.
    #[serde(default = "default_evidence_keep_days")]
    pub evidence_keep_days: u32,
}

fn default_evidence_file_mb() -> u64 {
    25
}

fn default_evidence_attempt_mb() -> u64 {
    200
}

fn default_evidence_keep_days() -> u32 {
    30
}

fn default_max_fixes() -> u32 {
    2
}

fn default_max_reruns() -> u32 {
    3
}

fn default_min_free_gb() -> u32 {
    10
}

fn yes() -> bool {
    true
}

fn default_max_rebases() -> u32 {
    2
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            slots: 1,
            waiting_on_me: 2,
            ports: None,
            rates: BTreeMap::new(),
            decisions: BTreeMap::new(),
            trust_folders: false,
            max_reruns: default_max_reruns(),
            min_free_gb: default_min_free_gb(),
            refresh: true,
            rebaser: None,
            max_rebases: default_max_rebases(),
            fixer: None,
            max_fixes: default_max_fixes(),
            on_dirty: OnDirty::default(),
            confine: false,
            network: crate::git::Network::default(),
            resolution_reviewer: None,
            evidence_file_mb: default_evidence_file_mb(),
            evidence_attempt_mb: default_evidence_attempt_mb(),
            evidence_keep_days: default_evidence_keep_days(),
        }
    }
}

/// The prefix that makes a lane's `base` a commit rather than a
/// branch. A pin is written, never guessed from hex digits, since a
/// date or a word such as `20251101` or `deadbeef` is a fine branch.
pub const COMMIT_PIN: &str = "commit:";

impl Pipeline {
    /// The branch (or the commit of a pin) a lane branches from: its
    /// own, else the project's.
    #[must_use]
    pub fn lane_base<'a>(&'a self, lane: &'a Lane) -> &'a str {
        let base = lane.base.as_deref().unwrap_or(&self.project.base);
        base.strip_prefix(COMMIT_PIN).unwrap_or(base)
    }

    /// The commit a lane is pinned to: its `base` written
    /// `commit:<sha>`, on a lane with a repository of its own. A pin
    /// anywhere else is refused when the pipeline is validated.
    #[must_use]
    pub fn lane_pin<'a>(&'a self, lane: &'a Lane) -> Option<&'a str> {
        lane.base
            .as_deref()
            .and_then(|b| b.strip_prefix(COMMIT_PIN))
            .filter(|_| lane.repo.is_some())
    }

    #[must_use]
    pub fn lane_remote<'a>(&'a self, lane: &'a Lane) -> &'a str {
        lane.remote.as_deref().unwrap_or(&self.project.remote)
    }

    /// What a lane is cut from: its pinned commit, else the
    /// remote-tracking ref of its base branch. A commit is never put
    /// behind the remote's name, since `origin/<sha>` is no ref.
    #[must_use]
    pub fn lane_start(&self, lane: &Lane) -> String {
        self.lane_pin(lane).map_or_else(
            || format!("{}/{}", self.lane_remote(lane), self.lane_base(lane)),
            str::to_owned,
        )
    }

    /// A named remote of a lane's repository (or the project's, for a
    /// lane without one): the default one, or one of the `remotes`.
    #[must_use]
    pub fn remote_url(&self, lane: Option<&Lane>, name: &str) -> Option<String> {
        let (default_name, default_url, extra) = match lane {
            Some(l) if l.repo.is_some() => (self.lane_remote(l), l.repo.clone(), &l.remotes),
            _ => (
                self.project.remote.as_str(),
                self.project.repo.clone(),
                &self.project.remotes,
            ),
        };
        if name == default_name {
            default_url
        } else {
            extra.get(name).cloned()
        }
    }

    /// Whether tickets work in worktrees of Dispatch's clone (`repo`),
    /// as opposed to in place at `root`.
    #[must_use]
    pub fn cuts_worktrees(&self) -> bool {
        self.project.repo.is_some()
    }

    /// Parse and validate one file's text.
    pub fn parse(text: &str) -> Result<Self> {
        let mut p: Self = toml::from_str(text).context("parse the pipeline file")?;
        p.validate()?;
        if let Some(dir) = &p.project.worktrees {
            p.project.worktrees = Some(crate::store::expand_home(dir));
        }
        for lane in &mut p.lanes {
            for path in &mut lane.writable {
                *path = crate::store::expand_home(path);
            }
        }
        Ok(p)
    }

    /// A short hash of the text a ticket was taken under.
    #[must_use]
    pub fn fingerprint(text: &str) -> String {
        use std::fmt::Write as _;
        let digest = Sha256::digest(text.as_bytes());
        digest.iter().take(6).fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }

    /// The dial for a decision kind; `ask` when the file says nothing.
    #[must_use]
    pub fn dial(&self, decision: &str) -> &str {
        self.policy
            .decisions
            .get(decision)
            .map_or("ask", String::as_str)
    }

    /// What `stage`'s agent gets when it stops with a dirty tree: the
    /// stage's own rule, else the policy's.
    #[must_use]
    pub fn on_dirty(&self, stage: &Stage) -> OnDirty {
        stage.on_dirty.unwrap_or(self.policy.on_dirty)
    }

    #[must_use]
    pub fn lane(&self, name: &str) -> Option<&Lane> {
        self.lanes.iter().find(|l| l.name == name)
    }

    /// A gate names a check Dispatch knows and one the project can answer.
    fn validate_gate(stage: &Stage) -> Result<()> {
        // The lanes gate builds its own question from the lanes, so a
        // `question` there would be silently ignored.
        if let Some(Gate::Human {
            decision,
            question: Some(_),
            ..
        }) = &stage.gate
            && decision == "lanes"
        {
            bail!(
                "stage {:?}: the lanes gate asks its own question; remove question",
                stage.name
            );
        }
        if let Some(Gate::External { check, checks, .. }) = &stage.gate {
            if !matches!(
                check.as_str(),
                "review-finalized" | "pr-checks" | "pr-merged"
            ) {
                bail!(
                    "stage {:?}: {check:?} is not a check Dispatch knows",
                    stage.name
                );
            }
            match checks.as_deref() {
                None => {}
                Some("none") if check == "pr-checks" => {}
                Some(other) => bail!(
                    "stage {:?}: checks = {other:?}; only pr-checks takes checks = \"none\"",
                    stage.name
                ),
            }
        }
        Ok(())
    }

    /// A human gate on a stage that runs something: on an agent stage it
    /// holds the session open for the owner, which needs a Claude Code
    /// operator (Codex reports no Stop to ask at), a running note, and a
    /// plain `proceed`; a workflow stage has no session to hold. A
    /// gate-only stage's human gate is the ordinary look.
    fn validate_held(&self, stage: &Stage) -> Result<()> {
        let Some(Gate::Human { confirm, .. }) = &stage.gate else {
            return Ok(());
        };
        let name = &stage.name;
        match stage.kind() {
            StageKind::Workflow => {
                bail!("stage {name:?}: a workflow stage cannot carry a human gate");
            }
            StageKind::Agent => {}
            StageKind::GateOnly | StageKind::Review => return Ok(()),
        }
        if *confirm {
            bail!(
                "stage {name:?}: an agent stage's human gate is answered proceed; remove confirm"
            );
        }
        let codex = stage
            .operator
            .as_ref()
            .and_then(|o| self.operators.get(o))
            .is_some_and(|o| o.kind == OperatorKind::Codex);
        if codex {
            bail!(
                "stage {name:?}: a held stage needs a Claude Code operator; codex reports no stop to ask at"
            );
        }
        if stage.running_note().is_none() {
            bail!(
                "stage {name:?}: a held stage writes its running note; add one to writes, such as writes = [\"notes\"]"
            );
        }
        Ok(())
    }

    /// A stage's own `on_dirty` goes only where an agent stops and its
    /// tree is judged: an agent stage with a command gate, or a code
    /// review stage's implementer.
    fn validate_on_dirty(stage: &Stage) -> Result<()> {
        let judged = match stage.kind() {
            StageKind::Review => true,
            StageKind::Agent => matches!(stage.gate, Some(Gate::Command { .. })),
            StageKind::Workflow | StageKind::GateOnly => false,
        };
        if stage.on_dirty.is_some() && !judged {
            bail!(
                "stage {:?}: on_dirty needs an agent stage with a command gate, or a code review stage",
                stage.name
            );
        }
        Ok(())
    }

    /// One stage's references, given what earlier stages wrote.
    fn validate_stage(&self, stage: &Stage, written: &[&str]) -> Result<()> {
        if stage.operator.is_some() && stage.review.is_some() {
            bail!("stage {:?} names both an operator and a review", stage.name);
        }
        Self::validate_gate(stage)?;
        self.validate_held(stage)?;
        Self::validate_on_dirty(stage)?;
        if stage.kind() == StageKind::Review {
            self.validate_review_stage(stage)?;
        } else if stage.implementer.is_some()
            || stage.cap.is_some()
            || stage.style_rounds.is_some()
            || stage.commits.is_some()
        {
            bail!(
                "stage {:?} has implementer, cap, style_rounds or commits but no reviewers",
                stage.name
            );
        }
        self.validate_operator_ref(stage)?;
        self.validate_like(stage)?;
        if let Some(rv) = &stage.review {
            let Some(operator) = self.operators.get(rv) else {
                bail!("stage {:?} names an unknown reviewer {rv:?}", stage.name);
            };
            if operator.review.is_none() {
                bail!(
                    "stage {:?}: operator {rv:?} has no [operators.{rv}.review] table",
                    stage.name
                );
            }
            let Some(subject) = &stage.subject else {
                bail!("review stage {:?} names no subject", stage.name);
            };
            if !written.contains(&subject.as_str()) {
                bail!(
                    "review stage {:?} reviews {subject:?}, which no earlier stage writes",
                    stage.name
                );
            }
        }
        match &stage.context {
            Context::Lane(lane) => {
                if self.lane(lane).is_none() {
                    bail!("stage {:?} names an unknown lane {lane:?}", stage.name);
                }
            }
            Context::Lanes(lanes) => {
                for lane in lanes {
                    if self.lane(lane).is_none() {
                        bail!("stage {:?} names an unknown lane {lane:?}", stage.name);
                    }
                }
            }
            Context::Root | Context::Each | Context::Joined => {}
        }
        self.validate_writes(stage)?;
        for need in &stage.needs {
            if !self.resources.iter().any(|r| &r.name == need)
                && !self.lanes.iter().any(|l| &l.name == need)
            {
                bail!("stage {:?} needs an unknown resource {need:?}", stage.name);
            }
        }
        if let Some(Gate::Command {
            argv,
            per_lane,
            run_in,
            like,
            ..
        }) = &stage.gate
        {
            if argv.is_none() && per_lane.is_none() && like.is_none() {
                bail!(
                    "stage {:?}: a command gate needs argv, per_lane or like",
                    stage.name
                );
            }
            let ok = matches!(run_in.as_str(), "root" | "lane")
                || run_in
                    .strip_prefix("lane:")
                    .is_some_and(|l| self.lane(l).is_some());
            if !ok {
                bail!(
                    "stage {:?}: a command gate runs in root, lane or lane:<name>",
                    stage.name
                );
            }
        }
        if stage.kind() == StageKind::GateOnly && stage.gate.is_none() {
            bail!(
                "stage {:?} has no operator, no review and no gate",
                stage.name
            );
        }
        Self::validate_gate_context(stage)?;
        self.validate_without_lane(stage)?;
        self.validate_stage_env(stage)?;
        self.validate_services(stage)
    }

    /// A stage's `env` names well formed, on a stage something of
    /// Switchboard's carries them to: a Claude Code agent, a code
    /// review's implementer and checks, or a command gate. Every
    /// operator a launch may hand the stage's sets to must be Claude
    /// Code: the stage's own agent or implementer, and the policy's
    /// rebaser and fixer, which work a PR in the stage that raised it.
    fn validate_stage_env(&self, stage: &Stage) -> Result<()> {
        if stage.env.is_empty() {
            return Ok(());
        }
        let name = &stage.name;
        for set in &stage.env {
            if !valid_set_name(set) {
                bail!("stage {name:?}: env set {set:?} is not [a-z0-9][a-z0-9-]*");
            }
        }
        let mut carriers: Vec<&str> = Vec::new();
        match stage.kind() {
            StageKind::Agent => carriers.extend(stage.operator.as_deref()),
            StageKind::Review => carriers.extend(stage.implementer.as_deref()),
            StageKind::GateOnly => {
                if !matches!(stage.gate, Some(Gate::Command { .. })) {
                    bail!("stage {name:?}: env needs an agent or a command gate");
                }
            }
            StageKind::Workflow => {
                bail!("stage {name:?}: a workflow stage's sessions take no env");
            }
        }
        carriers.extend(self.policy.rebaser.as_deref());
        carriers.extend(self.policy.fixer.as_deref());
        for op in carriers {
            if self
                .operators
                .get(op)
                .is_some_and(|o| o.kind != OperatorKind::Claude)
            {
                bail!(
                    "stage {name:?}: env needs a claude operator, and {op:?} is not one (codex's sandbox may not reach Switchboard)"
                );
            }
        }
        Ok(())
    }

    /// Each operator's `env` names well formed, on Claude Code only.
    fn validate_operator_env(&self) -> Result<()> {
        for (name, op) in &self.operators {
            for set in &op.env {
                if !valid_set_name(set) {
                    bail!("operator {name:?}: env set {set:?} is not [a-z0-9][a-z0-9-]*");
                }
            }
            if !op.env.is_empty() && op.kind != OperatorKind::Claude {
                bail!(
                    "operator {name:?}: env is for claude operators only (codex's sandbox may not reach Switchboard)"
                );
            }
        }
        Ok(())
    }

    /// What a stage may write: a gate-only stage writes files only through
    /// a command it runs itself, in one context, never its own `checks`,
    /// and a human gate other than `lanes` keeps an evidence directory
    /// alone, in any context, since no stage reads one;
    /// no stage writes `commit`, which `inputs.<stage>.commit` already
    /// means; and a secret is written by a gate-only command, under a
    /// name Dispatch never reads, in a stage that holds a resource whose
    /// release deletes it.
    fn validate_writes(&self, stage: &Stage) -> Result<()> {
        let name = &stage.name;
        let mut seen = std::collections::BTreeSet::new();
        for w in &stage.writes {
            if !seen.insert(w.name.as_str()) {
                bail!("stage {name:?} writes {:?} twice", w.name);
            }
        }
        self.validate_evidence(stage)?;
        if stage.write_names().any(|w| w == "commit") {
            bail!("stage {name:?} writes \"commit\", which inputs.{name}.commit already names");
        }
        let keeps_at_a_gate = matches!(
            &stage.gate,
            Some(Gate::Human { decision, .. }) if decision != "lanes"
        ) && stage.writes.iter().all(|w| w.dir);
        if stage.kind() == StageKind::GateOnly && !stage.writes.is_empty() && !keeps_at_a_gate {
            let runs = matches!(
                &stage.gate,
                Some(Gate::Command {
                    argv,
                    per_lane,
                    like: None,
                    ..
                }) if argv.is_some() || per_lane.is_some()
            );
            if !runs {
                bail!(
                    "stage {name:?}: a gate-only stage writes only with a command gate of its own (argv or per_lane, not like), or keeps an evidence directory alone at a human gate other than lanes"
                );
            }
            if stage.write_names().any(|w| w == "checks") {
                bail!("stage {name:?} writes \"checks\", which is its command's own log");
            }
            // A gate-only writer's file (a deploy's outputs) is read by
            // root stages and by Dispatch's own reads, which see no lane,
            // so one written per lane would hand them whichever lane
            // finished last.
            if stage.runs_per_lane() {
                bail!("stage {name:?}: a gate-only stage writes only in one context, not per lane");
            }
        }
        for secret in stage.secret_writes() {
            if stage.kind() != StageKind::GateOnly {
                bail!(
                    "stage {name:?}: secret {secret:?}: secret artifacts are written by a gate-only command"
                );
            }
            if READ_BY_NAME.contains(&secret) {
                bail!("stage {name:?}: {secret:?} is read by Dispatch, so it cannot be secret");
            }
            if !stage.needs.iter().any(|n| self.resource(n).is_some()) {
                bail!(
                    "stage {name:?}: secret {secret:?} needs a [[resources]] entry in needs, whose release deletes it"
                );
            }
        }
        Ok(())
    }

    /// A stage's evidence directory, when it declares one, is one per
    /// stage, not secret, under a name Dispatch never reads, and not for
    /// Codex, which writes inside its cwd alone.
    fn validate_evidence(&self, stage: &Stage) -> Result<()> {
        let name = &stage.name;
        let dirs: Vec<&Write> = stage.writes.iter().filter(|w| w.dir).collect();
        let Some(dir) = dirs.first() else {
            return Ok(());
        };
        if dirs.len() > 1 {
            bail!("stage {name:?} keeps more than one evidence directory");
        }
        let ev = &dir.name;
        if stage.kind() == StageKind::Workflow {
            bail!(
                "stage {name:?}: evidence directory {ev:?}: only an agent stage, a code review, a gate-only command or a human gate keeps one"
            );
        }
        if dir.secret {
            bail!(
                "stage {name:?}: {ev:?} is a directory and secret; a secret is a file, so there is nothing to hold"
            );
        }
        if ev == "commit" || READ_BY_NAME.contains(&ev.as_str()) {
            bail!(
                "stage {name:?}: {ev:?} is read by Dispatch, so it cannot be an evidence directory"
            );
        }
        if let Some(file) = stage.write_names().find(|f| env_key(f) == env_key(ev)) {
            bail!(
                "stage {name:?}: evidence directory {ev:?} has the same variable name as {file:?}"
            );
        }
        let codex = stage
            .operator
            .as_ref()
            .and_then(|o| self.operators.get(o))
            .is_some_and(|o| o.kind == OperatorKind::Codex);
        if codex {
            bail!(
                "stage {name:?}: evidence directory {ev:?}: codex writes only inside its cwd, so it cannot keep one"
            );
        }
        Ok(())
    }

    /// `merge_after` names other lanes, without a cycle, each watched by
    /// every per-lane `pr-merged` stage that watches the lane naming it;
    /// `merge_after_deploy` refines one, and not on Bitbucket.
    fn validate_merge_order(&self) -> Result<()> {
        let ordered = self.lanes.iter().any(|l| !l.merge_after.is_empty());
        for lane in &self.lanes {
            for name in &lane.merge_after {
                if name == &lane.name {
                    bail!("lane {:?}: merge_after names itself", lane.name);
                }
                if self.lane(name).is_none() {
                    bail!(
                        "lane {:?}: merge_after names {name:?}, which is not a lane",
                        lane.name
                    );
                }
            }
            if lane.merge_after_deploy.is_some() && lane.merge_after.is_empty() {
                bail!(
                    "lane {:?}: merge_after_deploy needs a merge_after",
                    lane.name
                );
            }
            if matches!(&lane.merge_after_deploy, Some(MergeAfterDeploy::Step(s)) if s.trim().is_empty())
            {
                bail!("lane {:?}: merge_after_deploy names no step", lane.name);
            }
        }
        if !ordered {
            return Ok(());
        }
        let watches: Vec<&Stage> = self
            .stages
            .iter()
            .filter(|s| {
                matches!(&s.gate, Some(Gate::External { check, .. }) if check == "pr-merged")
                    && matches!(s.context, Context::Each | Context::Lanes(_))
            })
            .collect();
        if watches.is_empty() {
            bail!(
                "merge_after needs a pr-merged stage whose context is per lane (each or a list of lanes)"
            );
        }
        // A dependency's merge is looked for at the dependent's own
        // stage, so a stage that watches one without the other would
        // hold it forever.
        let watches_lane = |s: &Stage, lane: &str| match &s.context {
            Context::Lanes(names) => names.iter().any(|n| n == lane),
            _ => true,
        };
        for lane in self.lanes.iter().filter(|l| !l.merge_after.is_empty()) {
            let mut at = watches
                .iter()
                .filter(|s| watches_lane(s, &lane.name))
                .peekable();
            if at.peek().is_none() {
                bail!(
                    "lane {:?}: merge_after needs a pr-merged stage that watches it",
                    lane.name
                );
            }
            for stage in at {
                if let Some(dep) = lane.merge_after.iter().find(|d| !watches_lane(stage, d)) {
                    bail!(
                        "lane {:?}: merge_after names {dep:?}, which stage {:?} does not watch",
                        lane.name,
                        stage.name
                    );
                }
            }
            if lane.merge_after_deploy.is_some() && self.names_bitbucket(lane, &watches) {
                bail!(
                    "lane {:?}: merge_after_deploy reads a base pipeline, which is not verified on Bitbucket; wait for the merge alone",
                    lane.name
                );
            }
        }
        // A lane is placed once everything it waits on is; a pass that
        // places nothing leaves a cycle.
        let mut placed: Vec<&str> = Vec::new();
        while placed.len() < self.lanes.len() {
            let before = placed.len();
            for lane in &self.lanes {
                if !placed.contains(&lane.name.as_str())
                    && lane
                        .merge_after
                        .iter()
                        .all(|n| placed.contains(&n.as_str()))
                {
                    placed.push(&lane.name);
                }
            }
            if placed.len() == before {
                let stuck: Vec<&str> = self
                    .lanes
                    .iter()
                    .map(|l| l.name.as_str())
                    .filter(|n| !placed.contains(n))
                    .collect();
                bail!("merge_after makes a cycle among {}", stuck.join(", "));
            }
        }
        Ok(())
    }

    /// Whether the pull requests `lane`'s merge order reads are known to
    /// be on Bitbucket: a watching stage says so, or the remote of the
    /// lane or of a lane it waits on is there. A remote read from the
    /// tree's origin is checked when the merge is.
    fn names_bitbucket(&self, lane: &Lane, watches: &[&Stage]) -> bool {
        let on_bitbucket = |name: &str| {
            self.lane(name)
                .and_then(|l| l.repo.as_deref())
                .or(self.project.repo.as_deref())
                .is_some_and(|r| crate::bitbucket::bitbucket_repo(r).is_some())
        };
        watches.iter().any(|s| {
            matches!(&s.gate, Some(Gate::External { provider: Some(p), .. }) if p == "bitbucket")
        }) || on_bitbucket(&lane.name)
            || lane.merge_after.iter().any(|d| on_bitbucket(d))
    }

    /// `lanes` in merge order: a lane after every lane it waits on, and
    /// in pipeline order where two are not ordered. A `merge_after` lane
    /// not among `lanes` does not hold.
    #[must_use]
    pub fn merge_order<'a>(&self, lanes: &[&'a str]) -> Vec<&'a str> {
        let mut out: Vec<&'a str> = Vec::new();
        let mut rest: Vec<&'a str> = self
            .lanes
            .iter()
            .filter_map(|l| lanes.iter().find(|n| **n == l.name).copied())
            .collect();
        while !rest.is_empty() {
            let at = rest
                .iter()
                .position(|n| {
                    self.lane(n)
                        .is_none_or(|l| l.merge_after.iter().all(|d| !rest.contains(&d.as_str())))
                })
                .unwrap_or(0);
            out.push(rest.remove(at));
        }
        out
    }

    /// A gate-only command runs in its context's tree, so a gate that
    /// names a lane must be in that lane's context.
    fn validate_gate_context(stage: &Stage) -> Result<()> {
        if stage.kind() == StageKind::GateOnly
            && let Some(Gate::Command { run_in, .. }) = &stage.gate
            && let Some(lane) = run_in.strip_prefix("lane:")
            && stage.context != Context::Lane(lane.to_owned())
        {
            bail!(
                "stage {:?}: a gate-only command in lane:{lane} needs context = \"lane:{lane}\"",
                stage.name
            );
        }
        Ok(())
    }

    /// `without_lane` runs a lane's gate-only command in the project's
    /// base tree, which only a pipeline of worktrees has. Anything that
    /// commits there would commit on nobody's branch, and the fallback's
    /// context name must not be a lane's.
    fn validate_without_lane(&self, stage: &Stage) -> Result<()> {
        if stage.without_lane.is_none() {
            return Ok(());
        }
        let name = &stage.name;
        let Context::Lane(lane) = &stage.context else {
            bail!("stage {name:?}: without_lane needs context = \"lane:<name>\"");
        };
        if !stage.is_command_stage() {
            bail!("stage {name:?}: without_lane needs a gate-only command stage");
        }
        if let Some(Gate::Command { run_in, .. }) = &stage.gate
            && run_in != "lane"
            && run_in.strip_prefix("lane:") != Some(lane.as_str())
        {
            bail!("stage {name:?}: without_lane needs a gate in lane or lane:{lane}");
        }
        if !self.cuts_worktrees() {
            bail!(
                "stage {name:?}: without_lane needs [project] repo, so there is a clone to cut the base tree from"
            );
        }
        let base = base_context(lane);
        if self.lane(&base).is_some() {
            bail!("stage {name:?}: without_lane runs as {base:?}, which is also a lane's name");
        }
        Ok(())
    }

    /// A stage's `services` name lanes that serve, once each, with a
    /// resource held while they run and ports to put them on; its
    /// `before` keys are among them.
    fn validate_services(&self, stage: &Stage) -> Result<()> {
        let name = &stage.name;
        let mut seen = std::collections::BTreeSet::new();
        for lane in &stage.services {
            if !seen.insert(lane) {
                bail!("stage {name:?} names service {lane:?} twice");
            }
            match self.lane(lane) {
                None => bail!("stage {name:?} serves an unknown lane {lane:?}"),
                Some(l) if l.serve.is_none() => {
                    bail!("stage {name:?} serves lane {lane:?}, which has no serve")
                }
                Some(_) => {}
            }
        }
        // A lane's address exists only while a stage serves it, so a
        // value may name only a lane served beside it.
        for lane in &stage.services {
            let Some(serve) = self.lane(lane).and_then(|l| l.serve.as_ref()) else {
                continue;
            };
            for named in serve.named_lanes() {
                if !stage.services.contains(&named) {
                    bail!(
                        "stage {name:?}: lane {lane:?}'s serve.env names {named:?}, which is not in its services"
                    );
                }
            }
        }
        self.serve_order(stage)?;
        // Choosing the lanes moves the trees of the repo lanes (an
        // unchosen one is detached), which would happen under a service
        // already running from one.
        let gate_at = self.stages.iter().position(
            |s| matches!(&s.gate, Some(Gate::Human { decision, .. }) if decision == "lanes"),
        );
        let stage_at = self.stages.iter().position(|s| s.name == stage.name);
        if !stage.services.is_empty()
            && let (Some(gate), Some(at)) = (gate_at, stage_at)
            && at <= gate
        {
            bail!(
                "stage {name:?} names services but comes before the lanes gate, which moves the trees it would serve"
            );
        }
        for lane in stage.before.keys() {
            if !stage.services.contains(lane) {
                bail!("stage {name:?}: before names {lane:?}, which is not in its services");
            }
        }
        if !stage.services.is_empty() {
            // The services live until the resource's range ends, so the
            // stage must hold one.
            if !stage.needs.iter().any(|n| self.resource(n).is_some()) {
                bail!("stage {name:?} names services but needs no [[resources]] entry");
            }
            match self.policy.ports {
                None => bail!("stage {name:?} names services but [policy] has no ports"),
                Some([lo, hi]) if lo > hi => bail!("[policy] ports = [{lo}, {hi}] is empty"),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// The stage's `services` in the order they start: a lane after
    /// every lane its `serve.env` names, otherwise in list order. Refused
    /// when the names go round in a cycle.
    pub(crate) fn serve_order(&self, stage: &Stage) -> Result<Vec<String>> {
        let named = |lane: &String| -> BTreeSet<String> {
            self.lane(lane)
                .and_then(|l| l.serve.as_ref())
                .map(ServeSpec::named_lanes)
                .unwrap_or_default()
                .into_iter()
                .filter(|n| stage.services.contains(n))
                .collect()
        };
        let mut order: Vec<String> = Vec::new();
        let mut left: Vec<&String> = stage.services.iter().collect();
        while !left.is_empty() {
            let Some(at) = left
                .iter()
                .position(|l| named(l).iter().all(|n| order.contains(n)))
            else {
                let cycle: Vec<&str> = left.iter().map(|l| l.as_str()).collect();
                bail!(
                    "stage {:?}: the serve.env of {} name each other in a cycle",
                    stage.name,
                    cycle.join(", ")
                );
            };
            order.push(left.remove(at).clone());
        }
        Ok(order)
    }

    /// A lane's `serve`: each process a command, a URL with the port in
    /// it where it has one, a probe path, and an environment with
    /// nothing in it but literals, the port, and another lane's URL or
    /// port. The environment travels on the service's command line,
    /// which a record and the pane keep, so no secret may be there. A
    /// list's processes are named, once each, and the first has the URL
    /// the tester is given.
    /// The checks on a `serve` list: it names its processes, each one a
    /// single path-safe segment, since the name reaches a log directory
    /// and the `lane/process` label that keys ledger intents.
    fn validate_list(l: &str, list: &[Process]) -> Result<()> {
        if list.is_empty() {
            bail!("lane {l}: serve is an empty list");
        }
        let mut seen = BTreeSet::new();
        for (i, process) in list.iter().enumerate() {
            let name = process.name.as_deref().unwrap_or_default();
            if name.is_empty() {
                bail!("lane {l}: serve process {} has no name", i + 1);
            }
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                bail!("lane {l}: serve process {name:?} must use only letters, digits, - and _");
            }
            if !seen.insert(name) {
                bail!("lane {l}: serve names process {name:?} twice");
            }
        }
        if list[0].url.is_none() {
            bail!(
                "lane {l}: serve[{}] needs a url: the first process is the tester's address",
                list[0].name.as_deref().unwrap_or_default()
            );
        }
        Ok(())
    }

    fn validate_serve(lane: &Lane) -> Result<()> {
        let Some(serve) = &lane.serve else {
            return Ok(());
        };
        let l = &lane.name;
        if let ServeSpec::Many(list) = serve {
            Self::validate_list(l, list)?;
        }
        for process in serve.processes().iter() {
            // `serve.url` for the single table, `serve[web].url` for a
            // process of a list.
            let at = match &process.name {
                None => "serve".to_owned(),
                Some(n) => format!("serve[{n}]"),
            };
            if process.argv.is_empty() {
                bail!("lane {l}: {at}.argv is empty");
            }
            if let Some(url) = &process.url
                && !url.contains("{port}")
            {
                bail!("lane {l}: {at}.url must contain {{port}}");
            }
            if let Some(ready) = &process.ready {
                if process.url.is_none() {
                    bail!("lane {l}: {at}.ready needs a url: it probes the url's port");
                }
                if !ready.http.starts_with('/') {
                    bail!("lane {l}: {at}.ready.http must start with /");
                }
            }
            for (key, value) in &process.env {
                let upper = key.to_ascii_uppercase();
                if ["TOKEN", "SECRET", "PASSWORD", "KEY", "CREDENTIAL"]
                    .iter()
                    .any(|word| upper.contains(word))
                {
                    bail!(
                        "lane {l}: {at}.env {key} looks like a secret; service env travels on the command line, so secrets are not allowed there"
                    );
                }
                for r in ServeRef::parse(value) {
                    match &r {
                        ServeRef::Unknown(field) => bail!(
                            "lane {l}: {at}.env {key}: {field} is not a field; a value may name {{port}}, {{services.<lane>}} or {{ports.<lane>}}"
                        ),
                        ServeRef::Url(name) | ServeRef::PortOf(name) if name.is_empty() => {
                            bail!("lane {l}: {at}.env {key}: {} names no lane", r.token())
                        }
                        ServeRef::Url(name) | ServeRef::PortOf(name) if name == l => bail!(
                            "lane {l}: {at}.env {key}: {} names the lane itself; use {{port}}",
                            r.token()
                        ),
                        ServeRef::Port | ServeRef::Url(_) | ServeRef::PortOf(_) => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// The `[[resources]]` entry named `name`; `None` for a lane name,
    /// which a stage's `needs` may also hold.
    #[must_use]
    pub fn resource(&self, name: &str) -> Option<&Resource> {
        self.resources.iter().find(|r| r.name == name)
    }

    /// The maximal runs of consecutive stages whose `needs` name the
    /// `[[resources]]` entry `resource`, as first and last index: a
    /// ticket holds it over each run, lets go at its end and takes it
    /// again at the start of the next. Empty for a lane name or a
    /// resource no stage needs.
    #[must_use]
    pub fn hold_runs(&self, resource: &str) -> Vec<(usize, usize)> {
        if self.resource(resource).is_none() {
            return Vec::new();
        }
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for (i, s) in self.stages.iter().enumerate() {
            if !s.needs.iter().any(|n| n == resource) {
                continue;
            }
            match runs.last_mut() {
                Some((_, last)) if *last + 1 == i => *last = i,
                _ => runs.push((i, i)),
            }
        }
        runs
    }

    /// The run of [`Self::hold_runs`] for `resource` that contains
    /// `stage`; `None` when `stage` does not name it.
    #[must_use]
    pub fn hold_run_at(&self, resource: &str, stage: usize) -> Option<(usize, usize)> {
        self.hold_runs(resource)
            .into_iter()
            .find(|(first, last)| (*first..=*last).contains(&stage))
    }

    /// The union, over the resources `stage` needs, of each one's run
    /// containing it; `None` when it needs none.
    #[must_use]
    pub fn needs_range(&self, stage: usize) -> Option<(usize, usize)> {
        let s = self.stages.get(stage)?;
        s.needs
            .iter()
            .filter_map(|n| self.hold_run_at(n, stage))
            .reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))
    }

    /// The last stage a service started at `stage` lives through: the
    /// end of the `needs` runs that contain it, `stage` itself when it
    /// holds none. A later run of the same resource is never reached.
    #[must_use]
    pub fn services_until(&self, stage: usize) -> usize {
        self.needs_range(stage).map_or(stage, |(_, last)| last)
    }

    /// A resource may be held in several runs of stages, released at
    /// the end of each and taken again at the start of the next. A hold
    /// retaken partway through a run cancels what the run's earlier
    /// stages completed and goes back to them, which a review's rounds
    /// or a workflow's run cannot be sent back through, so neither may
    /// stand before a run's last stage.
    fn validate_needs_runs(&self) -> Result<()> {
        for r in &self.resources {
            for (first, last) in self.hold_runs(&r.name) {
                if let Some(s) = self.stages[first..last]
                    .iter()
                    .find(|s| matches!(s.kind(), StageKind::Review | StageKind::Workflow))
                {
                    bail!(
                        "stage {:?} is a review or workflow stage in a run of stages needing {:?}; only the run's last stage may be one",
                        s.name,
                        r.name
                    );
                }
            }
        }
        Ok(())
    }

    /// The checks that apply to a file being adopted (a take, or a
    /// restart onto the live file) but not to a ticket's copy already
    /// running, which is parsed every pass and would park on a new
    /// rule: no code review stage holds a `[[resources]]` entry, since
    /// its rounds take hours and every other ticket would wait through
    /// them; no `[policy.decisions]` dial other than `ask` names a
    /// decision a human gate of the file asks, since a human gate reads
    /// no dial and the owner would believe it automated (`lanes` is
    /// excepted: a human gate deciding it reaches the branch that reads
    /// its dial); and no template names a decision that no gate of the
    /// file and nothing in Dispatch asks. A copy that stops reading skips
    /// its ticket every pass and blocks `runner start` while it has an
    /// open attempt, so a new rule here never strands a running ticket.
    pub fn validate_for_take(&self) -> Result<()> {
        self.take_problems().into_iter().next().map_or(Ok(()), Err)
    }

    /// Every problem of [`Self::validate_for_take`], in its order. Each
    /// rule reads one stage or one dial on its own, so none hides
    /// behind another.
    fn take_problems(&self) -> Vec<anyhow::Error> {
        let mut out = Vec::new();
        for stage in &self.stages {
            if let Err(e) = self.validate_decision_vars(stage) {
                out.push(e);
            }
        }
        for s in &self.stages {
            if s.kind() != StageKind::Review {
                continue;
            }
            if let Some(r) = s.needs.iter().find(|n| self.resource(n).is_some()) {
                out.push(anyhow!(
                    "stage {:?} is a code review stage and may not hold {r:?}: its rounds would hold it for every other ticket",
                    s.name
                ));
            }
        }
        for (name, value) in &self.policy.decisions {
            if value == "ask" || name == "lanes" {
                continue;
            }
            let asked_by = self.stages.iter().find(
                |s| matches!(&s.gate, Some(Gate::Human { decision, .. }) if decision == name),
            );
            if let Some(stage) = asked_by {
                let stage = &stage.name;
                out.push(anyhow!(
                    "stage {stage:?} is a human gate and always asks: [policy.decisions] {name} = {value:?} does nothing for it; remove the dial, or name {name:?} in a supervisor's `decides` to answer it automatically"
                ));
            }
        }
        out
    }

    /// Every problem `text` holds as a file being taken, and every key in
    /// it the parser drops, with `rules` run on the parsed file for what
    /// only the caller knows (where the file lives). A syntax or type
    /// error ends the parse, so it is the one problem reported. Nothing
    /// here reads the host, so a path the host refuses (`shell_unsafe`)
    /// is left to a take.
    pub fn check_with(text: &str, rules: impl FnOnce(&Self) -> Vec<String>) -> Report {
        let shown = |e: &anyhow::Error| format!("{e:#}");
        let p: Self = match toml::from_str(text).context("parse the pipeline file") {
            Ok(p) => p,
            Err(e) => {
                return Report {
                    errors: vec![shown(&e)],
                    warnings: Vec::new(),
                };
            }
        };
        let mut errors: Vec<String> = p.problems().iter().map(shown).collect();
        errors.extend(p.take_problems().iter().map(shown));
        errors.extend(rules(&p));
        let mut warnings = match (
            toml::from_str::<toml::Table>(text),
            toml::Table::try_from(&p),
        ) {
            (Ok(source), Ok(parsed)) => unknown_keys(&source, &parsed)
                .into_iter()
                .map(|k| format!("{k} is not a key the parser keeps"))
                .collect(),
            _ => Vec::new(),
        };
        warnings.extend(p.note_warnings());
        warnings.extend(p.like_warnings());
        warnings.extend(p.gate_lane_warnings());
        warnings.extend(p.slot_warning());
        warnings.extend(p.arg_warnings());
        warnings.extend(p.relay_warnings());
        Report { errors, warnings }
    }

    /// A code review stage: reviewers that exist, once each; an
    /// implementer that is Claude Code (its Stop is the one completion
    /// signal); a cap of at least one; the branch as its only subject; no
    /// file of its own to write, though its fix passes may keep evidence;
    /// its own command gate; none of an agent or workflow stage's
    /// fields; and a project with branches to review.
    fn validate_review_stage(&self, stage: &Stage) -> Result<()> {
        let name = &stage.name;
        if stage.operator.is_some()
            || stage.review.is_some()
            || stage.write_names().next().is_some()
        {
            bail!(
                "stage {name:?}: reviewers go with no operator, review or writes, except an evidence directory"
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        for r in &stage.reviewers {
            if !seen.insert(r) {
                bail!("stage {name:?} names reviewer {r:?} twice");
            }
            let Some(op) = self.operators.get(r) else {
                bail!("stage {name:?} names an unknown reviewer {r:?}");
            };
            if op.kind == OperatorKind::Command && op.argv.is_empty() {
                bail!("stage {name:?}: command reviewer {r:?} has no argv");
            }
        }
        let Some(implementer) = &stage.implementer else {
            bail!("stage {name:?} names no implementer");
        };
        match self.operators.get(implementer) {
            None => bail!("stage {name:?} names an unknown implementer {implementer:?}"),
            Some(op) if op.kind != OperatorKind::Claude => bail!(
                "stage {name:?}: implementer {implementer:?} must be claude (its Stop is the completion signal)"
            ),
            Some(_) => {}
        }
        if stage.cap == Some(0) {
            bail!("stage {name:?}: cap must be at least 1");
        }
        if stage.style_rounds == Some(0) {
            bail!("stage {name:?}: style_rounds must be at least 1");
        }
        // Someone else's branch is theirs to change.
        if stage.commits() != Commits::Keep && self.source == Source::PullRequest {
            bail!("stage {name:?}: a pull-request pipeline rewrites no history");
        }
        if stage.subject.as_deref().is_some_and(|s| s != "branch") {
            bail!("stage {name:?}: a code review stage reviews the branch only");
        }
        if !matches!(stage.gate, Some(Gate::Command { .. })) {
            bail!("stage {name:?}: a code review stage needs a command gate (its checks)");
        }
        if !self.cuts_worktrees() {
            bail!("stage {name:?}: a code review stage needs branches (a project with repo)");
        }
        Ok(())
    }

    /// A stage that keeps its commit is not a code review and comes
    /// before one, and every code review after it that rewrites folds:
    /// `one` would fold the kept commit into the rest.
    fn validate_kept_commits(&self) -> Result<()> {
        for (i, stage) in self.stages.iter().enumerate() {
            if !stage.keeps_commit {
                continue;
            }
            let name = &stage.name;
            if !stage.reviewers.is_empty() {
                bail!("stage {name:?}: a code review stage keeps no commit of its own");
            }
            let later = &self.stages[i + 1..];
            if !later.iter().any(|s| !s.reviewers.is_empty()) {
                bail!("stage {name:?}: keeps_commit needs a code review stage after it");
            }
            if let Some(r) = later
                .iter()
                .find(|s| !s.reviewers.is_empty() && s.commits() == Commits::One)
            {
                bail!(
                    "stage {name:?} keeps its commit, but stage {:?} folds the branch to one; use commits = \"fold\"",
                    r.name
                );
            }
        }
        Ok(())
    }

    /// The most commits the branch may hold when `stage` starts: for the
    /// agent stage right after a code review that folds the branch to
    /// one, or folds with a kept commit before it, one plus the kept
    /// commits; otherwise no limit. A review that keeps history, or
    /// folds with nothing kept, asked for its commits to stay as units.
    #[must_use]
    pub fn commit_limit(&self, stage: &Stage) -> Option<usize> {
        let i = self.stages.iter().position(|s| s.name == stage.name)?;
        let review = self.stages[..i].last()?;
        if review.reviewers.is_empty() || stage.operator.is_none() {
            return None;
        }
        let j = i - 1;
        let kept = self.stages[..j].iter().filter(|s| s.keeps_commit).count();
        match review.commits() {
            Commits::One => Some(1),
            Commits::Fold if kept > 0 => Some(1 + kept),
            _ => None,
        }
    }

    /// A stage's operator exists and is an agent.
    fn validate_operator_ref(&self, stage: &Stage) -> Result<()> {
        if let Some(op) = &stage.operator {
            let Some(operator) = self.operators.get(op) else {
                bail!("stage {:?} names an unknown operator {op:?}", stage.name);
            };
            if !operator.kind.is_agent() {
                bail!(
                    "stage {:?}: operator {op:?} is a command, which only a code review stage runs",
                    stage.name
                );
            }
        }
        Ok(())
    }

    /// A gate given by reference names an earlier stage with a command
    /// gate of its own.
    fn validate_like(&self, stage: &Stage) -> Result<()> {
        if let Some(Gate::Command {
            like: Some(like),
            network: Some(_),
            ..
        }) = &stage.gate
        {
            bail!(
                "stage {:?}: a gate given by `like` takes its network from {like}",
                stage.name
            );
        }
        if let Some(Gate::Command {
            like: Some(like), ..
        }) = &stage.gate
        {
            let earlier = self
                .stages
                .iter()
                .take_while(|s| s.name != stage.name)
                .find(|s| &s.name == like);
            match earlier {
                Some(s) if matches!(s.gate, Some(Gate::Command { like: None, .. })) => {}
                _ => bail!(
                    "stage {:?}: gate like {like:?} names no earlier stage with a command gate",
                    stage.name
                ),
            }
        }
        Ok(())
    }

    /// The command a stage's gate runs: its own, or the earlier stage's
    /// it names by `like`. `None` when the gate is not a command gate.
    #[must_use]
    pub fn command_gate<'a>(&'a self, stage: &'a Stage) -> Option<&'a Gate> {
        match &stage.gate {
            Some(Gate::Command {
                like: Some(like), ..
            }) => self
                .stages
                .iter()
                .find(|s| &s.name == like)
                .and_then(|s| s.gate.as_ref()),
            Some(gate @ Gate::Command { .. }) => Some(gate),
            _ => None,
        }
    }

    /// Every reference resolves and every stage is one of the four kinds.
    fn validate(&self) -> Result<()> {
        self.problems().into_iter().next().map_or(Ok(()), Err)
    }

    /// Every problem in the `[policy]` operators, kept apart from
    /// `problems` so a check lists them all: `rebaser` and `fixer` must
    /// name an agent operator and a pull-request pipeline names neither
    /// (it pushes nothing); `resolution_reviewer` must name an agent, or
    /// a command that has an argv.
    fn policy_problems(&self) -> Vec<anyhow::Error> {
        let mut out = Vec::new();
        for (key, name) in [
            ("rebaser", &self.policy.rebaser),
            ("fixer", &self.policy.fixer),
        ] {
            if let Some(name) = name {
                match self.operators.get(name) {
                    None => out.push(anyhow!("[policy] {key} names an unknown operator {name:?}")),
                    Some(op) if !op.kind.is_agent() => out.push(anyhow!(
                        "[policy] {key} names {name:?}, which is a command, not an agent"
                    )),
                    Some(_) => {}
                }
            }
            // Someone else's branch is theirs to change.
            if name.is_some() && self.source == Source::PullRequest {
                out.push(anyhow!(
                    "[policy] {key}: a pull-request pipeline pushes nothing"
                ));
            }
        }
        if let Some(name) = &self.policy.resolution_reviewer {
            match self.operators.get(name) {
                None => out.push(anyhow!(
                    "[policy] resolution_reviewer names an unknown operator {name:?}"
                )),
                Some(op) if op.kind == OperatorKind::Command && op.argv.is_empty() => {
                    out.push(anyhow!(
                        "[policy] resolution_reviewer {name:?} is a command with no argv"
                    ));
                }
                Some(_) => {}
            }
        }
        out
    }

    /// The rules of [`Self::validate`], in its order, all of them:
    /// the checks a problem already found would make noisy are left out,
    /// namely a stage's later checks once one of its own fails and the
    /// checks over the whole stage set once any stage fails.
    fn problems(&self) -> Vec<anyhow::Error> {
        let mut out = Vec::new();
        if self.version != 1 {
            out.push(anyhow!(
                "pipeline version {} is not understood (only 1)",
                self.version
            ));
        }
        if self.lanes.is_empty() {
            out.push(anyhow!("a pipeline needs at least one lane"));
        }
        out.extend(self.validate_operator_env().err());
        for (key, argv) in [("park", &self.after.park), ("close", &self.after.close)] {
            if argv.as_ref().is_some_and(Vec::is_empty) {
                out.push(anyhow!("after.{key} is an empty argv"));
            }
        }
        out.extend(self.policy_problems());
        match (&self.project.repo, &self.project.root) {
            (Some(_), None) | (None, Some(_)) => {}
            (Some(_), Some(_)) => out.push(anyhow!("[project] takes repo or root, not both")),
            (None, None) => out.push(anyhow!(
                "[project] needs repo (a URL to clone) or root (a directory)"
            )),
        }
        if self.project.base.starts_with(COMMIT_PIN) {
            out.push(anyhow!(
                "[project] base is a branch the ticket trees are cut from; pin a commit on a lane's own base"
            ));
        }
        let mut names = std::collections::BTreeSet::new();
        for lane in &self.lanes {
            if !names.insert(&lane.name) {
                out.push(anyhow!("lane {:?} is listed twice", lane.name));
            }
            if lane.repo.is_none()
                && lane
                    .base
                    .as_deref()
                    .is_some_and(|b| b.starts_with(COMMIT_PIN))
            {
                out.push(anyhow!(
                    "lane {:?} pins its base to a commit but has no repo of its own to read it in",
                    lane.name
                ));
            }
            out.extend(Self::validate_serve(lane).err());
        }
        out.extend(crate::branch::validate(self).err());
        out.extend(self.validate_merge_order().err());
        let before_stages = out.len();
        let mut stage_names = std::collections::BTreeSet::new();
        let mut written: Vec<&str> = Vec::new();
        let mut secrets: Vec<&str> = Vec::new();
        let mut keys = BTreeMap::new();
        for (i, stage) in self.stages.iter().enumerate() {
            if stage_names.insert(&stage.name) {
                out.extend(
                    self.validate_one_stage(i, &written, &secrets, &mut keys)
                        .err(),
                );
            } else {
                out.push(anyhow!("stage {:?} is listed twice", stage.name));
            }
            // What a stage declares counts for the stages after it even
            // when it failed, so its problem is not repeated as theirs.
            written.extend(stage.write_names());
            secrets.extend(stage.secret_writes());
            if stage.review.is_some()
                && let Some(subject) = &stage.subject
            {
                // A review's finalized copy is the subject under its
                // own name, for the stages after it.
                written.push(subject.as_str());
            }
        }
        if out.len() == before_stages {
            out.extend(self.validate_needs_runs().err());
            out.extend(self.validate_kept_commits().err());
        }
        for (name, dial) in &self.policy.decisions {
            if !matches!(dial.as_str(), "ask" | "recommend" | "auto") {
                out.push(anyhow!(
                    "decision {name:?}: the dial is ask, recommend or auto, not {dial:?}"
                ));
            }
        }
        if let Some(sup) = &self.supervisor {
            out.extend(self.validate_supervisor(sup).err());
        }
        out
    }

    /// The checks of the stage at `index`, stopping at its first problem.
    /// `written` and `secrets` are what the stages before it declare, and
    /// `keys` the variable names they claimed.
    fn validate_one_stage<'a>(
        &'a self,
        index: usize,
        written: &[&str],
        secrets: &[&str],
        keys: &mut BTreeMap<String, (Option<&'a str>, &'a str)>,
    ) -> Result<()> {
        let stage = &self.stages[index];
        self.validate_stage(stage, written)?;
        self.validate_inputs(stage, &self.stages[..index])?;
        self.validate_evidence_inputs(stage, &self.stages[..index])?;
        if let Some(subject) = &stage.subject
            && secrets.contains(&subject.as_str())
        {
            bail!(
                "stage {:?} reviews {subject:?}, which is secret and never read",
                stage.name
            );
        }
        Self::validate_keys(stage, keys)
    }

    /// One variable name per artifact name, so no two artifacts share a
    /// `DISPATCH_WRITES_*` or `DISPATCH_INPUT_*` key; and one per
    /// stage-qualified input, whose `DISPATCH_INPUT_<STAGE>_<NAME>` must
    /// not land on another. `keys` holds what the stages before claimed.
    fn validate_keys<'a>(
        stage: &'a Stage,
        keys: &mut BTreeMap<String, (Option<&'a str>, &'a str)>,
    ) -> Result<()> {
        let shown = |(s, n): (Option<&str>, &str)| match s {
            Some(s) => format!("{s}'s {n:?}"),
            None => format!("{n:?}"),
        };
        let bare = stage.write_names().map(|n| (env_key(n), (None, n)));
        let qualified = produced(stage).map(|n| {
            (
                format!("{}_{}", env_key(&stage.name), env_key(n)),
                (Some(stage.name.as_str()), n),
            )
        });
        for (key, this) in bare.chain(qualified) {
            if let Some(other) = keys.insert(key.clone(), this)
                && other != this
            {
                bail!(
                    "stage {:?} leaves {:?}, whose DISPATCH_INPUT_{key} is the same variable name as {}",
                    stage.name,
                    this.1,
                    shown(other)
                );
            }
        }
        Ok(())
    }

    /// A root or joined stage never names a file a stage before it
    /// writes once per lane: whichever lane it took would be a guess.
    /// Every template rendered with the stage's inputs is read.
    fn validate_inputs(&self, stage: &Stage, before: &[Stage]) -> Result<()> {
        if !matches!(stage.context, Context::Root | Context::Joined) {
            return Ok(());
        }
        let text = self.templates_of(stage);
        let name = &stage.name;
        let ctx = if stage.context == Context::Root {
            "root"
        } else {
            "joined"
        };
        let advice = "name it from a stage in that lane's context, which reads its own lane's file";
        let per_lane = |s: &str| before.iter().any(|x| x.name == s && x.runs_per_lane());
        for s in crate::template::commit_stages(&text) {
            if per_lane(&s) {
                bail!(
                    "stage {name:?} ({ctx}) names {{inputs.{s}.commit}}, but {s} records a commit once per lane; {advice}"
                );
            }
        }
        for (s, x) in crate::template::input_names(&text) {
            match s {
                Some(s) if per_lane(&s) => bail!(
                    "stage {name:?} ({ctx}) names {{inputs.{s}.{x}}}, but {s} writes {x} once per lane; {advice}"
                ),
                Some(_) => {}
                None => {
                    let producers: Vec<&Stage> = before
                        .iter()
                        .filter(|b| produced(b).any(|p| p == x))
                        .collect();
                    if !producers.is_empty() && producers.iter().all(|b| b.runs_per_lane()) {
                        let names: Vec<&str> = producers.iter().map(|b| b.name.as_str()).collect();
                        bail!(
                            "stage {name:?} ({ctx}) names {{inputs.{x}}}, but {} writes {x} once per lane; {advice}",
                            names.join(", ")
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Every `{decisions.X}` a template names is a decision some gate of
    /// this file or Dispatch itself asks. An unanswered one renders
    /// empty, so a misspelt name would otherwise vanish unseen. Only
    /// `validate_for_take` calls it, so a running ticket's copy of the
    /// file is never checked again.
    fn validate_decision_vars(&self, stage: &Stage) -> Result<()> {
        let asked = self.gate_decisions();
        for name in crate::template::decision_names(&self.templates_of(stage)) {
            if !asked.contains(&name.as_str())
                && !crate::scheduler::DECISIONS.contains(&name.as_str())
            {
                bail!(
                    "stage {:?} names {{decisions.{name}}}, but no gate of this file asks a decision {name:?} and it is not one Dispatch asks",
                    stage.name
                );
            }
        }
        Ok(())
    }

    /// No template names another stage's evidence directory as an
    /// input: only its own writer is told where it is.
    fn validate_evidence_inputs(&self, stage: &Stage, before: &[Stage]) -> Result<()> {
        let text = self.templates_of(stage);
        for (s, x) in crate::template::input_names(&text) {
            let named = |b: &&Stage| s.as_ref().is_none_or(|s| s == &b.name);
            let keeper = before
                .iter()
                .filter(named)
                .find(|b| b.evidence_dir() == Some(x.as_str()));
            let a_file = before
                .iter()
                .filter(named)
                .any(|b| produced(b).any(|p| p == x));
            if let Some(b) = keeper
                && !a_file
            {
                bail!(
                    "stage {:?} names {x:?} of {:?} as an input, but it is an evidence directory, which no other stage reads",
                    stage.name,
                    b.name
                );
            }
        }
        Ok(())
    }

    /// Every template rendered with a stage's inputs, in one string: its
    /// prompt and its operator's guidance, a code review's prompts and
    /// its reviewers' and implementer's guidance, a workflow reviewer's
    /// templates, and the guidance of the policy's `rebaser` (a PR gate
    /// can rebase) and `fixer` (a `pr-checks` gate can fix red checks).
    fn templates_of(&self, stage: &Stage) -> String {
        let (rebaser, fixer) = match &stage.gate {
            Some(Gate::External { check, .. }) if check == "pr-checks" => {
                (self.policy.rebaser.as_ref(), self.policy.fixer.as_ref())
            }
            Some(Gate::External { check, .. }) if check == "pr-merged" => {
                (self.policy.rebaser.as_ref(), None)
            }
            _ => (None, None),
        };
        let guidance = stage
            .operator
            .iter()
            .chain(&stage.reviewers)
            .chain(&stage.implementer)
            .chain(rebaser)
            .chain(fixer)
            .filter_map(|o| self.operators.get(o))
            .map(|o| o.guidance.as_str());
        let workflow = stage
            .review
            .as_ref()
            .and_then(|o| self.operators.get(o))
            .and_then(|o| o.review.as_ref())
            .into_iter()
            .flat_map(|r| {
                [
                    r.review_first.as_str(),
                    &r.review_round,
                    &r.respond,
                    &r.respond_to_user,
                    &r.handoff,
                ]
            });
        let question = match &stage.gate {
            Some(Gate::Human { question, .. }) => question.as_deref(),
            _ => None,
        };
        guidance
            .chain(stage.prompt.as_deref())
            .chain(question)
            .chain(stage.review_prompt.as_deref())
            .chain(stage.fix_prompt.as_deref())
            .chain(workflow)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The decisions a gate of this file asks: a human gate's, an
    /// external gate's, and `merge` for a `pr-merged` gate that names
    /// none.
    #[must_use]
    pub fn gate_decisions(&self) -> Vec<&str> {
        self.stages
            .iter()
            .filter_map(|s| match &s.gate {
                Some(Gate::Human { decision, .. }) => Some(decision.as_str()),
                Some(Gate::External {
                    decision: Some(d), ..
                }) => Some(d.as_str()),
                Some(Gate::External {
                    check,
                    decision: None,
                    ..
                }) if check == "pr-merged" => Some(crate::scheduler::DEFAULT_MERGE),
                _ => None,
            })
            .collect()
    }

    /// Where a note given with `answer` to decision `name`, asked at
    /// `stage`, goes: read off the file alone, so a ticket's frozen copy
    /// answers it at any launch. `options` are the decision's, for the
    /// alternative a refusal names.
    #[must_use]
    pub fn note_route(
        &self,
        stage: &str,
        name: &str,
        answer: &str,
        options: &[String],
    ) -> NoteRoute {
        match crate::note_use(name, answer) {
            NoteUse::Read => NoteRoute::Goes(vec![NOTE_ACTED_ON.to_owned()]),
            NoteUse::Park => NoteRoute::Goes(Vec::new()),
            NoteUse::Unread if (name, answer) == ("pr", "recheck") => {
                NoteRoute::Refused(self.pr_recheck_refusal(stage))
            }
            // The names mirror the arms of `note_use` in lib.rs.
            NoteUse::Unread
                if answer == "accept"
                    && matches!(
                        name,
                        "review-code" | "review-cap" | dispatch_control::RESOLUTION
                    ) =>
            {
                NoteRoute::Refused(review_accept_refusal(name, options))
            }
            NoteUse::Unread => NoteRoute::Refused(format!(
                "no agent reads a note on `{answer}` at `{name}`; answer without one"
            )),
            NoteUse::Rebase => self.rebase_route(stage, name),
            NoteUse::Forward => {
                let mut goes = self.note_readers(stage, name, answer);
                if goes.is_empty() {
                    NoteRoute::Refused(format!(
                        "no stage after `{stage}` reads this note or reviews the work against it; {}",
                        self.note_alternative(stage, options)
                    ))
                } else {
                    let plan_review = self
                        .later_stages(stage)
                        .any(|s| s.kind() == StageKind::Workflow);
                    if moves_on(answer)
                        && !self
                            .later_stages(stage)
                            .any(|s| s.kind() == StageKind::Review)
                        && let Some(last) = goes.last_mut()
                    {
                        // A plan review holds the plan, not the branch,
                        // and "review (no review …)" would read as a
                        // contradiction.
                        last.push_str(if plan_review {
                            " (no code review holds the branch to it)"
                        } else {
                            " (no review holds the branch to it)"
                        });
                    }
                    NoteRoute::Goes(goes)
                }
            }
        }
    }

    /// Where a `recheck` note on `name`, asked at `stage`, goes: to a
    /// rebaser, if a conflict starts one. Refused when the file alone
    /// shows none can follow: no rebaser or a `max_rebases` of 0 (both
    /// rebasers are capped by it), or a merge decision whose recheck
    /// cannot go back through its checks stage (`back_to_checks` refuses
    /// a trip over a stage that would run again) or is asked at no
    /// `pr-merged` watch. A watch with no checks stage before it reads
    /// the pull request again, and a conflict there starts the pull
    /// request's rebaser, so it is accepted.
    fn rebase_route(&self, stage: &str, name: &str) -> NoteRoute {
        let refused = || {
            NoteRoute::Refused(format!(
                "no rebaser can read a note on `recheck` at `{name}` in this pipeline; answer without one"
            ))
        };
        if self.policy.rebaser.is_none() || self.policy.max_rebases == 0 {
            return refused();
        }
        if name == crate::scheduler::REFRESH {
            return NoteRoute::Goes(vec![
                "a rebaser, only if one starts on a conflict; the refresh starts none for a lane that has spent max_rebases, and any lane's rebaser may read it (a clean rebase reads nothing, and no review holds the branch to it)"
                    .to_owned(),
            ]);
        }
        let Some(at) = self.stages.iter().position(|s| s.name == stage) else {
            return refused();
        };
        if !crate::scheduler::is_merge_watch(&self.stages[at]) {
            return refused();
        }
        if let Some(k) = crate::scheduler::checks_before(self, at)
            && self.stages[k + 1..at]
                .iter()
                .any(|s| s.kind() != StageKind::GateOnly)
        {
            return refused();
        }
        NoteRoute::Goes(vec![
            "a rebaser, only if one starts on a conflict (a clean rebase reads nothing, and no review holds the branch to it)"
                .to_owned(),
        ])
    }

    /// Why a note on `recheck` at `pr` is refused, naming the command that
    /// does send a note to an agent: a restart at the nearest agent stage
    /// at or before `stage`. The ticket is printed as `<ticket>`, since
    /// the route is read off the file.
    fn pr_recheck_refusal(&self, stage: &str) -> String {
        let why = "`recheck` at `pr` only reads the pull request again and takes no note; answer without one";
        match self.agent_at_or_before(stage) {
            Some(s) => format!(
                "{why}, or send it to an agent with `dispatch restart <ticket> {} --keep --note <text>` (that stage and those after it run again)",
                s.name
            ),
            None => why.to_owned(),
        }
    }

    /// The nearest agent stage at or before `stage`.
    fn agent_at_or_before(&self, stage: &str) -> Option<&Stage> {
        let at = self.stages.iter().position(|s| s.name == stage)?;
        self.stages[..=at]
            .iter()
            .rev()
            .find(|s| s.kind() == StageKind::Agent)
    }

    /// The stages after `stage` that read a forward answer's note on
    /// `name`, in file order: those whose templates name it, the
    /// default stage, and every code review and plan review stage.
    /// Empty, so the note is refused, when `note_accepted` says so.
    fn note_readers(&self, stage: &str, name: &str, answer: &str) -> Vec<String> {
        if !self.note_accepted(stage, name, answer) {
            return Vec::new();
        }
        let naming = self.stages_naming_note(stage, name);
        let default = self
            .default_note_stage(stage, name, answer)
            .map(|s| s.name.as_str());
        self.later_stages(stage)
            .filter(|s| {
                naming.contains(&s.name.as_str())
                    || Some(s.name.as_str()) == default
                    || holds_to_note(s)
            })
            .map(|s| s.name.clone())
            .collect()
    }

    /// What a refused forward note could be given with instead, from
    /// the decision's own options.
    fn note_alternative(&self, stage: &str, options: &[String]) -> String {
        let offered = |o: &str| options.iter().any(|x| x == o);
        if offered("revise") {
            return "answer `revise --note` instead".to_owned();
        }
        if offered("rerun") {
            return match self.agent_at_or_before(stage) {
                Some(s) => format!(
                    "answer `rerun --note` instead (sends it back to `{}`)",
                    s.name
                ),
                None => "answer `rerun --note` instead".to_owned(),
            };
        }
        "answer without a note".to_owned()
    }

    /// The ticket's own copy of the pipeline.
    pub fn of_ticket(t: &crate::ticket::Ticket) -> Result<Self> {
        let text = std::fs::read_to_string(&t.pipeline_file)
            .with_context(|| format!("read {}", t.pipeline_file.display()))?;
        Self::parse(&text)
    }

    /// `; note goes to: …` after an answer given with a note, or `; no
    /// agent reads this note`; empty with no note or a refused one.
    #[must_use]
    pub fn note_clause(
        &self,
        d: &crate::ticket::Decision,
        answer: &str,
        note: Option<&str>,
    ) -> String {
        if note.is_none_or(|n| n.trim().is_empty()) {
            return String::new();
        }
        self.note_route(&d.stage, &d.name, answer, &d.options)
            .clause()
            .map_or(String::new(), |c| format!("; {c}"))
    }

    /// The stages after `stage` in file order; none when no stage has
    /// that name.
    pub(crate) fn later_stages(&self, stage: &str) -> impl Iterator<Item = &Stage> {
        let at = self
            .stages
            .iter()
            .position(|s| s.name == stage)
            .map_or(self.stages.len(), |i| i + 1);
        self.stages[at..].iter()
    }

    /// The stages after `stage` whose templates name
    /// `{decisions.<name>.note}`, in file order.
    #[must_use]
    pub fn stages_naming_note(&self, after: &str, name: &str) -> Vec<&str> {
        self.later_stages(after)
            .filter(|s| crate::template::note_names(&self.templates_of(s)).contains(name))
            .map(|s| s.name.as_str())
            .collect()
    }

    /// Whether a forward answer's note on `name`, asked at `stage`, is
    /// accepted: a later stage's templates name it, or a code review or
    /// plan review stage follows to hold the work to it, or the answer
    /// moves the ticket on (`proceed`, `done`) and a later agent stage
    /// reads it at the top of its prompt. A `finalize` or `continue`
    /// needs a naming stage or a review. Once accepted it also tops the
    /// first later agent stage's prompt (`default_note_stage`), though
    /// with only a plan review after the gate nothing holds that
    /// agent's work to it: a plan review holds only the plan.
    fn note_accepted(&self, stage: &str, name: &str, answer: &str) -> bool {
        !self.stages_naming_note(stage, name).is_empty()
            || self
                .later_stages(stage)
                .any(|s| holds_to_note(s) || (moves_on(answer) && s.kind() == StageKind::Agent))
    }

    /// The stage a forward answer's note on `name`, given with `answer`,
    /// is put at the top of by default: the first agent stage after
    /// `stage`, unless its own templates name the note, which then
    /// places it where the file wants it. None when the note is
    /// refused, so a refused note is never delivered.
    #[must_use]
    pub fn default_note_stage(&self, stage: &str, name: &str, answer: &str) -> Option<&Stage> {
        if !self.note_accepted(stage, name, answer) {
            return None;
        }
        self.later_stages(stage)
            .find(|s| s.kind() == StageKind::Agent)
            .filter(|s| !crate::template::note_names(&self.templates_of(s)).contains(name))
    }

    /// A warning for each human gate whose forward answer would refuse
    /// a note: no later stage is an agent stage, a code or plan review,
    /// or names it.
    #[must_use]
    pub fn note_warnings(&self) -> Vec<String> {
        self.stages
            .iter()
            .filter_map(|s| match &s.gate {
                // The lanes gate's answer is the lanes, never `proceed`.
                Some(Gate::Human {
                    decision, confirm, ..
                }) if decision != "lanes" => {
                    Some((s, decision, if *confirm { "done" } else { "proceed" }))
                }
                _ => None,
            })
            .filter(|(s, decision, answer)| {
                matches!(self.note_route(&s.name, decision, answer, &[]), NoteRoute::Refused(_))
            })
            .map(|(s, decision, answer)| {
                format!(
                    "stage {}: a note on `{answer}` is refused (no later stage reads it or reviews the work); give the gate's note to a stage with {{decisions.{decision}.note}}",
                    s.name
                )
            })
            .collect()
    }

    /// A warning for each gate given by `like` that also has a command
    /// of its own, which never runs.
    fn like_warnings(&self) -> Vec<String> {
        self.stages
            .iter()
            .filter_map(|s| match &s.gate {
                Some(Gate::Command {
                    argv,
                    per_lane,
                    like: Some(like),
                    ..
                }) => {
                    let ignored = match (argv, per_lane) {
                        (Some(_), Some(_)) => "argv and per_lane are",
                        (Some(_), None) => "argv is",
                        (None, Some(_)) => "per_lane is",
                        (None, None) => return None,
                    };
                    Some(format!(
                        "stage {}: its gate's {ignored} ignored; like = {like:?} runs that stage's command",
                        s.name
                    ))
                }
                _ => None,
            })
            .collect()
    }

    /// A warning for each stage whose command gate has no command for a
    /// context the stage can run in: there the attempt fails, after its
    /// agent has already been paid for. A workflow stage runs no command.
    fn gate_lane_warnings(&self) -> Vec<String> {
        self.stages
            .iter()
            .filter(|s| s.kind() != StageKind::Workflow)
            .filter_map(|s| {
                let gate = self.command_gate(s)?;
                let missing: Vec<&str> = self
                    .gate_contexts(s)
                    .into_iter()
                    .filter(|(_, lane)| lane_gate_command(gate, *lane).is_none())
                    .map(|(name, _)| name)
                    .collect();
                if missing.is_empty() {
                    return None;
                }
                let (place, remedy) = match &s.context {
                    Context::Root | Context::Joined => ("context", "give the gate an argv"),
                    Context::Each | Context::Lane(_) | Context::Lanes(_) => {
                        ("lane", "add them to per_lane or give the gate an argv")
                    }
                };
                let source = match &s.gate {
                    Some(Gate::Command {
                        like: Some(like), ..
                    }) => format!(" (the gate is stage {like:?}'s, by like)"),
                    _ => String::new(),
                };
                Some(format!(
                    "stage {}: its command gate has no command for {place} {}; {remedy}{source}",
                    s.name,
                    missing.join(", ")
                ))
            })
            .collect()
    }

    /// A warning when no stage counts against `slots`: the limit is then
    /// written down and limits nothing.
    fn slot_warning(&self) -> Option<String> {
        (!self.stages.is_empty() && !self.stages.iter().any(Stage::counts_slot))
            .then(|| "every stage sets counts = false, so slots limits nothing".to_owned())
    }

    /// Every context a stage can run in on some ticket, as `(name, lane)`:
    /// `Scheduler::contexts` before a ticket has chosen its lanes. A stage
    /// on its lane's base looks its command up by that lane too.
    fn gate_contexts<'a>(&'a self, stage: &'a Stage) -> Vec<(&'a str, Option<&'a str>)> {
        let lane = |name: &'a String| (name.as_str(), Some(name.as_str()));
        match &stage.context {
            Context::Root => vec![("root", None)],
            Context::Joined => vec![("joined", None)],
            Context::Each => self.lanes.iter().map(|l| lane(&l.name)).collect(),
            Context::Lane(name) => vec![lane(name)],
            Context::Lanes(names) => names.iter().map(lane).collect(),
        }
    }

    /// A warning for each field an agent operator's `args` name that no
    /// launch fills: it would reach the agent's command line as written.
    /// Not an error, since braces may be meant (inline JSON).
    #[must_use]
    pub fn arg_warnings(&self) -> Vec<String> {
        let known = self.known_fields();
        self.operators
            .iter()
            .filter(|(_, o)| o.kind != OperatorKind::Command)
            .flat_map(|(name, o)| {
                let named: BTreeSet<&str> = o
                    .args
                    .iter()
                    .flat_map(|arg| crate::template::field_names(arg))
                    .collect();
                named.into_iter().map(move |field| (name, field))
            })
            .filter(|(_, field)| !known.contains(*field))
            .map(|(name, field)| {
                format!(
                    "operator {name}: args names {{{field}}}, which is not a field; it stays as written"
                )
            })
            .collect()
    }

    /// A warning for each name `[supervisor] relays` and the guidance
    /// disagree on: one listed that the guidance never mentions, and one
    /// the guidance writes as `mcp:<name>` that is not listed. Not an
    /// error: guidance may name a sender in order to distrust it.
    #[must_use]
    pub fn relay_warnings(&self) -> Vec<String> {
        let Some(sup) = &self.supervisor else {
            return Vec::new();
        };
        let in_name = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
        let listed = |text: &str| {
            sup.relays.iter().any(|name| {
                text.strip_prefix(name.as_str())
                    .is_some_and(|rest| !rest.starts_with(in_name))
            })
        };
        let unmentioned: BTreeSet<&str> = sup
            .relays
            .iter()
            .map(String::as_str)
            .filter(|name| !sup.guidance.contains(name))
            .collect();
        let unlisted: BTreeSet<&str> = sup
            .guidance
            .split(crate::scheduler::BY_AGENT_PREFIX)
            .skip(1)
            .filter(|text| !listed(text))
            .map(|text| {
                let end = text.find(|c| !in_name(c) && c != '.').unwrap_or(text.len());
                text[..end].trim_end_matches('.')
            })
            .filter(|name| !name.is_empty())
            .collect();
        unmentioned
            .into_iter()
            .map(|name| {
                format!(
                    "[supervisor] relays: the guidance never mentions `{name}`; say there what that sender may do"
                )
            })
            .chain(unlisted.into_iter().map(|name| {
                format!(
                    "[supervisor] guidance names `mcp:{name}`, which relays does not list; its messages are headed as not the owner's"
                )
            }))
            .collect()
    }

    /// Every field some launch of this pipeline fills.
    pub(crate) fn known_fields(&self) -> BTreeSet<String> {
        let mut known: BTreeSet<String> = crate::scheduler::FIXED_FIELDS
            .iter()
            .map(|f| (*f).to_owned())
            .collect();
        for s in &self.stages {
            // A gate's or a fix pass's directory is no launch's field.
            let agent = s.kind() == StageKind::Agent;
            let filled = s.writes.iter().filter(|w| agent || !w.dir);
            known.extend(filled.map(|w| w.name.clone()));
            for name in produced(s) {
                known.insert(format!("inputs.{name}"));
                known.insert(format!("inputs.{}.{name}", s.name));
            }
            known.insert(format!("inputs.{}.commit", s.name));
            known.extend(s.services.iter().map(|l| format!("services.{l}")));
        }
        for name in crate::scheduler::decision_names_of(self) {
            known.insert(format!("decisions.{name}"));
            known.insert(format!("decisions.{name}.note"));
        }
        known
    }

    fn validate_supervisor(&self, sup: &Supervisor) -> Result<()> {
        if sup.guidance.trim().is_empty() {
            bail!("[supervisor] guidance is empty; say what the supervisor is for");
        }
        if let Some(path) = sup.read.iter().find(|p| p.is_absolute()) {
            bail!(
                "[supervisor] read: {} is absolute; paths are relative to the workspace",
                path.display()
            );
        }
        if let SupervisorSetup::Many(entries) = &sup.setup
            && entries.iter().any(|e| e.argv.is_empty())
        {
            bail!("[supervisor] setup: an entry has an empty argv");
        }
        let asked = self.gate_decisions();
        for name in &sup.decides {
            if name == crate::ticket::STUCK {
                bail!(
                    "[supervisor] decides: `stuck` is the owner's: its answer `released` ends a wait the stop may not have confirmed; the owner answers it"
                );
            }
            if crate::scheduler::DECISIONS.contains(&name.as_str())
                || asked.contains(&name.as_str())
            {
                continue;
            }
            if let Some((_, takes)) = ANSWERS.iter().find(|(a, _)| a == name) {
                bail!("[supervisor] decides: `{name}` is an answer to {takes}; name the decision");
            }
            bail!(
                "[supervisor] decides: `{name}` is not a decision Dispatch asks or a gate of this file asks"
            );
        }
        let known = crate::supervisor::CAPABILITIES;
        if let Some(x) = sup.may.iter().find(|x| !known.contains(&x.as_str())) {
            bail!(
                "[supervisor] may: `{x}` is not a capability Dispatch knows ({})",
                known.join(", ")
            );
        }
        Ok(())
    }
}

/// A pipeline with lanes `A` and `B` and a claude operator `agent`,
/// then `rest` (its stages and any other operators), for tests.
#[cfg(test)]
pub(crate) fn two_lanes(rest: &str) -> Pipeline {
    Pipeline::parse(&format!(
        r#"
version = 1

[project]
name = "P"
repo = "git@example.com:o/p.git"
space = "Dispatch · P"

[source]
kind = "github"
repo = "o/p"
label = "dispatch"

[[lanes]]
name = "A"
path = "a"

[[lanes]]
name = "B"
path = "b"

[operators.agent]
kind = "claude"
{rest}"#
    ))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Network;

    #[test]
    fn a_fingerprint_is_the_first_six_bytes_of_the_sha256() {
        // Pinned: a change here would mark every supervisor's seed stale.
        assert_eq!(Pipeline::fingerprint("abc"), "ba7816bf8f01");
    }

    #[test]
    fn a_lane_starts_from_its_remote_branch_or_from_a_written_commit_pin() {
        let p = two_lanes("");
        let mut lane = p.lanes[0].clone();
        lane.repo = Some("git@example.com:o/a.git".into());
        assert_eq!(p.lane_start(&lane), "origin/main");
        lane.base = Some("dev".into());
        lane.remote = Some("upstream".into());
        assert_eq!(p.lane_start(&lane), "upstream/dev");
        lane.base = Some("commit:abc1234".into());
        assert_eq!(p.lane_start(&lane), "abc1234");
        assert_eq!(p.lane_base(&lane), "abc1234");
        // Hex-looking names are branches unless written as a pin.
        for branch in ["20251101", "deadbeef", "release"] {
            lane.base = Some(branch.to_owned());
            assert_eq!(p.lane_start(&lane), format!("upstream/{branch}"));
        }
    }

    #[test]
    fn a_commit_pin_is_refused_on_the_project_base_and_on_a_lane_without_a_repo() {
        let text = |project: &str, lane: &str| {
            Pipeline::parse(&format!(
                r#"
version = 1

[project]
name = "P"
repo = "git@example.com:o/p.git"
space = "Dispatch · P"
{project}

[source]
kind = "github"
repo = "o/p"
label = "dispatch"

[[lanes]]
name = "A"
path = "a"
{lane}

[operators.agent]
kind = "claude"
"#
            ))
        };
        assert!(text("", "").is_ok());
        let e = text("base = \"commit:abc\"", "").unwrap_err();
        assert!(format!("{e:#}").contains("[project] base"), "{e:#}");
        let e = text("", "base = \"commit:abc\"").unwrap_err();
        assert!(format!("{e:#}").contains("no repo of its own"), "{e:#}");
        assert!(
            text(
                "",
                "repo = \"git@example.com:o/a.git\"\nbase = \"commit:abc\""
            )
            .is_ok()
        );
    }

    const SWITCHBOARD: &str = r#"
version = 1

[project]
name = "Switchboard"
repo = "git@example.com:msull/switchboard.git"
space = "Dispatch · Switchboard"

[source]
kind = "github"
repo = "msull/switchboard"
label = "dispatch"

[[lanes]]
name = "repo"
path = "."
setup = ["cargo", "fetch", "--locked"]

[operators.investigator]
kind = "claude"
guidance = "Read CLAUDE.md first."

[operators.planner]
kind = "claude"

[operators.reviewer]
kind = "codex"
[operators.reviewer.review]
reviewer = "codex"
review_first = "Review {plan}; write to {feedback}; else {no_feedback}"
review_round = "Again {response} {plan} {feedback} {no_feedback}"
respond = "Feedback at {feedback}; edit {plan}; answer at {response}."
respond_to_user = "{text} {plan} {response}"
handoff = "The plan at {plan} is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nWrite to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }

[[stages]]
name = "plan"
operator = "planner"
context = "each"
writes = ["plan"]
prompt = "Using {inputs.notes}, plan #{issue.number} to {plan} on {branch}."

[[stages]]
name = "review"
review = "reviewer"
context = "each"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Implement {inputs.plan} on {branch}; PR number to {notes}."
gate = { kind = "command", argv = ["sh", "-c", "cargo test"], in = "lane" }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }

[policy]
slots = 1
waiting_on_me = 2
rates = { "claude-sonnet-5" = [3.0, 15.0] }
decisions = { lanes = "auto", finalize = "ask", budget = "ask" }
"#;

    /// `text` checked with no rules of a caller's.
    fn check(text: &str) -> Report {
        Pipeline::check_with(text, |_| Vec::new())
    }

    #[test]
    fn check_returns_what_parse_returns_first() {
        assert_eq!(check(SWITCHBOARD), Report::default());
        for text in [
            SWITCHBOARD.replace("version = 1", "version = 2"),
            SWITCHBOARD.replace("operator = \"planner\"", "operator = \"nobody\""),
            SWITCHBOARD.replace("[policy]\n", "[policy]\nrebaser = \"nobody\"\n"),
            SWITCHBOARD.replace("name = \"implement\"", "name = \"plan\""),
            SWITCHBOARD.replace("version = 1", "version = = 1"),
            SWITCHBOARD.replace("kind = \"github\"", "kind = \"gitlab\""),
        ] {
            let parsed = format!("{:#}", Pipeline::parse(&text).unwrap_err());
            assert_eq!(check(&text).errors[0], parsed, "{text}");
        }
    }

    #[test]
    fn check_reports_independent_mistakes_that_parse_stops_at_the_first_of() {
        let text = SWITCHBOARD
            .replace("operator = \"planner\"", "operator = \"nobody\"")
            .replace("[policy]\n", "[policy]\nrebaser = \"nobody\"\n");
        let report = check(&text);
        assert_eq!(report.errors.len(), 2, "{:?}", report.errors);
        assert!(report.errors[0].contains("[policy] rebaser names an unknown operator"));
        assert!(report.errors[1].contains("stage \"plan\" names an unknown operator"));
        let parsed = format!("{:#}", Pipeline::parse(&text).unwrap_err());
        assert!(!parsed.contains("stage \"plan\""), "{parsed}");
    }

    #[test]
    fn check_reports_a_take_rule_beside_a_validate_rule() {
        let text = SWITCHBOARD
            .replace(
                "Write to {notes}.",
                "Write to {notes} for {decisions.nope}.",
            )
            .replace("[policy]\n", "[policy]\nrebaser = \"nobody\"\n");
        let report = check(&text);
        assert_eq!(report.errors.len(), 2, "{:?}", report.errors);
        assert!(report.errors[0].contains("[policy] rebaser"));
        assert!(report.errors[1].contains("{decisions.nope}"));
    }

    #[test]
    fn a_failed_or_repeated_stage_is_reported_once_and_not_again_by_later_stages() {
        // The plan stage fails, but what it writes is still read by the
        // review and the implementer after it.
        let failed = SWITCHBOARD.replace("operator = \"planner\"", "operator = \"nobody\"");
        let report = check(&failed);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        let repeated = SWITCHBOARD.replace("name = \"implement\"", "name = \"plan\"");
        assert_eq!(check(&repeated).errors, ["stage \"plan\" is listed twice"]);
    }

    #[test]
    fn a_syntax_error_is_the_one_problem() {
        let report = check(&SWITCHBOARD.replace("version = 1", "version = = 1"));
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].starts_with("parse the pipeline file"));
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn a_key_the_parser_drops_is_a_warning_not_an_error() {
        let text = SWITCHBOARD.replace(
            "name = \"investigate\"\n",
            "name = \"investigate\"\ngates = 1\n",
        );
        assert!(Pipeline::parse(&text).is_ok());
        assert_eq!(
            check(&text),
            Report {
                errors: Vec::new(),
                warnings: vec!["stages[0].gates is not a key the parser keeps".into()],
            }
        );
    }

    #[test]
    fn check_warns_of_an_arg_field_no_launch_fills() {
        let text = SWITCHBOARD
            .replace(
                "[operators.planner]\nkind = \"claude\"\n",
                "[operators.planner]\nkind = \"claude\"\nargs = [\"--name={issue.ref} {stage} {inputs.notes} {decisions.lanes.note}\", \"{issue.reff}\", '{\"a\": {}}']\n\n[operators.lint]\nkind = \"command\"\nargs = [\"{nope}\"]\nargv = [\"lint\"]\n",
            )
            .replace(
                "[operators.reviewer]\nkind = \"codex\"\n",
                "[operators.reviewer]\nkind = \"codex\"\nargs = [\"{feedback}\", \"{plan}\"]\n",
            );
        assert_eq!(
            check(&text),
            Report {
                errors: Vec::new(),
                warnings: vec![
                    "operator planner: args names {issue.reff}, which is not a field; it stays as written".into(),
                    "operator reviewer: args names {feedback}, which is not a field; it stays as written".into(),
                ],
            }
        );
    }

    #[test]
    fn a_key_spelled_with_its_default_is_not_reported_as_dropped() {
        let text = SWITCHBOARD.replace("name = \"A\"\n", "name = \"A\"\nmerge_after = []\n");
        assert_eq!(check(&text).warnings, Vec::<String>::new());
    }

    /// The Switchboard pipeline with `table` appended as its
    /// `[supervisor]`.
    fn supervised(table: &str) -> Result<Pipeline> {
        Pipeline::parse(&format!("{SWITCHBOARD}\n[supervisor]\n{table}"))
    }

    #[test]
    fn a_two_field_rate_reads_with_no_cache_price() {
        let p = Pipeline::parse(SWITCHBOARD).unwrap();
        assert_eq!(
            p.policy.rates["claude-sonnet-5"],
            Rate {
                input: 3.0,
                output: 15.0,
                cache: None
            }
        );
    }

    #[test]
    fn a_five_field_rate_reads_its_cache_prices_and_writes_back_as_written() {
        let text = SWITCHBOARD.replace(
            r#"rates = { "claude-sonnet-5" = [3.0, 15.0] }"#,
            r#"rates = { "claude-opus-5-5" = [4.0, 20.0, 5.0, 8.0, 0.2], "gpt-5-codex" = [1.25, 10.0] }"#,
        );
        let p = Pipeline::parse(&text).unwrap();
        let opus = p.policy.rates["claude-opus-5-5"];
        assert_eq!(opus.cache, Some([5.0, 8.0, 0.2]));
        let table = toml::Table::try_from(&p.policy).unwrap();
        let rates = table["rates"].as_table().unwrap();
        assert_eq!(
            rates["claude-opus-5-5"],
            toml::Value::Array(vec![
                4.0.into(),
                20.0.into(),
                5.0.into(),
                8.0.into(),
                0.2.into()
            ])
        );
        assert_eq!(
            rates["gpt-5-codex"],
            toml::Value::Array(vec![1.25.into(), 10.0.into()])
        );
    }

    #[test]
    fn a_three_field_rate_is_refused() {
        let text = SWITCHBOARD.replace(
            r#"rates = { "claude-sonnet-5" = [3.0, 15.0] }"#,
            r#"rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.5] }"#,
        );
        let err = format!("{:#}", Pipeline::parse(&text).unwrap_err());
        assert!(err.contains("a rate takes 2 numbers"), "{err}");
    }

    #[test]
    fn a_supervisor_table_reads_in_both_setup_shapes() {
        let p = supervised(
            r#"
guidance = "Keep the queue moving."
read = ["CLAUDE.md"]
setup = ["git", "clone", "git@example.com:o/r.git", "."]
model = "haiku"
decides = ["finalize", "rerun", "merge", "lanes"]
"#,
        )
        .unwrap();
        let sup = p.supervisor.unwrap();
        assert_eq!(sup.model.as_deref(), Some("haiku"));
        assert_eq!(
            sup.setup.argvs(),
            [vec!["git", "clone", "git@example.com:o/r.git", "."]]
        );
        let p = supervised(
            r#"
guidance = "Keep the queue moving."
decides = []
[[supervisor.setup]]
argv = ["git", "clone", "git@example.com:o/r.git", "."]
[[supervisor.setup]]
argv = ["make", "deps"]
"#,
        )
        .unwrap();
        assert_eq!(
            p.supervisor.unwrap().setup.argvs(),
            [
                vec!["git", "clone", "git@example.com:o/r.git", "."],
                vec!["make", "deps"]
            ]
        );
        let none = supervised("guidance = \"g\"").unwrap().supervisor.unwrap();
        assert!(none.setup.argvs().is_empty());
        assert!(none.decides.is_empty());
    }

    /// `two_lanes`-shaped text with `a` and `b` as the lanes' extra
    /// keys, and a per-lane merge watch unless `watch` is false.
    fn ordered(a: &str, b: &str, watch: &str) -> Result<Pipeline> {
        Pipeline::parse(&format!(
            r#"
version = 1

[project]
name = "P"
repo = "git@example.com:o/p.git"
space = "Dispatch · P"

[source]
kind = "github"
repo = "o/p"
label = "dispatch"

[[lanes]]
name = "A"
path = "a"
{a}

[[lanes]]
name = "B"
path = "b"
{b}

[[stages]]
name = "merge"
context = {watch}
gate = {{ kind = "external", check = "pr-merged" }}
"#
        ))
    }

    #[test]
    fn a_merge_order_reads_and_names_lanes_without_a_cycle() {
        let p = ordered(
            "",
            "merge_after = [\"A\"]\nmerge_after_deploy = true",
            "\"each\"",
        )
        .unwrap();
        assert_eq!(p.lanes[1].merge_after, ["A"]);
        assert_eq!(p.lanes[1].deploy_wait(), DeployWait::Run);
        assert_eq!(p.lanes[0].deploy_wait(), DeployWait::Merge);
        assert_eq!(p.merge_order(&["B", "A"]), ["A", "B"]);
        let step = ordered(
            "",
            "merge_after = [\"A\"]\nmerge_after_deploy = \"Deploy to dev\"",
            "[\"A\", \"B\"]",
        )
        .unwrap();
        assert_eq!(
            step.lanes[1].deploy_wait(),
            DeployWait::Step("Deploy to dev")
        );
        // A frozen copy without the keys reads as before, and one
        // without an order writes none.
        let plain = ordered("", "", "\"root\"").unwrap();
        assert!(plain.lanes[0].merge_after.is_empty());
        assert!(!toml::to_string(&plain).unwrap().contains("merge_after"));

        let err = |a: &str, b: &str, watch: &str| ordered(a, b, watch).unwrap_err().to_string();
        assert_eq!(
            err("", "merge_after = [\"C\"]", "\"each\""),
            "lane \"B\": merge_after names \"C\", which is not a lane"
        );
        assert_eq!(
            err("", "merge_after = [\"B\"]", "\"each\""),
            "lane \"B\": merge_after names itself"
        );
        assert_eq!(
            err("merge_after = [\"B\"]", "merge_after = [\"A\"]", "\"each\""),
            "merge_after makes a cycle among A, B"
        );
        assert_eq!(
            err("", "merge_after_deploy = true", "\"each\""),
            "lane \"B\": merge_after_deploy needs a merge_after"
        );
        // The dependency's merge is read at the dependent's own stage.
        assert_eq!(
            err("", "merge_after = [\"A\"]", "[\"B\"]"),
            "lane \"B\": merge_after names \"A\", which stage \"merge\" does not watch"
        );
        assert_eq!(
            err("", "merge_after = [\"A\"]", "[\"A\"]"),
            "lane \"B\": merge_after needs a pr-merged stage that watches it"
        );
        // Bitbucket's base pipeline reads are not verified.
        assert_eq!(
            err(
                "repo = \"git@bitbucket.org:o/a.git\"",
                "merge_after = [\"A\"]\nmerge_after_deploy = true",
                "\"each\""
            ),
            "lane \"B\": merge_after_deploy reads a base pipeline, which is not verified on Bitbucket; wait for the merge alone"
        );
        ordered(
            "repo = \"git@bitbucket.org:o/a.git\"",
            "merge_after = [\"A\"]",
            "\"each\"",
        )
        .unwrap();
        for watch in ["\"root\"", "\"joined\"", "\"lane:B\""] {
            assert_eq!(
                err("", "merge_after = [\"A\"]", watch),
                "merge_after needs a pr-merged stage whose context is per lane (each or a list of lanes)",
                "{watch}"
            );
        }
    }

    #[test]
    fn a_file_without_a_supervisor_table_parses_as_before() {
        assert_eq!(Pipeline::parse(SWITCHBOARD).unwrap().supervisor, None);
    }

    #[test]
    fn decides_names_decisions_and_only_decisions() {
        let err = |table: &str| supervised(table).unwrap_err().to_string();
        let e = err("guidance = \"g\"\ndecides = [\"approve\"]");
        assert!(e.contains("`approve` is not a decision"), "{e}");
        let e = err("guidance = \"g\"\ndecides = [\"recheck\"]");
        assert_eq!(
            e,
            "[supervisor] decides: `recheck` is an answer to `pr`, `refresh` and `merge`; name the decision"
        );
        // A gate of this file asks it: a human gate's own name.
        supervised("guidance = \"g\"\ndecides = [\"lanes\", \"merge\"]").unwrap();
        // Dispatch asks `stuck`, but its answer is the owner's.
        let e = err("guidance = \"g\"\ndecides = [\"stuck\"]");
        assert_eq!(
            e,
            "[supervisor] decides: `stuck` is the owner's: its answer `released` ends a wait the stop may not have confirmed; the owner answers it"
        );
        supervised("guidance = \"g\"\ndecides = [\"service\"]").unwrap();
    }

    #[test]
    fn may_names_capabilities_and_is_not_written_when_empty() {
        let sup = supervised("guidance = \"g\"\nmay = [\"runner\", \"restart\"]")
            .unwrap()
            .supervisor
            .unwrap();
        assert_eq!(sup.may, ["runner", "restart"]);
        assert!(
            toml::to_string(&sup)
                .unwrap()
                .contains("may = [\"runner\", \"restart\"]")
        );
        let e = supervised("guidance = \"g\"\nmay = [\"deploy\"]")
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "[supervisor] may: `deploy` is not a capability Dispatch knows (runner, restart)"
        );
        let none = supervised("guidance = \"g\"").unwrap().supervisor.unwrap();
        assert!(!toml::to_string(&none).unwrap().contains("may"));
    }

    #[test]
    fn check_warns_where_relays_and_the_guidance_disagree() {
        let warned = |table: &str| {
            let report = check(&format!("{SWITCHBOARD}\n[supervisor]\n{table}"));
            assert_eq!(report.errors, Vec::<String>::new(), "{table}");
            report.warnings
        };
        let unmentioned = |name: &str| {
            format!(
                "[supervisor] relays: the guidance never mentions `{name}`; say there what that sender may do"
            )
        };
        let unlisted = |name: &str| {
            format!(
                "[supervisor] guidance names `mcp:{name}`, which relays does not list; its messages are headed as not the owner's"
            )
        };
        let none: [String; 0] = [];
        assert_eq!(warned("guidance = 'g'"), none);
        assert_eq!(
            warned("guidance = 'g'\nrelays = ['laptop', 'laptop']"),
            [unmentioned("laptop")]
        );
        // Named twice, once at a sentence's end: one warning.
        assert_eq!(
            warned("guidance = 'Trust mcp:laptop, only mcp:laptop.'"),
            [unlisted("laptop")]
        );
        // A listed name is not a longer one's prefix.
        assert_eq!(
            warned("guidance = 'mcp:laptop and mcp:laptop-2'\nrelays = ['laptop']"),
            [unlisted("laptop-2")]
        );
        for guidance in ["from \"mcp:laptop\"", "from mcp:laptop."] {
            let table = format!("guidance = '{guidance}'\nrelays = ['laptop']");
            assert_eq!(warned(&table), none, "{guidance}");
        }
        assert_eq!(
            warned("guidance = 'from mcp:my laptop here'\nrelays = ['my laptop']"),
            none
        );
        assert_eq!(warned("guidance = 'headed (from mcp:<device>)'"), none);
    }

    #[test]
    fn merge_is_a_decision_only_where_a_gate_asks_it() {
        let table = "\n[supervisor]\nguidance = \"g\"\ndecides = [\"merge\"]";
        // Named on the gate.
        Pipeline::parse(&format!("{SWITCHBOARD}{table}")).unwrap();
        // A `pr-merged` gate that names none asks `merge`.
        let unnamed = SWITCHBOARD.replace(
            r#"check = "pr-merged", decision = "merge" }"#,
            r#"check = "pr-merged" }"#,
        );
        assert_ne!(unnamed, SWITCHBOARD);
        Pipeline::parse(&format!("{unnamed}{table}")).unwrap();
        // No gate asks it.
        let none = SWITCHBOARD.replace(
            r#"gate = { kind = "external", check = "pr-merged", decision = "merge" }"#,
            r#"gate = { kind = "human", decision = "ship" }"#,
        );
        assert_ne!(none, SWITCHBOARD);
        let e = Pipeline::parse(&format!("{none}{table}"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("`merge` is not a decision"), "{e}");
    }

    #[test]
    fn a_supervisor_needs_guidance_and_relative_reads() {
        let e = supervised("guidance = \"  \"").unwrap_err().to_string();
        assert!(e.contains("guidance is empty"), "{e}");
        let e = supervised("guidance = \"g\"\nread = [\"/etc/passwd\"]")
            .unwrap_err()
            .to_string();
        assert!(e.contains("/etc/passwd is absolute"), "{e}");
        let e = supervised("guidance = \"g\"\n[[supervisor.setup]]\nargv = []")
            .unwrap_err()
            .to_string();
        assert!(e.contains("empty argv"), "{e}");
    }

    #[test]
    fn the_switchboard_pipeline_parses_whole() {
        let p = Pipeline::parse(SWITCHBOARD).unwrap();
        assert_eq!(p.stages.len(), 7);
        assert_eq!(p.stages[0].kind(), StageKind::Agent);
        assert_eq!(p.stages[1].kind(), StageKind::GateOnly);
        assert_eq!(p.stages[3].kind(), StageKind::Workflow);
        assert_eq!(p.stages[2].context, Context::Each);
        assert_eq!(p.dial("lanes"), "auto");
        assert_eq!(p.dial("merge"), "ask");
        assert!(matches!(&p.source, Source::Github { repo, .. } if repo == "msull/switchboard"));
        assert_eq!(
            p.operators["reviewer"].review.as_ref().unwrap().cap,
            Some(4)
        );
        assert!(matches!(
            &p.stages[4].gate,
            Some(Gate::Command { run_in, .. }) if run_in == "lane"
        ));
        assert_eq!(Pipeline::fingerprint(SWITCHBOARD).len(), 12);
    }

    #[test]
    fn contexts_read_every_spelling() {
        let p = Pipeline::parse(
            &SWITCHBOARD.replace(r#"context = "root""#, r#"context = "lane:repo""#),
        )
        .unwrap();
        assert_eq!(p.stages[0].context, Context::Lane("repo".into()));
        let p =
            Pipeline::parse(&SWITCHBOARD.replace(r#"context = "root""#, r#"context = ["repo"]"#))
                .unwrap();
        assert_eq!(p.stages[0].context, Context::Lanes(vec!["repo".into()]));
        assert!(
            Pipeline::parse(&SWITCHBOARD.replace(r#"context = "root""#, r#"context = "sideways""#))
                .is_err()
        );
    }

    #[test]
    fn broken_references_are_refused_with_the_stage_named() {
        let cases = [
            (
                r#"operator = "investigator""#,
                r#"operator = "nobody""#,
                "unknown operator",
            ),
            (
                r#"review = "reviewer""#,
                r#"review = "planner""#,
                "no [operators.planner.review]",
            ),
            (
                r#"subject = "plan""#,
                r#"subject = "draft""#,
                "no earlier stage writes",
            ),
            (
                r#"context = "each"
writes = ["plan"]"#,
                r#"context = "lane:nope"
writes = ["plan"]"#,
                "unknown lane",
            ),
            (r#"lanes = "auto""#, r#"lanes = "maybe""#, "the dial"),
            ("version = 1", "version = 2", "version 2"),
            (
                r#"check = "review-finalized" }"#,
                r#"check = "pr-green" }"#,
                "not a check Dispatch knows",
            ),
            (
                r#"check = "review-finalized" }"#,
                r#"check = "review-finalized", checks = "none" }"#,
                r#"only pr-checks takes checks = "none""#,
            ),
            (
                r#"check = "review-finalized" }"#,
                r#"check = "pr-checks", checks = "some" }"#,
                r#"only pr-checks takes checks = "none""#,
            ),
        ];
        for (from, to, expected) in cases {
            let text = SWITCHBOARD.replace(from, to);
            assert_ne!(text, SWITCHBOARD, "{from}");
            let err = Pipeline::parse(&text).unwrap_err().to_string();
            assert!(err.contains(expected), "{from}: {err}");
        }
    }

    #[test]
    fn a_resolution_reviewer_must_be_an_operator() {
        let text =
            SWITCHBOARD.replace("[policy]\n", "[policy]\nresolution_reviewer = \"nobody\"\n");
        assert_ne!(text, SWITCHBOARD);
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(
            err.contains("resolution_reviewer names an unknown operator \"nobody\""),
            "{err}"
        );
        let text = SWITCHBOARD.replace(
            "[policy]\n",
            "[policy]\nresolution_reviewer = \"planner\"\n",
        );
        let p = Pipeline::parse(&text).unwrap();
        assert_eq!(p.policy.resolution_reviewer.as_deref(), Some("planner"));
    }

    /// A pipeline for someone else's pull requests reads their
    /// branches and pushes nothing: no rebaser, no fixer.
    #[test]
    fn a_pull_request_pipeline_names_no_operator_that_pushes() {
        let text = SWITCHBOARD
            .replace(
                "[source]\nkind = \"github\"\nrepo = \"msull/switchboard\"\nlabel = \"dispatch\"\n",
                "[source]\nkind = \"pull-request\"\n",
            )
            .replace("[policy]\n", "[policy]\nfixer = \"planner\"\n");
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(err.contains("pushes nothing"), "{err}");
        let ok = text.replace("fixer = \"planner\"\n", "");
        assert_eq!(Pipeline::parse(&ok).unwrap().source, Source::PullRequest);
    }

    /// `SWITCHBOARD` with a code review stage after `implement`, its
    /// review keys given as `keys`.
    fn with_review_stage(keys: &str) -> String {
        SWITCHBOARD.replace(
            "[[stages]]\nname = \"ready\"\n",
            &format!(
                "[[stages]]\nname = \"review-code\"\ncontext = \"each\"\nreviewers = [\"planner\"]\nimplementer = \"implementer\"\n{keys}gate = {{ kind = \"command\", like = \"implement\" }}\n\n[[stages]]\nname = \"ready\"\n"
            ),
        )
    }

    #[test]
    fn style_rounds_has_a_default_and_is_refused_at_zero() {
        let p = Pipeline::parse(&with_review_stage("")).unwrap();
        let stage = p.stages.iter().find(|s| s.name == "review-code").unwrap();
        assert_eq!(stage.style_rounds(), DEFAULT_STYLE_ROUNDS);
        let p = Pipeline::parse(&with_review_stage("style_rounds = 3\n")).unwrap();
        let stage = p.stages.iter().find(|s| s.name == "review-code").unwrap();
        assert_eq!(stage.style_rounds(), 3);
        let err = Pipeline::parse(&with_review_stage("style_rounds = 0\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("style_rounds must be at least 1"), "{err}");
    }

    #[test]
    fn style_rounds_without_reviewers_is_refused() {
        let text = SWITCHBOARD.replace(
            "prompt = \"Implement {inputs.plan}",
            "style_rounds = 2\nprompt = \"Implement {inputs.plan}",
        );
        assert_ne!(text, SWITCHBOARD);
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(
            err.contains("has implementer, cap, style_rounds or commits but no reviewers"),
            "{err}"
        );
    }

    #[test]
    fn commits_defaults_to_keep_and_reads_each_mode() {
        let stage_of = |p: &Pipeline| {
            p.stages
                .iter()
                .find(|s| s.name == "review-code")
                .unwrap()
                .commits()
        };
        let p = Pipeline::parse(&with_review_stage("")).unwrap();
        assert_eq!(stage_of(&p), Commits::Keep);
        for (text, mode) in [
            ("keep", Commits::Keep),
            ("fold", Commits::Fold),
            ("one", Commits::One),
        ] {
            let keys = format!("commits = \"{text}\"\n");
            let p = Pipeline::parse(&with_review_stage(&keys)).unwrap();
            assert_eq!(stage_of(&p), mode);
        }
    }

    /// `with_review_stage` with an agent `pr` stage after the review
    /// and `keys` on the implement stage.
    fn with_pr_after_review(review_keys: &str, implement_keys: &str) -> String {
        with_review_stage(review_keys)
            .replace(
                "[[stages]]\nname = \"ready\"\n",
                "[[stages]]\nname = \"pr\"\noperator = \"implementer\"\ncontext = \"each\"\nprompt = \"Open a pull request.\"\n\n[[stages]]\nname = \"ready\"\n",
            )
            .replace(
                "prompt = \"Implement {inputs.plan}",
                &format!("{implement_keys}prompt = \"Implement {{inputs.plan}}"),
            )
    }

    #[test]
    fn keeps_commit_defaults_to_false_and_is_read() {
        let p = Pipeline::parse(&with_pr_after_review("", "")).unwrap();
        assert!(p.stages.iter().all(|s| !s.keeps_commit));
        let p = Pipeline::parse(&with_pr_after_review(
            "commits = \"fold\"\n",
            "keeps_commit = true\n",
        ))
        .unwrap();
        let implement = p.stages.iter().find(|s| s.name == "implement").unwrap();
        assert!(implement.keeps_commit);
    }

    #[test]
    fn keeps_commit_is_refused_on_a_review_after_the_review_and_with_one() {
        let refused = |text: &str, expected: &str| {
            let err = format!("{:#}", Pipeline::parse(text).unwrap_err());
            assert!(err.contains(expected), "{err}");
        };
        refused(
            &with_pr_after_review("commits = \"fold\"\nkeeps_commit = true\n", ""),
            "a code review stage keeps no commit of its own",
        );
        refused(
            &with_pr_after_review("commits = \"fold\"\n", "").replace(
                "prompt = \"Open a pull request.\"",
                "keeps_commit = true\nprompt = \"Open a pull request.\"",
            ),
            "keeps_commit needs a code review stage after it",
        );
        refused(
            &with_pr_after_review("commits = \"one\"\n", "keeps_commit = true\n"),
            "folds the branch to one; use commits = \"fold\"",
        );
        for mode in ["keep", "fold"] {
            Pipeline::parse(&with_pr_after_review(
                &format!("commits = \"{mode}\"\n"),
                "keeps_commit = true\n",
            ))
            .unwrap();
        }
    }

    #[test]
    fn commit_limit_counts_for_the_agent_stage_right_after_a_review_that_folds() {
        let limit = |review_keys: &str, implement_keys: &str, stage: &str| {
            let p = Pipeline::parse(&with_pr_after_review(review_keys, implement_keys)).unwrap();
            let s = p.stages.iter().find(|s| s.name == stage).unwrap();
            p.commit_limit(s)
        };
        assert_eq!(limit("commits = \"one\"\n", "", "pr"), Some(1));
        assert_eq!(
            limit("commits = \"fold\"\n", "keeps_commit = true\n", "pr"),
            Some(2)
        );
        // Commits that stay units are not counted.
        assert_eq!(limit("commits = \"fold\"\n", "", "pr"), None);
        assert_eq!(limit("", "", "pr"), None);
        assert_eq!(
            limit("commits = \"keep\"\n", "keeps_commit = true\n", "pr"),
            None
        );
        // Only the stage right after the review, and only an agent one.
        assert_eq!(limit("commits = \"one\"\n", "", "ready"), None);
        assert_eq!(limit("commits = \"one\"\n", "", "review-code"), None);
        assert_eq!(limit("commits = \"one\"\n", "", "implement"), None);
        let p = Pipeline::parse(&with_review_stage("commits = \"one\"\n")).unwrap();
        let ready = p.stages.iter().find(|s| s.name == "ready").unwrap();
        assert_eq!(
            p.commit_limit(ready),
            None,
            "a gate-only stage launches nothing"
        );
    }

    #[test]
    fn an_unknown_commits_value_is_refused() {
        let err = Pipeline::parse(&with_review_stage("commits = \"squash\"\n")).unwrap_err();
        assert!(format!("{err:#}").contains("commits"), "{err:#}");
    }

    #[test]
    fn commits_without_reviewers_is_refused() {
        let text = SWITCHBOARD.replace(
            "prompt = \"Implement {inputs.plan}",
            "commits = \"fold\"\nprompt = \"Implement {inputs.plan}",
        );
        assert_ne!(text, SWITCHBOARD);
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(
            err.contains("has implementer, cap, style_rounds or commits but no reviewers"),
            "{err}"
        );
    }

    #[test]
    fn a_pull_request_pipeline_refuses_commits_other_than_keep() {
        let pull_request = |keys: &str| {
            with_review_stage(keys).replace(
                "[source]\nkind = \"github\"\nrepo = \"msull/switchboard\"\nlabel = \"dispatch\"\n",
                "[source]\nkind = \"pull-request\"\n",
            )
        };
        let err = Pipeline::parse(&pull_request("commits = \"fold\"\n"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("a pull-request pipeline rewrites no history"),
            "{err}"
        );
        Pipeline::parse(&pull_request("commits = \"keep\"\n")).unwrap();
    }

    #[test]
    fn on_dirty_defaults_to_one_nudge_and_reads_both_spellings() {
        let p = Pipeline::parse(SWITCHBOARD).unwrap();
        assert_eq!(p.policy.on_dirty, OnDirty::Nudge(1));
        let implement = |p: &Pipeline| p.stages.iter().find(|s| s.name == "implement").cloned();
        assert_eq!(p.on_dirty(&implement(&p).unwrap()), OnDirty::Nudge(1));
        let text = SWITCHBOARD.replace("slots = 1\n", "slots = 1\non_dirty = \"ask\"\n");
        let p = Pipeline::parse(&text).unwrap();
        assert_eq!(p.policy.on_dirty, OnDirty::Ask);
        let text = text.replace(
            "prompt = \"Implement {inputs.plan}",
            "on_dirty = { nudge = 2 }\nprompt = \"Implement {inputs.plan}",
        );
        let p = Pipeline::parse(&text).unwrap();
        let stage = implement(&p).unwrap();
        assert_eq!(stage.on_dirty, Some(OnDirty::Nudge(2)));
        assert_eq!(p.on_dirty(&stage), OnDirty::Nudge(2));
        let p = Pipeline::parse(&with_review_stage("on_dirty = \"ask\"\n")).unwrap();
        let stage = p.stages.iter().find(|s| s.name == "review-code").unwrap();
        assert_eq!(p.on_dirty(stage), OnDirty::Ask);
    }

    #[test]
    fn on_dirty_refuses_zero_nudges_and_unknown_words() {
        for value in ["{ nudge = 0 }", "\"retry\""] {
            let text =
                SWITCHBOARD.replace("slots = 1\n", &format!("slots = 1\non_dirty = {value}\n"));
            let err = format!("{:#}", Pipeline::parse(&text).unwrap_err());
            assert!(err.contains("on_dirty") && err.contains("\"ask\""), "{err}");
            let text = with_review_stage(&format!("on_dirty = {value}\n"));
            let err = format!("{:#}", Pipeline::parse(&text).unwrap_err());
            assert!(err.contains("on_dirty") && err.contains("\"ask\""), "{err}");
        }
    }

    #[test]
    fn on_dirty_is_refused_on_a_stage_without_an_agent_behind_a_command_gate() {
        let expect = "on_dirty needs an agent stage with a command gate, or a code review stage";
        for (anchor, stage) in [
            ("subject = \"plan\"\n", "review"),
            (
                "gate = { kind = \"human\", decision = \"lanes\" }\n",
                "lanes",
            ),
            ("writes = [\"plan\"]\n", "plan"),
        ] {
            let text = SWITCHBOARD.replacen(anchor, &format!("{anchor}on_dirty = \"ask\"\n"), 1);
            assert_ne!(text, SWITCHBOARD);
            let err = Pipeline::parse(&text).unwrap_err().to_string();
            assert!(err.contains(expect) && err.contains(stage), "{err}");
        }
        Pipeline::parse(&with_review_stage("on_dirty = { nudge = 3 }\n")).unwrap();
    }

    #[test]
    fn writable_defaults_to_empty_and_expands_home() {
        let p = Pipeline::parse(SWITCHBOARD).unwrap();
        assert!(p.lanes[0].writable.is_empty());
        let text = SWITCHBOARD.replace(
            "setup = [\"cargo\", \"fetch\", \"--locked\"]\n",
            "setup = [\"cargo\", \"fetch\", \"--locked\"]\nwritable = [\"~/.cargo\", \"/opt/cache\"]\n",
        );
        let p = Pipeline::parse(&text).unwrap();
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        assert_eq!(
            p.lanes[0].writable,
            vec![home.join(".cargo"), PathBuf::from("/opt/cache")]
        );
    }

    #[test]
    fn confine_is_off_and_the_network_allowed_when_absent() {
        let p = Pipeline::parse(SWITCHBOARD).unwrap();
        assert!(!p.policy.confine);
        assert_eq!(p.policy.network, Network::Allow);
        // No `[policy]` table at all: `Policy::default()` must agree
        // with the serde default.
        let start = SWITCHBOARD.find("[policy]").unwrap();
        let p = Pipeline::parse(&SWITCHBOARD[..start]).unwrap();
        assert!(!p.policy.confine);
        assert_eq!(p.policy.network, Network::Allow);
        let text = SWITCHBOARD.replace(
            "slots = 1\n",
            "slots = 1\nconfine = true\nnetwork = \"deny\"\n",
        );
        let p = Pipeline::parse(&text).unwrap();
        assert!(p.policy.confine);
        assert_eq!(p.policy.network, Network::Deny);
    }

    #[test]
    fn network_is_allow_or_deny_on_the_policy_and_on_a_gate() {
        let text = SWITCHBOARD.replace("slots = 1\n", "slots = 1\nnetwork = \"local\"\n");
        let err = format!("{:#}", Pipeline::parse(&text).unwrap_err());
        assert!(err.contains("unknown variant `local`"), "{err}");
        let gate =
            "gate = { kind = \"command\", argv = [\"sh\", \"-c\", \"cargo test\"], in = \"lane\" }";
        let with = |value: &str| {
            SWITCHBOARD.replace(
                gate,
                &gate.replace(" }", &format!(", network = \"{value}\" }}")),
            )
        };
        assert_ne!(with("deny"), SWITCHBOARD);
        let p = Pipeline::parse(&with("deny")).unwrap();
        let stage = p.stages.iter().find(|s| s.name == "implement").unwrap();
        assert!(matches!(
            &stage.gate,
            Some(Gate::Command {
                network: Some(Network::Deny),
                ..
            })
        ));
        let err = format!("{:#}", Pipeline::parse(&with("off")).unwrap_err());
        assert!(err.contains("unknown variant `off`"), "{err}");
    }

    #[test]
    fn a_gate_given_by_like_takes_its_network_from_the_gate_it_names() {
        let text = with_review_stage("").replace(
            "like = \"implement\" }",
            "like = \"implement\", network = \"allow\" }",
        );
        let err = format!("{:#}", Pipeline::parse(&text).unwrap_err());
        assert!(
            err.contains("review-code") && err.contains("takes its network from implement"),
            "{err}"
        );
    }

    #[test]
    fn check_warns_of_a_command_beside_like() {
        assert_eq!(check(&with_review_stage("")), Report::default());
        for (own, ignored) in [
            ("argv = [\"make\"]", "argv is"),
            ("per_lane = { repo = [\"make\"] }", "per_lane is"),
            (
                "argv = [\"make\"], per_lane = { repo = [\"make\"] }",
                "argv and per_lane are",
            ),
        ] {
            let text = with_review_stage("").replace(
                "like = \"implement\" }",
                &format!("like = \"implement\", {own} }}"),
            );
            assert!(Pipeline::parse(&text).is_ok(), "{own}");
            assert_eq!(
                check(&text),
                Report {
                    errors: Vec::new(),
                    warnings: vec![format!(
                        "stage review-code: its gate's {ignored} ignored; like = \"implement\" runs that stage's command"
                    )],
                },
                "{own}"
            );
        }
    }

    /// Lanes `backend` and `frontend`, and gate-only stages as given.
    fn gated(stages: &str) -> String {
        format!(
            r#"
version = 1

[project]
name = "P"
repo = "git@example.com:o/p.git"
space = "Dispatch · P"

[source]
kind = "github"
repo = "o/p"
label = "dispatch"

[[lanes]]
name = "backend"
path = "backend"

[[lanes]]
name = "frontend"
path = "frontend"
{stages}
[policy]
slots = 1
waiting_on_me = 1
"#
        )
    }

    /// One gate-only stage for `gated`.
    fn gate_stage(name: &str, context: &str, gate: &str) -> String {
        format!(
            "\n[[stages]]\nname = \"{name}\"\ncontext = {context}\ngate = {{ kind = \"command\", {gate} }}\n"
        )
    }

    const BACKEND_ONLY: &str = "per_lane = { backend = [\"make\"] }, in = \"lane\"";

    #[test]
    fn check_warns_of_a_gate_with_no_command_for_a_lane_or_context() {
        const FIX: &str = "add them to per_lane or give the gate an argv";
        let implement = gate_stage("implement", "\"each\"", BACKEND_ONLY);
        let uncovered =
            format!("stage implement: its command gate has no command for lane frontend; {FIX}");
        for (stages, expected) in [
            (implement.clone(), vec![uncovered.clone()]),
            // The consuming stage is named, and where its gate came from.
            (
                implement + &gate_stage("again", "[\"frontend\"]", "like = \"implement\""),
                vec![
                    uncovered,
                    format!(
                        "stage again: its command gate has no command for lane frontend; {FIX} (the gate is stage \"implement\"'s, by like)"
                    ),
                ],
            ),
            // A lane the ticket may leave out still counts: the stage then
            // runs on its base, under the same lane's command.
            (
                gate_stage(
                    "deploy",
                    "\"lane:backend\"",
                    "per_lane = { frontend = [\"make\"] }, in = \"lane\"",
                ) + "without_lane = \"base\"\n",
                vec![format!(
                    "stage deploy: its command gate has no command for lane backend; {FIX}"
                )],
            ),
            (
                gate_stage("build", "\"root\"", "per_lane = { backend = [\"make\"] }"),
                vec![
                    "stage build: its command gate has no command for context root; give the gate an argv"
                        .to_owned(),
                ],
            ),
            // The runner counts an empty argv as no command.
            (
                gate_stage("empty", "\"each\"", "argv = []"),
                vec![format!(
                    "stage empty: its command gate has no command for lane backend, frontend; {FIX}"
                )],
            ),
        ] {
            let text = gated(&stages);
            assert!(Pipeline::parse(&text).is_ok(), "{stages}");
            assert_eq!(
                check(&text),
                Report {
                    errors: Vec::new(),
                    warnings: expected,
                },
                "{stages}"
            );
        }
    }

    #[test]
    fn counts_parses_on_any_stage_and_warns_only_when_every_stage_is_outside() {
        let marked = |value: &str| {
            gated(&gate_stage("deploy", "\"each\"", "argv = [\"make\"]"))
                .replace("[[stages]]\n", &format!("[[stages]]\ncounts = {value}\n"))
        };
        let p = Pipeline::parse(&marked("false")).unwrap();
        assert!(p.stages.iter().all(|s| !s.counts_slot()));
        assert_eq!(
            check(&marked("false")).warnings,
            ["every stage sets counts = false, so slots limits nothing"]
        );
        // A written default is kept, so it is not called unknown.
        let p = Pipeline::parse(&marked("true")).unwrap();
        assert!(p.stages.iter().all(Stage::counts_slot));
        assert_eq!(check(&marked("true")).warnings, Vec::<String>::new());
        // One stage inside the limit is enough.
        let one = marked("false").replacen("counts = false\n", "", 1);
        assert_eq!(p.stages.len(), 1 + one.matches("counts = false").count());
        assert_eq!(check(&one).warnings, Vec::<String>::new());
    }

    #[test]
    fn check_is_quiet_when_every_lane_a_stage_runs_in_has_a_command() {
        // `per_lane` covers one lane and `argv` the rest, and a `like`
        // stage takes both from its source.
        let mixed = gate_stage(
            "implement",
            "\"each\"",
            &format!("argv = [\"make\", \"all\"], {BACKEND_ONLY}"),
        ) + &gate_stage("again", "\"each\"", "like = \"implement\"");
        // A source with no command for a lane its `like` stage never runs in.
        let narrow = gate_stage("implement", "\"lane:backend\"", BACKEND_ONLY)
            + &gate_stage("again", "[\"backend\"]", "like = \"implement\"");
        for stages in [mixed, narrow] {
            assert_eq!(check(&gated(&stages)), Report::default(), "{stages}");
        }
    }

    /// The back half of a multi-repository pipeline that deploys: a
    /// deploy in the backend lane, a tester with two served lanes, and a
    /// confirmation, all holding `my-dev`.
    const DEPLOYING_BACK_HALF: &str = r#"
version = 1

[project]
name = "Orchard"
repo = "git@github.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "github"
repo = "example-org/orchard-workspace"
label = "dispatch"

[[lanes]]
name = "backend"
path = "orchard-backend"
repo = "git@example.invalid:example/backend.git"
base = "main"

[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@example.invalid:example/frontend.git"
base = "dev"
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }

[[lanes]]
name = "admin"
path = "orchard-admin"
repo = "git@example.invalid:example/admin.git"
base = "master"
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }

[[resources]]
name = "my-dev"
count = 1

[operators.implementer]
kind = "claude"

[operators.tester]
kind = "claude"

[[stages]]
name = "implement"
operator = "implementer"
context = "each"
prompt = "Implement the {lane} part on {branch}."

[[stages]]
name = "inspect"
context = "each"
gate = { kind = "human", decision = "inspect" }

[[stages]]
name = "deploy"
context = "lane:backend"
needs = ["my-dev"]
gate = { kind = "command", in = "lane:backend", argv = ["sh", "-c", "uv run --frozen inv link-env --env-name my-dev && aws-vault exec -n orchard-dev -- uv run inv deploy -f"] }

[[stages]]
name = "try"
operator = "tester"
context = "joined"
needs = ["my-dev"]
services = ["frontend", "admin"]
before = { frontend = ["npm", "run", "link-env"], admin = ["npm", "run", "link-env"] }
writes = ["notes"]
prompt = "my-dev is running backend commit {inputs.deploy.commit}. The frontend: {services.frontend}. The admin frontend: {services.admin}. Report to {notes}."

[[stages]]
name = "tried"
needs = ["my-dev"]
gate = { kind = "human", decision = "tried", confirm = true }

[[stages]]
name = "pr"
operator = "implementer"
context = "each"
prompt = "Push {branch}."

[policy]
slots = 2
ports = [3100, 3199]
"#;

    #[test]
    fn a_deploying_back_half_parses_deploy_try_and_tried() {
        let p = Pipeline::parse(DEPLOYING_BACK_HALF).unwrap();
        assert_eq!(p.hold_runs("my-dev"), [(2, 4)]);
        assert_eq!(p.services_until(3), 4);
        assert_eq!(p.services_until(5), 5, "a stage holding nothing");
        assert_eq!(p.stages[2].kind(), StageKind::GateOnly);
        assert_eq!(p.stages[2].context, Context::Lane("backend".into()));
        assert_eq!(p.stages[3].services, ["frontend", "admin"]);
        assert!(
            p.hold_runs("backend").is_empty(),
            "a lane is not a resource"
        );
    }

    /// `text` with `implement` holding `my-dev` too.
    fn with_implement_needing(text: &str) -> String {
        text.replace(
            "prompt = \"Implement the {lane} part on {branch}.\"\n",
            "needs = [\"my-dev\"]\nprompt = \"Implement the {lane} part on {branch}.\"\n",
        )
    }

    #[test]
    fn needs_may_name_a_resource_in_two_runs() {
        let text = with_implement_needing(DEPLOYING_BACK_HALF);
        assert_ne!(text, DEPLOYING_BACK_HALF);
        let p = Pipeline::parse(&text).unwrap();
        p.validate_for_take().unwrap();
        assert_eq!(p.hold_runs("my-dev"), [(0, 0), (2, 4)]);
        assert_eq!(p.hold_run_at("my-dev", 0), Some((0, 0)));
        assert_eq!(p.hold_run_at("my-dev", 1), None);
        assert_eq!(p.hold_run_at("my-dev", 3), Some((2, 4)));
        assert_eq!(p.needs_range(0), Some((0, 0)));
        assert_eq!(p.needs_range(1), None);
        assert_eq!(p.needs_range(3), Some((2, 4)));
        assert_eq!(p.services_until(0), 0);
        assert_eq!(p.services_until(3), 4);
    }

    #[test]
    fn the_orchard_example_holds_my_dev_in_two_runs_around_its_code_review() {
        let doc = include_str!("../../docs/dispatch.md");
        let start = doc
            .find("```toml\nversion = 1\n\n[project]\nname = \"Orchard\"")
            .unwrap();
        let body = &doc[start + "```toml\n".len()..];
        let p = Pipeline::parse(&body[..body.find("```").unwrap()]).unwrap();
        p.validate_for_take().unwrap();
        let at = |name: &str| p.stages.iter().position(|s| s.name == name).unwrap();
        assert_eq!(
            p.hold_runs("my-dev"),
            [
                (at("implement"), at("implement")),
                (at("deploy"), at("tried"))
            ]
        );
        assert_eq!(p.stages[at("review-code")].kind(), StageKind::Review);
    }

    /// `fragment` merged into `base`: tables key by key, and arrays of
    /// tables (`lanes`, `stages`, `resources`) by `name`, a match
    /// replaced and anything else appended.
    fn merge_fragment(base: &mut toml::Table, fragment: toml::Table) {
        for (key, value) in fragment {
            match (base.get_mut(&key), value) {
                (Some(toml::Value::Table(into)), toml::Value::Table(from)) => {
                    merge_fragment(into, from);
                }
                (Some(toml::Value::Array(into)), toml::Value::Array(from))
                    if from.iter().all(toml::Value::is_table) =>
                {
                    for entry in from {
                        let name = entry.get("name").cloned();
                        match into
                            .iter_mut()
                            .find(|e| name.is_some() && e.get("name") == name.as_ref())
                        {
                            Some(slot) => *slot = entry,
                            None => into.push(entry),
                        }
                    }
                }
                (_, value) => {
                    base.insert(key, value);
                }
            }
        }
    }

    #[test]
    fn every_block_in_the_pipeline_guide_is_a_pipeline_the_parser_knows() {
        let doc = include_str!("../../docs/dispatch-pipeline-guide.md");
        let mut whole: Option<toml::Table> = None;
        let mut checked = 0;
        let mut lines = doc.lines().enumerate();
        while let Some((at, line)) = lines.next() {
            let Some(info) = line.strip_prefix("```") else {
                continue;
            };
            let mut body = String::new();
            for (_, l) in lines.by_ref() {
                if l.starts_with("```") {
                    break;
                }
                body.push_str(l);
                body.push('\n');
            }
            // A recased or padded fence would otherwise drop out of the check
            // silently; the `other` arm below refuses it, and the exact count
            // at the end catches a misspelled one.
            if !info.to_ascii_lowercase().contains("toml") {
                continue;
            }
            let block = at + 1;
            let table: toml::Table = toml::from_str(&body)
                .unwrap_or_else(|e| panic!("block at line {block} is not TOML: {e}"));
            let source = match info {
                "toml" => {
                    assert!(
                        body.starts_with("version = 1\n"),
                        "block at line {block}: a whole file starts with version = 1"
                    );
                    whole = Some(table.clone());
                    table
                }
                "toml fragment" => {
                    let mut merged = whole.clone().unwrap_or_else(|| {
                        panic!("fragment at line {block} has no whole file above it")
                    });
                    merge_fragment(&mut merged, table);
                    merged
                }
                other => {
                    panic!("block at line {block}: ```{other} is neither toml nor toml fragment")
                }
            };
            let text = toml::to_string(&source).unwrap();
            let p =
                Pipeline::parse(&text).unwrap_or_else(|e| panic!("block at line {block}: {e:#}"));
            p.validate_for_take()
                .unwrap_or_else(|e| panic!("block at line {block}: {e:#}"));
            let parsed = toml::Table::try_from(&p).unwrap();
            let unknown = unknown_keys(&source, &parsed);
            assert!(
                unknown.is_empty(),
                "block at line {block}: {unknown:?} are not keys the parser keeps"
            );
            checked += 1;
        }
        assert_eq!(checked, 19, "toml blocks in the guide");
    }

    #[test]
    fn after_commands_parse_round_trip_and_refuse_an_empty_argv() {
        let text = format!(
            "{SWITCHBOARD}\n[after]\npark = [\"./park.sh\"]\nclose = [\"./close.sh\", \"-v\"]\n"
        );
        let p = Pipeline::parse(&text).unwrap();
        assert_eq!(p.after.park, Some(vec!["./park.sh".to_owned()]));
        assert_eq!(
            p.after.close,
            Some(vec!["./close.sh".to_owned(), "-v".to_owned()])
        );
        let source: toml::Table = toml::from_str(&text).unwrap();
        let parsed = toml::Table::try_from(&p).unwrap();
        assert_eq!(unknown_keys(&source, &parsed), Vec::<String>::new());
        assert_eq!(Pipeline::parse(&toml::to_string(&p).unwrap()).unwrap(), p);
        // Absent, nothing is written, so the copy hashes as before.
        let plain = Pipeline::parse(SWITCHBOARD).unwrap();
        assert!(plain.after.is_empty());
        assert!(!toml::to_string(&plain).unwrap().contains("[after]"));
        let err = Pipeline::parse(&format!("{SWITCHBOARD}\n[after]\nclose = []\n")).unwrap_err();
        assert!(
            format!("{err:#}").contains("after.close is an empty argv"),
            "{err:#}"
        );
    }

    /// The repository's own pipeline file is installed by copying it into
    /// Dispatch's data directory, so it is held to the same bar as the
    /// guide's blocks: it parses, validates for a take, and every key in
    /// it is one the parser keeps.
    #[test]
    fn the_repositorys_own_pipeline_file_is_a_pipeline_the_parser_knows() {
        let text = include_str!("../../pipelines/Switchboard.toml");
        let source: toml::Table = toml::from_str(text).unwrap();
        let p =
            Pipeline::parse(text).unwrap_or_else(|e| panic!("pipelines/Switchboard.toml: {e:#}"));
        p.validate_for_take()
            .unwrap_or_else(|e| panic!("pipelines/Switchboard.toml: {e:#}"));
        let parsed = toml::Table::try_from(&p).unwrap();
        assert_eq!(unknown_keys(&source, &parsed), Vec::<String>::new());
        let names: Vec<&str> = p.stages.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "investigate",
                "lanes",
                "decisions",
                "facts",
                "plan",
                "review",
                "implement",
                "review-code",
                "try",
                "pr",
                "ready",
                "merge"
            ]
        );
        for name in ["implement", "review-code", "try"] {
            let stage = p.stages.iter().find(|s| s.name == name).unwrap();
            assert_eq!(stage.evidence_dir(), Some("evidence"), "{name}");
        }
    }

    /// The example under `pipelines/examples/` is copied to other machines
    /// the same way, so it is held to the same bar.
    #[test]
    fn the_orchard_example_is_a_pipeline_the_parser_knows() {
        let text = include_str!("../../pipelines/examples/Orchard.toml");
        let source: toml::Table = toml::from_str(text).unwrap();
        let p = Pipeline::parse(text)
            .unwrap_or_else(|e| panic!("pipelines/examples/Orchard.toml: {e:#}"));
        p.validate_for_take()
            .unwrap_or_else(|e| panic!("pipelines/examples/Orchard.toml: {e:#}"));
        let parsed = toml::Table::try_from(&p).unwrap();
        assert_eq!(unknown_keys(&source, &parsed), Vec::<String>::new());
        let names: Vec<&str> = p.stages.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "investigate",
                "decisions",
                "lanes",
                "facts",
                "plan",
                "review",
                "implement",
                "review-code",
                "deploy-check",
                "inspect",
                "deploy",
                "try",
                "tried",
                "pr",
                "ready",
                "merge"
            ]
        );
    }

    /// The pull-request companion of that example: someone else's pull
    /// requests, read, tried on the stack and signed off.
    #[test]
    fn the_orchard_pull_request_example_is_a_pipeline_the_parser_knows() {
        let text = include_str!("../../pipelines/examples/Orchard.pr.toml");
        let source: toml::Table = toml::from_str(text).unwrap();
        let p = Pipeline::parse(text)
            .unwrap_or_else(|e| panic!("pipelines/examples/Orchard.pr.toml: {e:#}"));
        p.validate_for_take()
            .unwrap_or_else(|e| panic!("pipelines/examples/Orchard.pr.toml: {e:#}"));
        assert_eq!(p.source, Source::PullRequest);
        let parsed = toml::Table::try_from(&p).unwrap();
        assert_eq!(unknown_keys(&source, &parsed), Vec::<String>::new());
        let names: Vec<&str> = p.stages.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "investigate",
                "review-code",
                "deploy-check",
                "inspect",
                "deploy",
                "try",
                "tried",
                "ready",
                "merge"
            ]
        );
    }

    /// The held-build companion: an agent stage held open for the owner
    /// on the deployed stack, then code review and a pull request.
    #[test]
    fn the_orchard_held_example_is_a_pipeline_the_parser_knows() {
        let text = include_str!("../../pipelines/examples/Orchard.held.toml");
        let source: toml::Table = toml::from_str(text).unwrap();
        let p = Pipeline::parse(text)
            .unwrap_or_else(|e| panic!("pipelines/examples/Orchard.held.toml: {e:#}"));
        p.validate_for_take()
            .unwrap_or_else(|e| panic!("pipelines/examples/Orchard.held.toml: {e:#}"));
        let parsed = toml::Table::try_from(&p).unwrap();
        assert_eq!(unknown_keys(&source, &parsed), Vec::<String>::new());
        let names: Vec<&str> = p.stages.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "investigate",
                "lanes",
                "deploy",
                "build",
                "review-code",
                "pr",
                "ready",
                "merge"
            ]
        );
        let held: Vec<&str> = p
            .stages
            .iter()
            .filter(|s| s.held())
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(held, ["build"]);
    }

    fn back_half_refused(from: &str, to: &str, expected: &str) {
        let text = DEPLOYING_BACK_HALF.replace(from, to);
        assert_ne!(text, DEPLOYING_BACK_HALF, "{from}");
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(err.contains(expected), "{from}: {err}");
    }

    /// The back half with a gate-only `try-setup` before `try` that
    /// writes a secret and a plain artifact.
    fn secret_half() -> String {
        DEPLOYING_BACK_HALF.replace(
            "[[stages]]\nname = \"try\"\n",
            "[[stages]]\nname = \"try-setup\"\ncontext = \"lane:backend\"\nneeds = [\"my-dev\"]\nwrites = [{ name = \"personas\", secret = true }, \"seed\"]\ngate = { kind = \"command\", in = \"lane:backend\", argv = [\"make\", \"personas\"] }\n\n[[stages]]\nname = \"try\"\n",
        )
    }

    fn secret_half_refused(from: &str, to: &str, expected: &str) {
        let base = secret_half();
        let text = base.replace(from, to);
        assert_ne!(text, base, "{from}");
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(err.contains(expected), "{from}: {err}");
    }

    #[test]
    fn writes_take_a_name_or_a_table_and_a_plain_one_writes_back_as_a_name() {
        #[derive(Serialize, Deserialize)]
        struct Writes {
            writes: Vec<Write>,
        }
        let p = Pipeline::parse(&secret_half()).unwrap();
        let setup = &p.stages[3];
        assert_eq!(setup.name, "try-setup");
        assert_eq!(
            setup.writes,
            [
                Write {
                    name: "personas".into(),
                    secret: true,
                    dir: false
                },
                Write::named("seed")
            ]
        );
        assert_eq!(setup.secret_writes().collect::<Vec<_>>(), ["personas"]);
        assert_eq!(p.needs_range(3), Some((2, 5)));
        assert_eq!(p.needs_range(6), None);
        let two = Pipeline::parse(&with_implement_needing(&secret_half())).unwrap();
        assert_eq!(
            two.needs_range(0),
            Some((0, 0)),
            "the first run ends at implement"
        );
        assert_eq!(two.needs_range(3), Some((2, 5)));
        assert_eq!(
            serde_json::to_value(&setup.writes).unwrap(),
            serde_json::json!([{ "name": "personas", "secret": true }, "seed"])
        );
        let back = toml::to_string(&Writes {
            writes: setup.writes.clone(),
        })
        .unwrap();
        assert!(back.contains("\"seed\""), "{back}");
        assert_eq!(
            toml::from_str::<Writes>(&back).unwrap().writes,
            setup.writes
        );
        assert_eq!(env_key("try-setup.personas"), "TRY_SETUP_PERSONAS");
    }

    #[test]
    fn writes_and_secrets_are_refused_where_nothing_could_write_or_forget_them() {
        let gate =
            "gate = { kind = \"command\", in = \"lane:backend\", argv = [\"make\", \"personas\"] }";
        secret_half_refused(
            gate,
            "gate = { kind = \"human\", decision = \"setup\" }",
            "writes only with a command gate",
        );
        secret_half_refused(
            gate,
            "gate = { kind = \"command\", in = \"lane:backend\", like = \"deploy\" }",
            "writes only with a command gate",
        );
        secret_half_refused("\"seed\"]", "\"checks\"]", "its command's own log");
        secret_half_refused(
            "context = \"lane:backend\"\nneeds = [\"my-dev\"]\nwrites = [{",
            "context = \"each\"\nneeds = [\"my-dev\"]\nwrites = [{",
            "writes only in one context",
        );
        secret_half_refused("\"seed\"]", "\"commit\"]", "inputs.try-setup.commit");
        secret_half_refused("\"seed\"]", "\"Personas\"]", "the same variable name");
        secret_half_refused(
            "writes = [\"notes\"]",
            "writes = [{ name = \"token\", secret = true }]",
            "written by a gate-only command",
        );
        secret_half_refused(
            "{ name = \"personas\", secret = true }",
            "{ name = \"summary\", secret = true }",
            "read by Dispatch",
        );
        secret_half_refused(
            "needs = [\"my-dev\"]\nwrites = [{",
            "needs = [\"backend\"]\nwrites = [{",
            "needs a [[resources]] entry",
        );
    }

    /// The back half with `try` keeping an evidence directory.
    fn evidence_half() -> String {
        DEPLOYING_BACK_HALF.replace(
            "writes = [\"notes\"]",
            "writes = [\"notes\", { name = \"evidence\", dir = true }]",
        )
    }

    fn evidence_half_refused(from: &str, to: &str, expected: &str) {
        let base = evidence_half();
        let text = base.replace(from, to);
        assert_ne!(text, base, "{from}");
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(err.contains(expected), "{from}: {err}");
    }

    #[test]
    fn an_evidence_directory_is_a_table_and_not_a_file_artifact() {
        #[derive(Serialize, Deserialize)]
        struct Writes {
            writes: Vec<Write>,
        }
        let p = Pipeline::parse(&evidence_half()).unwrap();
        let try_ = &p.stages[3];
        assert_eq!(try_.name, "try");
        assert_eq!(try_.evidence_dir(), Some("evidence"));
        assert_eq!(try_.write_names().collect::<Vec<_>>(), ["notes"]);
        assert_eq!(
            serde_json::to_value(&try_.writes).unwrap(),
            serde_json::json!(["notes", { "name": "evidence", "dir": true }])
        );
        let back = toml::to_string(&Writes {
            writes: try_.writes.clone(),
        })
        .unwrap();
        assert_eq!(toml::from_str::<Writes>(&back).unwrap().writes, try_.writes);
        assert_eq!(p.stages[0].evidence_dir(), None);
    }

    #[test]
    fn an_evidence_directory_is_refused_where_it_could_not_be_kept() {
        let ev = "{ name = \"evidence\", dir = true }";
        evidence_half_refused(
            "\"notes\", {",
            "\"evidence\", {",
            "writes \"evidence\" twice",
        );
        evidence_half_refused(
            ev,
            "{ name = \"evidence\", dir = true, secret = true }",
            "nothing to hold",
        );
        evidence_half_refused(
            ev,
            "{ name = \"evidence\", dir = true }, { name = \"shots\", dir = true }",
            "more than one evidence directory",
        );
        evidence_half_refused(ev, "{ name = \"commit\", dir = true }", "read by Dispatch");
        evidence_half_refused(ev, "{ name = \"summary\", dir = true }", "read by Dispatch");
        evidence_half_refused(
            "\"notes\", { name = \"evidence\"",
            "\"my-notes\", { name = \"my_notes\"",
            "same variable name",
        );
        evidence_half_refused(
            "[operators.tester]\nkind = \"claude\"",
            "[operators.tester]\nkind = \"codex\"",
            "codex writes only inside its cwd",
        );
        evidence_half_refused(
            "prompt = \"Push {branch}.\"",
            "prompt = \"Push {branch} with {inputs.try.evidence}.\"",
            "evidence directory, which no other stage reads",
        );
        evidence_half_refused(
            "prompt = \"Push {branch}.\"",
            "prompt = \"Push {branch} with {inputs.evidence}.\"",
            "evidence directory, which no other stage reads",
        );
    }

    #[test]
    fn a_gate_only_command_may_keep_an_evidence_directory() {
        let text = secret_half().replace("\"seed\"]", "\"seed\", { name = \"logs\", dir = true }]");
        let p = Pipeline::parse(&text).unwrap();
        assert_eq!(p.stages[3].evidence_dir(), Some("logs"));
    }

    /// A per-lane human gate and a code review, each with `writes`.
    fn gate_and_review(gate: &str, review: &str) -> Result<Pipeline> {
        let text = include_str!("../../pipelines/Switchboard.toml");
        let edit = |text: &str, stage: &str, writes: &str| {
            let at = text.find(&format!("name = \"{stage}\"")).unwrap();
            let line = at + text[at..].find("\nwrites = ").unwrap() + 1;
            let end = line + text[line..].find('\n').unwrap();
            format!("{}{writes}{}", &text[..line], &text[end..])
        };
        Pipeline::parse(&edit(&edit(text, "try", gate), "review-code", review))
    }

    #[test]
    fn a_human_gate_and_a_code_review_keep_an_evidence_directory_and_no_file() {
        let dir = "writes = [{ name = \"evidence\", dir = true }]";
        let both = "writes = [\"notes\", { name = \"evidence\", dir = true }]";
        let p = gate_and_review(dir, dir).unwrap();
        for name in ["review-code", "try"] {
            let stage = p.stages.iter().find(|s| s.name == name).unwrap();
            assert_eq!(stage.evidence_dir(), Some("evidence"), "{name}");
            assert!(stage.runs_per_lane(), "{name}");
        }
        let refused = |gate: &str, review: &str, want: &str| {
            let e = gate_and_review(gate, review).unwrap_err().to_string();
            assert!(e.contains(want), "{e}");
        };
        refused(both, dir, "keeps an evidence directory alone");
        refused(dir, both, "except an evidence directory");
        // The `lanes` gate asks its own question, and an external gate has
        // nobody at it.
        let text = include_str!("../../pipelines/Switchboard.toml");
        for gate in [
            "gate = { kind = \"human\", decision = \"lanes\" }",
            "gate = { kind = \"external\", check = \"pr-checks\" }",
        ] {
            assert!(text.contains(gate), "{gate}");
            let e = Pipeline::parse(&text.replacen(gate, &format!("{dir}\n{gate}"), 1))
                .unwrap_err()
                .to_string();
            assert!(e.contains("keeps an evidence directory alone"), "{e}");
        }
    }

    #[test]
    fn a_secret_is_never_a_reviews_subject() {
        let mut p = Pipeline::parse(&secret_half()).unwrap();
        p.operators.insert(
            "reviewer".into(),
            toml::from_str(
                "kind = \"codex\"\n[review]\nreviewer = \"codex\"\nreview_first = \"r\"\nreview_round = \"r\"\nrespond = \"r\"\nrespond_to_user = \"r\"\nhandoff = \"h\"\nno_feedback = \"n\"\n",
            )
            .unwrap(),
        );
        let mut review: Stage = toml::from_str(
            "name = \"check-personas\"\nreview = \"reviewer\"\nsubject = \"personas\"\n",
        )
        .unwrap();
        review.context = Context::Root;
        p.stages.push(review);
        let err = p.validate().unwrap_err().to_string();
        assert!(err.contains("which is secret and never read"), "{err}");
    }

    #[test]
    fn a_gap_in_needs_is_two_runs() {
        // `try` without its hold or its services: a stage holding
        // nothing between two that do.
        let text = DEPLOYING_BACK_HALF.replace(
            "name = \"try\"\noperator = \"tester\"\ncontext = \"joined\"\nneeds = [\"my-dev\"]\nservices = [\"frontend\", \"admin\"]\nbefore = { frontend = [\"npm\", \"run\", \"link-env\"], admin = [\"npm\", \"run\", \"link-env\"] }\n",
            "name = \"try\"\noperator = \"tester\"\ncontext = \"joined\"\n",
        );
        let text = text.replace(
            "my-dev is running backend commit {inputs.deploy.commit}. The frontend: {services.frontend}. The admin frontend: {services.admin}. Report to {notes}.",
            "my-dev is running backend commit {inputs.deploy.commit}. Report to {notes}.",
        );
        let p = Pipeline::parse(&text).unwrap();
        assert_eq!(p.hold_runs("my-dev"), [(2, 2), (4, 4)]);
        assert_eq!(p.hold_run_at("my-dev", 3), None);
        assert_eq!(p.services_until(2), 2);
    }

    #[test]
    fn a_workflow_stands_only_last_in_a_needs_run_and_a_code_review_holds_nothing() {
        let mut p = Pipeline::parse(DEPLOYING_BACK_HALF).unwrap();
        p.stages[4].operator = None;
        p.stages[4].review = Some("tester".into());
        p.stages[4].subject = Some("notes".into());
        assert_eq!(p.stages[4].kind(), StageKind::Workflow);
        p.validate_needs_runs().unwrap();
        let mut p = Pipeline::parse(DEPLOYING_BACK_HALF).unwrap();
        p.stages[3].operator = None;
        p.stages[3].review = Some("tester".into());
        let err = p.validate_needs_runs().unwrap_err().to_string();
        assert!(
            err.contains("stage \"try\" is a review or workflow stage"),
            "{err}"
        );

        // An implement stage and a code review stage `inspect` hold
        // `my-dev` as one run, and `deploy` does not.
        let mut p = Pipeline::parse(DEPLOYING_BACK_HALF).unwrap();
        p.stages[0].needs = vec!["my-dev".into()];
        p.stages[1].needs = vec!["my-dev".into()];
        p.stages[1].reviewers = vec!["correctness".into()];
        p.stages[2].needs.clear();
        assert_eq!(p.stages[1].kind(), StageKind::Review);
        p.validate_needs_runs().unwrap();
        let err = p.validate_for_take().unwrap_err().to_string();
        assert!(
            err.contains("stage \"inspect\" is a code review stage and may not hold \"my-dev\""),
            "{err}"
        );

        // A code review stage last in a run: a copy may hold it, a
        // take may not.
        let mut p = Pipeline::parse(DEPLOYING_BACK_HALF).unwrap();
        p.stages[4].reviewers = vec!["correctness".into()];
        p.validate_needs_runs().unwrap();
        let err = p.validate_for_take().unwrap_err().to_string();
        assert!(
            err.contains("stage \"tried\" is a code review stage and may not hold"),
            "{err}"
        );
    }

    #[test]
    fn services_name_served_lanes_and_need_a_resource_and_ports() {
        back_half_refused(
            "services = [\"frontend\", \"admin\"]",
            "services = [\"frontend\", \"backend\"]",
            "which has no serve",
        );
        back_half_refused(
            "services = [\"frontend\", \"admin\"]",
            "services = [\"frontend\", \"frontend\"]",
            "twice",
        );
        back_half_refused(
            "before = { frontend = [\"npm\", \"run\", \"link-env\"], admin",
            "before = { backend = [\"npm\", \"run\", \"link-env\"], admin",
            "not in its services",
        );
        back_half_refused("ports = [3100, 3199]\n", "", "has no ports");
        back_half_refused("ports = [3100, 3199]", "ports = [3199, 3100]", "is empty");
        back_half_refused(
            "url = \"http://localhost:{port}\", ready = { http = \"/\", within_secs = 120 } }\n\n[[lanes]]\nname = \"admin\"",
            "url = \"http://localhost:3000\", ready = { http = \"/\", within_secs = 120 } }\n\n[[lanes]]\nname = \"admin\"",
            "serve.url must contain {port}",
        );
        back_half_refused(
            "ready = { http = \"/\", within_secs = 120 } }\n\n[[lanes]]\nname = \"admin\"",
            "ready = { http = \"health\", within_secs = 120 } }\n\n[[lanes]]\nname = \"admin\"",
            "must start with /",
        );
        back_half_refused(
            "PORT = \"{port}\" }, url = \"http://localhost:{port}\", ready = { http = \"/\", within_secs = 120 } }\n\n[[lanes]]\nname = \"admin\"",
            "PORT = \"{port}\", WHO = \"{ticket}\" }, url = \"http://localhost:{port}\", ready = { http = \"/\", within_secs = 120 } }\n\n[[lanes]]\nname = \"admin\"",
            "{ticket} is not a field; a value may name {port}, {services.<lane>} or {ports.<lane>}",
        );
        // Services live until the resource's range ends, so a stage
        // that serves must hold a resource.
        let text = DEPLOYING_BACK_HALF
            .replace(
                "context = \"lane:backend\"\nneeds = [\"my-dev\"]\n",
                "context = \"lane:backend\"\n",
            )
            .replace(
                "context = \"joined\"\nneeds = [\"my-dev\"]\n",
                "context = \"joined\"\n",
            )
            .replace(
                "name = \"tried\"\nneeds = [\"my-dev\"]\n",
                "name = \"tried\"\n",
            );
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(err.contains("needs no [[resources]] entry"), "{err}");
    }

    /// The back half with the frontend's `PORT` line, the first, and
    /// then the admin's, given `frontend` and `admin` instead.
    fn pointing(frontend: &str, admin: &str) -> String {
        let env = "PORT = \"{port}\" }";
        DEPLOYING_BACK_HALF
            .replacen(env, &format!("PORT = \"{{port}}\"{frontend} }}"), 1)
            .replacen(
                "admin.git\"\nbase = \"master\"\nserve = { argv = [\"npm\", \"start\"], env = { BROWSER = \"none\", PORT = \"{port}\" }",
                &format!(
                    "admin.git\"\nbase = \"master\"\nserve = {{ argv = [\"npm\", \"start\"], env = {{ BROWSER = \"none\", PORT = \"{{port}}\"{admin} }}"
                ),
                1,
            )
    }

    fn pointing_refused(frontend: &str, admin: &str, expected: &str) {
        let text = pointing(frontend, admin);
        assert_ne!(text, DEPLOYING_BACK_HALF, "{frontend} {admin}");
        let err = Pipeline::parse(&text).unwrap_err().to_string();
        assert!(err.contains(expected), "{frontend} {admin}: {err}");
    }

    #[test]
    fn serve_env_may_name_a_lane_served_beside_it_which_starts_first() {
        let p = Pipeline::parse(&pointing(
            ", PROXY = \"{services.admin}\", ADMIN_PORT = \"{ports.admin}\"",
            "",
        ))
        .unwrap();
        let frontend = p.lane("frontend").unwrap().serve.as_ref().unwrap();
        assert_eq!(
            frontend.refs(),
            [
                ServeRef::PortOf("admin".into()),
                ServeRef::Port,
                ServeRef::Url("admin".into()),
            ]
        );
        assert_eq!(
            frontend.named_lanes().into_iter().collect::<Vec<_>>(),
            ["admin"]
        );
        // Written frontend first, started admin first.
        let try_ = |p: &Pipeline| p.stages.iter().find(|s| s.name == "try").unwrap().clone();
        assert_eq!(p.serve_order(&try_(&p)).unwrap(), ["admin", "frontend"]);
        // With nothing named, the list order.
        let p = Pipeline::parse(DEPLOYING_BACK_HALF).unwrap();
        assert_eq!(p.serve_order(&try_(&p)).unwrap(), ["frontend", "admin"]);

        pointing_refused(
            ", PROXY = \"{services.backend}\"",
            "",
            "names \"backend\", which is not in its services",
        );
        pointing_refused(
            ", PROXY = \"{services.frontend}\"",
            "",
            "names the lane itself",
        );
        pointing_refused(
            ", PROXY = \"{services.admin}\"",
            ", PROXY = \"{ports.frontend}\"",
            "frontend, admin name each other in a cycle",
        );
        pointing_refused(
            ", PROXY = \"{foo.admin}\"",
            "",
            "{foo.admin} is not a field",
        );
        pointing_refused(", PROXY = \"{services.}\"", "", "{services.} names no lane");
        pointing_refused(
            ", PROXY = \"{services.admin\"",
            "",
            "{services.admin is not a field",
        );
        pointing_refused(
            ", ADMIN_TOKEN = \"{services.admin}\"",
            "",
            "serve.env ADMIN_TOKEN looks like a secret",
        );
    }

    /// The back half with the frontend's `serve` replaced by `serve`.
    fn frontend_serving(serve: &str) -> Result<Pipeline> {
        let single = "serve = { argv = [\"npm\", \"start\"], env = { BROWSER = \"none\", PORT = \"{port}\" }, url = \"http://localhost:{port}\", ready = { http = \"/\", within_secs = 120 } }";
        let text = DEPLOYING_BACK_HALF.replacen(single, &format!("serve = {serve}"), 1);
        assert_ne!(text, DEPLOYING_BACK_HALF);
        Pipeline::parse(&text)
    }

    const WEB: &str = "{ name = \"web\", argv = [\"npm\", \"start\"], env = { PORT = \"{port}\" }, url = \"http://localhost:{port}\", ready = { http = \"/\", within_secs = 120 } }";
    const WORKER: &str = "{ name = \"worker\", argv = [\"npm\", \"run\", \"worker\"] }";

    #[test]
    fn a_serve_list_parses_in_order_and_round_trips() {
        let p = frontend_serving(&format!("[{WEB}, {WORKER}]")).unwrap();
        let serve = p.lane("frontend").unwrap().serve.clone().unwrap();
        assert!(matches!(serve, ServeSpec::Many(_)));
        let processes = serve.processes();
        let names: Vec<_> = processes.iter().map(|x| x.name.as_deref()).collect();
        assert_eq!(names, [Some("web"), Some("worker")]);
        assert!(processes[0].wants_port() && !processes[1].wants_port());
        assert_eq!(processes[1].url, None);
        assert_eq!(processes[1].ready, None);
        let value = toml::Value::try_from(&serve).unwrap();
        assert!(value.is_array(), "{value:?}");
        assert_eq!(ServeSpec::deserialize(value).unwrap(), serve);

        // The single table is still one process with no name.
        let admin = p.lane("admin").unwrap().serve.clone().unwrap();
        assert!(matches!(admin, ServeSpec::One(_)));
        let one = admin.processes();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].name, None);
        assert_eq!(one[0].url.as_deref(), Some("http://localhost:{port}"));
        assert!(one[0].ready.is_some());
        let value = toml::Value::try_from(&admin).unwrap();
        assert!(value.is_table(), "{value:?}");
        assert_eq!(ServeSpec::deserialize(value).unwrap(), admin);
    }

    #[test]
    fn a_serve_list_refuses_what_it_cannot_run_naming_the_process() {
        let refused = |serve: String, expected: &str| {
            let err = format!("{:#}", frontend_serving(&serve).unwrap_err());
            assert!(err.contains(expected), "{serve}: {err}");
        };
        // A process of a list may name another lane; the lane starts
        // after it, and a field it does not know is refused by process.
        let p = frontend_serving(&format!(
            "[{WEB}, {}]",
            WORKER.replace(" }", ", env = { API = \"{services.admin}\" } }")
        ))
        .unwrap();
        let try_ = p.stages.iter().find(|s| s.name == "try").unwrap();
        assert_eq!(p.serve_order(try_).unwrap(), ["admin", "frontend"]);
        refused(
            format!(
                "[{WEB}, {}]",
                WORKER.replace(" }", ", env = { API = \"{who}\" } }")
            ),
            "lane frontend: serve[worker].env API: {who} is not a field",
        );
        refused("[]".into(), "lane frontend: serve is an empty list");
        refused(
            format!("[{WEB}, {WORKER}, {WORKER}]"),
            "serve names process \"worker\" twice",
        );
        refused(
            format!("[{WEB}, {}]", WORKER.replace("\"worker\"", "\"\"")),
            "serve process 2 has no name",
        );
        refused(
            format!("[{}, {WORKER}]", WEB.replace("name = \"web\", ", "")),
            "serve process 1 has no name",
        );
        refused(
            format!("[{WEB}, {}]", WORKER.replace("\"worker\"", "\"../x\"")),
            "serve process \"../x\" must use only",
        );
        refused(
            format!("[{WEB}, {}]", WORKER.replace("\"worker\"", "\"a/b\"")),
            "serve process \"a/b\" must use only",
        );
        refused(
            format!("[{WORKER}, {WEB}]"),
            "lane frontend: serve[worker] needs a url",
        );
        refused(
            format!(
                "[{WEB}, {}]",
                WORKER.replace(" }", ", ready = { http = \"/\", within_secs = 5 } }")
            ),
            "lane frontend: serve[worker].ready needs a url",
        );
        refused(
            format!(
                "[{}, {WORKER}]",
                WEB.replace("localhost:{port}", "localhost:3000")
            ),
            "lane frontend: serve[web].url must contain {port}",
        );
        refused(
            format!(
                "[{WEB}, {}]",
                WORKER.replace(" }", ", env = { API_TOKEN = \"x\" } }")
            ),
            "lane frontend: serve[worker].env API_TOKEN looks like a secret",
        );
        refused(
            format!(
                "[{WEB}, {}]",
                WORKER.replace("[\"npm\", \"run\", \"worker\"]", "[]")
            ),
            "lane frontend: serve[worker].argv is empty",
        );
        // A missing field is named, not "did not match any variant".
        refused(
            format!(
                "[{WEB}, {}]",
                WORKER.replace(", argv = [\"npm\", \"run\", \"worker\"]", "")
            ),
            "missing field `argv`",
        );
        refused(
            "{ url = \"http://localhost:{port}\", ready = { http = \"/\", within_secs = 120 } }"
                .into(),
            "missing field `argv`",
        );
    }

    #[test]
    fn serve_env_refuses_a_secret_looking_key() {
        for key in [
            "API_TOKEN",
            "client_secret",
            "DB_PASSWORD",
            "AWS_KEY",
            "Credentials",
        ] {
            back_half_refused(
                "BROWSER = \"none\", PORT = \"{port}\" }, url = \"http://localhost:{port}\", ready = { http = \"/\", within_secs = 120 } }\n\n[[lanes]]\nname = \"admin\"",
                &format!(
                    "BROWSER = \"none\", {key} = \"x\", PORT = \"{{port}}\" }}, url = \"http://localhost:{{port}}\", ready = {{ http = \"/\", within_secs = 120 }} }}\n\n[[lanes]]\nname = \"admin\""
                ),
                &format!("serve.env {key} looks like a secret"),
            );
        }
    }

    #[test]
    fn parse_leaves_port_and_json_braces_in_serve_argv_untouched() {
        let text = DEPLOYING_BACK_HALF.replace(
            r#"argv = ["npm", "start"]"#,
            r#"argv = ["vite", "--port", "{port}", "--define", "{\"a\":1}"]"#,
        );
        assert_ne!(text, DEPLOYING_BACK_HALF);
        let p = Pipeline::parse(&text).unwrap();
        let serve = p.lanes.iter().find_map(|l| l.serve.as_ref()).unwrap();
        assert_eq!(
            serve.processes()[0].argv,
            ["vite", "--port", "{port}", "--define", r#"{"a":1}"#]
        );
    }

    #[test]
    fn a_gate_only_command_runs_in_its_context() {
        back_half_refused(
            "name = \"deploy\"\ncontext = \"lane:backend\"",
            "name = \"deploy\"\ncontext = \"joined\"",
            "needs context = \"lane:backend\"",
        );
    }

    /// Two lanes, `A` and `B`, with `project` as the `[project]`'s
    /// place line, `lanes` after them, and `stages`, parsed.
    fn fallback(project: &str, lanes: &str, stages: &str) -> Result<Pipeline> {
        Pipeline::parse(&format!(
            r#"
version = 1

[project]
name = "P"
{project}
space = "Dispatch · P"

[source]
kind = "manual"

[[lanes]]
name = "A"
path = "a"

[[lanes]]
name = "B"
path = "b"
{lanes}
[operators.agent]
kind = "claude"
{stages}"#
        ))
    }

    const CLONED: &str = "repo = \"git@example.com:o/p.git\"";

    const DEPLOY_A: &str = r#"
[[stages]]
name = "deploy"
context = "lane:A"
gate = { kind = "command", in = "lane:A", argv = ["true"] }
without_lane = "base"
"#;

    #[test]
    fn without_lane_base_parses_on_a_lanes_deploy() {
        let p = fallback(CLONED, "", DEPLOY_A).unwrap();
        assert_eq!(p.stages[0].without_lane, Some(WithoutLane::Base));
        assert_eq!(p.stages[0].fallback_lane(), Some("A"));
        let plain = fallback(
            CLONED,
            "",
            &DEPLOY_A.replace("without_lane = \"base\"\n", ""),
        )
        .unwrap();
        assert_eq!(plain.stages[0].fallback_lane(), None);
    }

    #[test]
    fn without_lane_is_refused_where_no_base_tree_can_run_it() {
        let refused = |project: &str, lanes: &str, stages: &str, expected: &str| {
            let err = fallback(project, lanes, stages).unwrap_err().to_string();
            assert!(err.contains("stage \"deploy\""), "{err}");
            assert!(err.contains(expected), "{err}");
        };
        for context in ["\"root\"", "\"each\"", "\"joined\"", "[\"A\", \"B\"]"] {
            let stages = DEPLOY_A
                .replace("context = \"lane:A\"", &format!("context = {context}"))
                .replace("in = \"lane:A\"", "in = \"lane\"");
            refused(CLONED, "", &stages, "without_lane needs context");
        }
        let agent = DEPLOY_A.replace(
            "gate = { kind = \"command\", in = \"lane:A\", argv = [\"true\"] }",
            "operator = \"agent\"\nprompt = \"Go.\"",
        );
        refused(CLONED, "", &agent, "gate-only command stage");
        let other = DEPLOY_A.replace("in = \"lane:A\"", "in = \"root\"");
        refused(CLONED, "", &other, "a gate in lane or lane:A");
        refused("root = \"/src/p\"", "", DEPLOY_A, "needs [project] repo");
        let named = "\n[[lanes]]\nname = \"A@base\"\npath = \"c\"\n";
        refused(CLONED, named, DEPLOY_A, "\"A@base\", which is also a lane");
        // The same lane name without the key is nobody's business.
        let plain = DEPLOY_A.replace("without_lane = \"base\"\n", "");
        fallback(CLONED, named, &plain).unwrap();
    }

    #[test]
    fn contiguity_is_checked_for_resources_not_lanes() {
        // A lane named in `needs` (the in-place hold, not built) parses
        // wherever it sits, gaps and all; it parks at run time.
        let text = DEPLOYING_BACK_HALF
            .replace(
                "name = \"implement\"\noperator = \"implementer\"\n",
                "name = \"implement\"\noperator = \"implementer\"\nneeds = [\"backend\"]\n",
            )
            .replace(
                "name = \"tried\"\nneeds = [\"my-dev\"]\n",
                "name = \"tried\"\nneeds = [\"my-dev\", \"backend\"]\n",
            );
        let p = Pipeline::parse(&text).unwrap();
        assert!(p.hold_runs("backend").is_empty());
    }

    /// The Switchboard pipeline with `extra` appended, parsed.
    fn with(extra: &str) -> Result<Pipeline> {
        Pipeline::parse(&format!("{SWITCHBOARD}\n{extra}"))
    }

    fn refused(extra: &str, expected: &[&str]) {
        let err = with(extra).unwrap_err().to_string();
        for e in expected {
            assert!(err.contains(e), "{extra}: {err}");
        }
    }

    /// The Switchboard pipeline with `extra` appended, parsed and checked
    /// as a take checks it.
    fn with_take(extra: &str) -> Result<Pipeline> {
        let p = with(extra)?;
        p.validate_for_take()?;
        Ok(p)
    }

    /// `extra` passes `parse` and a take refuses it with every
    /// fragment in `expected`.
    fn refused_at_take(extra: &str, expected: &[&str]) {
        let err = with_take(extra).unwrap_err().to_string();
        for e in expected {
            assert!(err.contains(e), "{extra}: {err}");
        }
    }

    /// A joined agent stage `test` whose prompt is `prompt`.
    fn joined(prompt: &str) -> String {
        format!(
            "[[stages]]\nname = \"test\"\noperator = \"implementer\"\ncontext = \"joined\"\nprompt = \"{prompt}\"\n"
        )
    }

    #[test]
    fn a_joined_stage_naming_a_per_lane_file_is_refused() {
        refused(
            &joined("Read {inputs.implement.notes}."),
            &[
                "stage \"test\" (joined) names {inputs.implement.notes}",
                "implement writes notes once per lane",
            ],
        );
        // Lane `repo`'s agents read their own lane's file.
        let lane = joined("Read {inputs.implement.notes}.").replace("joined", "lane:repo");
        with(&lane).unwrap();
        // `investigate` writes notes once, in the root, so the bare form
        // has a file to take.
        with(&joined("Read {inputs.notes}.")).unwrap();
    }

    /// A human gate with no question of its own.
    const PLAIN_GATE: &str =
        "[[stages]]\nname = \"again\"\ngate = { kind = \"human\", decision = \"again\" }\n";

    /// A root human gate `ask` deciding `decision`, with `question`.
    fn asking(decision: &str, question: &str) -> String {
        format!(
            "[[stages]]\nname = \"ask\"\ngate = {{ kind = \"human\", decision = \"{decision}\", question = \"{question}\" }}\n"
        )
    }

    #[test]
    fn a_human_gate_takes_its_own_question_or_none() {
        let p = with(&asking("lead", "Read {inputs.notes}.")).unwrap();
        let ask = p.stages.last().unwrap();
        assert!(matches!(
            &ask.gate,
            Some(Gate::Human { decision, confirm: false, question: Some(q) })
                if decision == "lead" && q == "Read {inputs.notes}."
        ));
        let p = with(PLAIN_GATE).unwrap();
        assert!(matches!(
            &p.stages.last().unwrap().gate,
            Some(Gate::Human { question: None, .. })
        ));
    }

    /// An agent stage `build` run by `operator`, writing `writes`, with
    /// the human gate `gate` (the inside of its table).
    fn held_stage(operator: &str, writes: &str, gate: &str) -> String {
        format!(
            "[[stages]]\nname = \"build\"\noperator = \"{operator}\"\ncontext = \"each\"\nwrites = {writes}\nprompt = \"Build on {{branch}}; keep {{notes}}.\"\ngate = {{ kind = \"human\", decision = \"built\"{gate} }}\n"
        )
    }

    #[test]
    fn an_agent_stage_with_a_human_gate_is_held_and_takes_a_question() {
        let p = with(&held_stage(
            "implementer",
            "[\"notes\"]",
            ", question = \"Built?\"",
        ))
        .unwrap();
        let build = p.stages.last().unwrap();
        assert_eq!(build.kind(), StageKind::Agent);
        assert!(build.held());
        assert_eq!(build.running_note(), Some("notes"));
        assert!(matches!(
            &build.gate,
            Some(Gate::Human { question: Some(q), .. }) if q == "Built?"
        ));
        // The running note is the first file, never an evidence directory.
        let p = with(&held_stage(
            "implementer",
            "[{ name = \"shots\", dir = true }, \"notes\"]",
            "",
        ))
        .unwrap();
        assert_eq!(p.stages.last().unwrap().running_note(), Some("notes"));
    }

    #[test]
    fn a_gate_only_human_gate_is_the_ordinary_look_not_a_hold() {
        let p = with(PLAIN_GATE).unwrap();
        let again = p.stages.last().unwrap();
        assert_eq!(again.kind(), StageKind::GateOnly);
        assert!(!again.held());
        assert!(!p.stages.iter().any(Stage::held));
    }

    #[test]
    fn a_held_stage_with_confirm_is_refused() {
        refused(
            &held_stage("implementer", "[\"notes\"]", ", confirm = true"),
            &["stage \"build\"", "remove confirm"],
        );
    }

    #[test]
    fn a_human_gate_on_a_workflow_stage_is_refused() {
        refused(
            "[[stages]]\nname = \"look\"\nreview = \"reviewer\"\ncontext = \"each\"\nsubject = \"plan\"\ngate = { kind = \"human\", decision = \"look\" }\n",
            &["stage \"look\"", "workflow stage cannot carry a human gate"],
        );
    }

    #[test]
    fn a_held_stage_run_by_codex_is_refused() {
        let file = SWITCHBOARD.replace(
            "[operators.implementer]\n",
            "[operators.coder]\nkind = \"codex\"\n\n[operators.implementer]\n",
        );
        let stage = held_stage("coder", "[\"notes\"]", "");
        let err = Pipeline::parse(&format!("{file}\n{stage}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("stage \"build\""), "{err}");
        assert!(err.contains("needs a Claude Code operator"), "{err}");
    }

    #[test]
    fn a_held_stage_with_no_running_note_is_refused() {
        refused(
            &held_stage("implementer", "[]", ""),
            &["stage \"build\"", "running note"],
        );
        refused(
            &held_stage("implementer", "[{ name = \"shots\", dir = true }]", ""),
            &["stage \"build\"", "running note"],
        );
    }

    /// The Switchboard pipeline with its dials set to `decisions` and a
    /// root human gate `sign` deciding `decision` appended.
    fn dialled(decisions: &str, decision: &str) -> Pipeline {
        let dials = "decisions = { lanes = \"auto\", finalize = \"ask\", budget = \"ask\" }";
        assert!(SWITCHBOARD.contains(dials));
        let file = SWITCHBOARD.replace(dials, decisions);
        Pipeline::parse(&format!(
            "{file}\n[[stages]]\nname = \"sign\"\ngate = {{ kind = \"human\", decision = \"{decision}\" }}\n"
        ))
        .unwrap()
    }

    #[test]
    fn a_dial_on_a_human_gates_decision_is_refused_at_take() {
        // The file parses, so a running copy carrying the dial keeps
        // asking rather than parking; only adopting it is refused.
        let p = dialled("decisions = { signoff = \"auto\" }", "signoff");
        let err = p.validate_for_take().unwrap_err().to_string();
        assert!(
            err.contains("stage \"sign\" is a human gate and always asks"),
            "{err}"
        );
        assert!(err.contains("decides"), "{err}");
        let p = dialled("decisions = { signoff = \"recommend\" }", "signoff");
        assert!(p.validate_for_take().is_err());
    }

    #[test]
    fn a_dial_on_a_name_dispatch_also_asks_is_refused_for_a_human_gate() {
        // The gate's question of that name reads no dial.
        let p = dialled("decisions = { finalize = \"auto\" }", "finalize");
        assert!(p.validate_for_take().is_err());
    }

    #[test]
    fn a_human_gate_with_no_dial_or_an_ask_dial_is_accepted_at_take() {
        dialled("decisions = { signoff = \"ask\" }", "signoff")
            .validate_for_take()
            .unwrap();
        dialled("", "signoff").validate_for_take().unwrap();
    }

    #[test]
    fn a_dial_no_human_gate_asks_is_not_refused_at_take() {
        dialled(
            "decisions = { pr = \"auto\", sginoff = \"auto\" }",
            "signoff",
        )
        .validate_for_take()
        .unwrap();
    }

    #[test]
    fn a_human_gate_deciding_lanes_may_be_dialled() {
        dialled("decisions = { lanes = \"auto\" }", "lanes")
            .validate_for_take()
            .unwrap();
    }

    #[test]
    fn a_question_on_the_lanes_gate_is_refused() {
        let gate = "gate = { kind = \"human\", decision = \"lanes\" }";
        assert!(SWITCHBOARD.contains(gate));
        let asked = SWITCHBOARD.replace(
            gate,
            "gate = { kind = \"human\", decision = \"lanes\", question = \"Which?\" }",
        );
        let err = Pipeline::parse(&asked).unwrap_err().to_string();
        assert!(
            err.contains("the lanes gate asks its own question; remove question"),
            "{err}"
        );
        Pipeline::parse(SWITCHBOARD).unwrap();
    }

    #[test]
    fn a_template_naming_a_decision_nothing_asks_is_refused_at_take() {
        refused_at_take(
            &joined("Do {decisions.nope.note}."),
            &[
                "stage \"test\" names {decisions.nope}",
                "asks a decision \"nope\"",
            ],
        );
        // A gate of this file asks it, wherever the gate stands.
        with_take(&format!(
            "{}\n{}",
            joined("Do {decisions.lead} {decisions.lead.note}."),
            asking("lead", "Go?")
        ))
        .unwrap();
        // Dispatch asks `lanes` and `finalize` itself, and `stuck` and
        // `service` for a service that will not stop or start.
        with_take(&joined("Do {decisions.lanes.note} {decisions.finalize}.")).unwrap();
        with_take(&joined("Do {decisions.stuck.note} {decisions.service}.")).unwrap();
        // A gate's own question is a template too.
        refused_at_take(
            &asking("lead", "After {decisions.nope}?"),
            &["stage \"ask\" names {decisions.nope}"],
        );
    }

    #[test]
    fn a_running_copy_naming_an_unknown_decision_still_reads() {
        // A ticket's copy is parsed every pass; only a take refuses it.
        let p = with(&joined("Do {decisions.nope}.")).unwrap();
        let e = p.validate_for_take().unwrap_err().to_string();
        assert!(e.contains("names {decisions.nope}"), "{e}");
    }

    #[test]
    fn a_root_gate_s_question_naming_a_per_lane_file_is_refused() {
        refused(
            &asking("lead", "Read {inputs.implement.notes}."),
            &[
                "stage \"ask\" (root) names {inputs.implement.notes}",
                "implement writes notes once per lane",
            ],
        );
        with(&asking("lead", "Read {inputs.investigate.notes}.")).unwrap();
    }

    #[test]
    fn a_joined_stage_naming_a_bare_name_only_lanes_write_is_refused() {
        refused(
            &joined("Read {inputs.plan}."),
            &[
                "names {inputs.plan}",
                "plan, review writes plan once per lane",
            ],
        );
        let root_writer = "[[stages]]\nname = \"summarise\"\noperator = \"planner\"\ncontext = \"root\"\nwrites = [\"plan\"]\nprompt = \"Write {plan}.\"\n";
        with(&format!("{root_writer}\n{}", joined("Read {inputs.plan}."))).unwrap();
        // A command gate's log and a code review's summary count as
        // written.
        refused(
            &joined("Read {inputs.checks}."),
            &["names {inputs.checks}", "implement writes checks"],
        );
        refused(
            &format!("{CODE_REVIEW}\n{}", joined("Read {inputs.summary}.")),
            &["names {inputs.summary}", "review-code writes summary"],
        );
        // A workflow writes no summary, so plan review leaves none to take.
        with(&joined("Read {inputs.summary}.")).unwrap();
    }

    /// A gate on the investigation, a plan, an implement stage,
    /// `REVIEW` (a code review or nothing) and a try gate, with
    /// `PLAN_EXTRA` in the plan's prompt and `TRY_EXTRA` in the try
    /// gate's table.
    const NOTED: &str = r#"
version = 1

[project]
name = "P"
repo = "git@example.com:o/p.git"
space = "Dispatch · P"

[source]
kind = "github"
repo = "o/p"
label = "dispatch"

[[lanes]]
name = "repo"
path = "."

[operators.agent]
kind = "claude"

[[stages]]
name = "investigate"
operator = "agent"
writes = ["notes"]
prompt = "Write {notes}."

[[stages]]
name = "lead"
gate = { kind = "human", decision = "decisions" }

[[stages]]
name = "plan"
operator = "agent"
writes = ["plan"]
prompt = "Plan to {plan}. PLAN_EXTRA"

[[stages]]
name = "implement"
operator = "agent"
prompt = "Implement {inputs.plan}."
gate = { kind = "command", argv = ["true"], in = "lane" }

REVIEW

[[stages]]
name = "try"
gate = { kind = "human", decision = "tried", confirm = true TRY_EXTRA }
"#;

    const REVIEW: &str = "[[stages]]\nname = \"review-code\"\nreviewers = [\"agent\"]\nimplementer = \"agent\"\ngate = { kind = \"command\", like = \"implement\" }";

    /// `NOTED` with its holes filled.
    fn noted(review: &str, plan_extra: &str, try_extra: &str) -> String {
        NOTED
            .replace("REVIEW", review)
            .replace("PLAN_EXTRA", plan_extra)
            .replace("TRY_EXTRA", try_extra)
    }

    fn opts(o: &[&str]) -> Vec<String> {
        o.iter().map(|s| (*s).to_owned()).collect()
    }

    fn goes(stages: &[&str]) -> NoteRoute {
        NoteRoute::Goes(stages.iter().map(|s| (*s).to_owned()).collect())
    }

    #[test]
    fn a_forward_note_goes_to_the_next_agent_and_the_code_reviewers() {
        let text = |extra: &str| Pipeline::parse(&noted(REVIEW, extra, "")).unwrap();
        let p = text("");
        let proceed = opts(&["proceed", "rerun", "park"]);
        assert_eq!(
            p.note_route("lead", "decisions", "proceed", &proceed),
            goes(&["plan", "review-code"])
        );
        assert_eq!(
            p.default_note_stage("lead", "decisions", "proceed")
                .unwrap()
                .name,
            "plan"
        );
        // The plan stage names the note: listed once, and no paragraph.
        let p = text("Owner: {decisions.decisions.note}");
        assert_eq!(
            p.note_route("lead", "decisions", "proceed", &proceed),
            goes(&["plan", "review-code"])
        );
        assert!(
            p.default_note_stage("lead", "decisions", "proceed")
                .is_none()
        );
        // The answer alone is not the note.
        let p = text("Lead: {decisions.decisions}");
        assert_eq!(
            p.default_note_stage("lead", "decisions", "proceed")
                .unwrap()
                .name,
            "plan"
        );
        // `park` is accepted and read by no agent; a `rerun` carries its own.
        assert_eq!(
            p.note_route("lead", "decisions", "park", &proceed),
            goes(&[])
        );
        assert_eq!(
            p.note_route("lead", "decisions", "rerun", &proceed),
            goes(&[NOTE_ACTED_ON])
        );
        // A gate with only a later code review still reaches it.
        assert_eq!(
            p.note_route(
                "implement",
                "finalize",
                "finalize",
                &opts(&["finalize", "revise", "park"])
            ),
            goes(&["review-code"])
        );
        // The try gate has nothing after it.
        let NoteRoute::Refused(why) =
            p.note_route("try", "tried", "done", &opts(&["done", "rerun", "park"]))
        else {
            panic!("a note on the last gate is refused");
        };
        assert!(why.contains("no stage after `try`"), "{why}");
        assert!(
            why.contains("`rerun --note` instead (sends it back to `implement`)"),
            "{why}"
        );
    }

    #[test]
    fn a_forward_note_with_no_reader_after_it_is_refused_with_the_alternative() {
        let p = Pipeline::parse(&noted("", "", "")).unwrap();
        let NoteRoute::Refused(why) = p.note_route(
            "implement",
            "finalize",
            "finalize",
            &opts(&["finalize", "revise", "park"]),
        ) else {
            panic!("nothing after implement reads the note");
        };
        assert!(why.ends_with("answer `revise --note` instead"), "{why}");
        // No code review and nothing names the lead's note: a `proceed`
        // reaches the next agent stage, saying nothing holds it there.
        assert_eq!(
            p.note_route("lead", "decisions", "proceed", &opts(&["proceed", "park"])),
            goes(&["plan (no review holds the branch to it)"])
        );
        assert_eq!(
            p.default_note_stage("lead", "decisions", "proceed")
                .unwrap()
                .name,
            "plan"
        );
        // A `finalize` there is still refused: the next agent stage alone
        // does not accept it.
        assert!(matches!(
            p.note_route("lead", "finalize", "finalize", &opts(&["finalize", "park"])),
            NoteRoute::Refused(why) if why.contains("no stage after `lead`")
        ));
        assert!(
            p.default_note_stage("lead", "finalize", "finalize")
                .is_none()
        );
        assert!(matches!(
            p.note_route("try", "tried", "done", &opts(&["done", "park"])),
            NoteRoute::Refused(why) if why.ends_with("answer without a note")
        ));
        // A later stage naming the note accepts it without a code review.
        let p = Pipeline::parse(&noted(
            "",
            "",
            ", question = \"Check {decisions.finalize.note}.\"",
        ))
        .unwrap();
        assert_eq!(
            p.note_route(
                "implement",
                "finalize",
                "finalize",
                &opts(&["finalize", "park"])
            ),
            goes(&["try"])
        );
        for (name, answer) in [
            ("lanes", "a, b"),
            ("rerun", "check"),
            ("rerun", "keep"),
            ("rerun", "accept"),
        ] {
            assert!(
                matches!(
                    p.note_route("lead", name, answer, &[]),
                    NoteRoute::Refused(_)
                ),
                "{name} {answer}"
            );
        }
    }

    /// `accept` at a review question takes no note, and the refusal names
    /// the answer that does, of those the decision offers.
    #[test]
    fn a_note_on_accept_at_a_review_question_is_refused_naming_the_fix_answer() {
        let p = Pipeline::parse(&noted(REVIEW, "", "")).unwrap();
        for (name, takes, lacks) in [
            ("review-code", "fix", "more"),
            ("resolution", "fix", "more"),
            ("review-cap", "more", "fix"),
        ] {
            let options = opts(&[takes, "accept", "park"]);
            let NoteRoute::Refused(why) = p.note_route("review-code", name, "accept", &options)
            else {
                panic!("a note on accept at {name} is refused");
            };
            assert_eq!(
                why,
                format!(
                    "no agent reads a note on `accept` at `{name}`; accept without one, or answer `{takes}` with the note when it is work to be done"
                )
            );
            assert!(!why.contains(&format!("`{lacks}`")), "{why}");
            assert_eq!(
                p.note_route("review-code", name, takes, &options),
                goes(&[NOTE_ACTED_ON])
            );
        }
        // Neither offered: no answer is named that the decision refuses.
        let NoteRoute::Refused(why) = p.note_route(
            "review-code",
            "review-code",
            "accept",
            &opts(&["accept", "park"]),
        ) else {
            panic!("refused");
        };
        assert!(why.ends_with("accept without one"), "{why}");
    }

    /// `NOTED` with no code review and a plan review of the plan
    /// between `plan` and `implement`.
    fn noted_with_plan_review() -> String {
        noted("", "", "")
            .replace(
                "[operators.agent]\nkind = \"claude\"\n",
                "[operators.agent]\nkind = \"claude\"\n\n[operators.reviewer]\nkind = \"claude\"\n[operators.reviewer.review]\nreviewer = \"claude\"\nreview_first = \"Review {plan}; write to {feedback}; else {no_feedback}\"\nreview_round = \"Again {response} {plan} {feedback} {no_feedback}\"\nrespond = \"Feedback at {feedback}; edit {plan}; answer at {response}.\"\nrespond_to_user = \"{text} {plan} {response}\"\nhandoff = \"The plan at {plan} is final.\"\nno_feedback = \"No further feedback.\"\n",
            )
            .replace(
                "[[stages]]\nname = \"implement\"",
                "[[stages]]\nname = \"review\"\nreview = \"reviewer\"\nsubject = \"plan\"\ngate = { kind = \"external\", check = \"review-finalized\" }\n\n[[stages]]\nname = \"implement\"",
            )
    }

    /// A plan review reads a forward note too: it joins the route, the
    /// suffix says no code review holds the branch, and a `finalize`
    /// note with a plan review and an agent stage after it is accepted
    /// and tops that agent's prompt.
    #[test]
    fn a_plan_review_reads_a_forward_note() {
        let p = Pipeline::parse(&noted_with_plan_review()).unwrap();
        assert_eq!(
            p.stages.iter().find(|s| s.name == "review").unwrap().kind(),
            StageKind::Workflow
        );
        assert_eq!(
            p.note_route("lead", "decisions", "proceed", &opts(&["proceed", "park"])),
            goes(&["plan", "review (no code review holds the branch to it)"])
        );
        assert_eq!(
            p.note_route("plan", "finalize", "finalize", &opts(&["finalize", "park"])),
            goes(&["review", "implement"])
        );
        assert_eq!(
            p.default_note_stage("plan", "finalize", "finalize")
                .unwrap()
                .name,
            "implement"
        );
        // Only the try gate at the end still warns.
        let report = check(&noted_with_plan_review());
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert!(report.warnings[0].starts_with("stage try:"), "{report:?}");
    }

    #[test]
    fn check_warns_of_a_gate_whose_forward_note_is_refused() {
        let report = check(&noted("", "", ""));
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(
            report.warnings,
            vec![
                "stage try: a note on `done` is refused (no later stage reads it or reviews the work); give the gate's note to a stage with {decisions.tried.note}"
                    .to_owned()
            ]
        );
        // The lead gate's `proceed` is accepted by the plan stage after
        // it, and a code review changes nothing for the last gate.
        let report = check(&noted(REVIEW, "", ""));
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert!(report.warnings[0].starts_with("stage try:"), "{report:?}");
        assert_eq!(check(SWITCHBOARD), Report::default());
    }

    /// `NOTED` with a code review, a try gate answered `proceed`, and
    /// after it an agent stage that pushes the branch, with `PR_EXTRA`
    /// in its prompt.
    fn pushed_after_try(pr_extra: &str) -> String {
        format!(
            "{}\n[[stages]]\nname = \"pr\"\noperator = \"agent\"\nprompt = \"Push the branch. {pr_extra}\"\n",
            noted(REVIEW, "", "").replace(", confirm = true", "")
        )
    }

    #[test]
    fn an_agent_stage_after_a_gate_accepts_a_proceed_note_and_says_no_review_holds_it() {
        let text = pushed_after_try("");
        let p = Pipeline::parse(&text).unwrap();
        let proceed = opts(&["proceed", "rerun", "park"]);
        assert_eq!(
            p.note_route("try", "tried", "proceed", &proceed),
            goes(&["pr (no review holds the branch to it)"])
        );
        assert_eq!(
            p.default_note_stage("try", "tried", "proceed")
                .unwrap()
                .name,
            "pr"
        );
        assert_eq!(check(&text), Report::default());
        // A `finalize` with only a later agent stage is still refused.
        assert!(matches!(
            p.note_route("try", "finalize", "finalize", &opts(&["finalize", "revise", "park"])),
            NoteRoute::Refused(why) if why.ends_with("answer `revise --note` instead")
        ));

        // The same pipeline with the later stage naming the note: it is
        // placed there, and no paragraph opens the prompt.
        let text = pushed_after_try("Owner: {decisions.tried.note}");
        let p = Pipeline::parse(&text).unwrap();
        assert_eq!(
            p.note_route("try", "tried", "proceed", &proceed),
            goes(&["pr (no review holds the branch to it)"])
        );
        assert!(p.default_note_stage("try", "tried", "proceed").is_none());
        assert_eq!(check(&text), Report::default());
    }

    /// `pushed_after_try`, then a `pr-checks` watch, `BETWEEN`, and a
    /// `pr-merged` watch asking `DECISION`, under a policy of `POLICY`.
    fn merged_after(between: &str, decision: &str, policy: &str) -> String {
        let text = format!(
            "{}\n[[stages]]\nname = \"checks\"\ngate = {{ kind = \"external\", check = \"pr-checks\" }}\n{between}\n[[stages]]\nname = \"watch\"\ngate = {{ kind = \"external\", check = \"pr-merged\"{decision} }}\n",
            pushed_after_try("")
        );
        text.replace(
            "[operators.agent]",
            &format!("[policy]\n{policy}\n\n[operators.agent]"),
        )
    }

    #[test]
    fn a_recheck_note_goes_to_a_rebaser_where_one_can_follow() {
        let recheck = opts(&["recheck", "park"]);
        let rebaser = "rebaser = \"agent\"";
        let merge_line = "a rebaser, only if one starts on a conflict (a clean rebase reads nothing, and no review holds the branch to it)";
        // A merge decision under a name of the file's own.
        let named = ", decision = \"landed\"";
        let p = Pipeline::parse(&merged_after("", named, rebaser)).unwrap();
        assert_eq!(
            p.note_route("watch", "landed", "recheck", &recheck),
            goes(&[merge_line])
        );
        let refresh = p.note_route("implement", "refresh", "recheck", &recheck);
        let NoteRoute::Goes(lines) = &refresh else {
            panic!("a refresh note reaches a rebaser: {refresh:?}");
        };
        assert!(lines[0].contains("spent max_rebases"), "{lines:?}");
        assert!(lines[0].contains("any lane's rebaser"), "{lines:?}");
        // Without a checks stage the watch reads the PR again; with no
        // refresh only the pull request's rebaser can follow.
        let p = Pipeline::parse(
            &merged_after("", "", &format!("{rebaser}\nrefresh = false"))
                .replace(
                    "[[stages]]\nname = \"checks\"\ngate = { kind = \"external\", check = \"pr-checks\" }\n",
                    "",
                ),
        )
        .unwrap();
        assert!(p.stages.iter().all(|s| s.name != "checks"));
        assert_eq!(
            p.note_route("watch", "merge", "recheck", &recheck),
            goes(&[merge_line])
        );

        let refused = |text: &str, name: &str| {
            let p = Pipeline::parse(text).unwrap();
            let at = if name == "refresh" {
                "implement"
            } else {
                "watch"
            };
            match p.note_route(at, name, "recheck", &recheck) {
                NoteRoute::Refused(why) => assert_eq!(
                    why,
                    format!(
                        "no rebaser can read a note on `recheck` at `{name}` in this pipeline; answer without one"
                    )
                ),
                route @ NoteRoute::Goes(_) => panic!("{text}: {route:?}"),
            }
        };
        // No rebaser, or none allowed.
        refused(&merged_after("", "", ""), "merge");
        refused(&merged_after("", "", ""), "refresh");
        refused(
            &merged_after("", "", &format!("{rebaser}\nmax_rebases = 0")),
            "merge",
        );
        refused(
            &merged_after("", "", &format!("{rebaser}\nmax_rebases = 0")),
            "refresh",
        );
        // An agent stage between the checks and the watch: the recheck
        // never goes back.
        let between =
            "[[stages]]\nname = \"ready\"\noperator = \"agent\"\nprompt = \"Ready it.\"\n";
        refused(&merged_after(between, "", rebaser), "merge");
        // Asked at a stage that is not a merge watch.
        let p = Pipeline::parse(&merged_after("", "", rebaser)).unwrap();
        assert!(matches!(
            p.note_route("checks", "merge", "recheck", &recheck),
            NoteRoute::Refused(_)
        ));
    }

    #[test]
    fn a_note_on_a_pr_recheck_is_refused_naming_a_restart() {
        let p = Pipeline::parse(&pushed_after_try("")).unwrap();
        let recheck = opts(&["recheck", "park"]);
        let NoteRoute::Refused(why) = p.note_route("pr", "pr", "recheck", &recheck) else {
            panic!("a pr recheck reads no note");
        };
        assert_eq!(
            why,
            "`recheck` at `pr` only reads the pull request again and takes no note; answer without one, or send it to an agent with `dispatch restart <ticket> pr --keep --note <text>` (that stage and those after it run again)"
        );
        // With no agent stage at or before it, the restart is not named.
        let p = Pipeline::parse(&with_pr_first()).unwrap();
        assert_eq!(
            p.note_route("checks", "pr", "recheck", &recheck),
            NoteRoute::Refused(
                "`recheck` at `pr` only reads the pull request again and takes no note; answer without one"
                    .to_owned()
            )
        );
        // `base` is refused as before.
        assert!(matches!(
            p.note_route("checks", "base", "recheck", &recheck),
            NoteRoute::Refused(why) if why.starts_with("no agent reads a note on `recheck` at `base`")
        ));
    }

    /// A pipeline whose first stage watches a pull request.
    fn with_pr_first() -> String {
        let text = noted("", "", "");
        let at = text.find("[[stages]]").unwrap();
        format!(
            "{}[[stages]]\nname = \"checks\"\ngate = {{ kind = \"external\", check = \"pr-checks\" }}\n\n{}",
            &text[..at],
            &text[at..]
        )
    }

    /// A code review stage in each lane.
    const CODE_REVIEW: &str = "[[stages]]\nname = \"review-code\"\ncontext = \"each\"\nreviewers = [\"planner\"]\nimplementer = \"implementer\"\ngate = { kind = \"command\", like = \"implement\" }\n";

    #[test]
    fn a_joined_review_s_templates_are_read_like_a_prompt() {
        let joined_review = CODE_REVIEW
            .replace("review-code", "review-all")
            .replace("\"each\"", "\"joined\"");
        refused(
            &format!("{joined_review}review_prompt = \"Against {{inputs.implement.notes}}.\"\n"),
            &["stage \"review-all\" (joined) names {inputs.implement.notes}"],
        );
        refused(
            &format!("{joined_review}fix_prompt = \"Per {{inputs.plan}}.\"\n"),
            &["names {inputs.plan}"],
        );
        let guided = "[operators.critic]\nkind = \"claude\"\nguidance = \"Start from {inputs.implement.notes}.\"\n";
        refused(
            &format!("{guided}\n{}", joined_review.replace("planner", "critic")),
            &["names {inputs.implement.notes}"],
        );
        let workflow = "[[stages]]\nname = \"review-notes\"\nreview = \"reviewer\"\ncontext = \"joined\"\nsubject = \"notes\"\ngate = { kind = \"external\", check = \"review-finalized\" }\n";
        with(workflow).unwrap();
        let handoff = format!("{SWITCHBOARD}\n{workflow}").replace(
            "handoff = \"The plan at {plan} is final.\"",
            "handoff = \"Final; see {inputs.implement.notes}.\"",
        );
        let err = Pipeline::parse(&handoff).unwrap_err().to_string();
        assert!(err.contains("names {inputs.implement.notes}"), "{err}");
    }

    #[test]
    fn guidance_is_read_like_the_prompt() {
        let guided = "[operators.tester]\nkind = \"claude\"\nguidance = \"Start from {inputs.implement.notes}.\"\n";
        let stage = joined("Test it.").replace("implementer", "tester");
        refused(
            &format!("{guided}\n{stage}"),
            &["names {inputs.implement.notes}"],
        );
        // An unknown operator is its own error, not a panic here.
        refused(
            &joined("Test it.").replace("implementer", "nobody"),
            &["unknown operator \"nobody\""],
        );
    }

    #[test]
    fn a_pr_gate_reads_the_rebaser_s_and_fixer_s_guidance() {
        let guided = "[operators.mender]\nkind = \"claude\"\nguidance = \"Start from {inputs.implement.notes}.\"\n";
        let pr = |check: &str| {
            format!(
                "{guided}\n{}gate = {{ kind = \"external\", check = \"{check}\" }}\n",
                joined("Open a PR.")
            )
        };
        let policy = |role: &str, check: &str| {
            format!("{SWITCHBOARD}\n{}", pr(check))
                .replace("[policy]\n", &format!("[policy]\n{role} = \"mender\"\n"))
        };
        for (role, check) in [
            ("rebaser", "pr-checks"),
            ("rebaser", "pr-merged"),
            ("fixer", "pr-checks"),
        ] {
            let err = Pipeline::parse(&policy(role, check))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("names {inputs.implement.notes}"),
                "{role} {check}: {err}"
            );
        }
        // A `pr-merged` gate never fixes checks.
        Pipeline::parse(&policy("fixer", "pr-merged")).unwrap();
    }

    #[test]
    fn a_joined_stage_naming_a_per_lane_commit_is_refused() {
        let deploy = "[[stages]]\nname = \"deploy\"\ncontext = \"each\"\ngate = { kind = \"command\", argv = [\"make\", \"deploy\"], in = \"lane\" }\n";
        let reader = joined("Check {inputs.deploy.commit}.");
        refused(
            &format!("{deploy}\n{reader}"),
            &[
                "names {inputs.deploy.commit}",
                "deploy records a commit once per lane",
            ],
        );
        let one = deploy
            .replace("\"each\"", "\"lane:repo\"")
            .replace("in = \"lane\"", "in = \"lane:repo\"");
        with(&format!("{one}\n{reader}")).unwrap();
    }

    #[test]
    fn a_stage_qualified_variable_may_not_land_on_another() {
        // Stage `implement` has a command gate, so
        // `{inputs.implement.checks}` is DISPATCH_INPUT_IMPLEMENT_CHECKS.
        let writer = "[[stages]]\nname = \"after\"\noperator = \"planner\"\ncontext = \"root\"\nwrites = [\"implement-checks\"]\nprompt = \"Write {implement-checks}.\"\n";
        refused(
            writer,
            &[
                "DISPATCH_INPUT_IMPLEMENT_CHECKS",
                "the same variable name as implement's \"checks\"",
            ],
        );
        refused(
            &writer.replace("implement-checks", "plan-plan"),
            &["DISPATCH_INPUT_PLAN_PLAN", "the same variable name"],
        );
    }

    #[test]
    fn a_gate_only_stage_writes_in_one_context() {
        let deploy = "[[stages]]\nname = \"deploy\"\ncontext = \"each\"\nwrites = [\"url\"]\ngate = { kind = \"command\", argv = [\"make\", \"deploy\"], in = \"lane\" }\n";
        refused(deploy, &["a gate-only stage writes only in one context"]);
        let one = deploy
            .replace("\"each\"", "\"lane:repo\"")
            .replace("in = \"lane\"", "in = \"lane:repo\"");
        with(&one).unwrap();
    }

    #[test]
    fn env_on_a_claude_operator_and_its_stage_is_kept_and_combined_in_order() {
        let text = SWITCHBOARD
            .replace(
                "[operators.implementer]\nkind = \"claude\"\n",
                "[operators.implementer]\nkind = \"claude\"\nenv = [\"aws-dev\", \"npm\"]\n",
            )
            .replace(
                "prompt = \"Implement {inputs.plan}",
                "env = [\"npm\", \"deploy-2\"]\nprompt = \"Implement {inputs.plan}",
            );
        let p = Pipeline::parse(&text).unwrap();
        let stage = p.stages.iter().find(|s| s.name == "implement").unwrap();
        assert_eq!(stage.env, vec!["npm", "deploy-2"]);
        assert_eq!(
            env_sets(p.operators.get("implementer"), Some(stage)),
            vec!["aws-dev", "npm", "deploy-2"]
        );
    }

    #[test]
    fn env_absent_changes_nothing() {
        let p = Pipeline::parse(SWITCHBOARD).unwrap();
        assert!(p.operators.values().all(|o| o.env.is_empty()));
        assert!(p.stages.iter().all(|s| s.env.is_empty()));
        let stage = p.stages.iter().find(|s| s.name == "implement").unwrap();
        assert!(env_sets(p.operators.get("implementer"), Some(stage)).is_empty());
    }

    #[test]
    fn a_malformed_env_set_name_is_refused() {
        for bad in ["AWS", "-dev", "aws/dev", "aws_dev", ""] {
            let op = SWITCHBOARD.replace(
                "[operators.planner]\nkind = \"claude\"\n",
                &format!("[operators.planner]\nkind = \"claude\"\nenv = [\"{bad}\"]\n"),
            );
            let err = Pipeline::parse(&op).unwrap_err().to_string();
            assert!(err.contains("is not [a-z0-9][a-z0-9-]*"), "{bad}: {err}");
            let stage = SWITCHBOARD.replace(
                "name = \"ready\"\n",
                &format!("name = \"ready\"\nenv = [\"{bad}\"]\n"),
            );
            let err = Pipeline::parse(&stage).unwrap_err().to_string();
            assert!(err.contains("is not [a-z0-9][a-z0-9-]*"), "{bad}: {err}");
        }
    }

    #[test]
    fn env_on_a_codex_operator_or_its_stage_is_refused() {
        let op = SWITCHBOARD.replace(
            "[operators.reviewer]\nkind = \"codex\"\n",
            "[operators.reviewer]\nkind = \"codex\"\nenv = [\"aws-dev\"]\n",
        );
        let err = Pipeline::parse(&op).unwrap_err().to_string();
        assert!(err.contains("env is for claude operators only"), "{err}");
        let stage = SWITCHBOARD
            .replace(
                "[operators.implementer]\nkind = \"claude\"\n",
                "[operators.implementer]\nkind = \"codex\"\n",
            )
            .replace(
                "prompt = \"Implement {inputs.plan}",
                "env = [\"aws-dev\"]\nprompt = \"Implement {inputs.plan}",
            );
        let err = Pipeline::parse(&stage).unwrap_err().to_string();
        assert!(err.contains("env needs a claude operator"), "{err}");
    }

    #[test]
    fn env_on_a_stage_whose_pr_fixer_or_rebaser_is_codex_is_refused() {
        let with_env = SWITCHBOARD.replace(
            "prompt = \"Implement {inputs.plan}",
            "env = [\"aws-dev\"]\nprompt = \"Implement {inputs.plan}",
        );
        Pipeline::parse(&with_env).unwrap();
        for role in ["fixer", "rebaser"] {
            let text =
                with_env.replace("[policy]\n", &format!("[policy]\n{role} = \"reviewer\"\n"));
            let err = Pipeline::parse(&text).unwrap_err().to_string();
            assert!(
                err.contains("env needs a claude operator, and \"reviewer\""),
                "{role}: {err}"
            );
        }
    }

    #[test]
    fn env_on_a_gate_only_command_stage_is_accepted_and_on_a_workflow_stage_refused() {
        let gate_only = SWITCHBOARD.replace(
            "[[stages]]\nname = \"ready\"\n",
            "[[stages]]\nname = \"deploy\"\ncontext = \"each\"\nenv = [\"aws-dev\"]\ngate = { kind = \"command\", argv = [\"make\", \"deploy\"], in = \"lane\" }\n\n[[stages]]\nname = \"ready\"\n",
        );
        let p = Pipeline::parse(&gate_only).unwrap();
        let stage = p.stages.iter().find(|s| s.name == "deploy").unwrap();
        assert_eq!(stage.kind(), StageKind::GateOnly);
        assert_eq!(stage.env, vec!["aws-dev"]);
        let human = SWITCHBOARD.replace(
            "name = \"lanes\"\n",
            "name = \"lanes\"\nenv = [\"aws-dev\"]\n",
        );
        let err = Pipeline::parse(&human).unwrap_err().to_string();
        assert!(
            err.contains("env needs an agent or a command gate"),
            "{err}"
        );
        let workflow = SWITCHBOARD.replace(
            "review = \"reviewer\"\n",
            "review = \"reviewer\"\nenv = [\"aws-dev\"]\n",
        );
        let err = Pipeline::parse(&workflow).unwrap_err().to_string();
        assert!(
            err.contains("a workflow stage's sessions take no env"),
            "{err}"
        );
    }
}
