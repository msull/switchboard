#!/bin/sh
# Usage: sh run.sh   (makes and removes its own scratch repository under $TMPDIR)
set -u
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=s GIT_AUTHOR_EMAIL=s@example.invalid GIT_COMMITTER_NAME=s GIT_COMMITTER_EMAIL=s@example.invalid
W=$(mktemp -d "${TMPDIR:-/tmp}/untracked.XXXXXX"); cd "$W" || exit 1
git --version
mk() { git init -q -b main "$1"; ( cd "$1" && printf 'ig/\n*.log\n' > .gitignore && echo a > a.txt && mkdir d && echo t > d/t.txt && git add -A && git commit -qm i ); }
st() { git -C "$1" status --porcelain=v1 -z --untracked-files=all | tr '\0' '\n'; }
rmw() { git -C repo worktree remove "$W/$1" 2>&1 | sed "s|$W|W|g"; echo "exists=$(test -e "$1" && echo yes || echo no)"; }
mk repo; mk lanerepo

echo '== 1 ignored only'
git -C repo worktree add -q "$W/t1" -b b1
mkdir t1/ig; echo x > t1/ig/f; echo y > t1/x.log
echo "status:[$(st t1)]"; rmw t1

echo '== 2 untracked: file, new dir, symlink, dangling link, empty dir, fifo, newline name; ignored beside'
git -C repo worktree add -q "$W/t2" -b b2
echo n > t2/notes.txt; mkdir -p t2/new/deep; echo n > t2/new/deep/f; echo i > t2/new/x.log
ln -s a.txt t2/link; ln -s /nonexistent t2/dangling; mkdir t2/empty; mkfifo t2/pipe; echo n > "t2/two
lines"; echo n > t2/d/extra
st t2; rmw t2
echo '-- move exactly the listed paths out, then remove'
mkdir keep
git -C t2 status --porcelain=v1 -z --untracked-files=all | perl -0 -ne 'chomp; print substr($_,3), "\0"' |
  (cd t2 && xargs -0 -I{} sh -c 'mkdir -p "$1/$(dirname "$2")" && mv "$2" "$1/$2"' _ "$W/keep" {})
echo "status:[$(st t2)]"; rmw t2; (cd keep && find . ! -type d | sort)

echo '== 3 nested repositories in a tree'
git -C repo worktree add -q "$W/t3" -b b3
git -C lanerepo worktree add -q "$W/t3/lane" -b l1
echo '-- clean linked worktree as lane'; st t3
echo u > t3/lane/u.txt; echo '-- lane has an untracked file: tree, then lane'; st t3; echo ..; st t3/lane
git init -q t3/scratch; echo s > t3/scratch/s; echo '-- plus a plain git init with a file'; st t3
git init -q t3/scratch2; ( cd t3/scratch2 && git commit -qm e --allow-empty && echo s > s ); echo '-- plus a repo with a commit'; st t3
rmw t3

echo '== 4 lane removed first, tree has nothing else'
git -C repo worktree add -q "$W/t4" -b b4
git -C lanerepo worktree add -q "$W/t4/lane" -b l2
echo u > t4/lane/u.txt; mv t4/lane/u.txt keep/lane-u.txt
git -C lanerepo worktree remove "$W/t4/lane" && echo lane-removed; echo "status:[$(st t4)]"; rmw t4

echo '== 5 status codes'
git -C repo worktree add -q "$W/t5" -b b5
( cd t5 && echo m >> a.txt && git mv d/t.txt d/u.txt && echo n > s && git add s && echo m >> s && echo q > q )
git -C t5 status --porcelain=v1 -z --untracked-files=all | tr '\0' '\n'; rmw t5
echo '-- intent to add'; git -C t5 add -N q; st t5

echo '== 6 modified tracked file appearing after the untracked ones are moved'
git -C repo worktree add -q "$W/t6" -b b6
echo n > t6/n; mv t6/n keep/n6; echo late >> t6/a.txt; rmw t6

echo '== 7 untracked file hidden by status.showUntrackedFiles=no'
git -C repo worktree add -q "$W/t7" -b b7
git -C repo config status.showUntrackedFiles no; echo n > t7/n; echo "status:[$(st t7)]"; rmw t7

cd / && rm -rf "$W"
