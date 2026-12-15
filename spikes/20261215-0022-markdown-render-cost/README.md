Question: What does drawing an agent's answers as Markdown cost the web page, against today's plain `textContent`, in Chromium and WebKit?
Answer: A few milliseconds to tens of milliseconds for ordinary conversations (20 turns 3.8 ms Chromium, 7 ms WebKit; 100 turns 15 and 29 ms), and at worst 99 ms Chromium and 174 ms WebKit for 200 KB of pipe-less rows under a 64-column table header; no case needs more than the per-turn caching the page already does.

# Markdown render cost

Run: `sh run.sh` (Node 26, Playwright 1.65.1, headless, macOS 27.2). The
script loads the worktree's `web/app.js` into a page at phone width
(390 by 844) with `document` shadowed as undefined, so only the pure
half runs, adds `web/app.css`, and for each case builds one
`article.turn > div.answer` per answer in `#turn-list`, either with
`textContent` (today, class `answer plain`) or with `renderAnswer`,
then forces a layout. Each figure is the median of seven runs, in ms;
WebKit's `performance.now()` is coarsened to 1 ms.

The typical answer is about 2 KB: a heading, prose with inline marks
and a link, a nested list, an ordered list, a 12-line code block, a
6-row table and a quote.

Output:

```
== chromium 159.0.8154.6 (median of 7, ms, textContent -> Markdown)
20 turns                                 2.2 ->     3.8
100 turns                               10.6 ->    15.0
128 KiB answer                           8.3 ->    11.3
100 KB single line                       5.6 ->    18.3
200 KB pipe-less rows, 64 columns       19.3 ->    98.8
== webkit 27.2 (median of 7, ms, textContent -> Markdown)
20 turns                                 1.0 ->     7.0
100 turns                                3.0 ->    29.0
128 KiB answer                           2.0 ->    22.0
100 KB single line                       1.0 ->    24.0
200 KB pipe-less rows, 64 columns        7.0 ->   174.0
```

## Recommendation

Nothing beyond what the page does: an answer is parsed once when its
turn is first drawn and again only when its text changes, so a refresh
of an open conversation costs nothing for the turns that did not move.
The pipe-less table case is the hostile one (about 25,000 rows of
`tr > td`); it stays linear because short rows are not padded.

Not measured: a real phone or tablet, touch scrolling, a redraw during
a momentum scroll, Firefox.
