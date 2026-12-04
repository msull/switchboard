Question: Does `git status --porcelain=v1 -z --untracked-files=all` in a root tree list a linked worktree nested inside it as one `?? <lane>/` entry, even when the worktree is clean?
Answer: Yes. Clean and dirty nested worktrees both appear as a single `?? <dir>/` entry; their files are never listed from the root. A clean lane's own status is empty.

# Nested worktree status

Command: `./run.sh` (throwaway repo in a temp dir, removed after).

Output (git 2.54.0, Apple Git-157, macOS):
```
== lane-a status (clean) ==
== lane-b status (untracked files) ==
?? f.txt
?? sub/g.txt
== root status -uall ==
?? lane-a/
?? lane-b/
== root status, lane-a clean only, lane-b removed from view ==
?? lane-a/
```

With `:!lane-b` the root's read drops the excluded lane's entry and keeps the other, so a path filter by lane directory leaves a lane out without reading it.

Recommendation: the root check must leave out every repo lane by directory, chosen or not; an unchosen lane is reported by the root exactly as the issue shows.

Not measured: other git versions. The fix depends only on the root's
read being filtered by lane path prefix, which is right if the entry
appears and harmless if it does not.
