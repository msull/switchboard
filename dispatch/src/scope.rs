//! The owner's note on a fix answer, read as the fix pass's scope: which
//! of a round's numbered points it passes to the fixer, and which files
//! outside the reviewed diff it lets a fix commit touch. Pure: no I/O.
//!
//! The reading is deliberately narrow. A note that names point numbers
//! plainly selects them; anything doubtful passes every point, and the
//! note still reaches the fixer verbatim, so a misread never hides a
//! point the owner meant to keep. A file is allowed only when a clause
//! with no negative word names it, so "do not touch the changelog"
//! allows nothing.

use std::collections::BTreeSet;

/// Which of a round's points a fix note passes to the fixer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Every open point: the note names none, or reading it is in doubt.
    Whole,
    /// These point numbers, ascending, and no other.
    Selected(Vec<u32>),
}

/// Words that turn the numbers after them, in their clause, into points
/// to leave out, and that keep a clause from allowing a file.
const NEGATIVE: &[&str] = &[
    "skip",
    "skipping",
    "except",
    "excepting",
    "not",
    "ignore",
    "ignoring",
    "leave",
    "leaving",
    "exclude",
    "excluding",
    "without",
    "drop",
    "dropping",
    "don't",
    "dont",
    "never",
];

/// The words of `NEGATIVE` that set an object aside, as in "skip the
/// naming ones": `sends_back` lets a plain ask past one.
const SETS_ASIDE: &[&str] = &[
    "skip",
    "skipping",
    "ignore",
    "ignoring",
    "leave",
    "leaving",
    "exclude",
    "excluding",
    "drop",
    "dropping",
];

/// Words that make a clause's numbers doubtful.
const DOUBT: &[&str] = &["maybe", "or", "perhaps", "possibly"];

/// A clause's first word that marks its bare numbers as point numbers,
/// as in "take 1, 3 and 5", when the rest of the clause is only numbers
/// and `JOINERS`. The overlap with `NEGATIVE` is on purpose: a negative
/// verb also opens a points clause ("skip 2 and 4").
const VERBS: &[&str] = &[
    "take", "fix", "address", "handle", "only", "skip", "ignore", "leave", "exclude", "drop",
];

/// Words that ask for a closed point, named by id, to be fixed.
const ASKS: &[&str] = &["address", "fix", "handle", "take"];

/// Words that may sit between the numbers of a verb-opened clause, or
/// between a verb from `ASKS` and a point id.
const JOINERS: &[&str] = &["and", "also", "just", "&"];

/// The points `note` selects of a round with `count` open points,
/// numbered from 1. Numbers beyond `count` are dropped.
#[must_use]
pub fn selected(note: &str, count: u32) -> Selection {
    let mut positive = BTreeSet::new();
    let mut negative = BTreeSet::new();
    let mut every = false;
    for clause in clauses(&note.to_lowercase()) {
        let ws = words(&clause);
        if !names_points(&ws) {
            continue;
        }
        let numbered = ws.iter().any(|w| numbers(w).is_some());
        if numbered && (clause.contains('?') || ws.iter().any(|w| DOUBT.contains(&w.as_str()))) {
            return Selection::Whole;
        }
        let mut neg = false;
        for w in &ws {
            if NEGATIVE.contains(&w.as_str()) {
                if neg && numbered {
                    // "not not 2": a doubled negative is not read.
                    return Selection::Whole;
                }
                neg = true;
            } else if matches!(w.as_str(), "everything" | "all") && !neg {
                every = true;
            } else if let Some(ns) = numbers(w) {
                let set = if neg { &mut negative } else { &mut positive };
                set.extend(ns.into_iter().filter(|n| (1..=count).contains(n)));
            }
        }
    }
    if every && !positive.is_empty() {
        return Selection::Whole;
    }
    let chosen: Vec<u32> = if positive.is_empty() {
        if negative.is_empty() {
            return Selection::Whole;
        }
        (1..=count).filter(|n| !negative.contains(n)).collect()
    } else {
        positive.difference(&negative).copied().collect()
    };
    if chosen.is_empty() || u32::try_from(chosen.len()).ok() == Some(count) {
        Selection::Whole
    } else {
        Selection::Selected(chosen)
    }
}

