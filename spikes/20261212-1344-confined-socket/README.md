Question: Can a command under the confine profile with network deny still reach a Unix socket outside its writable paths?
Answer: Yes: the connect succeeds, while a write beside the socket and an off-machine IP connection are both refused (macOS 27.2.1).

# Confined command and a Unix socket

Command: `./run.sh` (the profile `confine::seatbelt_profile(1, Network::Deny)` writes, with `sandbox-exec`). `nc` stands in for a daemon and its client; no container runtime was run.

```
connect: hello-from-socket rc=0
touch: /private/tmp/sbx.uYlt7N/out/f: Operation not permitted
write outside: rc=1
curl: (7) Failed to connect to 1.1.1.1 port 443 after 1 ms: Couldn't connect to server
off-machine IP: rc=7
27.2.1
```

Recommendation: a clean-up command under `confine` can talk to a local daemon by socket; say nothing stronger about what the daemon's client writes to disk.
