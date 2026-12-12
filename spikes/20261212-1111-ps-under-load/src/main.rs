//! Spawns `sleep` as its own group leader, reads it with `ps` at once, and
//! counts every read that is not what the spawn asked for.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn main() {
    let secs: u64 = std::env::args().nth(1).map_or(60, |a| a.parse().unwrap());
    let threads: usize = std::env::args().nth(2).map_or(4, |a| a.parse().unwrap());
    let end = Instant::now() + Duration::from_secs(secs);
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                let (mut n, mut bad, mut slowest) = (0u64, 0u64, Duration::ZERO);
                while Instant::now() < end {
                    let mut child = match Command::new("sleep").arg("30").process_group(0).spawn() {
                        Ok(c) => c,
                        Err(e) => {
                            println!("spawn sleep: {e:?}");
                            bad += 1;
                            continue;
                        }
                    };
                    let pid = child.id();
                    for field in ["pgid", "lstart"] {
                        let start = Instant::now();
                        let out = Command::new("ps")
                            .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
                            .stdin(Stdio::null())
                            .output();
                        slowest = slowest.max(start.elapsed());
                        n += 1;
                        let ok = out.as_ref().is_ok_and(|o| {
                            let text = String::from_utf8_lossy(&o.stdout);
                            o.status.success()
                                && if field == "pgid" {
                                    text.trim() == pid.to_string()
                                } else {
                                    !text.trim().is_empty()
                                }
                        });
                        if !ok {
                            bad += 1;
                            println!("pid={pid} field={field} out={out:?}");
                        }
                    }
                    child.kill().unwrap();
                    child.wait().unwrap();
                }
                (n, bad, slowest)
            })
        })
        .collect();
    let (mut n, mut bad, mut slowest) = (0, 0, Duration::ZERO);
    for h in handles {
        let (a, b, c) = h.join().unwrap();
        n += a;
        bad += b;
        slowest = slowest.max(c);
    }
    println!("reads={n} bad={bad} slowest={slowest:?}");
}
