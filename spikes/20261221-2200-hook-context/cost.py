"""Cost of a lookup that finds nothing, and of one more hook process. Usage: cost.py <switchboard-hook> <scratch dir>"""
import os, subprocess, sys, time

hook, scratch = sys.argv[1], sys.argv[2]
missing = os.path.join(scratch, "owed", "no-such-record")
n = 100000
t = time.perf_counter()
for _ in range(n):
    try:
        os.open(missing, os.O_RDONLY)
    except FileNotFoundError:
        pass
print(f"open of a missing file: {(time.perf_counter() - t) / n * 1e6:.1f} us (includes Python overhead)")
env = dict(os.environ, SWITCHBOARD_DATA_DIR=os.path.join(scratch, "data"))
env.pop("SWITCHBOARD_RECORD_ID", None)
for label, cmd in [("switchboard-hook", [hook, "PostToolUse"]), ("/usr/bin/true", ["/usr/bin/true"])]:
    ms = []
    for _ in range(200):
        t = time.perf_counter()
        subprocess.run(["/bin/sh", "-c", " ".join(f"'{c}'" for c in cmd)], input=b'{"tool_name":"Bash"}', env=env, capture_output=True)
        ms.append((time.perf_counter() - t) * 1000)
    ms.sort()
    print(f"{label} through /bin/sh -c: median {ms[100]:.1f} ms, p95 {ms[190]:.1f} ms")
