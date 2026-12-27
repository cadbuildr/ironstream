"""first_bad.py <bin> <parts dir> <id>...: rebuild a part one operation at a time; the first one after which it is torn, and that operation alone."""
import json,subprocess,sys,tempfile,os
from concurrent.futures import ThreadPoolExecutor
B,P=sys.argv[1:3]
def run(d):
    with tempfile.NamedTemporaryFile("w",suffix=".json",delete=False) as f: json.dump(d,f)
    try: return json.loads(subprocess.run([B,f.name],capture_output=True,text=True,timeout=20).stdout)
    except Exception as e: return {"torn":-1,"vol":0,"faces":0}
    finally: os.unlink(f.name)
def one(i):
    d=json.load(open(f"{P}/{i}.json")); N=d["DAG"]; nm={v:k for k,v in d["serializableNodes"].items()}; r=d["rootNodeId"]; ops=list(N[r]["deps"]["operations"])
    def at(l): N[r]["deps"]["operations"]=l; return run(d)
    lo,hi=0,len(ops)
    while hi-lo>1:
        m=(lo+hi)//2
        if at(ops[:m]).get("torn"): hi=m
        else: lo=m
    k=hi; a=at(ops[:k]); p=at(ops[:k-1]) if k>1 else {}; o=ops[k-1]; c=N[o]["deps"].get("cut"); cut=c and N[c]["params"].get("value")
    if cut: N[c]=dict(N[c],params={"value":False})
    s=at([o]); 
    return f"{i} {str(d.get('_src',{}).get('part'))[:30]}: op {k}/{len(ops)} {nm[N[o]['type']]}{' cut' if cut else ''}; before vol {p.get('vol') or 0:.6g}; after {a.get('vol') or 0:.6g} torn {a.get('torn')}; tool alone vol {s.get('vol') or 0:.6g} torn {s.get('torn')} faces {s.get('faces')}"
with ThreadPoolExecutor(3) as e:
    for l in e.map(one,sys.argv[3:]): print(l,flush=True)
