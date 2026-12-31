//! Measure one design for the kernel audit (`tools/audit`): what a reference
//! kernel must agree with, and what must hold with no reference at all.
//!
//! usage: audit_part <dag.json> [--tilt] [--stl out.stl] [--step out]
//!
//! Prints one JSON line: volume, area, centroid, bbox, `torn` (mesh edges not
//! used once in each direction), `step_open` (the same for the edges of the
//! STEP file), `sliver` (needle triangles), `faces`/`edges`
//! as the viewer draws them, `creased` (length of sharp edge inside a face: two
//! faces drawn as one, or stairs on a smooth one), `scraps` (bits of a smooth
//! face taken for faces of their own: stray lines across it), `doubled` (length
//! of the lines drawn there and back between the same two faces). `--tilt` turns
//! and moves the root first: every number but the centroid and the box must stay
//! the same.
use ironstream::face_topology::FaceTopology;
use ironstream::prelude::*;
use serde_json::{json, Value};
use std::collections::HashMap;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut dag: Value = serde_json::from_str(&std::fs::read_to_string(&a[1]).unwrap()).unwrap();
    if a.iter().any(|x| x == "--tilt") {
        tilt(&mut dag);
    }
    let text = dag.to_string();
    let out = |flag| a.iter().position(|x| x == flag).map(|i| a[i + 1].clone());
    let (stl, step) = (out("--stl"), out("--step"));
    // booleans recurse deeply: the same 64 MB stack the wasm build has
    let run = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || measure(&text, stl, step))
        .unwrap()
        .join();
    match run {
        Ok(v) => println!("{v}"),
        Err(e) => {
            let why = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()));
            println!("{}", json!({ "crash": why.unwrap_or_default() }));
        }
    }
}

/// Place the root frame at an angle no feature of the design is aligned with.
fn tilt(dag: &mut Value) {
    let root = dag["rootNodeId"].as_str().unwrap().to_string();
    let frame = dag["DAG"][&root]["deps"]["frame"].as_str().unwrap().to_string();
    let p = &mut dag["DAG"][&frame]["params"];
    p["quaternion"] = json!([0.8300635, 0.3131219, -0.1874103, 0.4210237]);
    p["position"] = json!([13.7, -41.3, 27.9]);
}

