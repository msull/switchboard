//! Evidence at a human gate, and which pictures show the content being
//! tried: a gate's directory listed while it is open, files put into it
//! by `dispatch evidence add`, the git tree each pass's pictures were
//! taken at, and what a gate's question says of all three.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::events::short;
use crate::pipeline::{Gate, OperatorKind, Pipeline, StageKind};
use crate::scheduler::{
    REFRESH, Runner, evidence_caps, find_attempt, find_attempt_mut, first_line, lane_plans,
    left_out, list_attempt_evidence, make_evidence, make_private, readable_notes, tree_of, visible,
    walk_evidence, warn_over_cap,
};
use crate::store::{read_ticket, write_ticket_stamped};
use crate::ticket::{Attempt, AttemptKind, Evidence, EvidenceFile, Pictured, Ticket};

/// The file extensions of a picture. A spike or a log kept as evidence
/// shows no content, so it never makes a directory one of pictures.
const PICTURES: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "heic"];

/// How much of a plan's "To try" section a question quotes.
const TO_TRY_LINES: usize = 40;
const TO_TRY_BYTES: usize = 4096;

/// How much of a plan, a response or a notes file is read.
const READ_MAX: u64 = 1024 * 1024;

/// What a pass or a rebaser starts its line about pictures with.
const PICTURES_LINE: &str = "Pictures:";

fn is_picture(rel: &str) -> bool {
    Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| PICTURES.iter().any(|p| e.eq_ignore_ascii_case(p)))
}

/// The pictures listed under `key`, each with its size and time.
fn listed_pictures<'e>(ev: &'e Evidence, key: &str) -> impl Iterator<Item = &'e EvidenceFile> {
    let files = ev.files.iter();
    files.filter(move |f| kept_by(&f.rel, key) && is_picture(&f.rel))
}

/// Whether the attempt's own pictures are to be recorded: none were yet,
/// or one listed now was not there, at that size and time, when they
/// were. Removing one retakes nothing.
pub(crate) fn retaken(a: &Attempt) -> bool {
    a.evidence.as_ref().is_some_and(|ev| {
        let key = pass_key(None);
        ev.pictured
            .get(&key)
            .is_none_or(|seen| listed_pictures(ev, &key).any(|f| !seen.files.contains(f)))
    })
}

/// The key of `Evidence::pictured`, and for a fix pass the name of its
/// subdirectory.
fn pass_key(pass: Option<u32>) -> String {
    pass.map(|n| format!("r{n}")).unwrap_or_default()
}

/// Whether `rel`, a path under an evidence directory, is one `key` kept.
fn kept_by(rel: &str, key: &str) -> bool {
    key.is_empty() || rel.strip_prefix(key).is_some_and(|r| r.starts_with('/'))
}

/// Where a fix pass of a code review keeps its pictures.
fn pass_dir(ev: &Evidence, round: u32) -> PathBuf {
    ev.dir.join(pass_key(Some(round)))
}

/// The fix pass's own directory, made and told in its `prompt`, when the
/// review attempt `a` keeps evidence: the flags that let its operator
/// write there.
pub(crate) fn pass_flags(
    a: &Attempt,
    round: u32,
    response: &Path,
    kind: OperatorKind,
    prompt: &mut String,
) -> Result<Vec<String>> {
    let Some(ev) = &a.evidence else {
        return Ok(Vec::new());
    };
    let dir = pass_dir(ev, round);
    make_private(&dir)?;
    prompt.push_str(&retake_paragraph(&dir, response));
    Ok(kind.write_flags(&dir))
}

/// What a fix pass's or a rebaser's prompt says of pictures: written by
/// Dispatch, so no template needs a field for it.
fn retake_paragraph(dir: &Path, said_in: &Path) -> String {
    format!(
        "\n\nIf the plan asks for pictures and your change touched anything one of them shows, retake all of them after your last commit and write them under {}. Put one line in {} starting `{PICTURES_LINE}`, saying what you retook, or why you retook none.",
        dir.display(),
        said_in.display()
    )
}

