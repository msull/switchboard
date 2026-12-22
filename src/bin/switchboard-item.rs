//! A standing agent's items: what waits on the owner, or on a time, an
//! event or a ticket, kept by Switchboard under a key the owner answers
//! by (`d97 merge`). The agent runs this in its own pane; Switchboard keeps
//! the file outside the agent's directory and shows the items on a
//! working-set card.
//!
//! Usage is `USAGE`. It prints only what the agent needs: the key of an
//! item it opened, a one-line refusal, a list, one item or an export.
//! Every read is masked by the app with the agent's secret sets. Run it
//! as a plain command: the allow rule a standing launch carries covers
//! nothing chained to it.
//!
//! Environment: `SWITCHBOARD_RECORD_ID` and `SWITCHBOARD_RECORD_TOKEN`
//! (put by Switchboard in the pane it starts, not in a window or split
//! opened by hand) and `SWITCHBOARD_DATA_DIR` (defaults to the app's
//! Application Support dir). The token is what
//! limits an agent to its own items.
//!
//! std and `switchboard_control` only, like `switchboard-ask`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use switchboard_control::{
    ARM_STILL_READING, Body, Client, ItemCall, ItemOptionView, ItemRead, Reply, Request,
    SOCKET_FILE, credentials, data_dir, op_id,
};

/// The largest detail file read. The store keeps far less; this only
/// stops a wrong path from sending a whole disk image.
const DETAIL_FILE_MAX: u64 = 1024 * 1024;

/// The pauses before each resend of an arm or a subscription the app
/// refused because it is still reading a paired host: five tries, 5 s of
/// waiting. A read slower than that ends in the app's own "run it again"
/// refusal.
const READING_PAUSES: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(1500),
    Duration::from_millis(2000),
];

/// `sysexits.h`'s `EX_USAGE`.
const USAGE_EXIT: u8 = 64;

