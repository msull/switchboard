"""Run with: python3 -I run.py <tmux binary>. Uses only its own switchboard-test sockets."""
import os, subprocess, sys, tempfile, threading, time, shutil

TMUX = sys.argv[1]
D = tempfile.mkdtemp(prefix="sbt-", dir="/private/tmp")
ENV = {"PATH": "/usr/bin:/bin", "HOME": D, "ZDOTDIR": D, "SHELL": "/bin/zsh", "TERM": "xterm-256color", "LANG": "en_US.UTF-8"}
open(D + "/.zshrc", "w").close()
CONF = D + "/conf"
open(CONF, "w").write("set -g remain-on-exit on\nset -g status off\n")
TOK, SEC, PLAIN = "tok-MARK-1111", "sec-MARK-2222", "plain-MARK-3333"
NAMES = ["SWITCHBOARD_RECORD_TOKEN", "A_SECRET"]
sockets = []

def base(sock):
    if sock not in sockets:
        sockets.append(sock)
    return [TMUX, "-S", f"{D}/switchboard-test-{sock}", "-f", CONF]

def t(sock, *args, stdin=None):
    r = subprocess.run(base(sock) + list(args), input=stdin, capture_output=True, text=True, env=ENV, timeout=10)
    return r.returncode, r.stdout + r.stderr

def msgs(sock):
    """The server message log, read by attaching a control-mode client: 3.2 refuses without one."""
    return t(sock, "-C", "attach", stdin="show-messages\n\n")[1]

def new_line(name, out, plain_shell=False, tok=TOK):
    line = f'new-session -d -s {name} -e "SWITCHBOARD_RECORD_TOKEN={tok}" -e "A_SECRET={SEC}" -e "A_PLAIN={PLAIN}"'
    if not plain_shell:
        line += f' "sh -c \'env | grep MARK > {out}; sh -c \\"env | grep MARK > {out}.child\\"; sleep 60\'"'
    return line + "\n"

def removal(name, flag="-r"):
    return "".join(f"set-environment -t {name} {flag} {n}\n" for n in NAMES)

def spawn(sock, script):
    return t(sock, "start-server", ";", "source-file", "-", stdin=script)

def marks(s):
    return "".join(c for c, v in (("T", TOK), ("S", SEC), ("P", PLAIN)) if v in s) or "-"

def read(path):
    for _ in range(100):
        if os.path.exists(path) and open(path).read().count("\n") >= 3:
            break
        time.sleep(0.05)
    return marks(open(path).read()) if os.path.exists(path) else "missing"

print("version:", t("v", "-V")[1].strip())
print("legend: T token, S secret, P plain variable, - none")

print("\n== 1. same stdin script: what is where")
out = D + "/a"
print("spawn rc/out:", spawn("a", new_line("s", out) + removal("s")))
print("pane process:", read(out), " its child:", read(out + ".child"))
for label, args in [("show-environment -t s", ["show-environment", "-t", "s"]),
                    ("show-environment -h -t s", ["show-environment", "-h", "-t", "s"]),
                    ("show-environment -g", ["show-environment", "-g"]),
                    ("pane_start_command", ["display-message", "-p", "-t", "s", "#{pane_start_command}"]),
                    ("format #{VAR}", ["display-message", "-p", "-t", "s", "#{SWITCHBOARD_RECORD_TOKEN}#{A_SECRET}#{A_PLAIN}"]),
                    ("show-messages", None)]:
    print(f"{label}: {marks(t('a', *args)[1] if args else msgs('a'))}")
print("removed entries listed as:", [l for l in t("a", "show-environment", "-t", "s")[1].split("\n") if l.startswith("-S") or l.startswith("-A_")])
w = D + "/w"
t("a", "new-window", "-d", "-t", "s:", f"env | grep MARK > {w}; echo; echo; echo; sleep 30")
time.sleep(1)
print("window opened by hand afterwards:", marks(open(w).read()))

print("\n== 2. race: 8 threads poll while 100 sessions are created")
def race(sock, together):
    spawn(sock, "new-session -d -s keep 'sleep 300'\n")
    cur, stop = ["r0"], threading.Event()
    seen = {"env": 0, "polls": 0, "found": 0}
    def poll():
        while not stop.is_set():
            rc, o = t(sock, "show-environment", "-t", "=" + cur[0])
            seen["polls"] += 1
            if rc == 0:
                seen["found"] += 1
                if TOK in o or SEC in o:
                    seen["env"] += 1
    th = [threading.Thread(target=poll) for _ in range(8)]
    for x in th: x.start()
    for i in range(100):
        cur[0] = f"r{i}"
        time.sleep(0.01)
        s = f'new-session -d -s r{i} -e "SWITCHBOARD_RECORD_TOKEN={TOK}" -e "A_SECRET={SEC}" "sleep 30"\n'
        if together:
            spawn(sock, s + removal(f"r{i}"))
        else:
            spawn(sock, s)
            for n in NAMES:
                t(sock, "set-environment", "-t", f"r{i}", "-r", n)
        time.sleep(0.02)
        t(sock, "kill-session", "-t", f"r{i}")
    stop.set()
    for x in th: x.join()
    print(f"{'same script' if together else 'separate commands'}: polls {seen['polls']}, saw session {seen['found']}, saw a value {seen['env']}")
