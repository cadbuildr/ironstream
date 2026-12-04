//! Wedge, Section and the variable-radius Fillet (FilletRadiusPoint), ported
//! from kernel-replicad (`nodes/Wedge.ts`, `nodes/SectionSplitProject.ts`,
//! `nodes/edgeVariants.ts` and the FilletRadiusPoint value handler of
//! `replicadKernelAdapter.ts`).

use super::edits::part_trsf;
use crate::dag::{dep_id, dep_ids, DagNode};
use crate::features::{self, BlendMode, Edge, EdgeKind};
use crate::state::{OpResult, OpShape, State, P2};
use ironstream::prelude::*;
use std::f64::consts::PI;

/// Wedge — replicad lofts (ruled) a `dx × dy` rectangle at z = 0 into an
/// `ltx × dy` rectangle at z = dz, both centred on `center` in world XY: a
/// prism along Y over a symmetric trapezoid.
pub fn op_wedge(state: &mut State, id: &str, node: &DagNode) {
    let n = |k: &str| state.resolve_num(&dep_id(&node.deps, k));
    let (Some(dx), Some(dy), Some(dz)) = (n("dx"), n("dy"), n("dz")) else {
        state.error(format!("Wedge#{id}: dx / dy / dz unresolved"));
        return;
    };
    let ltx = n("ltx").unwrap_or(dx);
    if dx <= 0.0 || dy <= 0.0 || dz <= 0.0 {
        state.error(format!(
            "Wedge#{id}: requires positive dx/dy/dz; got dx={dx}, dy={dy}, dz={dz}"
        ));
        return;
    }
    if ltx <= 0.0 || ltx > dx {
        state.error(format!(
            "Wedge#{id}: ltx must satisfy 0 < ltx <= dx; got ltx={ltx}, dx={dx}"
        ));
        return;
    }
    let c = dep_id(&node.deps, "center")
        .and_then(|p| state.points2d.get(&p).copied())
        .unwrap_or(P2 { x: 0.0, y: 0.0 });
    let y0 = c.y - dy / 2.0;
    // trapezoid in the y = y0 plane, wound so the prism along +Y is outward
    let pts = [
        Pnt::new(c.x - dx / 2.0, y0, 0.0),
        Pnt::new(c.x - ltx / 2.0, y0, dz),
        Pnt::new(c.x + ltx / 2.0, y0, dz),
        Pnt::new(c.x + dx / 2.0, y0, 0.0),
    ];
    let face = make_face(make_polygon(&pts));
    let mut solid = make_prism(&face, Pnt::new(0.0, dy, 0.0));
    if solid.volume() < 0.0 {
        let rev: Vec<Pnt> = pts.iter().rev().copied().collect();
        solid = make_prism(&make_face(make_polygon(&rev)), Pnt::new(0.0, dy, 0.0));
    }
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: false,
            shape: OpShape::Other,
        },
    );
}

/// Section — OCCT's `BRepAlgoAPI_Section` of the solid with a world plane
/// (XY / YZ / XZ through the origin): a compound of edges, no faces. The cut
/// loops are kept as a 3D path (longest first in `spline3ds`) for consumers;
/// the operation adds no volume to its part, as in the OCCT viewer.
pub fn op_section(state: &mut State, id: &str, node: &DagNode) {
    let name = dep_id(&node.deps, "plane_name")
        .and_then(|s| state.strings.get(&s).cloned())
        .unwrap_or_else(|| "XY".into())
        .to_ascii_uppercase();
    let local_n = match name.as_str() {
        "XY" => Pnt::new(0.0, 0.0, 1.0),
        "YZ" => Pnt::new(1.0, 0.0, 0.0),
        "XZ" => Pnt::new(0.0, 1.0, 0.0),
        _ => {
            state.error(format!(
                "Section#{id}: unknown plane_name \"{name}\". Supported: XY, YZ, XZ."
            ));
            return;
        }
    };
    let Some(input) = dep_id(&node.deps, "solid").and_then(|s| state.operations.get(&s)) else {
        state.error(format!("Section#{id}: input solid not built"));
        return;
    };
    let frame = part_trsf(state, id);
    let n = frame.apply_vector(local_n).normalized();
    let o = frame.apply_point(Pnt::new(0.0, 0.0, 0.0));
    let loops = plane_section(input.solid.mesh(), n, n.dot(o));
    if let Some(first) = loops.first() {
        let inv = crate::instance::inverse(&frame);
        let local = first.iter().map(|p| inv.apply_point(*p)).collect();
        state.spline3ds.insert(id.to_string(), local);
    }
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: Solid::empty(),
            cut: false,
            shape: OpShape::Other,
        },
    );
}

