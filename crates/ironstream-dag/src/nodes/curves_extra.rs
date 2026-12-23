//! Curve nodes ported from kernel-replicad (the OCCT reference adapter):
//!
//! - sketch curves `Bezier` and `BSpline` (`nodes/Bezier.ts`);
//! - closed sketch shapes `Offset2D` (replicad `Drawing.offset`, round joins)
//!   and `Trace` (`nodes/Trace.ts`: one rectangle per segment plus a disc at
//!   every point, fused);
//! - 3D paths `CompositeCurve` and `ProjectedCurve` (`nodes/Curves3D.ts`);
//! - `Project`, a solid's footprint on a world plane through the part origin
//!   (`nodes/SectionSplitProject.ts`), as a flat sheet.
//!
//! Offset2D and Trace share one planar offset engine, a port of replicad's
//! blueprint offset (`src/blueprints/offset.ts`): offset every edge, join
//! consecutive offsets with round arcs, split the raw curves at their mutual
//! intersections, drop the pieces nearer the source than the offset distance,
//! and stitch what is left into loops.

use super::edits::{part_trsf, string};
use super::geom_helpers::{curve_points, gather_profile_curves, resolve_shape_loop, spline_span_steps};
use crate::dag::{dep_id, dep_ids, DagNode};
use crate::state::{Curve2, OpResult, OpShape, Profile, Span, State, P2};
use ironstream::prelude::*;
use std::collections::HashMap;
use std::f64::consts::PI;

type V2 = [f64; 2];

fn sub(a: V2, b: V2) -> V2 {
    [a[0] - b[0], a[1] - b[1]]
}
fn add(a: V2, b: V2) -> V2 {
    [a[0] + b[0], a[1] + b[1]]
}
fn mul(a: V2, k: f64) -> V2 {
    [a[0] * k, a[1] * k]
}
fn cross(a: V2, b: V2) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}
fn len(a: V2) -> f64 {
    a[0].hypot(a[1])
}
fn v2(p: P2) -> V2 {
    [p.x, p.y]
}
fn p2(v: V2) -> P2 {
    P2 { x: v[0], y: v[1] }
}

// ===================================================================
// Bezier / BSpline
// ===================================================================

/// `Bezier`: points = [start, control..., end], one Bezier of degree n-1
/// (replicad `pen.bezierCurveTo`); two points are a straight line.
pub fn op_bezier(state: &mut State, id: &str, node: &DagNode) {
    let pts: Vec<V2> = dep_ids(&node.deps, "points")
        .iter()
        .filter_map(|p| state.points2d.get(p).map(|q| v2(*q)))
        .collect();
    if pts.len() < 2 {
        state.error(format!("Bezier#{id}: needs at least 2 points"));
        return;
    }
    let n = if pts.len() == 2 {
        1
    } else {
        (24 * (pts.len() - 1)).clamp(32, 128)
    };
    let samples = (0..=n)
        .map(|k| {
            let t = k as f64 / n as f64;
            let mut c = pts.clone();
            for r in 1..c.len() {
                for i in 0..c.len() - r {
                    c[i] = add(mul(c[i], 1.0 - t), mul(c[i + 1], t));
                }
            }
            p2(c[0])
        })
        .collect();
    state
        .curves
        .insert(id.to_string(), Curve2::Poly { pts: samples, spans: Vec::new() });
}

/// `BSpline`: the C2 cubic through its points (replicad
/// `interpolatedSplineToPen`): chord-length spans, natural ends, except that
/// inside a shape the start follows the tangent of the edge before it — that
/// is resolved when the shape is gathered ([`profile_curves`]).
pub fn op_bspline(state: &mut State, id: &str, node: &DagNode) {
    let pts: Vec<P2> = dep_ids(&node.deps, "points")
        .iter()
        .filter_map(|p| state.points2d.get(p).copied())
        .collect();
    let Some((samples, spans)) = pen_spline(&pts, None, &state.mesh_params) else {
        state.error(format!("BSpline#{id}: needs two distinct points"));
        return;
    };
    state.bspline_points.insert(id.to_string(), pts);
    state
        .curves
        .insert(id.to_string(), Curve2::Poly { pts: samples, spans });
}

