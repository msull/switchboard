Question: What do `gh pr checks`, check-runs and the workflow-run list report for a second workflow's job that is queued, cancelled, rerun, or behind `needs`?
Answer: Queued reads pending and cancelled reads `cancel`, but for about 1 to 3 s after `gh run rerun --failed` the job is missing from `gh pr checks` and from check-runs (`filter=latest`) while every other check is green, and a `needs` job has no check run until its dependency ends; in both cases the workflow-run list for the head still showed that workflow not green.

# Rerun window

Run 2026-12-07 with gh 2.103.2 against a private scratch repository,
`msull/scratch-pr-checks-20261207-2020` (archived afterwards; it can be
deleted). Three `pull_request` workflows: `Fast` (one job), `Stuck` (a
job on a runner label nobody has) and `Chain` (`later` needs `first`).

## Commands

```sh
./run.sh msull/scratch-pr-checks-20261207-2020      # output.txt
./window.sh <repo> <head sha> <cancelled run id>    # window.txt
```

## Output

First push (output.txt): no checks at all for about 7 s, then three
queued check runs; the run list was still empty in that sample.
`later` was absent while `first` ran, with `Chain=in_progress`:

```
pr-checks: first=IN_PROGRESS/pending quick=SUCCESS/pass stuck=QUEUED/pending
runs: Chain=in_progress/null#1 Fast=completed/success#1 Stuck=queued/null#1
```

Cancelled: `stuck=CANCELLED/cancel`, check run `completed/cancelled`.

Straight after `gh run rerun --failed` (3 of 3 in run.sh):

```
pr-checks: first=SUCCESS/pass later=SUCCESS/pass quick=SUCCESS/pass
check-runs: total=3 first=completed/success later=completed/success quick=completed/success
runs: Chain=completed/success#1 Fast=completed/success#1 Stuck=queued/null#2
```

In rerun 3 the run list still read `Stuck=completed/cancelled#3` in
that first sample. In no sample, in run.sh or window.sh, did the run
list drop `Stuck` or show it successful.

window.txt (3 more reruns): `filter=latest` was empty for `stuck` while
`filter=all` still listed the earlier cancelled check runs.

## Recommendation

A pass needs both reads at the head: check runs, and the workflow runs
(`actions/runs?head_sha=`), with any run not completed counted as
pending. Check runs alone, from either `gh pr checks` or the endpoint,
pass inside the window.

Not measured: a GitHub-hosted job's window length, and
`startup_failure`.
