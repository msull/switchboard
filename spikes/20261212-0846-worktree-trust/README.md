Question: In worktrees of one clone, when does Claude Code ask to trust the folder, and does a trusted clone ask again for a branch that brings its own hooks and allow rules?
Answer: It asks once per clone (the main checkout's root), never again for that clone's other worktrees, and a later branch's SessionStart hook runs with no question (Claude Code 2.1.346, macOS).

# Trust across worktrees

Run from any scratch directory: `./run.sh`. It makes two throwaway clones
(`project`, `lane`) under a temp directory, lays worktrees out as Dispatch
does (a ticket tree with a lane worktree inside it), and starts interactive
`claude` in each on a `switchboard-test-*` tmux socket. `CLAUDE_CONFIG_DIR`
is a temp directory, so the real `~/.claude.json` and login are not used, and
no prompt is sent, so nothing is billed. Full screens are in `output.txt`.

| Started in | Asked? |
| --- | --- |
| first ticket tree, clone never trusted | yes; `$W/repos/project` recorded |
| same tree again | no |
| second ticket tree, same clone | no |
| lane worktree inside the first tree (another clone) | yes; `$W/repos/lane` recorded |
| lane worktree inside the second tree | no |
| new branch adding `.claude/settings.json` (hook and allow rule) | no; the hook ran |

The dialog names the main checkout and says "Saying yes trusts that whole
repository, including anything added there later, and its settings can run
commands." The menu is `No, exit` (selected) then
`Yes, I trust this folder and its repository`; Down then Enter accepts.

## Recommendation

Say "asked once per clone of Dispatch's, and remembered", not "every fresh
worktree asks". Do not describe `trust_folders = false` as a guard on a
pull-request head once the clone has been trusted.

## Not measured

The app's own `session.trust` path, an older Claude Code, a declined ancestor
directory (anthropics/claude-code#97991), Linux.