/// The numbers above `count` that `note` names in clauses about points,
/// ascending and without repeats. Doubt and negatives do not matter
/// here, so unlike `selected` this reads past `DOUBT` words and a
/// trailing `?`: "take 1, 12 or maybe 3" still names 12, which no round
/// of 10 points has.
#[must_use]
pub fn beyond(note: &str, count: u32) -> Vec<u32> {
    let mut out = BTreeSet::new();
    for clause in clauses(&note.to_lowercase()) {
        let ws: Vec<String> = words(&clause)
            .iter()
            .map(|w| w.trim_end_matches('?').to_owned())
            .filter(|w| !DOUBT.contains(&w.as_str()))
            .collect();
        if !names_points(&ws) {
            continue;
        }
        for w in &ws {
            if let Some(ns) = numbers(w) {
                out.extend(ns.into_iter().filter(|n| *n > count));
            }
        }
    }
    out.into_iter().collect()
}

/// Whether `note` names no number at all: no word of it, split at
/// whitespace, `,` and `;`, holds an ASCII digit unless it is a point id
/// such as `r1/lint-2`. Stricter than `selected` and `beyond`, which
/// read numbers only in clauses about points: "skip 2, it is wrong",
/// "only point no.2" and "fix point(2)" name numbers a person reads as
/// points, though neither function sees them.
#[must_use]
pub fn names_no_number(note: &str) -> bool {
    note.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .all(|w| is_point_id(bare(w)) || !w.contains(|c: char| c.is_ascii_digit()))
}

/// Whether `note` asks for the closed point `id` to be fixed after all:
/// in one clause, `id` follows a verb from `ASKS` with only point ids
/// and `JOINERS` between, and no negative word reaches the verb. `but`,
/// or `also` after a comma, ends any negative's reach. A word of
/// `SETS_ASIDE` reaches only past what it sets aside, so a `,` or `and`
/// after that ends it too; "do not", "no" and the rest reach on, as in
/// "do not, under any circumstances, fix". A clause with a `?` asks
/// nothing. Naming an id is not enough, since "leave r1/lint-2
/// skipped" confirms the skip.
#[must_use]
pub fn sends_back(note: &str, id: &str) -> bool {
    clauses(note).iter().any(|clause| {
        if clause.contains('?') {
            return false;
        }
        let (mut barred, mut asking, mut comma) = (false, false, false);
        // A `SETS_ASIDE` word in reach, and whether its object was read.
        let mut aside: Option<bool> = None;
        for token in clause.split_whitespace() {
            let word = bare(token);
            let lower = word.to_lowercase();
            if lower == "but" || (lower == "also" && comma) {
                (barred, asking, aside) = (false, false, None);
            } else if SETS_ASIDE.contains(&lower.as_str()) {
                (asking, aside) = (false, Some(false));
            } else if lower == "no" || NEGATIVE.contains(&lower.as_str()) {
                (barred, asking) = (true, false);
            } else {
                if aside == Some(true) && (comma || lower == "and") {
                    aside = None;
                }
                if ASKS.contains(&lower.as_str()) {
                    asking = !barred && aside.is_none();
                } else if asking && word == id {
                    return true;
                } else if !is_point_id(word) && !JOINERS.contains(&lower.as_str()) {
                    asking = false;
                }
                if let Some(object) = &mut aside {
                    *object |= !JOINERS.contains(&lower.as_str());
                }
            }
            comma = token.ends_with(',');
        }
        false
    })
}

/// A word without the punctuation around it.
fn bare(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric())
}

/// Whether a word is a point id: `r1/lint-2`, or `a1/r2/style-1` for a
/// carried one.
fn is_point_id(word: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some((rounds, point)) = word.rsplit_once('/') else {
        return false;
    };
    rounds
        .split('/')
        .all(|r| r.strip_prefix(['r', 'a']).is_some_and(digits))
        && point
            .rsplit_once('-')
            .is_some_and(|(name, n)| !name.is_empty() && digits(n))
}