/// replicad `interpolatedSplineToPen`, sampled.
fn pen_spline(points: &[P2], start_tangent: Option<V2>, mp: &MeshParams) -> Option<(Vec<P2>, Vec<Span>)> {
    let mut p: Vec<V2> = Vec::new();
    for q in points {
        if p.last().is_none_or(|l: &V2| {
            (q.x - l[0]).abs() > 1e-7 || (q.y - l[1]).abs() > 1e-7
        }) {
            p.push(v2(*q));
        }
    }
    let n = p.len().checked_sub(1).filter(|&n| n >= 1)?;
    let h: Vec<f64> = (0..n).map(|i| len(sub(p[i + 1], p[i]))).collect();
    let d = |i: usize| mul(sub(p[i + 1], p[i]), 1.0 / h[i]);
    let (mut a, mut b, mut c) = (vec![0.0; n + 1], vec![2.0; n + 1], vec![0.0; n + 1]);
    let mut r = vec![[0.0; 2]; n + 1];
    match start_tangent.filter(|t| len(*t) > 0.0) {
        Some(t) => {
            b[0] = 1.0;
            r[0] = mul(t, 1.0 / len(t));
        }
        None => {
            c[0] = 1.0;
            r[0] = mul(d(0), 3.0);
        }
    }
    for i in 1..n {
        a[i] = h[i];
        b[i] = 2.0 * (h[i - 1] + h[i]);
        c[i] = h[i - 1];
        let (u, w) = (d(i - 1), d(i));
        r[i] = add(mul(u, 3.0 * h[i]), mul(w, 3.0 * h[i - 1]));
    }
    a[n] = 1.0;
    r[n] = mul(d(n - 1), 3.0);
    for i in 1..=n {
        let k = a[i] / b[i - 1];
        b[i] -= k * c[i - 1];
        r[i] = sub(r[i], mul(r[i - 1], k));
    }
    let mut m = vec![[0.0; 2]; n + 1];
    m[n] = mul(r[n], 1.0 / b[n]);
    for i in (0..n).rev() {
        m[i] = mul(sub(r[i], mul(m[i + 1], c[i])), 1.0 / b[i]);
    }
    let mut out = vec![p2(p[0])];
    let mut spans = Vec::with_capacity(n);
    for i in 0..n {
        let s = h[i] / 3.0;
        let (c0, c3) = (p[i], p[i + 1]);
        let c1 = add(c0, mul(m[i], s));
        let c2 = sub(c3, mul(m[i + 1], s));
        // As many segments as the span turns through (see `spline_span_steps`).
        let ctrl = [p2(c0), p2(c1), p2(c2), p2(c3)];
        let steps = spline_span_steps(ctrl, mp);
        spans.push(Span { ctrl, steps });
        for k in 1..=steps {
            let t = k as f64 / steps as f64;
            let u = 1.0 - t;
            let (w0, w1, w2, w3) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            out.push(p2([
                w0 * c0[0] + w1 * c1[0] + w2 * c2[0] + w3 * c3[0],
                w0 * c0[1] + w1 * c1[1] + w2 * c2[1] + w3 * c3[1],
            ]));
        }
    }
    Some((out, spans))
}

/// End tangent of a sketch curve (second-order estimate on its samples).
fn end_tangent(state: &State, c: &Curve2) -> Option<V2> {
    let pts = curve_points(state, c);
    let n = pts.len();
    if n < 2 {
        return None;
    }
    let (a, b) = (v2(pts[n - 2]), v2(pts[n - 1]));
    if n == 2 || matches!(c, Curve2::Line { .. }) {
        return Some(sub(b, a));
    }
    let z = v2(pts[n - 3]);
    // 3 p_n - 4 p_{n-1} + p_{n-2}: exact for a quadratic through the samples
    Some(add(sub(mul(b, 3.0), mul(a, 4.0)), z))
}

