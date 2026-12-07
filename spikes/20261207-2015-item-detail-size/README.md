Question: What do saving, loading, masking and sending an items file cost when each item carries a long detail?
Answer: With 60 items a save takes about 9 ms at 16 KiB of detail each (1.3 MB) and 12 ms at 64 KiB (4.3 MB), a 10 to 11 MB file takes 25 ms (34 ms worst), and one socket line of up to 4 MiB arrives whole in about 10 ms.

# Item detail size

Measured 2026-12-07 on the owner's Mac (macOS 27.2), release build,
temporary directory on the internal disk. It drives the real
`ItemFiles::save` and `load`, `content::redact` with ten secrets that do
not occur, and `ControlSocket` with `Client`. `body` stands in for the
`detail` field, which does not exist yet; each item also has 12 history
lines of 120 characters.

Not measured: the app's frame loop, resolving a real secret set, the
`ItemView` build and clone, and the remote content worker (`json` is the
serialisation of the store, a proxy for the reply).

## Commands

```sh
./run.sh            # from spikes/<this directory>
./run.sh <repo>     # from anywhere else
```

## Output (times in ms)

```
== save, load, serialise, mask (ms, 30 runs)
items=60 detail=1000 file=294 KB | save median 7.1 max 13.0 | load median 0.3 max 0.4 | json median 0.1 max 0.2 | mask10 median 0.5 max 0.7
items=60 detail=8192 file=745 KB | save median 8.9 max 10.2 | load median 0.5 max 0.6 | json median 0.3 max 0.3 | mask10 median 2.9 max 3.3
items=60 detail=16384 file=1258 KB | save median 8.9 max 11.0 | load median 0.8 max 0.9 | json median 0.5 max 0.5 | mask10 median 5.7 max 6.2
items=60 detail=32768 file=2285 KB | save median 10.0 max 17.1 | load median 1.5 max 2.1 | json median 1.0 max 1.0 | mask10 median 11.2 max 12.1
items=60 detail=65536 file=4338 KB | save median 12.1 max 13.3 | load median 2.6 max 2.8 | json median 2.1 max 2.2 | mask10 median 22.7 max 25.0
items=200 detail=16384 file=4195 KB | save median 12.8 max 23.0 | load median 2.5 max 2.6 | json median 1.7 max 2.0 | mask10 median 19.1 max 24.7
items=500 detail=16384 file=10489 KB | save median 24.9 max 34.0 | load median 6.6 max 6.8 | json median 4.6 max 5.0 | mask10 median 47.8 max 49.7
items=160 detail=65536 file=11570 KB | save median 25.0 max 27.9 | load median 7.1 max 7.3 | json median 5.6 max 6.2 | mask10 median 61.6 max 69.0
== one session.item line over control.sock
sent 16384 bytes: reply Text { text: "16384 true" } in 1.519417ms
sent 65536 bytes: reply Text { text: "65536 true" } in 1.475375ms
sent 262144 bytes: reply Text { text: "262144 true" } in 1.502041ms
sent 1048576 bytes: reply Text { text: "1048576 true" } in 2.732208ms
sent 4194304 bytes: reply Text { text: "4194304 true" } in 10.139792ms
```

## Recommendation

Keep the detail in the items file. A cap does not follow from save time
alone: at 16 KiB per item the file reaches 10 MB only at about 500
items, where one save costs 25 ms on the frame thread. The tighter bound
is the reader: Claude Code puts about 30,000 characters of a command's
output inline, so a cap of 16,000 characters leaves room in `show` for
the body and the history. At 60 items that is a file of about 1.3 MB, a
9 ms save and 6 ms of masking.
