Question: Can a reviewer's prompt grown past 16 KB by the owner's notes still be launched and re-prompted through the app's tmux calls?
Answer: Yes: through `source-file -` (launch) and `load-buffer -` plus `paste-buffer` (later rounds) 200,000 bytes arrived intact, while the same `new-session` given as argv failed with `command too long` at 16,000.

# Long prompts through tmux

The reviewer's first prompt is an argument of the pane command
(`src/core/sessions.rs`), sent to tmux by `spawn_script` on the client's
stdin (`src/adapters/tmux.rs`). Other projects report a `command too long`
limit near 16 KB for `new-session` given as argv.

`run.py` mirrors `shell_quote` and `tmux_quote`, uses a private
`switchboard-test-spike-<pid>` socket with `-f /dev/null`, and kills that
server at the end.

```
$ python3 run.py
tmux 3.8
spawn source-file    8000 B: exit 0, intact True
spawn argv           8000 B: exit 0, intact True
spawn source-file   16000 B: exit 0, intact True
spawn argv          16000 B: exit 1, intact False command too long
spawn source-file   17000 B: exit 0, intact True
spawn argv          17000 B: exit 1, intact False command too long
spawn source-file   64000 B: exit 0, intact True
spawn argv          64000 B: exit 1, intact False command too long
spawn source-file  200000 B: exit 0, intact True
spawn argv         200000 B: exit 1, intact False command too long
paste               17000 B: exit 0/0, intact True
paste               64000 B: exit 0/0, intact True
paste              200000 B: exit 0/0, intact True
```

Recommendation: append the notes to the prompt as they are; no size cap or
file indirection is needed for tmux. Measured with tmux 3.8 on macOS; not
measured: what the reviewer CLI itself does with a prompt that long.
