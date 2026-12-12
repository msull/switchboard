#!/bin/sh
# Real `git rebase` in throwaway repos with no committer identity.
set -u
root=$(mktemp -d)
export HOME="$root/home" XDG_CONFIG_HOME="$root/home" GIT_CONFIG_NOSYSTEM=1
unset EMAIL $(env | sed -n 's/^\(GIT_[A-Z_]*\)=.*/\1/p' | grep -v GIT_CONFIG_NOSYSTEM)
mkdir -p "$HOME"
t() { git -c user.name=t -c user.email=t@t "$@"; }
only() { printf '[user]\n\tuseConfigOnly = true\n' > "$HOME/.gitconfig"; }
bare() { : > "$HOME/.gitconfig"; }
# $1 = dir; $2 = clean | conflict | ff
mk() {
  rm -rf "$1"; git init -q -b main "$1"; cd "$1" || exit 1
  echo base > f; git add f; t commit -qm base
  git checkout -qb lane
  if [ "$2" != ff ]; then
    if [ "$2" = conflict ]; then echo lane > f; else echo lane > g; fi
    git add -A; t commit -qm lane
  fi
  git checkout -q main; echo main > f; t commit -qam main; git checkout -q lane
}
report() {
  echo "exit=$1 unmerged=$(git ls-files -u | wc -l | tr -d ' ') rebasing=$( [ -d .git/rebase-merge ] || [ -d .git/rebase-apply ] && echo yes || echo no )"
  grep -E 'identity unknown|^fatal|^error|^CONFLICT' "$root/err" | sed 's/^/  | /'
}
run() { # label kind cfg env... -- args
  label=$1 kind=$2 cfg=$3; shift 3; $cfg; mk "$root/r" "$kind"
  echo "== $label"; env "$@" >"$root/err" 2>&1; report $?
}
git --version
for b in merge apply; do
  R="git rebase --$b main"
  run "$b clean, useConfigOnly" clean only $R
  run "$b conflict, useConfigOnly" conflict only $R
  run "$b fast-forward, useConfigOnly" ff only $R
  run "$b clean, committer env" clean only GIT_COMMITTER_NAME=dispatch GIT_COMMITTER_EMAIL=dispatch@localhost $R
  git log -1 --format='  author=%an <%ae> committer=%cn <%ce>'
done
run "clean, empty config, no useConfigOnly (hostname guess)" clean bare git rebase main
git log -1 --format='  committer=%cn <%ce>' | sed "s/$(hostname)/HOST/"

echo "== git var probe"
only; mk "$root/r" clean
git var GIT_COMMITTER_IDENT >"$root/err" 2>&1; echo "useConfigOnly: exit=$?"; tail -1 "$root/err"
git config user.name n; git var GIT_COMMITTER_IDENT >"$root/err" 2>&1; echo "name only: exit=$?"; tail -1 "$root/err"
git config user.email e@e; git var GIT_COMMITTER_IDENT >/dev/null 2>&1; echo "both: exit=$?"

echo "== seam: empty local user.name/email over a full global identity"
printf '[user]\n\tname = g\n\temail = g@g\n' > "$HOME/.gitconfig"
mk "$root/r" clean; git config user.name ''; git config user.email ''
git var GIT_COMMITTER_IDENT >"$root/err" 2>&1; echo "var: exit=$?"; grep fatal "$root/err"
git rebase main >"$root/err" 2>&1; report $?; git rebase --abort 2>/dev/null
GIT_COMMITTER_NAME=dispatch GIT_COMMITTER_EMAIL=dispatch@localhost git rebase main >"$root/err" 2>&1; echo "with env:"; report $?

echo "== conflicting_commits' calls on a clean pick with no identity"
only; mk "$root/r" clean
git merge-tree --write-tree --name-only main lane >"$root/err" 2>&1; echo "merge-tree exit=$?"
git commit-tree -m x 'main^{tree}' >"$root/err" 2>&1; echo "commit-tree without env exit=$?"
echo "== what abort leaves after an identity failure"
for b in merge apply; do
  only; mk "$root/r" clean
  git rebase --$b main >/dev/null 2>&1
  echo "$b: rebase exit=$? HEAD=$(git rev-parse --abbrev-ref HEAD)"
  git rebase --abort >/dev/null 2>&1
  echo "$b: abort exit=$? HEAD=$(git rev-parse --abbrev-ref HEAD) lane-tip=$(git log -1 --format=%s lane)"
done

echo "== conflict with an identity configured"
for b in merge apply; do
  printf '[user]\n\tname = g\n\temail = g@g\n' > "$HOME/.gitconfig"; mk "$root/r" conflict
  git rebase --$b main >"$root/err" 2>&1; rc=$?; echo "$b:"; report $rc
done

rm -rf "$root"
