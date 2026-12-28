//! Geometry helpers shared by the node handlers: profile/loop resolution,
//! quaternion frames, arc discretization and sketch-local lookups.

use crate::dag::{dep_id, dep_ids, DagNode};
use crate::state::{Curve2, Span, State, P2};
use ironstream::prelude::*;
use std::f64::consts::PI;

/// Collect the ordered sketch curves (lines/arcs) that make up a closed shape.
pub fn gather_profile_curves(state: &State, node: &DagNode) -> Vec<Curve2> {
    let mut ids: Vec<String> = Vec::new();
    for key in ["primitives", "lines", "elements", "curves", "edges"] {
        let got = dep_ids(&node.deps, key);
        if !got.is_empty() {
            ids = got;
            break;
        }
    }
    ids.iter()
        .filter_map(|i| state.curves.get(i).cloned())
        .collect()
}

/// Explicit point-id loop for shapes given as a raw point list.
pub fn explicit_point_loop(node: &DagNode) -> Option<Vec<String>> {
    let pts = dep_ids(&node.deps, "points");
    if pts.is_empty() {
        None
    } else {
        Some(pts)
    }
}

/// Build a `gp::Trsf` for a Frame node from its `position` + `quaternion`
/// params. Quaternion order is `[w, x, y, z]` (foundation convention).
pub fn frame_local_trsf(node: &DagNode) -> Trsf {
    let pos = node
        .params
        .get("position")
        .and_then(|v| v.as_array())
        .map(|a| {
            [
                a.first().and_then(|x| x.as_f64()).unwrap_or(0.0),
                a.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0),
                a.get(2).and_then(|x| x.as_f64()).unwrap_or(0.0),
            ]
        })
        .unwrap_or([0.0, 0.0, 0.0]);
    let q = node
        .params
        .get("quaternion")
        .and_then(|v| v.as_array())
        .map(|a| {
            [
                a.first().and_then(|x| x.as_f64()).unwrap_or(1.0),
                a.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0),
                a.get(2).and_then(|x| x.as_f64()).unwrap_or(0.0),
                a.get(3).and_then(|x| x.as_f64()).unwrap_or(0.0),
            ]
        })
        .unwrap_or([1.0, 0.0, 0.0, 0.0]);
    quat_trsf(q, pos)
}

/// Rotation matrix (from `[w,x,y,z]`) + translation -> `Trsf`.
fn quat_trsf(q: [f64; 4], t: [f64; 3]) -> Trsf {
    let (w, x, y, z) = (q[0], q[1], q[2], q[3]);
    let n = (w * w + x * x + y * y + z * z).sqrt();
    let (w, x, y, z) = if n > 1e-12 {
        (w / n, x / n, y / n, z / n)
    } else {
        (1.0, 0.0, 0.0, 0.0)
    };
    let m = [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ];
    Trsf { m, t }
}

/// The sketch origin of an operation, in sketch-local 2D coordinates.
pub fn sketch_origin_local(state: &State, node: &DagNode) -> P2 {
    dep_id(&node.deps, "sketch")
        .and_then(|s| state.sketches.get(&s))
        .and_then(|si| si.origin_id.as_ref())
        .and_then(|o| state.points2d.get(o).copied())
        .unwrap_or(P2 { x: 0.0, y: 0.0 })
}

/// First resolvable number among a set of candidate dependency keys.
pub fn first_num(state: &State, node: &DagNode, keys: &[&str]) -> Option<f64> {
    for k in keys {
        if let Some(v) = state.resolve_num(&dep_id(&node.deps, k)) {
            return Some(v);
        }
    }
    None
}