/// Polylines where the plane `n·x = d` cuts a closed mesh (closed loops end
/// on their first point), longest first.
pub fn plane_section(m: &TriMesh, n: Pnt, d: f64) -> Vec<Vec<Pnt>> {
    let scale = features::scale_of(m);
    let eps = 1e-9 * scale;
    let mut segs: Vec<(Pnt, Pnt)> = Vec::new();
    for t in &m.tris {
        let p = [m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]];
        // nudge on-plane vertices off the plane so each crossing is counted once
        let s: Vec<f64> = p
            .iter()
            .map(|q| {
                let v = n.dot(*q) - d;
                if v.abs() < eps {
                    eps
                } else {
                    v
                }
            })
            .collect();
        let mut hit = Vec::new();
        for k in 0..3 {
            let (a, b) = (k, (k + 1) % 3);
            if (s[a] > 0.0) != (s[b] > 0.0) {
                let f = s[a] / (s[a] - s[b]);
                hit.push(p[a] + (p[b] - p[a]) * f);
            }
        }
        if hit.len() == 2 && (hit[0] - hit[1]).norm() > eps {
            segs.push((hit[0], hit[1]));
        }
    }
    chain(&segs, 1e-7 * scale)
}

fn chain(segs: &[(Pnt, Pnt)], tol: f64) -> Vec<Vec<Pnt>> {
    let key = |p: Pnt| {
        (
            (p.x / tol).round() as i64,
            (p.y / tol).round() as i64,
            (p.z / tol).round() as i64,
        )
    };
    let mut pts: Vec<Pnt> = Vec::new();
    let mut index: std::collections::HashMap<(i64, i64, i64), usize> = Default::default();
    let mut adj: Vec<Vec<usize>> = Vec::new();
    let mut id = |p: Pnt, pts: &mut Vec<Pnt>, adj: &mut Vec<Vec<usize>>| -> usize {
        *index.entry(key(p)).or_insert_with(|| {
            pts.push(p);
            adj.push(Vec::new());
            pts.len() - 1
        })
    };
    for (a, b) in segs {
        let (i, j) = (id(*a, &mut pts, &mut adj), id(*b, &mut pts, &mut adj));
        if i != j && !adj[i].contains(&j) {
            adj[i].push(j);
            adj[j].push(i);
        }
    }
    let mut used = vec![false; pts.len()];
    let mut starts: Vec<usize> = (0..pts.len()).filter(|&i| adj[i].len() == 1).collect();
    starts.extend((0..pts.len()).filter(|&i| adj[i].len() != 1));
    let mut out: Vec<Vec<Pnt>> = Vec::new();
    for s in starts {
        if used[s] || adj[s].is_empty() {
            continue;
        }
        let mut lp = vec![s];
        used[s] = true;
        let mut c = s;
        while let Some(&nx) = adj[c].iter().find(|&&x| !used[x]) {
            used[nx] = true;
            lp.push(nx);
            c = nx;
        }
        let mut poly: Vec<Pnt> = lp.iter().map(|&i| pts[i]).collect();
        if lp.len() > 2 && adj[c].contains(&s) {
            poly.push(poly[0]);
        }
        out.push(poly);
    }
    let len = |p: &Vec<Pnt>| p.windows(2).map(|w| (w[1] - w[0]).norm()).sum::<f64>();
    out.sort_by(|a, b| len(b).total_cmp(&len(a)));
    out
}

/// FilletRadiusPoint is a value node `{ position, radius }`; it is kept as a
/// 2D point (x = position, y = radius) for the Fillet that lists it.
pub fn radius_point(state: &mut State, id: &str, node: &DagNode) {
    let position = state.resolve_num(&dep_id(&node.deps, "position"));
    let radius = state.resolve_num(&dep_id(&node.deps, "radius"));
    match (position, radius) {
        (Some(x), Some(y)) => {
            state.points2d.insert(id.to_string(), P2 { x, y });
        }
        _ => state.error(format!("FilletRadiusPoint#{id}: position / radius unresolved")),
    }
}

