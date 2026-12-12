//! The section of a reviewer's feedback where each point of the owner's
//! notes is reported `done`, `not done` or `not checked`. Dispatch reads
//! it from a code review's files and summaries, and the app reads it from
//! a plan reviewer's round file to hold the round open, so the one
//! parser lives here, in the crate both depend on.

/// The title of the section, at any heading level and in any case.
pub const HEADING: &str = "Owner's notes";

/// How a reviewer found one point of the owner's notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteStatus {
    /// The work does what the point asks.
    Done,
    /// The work does not; a plan review's round is held open on it.
    NotDone,
    /// Not judged, with the reason; also any line whose status is not
    /// one of the three, so nothing drops out of sight.
    NotChecked,
}

impl NoteStatus {
    /// The word a line spells it with.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::NotDone => "not done",
            Self::NotChecked => "not checked",
        }
    }
}

/// One point of the owner's notes as a section reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteLine {
    /// The reviewer's number for the point: `N1`, `N2`, ...
    pub id: String,
    /// The reviewer, from the parenthesis after the id.
    pub by: Option<String>,
    pub status: NoteStatus,
    /// What follows the status; the whole line when it names none.
    pub text: String,
    /// The line as written, without its list marker.
    pub line: String,
}

/// A line's parts: id, tag, recognised status (if any) and text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNote {
    /// What precedes the first colon, less the tag; empty with no colon.
    pub id: String,
    /// The tag in parentheses after the id.
    pub by: Option<String>,
    /// None when the line spells none of the three.
    pub status: Option<NoteStatus>,
    /// What follows the status, or what follows the first colon when
    /// no status is recognised; the whole item when it has no colon.
    pub text: String,
}

/// `N1 (tag): done: text`, the tag optional; a line with no
/// recognisable status keeps its whole text after the id.
#[must_use]
pub fn parse_note_line(item: &str) -> ParsedNote {
    let item = item.trim();
    let Some((head, rest)) = item.split_once(':') else {
        return ParsedNote {
            id: String::new(),
            by: None,
            status: None,
            text: item.to_owned(),
        };
    };
    let (id, by) = match head.split_once(" (") {
        Some((id, tag)) => (id.trim(), Some(tag.trim_end_matches(')').trim().to_owned())),
        None => (head.trim(), None),
    };
    let rest = rest.trim();
    let lower = rest.to_ascii_lowercase();
    let status = [
        ("not done", NoteStatus::NotDone),
        ("not checked", NoteStatus::NotChecked),
        ("done", NoteStatus::Done),
    ]
    .into_iter()
    .find(|(w, _)| lower.starts_with(w) && rest[w.len()..].trim_start().starts_with(':'));
    match status {
        Some((w, status)) => ParsedNote {
            id: id.to_owned(),
            by,
            status: Some(status),
            text: rest[w.len()..].trim_start()[1..].trim().to_owned(),
        },
        None => ParsedNote {
            id: id.to_owned(),
            by,
            status: None,
            text: rest.to_owned(),
        },
    }
}

/// A list item's text, for `- `, `* ` and `1. ` lines.
#[must_use]
pub fn point_text(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
        return Some(rest.trim().to_owned());
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits > 0
        && let Some(rest) = line[digits..].strip_prefix(". ")
    {
        return Some(rest.trim().to_owned());
    }
    None
}

/// Whether `line` is a Markdown heading naming the section, at any
/// level.
#[must_use]
pub fn is_heading(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('#')
        && line
            .trim_start_matches('#')
            .trim()
            .eq_ignore_ascii_case(HEADING)
}

/// The list items of `text`'s owner's-notes section, at any heading
/// level, without their markers. The section runs to the next heading.
#[must_use]
pub fn section_items(text: &str) -> Vec<String> {
    let mut inside = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            inside = is_heading(t);
        } else if inside && let Some(item) = point_text(t) {
            out.push(item);
        }
    }
    out
}

/// The owner's-notes lines of a reviewer's file, a round file or a
/// summary: the items under its owner's-notes heading. A line whose
/// status is not one of the three reads as `NotChecked` with its whole
/// text.
#[must_use]
pub fn note_lines(text: &str) -> Vec<NoteLine> {
    section_items(text)
        .into_iter()
        .map(|item| {
            let n = parse_note_line(&item);
            match n.status {
                Some(status) => NoteLine {
                    id: n.id,
                    by: n.by,
                    status,
                    text: n.text,
                    line: item,
                },
                None => NoteLine {
                    id: n.id,
                    by: n.by,
                    status: NoteStatus::NotChecked,
                    text: item.clone(),
                    line: item,
                },
            }
        })
        .collect()
}

/// Whether `text`'s owner's-notes section reports any point `not done`:
/// what holds a plan review's round open whatever its first line says.
#[must_use]
pub fn any_not_done(text: &str) -> bool {
    note_lines(text)
        .iter()
        .any(|n| n.status == NoteStatus::NotDone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_not_done_reads_only_the_section_at_any_level_and_marker() {
        for text in [
            "No further feedback.\n\n## Owner's notes\n\n- N1 (r): not done: step 3\n",
            "x\n### owner's NOTES\n* N1 (r): not done: step 3\n",
            "x\n# Owner's notes\n1. N1: not done: step 3\n",
        ] {
            assert!(any_not_done(text), "{text}");
        }
        for text in [
            // Outside the section, or after the next heading.
            "- N1 (r): not done: step 3\n## Owner's notes\n- N1 (r): done: yes\n",
            "## Owner's notes\n- N1: done: yes\n## Points\n- N2: not done: no\n",
            // An empty section, and none at all.
            "No further feedback.\n\n## Owner's notes\n\n",
            "No further feedback.",
            // A `not checked` is never a hold.
            "## Owner's notes\n- N1 (r): not checked: cannot tell\n",
        ] {
            assert!(!any_not_done(text), "{text}");
        }
    }

    #[test]
    fn note_lines_parse_the_status_and_keep_unknown_lines() {
        let lines = note_lines("## Owner's notes\n- N1 (a): done: yes\n- N2 (b): maybe: hm\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].status, NoteStatus::Done);
        assert_eq!(lines[0].by.as_deref(), Some("a"));
        assert_eq!(lines[0].text, "yes");
        assert_eq!(lines[1].status, NoteStatus::NotChecked);
        assert_eq!(lines[1].text, "N2 (b): maybe: hm");
        assert_eq!(lines[1].line, "N2 (b): maybe: hm");
    }
}
