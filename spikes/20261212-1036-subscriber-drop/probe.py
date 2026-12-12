# Patches a throwaway copy of the tree so the overflow test reports, instead of
# asserting, which subscriber was dropped and how the slow one's stream ended.
import pathlib, sys
root = pathlib.Path(sys.argv[1])

def sub(path, old, new):
    p = root / path
    s = p.read_text()
    assert s.count(old) == 1, (path, old)
    p.write_text(s.replace(old, new))

sub("src/app.rs", 'log::warn!("remote: a subscriber fell behind and is dropped");',
    'eprintln!("PROBE overflow id={}", s.id);')
# PROBE_FAST_DELAY_MS stands in for a starved writer thread of the second
# subscriber (id 2, the test's fast one).
sub("src/adapters/remote.rs", "                send_text(&mut ws, text)?;\n",
    '                if id == 2 {\n                    let ms = std::env::var("PROBE_FAST_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);\n                    std::thread::sleep(Duration::from_millis(ms));\n                }\n'
    '                send_text(&mut ws, text).inspect_err(|e| eprintln!("PROBE event-arm id={id} {e}"))?;\n')
sub("src/adapters/remote.rs", '                    let _ = send_text(&mut ws, "{\\"type\\":\\"resync_required\\"}".into());\n',
    '                    let r = send_text(&mut ws, "{\\"type\\":\\"resync_required\\"}".into());\n                    eprintln!("PROBE resync id={id} {r:?}");\n')
sub("src/adapters/remote.rs", "            Err(e) => return Err(io::Error::other(e.to_string())),\n        }\n    }\n}\n\ntype Socket",
    '            Err(e) => {\n                eprintln!("PROBE read-arm id={id} {e}");\n                return Err(io::Error::other(e.to_string()));\n            }\n        }\n    }\n}\n\ntype Socket')

t = root / "tests/remote.rs"
s = t.read_text()
start = s.index('    assert_eq!(port.app.subscriber_count(), 1, "the slow one is dropped");')
end = s.index("/// Revoke in the dialog closes", start)
body = r'''    let count = port.app.subscriber_count();
    let t0 = std::time::Instant::now();
    slow.paused
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let mut n = 0;
    let mut last = String::new();
    let how = loop {
        match next_frame(&mut port, &slow, 15) {
            Some(Ok(text)) => {
                n += 1;
                last = text;
            }
            Some(Err(e)) => break e,
            None => break "silent 15s / reader gone".to_owned(),
        }
    };
    let slow_resync = last.contains("resync_required");
    let slow_secs = t0.elapsed().as_secs_f32();
    let seen = events(&mut port, &fast);
    let fast_resync = seen.iter().any(|v| v["type"] == "resync_required");
    let rev = serde_json::from_str::<serde_json::Value>(&last).map_or(0, |v| v["revision"].as_u64().unwrap_or(0));
    eprintln!(
        "PROBE last_revision={rev}");
    eprintln!(
        "PROBE result rounds={rounds} count_after_loop={count} slow_frames={n} slow_resync={slow_resync} slow_end={how:?} slow_secs={slow_secs:.1} fast_frames={} fast_resync={fast_resync} count_end={}",
        seen.len(),
        port.app.subscriber_count()
    );
}

'''
t.write_text(s[:start] + body + s[end:])
