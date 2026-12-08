#!/usr/bin/env python3
"""Sizes of the files an owner is asked about, from a host's ticket tree.

Read-only. Prints counts and sizes by kind, never a path or a content.
Run: python3 -I files.py [dispatch data dir]
"""
import os, re, sys
from collections import defaultdict

data = sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser(
    "~/Library/Application Support/Dispatch")
found = defaultdict(list)
for root, _, files in os.walk(os.path.join(data, "tickets")):
    for f in files:
        path = os.path.join(root, f)
        if re.search(r"\.(feedback|response)-\d+\.md$", f):
            kind = "round feedback or response"
        elif f in ("notes.md", "plan.md", "facts.md"):
            kind = f
        elif "check" in f and f.endswith(".log"):
            kind = "checks log (bytes)"
        elif f.lower().endswith((".png", ".jpg", ".jpeg")):
            kind = "image (bytes)"
        else:
            continue
        found[kind].append(os.path.getsize(path))
for kind, v in sorted(found.items()):
    v.sort()
    print(f"{kind}: n={len(v)} median={v[len(v)//2]} p90={v[len(v)*9//10]} max={v[-1]} "
          f"over 50,000={sum(x > 50000 for x in v)} over 262,144={sum(x > 262144 for x in v)}")
