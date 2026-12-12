Question: At which widths does a working-set card's action row overdraw in egui 0.37, and does wrapping the row fix it?
Answer: It overdraws at 10 units or less with "View" (8 or less without); `horizontal_wrapped` alone does not fix it, because the `right_to_left` "Terminal" child never wraps, and a row that does wrap grows downward out of the card.

# Card footer wrap

Headless `egui_kittest` measurements of the real app (fake adapters,
`theme::install`) on a scratch copy of the tree. No window, no screenshot.
Measured 2026-12-12 on egui 0.37.0, tree at f3bd3d4.

## Commands

```sh
./run.sh <repo root> <empty work dir>   # a few GB of build output in the work dir
```

Measured at f3bd3d4; `variants.py` matches that tree only, and `run.sh`
archives `HEAD`, so check that commit out to rerun.

`measure.rs` is appended to `tests/ui.rs`; `variants.py` rewrites the
footer per variant. The script touches `src/` after unpacking: `git archive`
stamps files with the commit time, so cargo otherwise reuses the previous
variant's build (a first run of this script was wrong for that reason).

- A: the tree as it is.
- B: `set_footer`'s row is `horizontal_wrapped`.
- C: B, and the row inside `actions` is `horizontal_wrapped` too.
- D: B, and `actions` has no row of its own (buttons go into the footer's).
- E: D, and "Terminal" is added plainly, with no `right_to_left` child.

## Output

All of it is in `output.txt`; x is from the card's left edge, y from the
top of "Open". Variant A, question set, rendered answer:

```
units=9  card_w=298  Dismiss question 98..204; View 210..261; Terminal 207..284
units=10 card_w=332  View 210..261; Terminal 241..318
units=11 card_w=366  View 210..261; Terminal 275..352
```

- A, no "View": "Terminal" is at 139..216 (7 units), 173..250 (8),
  207..284 (9); "Dismiss question" ends at 204.
- A, 7 and 8 units with "View": the card's frame and send line widen past
  the cell (frame 281 wide in a 230 cell).
- A, stopped rule-set card: View 203..254; Terminal 207..284 (scale 90),
  241..318 (scale 100).
- B and C at 9 units: unchanged from A, still overlapping.
- D at 8 and 9 units: "Terminal" still overlaps "View".
- E: no overlap; wrapped entries sit at y 31..58, under the first row.
- B at 7 units: clip ends 38 below "Open"'s top, the second row is at
  31..60, so most of it is cut off.
- Board card (`units=board`): the row is 190 pt wide in A. D and E turn
  it into a vertical stack (106), because `actions` is then laid out
  directly in the board card's `bottom_up` layout.

## Recommendation

Wrap the individual buttons, not the two rows as blocks; do not use a
`right_to_left` child in a row that may be too narrow; give the footer
height for more than one row (top-down inside a reserved band, or an
equivalent), since `bottom_up` plus wrapping grows off the card. Keep
`actions` in a row of its own for the board card.