/// The words of `note` shaped like a file or directory, from clauses
/// with no negative word (as `allows` reads them), in the note's order
/// and without repeats. Only the shape is read, since the fix commit's
/// files do not exist yet: a word ending in `/`, a dot file such as
/// `.gitignore`, or a name with an extension that holds a letter. An
/// extensionless name such as `Makefile` looks like prose and is left
/// out, though `allows` may still let a fix touch it.
#[must_use]
pub fn named_files(note: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for clause in clauses(note) {
        let ws = words(&clause);
        if ws
            .iter()
            .any(|w| NEGATIVE.contains(&w.to_lowercase().as_str()))
        {
            continue;
        }
        for w in ws {
            if file_shaped(&w) && !out.contains(&w) {
                out.push(w);
            }
        }
    }
    out
}

/// Whether a word reads as a path: see `named_files`.
fn file_shaped(w: &str) -> bool {
    if w.contains("://") || matches!(w.to_lowercase().as_str(), "e.g" | "i.e") {
        return false;
    }
    if w.len() > 1 && w.ends_with('/') {
        return true;
    }
    let last = w.rsplit('/').next().unwrap_or(w);
    if last.starts_with('.') && last.chars().any(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    last.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
    })
}

/// Whether a clause's words name points: a `point` word, `everything`
/// or `all`, or a verb from `VERBS` followed only by numbers,
/// negatives and `JOINERS`.
fn names_points(ws: &[String]) -> bool {
    ws.iter()
        .any(|w| w.starts_with("point") || matches!(w.as_str(), "everything" | "all"))
        || ws.split_first().is_some_and(|(first, rest)| {
            VERBS.contains(&first.as_str())
                && rest.iter().all(|w| {
                    numbers(w).is_some()
                        || NEGATIVE.contains(&w.as_str())
                        || JOINERS.contains(&w.as_str())
                })
        })
}

/// Whether `note` lets a fix commit touch `path`: a clause with no
/// negative word names the path, its file name, or a directory prefix
/// of it ending in `/`, as a whole word. A bare file name counts only
/// when no other file of `made` has it, so "touch mod.rs" cannot allow
/// a second `mod.rs` the owner did not mean.
#[must_use]
pub fn allows(note: &str, path: &str, made: &[String]) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let unique = made
        .iter()
        .filter(|f| f.rsplit('/').next() == Some(name))
        .count()
        <= 1;
    clauses(note).iter().any(|clause| {
        let ws = words(clause);
        if ws
            .iter()
            .any(|w| NEGATIVE.contains(&w.to_lowercase().as_str()))
        {
            return false;
        }
        ws.iter().any(|w| {
            w == path
                || (unique && w == name)
                || (w.ends_with('/') && w.len() > 1 && path.starts_with(w.as_str()))
        })
    })
}

/// The files of `made` that are neither in `reviewed` nor allowed by
/// `note`, in `made`'s order.
#[must_use]
pub fn outside(made: &[String], reviewed: &[String], note: Option<&str>) -> Vec<String> {
    made.iter()
        .filter(|f| !reviewed.contains(f) && !note.is_some_and(|n| allows(n, f, made)))
        .cloned()
        .collect()
}

