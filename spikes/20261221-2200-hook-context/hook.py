"""Spike hook: logs each call; hands the owed line over once, by renaming it."""
import json, os, sys, time

start = time.time()
event, state = sys.argv[1], sys.argv[2]
p = json.load(sys.stdin)
agent = p.get("agent_id")
shown = False
owed = os.path.join(state, "owed")
want = os.environ.get("SPIKE_ONLY", "any")  # any | main | sub
ok = want == "any" or (want == "sub") == bool(agent)
out = None
if ok and event in os.environ.get("SPIKE_DELIVER", "PostToolUse,PostToolUseFailure").split(","):
    try:
        claim = f"{owed}.{os.getpid()}"
        os.rename(owed, claim)
        line = open(claim).read().strip()
        out = {"hookSpecificOutput": {"hookEventName": event, "additionalContext": line}}
        shown = True
    except FileNotFoundError:
        pass
time.sleep(float(os.environ.get("SPIKE_SLEEP", "0")))
with open(os.path.join(state, "hooks.log"), "a") as f:
    cmd = (p.get("tool_input") or {}).get("command")
    f.write(json.dumps({"event": event, "start": round(start, 3), "end": round(time.time(), 3),
                        "agent": bool(agent), "tool": p.get("tool_name"), "cmd": cmd,
                        "batch": len(p.get("tool_calls", [])) or None, "shown": shown}) + "\n")
if out:
    print(json.dumps(out))
