//! `dispatch`: take a ticket, run the scheduler, answer decisions, look.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use dispatch::brief::{cost_cell, report_of, span, supervisor_line};
use dispatch::check;
use dispatch::epoch_ms;
use dispatch::events::{self, Burst, Event, For, Kind, base_name, clock, short};
use dispatch::git::{GitCli, yyyymmdd};
use dispatch::github::Gh;
use dispatch::health;
use dispatch::pipeline::{DeployWait, Lane, Pipeline};
use dispatch::port::SocketPort;
use dispatch::report::{self, TicketReport};
use dispatch::scheduler::{BY_SUPERVISOR, Runner, attempt_label, kept_branches};
use dispatch::serve::{Handler, ManualTicket, Server, take_issue, take_manual, take_pull_requests};
use dispatch::serve::{ticket_paths, ticket_view};
use dispatch::store::{DataDir, read_project, read_ticket};
use dispatch::subscribe;
use dispatch::supervisor::{self, Actor};
use dispatch::ticket::{
    DecisionState, REFUSALS_KEPT, RELAUNCH, Refusal, ServiceState, Ticket, TicketState,
};
use dispatch::{USAGE, UsageError};
use dispatch_control::UsageSource;
use std::io::Write as _;
use switchboard_control::RunnerVerb;

/// `EX_USAGE`: the command line was wrong, or the command is one the
/// ticket's state never allows (`park` on a closing or closed ticket, a
/// `UsageError`). `wait` gives 2 and 3 their own meanings, so a usage
/// error is never mistaken for them.
const EXIT_USAGE: i32 = 64;

/// Exit codes of `wait` past its match.
const EXIT_TIMED_OUT: i32 = 2;
const EXIT_ENDED: i32 = 3;

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(EXIT_USAGE);
}

/// Print a line, and end quietly when the reader has gone: a pipe into
/// `head` or `grep -m` closes stdout early, which is not an error.
macro_rules! say {
    ($($arg:tt)*) => {{
        let mut out = std::io::stdout().lock();
        if let Err(e) = writeln!(out, $($arg)*) {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                std::process::exit(0);
            }
            return Err(e.into());
        }
    }};
}

fn now_ms() -> u64 {
    epoch_ms(SystemTime::now())
}

/// Who runs this command, worked out once in `command`: finding it reads
/// every project's record.
static ACTOR: OnceLock<Actor> = OnceLock::new();

/// This command's actor; the owner until `command` has set it.
fn actor() -> &'static Actor {
    static OWNER: Actor = Actor::Owner;
    ACTOR.get().unwrap_or(&OWNER)
}

fn runner() -> Result<Runner> {
    Ok(with_actor(Runner::new(
        DataDir::from_env()?,
        Box::new(SocketPort::from_env()?),
        Box::new(GitCli::default()),
    )))
}

/// A runner for the commands that never talk to Switchboard.
fn offline_runner() -> Result<Runner> {
    Ok(with_actor(Runner::new(
        DataDir::from_env()?,
        Box::new(NoPort),
        Box::new(GitCli::default()),
    )))
}

/// The runner stamped with who runs this command (a supervisor session
/// or the owner), where `switchboard-env` is, and the Switchboard record
/// and launch token of the pane it runs in.
fn with_actor(mut runner: Runner) -> Runner {
    runner.actor = actor().by();
    runner.env_bin = dispatch::scheduler::env_bin_beside_exe();
    runner.credentials = dispatch::scheduler::RunnerCredentials::from_env();
    runner
}

/// `dispatch <words>` as a printed line names it: as the supervisor
/// whose session runs this command types it, else by name.
fn printed_command(words: &str) -> String {
    let typed = match (actor(), DataDir::from_env()) {
        (Actor::Supervisor(project), Ok(data)) => {
            let session = std::env::var("SWITCHBOARD_RECORD_ID").unwrap_or_default();
            // An unreadable record names no session, so the full path.
            let sup = read_project(&data.project_file(project))
                .map(|p| p.supervisor)
                .unwrap_or_default();
            supervisor::dispatch_as_typed(&data, project, &sup, &session)
        }
        _ => "dispatch".to_owned(),
    };
    format!("{typed} {words}")
}

/// Whether this command's actor may restart the runner itself: the
/// owner, or a supervisor whose table's `may` lists `runner`.
fn may_restart(data: &DataDir) -> bool {
    match actor() {
        Actor::Owner => true,
        Actor::Supervisor(project) => supervisor::may(data, project).iter().any(|c| c == "runner"),
        Actor::Agent(_) => false,
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("dispatch=info"))
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = command(&args);
    if let Err(e) = &result
        && let Some(usage) = e.downcast_ref::<UsageError>()
    {
        eprintln!("{usage}");
        std::process::exit(EXIT_USAGE);
    }
    result
}

fn command(args: &[&str]) -> Result<()> {
    // A supervisor session may run only some commands, on its own
    // project; the owner runs anything.
    let data = DataDir::from_env()?;
    let actor = supervisor::actor(&data)?;
    if let Err(e) = supervisor::permit(ACTOR.get_or_init(|| actor), args, &data) {
        if let Some(refused) = e.downcast_ref::<supervisor::CapabilityRefused>() {
            if health::mismatch(&data, &dispatch::own_build()).is_some() {
                // A runner of another version may not read the record
                // this would write.
                log::warn!(
                    "{}: the supervisor was refused `dispatch {}`; not saved: the running \
                     runner is another version",
                    refused.project,
                    refused.command()
                );
            } else if let Err(save) = save_refusal(refused) {
                // The refusal is the answer; a record that will not take
                // it is only logged.
                log::warn!("{}: refusal not saved: {save:#}", refused.project);
            }
        }
        return Err(e);
    }
    // Before the route, so before a `--file` is read or Switchboard is
    // asked: nothing of the command happens. No flag overrides it.
    if health::writes(args)
        && let Some(m) = health::mismatch(&data, &dispatch::own_build())
    {
        anyhow::bail!(
            "{}",
            m.line(&printed_command("runner restart"), may_restart(&data))
        );
    }
    // Every `--base` of a take comes out first, so it goes with an
    // issue number and with `--title` alike.
    let (args, bases) = take_bases(args);
    match args.as_slice() {
        ["take", _, "pr", ..] if !bases.is_empty() => {
            anyhow::bail!(
                "--base is not taken with `take ... pr`: a pull request's lanes are its branches"
            )
        }
        ["take", project, "pr", specs @ ..] => take_prs(project, specs),
        // Before `<issue>`, which would take `--title` for an issue
        // number; any leading flag is a typed ticket, whose parser
        // names the flags it does not know.
        ["take", project, rest @ ..] if rest.first().is_some_and(|w| w.starts_with("--")) => {
            take_typed(project, rest, &bases)
        }
        ["take", project, issue] => take(project, issue, &bases),
        ["run"] => run(false),
        ["run", "--once"] => run(true),
        ["runner", "stop"] => runner_verb(RunnerVerb::Stop),
        ["runner", "start"] => runner_verb(RunnerVerb::Start),
        ["runner", "restart"] => runner_verb(RunnerVerb::Restart),
        ["decide", ticket, decision, answer] => decide(ticket, decision, answer, None),
        ["decide", ticket, decision, answer, "--note", note] => {
            decide(ticket, decision, answer, Some(note))
        }
        ["decide", ticket, decision, answer, "--file", path] => {
            let note = offline_runner()?.note_from_file(ticket, Path::new(path))?;
            decide(ticket, decision, answer, Some(&note))
        }
        ["decisions"] => decisions(),
        ["status"] => status(),
        ["check", target] => check(target),
        ["queue", project, rest @ ..] => queue(project, rest),
        ["park", ticket] => park(ticket, None),
        ["park", ticket, "--reason", reason] => park(ticket, Some(reason)),
        ["resume", ticket] => resume(ticket, true),
        ["resume", ticket, "--no-rerun"] => resume(ticket, false),
        ["close", ticket, rest @ ..] => match close_flags(rest) {
            Some(flags) => close(ticket, &flags),
            None => usage(),
        },
        // Before the listing, which would read `add` as the ticket.
        ["evidence", "add", rest @ ..] => match evidence_add_args(rest) {
            Some((ticket, lane, files)) => evidence_add(ticket, lane, &files),
            None => usage(),
        },
        ["evidence", ticket, stage @ ..] if stage.len() <= 1 => {
            evidence(ticket, stage.first().copied())
        }
        ["restart", rest @ ..] => {
            let a = match dispatch::restart::parse_args(rest) {
                Ok(a) => a,
                Err(why) => {
                    eprintln!("dispatch restart: {why}");
                    usage();
                }
            };
            let note = match &a.note {
                Some((flag, value)) => Some(note_arg(&a.ticket, flag, value)?),
                None => None,
            };
            restart(&a, note.as_deref())
        }
        ["worktrees", rest @ ..] => worktrees(rest),
        ["events", rest @ ..] => events(rest),
        ["wait", rest @ ..] => wait(rest),
        ["show", rest @ ..] => show(rest),
        ["report", rest @ ..] => report(rest),
        ["tail", rest @ ..] => tail(rest),
        ["health", rest @ ..] => health(rest),
        ["brief", rest @ ..] => brief(rest),
        ["subscribe", rest @ ..] => subscribe(rest),
        ["unsubscribe", ticket] => unsubscribe(ticket),
        ["subscriptions", project] => subscriptions(project),
        ["supervisor", rest @ ..] => supervise(rest),
        _ => usage(),
    }
}

