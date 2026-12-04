//! A standing agent's items: what waits on the owner, or on a time or an
//! event, kept by Switchboard under a key the owner answers by
//! (`d97 merge`). The agent runs this in its own pane; Switchboard keeps
//! the file outside the agent's directory and shows the items on a
//! working-set card.
//!
//! Usage is `USAGE`. It prints only what the agent needs: the key of an
//! item it opened, a one-line refusal, or the list. Run it as a plain
//! command: the allow rule a standing launch carries covers nothing
//! chained to it.
//!
//! Environment: `SWITCHBOARD_RECORD_ID` and `SWITCHBOARD_RECORD_TOKEN`
//! (put in every pane by Switchboard) and `SWITCHBOARD_DATA_DIR`
//! (defaults to the app's Application Support dir). The token is what
//! limits an agent to its own items.
//!
//! std and `switchboard_control` only, like `switchboard-ask`.

use std::process::ExitCode;

use switchboard_control::{
    Body, Client, ItemCall, ItemOptionView, Reply, Request, SOCKET_FILE, credentials, data_dir,
    op_id,
};

/// `sysexits.h`'s `EX_USAGE`.
const USAGE_EXIT: u8 = 64;

const USAGE: &str = "usage:
  switchboard-item open \"<title>\" [--option \"<word>|<what it does>\" ...] [--recommend <word>] [--todo] [--body <text>] [--link <url> ...]
  switchboard-item sub <key> \"<title>\" [same flags]
  switchboard-item answer <key> \"<the owner's words>\"
  switchboard-item wait <key> [--due <RFC 3339 time>] [--on \"<event>\"] --then \"<next step>\" [--authorized] [--note <text>]
  switchboard-item done <key> [--note <text>]
  switchboard-item drop <key> [--note <text>]
  switchboard-item note <key> \"<text>\"
  switchboard-item list [--open|--due]
An option's <word> is one word, with no spaces or commas.";

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Call(ItemCall),
    List(Option<String>),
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
    let (session, token) = credentials().map_err(Stop::Usage)?;
    let body = match parsed {
        Parsed::Call(call) => Body::SessionItem {
            session,
            token,
            call,
        },
        Parsed::List(filter) => Body::SessionItems {
            session,
            token,
            filter,
        },
    };
    match call(body)? {
        Reply::Failed { reason } => Err(Stop::Failed(reason)),
        Reply::Text { text } => Ok(text),
        other => Err(Stop::Failed(format!("unexpected reply: {other:?}"))),
    }
}

/// The flags `open`, `sub` and `wait` take, gathered from anywhere
/// after the verb; the other words are the positional ones.
#[derive(Default)]
struct Flags {
    words: Vec<String>,
    options: Vec<ItemOptionView>,
    recommend: Option<String>,
    todo: bool,
    body: Option<String>,
    links: Vec<String>,
    due: Option<String>,
    on: Option<String>,
    then: Option<String>,
    authorized: bool,
    note: Option<String>,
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
            "--link" => f.links.push(value("--link")?),
            "--due" => f.due = Some(value("--due")?),
            "--on" => f.on = Some(value("--on")?),
            "--then" => f.then = Some(value("--then")?),
            "--authorized" => f.authorized = true,
            "--note" => f.note = Some(value("--note")?),
            flag if flag.starts_with("--") && flag != "--" => {
                return Err(format!("{flag} is not a flag of this command"));
            }
            _ => f.words.push(arg.clone()),
        }
    }
    if let Some(word) = &f.recommend {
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

fn open(parent: Option<String>, title: String, f: Flags) -> ItemCall {
    ItemCall::Open {
        parent,
        title,
        body: f.body.unwrap_or_default(),
        options: f.options,
        todo: f.todo,
        links: f.links,
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Err("no command".into());
    };
    // `list --due` reads better than `--due-only`; `--due` is `wait`'s
    // flag with a value, so it is told apart here.
    if verb == "list" {
        return match rest {
            [] => Ok(Parsed::List(None)),
            [flag] if flag == "--open" => Ok(Parsed::List(Some("open".into()))),
            [flag] if flag == "--due" => Ok(Parsed::List(Some("due".into()))),
            _ => Err("list takes --open or --due".into()),
        };
    }
    let f = flags(rest)?;
    let call = match verb.as_str() {
        "open" => {
            let title = f.words.join(" ");
            if title.trim().is_empty() {
                return Err("no title".into());
            }
            open(None, title, f)
        }
        "sub" => {
            let (parent, title) = key_and_text(&f.words, "title")?;
            open(Some(parent), title, f)
        }
        "answer" => {
            let (key, words) = key_and_text(&f.words, "answer")?;
            ItemCall::Answer { key, words }
        }
        "wait" => {
            let key = only_key(&f.words)?;
            let Some(next) = f.then else {
                return Err("wait needs --then".into());
            };
            if f.due.is_none() && f.on.is_none() {
                return Err("wait needs --due or --on".into());
            }
            ItemCall::Wait {
                key,
                due: f.due,
                event: f.on,
                next,
                authorized: f.authorized,
                note: f.note,
            }
        }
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
    Ok(Parsed::Call(call))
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
    use super::{ItemCall, ItemOptionView, Parsed, parse};

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn call(words: &[&str]) -> ItemCall {
        match parse(&args(words)) {
            Ok(Parsed::Call(call)) => call,
            other => panic!("{other:?}"),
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
            }
        );
        assert!(parse(&args(&["wait", "D97", "--due", "x"])).is_err());
        assert!(parse(&args(&["wait", "D97", "--then", "deploy"])).is_err());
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
}
