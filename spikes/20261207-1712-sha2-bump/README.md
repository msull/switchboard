Question: With sha2 bumped to 0.11, which call sites stop compiling, what changes in the lock, and are the digests the same as 0.10's?
Answer: Only `src/adapters/updates.rs:197-198` fails; the lock moves to sha2 0.11.3 and drops five packages; SHA-256 output equals 0.10.9's at all 1029 lengths tried.

# sha2 0.11 bump

Run on 2026-12-07 against commit 1d9be08, macOS 27.2, cargo 1.99.0.

## Commands

`./run.sh <repo checkout> <empty work dir>` compares sha2 `=0.10.9` and
`=0.11.3` in a crate of its own (`vectors/`), then bumps the three
manifests in a `git archive` copy of 1d9be08, runs `cargo update -p sha2`,
checks it unchanged, applies a throwaway read loop to `updates.rs`, and
runs clippy with `-D warnings` (workspace, and `dispatch` for Linux).

## Output

```
== vectors: 0.10 against 0.11
1029 lengths equal
abc  sha2 0.11  ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
abc  shasum  ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  -
== lock
     Locking 1 package to highest Rust 1.95 compatible version
    Removing block-buffer v0.10.4
    Removing cpufeatures v0.2.17
    Removing crypto-common v0.1.7
    Removing digest v0.10.7
    Removing generic-array v0.14.7
    Updating sha2 v0.10.9 -> v0.11.3
== errors before any source change
src/adapters/updates.rs:197:30: error[E0277]: the trait bound `sha2::Sha256: std::io::Write` is not satisfied
src/adapters/updates.rs:198:24: error[E0277]: the trait bound `Array<u8, ...>: LowerHex` is not satisfied
error: could not compile `switchboard` (lib) due to 2 previous errors
error: could not compile `switchboard` (lib test) due to 2 previous errors
== throwaway fix of updates.rs, then clippy
    Finished `dev` profile
== dispatch for Linux
    Finished `dev` profile
```

## Not run

`cargo test`, a 1.95 toolchain, `cargo deny` (not installed here), and a
Linux build of the app crate.

## Recommendation

Change `updates.rs` only. Pin the expected hex in tests from `shasum -a 256`.
