Question: What does a frame cost when an items-card-like scroll area draws 16,000-character markdown details through `egui_commonmark`, closed and open?
Answer: With 60 rows, 0.10 ms with all folds closed, 0.63 ms with one open, 2.4 ms with four open and 50 ms with all sixty open; cloning 500 such details costs 0.15 ms.

# Frame cost of open item details

Headless `egui::Context`, 420 by 800, one pass of `run_ui` plus
`tessellate` (no GPU upload or paint). egui 0.37.0, egui_commonmark
0.26.0, release build, Apple M5 Pro, macOS 27.2. A "closed" row is two
labels; an open one adds the viewer over generated headings, prose, a
list, a link and a fenced `sh` block.

## Command

```sh
./run.sh
```

## Output

```
rows=60 open=0: first 3.61 ms, then median 0.097 ms, p95 0.107 ms
rows=60 open=1: first 9.04 ms, then median 0.629 ms, p95 1.011 ms
rows=60 open=4: first 8.75 ms, then median 2.352 ms, p95 2.438 ms
rows=60 open=60: first 101.97 ms, then median 50.498 ms, p95 54.773 ms
clone of 50 details: median 0.012 ms
clone of 500 details: median 0.146 ms
```

## Not measured

The app's `markdown::split` pass and table layout, history lines, the
GPU, a slower Mac, and rows scrolled partly into view.

## Recommendation

Draw a detail only while its fold is open and keep folds closed by
default: a few open details are cheap. Do not offer anything that opens
every detail at once. No virtualisation or parse cache is needed for
that shape.
