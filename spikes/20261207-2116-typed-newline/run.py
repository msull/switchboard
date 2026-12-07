#!/usr/bin/env python3
"""Run as `python3 -I run.py [case ...]`. Spends a few haiku turns.

Sends each case into an interactive Claude Code pane with the tmux commands
`src/adapters/tmux.rs` uses, then reads what the transcript recorded.
"""

import glob
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

HOME = os.environ["HOME"]
SOCKET = f"switchboard-test-481-{os.getpid()}"
LABEL = "Owner message: "
LONG = "This sentence pads the owner message so it is long. "

CASES = {
    # name: (how, text)
    "typed-2": ("typed", "d1 file, d2 no\n" + LABEL + "ship after lunch"),
    "typed-blank": (
        "typed",
        "d1 file, d2 no\n" + LABEL + "first line\n\nthird line\nfourth line\nfifth line",
    ),
    "typed-long": ("typed", "d1 file\n" + LABEL + LONG * 24),
    "typed-4k": ("typed", "d1 file\n" + LABEL + "\n".join([LONG * 4] * 20) + " END"),
    "backslash-2": ("backslash", "d1 file, d2 no\n" + LABEL + "ship after lunch"),
    "paste-2": ("paste", "d1 file, d2 no\n" + LABEL + "ship after lunch"),
    "paste-3": ("paste", "d1 file, d2 no\n" + LABEL + "one\ntwo"),
    "paste-5": ("paste", "d1 file, d2 no\n" + LABEL + "one\ntwo\nthree\nfour"),
    "paste-4k": ("paste", "d1 file\n" + LABEL + "\n".join([LONG * 4] * 20) + " END"),
    # Endings that could keep the final Enter from submitting.
    "end-backslash": ("typed", "d1 file\n" + LABEL + "the folder is C:\\"),
    "end-at": ("typed", "d1 file\n" + LABEL + "see @not"),
    "end-at-space": ("typed", "d1 file\n" + LABEL + "see @not "),
    "end-slash": ("typed", "d1 file\n" + LABEL + "then run /comp"),
    "line-slash": ("typed", "d1 file\n" + LABEL + "then run\n/compact"),
    "end-emoji": ("typed", "d1 file\n" + LABEL + "nice :smil"),
    "tab": ("typed", "d1 file\n" + LABEL + "a\tb"),
    "blank-first": ("typed", "d1 file\n\n\n" + LABEL + "after two blank lines"),
    # The same endings with one space after, and the same characters mid text.
    "guard-backslash": ("typed", "d1 file\n" + LABEL + "the folder is C:\\ "),
    "guard-emoji": ("typed", "d1 file\n" + LABEL + "nice :smil "),
    "mid-backslash": ("typed", "d1 file\n" + LABEL + "ends C:\\\nnext line"),
    "mid-emoji": ("typed", "d1 file\n" + LABEL + "nice :smil\nnext line"),
    "full-emoji": ("typed", "d1 file\n" + LABEL + "nice :smile: done"),
    "paste-end-backslash": ("paste", "d1 file\n" + LABEL + "the folder is C:\\"),
    "paste-end-emoji": ("paste", "d1 file\n" + LABEL + "nice :smil"),
}


def tmux(*args, stdin=None):
    return subprocess.run(
        ["tmux", "-L", SOCKET, "-f", "/dev/null", *args],
        input=stdin,
        capture_output=True,
        check=True,
    ).stdout.decode()


def write(target, data):
    for i in range(0, len(data), 512):
        tmux("send-keys", "-t", target, "-H", *[f"{b:02x}" for b in data[i : i + 512]])


def screen(target):
    return tmux("capture-pane", "-p", "-t", target).rstrip()


def send(target, how, text):
    if how == "typed":
        write(target, text.encode())
    elif how == "backslash":
        write(target, text.replace("\n", "\\\r").encode())
    else:
        tmux("load-buffer", "-b", "sb", "-", stdin=text.encode())
        tmux("paste-buffer", "-p", "-r", "-d", "-b", "sb", "-t", target)


def user_records(sid):
    out = []
    for path in glob.glob(f"{HOME}/.claude/projects/*/{sid}.jsonl"):
        with open(path) as f:
            for line in f:
                r = json.loads(line)
                content = r.get("message", {}).get("content")
                if r.get("type") == "user" and not r.get("isMeta"):
                    if isinstance(content, list):
                        content = "".join(c.get("text", "") for c in content)
                    out.append((r.get("turnOrigin"), content))
                if r.get("type") == "queue-operation":
                    out.append(("queued", r.get("content")))
    return out


def short(s):
    return s if len(s) <= 400 else f"{s[:250]} [...{len(s)} chars...] {s[-120:]}"


def run(name, how, text, cwd):
    sid = str(uuid.uuid4())
    env = [f"{k}={os.environ[k]}" for k in ("HOME", "PATH", "USER", "SHELL")]
    tmux(
        "new-session", "-d", "-s", name, "-x", "200", "-y", "50", "-c", cwd,
        "env", "-i", *env, "TERM=xterm-256color", "LANG=en_US.UTF-8",
        "claude", "--model", "haiku", "--session-id", sid, "--tools", "",
        "--append-system-prompt", "Reply with the single word ok and nothing else.",
    )
    target = f"={name}:"
    for _ in range(60):
        time.sleep(0.5)
        if "❯" in screen(target):
            break
    time.sleep(3)
    flag = tmux("display", "-p", "-t", target, "#{bracket_paste_flag}").strip()
    send(target, how, text)
    time.sleep(0.15)  # ENTER_DELAY
    before = screen(target)
    write(target, b"\r")
    time.sleep(14)
    print(f"=== {name} ({how}, {len(text)} chars, {text.count(chr(10)) + 1} lines, 2004={flag})")
    print("--- screen at the Enter (last 14 rows)")
    print("\n".join(before.splitlines()[-14:]))
    records = user_records(sid)
    print(f"--- {len(records)} user record(s)")
    for origin, content in records:
        body = content or ""
        print(f"origin={origin!r} pasted_content={'<pasted_content' in body}")
        print(repr(short(body)))
        plain = body.replace("\r", "\n")
        print(f"sent text found whole: {text in plain}")
    print(flush=True)
    tmux("kill-session", "-t", f"={name}")


def main():
    cwd = tempfile.mkdtemp(prefix="sb-spike-481-", dir=f"{HOME}/code_repos")
    open(f"{cwd}/notes.md", "w").close()
    try:
        for name in sys.argv[1:] or CASES:
            run(name, *CASES[name], cwd)
    finally:
        subprocess.run(["tmux", "-L", SOCKET, "kill-server"], capture_output=True)
        shutil.rmtree(cwd, ignore_errors=True)


main()
