Question: How wide is the session header's shown set of buttons compared with the width a 1512 pt window gives it, and can egui 0.37 measure buttons exactly in the same frame?
Answer: A plain or Codex agent, command, service and shell header need 683 to 1114 pt and fit the 1264 pt page, the longest standing set needs 1360 pt and does not, and an invisible sizing-pass child measures buttons exactly without moving the parent or adding accessibility nodes.

# Header row widths

## Commands

```sh
./run.sh <repo root> <empty work directory>
```

It copies the tree, appends `spike.rs` to the copy's `tests/ui.rs` and runs
`cargo test --locked --test ui spike_ -- --nocapture --test-threads=1`.
Run on macOS at bd15c6f (egui 0.37.0, the app's theme and fonts).

## Output

The full run is in `output.txt`. Header widths the columns report (default rail):

| Window | Session page | Carousel card |
| --- | --- | --- |
| 1512 | 1264 | 1256 |
| 1728 | 1480 | 1472 |

Session page, one row, name floored at 120 pt:

| Session | Right group | Needed |
| --- | --- | --- |
| standing Claude, Undo and Review plan, prompt box | 1079 | 1360 |
| Claude, prompt box | 834 | 1114 |
| Claude, plain message box | 755 | 1035 |
| Codex, not running | 680 | 985 |
| command, not running | 378 | 683 |
| service, not running | 382 | 687 |
| shell, not running | 479 | 784 |

Right group is from the first action to the right pane toggle. Needed adds
the left pane toggle, Rename, dot, state text, 120 pt of name and one 10 pt
gap. No ticket chip or standing chip was shown, and the state text was
"starting" or "not running".

Same-frame probe: four buttons measured 48.75, 48.75, 50.75 (`secondary`,
its stroke adds 2) and 48.75 (disabled), the same drawn for real. `Alpha`
is 36.75 pt in the Body style the buttons draw with and 34.78 pt in the
Button style.

## Recommendation

Measure by laying the real buttons out in an invisible sizing-pass child,
not by summing text widths. The probe used plain buttons, not the header
functions with their popups.
