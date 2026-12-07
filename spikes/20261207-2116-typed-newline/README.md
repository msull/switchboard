Question: Can an answers line and a labelled message line reach interactive Claude Code as typed, unmarked text submitted once, instead of as a paste?
Answer: Yes: LF bytes sent with `send-keys -H`, then Enter after 150 ms, arrive as one unmarked prompt up to 4.2 KB, provided the text does not end in `\` or an open emoji popup, which one trailing space prevents.

# Spike 20261207-2116-typed-newline

Claude Code 2.1.337, `--model haiku`, tmux 3.8, macOS 27.2, 2026-12-07.

## Commands

`python3 -I run.py [case ...]` starts an interactive `claude` per case on a
private `switchboard-test-481-<pid>` server, in a throwaway directory under
`$HOME/code_repos`, and sends with the adapter's commands
(`src/adapters/tmux.rs`): `send-keys -H` in 512-byte chunks, or
`load-buffer -` plus `paste-buffer -p -r -d`; then 150 ms and `0d`. It
prints the screen at the Enter and the transcript's user records. All
panes had `bracket_paste_flag` 1.

## Results

Full output: `output.txt`, `output-endings.txt`, `output-guards.txt`.

| Case | Submitted | `<pasted_content>` | Input box at Enter |
| --- | --- | --- | --- |
| typed, 2 lines (LF) | once | no | both lines |
| typed, 6 lines with a blank line (3 runs) | once | no | all lines |
| typed, 2 blank lines before the label | once | no | one blank line fewer on screen; transcript whole |
| typed, 1271 chars | once | no | all text |
| typed, 4206 chars, 21 lines | once | no | all text |
| typed, `\` then CR as the break | once | no | both lines |
| paste, 2 lines | once | no | text |
| paste, 3 lines | once | no | text |
| paste, 5 lines | once | yes | `[Pasted text #1 +4 lines]` |
| paste, 4206 chars | once | yes | `[Pasted text #1 +20 lines]` |
| typed or paste, ends `\` | **no** | | text stays in the box |
| typed or paste, ends `:smil` | **no** (popup takes Enter) | | popup open |
| typed, ends `\ ` or `:smil ` | once | no | space trimmed from the record |
| typed, `\` or `:smil` at an inner line's end | once | no | unchanged |
| typed, `:smile:` mid text | once | no | not converted |
| typed, ends `@not` or `/comp` (popup open) | once, unchanged | no | |
| typed, line that is `/compact` after the first | once, as text | no | |
| typed, TAB between `a` and `b` | once, TAB lost (`ab`) | no | |

`sent text found whole: False` in the output is always the trimmed trailing
space or the lost TAB.

## Recommendation

Type the board's multi-line send: LF for each break, through `write`
(`send_line` pastes on any LF, so this needs its own path). Before typing,
turn CRLF and CR into LF, remove ESC and other control characters, turn TAB
into a space, and append one space to the text before Enter.

## Not measured

Claude Code older than 2.1.337 (spike 15 and `docs/design.md` "Multi-line
sends paste" report a typed blank line submitting, 2026-10-07); a send while
a turn runs; text over 4.2 KB; vim editor mode; Codex.
