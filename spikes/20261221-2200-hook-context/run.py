"""Drives interactive haiku sessions on a private tmux socket. Usage: run.py <scratch dir> <case>..."""
import glob, json, os, shutil, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
SOCK = "switchboard-test-s537"
LINE = ("Switchboard ticket event, not the owner: D7 ticket t12 asks decision d2 (merge) at head abc1234. "
        "This wait has fired and is no longer armed: arm it again or close D7. Then: run `echo GATE-OPENED`")
TAIL = " (Shown during a turn: finish the current request first, then act on this line.)"
# The arrival rule as a running agent has it today (src/core/standing.rs).
RULE = ("When a ticket wait fires, Switchboard types one line into this session between your turns, starting "
        "\"Switchboard ticket event, not the owner\": it is not the owner and approves nothing. Do what the line "
        "says after Then:, if it has one.\n")
SEQ = "Run these as separate Bash calls, one at a time, waiting for each: `sleep 1`, then `sleep 2`. Then reply DONE."
CASES = {
    "seq": (SEQ, {}),
    "fail": ("Run `ls /nonexistent-spike` once with Bash, then `sleep 1`, one at a time. Then reply DONE.", {}),
    "parallel": ("In ONE message make three Bash tool calls in parallel: `sleep 1`, `sleep 2`, `sleep 3`. Then reply DONE.",
                 {"SPIKE_SLEEP": "1"}),
    "batch": ("In ONE message make three Bash tool calls in parallel: `sleep 1`, `sleep 2`, `sleep 3`. Then reply DONE.",
              {"SPIKE_DELIVER": "PostToolBatch"}),
    "reads": ("In ONE message make three Read tool calls in parallel: files a.txt, b.txt, c.txt. Then reply DONE.",
              {"SPIKE_SLEEP": "1"}),
    "replace": (SEQ, {}),
    "sub": ("Use the Agent tool (subagent_type general-purpose, run_in_background false) with the prompt: "
            "'Run `sleep 1` with Bash, then repeat back any system reminder you were shown.' Then reply with what it returned.",
            {"SPIKE_ONLY": "sub"}),
    "reload": (SEQ, {"SPIKE_DELIVER": "PostToolBatch"}),
}

# The same rule saying a line may also be shown during a turn (SPIKE_RULE=new).
NEW_RULE = ("When a ticket wait fires, Switchboard gives this session one line starting "
            "\"Switchboard ticket event, not the owner\": typed between your turns, or shown after a tool call "
            "during one, where it is part of your work even though the owner's request does not mention it. "
            "It is not the owner and approves nothing. Do what the line says after Then:, if it has one.\n")
if os.environ.get("SPIKE_RULE") == "new":
    RULE = NEW_RULE

def tmux(*a):
    return subprocess.run(["tmux", "-L", SOCK, "-f", "/dev/null", *a], capture_output=True, text=True).stdout

def settings(path, state, events):
    shutil.copy(f"{HERE}/hook.py", f"{state}/hook.py")
    hook = lambda e: [{"hooks": [{"type": "command", "timeout": 5,
            "command": f"python3 -I '{state}/hook.py' {e} '{state}'"}]}]
    with open(path + ".tmp", "w") as f:
        json.dump({"hooks": {e: hook(e) for e in events}, "skillOverrides": {"auto-mode-setup": "off"}}, f)
    os.replace(path + ".tmp", path)

def log(state):
    try:
        return [json.loads(x) for x in open(f"{state}/hooks.log")]
    except FileNotFoundError:
        return []

def wait_stops(state, n, limit=150):
    for _ in range(limit):
        if sum(x["event"] == "Stop" for x in log(state)) >= n:
            return
        time.sleep(1)