/// The radius law of a Fillet with `radius_points`, as replicad builds it
/// (`radiusPointsFillet`): `radius` at u = 0, `radius_end` (else `radius`) at
/// u = 1, the points in between, sorted. `None` without radius points; an
/// error string when the law is invalid (OCCT throws, the op is skipped).
pub fn radius_law(
    state: &State,
    node: &DagNode,
    r_start: f64,
    r_end: Option<f64>,
) -> Option<Result<Vec<(f64, f64)>, String>> {
    let ids = dep_ids(&node.deps, "radius_points");
    if ids.is_empty() {
        return None;
    }
    let mut pts: Vec<(f64, f64)> = Vec::new();
    for i in &ids {
        match state.points2d.get(i) {
            Some(p) => pts.push((p.x, p.y)),
            None => return Some(Err(format!("radius point {i} unresolved"))),
        }
    }
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut law = vec![(0.0, r_start)];
    for (u, r) in pts {
        if !(u > 0.0 && u < 1.0) {
            return Some(Err(format!(
                "radius point position {u} must be strictly between 0 and 1"
            )));
        }
        if law.iter().any(|(v, _)| (v - u).abs() < 1e-9) {
            return Some(Err(format!("two radius points at position {u}")));
        }
        law.push((u, r));
    }
    law.push((1.0, r_end.unwrap_or(r_start)));
    if let Some((_, r)) = law.iter().find(|(_, r)| !(*r > 0.0)) {
        return Some(Err(format!("radius {r} must be positive")));
    }
    Some(Ok(law))
}

/// Monotone piecewise-cubic Hermite interpolant (Fritsch–Carlson) of `law`
/// at `u` — replicad's `monotoneSamples`, evaluated directly (OCC fits a
/// spline through 8 samples a span of it; the samples lie on this curve).
pub fn pchip(law: &[(f64, f64)], u: f64) -> f64 {
    let n = law.len();
    if n == 1 {
        return law[0].1;
    }
    let u = u.clamp(law[0].0, law[n - 1].0);
    let h: Vec<f64> = (0..n - 1).map(|i| law[i + 1].0 - law[i].0).collect();
    let d: Vec<f64> = (0..n - 1).map(|i| (law[i + 1].1 - law[i].1) / h[i]).collect();
    let mut m = vec![0.0; n];
    if n == 2 {
        m[0] = d[0];
        m[1] = d[0];
    } else {
        m[0] = d[0];
        m[n - 1] = d[n - 2];
        for i in 1..n - 1 {
            if d[i - 1] * d[i] <= 0.0 {
                m[i] = 0.0;
            } else {
                let w1 = 2.0 * h[i] + h[i - 1];
                let w2 = h[i] + 2.0 * h[i - 1];
                m[i] = (w1 + w2) / (w1 / d[i - 1] + w2 / d[i]);
            }
        }
    }
    let i = (0..n - 1).find(|&i| u <= law[i + 1].0).unwrap_or(n - 2);
    let t = (u - law[i].0) / h[i];
    let (t2, t3) = (t * t, t * t * t);
    let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
    let h10 = t3 - 2.0 * t2 + t;
    let h01 = -2.0 * t3 + 3.0 * t2;
    let h11 = t3 - t2;
    h00 * law[i].1 + h10 * h[i] * m[i] + h01 * law[i + 1].1 + h11 * h[i] * m[i + 1]
}

/// The parameter values at which the law is sampled: every control point
/// plus `per_span` steps between neighbours.
fn law_params(law: &[(f64, f64)], per_span: usize) -> Vec<f64> {
    let mut us = Vec::new();
    for w in law.windows(2) {
        for k in 0..per_span {
            us.push(w[0].0 + (w[1].0 - w[0].0) * k as f64 / per_span as f64);
        }
    }
    us.push(law[law.len() - 1].0);
    us
}

