#!/bin/sh
# Usage: sh run2.sh   (follow-ups: the config override, second-column renames, an untracked .gitignore)
set -u
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=s GIT_AUTHOR_EMAIL=s@example.invalid GIT_COMMITTER_NAME=s GIT_COMMITTER_EMAIL=s@example.invalid
W=$(mktemp -d "${TMPDIR:-/tmp}/untracked.XXXXXX"); cd "$W" || exit 1
git init -q -b main repo; ( cd repo && printf 'one\ntwo\nthree\n' > a.txt && git add -A && git commit -qm i )
st() { git -C "$1" status --porcelain=v1 -z --untracked-files=all | tr '\0' '\n'; }
echo '== 8 config says no, the removal overrides it'
git -C repo worktree add -q "$W/t8" -b b8; git -C repo config status.showUntrackedFiles no; echo n > t8/n
git -C repo -c status.showUntrackedFiles=normal worktree remove "$W/t8" 2>&1 | sed "s|$W|W|g"; echo "file=$(test -e t8/n && echo kept || echo gone)"
git -C repo config --unset status.showUntrackedFiles
echo '== 9 rename seen only in the worktree column'
git -C repo worktree add -q "$W/t9" -b b9; mv t9/a.txt t9/b.txt; git -C t9 add -N b.txt; st t9
echo '== 10 an untracked .gitignore hides a second file'
git -C repo worktree add -q "$W/t10" -b b10; echo hidden > t10/.gitignore; echo s > t10/hidden
echo '-- before'; st t10; mv t10/.gitignore "$W/gi"; echo '-- after moving what was listed'; st t10
git -C repo worktree remove "$W/t10" 2>&1 | sed "s|$W|W|g"
cd / && rm -rf "$W"
