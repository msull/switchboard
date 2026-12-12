#!/bin/sh
# What of a folded commit survives the bring-up's rebase. Run from anywhere.
set -u
d=$(mktemp -d); cd "$d" || exit 1
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_EDITOR=true
export GIT_COMMITTER_NAME=c GIT_COMMITTER_EMAIL=c@example.invalid
git init -q -b main r; cd r || exit 1
git config user.name c; git config user.email c@example.invalid
printf 'one\n' > f; git add f; git commit -qm base
# A': written as `replay` writes it (commit-tree -F -, fixed author date).
git checkout -q -b topic
printf 'topic\n' > f; git add f
A=$(printf 'Plan subject (#1)\n\nbody line\n' | GIT_AUTHOR_NAME=a GIT_AUTHOR_EMAIL=a@example.invalid \
    GIT_AUTHOR_DATE='1700000000 -0800' git commit-tree "$(git write-tree)" -p main -F -)
git reset -q --hard "$A"
printf 'x\n' > g; git add g; git commit -qm 'rerun commit B'
show() { echo "$1"; git log --reverse --date=raw --format='  %h %an <%ae> %ad | %s' main..HEAD
  echo "  oldest body: $(git log -1 --format=%B "$(git rev-list --reverse main..HEAD | head -1)" | tr '\n' '/')"; }
show 'before (A = the folded commit)'
git checkout -q main; echo m > m; git add m; git commit -qm 'base moves, clean'; git checkout -q topic
git rebase -q --merge --no-rerere-autoupdate main 2>&1; show 'after a clean rebase'
git checkout -q main; printf 'main\n' > f; git commit -qam 'base moves, conflicting'; git checkout -q topic
git rebase --merge --no-rerere-autoupdate main >/dev/null 2>&1; echo "conflict rebase exit: $?"
printf 'resolved\n' > f; git add f; git rebase --continue >/dev/null 2>&1; echo "continue exit: $?"
show 'after a resolved conflict'
echo "old A still readable by sha: $(git log -1 --date=raw --format='%ad | %s' "$A")"
git reset -q --hard HEAD~1; git commit -q --amend -m 'reworded by hand'; show 'after commit --amend -m'
git reflog expire --expire=now --all; git gc -q --prune=now; echo "old A after expire+prune: $(git cat-file -t "$A" 2>&1)"
git --version
rm -rf "$d"