/// The direction OCCT's radius law runs along a straight edge (u = 0 at its
/// start). On a Z extrusion of a CCW sketch the cap edges follow the sketch
/// winding (`d = n_cap × n_side`, flipped on the bottom cap) and the lateral
/// edges run along +Z; the mesh has no topology, so this is read off the two
/// face normals. Checked against OCCT on the doc example and the test DAGs
/// (the reverse direction drops their IoU from 0.9999 to 0.991 / 0.997).
fn occt_direction(e: &Edge) -> Pnt {
    let d = (e.b - e.a).normalized();
    let z = Pnt::new(0.0, 0.0, 1.0);
    let (c1, c2) = (e.n1.dot(z).abs(), e.n2.dot(z).abs());
    let want = if c1.max(c2) > 1e-6 && (c1 - c2).abs() > 1e-6 {
        let (cap, side) = if c1 > c2 { (e.n1, e.n2) } else { (e.n2, e.n1) };
        let w = cap.cross(side);
        if cap.dot(z) >= 0.0 {
            w
        } else {
            -w
        }
    } else {
        let key = [d.z, d.y, d.x];
        let s = key.iter().find(|v| v.abs() > 1e-6).copied().unwrap_or(1.0);
        d * s.signum()
    };
    if want.dot(d) >= 0.0 {
        d
    } else {
        -d
    }
}

/// Variable fillet through a radius law (`radiusPointsFillet`): every
/// selected convex edge gets the same law, u relative to the edge.
pub fn blend_law(solid: &Solid, edges: &[Edge], law: &[(f64, f64)]) -> Solid {
    let mut tools: Vec<Solid> = Vec::new();
    let r_max = law.iter().map(|x| x.1).fold(0.0, f64::max);
    for e in edges {
        if !e.convex() {
            continue;
        }
        match e.kind {
            EdgeKind::Line => {
                let d = occt_direction(e);
                let (start, len) = if (e.b - e.a).dot(d) >= 0.0 {
                    (e.a, e.length())
                } else {
                    (e.b, e.length())
                };
                let ext = 1e-3 * r_max;
                let mut us = law_params(law, 24);
                // reach past both ends so the cut is clean at the end faces
                us.insert(0, -ext / len);
                us.push(1.0 + ext / len);
                let rings: Vec<Vec<Pnt>> = us
                    .iter()
                    .map(|&u| {
                        let r = pchip(law, u);
                        let mut sec = features::blend_section(
                            start + d * (len * u),
                            e.t1,
                            e.t2,
                            r,
                            BlendMode::Fillet,
                            None,
                        );
                        // lift the tangent lines just off their faces: the
                        // tool's strips there are ruled, not planar, and
                        // coplanar slivers leave the cut non-manifold
                        let k = sec.len() - 1;
                        sec[1] = sec[1] + e.n1 * (1e-4 * r);
                        sec[k] = sec[k] + e.n2 * (1e-4 * r);
                        sec
                    })
                    .collect();
                if rings.windows(2).all(|w| w[0].len() == w[1].len()) {
                    tools.push(features::skin(&rings, false));
                }
            }
            EdgeKind::Circle => {
                let n = 96;
                let rings: Vec<Vec<Pnt>> = (0..n)
                    .map(|i| {
                        let u = i as f64 / n as f64;
                        let ang = 2.0 * PI * u;
                        let sec = features::blend_section(
                            e.a,
                            e.t1,
                            e.t2,
                            pchip(law, u),
                            BlendMode::Fillet,
                            None,
                        );
                        sec.iter()
                            .map(|p| e.center + features::rotate_about(*p - e.center, e.axis, ang))
                            .collect()
                    })
                    .collect();
                tools.push(features::skin(&rings, true));
            }
        }
    }
    let mut out = solid.clone();
    for t in &tools {
        out = cut(&out, t);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pchip_hits_control_points_and_stays_monotone() {
        let law = [(0.0, 1.0), (0.25, 4.0), (1.0, 2.0)];
        for (u, r) in law {
            assert!((pchip(&law, u) - r).abs() < 1e-12);
        }
        // no overshoot above the peak control point
        for k in 0..=100 {
            let r = pchip(&law, k as f64 / 100.0);
            assert!(r <= 4.0 + 1e-12 && r >= 1.0 - 1e-12);
        }
    }

    #[test]
    fn section_of_a_box_is_its_outline() {
        let b = make_box(Pnt::new(-5.0, -3.0, 0.0), 10.0, 6.0, 4.0);
        let loops = plane_section(b.mesh(), Pnt::new(0.0, 0.0, 1.0), 2.0);
        assert_eq!(loops.len(), 1);
        let len: f64 = loops[0].windows(2).map(|w| (w[1] - w[0]).norm()).sum();
        assert!((len - 32.0).abs() < 1e-9, "perimeter {len}");
    }
}
