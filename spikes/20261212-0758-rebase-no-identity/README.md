Question: What does `git rebase` do with no committer identity, can it be told from a conflict, and can a test force that state on any machine?
Answer: A replayed pick fails (merge backend exit 128 with no unmerged files; conflicts exit 1 with unmerged files), committer env fixes it, and empty local `user.name`/`user.email` in the clone forces it over any global identity.

# Rebase with no committer identity

## Commands

```sh
./run.sh            # throwaway repos under mktemp, output in output.txt
```

git 2.54.0 (Apple Git-157), macOS.

## The crate's test, run by hand in a `git archive` copy of 5f0c873

With the two `config --local user.*` lines removed from `hooked_origin_and_clone`, the test
binary built first and then run with `HOME` and `XDG_CONFIG_HOME` set to a directory holding
only `useConfigOnly = true`:

```
== issue recipe
dispatch/src/git.rs:4339:9: assertion failed: cli.rebase_onto(&lane, "origin/main").unwrap()
test result: FAILED. 0 passed; 1 failed
== GIT_COMMITTER_NAME/EMAIL set on the test process (git() strips GIT_*)
test result: FAILED. 0 passed; 1 failed
== normal HOME, fixture lines removed
test result: ok. 1 passed
== git::tests under the recipe
a_confined_check_writes_its_tree_and_is_refused_outside_it ... FAILED (git.rs:5438)
dispatchs_own_git_calls_run_no_hook ... FAILED
test result: FAILED. 69 passed; 2 failed; 1 ignored
== .env("GIT_COMMITTER_NAME"/"EMAIL") added to the Command in GitCli::rebase, recipe again
test result: ok. 1 passed
```

`env HOME=$(mktemp -d) cargo ...` makes rustup download a whole toolchain into that
directory; set `CARGO_HOME` and `RUSTUP_HOME`, or run the built test binary.

## Recommendation

Test with `git config --local user.name ''` and `user.email ''` in the fixture clone: no
process environment needed. Tell a conflict from another failure by `git ls-files -u`
before the abort, not by the exit status alone. Under `rebase.backend=apply` an identity
failure leaves HEAD detached and `--abort` refuses, so restore the branch explicitly or
pass `--merge`.
