# Smart-HTTP git server over `git upload-pack`. argv: repo-dir slow(0/1). The
# pack response is sent in 8 KB pieces 0.1 s apart when slow, so a fetch is
# killed in the middle of a download. Prints its port.
import http.server, subprocess, sys, time, os
repo, slow = sys.argv[1], sys.argv[2] == "1"
def pkt(s): return b"%04x" % (len(s) + 4) + s
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def env(self):
        e = dict(os.environ); e["GIT_PROTOCOL"] = self.headers.get("Git-Protocol", ""); return e
    def do_GET(self):
        out = subprocess.run(["git", "upload-pack", "--stateless-rpc", "--advertise-refs", repo],
                             capture_output=True, env=self.env()).stdout
        body = (pkt(b"# service=git-upload-pack\n") + b"0000" if "version=2" not in self.headers.get("Git-Protocol", "") else b"") + out
        self.send_response(200); self.send_header("Content-Type", "application/x-git-upload-pack-advertisement")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0)); data = self.rfile.read(n)
        out = subprocess.run(["git", "upload-pack", "--stateless-rpc", repo], input=data,
                             capture_output=True, env=self.env()).stdout
        self.send_response(200); self.send_header("Content-Type", "application/x-git-upload-pack-result")
        self.send_header("Content-Length", str(len(out))); self.end_headers()
        for i in range(0, len(out), 8192):
            self.wfile.write(out[i:i+8192]); self.wfile.flush()
            if slow and len(out) > 100000: time.sleep(0.1)
    def log_message(self, *a): pass
s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
print(s.server_address[1], flush=True); s.serve_forever()
