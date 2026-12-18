# Sends an SSH identification string, then never answers (no key exchange).
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(16)
print(s.getsockname()[1], flush=True)
keep = []
while True:
    c, _ = s.accept(); c.sendall(b"SSH-2.0-silent\r\n"); keep.append(c)
