Question: What request line does the Swift client's `file()` and `diff()` encoding (`addingPercentEncoding(.urlPathAllowed)` per segment, then `URL.appendingPathComponent`) put on the wire?
Answer: Every `%` it writes is encoded again, so `my notes.md` goes out as `my%2520notes.md` and `café.md` as `caf%25C3%25A9.md`; a host that decodes once reads `my%20notes.md`, the wrong name, so the client needs its own fix and this ticket does not make it work.

Run: `./run.sh` (swiftc, a loopback Python listener that records the request line; Swift 6.4.4, macOS 27.2, Foundation's `URLSession`). Output in `out.txt` and `wire.txt`.

Result (the `WIRE` lines of `out.txt`): `my notes.md` -> `my%2520notes.md`; `café.md` -> `caf%25C3%25A9.md`; `a?b#c.md` -> `a%253Fb%2523c.md`; `50%.md` -> `50%2525.md`; `dir/x y.md` -> `dir/x%2520y.md`; `a+b;c&d.md` unchanged (`+ ; &` are in `urlPathAllowed`). `addingPercentEncoding` itself is right (`%20`, `%C3%A9`, `%3F`, `%23`, `%25`); the second encoding is `appendingPathComponent` escaping the `%`. `?` and `#` never cut the URL, since they leave as `%253F`/`%2523`. Names with only plain characters are unaffected, so nothing readable today stops being readable.

Not measured: visionOS (same Foundation, not run here). Recommendation: report it; the fix is `URL(string:relativeTo:)` or setting `URLComponents.percentEncodedPath`, in the client, not here.
