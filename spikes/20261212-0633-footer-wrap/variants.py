"""Rewrite the footer in a scratch copy of the tree: python3 -I variants.py <copy> <A|B|C|D|E>."""
import pathlib, sys

root, variant = pathlib.Path(sys.argv[1]), sys.argv[2]
ws, cards = root / "src/ui/working_set.rs", root / "src/ui/cards.rs"

def sub(path, old, new):
    text = path.read_text()
    assert text.count(old) == 1, (path, old, text.count(old))
    path.write_text(text.replace(old, new))

if variant in "BCDE":  # the footer's own row wraps
    sub(ws, "ui.horizontal(|ui| {\n            actions(cx, ui, record, running);",
            "ui.horizontal_wrapped(|ui| {\n            actions(cx, ui, record, running);")
head = "ui.horizontal(|ui| {\n        super::action_spacing(ui);\n        let id = record.id;"
if variant == "C":  # the nested row wraps too
    sub(cards, head, head.replace("ui.horizontal(", "ui.horizontal_wrapped("))
if variant in "DE":  # no nested row: the buttons go straight into the footer's
    sub(cards, head, "{\n        super::action_spacing(ui);\n        let id = record.id;")
    sub(cards, "dismiss_ask(cx, ui, record.id);\n    });\n}", "dismiss_ask(cx, ui, record.id);\n    }\n}")
if variant == "E":  # "Terminal" without the right_to_left child
    sub(ws, "ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {\n                    pane_peek(ui, cx.state.snapshots.get(&record.id));\n                });",
            "pane_peek(ui, cx.state.snapshots.get(&record.id));")
