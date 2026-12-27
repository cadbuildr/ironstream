"""first_diff.py <bin> <parts dir> <id>...: the first operation after which the placed and the tilted build of a part no longer have one volume."""
import json,subprocess,sys,tempfile,os
from concurrent.futures import ThreadPoolExecutor
B,P=sys.argv[1:3]
def one(i):
    d=json.load(open(f"{P}/{i}.json")); N=d["DAG"]; nm={v:k for k,v in d["serializableNodes"].items()}; r=d["rootNodeId"]; ops=list(N[r]["deps"]["operations"])
    def at(l):
        N[r]["deps"]["operations"]=l
        with tempfile.NamedTemporaryFile("w",suffix=".json",delete=False) as f: json.dump(d,f)
        v=[(json.loads(subprocess.run([B,f.name]+a,capture_output=True,text=True,timeout=30).stdout).get("vol") or 0) for a in ([],["--tilt"])]
        os.unlink(f.name); return v
    p=[0,0]
    for k in range(1,len(ops)+1):
        a=at(ops[:k])
        if abs(a[0]-a[1])>5e-4*max(abs(a[0]),abs(a[1]),1e-9):
            o=ops[k-1]; c=N[o]["deps"].get("cut"); s=at([o])
            return f"{i}: op {k}/{len(ops)} {nm[N[o]['type']]} cut={c and N[c]['params'].get('value')} before {p[0]:.7g}/{p[1]:.7g} after {a[0]:.7g}/{a[1]:.7g} alone {s[0]:.7g}/{s[1]:.7g}"
        p=a
    return f"{i}: only as a whole {p}"
with ThreadPoolExecutor(4) as e:
    for l in e.map(one,sys.argv[3:]): print(l,flush=True)