/// A command refused for want of a capability, kept on the project's
/// record so the owner sees what the supervisor tried, and logged.
/// `command` skips it, and only logs, when the running runner is another
/// version.
fn save_refusal(refused: &supervisor::CapabilityRefused) -> Result<()> {
    log::warn!(
        "{}: the supervisor was refused `dispatch {}`",
        refused.project,
        refused.command()
    );
    let mut runner = offline_runner()?;
    runner.transaction(|r| {
        let mut ps = r.load_project(&refused.project)?;
        let kept = &mut ps.supervisor.refusals;
        kept.push(Refusal {
            by: BY_SUPERVISOR.to_owned(),
            answer: refused.command(),
            at_ms: now_ms(),
        });
        let over = kept.len().saturating_sub(REFUSALS_KEPT);
        kept.drain(..over);
        r.save_project(&ps)
    })
}

/// `dispatch runner stop|start|restart`: asked of the app, then waited
/// for in `runner.json`.
fn runner_verb(verb: RunnerVerb) -> Result<()> {
    let data = DataDir::from_env()?;
    let socket = SocketPort::from_env()?.path().to_path_buf();
    let line = dispatch::runner_cmd::run(&data, &socket, verb, Duration::from_secs(60), now_ms)?;
    say!("{line}");
    Ok(())
}

fn take_prs(project: &str, specs: &[&str]) -> Result<()> {
    let mut runner = runner()?;
    let ticket = take_pull_requests(&mut runner, project, specs, now_ms())?;
    say!(
        "{} {} ({})",
        ticket.id,
        ticket.source.title,
        ticket
            .source
            .pull_requests
            .iter()
            .map(|pr| format!("{} PR #{}", pr.lane, pr.number))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

/// A take's words without its `--base` values, and those values: each
/// one word, or `pr <spec>` for `--base pr <spec>`. Any other command is
/// left as it is.
fn take_bases<'a>(args: &[&'a str]) -> (Vec<&'a str>, Vec<String>) {
    if args.first() != Some(&"take") {
        return (args.to_vec(), Vec::new());
    }
    let (mut rest, mut bases) = (Vec::new(), Vec::new());
    let mut words = args.iter();
    while let Some(&word) = words.next() {
        if word != "--base" {
            rest.push(word);
            continue;
        }
        match words.next() {
            Some(&"pr") => match words.next() {
                Some(spec) => bases.push(format!("pr {spec}")),
                None => usage(),
            },
            Some(value) => bases.push((*value).to_owned()),
            None => usage(),
        }
    }
    (rest, bases)
}

fn take(project: &str, issue: &str, bases: &[String]) -> Result<()> {
    let mut runner = runner()?;
    let ticket = take_issue(&mut runner, &Gh, project, issue, bases, now_ms())?;
    say!(
        "{} {} {}",
        ticket.id,
        ticket.source.label(),
        ticket.source.title
    );
    Ok(())
}

/// `take <project> --title <text> (--body <text> | --body-file <path>)
/// [--key <id>] [--lane <name>]...`: a ticket typed on the command line.
/// The body file is read here, so the library takes text only.
fn take_typed(project: &str, args: &[&str], bases: &[String]) -> Result<()> {
    let flags = Flags::parse(
        args,
        &["--title", "--body", "--body-file", "--key", "--lane"],
        &[],
    );
    if !flags.rest.is_empty() {
        eprintln!(
            "take with --title takes no other words: {}",
            flags.rest.join(" ")
        );
        usage();
    }
    let Some(title) = flags.value("--title") else {
        eprintln!("take with flags needs --title");
        usage();
    };
    let body = match (flags.value("--body"), flags.value("--body-file")) {
        (Some(body), None) => body.to_owned(),
        (None, Some(path)) => {
            std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("--body-file {path}: {e}"))?
        }
        _ => {
            eprintln!("take needs exactly one of --body and --body-file");
            usage();
        }
    };
    let mut runner = runner()?;
    let ticket = take_manual(
        &mut runner,
        project,
        &ManualTicket {
            title,
            body: &body,
            key: flags.value("--key"),
            lanes: &flags.all("--lane"),
        },
        bases,
        now_ms(),
    )?;
    say!(
        "{} {} {}",
        ticket.id,
        ticket.source.label(),
        ticket.source.title
    );
    Ok(())
}

