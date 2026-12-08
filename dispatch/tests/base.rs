//! A ticket taken on a base of its own (`take --base`), against real git
//! and a local origin: it is cut at the base's head, a fast-forward of
//! the base is followed, a force push or a deleted base is asked about,
//! and `move` leaves only the ticket's own commits on the new base. With
//! two lanes, one answer acts on the base its question names. No
//! agent runs: each stage's agent is the in-memory Switchboard's, its
//! commits made here and its stop reported by hand. No provider is read:
//! the origin is a path, which no provider serves.

#[allow(dead_code)]
mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dispatch::git::GitCli;
use dispatch::scheduler::Runner;
use dispatch::store::DataDir;
use dispatch::ticket::{BaseKind, RestartMode, SourceSnapshot, Ticket, TicketBase, TicketState};
use support::{FakeSwitchboard, SharedPort};

const PROJECT: &str = "Based";

/// The project's one lane, the whole tree.
const ONE_LANE: &str = "[[lanes]]\nname = \"repo\"\npath = \".\"\n";

/// `git <args>` in `dir` with an identity of its own, its output.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A commit of one new file in `dir`, its hash.
fn commit(dir: &Path, file: &str, text: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-qm", file]);
    git(dir, &["rev-parse", "HEAD"])
}

/// An origin at `<root>/<name>.git` with `main` at M0 and `feature-x`
/// at B1 on it: its path, the checkout where "someone else" pushes, B1.
fn origin(root: &Path, name: &str) -> (PathBuf, PathBuf, String) {
    let origin = root.join(format!("{name}.git"));
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q", "--bare", "-b", "main"]);
    let work = root.join(format!("{name}-work"));
    git(
        root,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    git(&work, &["checkout", "-q", "-b", "main"]);
    // The directories the lanes without a repository work in.
    for dir in ["web", "docs"] {
        std::fs::create_dir_all(work.join(dir)).unwrap();
        commit(&work, &format!("{dir}/m.txt"), "main\n");
    }
    git(&work, &["push", "-q", "origin", "main"]);
    git(&work, &["checkout", "-q", "-b", "feature-x"]);
    let b1 = commit(&work, "b.txt", "base\n");
    git(&work, &["push", "-q", "origin", "feature-x"]);
    (origin, work, b1)
}

/// A force push of `feature-x` from `work`: its tip replaced, the new one.
fn force_push(work: &Path) -> String {
    git(work, &["checkout", "-q", "feature-x"]);
    git(work, &["reset", "-q", "--hard", "HEAD~1"]);
    let tip = commit(work, "b-again.txt", "base, rewritten\n");
    git(work, &["push", "-q", "--force", "origin", "feature-x"]);
    tip
}

struct Env {
    _tmp: tempfile::TempDir,
    sb: Arc<Mutex<FakeSwitchboard>>,
    runner: Runner,
    /// A checkout of the origin, where "someone else" pushes.
    work: PathBuf,
    text: String,
    now: u64,
}

impl Env {
    /// A project of one lane on an `origin` of its own, and its B1.
    fn new() -> (Self, String) {
        Self::with_lanes(|_| ONE_LANE.to_owned())
    }

    /// The same with the lanes `lanes` writes, given the directory
    /// further origins go in.
    fn with_lanes(lanes: impl FnOnce(&Path) -> String) -> (Self, String) {
        dispatch::store::skip_fsync_for_tests();
        let tmp = tempfile::tempdir().unwrap();
        let (origin, work, b1) = origin(tmp.path(), "origin");
        let lanes = lanes(tmp.path());
        // A pipeline of more than one lane asks which the ticket takes.
        let choose = if lanes == ONE_LANE {
            ""
        } else {
            "[[stages]]\nname = \"lanes\"\ngate = { kind = \"human\", decision = \"lanes\" }\n"
        };

        let data = DataDir::new(tmp.path().join("d"));
        std::fs::create_dir_all(data.root.join("pipelines")).unwrap();
        let worktrees = tmp.path().join("wt");
        let text = format!(
            r#"
version = 1

[project]
name = "{PROJECT}"
repo = "{origin}"
worktrees = "{worktrees}"
space = "Dispatch · Based"

[source]
kind = "github"
repo = "o/based"
label = "dispatch"

{lanes}
[operators.worker]
kind = "claude"

{choose}
[[stages]]
name = "first"
operator = "worker"
context = "each"
writes = ["notes"]
prompt = "Write {{notes}}."

[[stages]]
name = "second"
operator = "worker"
context = "each"
writes = ["notes"]
prompt = "Write {{notes}} into {{base.branch}}."
"#,
            origin = origin.display(),
            worktrees = worktrees.display(),
        );
        std::fs::write(data.pipeline(PROJECT), &text).unwrap();
        let sb = Arc::new(Mutex::new(FakeSwitchboard::new()));
        let runner = Runner::new(
            data.clone(),
            Box::new(SharedPort(Arc::clone(&sb))),
            Box::new(GitCli::default()),
        );
        let env = Self {
            _tmp: tmp,
            sb,
            runner,
            work,
            text,
            now: 1_000_000,
        };
        (env, b1)
    }

    fn take(&mut self, base: TicketBase) -> String {
        self.take_bases(&[("root", base)])
    }

    fn take_bases(&mut self, bases: &[(&str, TicketBase)]) -> String {
        self.now += 1_000;
        let source = SourceSnapshot {
            kind: "github".into(),
            identity: "o/based#1".into(),
            number: Some(1),
            title: "Work on the base".into(),
            body: String::new(),
            url: None,
            labels: Vec::new(),
            taken_at_ms: self.now,
            taken_by: None,
            key: None,
            pull_requests: Vec::new(),
        };
        let bases: BTreeMap<_, _> = bases
            .iter()
            .map(|(key, base)| ((*key).to_owned(), base.clone()))
            .collect();
        self.runner
            .take_on(PROJECT, &self.text, source, bases, self.now)
            .unwrap()
            .id
    }

    fn ticket(&self, id: &str) -> Ticket {
        self.runner.load_ticket(id).unwrap()
    }

    fn step(&mut self) {
        self.now += 1_000;
        self.runner.step_project(PROJECT, self.now).unwrap();
    }

    /// Passes until `done`, with a little wall time for the clone.
    #[track_caller]
    fn until(&mut self, id: &str, what: &str, done: impl Fn(&Ticket) -> bool) -> Ticket {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            self.step();
            let t = self.ticket(id);
            if done(&t) {
                return t;
            }
            assert!(Instant::now() < deadline, "never reached {what}: {t:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The open attempts of `stage`, one per lane, launched: the first
    /// lane's tree, once every clone can commit.
    fn at(&mut self, id: &str, stage: &str) -> PathBuf {
        let t = self.until(id, stage, |t| {
            let launched = t
                .attempts_of(stage)
                .filter(|a| a.is_open() && a.session.is_some())
                .count();
            !t.lanes.is_empty() && launched == t.lanes.len()
        });
        for lane in &t.lanes {
            git(&lane.worktree, &["config", "user.email", "t@example.com"]);
            git(&lane.worktree, &["config", "user.name", "t"]);
        }
        t.lanes[0].worktree.clone()
    }

    /// The stage's agents wrote their notes and stopped.
    fn finish(&mut self, id: &str, stage: &str) {
        let t = self.ticket(id);
        for a in t.attempts_of(stage).filter(|a| a.is_open()) {
            std::fs::write(&a.artifacts["notes"], "done\n").unwrap();
            let now = self.now;
            self.sb
                .lock()
                .unwrap()
                .stop(a.session.as_ref().unwrap(), now);
        }
    }

    /// Every lane taken, at the `lanes` gate.
    fn choose(&mut self, id: &str, lanes: &str) {
        let t = self.until(id, "the lanes question", |t| {
            t.pending_decisions().iter().any(|d| d.name == "lanes")
        });
        let d = t.pending_decisions()[0].clone();
        self.answer(id, &d, lanes);
    }

    fn base_question(&mut self, id: &str) -> dispatch::ticket::Decision {
        let t = self.until(id, "the base question", |t| {
            t.pending_decisions().iter().any(|d| d.name == "base")
        });
        t.pending_decisions()
            .into_iter()
            .find(|d| d.name == "base")
            .cloned()
            .unwrap()
    }

    fn answer(&mut self, id: &str, d: &dispatch::ticket::Decision, answer: &str) {
        self.now += 1_000;
        self.runner
            .decide(id, &d.id, answer, None, self.now)
            .unwrap();
    }
}

fn branch_base() -> TicketBase {
    TicketBase::new(BaseKind::Branch, "feature-x", None)
}

/// The ticket's own commits on top of `onto`, by subject.
fn own_commits(tree: &Path, onto: &str) -> Vec<String> {
    let log = git(tree, &["log", "--format=%s", &format!("{onto}..HEAD")]);
    log.lines().map(str::to_owned).collect()
}

#[test]
fn a_ticket_is_cut_at_its_base_and_follows_a_fast_forward() {
    let (mut env, b1) = Env::new();
    let id = env.take(branch_base());
    let tree = env.at(&id, "first");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), b1, "cut at the base");
    let t = env.ticket(&id);
    assert_eq!(t.lanes[0].base_sha.as_deref(), Some(b1.as_str()));
    commit(&tree, "t.txt", "ticket\n");
    // The base moves on with a commit the ticket does not have.
    git(&env.work, &["checkout", "-q", "feature-x"]);
    let b2 = commit(&env.work, "b2.txt", "more base\n");
    git(&env.work, &["push", "-q", "origin", "feature-x"]);
    env.finish(&id, "first");
    let tree = env.at(&id, "second");
    assert_eq!(git(&tree, &["rev-parse", "HEAD~1"]), b2, "brought up");
    assert_eq!(own_commits(&tree, &b2), vec!["t.txt"]);
    let t = env.ticket(&id);
    assert_eq!(t.lanes[0].base_sha.as_deref(), Some(b2.as_str()));
    assert!(t.decisions.iter().all(|d| d.name != "base"));
    let prompt = env
        .sb
        .lock()
        .unwrap()
        .calls
        .iter()
        .rev()
        .find_map(|r| match &r.body {
            switchboard_control::Body::SessionNew { prompt, .. } => prompt.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(prompt.contains("into feature-x."), "{prompt}");
}

#[test]
fn a_force_pushed_base_asks_and_move_leaves_only_the_tickets_commits() {
    let (mut env, b1) = Env::new();
    let id = env.take(branch_base());
    let tree = env.at(&id, "first");
    commit(&tree, "t.txt", "ticket\n");
    // B1 dropped and replaced: the behind count alone would not tell.
    let b1b = force_push(&env.work);
    env.finish(&id, "first");
    let d = env.base_question(&id);
    assert_eq!(d.options, vec!["move", "park"]);
    assert!(d.question.contains("force-pushed"), "{}", d.question);
    assert!(d.question.contains("1 commit"), "{}", d.question);
    env.answer(&id, &d, "move");
    let tree = env.at(&id, "second");
    assert_eq!(git(&tree, &["rev-parse", "HEAD~1"]), b1b);
    assert_eq!(own_commits(&tree, &b1b), vec!["t.txt"]);
    assert!(
        git(&tree, &["branch", "--contains", &b1]).is_empty(),
        "the dropped base commit is gone from the branch"
    );
    let t = env.ticket(&id);
    assert_eq!(t.bases["root"].leaving, None);
    assert_eq!(t.lanes[0].base_sha.as_deref(), Some(b1b.as_str()));
}

#[test]
fn a_base_squashed_into_main_and_deleted_moves_to_main_with_the_tickets_commits_only() {
    let (mut env, b1) = Env::new();
    let id = env.take(branch_base());
    let tree = env.at(&id, "first");
    commit(&tree, "t.txt", "ticket\n");
    // Squash-merged: main gets the base's change as a new commit, and
    // the branch is deleted.
    git(&env.work, &["checkout", "-q", "main"]);
    git(&env.work, &["merge", "-q", "--squash", "feature-x"]);
    git(&env.work, &["commit", "-qm", "squash"]);
    let main = git(&env.work, &["rev-parse", "HEAD"]);
    git(&env.work, &["push", "-q", "origin", "main"]);
    git(
        &env.work,
        &["push", "-q", "origin", "--delete", "feature-x"],
    );
    env.finish(&id, "first");
    let d = env.base_question(&id);
    // No provider reads a path, so it reads as deleted without merging.
    assert_eq!(d.options, vec!["move", "recheck", "park"]);
    env.answer(&id, &d, "move");
    let tree = env.at(&id, "second");
    assert_eq!(git(&tree, &["rev-parse", "HEAD~1"]), main);
    assert_eq!(own_commits(&tree, &main), vec!["t.txt"]);
    let t = env.ticket(&id);
    assert_eq!(t.bases["root"].name, "main");
    assert_eq!(t.lanes[0].base_sha.as_deref(), Some(main.as_str()));

    // A discard goes back to before the move: head, commit and name.
    env.now += 1_000;
    env.runner
        .restart(
            &id,
            Some("first"),
            None,
            Some(RestartMode::Discard),
            env.now,
        )
        .unwrap();
    let t = env.until(&id, "the restart", |t| t.restart.is_none());
    assert_eq!(t.bases["root"].name, "feature-x");
    assert_eq!(t.lanes[0].base_sha.as_deref(), Some(b1.as_str()));
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), b1);
}

#[test]
fn a_base_branch_the_origin_lacks_parks_at_the_cut() {
    let (mut env, _) = Env::new();
    let id = env.take(TicketBase::new(BaseKind::Branch, "nope", None));
    let t = env.until(&id, "the park", |t| {
        matches!(t.state, TicketState::Parked { .. })
    });
    let TicketState::Parked { reason } = &t.state else {
        unreachable!()
    };
    assert!(reason.contains("base nope is not a branch"), "{reason}");
}

#[test]
fn one_move_brings_up_every_lane_of_the_tree_and_asks_once() {
    let (mut env, b1) = Env::with_lanes(|_| {
        ["web", "docs"]
            .map(|l| format!("[[lanes]]\nname = \"{l}\"\npath = \"{l}\"\n"))
            .join("\n")
    });
    let id = env.take(branch_base());
    env.choose(&id, "web,docs");
    env.at(&id, "first");
    let t = env.ticket(&id);
    assert!(t.lanes.iter().all(|l| l.base_sha.as_deref() == Some(&b1)));
    let tree = t.lanes[0].worktree.parent().unwrap().to_path_buf();
    commit(&tree, "t.txt", "ticket\n");
    let tip = force_push(&env.work);
    env.finish(&id, "first");
    let d = env.base_question(&id);
    env.answer(&id, &d, "move");
    env.at(&id, "second");
    assert_eq!(own_commits(&tree, &tip), vec!["t.txt"]);
    let t = env.ticket(&id);
    assert!(
        t.lanes.iter().all(|l| l.base_sha.as_deref() == Some(&tip)),
        "{t:#?}"
    );
    assert_eq!(t.decisions.iter().filter(|d| d.name == "base").count(), 1);
}

/// Lanes `a` and `b`, each with a repository of its own holding a
/// `feature-x`, taken on it: the ticket, and the two checkouts where
/// "someone else" pushes.
fn two_lanes() -> (Env, String, PathBuf, PathBuf) {
    let mut works = Vec::new();
    let (mut env, _) = Env::with_lanes(|root| {
        ["a", "b"]
            .map(|l| {
                let (repo, work, _) = origin(root, l);
                works.push(work);
                format!(
                    "[[lanes]]\nname = \"{l}\"\npath = \"{l}\"\nrepo = \"{}\"\n",
                    repo.display()
                )
            })
            .join("\n")
    });
    let id = env.take_bases(&[("a", branch_base()), ("b", branch_base())]);
    env.choose(&id, "a,b");
    env.at(&id, "first");
    let b = works.pop().unwrap();
    (env, id, works.pop().unwrap(), b)
}

fn delete_base(work: &Path) {
    git(work, &["push", "-q", "origin", "--delete", "feature-x"]);
}

#[test]
fn an_answer_moves_only_the_lane_its_question_names() {
    let (mut env, id, a, b) = two_lanes();
    force_push(&a);
    delete_base(&b);
    env.finish(&id, "first");
    let d = env.base_question(&id);
    assert!(d.question.starts_with("second (a)"), "{}", d.question);
    env.answer(&id, &d, "move");
    let t = env.until(&id, "the question about b", |t| {
        t.pending_decisions()
            .iter()
            .any(|d| d.name == "base" && d.question.starts_with("second (b)"))
    });
    assert_eq!(t.bases["b"].name, "feature-x", "b was not asked yet");
    assert_eq!(t.bases["b"].leaving, None);
}

#[test]
fn a_withdrawn_questions_offer_is_not_taken_by_the_next_answer() {
    let (mut env, id, a, b) = two_lanes();
    delete_base(&a);
    env.finish(&id, "first");
    let d = env.base_question(&id);
    assert!(d.question.starts_with("second (a)"), "{}", d.question);
    env.answer(&id, &d, "park");
    env.until(&id, "the park", |t| {
        matches!(t.state, TicketState::Parked { .. })
    });
    git(&a, &["push", "-q", "origin", "feature-x"]);
    force_push(&b);
    env.now += 1_000;
    env.runner.resume(&id, env.now).unwrap();
    let d = env.base_question(&id);
    assert!(d.question.starts_with("second (b)"), "{}", d.question);
    env.answer(&id, &d, "move");
    env.at(&id, "second");
    let t = env.ticket(&id);
    assert_eq!(t.bases["a"].name, "feature-x", "{t:#?}");
}
