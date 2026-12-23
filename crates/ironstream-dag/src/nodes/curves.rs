//! Curves derived from built geometry: IntersectionCurve, IsoparametricCurve,
//! and ProjectedEdges (a body's outline brought into a sketch).

use super::edits::part_trsf;
use crate::dag::{dep_id, DagNode};
use crate::features;
use crate::state::{Curve2, OpShape, Profile, State, P2};
use ironstream::prelude::*;

fn mesh_of(state: &State, node: &DagNode, key: &str) -> Option<TriMesh> {
    let op = dep_id(&node.deps, key).and_then(|s| state.operations.get(&s))?;
    Some(match &op.shape {
        OpShape::Sheet(m) => m.clone(),
        _ => op.solid.mesh().clone(),
    })
}

/// World points -> the owning part's frame (how `spline3ds` are stored).
fn store_path(state: &mut State, id: &str, pts: Vec<Pnt>) {
    let inv = crate::instance::inverse(&part_trsf(state, id));
    let local = pts.iter().map(|p| inv.apply_point(*p)).collect();
    state.spline3ds.insert(id.to_string(), local);
}

/// Segment where triangle `a` crosses the plane-bounded triangle `b`.
fn tri_tri(a: [Pnt; 3], b: [Pnt; 3]) -> Option<(Pnt, Pnt)> {
    // points of a's edges crossing b's plane, clipped to b
    let clip = |a: [Pnt; 3], b: [Pnt; 3]| -> Option<(Pnt, Pnt, Pnt)> {
        let n = (b[1] - b[0]).cross(b[2] - b[0]);
        let nn = n.norm();
        if nn < 1e-15 {
            return None;
        }
        let n = n * (1.0 / nn);
        let d: Vec<f64> = a.iter().map(|p| (*p - b[0]).dot(n)).collect();
        let mut pts = Vec::new();
        for k in 0..3 {
            let (i, j) = (k, (k + 1) % 3);
            if (d[i] > 0.0) != (d[j] > 0.0) {
                let t = d[i] / (d[i] - d[j]);
                pts.push(a[i] + (a[j] - a[i]) * t);
            }
        }
        if pts.len() < 2 {
            return None;
        }
        Some((pts[0], pts[1], n))
    };
    let (p0, p1, nb) = clip(a, b)?;
    let (q0, q1, _) = clip(b, a)?;
    // the line through both: overlap of [p0,p1] and [q0,q1]
    let dir = p1 - p0;
    let l = dir.norm();
    if l < 1e-15 {
        return None;
    }
    let u = dir * (1.0 / l);
    let _ = nb;
    let (s0, s1): (f64, f64) = (0.0, l);
    let (mut t0, mut t1) = ((q0 - p0).dot(u), (q1 - p0).dot(u));
    if t0 > t1 {
        std::mem::swap(&mut t0, &mut t1);
    }
    let (lo, hi) = (s0.max(t0), s1.min(t1));
    if hi - lo <= 1e-12 {
        return None;
    }
    Some((p0 + u * lo, p0 + u * hi))
}

/// Chain segments into polylines (longest first).
fn chain(segs: &[(Pnt, Pnt)], tol: f64) -> Vec<Vec<Pnt>> {
    let mut pts: Vec<Pnt> = Vec::new();
    let idx = |p: Pnt, pts: &mut Vec<Pnt>| -> usize {
        if let Some(i) = pts.iter().position(|q| (*q - p).norm() < tol) {
            i
        } else {
            pts.push(p);
            pts.len() - 1
        }
    };
    let mut adj: Vec<Vec<usize>> = Vec::new();
    for (a, b) in segs {
        let (i, j) = (idx(*a, &mut pts), idx(*b, &mut pts));
        if i == j {
            continue;
        }
        while adj.len() < pts.len() {
            adj.push(Vec::new());
        }
        if !adj[i].contains(&j) {
            adj[i].push(j);
            adj[j].push(i);
        }
    }
    while adj.len() < pts.len() {
        adj.push(Vec::new());
    }
    let mut used = vec![false; pts.len()];
    let mut out: Vec<Vec<Pnt>> = Vec::new();
    // open chains start at degree-1 vertices, then the loops
    let mut starts: Vec<usize> = (0..pts.len()).filter(|&i| adj[i].len() == 1).collect();
    starts.extend((0..pts.len()).filter(|&i| adj[i].len() != 1));
    for s in starts {
        if used[s] || adj[s].is_empty() {
            continue;
        }
        let mut lp = vec![s];
        used[s] = true;
        let mut c = s;
        loop {
            match adj[c].iter().find(|&&n| !used[n]) {
                Some(&n) => {
                    used[n] = true;
                    lp.push(n);
                    c = n;
                }
                None => break,
            }
        }
        let closed = lp.len() > 2 && adj[c].contains(&s);
        let mut poly: Vec<Pnt> = lp.iter().map(|&i| pts[i]).collect();
        if closed {
            poly.push(poly[0]);
        }
        out.push(poly);
    }
    let len = |p: &Vec<Pnt>| p.windows(2).map(|w| (w[1] - w[0]).norm()).sum::<f64>();
    out.sort_by(|a, b| len(b).total_cmp(&len(a)));
    out
}