fn run(once: bool) -> Result<()> {
    // Read once, before anything else: after an update the path names
    // the new file, and a later read would hide that this process still
    // runs the old one.
    let build = dispatch::own_build();
    // Both runners (the stepping one and the port's) report this build.
    let mut port_runner = runner()?;
    port_runner.build = build.clone();
    let mut runner = runner()?;
    runner.build = build.clone();
    runner.health.borrow_mut().build = build;
    // One runner per data directory; a second exits here.
    let _owner = runner.data.claim_runner()?;
    // The port answers on its own runner over the same records; the
    // writer lock keeps the two apart.
    let handler = Handler {
        runner: port_runner,
        issues: Box::new(Gh),
    };
    let _port = Server::bind(&runner.data, handler)?;
    let pid = std::process::id();
    let started_ms = now_ms();
    let pass = Instant::now();
    runner.recover(now_ms())?;
    write_health(&runner, pid, started_ms, pass);
    loop {
        let pass = Instant::now();
        runner.step_all(now_ms())?;
        write_health(&runner, pid, started_ms, pass);
        if once {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// `runner.json` after a pass that began at `pass`; a failure to write
/// it is logged, never the end of the runner.
fn write_health(runner: &Runner, pid: u32, started_ms: u64, pass: Instant) {
    let took = u64::try_from(pass.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Err(e) = runner
        .health
        .borrow_mut()
        .write(&runner.data, pid, started_ms, now_ms(), took)
    {
        log::warn!("runner.json: {e:#}");
    }
}

fn decide(ticket: &str, decision: &str, answer: &str, note: Option<&str>) -> Result<()> {
    let runner = offline_runner()?;
    let d = runner.decide(ticket, decision, answer, note, now_ms())?;
    let t = runner.load_ticket(ticket)?;
    let goes = runner
        .pipeline_of(&t)
        .map_or(String::new(), |p| p.note_clause(&d, answer, note));
    say!(
        "{ticket} {}: {answer} (the runner acts on it on its next pass){goes}",
        d.id
    );
    if let Some(line) = t
        .decisions
        .iter()
        .find(|x| x.id == d.id)
        .and_then(|x| dispatch::review::answered_fix(&t, x))
    {
        say!("  {line}");
    }
    Ok(())
}

fn worktrees(args: &[&str]) -> Result<()> {
    let migrate = args.contains(&"--migrate");
    let path: Vec<&str> = args.iter().copied().filter(|a| *a != "--migrate").collect();
    let path = match path[..] {
        [] => None,
        [p] => Some(PathBuf::from(p)),
        _ => usage(),
    };
    let mut runner = self::runner()?;
    let view = runner.set_worktrees(path, migrate, now_ms())?;
    say!("worktrees: {}", view.root.display());
    for id in &view.moved {
        say!("  moved {id}");
    }
    for (id, why) in &view.skipped {
        say!("  left {id}: {why}");
    }
    Ok(())
}

fn decisions() -> Result<()> {
    let runner = offline_runner()?;
    let mut any = false;
    for t in runner.tickets()? {
        for d in t.waiting_on_you() {
            any = true;
            say!(
                "{} {} [{}] {}\n    options: {}{}\n    {} {} {} <answer>",
                t.id,
                d.id,
                d.stage,
                d.question,
                d.options.join(" | "),
                d.recommendation
                    .as_ref()
                    .map_or(String::new(), |r| format!(" (suggested: {r})")),
                printed_command("decide"),
                t.id,
                d.id
            );
        }
    }
    if !any {
        say!("nothing waits on you");
    }
    Ok(())
}

/// `dispatch check <project|file>`: every problem of each file, and
/// exit 1 when any has an error. It reads the files and writes nothing;
/// for a file that names environment sets it asks Switchboard which are
/// granted to the runner, and a set that is not is a warning.
fn check(arg: &str) -> Result<()> {
    let targets = check::resolve(&DataDir::from_env()?, arg)?;
    let mut failed = false;
    // Asked once, and only for a file that names a set.
    let mut grants: Option<Result<Vec<String>, String>> = None;
    for target in &targets {
        let report = check::check_path_with_grants(target, || {
            grants
                .get_or_insert_with(|| match SocketPort::from_env() {
                    Ok(mut port) => check::runner_grants(&mut port),
                    Err(e) => Err(format!("{e:#}")),
                })
                .clone()
        });
        failed |= !report.errors.is_empty();
        say!("{}", check::render(&target.path, &report));
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

fn status() -> Result<()> {
    let runner = offline_runner()?;
    let tickets = runner.tickets()?;
    if tickets.is_empty() {
        say!("no tickets");
    }
    for p in dispatch::serve::status(&runner)?.projects {
        say!(
            "{}: {}, {} of {} decisions waiting{}",
            p.name,
            p.slots_line(),
            p.pending,
            p.waiting_on_me,
            p.held()
                .map_or(String::new(), |why| format!(" · nothing new starts: {why}"))
        );
    }
    for t in &tickets {
        let p = runner.pipeline_of(t).ok();
        let stage = p
            .as_ref()
            .and_then(|p| p.stages.get(t.stage))
            .map_or("done".to_owned(), |s| s.name.clone());
        let standing = t.state.label();
        let last = t.attempts.last().map_or(String::new(), |a| {
            format!(
                " · {}/{} #{} {}",
                a.stage,
                a.context,
                a.n,
                match dispatch::serve::attempt_state(&a.state) {
                    (word, None) => word.to_owned(),
                    (word, Some(reason)) => format!("{word}: {reason}"),
                }
            )
        });
        let pending = t.waiting_on_you().len();
        let holding = if let Some(why) = p
            .as_ref()
            .and_then(|p| dispatch::serve::waiting_for(&runner.data, t, p, &tickets))
        {
            format!(" · waiting for {why}")
        } else if t.holds.is_empty() {
            String::new()
        } else {
            let held: Vec<&str> = t.holds.iter().map(|h| h.resource.as_str()).collect();
            format!(" · holds {}", held.join(", "))
        };
        let slot = dispatch::serve::slot_words(&runner, t, p.as_ref())
            .map_or_else(String::new, |words| format!(" · {words}"));
        say!(
            "{} {} {} {} · stage {stage} · {standing}{last}{holding}{slot}{}",
            t.id,
            t.project,
            t.source.label(),
            t.source.title,
            if pending > 0 {
                format!(" · {pending} decision(s) pending")
            } else {
                String::new()
            }
        );
        for s in t
            .services
            .iter()
            .filter(|s| s.state != ServiceState::Stopped)
        {
            say!(
                "    {} {} {}",
                s.label(),
                s.url.as_deref().unwrap_or("(no address)"),
                s.state.label()
            );
        }
        for d in &t.decisions {
            if let DecisionState::Answered {
                answer, acted, by, ..
            } = &d.state
                && !acted
            {
                say!("    {} answered {answer} by {by}, not yet acted on", d.id);
            }
        }
    }
    Ok(())
}

/// Write the parking intent; the runner, whose children the checks
/// are, does the stopping on its next pass.
fn park(ticket: &str, reason: Option<&str>) -> Result<()> {
    let runner = offline_runner()?;
    let t = runner.request_park(ticket, reason, now_ms())?;
    let reason = match &t.state {
        TicketState::Parking { reason } => reason.as_str(),
        _ => "",
    };
    say!(
        "{} {} {} parking: {reason} (the runner finishes it on its next pass)",
        t.id,
        t.source.label(),
        t.source.title
    );
    Ok(())
}

fn resume(ticket: &str, rerun: bool) -> Result<()> {
    let runner = offline_runner()?;
    let now = now_ms();
    let resumed = if rerun {
        runner.resume(ticket, now)?
    } else {
        runner.resume_asking(ticket, now)?
    };
    let t = &resumed.ticket;
    say!(
        "{} {} {} active again",
        t.id,
        t.source.label(),
        t.source.title
    );
    for a in &resumed.reruns {
        say!("  rerunning {}", attempt_label(a));
    }
    if let Some(why) = &resumed.no_reruns {
        say!("  nothing reruns: {why}");
    }
    Ok(())
}

/// The note a trailing `--note <text>` or `--file <path>` gives: the
/// text itself, or the file read under the ticket's rules for notes.
fn note_arg(ticket: &str, flag: &str, value: &str) -> Result<String> {
    if flag == "--file" {
        offline_runner()?.note_from_file(ticket, Path::new(value))
    } else {
        Ok(value.to_owned())
    }
}

/// Restart a ticket through Switchboard, as a park would run: its
/// processes are read back as gone before anything moves, so this takes
/// the real port.
///
/// `--dry-run` prints what each mode would do and writes nothing.
fn restart(a: &dispatch::restart::RestartArgs, note: Option<&str>) -> Result<()> {
    let (ticket, stage) = (a.ticket.as_str(), a.stage.as_deref());
    if a.dry_run {
        let plan = offline_runner()?.restart_plan(ticket, stage, note, a.mode)?;
        say!("{}", plan.to_string().trim_end());
        return Ok(());
    }
    let mut runner = runner()?;
    let t = runner.restart(ticket, stage, note, a.mode, now_ms())?;
    // A held restart waiting on its park command reads as what it is.
    let standing = if matches!(t.state, TicketState::Parking { .. }) && !t.park_held {
        "restarting (the runner finishes it on its next pass)".to_owned()
    } else {
        t.state.label()
    };
    say!(
        "{} {} {} {standing}",
        t.id,
        t.source.label(),
        t.source.title
    );
    if t.restart.is_some() {
        return Ok(());
    }
    let Some(r) = t.restarts.last() else {
        return Ok(());
    };
    say!("  at {} from {}, under {}", r.to, r.from, r.after.display());
    if let Some(line) = r
        .note
        .as_deref()
        .and_then(|n| n.lines().find(|l| !l.trim().is_empty()))
    {
        say!("  note: {}", line.trim());
    }
    let keep = r.mode == Some(dispatch::ticket::RestartMode::Keep);
    if keep {
        say!("  kept every branch where it is");
    }
    for (stage, n) in &r.discarded {
        if keep {
            say!("  superseded {stage}/{n}");
        } else {
            say!("  discarded {stage}/{n}");
        }
    }
    for h in &r.reset {
        if let Some(saved) = &h.saved_as {
            say!("  reset {h} (the old head is kept as {saved})");
        } else {
            say!("  reset {h}");
        }
    }
    for lane in &r.setup_again {
        say!("  setup runs again in lane {lane}");
    }
    if !r.reset.is_empty() {
        for lane in t.lanes.iter().filter(|l| l.pushed.is_some()) {
            say!(
                "  lane {} was pushed: its PR is force-updated at the next push",
                lane.name
            );
        }
    }
    Ok(())
}

/// What `dispatch close <ticket>` was asked besides the ticket.
#[derive(Debug, Default, PartialEq, Eq)]
struct CloseFlags<'a> {
    reason: Option<&'a str>,
    drop_evidence: bool,
    allow_untracked: bool,
}

/// `--reason <text>`, `--drop-evidence` and `--allow-untracked`, in any
/// order; `None` for any other word or one given twice.
fn close_flags<'a>(mut rest: &[&'a str]) -> Option<CloseFlags<'a>> {
    let mut flags = CloseFlags::default();
    while let [word, more @ ..] = rest {
        rest = more;
        match *word {
            "--reason" if flags.reason.is_none() => {
                let [text, more @ ..] = rest else {
                    return None;
                };
                flags.reason = Some(*text);
                rest = more;
            }
            "--drop-evidence" if !flags.drop_evidence => flags.drop_evidence = true,
            "--allow-untracked" if !flags.allow_untracked => flags.allow_untracked = true,
            _ => return None,
        }
    }
    Some(flags)
}

/// Close a ticket through Switchboard, as the runner would: its
/// processes are read back and its session unmarked, so this takes the
/// real port, not `NoPort`.
fn close(ticket: &str, flags: &CloseFlags) -> Result<()> {
    let CloseFlags {
        reason,
        drop_evidence,
        allow_untracked,
    } = *flags;
    let mut runner = runner()?;
    let t = if allow_untracked {
        runner.close_allowing_untracked(ticket, reason, drop_evidence, now_ms())?
    } else {
        runner.close_by_hand(ticket, reason, drop_evidence, now_ms())?
    };
    let mut standing = t.state.label();
    if matches!(t.state, TicketState::Closing { .. }) {
        standing.push_str(" (the runner finishes it on its next pass)");
    }
    say!(
        "{} {} {} {standing}",
        t.id,
        t.source.label(),
        t.source.title
    );
    for lane in t.lanes.iter().filter(|l| l.removed) {
        if t.tree.as_ref() != Some(&lane.worktree) {
            say!("  removed lane {}: {}", lane.name, lane.worktree.display());
        }
    }
    if let Some(tree) = &t.tree
        && t.close.tree_removed
    {
        say!("  removed {}", tree.display());
    }
    if let Some(why) = &t.close.trees_kept {
        say!("  kept: {why}");
    }
    for dir in &t.close.untracked_kept {
        say!(
            "  untracked files copied to {} (kept until you delete it; --drop-evidence leaves it)",
            dir.display()
        );
    }
    if allow_untracked && matches!(t.state, TicketState::Closing { .. }) {
        say!(
            "  untracked files: copied under {} as the close finishes",
            runner.data.ticket_dir(&t.id).join("untracked").display()
        );
    }
    if drop_evidence {
        if t.close.drop_evidence && matches!(t.state, TicketState::Closing { .. }) {
            say!("  evidence: dropped as the close finishes");
        } else {
            // Counted over every removed directory, by this close or an
            // earlier sweep, so the line states what is gone, not who
            // removed it.
            let gone: usize = t
                .attempts
                .iter()
                .filter_map(|a| a.evidence.as_ref())
                .filter(|e| e.swept.is_some())
                .map(|e| e.files.len())
                .sum();
            say!("  evidence removed: {gone} files");
        }
    }
    // The close has happened; a pipeline that no longer reads only
    // leaves the branches unlisted.
    if let Ok(p) = runner.pipeline_of(&t) {
        for (branch, clone) in kept_branches(&t, &p, &runner.data) {
            say!("  branch kept: {branch} in {}", clone.display());
        }
    }
    Ok(())
}

fn queue(project: &str, order: &[&str]) -> Result<()> {
    let mut runner = offline_runner()?;
    let ps = if order.is_empty() {
        runner.load_project(project)?
    } else {
        runner.reorder_queue(project, order)?
    };
    for (i, id) in ps.queue.iter().enumerate() {
        let title = runner
            .load_ticket(id)
            .map(|t| format!("{} {}", t.source.label(), t.source.title))
            .unwrap_or_default();
        say!("{} {id} {title}", i + 1);
    }
    for id in &ps.closing {
        let line = runner.load_ticket(id).map_or_else(
            |_| String::new(),
            |t| {
                format!(
                    "{} {} {}",
                    t.source.label(),
                    t.source.title,
                    t.state.label()
                )
            },
        );
        say!("- {id} {line}");
    }
    Ok(())
}

/// A command's flags: the values and switches it knows, and the words
/// left over. An unknown flag or one without its value is a usage
/// error.
struct Flags<'a> {
    values: Vec<(&'a str, &'a str)>,
    switches: Vec<&'a str>,
    rest: Vec<&'a str>,
}

impl<'a> Flags<'a> {
    fn parse(args: &[&'a str], values: &[&str], switches: &[&str]) -> Self {
        let mut out = Flags {
            values: Vec::new(),
            switches: Vec::new(),
            rest: Vec::new(),
        };
        let mut words = args.iter();
        while let Some(&word) = words.next() {
            if values.contains(&word) {
                let Some(&value) = words.next() else {
                    eprintln!("{word} takes a value");
                    usage();
                };
                out.values.push((word, value));
            } else if switches.contains(&word) {
                out.switches.push(word);
            } else if word.starts_with("--") {
                eprintln!("unknown flag {word}");
                usage();
            } else {
                out.rest.push(word);
            }
        }
        out
    }

    /// The last value given for `flag`.
    fn value(&self, flag: &str) -> Option<&'a str> {
        self.values
            .iter()
            .rev()
            .find(|(f, _)| *f == flag)
            .map(|(_, v)| *v)
    }

    /// Every value given for a flag that may repeat.
    fn all(&self, flag: &str) -> Vec<&'a str> {
        self.values
            .iter()
            .filter(|(f, _)| *f == flag)
            .map(|(_, v)| *v)
            .collect()
    }

    fn on(&self, switch: &str) -> bool {
        self.switches.contains(&switch)
    }

    /// `flag`'s value as a number, or a usage error.
    fn number(&self, flag: &str) -> Option<u64> {
        self.value(flag).map(|v| {
            v.parse().unwrap_or_else(|_| {
                eprintln!("{flag} takes a number, not {v:?}");
                usage()
            })
        })
    }

    /// The one word a command takes, or a usage error.
    fn one(&self) -> &'a str {
        match self.rest[..] {
            [word] => word,
            _ => usage(),
        }
    }
}

