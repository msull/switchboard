//! File paths an agent names in its prose, turned into links. The
//! message's Markdown is scanned for path-shaped tokens, the caller says
//! which of them name a file, and those are rewritten as links to a
//! private scheme that `ui::markdown::show_linked` reports when clicked.
//!
//! The scan and the existence checks run once per message text: the
//! result is kept in the caller's cache under a hash of the text, for
//! as long as that text is still in the conversation.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::PathBuf;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

use super::RecordId;
use crate::ports::transcript::{Activity, ActivityKind, Conversation};

/// The link scheme of a rewritten path; the rest is an index into
/// [`Linked::targets`].
pub const SCHEME: &str = "switchboard-file:";

/// A message rewritten for drawing, and where each of its links goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Linked {
    /// The message with each path that names a file made a link.
    pub markdown: String,
    /// The file and line of link `i`, by the `i` in its target.
    pub targets: Vec<(PathBuf, Option<u32>)>,
}

/// Linked messages by record and [`text_key`] of the message.
pub type Cache = HashMap<(RecordId, u64), Linked>;

/// Keep only `record`'s entries whose text is still in `conversation`;
/// with none, drop them all. Hashing is cheap next to the existence
/// checks a fresh scan would make, so a live agent's earlier messages
/// are not scanned again on every write to its transcript.
pub fn keep_only(cache: &mut Cache, record: RecordId, conversation: Option<&Conversation>) {
    let keep: HashSet<u64> = conversation
        .into_iter()
        .flat_map(prose_texts)
        .map(text_key)
        .collect();
    cache.retain(|(r, k), _| *r != record || keep.contains(k));
}

/// A path-shaped token found in a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// Bytes of the message it covers; for a code span, the backticks too.
    pub range: Range<usize>,
    /// The path as typed, without its line.
    pub path: String,
    /// The line it named (from 1), if any.
    pub line: Option<u32>,
}

/// The text a conversation draws for one activity row of kind `Text`:
/// the whole message, or its excerpt when that is all there is.
#[must_use]
pub fn message_text(a: &Activity) -> &str {
    a.text.as_deref().unwrap_or(&a.line)
}

/// Every piece of agent prose the conversation view links: the
/// messages written along the way and each turn's final answer.
pub fn prose_texts(c: &Conversation) -> impl Iterator<Item = &str> {
    c.turns.iter().flat_map(|t| {
        t.activity
            .iter()
            .filter(|a| a.kind == ActivityKind::Text)
            .map(message_text)
            .chain((!t.final_text.is_empty()).then_some(t.final_text.as_str()))
    })
}

/// Whether `path` names a dotenv file, which holds secrets: a link
/// never opens one and the remote port never serves one. The last name
/// is `.env` or `.env.<anything>`, compared ignoring ASCII case and the
/// characters some Mac file systems ignore in a name. A name that is
/// not UTF-8 is compared by its lossy form.
#[must_use]
pub fn is_dotenv(path: &std::path::Path) -> bool {
    path.file_name().is_some_and(|n| {
        let mut name = n.to_string_lossy().into_owned();
        name.retain(|c| !ignored_in_name(c));
        name.make_ascii_lowercase();
        name == ".env" || name.starts_with(".env.")
    })
}

/// The invisible characters some Mac file systems ignore in a name.
fn ignored_in_name(c: char) -> bool {
    matches!(
        c,
        '\u{200c}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{206a}'..='\u{206f}'
            | '\u{feff}'
    )
}

/// The cache key of a message text.
#[must_use]
pub fn text_key(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// The characters a path token may hold. Spaces, brackets and quotes
/// are left out, so a link made of one needs no escaping.
fn path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '~' | '@' | '+')
}

/// `token` as a path with an optional `:line` or `:line:col`, when it
/// looks like one. A line range (`:12-20`) counts as its first line; a
/// column is accepted but not kept, since the view scrolls to lines.
fn parse_token(token: &str) -> Option<(String, Option<u32>)> {
    if token.contains("://") {
        return None;
    }
    let mut parts = token.split(':');
    let path = parts.next()?;
    let mut numbers = Vec::new();
    for part in parts {
        let first = part.split_once('-').map_or(part, |(a, b)| {
            if b.chars().all(|c| c.is_ascii_digit()) {
                a
            } else {
                ""
            }
        });
        numbers.push(first.parse::<u32>().ok()?);
    }
    if numbers.len() > 2 || !path_shaped(path) {
        return None;
    }
    Some((path.to_owned(), numbers.first().copied()))
}