/// The evidence directory of a rebaser or a CI fixer, made under
/// `attempt_dir` and told in its `prompt` when the pipeline's code review
/// stage declares one, since they change what is tried as its fix passes
/// do. `None` for a Codex operator, which writes inside its cwd alone.
pub(crate) fn remedy_evidence(
    p: &Pipeline,
    operator: &str,
    attempt_dir: &Path,
    notes: &Path,
    prompt: &mut String,
) -> Result<Option<Evidence>> {
    let review = p
        .stages
        .iter()
        .rfind(|s| s.kind() == StageKind::Review && s.evidence_dir().is_some());
    let claude = p
        .operators
        .get(operator)
        .is_some_and(|o| o.kind == OperatorKind::Claude);
    let Some(review) = review.filter(|_| claude) else {
        return Ok(None);
    };
    let made = make_evidence(review, attempt_dir)?;
    if let Some(ev) = &made {
        prompt.push_str(&retake_paragraph(&ev.dir, notes));
    }
    Ok(made)
}

/// Whether the attempt is a human gate's own, with a directory still
/// there. A command stage such as a deploy is gate-only too and may keep
/// a directory; that one is its command's.
fn is_gates(p: &Pipeline, a: &Attempt) -> bool {
    a.kind == AttemptKind::GateOnly
        && a.evidence.as_ref().is_some_and(|e| e.swept.is_none())
        && p.stages
            .iter()
            .any(|s| s.name == a.stage && matches!(s.gate, Some(Gate::Human { .. })))
}

/// The attempt's directory listed again; true when that changed the
/// record. Its over-cap files are named only when they changed, since an
/// open gate is listed on every pass.
fn relist(a: &mut Attempt, p: &Pipeline) -> bool {
    let Some(before) = a.evidence.clone().filter(|e| e.swept.is_none()) else {
        return false;
    };
    list_attempt_evidence(a, p);
    let Some(now) = &a.evidence else {
        return false;
    };
    if now.over_cap != before.over_cap {
        warn_over_cap(now);
    }
    now.files != before.files || now.over_cap != before.over_cap
}

/// A human gate's attempt listed again under `p`, the ticket's copy;
/// true when its listing changed. Any other attempt is left alone.
fn relist_gate(t: &mut Ticket, p: &Pipeline, stage: &str, n: u32) -> bool {
    find_attempt_mut(t, stage, n)
        .filter(|a| is_gates(p, a))
        .is_some_and(|a| relist(a, p))
}

/// Every open human gate's directory listed again, whatever stage the
/// ticket stands at: a rerun on one lane's gate moves the ticket back
/// and leaves another lane's gate open. True when one changed.
pub(crate) fn relist_open_gates(t: &mut Ticket, p: &Pipeline) -> bool {
    let open: Vec<(String, u32)> = t
        .attempts
        .iter()
        .filter(|a| a.is_open() && is_gates(p, a))
        .map(|a| (a.stage.clone(), a.n))
        .collect();
    let mut changed = false;
    for (stage, n) in open {
        changed |= relist_gate(t, p, &stage, n);
    }
    changed
}

/// One directory of pictures a gate's question may name.
struct Shown<'t> {
    /// Its attempt's place on the ticket, then its pass: oldest first.
    order: (usize, u32),
    label: String,
    dir: PathBuf,
    content: &'t Pictured,
}

fn label(a: &Attempt, pass: Option<u32>) -> String {
    let pass = pass.map(|k| format!(" pass {k}")).unwrap_or_default();
    format!("{} #{}{pass}", a.stage, a.n)
}

