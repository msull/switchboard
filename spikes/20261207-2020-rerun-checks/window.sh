#!/usr/bin/env bash
# Usage: window.sh <owner>/<repo> <head sha> <cancelled run id>. Run after
# run.sh: reruns the cancelled run and reads every list in one burst.
R=$1 H=$2 id=$3
show() {
  echo "== $(date -u +%T) $1"
  for f in latest all; do echo -n " filter=$f: "; gh api "repos/$R/commits/$H/check-runs?filter=$f&per_page=100" --jq '[.check_runs[]|select(.name=="stuck")|"\(.id)=\(.status)/\(.conclusion)"]|join(" ")'; done
  echo -n " runs: "; gh api "repos/$R/actions/runs?head_sha=$H" --jq '[.workflow_runs[]|select(.name=="Stuck")|"\(.status)/\(.conclusion)#\(.run_attempt)"]|join(" ")'
}
for n in 1 2 3; do
  gh run rerun "$id" --failed --repo "$R"; show "rerun $n"; show "rerun $n +1"; show "rerun $n +2"
  gh run cancel "$id" --repo "$R" >/dev/null; sleep 20
done