pub fn op_intersection_curve(state: &mut State, id: &str, node: &DagNode) {
    let (Some(a), Some(b)) = (
        mesh_of(state, node, "first"),
        mesh_of(state, node, "second"),
    ) else {
        state.error(format!("IntersectionCurve#{id}: inputs unresolved"));
        return;
    };
    let tri = |m: &TriMesh, t: &[usize; 3]| [m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]];
    let bb = |t: &[Pnt; 3]| {
        let mut lo = t[0];
        let mut hi = t[0];
        for p in &t[1..] {
            lo = Pnt::new(lo.x.min(p.x), lo.y.min(p.y), lo.z.min(p.z));
            hi = Pnt::new(hi.x.max(p.x), hi.y.max(p.y), hi.z.max(p.z));
        }
        (lo, hi)
    };
    let tb: Vec<([Pnt; 3], (Pnt, Pnt))> = b
        .tris
        .iter()
        .map(|t| {
            let x = tri(&b, t);
            (x, bb(&x))
        })
        .collect();
    let mut segs = Vec::new();
    for t in &a.tris {
        let x = tri(&a, t);
        let (lo, hi) = bb(&x);
        for (y, (l2, h2)) in &tb {
            if hi.x < l2.x
                || h2.x < lo.x
                || hi.y < l2.y
                || h2.y < lo.y
                || hi.z < l2.z
                || h2.z < lo.z
            {
                continue;
            }
            if let Some(s) = tri_tri(x, *y) {
                segs.push(s);
            }
        }
    }
    let tol = 1e-6 * features::scale_of(&a);
    let chains = chain(&segs, tol);
    match chains.into_iter().next() {
        Some(c) if c.len() >= 2 => store_path(state, id, c),
        _ => state.error(format!("IntersectionCurve#{id}: the inputs do not meet")),
    }
}

/// IsoparametricCurve on a sheet built from rows (grid[v][u]).
pub fn op_iso_curve(state: &mut State, id: &str, node: &DagNode) {
    let Some(grid) = dep_id(&node.deps, "surface").and_then(|s| state.sheet_grids.get(&s).cloned())
    else {
        state.error(format!(
            "IsoparametricCurve#{id}: surface has no parameter grid"
        ));
        return;
    };
    let at = dep_id(&node.deps, "at")
        .and_then(|a| state.numbers.get(&a).copied())
        .unwrap_or(0.5)
        .clamp(0.0, 1.0);
    let dir = node
        .params
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("U")
        .to_uppercase();
    let lerp_rows = |rows: &[Vec<Pnt>], t: f64| -> Vec<Pnt> {
        let f = t * (rows.len() - 1) as f64;
        let i = (f.floor() as usize).min(rows.len().saturating_sub(2));
        let s = f - i as f64;
        rows[i]
            .iter()
            .zip(&rows[(i + 1).min(rows.len() - 1)])
            .map(|(a, b)| *a + (*b - *a) * s)
            .collect()
    };
    let pts = if dir.ends_with('V') {
        // V fixed: a curve along U
        lerp_rows(&grid, at)
    } else {
        let cols: Vec<Vec<Pnt>> = grid
            .iter()
            .map(|r| features::resample_polyline(r, 65))
            .collect();
        let k = ((at * 64.0).round() as usize).min(64);
        cols.iter().map(|r| r[k]).collect()
    };
    store_path(state, id, pts);
}

/// ProjectedEdges: a body's outline seen along the sketch normal, as a
/// closed profile in that sketch.
pub fn op_projected_edges(state: &mut State, id: &str, node: &DagNode) {
    let plane = dep_id(&node.deps, "sketch")
        .and_then(|s| state.sketches.get(&s))
        .and_then(|si| si.plane_id.clone())
        .and_then(|p| state.planes.get(&p).copied())
        .unwrap_or_else(Trsf::identity);
    let Some(m) = mesh_of(state, node, "body") else {
        state.error(format!("ProjectedEdges#{id}: body unresolved"));
        return;
    };
    let inv = crate::instance::inverse(&plane);
    let n = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized();
    let mut up = TriMesh::new();
    for t in &m.tris {
        let (a, b, c) = (m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
        if (b - a).cross(c - a).dot(n) > 1e-12 {
            let f = |p: Pnt| {
                let q = inv.apply_point(p);
                Pnt::new(q.x, q.y, 0.0)
            };
            up.push_triangle(f(a), f(b), f(c));
        }
    }
    let w = up.welded(1e-7 * features::scale_of(&m));
    let loops = features::boundary_loops(&w);
    let area = |l: &Vec<usize>| {
        let mut s = 0.0;
        for i in 0..l.len() {
            let (p, q) = (w.verts[l[i]], w.verts[l[(i + 1) % l.len()]]);
            s += p.x * q.y - q.x * p.y;
        }
        s / 2.0
    };
    let Some(outer) = loops
        .iter()
        .max_by(|a, b| area(a).abs().total_cmp(&area(b).abs()))
    else {
        state.error(format!("ProjectedEdges#{id}: nothing faces the sketch"));
        return;
    };
    let mut pts: Vec<P2> = outer
        .iter()
        .map(|&i| P2 {
            x: w.verts[i].x,
            y: w.verts[i].y,
        })
        .collect();
    // drop collinear points
    let mut k = 0;
    while pts.len() > 3 && k < pts.len() {
        let (a, b, c) = (
            pts[(k + pts.len() - 1) % pts.len()],
            pts[k],
            pts[(k + 1) % pts.len()],
        );
        if ((b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)).abs() < 1e-9 {
            pts.remove(k);
        } else {
            k += 1;
        }
    }
    pts.push(pts[0]);
    state.profiles.insert(
        id.to_string(),
        Profile {
            curves: vec![Curve2::Poly { pts, spans: Vec::new() }],
            explicit_points: None,
        },
    );
}