/// The directories with listed pictures of known content that a reader
/// in `lane` sees, oldest first, whatever became of their attempts.
fn shown<'t>(t: &'t Ticket, p: &Pipeline, lane: Option<&str>) -> Vec<Shown<'t>> {
    let mut out = Vec::new();
    for (i, a) in t.attempts.iter().enumerate() {
        let Some(ev) = a.evidence.as_ref().filter(|e| e.swept.is_none()) else {
            continue;
        };
        if !visible(p, lane, a) {
            continue;
        }
        for (key, content) in &ev.pictured {
            if listed_pictures(ev, key).next().is_none() {
                continue;
            }
            let pass = key.strip_prefix('r').and_then(|n| n.parse().ok());
            out.push(Shown {
                order: (i, pass.unwrap_or(0)),
                label: label(a, pass),
                dir: pass.map_or_else(|| ev.dir.clone(), |k| pass_dir(ev, k)),
                content,
            });
        }
    }
    out.sort_by_key(|s| s.order);
    out
}

/// The start of a file, as text; `None` for a secret artifact, which
/// Dispatch never reads, or a file that cannot be read.
fn read_text(t: &Ticket, path: &Path) -> Option<String> {
    let file = readable_notes(t, path)?;
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .ok()?
        .take(READ_MAX)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The `Pictures:` line of the latest fix pass or rebaser after `order`
/// that wrote one.
fn said_since(t: &Ticket, p: &Pipeline, lane: Option<&str>, order: (usize, u32)) -> Option<String> {
    let mut files: Vec<((usize, u32), &PathBuf)> = Vec::new();
    for (i, a) in t.attempts.iter().enumerate() {
        if !visible(p, lane, a) {
            continue;
        }
        for r in &a.rounds {
            files.extend(r.response.as_ref().map(|f| ((i, r.n), f)));
        }
        let remedy = a.kind == AttemptKind::Agent && (a.stage == REFRESH || a.pr.is_some());
        if remedy {
            files.extend(a.artifacts.get("notes").map(|f| ((i, 0), f)));
        }
    }
    files.retain(|(at, _)| *at > order);
    files.sort_by_key(|(at, _)| *at);
    files.iter().rev().find_map(|(_, f)| {
        let text = read_text(t, f)?;
        let said = text
            .lines()
            .map(|l| l.trim_start().trim_start_matches("- "))
            .find(|l| l.starts_with(PICTURES_LINE))?;
        first_line(said.as_bytes())
    })
}

/// The heading a markdown line is, as its level and text.
fn heading(line: &str) -> Option<(usize, &str)> {
    if line.starts_with("    ") || line.starts_with('\t') {
        return None;
    }
    let l = line.trim();
    let level = l.bytes().take_while(|b| *b == b'#').count();
    let rest = &l[level..];
    if !(1..=6).contains(&level) || !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    Some((level, rest.trim().trim_end_matches('#').trim_end()))
}

/// The fence a markdown line opens or closes: its character, its length
/// and whether anything follows it.
fn fence(line: &str) -> Option<(char, usize, bool)> {
    let l = line.trim();
    let mark = l.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = l.chars().take_while(|c| *c == mark).count();
    let info = &l[len..];
    // Inline code opening a line, not a fence.
    if len < 3 || (mark == '`' && info.contains('`')) {
        return None;
    }
    Some((mark, len, !info.is_empty()))
}

/// A plan's "To try" section: what follows a heading of that text, at
/// any level and in any case, up to the next heading of its level or
/// above, a `#` line inside a code fence being no heading. `None`
/// without one or when it is empty. Cut at `TO_TRY_LINES` lines or
/// `TO_TRY_BYTES` bytes, and then says so.
fn to_try(text: &str) -> Option<String> {
    let mut open: Option<(char, usize)> = None;
    let mut level = None;
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let fenced = open.is_some();
        match (open, fence(line)) {
            (None, Some((mark, len, _))) => open = Some((mark, len)),
            (Some((mark, len)), Some((m, l, false))) if m == mark && l >= len => open = None,
            _ => {}
        }
        let head = if fenced { None } else { heading(line) };
        match (level, head) {
            (None, Some((l, text))) if text.eq_ignore_ascii_case("to try") => level = Some(l),
            (Some(at), Some((l, _))) if l <= at => break,
            (Some(_), _) => lines.push(line),
            (None, _) => {}
        }
    }
    level?;
    let first = lines.iter().position(|l| !l.trim().is_empty())?;
    let last = lines.iter().rposition(|l| !l.trim().is_empty())?;
    let lines = &lines[first..=last];
    // Nothing in the file drives the terminal `dispatch decisions` runs in.
    let clean = |l: &&str| -> String {
        l.chars()
            .map(|c| if c.is_control() && c != '\t' { ' ' } else { c })
            .collect()
    };
    let kept: Vec<String> = lines.iter().take(TO_TRY_LINES).map(clean).collect();
    let mut out = kept.join("\n");
    let mut cut = lines.len() > TO_TRY_LINES;
    if out.len() > TO_TRY_BYTES {
        let at = (0..=TO_TRY_BYTES)
            .rev()
            .find(|i| out.is_char_boundary(*i))
            .unwrap_or(0);
        out.truncate(at);
        cut = true;
    }
    if cut {
        out.push_str("\n… more in the plan");
    }
    Some(out)
}