/// Arc bulge (signed perpendicular offset of the arc midpoint from the chord),
/// in sketch-local units. Derived from a through/mid point if the node has one;
/// otherwise 0 (the arc degrades to a chord).
///
/// The through point is anywhere ON the arc, not necessarily above the chord
/// midpoint — so the sagitta comes from the circumcircle of (p1, through, p2):
/// the circle crosses the chord's perpendicular bisector at `h ± r` (with `h`
/// the center's signed offset along the chord normal); the arc midpoint is the
/// crossing on the through point's side.
pub fn arc_bulge(state: &State, node: &DagNode, p1: &str, p2: &str, mid_keys: &[&str]) -> f64 {
    let mid_id = mid_keys.iter().find_map(|key| dep_id(&node.deps, key));
    let (a, b) = match (state.points2d.get(p1), state.points2d.get(p2)) {
        (Some(a), Some(b)) => (*a, *b),
        _ => return 0.0,
    };
    let mid = match mid_id.and_then(|m| state.points2d.get(&m).copied()) {
        Some(m) => m,
        None => return 0.0,
    };
    let chord_mid = P2 {
        x: (a.x + b.x) * 0.5,
        y: (a.y + b.y) * 0.5,
    };
    let dir = P2 {
        x: b.x - a.x,
        y: b.y - a.y,
    };
    let len = (dir.x * dir.x + dir.y * dir.y).sqrt();
    if len < 1e-9 {
        return 0.0;
    }
    // Perpendicular unit (rotate chord dir +90°).
    let perp = P2 {
        x: -dir.y / len,
        y: dir.x / len,
    };
    // Circumcenter of (a, mid, b); collinear degrades to a chord.
    let d = 2.0 * (a.x * (mid.y - b.y) + mid.x * (b.y - a.y) + b.x * (a.y - mid.y));
    if d.abs() < 1e-12 {
        return 0.0;
    }
    let a2 = a.x * a.x + a.y * a.y;
    let m2 = mid.x * mid.x + mid.y * mid.y;
    let b2 = b.x * b.x + b.y * b.y;
    let cx = (a2 * (mid.y - b.y) + m2 * (b.y - a.y) + b2 * (a.y - mid.y)) / d;
    let cy = (a2 * (b.x - mid.x) + m2 * (a.x - b.x) + b2 * (mid.x - a.x)) / d;
    let r = ((a.x - cx).powi(2) + (a.y - cy).powi(2)).sqrt();
    let h = (cx - chord_mid.x) * perp.x + (cy - chord_mid.y) * perp.y;
    let side = (mid.x - chord_mid.x) * perp.x + (mid.y - chord_mid.y) * perp.y;
    if side >= 0.0 {
        h + r
    } else {
        h - r
    }
}

/// Resolve a closed shape (Polygon/CustomClosedShape/Circle) into a world-space
/// loop of points, using the sketch `plane` transform.
pub fn resolve_shape_loop(state: &State, shape_id: &str, plane: &Trsf) -> Option<Vec<Pnt>> {
    if let Some(profile) = state.profiles.get(shape_id) {
        let local = profile_local_loop(state, profile);
        if local.len() >= 3 {
            return Some(
                local
                    .iter()
                    .map(|p| plane.apply_point(Pnt::new(p.x, p.y, 0.0)))
                    .collect(),
            );
        }
        return None;
    }
    if let Some((center_id, radius_id)) = state.circles.get(shape_id) {
        let c = center_id
            .as_ref()
            .and_then(|c| state.points2d.get(c).copied())
            .unwrap_or(P2 { x: 0.0, y: 0.0 });
        let r = radius_id
            .as_ref()
            .and_then(|r| state.numbers.get(r).copied())
            .unwrap_or(0.0);
        if r <= 0.0 {
            return None;
        }
        let n = state.mesh_params.segs_for(r);
        let loop_pts = (0..n)
            .map(|i| {
                let a = 2.0 * PI * i as f64 / n as f64;
                plane.apply_point(Pnt::new(c.x + r * a.cos(), c.y + r * a.sin(), 0.0))
            })
            .collect();
        return Some(loop_pts);
    }
    if let Some((center_id, a_id, b_id)) = state.ellipses.get(shape_id) {
        let cx = center_id
            .as_ref()
            .and_then(|c| state.points2d.get(c))
            .map(|p| p.x)
            .unwrap_or(0.0);
        let cy = center_id
            .as_ref()
            .and_then(|c| state.points2d.get(c))
            .map(|p| p.y)
            .unwrap_or(0.0);
        let a = a_id
            .as_ref()
            .and_then(|a| state.numbers.get(a).copied())
            .unwrap_or(1.0);
        let b = b_id
            .as_ref()
            .and_then(|b| state.numbers.get(b).copied())
            .unwrap_or(1.0);
        if a <= 0.0 || b <= 0.0 {
            return None;
        }
        let n = state.mesh_params.segs_for(a.max(b));
        let loop_pts = (0..n)
            .map(|i| {
                let ang = 2.0 * PI * i as f64 / n as f64;
                plane.apply_point(Pnt::new(cx + a * ang.cos(), cy + b * ang.sin(), 0.0))
            })
            .collect();
        return Some(loop_pts);
    }
    None
}

