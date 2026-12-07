#!/usr/bin/env bash
# Usage: run.sh <owner>/<new-scratch-repo>. Creates a private repository,
# opens one pull request with three workflows, and samples what
# `gh pr checks`, check-runs and the workflow-run list say.
set -uo pipefail
R=$1
now() { python3 -I -c 'import datetime as d;print(d.datetime.now(d.timezone.utc).strftime("%H:%M:%S.%f")[:12])'; }
put() { gh api -X PUT "repos/$R/contents/$1" -f message="add $1" -f branch="$2" -f content="$(printf '%b' "$3" | base64)" --silent; }

gh repo create "$R" --private --add-readme >/dev/null
sleep 3
head='on: pull_request\njobs:\n'
put .github/workflows/fast.yml main "name: Fast\n${head}  quick:\n    runs-on: ubuntu-latest\n    steps:\n      - run: 'true'\n"
put .github/workflows/stuck.yml main "name: Stuck\n${head}  stuck:\n    runs-on: [self-hosted, no-such-runner]\n    steps:\n      - run: 'true'\n"
put .github/workflows/chain.yml main "name: Chain\n${head}  first:\n    runs-on: ubuntu-latest\n    steps:\n      - run: sleep 40\n  later:\n    needs: first\n    runs-on: ubuntu-latest\n    steps:\n      - run: 'true'\n"
sha=$(gh api "repos/$R/git/ref/heads/main" --jq .object.sha)
gh api "repos/$R/git/refs" -f ref=refs/heads/topic -f sha="$sha" --silent
put change.txt topic 'x\n'
H=$(gh api "repos/$R/git/ref/heads/topic" --jq .object.sha)
gh pr create --repo "$R" --head topic --base main --title spike --body spike >/dev/null
echo "$(now) pr opened"

sample() {
  echo "== $(now) $1"
  echo -n " pr-checks: "; gh pr checks 1 --repo "$R" --json name,bucket,state --jq '[.[]|"\(.name)=\(.state)/\(.bucket)"]|sort|join(" ")' 2>&1
  echo -n " check-runs: "; gh api "repos/$R/commits/$H/check-runs?per_page=100" --jq '"total=\(.total_count) "+([.check_runs[]|"\(.name)=\(.status)/\(.conclusion)"]|sort|join(" "))'
  echo -n " runs: "; gh api "repos/$R/actions/runs?head_sha=$H" --jq '[.workflow_runs[]|"\(.name)=\(.status)/\(.conclusion)#\(.run_attempt)"]|sort|join(" ")'
}
for i in $(seq 1 8); do sample "after open"; done
sleep 20; sample "chain first running"
sleep 60; sample "chain done, stuck queued"
id=$(gh api "repos/$R/actions/runs?head_sha=$H" --jq '.workflow_runs[]|select(.name=="Stuck").id')
echo "$(now) cancel"; gh run cancel "$id" --repo "$R" >/dev/null
sleep 20; sample "after cancel"
for n in 1 2 3; do
  echo "$(now) rerun $n --failed"; gh run rerun "$id" --failed --repo "$R"
  for i in $(seq 1 7); do sample "rerun $n"; done
  gh run cancel "$id" --repo "$R" >/dev/null; sleep 20; sample "cancelled again $n"
done
echo "head $H run $id"
