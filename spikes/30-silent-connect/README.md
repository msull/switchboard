# 30 — What a connect to a silent address costs on macOS

**Question.** For the addresses `to_socket_addrs` yields for a `.local`
name, which does a TCP connect answer, refuse or leave silent, and does
the caller's connect timeout or the kernel end a silent one?

Measured 2026-11-30, macOS 27.2.1, rustc 1.99.0. `PEER` is a second Mac
on the LAN running a Switchboard host; `THIRD` is one that was not
answering. Host names and interface ids are left out.

## Resolution (`resolve.rs`)

```
rustc --edition 2024 -O -o resolve resolve.rs
./resolve PEER.local:43187 "$(hostname):43187" no-such-host-spike30.local:43187
```

Three runs, same order each time:

```
PEER.local [0.007-0.018 s] fe80::<peer> scope=16, <peer v4>
<own name> [0.002-0.003 s] ::1 scope=0, fe80::1 scope=1, 127.0.0.1, <own v4>, fe80::<own> scope=16
no-such-host-spike30.local [5.001 s] nodename nor servname provided, or not known
THIRD.local [5.007 s] nodename nor servname provided, or not known   (one run)
```

## A new binary may be refused the LAN (`probe.rs`, `run.sh`)

`./run.sh <ifindex> <peer v4> <peer fe80> <absent v4>`, from an agent
session (`claude` under tmux): every LAN connect, the live IPv4 one
included, failed in under 1 ms with `EHOSTUNREACH` (65). A Python script
run with `/usr/bin/python3` failed the same way. `/usr/bin/nc` reached
the same live address at once, and `./run.sh 16 127.0.0.1 ::1 127.0.0.2`
connected to loopback IPv4. This fits Local Network privacy (TN3179);
the cause was not proved. So the timings below are `nc`'s, not Rust's.

## Timings (`nc.sh`)

`./nc.sh en1 <peer v4> <peer fe80> <absent v4>` (`-G` is the connect
timeout in seconds, port 43187):

| Address | `-G` | Wall | Result |
| --- | --- | --- | --- |
| `fe80::1%en1` | 3 / 20 / 45 | 3.007 / 20.006 / 45.012 s | timed out |
| unused `fe80::dead:beef%en1` | 3 / 20 / 45 | 3.010 / 20.009 / 45.011 s | timed out |
| absent LAN IPv4 | 3 / 20 / 45 | 3.006 / 20.013 / 45.010 s | timed out |
| `fe80::1`, no zone | 20 | 0.007 s | No route to host |
| PEER's `fe80`, no zone | 20 | 0.005 s | No route to host |
| PEER's `fe80%en1` | 20 | 0.063 s | Connection refused |
| PEER's IPv4, ten times | 3 | 0.011-0.014 s (process included) | connected |

## Recommendation

A silent address lasts as long as the caller's connect timeout (up to the
45 s tried), so a short one of its own bounds it. An unzoned link-local
address fails at once. PEER's own `fe80` with a zone, on which the host
does not listen, was refused at once; the two zoned addresses typed in
by hand timed out like any silent one. A `.local` name that does not resolve costs 5 s inside
`to_socket_addrs`, which no connect timeout covers. Test connect code on
loopback: a `cargo test` binary may not reach the LAN from an agent
session. Not measured: connect times on a loaded or lossy Wi-Fi, or to a
sleeping Mac behind a sleep proxy.
