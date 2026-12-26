"""run.py <leg> <parts dir> <out.jsonl> <jobs> <limit s> [ids file]: measure every part; resumes; a crash or time-out costs one part.
legs: iron, tilt (native binary, one process per part), occt, sc (workers fed on stdin)."""
import sys, os, json, subprocess, threading, queue, select, time, glob
leg, parts, out, jobs, limit = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), float(sys.argv[5])
HERE = os.path.dirname(os.path.abspath(__file__))
ids = open(sys.argv[6]).read().split() if len(sys.argv) > 6 else sorted(os.path.basename(p)[:-5] for p in glob.glob(parts + "/*.json"))
done = {json.loads(l)["id"] for l in open(out)} if os.path.exists(out) else set()
q = queue.Queue(); [q.put(i) for i in ids if i not in done]; f = open(out, "a"); L = threading.Lock()
BIN = os.environ.get("AUDIT_BIN", HERE + "/../../target/release/examples/audit_part")
MTS = os.environ.get("AUDIT_MONOREPO", "") + "/tsjs"
CMD = {"occt": ["node", "--max-old-space-size=3000", MTS + "/node_modules/.pnpm/node_modules/tsx/dist/cli.mjs", HERE + "/occt.mts", MTS + "/packages/cad/kernel-replicad"], "sc": [os.environ.get("AUDIT_PYTHON", sys.executable), HERE + "/sc_part.py"]}
def put(r):
    with L: f.write(json.dumps(r) + "\n"); f.flush()
def native():
    while True:
        try: i = q.get_nowait()
        except queue.Empty: return
        try:
            p = subprocess.run([BIN, f"{parts}/{i}.json"] + (["--tilt"] if leg.startswith("tilt") else []), capture_output=True, text=True, timeout=limit)
            r = json.loads(p.stdout.splitlines()[-1]) if p.stdout.strip() else {"crash": f"exit {p.returncode} {p.stderr[-150:]}"}
        except subprocess.TimeoutExpired: r = {"crash": f"timeout {limit:.0f} s"}
        put({"id": i, **r})
def worker():
    w = None; n = 0
    while True:
        try: i = q.get_nowait()
        except queue.Empty: break
        if w is None or n > 250:
            if w: w.kill(); w.wait()
            w = subprocess.Popen(CMD[leg], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1, start_new_session=True); n = 0
            while (l := w.stdout.readline()) and "READY" not in l: pass
        n += 1; r = None
        try:
            w.stdin.write(os.path.abspath(f"{parts}/{i}.json") + "\n"); w.stdin.flush(); t = time.time()
            while time.time() - t < limit and r is None:
                if select.select([w.stdout], [], [], 1)[0]:
                    l = w.stdout.readline()
                    if not l: break
                    if l.startswith("{"): r = json.loads(l)
        except BrokenPipeError: pass
        if r is None:
            r = {"id": i, "crash": f"timeout {limit:.0f} s" if w.poll() is None else "process died"}
            try: os.killpg(w.pid, 9)
            except OSError: pass
            w.wait(); w = None
        put(r)
    if w: w.kill()
T = [threading.Thread(target=worker if leg in CMD else native) for _ in range(jobs)]
[t.start() for t in T]; [t.join() for t in T]
