Question: Can #623's lock use aws-lc-rs alone, keep existing pairings, and give new hosts a P-256 key the Swift client accepts, and at what cost?
Answer: Yes: ring leaves the build without touching promptbox, an old-build identity and pairing carry over unchanged, a new key made with `generate_for` pairs, the plain `generate()` makes a P-384 key the client refuses, and a release build is about 7 s and two binaries about 1.5 MB each dearer.

# TLS provider and key type under the new lock

macOS 27.2, arm64 Mac mini (18 cores), rustc 1.99.0 and 1.95.0, Swift 6.4.4,
base tree 2bf73033. Throwaway hosts and keys only: fakes for every outside
service, the key in a file in a scratch folder, no Keychain.

## Setup

Two `git archive HEAD` copies, `base` and `new`. In `new`: `Cargo.lock` from
#623 (head 914177ff), then `python3 -I patch.py`. Cargo re-resolved one entry
(added `untrusted` 0.7.1). `cargo fmt` was not applied to the patched lines.

## Pairing (`pairing.sh base new work`, output in `pairing.out`)

`spike_host.rs` goes in `tests/` of both copies. The client is
`switchboard-remote`, built from `client/`.

- A: the base build made the identity (P-256) and paired a client. The new
  build loaded the same files: `identity.json`, `devices.json` and the key
  unchanged, same `spki_sha256`, the old client reconnected, a second client
  paired and reconnected.
- B: the new build made a new identity (P-256): a client paired and reconnected.
- Negative (`negative.sh work new`, output in `negative.out`; run after
  `pairing.sh`, which builds the client it uses): the new copy with
  `generate_for(..)` in `src/adapters/remote.rs` put back to plain
  `generate()` made a secp384r1 key and `pair` failed (`error: cancelled`).

## Provider and launch paths

    cargo tree --locked --workspace --target all -e normal,build,dev -i ring
    warning: nothing to print.

`aws-lc-rs` is under `rcgen`, `rustls` and `rustls-webpki`. `Cargo.lock` still
lists `ring` (a weak feature of `rustls-webpki`); nothing builds it.
`spike_https.rs` (in `tests/` of `new`): a real HTTPS GET through ureq's default
agent returned 200, and `ClientConfig::builder()` with no provider named did
not panic and installed a default.

## Checks on `new`, macOS

    cargo clippy --locked --workspace --all-targets -- -D warnings   # clean
    ./scripts/ci-test.sh          # 3049 passed, 1 failed, 22 ignored
    cargo +1.95.0 test --locked --workspace --no-fail-fast   # the same
    cargo test --locked -p egui_term --lib                   # 9 passed
    cargo deny check              # advisories, bans, licenses, sources ok
    cargo clippy --locked -p dispatch --all-targets --target x86_64-unknown-linux-gnu -- -D warnings   # clean
    cargo test --locked --test remote -- --ignored the_page_works_in_a_real_browser   # ok

The one failure, `a_file_in_another_project_is_listed_linked_found_and_read_there`,
comes from the copy sitting under `/private/tmp`: `base` fails it the same way,
and with `CARGO_TARGET_DIR` under `$HOME` all of `tests/remote.rs` passes on
`new` (100 passed). The browser test used Playwright 1.66.0's Chromium.

## Cost

Clean `cargo build --locked --release --workspace`, sources already fetched,
three runs each, alternating, on a machine with other work (load 3 to 15):

| | base | new |
| --- | --- | --- |
| wall seconds | 41.4, 41.8, 41.7 | 48.4, 48.6, 48.3 |
| `switchboard` bytes | 39603504 | 41167216 |
| `switchboard-mcp` bytes | 3570336 | 5097088 |

`dispatch`, `switchboard-hook`, `-env`, `-ask` and `-item` are byte-for-byte
the same size. Sizes are unsigned release binaries.

## Recommendation

aws-lc-rs alone: `features = ["aws-lc-rs", ...]` for rustls in both manifests,
and `default-features = false, features = ["crypto", "pem", "aws_lc_rs"]` for
rcgen in both (the MCP's dev-dependency would otherwise bring ring back).
