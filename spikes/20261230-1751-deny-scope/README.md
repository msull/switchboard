Question: Does cargo-deny 0.22.2 pass the updated lock with no warnings when `unmaintained = "all"` keeps the four ignores?
Answer: Yes: `advisories ok` with no warning; with the default scope the same lock gives four `advisory-not-detected` warnings.

# cargo-deny scope after the zbus update

Run on 2026-12-30, macOS arm64, rustc 1.101.0, on a `git archive` copy of 89b3ad4a.

```sh
./run.sh $REPO $EMPTY_DIR
```

It downloads cargo-deny 0.22.2 (checksum pinned to the release asset's digest) and runs `--locked check advisories`.

## Output (grep of error, warning, ID and result lines)

```
== before: main as is
error[vulnerability] RUSTSEC-2026-0724   (zbus 5.19.0, patched ^5.19.1 or >=6.9.0)
error[vulnerability] RUSTSEC-2026-0740   (zbus 5.19.0, patched ^5.19.2 or >=6.10.0)
error[vulnerability] RUSTSEC-2026-0741   (zvariant 5.15.0, patched >=5.15.2)
warning[yanked] async-executor, owned_ttf_parser, pin-project-lite
warning[advisory-not-detected] x4
advisories FAILED
    Locking 7 packages to highest Rust 1.95 compatible versions
    Updating async-executor v1.14.0 -> v1.14.1
    Updating owned_ttf_parser v0.25.1 -> v0.25.3
    Updating pin-project-lite v0.2.17 -> v0.2.19
    Updating zbus v5.19.0 -> v5.19.2
    Updating zbus_macros v5.19.0 -> v5.19.2
    Updating zvariant v5.15.0 -> v5.15.2
    Updating zvariant_utils v4.2.0 -> v4.2.1
== updated lock, deny.toml as is
warning[advisory-not-detected] x4
advisories ok
== updated lock, unmaintained = "all"
advisories ok
== --locked accepted
== lock diff
 1 file changed, 25 insertions(+), 25 deletions(-)
```

The diff is the seven version and checksum pairs plus `windows-sys` edge rewrites and one `getrandom` edge; no version is added.

The Linux-target `cargo check` of zbus, zvariant, owned_ttf_parser, accesskit_unix and ashpd ended `Finished` (run by hand on the updated copy, then added to `run.sh`).

## Recommendation

Set `unmaintained = "all"`, keep the four ignores, and update with the four `-p` flags and no `--precise`.
