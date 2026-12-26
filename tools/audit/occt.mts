// OCCT leg: DAG paths on stdin, one JSON line each on stdout. Args: <kernel-replicad dir> [stl dir]
import fs from "node:fs"; import path from "node:path"; import readline from "node:readline"; import { createRequire } from "node:module"; import { pathToFileURL } from "node:url";
const [K, stlDir] = process.argv.slice(2); const req = createRequire(K + "/src/x.ts"); (globalThis as any).require = req;
const imp = (p: string) => import(pathToFileURL(p).href);
const { setOC } = req("replicad"); const { compileToMeshWithState } = await imp(fs.realpathSync(K + "/node_modules/@buildr/cad-compiler") + "/src/index.ts");
const { createReplicadKernelAdapter } = await imp(K + "/src/replicadKernelAdapter.ts");
const wasm = req.resolve("replicad-opencascadejs/wasm"); const f = req("replicad-opencascadejs"); const oc = await (f.default ?? f)({ locateFile: (x: string) => (x.endsWith(".wasm") ? wasm : x) });
setOC(oc); try { (await imp(req.resolve("replicad"))).setOC?.(oc); } catch {}
const mul = (a: any, b: any) => { if (!a) return b; if (!b) return a; const o = Array(16).fill(0); for (let c = 0; c < 4; c++) for (let r = 0; r < 4; r++) for (let k = 0; k < 4; k++) o[c*4+r] += a[k*4+r] * b[c*4+k]; return o; };
console.log("READY");
for await (const line of readline.createInterface({ input: process.stdin })) {
  if (!line) continue; const t0 = performance.now(); let out: any = { id: path.basename(line, ".json") };
  try {
    const raw = JSON.parse(fs.readFileSync(line, "utf8"));
    const { mesh, state } = await compileToMeshWithState({ input: { version: raw.version, rootNodeId: raw.rootNodeId, serializableNodes: raw.serializableNodes, DAG: raw.DAG } as any, kernel: createReplicadKernelAdapter({ enableGeometryCache: false }) as any, meshConfig: { tolerance: 0.05, angularTolerance: 0.1 } }) as any;
    const B: number[] = []; let faces = 0;
    const walk = (n: any, p: any) => { const tf = mul(p, n.tf?.length === 16 ? n.tf : undefined); if (n.children && typeof n.children === "object") { for (const c of Object.values(n.children)) walk(c, tf); return; }
      const s = n.hash ? mesh.store?.[n.hash] : undefined; if (s?.type !== "mesh" || !s.data?.faces) return; const { vertices: v, triangles: t, faceGroups: g } = s.data.faces; faces += g?.length ?? 0;
      for (const i of t) { const x = v[3*i], y = v[3*i+1], z = v[3*i+2]; if (tf) B.push(tf[0]*x+tf[4]*y+tf[8]*z+tf[12], tf[1]*x+tf[5]*y+tf[9]*z+tf[13], tf[2]*x+tf[6]*y+tf[10]*z+tf[14]); else B.push(x, y, z); } };
    walk(mesh.root, undefined);
    out.errors = ((state as any)?.processingErrors ?? []).map((e: any) => String(e.message ?? e).slice(0, 200)).slice(0, 5); out.tris = B.length / 9;
    if (B.length) {
      const lo = [Infinity, Infinity, Infinity], hi = [-Infinity, -Infinity, -Infinity]; for (let i = 0; i < B.length; i++) { const k = i % 3; if (B[i] < lo[k]) lo[k] = B[i]; if (B[i] > hi[k]) hi[k] = B[i]; }
      const d = Math.hypot(hi[0]-lo[0], hi[1]-lo[1], hi[2]-lo[2]); let V = 0, A = 0; const c = [0, 0, 0]; const net = new Map<string, number>(); const q = 1e-6 * d;
      for (let i = 0; i < B.length; i += 9) { const P = [0,1,2].map(j => [0,1,2].map(k => B[i+3*j+k] - lo[k])); const [a, b, e] = P; const u = b.map((x, k) => x-a[k]), w = e.map((x, k) => x-a[k]);
        const n = [u[1]*w[2]-u[2]*w[1], u[2]*w[0]-u[0]*w[2], u[0]*w[1]-u[1]*w[0]], s = a[0]*n[0]+a[1]*n[1]+a[2]*n[2]; V += s/6; A += Math.hypot(...n)/2; for (let k = 0; k < 3; k++) c[k] += (a[k]+b[k]+e[k])*s/24;
        const K3 = P.map(p => p.map(x => Math.round(x/q)).join()); for (let j = 0; j < 3; j++) { const x = K3[j], y = K3[(j+1)%3]; if (x === y) continue; const f = x < y, z = f ? x+"|"+y : y+"|"+x; net.set(z, (net.get(z) ?? 0) + (f ? 1 : -1)); } }
      let torn = 0; for (const n of net.values()) if (n) torn++; Object.assign(out, { vol: V, area: A, c: c.map((x, k) => x/V + lo[k]), bbox: [...lo, ...hi], faces, torn });
      if (stlDir) { const n = B.length/9, S = Buffer.alloc(84+50*n); S.writeUInt32LE(n, 80); for (let i = 0; i < n; i++) for (let k = 0; k < 9; k++) S.writeFloatLE(B[9*i+k], 84+50*i+12+4*k); fs.writeFileSync(`${stlDir}/${out.id}.stl`, S); }
    }
  } catch (e: any) { out.crash = String(e?.message ?? e).slice(0, 300); }
  out.ms = Math.round(performance.now() - t0); console.log(JSON.stringify(out));
}
