#!/usr/bin/env python3
"""Long pane commands through the app's two tmux paths, on a private test server."""
import os, subprocess, tempfile, time

SOCK = f"switchboard-test-spike-{os.getpid()}"
T = ["tmux", "-L", SOCK, "-f", "/dev/null"]
tmp = tempfile.mkdtemp()

def sh_quote(s):  # as src/adapters/tmux.rs shell_quote
    return "'" + s.replace("'", "'\\''") + "'"

def tmux_quote(s):  # as src/adapters/tmux.rs tmux_quote
    for c in ["\\", '"', "$", "~"]:
        s = s.replace(c, "\\" + c)
    return '"' + s.replace("\n", "\\n").replace("\r", "\\r") + '"'

def prompt(n):
    line = "> a note's \"point\" costs $5 ~ # not a comment\n"
    return (line * (n // len(line) + 1))[:n - 1] + "Z"

def wait_for(path, n):
    for _ in range(100):
        if os.path.exists(path) and os.path.getsize(path) >= n:
            break
        time.sleep(0.05)
    return open(path, "rb").read() if os.path.exists(path) else b""

def run(*a, **k):
    return subprocess.run(T + list(a), capture_output=True, **k)

print(subprocess.run(["tmux", "-V"], capture_output=True, text=True).stdout.strip())
try:
    run("new-session", "-d", "-s", "keep", "sleep 600", check=True)
    for n in (8_000, 16_000, 17_000, 64_000, 200_000):
        p = prompt(n)
        for how in ("source-file", "argv"):
            out = f"{tmp}/{how}-{n}"
            cmd = " ".join(sh_quote(a) for a in ["sh", "-c", 'printf %s "$1" > "$0"; sleep 30', out, p])
            name = f"{how}-{n}"
            if how == "source-file":
                script = f'new-session -d -s "{name}" {tmux_quote(cmd)}\n'
                r = run("start-server", ";", "source-file", "-", input=script.encode())
            else:
                r = run("new-session", "-d", "-s", name, cmd)
            got = wait_for(out, len(p)) if r.returncode == 0 else b""
            print(f"spawn {how:11} {n:>7} B: exit {r.returncode}, intact {got == p.encode()} {r.stderr.decode().strip()[:80]}")
    # A later round: load-buffer from stdin, then paste-buffer into a running pane.
    for n in (17_000, 64_000, 200_000):
        p = prompt(n)
        out = f"{tmp}/paste-{n}"
        run("new-session", "-d", "-s", f"paste-{n}",
            f"stty raw -echo; head -c {n} > {sh_quote(out)}; sleep 30", check=True)
        time.sleep(0.5)
        a = run("load-buffer", "-b", "b", "-", input=p.encode())
        b = run("paste-buffer", "-p", "-r", "-d", "-b", "b", "-t", f"paste-{n}")
        got = wait_for(out, n)
        print(f"paste             {n:>7} B: exit {a.returncode}/{b.returncode}, intact {got == p.encode()}")
finally:
    run("kill-server")
