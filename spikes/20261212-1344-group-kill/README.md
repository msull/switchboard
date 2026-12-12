Question: After SIGKILL of a command's process group, what survives, and does `kill -0 -<pgid>` still report the group before its leader is reaped?
Answer: Plain, `nohup` and subshell background children die; a `set -m` job and a `setsid` child survive in groups of their own; the group reads as gone both before and after the reap (macOS 27.2.1).

# Killing a command's process group

Command: `python3 -I run.py` (Python 3.9.6; the leader gets its own group, as `GitCli::spawn` does with `process_group(0)`). The script kills the survivors it started.

```
background: pgid == leader
nohup_bg: pgid == leader
subshell: pgid == leader
job_control: pgid != leader
setsid: pgid != leader
after SIGKILL of the group, leader not yet reaped: group_alive = False
after reaping the leader: group_alive = False
background: dead
nohup_bg: dead
subshell: dead
job_control: SURVIVES
setsid: SURVIVES
```

Recommendation: a time limit that kills the group bounds what stayed in it and nothing else; the guide should say a command must not detach work it needs ended.
