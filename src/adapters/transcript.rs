//! Transcript readers. Codex rollouts are handled in `codex`.
//! Claude Code transcript reader. The transcript is JSONL, one record
//! per line: human prompts and tool results as `user` records, the
//! model's messages as `assistant` records, hook and notification
//! output as `system` records, plus bookkeeping types (`custom-title`,
//! `file-history-snapshot`, ...) that are skipped. Sidechain records
//! belong to subagents and are summarized by their `Agent` tool call.
//!
//! Every rule here mirrors the user's own viewer, so both show the same
//! turns. Unparsable lines are skipped: the file is appended live, so
//! the last line may be half-written.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::time::SystemTime;

use serde_json::Value;

use crate::core::ResumeHandle;
use crate::core::schedules::is_scheduled_wake;
use crate::core::standing::is_silent_reply;
use crate::core::ticket_waits::is_event_line;
use crate::ports::transcript::{
    Activity, ActivityKind, Conversation, DETAIL_CAP, ToolDetail, TranscriptReader,
    TranscriptVersion, Turn, Usage,
};

mod codex;

/// Reads the provider's transcript from the bound resume handle.
#[derive(Debug, Clone, Copy, Default)]
pub struct AgentTranscripts;

/// Retain the original public name for callers.
pub use AgentTranscripts as ClaudeTranscripts;

/// The file a handle names, or where Claude Code really put it. The
/// hook payload's `transcript_path` keeps a space in the project
/// directory's name (`-Users-x-Library-Application Support-...`) while
/// the file is written under the name with the space turned into a
/// dash, so a missing path is tried again that way.
fn locate(path: &Path) -> PathBuf {
    if path.exists() {
        return path.to_path_buf();
    }
    let dashed = path.parent().zip(path.file_name()).and_then(|(dir, file)| {
        let name = dir.file_name()?.to_str()?;
        if !name.contains(' ') {
            return None;
        }
        Some(dir.with_file_name(name.replace(' ', "-")).join(file))
    });
    match dashed {
        Some(p) if p.exists() => p,
        _ => path.to_path_buf(),
    }
}

fn transcript_path(handle: &ResumeHandle) -> Option<PathBuf> {
    match handle {
        ResumeHandle::ClaudeCode { transcript, .. } => transcript.as_deref().map(locate),
        ResumeHandle::Codex { transcript, .. } => transcript.clone(),
    }
}

impl TranscriptReader for AgentTranscripts {
    fn read(&self, handle: &ResumeHandle) -> Result<Conversation, String> {
        self.read_masked(handle, &str::to_owned)
    }

    fn read_masked(
        &self,
        handle: &ResumeHandle,
        mask: &dyn Fn(&str) -> String,
    ) -> Result<Conversation, String> {
        read_conversation(handle, mask, false)
    }

    fn read_standing(&self, handle: &ResumeHandle) -> Result<Conversation, String> {
        self.read_standing_masked(handle, &str::to_owned)
    }

    fn read_standing_masked(
        &self,
        handle: &ResumeHandle,
        mask: &dyn Fn(&str) -> String,
    ) -> Result<Conversation, String> {
        read_conversation(handle, mask, true)
    }

    fn modified(&self, handle: &ResumeHandle) -> Option<SystemTime> {
        self.version(handle)?.modified
    }

    fn version(&self, handle: &ResumeHandle) -> Option<TranscriptVersion> {
        let meta = std::fs::metadata(transcript_path(handle)?).ok()?;
        Some(TranscriptVersion {
            size: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    fn clone_before(&self, handle: &ResumeHandle, before: usize) -> Result<ResumeHandle, String> {
        write_fork(handle, Some(before))
    }

    fn clone_all(&self, handle: &ResumeHandle) -> Result<ResumeHandle, String> {
        write_fork(handle, None)
    }
}

fn read_conversation(
    handle: &ResumeHandle,
    mask: &dyn Fn(&str) -> String,
    standing: bool,
) -> Result<Conversation, String> {
    let path = transcript_path(handle).ok_or("no transcript path for this session")?;
    match handle {
        ResumeHandle::Codex { rollout_id, .. } => codex::read(&path, rollout_id, mask, standing),
        ResumeHandle::ClaudeCode { .. } => std::fs::read_to_string(&path)
            .map(|text| parse_with(&text, mask, standing))
            .map_err(|e| format!("{}: {e}", path.display())),
    }
}

/// The copy behind both clones: up to a prompt, or (`None`) the whole
/// conversation.
fn write_fork(handle: &ResumeHandle, before: Option<usize>) -> Result<ResumeHandle, String> {
    let ResumeHandle::ClaudeCode {
        session_id,
        transcript: Some(path),
    } = handle
    else {
        return Err("only Claude Code sessions with a transcript can be cloned".into());
    };
    let path = &locate(path);
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let new_id = uuid::Uuid::new_v4();
    let (old_id, new) = (session_id.to_string(), new_id.to_string());
    let forked = fork(&text, before, &old_id, &new).ok_or_else(|| {
        format!(
            "the transcript has no prompt #{}",
            before.unwrap_or_default()
        )
    })?;
    let dir = path
        .parent()
        .ok_or_else(|| format!("{}: no parent directory", path.display()))?;
    let dst = dir.join(format!("{new_id}.jsonl"));
    write_private(&dst, &forked).map_err(|e| format!("{}: {e}", dst.display()))?;
    Ok(ResumeHandle::ClaudeCode {
        session_id: new_id,
        transcript: Some(dst),
    })
}

/// The transcript's records before the `before`th typed prompt (the
/// turn numbering of [`parse`]), or every record for `None`, re-labelled
/// with `new_id` wherever the old session id appears. `None` when the
/// prompt does not exist, so a stale turn number never clones the whole
/// conversation. The cut is a prefix, so the `parentUuid` chain needs
/// no repair.
#[must_use]
fn fork(text: &str, before: Option<usize>, old_id: &str, new_id: &str) -> Option<String> {
    let mut out = String::new();
    let mut seen = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        // A half-written last line is dropped, as `parse` drops it.
        let Ok(r) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if is_human_prompt(&r) {
            let content = r
                .pointer("/message/content")
                .map_or_else(String::new, text_of);
            if !systemish(&content) {
                seen += 1;
                if Some(seen) == before {
                    return Some(out);
                }
            }
        }
        out.push_str(&line.replace(old_id, new_id));
        out.push('\n');
    }
    before.is_none().then_some(out)
}

/// The file a shell command writes with `>`/`>>` or `tee`, as agents
/// often do with a heredoc (`cat > plan.md <<'EOF'`). A `cd` earlier in
/// the command line resolves a relative target; otherwise it stays
/// relative for the caller's directory. `None` for a command that
/// redirects nowhere, or only to `/dev/null`.
///
/// Words are split as the shell splits them, so a quoted path keeps its
/// spaces. A path only the running shell could know is not listed: one
/// with a variable, a command substitution or `~`, or a relative one
/// after a `cd` to such a directory, to home or with a dash (`cd -`).
///
/// Limits: only the first line is read, a redirect with a descriptor or
/// `&` (`1>out`, `&>out`) lists nothing, and a relative `cd` is joined
/// lexically, so a `CDPATH` or a symlinked parent (`cd ..` through a link)
/// can leave the shell in another directory than the one listed. The shell
/// is assumed to run with its default options.
#[must_use]
fn shell_write_target(command: &str) -> Option<PathBuf> {
    let tokens = shell_tokens(command.lines().next().unwrap_or(""));
    // Empty is the caller's directory; `None` is one only the shell knows.
    let mut dir = Some(PathBuf::new());
    let mut outer = Vec::new();
    let mut target: Option<&Word> = None;
    let mut i = 0;
    while target.is_none()
        && let Some(token) = tokens.get(i)
    {
        let next = match tokens.get(i + 1) {
            Some(Token::Word(w)) => Some(w),
            _ => None,
        };
        match token {
            Token::Open => outer.push(dir.clone()),
            Token::Close => dir = outer.pop().unwrap_or(dir),
            Token::Write => target = next,
            Token::Word(w) if starts_command(&tokens[..i]) => match w.text.as_str() {
                "cd" => {
                    dir = cd(dir, next);
                    i += usize::from(next.is_some());
                }
                "tee" => {
                    target = tokens[i + 1..]
                        .iter()
                        .map_while(|t| match t {
                            Token::Word(w) => Some(w),
                            _ => None,
                        })
                        .find(|w| !w.text.starts_with('-'));
                }
                _ => {}
            },
            Token::Word(_) | Token::Redirect | Token::Break => {}
        }
        i += 1;
    }
    let target = target.filter(|w| !w.unknown && !w.text.is_empty() && w.text != "/dev/null")?;
    let path = PathBuf::from(&target.text);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(dir?.join(path))
    }
}

/// The directory after a `cd` to `word`, `None` when only the shell knows
/// it. A dash is an option or the previous directory, never a name.
fn cd(from: Option<PathBuf>, word: Option<&Word>) -> Option<PathBuf> {
    let word = word.filter(|w| !w.unknown && !w.text.starts_with('-'))?;
    let to = PathBuf::from(&word.text);
    if to.is_absolute() {
        Some(to)
    } else {
        from.map(|d| d.join(to))
    }
}

/// Whether the word after `before` is a command's name.
fn starts_command(before: &[Token]) -> bool {
    matches!(before.last(), None | Some(Token::Break | Token::Open))
}

/// One shell word with its quoting removed.
#[derive(Default)]
struct Word {
    text: String,
    /// Holds something only the running shell knows.
    unknown: bool,
}

enum Token {
    Word(Word),
    /// `>`, `>>`, `>|`, `>!`, `>>|`, `>>!`: the next word is written.
    Write,
    /// Any other redirect, including every `&` and descriptor form.
    Redirect,
    /// `&&`, `||`, `;`, `|`, `&`.
    Break,
    Open,
    Close,
}

/// Split one command line as `bash` and `zsh` do. A line that ends inside
/// a quote or a group gives the tokens finished before that word.
fn shell_tokens(line: &str) -> Vec<Token> {
    let mut splitter = Splitter {
        chars: line.chars().peekable(),
        tokens: Vec::new(),
        word: None,
        quoted: false,
        in_test: false,
    };
    while let Some(c) = splitter.chars.next() {
        if splitter.step(c).is_none() {
            return splitter.tokens;
        }
    }
    splitter.end_word();
    splitter.tokens
}

struct Splitter<'a> {
    chars: Peekable<Chars<'a>>,
    tokens: Vec<Token>,
    /// The word being built. `Some` with no text for an empty quote.
    word: Option<Word>,
    /// Part of `word` is quoted or escaped, so it is no descriptor and no
    /// `[[`.
    quoted: bool,
    /// Between `[[` and `]]`, where `<` and `>` compare.
    in_test: bool,
}