/// The curve each edge of [`resolve_shape_loop`]'s loop samples (the edge from
/// point i): a face per curve is what an extrusion, revolve or sweep makes.
pub fn shape_loop_curves(state: &State, shape_id: &str) -> Option<Vec<LoopCurve>> {
    let Some(profile) = state.profiles.get(shape_id) else {
        let n = |r: f64| state.mesh_params.segs_for(r);
        let num = |id: &Option<String>| id.as_ref().and_then(|i| state.numbers.get(i).copied());
        if let Some((_, r)) = state.circles.get(shape_id) {
            return Some(vec![LoopCurve { id: 0, kind: CurveKind::Arc }; n(num(r)?)]);
        }
        let (_, a, b) = state.ellipses.get(shape_id)?;
        let r = num(a).unwrap_or(1.0).max(num(b).unwrap_or(1.0));
        return Some(vec![LoopCurve { id: 0, kind: CurveKind::Free }; n(r)]);
    };
    let mut out = Vec::new();
    if let Some(ids) = &profile.explicit_points {
        let known = ids.iter().filter(|i| state.points2d.contains_key(*i));
        out.extend(known.enumerate().map(|(k, _)| LoopCurve { id: k as u32, kind: CurveKind::Line }));
        return Some(out);
    }
    for (k, c) in profile.curves.iter().enumerate() {
        // `profile_local_loop` leaves each curve's end to the next one
        let n = curve_points(state, c).len().saturating_sub(1);
        let kind = match c {
            Curve2::Poly { .. } => CurveKind::Free,
            Curve2::Arc { .. } if n > 1 => CurveKind::Arc,
            _ => CurveKind::Line,
        };
        out.extend(std::iter::repeat(LoopCurve { id: k as u32, kind }).take(n));
    }
    Some(out)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CurveKind {
    Line,
    Arc,
    /// A spline, a Bezier curve, an ellipse.
    Free,
}

/// Which curve of a closed shape an edge of its sampled loop belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoopCurve {
    pub id: u32,
    pub kind: CurveKind,
}

/// Build the sketch-local 2D loop for a profile (lines + discretized arcs).
fn profile_local_loop(state: &State, profile: &crate::state::Profile) -> Vec<P2> {
    if let Some(ids) = &profile.explicit_points {
        return ids
            .iter()
            .filter_map(|i| state.points2d.get(i).copied())
            .collect();
    }
    let mut out: Vec<P2> = Vec::new();
    for c in &profile.curves {
        match c {
            Curve2::Line { p1, .. } => {
                if let Some(p) = state.points2d.get(p1) {
                    out.push(*p);
                }
            }
            Curve2::Arc { p1, p2, bulge } => {
                if let (Some(a), Some(b)) = (state.points2d.get(p1), state.points2d.get(p2)) {
                    out.push(*a);
                    if bulge.abs() > 1e-9 {
                        out.extend(discretize_arc(*a, *b, *bulge, &state.mesh_params));
                    }
                }
            }
            Curve2::Poly { pts, .. } => {
                if pts.len() >= 2 {
                    out.extend_from_slice(&pts[..pts.len() - 1]);
                }
            }
        }
    }
    out
}

/// The points of one curve, start to end.
pub fn curve_points(state: &State, c: &Curve2) -> Vec<P2> {
    match c {
        Curve2::Line { p1, p2 } => [p1, p2]
            .iter()
            .filter_map(|p| state.points2d.get(*p).copied())
            .collect(),
        Curve2::Arc { p1, p2, bulge } => match (state.points2d.get(p1), state.points2d.get(p2)) {
            (Some(a), Some(b)) => {
                let mut v = vec![*a];
                if bulge.abs() > 1e-9 {
                    v.extend(discretize_arc(*a, *b, *bulge, &state.mesh_params));
                }
                v.push(*b);
                v
            }
            _ => Vec::new(),
        },
        Curve2::Poly { pts, .. } => pts.clone(),
    }
}

/// An open shape as a world polyline.
pub struct OpenCurve {
    pub pts: Vec<Pnt>,
    /// Where one curve of the shape ends and the next starts (indices into
    /// `pts`, both ends of the polyline excluded).
    pub joints: Vec<usize>,
}

/// An open shape (CustomOpenShape, a single curve) as a world polyline, its
/// curves chained end to end (each flipped to continue the last).
pub fn resolve_open_curve(state: &State, shape_id: &str, plane: &Trsf) -> Option<Vec<Pnt>> {
    resolve_open_edges(state, shape_id, plane).map(|c| c.pts)
}

