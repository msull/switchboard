#!/bin/sh
# usage: run.sh   (works in a fresh temp directory; touches nothing else)
set -eu
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
git --version
q() { git "$@" >/dev/null 2>&1; }
c() { echo "$2" >"$1"; q add "$1"; q commit -m "$3"; }          # file content message
subjects() { git log --format=%s "$1" | tr '\n' ',' ; }
fresh() { rm -rf "$W/o" "$W/w" "$W/c"; q init --bare -b main "$W/o"; q clone "$W/o" "$W/w"; cd "$W/w"; q checkout -b main; c a.txt one init; q push origin main; }

echo "== A: a branch pushed after the clone"
fresh; q clone "$W/o" "$W/c"
q checkout -b base; c b.txt b1 B1; q push origin base
if git -C "$W/c" worktree add "$W/t0" -b t0 origin/base 2>"$W/err" >/dev/null; then echo "no fetch: cut"; else echo "no fetch: $(grep fatal "$W/err")"; fi
git -C "$W/c" fetch --quiet --prune origin
git -C "$W/c" worktree add "$W/t1" -b t1 origin/base >/dev/null 2>&1 && echo "after fetch --prune: cut at $(git -C "$W/t1" log -1 --format=%s)"

# scenario setup: base branch with two commits, ticket cut at it with one commit T1
setup() { # $1: shape of the base's two commits
  fresh; q checkout -b base
  case $1 in
    one)   c b.txt b1 B1 ;;
    files) c b.txt b1 B1; c d.txt d1 B2 ;;
    same)  c b.txt b1 B1; c b.txt b2 B2 ;;
  esac
  q push origin base; CUT=$(git rev-parse HEAD)
  q checkout -b ticket; c t.txt t1 T1
}
report() { # $1 label, $2 onto, rest: rebase args
  label=$1; onto=$2; shift 2
  q checkout -B probe ticket
  if git rebase "$@" >/dev/null 2>&1; then
    echo "  $label: ok; $onto..head = [$(subjects "$onto"..probe)]"
  else
    echo "  $label: CONFLICT in $(git diff --name-only --diff-filter=U | tr '\n' ' ')"; q rebase --abort
  fi
  q checkout ticket
}
for method in squash merge rebase; do
  for shape in one files same; do
    echo "== B: base commits=$shape, merged by $method"
    setup $shape
    q checkout main; c m.txt m M1
    case $method in
      squash) q merge --squash base; q commit -m SQUASH ;;
      merge)  q merge --no-ff base -m MERGE ;;
      rebase) q cherry-pick main..base; GIT_COMMITTER_DATE='2030-01-01T00:00:00Z' q commit --amend --no-edit ;;
    esac
    q checkout ticket
    echo "  before bring-up: main..ticket = [$(subjects main..ticket)] cut..ticket = [$(subjects $CUT..ticket)]"
    echo "  three-dot main...ticket files = [$(git diff --name-only main...ticket | tr '\n' ' ')]"
    report "git rebase main" main main
    report "git rebase --onto main <cut>" main --onto main $CUT
  done
done

echo "== C: base gained a commit (B3, rewriting b.txt) the ticket never had, then squashed"
setup files; q checkout base; c b.txt b3 B3; q checkout main; q merge --squash base; q commit -m SQUASH; q checkout ticket
report "git rebase main" main main
report "git rebase --onto main <cut>" main --onto main $CUT

for how in amend drop; do
  echo "== D: base force-pushed ($how)"
  setup files; q checkout base
  case $how in
    amend) echo d2 >d.txt; q add d.txt; q commit --amend -m B2x ;;
    drop)  q reset --hard HEAD~1 ;;
  esac
  q push -f origin base; q checkout ticket; q fetch origin
  if git merge-base --is-ancestor $CUT origin/base; then echo "  cut is ancestor of new base"; else echo "  cut is NOT an ancestor of new base (merge-base --is-ancestor exits 1)"; fi
  echo "  rev-list HEAD..origin/base count = $(git rev-list --count HEAD..origin/base)"
  report "git rebase origin/base" origin/base origin/base
  report "git rebase --onto origin/base <cut>" origin/base --onto origin/base $CUT
done
