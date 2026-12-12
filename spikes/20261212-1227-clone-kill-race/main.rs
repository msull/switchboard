//! `ensure_clone`'s stopped branch, alone: spawn the wrapped clone in its own
//! group, STOP it, wait for state T, KILL, reap the wrapper, remove the job.
//! usage: race <iterations> <workers> <now|wait|running|running-wait> <max stop delay ms>
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WRAPPER: &str = r#""$@"; s=$?; printf %s "$s" > "$0.tmp" && mv "$0.tmp" "$0""#;

fn ps(pgid: u32) -> Vec<String> {
    let out = Command::new("ps").args(["-A", "-o", "pgid=,pid=,state=,command="]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.split_whitespace().next().and_then(|g| g.parse().ok()) == Some(pgid))
        .map(str::to_owned)
        .collect()
}
fn kill(sig: &str, pgid: u32) -> bool {
    Command::new("kill").args([sig, "--", &format!("-{pgid}")]).stderr(Stdio::null()).status().unwrap().success()
}
fn tree(p: &Path, out: &mut Vec<String>) {
    for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
        out.push(e.path().display().to_string());
        tree(&e.path(), out);
    }
}

#[derive(Default)]
struct Tally { runs: u32, failed: u32, alive_after_reap: u32, unstopped: u32, retry_failed: u32, stop_lost: u32, waits_us: Vec<u128> }

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (iters, workers): (u32, u32) = (a[1].parse().unwrap(), a[2].parse().unwrap());
    let wait = a[3].ends_with("wait");
    let running = a[3].starts_with("running");
    let max_delay: u64 = a[4].parse().unwrap();
    let root = std::env::temp_dir().join(format!("race-{}", std::process::id()));
    let origin = root.join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    let git = |args: &[&str]| assert!(Command::new("git").args(["-c", "user.name=s", "-c", "user.email=s@example.invalid"]).args(args).current_dir(&origin).status().unwrap().success());
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(origin.join("f"), "x").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "root"]);
    let script = root.join("upload-pack.sh");
    std::fs::write(&script, format!("#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n", root.join("gate").display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tally = Arc::new(Mutex::new(Tally::default()));
    let handles: Vec<_> = (0..workers).map(|w| {
        let (root, origin, script, tally): (PathBuf, PathBuf, PathBuf, _) = (root.clone(), origin.clone(), script.clone(), tally.clone());
        std::thread::spawn(move || for i in 0..iters {
            let job = root.join(format!("job-{w}-{i}"));
            std::fs::create_dir(&job).unwrap();
            let err = std::fs::File::create(job.join("stderr")).unwrap();
            let mut child = Command::new("sh").arg("-c").arg(WRAPPER).arg(job.join("exit"))
                .args(["git", "-c", "core.hooksPath=/nonexistent/x", "clone", "--quiet", "-u"])
                .arg(&script).arg(format!("file://{}", origin.display())).arg(job.join("repo"))
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(err).process_group(0).spawn().unwrap();
            let pgid = child.id();
            // Spread the STOP over git's start-up (a cheap counter, no RNG crate).
            if max_delay > 0 {
                std::thread::sleep(Duration::from_millis((u64::from(i) * 7 + u64::from(w) * 13) % max_delay));
            }
            // `running` is `start_clone`'s failure branch: no STOP before the KILL.
            let mut polls = 0u32;
            if !running {
            kill("-STOP", pgid);
            // A STOP sent while the group is still starting is sometimes lost
            // (seen here); it is sent again, and the iteration counted.
            while !ps(pgid).iter().any(|l| l.split_whitespace().nth(2).unwrap().starts_with('T')) {
                std::thread::sleep(Duration::from_millis(20));
                polls += 1;
                if polls % 50 == 0 {
                    kill("-STOP", pgid);
                }
            }
            }
            // Only a count of members STOP missed; it is the product's second `ps`.
            let before = ps(pgid);
            let unstopped = before.iter().any(|l| !l.split_whitespace().nth(2).unwrap().starts_with('T'));
            kill("-KILL", pgid);
            child.wait().unwrap();
            let mut waited = 0;
            if wait {
                let t = Instant::now();
                while kill("-0", pgid) {
                    assert!(t.elapsed() < Duration::from_secs(10), "group never gone");
                    std::thread::sleep(Duration::from_millis(2));
                }
                waited = t.elapsed().as_micros();
            }
            let removed = std::fs::remove_dir_all(&job);
            let mut t = tally.lock().unwrap();
            t.runs += 1;
            t.stop_lost += u32::from(polls >= 50);
            t.unstopped += u32::from(unstopped);
            t.waits_us.push(waited);
            if let Err(e) = removed {
                t.failed += 1;
                let alive = kill("-0", pgid);
                t.alive_after_reap += u32::from(alive);
                let mut left = Vec::new();
                tree(&job, &mut left);
                println!("FAIL w{w} i{i}: {e:?}\n  before KILL: {before:?}\n  group alive after failure: {alive} {:?}\n  left: {left:?}", ps(pgid));
                drop(t);
                while kill("-0", pgid) { std::thread::sleep(Duration::from_millis(2)); }
                if std::fs::remove_dir_all(&job).is_err() { tally.lock().unwrap().retry_failed += 1; }
            }
        })
    }).collect();
    for h in handles { h.join().unwrap(); }
    let mut t = tally.lock().unwrap();
    t.waits_us.sort_unstable();
    println!("runs={} remove_failed={} group_alive_at_failure={} member_not_T_before_kill={} retry_after_gone_failed={} stop_lost={} wait_us_median={} wait_us_max={}",
        t.runs, t.failed, t.alive_after_reap, t.unstopped, t.retry_failed, t.stop_lost, t.waits_us[t.waits_us.len() / 2], t.waits_us.last().unwrap());
    let _ = std::fs::remove_dir_all(&root);
}