race("r1", True)
race("r2", False)

print("\n== 3. plain shell session (no command)")
out = D + "/sh"
spawn("p", new_line("s", out, plain_shell=True) + removal("s"))
time.sleep(1.5)
t("p", "send-keys", "-t", "s:", f"env | grep MARK > {out}", "Enter")
print("login shell sees:", read(out), "| show-environment:", marks(t("p", "show-environment", "-t", "s")[1]))

print("\n== 4. a session already running is cleaned afterwards")
out = D + "/live"
spawn("l", f'new-session -d -s s -e "SWITCHBOARD_RECORD_TOKEN={TOK}" -e "A_SECRET={SEC}" -e "A_PLAIN={PLAIN}" "sh -c \'while :; do [ -e {out}.go ] && break; sleep 0.1; done; env | grep MARK > {out}; sleep 60\'"\n')
print("before:", marks(t("l", "show-environment", "-t", "s")[1]))
t("l", "source-file", "-", stdin=removal("s"))
print("after:", marks(t("l", "show-environment", "-t", "s")[1]))
open(out + ".go", "w").close()
print("child started after the removal sees:", read(out))
print("show-messages still has:", marks(msgs("l")))
t("l", "set-option", "-s", "message-limit", "0")
print("after set -s message-limit 0:", marks(msgs("l")))

print("\n== 5. the server message log")
out = D + "/m"
spawn("m", "set-option -s message-limit 0\n" + new_line("s", out) + removal("s"))
print("limit 0 set first in the same script: show-messages", marks(msgs("m")), "| pane:", read(out))
spawn("m2", "new-session -d -s keep 'sleep 60'\n")
spawn("m2", new_line("s", D + "/m2") + removal("s"))
o = msgs("m2")
print("default limit: show-messages", marks(o))
print(next((l.split("command: ")[1][:150] for l in o.split("\n") if TOK in l), "(no line)"))
# from inside another pane, through its own $TMUX
t("m2", "new-window", "-d", "-t", "keep:", f"printf 'show-messages\\n\\n' | {TMUX} -C attach -t keep > {D}/inside; sleep 30")
time.sleep(1)
print("read by a process in another pane:", marks(open(D + "/inside").read()))

print("\n-- race on the log: 4 threads attach and read while 50 sessions are created with limit 0 in the script")
spawn("m3", "new-session -d -s keep 'sleep 300'\n")
stop, seen = threading.Event(), {"reads": 0, "value": 0}
def poll_log():
    while not stop.is_set():
        o = msgs("m3")
        seen["reads"] += 1
        seen["value"] += TOK in o or SEC in o
th = [threading.Thread(target=poll_log) for _ in range(4)]
for x in th: x.start()
for i in range(50):
    spawn("m3", "set-option -s message-limit 0\n" + new_line(f"r{i}", D + "/m3") + removal(f"r{i}"))
stop.set()
for x in th: x.join()
print(f"reads {seen['reads']}, saw a value {seen['value']}")

print("\n== 6. -u instead of -r when the server's global environment has the name")
ENV["SWITCHBOARD_RECORD_TOKEN"] = TOK
for flag in ("-u", "-r"):
    sock = "g" + flag[1]
    spawn(sock, new_line("s", D + "/" + sock, tok="other") + removal("s", flag))
    f = D + "/" + sock + ".win"
    t(sock, "new-window", "-d", "-t", "s:", f"env | grep MARK > {f}; echo >> {f}; sleep 30")
    time.sleep(1)
    print(f"{flag}: new window sees {marks(open(f).read())}; show-environment -g {marks(t(sock, 'show-environment', '-g')[1])}")
del ENV["SWITCHBOARD_RECORD_TOKEN"]

print("\n== 7. a hook set beforehand by any client of the socket")
spawn("h", "new-session -d -s keep 'sleep 60'\n")
t("h", "set-hook", "-g", "after-new-session", f"run-shell '{TMUX} show-environment -t s > {D}/hook'")
spawn("h", new_line("s", D + "/hk") + removal("s"))
time.sleep(1)
print("hook read:", marks(open(D + "/hook").read()) if os.path.exists(D + "/hook") else "nothing written")

for s in list(sockets):
    t(s, "kill-server")
shutil.rmtree(D, ignore_errors=True)