/// [`resolve_open_curve`], keeping where its curves meet.
pub fn resolve_open_edges(state: &State, shape_id: &str, plane: &Trsf) -> Option<OpenCurve> {
    let curves: Vec<Curve2> = match state.profiles.get(shape_id) {
        Some(p) => p.curves.clone(),
        None => vec![state.curves.get(shape_id)?.clone()],
    };
    let close = |a: P2, b: P2| (a.x - b.x).hypot(a.y - b.y) < 1e-7;
    let mut out: Vec<P2> = Vec::new();
    let mut joints = Vec::new();
    for c in &curves {
        let mut pts = curve_points(state, c);
        if pts.is_empty() {
            continue;
        }
        if let Some(&last) = out.last() {
            let (f, l) = (pts[0], pts[pts.len() - 1]);
            if !close(f, last) && close(l, last) {
                pts.reverse();
            }
            if close(pts[0], last) {
                pts.remove(0);
            }
            if !pts.is_empty() {
                joints.push(out.len() - 1);
            }
        }
        out.extend(pts);
    }
    joints.dedup();
    joints.retain(|&j| j > 0 && j + 1 < out.len());
    (out.len() >= 2).then(|| OpenCurve {
        pts: out
            .iter()
            .map(|p| plane.apply_point(Pnt::new(p.x, p.y, 0.0)))
            .collect(),
        joints,
    })
}

/// Sample Foundation's `Spline`: the C2 cubic through `pts`, parametrised by
/// chord length, with zero curvature at both ends, whatever edge comes before
/// or after it (the same curve in every kernel). `per_span` steps a span.
pub fn interpolate_spline(pts: &[P2], per_span: usize) -> Vec<P2> {
    interpolate_spline_with(pts, |_| per_span).0
}

/// Most samples a spline span ever gets (the old fixed count).
pub const SPLINE_MAX_PER_SPAN: usize = 16;

/// `interpolate_spline`, sampled at the mesh's angular step: a span gets as
/// many segments as a circle of its radius of curvature would get for the
/// angle the span turns through (`MeshParams::segs_for`, the rule arcs use),
/// at least one and at most `SPLINE_MAX_PER_SPAN`. Flat spans get one
/// segment instead of sixteen: the 47-point airfoil of a Mini 6.50 rudder
/// went from ~1,500 edges to a few hundred, and the union of its extrusions
/// from seconds to milliseconds (cadbuildr/monorepo#1884).
///
/// The angle alone lets a long shallow span stray from its curve by more than
/// a thin wall is thick, and by a different amount on each side of it: no
/// segment is further off than `SPLINE_CHORD_OFF` of the curve's extent.
/// Returns the points and the spans they were sampled from.
pub fn interpolate_spline_adaptive(pts: &[P2], mp: &MeshParams) -> (Vec<P2>, Vec<Span>) {
    let extent = |f: fn(&P2) -> f64| {
        let (lo, hi) = pts.iter().map(f).fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), x| {
            (l.min(x), h.max(x))
        });
        hi - lo
    };
    let off = SPLINE_CHORD_OFF * extent(|p| p.x).hypot(extent(|p| p.y));
    interpolate_spline_with(pts, |span| {
        let [c0, c1, c2, c3] = span;
        let bend = |a: P2, b: P2, c: P2| (a.x - 2.0 * b.x + c.x).hypot(a.y - 2.0 * b.y + c.y);
        // a cubic cut into n even steps strays at most 6 * bend / 8n^2
        let chord = (0.75 * bend(c0, c1, c2).max(bend(c1, c2, c3)) / off).sqrt();
        let chord = if chord.is_finite() { (chord - 1e-6).ceil() as usize } else { 1 };
        spline_span_steps(span, mp).max(chord.min(SPLINE_MAX_PER_SPAN))
    })
}

/// How far a sampled spline may run off its curve, of the curve's extent.
const SPLINE_CHORD_OFF: f64 = 5e-4;