/// Why an open attempt's agent is not yet failed for its missing
/// artifact: `  root held: subagent general-purpose, wakeup at
/// 2026-10-08 15:40 (until 2026-10-08 16:10)`.
fn held_line(context: &str, h: &dispatch_control::HeldView) -> String {
    let mut pending = h.pending.clone();
    // The earliest one-shot wakeup is one of the plain `wakeup` entries.
    if let (Some(at), Some(first)) = (
        h.wakeup_at_ms,
        pending.iter_mut().find(|p| p.as_str() == "wakeup"),
    ) {
        *first = format!("wakeup at {}", local_time(at));
    }
    format!(
        "  {context} held: {} (until {})",
        pending.join(", "),
        local_time(h.until_ms)
    )
}

/// Where an open attempt of a held stage stands, for `show`: the
/// session the owner works in before its gate is asked, the gate's
/// decision waiting, or a gone session's `relaunch`. `None` for an
/// attempt of any other stage. It reads `Stage::held()` and the pending
/// decisions itself because `TicketView` is the wire shape the control
/// port serves and carries neither; the wording is the CLI's alone.
fn held_by_you_line(
    view: &dispatch_control::TicketView,
    pipeline: &dispatch::pipeline::Pipeline,
    a: &dispatch_control::AttemptView,
) -> Option<String> {
    let stage = pipeline
        .stages
        .iter()
        .find(|s| s.name == a.stage)
        .filter(|s| s.held() && a.kind == "agent")?;
    let Some(dispatch::pipeline::Gate::Human { decision, .. }) = &stage.gate else {
        return None;
    };
    let pending = |name: &str| {
        view.decisions
            .iter()
            .find(|d| d.state == "pending" && d.stage == a.stage && d.name == name)
    };
    let what = if let Some(d) = pending(RELAUNCH) {
        format!("its session is gone; relaunch or park ({})", d.id)
    } else if let Some(d) = pending(decision) {
        format!("waiting for proceed ({})", d.id)
    } else {
        "the session is yours to work in; asked at its first stop".to_owned()
    };
    Some(format!("  {} held by you: {what}", a.stage))
}

