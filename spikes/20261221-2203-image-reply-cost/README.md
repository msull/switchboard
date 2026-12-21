Question: What does reading one evidence picture cost the serving app's frame, and on the reading side, at today's sizes and at Retina and cap sizes?
Answer: Real pictures (54, at most 400 KiB and 1728x1111) cost the frame 0.1 to 0.25 ms and Retina-sized ones up to 3456x2234 about 1.3 ms, so a larger cap needs no thread, while making a preview costs 20 to 100 ms and must be off the app's thread; the reply cap (1 MiB) and the reader's (2 MiB) bind first.

# Image reply cost

Run `./run.sh` (release build, `base64` 0.22, `serde_json` 1, `image` 0.25).
`serve` repeats the calls of `remote_ticket_image` and `envelope` in
`src/app.rs` (stat, read, base64, two JSON builds, to bytes), median of 15
on a warm file cache; the other columns are single runs. Rows after the
first two are made up: the largest real picture upscaled, and noise.
Apple silicon, macOS 27.2.

```
real evidence PNGs: 54
real median            1512x976 file=149KiB reply=199KiB serve=0.11ms parse+b64=0.05ms decode=2.7ms rgba=5MiB
real largest           1728x1111 file=400KiB reply=533KiB serve=0.25ms parse+b64=0.13ms decode=6.1ms rgba=7MiB preview1600=498KiB in 21ms(+decode)
upscaled               3024x1964 file=1624KiB reply=2166KiB serve=1.06ms parse+b64=0.54ms decode=23.8ms rgba=22MiB preview1600=577KiB in 44ms(+decode)
upscaled               3456x2234 file=1971KiB reply=2628KiB serve=1.31ms parse+b64=0.64ms decode=30.8ms rgba=29MiB preview1600=575KiB in 55ms(+decode)
upscaled               5120x2880 file=3287KiB reply=4382KiB serve=2.17ms parse+b64=1.19ms decode=55.9ms rgba=56MiB preview1600=513KiB in 101ms(+decode)
noise                  1024x1024 file=4097KiB reply=5463KiB serve=2.63ms parse+b64=1.30ms decode=0.3ms rgba=4MiB
noise                  2560x2560 file=25604KiB reply=34139KiB serve=17.58ms parse+b64=9.64ms decode=2.9ms rgba=25MiB preview1600=10002KiB in 51ms(+decode)
```

Not measured: the GPU upload of the decoded picture, a cold disk, and the
TLS write (done off the frame thread).

## Recommendation

Serve up to a cap of a few MiB as today, on the app's thread. Raise
`IMAGE_CAP` together with the image reply's `BODY_CAP` and the paired
reader's `REPLY_CAP` (`mcp/src/http.rs`), or none of it arrives. A
size-capped preview is worth building only off the app's thread.
