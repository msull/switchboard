Question: How many `/api/v1/` requests a minute does one web page tab make in each view while sessions work, and how many `changed` frames reach it?
Answer: With the socket open, one working Claude session costs 603 a minute on the list and 723 on its conversation (three: 1803 and 1923), a shell printing once a second 1334, a prompt box dictated into 2975, an idle host or the Tickets section 3 to 6; without the socket the list costs 220; one working session sends about 60 frames a minute, the prompt box about 300. After the change, with one session working and its conversation open: 321 requests with nine projects, 426 with 60.

# Requests one tab makes

## Commands

From the repository root, `sh <this directory>/run.sh`. It copies `HEAD`
(68bfeb63 for the figures before the change) to a temporary directory, lifts `API_PER_MINUTE` so that demand
is counted rather than refusals, appends `measure.rs` to `tests/remote.rs`
and drives it with `measure.mjs` (Playwright 1.65.1, headless Chromium,
390 px). The app runs with fakes: nine listed projects, three Claude
sessions and a shell. A "working" pane has its activity time moved once a
second, the transcript gains a turn every 10 s, and "printing" also changes
the shell's screen once a second. "Typing" sends the open conversation's
prompt box five revisions a second through the dictation route, as a
paired device of its own whose requests are not counted. Each row is
60 s after 5 s of settling.

`SPIKE_PROJECTS` sets how many projects are listed (9), and `SPIKE_ROWS`
which rows run: `all`, `typing`, or `open` (the list and the open
conversation with one session working, then typing). `CARGO_TARGET_DIR`
may point at a kept directory to save the rebuild.

## Output

`output.txt` (written before the script printed `typing=` and the number
of projects). The run stopped at the no-socket conversation view, on a
selector in the script that expected the first turn after the transcript
had outgrown the page (since loosened, not re-run); the rows above it are
complete.

```
socket list | working=0 shell-printing=0 | socket=true | requests/min=3 | frames/min=0 | 429=0 | {"waiting":3}
socket list | working=1 shell-printing=0 | socket=true | requests/min=603 | frames/min=60 | 429=0 | {"projects":60,"projects/*/sessions":540,"waiting":3}
socket list | working=3 shell-printing=0 | socket=true | requests/min=1803 | frames/min=180 | 429=0 | {"projects":180,"projects/*/sessions":1620,"waiting":3}
socket conversation | working=1 shell-printing=0 | socket=true | requests/min=723 | frames/min=66 | 429=0 | {"projects":66,"projects/*/sessions":594,"sessions/*/conversation":60,"waiting":3}
socket conversation | working=3 shell-printing=0 | socket=true | requests/min=1923 | frames/min=186 | 429=0 | {"projects":186,"projects/*/sessions":1674,"sessions/*/conversation":60,"waiting":3}
socket shell idle | working=0 shell-printing=0 | socket=true | requests/min=3 | frames/min=0 | 429=0 | {"waiting":3}
socket shell printing | working=0 shell-printing=1 | socket=true | requests/min=1334 | frames/min=119 | 429=0 | {"projects":121,"projects/*/sessions":1089,"sessions/*/screen":121,"waiting":3}
socket tickets | working=0 shell-printing=0 | socket=true | requests/min=3 | frames/min=0 | 429=0 | {"waiting":3}
socket tickets | working=3 shell-printing=0 | socket=true | requests/min=6 | frames/min=177 | 429=0 | {"waiting":3,"dispatch/tickets":3}
no-socket list | working=0 shell-printing=0 | socket=false | requests/min=20 | frames/min=0 | 429=0 | {"waiting":20}
no-socket list | working=1 shell-printing=0 | socket=false | requests/min=220 | frames/min=0 | 429=0 | {"waiting":20,"projects":20,"projects/*/sessions":180}
no-socket list | working=3 shell-printing=0 | socket=false | requests/min=220 | frames/min=0 | 429=0 | {"waiting":20,"projects":20,"projects/*/sessions":180}
```

`output-before-typing.txt`:

```
9 projects, socket conversation | working=0 shell-printing=0 typing=1 | socket=true | requests/min=2975 | frames/min=298 | 429=0 | {"projects":298,"projects/*/sessions":2674,"waiting":3}
9 projects, socket conversation | working=1 shell-printing=0 typing=1 | socket=true | requests/min=3700 | frames/min=364 | 429=0 | {"projects/*/sessions":3273,"projects":364,"sessions/*/conversation":60,"waiting":3}
```

## Reading

- A list reload is 10 requests here (projects, then nine projects'
  sessions), and with the socket there is one per frame.
- Frames follow the once-a-second activity time: one a second per working
  pane. The printing shell sends two a second (119): the activity time, and
  the changed screen text.
- Fakes stand in for tmux and the transcript: the rates are what the page
  and host do with this much change, not a recording of a real day.
- A prompt box being typed in sends a `draft` frame per revision, 298 a
  minute for 300 revisions: about 5 a second, under the host's bound of
  one per 150 ms. The page draws no draft, yet reloaded the list for each.

## After the change

The same script over the page that spaces its reads (`output-after.txt`;
only the limit is lifted). Three runs: every row with nine projects, then
`SPIKE_ROWS=open` with nine and with 60. Requests a minute:

| View, socket open | Before, 9 projects | After, 9 projects | After, 60 projects |
|---|---|---|---|
| List, one working | 603 | 203 | 308 |
| List, three working | 1803 | 203 | not run |
| Conversation, one working | 723 | 321 | 426 |
| Conversation, three working | 1923 | 323 | not run |
| Conversation, typing into its prompt box | 2975 | 36 | 189 |
| Conversation, one working and typing | 3700 | 322 | 427 |
| Shell printing once a second | 1334 | 341 | not run |
| Tickets, three working | 6 | 6 | not run |

Without the socket the list is as it was (220), the conversation 280 with
one working and 260 with three, the printing shell 280. No row of one tab
reaches 600. While only a draft moves, the list is still reloaded by the
20 s poll, since a `draft` frame moves the host's revision.
