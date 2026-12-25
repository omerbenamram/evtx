#!/usr/bin/env python3
"""Match the records that a carving tool wrote against the records that Windows reads from the
same logs, one by one.

usage: match.py WINDOWS_DIR name=output.jsonl ...

WINDOWS_DIR holds Windows' own XML of each sample log (<log>.evtx.jsonl, from the windows-xml
workflow of the evtx repository). A record is its channel, computer, record ID and time to the
microsecond. A name of "none" for the channel means that the tool printed values without names.
"""
import glob, json, os, re, sys
from html import unescape

def field(xml, tag):
    m = re.search(rf"<{tag}(?: [^>]*)?>([^<]*)</{tag}>", xml)
    return unescape(m[1]) if m else ""

def text(v):
    if isinstance(v, dict):
        v = v.get("#text", "")
    return "" if v is None else str(v)

windows = {}
for path in sorted(glob.glob(os.path.join(sys.argv[1], "*.jsonl"))):
    for line in open(path, encoding="utf-8"):
        r = json.loads(line)
        x = r.get("xml")
        if not x: continue
        system = x.split("</System>")[0]
        t = re.search(r"SystemTime='([^']*)'", system)
        key = (field(system, "Channel"), field(system, "Computer"), field(system, "EventRecordID"), t[1][:26].rstrip("Z").ljust(26, "0") if t else "")
        windows.setdefault(key, os.path.basename(path))
print(f"Windows reads {len(windows):,} distinct records")

def micro(t):
    t = t.rstrip("Z")
    head, _, frac = t.partition(".")
    return f"{head}.{(frac + '000000')[:6]}"
windows = {(a, b, c, micro(t)): p for (a, b, c, t), p in windows.items()}

sets = {}
for arg in sys.argv[2:]:
    name, path = arg.split("=", 1)
    found, lines, unnamed, other = set(), 0, 0, 0
    for line in open(path, encoding="utf-8"):
        lines += 1
        r = json.loads(line)
        ev = r.get("event", r).get("Event") if isinstance(r.get("event", r), dict) else None
        sys_ = (ev or {}).get("System")
        if not sys_:
            if ev or "values" in r: unnamed += 1
            else: other += 1
            continue
        tc = sys_.get("TimeCreated") or {}
        tc = tc.get("#attributes", tc)
        found.add((text(sys_.get("Channel")), text(sys_.get("Computer")), text(sys_.get("EventRecordID")), micro(tc.get("SystemTime", ""))))
    sets[name] = found
    hit = found & windows.keys()
    print(f"{name}: {lines:,} lines; distinct records with names {len(found):,}, of which Windows reads {len(hit):,} "
          f"({100 * len(hit) / len(windows):.2f}%), misses {len(windows.keys() - found):,}, not in Windows' reading {len(found - windows.keys()):,}; "
          f"lines of values without names {unnamed:,}; other lines {other:,}")
    miss = {}
    for k in windows.keys() - found: miss[windows[k]] = miss.get(windows[k], 0) + 1
    print("   missed, by log:", dict(sorted(miss.items(), key=lambda x: -x[1])[:6]))
names = list(sets)
if len(names) > 1:
    a = sets[names[0]] & windows.keys()
    for n in names[1:]:
        b = sets[n] & windows.keys()
        print(f"{names[0]} vs {n}: only {names[0]} {len(a - b):,}; only {n} {len(b - a):,}")
