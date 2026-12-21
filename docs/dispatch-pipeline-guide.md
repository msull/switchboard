# Writing a pipeline file

This guide builds a Dispatch pipeline file one step at a time. It
starts with a single repository and ends with a project of several
repositories that share a deploy stack. It is written for the owner
and for a supervisor the owner asks to manage a pipeline file. Each
step brings in options where they first pay off. For each option it
says what the option buys, what it costs, and what goes wrong without
it. The design record for every topic is in
[`dispatch.md`](dispatch.md); this guide links to it rather than
repeating it. The key-by-key reference is
[The pipeline file](dispatch.md#the-pipeline-file).

**Where the file lives.** It is `pipelines/<project>.toml` in
Dispatch's data directory; Dispatch reads no other copy. A repository
may keep the file to install from, as this one does at
`pipelines/Switchboard.toml`, copied into the data directory on each
Mac that runs the project (a pipeline that names a client stays in a
private place). A project that also
reviews other people's pull requests has a second file,
`pipelines/<project>.pr.toml` (step 7). When a ticket is taken, it
keeps a frozen copy of the file and runs from that copy on every pass.
An edit to the live file therefore reaches tickets taken afterwards,
and a running ticket only after `dispatch restart <ticket>`, which
swaps a fresh copy in. Step 8 lists the few keys that are read live.

**Checking a file.** Run `dispatch check <project>` after every edit.
It reads `pipelines/<project>.toml` and `pipelines/<project>.pr.toml`,
whichever exist (or one file, given a path), applies every rule a
`take` applies, and prints each problem it finds; it exits 1 if any is
an error and changes nothing. A key the parser does not know is a
warning, since a take ignores it silently. Two limits: a TOML syntax
or type error stops the parse, so it is the one problem reported until
it is fixed; and a take also refuses a worktree root holding a
character a shell would split on, which depends on the machine the
runner is on, so `check` leaves it to the take. Every block
in this guide is parsed and validated by a test
(`every_block_in_the_pipeline_guide_is_a_pipeline_the_parser_knows`
in `dispatch/src/pipeline.rs`), which also refuses a key the parser
would silently ignore. A block marked `toml` is a whole file. A block
marked `toml fragment` is an excerpt, and the test merges it into the
whole file above it.

## 1. The minimum

One repository, issues from GitHub, and the stages from an issue to a
merged pull request: investigate, plan, review the plan, implement,
open the pull request, wait for CI, wait for the merge.

```toml
version = 1

[project]
name = "Switchboard"
repo = "git@github.com:msull/switchboard.git"
base = "main"
space = "Dispatch · Switchboard"

[source]
kind = "github"
repo = "msull/switchboard"
label = "dispatch"

[[lanes]]
name = "repo"
path = "."
setup = ["cargo", "fetch", "--locked"]

[operators.investigator]
kind = "claude"
guidance = "Read CLAUDE.md first. Name the files the issue touches, with line numbers. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Write the plan as docs/design.md sections are written: the record, the actions and effects, the UI, the tests."

[operators.reviewer]
kind = "claude"
guidance = "Hold the plan to the hard rules in CLAUDE.md."

[operators.reviewer.review]
reviewer = "claude"
review_first = "Review the plan at {plan} for the repository at {worktree}. Write numbered objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan}. Reply to each point at {feedback}. If you are satisfied, write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. Edit the copy at {plan} and only that file, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the finalized plan on the branch. Commit messages carry no tool attribution."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nInvestigate and write your findings to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }

[[stages]]
name = "plan"
operator = "planner"
context = "each"
writes = ["plan"]
prompt = "Using the investigation at {inputs.notes}, write a plan for issue #{issue.number} to {plan}."

[[stages]]
name = "review"
review = "reviewer"
context = "each"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "The plan at {inputs.plan} is final. Implement it on branch {branch}, commit, and write your notes to {notes}. Do not push."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "cargo fmt --all -- --check && cargo clippy --locked --workspace --all-targets -- -D warnings && cargo test --locked --workspace"] }

[[stages]]
name = "pr"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Push {branch} and open a pull request against {base.branch} with gh (gh pr create --base {base.branch}). Write its number to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && git fetch -q origin && test \"$(git rev-parse HEAD)\" = \"$(git rev-parse \"origin/$DISPATCH_BRANCH\")\""] }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }
```

**`version = 1`** is the only version there is. Any other number is
refused.

**`[project]`.**

- `name` is the project's name on the command line
  (`dispatch take Switchboard 42`).
- `repo` is the repository's URL. Dispatch keeps its own clone of it
  under its data directory and fetches before every cut. Each ticket
  works in a worktree of that clone, so your own checkout is never
  touched. The first clone, of this repository and of each lane's,
  cannot prompt: over ssh the key must be usable from an agent or a
  keychain (an `SSH_ASKPASS` program is not asked) and the host already
  known, and over https git needs a credential helper or an askpass
  program. Otherwise the first ticket parks with git's reason.
- `base` is the branch tickets branch from (default `main`), and
  `remote` names the remote (default `origin`).
- `space` is the Switchboard workspace every ticket's project goes
  in. It is required.

**`[source]`** says where tickets come from. `kind = "github"` with
`repo` reads issues from GitHub. `label` is required: it names the
label that marks an issue as handed over, for you and for a
supervisor. Dispatch itself takes an issue only when `dispatch take`
names it, and it never edits labels.

**`[[lanes]]`** are the places a ticket works. A single repository has
one lane at `path = "."`. `setup` runs once in each new worktree,
before the first stage that serves the lane or runs in it, and
finishes before that stage's `before`, `serve` or agent starts. A
`root` or `joined` stage sets up every chosen lane, or every lane
before the `lanes` decision has chosen any, so an investigator in the
ticket's tree finds each lane installed; name the lane trees in its
prompt (`{project.root}` plus each lane's `path`). It buys a tree
that is ready to build when the agent starts. Without it, the first
agent spends its turn fetching dependencies, and the gate may fail on
a cold cache. A setup that fails parks the ticket. Make it safe to
run twice: a restart that changed it runs it again.

**`[operators.<name>]`** are the agents. `kind = "claude"` is Claude
Code, whose Stop is the signal that an attempt finished. `guidance`
opens every prompt the operator gets. It is the place for what holds
across the operator's stages, such as which files to read first and
what not to do. Guidance is advisory: nothing stops an agent from
ignoring it. `args` are extra flags for its command line, and may name
the fields a prompt may; see
[Filling an operator's args](#filling-an-operators-args).

**The plan review** is a workflow stage. It names a `review` operator,
not an `operator`. That operator carries a `[operators.<name>.review]`
table, which is a whole Switchboard review definition: the reviewer's
kind, the templates for each turn, and a `cap` on rounds. The stage's
`subject` is the artifact under review, and some earlier stage must
write it. The `review-finalized` gate passes when the review run is
finalized, which is the `finalize` decision unless its dial says
`auto` (step 8). See
[Stage semantics](dispatch.md#stage-semantics) for why a review works
on a copy.

**Contexts.** `context = "root"` runs once for the ticket, in the root
of its tree. `context = "each"` runs once in every lane the ticket
chose. With one lane the two run in the same directory, but they are
not the same. A stage that reads `{branch}` or holds a lane's commits
belongs in `each`, so that a second lane needs no rewrite. A stage that
looks across the whole project, such as an investigation, belongs in
`root`.

**The `lanes` stage** asks which lanes the ticket needs. With one lane
it passes without a question. It costs nothing here, and keeping it
means a second lane needs no new stage.

**Artifacts.** `writes = ["notes"]` names files the stage leaves. Each
name expands in the prompt to a path (`{notes}`), fresh for every
attempt. A later stage reads one as `{inputs.notes}`. Two stages may
write the same name. The reader gets the newest, from its own lane or
from a stage that runs in one context.

**Gates.** An agent stage without a `gate` is done when the agent
stops and its artifacts have settled. A command gate adds a check:
`in = "lane"` runs the argv in the lane's tree after the agent stops,
and only exit 0 completes the stage. Without one, an implementer that
stops with failing tests completes the stage anyway. The command sees
`DISPATCH_BRANCH`, `DISPATCH_TREE` and the rest listed under
[The pipeline file](dispatch.md#the-pipeline-file). The `pr` stage's
gate checks that the branch was pushed as it stands, so `ready` never
reads a pull request whose head is older than the tree.

**The external gates.** `pr-checks` waits for the pull request's checks
at the branch head. Pending is waiting, not failure. Green at an older
head is not green. `pr-merged` waits for the provider to report the
merge. It never merges anything itself. While it waits, its decision
(`merge` here) is pending, so the ticket reads as waiting on you. See
[PR checks and merges](dispatch.md#pr-checks-and-merges).

**A project that is not a repository.** `[project] root = "/path"`
in place of `repo` works in that directory as it is, with no clone and
no branch per ticket. `[source] kind = "task-file"` with `path` and
`marker` names the lines of a file that carry the marker as its
tickets, and `kind = "manual"` a ticket typed on the command line with
`dispatch take <project> --title <text> --body <text> [--key <id>]
[--lane <name>]...` (see
[Tickets typed in](dispatch.md#tickets-typed-in)). Nothing takes a
ticket from a task file yet. That shape also gives up code review
(step 2) and `without_lane` (step 4), both of which need a clone.
[Pipeline: PTA](dispatch.md#pipeline-pta) is the worked example.

## 2. Code review

The plan was reviewed, but the code was not. A code review stage
between `implement` and `pr` puts reviewers on the branch, at once, in
rounds. A fresh agent addresses their points after each round, until
no point is open or the cap is reached.

A reviewer may be an agent or local tooling. A `kind = "command"`
operator runs its argv in the lane. Exit 0 means nothing to report.
Exit 1 with output means findings, and the output is the feedback. Any
other exit is a failure.

```toml fragment
[operators.lint]
kind = "command"
argv = ["sh", "-c", "cargo clippy --locked --workspace --all-targets --message-format short -- -D warnings 2>&1 || exit 1"]
```

A command reviewer costs no tokens and never misses what it checks.
It is only worth having when its findings are something the implement
gate does not already fail on, such as a stricter lint run as advice.

The stage, with the operators it names, is in the whole file at the
end of this step:

```toml fragment
[operators.correctness]
kind = "claude"
guidance = "Review the branch for correctness only: logic that does not do what the plan says, an effect that runs twice or never."

[operators.style]
kind = "claude"
guidance = "Review the branch against CLAUDE.md's Style section. Start every point with style:."

[operators.fixer]
kind = "claude"
guidance = "Address one round of review points on the branch. For each point, fix it or say in your response why not."
```

- **`reviewers`** lists the operators that review each round, at once.
  Each reviewer you add is another session per round. A reviewer
  named `style`, or a point that starts with `style:`, counts as
  wording. That matters for `style_rounds`.
- **`implementer`** is the operator that addresses a round's points. It
  is a fresh session each round, and it must be `claude`.
- **`cap`** is the number of review passes (default 3) before the
  points left become a `review-cap` question: accept, one more pass,
  or park. A higher cap spends more rounds before you are asked.
- **`style_rounds`** (default 2) is the round from which a round whose
  open points are all wording converges without a fix pass. Without
  it, a reviewer that always finds a word to change keeps the stage
  going until the cap. It is read from the live file every round, so
  an edit reaches a running review without a restart. Every other key
  of the stage, `commits` included, comes from the ticket's copy.
- **`commits`** is what happens to the branch's commits as the stage
  completes. `keep` (the default) leaves them as made. `fold` folds
  each fix round into the commit it amends. `one` squashes the branch
  into one commit with the implementation commit's message, not a
  plan's or a spike's. The tree is unchanged either way, so the checks
  do not run again. After a rerun or a new review pass, the commit an
  earlier `one` squash left keeps leading, across a bring-up too: later
  commits fold under it and their messages are dropped, except a
  `squash!` commit's body. To correct only the message while `try` is
  waiting, run `git commit --amend --only` in the ticket's tree and
  answer `proceed`: no implement or review pass runs. The pending
  question still shows the old subject. The amend keeps the author, so
  a later rerun keeps the new message. A pipeline of other people's
  pull requests refuses anything but `keep`. After `one`, the agent
  stage right after the review refuses to start on a branch of more
  than one commit (`rerun | park`, each commit listed). A stage before
  the review that says `keeps_commit = true` keeps its commit through
  a `fold` and raises that limit by one; it needs `fold`, not `one`.
- **`gate = { kind = "command", like = "implement" }`** runs
  `implement`'s command for the context's lane. It works on an agent
  stage, a gate-only stage and a review stage. Agent and gate-only
  stages always run it. A review runs it at the head it accepted, and
  reuses `implement`'s passing result at that same clean head rather
  than run it again. `argv` and `per_lane` beside `like` are ignored,
  and `dispatch check` warns about them.
- **`review-code = "auto"`** in `[policy] decisions` starts each fix
  pass without asking. With the default `ask`, every round with open
  points is a question. `auto` pairs with `style_rounds`: rounds go
  on unasked until only wording is left, and then they stop.

The question lists the open points by number. A note on `fix` is the
fix pass's scope: `dispatch decide <ticket> <id> fix --note "take
points 1 and 3; skip the rest"` gives the fixer only those points, and
the note opens its prompt. The points left out are closed, listed in
the next round under "Left out by the fix note". A note in doubt ("1
and 3 or maybe 2") passes every point and still reaches the fixer
verbatim. `decide`, `show`, the `answered` event and the ticket page
say which points the note selected, or that all were passed. A note
that names no number at all ("only the error handling points") lets the
fixer answer a point it leaves out `- <id>: skipped <the note's words,
and why they cover it>`; with a reason the point is closed, and the
next review or `rerun` question, `summary.md` and `dispatch show` list
it. Ask for it by id in a later `fix` or `more` note ("also fix
r1/lint-2") to send it back. On a ticket of someone else's pull
requests, a fix commit that touches a file the review did not read
fails the round, naming
the file, unless the note names it ("also update CHANGELOG.md"); the
question offers `accept` to keep the commit. Dispatch never resets it:
to undo it, reset the branch yourself and answer `rerun`.

**`budget_usd`** on an operator is meant as a budget per ticket across
that operator's attempts, priced by `[policy] rates` (step 8).
Budgets are not built yet: `budget_usd` parses and nothing reads it,
so it stops or asks nothing today; set it only as a record of intent.
`rates` already prices `dispatch report`'s estimate.
[Budget](dispatch.md#budget) is the design.

```toml
version = 1

[project]
name = "Switchboard"
repo = "git@github.com:msull/switchboard.git"
base = "main"
space = "Dispatch · Switchboard"

[source]
kind = "github"
repo = "msull/switchboard"
label = "dispatch"

[[lanes]]
name = "repo"
path = "."
setup = ["cargo", "fetch", "--locked"]

[operators.investigator]
kind = "claude"
guidance = "Read CLAUDE.md first. Name the files the issue touches, with line numbers. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Write the plan as docs/design.md sections are written: the record, the actions and effects, the UI, the tests."

[operators.reviewer]
kind = "claude"
guidance = "Hold the plan to the hard rules in CLAUDE.md."

[operators.reviewer.review]
reviewer = "claude"
review_first = "Review the plan at {plan} for the repository at {worktree}. Write numbered objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan}. Reply to each point at {feedback}. If you are satisfied, write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. Edit the copy at {plan} and only that file, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the finalized plan on the branch. Commit messages carry no tool attribution."
budget_usd = 20.0

[operators.correctness]
kind = "claude"
guidance = "Review the branch for correctness only: logic that does not do what the plan says, an effect that runs twice or never."

[operators.style]
kind = "claude"
guidance = "Review the branch against CLAUDE.md's Style section. Start every point with style:."

[operators.lint]
kind = "command"
argv = ["sh", "-c", "cargo clippy --locked --workspace --all-targets --message-format short -- -D warnings 2>&1 || exit 1"]

[operators.fixer]
kind = "claude"
guidance = "Address one round of review points on the branch. For each point, fix it or say in your response why not."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nInvestigate and write your findings to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }

[[stages]]
name = "plan"
operator = "planner"
context = "each"
writes = ["plan"]
prompt = "Using the investigation at {inputs.notes}, write a plan for issue #{issue.number} to {plan}."

[[stages]]
name = "review"
review = "reviewer"
context = "each"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "The plan at {inputs.plan} is final. Implement it on branch {branch}, commit, and write your notes to {notes}. Do not push."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "cargo fmt --all -- --check && cargo clippy --locked --workspace --all-targets -- -D warnings && cargo test --locked --workspace"] }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["correctness", "style", "lint"]
implementer = "fixer"
cap = 3
style_rounds = 2
commits = "fold"
gate = { kind = "command", like = "implement" }

[[stages]]
name = "pr"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Push {branch} and open a pull request against {base.branch} with gh (gh pr create --base {base.branch}). Write its number to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && git fetch -q origin && test \"$(git rev-parse HEAD)\" = \"$(git rev-parse \"origin/$DISPATCH_BRANCH\")\""] }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }

[policy]
rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.50, 4.0, 0.10], "claude-opus-5-5" = [4.0, 20.0, 5.0, 8.0, 0.20] }
decisions = { lanes = "auto", finalize = "ask", review-code = "auto" }
```

Publishing only after review (`pr` after `review-code`) buys one CI run
per ticket, and no pull request ever shows unreviewed code. See
[The code review stage](dispatch.md#the-code-review-stage) for rounds,
carried points and the resolution review.

## 3. Several repositories

From here on the example is Orchard: a planning workspace whose issues
live in `example-org/orchard-workspace`, with three application
repositories nested under it. They are a backend (integration branch
`main`), a frontend (`dev`) and an admin frontend (`master`).
[Pipeline: Orchard](dispatch.md#pipeline-orchard) has the facts it was
shaped by.

```toml
version = 1

[project]
name = "Orchard"
repo = "git@github.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "github"
repo = "example-org/orchard-workspace"
label = "dispatch"
lane_hints = { "area:backend" = "backend", "area:frontend" = "frontend", "area:admin" = "admin" }

[[lanes]]
name = "backend"
path = "orchard-backend"
repo = "git@bitbucket.org:example-co/orchard-backend.git"
base = "main"
setup = ["uv", "sync"]

[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]

[[lanes]]
name = "admin"
path = "orchard-admin"
repo = "git@bitbucket.org:example-co/orchard-admin.git"
base = "master"
setup = ["npm", "ci", "--legacy-peer-deps"]

[operators.investigator]
kind = "claude"
guidance = "Read the root CLAUDE.md and each repository's CLAUDE.md. Name the files, endpoints and screens the issue touches, and say which lanes it needs and why. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Plan per lane: the change, the tests, and the changelog entry."

[operators.reviewer]
kind = "codex"
guidance = "Hold the plan to guides/COLLABORATION_GUIDE.md."

[operators.reviewer.review]
reviewer = "codex"
review_first = "The plan at {plan} is for the repository at {worktree}. Check that the backend and frontend halves agree on the API. Write objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan}. Reply at {feedback}. If you are satisfied, write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. Edit the copy at {plan} and only that file, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the lane's part of the finalized plan on branch {branch}, in this worktree only. Run the lane's checks before every commit."

[operators.code-reviewer]
kind = "claude"
guidance = "Hold the lane's branch to its repository's guides/COLLABORATION_GUIDE.md and to the finalized plan."

[operators.fixer]
kind = "claude"
guidance = "Address one round of review points on the branch. For each point, fix it or say in your response why not."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nThe lanes are {lanes.all}. Investigate and write your findings, including the lanes needed, to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }

[[stages]]
name = "decisions"
gate = { kind = "human", decision = "decisions", question = "Open decisions are in {inputs.notes}. Answer each in the note, or proceed with none to take the recommendations." }

[[stages]]
name = "plan"
operator = "planner"
context = "joined"
writes = ["plan"]
prompt = "Using {inputs.investigate.notes}, write one plan covering the lanes {lanes} of issue #{issue.number} to {plan}. The lead has decided: {decisions.decisions.note}"

[[stages]]
name = "review"
review = "reviewer"
context = "joined"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "implementer"
context = "each"
prompt = "The plan at {inputs.plan} is final. Implement the {lane} part on {branch}, and commit."
gate = { kind = "command", in = "lane", per_lane = { backend = ["sh", "-c", "uv run inv lint && uv run inv pytest"], frontend = ["sh", "-c", "CI=true npm test -- --watchAll=false"], admin = ["sh", "-c", "CI=true npm test"] } }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["code-reviewer"]
implementer = "fixer"
gate = { kind = "command", like = "implement" }

[[stages]]
name = "pr"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Push {branch} and open a pull request against {base.branch} with a self-contained body. Write its id to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && git fetch -q origin && test \"$(git rev-parse HEAD)\" = \"$(git rev-parse \"origin/$DISPATCH_BRANCH\")\""] }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }

[policy]
slots = 2
decisions = { lanes = "ask", finalize = "ask", review-code = "auto" }
```

**Lanes with their own repositories.** A lane with `repo` is cloned by
Dispatch too (with no prompt, as the project's `repo` is), and cut as a worktree at its `path` inside the ticket's
tree, so the layout matches a checkout of the workspace. `base` is the
lane's own integration branch. Without it the lane branches from the
project's `base`, which for the frontend is the wrong branch. `setup`
is per lane, because each repository installs differently. A lane can
also take `remote` and `remotes` (mirrors a pull request may be taken
from) as the project does.

**The `lanes` decision** now matters. Every lane is cut before the
first stage, and this gate chooses which ones the ticket's work runs
in. `lane_hints` maps issue labels to lanes. They are the suggested
answer, shown with the investigator's notes. With the `lanes` dial at
`ask`, the hint is only a suggestion. At `auto`, a hint answers the
question, and an issue with no hinted label is still asked. Without
`lane_hints`, every multi-lane ticket asks with no suggestion.

**Branch names.** Every branch is `dispatch/<number>-<slug>` by
default. A repository with its own convention names it in `[project]`:

```toml fragment
[project]
branch = "{type}/{key}-{slug}"
branch_key = '\b([A-Z]+-[0-9]+)\b'   # the tracker key in the issue title
branch_type = "feat"                 # unless the issue has a type: label
```

An issue titled `ABC-123 Fix the export` with no `type:` label gets
`feat/ABC-123-fix-the-export`; with `type:fix`, `fix/ABC-123-fix-the-export`.
A title with no key, or no type from either place, refuses the take
with the reason: there is no fallback to the default, since a
repository that wants the convention may refuse any other push. A lane
with its own `repo` can set `branch` of its own. The name is fixed
when the lanes are cut; changing the template later reaches new
tickets, and a restart that would rename a cut branch is refused. See
"Branch names" in [the reference](dispatch.md). Update the runner
before adding these keys: an older one ignores them and uses the
default name.

**The `decisions` gate** puts the open decisions in front of you
before anything is planned, so the plan is written to your answers
rather than revised to them. Its `question` follows the default
question (the tree, the notes with their first lines, and the branch,
its diff and what is deployed where there are any) after a blank line,
so it is asked about what that shows; naming `{inputs.notes}` in it
repeats the notes path, which is harmless. A `question` on the `lanes`
gate is refused: that gate asks its own. Answer `proceed` with a note holding your
answers. The planner reads them as `{decisions.decisions.note}`, and
the answer itself as `{decisions.decisions}`. A gate answered with no
note, or not yet asked, renders both as empty text. `rerun` with a
note sends the ticket back to `investigate` instead, with the note in
its prompt, and the gate asks again after it. A human gate has no
dial: `decisions = "auto"` under `[policy]` does nothing for it, and
it always asks, unless a supervisor's `decides` names `decisions`.
A file that sets a dial other than `ask` for a human gate's decision is
refused at take and at restart, naming the stage; `lanes` is the one
exception.
**Where a note on `proceed` or `done` goes.** A note given with a
gate's `proceed` or `done` goes, with no template naming it, to the
top of the first agent stage after the gate, under `The owner said,
when answering <name>:`, at every launch of that stage until a newer
answer replaces it; and to every code review stage after the gate,
whose reviewers report each point of it as done, not done or not
checked. A stage that names `{decisions.<name>.note}` gets it where it
names it, not twice. With no code review after the gate the note is
still accepted, and the route the answer reports ends in `(no review
holds the branch to it)`. It is refused, with what to answer instead,
only where no later stage is an agent stage, a code or plan review, or
names it (a `try` gate at the end, or one followed only by a stage that
pushes the branch), and `dispatch check` warns of such a gate. A gate
followed only by a plan review is neither refused nor warned of. A
plan's `finalize` note goes to the same places but is refused unless a later
stage names it or a code or plan review follows. A forward note also
goes to every plan review stage after the gate: Dispatch appends it to
the reviewer's prompts on the run's start, not to the definition, and
the reviewer reports each point under `## Owner's notes`. Where
`review_first` or `review_round` already names
`{decisions.<name>.note}`, that template's text points at the quote
instead of repeating the note. With a plan review but no code review
after the gate, the route ends in `(no code review holds the branch to
it)`.
Every `{decisions.<name>}` must name a decision some gate of the file
or Dispatch itself asks, or a take of the file is refused. A ticket
taken before the stage was added gets it only through `dispatch
restart <ticket> decisions`, and a project that works in place not at
all: that restart is ranged and refused there.

**Which context each stage wants.**

- `root` runs once, before lanes exist or across them. Use it for the
  investigation, which must see every repository to say which lanes
  are needed. `{lanes.all}` names every lane of the file.
- `joined` runs once in the root, after every lane's agent has
  stopped, with every chosen lane named. Use it for the plan and its
  review, so that the backend and frontend halves are planned and
  reviewed together. As `each`, the halves would be planned apart and
  could disagree on the API. `{lanes}` names the lanes the ticket chose.
- `each` runs once per chosen lane, in parallel, and the ticket
  advances when every lane's gate passes. Use it for anything that
  works on a branch.
- `lane:<name>` runs in that one lane, and is skipped when the ticket
  did not choose it. Step 4 uses it for a deploy. A list of lane names
  runs in just those lanes.

**`per_lane`** gives one gate a command per lane, run in the lane
(`in = "lane"`). A lane missing from `per_lane` has no command to run,
so name every lane the stage can run in, or give the gate an `argv` for
the rest. `dispatch check` warns of a lane with no command.

**`{inputs.*}`, both forms.** `{inputs.notes}` is the newest `notes`
from this lane's attempts or from a stage that runs in one context.
`{inputs.investigate.notes}` names the stage. Use the stage form
whenever two stages write the same name and the reader wants a
particular one. A `root` or `joined` stage may not read a file that
only a per-lane stage writes, in either form, because which lane's
copy it got would be a guess. Such a file is refused when it loads.
The agent also gets each input as an environment variable,
`DISPATCH_INPUT_NOTES` or `DISPATCH_INPUT_INVESTIGATE_NOTES`, set to the
path.

## 4. A deploy stack

Orchard's test environment is one personal backend stack, `my-dev`,
deployed from any branch. Two tickets deploying to it would overwrite
each other, and nothing in the repositories stops that. A resource with
`count = 1` does.

```toml fragment
[[resources]]
name = "my-dev"
count = 1
```

A resource is a lock, not an environment. Raising `count` to 2 does not
create a second stack. It lets two tickets deploy to the same one. See
[Resources and slots](dispatch.md#resources-and-slots).

**`needs`** on a stage holds the resource while that stage runs. A run
of consecutive stages that all name it is one hold, from the first
stage of the run to the last. The hold is released at the end of a run
and taken again at the start of the next. Holds are on the ticket
record, so a runner restart does not drop one in the middle of a run.

- A code review stage between `implement` and the deploy splits the
  hold into two runs. That is deliberate: review rounds take hours, and
  every other ticket would wait through them. A code review stage that
  names a resource is refused at `take` and at `dispatch restart`.
- A workflow stage (a plan review) may stand only last in a run, since
  a hold retaken partway through a run sends the ticket back to the
  run's first stage, and a review cannot be sent back that way.

Here `implement` holds `my-dev` in a run of its own, so the
implementers may deploy their lane while they work. Its operator gets
`args`, extra flags for the agent's command line, that allow the
deploy. Nothing they deploy is kept, because the pipeline deploys again.

**The deploy that counts** is a gate-only stage: no operator, just a
command gate. It runs once, and the head it ran at is recorded on the
attempt, so a later stage reads it as `{inputs.deploy.commit}`. A
gate-only command in `in = "lane:backend"` must have
`context = "lane:backend"`.

**`without_lane = "base"`.** A `lane:backend` stage is skipped when the
ticket did not choose the backend lane. For a deploy that is wrong. A
frontend-only ticket would then be tried against whatever the stack
last held, which may be another ticket's half-finished backend. With
`without_lane = "base"`, the stage deploys the backend's base branch
from the project's shared base tree instead, holds the resource as any
deploy does, and records that commit. The key is valid only on a
gate-only command stage in `lane:<name>`, in a project with `repo`.
The deploy must exit 0 when the stack already holds the commit, so make
the deploy task idempotent.

**A check of the deploy.** A deploy that exits 0 has not proved the
stack answers. A gate-only `deploy-check` stage in the same run probes
it, and fails the attempt into a `rerun` question before anyone looks.

**A human look.** `inspect` is a human gate in the same run, so the
stack stays deployed while you look. `confirm = true` makes it a
"you did this" gate: the answer is `done` (you looked) or `park`, and
it is never answered automatically, whatever the `decisions` dial
says. It offers `rerun` as well only when the nearest earlier agent
stage holds the same resource in the same run, which is true of step
5's `tried` and not of `inspect`, whose stages before it are commands.

```toml
version = 1

[project]
name = "Orchard"
repo = "git@github.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "github"
repo = "example-org/orchard-workspace"
label = "dispatch"
lane_hints = { "area:backend" = "backend", "area:frontend" = "frontend", "area:admin" = "admin" }

[[lanes]]
name = "backend"
path = "orchard-backend"
repo = "git@bitbucket.org:example-co/orchard-backend.git"
base = "main"
setup = ["sh", "-c", "uv sync && uv run inv link-env --env-name my-dev"]

[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]

[[lanes]]
name = "admin"
path = "orchard-admin"
repo = "git@bitbucket.org:example-co/orchard-admin.git"
base = "master"
setup = ["npm", "ci", "--legacy-peer-deps"]

[[resources]]
name = "my-dev"
count = 1

[operators.investigator]
kind = "claude"
guidance = "Read the root CLAUDE.md and each repository's CLAUDE.md. Name the files, endpoints and screens the issue touches, and say which lanes it needs and why. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Plan per lane: the change, the tests, the changelog entry, and how it is tried on my-dev."

[operators.reviewer]
kind = "codex"
guidance = "Hold the plan to guides/COLLABORATION_GUIDE.md."

[operators.reviewer.review]
reviewer = "codex"
review_first = "The plan at {plan} is for the repository at {worktree}. Check that the backend and frontend halves agree on the API. Write objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan}. Reply at {feedback}. If you are satisfied, write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. Edit the copy at {plan} and only that file, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the lane's part of the finalized plan on branch {branch}, in this worktree only. Run the lane's checks before every commit. Never run a deploy."

[operators.lane-implementer]
kind = "claude"
args = ["--allowedTools", "Bash(uv run inv deploy:*)"]
guidance = "Implement the lane's part of the finalized plan on branch {branch}, in this worktree only. Run the lane's checks before every commit. You may deploy your lane to my-dev while you work; nothing you deploy is kept."

[operators.code-reviewer]
kind = "claude"
guidance = "Hold the lane's branch to its repository's guides/COLLABORATION_GUIDE.md and to the finalized plan."

[operators.fixer]
kind = "claude"
guidance = "Address one round of review points on the branch. For each point, fix it or say in your response why not. Never run a deploy."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nThe lanes are {lanes.all}. Investigate and write your findings, including the lanes needed, to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }

[[stages]]
name = "decisions"
gate = { kind = "human", decision = "decisions", question = "Open decisions are in {inputs.notes}. Answer each in the note, or proceed with none to take the recommendations." }

[[stages]]
name = "plan"
operator = "planner"
context = "joined"
writes = ["plan"]
prompt = "Using {inputs.investigate.notes}, write one plan covering the lanes {lanes} of issue #{issue.number} to {plan}. The lead has decided: {decisions.decisions.note}"

[[stages]]
name = "review"
review = "reviewer"
context = "joined"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "lane-implementer"
context = "each"
needs = ["my-dev"]
prompt = "The plan at {inputs.plan} is final. Implement the {lane} part on {branch}, and commit. You hold my-dev while you work."
gate = { kind = "command", in = "lane", per_lane = { backend = ["sh", "-c", "uv run inv lint && uv run inv pytest"], frontend = ["sh", "-c", "CI=true npm test -- --watchAll=false"], admin = ["sh", "-c", "CI=true npm test"] } }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["code-reviewer"]
implementer = "fixer"
gate = { kind = "command", like = "implement" }

[[stages]]
name = "deploy"
context = "lane:backend"
without_lane = "base"
needs = ["my-dev"]
gate = { kind = "command", in = "lane:backend", argv = ["sh", "-c", "uv run inv link-env --env-name my-dev && uv run inv deploy -f"] }

[[stages]]
name = "deploy-check"
context = "root"
needs = ["my-dev"]
gate = { kind = "command", in = "root", argv = ["sh", "-c", "curl -fsS --retry 5 --retry-delay 10 https://api.my-dev.example.com/health"] }

[[stages]]
name = "inspect"
needs = ["my-dev"]
gate = { kind = "human", decision = "inspect", confirm = true }

[[stages]]
name = "pr"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Push {branch} and open a pull request against {base.branch} with a self-contained body. Write its id to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && git fetch -q origin && test \"$(git rev-parse HEAD)\" = \"$(git rev-parse \"origin/$DISPATCH_BRANCH\")\""] }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }

[policy]
slots = 2
decisions = { lanes = "ask", finalize = "ask", review-code = "auto" }
```

The deploy links the tree to `my-dev` again right before deploying, so
the target is never inherited from another checkout. The backend's
`setup` links it too, for the implementer's own deploys. `slots = 2`
lets two tickets run while only one holds `my-dev`; the other works
through its plan and review and waits at `implement`.

## 5. Held by the owner

Some changes are best built by hand with an agent, on a deployed
stack: the owner works in the session for an afternoon, then wants the
branch reviewed and opened as a pull request to the usual standard. A
human gate on an agent stage does that. The stage's session stays open
across any number of turns, and the pipeline moves on only when the
owner answers its gate. `pipelines/examples/Orchard.held.toml` is the
whole file; its shape is `investigate`, `lanes`, `deploy` (the command
gate, `needs = ["my-dev"]`), then the held stage, then `review-code`,
`pr`, `ready` and `merge`:

- `build` names an operator, `needs = ["my-dev"]` so the stack stays
  held from the deploy through the build, `services = ["frontend"]`
  for a served frontend against it, `writes = ["notes"]`, and
  `gate = { kind = "human", decision = "built" }`, with a `question`
  if the default one is not enough.
- The first of `writes` is the running note. The launch prompt tells
  the agent to keep it current (what is being built, what is decided,
  what is left) and to commit its work, since Dispatch commits nothing
  for it. Later stages read it as `{inputs.build.notes}`.
- `built` is asked at the session's first Stop, or after about thirty
  seconds idle following a turn with no Stop. Its answers: `proceed`
  checks that the note exists and the tree is clean, records the head,
  closes the session and moves on, and is refused with the reason
  otherwise; `relaunch` replaces the session with a fresh one on the
  same note; `rerun` with a note starts the stage again from a new
  attempt; `park` stops the ticket. A session that is gone asks
  `relaunch` or `park` and fails nothing.
- `review-code` gives its gate an `argv` of its own. A held stage has
  no command gate, so there is nothing for `like` to name; the review
  runs the lane's checks.

What it buys: the build is interactive, against what is deployed, and
the branch still goes through the same review, checks and pull
request as an agent's. What it costs: the ticket keeps its slot,
`my-dev` and, from the first Stop, a `waiting_on_me` seat for as long
as the owner works, so no other ticket deploys meanwhile. There is one
note to keep, and no nudge: a dirty tree is the owner's to fix, by
asking the session to commit or by `relaunch`. A held stage refuses
`confirm`, a Codex operator (Codex reports no Stop to ask at), and an
empty `writes`; a human gate on a workflow stage is refused too. See
[Stage semantics](dispatch.md#stage-semantics).

**The session's name.** A held session starts under the project, the
ticket and the stage, for example `Orchard #649 build`, so two held
tickets are told apart wherever sessions are listed. When the stage
runs per lane and the pipeline has several lanes, the lane follows:
`Orchard #649 build backend`. A relaunch starts under the same name.
Every other session is named after its operator.

### Filling an operator's args

An agent operator's `args` take the fields a stage prompt takes
([the table](dispatch.md#the-pipeline-file)), filled for each launch:

```toml fragment
[operators.builder]
kind = "claude"
args = ["--remote-control", "--model", "opus"]
```

- Each entry stays one argument, spaces and quotes included; no shell
  splits or expands it. `"--x={project.name} {issue.ref}"` is one
  argument.
- To name the ticket use `{issue.ref}`: `#649` for a GitHub issue, the
  key or id of a manual ticket. `{issue.key}` is filled for manual
  tickets only, and `{ticket}` is Dispatch's own id.
- In a value, each control character (a line break, say) and Unicode
  line separator becomes a space. The text you wrote is left alone.
- An entry that does not start with `-` and would once filled (a title
  such as `--help`) stops the launch, since the agent would read it as a
  flag. Write the flag and the field in one entry, `--flag={issue.title}`.
  A ticket runs on its own copy of the file, so reload the copy with
  `dispatch restart` after the fix.
- A name that is not a field stays as written, and `dispatch check`
  warns of it. A `{decisions.<name>}` nothing asks stops the launch.
- Review sessions' args are filled too, the plan reviewer's included. A
  `kind = "command"` reviewer runs its `argv` as written. An agent
  cloned from an earlier session (a rebaser, a fixer) keeps that
  session's flags, without its Remote Control flag, and takes none of
  its operator's.

**Remote Control.** Write a bare `--remote-control`: the Claude apps
list the session under its name, which for a held session carries the
ticket. For a different name write it in the same entry, for example
`"--remote-control={project.name} {issue.ref}"`; which of the two names
the apps show then has not been checked. Either way it is the name the
session starts under: the apps may later replace it with a title of
their own.

## 6. Trying it

`inspect` asks you to look, but the frontends are not running anywhere.
A tester agent with the frontends served against `my-dev` can try the
change end to end first, and the human gate becomes a look at its
evidence.

**`serve`** on a lane says how to run it. `argv` is the command,
`env` its environment, `url` the address the tester is told, and
`ready` a probe (`http`, a path, answering within `within_secs`).
`{port}` is a port Dispatch allocates per ticket, filled in wherever
it appears in `argv`, in `env` values and in `url`. A tool that takes
its port only as a flag gets it in `argv`:
`argv = ["vite", "--port", "{port}"]`. `argv` and `serve.env` travel
on the service's command line, so neither may hold a secret; `env`
may hold only literals, `{port}`, and another served lane's address:
`{services.<lane>}` for its URL and `{ports.<lane>}` for its port. A
key that looks like a secret is refused.

A lane named that way must be in the same stage's `services`, and the
names may not go round in a cycle. Dispatch starts the named lane
first and starts the lane naming it, its `before` included, only once
the named lane answers. When the named lane is served again under a
new record, as a send-back serves it, the lane naming it is stopped
and started again against the new address. A named lane the ticket did not
cut is a `service` decision, since nothing will ever serve it. A
frontend proxying to a backend served beside it, with
`services = ["frontend", "backend"]` on the stage, sets
`API_PROXY = "{services.backend}"` in its `serve.env`, and the backend's
`serve.url` is `"http://127.0.0.1:{port}"`. Write `127.0.0.1` rather
than `localhost` in `serve.url`: Node 17 and later may resolve
`localhost` to IPv6, which a server bound to IPv4 does not answer.

A lane that runs more than one process (a web process and a worker)
gives `serve` as a list of named processes:

```toml fragment
[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]
serve = [
  { name = "web", argv = ["npm", "start"], env = { PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } },
  { name = "worker", argv = ["npm", "run", "worker"] },
]
```

Each process has a `name`, unique in the lane, an `argv` and an
`env`, and optionally a `url` and a `ready`. The first must have a
`url`: it is the address the tester is told. A later one without a
probe counts as up once its session runs, and one with neither a `url`
nor `{port}` in its `argv` or `env` gets no port. Each starts in its own service
session, all after the lane's one `before`, and the lane is served
once every process is up; the tester is told the URL only then. One
process failing to start, or exiting while the lane is served, fails
the whole lane: the others are stopped, and you are asked once
whether to retry, which starts them all again with a new `before`.
Any process's `env` may name another lane as above; the lane then
starts after that one, every process of it is up before the lane
naming it starts, and `{services.<lane>}` and `{ports.<lane>}` of a
listed lane are its first process's. A lane naming one served again
restarts all its processes.

**What shell a service gets.** A service's `argv` is run through your
login shell, not an interactive one: zsh reads `.zshenv`, `.zprofile`
and `.zlogin` and not `.zshrc`; bash reads `/etc/profile` and the
first of `.bash_profile`, `.bash_login` and `.profile`, and not
`.bashrc` unless one of those sources it. A version manager set up
only in `.zshrc` is therefore not there. The login shell must be
POSIX-compatible for services; fish is not.

A service with a `ready` probe that exits at once shows on the ticket
as `the service exited`, which does not say why. Without a probe it
counts as up as soon as its session runs, which can be before the
login shell has reached the failing command. A single `serve` table
then shows nothing, since it is not read again, and a process of a
list reads `<name> exited`. (Either reads `the service exited` if its
session is already gone at the first look.) So a served lane with no
probe does not mean the service started.

To check a tool, run
`env -i HOME="$HOME" $SHELL -lc 'command -v <tool>'`. The empty
environment keeps your terminal's `PATH` from answering for it (it
also leaves out what the app adds to the runner's `PATH`).

`setup`, command gates, command reviewers and `before` start no login
shell, so none of them reads a profile file: each runs its `argv` with
the runner's environment. A line in a profile file does not by itself
reach them, and what they inherit
depends on how the app and its tmux server were started, so do not
rely on it. On macOS the service's login shell also reorders `PATH`,
so a service and a gate can find different copies of one tool.

To be independent of all this, set the tool up inside the command.
For fnm installed with Homebrew:

```text
argv = ["bash", "-c", "eval \"$(fnm env --shell bash)\" && exec npm start"]
```

`fnm` itself must be reachable: if it is not, the `eval` still
succeeds and the command after `&&` runs without it, so give its full
path when it was installed elsewhere. `fnm env` gives the default
Node version; a lane with `.node-version` needs `fnm use &&` before
the command. `nvm` is a shell function, so it cannot be a word of
`argv`; source it first:
`. "$HOME/.nvm/nvm.sh" && exec npm start`. The same `bash -c` or
`sh -c` shape works for `setup`, gates, command reviewers and
`before`.

Under `[policy] confine` those four are sandboxed (a service is not),
and `fnm env` writes a link under `~/.local/state/fnm_multishells`.
Unless the lane lists that folder, `fnm` prints `Can't create the
symlink`, the command after `&&` still runs, and it gets whatever
`node` the runner's `PATH` has, or none. Add it to the lane:
`writable = ["~/.local/state/fnm_multishells"]`. The folder's parent,
`~/.local/state`, must already exist; running `fnm env` once in a
terminal creates both. If you set `XDG_RUNTIME_DIR` or
`XDG_STATE_HOME`, fnm keeps the folder there instead.

**Stopping a service** is immediate: Dispatch closes each process's
pane, which hangs up the pane's process group. A plain background
process ends with it. A process that ignores the hang-up, or leaves the
group (`nohup`, `setsid`, a worker that daemonizes), is not ended by
the stop; while its port is still taken or its pane's group still has
a member, the stop is not done, the stage keeps its resource, and
after two minutes you are asked `stuck`, with the `lsof` or
`pgrep -g` line to find it by. A process that left its session and
binds no port is not seen.

**`services`** on a stage names lanes to serve while it runs. Each is
started only if the ticket cut that lane; for one it did not,
`{services.<lane>}` renders `not served (no <lane> lane)`. A stage
with `services` must hold a `[[resources]]` entry, since the services
live until that run's last stage ends. The file must have
`[policy] ports`, the range ports are allocated from. Each port is
tested free before use, so a server you started by hand is simply
not chosen.

**`before`** maps a served lane to a command run before its service
starts, such as linking the frontend to `my-dev`. Its keys must be
among the stage's `services`. It must be safe to run again: a retry,
a send-back or a runner restart runs it anew. It takes no `{port}`,
since the port is chosen after it finishes. A `before` that fails,
no free port, or a probe that never answers is a decision before the
tester is launched.

**`env` sets** are named groups of variables and secrets the owner
keeps in Switchboard, never in the pipeline file. On an operator or an
agent stage, they are granted to the agent's sessions, and the prompt
ends with one sentence on running commands through
`switchboard-env exec -- <command>`. Only `claude` operators take them.
On a command gate, `env` makes the gate run under
`switchboard-env exec --` with the runner's own grants, which the owner
makes with `switchboard-env grant --runner <set>`. Without a runner
grant the gate gets nothing from the set. A runner started by hand,
rather than from the Dispatch overview, fails such a gate. Here the
deploy gets AWS credentials from the `aws-dev` set rather than from
the runner's environment.

**The `tried` decision** replaces `inspect`. It is a human gate in the
same run as the tester, so it shows the first line of the tester's
notes and the deployed commit. What you look at is what was tested. A
tester that could not test anything should say so on that first line.
Answering `rerun` tests again on the same deploy, with the services
restarted.

**An evidence directory** keeps what the tester produced besides its
notes: screenshots, a rendered PDF, an exported CSV. A stage's `writes`
may name one directory as `{ name = "evidence", dir = true }`. Dispatch
makes it inside the attempt directory before the launch and hands it
to the agent as `{evidence}` and `$DISPATCH_WRITES_EVIDENCE`; a
gate-only command gets the variable too. When the attempt completes,
the files are listed on the attempt (path, size, time; a file still
being written holds completion), the ticket page shows them under the
attempt with Open and Reveal, the `tried` question carries the count,
and `dispatch evidence <ticket>` prints their paths. The contents are
never read into the app: Open hands the path to the system opener, and
only for a list of safe extensions. Without the directory, a screenshot
lands in the worktree or `/tmp`, dirties the tree or is lost when the
tree is removed, and the notes can only describe it.

What reaches the directory without a permission prompt is measured in
`spikes/21-evidence-writes`: the Write tool does, and so does any
gate-only command; Bash `cp`, `mv` and `mkdir` ask, so the tester is
told to write files there rather than copy them. A Playwright MCP
screenshot reaches it only when the tester's server runs with
`--allow-unrestricted-file-access` in the operator's `--mcp-config`
and the tester passes `{evidence}/<file>` as `filename`; that flag also
lets the browser read any local file, so it is your choice per
operator. An empty directory never fails the attempt. Codex writes only
in its cwd, so `dir = true` on a Codex stage is refused.

**A human gate's directory** is for pictures of the try itself. A gate
with no operator (any but `lanes`) may write
`[{ name = "evidence", dir = true }]` and nothing else. It is made as
the gate opens, once per lane when the gate runs per lane, and is empty
again after a send-back; the earlier files stay on the earlier attempt.
The runner lists it on every pass while the gate is open and once more
at the answer, a park or a close, so a file copied in by hand appears on
the ticket page without a command. `dispatch evidence add <ticket>
[--lane <name>] <file>...` copies files in and lists them at once. It is
meant for the owner, or for the supervisor or shepherd putting in
pictures of what was tried; ticket agents keep writing to `{evidence}`.
That is guidance: a process that is not a supervisor's counts as the
owner. A supervisor may add only to its own project's tickets.

Such a gate's question also carries:

- where pictures go, and the `evidence add` command for this lane;
- the plan's `## To try` section, quoted after the plan's path, or a line
  saying the plan has none. Tell the planner to write one: the steps, what
  should be seen and the pictures to keep. Any heading level and case
  works; the quote stops at 40 lines or 4 KiB;
- which pictures show the content being tried.

**Pictures from the passes that change the branch.** A code review stage
may declare the same directory (and no file). Each fix pass then has its
own, `r<n>/` under it, and its prompt ends with a paragraph Dispatch
writes: retake all of the plan's pictures if the change touched anything
one of them shows, and say so in the response on a line starting
`Pictures:`. The rebaser and the policy's `fixer` get a directory and the
paragraph too. How a picture is taken belongs in those operators'
guidance. Nothing checks that an agent took what the plan asked for.

When a pass that kept a picture finishes, Dispatch records the git tree
it was taken at and the commits the branch's change ran from and to. The
gate's question then says one of three things:

- pictures of the content being tried, when the tree is the same (a fold
  or a squash leaves it alone);
- pictures of this change, taken before the branch was brought up to a
  newer base, when replaying the pictured change onto that base gives
  exactly the tree being tried. They do not show what the newer base
  itself changed;
- that there are none of the content being tried, with the newest there
  are and the last `Pictures:` line written since.

```toml
version = 1

[project]
name = "Orchard"
repo = "git@github.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "github"
repo = "example-org/orchard-workspace"
label = "dispatch"
lane_hints = { "area:backend" = "backend", "area:frontend" = "frontend", "area:admin" = "admin" }

[[lanes]]
name = "backend"
path = "orchard-backend"
repo = "git@bitbucket.org:example-co/orchard-backend.git"
base = "main"
setup = ["sh", "-c", "uv sync && uv run inv link-env --env-name my-dev"]

[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }

[[lanes]]
name = "admin"
path = "orchard-admin"
repo = "git@bitbucket.org:example-co/orchard-admin.git"
base = "master"
setup = ["npm", "ci", "--legacy-peer-deps"]
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }

[[resources]]
name = "my-dev"
count = 1

[operators.investigator]
kind = "claude"
guidance = "Read the root CLAUDE.md and each repository's CLAUDE.md. Name the files, endpoints and screens the issue touches, and say which lanes it needs and why. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Plan per lane: the change, the tests, the changelog entry, and how it is tried on my-dev."

[operators.reviewer]
kind = "codex"
guidance = "Hold the plan to guides/COLLABORATION_GUIDE.md."

[operators.reviewer.review]
reviewer = "codex"
review_first = "The plan at {plan} is for the repository at {worktree}. Check that the backend and frontend halves agree on the API. Write objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan}. Reply at {feedback}. If you are satisfied, write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. Edit the copy at {plan} and only that file, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the lane's part of the finalized plan on branch {branch}, in this worktree only. Run the lane's checks before every commit. Never run a deploy."

[operators.lane-implementer]
kind = "claude"
args = ["--allowedTools", "Bash(uv run inv deploy:*)"]
guidance = "Implement the lane's part of the finalized plan on branch {branch}, in this worktree only. Run the lane's checks before every commit. You may deploy your lane to my-dev while you work; nothing you deploy is kept."

[operators.code-reviewer]
kind = "claude"
guidance = "Hold the lane's branch to its repository's guides/COLLABORATION_GUIDE.md and to the finalized plan."

[operators.fixer]
kind = "claude"
guidance = "Address one round of review points on the branch. For each point, fix it or say in your response why not. Never run a deploy."

[operators.tester]
kind = "claude"
env = ["aws-dev"]
guidance = "The backend is already deployed to my-dev and the frontends are already served; do not deploy or start a server. Never print a credential."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nThe lanes are {lanes.all}. Investigate and write your findings, including the lanes needed, to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }

[[stages]]
name = "decisions"
gate = { kind = "human", decision = "decisions", question = "Open decisions are in {inputs.notes}. Answer each in the note, or proceed with none to take the recommendations." }

[[stages]]
name = "plan"
operator = "planner"
context = "joined"
writes = ["plan"]
prompt = "Using {inputs.investigate.notes}, write one plan covering the lanes {lanes} of issue #{issue.number} to {plan}. The lead has decided: {decisions.decisions.note}"

[[stages]]
name = "review"
review = "reviewer"
context = "joined"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "lane-implementer"
context = "each"
needs = ["my-dev"]
prompt = "The plan at {inputs.plan} is final. Implement the {lane} part on {branch}, and commit. You hold my-dev while you work."
gate = { kind = "command", in = "lane", per_lane = { backend = ["sh", "-c", "uv run inv lint && uv run inv pytest"], frontend = ["sh", "-c", "CI=true npm test -- --watchAll=false"], admin = ["sh", "-c", "CI=true npm test"] } }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["code-reviewer"]
implementer = "fixer"
gate = { kind = "command", like = "implement" }

[[stages]]
name = "deploy"
context = "lane:backend"
without_lane = "base"
needs = ["my-dev"]
env = ["aws-dev"]
gate = { kind = "command", in = "lane:backend", argv = ["sh", "-c", "uv run inv link-env --env-name my-dev && uv run inv deploy -f"] }

[[stages]]
name = "deploy-check"
context = "root"
needs = ["my-dev"]
gate = { kind = "command", in = "root", argv = ["sh", "-c", "curl -fsS --retry 5 --retry-delay 10 https://api.my-dev.example.com/health"] }

[[stages]]
name = "try"
operator = "tester"
context = "joined"
needs = ["my-dev"]
services = ["frontend", "admin"]
before = { frontend = ["npm", "run", "link-env"], admin = ["npm", "run", "link-env"] }
writes = ["notes", { name = "evidence", dir = true }]
prompt = "my-dev runs backend commit {inputs.deploy.commit}. The frontend: {services.frontend}. The admin frontend: {services.admin}. The plan is at {inputs.plan}. Try issue #{issue.number} end to end. Write to {notes}, first line the result, then the commands and their output. Save screenshots and any file you produce under {evidence} with the Write tool, not cp or mv."

[[stages]]
name = "tried"
needs = ["my-dev"]
gate = { kind = "human", decision = "tried", confirm = true }

[[stages]]
name = "pr"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Push {branch} and open a pull request against {base.branch} with a self-contained body. Write its id to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && git fetch -q origin && test \"$(git rev-parse HEAD)\" = \"$(git rev-parse \"origin/$DISPATCH_BRANCH\")\""] }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }

[policy]
slots = 2
ports = [3100, 3199]
decisions = { lanes = "ask", finalize = "ask", review-code = "auto" }
```

Two traps read as plain test failures:

- Gates and `setup` run with the runner's `PATH`. A tool installed
  globally can stand in for one the lane's `setup` did not install, so
  a lint passes from a global copy while a test runner fails with
  `command not found`. When a Python lane keeps its tools in a
  dependency group, both `setup` and the gate need that group
  (`uv sync --all-groups`, `uv run --all-groups ...`). For a tool a
  version manager provides, such as `npm`, see "What shell a service
  gets" in step 6.
- A gate that exits 127 ran something that looked a command up
  (`sh -c`, `env`, a script) and did not find it, and the decision's
  text says so. A missing first word of `argv` reads differently:
  `the checks could not start`, or under `[policy] confine` exit 71
  with `sandbox-exec: execvp() ... failed`. (Unconfined, a gate with
  `env` sets is started by `switchboard-env`, so it exits 1 with
  `switchboard-env: cannot run <program>`.) In each case `rerun` and
  `check` cannot help. Fix the pipeline, then restart the tickets
  taken under the broken one.

## 7. Pull requests

**`provider`** on an external gate says which host the pull request is
on. Without it, the provider is guessed from the lane's remote:
`github.com` is read through `gh`, `bitbucket.org` through Bitbucket's
API. Name it when the remote does not say, or to make the file say so
outright. On a repository that runs no CI, `checks = "none"` on the
`pr-checks` gate passes on a pull request at the head alone. Without
it, every reading of "no checks" is a question.

**`{base.branch}`** in the prompt that opens the pull request names the
branch it goes into: the lane's base, or the branch a ticket was taken
on with `dispatch take ... --base` (see "A ticket on another base" in
`dispatch.md`). Write the prompt with it rather than `main`, so a ticket
stacked on another branch is not opened against the default one; on
GitHub, `gh pr create --base {base.branch}`. Dispatch reads the pull
request back and asks when it goes elsewhere. A command gate gets
`DISPATCH_BASE`, the commit the lane sits on, for a range such as
`"$DISPATCH_BASE..HEAD"`.

This step's changes to the main file are fragments, merged in step 8's
whole file.

```toml fragment
[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks", provider = "bitbucket" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", provider = "bitbucket" }
```

A `pr-merged` gate with no `decision` asks `merge`, which is what the
earlier steps named. That name is what a supervisor's `decides` lists
(step 9).

**A conflict or red checks.** The base moves while a pull request
waits. A `rebaser` is an operator that rebases a conflicting branch,
continued from the lane's implementer, up to `max_rebases` times per
pull request (default 2). A `fixer` fixes red checks at the tree's
head, up to `max_fixes` (default 2). Without them, each is a question
for you. A job the provider cancelled or timed out is a question
whether or not there is a `fixer`: rerun it on the provider. After
the last code review stage, a conflict's resolution is reviewed once
by `resolution_reviewer`. Absent, that is the stage's first reviewer
that is not `style`. See
[PR checks and merges](dispatch.md#pr-checks-and-merges).

```toml fragment
[operators.rebaser]
kind = "claude"
guidance = "Rebase the branch onto its moved base. Keep the change's intent on every conflict; when the base changed the same code for its own reasons, keep both. Run the lane's checks, then push."

[policy]
rebaser = "rebaser"
max_rebases = 2
fixer = "fixer"
max_fixes = 2
resolution_reviewer = "code-reviewer"
```

**Merge order.** The frontend calls an endpoint the backend adds, so
the frontend must not merge first. `merge_after = ["backend"]` on the
frontend lane holds its `merge` question until the backend's pull
request has merged. It needs a per-lane `pr-merged` stage that watches
both lanes, which `context = "each"` does. A lane the ticket did not
choose holds nothing. `{lane.merge_after}` in a prompt tells the
lane's agent about the dependency.
`merge_after_deploy = true` also waits for the base's pipeline on the
merge commit, and a step's name waits for that step alone. It is
refused wherever the file names Bitbucket, as Orchard's does, because
Bitbucket's pipeline reads have not been verified (spike 16). See
[Merge order](dispatch.md#merge-order).

```toml fragment
[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }
merge_after = ["backend"]
```

**Someone else's pull request.** A second file,
`pipelines/<project>.pr.toml`, takes tickets from pull requests named
on the command line (`dispatch take Orchard pr backend/123`). Its
`[source]` is `kind = "pull-request"` and its lanes are the project's.
It is the tail of the issue pipeline: the checks, your sign-off, and
the merge. Nothing in it pushes, so it refuses a `rebaser` or `fixer`,
and a code review stage there keeps the commits as they are. The
project's `.toml` governs the queue, `slots` and `waiting_on_me` for
both files. See
[Tickets from pull requests](dispatch.md#tickets-from-pull-requests).

```toml
version = 1

[project]
name = "Orchard"
repo = "git@github.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "pull-request"

[[lanes]]
name = "backend"
path = "orchard-backend"
repo = "git@bitbucket.org:example-co/orchard-backend.git"
base = "main"
setup = ["uv", "sync"]

[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]

[[lanes]]
name = "admin"
path = "orchard-admin"
repo = "git@bitbucket.org:example-co/orchard-admin.git"
base = "master"
setup = ["npm", "ci", "--legacy-peer-deps"]

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks", provider = "bitbucket" }

[[stages]]
name = "inspect"
context = "each"
gate = { kind = "human", decision = "inspect" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", provider = "bitbucket" }

[policy]
decisions = { merge = "ask" }
```

## 8. Policy

`[policy]` holds the project-wide knobs. This is the main Orchard file
with step 7 merged in and every policy key below set.

A project's `.pr.toml` has a `[policy]` table of its own. `slots`,
`waiting_on_me`, `min_free_gb` and `rates` are read live from
`<project>.toml` for both files' tickets (a ticket's copy stands in
only if that file cannot be read); every other `[policy]` key comes
from the ticket's copy of the file it was taken from, so a `.pr.toml`
states its own `trust_folders`, `decisions`, `ports` and so on.

- **`slots`** (default 1) is the number of tickets with a running
  attempt or a held resource. A ticket waiting at a human gate with
  no hold costs no slot. More slots run more tickets at once, and
  spend more at once.
- **`counts = false`** is a key of a stage, not of `[policy]`: a ticket
  at that stage is outside `slots`. Use it on a stage that only waits,
  such as one waiting on a PR review, so that a ticket sitting there
  does not keep the next one from starting. The whole stage is
  uncounted, even while an agent runs in it, so a marked agent stage can
  run any number of agents at once; name a `[[resources]]` entry in its
  `needs` to cap them. Leaving the stage for agent work, the ticket
  waits for a free slot like any other. `dispatch check` warns when
  every stage is marked, since `slots` then limits nothing. The key is
  read from the ticket's copy: a ticket already waiting at the stage
  picks it up with `dispatch restart <ticket>`. At a held stage a
  restart parks the ticket first, which ends the session, and asks
  `rerun` before any agent runs, so there it is better left for the
  next ticket.
- **`waiting_on_me`** (default 2) is the number of pending decisions
  across the project before nothing new starts. Running attempts
  finish either way. Raise it and more work piles up unanswered. Lower
  it and the project stops sooner when you are away.
- **`decisions`** sets each decision's dial: `ask`, `recommend` or
  `auto`. Unset is `ask`, and `recommend` is not built yet, so it
  behaves as `ask`. Use `auto` only where the answer is never in
  doubt: `lanes` with one lane, `review-code` with `style_rounds`.
  A human gate's decision takes no dial; see the human gate section.
- **`max_reruns`** (default 3) is the number of failed attempts a stage
  may collect in one context before the ticket parks instead of asking
  again. It stops a broken gate from spending all night.
- **`on_dirty`** is what an agent gets when it stops with its tree not
  clean: `{ nudge = N }` (the default is one nudge) types a line into
  its session up to N times before the question, and `"ask"` asks at
  once. A stage may set its own on an agent stage with a command gate
  or on a code review stage.
- **`min_free_gb`** (default 10) is the free space on the worktrees'
  volume below which nothing new starts. A build on a full disk fails
  for nothing and costs the run.
- **`evidence_file_mb`** (default 25), **`evidence_attempt_mb`**
  (default 200) and **`evidence_keep_days`** (default 30) govern
  evidence directories (section 6). A file over the first, or the files
  past the second, stay on disk but are not listed. The runner removes a
  closed ticket's evidence after the third, once a day, and logs
  `evidence-swept`; `dispatch close <ticket> --drop-evidence` removes it
  at once. All three are read from the ticket's copy.
- **`refresh`** (default true) brings each lane's branch up to its base
  when a stage begins, so a plan that sat is not implemented on stale
  code. A clean rebase is mechanical, and a conflict goes to the
  `rebaser`. Turning it off saves the rebases but merges conflicts
  later.
- **`trust_folders`** answers Claude Code's folder trust question.
  The question is asked once per clone (the project's, and one for
  each lane with its own `repo`; a pipeline with no `repo` works in
  `root` itself), and Claude Code remembers a yes. Without the key,
  the agent in a clone nobody has trusted waits; the question is
  answered in Switchboard, and `dispatch` does not show it. With it,
  agent stages' agents are answered (held, rebaser and fixer
  included). A review stage's sessions are not: in a clone
  nobody has trusted they wait either way, and are answered on the
  session's card, unless a yes from another ticket of the project or
  by hand has already covered the clone. A `.pr.toml` states its own.
  Measured on Claude Code 2.1.346.
- **`confine`** runs `setup`, command gates, review checks and command
  reviewers sandboxed to the ticket's trees, the attempt directory and
  each lane's `writable` paths, the caches its tools fill. `network`
  (`allow` or `deny`) says whether a confined command may reach off the
  machine; loopback stays open. A command gate's own `network`
  overrides it, as the deploy's does here, since it must reach AWS. It
  costs setup work: every cache a lane writes must be listed, and
  some suites cannot run confined at all. Switchboard's own tests start
  `/bin/ps` and make a keychain, which the sandbox refuses, so its
  file keeps `confine = false`.
- **`rates`** are dollars per million tokens per model, `[input,
  output, cache_write_5m, cache_write_1h, cache_read]` (or `[input,
  output]`, which prices the cache at zero). `dispatch report` and
  `brief` price a ticket's tokens with them as an estimate. Dispatch
  has a dated default table for the current Haiku, Sonnet and Opus;
  this key, read live from the project's file, replaces the default
  row for each model it names, matched exactly by id. A model with no
  row is named in the report as unpriced.
- **`ports`** is the range services are allocated from (step 6).
- **`rebaser`**, **`max_rebases`**, **`fixer`**, **`max_fixes`** and
  **`resolution_reviewer`** are step 7's.

```toml
version = 1

[project]
name = "Orchard"
repo = "git@github.com:example-org/orchard-workspace.git"
space = "Dispatch · Orchard"

[source]
kind = "github"
repo = "example-org/orchard-workspace"
label = "dispatch"
lane_hints = { "area:backend" = "backend", "area:frontend" = "frontend", "area:admin" = "admin" }

[[lanes]]
name = "backend"
path = "orchard-backend"
repo = "git@bitbucket.org:example-co/orchard-backend.git"
base = "main"
setup = ["sh", "-c", "uv sync && uv run inv link-env --env-name my-dev"]
writable = ["~/.cache/uv"]

[[lanes]]
name = "frontend"
path = "orchard-frontend"
repo = "git@bitbucket.org:example-co/orchard-frontend.git"
base = "dev"
setup = ["npm", "ci", "--legacy-peer-deps"]
writable = ["~/.npm"]
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }
merge_after = ["backend"]

[[lanes]]
name = "admin"
path = "orchard-admin"
repo = "git@bitbucket.org:example-co/orchard-admin.git"
base = "master"
setup = ["npm", "ci", "--legacy-peer-deps"]
writable = ["~/.npm"]
serve = { argv = ["npm", "start"], env = { BROWSER = "none", PORT = "{port}" }, url = "http://localhost:{port}", ready = { http = "/", within_secs = 120 } }

[[resources]]
name = "my-dev"
count = 1

[operators.investigator]
kind = "claude"
guidance = "Read the root CLAUDE.md and each repository's CLAUDE.md. Name the files, endpoints and screens the issue touches, and say which lanes it needs and why. Write nothing but your notes."

[operators.planner]
kind = "claude"
guidance = "Plan per lane: the change, the tests, the changelog entry, and how it is tried on my-dev."

[operators.reviewer]
kind = "codex"
guidance = "Hold the plan to guides/COLLABORATION_GUIDE.md."

[operators.reviewer.review]
reviewer = "codex"
review_first = "The plan at {plan} is for the repository at {worktree}. Check that the backend and frontend halves agree on the API. Write objections to {feedback}. If there are none, write exactly this line alone: {no_feedback}"
review_round = "The planner answered at {response} and updated the plan at {plan}. Reply at {feedback}. If you are satisfied, write exactly this line alone: {no_feedback}"
respond = "Feedback on your plan is at {feedback}. Edit the copy at {plan} and only that file, then answer each point at {response}."
respond_to_user = "The user says: {text}. Edit the copy at {plan} and only that file, then answer at {response}."
handoff = "The plan at {plan} was reviewed and is final."
no_feedback = "No further feedback."
cap = 4

[operators.implementer]
kind = "claude"
guidance = "Implement the lane's part of the finalized plan on branch {branch}, in this worktree only. Run the lane's checks before every commit. Never run a deploy."

[operators.lane-implementer]
kind = "claude"
args = ["--allowedTools", "Bash(uv run inv deploy:*)"]
guidance = "Implement the lane's part of the finalized plan on branch {branch}, in this worktree only. Run the lane's checks before every commit. You may deploy your lane to my-dev while you work; nothing you deploy is kept."
budget_usd = 30.0

[operators.code-reviewer]
kind = "claude"
guidance = "Hold the lane's branch to its repository's guides/COLLABORATION_GUIDE.md and to the finalized plan."

[operators.fixer]
kind = "claude"
guidance = "Address one round of review points on the branch. For each point, fix it or say in your response why not. Never run a deploy."

[operators.rebaser]
kind = "claude"
guidance = "Rebase the branch onto its moved base. Keep the change's intent on every conflict; when the base changed the same code for its own reasons, keep both. Run the lane's checks, then push."

[operators.tester]
kind = "claude"
env = ["aws-dev"]
guidance = "The backend is already deployed to my-dev and the frontends are already served; do not deploy or start a server. Never print a credential."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Issue #{issue.number}: {issue.title}\n\n{issue.body}\n\nThe lanes are {lanes.all}. Investigate and write your findings, including the lanes needed, to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }

[[stages]]
name = "decisions"
gate = { kind = "human", decision = "decisions", question = "Open decisions are in {inputs.notes}. Answer each in the note, or proceed with none to take the recommendations." }

[[stages]]
name = "plan"
operator = "planner"
context = "joined"
writes = ["plan"]
prompt = "Using {inputs.investigate.notes}, write one plan covering the lanes {lanes} of issue #{issue.number} to {plan}. The lead has decided: {decisions.decisions.note}"

[[stages]]
name = "review"
review = "reviewer"
context = "joined"
subject = "plan"
gate = { kind = "external", check = "review-finalized" }

[[stages]]
name = "implement"
operator = "lane-implementer"
context = "each"
needs = ["my-dev"]
prompt = "The plan at {inputs.plan} is final. Implement the {lane} part on {branch}, and commit. You hold my-dev while you work."
gate = { kind = "command", in = "lane", per_lane = { backend = ["sh", "-c", "uv run inv lint && uv run inv pytest"], frontend = ["sh", "-c", "CI=true npm test -- --watchAll=false"], admin = ["sh", "-c", "CI=true npm test"] } }

[[stages]]
name = "review-code"
context = "each"
reviewers = ["code-reviewer"]
implementer = "fixer"
on_dirty = "ask"
gate = { kind = "command", like = "implement" }

[[stages]]
name = "deploy"
context = "lane:backend"
without_lane = "base"
needs = ["my-dev"]
env = ["aws-dev"]
gate = { kind = "command", in = "lane:backend", network = "allow", argv = ["sh", "-c", "uv run inv link-env --env-name my-dev && uv run inv deploy -f"] }

[[stages]]
name = "deploy-check"
context = "root"
needs = ["my-dev"]
gate = { kind = "command", in = "root", network = "allow", argv = ["sh", "-c", "curl -fsS --retry 5 --retry-delay 10 https://api.my-dev.example.com/health"] }

[[stages]]
name = "try"
operator = "tester"
context = "joined"
needs = ["my-dev"]
services = ["frontend", "admin"]
before = { frontend = ["npm", "run", "link-env"], admin = ["npm", "run", "link-env"] }
writes = ["notes", { name = "evidence", dir = true }]
prompt = "my-dev runs backend commit {inputs.deploy.commit}. The frontend: {services.frontend}. The admin frontend: {services.admin}. The plan is at {inputs.plan}. Try issue #{issue.number} end to end. Write to {notes}, first line the result, then the commands and their output. Save screenshots and any file you produce under {evidence} with the Write tool, not cp or mv."

[[stages]]
name = "tried"
needs = ["my-dev"]
gate = { kind = "human", decision = "tried", confirm = true }

[[stages]]
name = "pr"
operator = "implementer"
context = "each"
writes = ["notes"]
prompt = "Push {branch} and open a pull request against {base.branch} with a self-contained body. {lane.merge_after} Write its id to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && git fetch -q origin && test \"$(git rev-parse HEAD)\" = \"$(git rev-parse \"origin/$DISPATCH_BRANCH\")\""] }

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks", provider = "bitbucket" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", provider = "bitbucket" }

[policy]
slots = 2
waiting_on_me = 2
decisions = { lanes = "ask", finalize = "ask", review-code = "auto" }
max_reruns = 3
on_dirty = { nudge = 1 }
min_free_gb = 10
evidence_keep_days = 30
refresh = true
trust_folders = true
confine = true
network = "deny"
ports = [3100, 3199]
rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.50, 4.0, 0.10], "claude-opus-5-5" = [4.0, 20.0, 5.0, 8.0, 0.20], "gpt-5-codex" = [1.25, 10.0] }
rebaser = "rebaser"
max_rebases = 2
fixer = "fixer"
max_fixes = 2
resolution_reviewer = "code-reviewer"
```

**What is read live and what is copied at take.**

| Key | Read from | An edit reaches |
|---|---|---|
| `[policy] slots`, `waiting_on_me`, `min_free_gb`, `rates` | the live `<project>.toml`, for the whole project and for its `.pr.toml` tickets too, on every pass (`rates` when a ticket's cost is read) | every ticket, at the next pass |
| `[supervisor] decides`, `may` | only the live `<project>.toml`, on every supervisor command | the running supervisor, at its next command |
| the rest of `[supervisor]` | only the live `<project>.toml`, when the seed and settings are written | the supervisor, when it is next started fresh |
| a code review stage's `style_rounds` | the live file (`<project>.pr.toml` for a ticket from a pull request), every round | a running review, at its next round |
| everything else, `refresh` included | the ticket's copy, made at take | tickets taken afterwards, and a running ticket after `dispatch restart <ticket>` |

To apply a fixed gate to a ticket that already failed on the old one,
run `dispatch restart <ticket>`, then answer its `rerun` question
`check` to run the new checks on the same work. Answering `check`
without the restart runs the old copy.

### Commands after a park and a close

`[after]` names a command to run when a ticket is parked and one to run
when it is closed, such as a script that tears down what the ticket's
stages brought up. Each is one argv. Either may be left out.

```toml fragment
[after]
park = ["./scripts/park.sh"]
close = ["./scripts/close.sh"]
```

- **When.** `park` runs once a park has stopped every attempt, session
  and service, before the ticket reads `parked`; the ticket reads
  `parking` while it runs and keeps its holds. `close` runs once a close
  has stopped everything, before the ticket's trees are removed; the
  ticket reads `closing`. Each park runs `park` once. A restart that
  goes straight through runs none; a held restart runs `park` for its
  park and keeps its holds, as a held restart does.
- **Who starts it.** Only the runner. A hand `dispatch close` of a
  ticket with a `close` command comes back `closing`, and the runner
  finishes it on its next pass; with no runner up it stays `closing`.
  `dispatch restart` that holds comes back `parking` the same way.
- **Where.** In the ticket's tree, or the project's `root` for a
  pipeline that works in place. A ticket with neither (closed before
  its tree was cut) runs it in its log directory, where a relative
  program such as `./scripts/close.sh` is not found.
- **Environment.** `DISPATCH_TICKET`; `DISPATCH_BRANCH` when every lane
  is on one branch; `DISPATCH_TREE`, the directory above; and
  `DISPATCH_WORKTREES`, one `<lane>=<path>` line per lane. Both path
  variables are set, empty when there is nothing to name. No
  `DISPATCH_LANE`, and no environment sets. A pipeline that works in
  place cuts no lane trees: `DISPATCH_WORKTREES` is empty, there is no
  `DISPATCH_BRANCH`, and `DISPATCH_TREE` is the `root`, your own
  checkout, so a script there must not loop over the lanes.
- **Sandbox.** Under `confine` it may write the ticket's trees, its log
  directory, and the `writable` paths of each lane at `path = "."` or
  with a tree cut for the ticket, as a root-context check may. In place
  no tree is cut, so only a lane at `.` counts. A tool that writes
  elsewhere (a container client's or a cloud tool's state under `~`) is
  refused; add the path to the `writable` of a lane that counts.
- **Output.** `tickets/<id>/after/<park|close>-<ms>/command.log`.
  `dispatch show` prints a `park command:` or `close command:` line
  with how it ended and the log.
- **Failure never undoes.** A non-zero exit, a program that cannot
  start, or the limit below is recorded on the ticket and shown by
  `dispatch show`; the park or close completes all the same.
- **The limit.** After 10 minutes its process group is killed and
  `timed out after 10 minutes` recorded. The kill reaches the process
  group only: work the command detaches (`setsid`, `set -m`, a daemon
  of its own) outlives it, and the containers a container daemon runs
  are not stopped by it. Once the command exits, anything it left in
  the background is not waited for.
- **A lost command is not run again.** A runner restart, or a
  `dispatch run --once` that exits, loses the command's exit. It is
  recorded as `lost with a runner restart; it may have run`. One whose
  process group is still running is waited for up to the limit, then
  killed; one whose group leader has already exited cannot be shown to
  be ours and is left running.
- **On close, keep the tree clean.** A command that writes into the
  tree can leave a change that keeps the tree from being removed.
- **While it runs**, `dispatch park` and `dispatch close` refuse the
  `parking` ticket, and so does a second `dispatch restart` of a held
  one.

## 9. The supervisor block

A project may have one supervisor: a long-lived Claude Code session
that watches the project's tickets and answers the decisions the owner
lets it. Its table is read only from the live `<project>.toml`, never
from a ticket's copy or the `.pr.toml`. See
[Supervisor](dispatch.md#supervisor).

```toml fragment
[supervisor]
guidance = "Keep Orchard's queue moving. The owner reviews every plan that touches the backend's API and merges every pull request."
read = ["CLAUDE.md", "guides/COLLABORATION_GUIDE.md"]
setup = ["git", "clone", "git@github.com:example-org/orchard-workspace.git", "."]
model = "sonnet"
decides = ["finalize", "rerun", "merge", "lanes", "tried"]
merges = false
may = ["restart"]
```

- **`guidance`** is what the supervisor is for, in your words. The seed
  opens with it. A running supervisor picks up a change to it only
  when it is started fresh. It must not be empty.
- **`read`** lists files to read first, relative to its workspace. An
  absolute path is refused.
- **`setup`** makes the workspace: one argv, or `[[supervisor.setup]]`
  entries with an `argv` each for several. Absent, it is
  `git clone <repo> .` for a project with a `repo`.
- **`model`** is the session's `--model`.
- **`decides`** lists the decisions the supervisor may answer. Every
  other decision is yours. A name is either one Dispatch asks of its
  own accord (`finalize`, `paused`, `rerun`, `pr`, `branch`, `lanes`,
  `refresh`, `review-cap`, `review-code`, `message`, `resolution`,
  `lost-send`, `service`) or one a gate of this file asks. `stuck`
  is never one: a template may name it, but its answer `released`
  is always yours. A gate's name is a human or external gate's
  `decision`, such as `tried`, or `merge` for a `pr-merged` gate that
  names none. A gate's decision is valid only while the file has that
  gate, so this fragment needs step 8's `merge` and `tried` stages. `decides` never takes an answer:
  `keep` or `check` in place of `rerun`, `recheck` in place of `pr`,
  `refresh` or `merge`, and `proceed` in place of a human gate's
  decision are refused, naming the decision to use.
- **`merges`** (default false) lets the supervisor merge a pull request
  itself once its checks pass and its body is clean, by giving it
  allow rules for `gh pr` and `git pull`. Orchard's pull requests are
  on Bitbucket and merged by the owner, so it stays false.
- **`may`** lists capabilities beyond decisions. `runner` lets it stop,
  start and restart the runner. `restart` lets it run
  `dispatch restart <ticket> [<stage>]` on its own project's tickets,
  in either mode: `--keep` for a note that says "build on top",
  `--discard` to throw the later work away. A bare restart to an
  earlier stage that would discard an agent's work or move a branch is
  refused, so a supervisor must choose; `--dry-run` shows both.
  Omit the key rather than write it empty.

## 10. A research project

Not every ticket ends in code. A research question ("find every place
the code does X and say which are guarded") wants a document whose
every claim was checked, and the stages above already hold the pieces:
an investigator that reads the tree, a writer, and a code review stage
that puts several reviewers on a branch at once. The document is
committed on the lane's branch, so the code review stage reviews it
the way it reviews code: a correctness reviewer opens each cited line,
a style reviewer reads it as its reader would, and an editor addresses
their points each round. The pull request lands the document in the
repository, and `ready` and `merge` are as in step 1.

Why the document is not a `{plan}` artifact: a workflow review stage
(`review = ..`, `subject = "plan"`, step 1) takes one reviewer. The
code review stage is the only stage that takes several, and it reviews
a branch, so the document goes on a branch.

Where questions come from: a GitHub issue on the repository with the
pipeline's label. The file below is a second project on the same
repository as step 1, with its own clone and its own label, so a
research ticket and a feature ticket never share a queue.

```toml
version = 1

[project]
name = "Research"
repo = "git@github.com:msull/switchboard.git"
base = "main"
space = "Dispatch · Research"

[source]
kind = "github"
repo = "msull/switchboard"
label = "research"

[[lanes]]
name = "repo"
path = "."

[operators.investigator]
kind = "claude"
#args = ["--mcp-config", "/path/to/research-mcp.json"]   # the tools a question needs beyond the tree: a wiki, a tracker
guidance = "Read CLAUDE.md and docs/design.md first. Answer the question from this tree and the tools you are given, nothing else. Every finding carries where you saw it: a file and line as they are in this worktree, or a URL. Say what you looked for and did not find, so the writer can state what is absent. Write nothing but your notes, and write them before your last turn ends: a turn that ends with no notes file is read as a failure, however many background agents are still working for you."

[operators.writer]
kind = "claude"
guidance = "Write the document for a reader who knows the repository but did not do the research. Open with the question and the answer in a paragraph, then the findings, one section per group, each claim followed by its source (file and line, or URL). A claim the notes do not support is marked Unverified, never dropped silently. End with a Sources section and a Not found section. Check every file and line against the worktree, not the notes."

[operators.correctness]
kind = "claude"
guidance = "Review the document for truth only. Open the file and line each claim cites and read it; a claim the source does not bear out, a cited line that says something else, or a place the document missed that the tree holds is a finding. Preferences are not."

[operators.style]
kind = "claude"
guidance = "Review the document as its reader: whether the opening answers the question, whether a section can be acted on, duplication, and length. Start every point with style:."

[operators.editor]
kind = "claude"
guidance = "Address one round of review points in the document on this branch. For each point, change the document or say in your response why not; a correctness point is settled by re-reading the cited source, not by rewording. Commit the change."

[[stages]]
name = "investigate"
operator = "investigator"
context = "root"
writes = ["notes"]
prompt = "Research question #{issue.number}: {issue.title}\n\n{issue.body}\n\nInvestigate and write your findings to {notes}."

[[stages]]
name = "lanes"
gate = { kind = "human", decision = "lanes" }   # one lane: auto below

[[stages]]
name = "write"
operator = "writer"
context = "each"
writes = ["notes"]
prompt = "Research question #{issue.number}: {issue.title}\n\n{issue.body}\n\nFrom the investigation at {inputs.notes}, write the document to docs/research/<date>-<slug>.md in this worktree, where <date> is today as YYYY-MM-DD and <slug> is a few lowercase words from the question joined by hyphens. Open it with a Provenance paragraph: the date, and each repository read with the commit it was read at (git rev-parse HEAD in its worktree, before you commit), so every file and line reference has a commit. If docs/research/ is new, add one line for it to the Layout table in README.md. Commit on branch {branch}; do not push. Write the document's path to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && test -n \"$(git ls-files docs/research)\""] }   # committed, and a document exists

[[stages]]
name = "review-doc"             # the document on the branch is reviewed like code: both reviewers at once, an editor on their points
context = "each"
reviewers = ["correctness", "style"]
implementer = "editor"
cap = 3
style_rounds = 2
commits = "fold"
gate = { kind = "command", like = "write" }

[[stages]]
name = "pr"
operator = "writer"
context = "each"
writes = ["notes"]
prompt = "The document at the path in {inputs.write.notes} on branch {branch} passed review. Push the branch and open a pull request against {base.branch} with gh (gh pr create --base {base.branch}). The body is the document's opening paragraph, then one line naming the path. No tool attribution anywhere. Write the PR number to {notes}."
gate = { kind = "command", in = "lane", argv = ["sh", "-c", "test -z \"$(git status --porcelain)\" && git fetch -q origin && test \"$(git rev-parse HEAD)\" = \"$(git rev-parse origin/$(git rev-parse --abbrev-ref HEAD))\""] }   # nothing uncommitted, and the branch is pushed

[[stages]]
name = "ready"
context = "each"
gate = { kind = "external", check = "pr-checks" }

[[stages]]
name = "merge"
context = "each"
gate = { kind = "external", check = "pr-merged", decision = "merge" }

[policy]
slots = 2
waiting_on_me = 3
trust_folders = true      # asked once per clone; answered for agent stages' agents
rates = { "claude-sonnet-5-5" = [2.0, 10.0, 2.50, 4.0, 0.10], "claude-opus-5-5" = [4.0, 20.0, 5.0, 8.0, 0.20] }
decisions = { lanes = "auto", review-code = "auto" }
```

- **The investigator's `args`** is where tools beyond the tree go: a
  wiki, a tracker, a document store, each an MCP server named in a
  `--mcp-config` file. The server's own permission rules still apply;
  Dispatch adds none.
- **`write`'s gate** is the stage's contract: the tree is committed
  and a document exists. The review stage reuses it with `like`, so a
  review that ends with an uncommitted edit is refused rather than
  published.
- **`reviewers`** on a document: the correctness reviewer's guidance
  says to open each cited source, since a plausible claim with a wrong
  line number is the usual failure. A reviewer named `style` counts as
  wording for `style_rounds`, as in step 2.
- **`trust_folders`** is not optional here in practice: without it,
  the first investigator in a clone nobody has trusted waits on the
  folder trust question before it reads a line.
- **The date in the name and the Provenance paragraph** are what let
  a document age: the directory sorts in the order questions were
  answered, and a line number cited without the commit it was read at
  stops meaning anything after the next merge.
- **No `plan` and no `review`**: the question is the plan. A question
  too wide to answer in one document is two issues.
- **What to read while it runs:** `dispatch show <ticket>` names the
  branch and each round's points; `dispatch tail <ticket>` shows the
  agents; the pull request is the document.

## 11. Review checklist

Each row is a key from the steps above, and what goes wrong without it.

| Key | Without it |
|---|---|
| `[project] base`, a lane's `base` | the lane branches from `main` (or the project's `base`), which may not be its integration branch |
| `[source] lane_hints` | every multi-lane ticket asks which lanes, with no suggestion |
| `{decisions.<name>.note}` in a prompt | the answers typed at a human gate never reach the next agent, and the plan is revised to them afterwards |
| a lane's `setup` | the first agent installs dependencies itself, and gates fail on a cold tree |
| a lane's `serve` | a stage cannot serve that lane; `services` naming it is refused |
| a lane's `writable` | under `confine`, the lane's tools fail writing their caches |
| a lane's `merge_after` | lanes merge in any order, and a frontend can land before the endpoint it calls |
| `[[resources]]` with `count = 1` | two tickets deploy to one stack and overwrite each other |
| an operator's `guidance` | every prompt starts cold, with no project rules |
| an operator's `args` | the agent runs with default flags and asks before every tool its rules do not allow |
| an operator's `env` | the agent has no credentials, and looks for them on disk |
| an operator's `budget_usd` | nothing today: budget reporting is not built |
| a stage's `writes` | later stages have no `{inputs.<name>}` to read |
| `writes = [{ name = "evidence", dir = true }]` | screenshots and rendered files land in the worktree or `/tmp`, and are gone with the tree |
| `evidence_keep_days` | a closed ticket's evidence is removed after 30 days |
| a command `gate` on an agent stage | the stage completes when the agent stops, tests failing or not |
| `per_lane` | one command must suit every lane's toolchain |
| `like = "implement"` | the review's accepted head is never checked |
| `reviewers`, `implementer` | the branch is published unreviewed |
| `cap` | three passes, then a `review-cap` question |
| `style_rounds` | wording points keep the review going until the cap |
| `commits` | the fix rounds stay as separate commits |
| `review-code = "auto"` | every round with open points is a question |
| `needs` | the stage runs while another ticket owns the stack |
| `without_lane = "base"` | a ticket without that lane is tried against whatever the stack last held |
| a deploy-check stage | a deploy that exited 0 against a stack that does not answer goes to the tester |
| `services`, `before` | the tester starts its own servers, on ports and links of its guessing |
| a stage's `env` on a command gate | the gate runs with only the runner's environment |
| `[policy] ports` | `services` is refused |
| `provider` | the provider is guessed from the lane's remote |
| `checks = "none"` | a repository without CI asks about missing checks every time |
| `rebaser` | every conflicting pull request is a question |
| `fixer` | every red pull request is a question |
| `resolution_reviewer` | the last code review stage's first non-`style` reviewer checks a resolution |
| `slots` | one ticket at a time |
| a stage's `counts` | a ticket at the stage counts against `slots` while an attempt runs or a resource is held there |
| `waiting_on_me` | the project stops starting work at two pending decisions |
| `max_reruns` | three failures, then the ticket parks |
| `on_dirty` | one nudge, then a question |
| `min_free_gb` | nothing new starts below 10 GB free |
| `refresh` | (default on) turning it off implements plans on stale branches |
| `trust_folders` | in a clone nobody has trusted, the agent waits on the folder trust question, and no decision is raised |
| `confine`, `network` | setup and gates can write anywhere the runner can and reach anything |
| `rates` | the built-in default table prices the current Haiku, Sonnet and Opus; any other model is named as unpriced |
| `[supervisor] decides` | every decision is the owner's |
| `[supervisor] merges` | the supervisor reports a green pull request and stops |
| `[supervisor] may` | runner and ticket restarts stay the owner's |
