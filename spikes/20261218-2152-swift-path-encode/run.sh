#!/bin/sh
# Question probe: what request line does the Swift client's file() encoding really put on the wire?
cd "$(dirname "$0")"
python3 -I server.py > wire.txt &
SRV=$!
sleep 1
PORT=$(head -1 wire.txt)
BIN=$(mktemp -d)/probe
swiftc -o "$BIN" probe.swift 2>&1 | grep -v warning
"$BIN" "$PORT"
sleep 1; kill $SRV; wait $SRV 2>/dev/null
echo ---; grep WIRE wire.txt