const USAGE: &str = "usage:
  switchboard-item open \"<title>\" [--option \"<word>|<what it does>\" ...] [--recommend <word>] [--todo] [--body <text>] [--link <url> ...] [--detail-file <path>]
  switchboard-item sub <key> \"<title>\" [same flags]
  switchboard-item amend <key> [--title <text>] [--body <text>] [--detail-file <path>] [--option \"<word>|<what it does>\" ...] [--recommend <word>]
  switchboard-item answer <key> \"<the owner's words>\"
  switchboard-item wait <key> [--on-ticket <ticket> [--for decision|stage|done|failed] [--host <host>]] [--due <RFC 3339 time>] [--on \"<event>\"] --then \"<next step>\" [--authorized] [--note <text>]
  switchboard-item done <key> [--note <text>]
  switchboard-item drop <key> [--note <text>]
  switchboard-item note <key> \"<text>\"
  switchboard-item list [--open|--due|--waits]
  switchboard-item list --closed [--since <YYYY-MM-DD>] [--search <text>]
  switchboard-item list --search <text>
  switchboard-item show <key>
  switchboard-item export [--since <YYYY-MM-DD>] [--json]
  switchboard-item subscribe <project> [--host <host>] [--decisions owner|all]
  switchboard-item unsubscribe <project> [--host <host>]
An option's <word> is one word, with no spaces or commas. Anything longer
than one line goes in a file passed with --detail-file. Only --on-ticket
fires: --on is a note. --host names a Mac paired in Settings > Paired
hosts; an arm or a subscription there may take a few seconds. subscribe
tells this agent of every decision that waits in a Dispatch project.";

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    /// A call, and the file its detail is read from.
    Call(ItemCall, Option<PathBuf>),
    List(Option<String>),
    Read(ItemRead),
}

/// Why a run stopped: bad usage, or anything else, with the line to print.
enum Stop {
    Usage(String),
    Failed(String),
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(Stop::Usage(why)) => {
            eprintln!("switchboard-item: {why}\n{USAGE}");
            ExitCode::from(USAGE_EXIT)
        }
        Err(Stop::Failed(why)) => {
            eprintln!("switchboard-item: {why}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<String, Stop> {
    let parsed = parse(args).map_err(Stop::Usage)?;
    // Read before anything is sent, so a bad file opens nothing.
    let parsed = match parsed {
        Parsed::Call(call, Some(path)) => {
            let text = read_detail(&path).map_err(Stop::Failed)?;
            Parsed::Call(with_detail(call, text), None)
        }
        other => other,
    };
    let (session, token) = credentials().map_err(Stop::Usage)?;
    let mut opened_with_detail = false;
    let body = match parsed {
        Parsed::Call(call, _) => {
            opened_with_detail =
                matches!(&call, ItemCall::Open { detail, .. } if !detail.is_empty());
            Body::SessionItem {
                session,
                token,
                call,
            }
        }
        Parsed::List(filter) => Body::SessionItems {
            session,
            token,
            filter,
        },
        Parsed::Read(read) => Body::SessionItemsRead {
            session,
            token,
            read,
        },
    };
    match retried(|| call(body.clone()), std::thread::sleep)? {
        Reply::Failed { reason } => Err(Stop::Failed(reason)),
        Reply::Text { text } => Ok(checked(opened_with_detail, text)),
        other => Err(Stop::Failed(format!("unexpected reply: {other:?}"))),
    }
}

/// The reply to `send`, sent again after each of [`READING_PAUSES`] while
/// the app refuses because it is still reading a paired host's ticket.
/// Each send is a fresh call with its own op, since the app holds an item
/// call's op as not replayable. `send` and `sleep` are arguments so a
/// test can script the replies and record the pauses without sleeping.
fn retried(
    mut send: impl FnMut() -> Result<Reply, Stop>,
    mut sleep: impl FnMut(Duration),
) -> Result<Reply, Stop> {
    let mut reply = send()?;
    for pause in READING_PAUSES {
        let reading =
            matches!(&reply, Reply::Failed { reason } if reason.contains(ARM_STILL_READING));
        if !reading {
            break;
        }
        sleep(pause);
        reply = send()?;
    }
    Ok(reply)
}

/// A detail file's text: UTF-8, at most [`DETAIL_FILE_MAX`] bytes.
fn read_detail(path: &Path) -> Result<String, String> {
    let shown = path.display();
    let size = std::fs::metadata(path)
        .map_err(|e| format!("--detail-file {shown}: {e}"))?
        .len();
    if size > DETAIL_FILE_MAX {
        return Err(format!(
            "--detail-file {shown} is {size} bytes; the most read is {DETAIL_FILE_MAX}"
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("--detail-file {shown}: {e}"))?;
    String::from_utf8(bytes).map_err(|_| format!("--detail-file {shown} is not UTF-8 text"))
}

/// `call` carrying `text` as its detail.
fn with_detail(call: ItemCall, text: String) -> ItemCall {
    match call {
        ItemCall::Open {
            parent,
            title,
            body,
            options,
            todo,
            links,
            ..
        } => ItemCall::Open {
            parent,
            title,
            body,
            options,
            todo,
            links,
            detail: text,
        },
        ItemCall::Amend {
            key,
            title,
            body,
            options,
            recommend,
            ..
        } => ItemCall::Amend {
            key,
            title,
            body,
            detail: Some(text),
            options,
            recommend,
        },
        other => other,
    }
}

/// The reply as printed. An app older than this helper drops an
/// `open`'s detail without a word and answers with the bare key, so the
/// agent is told, without being invited to open the item again.
fn checked(opened_with_detail: bool, text: String) -> String {
    if !opened_with_detail || text.lines().skip(1).any(|l| l.starts_with("detail ")) {
        return text;
    }
    let key = text.lines().next().unwrap_or("").trim().to_owned();
    format!(
        "{text}\ndetail NOT stored: the running Switchboard is older than this helper. {key} is open; do not open it again. After Switchboard restarts, add it with amend {key} --detail-file <path>."
    )
}

/// The flags of every verb that changes an item, gathered from anywhere
/// after the verb; the other words are the positional ones.
#[derive(Default)]
struct Flags {
    words: Vec<String>,
    options: Vec<ItemOptionView>,
    recommend: Option<String>,
    todo: bool,
    body: Option<String>,
    title: Option<String>,
    detail_file: Option<PathBuf>,
    links: Vec<String>,
    due: Option<String>,
    on: Option<String>,
    then: Option<String>,
    authorized: bool,
    note: Option<String>,
    ticket: Option<String>,
    host: Option<String>,
    what: Option<String>,
}

fn flags(args: &[String]) -> Result<Flags, String> {
    let mut f = Flags::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = |name: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value after it"))
        };
        match arg.as_str() {
            "--option" => {
                let text = value("--option")?;
                let (word, consequence) = text.split_once('|').unwrap_or((&text, ""));
                f.options.push(ItemOptionView {
                    word: word.trim().to_owned(),
                    consequence: consequence.trim().to_owned(),
                    recommended: false,
                });
            }
            "--recommend" => f.recommend = Some(value("--recommend")?),
            "--todo" => f.todo = true,
            "--body" => f.body = Some(value("--body")?),
            "--title" => f.title = Some(value("--title")?),
            "--detail-file" => f.detail_file = Some(PathBuf::from(value("--detail-file")?)),
            "--link" => f.links.push(value("--link")?),
            "--due" => f.due = Some(value("--due")?),
            "--on" => f.on = Some(value("--on")?),
            "--then" => f.then = Some(value("--then")?),
            "--authorized" => f.authorized = true,
            "--note" => f.note = Some(value("--note")?),
            "--on-ticket" => f.ticket = Some(value("--on-ticket")?),
            "--host" => f.host = Some(value("--host")?),
            "--for" => f.what = Some(value("--for")?),
            flag if flag.starts_with("--") && flag != "--" => {
                return Err(format!("{flag} is not a flag of this command"));
            }
            _ => f.words.push(arg.clone()),
        }
    }
    // `amend --recommend` alone moves the mark among the options the
    // item already has, which only the app knows.
    if let (Some(word), false) = (&f.recommend, f.options.is_empty()) {
        let word = word.trim().to_ascii_lowercase();
        let Some(option) = f
            .options
            .iter_mut()
            .find(|o| o.word.to_ascii_lowercase() == word)
        else {
            return Err(format!("--recommend {word} is not one of the options"));
        };
        option.recommended = true;
    }
    Ok(f)
}

/// The key, then the rest of the words joined, so an unquoted title or
/// answer still reads as one.
fn key_and_text(words: &[String], what: &str) -> Result<(String, String), String> {
    let Some((key, rest)) = words.split_first() else {
        return Err("no key".into());
    };
    let text = rest.join(" ");
    if text.trim().is_empty() {
        return Err(format!("no {what}"));
    }
    Ok((key.clone(), text))
}

fn only_key(words: &[String]) -> Result<String, String> {
    match words {
        [key] => Ok(key.clone()),
        [] => Err("no key".into()),
        _ => Err("only a key goes here; put text in --note".into()),
    }
}

fn open(parent: Option<String>, title: String, f: Flags) -> Result<ItemCall, String> {
    if let (Some(word), true) = (&f.recommend, f.options.is_empty()) {
        return Err(format!("--recommend {word} is not one of the options"));
    }
    Ok(ItemCall::Open {
        parent,
        title,
        body: f.body.unwrap_or_default(),
        options: f.options,
        todo: f.todo,
        links: f.links,
        detail: String::new(),
    })
}

/// `list`'s forms: `--open`, `--due` or `--waits` alone, or `--closed` and
/// `--search` with `--since` only after `--closed`.
fn list(rest: &[String]) -> Result<Parsed, String> {
    match rest {
        [] => return Ok(Parsed::List(None)),
        [flag] if flag == "--open" => return Ok(Parsed::List(Some("open".into()))),
        [flag] if flag == "--due" => return Ok(Parsed::List(Some("due".into()))),
        [flag] if flag == "--waits" => return Ok(Parsed::List(Some("waits".into()))),
        _ => {}
    }
    let (mut closed, mut since, mut search) = (false, None, None);
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value after it"))
        };
        match arg.as_str() {
            "--closed" => closed = true,
            "--since" => since = Some(value("--since")?),
            "--search" => search = Some(value("--search")?),
            _ => {
                return Err(
                    "list takes --open, --due, --waits, or --closed [--since <YYYY-MM-DD>] and --search <text>"
                        .into(),
                );
            }
        }
    }
    if since.is_some() && !closed {
        return Err("--since goes with --closed".into());
    }
    Ok(Parsed::Read(ItemRead::List {
        closed,
        since,
        search,
    }))
}

fn export(rest: &[String]) -> Result<Parsed, String> {
    let (mut since, mut json) = (None, false);
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--since" => {
                since = Some(
                    args.next()
                        .cloned()
                        .ok_or("--since needs a value after it")?,
                );
            }
            _ => return Err("export takes --since <YYYY-MM-DD> and --json".into()),
        }
    }
    Ok(Parsed::Read(ItemRead::Export { since, json }))
}

