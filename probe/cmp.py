"""Times evtx_dump builds against each other, in turns, on several logs. Temporary: see the workflow."""
import glob, os, statistics as st, subprocess, sys, time

bins, rounds = sys.argv[1].split(","), int(sys.argv[2])
B = "samples/security_big_sample.evtx"
A = "samples/Application.evtx"
F = "samples/Archive-ForwardedEvents-test.evtx"
C = glob.glob("samples/*CAPI2*")[0]
S = ["-o", "jsonl", "--separate-json-attributes"]
work = {
    "big xml t1": ["-t", "1", "-o", "xml", B],
    "big jsonl t1": ["-t", "1", "-o", "jsonl", B],
    "big xml auto": ["-o", "xml", B],
    "big sep auto": S + [B],
    "app xml t1": ["-t", "1", "-o", "xml", A],
    "app sep t1": ["-t", "1"] + S + [A],
    "app xml auto": ["-o", "xml", A],
    "app sep auto": S + [A],
    "fwd xml auto": ["-o", "xml", F],
    "capi xml t1": ["-t", "1", "-o", "xml", C],
    "capi sep auto": S + [C],
    "carve big": ["--carve", "-o", "jsonl", B],
}
for name, args in work.items():
    times = {b: [] for b in bins}
    for i in range(rounds):
        for b in bins if i % 2 else bins[::-1]:
            t = time.perf_counter()
            subprocess.run([b] + args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
            times[b].append(time.perf_counter() - t)
    q1 = {b: st.quantiles(times[b], n=4)[0] for b in bins}
    base, base_q1, base_min = st.median(times[bins[0]]), q1[bins[0]], min(times[bins[0]])
    print(f"{name:14}" + "  ".join(f"{os.path.splitext(os.path.basename(b))[0]} med {st.median(times[b])*1e3:7.2f} ({(st.median(times[b])/base-1)*100:+5.1f}%) q1 {q1[b]*1e3:7.2f} ({(q1[b]/base_q1-1)*100:+5.1f}%) min {min(times[b])*1e3:7.2f} ({(min(times[b])/base_min-1)*100:+5.1f}%)" for b in bins), flush=True)
