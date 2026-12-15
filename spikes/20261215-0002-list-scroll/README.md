Question: After a session is closed from the end of a long conversation, where does the window sit on the web page's list, with and without `scrollTo(0, 0)`?
Answer: Without it the old offset is clamped to the list's end (0 only when the list fits the screen); with it the list sits at 0, in headless Chromium 159 and Playwright WebKit 27.2.

# Where the list sits after a close from deep in a session

`probe.mjs` loads the tree's `web/index.html` and `web/app.css` without
`app.js`, fills the list and the conversation with fixed-height rows,
scrolls to the end of the session, then toggles `hidden` as `show()` does.
`scrollY` is read at once and again after two frames and 100 ms.
Viewport 390x844, Playwright 1.65.1.

```sh
./run.sh "$REPO"
```

```
chromium 159.0.8154.6
  rows=3 scrollTo=false {"before":11393,"sync":0,"later":0,"listMax":0}
  rows=3 scrollTo=true {"before":11393,"sync":0,"later":0,"listMax":0}
  rows=60 scrollTo=false {"before":11393,"sync":1789,"later":1789,"listMax":1789}
  rows=60 scrollTo=true {"before":11393,"sync":0,"later":0,"listMax":1789}
webkit 27.2
  rows=3 scrollTo=false {"before":11393,"sync":0,"later":0,"listMax":0}
  rows=3 scrollTo=true {"before":11393,"sync":0,"later":0,"listMax":0}
  rows=60 scrollTo=false {"before":11393,"sync":1789,"later":1789,"listMax":1789}
  rows=60 scrollTo=true {"before":11393,"sync":0,"later":0,"listMax":1789}
```

Not covered: Safari on a device, `app.js` itself, a list refresh arriving
during the close.

## Recommendation

A bottom control that should land on the list's top calls
`scrollTo(0, 0)` after the close. A test of it needs a list taller than the
viewport (here 60 rows of 40 px at 844 px), or it passes without the call.
