#!/usr/bin/env python3
"""How long a client that does not answer holds a killed server, and what it says."""

import os
import signal
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.dont_write_bytecode = True
import run  # noqa: E402

try:
    run.spawn("old0")
    old = int(run.server_pid())
    client = run.attach("old0")
    os.kill(client, signal.SIGSTOP)
    run.tmux("kill-server")
    for wait in (0, 2, 5, 15):
        time.sleep(wait)
        ls = run.tmux("list-sessions")
        new = run.spawn("new")
        print(
            f"+{wait}s: old server alive={run.alive(old)} "
            f"list-sessions rc={ls.returncode} {ls.stderr.strip()!r} "
            f"spawn rc={new.returncode} {new.stderr.strip()!r}"
        )
    os.kill(client, signal.SIGCONT)
    os.waitpid(client, 0)
    time.sleep(0.2)
    new = run.spawn("new")
    print(f"client resumed: old server alive={run.alive(old)} spawn rc={new.returncode}")
finally:
    run.tmux("kill-server")
