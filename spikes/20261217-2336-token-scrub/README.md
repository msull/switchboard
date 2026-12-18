Question: Does removing the token and secrets with `set-environment -r` in the `new-session` stdin script leave them unreadable from the tmux server, with no gap, on tmux 3.2 and 3.8, while the pane keeps them?
Answer: From `show-environment` yes (no gap, processes keep the values), but `show-messages` still prints the whole `new-session` line unless `set-option -s message-limit 0` runs first in the same script.

# Token and secrets on the tmux server

## Commands

```sh
python3 -I run.py /opt/homebrew/bin/tmux      # 3.8
python3 -I run.py <tmux-3.2 build>/tmux       # release tarball tmux-3.2, ./configure --enable-utf8proc; make
python3 -I ps_env.py
```

`run.py` uses only `switchboard-test-*` sockets in a temp directory, with a
clean environment and fake values, and kills its servers.

## Output

`run.py`, both versions: `output.txt`. `ps_env.py` on macOS 27.2:

```
/bin/sleep: environment not shown
/bin/zsh: environment not shown
node (Homebrew): environment shown
```

## Recommendation

One stdin script, in this order:

```
set-option -s message-limit 0
new-session -d -s <id> ... -e ...
set-environment -t <id> -r SWITCHBOARD_RECORD_TOKEN
set-environment -t <id> -r <each secret name>
```

- `-r`, not `-u`: with `-u` a window opened later takes the value from the
  server's global environment.
- For sessions already running: the same `set-environment -r` lines plus
  `set-option -s message-limit 0`, which also empties the log.
- A test should read `show-messages` as well as `show-environment`; with no
  attached client it needs `tmux -C attach` (3.2 and 3.8 both answer).
- Not covered: a client of the socket can set a hook (run here) before a
  spawn.