/// A file `evidence add` was given, checked and not yet copied.
struct Source {
    from: PathBuf,
    to: PathBuf,
    meta: std::fs::Metadata,
}

impl Source {
    /// Copied to its new name, which nothing may hold yet. The file
    /// opened must be the one checked, and no longer than it was then.
    fn copy(&self) -> Result<()> {
        let from = std::fs::File::open(&self.from)
            .with_context(|| format!("read {}", self.from.display()))?;
        let meta = from.metadata()?;
        let len = self.meta.len();
        if (meta.dev(), meta.ino()) != (self.meta.dev(), self.meta.ino()) {
            bail!("{} was replaced while it was added", self.from.display());
        }
        let mut to = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.to)
            .with_context(|| format!("make {}", self.to.display()))?;
        let copied = std::io::copy(&mut from.take(len.saturating_add(1)), &mut to)
            .with_context(|| format!("copy {}", self.from.display()));
        let whole = copied.and_then(|n| {
            if n > len {
                bail!("{} grew while it was added", self.from.display());
            }
            Ok(())
        });
        // This call made the file, so a failed copy takes it away.
        if whole.is_err() {
            remove(&self.to);
        }
        whole
    }
}

fn remove(path: &Path) {
    if let Err(e) = std::fs::remove_file(path) {
        log::warn!("{} was left behind: {e}", path.display());
    }
}

