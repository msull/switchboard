"""Run with: python3 -I ps_env.py. Asks ps for the environment of processes it starts itself."""
import subprocess, time, shutil
env = {"PATH": "/usr/bin:/bin", "PSMARK": "visible"}
cases = {"/bin/sleep": ["/bin/sleep", "20"], "/bin/zsh": ["/bin/zsh", "-fc", "sleep 20; :"]}
node = shutil.which("node")
if node:
    cases["node (" + ("Homebrew" if "homebrew" in node else "other") + ")"] = [node, "-e", "setTimeout(()=>{},20000)"]
for name, argv in cases.items():
    p = subprocess.Popen(argv, env=env)
    time.sleep(1)
    out = subprocess.run(["/bin/ps", "-E", "-ww", "-o", "command=", "-p", str(p.pid)], capture_output=True, text=True).stdout
    print(f"{name}: environment {'shown' if 'PSMARK=visible' in out else 'not shown'}")
    p.kill(); p.wait()
