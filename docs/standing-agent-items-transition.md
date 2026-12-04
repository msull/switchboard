# Moving a standing agent to items

Temporary: this is for standing agents that were created before items
existed (0.18.0) and keep what waits on the owner as a list in their own
`handoff.md` or `notes.md`. Once every such agent has moved, delete this
file.

Items are described in `docs/design.md`, "Standing items (2026-12-04)".
In short: an agent records each thing that waits on the owner, on a time
or on an event with the `switchboard-item` helper; Switchboard stores it
outside the agent's directory and shows it on a working-set card, where
an option is a button.

## What the owner does, per agent

1. The app on that machine is 0.18.0 or later.
2. Replace any rule in the owner's part of the agent's instructions (the
   text below the marker line in its `CLAUDE.md`) that says to keep a
   "waiting on the owner" list in `handoff.md` with the block under
   "Text for the owner's part" below, edited to fit the agent.
3. Restart the agent from its card. A running agent learns the helper
   only at a Restart: that rewrites the base text above the marker with
   an Items section and adds the allow rule for the helper to the launch.
4. Add the agent's Items card from its working-set menu.
5. Give the new session the prompt under "First message after the
   Restart" below.

## Text for the owner's part

Paste below the marker and adjust the examples. It adds to the Items
section Switchboard writes above the marker; it does not repeat the
helper's commands.

```markdown
## What waits on me

- What waits on me is kept as items (the Items section above), not as a
  list in handoff.md or notes.md. A question I must answer is an item
  with option words. A thing only I can do is a to-do. Something that
  waits on a time or an event is an item put to wait, with what you do
  then. Put the key in what you say to me ("D12: merge 450?").
- Option words are the action itself and nothing vaguer: `merge`,
  `proceed`, `rerun`, `park`, `take`, `release`, `file`, `no`. Each
  option's text says exactly what you will do if I choose it.
- One item per decision. Never fold two of my words into one option: a
  merge and the release that follows it are two items.
- An item's title names the thing and the state it was asked at (a pull
  request and its head, a ticket and its stage), so a late answer can be
  checked against it.
- A tap on the board, or a typed line such as "d12 merge", is my word
  for that item and for nothing else. Carry out exactly what the
  option's text said when you opened it. If the state has moved since (a
  new head, a red check, a different question), do not act: say what
  changed and open the question again.
- I may answer several items on one line ("d5 file, d6 no"). Each is its
  own item's answer: record and carry out each in the order given.
- Close an item when its thing is done and verified, with a note of what
  was done. Drop one that no longer applies, with the reason.
- handoff.md lists the keys of the open items and nothing more about
  them; the items themselves are on the board.
- If the Items section is missing above, or the helper refuses or asks
  for permission, tell me, and keep the list in handoff.md under
  "Waiting on the owner" until it works.
```

## First message after the Restart

```text
You now have items (the Items section at the top of your instructions).
Move everything in handoff.md and notes.md that waits on me, on a time
or on an event into items: questions with exact option words, to-dos,
and waits with what you do then. Check each against the present state
first and leave out what is already done. Then cut that list in
handoff.md down to the keys, tell me the keys with a line on each, and
tell me whether the helper ran without a permission prompt.
```

## What the first agent to move learned

- `open` needs options or `--todo`. A thing that only waits on a time or
  an event is opened with `--todo` and then put to `wait <key> --on
  "<event>" --then "<next step>"`; it then lists as waiting.
- The helper runs unprompted only as a plain command by its absolute
  path: no `cd`, pipe, `&&` or `;` around it, one call per command.
- `answer` on an item the owner tapped is refused with "already recorded
  as tapped; carry it out". That is not an error: carry it out.
- A backlog is not a set of items. Open an item when something is
  actually asked of the owner or actually waited for, not for every
  issue that could be taken one day.
- When the owner answers a question, put the next wait on a new item or
  on the same one with `wait`, so nothing in flight lives only in the
  session: a watch armed in the background dies with the session, and
  the item's `--then` text is what the next session reads.
- The card shows an item's title, its body, and each option's text on
  hover, and nothing else. Reasoning that the owner needs goes in the
  body or in the message that carries the key.
- A Codex agent gets the base text but no allow rule, and the card
  refuses a tap for it; its options are answered by typing.
