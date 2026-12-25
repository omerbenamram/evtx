"""Times evtx_dump builds against each other, in turns, on several logs, after a check that they
write the same bytes. Temporary: see the workflow."""
import glob, hashlib, math, os, random, statistics as st, subprocess, sys, time

bins, rounds = sys.argv[1].split(","), int(sys.argv[2])
B = "samples/security_big_sample.evtx"
A = "samples/Application.evtx"
F = "samples/Archive-ForwardedEvents-test.evtx"
C = glob.glob("samples/E_Windows*CAPI2*")[0]
S = ["-o", "jsonl", "--separate-json-attributes"]
T = ["-t", "1"]
work = {
    "help": ["--help"],
    "big xml t1": T + ["-o", "xml", B],
    "big jsonl t1": T + ["-o", "jsonl", B],
    "big sep t1": T + S + [B],
    "big xml auto": ["-o", "xml", B],
    "big jsonl auto": ["-o", "jsonl", B],
    "big sep auto": S + [B],
    "app xml t1": T + ["-o", "xml", A],
    "app jsonl t1": T + ["-o", "jsonl", A],
    "app sep t1": T + S + [A],
    "app xml auto": ["-o", "xml", A],
    "app sep auto": S + [A],
    "fwd xml auto": ["-o", "xml", F],
    "capi xml t1": T + ["-o", "xml", C],
    "capi jsonl t1": T + ["-o", "jsonl", C],
    "capi sep t1": T + S + [C],
    "carve big": ["--carve", "-o", "jsonl", B],
}
if rounds == 0:
    bad = n = 0
    for f in sorted(glob.glob("samples/*.evtx")):
        for mode in (["-o", "xml"], ["-o", "jsonl"], S):
            out = set()
            for b in bins:
                r = subprocess.run([b, *mode, f], capture_output=True)
                out.add((r.returncode, hashlib.sha256(r.stdout).hexdigest()))
            n += 1
            if len(out) != 1:
                bad += 1
                print("DIFFERENT", mode, f)
    print(f"same output on {n - bad} of {n} dumps")
    sys.exit(bad != 0)
name_of = lambda b: os.path.splitext(os.path.basename(b))[0]
ratios = {b: [] for b in bins}
for name, args in work.items():
    times = {b: [] for b in bins}
    for i in range(rounds):
        for b in random.sample(bins, len(bins)):
            t = time.perf_counter()
            subprocess.run([b] + args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
            times[b].append(time.perf_counter() - t)
    med = {b: st.median(times[b]) for b in bins}
    q1 = {b: st.quantiles(times[b], n=4)[0] for b in bins}
    z = bins[0]
    line = f"{name:15}"
    for b in bins:
        ratios[b].append(med[b] / med[z])
        line += f" | {name_of(b)} {med[b]*1e3:7.2f}ms {(med[b]/med[z]-1)*100:+6.1f}% q1 {(q1[b]/q1[z]-1)*100:+6.1f}% min {(min(times[b])/min(times[z])-1)*100:+6.1f}%"
    print("RESULT", line, flush=True)
print("GEOMEAN", " | ".join(f"{name_of(b)} {(math.exp(st.mean(map(math.log, ratios[b])))-1)*100:+.1f}%" for b in bins))