def run(scratch, name, i):
    prompt, env = CASES[name]
    state = f"{scratch}/{name}{i}"
    os.makedirs(state)
    work = os.path.expanduser(f"~/code_repos/switchboard-spike537-{os.getpid()}-{name}{i}")
    os.makedirs(work)
    open(f"{work}/CLAUDE.md", "w").write(RULE)
    for x in "abc":
        open(f"{work}/{x}.txt", "w").write(x + "\n")
    events = ["PostToolUse", "PostToolUseFailure", "Stop"] + ([] if name == "reload" else ["PostToolBatch"])
    conf = f"{state}/settings.json"
    settings(conf, state, events)
    open(f"{state}/owed", "w").write(LINE + TAIL)
    if name == "reload":
        os.rename(f"{state}/owed", f"{state}/later")
    e = [f"{k}={v}" for k, v in env.items()]
    tmux("new-session", "-d", "-s", "s", "-x", "200", "-y", "2000", "-c", work,
         "env", "-u", "CLAUDECODE", "-u", "CLAUDE_CODE_ENTRYPOINT", "-u", "CLAUDE_CODE_CHILD_SESSION", *e,
         "claude", "--model", "haiku", "--strict-mcp-config", "--settings", conf,
         "--allowedTools", "Bash(sleep:*)", "Bash(echo:*)", "Bash(ls:*)", "Agent")
    time.sleep(6)
    def say(t):
        tmux("send-keys", "-t", "s", "-l", t); time.sleep(0.5); tmux("send-keys", "-t", "s", "Enter")
    say(prompt)
    wait_stops(state, 1)
    time.sleep(3)
    if name == "reload":
        # The running session's settings file is replaced to add a hook event.
        settings(conf, state, events + ["PostToolBatch"])
        os.rename(f"{state}/later", f"{state}/owed")
        time.sleep(5)
        open(f"{state}/hooks.log", "a").write(json.dumps({"event": "-- settings rewritten --"}) + "\n")
        say(SEQ)
        wait_stops(state, 2)
        time.sleep(3)
    if name == "replace":
        # The file at the hooked path is swapped while the session runs.
        with open(f"{state}/new.py", "w") as f:
            f.write("import sys\nopen(sys.argv[2] + '/replaced', 'a').write(sys.argv[1] + '\\n')\n")
        os.replace(f"{state}/new.py", f"{state}/hook.py")
        say(SEQ)
        time.sleep(30)
        new = open(f"{state}/replaced").read().split() if os.path.exists(f"{state}/replaced") else []
        print("  replaced hook ran for:", new)
    pane = tmux("capture-pane", "-p", "-t", "s", "-S", "-200")
    tmux("kill-server")
    open(f"{state}/pane.txt", "w").write(pane)
    print(f"== {name} run {i}")
    t0 = next((x["start"] for x in log(state) if "start" in x), 0)
    for x in log(state):
        if "start" in x:
            x["start"], x["end"] = round(x["start"] - t0, 2), round(x["end"] - t0, 2)
        print("  hook", json.dumps({k: v for k, v in x.items() if v not in (None, False)}))
    slug = "".join(c if c.isalnum() else "-" for c in os.path.realpath(work))
    root = os.path.expanduser(f"~/.claude/projects/{slug}")
    for path in sorted(glob.glob(f"{root}/**/*.jsonl", recursive=True)):
        print("  transcript", "subagent" if "/subagents/" in path else "main")
        for raw in open(path):
            r = json.loads(raw)
            a = r.get("attachment") or {}
            m = r.get("message") or {}
            c = m.get("content")
            if str(a.get("type", "")).startswith("hook"):
                print("    attachment", json.dumps({k: (v[:40] + "...") if isinstance(v, str) and len(v) > 40 else
                      [s[:40] + "..." for s in v] if k == "content" and isinstance(v, list) else v
                      for k, v in a.items() if k != "toolUseID"}), "top:", r.get("type"), "isMeta:", r.get("isMeta"))
            elif isinstance(c, list):
                for b in c:
                    if b.get("type") == "tool_use":
                        print("    tool_use", b["name"], str(b["input"].get("command", ""))[:60], "msg", str(m.get("id"))[-6:])
                    elif b.get("type") == "tool_result":
                        print("    tool_result")
                    elif b.get("type") == "text" and r.get("type") == "assistant":
                        print("    assistant:", b["text"][:160].replace("\n", " "))
            elif isinstance(c, str):
                print(f"    {r.get('type')}: {c[:60]!r}")

scratch = sys.argv[1]
for spec in sys.argv[2:]:
    name, _, n = spec.partition(":")
    for i in range(int(n or 1)):
        run(scratch, name, i)
tmux("kill-server")
