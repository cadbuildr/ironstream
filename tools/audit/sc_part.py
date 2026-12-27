"""Solid Core leg: DAG paths on stdin, one JSON line each, through castcraft. Bodies are measured by SolidCraft's own engine."""
import sys, json, os, time, tempfile
from cadbuildr.castcraft import build
from cadbuildr.castcraft.compiler import compile_dag
print("READY", flush=True)
for line in sys.stdin:
    p = line.strip(); t = time.time(); r = {"id": os.path.basename(p)[:-5]}
    if not p: continue
    try:
        s = compile_dag(json.load(open(p))); r["unsupported"] = [str(x)[:120] for x in s.unsupported]; r["warnings"] = [str(x)[:160] for x in s.warnings][:5]
        if not s.unsupported:
            with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR")) as d:
                rep = build(p, d + "/o.sc"); b = rep.get("bodies") or []; tot = rep.get("total") or {}
                r["vol"] = tot.get("volume_mm3") if tot.get("volume_mm3") is not None else (sum(x.get("volume_mm3") or 0 for x in b) or None)
                r["area"] = tot.get("area_mm2") or tot.get("surface_area_mm2"); r["n"] = len(b); r["errors"] = [str(x)[:160] for x in rep.get("errors") or []][:4]
                r["bodies"] = [x.get("bbox") or x.get("bounds") for x in b][:4]; r["keys"] = sorted(b[0]) if b else []
    except Exception as e: r["crash"] = f"{type(e).__name__}: {e}"[:300]
    r["ms"] = round((time.time() - t) * 1e3); print(json.dumps(r), flush=True)