/// `YYYY-MM-DD hh:mm` of `ms` since the epoch, in the local zone, as
/// `clock` reads it; for a moment that may be days back.
fn local_time(ms: u64) -> String {
    use chrono::{DateTime, Local, TimeZone as _};
    let secs = i64::try_from(ms / 1000).unwrap_or(i64::MAX);
    DateTime::from_timestamp(secs, 0).map_or_else(
        || format!("{} {}", date_of(ms), clock(ms)),
        |utc| {
            Local
                .from_utc_datetime(&utc.naive_utc())
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

fn events(args: &[&str]) -> Result<()> {
    let f = Flags::parse(
        args,
        &["--since", "--ticket", "--project", "--timeout"],
        &["--follow", "--json"],
    );
    if !f.rest.is_empty() || (f.value("--timeout").is_some() && !f.on("--follow")) {
        usage();
    }
    let deadline = f.number("--timeout").map(|s| now_ms() + s * 1000);
    let mut printed = false;
    // A follow with no cursor starts at the tail: the reader wants what
    // happens next, not the whole history again. A plain listing or an
    // explicit --since replays from 0 or from the cursor.
    let since = match f.number("--since") {
        Some(n) => n,
        None if f.on("--follow") => events::last_seq(&events::log_path(&DataDir::from_env()?))?,
        None => 0,
    };
    let tickets = f.all("--ticket");
    let project = f.value("--project");
    let json = f.on("--json");
    let keep = |e: &Event| {
        (tickets.is_empty() || tickets.contains(&e.ticket.as_str()))
            && project.is_none_or(|p| p == e.project)
    };
    let path = events::log_path(&DataDir::from_env()?);
    let all = events::read_since(&path, since)?;
    let gone = events::withdrawn(&all);
    let mut last = since;
    for e in &all {
        last = last.max(e.seq);
        if keep(e) && !gone.contains(&e.seq) {
            say!("{}", events::line(e, json));
            printed = true;
        }
    }
    if !f.on("--follow") {
        return Ok(());
    }
    // Followed, a withdrawn event may already be printed when its void
    // comes; the void's line says which seqs to drop.
    // With a timeout it ends as `wait` does: 0 as soon as a batch
    // printed something, so the watcher acts on it now, and 2 when
    // nothing came in the time.
    let mut follow = events::follow(&path, last);
    loop {
        for e in follow.next_batch()? {
            if keep(&e) {
                say!("{}", events::line(&e, json));
                printed = true;
            }
        }
        if deadline.is_some() && printed {
            return Ok(());
        }
        if deadline.is_some_and(|d| now_ms() >= d) {
            std::process::exit(EXIT_TIMED_OUT);
        }
        std::thread::sleep(Duration::from_millis(events::FOLLOW_POLL_MS));
    }
}

fn wait(args: &[&str]) -> Result<()> {
    let f = Flags::parse(args, &["--for", "--timeout", "--since"], &["--json"]);
    let ticket = f.one();
    let what = match f.value("--for") {
        None => For::Any,
        Some(word) => For::parse(word).unwrap_or_else(|| {
            eprintln!("--for takes decision, stage, pr, closed, move or any");
            usage()
        }),
    };
    let deadline = f.number("--timeout").map(|s| now_ms() + s * 1000);
    let json = f.on("--json");
    let data = DataDir::from_env()?;
    let since = f.number("--since");
    let burst = events::wait_burst(
        &data,
        ticket,
        what,
        since,
        deadline,
        &mut now_ms,
        &mut || {
            std::thread::sleep(Duration::from_millis(events::FOLLOW_POLL_MS));
        },
    )?;
    match burst {
        Burst::Lines(lines) => {
            for e in &lines {
                say!("{}", events::line(e, json));
            }
            // Only the last line can be a decision: one ends the burst.
            let Some(e) = lines.last() else {
                return Ok(());
            };
            if !json && e.kind == Kind::Decision {
                // Read again: a decision answered since its event (by a
                // resume, by Dispatch, from another terminal) has no
                // answer left to give.
                let t = read_ticket(&data.ticket_file(ticket))?;
                if let Some(hint) = decide_hint(e, &t) {
                    say!("{hint}");
                }
            }
            Ok(())
        }
        Burst::Ended { lines, end } => {
            for e in &lines {
                say!("{}", events::line(e, json));
            }
            say!("{}", events::line(&end, json));
            std::process::exit(EXIT_ENDED);
        }
        Burst::TimedOut => {
            if json {
                say!(r#"{{"timed_out":true}}"#);
            } else {
                say!("timed out");
            }
            std::process::exit(EXIT_TIMED_OUT);
        }
    }
}

/// `events::decide_hint` as this binary runs `decide`.
fn decide_hint(e: &Event, t: &Ticket) -> Option<String> {
    events::decide_hint(e, t, &printed_command("decide"))
}

/// `show`'s lines for a document a per-lane stage writes once per lane.
fn print_lane_files(name: &str, files: &[dispatch_control::LaneFile]) -> Result<()> {
    for f in files {
        let lane = f
            .lane
            .as_ref()
            .map_or_else(String::new, |l| format!(" ({l})"));
        say!("  {name}{lane}: {}", f.path.display());
        if f.reviewing {
            let round = f.round.map_or_else(String::new, |n| format!(", round {n}"));
            say!("    (reviewed copy{round}, review open)");
        }
    }
    Ok(())
}

/// Under the plan line: the owner's revised copy the plan is, or a
/// rerun started from, so the reader knows which file to open and
/// which to diff against.
fn plan_revised_line(r: &dispatch_control::PlanRevision) -> String {
    format!(
        "    (revised copy from attempt {}, by {}: {})",
        r.attempt,
        r.by,
        r.path.display()
    )
}

/// `show`'s lanes: each with its branch, tree, base and heads, and the
/// base `take --base` recorded for it; before the cut, the bases alone.
fn print_lanes(t: &Ticket, view: &dispatch_control::TicketView) -> Result<()> {
    if !view.lanes.is_empty() {
        say!("lanes:");
    }
    for l in &view.lanes {
        let sha = |s: &Option<String>| s.as_deref().map_or("-".to_owned(), |s| short(s).to_owned());
        say!(
            "  {} {} {} base {} head {} pushed {}{}{}",
            l.name,
            l.branch,
            l.worktree.display(),
            sha(&l.base_sha),
            sha(&l.head),
            sha(&l.pushed_head),
            if l.removed { " (removed)" } else { "" },
            brought_up_clause(view, l)
        );
        if let Some(base) = &l.base {
            say!("    base {base} at {}", sha(&l.base_sha));
        }
        for line in dispatch::brief::pull_request_lines(t, &l.name, now_ms()) {
            say!("    {line}");
        }
    }
    // Before the cut there are no lanes to hang a base on.
    if view.lanes.is_empty() {
        for (key, base) in &t.bases {
            say!("base {key}: {}", base.label());
        }
    }
    Ok(())
}

fn show(args: &[&str]) -> Result<()> {
    let f = Flags::parse(args, &[], &["--json"]);
    let runner = offline_runner()?;
    let t = runner.load_ticket(f.one())?;
    let pipeline = runner.pipeline_of(&t).ok();
    let mut view = ticket_view(&t, pipeline.as_ref());
    view.paths = ticket_paths(&t, pipeline.as_ref());
    view.slot_wait = dispatch::serve::slot_words(&runner, &t, pipeline.as_ref());
    if f.on("--json") {
        say!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }
    let current = view.stages.get(view.stage).map_or("done", String::as_str);
    say!(
        "{} {} {} {}",
        view.id,
        view.project,
        t.source.label(),
        view.title
    );
    say!("stage {current} ({}/{})", view.stage + 1, view.stages.len());
    if !view.stages.is_empty() {
        say!("stages: {}", stages_line(&view));
    }
    say!("state {}", t.state.label());
    if let Some(words) = &view.slot_wait {
        say!("{words}");
    }
    for (name, c) in [
        ("park command", &view.park_command),
        ("close command", &view.close_command),
    ] {
        if let Some(c) = c {
            say!("{}", c.line(name, &local_time(c.started_ms)));
        }
    }
    for r in &view.restarts {
        say!(
            "restarted {} at {} from {} ({} → {})",
            date_of(r.at_ms),
            r.to,
            r.from,
            base_name(&r.before),
            base_name(&r.after)
        );
    }
    print_lanes(&t, &view)?;
    if let Some(order) = merge_order_line(&view, pipeline.as_ref()) {
        say!("merge order: {order}");
    }
    for a in view.attempts.iter().filter(|a| a.ended_ms.is_none()) {
        if let (Some(waits), Some(since)) = (&a.waits, a.waits_since_ms) {
            say!(
                "  {} waits for {waits} since {}",
                a.context,
                local_time(since)
            );
        }
        for h in &a.held {
            say!("{}", held_line(&a.context, h));
        }
        if let Some(line) = pipeline
            .as_ref()
            .and_then(|p| held_by_you_line(&view, p, a))
        {
            say!("{line}");
        }
    }
    print_attempts(&view)?;
    print_answered(&t, pipeline.as_ref())?;
    print_pending(&view)?;
    let p = &view.paths;
    say!("files:");
    print_lane_files("plan", &p.plan_files)?;
    if let Some(r) = &p.plan_revised {
        say!("{}", plan_revised_line(r));
    }
    for (name, path) in [
        ("round", &p.round_file),
        ("review summary", &p.review_summary),
    ] {
        if let Some(path) = path {
            say!("  {name}: {}", path.display());
        }
    }
    for r in &p.plan_rounds {
        let owner = if r.by.is_some() { " (owner)" } else { "" };
        say!("  plan round {}{owner}: {}", r.n, r.feedback.display());
    }
    print_lane_files("notes", &p.notes_files)?;
    if let Some(url) = &p.pr_url {
        say!("  PR: {url} at {}", p.pr_head.as_deref().map_or("-", short));
    }
    Ok(())
}

/// A ticket's evidence files, by attempt: each listed file's absolute
/// path, what was kept but not listed, and when a directory was swept.
fn evidence(ticket: &str, stage: Option<&str>) -> Result<()> {
    let runner = offline_runner()?;
    let t = runner.load_ticket(ticket)?;
    let mut any = false;
    for a in &t.attempts {
        let Some(ev) = &a.evidence else { continue };
        if stage.is_some_and(|s| s != a.stage) {
            continue;
        }
        any = true;
        say!("{}/{} #{}:", a.stage, a.context, a.n);
        if let Some(swept) = &ev.swept {
            say!("  swept {} ({})", date_of(swept.at_ms), swept.why);
            continue;
        }
        for f in &ev.files {
            say!("  {}", ev.dir.join(&f.rel).display());
        }
        if !ev.over_cap.is_empty() {
            say!("  kept, not listed: {}", ev.over_cap.join(", "));
        }
    }
    if !any {
        say!("no evidence");
    }
    Ok(())
}

/// What `evidence add` was given: the ticket, always the first word since
/// the supervisor's permission is judged on it, the lane, and at least
/// one file. `None` for anything else.
fn evidence_add_args<'a>(rest: &[&'a str]) -> Option<(&'a str, Option<&'a str>, Vec<&'a Path>)> {
    let (&ticket, mut rest) = rest.split_first()?;
    let mut lane = None;
    let mut files = Vec::new();
    while let Some((&word, after)) = rest.split_first() {
        rest = after;
        if word == "--lane" && lane.is_none() {
            let (&name, after) = rest.split_first()?;
            lane = Some(name);
            rest = after;
        } else if word.starts_with('-') {
            return None;
        } else {
            files.push(Path::new(word));
        }
    }
    (!ticket.starts_with('-') && !files.is_empty()).then_some((ticket, lane, files))
}

fn evidence_add(ticket: &str, lane: Option<&str>, files: &[&Path]) -> Result<()> {
    for path in offline_runner()?.add_evidence(ticket, lane, files, now_ms())? {
        say!("{}", path.display());
    }
    Ok(())
}

/// The stages in order, an external gate's check after its name:
/// `plan, implement, ready (pr-checks), merge (pr-merged)`.
fn stages_line(view: &dispatch_control::TicketView) -> String {
    view.stages
        .iter()
        .enumerate()
        .map(
            |(i, name)| match view.stage_checks.get(i).cloned().flatten() {
                Some(check) => format!("{name} ({check})"),
                None => name.clone(),
            },
        )
        .collect::<Vec<_>>()
        .join(", ")
}

/// The chosen lanes in the order their merges are held to, when any of
/// them waits on another: `backend, then frontend (after backend's base
/// pipeline)`.
fn merge_order_line(
    view: &dispatch_control::TicketView,
    p: Option<&dispatch::pipeline::Pipeline>,
) -> Option<String> {
    let p = p?;
    let chosen: Vec<&str> = view
        .lanes
        .iter()
        .filter(|l| l.chosen)
        .map(|l| l.name.as_str())
        .collect();
    let deps = |name: &str| {
        p.lane(name)
            .map_or_else(Vec::new, |l| l.merge_after_among(&chosen))
    };
    if chosen.iter().all(|name| deps(name).is_empty()) {
        return None;
    }
    let parts: Vec<String> = p
        .merge_order(&chosen)
        .into_iter()
        .map(|name| {
            let of = deps(name)
                .iter()
                .map(|d| format!("{d}'s"))
                .collect::<Vec<_>>()
                .join(" and ");
            if of.is_empty() {
                return name.to_owned();
            }
            match p.lane(name).map(Lane::deploy_wait) {
                Some(DeployWait::Run) => format!("{name} (after {of} base pipeline)"),
                Some(DeployWait::Step(step)) => {
                    format!("{name} (after {of} base pipeline step {step:?})")
                }
                Some(DeployWait::Merge) | None => name.to_owned(),
            }
        })
        .collect();
    Some(parts.join(", then "))
}

/// `YYYY-MM-DD` of `ms` since the epoch, in UTC.
fn date_of(ms: u64) -> String {
    let d = yyyymmdd(ms);
    format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
}

/// Attempts grouped by stage, each with its PR and review rounds.
fn print_attempts(view: &dispatch_control::TicketView) -> Result<()> {
    let mut stage_seen: Option<&str> = None;
    for a in &view.attempts {
        if stage_seen != Some(a.stage.as_str()) {
            say!("{}:", a.stage);
            stage_seen = Some(&a.stage);
        }
        let state = match &a.reason {
            Some(why) => format!("{}: {why}", a.state),
            None => a.state.clone(),
        };
        let gate = a
            .checks
            .as_ref()
            .map_or(String::new(), |c| format!(" gate-head {}", short(&c.head)));
        let rewrite = a.rewrite.as_ref().map_or(String::new(), |r| {
            let message = if r.stale.is_empty() {
                String::new()
            } else {
                format!(" message {}", r.message.as_deref().unwrap_or("asked"))
            };
            format!(" rewrite {} {}→{}{message}", r.mode, r.from, r.to)
        });
        say!(
            "  #{} {} {state} head {}{gate}{rewrite}{}{}",
            a.n,
            a.context,
            a.head.as_deref().map_or("-", short),
            nudged_clause(a.nudges.len()),
            made_at_clause(a.made_at_head.as_deref())
        );
        if let Some(at) = a.evidence_swept_ms {
            say!("    evidence: swept {}", date_of(at));
        } else if !a.evidence.is_empty() {
            say!("    evidence: {} files", a.evidence.len());
        }
        if let Some(pr) = &a.pr {
            say!(
                "    PR #{} {} head {} checks {}",
                pr.number,
                pr.url,
                short(&pr.head),
                pr.checks
            );
            for c in &pr.checks_read {
                say!("      {}", c.line());
            }
        }
        for r in &a.rounds {
            say!(
                "    r{} {} open {}{}",
                r.n,
                r.state,
                r.open_points,
                nudged_clause(r.nudges.len())
            );
            if let (Some(note), Some(line)) = (&r.fix_note, &r.fix_selection) {
                say!(
                    "      note: {}",
                    note.split_whitespace().collect::<Vec<_>>().join(" ")
                );
                say!("      {line}");
            }
            for line in &r.fix_skipped {
                say!("      skipped by the fixer: {line}");
            }
        }
    }
    Ok(())
}

/// `, rebased cleanly` or `, rebased by the rebaser, conflicts in N
/// commits, reviewed` after a lane that was brought up, in the words of
/// its `refreshed` event, or nothing.
fn brought_up_clause(
    view: &dispatch_control::TicketView,
    l: &dispatch_control::LaneView,
) -> String {
    view.lane_brought_up(l)
        .map_or_else(String::new, |c| format!(", {c}"))
}

/// `, made at <head>` after an attempt or answer from before its pull
/// request's lane moved to a new head, or nothing.
fn made_at_clause(head: Option<&str>) -> String {
    head.map_or_else(String::new, |h| format!(", made at {}", short(h)))
}

/// `, nudged N times` after an attempt, round or stage line, worded as
/// the page words it, or nothing.
fn nudged_clause(n: usize) -> String {
    dispatch_control::nudged(n).map_or_else(String::new, |n| format!(", {n}"))
}

/// The answered decisions with who answered, and every answer a
/// supervisor gave that was refused.
fn print_answered(t: &Ticket, p: Option<&Pipeline>) -> Result<()> {
    let answered: Vec<_> = t
        .decisions
        .iter()
        .filter(|d| matches!(d.state, DecisionState::Answered { .. }))
        .collect();
    if !answered.is_empty() {
        say!("answered:");
    }
    for d in answered {
        if let DecisionState::Answered {
            answer, by, note, ..
        } = &d.state
        {
            let goes = p.map_or(String::new(), |p| p.note_clause(d, answer, note.as_deref()));
            let note = note.as_ref().map_or(String::new(), |n| format!(" — {n}"));
            let made_at = dispatch::serve::decision_made_at(t, d);
            say!(
                "  {} [{}] {}: answered {answer} by {by}{}{note}{goes}",
                d.id,
                d.stage,
                d.name,
                made_at_clause(made_at.as_deref())
            );
        }
    }
    let refused: Vec<_> = t
        .decisions
        .iter()
        .flat_map(|d| d.refusals.iter().map(move |r| (d, r)))
        .collect();
    if !refused.is_empty() {
        say!("refused:");
    }
    for (d, r) in refused {
        say!(
            "  {} [{}] {}: the {} asked {} at {}; the owner answers",
            d.id,
            d.stage,
            d.name,
            r.by,
            r.answer,
            clock(r.at_ms)
        );
    }
    Ok(())
}

/// The decisions that wait on the user, with the exact line that
/// answers each.
fn print_pending(view: &dispatch_control::TicketView) -> Result<()> {
    let pending: Vec<_> = view
        .decisions
        .iter()
        .filter(|d| d.state == "pending")
        .collect();
    if !pending.is_empty() {
        say!("waiting on you:");
    }
    for d in pending {
        say!(
            "  {} [{}] {}\n    options: {}{}\n    {} {} {} <answer> [--note <text> | --file <path>]",
            d.id,
            d.stage,
            d.question,
            d.options.join(" | "),
            d.recommendation
                .as_ref()
                .map_or(String::new(), |r| format!(" (suggested: {r})")),
            printed_command("decide"),
            view.id,
            d.id
        );
    }
    Ok(())
}

/// `report --refresh`: each ticket's missing transcripts asked of
/// Switchboard and recorded, a line for each session it no longer has.
fn refresh_usage(tickets: &[String]) -> Result<()> {
    let mut runner = runner()?;
    for id in tickets {
        for line in runner.refresh_usage(id, now_ms())? {
            say!("{id} {line}");
        }
    }
    Ok(())
}

fn report(args: &[&str]) -> Result<()> {
    let f = Flags::parse(args, &["--project", "--since"], &["--json", "--refresh"]);
    let json = f.on("--json");
    let runner = offline_runner()?;
    match (&f.rest[..], f.value("--project")) {
        ([ticket], None) => {
            if f.value("--since").is_some() {
                usage();
            }
            if f.on("--refresh") {
                refresh_usage(&[(*ticket).to_owned()])?;
            }
            let r = report_of(&runner, &runner.load_ticket(ticket)?, now_ms());
            if json {
                say!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print_report(&r)?;
            }
        }
        ([], Some(project)) => {
            let since = match f.value("--since") {
                None => 0,
                Some(day) => report::parse_date(day).unwrap_or_else(|| {
                    eprintln!("--since takes a date as YYYY-MM-DD");
                    usage()
                }),
            };
            let mut tickets: Vec<_> = runner
                .tickets()?
                .into_iter()
                .filter(|t| t.project == project && t.created_ms >= since)
                .collect();
            if f.on("--refresh") {
                let ids: Vec<String> = tickets.iter().map(|t| t.id.clone()).collect();
                refresh_usage(&ids)?;
                tickets = tickets
                    .iter()
                    .map(|t| runner.load_ticket(&t.id))
                    .collect::<Result<_>>()?;
            }
            tickets.sort_by_key(|t| t.created_ms);
            let rows: Vec<TicketReport> = tickets
                .iter()
                .map(|t| report_of(&runner, t, now_ms()))
                .collect();
            let total = report::total(&rows);
            if json {
                say!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "tickets": rows, "total": total })
                    )?
                );
                return Ok(());
            }
            say!(
                "ticket    time      cost      out       cache read  plan  code  fixes  rebases  commits  title"
            );
            let row = |id: &str, r: &TicketReport, title: &str| -> Result<()> {
                let all = report::all_models(&r.tokens);
                say!(
                    "{:<9} {:<9} {:<9} {:<9} {:<11} {:<5} {:<5} {:<6} {:<8} {:<8} {}",
                    id,
                    span(r.stages.iter().map(|s| s.ms).sum()),
                    cost_cell(&r.cost),
                    count(all.output),
                    count(all.cache_read),
                    r.plan_points,
                    format!(
                        "{}{}",
                        r.code_points,
                        if r.code_incomplete { "+" } else { "" }
                    ),
                    r.fix_passes,
                    r.rebases,
                    r.commits.map_or("-".to_owned(), |c| c.to_string()),
                    title
                );
                Ok(())
            };
            for r in &rows {
                row(&r.id, r, &r.title)?;
            }
            row("total", &total, &format!("{} ticket(s)", total.tickets))?;
        }
        _ => usage(),
    }
    Ok(())
}