/// A note's clauses: split at `;`, newlines, and a `.` that ends a
/// sentence (one before whitespace or the end), so `c.rs` stays whole.
fn clauses(note: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = note.chars().peekable();
    while let Some(c) = chars.next() {
        let ends = match c {
            ';' | '\n' => true,
            '.' => chars.peek().is_none_or(|n| n.is_whitespace()),
            _ => false,
        };
        if ends {
            out.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    out.push(current);
    out.into_iter().filter(|c| !c.trim().is_empty()).collect()
}

/// A clause's words, split at whitespace and commas, with quotes,
/// brackets, `#` and a trailing `:` taken off.
fn words(clause: &str) -> Vec<String> {
    clause
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(|w| {
            w.trim_matches(|c: char| matches!(c, '`' | '"' | '(' | ')' | '[' | ']' | ':' | '#'))
                .to_owned()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// The numbers a word names: `3`, or the range `2-4`.
fn numbers(word: &str) -> Option<Vec<u32>> {
    if let Ok(n) = word.parse::<u32>() {
        return Some(vec![n]);
    }
    let (a, b) = word.split_once('-')?;
    let (a, b) = (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?);
    (a <= b && b - a < 1000).then(|| (a..=b).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(ns: &[u32]) -> Selection {
        Selection::Selected(ns.to_vec())
    }

    #[test]
    fn a_note_names_no_number_only_with_digits_in_point_ids_alone() {
        for note in [
            "only the error handling points",
            "leave the naming ones",
            "skip the two about tests",
            "also fix r1/lint-2",
            "also fix (a1/r2/style-1).",
        ] {
            assert!(names_no_number(note), "{note}");
        }
        for note in [
            "skip 2, it is wrong",
            "1 and 3 only",
            "points 1-5",
            "#3",
            "take 1 and 3 or maybe 2",
            "skip the 2 flaky tests",
            "only point no.2",
            "only points:2",
            "fix point(2) only",
            "not the utf8 one",
        ] {
            assert!(!names_no_number(note), "{note}");
        }
    }

    #[test]
    fn a_note_sends_a_point_back_only_when_it_asks_for_its_fix() {
        let id = "r1/lint-2";
        for note in [
            "also fix r1/lint-2",
            "only the error handling points; also fix r1/lint-2.",
            "Fix r1/style-1 and r1/lint-2",
            "address r1/style-1, r1/lint-2",
            "leave the naming ones, but fix r1/lint-2",
            "skip the naming ones, also fix r1/lint-2",
            "skip the naming ones, fix r1/lint-2",
            "leave the naming ones and fix r1/lint-2",
            "drop r1/style-1 and fix r1/lint-2",
        ] {
            assert!(sends_back(note, id), "{note}");
        }
        for note in [
            "only the error handling points; leave r1/lint-2 skipped",
            "r1/lint-2 is rightly skipped",
            "do not fix r1/lint-2",
            "do not, under any circumstances, fix r1/lint-2",
            "no need to fix r1/lint-2",
            "do not skip anything and fix r1/lint-2",
            "skip trying to fix r1/lint-2",
            "leave the naming ones and don't fix r1/lint-2",
            "the fix for r1/lint-2 is not needed",
            "should we fix r1/lint-2?",
            "also fix r1/lint-20",
            "r1/lint-2",
        ] {
            assert!(!sends_back(note, id), "{note}");
        }
    }

    #[test]
    fn a_note_selects_the_points_it_names() {
        let cases: &[(&str, u32, Selection)] = &[
            (
                "take points 1, 3 and 5; skip the rest; do not touch the changelog",
                5,
                sel(&[1, 3, 5]),
            ),
            ("skip points 2 and 4", 5, sel(&[1, 3, 5])),
            ("points 2-4", 5, sel(&[2, 3, 4])),
            ("fix points #2 and #3", 5, sel(&[2, 3])),
            ("points 1 and 9", 5, sel(&[1])),
            ("be careful with the tests", 5, Selection::Whole),
            ("take points 1 and 3, not 2", 5, sel(&[1, 3])),
            (
                "points 1, 3 and 5 but not the changelog",
                5,
                sel(&[1, 3, 5]),
            ),
            ("fix everything except 4", 5, sel(&[1, 2, 3, 5])),
            ("take 1, 3 and 5, skip 2 and 4", 5, sel(&[1, 3, 5])),
            // Doubt passes the whole file.
            ("take points 1 and 3 or maybe 2", 5, Selection::Whole),
            ("take 1 and 3 or maybe 2", 5, Selection::Whole),
            ("points 1 and 3, not not 2", 5, Selection::Whole),
            ("points 9 and 10", 5, Selection::Whole),
            ("points 1 and 2?", 5, Selection::Whole),
            (
                "fix everything, especially points 2 and 3",
                5,
                Selection::Whole,
            ),
            ("points 1-5", 5, Selection::Whole),
            // Numbers in a clause about something else are not points.
            ("do not touch the 2 config files", 5, Selection::Whole),
            ("skip the 2 flaky tests", 5, Selection::Whole),
            ("leave the 3 snapshot files alone", 5, Selection::Whole),
            ("fix the 3 failing tests in a.rs", 5, Selection::Whole),
        ];
        for (note, count, want) in cases {
            assert_eq!(&selected(note, *count), want, "{note}");
        }
    }

    #[test]
    fn a_selection_never_holds_a_number_the_note_did_not_name() {
        for note in [
            "take points 1 and 3, not 2",
            "points 1, 3 and 5 but not the changelog",
            "take 1, 3 and 5, skip 2 and 4",
        ] {
            if let Selection::Selected(ns) = selected(note, 9) {
                for n in ns {
                    assert!(note.contains(&n.to_string()), "{note}: {n}");
                }
            }
        }
    }

    #[test]
    fn a_file_is_allowed_only_by_a_clause_without_a_negative() {
        let none: &[String] = &[];
        assert!(allows("also update c.rs", "c.rs", none));
        assert!(allows("also update c.rs", "src/c.rs", none));
        assert!(allows(
            "you may edit src/auth/ as needed",
            "src/auth/login.rs",
            none
        ));
        assert!(allows("touch src/lib.rs too.", "src/lib.rs", none));
        assert!(!allows("also update c.rs", "d.rs", none));
        assert!(!allows("also update abc.rs", "c.rs", none));
        let both = "also update c.rs; do not touch d.rs";
        assert!(allows(both, "c.rs", none));
        assert!(!allows(both, "d.rs", none));
        assert!(!allows("do not touch c.rs", "c.rs", none));
        assert!(!allows(
            "points 1, 3 and 5 but not the changelog",
            "CHANGELOG.md",
            none
        ));
        assert!(!allows("do not touch the changelog", "CHANGELOG.md", none));
        // A bare name that two made files share allows neither; a path does.
        let twins = ["a/mod.rs".to_owned(), "b/mod.rs".to_owned()];
        assert!(!allows("also update mod.rs", "a/mod.rs", &twins));
        assert!(allows("also update a/mod.rs", "a/mod.rs", &twins));
    }

    #[test]
    fn beyond_lists_the_numbers_past_the_count_in_points_clauses() {
        assert_eq!(beyond("take points 1 and 12", 10), vec![12]);
        assert_eq!(beyond("points 9-12, and 3", 10), vec![11, 12]);
        assert_eq!(beyond("take points 1, 12 or maybe 3", 10), vec![12]);
        assert_eq!(beyond("take 1, 12 or maybe 3", 10), vec![12]);
        assert_eq!(beyond("take 1 and 12?", 10), vec![12]);
        assert_eq!(beyond("fix the 12 failing tests", 10), Vec::<u32>::new());
        assert_eq!(beyond("points 1 and 3", 10), Vec::<u32>::new());
        assert_eq!(beyond("points 12; skip 12", 10), vec![12]);
    }

    #[test]
    fn named_files_lists_path_shaped_words_of_positive_clauses() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(named_files("also update c.rs"), s(&["c.rs"]));
        assert_eq!(
            named_files("you may edit src/auth/ as needed"),
            s(&["src/auth/"])
        );
        assert_eq!(named_files("add it to .gitignore"), s(&[".gitignore"]));
        assert_eq!(named_files("do not touch d.rs; update c.rs"), s(&["c.rs"]));
        assert!(named_files("fix and/or test it").is_empty());
        assert!(named_files("tidy it, e.g. the imports").is_empty());
        assert!(named_files("bump to 1.5").is_empty());
        assert!(named_files("see https://example.com/a.html").is_empty());
        assert!(named_files("update the Makefile").is_empty());
        assert_eq!(
            named_files("touch `src/lib.rs` and src/lib.rs too."),
            s(&["src/lib.rs"])
        );
    }

    #[test]
    fn outside_is_what_neither_the_review_nor_the_note_covers() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let made = s(&["a.rs", "c.rs", "d.rs"]);
        let reviewed = s(&["a.rs", "b.rs"]);
        assert_eq!(outside(&made, &reviewed, None), s(&["c.rs", "d.rs"]));
        assert_eq!(
            outside(&made, &reviewed, Some("also update c.rs")),
            s(&["d.rs"])
        );
        assert!(outside(&s(&["a.rs"]), &reviewed, None).is_empty());
    }
}
