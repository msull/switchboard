"""SIGKILL of a command's process group: who survives, and what `kill -0 -pgid` says."""
import os, signal, subprocess, tempfile, time

d = tempfile.mkdtemp()
# Each child writes its pid to a file named after how it was started.
script = f"""
cd {d}
sh -c 'echo $$ > background; exec sleep 60' &
nohup sh -c 'echo $$ > nohup_bg; exec sleep 60' >/dev/null 2>&1 &
( sh -c 'echo $$ > subshell; exec sleep 60' & )
set -m
sh -c 'echo $$ > job_control; exec sleep 60' &
set +m
perl -MPOSIX -e 'POSIX::setsid(); open F, ">", "setsid"; print F "$$\\n"; close F; sleep 60' &
sleep 60
"""
names = ["background", "nohup_bg", "subshell", "job_control", "setsid"]


def group_alive(pgid):
    r = subprocess.run(["/bin/kill", "-0", "--", f"-{pgid}"], capture_output=True, text=True)
    return r.returncode == 0, r.stderr.strip()


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


p = subprocess.Popen(["sh", "-c", script], preexec_fn=os.setpgrp)
time.sleep(2)
pids = {n: int(open(os.path.join(d, n)).read()) for n in names}
for n, pid in pids.items():
    print(f"{n}: pgid {'==' if os.getpgid(pid) == p.pid else '!='} leader")
os.killpg(p.pid, signal.SIGKILL)
time.sleep(1)
print("after SIGKILL of the group, leader not yet reaped: group_alive =", group_alive(p.pid)[0])
p.wait()
time.sleep(0.2)
print("after reaping the leader: group_alive =", group_alive(p.pid)[0])
for n, pid in pids.items():
    print(f"{n}: {'SURVIVES' if alive(pid) else 'dead'}")
    if alive(pid):
        os.kill(pid, signal.SIGKILL)