/// `wait`: `--then` and something to wait on, a time, a note of an
/// event or a ticket; `--for` and `--host` only with a ticket.
fn wait(f: Flags) -> Result<ItemCall, String> {
    let key = only_key(&f.words)?;
    let Some(next) = f.then else {
        return Err("wait needs --then".into());
    };
    if f.ticket.is_none() && (f.host.is_some() || f.what.is_some()) {
        return Err("--host and --for go with --on-ticket".into());
    }
    if f.due.is_none() && f.on.is_none() && f.ticket.is_none() {
        return Err("wait needs --due, --on or --on-ticket".into());
    }
    Ok(ItemCall::Wait {
        key,
        due: f.due,
        event: f.on,
        next,
        authorized: f.authorized,
        note: f.note,
        ticket: f.ticket,
        host: f.host,
        what: f.what,
    })
}

/// `subscribe` and `unsubscribe`: one project, `--host`, and for the
/// first `--decisions`.
fn subscription(verb: &str, rest: &[String]) -> Result<Parsed, String> {
    let subscribe = verb == "subscribe";
    let (mut words, mut host, mut decisions) = (Vec::new(), None, None);
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value after it"))
        };
        match arg.as_str() {
            "--host" => host = Some(value("--host")?),
            "--decisions" if subscribe => decisions = Some(value("--decisions")?),
            flag if flag.starts_with("--") => {
                return Err(if subscribe {
                    "subscribe takes --host and --decisions".into()
                } else {
                    "unsubscribe takes --host".into()
                });
            }
            _ => words.push(arg.as_str()),
        }
    }
    // Words joined, so an unquoted name of several still reads as one.
    let project = words.join(" ");
    if project.trim().is_empty() {
        return Err("no project".into());
    }
    if let Some(d) = decisions.as_deref()
        && !matches!(d, "owner" | "all")
    {
        return Err("--decisions takes owner or all".into());
    }
    let call = if subscribe {
        ItemCall::Subscribe {
            project,
            host,
            decisions,
        }
    } else {
        ItemCall::Unsubscribe { project, host }
    };
    Ok(Parsed::Call(call, None))
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Err("no command".into());
    };
    // `list --due` reads better than `--due-only`; `--due` is `wait`'s
    // flag with a value, so it is told apart here.
    match verb.as_str() {
        "list" => return list(rest),
        "export" => return export(rest),
        "subscribe" | "unsubscribe" => return subscription(verb, rest),
        "show" => {
            return match rest {
                [key] if !key.starts_with("--") => {
                    Ok(Parsed::Read(ItemRead::Show { key: key.clone() }))
                }
                _ => Err("show takes one key".into()),
            };
        }
        _ => {}
    }
    let mut f = flags(rest)?;
    let detail_file = f.detail_file.take();
    if detail_file.is_some() && !matches!(verb.as_str(), "open" | "sub" | "amend") {
        return Err("--detail-file goes with open, sub or amend".into());
    }
    if f.recommend.is_some() && !matches!(verb.as_str(), "open" | "sub" | "amend") {
        return Err("--recommend goes with open, sub or amend".into());
    }
    if f.title.is_some() && verb != "amend" {
        return Err("--title goes with amend; open and sub take the title as a word".into());
    }
    let call = match verb.as_str() {
        "open" => {
            let title = f.words.join(" ");
            if title.trim().is_empty() {
                return Err("no title".into());
            }
            open(None, title, f)?
        }
        "sub" => {
            let (parent, title) = key_and_text(&f.words, "title")?;
            open(Some(parent), title, f)?
        }
        "amend" => {
            if f.todo
                || !f.links.is_empty()
                || f.due.is_some()
                || f.on.is_some()
                || f.then.is_some()
                || f.authorized
                || f.note.is_some()
            {
                return Err(
                    "amend takes --title, --body, --detail-file, --option and --recommend".into(),
                );
            }
            let key = only_key(&f.words)
                .map_err(|e| e.replace("--note", "--title, --body or --detail-file"))?;
            ItemCall::Amend {
                key,
                title: f.title,
                body: f.body,
                detail: None,
                options: f.options,
                recommend: f.recommend,
            }
        }
        "answer" => {
            let (key, words) = key_and_text(&f.words, "answer")?;
            ItemCall::Answer { key, words }
        }
        "wait" => wait(f)?,
        "done" => ItemCall::Done {
            key: only_key(&f.words)?,
            note: f.note,
        },
        "drop" => ItemCall::Drop {
            key: only_key(&f.words)?,
            note: f.note,
        },
        "note" => {
            let (key, text) = key_and_text(&f.words, "note")?;
            ItemCall::Note { key, text }
        }
        other => return Err(format!("{other} is not a command")),
    };
    Ok(Parsed::Call(call, detail_file))
}

