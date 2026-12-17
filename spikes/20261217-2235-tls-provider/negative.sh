#!/bin/sh
# Usage: negative.sh <workdir> <new-copy>   (absolute paths)
# Run after pairing.sh with the same workdir, which leaves the Swift client
# there. First put new-copy's `generate_for(..)` in src/adapters/remote.rs
# back to `generate()`.
W=$1; NEW=$2; PORT=47612; mkdir -p "$W/neg"; cd "$NEW"
SPIKE_DIR="$W/neg" SPIKE_PORT=$PORT CARGO_TARGET_DIR="$NEW/target" cargo test --locked --test spike_host serve -- --ignored --nocapture >"$W/neg.log" 2>&1 &
for _ in $(seq 400); do grep -q "READY " "$W/neg.log" && break; sleep 1; done
grep -o "READY.*" "$W/neg.log"
openssl pkey -in "$W/neg/key.pem" -pubout -outform DER | openssl pkey -pubin -inform DER -text -noout | grep 'ASN1 OID'
SWITCHBOARD_REMOTE_DIR="$W/neg/c" "$W/swift/debug/switchboard-remote" pair 127.0.0.1:$PORT ABCD2345 "$(sed -n 's/.*spki=\([0-9a-f]*\).*/\1/p' "$W/neg.log")"; echo "cli exit $?"
touch "$W/neg/stop"; wait