impl Splitter<'_> {
    /// Take one character and what belongs to it. `None` ends the line
    /// there and drops the word being built.
    fn step(&mut self, c: char) -> Option<()> {
        match c {
            ' ' | '\t' => self.end_word(),
            '#' if self.word.is_none() => return None,
            '\'' => {
                self.quoted_word();
                loop {
                    match self.chars.next()? {
                        '\'' => break,
                        c => self.word().text.push(c),
                    }
                }
            }
            '"' => self.double_quoted()?,
            '\\' => {
                let c = self.chars.next()?;
                self.quoted_word().text.push(c);
            }
            '$' | '`' => self.expansion(c, false)?,
            '<' | '>' => self.redirect(c),
            '&' | '|' | ';' => {
                self.end_word();
                if c == '&' && self.eat('>') {
                    self.eat('>');
                    self.tokens.push(Token::Redirect);
                } else {
                    // `&&`, `||` and `|&` are one operator.
                    match c {
                        '&' => {
                            self.eat('&');
                        }
                        '|' => {
                            let or = self.eat('|');
                            if !or {
                                self.eat('&');
                            }
                        }
                        _ => {}
                    }
                    self.tokens.push(Token::Break);
                }
            }
            '(' => self.open()?,
            ')' => {
                self.end_word();
                self.tokens.push(Token::Close);
            }
            _ => {
                if c == '~' && self.word.is_none() {
                    self.word().unknown = true;
                }
                self.word().text.push(c);
            }
        }
        Some(())
    }

    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_default()
    }

    fn quoted_word(&mut self) -> &mut Word {
        self.quoted = true;
        self.word()
    }

    /// Take the next character if it is `c`.
    fn eat(&mut self, c: char) -> bool {
        self.chars.next_if_eq(&c).is_some()
    }

    fn end_word(&mut self) {
        let quoted = std::mem::take(&mut self.quoted);
        let Some(word) = self.word.take() else { return };
        if !quoted && word.text == "]]" {
            self.in_test = false;
        } else if !quoted && word.text == "[[" && self.test_may_start() {
            self.in_test = true;
        }
        self.tokens.push(Token::Word(word));
    }

    /// Whether `[[` here opens a test rather than being an argument.
    fn test_may_start(&self) -> bool {
        match self.tokens.last() {
            Some(Token::Word(w)) => matches!(
                w.text.as_str(),
                "if" | "elif" | "while" | "until" | "then" | "do" | "else" | "!" | "{"
            ),
            _ => starts_command(&self.tokens),
        }
    }

    fn double_quoted(&mut self) -> Option<()> {
        self.quoted_word();
        loop {
            match self.chars.next()? {
                '"' => return Some(()),
                c @ ('$' | '`') => self.expansion(c, true)?,
                '\\' => {
                    let escaped = self
                        .chars
                        .next_if(|c| matches!(c, '$' | '`' | '"' | '\\'))
                        .unwrap_or('\\');
                    self.word().text.push(escaped);
                }
                c => self.word().text.push(c),
            }
        }
    }

    /// A `$` or a backtick: mark the word unknown if it expands, and take
    /// a whole group so that nothing inside it reads as an operator.
    fn expansion(&mut self, c: char, in_double: bool) -> Option<()> {
        self.word().text.push(c);
        let close = match self.chars.peek() {
            _ if c == '`' => '`',
            Some('(') => ')',
            Some('{') => '}',
            Some('\'') if !in_double => '\'',
            Some(&n) => {
                // `$"…"` is translated; the quote itself is read next.
                let expands =
                    n.is_ascii_alphanumeric() || "_@*#?-$!".contains(n) || n == '"' && !in_double;
                self.word().unknown |= expands;
                return Some(());
            }
            None => return Some(()),
        };
        self.word().unknown = true;
        if c == '$' {
            self.chars.next();
        }
        skip_group(&mut self.chars, close).then_some(())
    }

    fn redirect(&mut self, c: char) {
        let descriptor = !self.quoted
            && self
                .word
                .take_if(|w| w.text.bytes().all(|b| b.is_ascii_digit()))
                .is_some();
        self.end_word();
        let mut writes = c == '>' && !descriptor && !self.in_test;
        if c == '<' {
            // `<<<`, `<<-`, `<<`, `<&`, `<>`.
            if self.eat('<') {
                if !self.eat('<') {
                    self.eat('-');
                }
            } else if !self.eat('&') {
                self.eat('>');
            }
        } else {
            self.eat('>');
            if self.eat('&') {
                writes = false;
            } else if !self.eat('|') {
                // `>!name` is `>` and a word in `bash`.
                let mut ahead = self.chars.clone();
                if ahead.next() == Some('!') && matches!(ahead.next(), None | Some(' ' | '\t')) {
                    self.chars.next();
                }
            }
        }
        self.tokens.push(if writes {
            Token::Write
        } else {
            Token::Redirect
        });
    }

    /// An unquoted `(`: arithmetic `((…))` is passed over, since `>` only
    /// compares there. Otherwise it is one subshell, and a second `(` is
    /// looked at in its turn.
    fn open(&mut self) -> Option<()> {
        self.end_word();
        let mut ahead = self.chars.clone();
        if ahead.next() == Some('(') {
            if !skip_group(&mut ahead, ')') {
                return None;
            }
            if ahead.next() == Some(')') {
                self.chars = ahead;
                return Some(());
            }
        }
        self.tokens.push(Token::Open);
        Some(())
    }
}

/// Pass over a group up to its `close`, with the quotes and groups nested
/// in it; `false` when the line ends first. The borrow is mutable so that
/// the caller's own cursor moves and splitting resumes after the group. A
/// `'` as `close` is the end of `$'…'`. The nesting is a list, not
/// recursion, so no transcript line can exhaust the stack.
fn skip_group(chars: &mut Peekable<Chars<'_>>, close: char) -> bool {
    let mut closes = vec![close];
    while let Some(&close) = closes.last() {
        let Some(c) = chars.next() else { return false };
        match c {
            _ if c == close => {
                closes.pop();
            }
            '\\' => {
                chars.next();
            }
            // Nothing nests in these two.
            _ if matches!(close, '`' | '\'') => {}
            '\'' if close != '"' => {
                if !chars.any(|c| c == '\'') {
                    return false;
                }
            }
            '"' | '`' => closes.push(c),
            '(' if close == ')' => closes.push(')'),
            '$' => {
                let nested = match chars.peek() {
                    Some('(') => ')',
                    Some('{') => '}',
                    Some('\'') if close != '"' => '\'',
                    _ => continue,
                };
                chars.next();
                closes.push(nested);
            }
            _ => {}
        }
    }
    true
}