/// Segments for one cubic span `[c0, c1, c2, c3]` (Bezier control points):
/// the angle its tangent turns through, cut at the angular step a circle of
/// the span's radius of curvature gets (`MeshParams::segs_for`), at least one
/// and at most `SPLINE_MAX_PER_SPAN`.
pub fn spline_span_steps([c0, c1, c2, c3]: [P2; 4], mp: &MeshParams) -> usize {
    const PROBES: usize = 8;
    let tangent = |t: f64| {
        let u = 1.0 - t;
        let (a, b, c) = (3.0 * u * u, 6.0 * u * t, 3.0 * t * t);
        P2 {
            x: a * (c1.x - c0.x) + b * (c2.x - c1.x) + c * (c3.x - c2.x),
            y: a * (c1.y - c0.y) + b * (c2.y - c1.y) + c * (c3.y - c2.y),
        }
    };
    let mut turn = 0.0;
    let mut len = 0.0;
    let mut prev_t = tangent(0.0);
    let mut prev_p = c0;
    for k in 1..=PROBES {
        let t = k as f64 / PROBES as f64;
        let tg = tangent(t);
        if prev_t.x.hypot(prev_t.y) > 1e-12 && tg.x.hypot(tg.y) > 1e-12 {
            let cross = prev_t.x * tg.y - prev_t.y * tg.x;
            let dot = prev_t.x * tg.x + prev_t.y * tg.y;
            turn += cross.atan2(dot).abs();
        }
        prev_t = tg;
        let p = bezier2(c0, c1, c2, c3, t);
        len += (p.x - prev_p.x).hypot(p.y - prev_p.y);
        prev_p = p;
    }
    if turn < 1e-9 || len < 1e-12 {
        return 1;
    }
    let per_circle = mp.segs_for(len / turn) as f64;
    ((turn / (2.0 * PI / per_circle) - 1e-9).ceil() as usize).clamp(1, SPLINE_MAX_PER_SPAN)
}

/// The cubic Bezier `c0..c3` at `t`.
pub fn bezier2(c0: P2, c1: P2, c2: P2, c3: P2, t: f64) -> P2 {
    let u = 1.0 - t;
    let (w0, w1, w2, w3) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    P2 {
        x: w0 * c0.x + w1 * c1.x + w2 * c2.x + w3 * c3.x,
        y: w0 * c0.y + w1 * c1.y + w2 * c2.y + w3 * c3.y,
    }
}

/// The natural C2 cubic through `pts`, each span (as a cubic Bezier `[c0, c1,
/// c2, c3]`) cut into `steps(span)` segments.
fn interpolate_spline_with(
    pts: &[P2],
    steps: impl Fn([P2; 4]) -> usize,
) -> (Vec<P2>, Vec<Span>) {
    let mut p: Vec<P2> = Vec::new();
    for q in pts {
        if p.last()
            .is_none_or(|l: &P2| (q.x - l.x).hypot(q.y - l.y) > 1e-9)
        {
            p.push(*q);
        }
    }
    let n = p.len().saturating_sub(1);
    if n < 1 {
        return (p, Vec::new());
    }
    let h: Vec<f64> = (0..n)
        .map(|i| (p[i + 1].x - p[i].x).hypot(p[i + 1].y - p[i].y))
        .collect();
    let d = |i: usize| ((p[i + 1].x - p[i].x) / h[i], (p[i + 1].y - p[i].y) / h[i]);
    let (mut a, mut b, mut c) = (vec![0.0; n + 1], vec![2.0; n + 1], vec![0.0; n + 1]);
    let mut r = vec![(0.0, 0.0); n + 1];
    c[0] = 1.0;
    r[0] = (3.0 * d(0).0, 3.0 * d(0).1);
    for i in 1..n {
        a[i] = h[i];
        b[i] = 2.0 * (h[i - 1] + h[i]);
        c[i] = h[i - 1];
        let (d0, d1) = (d(i - 1), d(i));
        r[i] = (
            3.0 * (d0.0 * h[i] + d1.0 * h[i - 1]),
            3.0 * (d0.1 * h[i] + d1.1 * h[i - 1]),
        );
    }
    a[n] = 1.0;
    r[n] = (3.0 * d(n - 1).0, 3.0 * d(n - 1).1);
    for i in 1..=n {
        let k = a[i] / b[i - 1];
        b[i] -= k * c[i - 1];
        r[i] = (r[i].0 - k * r[i - 1].0, r[i].1 - k * r[i - 1].1);
    }
    let mut m = vec![(0.0, 0.0); n + 1];
    m[n] = (r[n].0 / b[n], r[n].1 / b[n]);
    for i in (0..n).rev() {
        m[i] = (
            (r[i].0 - m[i + 1].0 * c[i]) / b[i],
            (r[i].1 - m[i + 1].1 * c[i]) / b[i],
        );
    }
    let mut out = vec![p[0]];
    let mut spans = Vec::with_capacity(n);
    for i in 0..n {
        let s = h[i] / 3.0;
        let c0 = p[i];
        let c1 = P2 {
            x: p[i].x + m[i].0 * s,
            y: p[i].y + m[i].1 * s,
        };
        let c2 = P2 {
            x: p[i + 1].x - m[i + 1].0 * s,
            y: p[i + 1].y - m[i + 1].1 * s,
        };
        let c3 = p[i + 1];
        let per_span = steps([c0, c1, c2, c3]).max(1);
        spans.push(Span {
            ctrl: [c0, c1, c2, c3],
            steps: per_span,
        });
        for k in 1..=per_span {
            out.push(bezier2(c0, c1, c2, c3, k as f64 / per_span as f64));
        }
    }
    (out, spans)
}

