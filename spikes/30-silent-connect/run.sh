#!/bin/sh
# usage: run.sh <lan-ifindex> <live-host-v4> <live-host-fe80> <absent-lan-v4>
# The ifindex is `scopeid` of the LAN interface in ifconfig, in decimal.
set -e
src="$(cd "$(dirname "$0")" && pwd)/probe.rs"
out="$(mktemp -d)"
rustc --edition 2024 -O -o "$out/probe" "$src"
for t in 3 20; do
  "$out/probe" $t "fe80::1 on LAN if,fe80::1,$1,43187" "fe80::1 no scope,fe80::1,0,43187" \
    "unused fe80 on LAN if,fe80::dead:beef,$1,43187" "live fe80 no scope,$3,0,43187" \
    "live fe80 scoped,$3,$1,43187" "live IPv4,$2,0,43187" "absent LAN IPv4,$4,0,43187"
done
for i in 1 2 3 4 5 6 7 8 9 10; do "$out/probe" 3 "live IPv4 repeat $i,$2,0,43187"; done
rm -r "$out"