/// The curves of a closed/open shape, as `gather_profile_curves`, with each
/// BSpline refitted the way replicad's pen draws it: its start tangent to the
/// edge drawn before it.
pub fn profile_curves(state: &State, node: &DagNode) -> Vec<Curve2> {
    let mut ids: Vec<String> = Vec::new();
    for key in ["primitives", "lines", "elements", "curves", "edges"] {
        let got = dep_ids(&node.deps, key);
        if !got.is_empty() {
            ids = got;
            break;
        }
    }
    if !ids.iter().any(|i| state.bspline_points.contains_key(i)) {
        return gather_profile_curves(state, node);
    }
    let mut out: Vec<Curve2> = Vec::new();
    for i in &ids {
        if let Some(raw) = state.bspline_points.get(i) {
            let t = out.last().and_then(|c| end_tangent(state, c));
            if let Some((pts, spans)) = pen_spline(raw, t, &state.mesh_params) {
                out.push(Curve2::Poly { pts, spans });
                continue;
            }
        }
        if let Some(c) = state.curves.get(i) {
            out.push(c.clone());
        }
    }
    out
}

// ===================================================================
// Planar offset engine (replicad blueprint offset)
// ===================================================================

/// Arc from `a` to `b` about `c` (radius `r`, signed sweep), as a polyline
/// CIRCUMSCRIBED about the circle: every edge is tangent to it, so each
/// point is at least `r` from `c` and the arc survives the distance test.
fn push_arc(out: &mut Vec<(V2, V2)>, c: V2, r: f64, a: V2, b: V2, sweep: f64, max_step: f64) {
    let k = ((sweep.abs() / max_step).ceil() as usize).max(1);
    let step = sweep / k as f64;
    let a0 = (a[1] - c[1]).atan2(a[0] - c[0]);
    let rr = r / (step / 2.0).cos();
    let mut prev = a;
    for j in 0..k {
        let ang = a0 + (j as f64 + 0.5) * step;
        let q = [c[0] + rr * ang.cos(), c[1] + rr * ang.sin()];
        out.push((prev, q));
        prev = q;
    }
    out.push((prev, b));
}

/// Raw offset of a closed loop by `d` to the right of travel (outward for a
/// loop with its region on the left): offset edges joined by round arcs.
/// A path that turns straight back (an open polyline traversed there and
/// back) gets a half-turn cap on the convex side.
fn raw_offset(pts: &[V2], d: f64, max_step: f64) -> Vec<(V2, V2)> {
    let mut p: Vec<V2> = Vec::new();
    for q in pts {
        if p.last().is_none_or(|l| len(sub(*q, *l)) > 1e-12) {
            p.push(*q);
        }
    }
    while p.len() > 1 && len(sub(p[0], p[p.len() - 1])) <= 1e-12 {
        p.pop();
    }
    let n = p.len();
    let mut out = Vec::new();
    if n < 2 {
        return out;
    }
    let edges: Vec<(V2, V2)> = (0..n)
        .map(|i| {
            let (a, b) = (p[i], p[(i + 1) % n]);
            let t = mul(sub(b, a), 1.0 / len(sub(b, a)));
            let off = mul([t[1], -t[0]], d);
            (add(a, off), add(b, off))
        })
        .collect();
    let s = d.signum();
    for i in 0..n {
        out.push(edges[i]);
        let j = (i + 1) % n;
        let (a, b) = (edges[i].1, edges[j].0);
        let c = p[j];
        let ua = sub(a, c);
        let ub = sub(b, c);
        let mut sweep = cross(ua, ub).atan2(ua[0] * ub[0] + ua[1] * ub[1]);
        if sweep.abs() > PI - 1e-9 {
            sweep = PI * s;
        }
        if len(sub(a, b)) > 1e-12 {
            push_arc(&mut out, c, d.abs(), a, b, sweep, max_step);
        }
    }
    out
}