fn measure(text: &str, stl: Option<String>, step: Option<String>) -> Value {
    let t = std::time::Instant::now();
    let r = match ironstream_dag::compile_json(text) {
        Ok(r) => r,
        Err(e) => return json!({ "crash": e }),
    };
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let t = std::time::Instant::now();
    let mut step_open = 0;
    for (i, p) in r.parts.iter().enumerate() {
        let file = ironstream_dag::part_step(p);
        step_open += ironstream::analytic_step::step_open_edges(&file);
        if let Some(path) = &step {
            std::fs::write(format!("{path}.{i}.step"), file).unwrap();
        }
    }
    let step_ms = t.elapsed().as_secs_f64() * 1e3;
    let mut all = TriMesh::new();
    let (mut faces, mut edges, mut creased, mut scraps, mut doubled) = (0u32, 0usize, 0.0, 0, 0.0);
    for p in &r.parts {
        let m = p.solid.mesh();
        for t in &m.tris {
            all.push_triangle(m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
        }
        let topo = ironstream::face_topology::face_topology(&p.solid);
        faces += topo.face_count;
        edges += topo.edges.len();
        creased += sharp_inside(m, &topo.tri_face);
        scraps += scraps_of(m, &topo);
        doubled += drawn_twice(m, &topo);
    }
    if all.tris.is_empty() {
        return json!({ "ms": ms, "tris": 0, "errors": r.errors, "unsupported": r.unsupported });
    }
    let b = all.bbox();
    let diag = (0..3).map(|k| (b.max[k] - b.min[k]).powi(2)).sum::<f64>().sqrt();
    let o = Pnt::new(b.min[0], b.min[1], b.min[2]);
    let (mut vol, mut area, mut c) = (0.0, 0.0, Pnt::new(0.0, 0.0, 0.0));
    let (mut sliver, mut nan) = (0, 0);
    for t in &all.tris {
        let v = t.map(|i| all.verts[i] - o);
        let n = (v[1] - v[0]).cross(v[2] - v[0]);
        let six = v[0].dot(v[1].cross(v[2]));
        if !six.is_finite() {
            nan += 1;
            continue;
        }
        vol += six / 6.0;
        area += n.norm() / 2.0;
        c = c + (v[0] + v[1] + v[2]) * (six / 24.0);
        let long = (0..3).map(|k| (v[(k + 1) % 3] - v[k]).norm()).fold(0.0, f64::max);
        if n.norm() < 1e-3 * long * long {
            sliver += 1;
        }
    }
    if vol.abs() > 1e-12 {
        c = c * (1.0 / vol) + o;
    }
    let w = all.welded(1e-6 * diag);
    let mut net: HashMap<(usize, usize), i32> = HashMap::new();
    for t in &w.tris {
        for k in 0..3 {
            let (x, y) = (t[k], t[(k + 1) % 3]);
            if x != y {
                *net.entry((x.min(y), x.max(y))).or_insert(0) += if x < y { 1 } else { -1 };
            }
        }
    }
    let gap: f64 = net
        .iter()
        .filter(|(_, n)| **n != 0)
        .map(|((x, y), _)| (w.verts[*x] - w.verts[*y]).norm())
        .sum();
    let torn = net.values().filter(|n| **n != 0).count();
    if let Some(path) = stl {
        std::fs::write(path, write_binary_stl_bytes(&all)).unwrap();
    }
    json!({
        "ms": ms, "tris": all.tris.len(), "vol": vol, "area": area, "c": [c.x, c.y, c.z],
        "bbox": [b.min[0], b.min[1], b.min[2], b.max[0], b.max[1], b.max[2]],
        "torn": torn, "step_open": step_open, "step_ms": step_ms, "gap": gap / diag, "sliver": sliver, "nan": nan,
        "faces": faces, "edges": edges, "creased": creased, "scraps": scraps, "doubled": doubled, "errors": r.errors, "unsupported": r.unsupported,
    })
}

/// Length of the lines drawn twice between the same two faces: the outline of a
/// triangle without a width, in another face than the one it lies on.
fn drawn_twice(m: &TriMesh, topo: &FaceTopology) -> f64 {
    let b = m.bbox();
    let diag = (0..3).map(|k| (b.max[k] - b.min[k]).powi(2)).sum::<f64>().sqrt();
    let cell = (1e-6 * diag).max(1e-9);
    let key = |p: &Pnt| [p.x, p.y, p.z].map(|x| (x / cell).round() as i64);
    let mut seen = std::collections::HashSet::new();
    let mut twice = 0.0;
    for e in &topo.edges {
        let faces = (e.faces[0].min(e.faces[1]), e.faces[0].max(e.faces[1]));
        for w in e.points.windows(2) {
            let (a, b) = (key(&w[0]), key(&w[1]));
            if !seen.insert((a.min(b), a.max(b), faces)) {
                twice += (w[1] - w[0]).norm();
            }
        }
    }
    twice
}

/// Length of mesh edge where two facets of one face meet at more than 45
/// degrees. Facets under 0.05 mm high are left out: rounding turns them.
fn sharp_inside(m: &TriMesh, face: &[u32]) -> f64 {
    let b = m.bbox();
    let diag = (0..3).map(|k| (b.max[k] - b.min[k]).powi(2)).sum::<f64>().sqrt();
    // `welded` may drop triangles: match the vertices, keep the triangles
    let cell = (1e-6 * diag).max(1e-9);
    let mut ids: HashMap<[i64; 3], usize> = HashMap::new();
    let at: Vec<usize> = m
        .verts
        .iter()
        .map(|v| {
            let next = ids.len();
            *ids.entry([v.x, v.y, v.z].map(|x| (x / cell).round() as i64)).or_insert(next)
        })
        .collect();
    let mut sides: HashMap<(usize, usize), Vec<(usize, f64)>> = HashMap::new();
    let mut normals = Vec::with_capacity(m.tris.len());
    for (i, t) in m.tris.iter().enumerate() {
        let v = t.map(|k| m.verts[k]);
        let n = (v[1] - v[0]).cross(v[2] - v[0]);
        normals.push(n * (1.0 / n.norm().max(f64::MIN_POSITIVE)));
        for k in 0..3 {
            let (x, y) = (at[t[k]], at[t[(k + 1) % 3]]);
            let len = (v[(k + 1) % 3] - v[k]).norm();
            if x != y && n.norm() > 0.05 * len {
                sides.entry((x.min(y), x.max(y))).or_default().push((i, len));
            }
        }
    }
    let sharp = |s: &[(usize, f64)]| {
        s.len() == 2
            && face[s[0].0] == face[s[1].0]
            && normals[s[0].0].dot(normals[s[1].0]) < 0.5f64.sqrt()
    };
    sides.values().filter(|s| sharp(s)).map(|s| s[0].1).sum()
}

/// Faces that are scraps of a curved one: flat, under a hundredth of its area,
/// and meeting it at a shallow angle along two fifths of their rim or more.
fn scraps_of(m: &TriMesh, topo: &FaceTopology) -> usize {
    let b = m.bbox();
    let diag = (0..3).map(|k| (b.max[k] - b.min[k]).powi(2)).sum::<f64>().sqrt();
    let cell = (1e-6 * diag).max(1e-9);
    let at = |v: Pnt| [v.x, v.y, v.z].map(|x| (x / cell).round() as i64);
    let side = |a: Pnt, b: Pnt| {
        let (a, b) = (at(a), at(b));
        (a.min(b), a.max(b))
    };
    struct Of {
        area: f64,
        normal: Option<Pnt>,
        flat: bool,
        rim: f64,
        along: HashMap<u32, f64>,
    }
    let new = || Of { area: 0.0, normal: None, flat: true, rim: 0.0, along: HashMap::new() };
    let mut of: Vec<Of> = (0..topo.face_count).map(|_| new()).collect();
    let mut normals: HashMap<(([i64; 3], [i64; 3]), u32), Pnt> = HashMap::new();
    for (t, &f) in m.tris.iter().zip(&topo.tri_face) {
        let v = t.map(|k| m.verts[k]);
        let n = (v[1] - v[0]).cross(v[2] - v[0]);
        let o = &mut of[f as usize];
        o.area += n.norm() / 2.0;
        if n.norm() <= 1e-9 * diag * diag {
            continue; // too thin to say where it faces
        }
        let n = n.normalized();
        o.flat &= o.normal.get_or_insert(n).dot(n).abs() >= 0.99999;
        for k in 0..3 {
            normals.insert((side(v[k], v[(k + 1) % 3]), f), n);
        }
    }
    for e in &topo.edges {
        for w in e.points.windows(2) {
            let (len, s) = (w[0].distance(w[1]), side(w[0], w[1]));
            for (f, g) in [(e.faces[0], e.faces[1]), (e.faces[1], e.faces[0])] {
                let Some(o) = of.get_mut(f as usize) else { continue };
                o.rim += len;
                let shallow = |a: Pnt, b: &Pnt| a.dot(*b) > 0.94;
                if let (Some(a), Some(b)) = (o.normal, normals.get(&(s, g))) {
                    if shallow(a, b) {
                        *o.along.entry(g).or_default() += len;
                    }
                }
            }
        }
    }
    let on = |o: &Of, g: u32, len: f64| {
        let big = &of[g as usize];
        !big.flat && len > 0.4 * o.rim && o.area < 0.01 * big.area
    };
    of.iter()
        .filter(|o| o.flat && o.area > 0.0 && o.along.iter().any(|(g, l)| on(o, *g, *l)))
        .count()
}

fn write_binary_stl_bytes(m: &TriMesh) -> Vec<u8> {
    let mut out = vec![0u8; 80];
    out.extend((m.tris.len() as u32).to_le_bytes());
    for t in &m.tris {
        out.extend([0u8; 12]);
        for &i in t {
            let v = m.verts[i];
            for x in [v.x, v.y, v.z] {
                out.extend((x as f32).to_le_bytes());
            }
        }
        out.extend([0u8; 2]);
    }
    out
}
