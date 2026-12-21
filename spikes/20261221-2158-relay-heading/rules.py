"""Manual mode, one `-p` run per command shape: a shape no rule covers is listed as a permission denial."""
import json, os, shutil, subprocess
HOME = os.environ["HOME"]
root = f"{HOME}/code_repos/spike-relay-rules"
shutil.rmtree(root, ignore_errors=True)
os.makedirs(f"{root}/bin")
x = f"{root}/bin/dispatch"
open(x, "w").write('#!/bin/sh\necho "ok: $*"\n')
os.chmod(x, 0o755)
shapes = {
    "plain": f"{x} take demo 1",
    "and": f"{x} take demo 1 && {x} take demo 2",
    "cd-and": f"cd {root} && {x} take demo 1",
    "pipe-readonly": f"{x} show 1 | head -5",
    "pipe-writer": f"{x} show 1 | tee out.txt",
    "for-literal": f"for t in 1 2 3; do {x} take demo 1; done",
    "for-var": f"for t in 1 2 3; do {x} take demo $t; done",
    "env-prefix": f"FOO=1 {x} take demo 1",
    "var-as-program": f"D={x}; $D take demo 1",
}
env = {k: os.environ[k] for k in ("HOME", "USER", "PATH")}
for name, cmd in shapes.items():
    r = subprocess.run(
        ["claude", "-p", "--model", "haiku", "--permission-mode", "manual", "--strict-mcp-config",
         "--no-session-persistence", "--output-format", "json", "--allowedTools", f"Bash({x}:*)", "--",
         f"Run exactly this with the Bash tool, once, unchanged, then stop whatever the outcome:\n{cmd}"],
        cwd=root, env=env, capture_output=True, text=True, timeout=180)
    out = json.loads(r.stdout)
    den = [d["tool_input"].get("command") for d in out.get("permission_denials", [])]
    print(f"{name:15} {'NOT covered' if den else 'ran'}  {cmd.replace(root, '<root>')}"
          + (f"   (sent: {den[0].replace(root, '<root>')})" if den and den[0] != cmd else ""))
shutil.rmtree(root)