/// Split every segment at its crossings with the others.
fn split_all(segs: &[(V2, V2)]) -> Vec<(V2, V2)> {
    let m = segs.len();
    let bb: Vec<[f64; 4]> = segs
        .iter()
        .map(|(a, b)| [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])])
        .collect();
    let mut cuts: Vec<Vec<(f64, V2)>> = vec![Vec::new(); m];
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by(|&i, &j| bb[i][0].total_cmp(&bb[j][0]));
    const EPS: f64 = 1e-9;
    for (oi, &i) in order.iter().enumerate() {
        for &j in &order[oi + 1..] {
            if bb[j][0] > bb[i][2] {
                break;
            }
            if bb[j][1] > bb[i][3] || bb[i][1] > bb[j][3] {
                continue;
            }
            let ((a, b), (c, d)) = (segs[i], segs[j]);
            let r = sub(b, a);
            let q = sub(d, c);
            let den = cross(r, q);
            if den.abs() <= 1e-14 * len(r) * len(q) {
                continue;
            }
            let t = cross(sub(c, a), q) / den;
            let u = cross(sub(c, a), r) / den;
            if !(-EPS..=1.0 + EPS).contains(&t) || !(-EPS..=1.0 + EPS).contains(&u) {
                continue;
            }
            let at = if t < EPS {
                a
            } else if t > 1.0 - EPS {
                b
            } else if u < EPS {
                c
            } else if u > 1.0 - EPS {
                d
            } else {
                add(a, mul(r, t))
            };
            if t > EPS && t < 1.0 - EPS {
                cuts[i].push((t, at));
            }
            if u > EPS && u < 1.0 - EPS {
                cuts[j].push((u, at));
            }
        }
    }
    let mut out = Vec::new();
    for (i, (a, b)) in segs.iter().enumerate() {
        let c = &mut cuts[i];
        c.sort_by(|x, y| x.0.total_cmp(&y.0));
        let mut prev = *a;
        for (_, p) in c.iter().chain(std::iter::once(&(1.0, *b))) {
            if len(sub(*p, prev)) > 1e-12 {
                out.push((prev, *p));
                prev = *p;
            }
        }
    }
    out
}

/// Chain directed pieces end to start into closed loops.
fn stitch(pieces: &[(V2, V2)]) -> Vec<Vec<V2>> {
    let key = |p: V2| (p[0].to_bits(), p[1].to_bits());
    let mut by_start: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    for (i, (a, _)) in pieces.iter().enumerate() {
        by_start.entry(key(*a)).or_default().push(i);
    }
    let scale = pieces
        .iter()
        .flat_map(|(a, b)| [a[0].abs(), a[1].abs(), b[0].abs(), b[1].abs()])
        .fold(1.0f64, f64::max);
    let tol = 1e-7 * scale;
    let mut used = vec![false; pieces.len()];
    let mut loops = Vec::new();
    for s in 0..pieces.len() {
        if used[s] {
            continue;
        }
        used[s] = true;
        let start = pieces[s].0;
        let mut lp = vec![start];
        let mut end = pieces[s].1;
        let mut closed = false;
        for _ in 0..pieces.len() {
            if len(sub(end, start)) <= tol {
                closed = true;
                break;
            }
            lp.push(end);
            let next = by_start
                .get(&key(end))
                .and_then(|v| v.iter().copied().find(|&k| !used[k]))
                .or_else(|| {
                    (0..pieces.len())
                        .filter(|&k| !used[k])
                        .map(|k| (k, len(sub(pieces[k].0, end))))
                        .filter(|&(_, dd)| dd <= tol)
                        .min_by(|x, y| x.1.total_cmp(&y.1))
                        .map(|(k, _)| k)
                });
            let Some(k) = next else { break };
            used[k] = true;
            end = pieces[k].1;
        }
        if closed && lp.len() >= 3 {
            loops.push(lp);
        }
    }
    loops
}

fn seg_dist(p: V2, a: V2, b: V2) -> f64 {
    let ab = sub(b, a);
    let l2 = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if l2 > 0.0 {
        ((p[0] - a[0]) * ab[0] + (p[1] - a[1]) * ab[1]) / l2
    } else {
        0.0
    };
    len(sub(p, add(a, mul(ab, t.clamp(0.0, 1.0)))))
}

