//! `dispatch check`: one pipeline file parsed and validated as a take
//! would, every problem listed, and nothing written. The rules that need
//! to know where the file lives (its name, the project it is stored
//! under) are here; the rest are [`Pipeline::check_with`]'s.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::pipeline::{Pipeline, Report, Source, env_sets};
use crate::store::DataDir;

/// One file to check, and the project it is stored under when it was
/// named by project rather than by path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub path: PathBuf,
    pub project: Option<String>,
}

/// The files `arg` names. A path (it holds a `/` or ends in `.toml`) is
/// one file, read where it is. A project name is its pipeline and its
/// pull-request pipeline in the data directory, whichever exist.
pub fn resolve(data: &DataDir, arg: &str) -> Result<Vec<Target>> {
    let toml = Path::new(arg)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
    if arg.contains('/') || toml {
        return Ok(vec![Target {
            path: PathBuf::from(arg),
            project: None,
        }]);
    }
    let targets: Vec<Target> = [data.pipeline(arg), data.pr_pipeline(arg)]
        .into_iter()
        .filter(|p| p.exists())
        .map(|path| Target {
            path,
            project: Some(arg.to_owned()),
        })
        .collect();
    if targets.is_empty() {
        bail!(
            "no pipeline for {arg} at {} or {}",
            data.pipeline(arg).display(),
            data.pr_pipeline(arg).display()
        );
    }
    Ok(targets)
}

/// Reads the file at `target` and returns its report; a file that cannot
/// be read is the report's one error.
#[must_use]
pub fn check_path(target: &Target) -> Report {
    match std::fs::read_to_string(&target.path) {
        Ok(text) => check_file(target, &text),
        Err(e) => Report {
            errors: vec![format!("cannot read {}: {e}", target.path.display())],
            warnings: Vec::new(),
        },
    }
}

/// Returns the report for `text`, the contents of `target`: the
/// pipeline's own rules, then the ones a take of it adds for its name and
/// its project. A take
/// also refuses a worktree root its host's shells would split
/// (`shell_unsafe`); that depends on the host, so it is not checked here.
#[must_use]
pub fn check_file(target: &Target, text: &str) -> Report {
    Pipeline::check_with(text, |p| {
        let mut errors = Vec::new();
        let file = target
            .path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let by_name = file.ends_with(".pr.toml");
        let pull_request = p.source == Source::PullRequest;
        if by_name && !pull_request {
            errors.push(format!(
                "{file} is a pull-request pipeline by its name but its source is kind = {:?}",
                kind(&p.source)
            ));
        } else if !by_name && pull_request {
            errors.push(format!(
                "{file} is not a pull-request pipeline by its name (that is <project>.pr.toml) but its source is kind = \"pull-request\""
            ));
        }
        if let Some(project) = &target.project
            && p.project.name != *project
        {
            errors.push(format!(
                "the pipeline file names project {:?}, not {project:?}",
                p.project.name
            ));
        }
        errors
    })
}

/// Each environment set the pipeline in `text` names, once, with the
/// first stage that names it: a set on an operator a stage runs (its
/// `operator`, `review`, `reviewers` and `implementer`, and the policy's
/// `rebaser` and `fixer`), or on the stage itself, a command gate's
/// included. These are the sets the runner asks Switchboard to attach,
/// which it attaches only when they are granted to the runner. A file
/// that does not parse names none; its report already says why.
#[must_use]
pub fn named_sets(text: &str) -> Vec<(String, String)> {
    let Ok(p) = toml::from_str::<Pipeline>(text) else {
        return Vec::new();
    };
    let mut named: Vec<(String, String)> = Vec::new();
    for stage in &p.stages {
        let operators = stage
            .operator
            .iter()
            .chain(&stage.review)
            .chain(&stage.reviewers)
            .chain(&stage.implementer)
            .chain(&p.policy.rebaser)
            .chain(&p.policy.fixer);
        let sets = operators
            .flat_map(|o| env_sets(p.operators.get(o), Some(stage)))
            .chain(env_sets(None, Some(stage)));
        for set in sets {
            if !named.iter().any(|(s, _)| *s == set) {
                named.push((set, stage.name.clone()));
            }
        }
    }
    named
}