/// Discretize an arc from `a` to `b` whose midpoint is offset perpendicular to
/// the chord by `bulge`. Returns the interior points (endpoints excluded).
pub fn discretize_arc(a: P2, b: P2, bulge: f64, mp: &MeshParams) -> Vec<P2> {
    let chord_mid = P2 {
        x: (a.x + b.x) * 0.5,
        y: (a.y + b.y) * 0.5,
    };
    let dir = P2 {
        x: b.x - a.x,
        y: b.y - a.y,
    };
    let chord_len = (dir.x * dir.x + dir.y * dir.y).sqrt();
    if chord_len < 1e-9 {
        return Vec::new();
    }
    let perp = P2 {
        x: -dir.y / chord_len,
        y: dir.x / chord_len,
    };
    let apex = P2 {
        x: chord_mid.x + perp.x * bulge,
        y: chord_mid.y + perp.y * bulge,
    };
    // Circle through a, apex, b.
    let (cx, cy, r) = match circle_through(a, apex, b) {
        Some(c) => c,
        None => return Vec::new(),
    };
    let ang = |p: P2| (p.y - cy).atan2(p.x - cx);
    let a0 = ang(a);
    let a1 = ang(b);
    let amid = ang(apex);
    // Sweep from a to b in the direction that passes through the apex. A major
    // arc legitimately sweeps more than PI — never fold the sweep back into
    // (-PI, PI], that replaces it with its minor complement.
    let ccw = |from: f64, to: f64| {
        let mut d = to - from;
        while d < 0.0 {
            d += 2.0 * PI;
        }
        d
    };
    let sweep_ccw = ccw(a0, a1);
    let sweep = if ccw(a0, amid) <= sweep_ccw {
        sweep_ccw
    } else {
        sweep_ccw - 2.0 * PI
    };
    let start = a0;
    // The full-circle segment count for this radius (OCCT's angular step,
    // fewer on tiny arcs), applied in proportion to the sweep.
    let per_circle = mp.segs_for(r) as f64;
    let steps = ((sweep.abs() / (2.0 * PI / per_circle) - 1e-9).ceil() as usize).max(2);
    (1..steps)
        .map(|i| {
            let t = start + sweep * i as f64 / steps as f64;
            P2 {
                x: cx + r * t.cos(),
                y: cy + r * t.sin(),
            }
        })
        .collect()
}

fn circle_through(a: P2, b: P2, c: P2) -> Option<(f64, f64, f64)> {
    let d = 2.0 * (a.x * (b.y - c.y) + b.x * (c.y - a.y) + c.x * (a.y - b.y));
    if d.abs() < 1e-12 {
        return None;
    }
    let a2 = a.x * a.x + a.y * a.y;
    let b2 = b.x * b.x + b.y * b.y;
    let c2 = c.x * c.x + c.y * c.y;
    let ux = (a2 * (b.y - c.y) + b2 * (c.y - a.y) + c2 * (a.y - b.y)) / d;
    let uy = (a2 * (c.x - b.x) + b2 * (a.x - c.x) + c2 * (b.x - a.x)) / d;
    let r = ((a.x - ux).powi(2) + (a.y - uy).powi(2)).sqrt();
    Some((ux, uy, r))
}

