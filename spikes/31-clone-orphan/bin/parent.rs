// The runner's shape: a pane's own process that waits on `git clone` with
// `Command::output()`. `group` puts the child in a process group of its own.
use std::os::unix::process::CommandExt as _;
use std::process::Command;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut cmd = Command::new(&a[2]);
    cmd.args(&a[3..]);
    if a[1] == "group" {
        cmd.process_group(0);
    }
    let out = cmd.output().expect("spawn");
    println!("child {}: {}", out.status, String::from_utf8_lossy(&out.stderr));
    std::thread::sleep(std::time::Duration::from_secs(60));
}
