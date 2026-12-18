Question: With the earlier-turns read held, does Back (bottom Back) leave the list at the top, and does Back then reopening the same session leave the reopened view correct, against the unmodified `web/app.js`?
Answer: Back to the list passes (no scrollBy, scrollY 0, turns untouched); Back then reopen-same-session fails today: the stale page merges (turns 31..70 instead of 51..70) and consumes `scrollToEnd`, so the view is not at the newest turn (last turn top 4179 px against 576 px in the control), though no `scrollBy` fires.

# Late scroll after Back during "Earlier turns"

Stub host (`run.cjs`) serves `web/` unmodified and fakes the API: one claude session of 70 turns (latest read returns 51..70; `before=51` returns 31..50) plus 60 filler sessions so the list page is tall enough that a late `scrollBy` could move it. Headless Chromium (Playwright cached build 1255, `chromium_headless_shell-1255`, driven through playwright 1.66.0), viewport 390x844. `window.scrollBy`/`scrollTo` are wrapped to record calls after the read is held.

Run:

    CHROME_BIN=<chrome-headless-shell of the cached build> WEB_DIR=<repo>/web NODE_PATH=<dir with node_modules/playwright> node run.cjs

Output (`out.txt`):

    case A back to list: scrollY 0, list visible, turns 51..70 (20), scrollCalls [scrollTo 0 0], lastTurnTop 0
    case B back+reopen same session: session visible, turns 31..70 (40), scrollCalls [scrollTo 0 0], lastTurnTop 4179
    case C control (back+reopen, no earlier read): turns 51..70 (20), lastTurnTop 576

Reading: in A the id guard in `loadConversation` returns before `drawTurns`/`scrollBy`. In B the read is queued inside `serial`, so the fresh read of the reopened session waits behind the stale one; the stale page passes the id-only guard, `resume_id` differs from the cleared `state.resumeId`, it draws 31..50 and spends `state.scrollToEnd` (scrolling to turn 50); the fresh read then merges 51..70 without re-scrolling. Not run: WebKit, a phone, a real host.
