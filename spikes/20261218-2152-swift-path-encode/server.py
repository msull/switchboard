import socket, sys
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", 0)); s.listen(20)
print(s.getsockname()[1], flush=True)
while True:
    c, _ = s.accept()
    data = c.recv(65536).decode("latin-1")
    print("WIRE", data.split("\r\n")[0], flush=True)
    c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); c.close()
