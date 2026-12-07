//! Times the real items adapter, secret masking and control socket on
//! items files that carry a long `detail`-sized text per item.
use std::sync::mpsc;
use std::time::{Duration, Instant};

use switchboard::adapters::control::ControlSocket;
use switchboard::adapters::items::ItemFiles;
use switchboard::content::redact;
use switchboard::core::items::ItemStore;
use switchboard::ports::items::StandingItems;
use switchboard_control::client::Client;
use switchboard_control::{Body, ItemCall, Reply, Request};

/// Markdown-like text of `n` bytes, with the newlines and quotes that
/// JSON has to escape.
fn page(n: usize) -> String {
    let unit = "## Step\n\n- run `cargo test` and read the \"summary\" line before merging.\n";
    let mut s = unit.repeat(n / unit.len() + 1);
    s.truncate(n);
    s
}

/// `items` items of 12 history lines each. The body stands in for the
/// new `detail` field, which does not exist yet.
fn store(items: usize, detail: usize) -> ItemStore {
    let at = serde_json::json!({"secs_since_epoch": 1_790_000_000u64, "nanos_since_epoch": 0});
    let history: Vec<_> = (0..12)
        .map(|_| serde_json::json!({"at": at, "kind": "note", "text": "x".repeat(120)}))
        .collect();
    let items: Vec<_> = (0..items)
        .map(|i| {
            serde_json::json!({"key": format!("D{i}"), "state": "needs_answer", "title": "t",
                "body": page(detail), "history": history, "opened_at": at})
        })
        .collect();
    serde_json::from_value(serde_json::json!({"schema_version": 1, "next": 99, "items": items}))
        .expect("store")
}

fn ms(mut v: Vec<Duration>) -> String {
    v.sort();
    format!(
        "median {:.1} max {:.1}",
        v[v.len() / 2].as_secs_f64() * 1e3,
        v[v.len() - 1].as_secs_f64() * 1e3
    )
}

fn timed(n: usize, mut f: impl FnMut()) -> String {
    ms((0..n)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .collect())
}

fn main() {
    let secrets: Vec<(String, String)> = (0..10)
        .map(|i| (format!("S{i}"), format!("sk-not-present-{i}-0123456789abcdef")))
        .collect();
    println!("== save, load, serialise, mask (ms, 30 runs)");
    for (items, detail) in [
        (60, 1_000),
        (60, 8_192),
        (60, 16_384),
        (60, 32_768),
        (60, 65_536),
        (200, 16_384),
        (500, 16_384),
        (160, 65_536),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let files = ItemFiles::new(dir.path());
        let s = store(items, detail);
        files.save("ops", &s).unwrap();
        let bytes = std::fs::metadata(dir.path().join("standing-items/ops.json"))
            .unwrap()
            .len();
        let save = timed(30, || files.save("ops", &s).unwrap());
        let load = timed(30, || drop(files.load("ops").unwrap()));
        let ser = timed(30, || drop(serde_json::to_string(&s).unwrap()));
        let mask = timed(30, || {
            for item in &s.items {
                std::hint::black_box(redact(&item.body, &secrets));
            }
        });
        println!(
            "items={items} detail={detail} file={} KB | save {save} | load {load} | json {ser} | mask10 {mask}",
            bytes / 1024
        );
    }

    println!("== one session.item line over control.sock");
    let dir = tempfile::Builder::new().prefix("ids").tempdir_in("/tmp").unwrap();
    let mut socket = ControlSocket::bind(dir.path(), || {}).unwrap();
    let path = socket.path().to_owned();
    let (done_tx, done) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        while done.try_recv().is_err() {
            for incoming in socket.poll() {
                let text = match incoming.request.body {
                    Body::SessionItem {
                        call: ItemCall::Open { body, .. },
                        ..
                    } => format!("{} {}", body.len(), body == page(body.len())),
                    _ => "other".into(),
                };
                incoming.reply.send(Reply::Text { text }).unwrap();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    for n in [16_384, 65_536, 262_144, 1_048_576, 4_194_304] {
        let mut client = Client::connect(&path).unwrap();
        let request = Request::new(
            "op",
            Body::SessionItem {
                session: "s".into(),
                token: "t".into(),
                call: ItemCall::Open {
                    parent: None,
                    title: "t".into(),
                    body: page(n),
                    options: vec![],
                    todo: true,
                    links: vec![],
                    detail: String::new(),
                },
            },
        );
        let t = Instant::now();
        let reply = client.call(&request).unwrap();
        println!("sent {n} bytes: reply {reply:?} in {:?}", t.elapsed());
    }
    done_tx.send(()).unwrap();
    server.join().unwrap();
}