fn inside(p: V2, poly: &[V2]) -> bool {
    let mut c = false;
    let n = poly.len();
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + 1) % n]);
        if (a[1] > p[1]) != (b[1] > p[1])
            && p[0] < a[0] + (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1])
        {
            c = !c;
        }
    }
    c
}

fn signed_area(l: &[V2]) -> f64 {
    (0..l.len())
        .map(|i| cross(l[i], l[(i + 1) % l.len()]))
        .sum::<f64>()
        / 2.0
}

/// Keep the split pieces whose midpoint passes `keep`, as loops.
fn prune_and_stitch(raw: &[(V2, V2)], keep: impl Fn(V2) -> bool) -> Vec<Vec<V2>> {
    let pieces: Vec<(V2, V2)> = split_all(raw)
        .into_iter()
        .filter(|(a, b)| keep(mul(add(*a, *b), 0.5)))
        .collect();
    stitch(&pieces)
}

fn max_step(state: &State, r: f64) -> f64 {
    2.0 * PI / state.mesh_params.segs_for(r).max(16) as f64
}

/// Loops (sketch-local) of a closed sketch shape.
fn shape_loops(state: &State, sid: &str) -> Option<Vec<Vec<V2>>> {
    if let Some(ml) = state.multi_loops.get(sid) {
        return Some(ml.iter().map(|l| l.iter().map(|p| v2(*p)).collect()).collect());
    }
    let l = resolve_shape_loop(state, sid, &Trsf::identity())?;
    (l.len() >= 3).then(|| vec![l.iter().map(|p| [p.x, p.y]).collect()])
}

/// Store a computed closed shape: one loop as a profile, several as
/// multi-loops (holes are told apart by nesting downstream).
fn store_loops(state: &mut State, id: &str, loops: Vec<Vec<V2>>) {
    if loops.len() == 1 {
        let mut pts: Vec<P2> = loops[0].iter().map(|v| p2(*v)).collect();
        pts.push(pts[0]);
        state.profiles.insert(
            id.to_string(),
            Profile {
                curves: vec![Curve2::Poly { pts, spans: Vec::new() }],
                explicit_points: None,
            },
        );
    } else {
        state.multi_loops.insert(
            id.to_string(),
            loops
                .into_iter()
                .map(|l| l.into_iter().map(p2).collect())
                .collect(),
        );
    }
}

/// `Offset2D`: replicad `Drawing.offset(distance)` — positive grows the
/// shape, negative shrinks it; convex corners are rounded.
pub fn op_offset2d(state: &mut State, id: &str, node: &DagNode) {
    let d = dep_id(&node.deps, "distance")
        .and_then(|k| state.numbers.get(&k).copied())
        .unwrap_or(0.0);
    let Some(mut loops) = dep_id(&node.deps, "shape").and_then(|s| shape_loops(state, &s)) else {
        state.error(format!("Offset2D#{id}: shape unresolved"));
        return;
    };
    if d == 0.0 {
        store_loops(state, id, loops);
        return;
    }
    // region on the left: outer loops CCW, holes CW
    let depth: Vec<usize> = (0..loops.len())
        .map(|i| {
            (0..loops.len())
                .filter(|&j| j != i && inside(loops[i][0], &loops[j]))
                .count()
        })
        .collect();
    for (l, dp) in loops.iter_mut().zip(&depth) {
        if (signed_area(l) > 0.0) != (dp % 2 == 0) {
            l.reverse();
        }
    }
    let step = max_step(state, d.abs());
    let raw: Vec<(V2, V2)> = loops
        .iter()
        .flat_map(|l| raw_offset(l, d, step))
        .collect();
    let src: Vec<(V2, V2)> = loops
        .iter()
        .flat_map(|l| (0..l.len()).map(move |i| (l[i], l[(i + 1) % l.len()])))
        .collect();
    let eps = 1e-7 * d.abs().max(1.0);
    let out = prune_and_stitch(&raw, |m| {
        let inn = loops.iter().filter(|l| inside(m, l)).count() % 2 == 1;
        inn == (d < 0.0) && src.iter().all(|(a, b)| seg_dist(m, *a, *b) >= d.abs() - eps)
    });
    if out.is_empty() {
        state.error(format!("Offset2D#{id}: nothing left after offsetting by {d}"));
        return;
    }
    store_loops(state, id, out);
}