impl Runner {
    /// The attempt's directory listed as it ends, so one that failed, was
    /// parked, sent back or closed still says what it kept. A command
    /// stage's is listed when its command exits 0, and not here.
    pub(crate) fn list_at_end(&self, t: &mut Ticket, stage: &str, n: u32) {
        if find_attempt(t, stage, n).is_none_or(|a| a.evidence.is_none()) {
            return;
        }
        let p = match self.pipeline_of(t) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("ticket {} {stage}/{n}: evidence not listed: {e:#}", t.id);
                return;
            }
        };
        if let Some(a) = find_attempt_mut(t, stage, n)
            && (a.kind != AttemptKind::GateOnly || is_gates(&p, a))
        {
            relist(a, &p);
        }
    }

    /// A finished fix pass's pictures: the review attempt's directory
    /// listed, and what they show recorded.
    pub(crate) fn keep_pass_pictures(
        &self,
        t: &mut Ticket,
        p: &Pipeline,
        key: &(String, u32),
        round: u32,
        cwd: &Path,
        lane: Option<&str>,
    ) {
        if let Some(a) = find_attempt_mut(t, &key.0, key.1) {
            relist(a, p);
        }
        self.record_pictured(t, p, key, Some(round), cwd, lane);
    }

    /// `keep_pass_pictures` for a fix pass the owner accepted after its
    /// file check failed: its round reads as fixed only now. Only while
    /// the branch is still at that pass's commit.
    pub(crate) fn keep_accepted_pictures(&self, t: &mut Ticket, key: &(String, u32)) {
        let Some(a) = find_attempt(t, &key.0, key.1).filter(|a| a.evidence.is_some()) else {
            return;
        };
        let Some((round, head)) = a
            .rounds
            .last()
            .and_then(|r| Some((r.n, r.head_after.clone()?)))
        else {
            return;
        };
        let context = a.context.clone();
        let Ok(p) = self.pipeline_of(t) else {
            return;
        };
        let Some(cwd) = tree_of(t, &p, &context) else {
            return;
        };
        if self.git.head(&cwd).ok() == Some(head) {
            let lane = p.lane(&context).map(|l| l.name.clone());
            self.keep_pass_pictures(t, &p, key, round, &cwd, lane.as_deref());
        }
    }

    /// What the pictures just listed show: the tree at `cwd`, and the
    /// commits the branch's own change ran from and to. Nothing without a
    /// picture, or when git cannot say what the tree is.
    pub(crate) fn record_pictured(
        &self,
        t: &mut Ticket,
        p: &Pipeline,
        key: &(String, u32),
        pass: Option<u32>,
        cwd: &Path,
        lane: Option<&str>,
    ) {
        let name = pass_key(pass);
        let any = find_attempt(t, &key.0, key.1)
            .and_then(|a| a.evidence.as_ref())
            .is_some_and(|e| {
                let mut all = e.files.iter().map(|f| &f.rel).chain(&e.over_cap);
                all.any(|rel| kept_by(rel, &name) && is_picture(rel))
            });
        if !any {
            return;
        }
        let at = format!("ticket {} {}/{}", t.id, key.0, key.1);
        let read = self
            .git
            .tree(cwd, "HEAD")
            .and_then(|tree| Ok((tree, self.git.head(cwd)?)));
        let (tree, head) = match read {
            Ok(read) => read,
            Err(e) => {
                log::warn!("{at}: what its pictures show is not recorded: {e:#}");
                return;
            }
        };
        let base = self
            .change_base(t, p, cwd, lane)
            .map_err(|e| log::warn!("{at}: its pictures are recorded with no base: {e:#}"))
            .ok();
        if let Some(ev) = find_attempt_mut(t, &key.0, key.1).and_then(|a| a.evidence.as_mut()) {
            let files = listed_pictures(ev, &name).cloned().collect();
            let seen = Pictured {
                tree,
                base,
                head,
                files,
            };
            ev.pictured.insert(name, seen);
        }
    }

    /// Where the branch's own change starts now, read from git rather
    /// than the lane's record, which has not caught up when a rebaser
    /// finishes.
    fn change_base(
        &self,
        t: &Ticket,
        p: &Pipeline,
        cwd: &Path,
        lane: Option<&str>,
    ) -> Result<String> {
        self.git.merge_base(cwd, &start_of(t, p, lane), "HEAD")
    }

    /// What a human gate that keeps a directory adds to its question:
    /// where pictures of this try go, what the plan says to try, and
    /// which pictures show the content being tried. Empty for any other.
    pub(crate) fn try_blocks(
        &self,
        t: &Ticket,
        p: &Pipeline,
        a: &Attempt,
        cwd: &Path,
        lane: Option<&str>,
    ) -> String {
        let Some(ev) = a.evidence.as_ref().filter(|_| is_gates(p, a)) else {
            return String::new();
        };
        let flag = lane.map(|l| format!(" --lane {l}")).unwrap_or_default();
        let mut q = format!(
            "\n\nPictures for this try go in {}, or: dispatch evidence add {}{flag} <file>...",
            ev.dir.display(),
            t.id
        );
        for (_, plan) in lane_plans(t, p, lane) {
            let shown = plan.display();
            let Some(text) = read_text(t, plan) else {
                log::warn!(
                    "ticket {}: the plan {shown} cannot be read; what to try is left out of the question",
                    t.id
                );
                continue;
            };
            let _ = match to_try(&text) {
                Some(section) => write!(q, "\n\nTo try, from {shown}:\n{section}"),
                None => write!(q, "\n\nThe plan has no \"To try\" section: {shown}"),
            };
        }
        if let Some(block) = self.pictures_block(t, p, cwd, lane) {
            q.push_str("\n\n");
            q.push_str(&block);
        }
        q
    }

    /// Which pictures show the content at `cwd`: those taken of exactly
    /// it, else those of the same change on an older base, else the
    /// newest there are with what a later pass said of them. `None` when
    /// none were kept or git cannot say what the content is.
    fn pictures_block(
        &self,
        t: &Ticket,
        p: &Pipeline,
        cwd: &Path,
        lane: Option<&str>,
    ) -> Option<String> {
        let all = shown(t, p, lane);
        let newest = all.last()?;
        let what = format!("ticket {}: which pictures are of the content", t.id);
        let tree = left_out(self.git.tree(cwd, "HEAD"), &what)?;
        let lines = |of: Vec<&Shown>, lead: &str| -> Option<String> {
            let named = |s: &&Shown| format!("{lead}: {}, {}", s.label, s.dir.display());
            (!of.is_empty()).then(|| of.iter().map(named).collect::<Vec<_>>().join("\n"))
        };
        let current = all.iter().filter(|s| s.content.tree == tree).collect();
        if let Some(q) = lines(current, "Pictures of the content being tried") {
            return Some(q);
        }
        let not_compared = |s: &Shown, why: &anyhow::Error| {
            log::info!(
                "ticket {}: the pictures of {} are not compared as a change: {why:#}",
                t.id,
                s.label
            );
        };
        match self.change_base(t, p, cwd, lane) {
            Ok(base) => {
                let same = all
                    .iter()
                    .filter(|s| {
                        self.same_change(cwd, s.content, &base, &tree)
                            .unwrap_or_else(|e| {
                                not_compared(s, &e);
                                false
                            })
                    })
                    .collect();
                let lead = format!(
                    "Pictures of this change, taken before the branch was brought up to {} at {}",
                    start_of(t, p, lane),
                    short(&base)
                );
                if let Some(q) = lines(same, &lead) {
                    return Some(q);
                }
            }
            Err(e) => all.iter().for_each(|s| not_compared(s, &e)),
        }
        let mut q = format!(
            "There are no pictures of the content being tried. The newest, from {}, were taken before it changed: {}",
            newest.label,
            newest.dir.display()
        );
        if let Some(said) = said_since(t, p, lane, newest.order) {
            q.push('\n');
            q.push_str(&said);
        }
        Some(q)
    }

    /// Whether the change `seen` was taken of is the one that makes
    /// `tree` on `base`, a later commit of its own base: replayed there it
    /// gives exactly that tree. `Err` says why it could not be compared.
    fn same_change(&self, cwd: &Path, seen: &Pictured, base: &str, tree: &str) -> Result<bool> {
        let Some(from) = &seen.base else {
            bail!("no base was recorded");
        };
        if from == base || !self.git.is_ancestor(cwd, from, base)? {
            return Ok(false);
        }
        match self.git.replayed_tree(cwd, from, &seen.head, base)? {
            Some(replayed) => Ok(replayed == tree),
            None => bail!("replayed onto {base} it conflicts"),
        }
    }

    /// `dispatch evidence add`: `files` copied into the directory of the
    /// ticket's one open human gate, in `lane` when given, and listed.
    /// Every file is checked before any is copied, one the listing would
    /// leave out is refused, and a failure leaves nothing behind. The
    /// copies' paths.
    pub fn add_evidence(
        &self,
        ticket: &str,
        lane: Option<&str>,
        files: &[&Path],
        now_ms: u64,
    ) -> Result<Vec<PathBuf>> {
        self.data.with_lock(|| {
            let mut t = read_ticket(&self.data.ticket_file(ticket))?;
            let p = self.pipeline_of(&t)?;
            let (stage, n, dir) = open_gate(&t, &p, lane)?;
            let sources = self.check_sources(&t, &p, &dir, files)?;
            let mut made: Vec<PathBuf> = Vec::new();
            let added = sources
                .iter()
                .try_for_each(|s| s.copy().map(|()| made.push(s.to.clone())))
                .and_then(|()| {
                    relist_gate(&mut t, &p, &stage, n);
                    write_ticket_stamped(&self.data, &mut t, now_ms)
                });
            if let Err(e) = added {
                for f in &made {
                    remove(f);
                }
                return Err(e);
            }
            Ok(made)
        })
    }

    /// `files` as they would be copied into `dir`, or why one may not be.
    fn check_sources(
        &self,
        t: &Ticket,
        p: &Pipeline,
        dir: &Path,
        files: &[&Path],
    ) -> Result<Vec<Source>> {
        let (file_cap, attempt_cap) = evidence_caps(p);
        let mut total: u64 = walk_evidence(dir).iter().map(|f| f.1).sum();
        let mut names = BTreeSet::new();
        let mut out = Vec::new();
        for file in files {
            let shown = file.display();
            let meta = std::fs::symlink_metadata(file).with_context(|| format!("read {shown}"))?;
            if !meta.is_file() {
                bail!("{shown} is not a regular file");
            }
            let from = file
                .canonicalize()
                .with_context(|| format!("read {shown}"))?;
            self.refuse_secret(t, &from)?;
            let name = file
                .file_name()
                .with_context(|| format!("{shown} names no file"))?;
            let to = dir.join(name);
            if !names.insert(name.to_owned()) {
                bail!("two files are named {}", name.display());
            }
            if std::fs::symlink_metadata(&to).is_ok() {
                bail!("{} is already there; nothing is overwritten", to.display());
            }
            if meta.len() > file_cap {
                bail!(
                    "{shown} is {} bytes, over the policy's evidence_file_mb of {}",
                    meta.len(),
                    p.policy.evidence_file_mb
                );
            }
            total = total.saturating_add(meta.len());
            if total > attempt_cap {
                bail!(
                    "with {shown} the directory would hold {total} bytes, over the policy's evidence_attempt_mb of {}",
                    p.policy.evidence_attempt_mb
                );
            }
            out.push(Source { from, to, meta });
        }
        Ok(out)
    }

    /// Refuses a file, by its resolved path, that is a secret artifact of
    /// `t` or of the ticket whose directory it is under; one whose record
    /// cannot be read may hold one, so it is refused too.
    fn refuse_secret(&self, t: &Ticket, file: &Path) -> Result<()> {
        let refuse = |name: &str| -> Result<()> {
            bail!(
                "{} is the secret artifact {name}; Dispatch never copies it",
                file.display()
            )
        };
        if let Some(name) = t.secret_at(file) {
            return refuse(name);
        }
        let tickets = self
            .data
            .root
            .canonicalize()
            .with_context(|| format!("read {}", self.data.root.display()))?
            .join("tickets");
        let Some(id) = file
            .strip_prefix(&tickets)
            .ok()
            .and_then(|rest| rest.components().next())
        else {
            return Ok(());
        };
        let id = id.as_os_str().to_string_lossy();
        // A file of the tickets directory itself is a record or its
        // backup, named after the ticket.
        let id = id.split('.').next().unwrap_or_default();
        let owner = read_ticket(&self.data.ticket_file(id)).with_context(|| {
            format!(
                "{} is under ticket {id}, whose record cannot say whether it is secret",
                file.display()
            )
        })?;
        owner.secret_at(file).map_or(Ok(()), refuse)
    }
}

