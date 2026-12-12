Question: After the bring-up's `git rebase` (clean, or stopped on a conflict and continued), what still identifies the commit an earlier `one` fold wrote?
Answer: Not its SHA; its author name, email and raw author date, its message and its place as the oldest commit since the base all survive (a reword by hand keeps the author fields), and the old object is readable until reflog expiry and prune.

# What survives the rebase

`sh run.sh` (git 2.54.0, throwaway repository, no user config); output in
`output.txt`. The fold's commit is written with `commit-tree -F -`, as
`replay` does; the rebase runs `--merge --no-rerere-autoupdate`, as
`GitCli::rebase` does.

Not covered: a rebaser agent that squashes, reorders or rewrites commits
itself, and a base that already holds the folded change (git documents
that such a commit is dropped).

## Recommendation

Recognise the commit by author name, email and raw author date, recorded
on the `Rewrite` when the fold lands, not by SHA and not by reading the
old object later.