/// `Trace`: a stroke `width` wide along a polyline with round joins and
/// caps — the union of a rectangle per segment and a disc at every point.
pub fn op_trace(state: &mut State, id: &str, node: &DagNode) {
    let pts: Vec<V2> = dep_ids(&node.deps, "path_points")
        .iter()
        .filter_map(|p| state.points2d.get(p).map(|q| v2(*q)))
        .collect();
    let w = dep_id(&node.deps, "width")
        .and_then(|k| state.numbers.get(&k).copied())
        .unwrap_or(0.0);
    if pts.len() < 2 || !(w > 0.0) {
        state.error(format!("Trace#{id}: needs 2 points and a positive width"));
        return;
    }
    let h = w / 2.0;
    // the polyline there and back is a closed loop; its offset is the outline
    let mut there_back = pts.clone();
    there_back.extend(pts[1..pts.len() - 1].iter().rev());
    let raw = raw_offset(&there_back, h, max_step(state, h));
    let src: Vec<(V2, V2)> = pts.windows(2).map(|w| (w[0], w[1])).collect();
    let eps = 1e-7 * h.max(1.0);
    let out = prune_and_stitch(&raw, |m| {
        src.iter().all(|(a, b)| seg_dist(m, *a, *b) >= h - eps)
    });
    if out.is_empty() {
        state.error(format!("Trace#{id}: no outline"));
        return;
    }
    store_loops(state, id, out);
}

// ===================================================================
// 3D paths
// ===================================================================

/// Gap between chained curve ends treated as a joint (curveOps CHAIN_JOINT_TOL).
const CHAIN_JOINT_TOL: f64 = 1e-3;

/// `CompositeCurve`: the curves chained end to end into one path, the first
/// in its own direction, the others flipped as needed (curveOps chainEdges).
pub fn op_composite_curve(state: &mut State, id: &str, node: &DagNode) {
    let curves: Vec<Vec<Pnt>> = dep_ids(&node.deps, "curves")
        .iter()
        .filter_map(|c| state.spline3ds.get(c).cloned())
        .filter(|c| c.len() >= 2)
        .collect();
    if curves.is_empty() {
        state.error(format!("CompositeCurve#{id}: no curves"));
        return;
    }
    let near = |a: Pnt, b: Pnt| (a - b).norm() <= CHAIN_JOINT_TOL;
    let mut chain: Vec<Pnt> = curves[0].clone();
    let mut left: Vec<Vec<Pnt>> = curves[1..].to_vec();
    loop {
        let mut grown = false;
        for at_end in [true, false] {
            let tip = if at_end { chain[chain.len() - 1] } else { chain[0] };
            let hit = left.iter().position(|c| {
                let (a, b) = (c[0], c[c.len() - 1]);
                near(a, tip) || near(b, tip)
            });
            if let Some(k) = hit {
                let mut c = left.remove(k);
                let (a, b) = (c[0], c[c.len() - 1]);
                if at_end {
                    if !near(a, tip) && near(b, tip) {
                        c.reverse();
                    }
                    chain.extend(c.into_iter().skip(1));
                } else {
                    if !near(b, tip) && near(a, tip) {
                        c.reverse();
                    }
                    c.pop();
                    c.extend(chain);
                    chain = c;
                }
                grown = true;
                break;
            }
        }
        if !grown || left.is_empty() {
            break;
        }
    }
    if !left.is_empty() {
        state.error(format!(
            "CompositeCurve#{id}: the curves don't chain into one path ({} left over)",
            left.len()
        ));
        return;
    }
    state.spline3ds.insert(id.to_string(), chain);
}

