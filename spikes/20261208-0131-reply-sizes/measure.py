#!/usr/bin/env python3
"""Sizes of switchboard-mcp's ticket replies, per field, from a live host.

Read-only: one `status` query on dispatch.sock and a read of events.jsonl.
Prints counts and sizes only, never a title, a body or a project name.
Run: python3 -I measure.py [dispatch data dir]
"""
import json, os, socket, sys
from collections import Counter, defaultdict

data = sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser(
    "~/Library/Application Support/Dispatch")

def call(body):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(30)
    s.connect(os.path.join(data, "dispatch.sock"))
    s.sendall((json.dumps({"op": "measure", **body}) + "\n").encode())
    return json.loads(s.makefile("rb").readline())

def find(v, key):
    if isinstance(v, dict):
        if key in v:
            return v
        for x in v.values():
            r = find(x, key)
            if r is not None:
                return r

# server.rs prints replies with serde's to_string_pretty.
def pretty(v):
    return len(json.dumps(v, indent=2, ensure_ascii=False))

def compact(v):
    return len(json.dumps(v, separators=(",", ":"), ensure_ascii=False))

status = find(call({"kind": "status"}), "tickets")
tickets = status["tickets"]
SETTLED = ("answered", "acted", "cancelled")
DECISION = ["id","stage","name","question","options","recommendation","multiple",
            "state","answer","note","made_ms","answered_by","answered_ms",
            "needs_note","note_routes"]

def decision(d):
    return {k: d.get(k) for k in DECISION}

def summary(t, all_decisions=False):
    st = t["stages"]
    out = {k: t.get(k) for k in ["id","project","kind","number","title","url","labels",
                                  "state","reason","stages","current_session",
                                  "root_project","waiting_for","closable",
                                  "created_ms","updated_ms"]}
    out["stage"] = st[t["stage"]] if t["stage"] < len(st) else None
    # Computed by the core; stood in for with 40 characters.
    out["standing"] = "x" * 40
    out["waits"] = out["urgent"] = False
    out["decisions"] = [decision(d) for d in t["decisions"]
                        if all_decisions or d["state"] not in SETTLED]
    return out

print("tickets by state:", dict(Counter(t["state"] for t in tickets)))
rows = [summary(t) for t in tickets]
n = len(rows)
print(f"\nlist reply, {n} tickets: pretty {pretty({'tickets': rows})}, compact {compact({'tickets': rows})} chars")
open_rows = [r for r in rows if r["state"] != "closed"]
print(f"not closed, {len(open_rows)} tickets: pretty {pretty({'tickets': open_rows})} chars")
print("pending decisions in list:", sum(len(r["decisions"]) for r in rows),
      " settled on records:", sum(d["state"] in SETTLED for t in tickets for d in t["decisions"]))
print("\nper field, pretty chars the list loses without it:")
total = pretty({"tickets": rows})
per = Counter({k: total - pretty({"tickets": [{x: y for x, y in r.items() if x != k} for r in rows]}) for k in rows[0]})
for k, v in per.most_common():
    print(f"  {k:16} {v:8}  {v // n:5}/ticket")
with_settled = [summary(t, all_decisions=True) for t in tickets]
big = pretty({"tickets": with_settled})
print(f"\nthe same list with settled decisions kept: pretty {big} chars ({big // n}/ticket)")

line = [{k: r[k] for k in ["id","number","title","stage","state","standing"]} for r in rows]
print(f"\nsix-field form, all {n}: pretty {pretty(line)}, compact {compact(line)}")
text = "\n".join(f"{r['id']} #{r['number']} [{r['stage']}] {r['state']} {r['title']} | {r['standing']}" for r in rows)
print(f"one text line each, all {n}: {len(text)} chars ({len(text) // n}/ticket)")

# Detail (`ticket`, and what `wait` returns today).
def files(a):
    out = [(name, p) for name, p in a.get("artifacts", {}).items()] if isinstance(a.get("artifacts"), dict) else list(a.get("artifacts", []))
    for r in a.get("rounds", []):
        out += [(f"round {r['n']} {k}", r[k]) for k in ("feedback","response") if r.get(k)]
    out += [(e["rel"], e["path"]) for e in a.get("evidence", [])]
    return [{"key": "0"*16, "stage": a["stage"], "n": a["n"], "name": nm, "kind": "artifact",
             "bytes": None, "modified_ms": None, "inline": True, "image": False} for nm, _ in out]

def detail(t):
    d = summary(t, all_decisions=True)
    d["body"] = t["body"]
    d["attempts"] = [{**{k: a.get(k) for k in ["stage","n","context","kind","state","reason","session",
                                              "pr","checks","started_ms","ended_ms","evidence_swept_ms"]},
                      "rounds": [{k: r[k] for k in ("n","state","open_points")} for r in a.get("rounds", [])],
                      "files": files(a), "env": False} for a in t["attempts"]]
    d["lanes"] = [{k: l.get(k) for k in ["name","branch","chosen","head"]} for l in t["lanes"]]
    d["holds"] = t["holds"]
    return d

det = sorted(((pretty(detail(t)), detail(t)) for t in tickets), key=lambda x: x[0])
for label, i in [("median", len(det)//2), ("p90", len(det)*9//10), ("max", -1)]:
    size, d = det[i]
    print(f"\ndetail {label}: {size} chars; " + ", ".join(
        f"{k} {pretty(d[k])}" for k in ("body","attempts","decisions","lanes")))
print("details over 50,000 chars:", sum(s > 50000 for s, _ in det), "of", len(det))

# Events.
ev = defaultdict(list)
void = set()
lines = [json.loads(l) for l in open(os.path.join(data, "events.jsonl")) if l.strip()]
for e in lines:
    if e.get("kind") == "void":
        void.update(e.get("voids", e.get("seqs", [])))
for e in lines:
    if e.get("kind") != "void" and e.get("seq") not in void:
        att = e.get("attempt")
        ev[e.get("ticket")].append({
            "seq": e["seq"], "at_ms": e.get("at_ms"), "stage": e.get("stage"), "kind": e.get("kind"),
            "text": e.get("text",""), "attempt": f"{att[0]}/{att[1]}" if isinstance(att, list) else att,
            "decision": e.get("decision"), "head": e.get("head"), "url": e.get("url")})
sizes = sorted((pretty({"events": v, "last": 0, "unavailable": False}), len(v)) for k, v in ev.items() if k)
print(f"\nevent log: {len(lines)} lines, {len(sizes)} tickets")
for label, i in [("median", len(sizes)//2), ("p90", len(sizes)*9//10), ("max", -1)]:
    print(f"  whole-log reply {label}: {sizes[i][0]} chars, {sizes[i][1]} events")
print("  tickets whose reply is over 50,000 chars:", sum(s > 50000 for s, _ in sizes))
tails = [pretty({"events": v[-20:]}) for k, v in ev.items() if k]
allev = [e for v in ev.values() for e in v]
texts = sorted(len(e["text"]) for e in allev)
print(f"  newest 20 events, largest reply: {max(tails)} chars; per event mean {sum(map(pretty, allev))//len(allev)}")
print(f"  text length median {texts[len(texts)//2]}, p90 {texts[len(texts)*9//10]}, max {texts[-1]}; over 200: {sum(x > 200 for x in texts)} of {len(texts)}")
