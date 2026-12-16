//! Times `ClaudeTranscripts::read`, the call the session view's read
//! thread makes, over the transcripts named by the largest-file ranks.
//! Prints sizes and times only, never a path or any content.
use std::time::Instant;
use switchboard::adapters::transcript::ClaudeTranscripts;
use switchboard::core::ResumeHandle;
use switchboard::ports::transcript::TranscriptReader;

fn main() {
    let home = std::env::var("HOME").expect("HOME");
    let mut files: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(format!("{home}/.claude/projects"))
        .expect("projects")
        .flatten()
        .filter_map(|d| std::fs::read_dir(d.path()).ok())
        .flat_map(|d| d.flatten())
        .filter(|f| f.path().extension().is_some_and(|e| e == "jsonl"))
        .filter_map(|f| Some((f.metadata().ok()?.len(), f.path())))
        .collect();
    files.sort();
    let n = files.len();
    println!("{n} transcripts");
    println!("{:>6} {:>12} {:>6} {:>9} {:>9}", "rank", "bytes", "turns", "median", "worst");
    let ranks = [("p50", 50), ("p90", 90), ("p99", 99)]
        .map(|(name, p)| (name, (n * p / 100).min(n - 1)));
    let top = [("top5", n - 5), ("top3", n - 3), ("max", n - 1)];
    for (name, i) in ranks.into_iter().chain(top) {
        let (bytes, path) = &files[i];
        let handle = ResumeHandle::ClaudeCode {
            session_id: uuid::Uuid::nil(),
            transcript: Some(path.clone()),
        };
        let mut times = Vec::new();
        let mut turns = 0;
        for _ in 0..7 {
            let t = Instant::now();
            let c = ClaudeTranscripts.read(&handle).expect("read");
            times.push(t.elapsed());
            turns = c.turns.len();
        }
        times.sort();
        println!("{name:>6} {bytes:>12} {turns:>6} {:>9.1?} {:>9.1?}", times[3], times[6]);
    }
}
