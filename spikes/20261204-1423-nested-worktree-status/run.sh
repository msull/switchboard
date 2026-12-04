#!/bin/sh
# Usage: run.sh   (builds a throwaway repo in a fresh temp dir)
set -eu
T=$(mktemp -d); cd "$T"
git --version
git init -q -b main root && cd root
git config user.email a@b.c; git config user.name t
echo x > a.txt; git add a.txt; git commit -qm one
git worktree add -q --detach lane-a HEAD
git worktree add -q --detach lane-b HEAD
echo "dirty" > lane-b/f.txt; mkdir -p lane-b/sub; echo y > lane-b/sub/g.txt
echo "== lane-a status (clean) =="; git -C lane-a status --porcelain=v1 -z --untracked-files=all | tr '\0' '\n'
echo "== lane-b status (untracked files) =="; git -C lane-b status --porcelain=v1 -z --untracked-files=all | tr '\0' '\n'
echo "== root status -uall =="; git status --porcelain=v1 -z --untracked-files=all | tr '\0' '\n'
echo "== root status, lane-a clean only, lane-b removed from view =="; git status --porcelain=v1 --untracked-files=all -- . ':!lane-b' | cat
rm -rf "$T"