/// `N by you, M by supervisor`, then anyone else who answered.
fn answered_line(by: &std::collections::BTreeMap<String, u32>) -> String {
    let count = |who: &str| by.get(who).copied().unwrap_or(0);
    let mut parts = vec![
        format!("{} by you", count(dispatch::scheduler::BY_HAND)),
        format!(
            "{} by supervisor",
            count(dispatch::scheduler::BY_SUPERVISOR)
        ),
    ];
    for (who, n) in by {
        if who != dispatch::scheduler::BY_HAND && who != dispatch::scheduler::BY_SUPERVISOR {
            parts.push(format!("{n} by {who}"));
        }
    }
    parts.join(", ")
}

fn print_report(r: &TicketReport) -> Result<()> {
    say!("{} {} ({})", r.id, r.title, r.state);
    for s in &r.stages {
        if s.attempts == 0 {
            continue;
        }
        let nudges = nudged_clause(s.nudges as usize);
        say!(
            "  {}: {} over {} attempt(s), waiting on you {}{nudges}",
            s.stage,
            span(s.ms),
            s.attempts,
            span(s.waiting_ms)
        );
        stage_usage(r, s)?;
    }
    let per_lane: Vec<_> = r
        .plans
        .iter()
        .filter_map(|x| Some((x.lane.as_deref()?, x)))
        .collect();
    if !per_lane.is_empty() {
        for (lane, x) in per_lane {
            say!("  plan ({lane}): {} lines, {} bytes", x.lines, x.bytes);
        }
    } else if let (Some(lines), Some(bytes)) = (r.plan_lines, r.plan_bytes) {
        say!("  plan: {lines} lines, {bytes} bytes");
    } else {
        say!("  plan: none");
    }
    let rounds = |rs: &[report::RoundReport]| -> String {
        rs.iter()
            .map(|x| match x.new {
                Some(new) => format!("r{} new {new} open {}", x.n, x.open),
                None => format!("r{} open {}", x.n, x.open),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    say!(
        "  plan review: {} round(s), {} point(s)",
        r.plan_rounds,
        r.plan_points
    );
    for p in &r.plan_reviews {
        say!("    {} #{}: {}", p.stage, p.attempt, rounds(&p.rounds));
    }
    let by: Vec<String> = r
        .code_points_by_reviewer
        .iter()
        .map(|(who, n)| format!("{who} {n}"))
        .collect();
    say!(
        "  code review: {} round(s), {} point(s){}{}",
        r.code_rounds,
        r.code_points,
        if by.is_empty() {
            String::new()
        } else {
            format!(" ({})", by.join(", "))
        },
        if r.code_incomplete {
            ", incomplete: a round's file is missing"
        } else {
            ""
        }
    );
    for c in &r.code_reviews {
        say!("    {} #{}: {}", c.stage, c.attempt, rounds(&c.rounds));
    }
    say!("  answered: {}", answered_line(&r.answered_by));
    say!("  fix passes: {}", r.fix_passes);
    say!("  rebases: at least {}", r.rebases);
    if r.evidence_files > 0 {
        say!(
            "  evidence: {} files, {} bytes",
            r.evidence_files,
            r.evidence_bytes
        );
    }
    match &r.pr_url {
        None => say!("  PR: none"),
        Some(url) => {
            let size = match (r.range, r.commits) {
                (Some(g), _) => format!(
                    "{} commit(s), {} file(s), +{} -{}",
                    g.commits, g.files, g.insertions, g.deletions
                ),
                (None, Some(c)) => format!("{c} commit(s) (from the rewrite), diff unknown"),
                (None, None) => "size unknown".to_owned(),
            };
            say!("  PR: {url}, {size}");
        }
    }
    ticket_usage(r)
}

/// Under a stage's line: its tokens per model, then the roles of its
/// sessions that have none, by why.
fn stage_usage(r: &TicketReport, s: &report::StageTime) -> Result<()> {
    for (model, t) in &s.tokens {
        say!("    {model}: {}", tokens_line(t));
    }
    let roles = |source: UsageSource| -> Vec<String> {
        r.usage
            .iter()
            .filter(|a| a.stage == s.stage)
            .flat_map(|a| &a.sessions)
            .filter(|x| x.source == source)
            .map(|x| x.role.clone())
            .collect()
    };
    for (label, source) in [
        ("not counted", UsageSource::NotCounted),
        ("not found", UsageSource::NotFound),
        ("kind unknown", UsageSource::KindUnknown),
    ] {
        let roles = roles(source);
        if !roles.is_empty() {
            say!("    {label}: {}", roles.join(", "));
        }
    }
    Ok(())
}

/// The ticket's tokens per model, what to do about sessions not found,
/// and what the tokens cost at the default rates under the project's
/// own, recomputed here since no price is stored.
fn ticket_usage(r: &TicketReport) -> Result<()> {
    if r.tokens.is_empty() {
        say!("  tokens: none counted");
    }
    for (model, t) in &r.tokens {
        say!("  tokens {model}: {}", tokens_line(t));
    }
    if r.not_found > 0 {
        say!(
            "  {} session(s) not found; `dispatch report {} --refresh` asks Switchboard",
            r.not_found,
            r.id
        );
    }
    say!("  cost: {}", r.cost.label());
    if r.cost.priced > 0 {
        say!("  ({})", report::ESTIMATE_NOTE);
    }
    Ok(())
}

/// One model's tokens on a line.
fn tokens_line(t: &dispatch_control::Tokens) -> String {
    format!(
        "in {}, out {}, cache write {} (1h {}), cache read {}, {} message(s)",
        count(t.input),
        count(t.output),
        count(t.cache_write),
        count(t.cache_write_1h),
        count(t.cache_read),
        t.messages
    )
}

/// A token count, shortened past a thousand as the Usage tab's
/// `count_text` does: "950", "12.3k", "4.1M".
fn count(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let f = n as f64;
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", f / 1e3),
        _ => format!("{:.1}M", f / 1e6),
    }
}

/// What a ticket's running agents show. Asks Switchboard, so this takes
/// the real port.
fn tail(args: &[&str]) -> Result<()> {
    let f = Flags::parse(args, &["--lines"], &[]);
    let ticket = f.one();
    let lines = f
        .number("--lines")
        .map_or(40, |n| u32::try_from(n).unwrap_or(u32::MAX));
    let mut runner = runner()?;
    let t = runner.load_ticket(ticket)?;
    let screens = runner.screens(&t, lines)?;
    if screens.is_empty() {
        say!("no agent running");
    }
    for (label, text) in screens {
        say!("== {label}");
        say!("{text}");
    }
    Ok(())
}

fn health(args: &[&str]) -> Result<()> {
    let f = Flags::parse(args, &["--timeout", "--stale"], &["--json", "--verbose"]);
    if !f.rest.is_empty() {
        usage();
    }
    let timeout = f
        .number("--timeout")
        .map_or(health::CHECK_TIMEOUT, Duration::from_secs);
    let stale_ms = f.number("--stale").map_or(health::STALE_MS, |s| s * 1000);
    let data = DataDir::from_env()?;
    let socket = SocketPort::from_env()?.path().to_path_buf();
    let checked = health::check(
        &data,
        &socket,
        timeout,
        stale_ms,
        now_ms(),
        f.on("--verbose"),
        &dispatch::own_build(),
    );
    if f.on("--json") {
        say!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": checked.ok,
                "lines": checked.lines,
            }))?
        );
    } else {
        for line in &checked.lines {
            say!("{line}");
        }
        say!("{}", if checked.ok { "ok" } else { "not ok" });
    }
    if !checked.ok {
        std::process::exit(1);
    }
    Ok(())
}