/// One request, one reply. A missing or refusing socket means the app is
/// not running, which is the one thing worth saying about it.
fn call(body: Body) -> Result<Reply, Stop> {
    let path = data_dir().join(SOCKET_FILE);
    let mut client =
        Client::connect(&path).map_err(|_| Stop::Failed("Switchboard is not running".into()))?;
    client
        .call(&Request::new(op_id("switchboard-item"), body))
        .map_err(|e| Stop::Failed(format!("control port: {e}")))
}

#[cfg(test)]
mod tests {
    use super::{
        ARM_STILL_READING, ItemCall, ItemOptionView, ItemRead, Parsed, Reply, checked, parse,
        read_detail, retried, with_detail,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    fn reading() -> Reply {
        Reply::Failed {
            reason: format!("reading ticket t1 on studio; {ARM_STILL_READING} in a few seconds"),
        }
    }

    fn armed() -> Reply {
        Reply::Text {
            text: "D1 waiting on ticket t1 on studio (decision)".into(),
        }
    }

    /// `retried` over `replies` in order: the reply, the sends and the
    /// pauses. Past the script's end it repeats the last reply.
    fn scripted(replies: &[Reply]) -> (Reply, usize, Vec<Duration>) {
        let mut sends = 0;
        let mut pauses = Vec::new();
        let reply = retried(
            || {
                let r = replies[sends.min(replies.len() - 1)].clone();
                sends += 1;
                Ok(r)
            },
            |d| pauses.push(d),
        );
        let Ok(reply) = reply else {
            panic!("no send failed")
        };
        (reply, sends, pauses)
    }

    #[test]
    fn a_reading_refusal_is_sent_again_until_it_arms() {
        let (reply, sends, pauses) = scripted(&[reading(), armed()]);
        assert_eq!(reply, armed());
        assert_eq!(sends, 2);
        assert_eq!(pauses, vec![Duration::from_millis(500)]);
    }

    #[test]
    fn a_read_that_never_lands_ends_in_the_fifth_refusal() {
        let (reply, sends, pauses) = scripted(&[reading()]);
        assert_eq!(reply, reading());
        assert_eq!(sends, 5);
        assert_eq!(pauses.len(), 4);
        assert_eq!(pauses.iter().sum::<Duration>(), Duration::from_secs(5));
    }

    #[test]
    fn any_other_refusal_is_sent_once() {
        let other = Reply::Failed {
            reason: "studio has no ticket t1; no wait was armed".into(),
        };
        let (reply, sends, pauses) = scripted(&[other.clone(), armed()]);
        assert_eq!(reply, other);
        assert_eq!(sends, 1);
        assert_eq!(pauses, Vec::<Duration>::new());
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn call(words: &[&str]) -> ItemCall {
        match parse(&args(words)) {
            Ok(Parsed::Call(call, _)) => call,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_subscription_takes_a_project_a_host_and_which_decisions() {
        assert_eq!(
            call(&[
                "subscribe",
                "Orchard",
                "--host",
                "studio",
                "--decisions",
                "all"
            ]),
            ItemCall::Subscribe {
                project: "Orchard".into(),
                host: Some("studio".into()),
                decisions: Some("all".into()),
            }
        );
        assert_eq!(
            call(&["unsubscribe", "Orchard"]),
            ItemCall::Unsubscribe {
                project: "Orchard".into(),
                host: None,
            }
        );
        for (words, why) in [
            (&["subscribe"][..], "no project"),
            (
                &["subscribe", "Orchard", "--decisions", "mine"],
                "owner or all",
            ),
            (&["subscribe", "Orchard", "--host"], "--host needs a value"),
            (&["subscribe", "Orchard", "--then", "x"], "subscribe takes"),
            (
                &["unsubscribe", "Orchard", "--decisions", "all"],
                "unsubscribe takes --host",
            ),
        ] {
            let e = parse(&args(words)).unwrap_err();
            assert!(e.contains(why), "{words:?}: {e}");
        }
    }

    #[test]
    fn open_takes_options_a_recommendation_and_a_body() {
        assert_eq!(
            call(&[
                "open",
                "Merge",
                "the branch?",
                "--option",
                "merge|it merges now",
                "--option",
                "wait",
                "--recommend",
                "merge",
                "--body",
                "CI is green",
            ]),
            ItemCall::Open {
                parent: None,
                title: "Merge the branch?".into(),
                body: "CI is green".into(),
                options: vec![
                    ItemOptionView {
                        word: "merge".into(),
                        consequence: "it merges now".into(),
                        recommended: true,
                    },
                    ItemOptionView {
                        word: "wait".into(),
                        consequence: String::new(),
                        recommended: false,
                    },
                ],
                todo: false,
                links: vec![],
                detail: String::new(),
            }
        );
    }

    #[test]
    fn sub_names_its_parent_first() {
        let ItemCall::Open { parent, title, .. } = call(&["sub", "d97", "Rotate", "--todo"]) else {
            panic!("not an open");
        };
        assert_eq!(parent.as_deref(), Some("d97"));
        assert_eq!(title, "Rotate");
    }

    #[test]
    fn wait_needs_then_and_a_time_or_an_event() {
        assert_eq!(
            call(&[
                "wait",
                "D97",
                "--due",
                "2026-12-04T10:00:00Z",
                "--then",
                "deploy",
                "--authorized",
            ]),
            ItemCall::Wait {
                key: "D97".into(),
                due: Some("2026-12-04T10:00:00Z".into()),
                event: None,
                next: "deploy".into(),
                authorized: true,
                note: None,
                ticket: None,
                host: None,
                what: None,
            }
        );
        assert!(parse(&args(&["wait", "D97", "--due", "x"])).is_err());
        assert!(parse(&args(&["wait", "D97", "--then", "deploy"])).is_err());
    }

    #[test]
    fn wait_on_a_ticket_takes_what_and_a_host() {
        assert_eq!(
            call(&[
                "wait",
                "D5",
                "--on-ticket",
                "8a0dd2c1",
                "--for",
                "stage",
                "--host",
                "local",
                "--then",
                "review it",
            ]),
            ItemCall::Wait {
                key: "D5".into(),
                due: None,
                event: None,
                next: "review it".into(),
                authorized: false,
                note: None,
                ticket: Some("8a0dd2c1".into()),
                host: Some("local".into()),
                what: Some("stage".into()),
            }
        );
        // A ticket alone is enough to wait on.
        let ItemCall::Wait { ticket, what, .. } =
            call(&["wait", "D5", "--on-ticket", "8a0dd2c1", "--then", "x"])
        else {
            panic!("not a wait");
        };
        assert_eq!(ticket.as_deref(), Some("8a0dd2c1"));
        assert_eq!(what, None);
        // --for and --host mean nothing without a ticket.
        for flag in ["--for", "--host"] {
            assert!(
                parse(&args(&[
                    "wait",
                    "D5",
                    "--due",
                    "2026-12-04T10:00:00Z",
                    flag,
                    "x",
                    "--then",
                    "y"
                ]))
                .is_err(),
                "{flag}"
            );
        }
        assert!(parse(&args(&["wait", "D5", "--on-ticket"])).is_err());
    }

    #[test]
    fn the_short_verbs_take_a_key() {
        assert_eq!(
            call(&["answer", "d97", "merge", "it"]),
            ItemCall::Answer {
                key: "d97".into(),
                words: "merge it".into()
            }
        );
        assert_eq!(
            call(&["done", "D97", "--note", "merged"]),
            ItemCall::Done {
                key: "D97".into(),
                note: Some("merged".into())
            }
        );
        assert!(parse(&args(&["drop"])).is_err());
        assert!(parse(&args(&["drop", "D1", "extra"])).is_err());
        assert!(parse(&args(&["note", "D1"])).is_err());
    }

    #[test]
    fn list_takes_one_filter() {
        assert_eq!(parse(&args(&["list"])), Ok(Parsed::List(None)));
        assert_eq!(
            parse(&args(&["list", "--due"])),
            Ok(Parsed::List(Some("due".into())))
        );
        assert_eq!(
            parse(&args(&["list", "--waits"])),
            Ok(Parsed::List(Some("waits".into())))
        );
        assert!(parse(&args(&["list", "--open", "--due"])).is_err());
    }

    #[test]
    fn unknown_verbs_and_flags_are_usage_errors() {
        assert!(parse(&[]).is_err());
        assert!(parse(&args(&["frob"])).is_err());
        assert!(parse(&args(&["open", "x", "--colour", "red"])).is_err());
        assert!(parse(&args(&["open", "x", "--recommend", "nope"])).is_err());
        assert!(parse(&args(&["open"])).is_err());
    }

    #[test]
    fn open_and_sub_and_amend_take_a_detail_file_and_nothing_else_does() {
        let parsed = parse(&args(&[
            "open",
            "Merge?",
            "--todo",
            "--detail-file",
            "/tmp/d.md",
        ]));
        let Ok(Parsed::Call(ItemCall::Open { .. }, Some(path))) = parsed else {
            panic!("{parsed:?}");
        };
        assert_eq!(path, PathBuf::from("/tmp/d.md"));
        assert!(matches!(
            parse(&args(&["sub", "D1", "x", "--todo", "--detail-file", "f"])),
            Ok(Parsed::Call(_, Some(_)))
        ));
        assert!(parse(&args(&["note", "D1", "x", "--detail-file", "f"])).is_err());
        assert!(parse(&args(&["done", "D1", "--detail-file", "f"])).is_err());
        assert!(parse(&args(&["open", "x", "--todo", "--title", "y"])).is_err());
    }

    #[test]
    fn recommend_is_refused_on_a_verb_that_would_drop_it() {
        for words in [
            &["answer", "D1", "merge"][..],
            &["wait", "D1", "--on", "ci", "--then", "deploy"],
            &["done", "D1"],
            &["drop", "D1"],
            &["note", "D1", "x"],
        ] {
            assert!(parse(&args(words)).is_ok(), "{words:?}");
            let marked = [words, &["--recommend", "wait"]].concat();
            assert!(parse(&args(&marked)).is_err(), "{marked:?}");
        }
    }

    #[test]
    fn amend_takes_any_of_its_fields_and_a_lone_recommend() {
        assert_eq!(
            parse(&args(&[
                "amend",
                "d97",
                "--title",
                "Merge now?",
                "--option",
                "merge|it merges",
                "--option",
                "wait",
                "--recommend",
                "wait",
            ])),
            Ok(Parsed::Call(
                ItemCall::Amend {
                    key: "d97".into(),
                    title: Some("Merge now?".into()),
                    body: None,
                    detail: None,
                    options: vec![
                        ItemOptionView {
                            word: "merge".into(),
                            consequence: "it merges".into(),
                            recommended: false,
                        },
                        ItemOptionView {
                            word: "wait".into(),
                            consequence: String::new(),
                            recommended: true,
                        },
                    ],
                    recommend: Some("wait".into()),
                },
                None
            ))
        );
        // The mark moves among options only the app knows.
        assert!(matches!(
            call(&["amend", "D97", "--recommend", "wait"]),
            ItemCall::Amend { recommend: Some(_), ref options, .. } if options.is_empty()
        ));
        assert!(matches!(
            parse(&args(&[
                "amend",
                "D97",
                "--body",
                "",
                "--detail-file",
                "e.md"
            ])),
            Ok(Parsed::Call(ItemCall::Amend { body: Some(_), .. }, Some(_)))
        ));
        assert!(
            parse(&args(&[
                "amend",
                "D97",
                "--option",
                "a",
                "--recommend",
                "b"
            ]))
            .is_err()
        );
        assert!(parse(&args(&["amend", "D97", "--todo"])).is_err());
        assert!(parse(&args(&["amend", "D97", "D98", "--title", "x"])).is_err());
        assert!(parse(&args(&["amend", "--title", "x"])).is_err());
        // `open` still needs its options for a recommendation.
        assert!(parse(&args(&["open", "x", "--todo", "--recommend", "a"])).is_err());
    }

    #[test]
    fn the_reads_parse_to_their_own_kind() {
        assert_eq!(
            parse(&args(&["show", "d97"])),
            Ok(Parsed::Read(ItemRead::Show { key: "d97".into() }))
        );
        assert!(parse(&args(&["show"])).is_err());
        assert!(parse(&args(&["show", "D1", "D2"])).is_err());
        assert_eq!(
            parse(&args(&[
                "list",
                "--closed",
                "--since",
                "2026-12-01",
                "--search",
                "merge"
            ])),
            Ok(Parsed::Read(ItemRead::List {
                closed: true,
                since: Some("2026-12-01".into()),
                search: Some("merge".into()),
            }))
        );
        assert_eq!(
            parse(&args(&["list", "--search", "merge"])),
            Ok(Parsed::Read(ItemRead::List {
                closed: false,
                since: None,
                search: Some("merge".into()),
            }))
        );
        assert!(parse(&args(&["list", "--since", "2026-12-01"])).is_err());
        assert!(parse(&args(&["list", "--closed", "--open"])).is_err());
        assert_eq!(
            parse(&args(&["export", "--json", "--since", "2026-12-01"])),
            Ok(Parsed::Read(ItemRead::Export {
                since: Some("2026-12-01".into()),
                json: true,
            }))
        );
        assert!(parse(&args(&["export", "--csv"])).is_err());
        assert!(parse(&args(&["export", "--since"])).is_err());
    }

    #[test]
    fn a_detail_file_is_read_whole_and_a_bad_one_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("d.md");
        std::fs::write(&file, "## Why\n\nbecause\n").unwrap();
        let text = read_detail(&file).expect("read");
        assert_eq!(text, "## Why\n\nbecause\n");
        assert!(matches!(
            with_detail(call(&["amend", "D1", "--title", "t"]), text.clone()),
            ItemCall::Amend { detail: Some(d), .. } if d == text
        ));
        assert!(matches!(
            with_detail(call(&["open", "t", "--todo"]), text.clone()),
            ItemCall::Open { detail, .. } if detail == text
        ));
        assert!(read_detail(&dir.path().join("missing.md")).is_err());
        let binary = dir.path().join("b.bin");
        std::fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read_detail(&binary).unwrap_err().contains("not UTF-8"));
        let big = dir.path().join("big.md");
        std::fs::write(&big, vec![b'a'; 1024 * 1024 + 1]).unwrap();
        assert!(read_detail(&big).is_err());
    }

    #[test]
    fn a_bare_key_to_an_open_that_sent_a_detail_says_it_was_not_stored() {
        let told = checked(true, "D97".into());
        assert!(told.starts_with("D97\ndetail NOT stored:"), "{told}");
        assert!(told.contains("do not open it again"), "{told}");
        assert!(told.contains("amend D97 --detail-file"), "{told}");
        let stored = "D97\ndetail stored: 12 characters".to_owned();
        assert_eq!(checked(true, stored.clone()), stored);
        assert_eq!(checked(false, "D97".into()), "D97");
    }
}
