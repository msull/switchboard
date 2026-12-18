#!/bin/sh
# Usage: pairing.sh <base-copy> <new-copy> <workdir>
# base-copy/new-copy: `git archive` copies of the tree (new one patched by
# patch.py) with spike_host.rs in tests/. Everything lives under workdir.
set -u
BASE=$1; NEW=$2; W=$3; PORT=47611
rm -rf "$W/run"; mkdir -p "$W/run"; cd "$W/run"
(cd "$BASE/client" && swift build --scratch-path "$W/swift" --product switchboard-remote >"$W/swift.log" 2>&1) || exit 1
CLI="$W/swift/debug/switchboard-remote"
start() { # copy dir log
  mkdir -p "$2"; log="$W/run/$3"; : > "$log"
  (cd "$1" && SPIKE_DIR="$2" SPIKE_PORT=$PORT CARGO_TARGET_DIR="$1/target" \
     cargo test --locked --test spike_host serve -- --ignored --nocapture >"$log" 2>&1) &
  for _ in $(seq 600); do grep -q "READY " "$log" && break; grep -q "^error" "$log" && break; sleep 1; done
  grep -o "READY.*" "$log"
}
stop() { touch "$1/stop"; wait; }
spki() { sed -n 's/.*spki=\([0-9a-f]*\).*/\1/p' "$1"; }
cli() { dir=$1; shift; SWITCHBOARD_REMOTE_DIR="$W/run/$dir" "$CLI" "$@" | grep -v '^  \[' ; }
curve() { openssl pkey -in "$1" -pubout -outform DER | openssl pkey -pubin -inform DER -text -noout | grep 'ASN1 OID'; }

echo "== A. old build makes the identity and pairs a client"
start "$BASE" "$W/run/old" old-base.log; curve old/key.pem
cli c1 pair 127.0.0.1:$PORT ABCD2345 "$(spki old-base.log)"
stop "$W/run/old"
shasum -a 256 old/identity.json old/devices.json old/key.pem > before.sha
echo "== A. new build, same files: reconnect with the old pairing"
start "$NEW" "$W/run/old" old-new.log
echo "files after load:"; shasum -a 256 -c before.sha
cli c1 hosts
echo "== A. new build, old key: a second client pairs, then reconnects"
cli c2 pair 127.0.0.1:$PORT ABCD2345 "$(spki old-new.log)"
cli c2 hosts
stop "$W/run/old"
echo "== B. new build makes a new identity: pair, reconnect"
start "$NEW" "$W/run/fresh" fresh-new.log; curve fresh/key.pem
cli c3 pair 127.0.0.1:$PORT ABCD2345 "$(spki fresh-new.log)"
cli c3 hosts
stop "$W/run/fresh"
