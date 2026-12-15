Question: With each items row in its own `egui::Frame`, does the own-words input keep focus when rows move, and do the card's contents fit at 332 pt and 200 pt?
Answer: Focus is kept with no `push_id`, and titles and option buttons wrap inside the card, but the unwrapped "amended since you last opened it" mark (193 pt) widens a narrow card past its list, and a card with only short content shrinks unless its width is set.

# Items row in a frame

A `egui_kittest` program on egui 0.37.0, outside the app. Rows mimic
`src/ui/items.rs`: a wrapped title line with the fold button, a body,
wrapped option buttons and a `TextEdit` whose id is
`ui.scope_id().with(("items-own", key))`. It takes Switchboard's
`item_spacing`, `button_padding`, `interact_size` and text sizes, but
egui's default fonts, so the exact widths at which a line wraps differ a
little in the app.

## Run

```
./run.sh
```

## Output

See `out.txt`. The lines that decide:

```
focus, swapped: id unchanged=true, still focused=true
focus, row added above: id unchanged=true, still focused=true
focus, row removed above: id unchanged=true, still focused=true
window 320, set_min_width=false: list 304, card widths [304.0, 304.0], past the list by 0, gap between cards 8
window 172, set_min_width=false: list 156, card widths [156.0, 156.0], past the list by 0, gap between cards 8
    'merge D1 (recommended)': width 120, height 42
amended mark, window 188: mark 193 wide, card 211 in a list of 172
short row, set_min_width=false: card 48
short row, set_min_width=true: card 288
```

The window is 16 pt wider than the list (the root `Ui`'s margin). The gap
is `add_space(4.0)` plus an `item_spacing.y` of 4.

## Recommendation

Wrap each row in a `Frame`; no `push_id` is needed for focus. Set
`ui.set_min_width(ui.available_width())` inside it. Let the amended mark
wrap, or shorten it, when the card is narrower than the mark.
