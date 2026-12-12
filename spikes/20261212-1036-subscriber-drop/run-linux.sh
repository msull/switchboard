#!/bin/sh
# Builds the patched copy in a Linux container and runs the overflow test.
# Usage: run-linux.sh <repo checkout> <docker image with rust>; needs a docker daemon.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
name=spike-445-$$
docker run -d --name "$name" "$2" sleep 7200 >/dev/null
trap 'docker rm -f "$name" >/dev/null' EXIT
git -C "$1" archive --prefix=src445/ HEAD | docker cp - "$name":/
docker cp "$here/probe.py" "$name":/probe.py
docker cp "$here/inside.sh" "$name":/inside.sh
docker exec "$name" sh /inside.sh
