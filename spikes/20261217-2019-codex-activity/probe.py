"""Observe the real Codex TUI against one scripted loopback response per case."""

import argparse
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

import pexpect


def response(case):
    if case == "question":
        opts = [{"label": color, "description": color + " option"} for color in ("Red", "Blue")]
        question = dict(id="color", header="Color", question="Which color?", options=opts)
        return dict(type="function_call", name="request_user_input",
                    arguments=json.dumps({"questions": [question]}))
    if case == "approval":
        patch = "*** Begin Patch\n*** Add File: probe.txt\n+sample\n*** End Patch"
        return dict(type="custom_tool_call", name="exec",
                    input="text(await tools.apply_patch(" + json.dumps(patch) + "));")
    return dict(type="message", role="assistant", phase="final_answer",
                content=[dict(type="output_text", text="Finished.")])


class Script(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        case, self.server.case = self.server.case, "done"
        item = response(case)
        if item["type"] != "message":
            item["call_id"] = "test"
        time.sleep(1)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for message in [
            dict(type="response.created", response={"id": case}),
            dict(type="response.output_item.done", item=dict(item, id="sample"), output_index=0),
            dict(type="response.completed", response={"id": case, "output": []}),
        ]:
            self.wfile.write(("data: " + json.dumps(message) + "\n\n").encode())


def events(home):
    names = []
    for path in home.rglob("rollout-*.jsonl"):
        for line in path.read_bytes().splitlines():
            try:
                row = json.loads(line)
            except (ValueError, UnicodeError):
                continue
            if row["type"] == "event_msg":
                names.append(row["payload"]["type"])
    return names


def observe(binary, case, hold, root, server):
    home, work = root / "home", root / "work"
    home.mkdir()
    work.mkdir()
    (home / "config.toml").write_text(f"""
model_provider = "mock"
model = "gpt-6.3-astra"
project_doc_max_bytes = 0
check_for_update_on_startup = false
suppress_unstable_features_warning = true
[projects.{json.dumps(str(work))}]
trust_level = "trusted"
[model_providers.mock]
name = "mock"
base_url = "http://127.0.0.1:{server.server_port}/v1"
wire_api = "responses"
supports_websockets = false
""")
    notify = root / "notify.py"
    notify.write_text("""import json, sys, pathlib
with pathlib.Path(__file__).with_name("observed").open("a") as f:
    print(json.loads(sys.argv[1]).get("type"), file=f)
""")
    args = ["--no-alt-screen", "--enable", "code_mode", "--enable", "default_mode_request_user_input",
            "-s", "read-only", "-a", "on-request", "-c",
            "notify=" + json.dumps([sys.executable, str(notify)])]
    if case == "hooks":
        for event in ("UserPromptSubmit", "PermissionRequest", "Stop"):
            args.extend(["-c", "hooks." + event + '=[{hooks=[{type="command",command="true"}]}]'])
    args.append("Test sample")
    # Only the child's throwaway home. No credentials, owner's config or external model.
    env = dict(PATH=os.environ["PATH"], CODEX_HOME=str(home), HOME=str(home), SHELL="/bin/bash",
               TERM="tmux-256color", TMUX=f"{root}/switchboard-test-s,1234,0", TMUX_PANE="%0",
               LANG="C.UTF-8", NO_PROXY="127.0.0.1")
    proc = pexpect.spawn(binary, args, cwd=str(work), env=env, dimensions=(40, 115), echo=False)
    start = time.monotonic()
    blocked = None
    cancelled = False
    log = root / "observed"
    data = b""
    states = []
    replies = [(b"\x1b[6n", b"\x1b[1;1R"), (b"\x1b[c", b"\x1b[?1;2c"),
               (b"\x1b[?u", b"\x1b[?0u"), (b"\x1b]11;?", b"\x1b]11;rgb:1111/1111/1111\x1b\\")]
    try:
        while time.monotonic() - start < hold + 15:
            try:
                chunk = proc.read_nonblocking(65536, timeout=.15)
            except pexpect.TIMEOUT:
                chunk = b""
            except pexpect.EOF:
                break
            for request, reply in replies:
                if request in chunk:
                    proc.send(reply)
            data += chunk
            states = re.findall(rb"\x1b\]7501;([^\x1b\x07]+)(?:\x1b\\|\x07)", data)
            if not states:
                continue
            if b"state=blocked:" in states[-1]:
                if case == "hooks":
                    break
                if blocked is None:
                    blocked = time.monotonic()
                if not cancelled and time.monotonic() - blocked >= hold:
                    print("  event_msg while pending", events(home))
                    print("  notify while pending", log.read_text().splitlines() if log.exists() else [])
                    proc.send(b"\x1b")  # Cancel only the probe's prompt.
                    cancelled = True
            if (cancelled and states[-1] == b"state=idle:app=codex" and "turn_aborted" in events(home)
                    or b"state=done:app=codex" in states):
                time.sleep(.25)
                break
    finally:
        proc.close(force=True)
    print("  terminal", [s.decode() for s in states])
    print("  event_msg at end", events(home))
    print("  notify", log.read_text().splitlines() if log.exists() else [])


    expected = {
        "approval": b"state=blocked:app=codex:kind=permission",
        "question": b"state=blocked:app=codex:kind=question",
        "hooks": b"state=blocked:app=codex:kind=permission:id=startup/hooks",
        "done": b"state=done:app=codex",
    }
    if expected[case] not in states:
        raise SystemExit("Expected status missing. Check CLI version and local policies.")
    if case in ("approval", "question") and not cancelled:
        raise SystemExit("The expected dialog did not stay pending.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--codex", default="codex")
    parser.add_argument("--hold", type=int, default=3)
    parser.add_argument("case", choices=["approval", "question", "done", "hooks"])
    args = parser.parse_args()
    binary = shutil.which(args.codex)
    if not binary:
        parser.error("Codex executable missing")
    binary = str(Path(binary).absolute())
    print(subprocess.check_output([binary, "--version"], text=True).strip(), args.case)
    with tempfile.TemporaryDirectory() as directory, http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0), Script
    ) as host:
        host.case = args.case
        threading.Thread(target=host.serve_forever, daemon=True).start()
        observe(binary, args.case, args.hold, Path(directory), host)
        host.shutdown()
