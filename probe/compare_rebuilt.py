#!/usr/bin/env python3
"""Compare what Windows reads from rebuilt logs with what it reads from the original logs.

usage: compare_rebuilt.py ORIGINAL_XML_DIR REBUILT_XML_DIR rebuild-report.json
"""
import collections, glob, json, os, re, sys

def key(xml):
    s = xml.split("</System>")[0]
    f = lambda tag: (re.search(rf"<{tag}(?: [^>]*)?>([^<]*)</{tag}>", s) or [0, ""])[1]
    t = re.search(r"SystemTime='([^']*)'", s)
    return f("Channel"), f("Computer"), f("EventRecordID"), t[1] if t else ""

def rows(d):
    for p in sorted(glob.glob(os.path.join(glob.escape(d), "*.jsonl"))):
        yield os.path.basename(p)[:-6], [json.loads(l) for l in open(p, encoding="utf-8")]

original = collections.defaultdict(set)
for _, rs in rows(sys.argv[1]):
    for r in rs:
        if r.get("xml"): original[key(r["xml"])].add(r["xml"])
want = {f["file_name"]: f["records"] for l in json.load(open(sys.argv[3], encoding="utf-8"))["logs"] for f in l["files"]}
same = differ = new = total = failed = 0
opened = full = 0
example = None
for name, rs in rows(sys.argv[2]):
    ok = [r for r in rs if r.get("xml")]
    bad = [r for r in rs if not r.get("xml")]
    failed += len(bad)
    opened += bool(ok)
    full += len(ok) == want.get(name)
    if len(ok) != want.get(name): print(f"  {name}: Windows reads {len(ok)} of {want.get(name)}; first other line {json.dumps(bad[0])[:300] if bad else None}")
    for r in ok:
        total += 1
        o = original.get(key(r["xml"]))
        if o is None: new += 1
        elif r["xml"] in o: same += 1
        else:
            differ += 1
            example = example or (sorted(o)[0], r["xml"])
print(f"Rebuilt files: {len(want)}; Windows opens {opened}; it reads every record of {full}")
print(f"Records Windows reads from them: {total:,} of {sum(want.values()):,}; events it could not render: {failed}")
print(f"Same XML as from the original log: {same:,}; different XML: {differ:,}; Windows does not read the record in the original: {new:,}")
if example: print("different, original:", example[0][:1500]); print("different, rebuilt: ", example[1][:1500])