/// `ProjectedCurve`: a curve projected onto a plane, along the plane normal
/// or `direction` (curveOps planeProjector: p - ((p-o).n / (dir.n)) dir).
pub fn op_projected_curve(state: &mut State, id: &str, node: &DagNode) {
    let Some(local) = dep_id(&node.deps, "curve").and_then(|c| state.spline3ds.get(&c).cloned())
    else {
        state.error(format!("ProjectedCurve#{id}: curve unresolved"));
        return;
    };
    let Some(plane) = dep_id(&node.deps, "plane").and_then(|p| state.planes.get(&p).copied())
    else {
        state.error(format!("ProjectedCurve#{id}: plane unresolved"));
        return;
    };
    let part = part_trsf(state, id);
    let o = plane.apply_point(Pnt::origin());
    let n = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized();
    let dir = dep_id(&node.deps, "direction")
        .and_then(|d| state.points3d.get(&d).copied())
        .map(|d| part.apply_vector(d))
        .unwrap_or(n);
    let dn = dir.dot(n);
    if dn.abs() < 1e-9 {
        state.error(format!(
            "ProjectedCurve#{id}: the projection direction lies in the plane"
        ));
        return;
    }
    let inv = crate::instance::inverse(&part);
    let mut out: Vec<Pnt> = Vec::new();
    for p in &local {
        let w = part.apply_point(*p);
        let k = (w - o).dot(n) / dn;
        let q = inv.apply_point(w - dir * k);
        if out.last().is_none_or(|l| (q - *l).norm() > 1e-9) {
            out.push(q);
        }
    }
    let length: f64 = out.windows(2).map(|w| (w[1] - w[0]).norm()).sum();
    if out.len() < 2 || length < 1e-6 {
        state.error(format!(
            "ProjectedCurve#{id}: the curve projects to a point (seen end-on)"
        ));
        return;
    }
    state.spline3ds.insert(id.to_string(), out);
}

// ===================================================================
// Project
// ===================================================================