/// `dispatch brief <project>`: what a supervisor reads first. Read-only.
fn brief(args: &[&str]) -> Result<()> {
    let f = Flags::parse(args, &[], &[]);
    let project = f.one();
    let runner = offline_runner()?;
    let mut view = dispatch::brief::build(&runner, project, &printed_command("decide"), now_ms())?;
    // The runner has no port; the standing is one query of its own,
    // and an app that cannot be reached reads `unknown`.
    let mut port = SocketPort::from_env().ok();
    dispatch::brief::add_standing(
        &mut view,
        port.as_mut().map(|p| p as &mut dyn dispatch::port::Port),
    );
    say!("{}", dispatch::brief::render(&view));
    Ok(())
}

/// `dispatch subscribe <ticket> [--for move] [--since <seq>]`.
fn subscribe(args: &[&str]) -> Result<()> {
    let f = Flags::parse(args, &["--for", "--since"], &[]);
    let ticket = f.one();
    let what = f.value("--for").unwrap_or("move");
    let by = match actor() {
        Actor::Owner => "owner".to_owned(),
        Actor::Agent(name) => name.clone(),
        Actor::Supervisor(_) => {
            std::env::var("SWITCHBOARD_RECORD_ID").unwrap_or_else(|_| BY_SUPERVISOR.to_owned())
        }
    };
    let mut runner = offline_runner()?;
    let sub = runner.subscribe(ticket, what, f.number("--since"), &by, now_ms())?;
    say!(
        "subscribed to {} from seq {}; the runner types its moves into the supervisor's pane",
        sub.ticket,
        sub.since
    );
    Ok(())
}

fn unsubscribe(ticket: &str) -> Result<()> {
    if offline_runner()?.unsubscribe(ticket)? {
        say!("unsubscribed from {ticket}");
    } else {
        say!("{ticket} was not subscribed");
    }
    Ok(())
}

/// Each subscription with its cursor and what has not been delivered,
/// then a delivery in flight and why deliveries wait.
fn subscriptions(project: &str) -> Result<()> {
    let runner = offline_runner()?;
    let ps = runner.load_project(project)?;
    let sup = &ps.supervisor;
    if sup.subscriptions.is_empty() {
        say!("no subscriptions");
    }
    for sub in &sup.subscriptions {
        let undelivered = subscribe::undelivered(&runner.data, sub)?.len();
        say!(
            "{} --for {} since {}: {undelivered} undelivered (by {}, {})",
            sub.ticket,
            sub.what,
            sub.since,
            sub.by,
            local_time(sub.at_ms)
        );
    }
    if let Some(d) = &sup.delivery {
        say!(
            "in flight: {} to {} since {}",
            d.op,
            d.session,
            local_time(d.at_ms)
        );
    }
    if let Some(why) = &sup.delivery_waits {
        say!("waits: {why} (since {})", local_time(sup.delivery_waits_ms));
    }
    Ok(())
}

