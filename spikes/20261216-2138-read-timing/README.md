Question: How long does the session view's transcript read take on real long transcripts?
Answer: Under 0.12 s at worst for transcripts up to 157 MB (release build, warm page cache, loaded machine), and a few milliseconds at the 99th percentile.

# Transcript read timing

Times `ClaudeTranscripts::read` (file read and parse, what the read
thread of `refresh_conversation` runs), seven times each, on
transcripts picked by size rank from `~/.claude/projects`. Prints sizes
and times only.

```sh
./run.sh <repo root> <work dir>
```

```
load averages: 8.38 6.09 5.76
2087 transcripts
  rank        bytes  turns    median     worst
   p50       611206      1   554.6µs     1.3ms
   p90      1425765      1     2.1ms     3.0ms
   p99      4547832      1     1.7ms     2.7ms
  top5     62269879    107    81.4ms    95.5ms
  top3     99152767    155   103.7ms   114.3ms
   max    156826618    136   101.7ms   112.1ms
```

Not measured: a cold page cache.

## Recommendation

A delay of about one second before "Updating…" shows is roughly nine
times the worst read measured.