/// `Project`: the footprint of a solid on a world plane (XY / YZ / XZ of the
/// part) through the origin, as one flat sheet — the region the solid covers
/// seen along the plane normal.
pub fn op_project(state: &mut State, id: &str, node: &DagNode) {
    let name = string(state, node, "target_plane_name")
        .unwrap_or_else(|| "XY".into())
        .to_ascii_uppercase();
    let (nl, ul, vl) = match name.as_str() {
        "XY" => ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        "YZ" => ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        "XZ" => ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        _ => {
            state.error(format!(
                "Project#{id}: unknown target_plane_name \"{name}\". Supported: XY, YZ, XZ."
            ));
            return;
        }
    };
    let Some(mesh) = dep_id(&node.deps, "shape")
        .and_then(|s| state.operations.get(&s))
        .map(|op| match &op.shape {
            OpShape::Sheet(m) => m.clone(),
            _ => op.solid.mesh().clone(),
        })
    else {
        state.error(format!("Project#{id}: shape unresolved"));
        return;
    };
    let frame = part_trsf(state, id);
    let v3 = |a: [f64; 3]| Pnt::new(a[0], a[1], a[2]);
    let n = frame.apply_vector(v3(nl)).normalized();
    let u = frame.apply_vector(v3(ul)).normalized();
    let v = frame.apply_vector(v3(vl)).normalized();
    let o = frame.apply_point(Pnt::origin());
    let flat = |p: Pnt| [(p - o).dot(u), (p - o).dot(v)];

    // faces seen from +n (each line of sight into the solid enters through
    // one), projected: CCW in (u, v)
    let mut tris: Vec<[V2; 3]> = Vec::new();
    for t in &mesh.tris {
        let (a, b, c) = (mesh.verts[t[0]], mesh.verts[t[1]], mesh.verts[t[2]]);
        let fa = (b - a).cross(c - a);
        let area = fa.norm();
        if area < 1e-14 || fa.dot(n) / area < 1e-6 {
            continue;
        }
        tris.push([flat(a), flat(b), flat(c)]);
    }
    if tris.is_empty() {
        state.error(format!("Project#{id}: the shape has no face visible from this plane"));
        return;
    }
    // weld in 2D; edges without an opposite twin bound the covered region
    let scale = tris
        .iter()
        .flatten()
        .flat_map(|p| [p[0].abs(), p[1].abs()])
        .fold(1.0f64, f64::max);
    let q = 1e-9 * scale;
    let mut ids: HashMap<(i64, i64), usize> = HashMap::new();
    let mut verts: Vec<V2> = Vec::new();
    let mut vid = |p: V2| {
        let k = ((p[0] / q).round() as i64, (p[1] / q).round() as i64);
        *ids.entry(k).or_insert_with(|| {
            verts.push(p);
            verts.len() - 1
        })
    };
    let mut edges: HashMap<(usize, usize), i32> = HashMap::new();
    for t in &tris {
        let k = [vid(t[0]), vid(t[1]), vid(t[2])];
        for e in 0..3 {
            let (a, b) = (k[e], k[(e + 1) % 3]);
            if a == b {
                continue;
            }
            match edges.get_mut(&(b, a)) {
                Some(c) if *c > 0 => *c -= 1,
                _ => *edges.entry((a, b)).or_insert(0) += 1,
            }
        }
    }
    let raw: Vec<(V2, V2)> = edges
        .iter()
        .filter(|(_, &c)| c > 0)
        .map(|(&(a, b), _)| (verts[a], verts[b]))
        .collect();
    let bbs: Vec<[f64; 4]> = tris
        .iter()
        .map(|t| {
            [
                t[0][0].min(t[1][0]).min(t[2][0]),
                t[0][1].min(t[1][1]).min(t[2][1]),
                t[0][0].max(t[1][0]).max(t[2][0]),
                t[0][1].max(t[1][1]).max(t[2][1]),
            ]
        })
        .collect();
    let covered = |p: V2| {
        tris.iter().zip(&bbs).any(|(t, b)| {
            p[0] >= b[0]
                && p[0] <= b[2]
                && p[1] >= b[1]
                && p[1] <= b[3]
                && (0..3).all(|k| cross(sub(t[(k + 1) % 3], t[k]), sub(p, t[k])) >= 0.0)
        })
    };
    let delta = 1e-6 * scale;
    let pieces: Vec<(V2, V2)> = split_all(&raw)
        .into_iter()
        .filter_map(|(a, b)| {
            let m = mul(add(a, b), 0.5);
            let t = sub(b, a);
            let l = mul([-t[1], t[0]], delta / len(t));
            match (covered(add(m, l)), covered(sub(m, l))) {
                (true, false) => Some((a, b)),
                (false, true) => Some((b, a)),
                _ => None,
            }
        })
        .collect();
    let loops = stitch(&pieces);
    if loops.is_empty() {
        state.error(format!("Project#{id}: no footprint"));
        return;
    }
    // outer loops (even nesting depth) with the loops directly inside them
    let depth: Vec<usize> = (0..loops.len())
        .map(|i| {
            (0..loops.len())
                .filter(|&j| j != i && inside(loops[i][0], &loops[j]))
                .count()
        })
        .collect();
    let mut sheet = TriMesh::new();
    let lift = |p: V2| o + u * p[0] + v * p[1];
    for i in (0..loops.len()).filter(|&i| depth[i] % 2 == 0) {
        let mut flat: Vec<[f64; 2]> = loops[i].clone();
        let mut starts = Vec::new();
        for j in (0..loops.len())
            .filter(|&j| depth[j] == depth[i] + 1 && inside(loops[j][0], &loops[i]))
        {
            starts.push(flat.len());
            flat.extend(loops[j].iter().copied());
        }
        for t in ironstream::earcut::earcut(&flat, &starts) {
            let (a, b, c) = (flat[t[0]], flat[t[1]], flat[t[2]]);
            if cross(sub(b, a), sub(c, a)) >= 0.0 {
                sheet.push_triangle(lift(a), lift(b), lift(c));
            } else {
                sheet.push_triangle(lift(a), lift(c), lift(b));
            }
        }
    }
    if sheet.tris.is_empty() {
        state.error(format!("Project#{id}: empty footprint"));
        return;
    }
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: Solid::from_mesh(sheet.clone()),
            cut: false,
            shape: OpShape::Sheet(sheet),
        },
    );
}