fn path_shaped(p: &str) -> bool {
    if !p.chars().all(path_char) || !p.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if ["/", "~/", "./", "../"].iter().any(|s| p.starts_with(s)) || p.contains('/') {
        return true;
    }
    // A bare `name.ext` with a short alphanumeric extension.
    p.rsplit_once('.').is_some_and(|(name, ext)| {
        !name.is_empty()
            && (1..=8).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// The path-shaped tokens of a prose run at `offset` in the message:
/// runs of path characters and `:`, less the punctuation a sentence
/// hangs on their end.
fn prose_refs(run: &str, offset: usize, out: &mut Vec<FileRef>) {
    let mut start = None;
    for (i, c) in run.char_indices().chain([(run.len(), ' ')]) {
        if path_char(c) || c == ':' {
            start.get_or_insert(i);
            continue;
        }
        let Some(s) = start.take() else {
            continue;
        };
        let token = run[s..i].trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if let Some((path, line)) = parse_token(token) {
            out.push(FileRef {
                range: offset + s..offset + s + token.len(),
                path,
                line,
            });
        }
    }
}

/// Every path-shaped token in `markdown`'s prose and code spans. Code
/// blocks, links, images and headings are left alone.
#[must_use]
pub fn file_refs(markdown: &str) -> Vec<FileRef> {
    let mut out = Vec::new();
    // Inside a block whose text must not link, how deep.
    let mut skip = 0usize;
    // Pulldown cuts text at `_`, `*` and `[`; touching pieces are joined
    // before scanning so a name with an underscore stays whole.
    let mut run: Option<Range<usize>> = None;
    let flush = |run: &mut Option<Range<usize>>, out: &mut Vec<FileRef>| {
        if let Some(r) = run.take() {
            prose_refs(&markdown[r.clone()], r.start, out);
        }
    };
    let parser = Parser::new_ext(markdown, Options::ENABLE_TABLES);
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(
                Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. } | Tag::Heading { .. },
            ) => {
                flush(&mut run, &mut out);
                skip += 1;
            }
            Event::End(TagEnd::CodeBlock | TagEnd::Link | TagEnd::Image | TagEnd::Heading(_)) => {
                skip = skip.saturating_sub(1);
            }
            Event::Text(_) if skip == 0 => match &mut run {
                Some(r) if r.end == range.start => r.end = range.end,
                _ => {
                    flush(&mut run, &mut out);
                    run = Some(range);
                }
            },
            Event::Code(content) if skip == 0 => {
                flush(&mut run, &mut out);
                let token = content.trim();
                if token.chars().all(|c| path_char(c) || c == ':')
                    && let Some((path, line)) = parse_token(token)
                {
                    out.push(FileRef { range, path, line });
                }
            }
            _ => flush(&mut run, &mut out),
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The tokens of `text` for which `find` gives a file, with the file.
/// A token right after `!` is left out: linked, it would read as
/// Markdown image syntax and draw a broken image.
#[must_use]
pub fn resolve(
    text: &str,
    mut find: impl FnMut(&FileRef) -> Option<PathBuf>,
) -> Vec<(FileRef, PathBuf)> {
    file_refs(text)
        .into_iter()
        .filter(|r| !text[..r.range.start].ends_with('!'))
        .filter_map(|r| find(&r).map(|p| (r, p)))
        .collect()
}

/// `text` with every token for which `find` gives a file made a link
/// to it, through [`resolve`].
#[must_use]
pub fn link(text: &str, find: impl FnMut(&FileRef) -> Option<PathBuf>) -> Linked {
    let found = resolve(text, find);
    let mut markdown = text.to_owned();
    // From the end back, so the ranges still ahead stay where they were.
    for (i, (r, _)) in found.iter().enumerate().rev() {
        let shown = &text[r.range.clone()];
        markdown.replace_range(r.range.clone(), &format!("[{shown}]({SCHEME}{i})"));
    }
    Linked {
        markdown,
        targets: found.into_iter().map(|(r, p)| (p, r.line)).collect(),
    }
}

/// Tools whose input names the file they change; Bash counts when the
/// reader found a redirection target in the command.
const WRITING_TOOLS: [&str; 5] = ["Write", "Edit", "MultiEdit", "NotebookEdit", "Bash"];

/// The files the conversation's file-writing tool calls name, newest
/// first, each once, a relative path taken under `cwd`. A call that
/// failed changed nothing, so it names nothing.
#[must_use]
pub fn written_files(conversation: &Conversation, cwd: &std::path::Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for turn in conversation.turns.iter().rev() {
        for file in turn.changed_files.iter().rev() {
            let path = cwd.join(file);
            if !out.contains(&path) {
                out.push(path);
            }
        }
        for activity in turn.activity.iter().rev() {
            let Some(detail) = &activity.detail else {
                continue;
            };
            // Codex reports all successful writes together. Use the result,
            // never the proposed patch, which can be rejected or interrupted.
            if detail.name == "apply_patch"
                && !activity.error
                && let Some(files) = detail
                    .result
                    .strip_prefix("Success. Updated the following files:\n")
            {
                for file in files.lines().filter_map(|s| {
                    s.strip_prefix("M ")
                        .or_else(|| s.strip_prefix("A "))
                        .or_else(|| s.strip_prefix("D "))
                }) {
                    let path = cwd.join(file);
                    if !out.contains(&path) {
                        out.push(path);
                    }
                }
                continue;
            }
            if activity.error || !WRITING_TOOLS.contains(&detail.name.as_str()) {
                continue;
            }
            let Some(path) = detail
                .path
                .clone()
                .or_else(|| file_path_in(&detail.input).map(PathBuf::from))
            else {
                continue;
            };
            let path = if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            };
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The `file_path` of a tool's input. The input is JSON, but capped, so
/// a scan for the key stands in when it no longer parses.
fn file_path_in(input: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(input)
        && let Some(p) = v.get("file_path").and_then(|p| p.as_str())
    {
        return Some(p.to_owned());
    }
    let key = "\"file_path\":";
    let start = input.find(key)? + key.len();
    let rest = input[start..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::transcript::Turn;

    fn one(text: &str) -> FileRef {
        let refs = file_refs(text);
        assert_eq!(refs.len(), 1, "{refs:?}");
        refs.into_iter().next().unwrap()
    }

    #[test]
    fn a_code_span_with_a_line() {
        let text = "See `src/core/action.rs:1629` there.";
        let r = one(text);
        assert_eq!(r.path, "src/core/action.rs");
        assert_eq!(r.line, Some(1629));
        assert_eq!(&text[r.range], "`src/core/action.rs:1629`");
    }

    #[test]
    fn prose_paths_of_each_shape() {
        assert_eq!(
            one("Edited src/core/action.rs today").path,
            "src/core/action.rs"
        );
        assert_eq!(
            one("in /Users/me/notes/plan.md").path,
            "/Users/me/notes/plan.md"
        );
        assert_eq!(one("see ~/x.md").path, "~/x.md");
        assert_eq!(one("the README.md file").path, "README.md");
        assert_eq!(one("my_long_name.rs").path, "my_long_name.rs");
        let r = one("at a.rs:12:4 now");
        assert_eq!((r.path.as_str(), r.line), ("a.rs", Some(12)));
        assert_eq!(one("lines a.rs:12-20").line, Some(12));
    }

    #[test]
    fn trailing_punctuation_is_the_sentence_s() {
        let text = "Read a/b.rs. Then c/d.rs, and (e/f.rs) or g.rs:3:";
        let paths: Vec<_> = file_refs(text)
            .into_iter()
            .map(|r| (r.path, r.line, text[r.range].to_owned()))
            .collect();
        assert_eq!(
            paths,
            vec![
                ("a/b.rs".into(), None, "a/b.rs".into()),
                ("c/d.rs".into(), None, "c/d.rs".into()),
                ("e/f.rs".into(), None, "e/f.rs".into()),
                ("g.rs".into(), Some(3), "g.rs:3".into()),
            ]
        );
    }

    #[test]
    fn code_blocks_links_urls_and_numbers_are_left_alone() {
        assert!(file_refs("```\nsrc/a.rs\n```\n").is_empty());
        assert!(file_refs("[src/a.rs](src/a.rs)").is_empty());
        assert!(file_refs("see https://example.com/a/b.html").is_empty());
        assert!(file_refs("version 1.2.3 and 10/20").is_empty());
        assert!(file_refs("# src/a.rs").is_empty());
        assert!(file_refs("`cargo test --locked`").is_empty());
    }

    #[test]
    fn the_rewrite_links_only_what_find_finds() {
        let file = PathBuf::from("/p/src/a.rs");
        let find = |r: &FileRef| (r.path == "src/a.rs").then(|| file.clone());
        let linked = link("See `src/a.rs:3` and src/a.rs, not src/b.rs.", find);
        assert_eq!(
            linked.markdown,
            format!("See [`src/a.rs:3`]({SCHEME}0) and [src/a.rs]({SCHEME}1), not src/b.rs.")
        );
        assert_eq!(linked.targets, vec![(file.clone(), Some(3)), (file, None)]);
    }

    #[test]
    fn a_path_after_a_bang_is_not_made_an_image() {
        let find = |r: &FileRef| Some(PathBuf::from("/p").join(&r.path));
        let linked = link("add !build/keep.txt, see `src/a.rs`", find);
        assert_eq!(
            linked.markdown,
            format!("add !build/keep.txt, see [`src/a.rs`]({SCHEME}0)")
        );
        assert_eq!(linked.targets.len(), 1);
    }

    #[test]
    fn prose_texts_are_what_the_view_draws() {
        let row = |kind, line: &str, text: Option<&str>| Activity {
            kind,
            line: line.into(),
            at: None,
            error: false,
            detail: None,
            text: text.map(Into::into),
        };
        let c = Conversation {
            turns: vec![
                Turn {
                    activity: vec![
                        row(ActivityKind::Text, "excerpt", None),
                        row(ActivityKind::Tool, "Read a.rs", None),
                        row(ActivityKind::Text, "short", Some("whole")),
                    ],
                    final_text: "answer".into(),
                    ..Turn::default()
                },
                Turn::default(),
            ],
            ..Conversation::default()
        };
        assert_eq!(
            prose_texts(&c).collect::<Vec<_>>(),
            vec!["excerpt", "whole", "answer"]
        );
    }

    fn tool(name: &str, path: Option<&str>, input: &str, error: bool) -> Activity {
        Activity {
            kind: ActivityKind::Tool,
            line: name.into(),
            at: None,
            error,
            detail: Some(crate::ports::transcript::ToolDetail {
                name: name.into(),
                input: input.into(),
                result: String::new(),
                path: path.map(PathBuf::from),
            }),
            text: None,
        }
    }

    #[test]
    fn written_files_lists_newest_first_once_and_skips_failed_calls() {
        let conversation = Conversation {
            turns: vec![
                Turn {
                    n: 1,
                    activity: vec![
                        tool("Write", Some("/p/a.md"), "", false),
                        tool("Write", Some("docs/b.md"), "", false),
                    ],
                    ..Turn::default()
                },
                Turn {
                    n: 2,
                    activity: vec![
                        tool("Write", Some("/p/c.rs"), "", false),
                        tool("Read", Some("/p/d.md"), "", false),
                        tool("Write", None, "{\"file_path\": \"/p/e.md\"}", false),
                        tool("Edit", Some("/p/a.md"), "", false),
                        tool("Edit", Some("/p/f.rs"), "", true),
                    ],
                    ..Turn::default()
                },
            ],
            ..Conversation::default()
        };
        assert_eq!(
            written_files(&conversation, std::path::Path::new("/w")),
            vec![
                PathBuf::from("/p/a.md"),
                PathBuf::from("/p/e.md"),
                PathBuf::from("/p/c.rs"),
                PathBuf::from("/w/docs/b.md"),
            ]
        );
    }

    #[test]
    fn file_path_is_read_from_json_or_scanned_from_a_cut_input() {
        assert_eq!(
            file_path_in("{\"file_path\": \"/p/plan.md\", \"content\": \"x\"}").as_deref(),
            Some("/p/plan.md")
        );
        assert_eq!(
            file_path_in("{\n  \"file_path\": \"/p/plan.md\",\n  \"content\": \"cut off")
                .as_deref(),
            Some("/p/plan.md")
        );
        assert_eq!(file_path_in("{\"command\": \"ls\"}"), None);
    }
}