/// Clip a closed profile loop so it only contains the half-space on one side
/// of the revolution axis. This converts a full closed profile (e.g. an ellipse)
/// into an open arc suitable for `make_revol`.
///
/// For each world-space point we compute the signed radial distance from the
/// axis: we project the point onto a consistent reference half-plane defined by
/// the axis and a chosen perpendicular. Points on the negative side are clipped
/// and intersection points are inserted where the profile crosses the axis.
pub fn clip_profile_to_axis(pts: &[Pnt], axis: &Ax1) -> Vec<Pnt> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let dir = axis.direction.normalized();

    // Build a perpendicular reference direction (the "0°" radial direction).
    // We use the global Y-axis unless it is nearly parallel to the axis.
    let ref_perp = {
        let aux = if dir.y.abs() < 0.9 {
            Pnt::new(0.0, 1.0, 0.0)
        } else {
            Pnt::new(0.0, 0.0, 1.0)
        };
        let v = aux - dir * aux.dot(dir);
        if v.norm() > 1e-9 {
            v.normalized()
        } else {
            aux
        }
    };

    // Signed distance = component of the radial vector along ref_perp.
    // Positive means the point is on the "ref_perp" side of the axis.
    let signed_dist = |p: Pnt| -> f64 {
        let rel = p - axis.location;
        let along = dir * rel.dot(dir);
        let radial = rel - along;
        radial.dot(ref_perp)
    };

    let dists: Vec<f64> = pts.iter().map(|p| signed_dist(*p)).collect();
    let max_d = dists.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let min_d = dists.iter().cloned().fold(f64::INFINITY, f64::min);

    // If all points are already on one side (profile is naturally an open half),
    // just return it unchanged.
    if min_d >= -1e-6 || max_d <= 1e-6 {
        return pts.to_vec();
    }

    // Mixed: clip to the positive half.
    let n = pts.len();
    let mut out: Vec<Pnt> = Vec::new();
    for i in 0..n {
        let j = (i + 1) % n;
        let di = dists[i];
        let dj = dists[j];
        let pi = pts[i];
        let pj = pts[j];
        if di >= -1e-9 {
            out.push(pi);
        }
        // Insert intersection point where the edge crosses the axis plane.
        if (di < -1e-9 && dj > 1e-9) || (di > 1e-9 && dj < -1e-9) {
            let t = di / (di - dj);
            let ip = Pnt::new(
                pi.x + t * (pj.x - pi.x),
                pi.y + t * (pj.y - pi.y),
                pi.z + t * (pj.z - pi.z),
            );
            out.push(ip);
        }
    }
    if out.len() < 3 {
        return pts.to_vec();
    }
    out
}

/// `interpolate_spline` in 3D: a C2 cubic through `pts` (chord-length
/// parameters, not-a-knot ends from 4 points), `per_span` samples per span.
pub fn interpolate_spline3(pts: &[Pnt], per_span: usize) -> Vec<Pnt> {
    let mut p: Vec<Pnt> = Vec::new();
    for q in pts {
        if p.last().is_none_or(|l: &Pnt| (*q - *l).norm() > 1e-9) {
            p.push(*q);
        }
    }
    let n = p.len().saturating_sub(1);
    if n < 1 {
        return p;
    }
    let h: Vec<f64> = (0..n).map(|i| (p[i + 1] - p[i]).norm()).collect();
    let d = |i: usize| (p[i + 1] - p[i]) * (1.0 / h[i]);
    let z = Pnt::new(0.0, 0.0, 0.0);
    let (mut a, mut b, mut c) = (vec![0.0; n + 1], vec![2.0; n + 1], vec![0.0; n + 1]);
    let mut r = vec![z; n + 1];
    c[0] = 1.0;
    r[0] = d(0) * 3.0;
    for i in 1..n {
        a[i] = h[i];
        b[i] = 2.0 * (h[i - 1] + h[i]);
        c[i] = h[i - 1];
        r[i] = (d(i - 1) * h[i] + d(i) * h[i - 1]) * 3.0;
    }
    a[n] = 1.0;
    r[n] = d(n - 1) * 3.0;
    if n >= 3 {
        let (h0, h1) = (h[0], h[1]);
        b[0] = h1;
        c[0] = h0 + h1;
        r[0] = (d(0) * ((h0 + 2.0 * (h0 + h1)) * h1) + d(1) * (h0 * h0)) * (1.0 / (h0 + h1));
        let (g0, g1) = (h[n - 2], h[n - 1]);
        a[n] = g0 + g1;
        b[n] = g0;
        r[n] =
            (d(n - 2) * (g1 * g1) + d(n - 1) * ((2.0 * (g0 + g1) + g1) * g0)) * (1.0 / (g0 + g1));
    }
    for i in 1..=n {
        let k = a[i] / b[i - 1];
        b[i] -= k * c[i - 1];
        r[i] = r[i] - r[i - 1] * k;
    }
    let mut m = vec![z; n + 1];
    m[n] = r[n] * (1.0 / b[n]);
    for i in (0..n).rev() {
        m[i] = (r[i] - m[i + 1] * c[i]) * (1.0 / b[i]);
    }
    if n == 2 {
        // not-a-knot through three points: one parabola
        let (h0, h1, s) = (h[0], h[1], h[0] + h[1]);
        let (d0, d1) = (d(0), d(1));
        m[0] = d0 * ((2.0 * h0 + h1) / s) - d1 * (h0 / s);
        m[1] = d0 * (h1 / s) + d1 * (h0 / s);
        m[2] = d1 * ((h0 + 2.0 * h1) / s) - d0 * (h1 / s);
    }
    let mut out = vec![p[0]];
    for i in 0..n {
        let s = h[i] / 3.0;
        let (c0, c3) = (p[i], p[i + 1]);
        let (c1, c2) = (c0 + m[i] * s, c3 - m[i + 1] * s);
        for k in 1..=per_span {
            let t = k as f64 / per_span as f64;
            let u = 1.0 - t;
            out.push(
                c0 * (u * u * u)
                    + c1 * (3.0 * u * u * t)
                    + c2 * (3.0 * u * t * t)
                    + c3 * (t * t * t),
            );
        }
    }
    out
}

