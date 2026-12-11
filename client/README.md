# Switchboard client

The Swift half of `docs/remote-client.md`: the packages the visionOS
and iPadOS apps are built from, and a command-line browser for the Mac
that exercises them against real hosts. Builds with Xcode 26 for
macOS 15, iOS 18 and visionOS 2 (the packages); the visionOS app itself
targets visionOS 26.

```sh
swift build                      # every target
swift test                       # 102 tests: fixtures, commands, pinning, the connection core, events, watches, conversations, the draft, presentation, browsing, the keys, file links, boards
swift run switchboard-remote     # the command-line browser (usage below)
scripts/sim.sh run               # the visionOS app on the simulator (below)
```

## Modules (§7 of the spec)

- `SwitchboardProtocol`: the wire views as `Codable` with the host's
  own snake_case keys spelled out, the reply envelope, `/info` and
  `/pair`, the QR invite, the content replies (`ConversationBody` with
  its turns and their activity, `LastResponseBody`, `RunsBody`,
  `RunOutputBody`, `FileBody`), and qualified refs (`SessionRef`,
  `WorkingSetRef`, `FileRef`, `RunRef`, `TicketRef`), and Dispatch's tickets as
  the port says them (`TicketsBody`, `TicketView`, `TicketDecisionView`,
  `DecideRequest`). `Fixtures/*.json` are written by the
  Rust port's test (`SWITCHBOARD_WRITE_FIXTURES=1 cargo test --test
  remote fixtures`) and decoded by both sides' tests.
- `SwitchboardTransport`: `HostClient` over `URLSession` with
  `PinnedSessionDelegate`, which accepts a certificate only when the
  SHA-256 of its P-256 `SubjectPublicKeyInfo` is the pinned one
  (`.expect`) or records what it saw for an unpaired `/info`
  (`.observe`), and a failed request is a key mismatch only when the
  delegate refused a certificate under another key, never when the
  request was merely cut short (a host relaunching, a task cancelled),
  which is a transport failure to retry; the events socket (`URLSessionWebSocketTask`) shares
  the session and so the pin; `Discovery` browses `_switchboard._tcp`
  with `Network.framework` and resolves a record to an address.
- `SwitchboardClientCore`: `KnownServer` and the registry, the
  credential stores (`KeychainCredentials` for the apps,
  `FileCredentials` for the command line, memory for tests), the
  `ServerConnection` actor (the §6.2 states, backoff, subscribe then
  snapshot with the buffered events reconciled against each resource's
  held revision, live events refetching only past it, the epoch check,
  a frame with no snapshot to reconcile against fetching everything
  rather than seeding the list from one resource, a replaced
  subscription's late end ignored, `resync_required` and a closed
  socket reconnecting, a key change
  dropping the token and keeping the entry, reference-counted content
  watches by resource key sent at the first holder and released at
  the last, resent after a reconnect before the snapshot, with what is
  held on a key re-read on `changed` past its held revision: the
  screen, the last response and the conversation from its last turn,
  a run's output, a project file (`watch(file:)`, `readFile`); `ConversationState`, the pages merged by turn;
  `command`, a send, resume or trust under the control scope with a
  UUID op per command, and on a timeout the op's status rather than a
  resend: done takes the logged reply, interrupted is reported as
  started, unknown goes once more with the same op; the draft, a
  session's prompt as the host's Prompt Box editor holds it, read on
  `changed {draft}` without a watch, replaced whole, worked with the
  editor's tools, dictated into as speech events, and sent under an
  op as a command is),
  and `ConnectionManager`
  with the unified store, filters and the cross-host order; its loop
  only retries hosts that are not connected.
- `SwitchboardUI`: `RootView` (the main window's tabs), `BrowserView`,
  `NewSessionView` (the sheet that opens a Claude Code, Codex or shell
  session in a project on a host that serves `create`, with a first
  message for an agent; `NewSessionNaming` gives the default name),
  `TicketsView` (Dispatch's tickets from every host, last moved first,
  with a menu for the order and the filters; a ticket opens on its
  decisions, each answered with a tap, the recommended option marked and
  a note where an answer needs one, its body, attempts with their checks,
  rounds and a button per file the port reads, lanes, a timeline, Resume
  for a parked one, Close, and the project's supervisor session; a file
  opens as the agent's markdown, a monospaced block or a picture),
  `Ago` (a host's timestamp as `4m`, `2h`),
  `SessionCardView`, `SourceLabel` and `ServersView` (known and
  discovered hosts; a discovered one pairs through `PairSheet`, which
  shows the key it presents for the owner to check against the host's
  dialog and takes the typed code) in SwiftUI, over a
  `BrowserModel` that mirrors the manager's store when it changes;
  `CardWindowView`, one window on one session (a click on a listed
  session brings its open window forward; the context menu opens
  another) with the `compact`, `screen`, `last_response` (the answer
  with its inline Markdown, its tables cut out by `MarkdownTable` and
  laid out as grids), `conversation` (turns with the activity
  folded, each tool call's text whole on demand, earlier pages on
  demand, the end followed as a mode: the view is held at the end and
  cannot be dragged off it, whatever grows under it (a new turn's row
  laid out after the scroll landed, a tool call added, a fold opened)
  pulls the end back on screen, and a button at the right edge
  releases it for reading; an ellipsis button at the foot of the
  turns, shown only released, takes the view back to following; the window keeps its place,
  `ConversationPlace`: the turn at the top or the end it follows and
  the folds open, so a page merging under the view, a reconnect or a
  relaunch puts it back where it was, and another transcript starts
  it over at the end) and
  `run_output` (a run picker and the tail) modes (the screen holds a watch while it is on screen, and
  the text of every mode but the card scales through a readout in the mode row that opens a
  slider and the snap sizes, `ScreenScale`, as state of the window:
  kept across a mode switch, gone when it closes), a small header (the
  host pill and an icon-only Sessions button) and mode pills that
  turn into icons rather than wrap, so a tall narrow card fits, and a
  banner when the host is away or the session was removed; on a
  Claude session a control bar (`ControlBar`): the prompt field with
  Send and a microphone button that starts dictation at once through
  the Speech framework (`Dictation`: on-device recognition where the
  device has it; what is heard is kept as utterances, `Utterances`,
  the finished ones and the live one revised in place, since the
  recognizer starts over after a pause and would otherwise replace the
  earlier phrase, and closes one by sending its words once more,
  re-timed; the system keyboard's own mic still works; visionOS gives
  an app no gaze or dwell event and "look to dictate" belongs to
  search fields only, so the button is a tap). On a host that keeps a
  draft (`/info` lists `draft`) the field is the host's Prompt Box
  editor: the draft is held while the bar is up, typing replaces its
  text once the typing pauses (the host's reply is the text, a newer
  edit outranks it), dictation goes to it as the editor's speech
  events in order (`Dictation.onEvents`, one recognizer session per
  run), the editor's tools sit in a row over the field at its left,
  away from Send (`DraftTools`: undo,
  redo, the last sentence deleted, clear, the AI pass where the host
  has a key) and Send takes the draft to the pane under an op; one
  reserved line under the field carries a note, a degraded editor or
  the AI pass running, and says nothing of listening, so nothing
  shifts. On an
  older host the field is the device's own, what is heard goes after
  what was typed, and a hand edit while listening keeps the field's
  text with the live utterance going on after it; the prompt window
  (`PromptWindowView`, one per app like the main window, opened from
  a card's header or the Sessions toolbar): the whole draft of the
  session whose input is active (`BrowserModel.activeInput`, the last
  one a control bar typed, dictated or used a tool in), large and
  scaled (`ScaleControl`), the live utterance in amber, with a
  microphone, the tools and Send of its own, placed once and left
  where it is while the cards come and go, as the desktop preview is
  used with the Working Set; it is a view of the host's editor and
  changes nothing else; the keys panel (`KeysPanelView`, one per app,
  opened from a card's header, the prompt window or the Sessions
  toolbar): a top row with the session's name, a microphone of the
  panel's own (red while the host's editor listens from any window;
  a tap starts or stops the panel's), a peek toggle that keeps the
  whole prompt open in an ornament above the panel, moving with it,
  until pressed again, and the AI pass; the caret's line of the prompt in a strip over the keys,
  the caret drawn in or the selection marked, cut around the caret
  (`LinePreview`, `KeyEdit.preview`), as the system keyboard shows the
  text it types into, and three rows of keys the size of the system
  keyboard's (punctuation, a line break, a paragraph break that first
  closes the sentence with a period when the line ends without a
  mark, delete and delete word (the filled delete symbol), moves of
  the caret by character and to the ends of the line and the text,
  with the host's undo and redo), placed where the system puts the
  virtual keyboard and moved like it, pressed by touch; a key is a
  pure edit of the field's text and caret (`PanelKey`, `KeyEdit`), and
  the field is one per session in the model (`EditField`: the text
  and the selection as UTF-16 offsets, with the host sync of a hosted
  draft), shared by the card's control bar, so a key pressed in the
  panel is typing in the card and reaches the host the same way; a
  mark goes against the word before it and spaces the word after, a
  break takes the spaces beside it, and text from outside (the host's
  echo, dictation) keeps a caret that was at the end at the end; "Trust
  this folder" when the host says the question is up, and Resume for a
  session that is not running, behind "Resume spends a turn", and
  Restart for a standing agent that is not running, which starts it
  in a fresh session (`POST sessions/{id}/restart`, a host with the
  `standing_restart` capability); a read
  device sees why the bar is off instead; the files the agent names
  in its prose, as the host found them under the project root and
  sent with each turn (`LinkView`), made links in the answer, the
  messages and the last response (`FileLinks`, a `switchboard-file:`
  URL per link, which the card's `openURL` handler takes), and a tap
  asks whether the file goes in a side pane or opens in a file window
  (`FileWindowView`, one per
  request, brought forward when the file is already open: Markdown drawn as
  a document, `MarkdownDocument.swift` cutting it into headings,
  paragraphs, list items, fenced code, quotes, rules and tables with
  the line each starts on, and a button for its source; anything
  else by numbered line with the line the
  link named scrolled to and marked, watched while open so an edit on
  the Mac shows); the pin boards (`Board.swift`: `Board` with its
  `columns`, `BoardTile`, `BoardLayout` for the grid and the reorder,
  `BoardView` one window per board, `TileView` a card or file window
  embedded live with a bar to drag it by, a button to open it as a
  window and a cross; `AddSessionMenu`, equatable over
  `sessionChoices` so it keeps its place open; `PinToBoardMenu` on
  every card and file window), the headset's own working sets: a
  board holds sessions and files from any host in a grid of equal
  tiles, two, three or four across, at most two rows in view and more
  by scrolling; a tile dragged by its bar lifts (larger, a shadow, a
  border) while the others stay where they are, and a mark in the gap
  shows where it will go: before the tile under the finger from that
  tile's left half, after it from its right (`BoardLayout.drop`,
  `landing`); boards are
  listed in the main window in place of the hosts' working sets and
  kept in the presentation state, so a board closed and opened again,
  or the app relaunched, shows the same tiles in the same order; a
  board's carousel (`BoardCarousel`, `CarouselPage`, chosen in the
  board's bar and kept with it; the window is asked to take a card's
  tall shape as the carousel is chosen and the grid's wide one back,
  `WindowSize.swift`): one tile at full size, a session as
  the card its own window shows with its side panes, the edges of the
  tiles before and after it in view, a strip of every tile above with
  the one shown marked, turned by a tap in the strip or on a
  neighbour or by a sideways swipe on the card
  (`BoardLayout.page`, `pull`) or by a paired game controller
  (`Gamepad.swift`: the system's GameController framework, read by
  the board last opened or turned; the D-pad turns the board, LB and
  RB open and close the side panes, Y goes to the next session
  waiting on the owner, X takes a word off the prompt and B starts a paragraph in it, either
  trigger held is the microphone for the session shown,
  `BrowserModel.pushToTalk`, and either stick scrolls the
  conversation or the last response through `StickScroll`, at a
  speed from `StickCurve`, leaving the conversation's end only when
  held all the way over and going back to it when pressed in); a standing
  agent's items in a side pane of its card (`ItemsPane.swift`,
  `Items.swift`: `GET standing/{name}/items` read every four seconds
  and grouped by `ItemBoard` as the Mac's card groups them; an option
  tapped is chosen, and Send types the chosen answers into the
  agent's session as the one line the owner would type; the agent is
  known by its directory, `ItemBoard.agent(cwd:)`); the
  side panes of a card window of its own (`CardPanes.swift`, never on
  a board's grid tile): ornaments on its left and right edges that move with
  it, opened from two buttons in its header, turned in toward the
  viewer, scaled with the window's height, and kept per session in the
  presentation state (which are open, what each side holds, and the
  angle and each side's size from the header's "Card settings…");
  each side is a `SideSlotPane` holding one `SidePane`: the edited
  files (the left side to begin with), a file, another session, or a
  web page (`WebPaneView` in `WebPage.swift`: the system's web view
  under a bar with back, forward, reload, a pin and a menu to open the
  page in a window of its own or in Safari; a pane keeps the address
  its page moved to, and takes a link dropped on it);
  `EditedFilesPane` lists the files the session wrote with
  their lines added and removed against the branch point (the host's
  `session.files`, read every few seconds while open), a tap opening
  the file and a button the diff in a `DiffWindowView` (one per
  `DiffWindowRequest`, removed lines red and added green, the words
  that changed marked by `DiffMarks`), a file in another project of
  the host opening from that project; an empty side shows its chooser
  (`SlotChooser`, its lists made by `SlotChoices`): the edited-files
  list, the newest files the session wrote in any project, the files
  opened on this device before (`PresentationState.recentFiles`), the
  files of every project on the host that match what is typed (the
  host's `files.find`, asked a moment after the typing stops), the page
  a typed address names (`WebAddress.parse`) and the pages opened
  before (`PresentationState.recentPages`), and the running sessions,
  this project's first; a link tapped in a card asks where to open it
  (`AskedLink`: either pane or a window of its own, and Safari for a web
  link), and a page is pinned to a
  board as a `BoardItem.web` tile from its bar, the board's "Add page"
  or a link dropped on the board; the
  presentation model (`ViewMode`, `CardWindowRequest`, `CardStanding`,
  `BrowseMode`, `FocusCursor`) and `PresentationState` in a JSON file
  in the app's container: the layout (list, grid, or one session in
  focus), the filters (hosts, kinds, states), the focused session, each
  and each card window's mode by window id. A launch opens the main
  window and nothing else: the card and prompt window groups are not
  restored, and the main one is declared as presented, so the app
  always comes back to the browser however it was left. The first
  seconds of a launch belong to the system's scene restoration, and a
  window the app opens before it is done is torn down with every other
  window when it finishes (6.8 s after launch on the visionOS 26
  simulator, the app left running with no window at all), so the dev
  aids that open windows at launch wait `LaunchGrace` (8 s). A card's
  header Sessions button brings the main window forward at any time
  (`MainWindow`). Nothing visionOS-only, so the iPad shell draws the
  same views.
- `Apps/SwitchboardVision`: the visionOS app, an entry that declares
  the scenes and where the registry lives (`servers.json` in the app's
  container, the token and pin in the Keychain, nothing from a host on
  disk), and its icon: `Assets.xcassets/AppIcon.solidimagestack`, the
  Mac icon split into the three layers visionOS lights in parallax
  (background, faceplate with jacks, cords), rendered from
  `assets/vision/*.svg` by the repo's `scripts/icon.sh`.

## The Xcode project

Swift Package Manager builds the libraries and the command-line
browser; an app for the headset needs an Xcode app target, which
`project.yml` describes and `xcodegen generate` writes as the
git-ignored `SwitchboardClient.xcodeproj` (`brew install xcodegen`).
The project references the package beside it, so every view and test
stays in the package.

`scripts/sim.sh` drives the simulator from the terminal: `build`
generates and builds, `run` boots the simulator, installs and launches,
`shot <file>` screenshots it, `log` streams the app's log. The
simulator shares the Mac's network, so it discovers and pairs with a
Switchboard running here. A dev aid skips the typing: launched with
`SWITCHBOARD_INVITE` set to an invite (the QR code's text: the page's
URL, or an older host's JSON) the
app pairs with it on start, which `simctl launch` passes as
`SIMCTL_CHILD_SWITCHBOARD_INVITE`:

```sh
INVITE=$(pbpaste)   # after "Copy invite" in the host's Remote devices dialog
SIMCTL_CHILD_SWITCHBOARD_INVITE="$INVITE" xcrun simctl launch --terminate-running-process \
  "Apple Vision Pro" com.sadburger.switchboard.vision
```

`SWITCHBOARD_INVITE` may hold several invites, one per line, for two
hosts at once. A second dev aid, `SWITCHBOARD_OPEN`, lists card windows to open once
their sessions are listed, as `<record id>[:<mode>]` entries separated
by commas (`SIMCTL_CHILD_SWITCHBOARD_OPEN="$ID:screen"`); the entry
`prompt` opens the prompt window, `prompt:<seconds>` after a wait,
`keys` opens the keys panel the same way, and `page=<address>` opens a
web window on that page. A
third, `SWITCHBOARD_CLOSE_WINDOWS_AFTER=<seconds>`, closes every window
that long after launch, once per process: the state the app is in when
its last window is closed by hand, so that a `simctl launch` of the
running app then stands in for a tap on its icon. The launch
variables are read by the process, so an activation of a running app
sees the ones it was launched with; a `prompt` entry without a wait
opens inside the launch grace, which is how the window teardown above
was measured.

The headset gives the Mac no log, so the app keeps one of its own:
`launch.log` in its container records what the windows did since
launch (appeared, disappeared, scene phases), under 64 KiB, window
ids and events only. Copy it off with

```sh
xcrun devicectl device copy from --device <udid> --domain-type appDataContainer \
  --domain-identifier com.sadburger.switchboard.vision \
  --source "Library/Application Support/launch.log" --destination launch.log
```

Bonjour on visionOS needs `NSBonjourServices` and
`NSLocalNetworkUsageDescription` in `Info.plist`; both are there. The
headset itself needs the one-time Xcode setup: Developer Mode on the
device (Settings, Privacy & Security), the device paired in Xcode's
Devices window (with the headset on its Remote Devices settings
screen), and the app run from Xcode once with a development team on
the target so the device trusts the developer. After that
`scripts/device.sh run` builds (Release, unless
`SWITCHBOARD_CONFIGURATION=Debug`), installs and launches on the
headset from the terminal, and `devices` lists what the Mac is paired
with.
The team comes from `DEVELOPMENT_TEAM` in the environment or in the
repo's git-ignored `.env`; `project.yml` reads it at generation, so a
project generated without one (as for the simulator) has no team.

## The command-line browser

```sh
switchboard-remote discover [seconds]     what advertises on this network
switchboard-remote pair '<invite>'        the text of the host's QR code (its URL, or an older host's JSON)
switchboard-remote pair "$(pbpaste)"      the same, after "Copy invite" in the host's dialog
switchboard-remote pair <host:port> <code> <spki_sha256>
switchboard-remote hosts                  the known hosts and their state
switchboard-remote forget <server id>
switchboard-remote watch [seconds]        the unified view, refreshed on a timer
switchboard-remote screen <session id>    a session's pane, live through a watch
```

The registry and credentials live under
`~/Library/Application Support/switchboard-remote`, or wherever
`SWITCHBOARD_REMOTE_DIR` points; set it for a throwaway run, since
Application Support ignores `HOME`.

Two throwaway hosts on one Mac, for an end-to-end run (each opens a
window; the Keychain gets a `remote-key:<id>` item per data directory,
which `security delete-generic-password -s com.sadburger.switchboard -a
remote-key:<id>` removes afterwards):

```sh
printf 'add-project alpha /tmp/pa\nnew-shell alpha one\nremote-listen lan 43190\npairing ABCD2345\n' > /tmp/a.script
SWITCHBOARD_DATA_DIR=/tmp/sba SWITCHBOARD_TMUX_SOCKET=switchboard-test-a \
  SWITCHBOARD_REMOTE_PORT=43190 SWITCHBOARD_SCRIPT=/tmp/a.script cargo run --locked
# the same with another data directory, socket, port and code
switchboard-remote discover
switchboard-remote pair 127.0.0.1:43190 ABCD2345 "$(curl -sk https://127.0.0.1:43190/api/v1/info | jq -r .body.spki_sha256)"
switchboard-remote watch
```
