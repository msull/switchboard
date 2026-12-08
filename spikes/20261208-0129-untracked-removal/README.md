Question: Can a worktree's untracked files be moved out so that a non-forced `git worktree remove` then succeeds, and what does that removal see and delete?
Answer: Yes, after moving exactly what `git status --untracked-files=all` lists (nested repositories come as one `dir/` entry), but ignored files, empty directories and FIFOs are deleted with the tree, and under `status.showUntrackedFiles=no` the non-forced removal deletes untracked files unless it is run with `-c status.showUntrackedFiles=normal`.

# Untracked files and worktree removal

Measured on git 2.54.0 (Apple Git-157), macOS, with global and system config off.

## Commands

`sh run.sh` (cases 1 to 7), `sh run2.sh` (cases 8 to 10). Each makes and removes its own scratch repository.

## Recommendation

- Copy each listed path (file, symlink as a link, nested repository as a whole directory), delete the originals, and leave the removal unforced: it still refuses a late modification (case 6) or a newly revealed file (case 10).
- Run `worktree remove` with `-c status.showUntrackedFiles=normal` (cases 7, 8).
- Read both status columns for `R`/`C` (case 9).
- Case 2 moves with `mv` on one filesystem; a cross-volume copy was not run.

## Output of run.sh

```
git version 2.54.0 (Apple Git-157)
== 1 ignored only
status:[]
exists=no
== 2 untracked: file, new dir, symlink, dangling link, empty dir, fifo, newline name; ignored beside
?? d/extra
?? dangling
?? link
?? new/deep/f
?? notes.txt
?? two
lines
fatal: 'W/t2' contains modified or untracked files, use --force to delete it
exists=yes
-- move exactly the listed paths out, then remove
status:[]
exists=no
./d/extra
./dangling
./link
./new/deep/f
./notes.txt
./two
lines
== 3 nested repositories in a tree
-- clean linked worktree as lane
?? lane/
-- lane has an untracked file: tree, then lane
?? lane/
..
?? u.txt
-- plus a plain git init with a file
?? lane/
?? scratch/
-- plus a repo with a commit
?? lane/
?? scratch/
?? scratch2/
fatal: 'W/t3' contains modified or untracked files, use --force to delete it
exists=yes
== 4 lane removed first, tree has nothing else
lane-removed
status:[]
exists=no
== 5 status codes
 M a.txt
R  d/u.txt
d/t.txt
AM s
?? q
fatal: 'W/t5' contains modified or untracked files, use --force to delete it
exists=yes
-- intent to add
 M a.txt
R  d/u.txt
d/t.txt
 A q
AM s
== 6 modified tracked file appearing after the untracked ones are moved
fatal: 'W/t6' contains modified or untracked files, use --force to delete it
exists=yes
== 7 untracked file hidden by status.showUntrackedFiles=no
status:[?? n]
exists=no
```

## Output of run2.sh

```
== 8 config says no, the removal overrides it
fatal: 'W/t8' contains modified or untracked files, use --force to delete it
file=kept
== 9 rename seen only in the worktree column
 R b.txt
a.txt
== 10 an untracked .gitignore hides a second file
-- before
?? .gitignore
-- after moving what was listed
?? hidden
fatal: 'W/t10' contains modified or untracked files, use --force to delete it
```
