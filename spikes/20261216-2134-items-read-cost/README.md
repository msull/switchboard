Question: What does the remote items read cost for a store past 1 MiB, and can masking lengthen its body past any fixed margin?
Answer: The frame's share is 0.1 ms at 1.1 MB (1.1 ms at 11 MB), masking costs the worker 6 ms at 1.1 MB, and masking can grow a body without a useful bound (1 KB to 29 KB), so a fit has to run after masking, on the worker.

# Items read cost

Release build, macOS 27.2, one machine, median of 15. The synthetic items are
ASCII with 10 history lines and about 16,000 characters of detail. The real
store is the one on the machine; only sizes and times are printed.

## Run

```sh
./run.sh <repo root> [<data dir>/standing-items/<agent>.json]
```

The first build compiles the app's library.

## Output

```
real store: items 45 body 81958 B
  today's frame: item_views 0.03 ms + json! 0.10 ms
  fit's sizing pass 0.08 ms; one serialize of the body 0.09 ms
  worker: serialize+hash 0.11 ms; clone+mask, 10 secrets 1.35 ms
small: items 10 body 228232 B
  today's frame: item_views 0.01 ms + json! 0.02 ms
  fit's sizing pass 0.13 ms; one serialize of the body 0.15 ms
  worker: serialize+hash 0.19 ms; clone+mask, 10 secrets 1.71 ms
just past 1 MiB: items 50 body 1141070 B
  today's frame: item_views 0.03 ms + json! 0.07 ms
  fit's sizing pass 0.48 ms; one serialize of the body 0.54 ms
  worker: serialize+hash 0.74 ms; clone+mask, 10 secrets 5.95 ms
3 MiB: items 150 body 3423215 B
  today's frame: item_views 0.09 ms + json! 0.20 ms
  fit's sizing pass 1.43 ms; one serialize of the body 1.58 ms
  worker: serialize+hash 2.10 ms; clone+mask, 10 secrets 17.96 ms
10 MiB: items 500 body 11410905 B
  today's frame: item_views 0.32 ms + json! 0.76 ms
  fit's sizing pass 4.72 ms; one serialize of the body 5.64 ms
  worker: serialize+hash 7.47 ms; clone+mask, 10 secrets 59.54 ms
mask growth: 1008 B -> 29008 B (budget 786432, cap 1048576)
compound: 8 B -> 96 B
cut then mask: "x s3cr3t-v"; mask then cut: "x <TOKEN>"
swift extra keys: Old(agent: "a")
```

The `budget 786432` above is the spike's own trial value, not the shipped one:
`ITEMS_BODY_BUDGET` in `src/core/items.rs` is 1 MiB less 4 KiB.

## Recommendation

Fit the masked body on the content worker. Never shorten a string before it is
masked.
