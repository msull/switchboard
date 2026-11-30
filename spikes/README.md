# Spikes

Throwaway crates and scripts: the ones that answered the Spike 0
questions in `docs/design.md` before any product code was written, and
later ones, each settling a question a feature turned on. Each directory
has a README with the commands run, their output, and a recommendation.
They are kept for reference and are not built by the main crate.

A new spike is `spikes/<YYYYMMDD-HHMM>-<slug>/`: the UTC time it was
started (`date -u +%Y%m%d-%H%M`) and a slug of two or three words, with
no number. Cite it by its directory name. It adds no row here or in any
other list, so parallel branches never edit a shared file for it. Its
`README.md` starts with these two lines, as lines 1 and 2, each one
unwrapped line; a title goes after them:

```
Question: <one sentence>
Answer: <one sentence>
```

`scripts/spikes.sh` prints the full list: directory, question, answer.

The table below records the numbered spikes, which are not renamed. It is
frozen, with one exception: a spike numbered above the highest listed is
a late arrival from a ticket taken under the old rule, not a mistake, and
its row is added to the table.

| Dir | Question | Answer |
| --- | --- | --- |
| `01-claude-resume` | Can Claude Code sessions be captured and resumed? | Yes: `--session-id <uuid>` at launch, `--resume <uuid>` later from any terminal. Transcripts pruned after 30 days unless `cleanupPeriodDays` is raised. |
| `02-process-host` | tmux or own PTYs? | tmux on a private server: sessions outlive the app, reattach works, ~3 ms round trip. PTY adapter kept as fallback and for tests. |
| `03-session-state` | How to know "waiting on you"? | Claude Code hooks (`PermissionRequest`, `Stop`, `SessionEnd`) via a tiny `switchboard-hook` binary and a Unix socket; OSC 777 text from the raw stream as the hook-free fallback. |
| `05-keychain` | Can secrets live in the Keychain without prompts? | Yes for a bundle signed with a stable identity and identifier: the item ACL is `identifier + certificate`, so rebuilds read silently. Ad-hoc builds prompt per rebuild. |
| `06-pane-size` | Why is the embedded pane wider than the widget? | `window-size manual` ignored the client; `latest` makes the window follow whichever client attached last. Re-applied on launch for servers that outlive the app. |
| `07-clone-session` | Can a session be cloned up to a chosen message? | Yes: copy the transcript prefix before the chosen prompt, substitute a fresh UUID for `sessionId`, save it `0600` beside the original; `--resume <new>` opens the truncated history and the original is untouched. |
| `08-promptbox-embed` | Can Prompt Box be the agent message box? | Yes: same egui 0.36, drawn into a bottom panel unchanged, a `Clipboard` adapter turns Send into a hand-off; needs an embedded mode, a sink port, and focus-scoped shortcuts in promptbox. |
| `09-popout` | Can a session live in a window of its own? | Yes: an immediate viewport drawn from the main frame holds the page, terminal, and side panel; its frame is saved to settings and restored. |
| `10-nunchuk-serial` | Can a nunchuk drive the working set over USB serial? | Yes: one line per button change or stick flick from the Feather, read on a thread that reconnects; round trip 2 to 9 ms. Firmware in `firmware/nunchuk`. |
| `11-gate-sandbox` | Can Dispatch's pipeline commands be confined to the ticket's tree on macOS? | Yes: `sandbox-exec` with `(allow default)`, writes denied except the tree, the attempt directory, the lane's caches and a base set; ~5 ms start-up; a refused write is `EPERM` and a tagged `deny(1)` line in the unified log. `setuid` programs and keychain creation fail inside it. |
| `12-hidden-frames` | Does the frame loop keep running while the window is occluded or minimized? | Not before the fix: with the app hidden, a control query timed out after 10 s and was answered at once on unhide. With the tick and `pump` in `App::logic`, hidden queries answer in 75 to 103 ms (eframe's 100 ms throttle for invisible windows). The sleep and wake cycle is not yet measured. |
| `13-dispatch-service` | Can a Dispatch service be a Switchboard service session, and how is its port read? | Yes: `$SHELL -lc 'exec "$@"' dispatch-service env PORT=<port> npm start` finds `npm`, answers (CRA in 27 s), and is gone with its port 200 ms after `kill-session`. A port is free only if `0.0.0.0`, `127.0.0.1` and `[::1]` all bind: CRA listens on `*`, which a loopback bind does not see. |
| `14-env-exec` | Do a pane's record id and launch token reach a child, so `switchboard-env exec` can resolve its sets? | Yes for a shell grandchild of a tmux pane started with `-e`; the binary's path is covered by `tests/control.rs`. The `aws-vault` form and the no-prompt run under Dispatch's launch flags were not run and are left to the owner. |
| `15-paste-buffer` | Can a multi-line send be bracketed only for a pane that asked for it? | Yes: `load-buffer -` then `paste-buffer -p -r -d` frames the text in `ESC[200~` .. `ESC[201~` for a pane with `bracket_paste_flag` 1 and delivers it bare otherwise; `-r` keeps LF, `-d` leaves no buffer. CR passes through and tmux 3.7c shows ESC as a literal `^[`, so the sender turns CR into LF and removes ESC. `send-keys -H` passes the markers to every pane. Measured on tmux 3.7c. |
| `16-base-pipeline` | Can Dispatch find a merged pull request's merge commit and read the base's pipeline on it? | GitHub, yes: `mergeCommit` on `gh pr list` and `gh pr view`, and the commit's `check-runs` (a short hash works) show the base's run in progress and then finished. Bitbucket's reads were not run (the token could not be read in the run); the adapter follows the documented `merge_commit.hash`, commit `statuses` and pipeline `steps`, with a read by number when a list row lacks the commit; until they are run, a wait on a Bitbucket base pipeline is refused. |
| `17-prompt-origin` | Does the `UserPromptSubmit` payload say whether Claude Code started a turn on its own? | No: no field marks the origin, so the helper goes by the prompt's prefix (`<task-notification>`, `<system-reminder>`). Measured on Claude Code 2.1.293. |
| `18-tmux-argv` | Do `new-session -e` values show in a process listing, and can they reach tmux another way? | Yes, they did: the server keeps the argv of the client that started it. `tmux start-server \; source-file -` with the `new-session` line on stdin keeps every value and the pane command off any argv; cold and warm both work, errors still return, and double-quoted values with `\n` for line breaks round-trip (single quotes lose a line starting with `#`). Measured on tmux 3.7c. |
| `19-structured-ask` | Does a card's answer to a structured ask reach interactive Claude Code as the next user message, sent once, both at the prompt and when held until the turn's `Stop`? | Yes: `Owner answered "<question>": <answer>`, typed as one line, arrived as its own user message once in both cases; a held answer went out only after the `Stop`. Measured on Claude Code 2.1.293 by the ignored gate test `a_structured_answer_arrives_as_the_next_prompt`. |
| `20-stop-pending` | Does the `Stop` payload say what background work or wakeups are still pending? | Yes: `background_tasks` and `session_crons`, a fresh snapshot on every `Stop`; the helper keeps no owner text from them. Measured on Claude Code 2.1.295. |
| `21-evidence-writes` | Which writes reach a stage's evidence directory, outside the agent's cwd, without a prompt? | The Write tool, under the attempt directory's `Edit(//<dir>/**)` rule. Bash `cp`, `mv` and `mkdir` ask, and `--add-dir` does not change that. A Playwright MCP screenshot is refused outside the server's roots unless it runs with `--allow-unrestricted-file-access`. Measured on Claude Code 2.1.295 and `@playwright/mcp@0.0.82`. |
| `22-remote-port` | Can a pinned-TLS HTTP and WebSocket port run on std with every request answered by the frame thread, and what does it cost? | Yes: `rustls` + `rcgen` + `tungstenite` + `mdns-sd`, no Tokio; the frame's share is under 0.25 ms per pass, latency is one frame interval, the pools and the subscriber overflow hold under a stall and an unread socket, Bonjour is seen by `dns-sd`. A 146 MB transcript parses in 290 ms at 575 MB peak, so content work leaves the frame thread. ctime and inode see the file changes mtime and size miss. |
| `23-web-page` | Does a browser keep a `__Host-` cookie from a self-signed IP-literal host after a click-through, does `connect-src 'self'` admit `wss:`, and what do five parallel connections meet? | A throwaway HTTPS server with the five browser steps written down; not driven on the Mac. The owner's iPad, iPhone and Android tablet kept the cookie and paired through the page (2026-10-23). Against the app's pool, five connections at once: four answered, the fifth closed at accept every round, so the page reads its projects' sessions one at a time on its kept connection. |
| `24-headless-browser` | Does headless Chromium, with HTTPS errors ignored, keep the `__Host-` cookie and connect `wss:` on a self-signed IP-literal host? | Yes: Playwright 1.64.1 with Chrome Headless Shell 156 stored the cookie, sent it on reload, and the socket delivered its frame. Measured against spike 23's server. |
| `25-hooks-path` | With `core.hooksPath=.githooks` on a clone, which git commands run which hook, and does `-c core.hooksPath=<missing dir>` silence them? | `commit` (and `--amend`) in a linked worktree runs `pre-commit` from the worktree's own `.githooks`; `worktree add`, `checkout`, `update-ref`, `push`, `rebase` run `post-checkout`, `reference-transaction`, `pre-push`, `pre-rebase`; `commit-tree` and `merge-tree` run none; `-c core.hooksPath=/nonexistent/x` silences all, with no warning. Measured on git 2.54.0. |
| `26-service-children` | Is a service's background process gone after its session stops? | Yes for a plain one in the pane's group, also when the web process exits first; one that ignores HUP or leaves the session survives. Measured on tmux 3.8. |
| `27-dnssd-exit` | Does mDNSResponder drop a `DNSServiceRegister` registration when its client is killed? | Yes: `dns-sd -R` killed by SIGTERM or SIGKILL is removed from a `dns-sd -B` browse at the kill. Local browse only; a wire goodbye was not captured. Measured on macOS 27.2. |
| `28-restart-hooks` | When a Claude Code pane is killed and replaced, does the old process's `SessionEnd` arrive, and in what order? What does `/clear` send? | It arrives: `reason=other` with the old id, about 115 ms after `kill-session` and after the replacement was spawned, about 150 ms before the new `SessionStart` (3 of 3, idle sessions; the order is not guaranteed). `/clear` sends `SessionEnd reason=clear` with the old id, then `SessionStart source=clear` with a new one. Measured on Claude Code 2.1.332, tmux 3.8. |
| `29-silent-turn` | Can a turn a person opened be told from one Claude Code opened, in the hooks and the transcript, including mid-turn? | `UserPromptSubmit` has no origin field; the transcript's `turnOrigin` does. Wake and hand-back records are `isMeta`. A prompt delivered mid-turn is an `attachment` and opens no turn. A typed one fires the hook at enqueue; if it outlasts a turn with no tool call, its own turn has no hook, so silence eligibility must be set by an injected prompt. `Stop.last_assistant_message` is the last text block only. Measured on Claude Code 2.1.332. |
| `30-silent-connect` | What does a connect to a silent or link-local address cost on macOS? | The caller's connect timeout ends a silent one (3, 20 and 45 s each ran to the timeout: `fe80::1%en1`, an unused `fe80`, an absent IPv4); unzoned `fe80` fails at once; `getaddrinfo` keeps the scope id; an absent `.local` name takes 5 s to fail. A freshly built binary in an agent session got `EHOSTUNREACH` for every LAN address, so timings are `nc`'s. Measured on macOS 27.2.1. |
| `04-terminal-view` | Embedded terminal or hand-off? | Hand off agents to Ghostty (`open -na Ghostty --args ... -e cmd`, raise by title); embed `egui_term` for shells, commands, services. |

Findings are folded into `docs/design.md` under "Spike 0 results".