#[cfg(test)]
mod spline_sampling_tests {
    use super::*;

    /// NACA 0012, 47 points around (TE -> upper -> LE -> lower -> TE), chord 300.
    fn naca0012() -> Vec<P2> {
        let half = |x: f64| {
            0.6 * (0.2969 * x.sqrt() - 0.126 * x - 0.3516 * x * x + 0.2843 * x.powi(3) - 0.1015 * x.powi(4))
        };
        let xs: Vec<f64> = (0..24).map(|i| 0.5 * (1.0 + (PI * i as f64 / 23.0).cos())).collect();
        let mut pts: Vec<P2> = xs.iter().map(|&x| P2 { x: 300.0 * x, y: 300.0 * half(x) }).collect();
        pts.extend(xs.iter().rev().skip(1).map(|&x| P2 { x: 300.0 * x, y: -300.0 * half(x) }));
        pts
    }

    fn dist_to_polyline(p: P2, poly: &[P2]) -> f64 {
        poly.windows(2)
            .map(|w| {
                let (a, b) = (w[0], w[1]);
                let (dx, dy) = (b.x - a.x, b.y - a.y);
                let l2 = dx * dx + dy * dy;
                let t = if l2 > 0.0 { (((p.x - a.x) * dx + (p.y - a.y) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
                (p.x - a.x - t * dx).hypot(p.y - a.y - t * dy)
            })
            .fold(f64::INFINITY, f64::min)
    }

    /// The middle of the long span of a natural, chord-length cubic: the
    /// reference point the other kernels are tested against.
    #[test]
    fn spline_long_gap_matches_foundation() {
        let pts = [(0.0, 0.0), (30.0, 20.0), (229.0, 20.0), (280.0, 0.0)].map(|(x, y)| P2 { x, y });
        let (out, spans) = interpolate_spline_with(&pts, |_| 2);
        assert_eq!(spans.len(), 3);
        assert!((out[3].x - 127.02935581).abs() < 1e-6, "{}", out[3].x);
        assert!((out[3].y - 40.1581309).abs() < 1e-6, "{}", out[3].y);
        // zero curvature at both ends: the three end controls are evenly spaced
        for [a, b, c] in [[0, 1, 2].map(|k| spans[0].ctrl[k]), [1, 2, 3].map(|k| spans[2].ctrl[k])] {
            assert!((a.x - 2.0 * b.x + c.x).hypot(a.y - 2.0 * b.y + c.y) < 1e-9);
        }
    }

    #[test]
    fn airfoil_gets_few_segments_and_keeps_its_shape() {
        let pts = naca0012();
        let mp = MeshParams::default();
        let fixed = interpolate_spline(&pts, SPLINE_MAX_PER_SPAN);
        let adaptive = interpolate_spline_adaptive(&pts, &mp).0;
        assert_eq!(fixed.len(), (pts.len() - 1) * SPLINE_MAX_PER_SPAN + 1);
        // At most a circle's worth of segments plus one per span, a fraction of 16 a span.
        assert!(adaptive.len() <= 64 + pts.len() * 2, "{} samples", adaptive.len());
        // Every data point stays on the curve, and the curve stays within
        // 0.1% of the chord of the finely sampled one.
        for p in &pts {
            assert!(adaptive.iter().any(|q| (q.x - p.x).hypot(q.y - p.y) < 1e-9));
        }
        let worst = fixed.iter().map(|&p| dist_to_polyline(p, &adaptive)).fold(0.0, f64::max);
        assert!(worst < 0.3, "deviation {worst}");
    }

    #[test]
    fn straight_spans_get_one_segment() {
        let pts: Vec<P2> = (0..10).map(|i| P2 { x: i as f64 * 10.0, y: 0.0 }).collect();
        assert_eq!(interpolate_spline_adaptive(&pts, &MeshParams::default()).0.len(), pts.len());
    }
}
