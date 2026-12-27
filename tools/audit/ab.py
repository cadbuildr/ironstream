"""ab.py <before> <after>: what changed between two runs of the same leg."""
import sys, json, collections
L = lambda p: {r["id"]: r for r in map(json.loads, open(p))}
a, b = L(sys.argv[1]), L(sys.argv[2]); ids = [i for i in b if i in a]
st = lambda r: "crash" if "crash" in r else "empty" if not r.get("tris") else "torn" if r["torn"] else "ok"
T = collections.defaultdict(list)
for i in ids: T[st(a[i]), st(b[i])].append(i)
print("parts", len(ids), "torn", sum(st(a[i]) == "torn" for i in ids), "->", sum(st(b[i]) == "torn" for i in ids), "crash", sum(st(a[i]) == "crash" for i in ids), "->", sum(st(b[i]) == "crash" for i in ids))
print({f"{k[0]}->{k[1]}": len(v) for k, v in T.items() if k[0] != k[1]})
for k, v in T.items():
    if k[1] in ("torn", "crash", "empty") and k[0] != k[1]: print(" ", k, v[:12])
v = [i for i in ids if st(a[i]) == st(b[i]) == "ok" and (abs(a[i]["vol"] - b[i]["vol"]) > 1e-4 * abs(a[i]["vol"]) or abs(a[i]["area"] - b[i]["area"]) > 1e-3 * a[i]["area"])]
print("both closed, shape differs", len(v), v[:12]); f = [i for i in ids if st(a[i]) == st(b[i]) == "ok" and a[i]["faces"] != b[i]["faces"]]; print("faces differ", len(f), "fewer", sum(b[i]["faces"] < a[i]["faces"] for i in f))
