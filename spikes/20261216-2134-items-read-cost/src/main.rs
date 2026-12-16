use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use switchboard::content::redact;
use switchboard::core::items::{
    HistoryEntry, HistoryKind, Item, ItemState, ItemStore, item_view,
};

const CAP: usize = 1 << 20;
const BUDGET: usize = CAP / 4 * 3;

fn store(n: usize, open: usize) -> ItemStore {
    let now = SystemTime::now();
    let items = (0..n)
        .map(|i| Item {
            key: format!("D{i}"),
            parent: None,
            next_child: 1,
            state: if i < open { ItemState::NeedsAnswer } else { ItemState::Done },
            title: "a title of ordinary length for an item".into(),
            body: "body words ".repeat(90),
            options: vec![],
            waits_on: None,
            answer: None,
            history: (0..10)
                .map(|_| HistoryEntry { at: now, kind: HistoryKind::Note, text: "history words ".repeat(30) })
                .collect(),
            links: vec![],
            opened_at: now,
            closed_at: (i >= open).then_some(now),
            detail: "detail words\n".repeat(1200),
            detail_left_out: 0,
            seen_history: 0,
        })
        .collect();
    ItemStore { items, ..ItemStore::default() }
}

fn mask(v: &mut Value, s: &[(String, String)]) {
    match v {
        Value::String(t) => *t = redact(t, s),
        Value::Array(a) => a.iter_mut().for_each(|v| mask(v, s)),
        Value::Object(o) => o.values_mut().for_each(|v| mask(v, s)),
        _ => {}
    }
}

fn time<T>(mut f: impl FnMut() -> T) -> (T, Duration) {
    let mut times = Vec::new();
    let mut out = None;
    for _ in 0..15 {
        let t = Instant::now();
        let v = f();
        times.push(t.elapsed());
        out = Some(v);
    }
    times.sort();
    (out.unwrap(), times[7])
}

fn ms(d: Duration) -> String {
    format!("{:.2} ms", d.as_secs_f64() * 1e3)
}

fn run(label: &str, store: &ItemStore) {
    let now = SystemTime::now();
    let views = || store.items.iter().map(|i| item_view(i, now)).collect::<Vec<_>>();
    let (v, t_views) = time(views);
    let (value, t_value) = time(|| json!({"agent": "a", "version": 1, "items": &v}));
    let (bytes, t_ser) = time(|| value.to_string().len());
    // What a fit has to do first: size every item.
    let (_, t_size) = time(|| v.iter().map(|i| serde_json::to_vec(i).unwrap().len()).sum::<usize>());
    let (_, t_hash) = time(|| {
        let mut h = DefaultHasher::new();
        value.to_string().hash(&mut h);
        h.finish()
    });
    // Ten secrets that do not occur: the usual case.
    let secrets: Vec<_> = (0..10).map(|i| (format!("KEY_{i}"), format!("zq{i}-9f8e7d6c5b4a39281706"))).collect();
    let (_, t_mask) = time(|| {
        let mut b = value.clone();
        mask(&mut b, &secrets);
        b
    });
    println!("{label}: items {} body {bytes} B", store.items.len());
    println!("  today's frame: item_views {} + json! {}", ms(t_views), ms(t_value));
    println!("  fit's sizing pass {}; one serialize of the body {}", ms(t_size), ms(t_ser));
    println!("  worker: serialize+hash {}; clone+mask, 10 secrets {}", ms(t_hash), ms(t_mask));
}

fn main() {
    if let Some(path) = std::env::args().nth(1) {
        let text = std::fs::read_to_string(path).unwrap();
        run("real store", &serde_json::from_str(&text).unwrap());
    }
    run("small", &store(10, 3));
    run("just past 1 MiB", &store(50, 5));
    run("3 MiB", &store(150, 10));
    run("10 MiB", &store(500, 20));

    // Masking lengthens: a short value under a long name.
    let body = json!({"t": "1".repeat(1000)});
    let mut masked = body.clone();
    mask(&mut masked, &[("A_LONG_SECRET_VARIABLE_NAME".into(), "1".into())]);
    println!("mask growth: {} B -> {} B (budget {BUDGET}, cap {CAP})", body.to_string().len(), masked.to_string().len());
    // Two secrets compound: the shorter matches inside the longer's placeholder.
    let two = redact("abcdefgh", &[("LONG_NAME_XX".into(), "abcdefgh".into()), ("B".repeat(40), "X".into())]);
    println!("compound: 8 B -> {} B", two.len());
    // Masking after a cut misses a value the cut split.
    let s = [("TOKEN".to_owned(), "s3cr3t-value".to_owned())];
    println!("cut then mask: {:?}; mask then cut: {:?}", redact(&"x s3cr3t-value"[..10], &s), redact("x s3cr3t-value", &s));
}