/// `dispatch supervisor <project> [--fresh [--setup] | --resume | --kill
/// [--reason <text>]]`. The read is offline; the rest talk to
/// Switchboard.
fn supervise(args: &[&str]) -> Result<()> {
    let f = Flags::parse(
        args,
        &["--reason"],
        &["--fresh", "--setup", "--resume", "--kill"],
    );
    let project = f.one();
    let chosen = ["--fresh", "--resume", "--kill"]
        .iter()
        .filter(|s| f.on(s))
        .count();
    if chosen > 1
        || (f.on("--setup") && !f.on("--fresh"))
        || (f.value("--reason").is_some() && !f.on("--kill"))
    {
        usage();
    }
    let now = now_ms();
    if f.on("--fresh") {
        let mut runner = runner()?;
        let c = runner.supervisor_fresh(project, f.on("--setup"), "fresh", now)?;
        say!("{project}: supervisor session {} started", c.session);
        say!("open it from the Dispatch page in Switchboard");
        return Ok(());
    }
    if f.on("--resume") {
        let mut runner = runner()?;
        let session = runner.supervisor_resume(project)?;
        // Switchboard answers before its transcript check: one with no
        // transcript is then marked not resumable and stays cold.
        say!("{project}: resume of supervisor session {session} asked");
        say!("the Dispatch page shows whether it came back");
        return Ok(());
    }
    if f.on("--kill") {
        let mut runner = runner()?;
        let why = f.value("--reason").unwrap_or("killed by hand");
        runner.supervisor_kill(project, why, now)?;
        say!("{project}: supervisor killed: {why}");
        return Ok(());
    }
    let runner = offline_runner()?;
    let s = runner.supervisor_standing(project)?;
    say!("{}", supervisor_line(project, &s, now));
    say!("workspace {}", s.workspace.display());
    say!("hand-off {}", s.handoff.display());
    say!("replaced {} supervisor(s)", s.ps.supervisor.past.len());
    if let Some(e) = &s.ps.supervisor.error {
        say!("error: {e}");
    }
    for refusal in &s.ps.supervisor.refusals {
        say!(
            "refused: {} at {}",
            refusal.answer,
            local_time(refusal.at_ms)
        );
    }
    if s.ps.supervisor.intent.is_some() {
        say!("a fresh one starts on the runner's next pass");
    }
    if s.ps.supervisor.current.is_some() {
        say!("open it from the Dispatch page in Switchboard");
    }
    Ok(())
}

/// The commands that never talk to Switchboard.
struct NoPort;

impl dispatch::port::Port for NoPort {
    fn call(
        &mut self,
        _: &switchboard_control::Request,
    ) -> std::io::Result<switchboard_control::Reply> {
        Err(std::io::Error::other(
            "this command does not talk to Switchboard",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dispatch::ticket::{Decision, DecisionKind};

    #[test]
    fn evidence_add_takes_a_ticket_first_then_files_and_a_lane() {
        let (a, b) = (Path::new("a.png"), Path::new("b.png"));
        assert_eq!(
            evidence_add_args(&["t1", "a.png", "b.png"]),
            Some(("t1", None, vec![a, b]))
        );
        for args in [
            ["t1", "--lane", "web", "a.png"],
            ["t1", "a.png", "--lane", "web"],
        ] {
            assert_eq!(evidence_add_args(&args), Some(("t1", Some("web"), vec![a])));
        }
        for bad in [
            &[][..],
            &["t1"],
            &["t1", "--lane", "web"],
            &["t1", "--lane"],
            &["t1", "--lane", "web", "--lane", "docs", "a.png"],
            &["t1", "--force", "a.png"],
            // The supervisor's permission is judged on the first word.
            &["--lane", "web", "t1", "a.png"],
        ] {
            assert_eq!(evidence_add_args(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn close_takes_its_flags_in_any_order_and_each_once() {
        assert_eq!(close_flags(&[]), Some(CloseFlags::default()));
        assert_eq!(
            close_flags(&["--allow-untracked", "--reason", "done", "--drop-evidence"]),
            Some(CloseFlags {
                reason: Some("done"),
                drop_evidence: true,
                allow_untracked: true,
            })
        );
        assert_eq!(
            close_flags(&["--drop-evidence", "--allow-untracked"]),
            Some(CloseFlags {
                reason: None,
                drop_evidence: true,
                allow_untracked: true,
            })
        );
        assert_eq!(close_flags(&["--reason"]), None);
        assert_eq!(
            close_flags(&["--allow-untracked", "--allow-untracked"]),
            None
        );
        assert_eq!(close_flags(&["--reason", "a", "--reason", "b"]), None);
        assert_eq!(close_flags(&["--force"]), None);
    }

    #[test]
    fn every_base_of_a_take_comes_out_before_the_route() {
        let (rest, bases) = take_bases(&[
            "take",
            "P",
            "--base",
            "feature-x",
            "12",
            "--base",
            "pr",
            "web/3",
        ]);
        assert_eq!(rest, vec!["take", "P", "12"]);
        assert_eq!(bases, vec!["feature-x".to_owned(), "pr web/3".to_owned()]);
        let (rest, bases) = take_bases(&["take", "P", "--title", "t", "--base", "api=dev"]);
        assert_eq!(rest, vec!["take", "P", "--title", "t"]);
        assert_eq!(bases, vec!["api=dev".to_owned()]);
        // Any other command keeps its words.
        let (rest, bases) = take_bases(&["show", "--base", "x"]);
        assert_eq!(rest, vec!["show", "--base", "x"]);
        assert_eq!(bases, Vec::<String>::new());
    }

    fn ticket() -> Ticket {
        serde_json::from_value(serde_json::json!({
            "id": "t1",
            "project": "p",
            "source": {
                "kind": "github",
                "identity": "o/r#7",
                "number": 7,
                "title": "a title",
                "body": "",
                "url": null,
                "labels": [],
                "taken_at_ms": 0
            },
            "pipeline_fingerprint": "",
            "pipeline_file": "",
            "lanes": [],
            "stage": 0,
            "attempts": [],
            "decisions": [],
            "ledger": [],
            "processes": [],
            "root_project": null,
            "state": "active",
            "created_ms": 0,
            "updated_ms": 0
        }))
        .unwrap()
    }

    fn rerun(state: DecisionState) -> Decision {
        Decision {
            id: "d1".into(),
            stage: "implement".into(),
            name: "rerun".into(),
            kind: DecisionKind::Permission,
            question: "Run it again?".into(),
            options: vec!["rerun".into(), "park".into()],
            recommendation: None,
            attempt: Some(("implement".into(), 1)),
            state,
            made_ms: 3,
            refusals: Vec::new(),
        }
    }

    fn answered(by: &str) -> DecisionState {
        DecisionState::Answered {
            answer: "rerun".into(),
            note: None,
            by: by.into(),
            at_ms: 4,
            acted: false,
        }
    }

    #[test]
    fn a_held_stages_open_attempt_says_where_the_hold_stands() {
        let p = dispatch::pipeline::Pipeline::parse(include_str!(
            "../../pipelines/examples/Orchard.held.toml"
        ))
        .unwrap();
        let attempt = |stage: &str| dispatch_control::AttemptView {
            stage: stage.into(),
            n: 3,
            context: "backend".into(),
            kind: "agent".into(),
            state: "running".into(),
            ..Default::default()
        };
        let decision = |id: &str, name: &str| dispatch_control::DecisionView {
            id: id.into(),
            stage: "build".into(),
            name: name.into(),
            state: "pending".into(),
            ..Default::default()
        };
        let mut view = dispatch_control::TicketView::default();
        let build = attempt("build");
        assert_eq!(
            held_by_you_line(&view, &p, &build).as_deref(),
            Some("  build held by you: the session is yours to work in; asked at its first stop")
        );
        view.decisions.push(decision("d7", "built"));
        assert_eq!(
            held_by_you_line(&view, &p, &build).as_deref(),
            Some("  build held by you: waiting for proceed (d7)")
        );
        view.decisions.push(decision("d8", RELAUNCH));
        assert_eq!(
            held_by_you_line(&view, &p, &build).as_deref(),
            Some("  build held by you: its session is gone; relaunch or park (d8)")
        );
        // Any other stage's attempt has no such line.
        assert_eq!(held_by_you_line(&view, &p, &attempt("investigate")), None);
    }

    #[test]
    fn the_decide_hint_is_only_for_a_decision_that_still_waits() {
        let mut t = ticket();
        t.decisions.push(rerun(DecisionState::Pending));
        let event = Event::from_decision(&t, &t.decisions[0]);
        assert_eq!(
            decide_hint(&event, &t).as_deref(),
            Some("    dispatch decide t1 d1 <answer> [--note <text> | --file <path>]")
        );
        for by in [dispatch::scheduler::BY_RESUME, dispatch::scheduler::BY_HAND] {
            t.decisions[0].state = answered(by);
            assert_eq!(decide_hint(&event, &t), None, "answered by {by}");
        }
    }

    #[test]
    fn an_answer_s_note_clause_names_its_readers_and_is_left_off_without_a_note() {
        let p = Pipeline::parse(
            r#"
version = 1
[project]
name = "P"
root = "/tmp/p"
space = "S"
[source]
kind = "github"
repo = "o/r"
label = "dispatch"
[[lanes]]
name = "repo"
path = "."
[operators.a]
kind = "claude"
[[stages]]
name = "lead"
gate = { kind = "human", decision = "lead" }
[[stages]]
name = "plan"
operator = "a"
prompt = "p {decisions.lead.note}"
"#,
        )
        .unwrap();
        let d = Decision {
            id: "d1".into(),
            stage: "lead".into(),
            name: "lead".into(),
            kind: DecisionKind::Permission,
            question: "Go?".into(),
            options: vec!["proceed".into(), "park".into()],
            recommendation: None,
            attempt: None,
            state: DecisionState::Pending,
            made_ms: 0,
            refusals: Vec::new(),
        };
        assert_eq!(
            p.note_clause(&d, "proceed", Some("x")),
            "; note goes to: plan (no review holds the branch to it)"
        );
        assert_eq!(
            p.note_clause(&d, "park", Some("x")),
            "; no agent reads this note"
        );
        assert_eq!(p.note_clause(&d, "proceed", None), "");
    }
}
