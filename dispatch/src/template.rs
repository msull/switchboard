//! Templates for prompts and agent operators' `args`: `{name}` and
//! `{a.b}` fields filled from a map, the rest left as written. Commands
//! never go through this; their values travel as environment variables.

use std::collections::{BTreeMap, BTreeSet};

/// The values a prompt or an operator's arg may name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vars(pub BTreeMap<String, String>);

impl Vars {
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.0.insert(key.into(), value.into());
        self
    }

    /// Fill `template`. A field with no value stays as written, so a
    /// missing input is visible in the prompt rather than silently blank.
    #[must_use]
    pub fn render(&self, template: &str) -> String {
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            match after.find('}') {
                Some(end) if is_field(&after[..end]) => {
                    let key = &after[..end];
                    if let Some(value) = self.0.get(key) {
                        out.push_str(value);
                    } else {
                        out.push('{');
                        out.push_str(key);
                        out.push('}');
                    }
                    rest = &after[end + 1..];
                }
                _ => {
                    out.push('{');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// `render`, refused when `template` names a `{decisions.X}` or
    /// `{decisions.X.note}` that has no value. Every decision a gate of
    /// the pipeline asks is set (empty while unanswered), so a missing
    /// one means a runner older than the pipeline file, and the prompt
    /// would reach the agent with the field as written. The template is
    /// checked, never the output, so a value that holds `{decisions.x}`
    /// cannot trip it. Other families keep `render`'s rule: their keys
    /// are set only where they apply.
    pub fn render_checked(&self, template: &str) -> anyhow::Result<String> {
        for name in decision_names(template) {
            for key in [
                format!("decisions.{name}"),
                format!("decisions.{name}.note"),
            ] {
                if !self.0.contains_key(&key) && template.contains(&format!("{{{key}}}")) {
                    anyhow::bail!(
                        "{{{key}}} was not set for this render: the runner is older than the pipeline file (restart it: dispatch runner restart)"
                    );
                }
            }
        }
        Ok(self.render(template))
    }
}

fn is_field(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Each field `text` names: exactly those [`Vars::render`] would look up.
#[must_use]
pub fn field_names(text: &str) -> BTreeSet<&str> {
    text.split('{')
        .skip(1)
        .filter_map(|rest| rest.split_once('}'))
        .map(|(field, _)| field)
        .filter(|field| is_field(field))
        .collect()
}

/// Each input `text` names, as `{inputs.X}` (no stage) or
/// `{inputs.S.X}` (stage `S`), leaving out `{inputs.S.commit}`, which
/// is a commit and not a file.
#[must_use]
pub fn input_names(text: &str) -> BTreeSet<(Option<String>, String)> {
    input_fields(text)
        .filter_map(|field| match field.split_once('.') {
            None => Some((None, field.to_owned())),
            Some((stage, name)) if !name.contains('.') && name != "commit" => {
                Some((Some(stage.to_owned()), name.to_owned()))
            }
            Some(_) => None,
        })
        .collect()
}

/// The stage of each `{inputs.S.commit}` `text` names.
#[must_use]
pub fn commit_stages(text: &str) -> BTreeSet<String> {
    input_fields(text)
        .filter_map(|field| field.strip_suffix(".commit"))
        .filter(|stage| !stage.is_empty() && !stage.contains('.'))
        .map(str::to_owned)
        .collect()
}

/// Each decision `text` names, as `{decisions.X}` (its answer) or
/// `{decisions.X.note}` (the note given with it).
#[must_use]
pub fn decision_names(text: &str) -> BTreeSet<String> {
    fields(text, "{decisions.")
        .map(|field| field.strip_suffix(".note").unwrap_or(field))
        .filter(|name| !name.is_empty() && !name.contains('.'))
        .map(str::to_owned)
        .collect()
}

/// Each decision whose note `text` names, as `{decisions.X.note}`;
/// `{decisions.X}` alone is the answer, not the note.
#[must_use]
pub fn note_names(text: &str) -> BTreeSet<String> {
    fields(text, "{decisions.")
        .filter_map(|field| field.strip_suffix(".note"))
        .filter(|name| !name.is_empty() && !name.contains('.'))
        .map(str::to_owned)
        .collect()
}

/// What follows `inputs.` in each well-formed `{inputs.…}` field.
fn input_fields(text: &str) -> impl Iterator<Item = &str> {
    fields(text, "{inputs.")
}

/// What follows `open` in each well-formed field that starts with it.
fn fields<'a>(text: &'a str, open: &'static str) -> impl Iterator<Item = &'a str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        loop {
            let start = rest.find(open)?;
            let after = &rest[start + open.len()..];
            let end = after.find('}')?;
            let field = &after[..end];
            rest = &after[end..];
            if is_field(field) {
                return Some(field);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_fill_and_the_rest_stays() {
        let mut vars = Vars::default();
        vars.set("issue.number", "7").set("notes", "/n.md");
        assert_eq!(
            vars.render(
                "Issue #{issue.number}: write to {notes}; keep {unknown} and { spaced } and {}"
            ),
            "Issue #7: write to /n.md; keep {unknown} and { spaced } and {}"
        );
        assert_eq!(vars.render("no fields"), "no fields");
        assert_eq!(vars.render("{notes"), "{notes");
    }

    #[test]
    fn field_names_are_the_ones_render_would_fill() {
        let text =
            r#"{ticket}: {issue.ref} {} { x } {{stage}} {"model": "a", "b": {}} {a {lane} {open"#;
        let names = field_names(text);
        assert_eq!(
            names,
            BTreeSet::from(["issue.ref", "lane", "stage", "ticket"])
        );
        let mut vars = Vars::default();
        for name in names {
            vars.set(name, "v");
        }
        assert_eq!(
            vars.render(text),
            r#"v: v {} { x } {v} {"model": "a", "b": {}} {a v {open"#
        );
    }

    #[test]
    fn render_checked_refuses_only_an_unset_decision() {
        let mut vars = Vars::default();
        vars.set("decisions.lead", "")
            .set("decisions.lead.note", "keep {decisions.x} as written");
        let err = vars.render_checked("Use {decisions.nope}.").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("{decisions.nope} was not set for this render"),
            "{err}"
        );
        let err = vars.render_checked("{decisions.nope.note}").unwrap_err();
        assert!(
            err.to_string().starts_with("{decisions.nope.note}"),
            "{err}"
        );
        assert_eq!(
            vars.render_checked("[{decisions.lead}] {decisions.lead.note} {lane.x}")
                .unwrap(),
            "[] keep {decisions.x} as written {lane.x}"
        );
    }

    #[test]
    fn input_names_finds_both_forms_and_skips_commits() {
        let names = input_names(
            "Use {inputs.personas} and {inputs.try-setup.personas}; at {inputs.deploy.commit}; {inputs.} {issue.title} {inputs.bad name}",
        );
        assert_eq!(
            names,
            BTreeSet::from([
                (None, "personas".to_owned()),
                (Some("try-setup".to_owned()), "personas".to_owned()),
            ])
        );
    }

    #[test]
    fn decision_names_finds_answers_and_notes() {
        assert_eq!(
            decision_names(
                "{decisions.a} and {decisions.a-b.note}; {inputs.x} {decisions.} {decisions..note} {decisions.c.d} {decisions.bad name} {decisions.e"
            ),
            BTreeSet::from(["a".to_owned(), "a-b".to_owned()])
        );
    }

    #[test]
    fn note_names_finds_only_notes() {
        assert_eq!(
            note_names(
                "{decisions.a} and {decisions.a-b.note}; {decisions..note} {decisions.c.d.note}"
            ),
            BTreeSet::from(["a-b".to_owned()])
        );
    }

    #[test]
    fn commit_stages_finds_only_commits() {
        assert_eq!(
            commit_stages(
                "Use {inputs.personas} and {inputs.try-setup.personas}; at {inputs.deploy.commit}; {inputs.} {issue.title} {inputs.bad name}",
            ),
            BTreeSet::from(["deploy".to_owned()])
        );
    }
}
