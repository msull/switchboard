Question: After a ticket's base is merged or force-pushed, which rebase leaves only the ticket's own commits?
Answer: `git rebase --onto <new base> <recorded base commit>` did in every case; plain `git rebase <new base>` conflicts after some squash merges and force pushes, and keeps a commit the base dropped.

# Base merged or moved under a ticket

```sh
./run.sh            # local bare origin in a temp directory; full output in output.txt
```

Shape: `base` has commits B1 (B2) off `main`; `ticket` is cut at its head (`<cut>`) and adds T1; `main` gains M1 before the base is merged. git 2.54.0 (Apple Git-157), 2026-12-08 UTC, with no global git config.

## Output (abridged; `output.txt` is whole)

```
A  worktree add origin/base, branch pushed after the clone
   no fetch: fatal: invalid reference: origin/base
   after fetch --prune: cut at B1

B  merged by squash            main..ticket  cut..ticket  rebase main        --onto main <cut>
   one commit                  T1,B1         T1           ok, [T1]           ok, [T1]
   two commits, two files      T1,B2,B1      T1           ok, [T1]           ok, [T1]
   two commits, same line      T1,B2,B1      T1           CONFLICT b.txt     ok, [T1]
   merged by rebase (all 3)    T1,B1(,B2)    T1           ok, [T1]           ok, [T1]
   merged by merge commit      T1            T1           ok, [T1]           ok, [T1]
   (squash and rebase: three-dot main...ticket also lists the base's files)

C  base gained B3 the ticket never had, then squashed
   rebase main: CONFLICT b.txt          --onto: ok, [T1]

D  base force-pushed, B2 amended
   <cut> not an ancestor of the new base; HEAD..origin/base = 1
   rebase origin/base: CONFLICT d.txt   --onto: ok, [T1]
D  base force-pushed, B2 dropped
   <cut> not an ancestor of the new base; HEAD..origin/base = 0
   rebase origin/base: ok, [T1,B2]      --onto: ok, [T1]
```

## Recommendation

- Bring a ticket on a recorded base up with `git rebase --onto <onto> <base_sha>`, not `git rebase <onto>`, both after the base merges and on a force push.
- Tell a force push by `git merge-base --is-ancestor <base_sha> <onto>`, not by the behind count: a dropped commit leaves it at 0.
- Until that bring-up, count and diff from `base_sha`: `<default>..branch` counts the base's commits again after a squash or rebase merge.
- Fetch before cutting at `<remote>/<base>`.