/// Write a transcript the way the provider does: readable by the owner
/// only, and complete before it carries the final name.
fn write_private(dst: &Path, text: &str) -> std::io::Result<()> {
    let tmp = dst.with_extension("jsonl.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, dst)
}

/// Prompts that start with one of these tags are notifications or
/// slash-command echoes, not something the user typed: they attach to
/// the current turn as activity instead of opening a new one. Ticket
/// events and scheduled wakes are read the same way.
const SYSTEMISH: [&str; 6] = [
    "<task-notification",
    "<system-reminder",
    "<local-command",
    "<command-name",
    "<bash-input",
    "<bash-stdout",
];

/// What a tool call came back with, indexed by `tool_use_id`.
struct ToolResult {
    error: bool,
    text: String,
}

/// Parse a whole Claude transcript in tests.
#[cfg(test)]
#[must_use]
fn parse(text: &str) -> Conversation {
    parse_with(text, &|s| s.to_owned(), false)
}

/// What opened a turn Claude Code started itself, in a `user` record's
/// `turnOrigin` (`spikes/29-silent-turn`): a background task's or
/// monitor's notification, a fired wakeup or cron, a subagent's report.
const WAKE_ORIGINS: [&str; 3] = ["task_notification", "scheduled", "peer"];

/// A wake folded onto the turn before it: what that turn showed when
/// the wake began, so a silent reply can put it back.
struct Segment {
    final_text: String,
    end: Option<SystemTime>,
    final_row: Option<usize>,
    /// The wake's own System row, when its prompt left one.
    system_row: Option<usize>,
    /// A person's message was queued into the wake.
    joined: bool,
    /// The wake's last text so far: its row and time.
    reply: Option<(usize, Option<SystemTime>)>,
}

/// Whether a record starts a new turn, for the fold: a main-chain
/// `user` record, not a tool result or a compaction summary, that says
/// what opened it or that a person typed.
fn is_boundary(r: &Value, content: &str) -> bool {
    if str_field(r, "type") != Some("user") {
        return false;
    }
    let flag = |k: &str| r.get(k).and_then(Value::as_bool) == Some(true);
    if flag("isSidechain") || flag("isCompactSummary") {
        return false;
    }
    if let Some(Value::Array(blocks)) = r.pointer("/message/content")
        && blocks
            .iter()
            .any(|b| str_field(b, "type") == Some("tool_result"))
    {
        return false;
    }
    str_field(r, "turnOrigin").is_some()
        || (is_human_prompt(r) && (!systemish(content) || switchboard_wake(content)))
}

/// A person's message queued into a running turn: an attachment, the
/// transcript's only sign of it (`spikes/29-silent-turn`).
fn is_queued_human(r: &Value) -> bool {
    let Some(a) = r
        .get("attachment")
        .filter(|_| str_field(r, "type") == Some("attachment"))
    else {
        return false;
    };
    str_field(a, "type") == Some("queued_command")
        && str_field(a, "commandMode") == Some("prompt")
        && a.pointer("/origin/kind").and_then(Value::as_str) == Some("human")
}

/// Close a wake segment on `turn`: a silent one (nobody joined, and its
/// last text is exactly the silent reply) puts back what the turn showed
/// before and drops the token and the wake's System row, keeping its
/// tool rows and notes; any other with a reply ends the turn's run.
fn close_segment(seg: Segment, turn: &mut Turn, final_row: &mut Option<usize>) {
    let Some((row, at)) = seg.reply else {
        return;
    };
    if seg.joined || !is_silent_reply(&turn.final_text) {
        turn.silent = None;
        return;
    }
    turn.final_text = seg.final_text;
    turn.end = seg.end;
    *final_row = seg.final_row;
    let mut rows: Vec<usize> = std::iter::once(row).chain(seg.system_row).collect();
    rows.sort_unstable();
    for i in rows.into_iter().rev() {
        turn.activity.remove(i);
    }
    let run = turn.silent.get_or_insert_default();
    run.count += 1;
    run.last = at;
}

/// One record's part in the fold, before the plain parse applies it:
/// a person queued into a wake marks it joined; a boundary closes the
/// open wake, and a wake record opens one on the last turn.
fn fold_record(
    r: &Value,
    mask: &dyn Fn(&str) -> String,
    conv: &mut Conversation,
    final_rows: &mut [Option<usize>],
    segment: &mut Option<Segment>,
) {
    if is_queued_human(r)
        && let Some(seg) = segment
    {
        seg.joined = true;
    }
    let content = r
        .pointer("/message/content")
        .map_or_else(String::new, |c| mask(&text_of(c)));
    if !is_boundary(r, &content) {
        return;
    }
    if let Some(seg) = segment.take()
        && let (Some(cur), Some(row)) = (conv.turns.last_mut(), final_rows.last_mut())
    {
        close_segment(seg, cur, row);
    }
    let opens_turn = is_human_prompt(r) && !systemish(&content);
    let meta = r.get("isMeta").and_then(Value::as_bool) == Some(true);
    // A Switchboard wake is typed, so its origin reads as a person's;
    // its text says Switchboard typed it.
    let wake = (str_field(r, "turnOrigin").is_some_and(|o| WAKE_ORIGINS.contains(&o))
        && (meta || systemish(&content)))
        || switchboard_wake(&content);
    if !opens_turn
        && wake
        && let (Some(cur), Some(row)) = (conv.turns.last(), final_rows.last())
    {
        let len = cur.activity.len();
        *segment = Some(Segment {
            final_text: cur.final_text.clone(),
            end: cur.end,
            final_row: *row,
            // The notification's own row, which the plain parse pushes.
            system_row: (!meta).then_some(len),
            joined: false,
            reply: None,
        });
    }
}

/// The transcript with `mask` over every text before it is cut to a
/// cap or shortened to a line, so a masked value crossing a cut is
/// still found whole (the remote port's rule: mask the complete source
/// text, then cut). With `fold`, for a standing agent, a wake's silent
/// reply leaves the turn it attaches to as it was and counts there.
fn parse_with(text: &str, mask: &dyn Fn(&str) -> String, fold: bool) -> Conversation {
    let recs: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();

    let results = index_tool_results(&recs, mask);

    let mut conv = Conversation::default();
    let mut totals = Totals::default();
    let mut cwd_seen = false;
    // Per turn, the activity row its `final_text` came from.
    let mut final_rows: Vec<Option<usize>> = Vec::new();
    let mut segment: Option<Segment> = None;
    for r in &recs {
        let kind = str_field(r, "type");
        // Each `/rename` appends one; the latest is the current name.
        if kind == Some("custom-title")
            && let Some(title) = str_field(r, "customTitle")
        {
            conv.title = Some(mask(title));
        }
        let sidechain = r.get("isSidechain").and_then(Value::as_bool) == Some(true);
        // Tokens count wherever they were spent: a subagent's sidechain
        // and a record before the first prompt cost as much as any other.
        if kind == Some("assistant") {
            totals.add(r, !sidechain && !conv.turns.is_empty());
        }
        if sidechain {
            continue;
        }
        let at = str_field(r, "timestamp").and_then(parse_time);
        if at.is_some() {
            conv.start = conv.start.or(at);
            conv.end = at;
        }
        // First value wins for the metadata fields, as in the viewer.
        // `cwd` is read for parity but the record already knows its own.
        if conv.version.is_none() {
            conv.version = str_field(r, "version").map(str::to_owned);
        }
        if conv.branch.is_none() {
            conv.branch = str_field(r, "gitBranch").map(str::to_owned);
        }
        if !cwd_seen && str_field(r, "cwd").is_some() {
            cwd_seen = true;
        }

        if fold {
            fold_record(r, mask, &mut conv, &mut final_rows, &mut segment);
        }

        if is_human_prompt(r) {
            let content = r
                .pointer("/message/content")
                .map_or_else(String::new, |c| mask(&text_of(c)));
            if systemish(&content) {
                if let Some(cur) = conv.turns.last_mut() {
                    cur.activity
                        .push(activity(ActivityKind::System, short(&content, 120), at));
                }
                continue;
            }
            final_rows.push(None);
            conv.turns.push(Turn {
                n: conv.turns.len() + 1,
                at,
                end: at,
                user: content,
                permission_mode: str_field(r, "permissionMode").map(str::to_owned),
                ..Turn::default()
            });
            continue;
        }

        let Some(cur) = conv.turns.last_mut() else {
            continue;
        };
        match kind {
            Some("assistant") => {
                if let Some(row) = assistant_record(cur, r, &results, at, mask) {
                    if let Some(last) = final_rows.last_mut() {
                        *last = Some(row);
                    }
                    match &mut segment {
                        Some(seg) => seg.reply = Some((row, at)),
                        // Text outside a wake is a reply that was shown.
                        None => cur.silent = None,
                    }
                }
            }
            Some("system") if str_field(r, "subtype") != Some("bridge_status") => {
                if let Some(c) = str_field(r, "content").filter(|c| !c.trim().is_empty()) {
                    cur.activity
                        .push(activity(ActivityKind::System, short(&mask(c), 120), at));
                }
            }
            _ => {}
        }
    }
    if let Some(seg) = segment.take()
        && let (Some(cur), Some(row)) = (conv.turns.last_mut(), final_rows.last_mut())
    {
        close_segment(seg, cur, row);
    }
    totals.finish(&mut conv);

    // The final response is also a text activity: show it once. It is
    // the row the final text came from, which after a silent wake is
    // not the last text row. (The viewer only drops it when it is the
    // very last line; a hook or notification line after it would leave
    // the duplicate.)
    for (turn, row) in conv.turns.iter_mut().zip(final_rows) {
        if let Some(i) = row {
            turn.activity.remove(i);
        }
    }
    conv
}

/// Tool results arrive as later `user` records, but they are shown on
/// the tool call that produced them, so index them first.
fn index_tool_results(
    recs: &[Value],
    mask: &dyn Fn(&str) -> String,
) -> HashMap<String, ToolResult> {
    let mut results: HashMap<String, ToolResult> = HashMap::new();
    for r in recs {
        if str_field(r, "type") != Some("user") {
            continue;
        }
        let Some(blocks) = r.pointer("/message/content").and_then(Value::as_array) else {
            continue;
        };
        for b in blocks {
            if str_field(b, "type") != Some("tool_result") {
                continue;
            }
            let Some(id) = str_field(b, "tool_use_id") else {
                continue;
            };
            let content = b.get("content").map_or_else(String::new, text_of);
            results.insert(
                id.to_owned(),
                ToolResult {
                    error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    text: cap(&mask(&content), DETAIL_CAP),
                },
            );
        }
    }
    results
}

/// The model name Claude Code gives the messages it writes itself (an
/// API error, an interrupted turn); no model ran, so nothing is counted.
const SYNTHETIC: &str = "<synthetic>";

/// What the assistant messages add up to over a conversation.
#[derive(Default)]
struct Totals {
    model: Option<String>,
    last_usage: Option<Usage>,
    /// Each message's model and usage by `message.id`. A message with
    /// several content blocks is written as one record per block, each
    /// carrying the message's usage repeated (the last record wins).
    by_id: HashMap<String, (Option<String>, Usage)>,
    /// Records with usage but no `message.id`, each counted once.
    loose: Vec<(Option<String>, Usage)>,
}

impl Totals {
    /// Count one assistant record. Only a `main_chain` record says what
    /// the model holds in context now and which model that is.
    fn add(&mut self, r: &Value, main_chain: bool) {
        let msg = r.get("message").unwrap_or(&Value::Null);
        let model = str_field(msg, "model");
        let synthetic = model == Some(SYNTHETIC);
        if let Some(u) = msg.get("usage") {
            let this = Usage {
                input: num(u, "input_tokens"),
                output: num(u, "output_tokens"),
                cache_read: num(u, "cache_read_input_tokens"),
                cache_create: num(u, "cache_creation_input_tokens"),
            };
            if main_chain {
                self.last_usage = Some(this);
            }
            if !synthetic {
                let entry = (model.map(str::to_owned), this);
                match str_field(msg, "id") {
                    Some(id) => {
                        self.by_id.insert(id.to_owned(), entry);
                    }
                    None => self.loose.push(entry),
                }
            }
        }
        if main_chain
            && !synthetic
            && let Some(m) = model
        {
            self.model = Some(m.to_owned());
        }
    }

    /// Set `conv`'s model, total, total per model and last main-chain
    /// usage. A message that names no model counts in the total only.
    fn finish(self, conv: &mut Conversation) {
        let mut usage = Usage::default();
        let mut models: BTreeMap<String, Usage> = BTreeMap::new();
        for (model, u) in self.by_id.into_values().chain(self.loose) {
            usage += u;
            if let Some(m) = model {
                *models.entry(m).or_default() += u;
            }
        }
        conv.model = self.model;
        conv.usage = usage;
        conv.models = models;
        conv.last_usage = self.last_usage;
    }
}

/// One assistant message's blocks (thinking, text, tool calls) applied
/// to the current turn.
/// Returns the row of the text it added, which is the turn's final text
/// now; `None` for a message with no text.
fn assistant_record(
    cur: &mut Turn,
    r: &Value,
    results: &HashMap<String, ToolResult>,
    at: Option<SystemTime>,
    mask: &dyn Fn(&str) -> String,
) -> Option<usize> {
    let msg = r.get("message").cloned().unwrap_or(Value::Null);
    cur.assistant_msgs += 1;
    cur.end = at.or(cur.end);
    let blocks = match msg.get("content") {
        Some(Value::String(s)) => vec![serde_json::json!({"type": "text", "text": s})],
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let mut texts = Vec::new();
    // Where the message's text goes in the activity list: before any
    // tool call that followed it in the same message.
    let mut text_at = None;
    for b in &blocks {
        match str_field(b, "type") {
            Some("thinking") => cur.thinking += 1,
            Some("text") => {
                if let Some(t) = str_field(b, "text").filter(|t| !t.trim().is_empty()) {
                    text_at.get_or_insert(cur.activity.len());
                    texts.push(mask(t));
                }
            }
            Some("tool_use") => {
                cur.tools += 1;
                let outcome = str_field(b, "id").and_then(|id| results.get(id));
                let error = outcome.is_some_and(|o| o.error);
                if error {
                    cur.errors += 1;
                }
                let name = str_field(b, "name").unwrap_or("?");
                let input = b.get("input").map_or_else(String::new, |i| {
                    mask(&serde_json::to_string_pretty(i).unwrap_or_default())
                });
                let path = b.get("input").and_then(|i| {
                    if name == "Bash" {
                        i.get("command")
                            .and_then(Value::as_str)
                            .and_then(shell_write_target)
                    } else {
                        i.get("file_path")
                            .or_else(|| i.get("notebook_path"))
                            .and_then(Value::as_str)
                            .map(PathBuf::from)
                    }
                });
                cur.activity.push(Activity {
                    kind: ActivityKind::Tool,
                    line: mask(&tool_line(b)),
                    at,
                    error,
                    detail: Some(ToolDetail {
                        name: name.to_owned(),
                        input: cap(&input, DETAIL_CAP),
                        result: outcome.map(|o| o.text.clone()).unwrap_or_default(),
                        path,
                    }),
                    text: None,
                });
            }
            _ => {}
        }
    }
    if !texts.is_empty() {
        let joined = texts.join("\n\n");
        // Last text wins: it is the turn's final response.
        let mut a = activity(ActivityKind::Text, short(&joined, 140), at);
        a.text = Some(joined.clone());
        let at_index = text_at.unwrap_or(cur.activity.len());
        cur.activity.insert(at_index, a);
        cur.final_text = joined;
        return Some(at_index);
    }
    None
}

fn activity(kind: ActivityKind, line: String, at: Option<SystemTime>) -> Activity {
    Activity {
        kind,
        line,
        at,
        error: false,
        detail: None,
        text: None,
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn num(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// A message's content, as a string or a list of blocks, flattened to
/// the text blocks joined by newlines.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| str_field(b, "type") == Some("text"))
            .filter_map(|b| str_field(b, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Whitespace collapsed to single spaces and cut to `n` characters
/// with an ellipsis.
fn short(s: &str, n: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= n {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(n.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Cut to `n` characters, noting the cut.
fn cap(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(n).collect();
        out.push_str("\n… (truncated)");
        out
    }
}

/// `2026-09-06T07:28:41.672Z` and other RFC 3339 forms.
fn parse_time(s: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(SystemTime::from)
}

/// A `user` record the person typed: not a subagent's, not injected
/// context, not a tool result.
fn is_human_prompt(r: &Value) -> bool {
    if str_field(r, "type") != Some("user") {
        return false;
    }
    let flag = |k: &str| r.get(k).and_then(Value::as_bool) == Some(true);
    if flag("isSidechain") || flag("isMeta") || flag("isCompactSummary") {
        return false;
    }
    match r.pointer("/message/content") {
        Some(Value::String(_)) => true,
        Some(Value::Array(blocks)) => {
            let has = |t: &str| blocks.iter().any(|b| str_field(b, "type") == Some(t));
            has("text") && !has("tool_result")
        }
        _ => false,
    }
}

fn switchboard_wake(text: &str) -> bool {
    is_event_line(text) || is_scheduled_wake(text)
}

fn systemish(text: &str) -> bool {
    let t = text.trim_start();
    SYSTEMISH.iter().any(|tag| t.starts_with(tag)) || switchboard_wake(t)
}

/// One-line description of a `tool_use` block, per tool.
fn tool_line(block: &Value) -> String {
    let name = str_field(block, "name").unwrap_or("?");
    let Some(inp) = block.get("input").and_then(Value::as_object) else {
        return name.to_owned();
    };
    let s = |k: &str| inp.get(k).and_then(Value::as_str).unwrap_or("");
    let first_of = |keys: &[&str]| {
        keys.iter()
            .map(|k| s(k))
            .find(|v| !v.is_empty())
            .unwrap_or("")
            .to_owned()
    };
    match name {
        "Bash" => format!(
            "Bash: {}",
            short(&first_of(&["description", "command"]), 100)
        ),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            format!("{name}: {}", first_of(&["file_path", "notebook_path"]))
        }
        "Grep" | "Glob" => {
            let path = s("path");
            let suffix = if path.is_empty() {
                String::new()
            } else {
                format!(" in {path}")
            };
            format!("{name}: {}{suffix}", s("pattern"))
        }
        "Agent" | "Task" => {
            let sub = inp
                .get("subagent_type")
                .and_then(Value::as_str)
                .unwrap_or("general");
            format!(
                "Agent[{sub}]: {}",
                short(&first_of(&["description", "prompt"]), 90)
            )
        }
        "Skill" => format!("Skill: /{} {}", s("skill"), short(s("args"), 60)),
        "AskUserQuestion" => {
            let q = inp
                .get("questions")
                .and_then(Value::as_array)
                .and_then(|qs| qs.first())
                .and_then(|q| str_field(q, "question"))
                .unwrap_or("");
            format!("AskUserQuestion: {}", short(q, 90))
        }
        "WebFetch" | "WebSearch" => format!("{name}: {}", short(&first_of(&["url", "query"]), 90)),
        "Artifact" => {
            let action = inp
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("publish");
            format!("Artifact[{action}]: {}", first_of(&["file_path", "url"]))
        }
        "TodoWrite" => {
            let n = inp
                .get("todos")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            format!("TodoWrite: {n} items")
        }
        _ => inp
            .values()
            .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
            .map_or_else(|| name.to_owned(), |v| format!("{name}: {}", short(v, 90))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::UNIX_EPOCH;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-small.jsonl")
    }

    fn conversation() -> Conversation {
        parse(&std::fs::read_to_string(fixture()).unwrap())
    }

    #[test]
    fn the_latest_rename_is_the_title() {
        let mut text = std::fs::read_to_string(fixture()).unwrap();
        text.push_str(
            "{\"type\":\"custom-title\",\"customTitle\":\"renamed-later\",\"sessionId\":\"x\"}\n",
        );
        assert_eq!(parse(&text).title.as_deref(), Some("renamed-later"));
    }

    #[test]
    fn turns_follow_human_prompts() {
        let c = conversation();
        // Three typed prompts plus the "[Request interrupted]" text the
        // client writes as a user message, which the viewer counts too.
        assert_eq!(c.turns.len(), 4);
        assert_eq!(c.turns[0].user, "reply with the single word pong");
        assert_eq!(c.turns[0].final_text, "pong");
        assert_eq!(c.turns[0].assistant_msgs, 1);
        assert!(
            c.turns[0].activity.is_empty() || c.turns[0].activity[0].kind != ActivityKind::Text
        );
        assert_eq!(c.title.as_deref(), Some("explain-repo"));
        assert_eq!(c.branch.as_deref(), Some("main"));
        assert_eq!(c.version.as_deref(), Some("2.1.263"));
    }

    #[test]
    fn a_transcript_reported_with_a_space_in_its_directory_is_found_under_the_dash() {
        let dir = std::env::temp_dir().join(format!("sbt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("-Users-x-Library-Application-Support-Dispatch-w1");
        std::fs::create_dir_all(&real).unwrap();
        let text = std::fs::read_to_string(fixture()).unwrap();
        std::fs::write(real.join("s.jsonl"), &text).unwrap();
        let reported = dir
            .join("-Users-x-Library-Application Support-Dispatch-w1")
            .join("s.jsonl");
        assert_eq!(locate(&reported), real.join("s.jsonl"));
        let handle = ResumeHandle::ClaudeCode {
            session_id: uuid::Uuid::parse_str(&conversation_id(&text)).unwrap(),
            transcript: Some(reported),
        };
        let cloned = ClaudeTranscripts.clone_all(&handle).unwrap();
        let ResumeHandle::ClaudeCode {
            transcript: Some(copy),
            ..
        } = cloned
        else {
            panic!("a Claude handle")
        };
        assert_eq!(
            copy.parent(),
            Some(real.as_path()),
            "the copy goes beside the real file"
        );
        let missing = dir.join("nowhere").join("s.jsonl");
        assert_eq!(locate(&missing), missing, "no guess when nothing is there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fork_keeps_the_turns_before_the_cut_under_the_new_id() {
        let text = std::fs::read_to_string(fixture()).unwrap();
        let old = &conversation_id(&text);
        let forked = fork(&text, Some(2), old, "new-id").unwrap();
        let c = parse(&forked);
        assert_eq!(c.turns.len(), 1);
        assert_eq!(c.turns[0].user, "reply with the single word pong");
        assert_eq!(c.turns[0].final_text, "pong");
        assert!(!forked.contains(old), "the old id is gone");
        assert!(forked.contains("\"sessionId\":\"new-id\""));
        // Before the first prompt: only the preamble. Past the end: nothing.
        assert_eq!(
            parse(&fork(&text, Some(1), old, "n").unwrap()).turns.len(),
            0
        );
        assert!(fork(&text, Some(99), old, "n").is_none());
    }

    fn conversation_id(text: &str) -> String {
        text.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find_map(|r| str_field(&r, "sessionId").map(str::to_owned))
            .unwrap()
    }

    #[test]
    fn shell_write_targets() {
        let t = |c: &str| shell_write_target(c).map(|p| p.display().to_string());
        assert_eq!(
            t("cd /w/orchard && cat > plans/a.md <<'EOF'\n# hi\nEOF"),
            Some("/w/orchard/plans/a.md".into())
        );
        assert_eq!(t("cat >plans/a.md <<EOF"), Some("plans/a.md".into()));
        assert_eq!(t("echo x >> \"/abs/b.md\""), Some("/abs/b.md".into()));
        assert_eq!(t("printf x | tee -a notes.md"), Some("notes.md".into()));
        assert_eq!(t("cargo test 2>/dev/null"), None);
        assert_eq!(t("cargo test 2>&1 | head"), None);
        assert_eq!(t("ls -la"), None);
        let wrong: Vec<String> = SHELL_WRITES
            .iter()
            .flat_map(|(want, commands)| commands.iter().map(move |c| (*want, *c)))
            .filter_map(|(want, c)| {
                let got = t(c);
                (got.as_deref() != want).then(|| format!("{c}: {got:?}, not {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The file each group of command lines writes; `None` where there is
    /// none, or only the running shell could say which.
    const SHELL_WRITES: &[(Option<&str>, &[&str])] = &[
        // Quoting.
        (
            Some("/Users/me/Library/Application Support/Switchboard/standing/ops/review.md"),
            &[
                r#"cd "/Users/me/Library/Application Support/Switchboard/standing/ops" && cat > review.md <<'EOF'"#,
            ],
        ),
        (
            Some("my notes.md"),
            &[
                r#"cat > "my notes.md""#,
                r#"echo x | tee "my notes.md""#,
                r"cat > my\ notes.md",
            ],
        ),
        (Some("$a/f"), &["cat > '$a/f'", r"cat > \$a/f"]),
        (Some("~/f"), &["cat > '~/f'", r#"cat > "~/f""#]),
        (Some("/a $b/f"), &["cd '/a $b' && cat > f"]),
        (Some("a#b"), &["cat > a#b"]),
        // Operators with and without spaces, and a `cd` before the write.
        (
            Some("f"),
            &[
                "echo 'a > b' > f",
                "echo x>f",
                "x&&cat >f",
                "(cd /x && make) && cat > f",
                "(cd /a && cd b) && cat > f",
                "((cd /x && make) && cat > f)",
                "(((x>5)) && cat > f)",
                "echo [[ > f",
                "cat > f # it's",
            ],
        ),
        (Some("out"), &["echo x >|out", "echo x >! out"]),
        (Some("/a b/f"), &[r#"cd "/a b"; cat > f"#]),
        (
            Some("/x/f"),
            &[
                "cd /x; cat > f",
                "cd /x&&cat >f",
                "(cd /x && cat > f)",
                "cd $D && cd /x && cat > f",
            ],
        ),
        // A relative `cd` joins the directory before it, an absolute one
        // replaces it, and a group's end restores the one before the group.
        (
            Some("/a/b/f"),
            &["cd /a && cd b && cat > f", "(cd /a && cd b && cat > f)"],
        ),
        (Some("a/b/f"), &["cd a && cd b && cat > f"]),
        (
            Some("/b/f"),
            &[
                "cd a && cd /b && cat > f",
                "cd /a && cd $D && cd /b && cat > f",
            ],
        ),
        (Some("/a/f"), &["cd /a && (cd b && make) && cat > f"]),
        // An absolute target does not depend on the directory.
        (
            Some("/abs/f"),
            &[
                "cd && cat > /abs/f",
                "cd $D && cat > /abs/f",
                "cd -P /x && cat > /abs/f",
            ],
        ),
        // Groups, arithmetic, tests and a line cut after the target.
        (
            Some("log.md"),
            &[
                r#"echo "$(date)" > log.md"#,
                r#"cat > log.md && echo "two"#,
                "((n>0)) && echo hi > log.md",
                "for ((i=2; i>0; i--)); do echo a > log.md; done",
                "[[ $a>b ]] || echo hi > log.md",
                "if [[ $a > b ]]; then echo hi > log.md; fi",
            ],
        ),
        (
            None,
            &[
                // Nothing is written.
                r#"echo "a > b""#,
                r#"echo "$(printf "> x")""#,
                "(( x>5 ))",
                "[[ $a>b ]]",
                "ls # > old.md",
                "x > /dev/null",
                // Only the first line is read.
                "ls\ncat > f",
                "cat <<EOF\necho x > f\nEOF",
                // Descriptor and `&` forms.
                "echo x >&2",
                "echo x &>out",
                "echo x 2> err",
                "echo x 1>out",
                // Only the shell knows the target.
                "cat > $OUT/f",
                r#"cat > "$OUT/f""#,
                "cat > ${OUT}/f",
                "cat > ~/f",
                "cat > $(mktemp -d)/f",
                "cat > `mktemp`",
                r#"cat > "$(mktemp)""#,
                r"cat > $'a\'b'",
                // Only the shell knows the directory.
                "cd $D && cat > f",
                "cd ~/x && cat > f",
                r#"cd "$(dirname "$0")" && cat > f"#,
                "cd $D && cd sub && cat > f",
                "cd /a && cd $D && cd b && cat > f",
                "cd && cat > f",
                "cd && cd sub && cat > f",
                "cd - && cat > f",
                r#"cd "-" && cat > f"#,
                // The line ends inside the target or the directory.
                r#"cat > "my notes"#,
                r#"cat > f""#,
                r#"cd "/a && cat > f"#,
                r"cat > f\",
                "echo x > $(",
            ],
        ),
    ];

    #[test]
    fn clone_before_writes_a_private_sibling_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jsonl");
        std::fs::copy(fixture(), &src).unwrap();
        let text = std::fs::read_to_string(&src).unwrap();
        let handle = ResumeHandle::ClaudeCode {
            session_id: conversation_id(&text).parse().unwrap(),
            transcript: Some(src.clone()),
        };
        let cloned = ClaudeTranscripts.clone_before(&handle, 3).unwrap();
        let ResumeHandle::ClaudeCode {
            session_id,
            transcript: Some(path),
        } = &cloned
        else {
            panic!("{cloned:?}")
        };
        assert_eq!(path.parent(), src.parent());
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            format!("{session_id}.jsonl")
        );
        assert_eq!(ClaudeTranscripts.read(&cloned).unwrap().turns.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&src).unwrap(),
            text,
            "source untouched"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(ClaudeTranscripts.clone_before(&handle, 99).is_err());
        let whole = ClaudeTranscripts.clone_all(&handle).unwrap();
        assert_eq!(
            ClaudeTranscripts.read(&whole).unwrap().turns.len(),
            ClaudeTranscripts.read(&handle).unwrap().turns.len()
        );
        assert_ne!(whole.provider_id(), handle.provider_id());
    }

    #[test]
    fn rejected_tool_is_an_error_activity() {
        let c = conversation();
        let t = &c.turns[1];
        assert_eq!(t.errors, 1);
        let tool = t
            .activity
            .iter()
            .find(|a| a.kind == ActivityKind::Tool)
            .unwrap();
        assert!(tool.error);
        assert_eq!(tool.line, "AskUserQuestion: Do you prefer red or blue?");
        assert!(tool.detail.as_ref().unwrap().result.contains("rejected"));
        assert!(t.final_text.is_empty(), "interrupted turn has no answer");
    }

    #[test]
    fn bash_tool_carries_input_and_result() {
        let c = conversation();
        let t = c.turns.last().unwrap();
        let tool = t
            .activity
            .iter()
            .find(|a| a.kind == ActivityKind::Tool)
            .unwrap();
        assert_eq!(tool.line, "Bash: Read crate name from Cargo.toml");
        let d = tool.detail.as_ref().unwrap();
        assert_eq!(d.name, "Bash");
        assert!(d.input.contains("Cargo.toml"));
        assert!(d.result.contains("switchboard"));
        assert!(t.final_text.contains("switchboard"));
        // The final text is not repeated as a text activity.
        assert!(t.activity.iter().all(|a| a.kind != ActivityKind::Text));
    }

    #[test]
    fn meta_and_usage_are_summed() {
        let c = conversation();
        assert!(c.usage.output > 0);
        assert!(c.usage.cache_read > 0);
        assert_eq!(c.model.as_deref(), Some("claude-fable-5-1"));
        assert!(c.start.unwrap() > UNIX_EPOCH);
        assert!(c.end.unwrap() > c.start.unwrap());
    }

    #[test]
    fn last_usage_is_the_final_assistant_message() {
        let c = conversation();
        let ctx = c.context_tokens().expect("fixture has assistant messages");
        assert!(ctx > 0);
        // One message never exceeds the sum over all of them.
        assert!(ctx <= c.usage.input + c.usage.cache_read + c.usage.cache_create);

        let text = concat!(
            r#"{"type":"user","message":{"role":"user","content":"hi"},"timestamp":"2026-01-01T00:00:00Z"}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","model":"m","content":"a","usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":100,"cache_creation_input_tokens":5}},"timestamp":"2026-01-01T00:00:01Z"}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","model":"m","content":"b","usage":{"input_tokens":20,"output_tokens":2,"cache_read_input_tokens":200,"cache_creation_input_tokens":7}},"timestamp":"2026-01-01T00:00:02Z"}"#,
        );
        let c = parse(text);
        assert_eq!(c.usage.input, 30);
        assert_eq!(c.context_tokens(), Some(20 + 200 + 7));
    }

    /// An assistant record with an id, a model, and the given blocks
    /// and usage figures.
    fn assistant(id: &str, model: &str, blocks: &str, usage: &str, extra: &str) -> String {
        format!(
            r#"{{"type":"assistant"{extra},"message":{{"id":"{id}","model":"{model}","content":[{blocks}],"usage":{{{usage}}}}}}}"#
        )
    }

    const PROMPT: &str = r#"{"type":"user","message":{"role":"user","content":"hi"}}"#;

    #[test]
    fn one_message_in_several_records_counts_once() {
        let u = r#""input_tokens":1,"output_tokens":30,"cache_read_input_tokens":1000,"cache_creation_input_tokens":0"#;
        let text = [
            PROMPT.to_owned(),
            assistant("msg1", "m", r#"{"type":"thinking","thinking":"hm"}"#, u, ""),
            assistant("msg1", "m", r#"{"type":"text","text":"looking"}"#, u, ""),
            assistant(
                "msg1",
                "m",
                r#"{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/a"}}"#,
                u,
                "",
            ),
        ]
        .join("\n");
        let c = parse(&text);
        assert_eq!(c.usage.output, 30);
        assert_eq!(c.usage.cache_read, 1000);
        assert_eq!(c.models.len(), 1);
        assert_eq!(c.models["m"], c.usage);
        let t = &c.turns[0];
        assert_eq!(t.thinking, 1);
        assert_eq!(t.tools, 1);
        assert_eq!(t.final_text, "looking");
    }

    #[test]
    fn synthetic_records_are_not_counted() {
        let text = [
            PROMPT.to_owned(),
            assistant(
                "s1",
                "<synthetic>",
                r#"{"type":"text","text":"x"}"#,
                r#""input_tokens":7,"output_tokens":7"#,
                "",
            ),
            assistant(
                "r1",
                "real",
                r#"{"type":"text","text":"y"}"#,
                r#""input_tokens":2,"output_tokens":3"#,
                "",
            ),
        ]
        .join("\n");
        let c = parse(&text);
        assert_eq!(c.usage.input, 2);
        assert_eq!(c.usage.output, 3);
        assert_eq!(c.models.keys().collect::<Vec<_>>(), ["real"]);
        assert_eq!(c.model.as_deref(), Some("real"));
    }

    #[test]
    fn totals_are_kept_per_model() {
        let text = [
            PROMPT.to_owned(),
            assistant("a", "m1", "", r#""output_tokens":10"#, ""),
            assistant("b", "m2", "", r#""output_tokens":5"#, ""),
        ]
        .join("\n");
        let c = parse(&text);
        assert_eq!(c.models["m1"].output, 10);
        assert_eq!(c.models["m2"].output, 5);
        assert_eq!(c.usage.output, 15);
        assert_eq!(c.model.as_deref(), Some("m2"));
    }

    #[test]
    fn sidechain_and_pre_prompt_records_count_tokens_only() {
        let text = [
            assistant(
                "pre",
                "main",
                "",
                r#""input_tokens":1,"output_tokens":100"#,
                "",
            ),
            PROMPT.to_owned(),
            assistant(
                "a",
                "main",
                "",
                r#""input_tokens":4,"output_tokens":10"#,
                "",
            ),
            assistant(
                "side",
                "sub",
                "",
                r#""input_tokens":9,"output_tokens":20"#,
                r#","isSidechain":true"#,
            ),
        ]
        .join("\n");
        let c = parse(&text);
        assert_eq!(c.usage.output, 130);
        assert_eq!(c.models["main"].output, 110);
        assert_eq!(c.models["sub"].output, 20);
        assert_eq!(c.model.as_deref(), Some("main"));
        assert_eq!(c.last_usage.map(|u| u.input), Some(4));
        assert_eq!(c.turns.len(), 1);
        assert_eq!(c.turns[0].assistant_msgs, 1);
    }

    #[test]
    fn text_before_the_answer_keeps_its_whole_message_in_order() {
        let long = "x".repeat(300);
        let text = format!(
            concat!(
                r#"{{"type":"user","message":{{"role":"user","content":"hi"}}}}"#,
                "\n",
                r#"{{"type":"assistant","message":{{"model":"m","content":[{{"type":"text","text":"{long}"}},{{"type":"tool_use","id":"t1","name":"Read","input":{{"file_path":"/a"}}}}]}}}}"#,
                "\n",
                r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","content":"ok"}}]}}}}"#,
                "\n",
                r#"{{"type":"assistant","message":{{"model":"m","content":[{{"type":"text","text":"done"}}]}}}}"#,
            ),
            long = long
        );
        let c = parse(&text);
        let t = &c.turns[0];
        assert_eq!(t.final_text, "done");
        // The text comes before the tool call it was written with, as an
        // excerpt on the line and the whole message beside it.
        assert_eq!(t.activity.len(), 2);
        assert_eq!(t.activity[0].kind, ActivityKind::Text);
        assert!(t.activity[0].line.len() < long.len());
        assert_eq!(t.activity[0].text.as_deref(), Some(long.as_str()));
        assert_eq!(t.activity[1].kind, ActivityKind::Tool);
        assert_eq!(
            t.activity[1].detail.as_ref().and_then(|d| d.path.clone()),
            Some(PathBuf::from("/a"))
        );
    }

    #[test]
    fn systemish_prompts_attach_to_the_current_turn() {
        let text = concat!(
            r#"{"type":"user","message":{"role":"user","content":"hi"},"timestamp":"2026-01-01T00:00:00Z"}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"<system-reminder>ignore</system-reminder>"}}"#,
            "\n",
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"subagent"}}"#,
            "\n",
            "not json\n",
            r#"{"type":"assistant","message":{"model":"m","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}}"#,
        );
        let c = parse(text);
        assert_eq!(c.turns.len(), 1);
        assert_eq!(c.turns[0].activity.len(), 1);
        assert_eq!(c.turns[0].activity[0].kind, ActivityKind::System);
        assert_eq!(c.turns[0].final_text, "a\n\nb");
    }

    #[test]
    fn tool_lines_per_tool() {
        let line = |v: Value| tool_line(&v);
        assert_eq!(
            line(serde_json::json!({"name":"Read","input":{"file_path":"/a.rs"}})),
            "Read: /a.rs"
        );
        assert_eq!(
            line(serde_json::json!({"name":"Grep","input":{"pattern":"fn","path":"src"}})),
            "Grep: fn in src"
        );
        assert_eq!(
            line(serde_json::json!({"name":"TodoWrite","input":{"todos":[{},{}]}})),
            "TodoWrite: 2 items"
        );
        assert_eq!(
            line(serde_json::json!({"name":"Custom","input":{"n":1,"q":"hello"}})),
            "Custom: hello"
        );
        assert_eq!(line(serde_json::json!({"name":"Bare"})), "Bare");
    }

    /// Spike 22: what the largest transcript costs to read and parse,
    /// which bounds what the remote port can serve. Run with
    /// `SWITCHBOARD_SPIKE_TRANSCRIPT=<path> cargo test --release --lib
    /// parse_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement against a transcript named in the environment"]
    fn parse_timing() {
        let path = std::env::var("SWITCHBOARD_SPIKE_TRANSCRIPT").expect("a transcript path");
        let t0 = std::time::Instant::now();
        let text = std::fs::read_to_string(&path).unwrap();
        let read = t0.elapsed();
        let t1 = std::time::Instant::now();
        let conversation = parse(&text);
        let parsed = t1.elapsed();
        let turn_text: usize = conversation
            .turns
            .iter()
            .map(|t| {
                t.user.len()
                    + t.final_text.len()
                    + t.activity
                        .iter()
                        .map(|a| a.text.as_deref().map_or(0, str::len) + a.line.len())
                        .sum::<usize>()
            })
            .sum();
        println!(
            "parse_timing: {} bytes read in {read:?}, parsed in {parsed:?}: {} turns, {} bytes of turn text kept",
            text.len(),
            conversation.turns.len(),
            turn_text
        );
    }

    #[test]
    fn unbound_codex_has_no_transcript() {
        let r = ClaudeTranscripts.read(&ResumeHandle::Codex {
            rollout_id: "x".into(),
            transcript: None,
        });
        assert!(r.unwrap_err().contains("no transcript path"));
        let handle = ResumeHandle::ClaudeCode {
            session_id: uuid::Uuid::nil(),
            transcript: Some(fixture()),
        };
        assert!(ClaudeTranscripts.modified(&handle).is_some());
        assert_eq!(ClaudeTranscripts.read(&handle).unwrap().turns.len(), 4);
    }

    /// A standing agent's silent wakes, on records shaped as
    /// `spikes/29-silent-turn` measured them, with invented text.
    mod fold {
        use super::*;
        use crate::core::SilentRun;
        use crate::core::standing::SILENT_REPLY;
        use serde_json::json;

        fn ts(s: u32) -> String {
            format!("2026-11-30T10:{:02}:{:02}Z", s / 60, s % 60)
        }

        fn at(s: u32) -> Option<SystemTime> {
            parse_time(&ts(s))
        }

        fn typed(text: &str, s: u32) -> Value {
            json!({"type":"user","message":{"role":"user","content":text},"timestamp":ts(s),
                "origin":{"kind":"human"},"promptSource":"typed","turnOrigin":"human"})
        }

        fn notification(s: u32) -> Value {
            json!({"type":"user","timestamp":ts(s),
                "message":{"role":"user","content":"<task-notification>\n<status>completed</status>\n</task-notification>"},
                "origin":{"kind":"task-notification"},"promptSource":"system","turnOrigin":"task_notification"})
        }

        fn scheduled(s: u32) -> Value {
            json!({"type":"user","isMeta":true,"timestamp":ts(s),
                "message":{"role":"user","content":"check the build"},
                "promptSource":"system","turnOrigin":"scheduled"})
        }

        fn handback(s: u32) -> Value {
            json!({"type":"user","isMeta":true,"timestamp":ts(s),
                "message":{"role":"user","content":"Another Claude session sent a report: ok"},
                "origin":{"kind":"peer","handback":true},"promptSource":"system","turnOrigin":"peer"})
        }

        /// A ticket event's line: typed by Switchboard, so its origin
        /// reads as a person's.
        fn ticket(s: u32) -> Value {
            typed(
                "Switchboard ticket event, not the owner: d1 merged. Then: close the item.",
                s,
            )
        }

        fn reply(text: &str, s: u32) -> Value {
            json!({"type":"assistant","timestamp":ts(s),
                "message":{"model":"m","content":[{"type":"text","text":text}]}})
        }

        fn tool(id: &str, s: u32) -> Value {
            json!({"type":"assistant","timestamp":ts(s),
                "message":{"model":"m","content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":"echo hi"}}]}})
        }

        fn result(id: &str, s: u32) -> Value {
            json!({"type":"user","timestamp":ts(s),
                "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"hi"}]}})
        }

        fn queued(mode: &str, kind: &str) -> Value {
            json!({"type":"attachment","attachment":{"type":"queued_command","commandMode":mode,
                "origin":{"kind":kind},"prompt":"also this"}})
        }

        fn text(records: &[Value]) -> String {
            records.iter().map(|r| r.to_string() + "\n").collect()
        }

        fn folded(records: &[Value]) -> Conversation {
            parse_with(&text(records), &|s| s.to_owned(), true)
        }

        fn plain(records: &[Value]) -> Conversation {
            parse(&text(records))
        }

        #[test]
        fn a_silent_wake_of_each_kind_keeps_the_answer_before_it() {
            for opener in [notification, scheduled, handback] {
                let c = folded(&[
                    typed("watch the build", 0),
                    reply("Watching.", 5),
                    opener(60),
                    reply(SILENT_REPLY, 65),
                    opener(120),
                    reply(&format!("{SILENT_REPLY}\n"), 125),
                ]);
                assert_eq!(c.turns.len(), 1);
                let t = &c.turns[0];
                assert_eq!(t.final_text, "Watching.");
                assert_eq!(t.end, at(5));
                assert!(t.activity.is_empty(), "{:?}", t.activity);
                assert_eq!(
                    t.silent,
                    Some(SilentRun {
                        count: 2,
                        last: at(125)
                    })
                );
                // A plain read shows what was written.
                assert_eq!(
                    plain(&[
                        typed("w", 0),
                        reply("Watching.", 5),
                        opener(60),
                        reply(SILENT_REPLY, 65)
                    ])
                    .turns[0]
                        .final_text,
                    SILENT_REPLY
                );
            }
        }

        #[test]
        fn a_real_wake_reply_replaces_the_answer_and_ends_the_run() {
            let c = folded(&[
                typed("watch the build", 0),
                reply("Watching.", 5),
                notification(60),
                reply(SILENT_REPLY, 65),
                notification(120),
                reply("The build broke.", 125),
            ]);
            let t = &c.turns[0];
            assert_eq!(t.final_text, "The build broke.");
            assert_eq!(t.end, at(125));
            assert_eq!(t.silent, None);
            // A silent wake after it counts from one again.
            let c = folded(&[
                typed("watch the build", 0),
                reply("Watching.", 5),
                notification(60),
                reply(SILENT_REPLY, 65),
                notification(120),
                reply("The build broke.", 125),
                scheduled(180),
                reply(SILENT_REPLY, 185),
            ]);
            let t = &c.turns[0];
            assert_eq!(t.final_text, "The build broke.");
            assert_eq!(t.silent.as_ref().map(|r| r.count), Some(1));
        }

        #[test]
        fn a_person_queued_into_a_wake_sees_the_token() {
            let c = folded(&[
                typed("watch", 0),
                reply("Watching.", 5),
                notification(60),
                tool("t1", 61),
                queued("prompt", "human"),
                result("t1", 62),
                reply(SILENT_REPLY, 65),
            ]);
            assert_eq!(c.turns[0].final_text, SILENT_REPLY);
            assert_eq!(c.turns[0].silent, None);
            // A notification queued into a person's turn changes nothing.
            let records = [
                typed("do it", 0),
                tool("t1", 1),
                queued("task-notification", "task-notification"),
                result("t1", 2),
                reply(SILENT_REPLY, 5),
            ];
            assert_eq!(folded(&records), plain(&records));
        }

        #[test]
        fn a_queued_persons_record_is_its_own_turn() {
            let mut queued_turn = typed("then say papaya", 10);
            queued_turn["promptSource"] = json!("queued");
            let c = folded(&[
                typed("count", 0),
                reply("one two", 5),
                queued_turn,
                reply(SILENT_REPLY, 11),
            ]);
            assert_eq!(c.turns.len(), 2);
            assert_eq!(c.turns[1].final_text, SILENT_REPLY);
        }

        #[test]
        fn a_note_before_the_token_stays_and_the_answer_shows_once() {
            let c = folded(&[
                typed("watch", 0),
                reply("Watching.", 5),
                notification(60),
                reply("Looking at the log.", 61),
                tool("t1", 62),
                result("t1", 63),
                reply(SILENT_REPLY, 65),
            ]);
            let t = &c.turns[0];
            assert_eq!(t.final_text, "Watching.");
            let kinds: Vec<_> = t
                .activity
                .iter()
                .map(|a| (a.kind, a.line.as_str()))
                .collect();
            assert_eq!(
                kinds,
                [
                    (ActivityKind::Text, "Looking at the log."),
                    (ActivityKind::Tool, "Bash: echo hi"),
                ]
            );
            assert_eq!(t.tools, 1);
            assert_eq!(t.silent.as_ref().map(|r| r.count), Some(1));
        }

        #[test]
        fn without_a_known_origin_the_token_shows() {
            // A notification with no `turnOrigin` (the stray one after a
            // hand-back) is no boundary.
            let mut stray = notification(60);
            stray.as_object_mut().unwrap().remove("turnOrigin");
            let c = folded(&[
                typed("w", 0),
                reply("Watching.", 5),
                stray,
                reply(SILENT_REPLY, 65),
            ]);
            assert_eq!(c.turns[0].final_text, SILENT_REPLY);
            assert_eq!(c.turns[0].silent, None);
            // An origin this build does not know.
            let mut odd = scheduled(60);
            odd["turnOrigin"] = json!("elsewhere");
            let c = folded(&[
                typed("w", 0),
                reply("Watching.", 5),
                odd,
                reply(SILENT_REPLY, 65),
            ]);
            assert_eq!(c.turns[0].final_text, SILENT_REPLY);
            // A tool result inside the wake does not end it.
            let c = folded(&[
                typed("w", 0),
                reply("Watching.", 5),
                scheduled(60),
                tool("t1", 61),
                result("t1", 62),
                reply(SILENT_REPLY, 65),
            ]);
            assert_eq!(c.turns[0].final_text, "Watching.");
            // A wake that has not replied changes nothing.
            let records = [typed("w", 0), reply("Watching.", 5), notification(60)];
            assert_eq!(folded(&records), plain(&records));
        }

        #[test]
        fn a_wake_origin_on_a_typed_looking_record_opens_its_turn_as_before() {
            let mut odd = scheduled(60);
            odd.as_object_mut().unwrap().remove("isMeta");
            let records = [
                typed("w", 0),
                reply("Watching.", 5),
                odd,
                reply(SILENT_REPLY, 65),
            ];
            let (c, p) = (folded(&records), plain(&records));
            assert_eq!(c.turns.len(), p.turns.len());
            assert_eq!(c.turns.len(), 2);
            assert_eq!(c.turns[1].n, 2);
            assert_eq!(c.turns[1].final_text, SILENT_REPLY);
            assert_eq!(c, p);
        }

        #[test]
        fn scheduled_wakes_hide_only_the_exact_silent_reply_without_an_owner_joining() {
            let prompt = crate::core::schedules::wake_prompt("check\nthe build");
            let wake = typed(&prompt, 60);
            let records = [
                typed("watch", 0),
                reply("Watching.", 5),
                wake.clone(),
                reply(SILENT_REPLY, 65),
            ];
            let c = folded(&records);
            assert_eq!(c.turns.len(), 1);
            assert_eq!(c.turns[0].final_text, "Watching.");
            assert_eq!(c.turns[0].silent.as_ref().unwrap().count, 1);
            assert_eq!(plain(&records).turns[0].final_text, SILENT_REPLY);
            let c = folded(&[
                typed("watch", 0),
                reply("Watching.", 5),
                wake.clone(),
                reply("Build failed.", 65),
            ]);
            assert_eq!(c.turns[0].final_text, "Build failed.");
            let c = folded(&[
                typed("watch", 0),
                reply("Watching.", 5),
                wake,
                queued("prompt", "human"),
                reply(SILENT_REPLY, 65),
            ]);
            assert_eq!(c.turns[0].final_text, SILENT_REPLY);
            assert!(!systemish("Explain Switchboard scheduled wake:"));
        }

        #[test]
        fn a_ticket_line_is_a_system_row_and_a_wake() {
            let records = [
                typed("watch d1", 0),
                reply("Watching.", 5),
                ticket(60),
                reply(SILENT_REPLY, 65),
                typed("what next", 120),
                reply("Nothing.", 125),
            ];
            let p = plain(&records);
            assert_eq!(p.turns.len(), 2);
            assert_eq!(p.turns[1].n, 2);
            assert_eq!(p.turns[1].user, "what next");
            let rows: Vec<_> = p.turns[0].activity.iter().map(|a| a.kind).collect();
            assert_eq!(rows, [ActivityKind::Text, ActivityKind::System]);
            assert_eq!(p.turns[0].final_text, SILENT_REPLY);

            let c = folded(&records);
            assert_eq!(c.turns.len(), 2);
            let t = &c.turns[0];
            assert_eq!(t.final_text, "Watching.");
            assert_eq!(t.end, at(5));
            assert!(t.activity.is_empty(), "{:?}", t.activity);
            assert_eq!(t.silent.as_ref().map(|r| r.count), Some(1));
            assert_eq!(c.turns[1].final_text, "Nothing.");

            // A person queued into it sees the token.
            let c = folded(&[
                typed("watch d1", 0),
                reply("Watching.", 5),
                ticket(60),
                queued("prompt", "human"),
                reply(SILENT_REPLY, 65),
            ]);
            assert_eq!(c.turns[0].final_text, SILENT_REPLY);
            assert_eq!(c.turns[0].silent, None);
        }

        #[test]
        fn an_event_line_is_the_prefix_and_its_colon_at_the_start() {
            assert!(is_event_line(
                "Switchboard ticket event, not the owner: d1 merged"
            ));
            assert!(is_event_line(
                "\n  Switchboard ticket event, not the owner: x"
            ));
            assert!(!is_event_line("switchboard ticket event, not the owner: x"));
            assert!(!is_event_line("Switchboard ticket event, not the owner x"));
            assert!(!is_event_line(
                "see Switchboard ticket event, not the owner: x"
            ));
        }

        #[test]
        fn fork_cuts_where_the_conversation_numbers_turns_past_a_ticket_line() {
            let text = text(&[
                typed("watch d1", 0),
                reply("Watching.", 5),
                ticket(60),
                reply(SILENT_REPLY, 65),
                typed("what next", 120),
                reply("Nothing.", 125),
            ]);
            let whole = parse(&text);
            assert_eq!(whole.turns.len(), 2);
            for n in 1..=whole.turns.len() {
                let kept = parse(&fork(&text, Some(n), "old", "new").unwrap());
                assert_eq!(kept.turns, whole.turns[..n - 1]);
            }
            // The cut at turn 2 keeps the line inside turn 1.
            let kept = parse(&fork(&text, Some(2), "old", "new").unwrap());
            assert!(
                kept.turns[0]
                    .activity
                    .iter()
                    .any(|a| a.kind == ActivityKind::System)
            );
            assert!(fork(&text, Some(3), "old", "new").is_none());
        }

        #[test]
        fn the_masked_read_folds_the_same_way() {
            let records = [
                typed("w", 0),
                reply("Watching secret.", 5),
                notification(60),
                reply(SILENT_REPLY, 65),
            ];
            let mask = |s: &str| s.replace("secret", "******");
            let c = parse_with(&text(&records), &mask, true);
            assert_eq!(c.turns[0].final_text, "Watching ******.");
            assert_eq!(c.turns[0].silent.as_ref().map(|r| r.count), Some(1));
            let p = parse_with(&text(&records), &mask, false);
            assert_eq!(p.turns[0].final_text, SILENT_REPLY);
        }
    }
}