/// The warnings for `named` (from [`named_sets`]) against the runner's
/// grants: one line per set not granted, or, when the grants could not
/// be learned, one line saying the sets were not checked. Never a guess.
/// `grants` is asked only when the file names a set.
pub fn grant_warnings(
    named: &[(String, String)],
    grants: impl FnOnce() -> Result<Vec<String>, String>,
) -> Vec<String> {
    if named.is_empty() {
        return Vec::new();
    }
    match grants() {
        Ok(granted) => named
            .iter()
            .filter(|(set, _)| !granted.contains(set))
            .map(|(set, stage)| {
                format!(
                    "environment set {set} is named by stage {stage} but is not granted to the \
                     Dispatch runner; in the setup window run: switchboard-env grant --runner {set}"
                )
            })
            .collect(),
        Err(why) => vec![format!(
            "the runner's environment grants could not be read ({why}), so this \
             pipeline's sets were not checked"
        )],
    }
}

/// The set names granted to the Dispatch runner, asked of Switchboard
/// with `env.runner`; the error says why they could not be learned (no
/// socket, no runner record, or an app too old to answer).
pub fn runner_grants(port: &mut dyn crate::port::Port) -> Result<Vec<String>, String> {
    let request = switchboard_control::Request::new(
        switchboard_control::op_id("dispatch-check"),
        switchboard_control::Body::EnvRunner,
    );
    match port.call(&request) {
        Ok(switchboard_control::Reply::EnvRunner { sets: Some(sets) }) => Ok(sets),
        Ok(switchboard_control::Reply::EnvRunner { sets: None }) => {
            Err("Switchboard has no Dispatch runner record".into())
        }
        Ok(switchboard_control::Reply::Failed { reason }) => Err(format!("Switchboard: {reason}")),
        Ok(other) => Err(format!("Switchboard answered {}", reply_kind(&other))),
        Err(e) => Err(format!("the control socket: {e}")),
    }
}

