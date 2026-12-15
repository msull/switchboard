Question: Which ways of redrawing the web page's turn list keep a code block's or table's sideways scroll position in Chromium and WebKit?
Answer: Only leaving the unchanged turn's node in place, or copying `scrollLeft` onto the new node after appending it; new nodes, and re-appending the same node after `replaceChildren`, both reset it to 0.

# Sideways scroll across a redraw

Run: `sh run.sh` (Node 26, Playwright 1.65.1, headless, macOS 27.2). Two
boxes per turn (a `pre` and a table in an `overflow-x: auto` wrapper) are
scrolled to 120, the list is redrawn, and `scrollLeft` is read at once and
two frames later.

Output, abridged (every row read 120/120 before the redraw), the same on Chromium 159.0.8154.6 and WebKit 27.2:

```
A new nodes (what drawTurns does)                       after 0/0
B replaceChildren() then append the same nodes          after 0/0
C as B, layout forced while detached                    after 0/0
D replaceChildren(same nodes)                           after 0/0
E unchanged node left in place, later one replaced      after 120/120
F unchanged node left in place, earlier one inserted    after 120/120
G new nodes, scrollLeft copied over after append        after 120/120
typeof Element.prototype.moveBefore: chromium function, webkit undefined
```

## Recommendation

Reconcile `#turn-list` instead of calling `replaceChildren`: never detach
a turn whose content is unchanged, update its relative time in place, and
for a turn that did change, copy each box's `scrollLeft` to its
replacement. Do not rely on `moveBefore`.

Not measured: iOS or Android touch scrolling, a redraw during a momentum
scroll, Firefox.
