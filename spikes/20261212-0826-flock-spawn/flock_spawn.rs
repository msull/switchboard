//! Does a process spawn on another thread keep a dropped `flock` held?
use std::fs::{File, OpenOptions};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn open(path: &std::path::Path) -> File {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).unwrap()
}

fn run(name: &str, spawners: usize, unlock: bool, fork: bool) {
    let path = std::env::temp_dir().join(format!("flock-spawn-{}-{name}", std::process::id()));
    let stop = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = (0..spawners)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let mut cmd = Command::new("/usr/bin/true");
                    if fork {
                        // A `pre_exec` closure makes std use fork + exec.
                        unsafe { cmd.pre_exec(|| Ok(())) };
                    }
                    cmd.status().unwrap();
                }
            })
        })
        .collect();
    let rounds = 20_000;
    let mut busy = 0;
    for _ in 0..rounds {
        let first = open(&path);
        first.lock().unwrap();
        if unlock {
            first.unlock().unwrap();
        }
        drop(first);
        let second = open(&path);
        if second.try_lock().is_err() {
            busy += 1;
            second.lock().unwrap();
        }
        second.unlock().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    std::fs::remove_file(&path).unwrap();
    println!("{name:<28} spawners={spawners} unlock={unlock} busy={busy}/{rounds}");
}

fn main() {
    run("no-spawner", 0, false, false);
    run("posix_spawn-close-only", 4, false, false);
    run("posix_spawn-unlock-first", 4, true, false);
    run("fork-close-only", 4, false, true);
    run("fork-unlock-first", 4, true, true);
}