fn reply_kind(reply: &switchboard_control::Reply) -> String {
    serde_json::to_value(reply)
        .ok()
        .and_then(|v| v.get("reply")?.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// `check_path`'s report plus [`grant_warnings`] for the file's sets.
#[must_use]
pub fn check_path_with_grants(
    target: &Target,
    grants: impl FnOnce() -> Result<Vec<String>, String>,
) -> Report {
    let mut report = check_path(target);
    if let Ok(text) = std::fs::read_to_string(&target.path) {
        report
            .warnings
            .extend(grant_warnings(&named_sets(&text), grants));
    }
    report
}

/// A source's `kind` as the file spells it.
fn kind(source: &Source) -> &'static str {
    match source {
        Source::Github { .. } => "github",
        Source::TaskFile { .. } => "task-file",
        Source::Manual => "manual",
        Source::PullRequest => "pull-request",
    }
}

/// `report` for the file at `path`, as `dispatch check` prints it: the
/// path, each problem indented under it, and a count; `<path>: ok` when
/// there is nothing to say.
#[must_use]
pub fn render(path: &Path, report: &Report) -> String {
    if report.errors.is_empty() && report.warnings.is_empty() {
        return format!("{}: ok", path.display());
    }
    let mut out = vec![path.display().to_string()];
    for (label, items) in [("error", &report.errors), ("warning", &report.warnings)] {
        for item in items {
            let mut rows = item.lines();
            if let Some(first) = rows.next() {
                out.push(format!("  {label}: {first}"));
            }
            out.extend(rows.map(|row| format!("    {row}")));
        }
    }
    let warnings = count(report.warnings.len(), "warning");
    out.push(if report.errors.is_empty() {
        format!("ok, {warnings}")
    } else {
        format!("{}, {warnings}", count(report.errors.len(), "error"))
    });
    out.join("\n")
}

fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GITHUB: &str = "kind = \"github\"\nrepo = \"o/r\"\nlabel = \"dispatch\"\n";

    /// A small file whose `[source]` table is `source` and whose project
    /// is `project`.
    fn file(project: &str, source: &str) -> String {
        format!(
            "version = 1\n\n[project]\nname = \"{project}\"\nroot = \"/r\"\n\
             space = \"Dispatch\"\n\n[source]\n{source}\n[[lanes]]\nname = \"repo\"\n\
             path = \".\"\n\n[[stages]]\nname = \"inspect\"\n\
             gate = {{ kind = \"human\", decision = \"inspect\" }}\n"
        )
    }

    /// The one warning `file`'s lone gate draws: nothing after it reads
    /// a note on its `proceed`.
    const INSPECT_NOTE: &str = "stage inspect: a note on `proceed` is refused (no later stage reads it or reviews the work); give the gate's note to a stage with {decisions.inspect.note}";

    /// `file`'s report with no error: only its gate's note warning.
    fn clean() -> Report {
        Report {
            errors: Vec::new(),
            warnings: vec![INSPECT_NOTE.to_owned()],
        }
    }

    fn at(path: &str) -> Target {
        Target {
            path: PathBuf::from(path),
            project: None,
        }
    }

    #[test]
    fn the_file_name_and_the_source_kind_agree() {
        let github = file("Orchard", GITHUB);
        let pr = file("Orchard", "kind = \"pull-request\"\n");
        let manual = file("Orchard", "kind = \"manual\"\n");
        assert_eq!(check_file(&at("Orchard.toml"), &github), clean());
        assert_eq!(check_file(&at("Orchard.pr.toml"), &pr), clean());
        assert_eq!(check_file(&at("Orchard.held.toml"), &github), clean());
        assert_eq!(check_file(&at("Orchard.toml"), &manual), clean());
        // A warning, not an error: the report still reads ok.
        assert_eq!(
            render(Path::new("Orchard.toml"), &clean()),
            format!("Orchard.toml\n  warning: {INSPECT_NOTE}\nok, 1 warning")
        );
        assert_eq!(
            check_file(&at("p/Orchard.pr.toml"), &github).errors,
            [
                "Orchard.pr.toml is a pull-request pipeline by its name but its source is kind = \"github\""
            ]
        );
        assert_eq!(
            check_file(&at("Orchard.toml"), &pr).errors,
            [
                "Orchard.toml is not a pull-request pipeline by its name (that is <project>.pr.toml) but its source is kind = \"pull-request\""
            ]
        );
    }

    #[test]
    fn the_project_name_is_checked_only_when_named_by_project() {
        let text = file("Pear", GITHUB);
        let by_project = Target {
            path: PathBuf::from("/d/pipelines/Orchard.toml"),
            project: Some("Orchard".into()),
        };
        assert_eq!(
            check_file(&by_project, &text).errors,
            ["the pipeline file names project \"Pear\", not \"Orchard\""]
        );
        assert_eq!(check_file(&at("/d/pipelines/Orchard.toml"), &text), clean());
    }

    #[test]
    fn a_project_names_the_files_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::new(dir.path());
        let e = resolve(&data, "Orchard").unwrap_err().to_string();
        assert!(
            e.contains(&data.pipeline("Orchard").display().to_string()),
            "{e}"
        );
        assert!(
            e.contains(&data.pr_pipeline("Orchard").display().to_string()),
            "{e}"
        );
        std::fs::create_dir_all(dir.path().join("pipelines")).unwrap();
        std::fs::write(data.pipeline("Orchard"), "").unwrap();
        let paths = |ts: Vec<Target>| ts.into_iter().map(|t| t.path).collect::<Vec<_>>();
        assert_eq!(
            paths(resolve(&data, "Orchard").unwrap()),
            [data.pipeline("Orchard")]
        );
        std::fs::write(data.pr_pipeline("Orchard"), "").unwrap();
        let targets = resolve(&data, "Orchard").unwrap();
        assert!(
            targets
                .iter()
                .all(|t| t.project.as_deref() == Some("Orchard"))
        );
        assert_eq!(
            paths(targets),
            [data.pipeline("Orchard"), data.pr_pipeline("Orchard")]
        );
        // A path is read where it is, whatever the data directory holds.
        assert_eq!(resolve(&data, "x/Orchard").unwrap(), [at("x/Orchard")]);
        assert_eq!(
            resolve(&data, "Orchard.toml").unwrap(),
            [at("Orchard.toml")]
        );
    }

    /// The examples are copied to other machines as they are, so each
    /// one is checked the way `dispatch check` checks it: no error and
    /// no key the parser drops. A new example is picked up by the glob.
    #[test]
    fn every_example_in_pipelines_examples_checks_clean() {
        let dir = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pipelines/examples"
        ));
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "toml") {
                continue;
            }
            let report = check_path(&Target {
                path: path.clone(),
                project: None,
            });
            assert_eq!(report.errors, Vec::<String>::new(), "{}", path.display());
            // A gate with nothing after it to read a note is the one
            // warning an example may draw: `dispatch check` tells the
            // owner where a note would be refused.
            assert!(
                report
                    .warnings
                    .iter()
                    .all(|w| w.contains("is refused (no later stage reads it")),
                "{}: {:?}",
                path.display(),
                report.warnings
            );
            // No later stage names the inspect gate's or the tried gate's
            // note and no code review follows either, but a `proceed` or
            // `done` with an agent stage after it (`try`, and in Orchard
            // `pr`) is read at the top of that stage's prompt. A pull
            // request ticket's `tried` has no agent stage after it.
            if path.ends_with("Orchard.toml") {
                assert_eq!(report.warnings, Vec::<String>::new());
            }
            if path.ends_with("Orchard.pr.toml") {
                assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
                assert!(report.warnings[0].starts_with("stage tried: a note on `done`"));
            }
            checked += 1;
        }
        assert!(checked >= 3, "only {checked} examples found");
    }

    /// `file` with an agent stage whose operator names `dev` and a
    /// command gate stage that names `prod`.
    fn with_sets() -> String {
        format!(
            "{}\n[operators.worker]\nkind = \"claude\"\nenv = [\"dev\"]\n\n\
             [[stages]]\nname = \"build\"\noperator = \"worker\"\nprompt = \"go\"\n\n\
             [[stages]]\nname = \"deploy\"\nenv = [\"prod\"]\n\
             gate = {{ kind = \"command\", argv = [\"make\", \"deploy\"], in = \"root\" }}\n",
            file("Orchard", GITHUB)
        )
    }

    #[test]
    fn a_set_the_runner_is_not_granted_is_one_warning_naming_the_grant() {
        let named = named_sets(&with_sets());
        assert_eq!(
            named,
            [
                ("dev".to_owned(), "build".to_owned()),
                ("prod".to_owned(), "deploy".to_owned())
            ]
        );
        assert_eq!(
            grant_warnings(&named, || Ok(vec!["dev".into()])),
            [
                "environment set prod is named by stage deploy but is not granted to the \
                 Dispatch runner; in the setup window run: switchboard-env grant --runner prod"
            ]
        );
        assert_eq!(
            grant_warnings(&named, || Ok(vec!["prod".into(), "dev".into()])),
            Vec::<String>::new()
        );
        assert_eq!(
            grant_warnings(&named, || Err("there is no Dispatch runner record".into())),
            [
                "the runner's environment grants could not be read (there is no Dispatch \
                 runner record), so this pipeline's sets were not checked"
            ]
        );
        // The file's own report has no error, so the exit code is untouched.
        assert_eq!(
            check_file(&at("Orchard.toml"), &with_sets()).errors,
            Vec::<String>::new()
        );
    }

    /// Answers every request with the one reply it holds.
    struct Answers(std::io::Result<switchboard_control::Reply>);
    impl crate::port::Port for Answers {
        fn call(
            &mut self,
            request: &switchboard_control::Request,
        ) -> std::io::Result<switchboard_control::Reply> {
            assert_eq!(request.body, switchboard_control::Body::EnvRunner);
            match &self.0 {
                Ok(reply) => Ok(reply.clone()),
                Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
            }
        }
    }

    #[test]
    fn the_runners_grants_are_read_or_the_reason_is_given() {
        use switchboard_control::Reply;
        let ask = |reply| runner_grants(&mut Answers(reply));
        assert_eq!(
            ask(Ok(Reply::EnvRunner {
                sets: Some(vec!["dev".into()])
            })),
            Ok(vec!["dev".to_owned()])
        );
        assert_eq!(
            ask(Ok(Reply::EnvRunner { sets: None })),
            Err("Switchboard has no Dispatch runner record".to_owned())
        );
        // An older app does not know the query and says so.
        let old = ask(Ok(Reply::failed("unknown variant `env.runner`")));
        assert!(old.unwrap_err().contains("env.runner"));
        let down = ask(Err(std::io::Error::from(std::io::ErrorKind::NotFound)));
        assert!(down.unwrap_err().starts_with("the control socket"));
    }

    #[test]
    fn a_pipeline_naming_no_sets_asks_nothing() {
        let named = named_sets(&file("Orchard", GITHUB));
        assert!(named.is_empty());
        let warnings = grant_warnings(&named, || panic!("the grants were asked for"));
        assert!(warnings.is_empty());
    }

    #[test]
    fn a_report_is_rendered_with_its_counts() {
        let report = Report {
            errors: vec!["one".into(), "two\nsecond line".into()],
            warnings: vec!["stages[0].gates is not a key the parser keeps".into()],
        };
        assert_eq!(
            render(Path::new("pipelines/P.toml"), &report),
            "pipelines/P.toml\n  error: one\n  error: two\n    second line\n  \
             warning: stages[0].gates is not a key the parser keeps\n2 errors, 1 warning"
        );
        assert_eq!(
            render(Path::new("P.toml"), &Report::default()),
            "P.toml: ok"
        );
        let warned = Report {
            errors: Vec::new(),
            warnings: vec!["x is not a key the parser keeps".into()],
        };
        assert_eq!(
            render(Path::new("P.toml"), &warned),
            "P.toml\n  warning: x is not a key the parser keeps\nok, 1 warning"
        );
    }
}
