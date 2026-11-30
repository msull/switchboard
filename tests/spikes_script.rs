//! `scripts/spikes.sh`, which lists every spike from the first two
//! lines of its README. Each test copies the script into a temp
//! directory beside a scratch `spikes/`, so the real tree is never read.

use std::fs;
use std::path::Path;
use std::process::Command;

const NUMBERED: &str =
    "no Question:/Answer: lines at the top of README.md (see the table in spikes/README.md)";
const PLAIN: &str = "no Question:/Answer: lines at the top of README.md";

/// Writes each `(dir, readme)` under `spikes/` (`None` for a directory
/// with no README), runs the script, and returns its stdout after
/// asserting it exited 0.
fn list(root: &Path, spikes: &[(&str, Option<&str>)]) -> String {
    let scripts = root.join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/spikes.sh");
    fs::copy(source, scripts.join("spikes.sh")).unwrap();
    let dir = root.join("spikes");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("README.md"), "Question: not a spike\nAnswer: no\n").unwrap();
    for (name, readme) in spikes {
        let spike = dir.join(name);
        fs::create_dir_all(&spike).unwrap();
        if let Some(text) = readme {
            fs::write(spike.join("README.md"), text).unwrap();
        }
    }
    let out = Command::new("sh")
        .arg(scripts.join("spikes.sh"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "spikes.sh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn both_lines_print_their_values_with_numbered_spikes_first() {
    // A single glob would sort the dated directory between 20 and 21.
    let tmp = tempfile::tempdir().unwrap();
    let out = list(
        tmp.path(),
        &[
            (
                "21-y",
                Some("Question: Why y?\nAnswer: Because.\n# Title\n"),
            ),
            (
                "20261130-1200-z",
                Some("Question: Is z dated?\nAnswer: Yes.\n"),
            ),
            ("20-x", Some("Question: What is x?\nAnswer: An x.\n")),
        ],
    );
    assert_eq!(
        out,
        "20-x\tWhat is x?\tAn x.\n\
         21-y\tWhy y?\tBecause.\n\
         20261130-1200-z\tIs z dated?\tYes.\n"
    );
}

#[test]
fn a_spike_lacking_the_two_lines_is_still_listed() {
    // The README index is not a spike; only a numbered spike points at
    // the frozen table.
    let tmp = tempfile::tempdir().unwrap();
    let out = list(
        tmp.path(),
        &[
            ("05-half", Some("Question: Only this?\n\nMore.\n")),
            (
                "20261130-1300-low",
                Some("# Title\n\nQuestion: Too low?\nAnswer: Yes.\n"),
            ),
            ("20261130-1400-bare", None),
        ],
    );
    assert_eq!(
        out,
        format!(
            "05-half\t{NUMBERED}\n\
             20261130-1300-low\t{PLAIN}\n\
             20261130-1400-bare\t{PLAIN}\n"
        )
    );
}
