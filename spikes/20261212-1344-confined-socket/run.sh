#!/bin/sh
# A Unix socket outside the writable set, reached from under the profile
# `confine::seatbelt_profile(1, Network::Deny)` writes.
d=$(mktemp -d /private/tmp/sbx.XXXXXX) || exit 1
mkdir "$d/w" "$d/out" "$d/tmp"
P='(version 1)
(allow default)
(deny file-write* (with message (param "TOKEN")))
(allow file-write* (subpath (param "W0")) (subpath (param "TMP")) (literal "/dev/null") (literal "/dev/tty") (literal "/dev/dtracehelper") (literal "/dev/ptmx") (regex #"^/dev/ttys[0-9]+$") (subpath "/dev/fd"))
(deny network-outbound (remote ip))
(allow network-outbound (remote ip "localhost:*"))
'
box() { /usr/bin/sandbox-exec -p "$P" -D TOKEN=spike -D W0="$d/w" -D TMP="$d/tmp" -- "$@"; }
( echo hello-from-socket | /usr/bin/nc -lU "$d/out/s" ) &
srv=$!
i=0; while [ ! -S "$d/out/s" ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done
echo "connect: $(box /usr/bin/nc -U "$d/out/s" </dev/null 2>&1) rc=$?"
box /usr/bin/touch "$d/out/f"; echo "write outside: rc=$?"
box /usr/bin/curl -sS -m 3 -o /dev/null https://1.1.1.1/; echo "off-machine IP: rc=$?"
kill "$srv" 2>/dev/null; wait 2>/dev/null
rm -rf "$d"
sw_vers -productVersion