/// What a context's branch starts from.
fn start_of(t: &Ticket, p: &Pipeline, lane: Option<&str>) -> String {
    lane.and_then(|l| p.lane(l)).map_or_else(
        || crate::base::tree_start(t, p),
        |l| crate::base::lane_start(t, p, l),
    )
}

/// The one open human gate with a directory, in `lane` when given: its
/// attempt and the directory.
fn open_gate(t: &Ticket, p: &Pipeline, lane: Option<&str>) -> Result<(String, u32, PathBuf)> {
    let open: Vec<&Attempt> = t
        .attempts
        .iter()
        .filter(|a| a.is_open() && is_gates(p, a) && lane.is_none_or(|l| a.context == l))
        .collect();
    match open.as_slice() {
        [] => {
            let at = lane.map(|l| format!(" in lane {l}")).unwrap_or_default();
            bail!(
                "ticket {} has no open human gate that keeps evidence{at}",
                t.id
            )
        }
        [a] => {
            let dir = a.evidence.as_ref().map(|e| e.dir.clone());
            Ok((
                a.stage.clone(),
                a.n,
                dir.context("the gate has no directory")?,
            ))
        }
        many => {
            let lanes: Vec<&str> = many.iter().map(|a| a.context.as_str()).collect();
            bail!(
                "ticket {} has {} open gates; name one with --lane: {}",
                t.id,
                many.len(),
                lanes.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_try_reads_the_section_at_any_level_and_in_any_case() {
        for (text, want) in [
            ("## To try\nOne.\n", "One."),
            ("# TO TRY\n\nOne.\n\n# Next\nNo.\n", "One."),
            // Up to a heading of its level or above, deeper ones kept.
            (
                "### to try ###\nOne.\n#### Then\nTwo.\n### Next\nNo.\n",
                "One.\n#### Then\nTwo.",
            ),
            ("### To try\nOne.\n## Up\nNo.\n", "One."),
        ] {
            assert_eq!(to_try(text).as_deref(), Some(want), "{text}");
        }
    }

    #[test]
    fn to_try_takes_a_hash_line_in_a_fence_as_text() {
        let text =
            "```sh\n## To try\n```\n## To try\n````sh\n# build\n```\n# run\n````\nLook.\n## Next\n";
        assert_eq!(
            to_try(text).as_deref(),
            Some("````sh\n# build\n```\n# run\n````\nLook.")
        );
        // Inline code opening a line is no fence.
        let text = "## To try\n```x``` is shown.\n## Next\nNo.\n";
        assert_eq!(to_try(text).as_deref(), Some("```x``` is shown."));
    }

    #[test]
    fn to_try_is_none_when_missing_or_empty() {
        for text in [
            "",
            "To try\n",
            "## To try this\nOne.\n",
            "##To try\nOne.\n",
            "## To try\n\n  \n## Next\nNo.\n",
        ] {
            assert_eq!(to_try(text), None, "{text}");
        }
    }

    #[test]
    fn to_try_is_cut_by_lines_and_by_bytes_and_says_so() {
        const MORE: &str = "\n… more in the plan";
        let lines = |n: usize| "x\n".repeat(n);
        let whole = to_try(&format!("## To try\n{}", lines(TO_TRY_LINES))).unwrap();
        assert!(!whole.contains(MORE), "{whole}");
        let cut = to_try(&format!("## To try\n{}", lines(TO_TRY_LINES + 1))).unwrap();
        assert_eq!(
            cut.strip_suffix(MORE).unwrap().lines().count(),
            TO_TRY_LINES
        );
        // `é` is two bytes, and the odd `x` puts the cap inside one.
        let cut = to_try(&format!("## To try\nx{}", "é".repeat(TO_TRY_BYTES))).unwrap();
        assert_eq!(cut.strip_suffix(MORE).unwrap().len(), TO_TRY_BYTES - 1);
    }

    #[test]
    fn to_try_drives_no_terminal() {
        assert_eq!(
            to_try("## To try\n\u{1b}[2JLook.\n").as_deref(),
            Some(" [2JLook.")
        );
    }

    #[test]
    fn a_picture_is_told_by_its_extension() {
        for yes in ["a.png", "r1/B.JPG", "c.heic"] {
            assert!(is_picture(yes), "{yes}");
        }
        for no in ["a.log", "png", "spike/README.md", ".png"] {
            assert!(!is_picture(no), "{no}");
        }
    }

    #[test]
    fn a_pass_keeps_only_what_is_in_its_own_directory() {
        assert!(kept_by("r1/a.png", "r1") && kept_by("a.png", ""));
        assert!(!kept_by("r10/a.png", "r1") && !kept_by("a.png", "r1"));
    }
}
