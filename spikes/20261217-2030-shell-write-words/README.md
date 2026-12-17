Question: What does the current `shell_write_target` return for its present test cases, the issue's four commands, and operators, expansions and comments written against them?
Answer: The seven present cases pass; the issue's four give a cut path (`…/Application/review.md`, `my`, `my`, `my\`), and it also lists paths for `echo "a > b"`, `ls # > old.md`, `$VAR`, `~`, `>|out`, `cd /x; …` and `cd /x&&cat`, while `1>out` and `&>out` give nothing.

# Current shell-write parsing

`run.sh <repo root>` cuts `shell_write_target` and `unquote` out of
`src/adapters/transcript.rs`, compiles them with `rustc` beside `cases.rs`,
and prints each result. Run on 2026-12-17 at commit 170cda5e; `$REPO` must
be a checkout of that commit, since the script does not compile against the
splitter that replaced `unquote`.

```sh
sh run.sh "$REPO"
```

```
"cd /w/orchard && cat > plans/a.md <<'EOF'\n# hi\nEOF" -> Some("/w/orchard/plans/a.md")
"cat >plans/a.md <<EOF" -> Some("plans/a.md")
"echo x >> \"/abs/b.md\"" -> Some("/abs/b.md")
"printf x | tee -a notes.md" -> Some("notes.md")
"cargo test 2>/dev/null" -> None
"cargo test 2>&1 | head" -> None
"ls -la" -> None
"cd \"/Users/me/Library/Application Support/Switchboard/standing/ops\" && cat > review.md <<'EOF'" -> Some("/Users/me/Library/Application/review.md")
"cat > \"my notes.md\"" -> Some("my")
"echo x | tee \"my notes.md\"" -> Some("my")
"cat > my\\ notes.md" -> Some("my\\")
"echo \"a > b\"" -> Some("b")
"cd \"/a b\"; cat > f" -> Some("/a/f")
"cd /x; cat > f" -> Some("/x;/f")
"cd /x&&cat >f" -> Some("/x&&cat/f")
"cat > $OUT/f" -> Some("$OUT/f")
"cat > ~/f" -> Some("~/f")
"echo x 1>out" -> None
"echo x &>out" -> None
"echo x >|out" -> Some("|out")
"ls # > old.md" -> Some("old.md")
"cat > f # it's" -> Some("f")
```

## Recommendation

Add the issue's commands and the operator, expansion and comment forms to the
`shell_write_targets` test with the results the new splitter should give.
