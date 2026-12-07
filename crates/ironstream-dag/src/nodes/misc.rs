//! Rip, Enclose, Emboss / Wrap, VertexChamfer, PartingLineDraft and
//! ImportStep — the OCCT kernel's `EmbossWrapRip.ts`, `Enclose.ts`,
//! `VertexChamfer.ts`, `DraftFullRound.ts` and `ImportStep.ts` on meshes.

use super::edits::{draft, emit, num, part_trsf, rule_for, string};
use super::geom_helpers::resolve_shape_loop;
use crate::dag::{dep_id, dep_ids, DagNode};
use crate::features::{self, EdgeKind, Rule};
use crate::state::{OpResult, OpShape, State};
use ironstream::prelude::*;
use std::collections::HashMap;
use std::f64::consts::PI;

fn unit(v: Pnt) -> Pnt {
    let n = v.norm();
    if n > 0.0 {
        v * (1.0 / n)
    } else {
        v
    }
}

fn span_of(b: &BBox) -> f64 {
    (0..3)
        .map(|k| b.max[k] - b.min[k])
        .fold(0.0, f64::max)
        .max(1e-9)
}

fn rotate_about(v: Pnt, k: Pnt, ang: f64) -> Pnt {
    let (c, s) = (ang.cos(), ang.sin());
    v * c + k.cross(v) * s + k * (k.dot(v) * (1.0 - c))
}

fn sketch_plane(state: &State, node: &DagNode) -> Trsf {
    dep_id(&node.deps, "sketch")
        .and_then(|s| state.sketches.get(&s))
        .and_then(|si| si.plane_id.as_ref())
        .and_then(|p| state.planes.get(p).copied())
        .unwrap_or_else(Trsf::identity)
}

/// Closed shells of a mesh (welded, split by connectivity).
fn shells(m: &TriMesh) -> Vec<TriMesh> {
    let scale = span_of(&m.bbox());
    let m = m.welded(1e-7 * scale);
    let mut parent: Vec<usize> = (0..m.verts.len()).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    for t in &m.tris {
        for k in 1..3 {
            let (a, b) = (find(&mut parent, t[0]), find(&mut parent, t[k]));
            if a != b {
                parent[a] = b;
            }
        }
    }
    let mut groups: HashMap<usize, TriMesh> = HashMap::new();
    let mut order = Vec::new();
    for t in &m.tris {
        let r = find(&mut parent, t[0]);
        groups
            .entry(r)
            .or_insert_with(|| {
                order.push(r);
                TriMesh::new()
            })
            .push_triangle(m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
    }
    order
        .into_iter()
        .map(|r| groups.remove(&r).unwrap())
        .collect()
}

// ===================================================================
// Enclose
// ===================================================================

/// Enclose: the region(s) a set of crossing, overhanging surfaces close off.
/// As the OCCT kernel: a box past every surface is split by them and the
/// cells that do not touch the box are the result. On meshes each surface
/// splits as a hair-thin slab (thickened both ways), so the cells come out
/// short of the surfaces by that half-thickness.
pub fn op_enclose(state: &mut State, id: &str, node: &DagNode) {
    let sheets: Vec<TriMesh> = dep_ids(&node.deps, "surfaces")
        .iter()
        .filter_map(|s| state.operations.get(s))
        .map(|o| match &o.shape {
            OpShape::Sheet(m) => m.clone(),
            _ => o.solid.mesh().clone(),
        })
        .filter(|m| !m.tris.is_empty())
        .collect();
    if sheets.is_empty() {
        state.error(format!("Enclose#{id}: no surface built"));
        return;
    }
    let mut bb = BBox::empty();
    for m in &sheets {
        for v in &m.verts {
            bb.add(*v);
        }
    }
    let span = span_of(&bb);
    let margin = 10.0;
    let lo = Pnt::new(bb.min[0] - margin, bb.min[1] - margin, bb.min[2] - margin);
    let hi = Pnt::new(bb.max[0] + margin, bb.max[1] + margin, bb.max[2] + margin);
    let boxs = make_box(lo, hi.x - lo.x, hi.y - lo.y, hi.z - lo.z);
    let eps = 2e-5 * span;
    let slabs: Vec<Solid> = sheets
        .iter()
        .map(|m| features::thicken_sheet(m, -eps, eps))
        .collect();
    let walls = fuse_all(&slabs);
    let rest = cut(&boxs, &walls);
    let tol = 1e-3;
    let inside = |b: &BBox| {
        b.min[0] > lo.x + tol
            && b.min[1] > lo.y + tol
            && b.min[2] > lo.z + tol
            && b.max[0] < hi.x - tol
            && b.max[1] < hi.y - tol
            && b.max[2] < hi.z - tol
    };
    let all = shells(rest.mesh());
    let (pos, neg): (Vec<TriMesh>, Vec<TriMesh>) =
        all.into_iter().partition(|s| s.signed_volume() >= 0.0);
    let mut cells: Vec<TriMesh> = pos
        .into_iter()
        .filter(|s| inside(&s.bbox()) && s.signed_volume() > 1e-6)
        .collect();
    // voids inside a cell (a closed surface within the region) stay voids
    for v in neg {
        let vb = v.bbox();
        if let Some(c) = cells.iter_mut().find(|c| {
            let cb = c.bbox();
            (0..3).all(|k| vb.min[k] > cb.min[k] && vb.max[k] < cb.max[k])
        }) {
            c.extend(&v);
        }
    }
    if cells.is_empty() {
        state.error(format!(
            "Enclose#{id}: the surfaces do not close off any region"
        ));
        return;
    }
    let mut mesh = TriMesh::new();
    for c in &cells {
        mesh.extend(c);
    }
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: Solid::from_mesh(mesh),
            cut: false,
            shape: OpShape::Other,
        },
    );
}

// ===================================================================
// Rip
// ===================================================================

/// How far past the edge (along it and outward) the rip slot overshoots.
const RIP_OVERSHOOT: f64 = 0.1;
/// Slot depth as a multiple of the wall thickness.
const RIP_DEPTH_FACTOR: f64 = 2.0;

pub fn op_rip(state: &mut State, id: &str, node: &DagNode) {
    let gap = num(state, node, "gap").unwrap_or(0.5);
    let rule = rule_for(state, id, node, "edge_finder");
    emit(state, id, node, move |s| rip(s, &rule, gap));
}

/// Points a rule picks edges through (ContainsPoint, possibly in an Either).
fn rule_points(rule: &Rule, out: &mut Vec<Pnt>) {
    match rule {
        Rule::ContainsPoint(p) => out.push(*p),
        Rule::Either(rs) => rs.iter().for_each(|r| rule_points(r, out)),
        _ => {}
    }
}

fn seg_dist(p: Pnt, a: Pnt, b: Pnt) -> f64 {
    let d = b - a;
    let l2 = d.dot(d);
    let t = if l2 > 0.0 {
        ((p - a).dot(d) / l2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (p - (a + d * t)).norm()
}

/// The chain of short straight edges (a curved edge's facets) through edge
/// `i`: neighbours of similar length turning by a small angle.
fn edge_chain(edges: &[features::Edge], i: usize, tol: f64) -> (Vec<Pnt>, bool) {
    let lines: Vec<usize> = (0..edges.len())
        .filter(|&k| edges[k].kind == EdgeKind::Line)
        .collect();
    let near = |a: Pnt, b: Pnt| (a - b).norm() < tol;
    let mut used = vec![i];
    // walk forward from b, then backward from a
    let walk = |start: Pnt, from: usize, used: &mut Vec<usize>| -> Vec<Pnt> {
        let mut out = Vec::new();
        let (mut cur, mut prev) = (start, from);
        loop {
            let pe = &edges[prev];
            let pd = if near(pe.b, cur) {
                unit(pe.b - pe.a)
            } else {
                unit(pe.a - pe.b)
            };
            let cands: Vec<usize> = lines
                .iter()
                .copied()
                .filter(|&k| !used.contains(&k) && (near(edges[k].a, cur) || near(edges[k].b, cur)))
                .filter(|&k| {
                    let e = &edges[k];
                    let d = if near(e.a, cur) {
                        unit(e.b - e.a)
                    } else {
                        unit(e.a - e.b)
                    };
                    let ang = pd.dot(d).clamp(-1.0, 1.0).acos();
                    let ratio = e.length() / pe.length();
                    ang > 1e-4 && ang < 0.5 && ratio > 0.4 && ratio < 2.5
                })
                .collect();
            if cands.len() != 1 {
                break;
            }
            let k = cands[0];
            used.push(k);
            let e = &edges[k];
            cur = if near(e.a, cur) { e.b } else { e.a };
            out.push(cur);
            prev = k;
        }
        out
    };
    let e = &edges[i];
    let fwd = walk(e.b, i, &mut used);
    let closed = fwd.last().is_some_and(|p| near(*p, e.a));
    let mut pts: Vec<Pnt> = Vec::new();
    if closed {
        pts.push(e.a);
        pts.push(e.b);
        pts.extend(fwd[..fwd.len() - 1].iter().copied());
        return (pts, true);
    }
    let back = walk(e.a, i, &mut used);
    pts.extend(back.iter().rev().copied());
    pts.push(e.a);
    pts.push(e.b);
    pts.extend(fwd);
    (pts, false)
}

fn rip(s: &Solid, rule: &Rule, gap: f64) -> Solid {
    let edges = features::find_edges(s);
    let scale = span_of(&s.bbox());
    let tol = 1e-6 * scale;
    let mut picked: Vec<usize> = (0..edges.len())
        .filter(|&k| features::select_edges(std::slice::from_ref(&edges[k]), rule).len() == 1)
        .collect();
    // a point on a curved edge lies off its facets by up to the sagitta
    let mut pts = Vec::new();
    rule_points(rule, &mut pts);
    for p in pts {
        let hit = picked.iter().any(|&k| {
            let e = &edges[k];
            e.kind == EdgeKind::Line && seg_dist(p, e.a, e.b) < 1e-6 * scale
        });
        if hit {
            continue;
        }
        if let Some(k) = (0..edges.len())
            .filter(|&k| edges[k].kind == EdgeKind::Line)
            .min_by(|&a, &b| {
                seg_dist(p, edges[a].a, edges[a].b)
                    .partial_cmp(&seg_dist(p, edges[b].a, edges[b].b))
                    .unwrap()
            })
        {
            if seg_dist(p, edges[k].a, edges[k].b) < 1e-2 * scale && !picked.contains(&k) {
                picked.push(k);
            }
        }
    }
    if picked.is_empty() {
        return s.clone();
    }
    let faces = features::find_faces(s);
    let (blo, bhi) = features::bound_of(s, 1.0 + scale);
    let mut slots: Vec<Solid> = Vec::new();
    let mut done: Vec<usize> = Vec::new();
    for &i in &picked {
        if done.contains(&i) {
            continue;
        }
        let e = &edges[i];
        if e.kind == EdgeKind::Circle {
            // a full circle: ring of its facets
            let n = 64;
            let u = unit(e.a - e.center);
            let pts: Vec<Pnt> = (0..n)
                .map(|k| {
                    e.center + rotate_about(u, e.axis, 2.0 * PI * k as f64 / n as f64) * e.radius
                })
                .collect();
            if let Some(sl) = curved_slot(s, &faces, &pts, true, e.n1, e.n2, gap) {
                slots.push(sl);
            }
            continue;
        }
        let (chain, closed) = edge_chain(&edges, i, tol);
        if chain.len() >= 4 {
            // a curved edge
            for (k, ed) in edges.iter().enumerate() {
                if ed.kind == EdgeKind::Line
                    && chain.iter().any(|p| (*p - ed.a).norm() < tol)
                    && chain.iter().any(|p| (*p - ed.b).norm() < tol)
                {
                    done.push(k);
                }
            }
            if let Some(sl) = curved_slot(s, &faces, &chain, closed, e.n1, e.n2, gap) {
                slots.push(sl);
            }
            continue;
        }
        // straight edge: a flat slot in the bisector plane
        let (a, b) = (e.a, e.b);
        let l = (b - a).norm();
        let dir = unit(b - a);
        let mid = (a + b) * 0.5;
        let sum = e.n1 + e.n2;
        if sum.norm() < 1e-6 {
            continue;
        }
        let bis = unit(sum);
        let mut t = f64::INFINITY;
        for f in &faces {
            let Some((fnrm, _)) = f.plane else { continue };
            if fnrm.dot(e.n1) > -0.999 {
                continue;
            }
            let p0 = f.tris[0][0];
            let d = (mid - p0).dot(e.n1);
            if d > 1e-6 && d < t {
                t = d;
            }
        }
        if !t.is_finite() {
            continue;
        }
        let depth = RIP_DEPTH_FACTOR * t;
        let m = unit(dir.cross(bis));
        let ov = RIP_OVERSHOOT;
        let planes = [
            (dir, a.dot(dir) + l + ov),
            (dir * -1.0, ov - a.dot(dir)),
            (bis, a.dot(bis) + ov),
            (bis * -1.0, depth - a.dot(bis)),
            (m, a.dot(m) + gap / 2.0),
            (m * -1.0, gap / 2.0 - a.dot(m)),
        ];
        let sl = features::polytope(&planes, blo, bhi);
        if !sl.is_empty() {
            slots.push(sl);
        }
    }
    if slots.is_empty() {
        return s.clone();
    }
    let tool = if slots.len() == 1 {
        slots.pop().unwrap()
    } else {
        fuse_all(&slots)
    };
    cut(s, &tool)
}

/// A `gap`-wide slot following a curved edge (polyline `pts`): its
/// cross-section, centred on the bisector of the two faces, runs from just
/// outside the corner to √2·(distance to the wall's inner corner) in.
fn curved_slot(
    s: &Solid,
    faces: &[features::MFace],
    pts: &[Pnt],
    closed: bool,
    n1: Pnt,
    n2: Pnt,
    gap: f64,
) -> Option<Solid> {
    let n = pts.len();
    let scale = span_of(&s.bbox());
    let midp = pts[n / 2];
    let dmin = faces
        .iter()
        .map(|f| f.distance(midp))
        .filter(|d| *d > 1e-5 * scale)
        .fold(f64::INFINITY, f64::min);
    if !dmin.is_finite() {
        return None;
    }
    let depth = RIP_DEPTH_FACTOR / 2f64.sqrt() * dmin;
    // outward bisector at each point: the two face normals rotate with the
    // edge; n1 + n2 at the first facet, carried round by the tangent turn
    let tangent = |k: usize| -> Pnt {
        let (p, q) = if closed {
            (pts[(k + n - 1) % n], pts[(k + 1) % n])
        } else {
            (pts[k.saturating_sub(1)], pts[(k + 1).min(n - 1)])
        };
        unit(q - p)
    };
    let t0 = unit(pts[1] - pts[0]);
    let b0 = unit(n1 + n2);
    let b0 = unit(b0 - t0 * b0.dot(t0));
    let mut rings: Vec<Vec<Pnt>> = Vec::new();
    let mut prev_t = t0;
    let mut bis = b0;
    let section = |p: Pnt, t: Pnt, bis: Pnt| -> Vec<Pnt> {
        let m = unit(t.cross(bis));
        let ov = RIP_OVERSHOOT;
        vec![
            p + bis * ov - m * (gap / 2.0),
            p + bis * ov + m * (gap / 2.0),
            p - bis * depth + m * (gap / 2.0),
            p - bis * depth - m * (gap / 2.0),
        ]
    };
    for k in 0..n {
        let t = tangent(k);
        // parallel-transport the bisector from the previous tangent
        let ax = prev_t.cross(t);
        if ax.norm() > 1e-12 {
            let ang = prev_t.dot(t).clamp(-1.0, 1.0).acos();
            bis = rotate_about(bis, unit(ax), ang);
        }
        bis = unit(bis - t * bis.dot(t));
        prev_t = t;
        if !closed && k == 0 {
            rings.push(section(pts[0] - t * RIP_OVERSHOOT, t, bis));
        }
        rings.push(section(pts[k], t, bis));
        if !closed && k == n - 1 {
            rings.push(section(pts[k] + t * RIP_OVERSHOOT, t, bis));
        }
    }
    let sl = features::skin(&rings, closed);
    (!sl.is_empty()).then_some(sl)
}

// ===================================================================
// Emboss / Wrap
// ===================================================================

pub fn op_emboss(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    let wrap = ty == "Wrap";
    let depth = num(state, node, "depth").unwrap_or(1.0).abs();
    let raise = !node
        .params
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("RAISE")
        .eq_ignore_ascii_case("ENGRAVE");
    let plane = sketch_plane(state, node);
    let o = plane.apply_point(Pnt::new(0.0, 0.0, 0.0));
    let x = plane.apply_vector(Pnt::new(1.0, 0.0, 0.0)).normalized();
    let y = plane.apply_vector(Pnt::new(0.0, 1.0, 0.0)).normalized();
    let n = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized();
    let rule = rule_for(state, id, node, "face");
    let profile = dep_id(&node.deps, "profile").and_then(|p| resolve_shape_loop(state, &p, &plane));
    let Some(lp) = profile else {
        // (Text profiles are not built: the body passes through)
        let ty_p = dep_id(&node.deps, "profile")
            .and_then(|p| state.type_of.get(&p).cloned())
            .unwrap_or_default();
        state.error(format!("{ty}#{id}: profile {ty_p} not built; skipped"));
        emit(state, id, node, |s| s.clone());
        return;
    };
    if wrap {
        let segs = state.mesh_params.circle_segments.max(8);
        emit(state, id, node, move |s| {
            wrap_solid(s, &rule, &lp, o, x, y, depth, raise, segs).unwrap_or_else(|| s.clone())
        });
    } else {
        emit(state, id, node, move |s| {
            emboss_solid(s, &rule, &lp, o, n, depth, raise).unwrap_or_else(|| s.clone())
        });
    }
}

fn emboss_solid(
    s: &Solid,
    rule: &Rule,
    lp: &[Pnt],
    o: Pnt,
    n: Pnt,
    depth: f64,
    raise: bool,
) -> Option<Solid> {
    let faces = features::find_faces(s);
    let sel = features::select_faces(&faces, rule);
    let b = s.bbox();
    let mut reach: f64 = 0.0;
    for i in 0..8 {
        let c = Pnt::new(
            if i & 1 == 0 { b.min[0] } else { b.max[0] },
            if i & 2 == 0 { b.min[1] } else { b.max[1] },
            if i & 4 == 0 { b.min[2] } else { b.max[2] },
        );
        reach = reach.max((c - o).norm());
    }
    let reach = reach + 1.0;
    let base: Vec<Pnt> = lp.iter().map(|p| *p - n * reach).collect();
    let prism = make_prism(&Face::new(make_polygon(&base)), n * (2.0 * reach));
    let small = 0.1 * depth;
    let mut pieces: Vec<Solid> = Vec::new();
    for i in sel {
        // the part of the face the sketch sees (OCCT splits an extruded
        // circle into half faces; a mesh face is the whole tube)
        let mut m = TriMesh::new();
        for t in &faces[i].tris {
            let nt = (t[1] - t[0]).cross(t[2] - t[0]);
            let c = (t[0] + t[1] + t[2]) * (1.0 / 3.0);
            let side = (o - c).dot(n);
            let facing = nt.dot(n);
            if facing.abs() > 1e-9 * nt.norm() && facing * side > 0.0 {
                m.push_triangle(t[0], t[1], t[2]);
            }
        }
        if m.tris.is_empty() {
            continue;
        }
        let (a, bb) = if raise {
            (-small, depth)
        } else {
            (-depth, small)
        };
        let layer = features::thicken_sheet(&m, a, bb);
        let piece = common(&layer, &prism);
        if !piece.is_empty() && piece.volume() > 1e-9 {
            pieces.push(piece);
        }
    }
    if pieces.is_empty() {
        return None;
    }
    let tool = if pieces.len() == 1 {
        pieces.pop().unwrap()
    } else {
        fuse_all(&pieces)
    };
    Some(if raise { fuse(s, &tool) } else { cut(s, &tool) })
}

/// Wrap: roll the sketch plane (tangent to the cylinder at the sketch
/// origin) onto the cylindrical face, keeping lengths: sketch distance along
/// the circumference becomes arc length. The wrapped region is a layer
/// `depth` thick out of (raise) or into the face.
#[allow(clippy::too_many_arguments)]
fn wrap_solid(
    s: &Solid,
    rule: &Rule,
    lp: &[Pnt],
    o: Pnt,
    x: Pnt,
    y: Pnt,
    depth: f64,
    raise: bool,
    segs: usize,
) -> Option<Solid> {
    let faces = features::find_faces(s);
    let sel = features::select_faces(&faces, rule);
    let f = sel.iter().map(|&i| &faces[i]).find(|f| f.plane.is_none())?;
    // cylinder axis: facet normals are all perpendicular to it
    let norms: Vec<Pnt> = f
        .tris
        .iter()
        .map(|t| (t[1] - t[0]).cross(t[2] - t[0]))
        .filter(|v| v.norm() > 1e-14)
        .map(unit)
        .collect();
    let n0 = *norms.first()?;
    let n1 = norms.iter().copied().max_by(|a, b| {
        n0.cross(*a)
            .norm()
            .partial_cmp(&n0.cross(*b).norm())
            .unwrap()
    })?;
    let axis = unit(n0.cross(n1));
    if axis.norm() < 0.5 {
        return None;
    }
    // centre: least-squares circle through the face's vertices
    let e1 = unit(axis.any_perpendicular());
    let e2 = axis.cross(e1);
    let pts: Vec<(f64, f64)> = f
        .points()
        .map(|p| ((*p - o).dot(e1), (*p - o).dot(e2)))
        .collect();
    let (mut sxx, mut sxy, mut syy, mut sx, mut sy, mut sz, mut sxz, mut syz) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let k = pts.len() as f64;
    for &(px, py) in &pts {
        let z = px * px + py * py;
        sxx += px * px;
        sxy += px * py;
        syy += py * py;
        sx += px;
        sy += py;
        sz += z;
        sxz += px * z;
        syz += py * z;
    }
    // solve [sxx sxy sx; sxy syy sy; sx sy k] [A B C] = [sxz syz sz]
    let mtx = [[sxx, sxy, sx], [sxy, syy, sy], [sx, sy, k]];
    let rhs = [sxz, syz, sz];
    let det = |m: [[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d = det(mtx);
    if d.abs() < 1e-30 {
        return None;
    }
    let col = |c: usize| {
        let mut m = mtx;
        for r in 0..3 {
            m[r][c] = rhs[r];
        }
        det(m) / d
    };
    let (ca, cb, cc) = (col(0), col(1), col(2));
    let (cx, cy) = (ca / 2.0, cb / 2.0);
    let rr = (cc + cx * cx + cy * cy).sqrt();
    if !(rr > 0.0) {
        return None;
    }
    let centre = o + e1 * cx + e2 * cy; // on the axis, level with o
    let radial = o - centre;
    let r_o = radial.norm();
    if r_o < 1e-9 {
        return None;
    }
    let rhat = radial * (1.0 / r_o);
    let tdir = unit(axis.cross(rhat));
    let (au, av) = if tdir.dot(x).abs() >= tdir.dot(y).abs() {
        (x, y)
    } else {
        (y, x)
    };
    let axis = if axis.cross(rhat).dot(au) >= 0.0 {
        axis
    } else {
        axis * -1.0
    };
    let along = if av.dot(axis) >= 0.0 {
        axis
    } else {
        axis * -1.0
    };
    // the profile developed: (arc length, axial)
    let flat: Vec<Pnt> = lp
        .iter()
        .map(|p| Pnt::new((*p - o).dot(au), (*p - o).dot(av), 0.0))
        .collect();
    let mut tm = TriMesh::new();
    for t in Face::new(make_polygon(&flat)).triangulate() {
        tm.push_triangle(t[0], t[1], t[2]);
    }
    let tm = tm.welded(1e-9);
    let mut verts: Vec<[f64; 2]> = tm.verts.iter().map(|p| [p.x, p.y]).collect();
    let mut tris: Vec<[usize; 3]> = tm
        .tris
        .iter()
        .map(|t| {
            let (a, b, c) = (verts[t[0]], verts[t[1]], verts[t[2]]);
            if (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]) < 0.0 {
                [t[0], t[2], t[1]]
            } else {
                *t
            }
        })
        .collect();
    let width = verts.iter().map(|q| q[0]).fold(f64::NEG_INFINITY, f64::max)
        - verts.iter().map(|q| q[0]).fold(f64::INFINITY, f64::min);
    if width >= 2.0 * PI * rr {
        return None;
    }
    let step = 2.0 * PI * rr / (2 * segs) as f64;
    features::delaunay_flip(&verts, &mut tris);
    features::refine_x(&mut verts, &mut tris, step);
    let small = (0.15 * depth).max(4e-3 * rr);
    let (r0, r1) = if raise {
        (rr - small, rr + depth)
    } else {
        (rr - depth, rr + small)
    };
    let map = |q: [f64; 2], r: f64| -> Pnt {
        centre + rotate_about(rhat, axis, q[0] / rr) * r + along * q[1]
    };
    let lo: Vec<Pnt> = verts.iter().map(|q| map(*q, r0)).collect();
    let hi: Vec<Pnt> = verts.iter().map(|q| map(*q, r1)).collect();
    let mut m = TriMesh::new();
    for t in &tris {
        m.push_triangle(hi[t[0]], hi[t[1]], hi[t[2]]);
        m.push_triangle(lo[t[0]], lo[t[2]], lo[t[1]]);
    }
    let mut count: HashMap<(usize, usize), i32> = HashMap::new();
    for t in &tris {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            *count.entry((a.min(b), a.max(b))).or_insert(0) += 1;
        }
    }
    for t in &tris {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            if count[&(a.min(b), a.max(b))] == 1 {
                m.push_triangle(hi[b], hi[a], lo[a]);
                m.push_triangle(hi[b], lo[a], lo[b]);
            }
        }
    }
    let layer = features::solid_from_tris(m);
    Some(if raise {
        fuse(s, &layer)
    } else {
        cut(s, &layer)
    })
}

// ===================================================================
// VertexChamfer
// ===================================================================

pub fn op_vertex_chamfer(state: &mut State, id: &str, node: &DagNode) {
    let d = num(state, node, "distance").unwrap_or(1.0).abs();
    let frame = part_trsf(state, id);
    let picks: Vec<Pnt> = dep_ids(&node.deps, "vertices")
        .iter()
        .filter_map(|p| state.points3d.get(p).copied())
        .map(|p| frame.apply_point(p))
        .collect();
    emit(state, id, node, move |s| chamfer_vertices(s, d, &picks));
}

/// Cut each convex corner where three straight edges meet (or the picked
/// ones) off with the plane through the points `d` along its edges.
fn chamfer_vertices(s: &Solid, d: f64, picks: &[Pnt]) -> Solid {
    let edges: Vec<features::Edge> = features::find_edges(s)
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Line)
        .collect();
    let scale = span_of(&s.bbox());
    let q = 1e-6 * scale;
    let key = |p: Pnt| {
        (
            (p.x / q).round() as i64,
            (p.y / q).round() as i64,
            (p.z / q).round() as i64,
        )
    };
    let mut corners: HashMap<(i64, i64, i64), (Pnt, Vec<usize>)> = HashMap::new();
    let mut order = Vec::new();
    for (i, e) in edges.iter().enumerate() {
        for p in [e.a, e.b] {
            corners
                .entry(key(p))
                .or_insert_with(|| {
                    order.push(key(p));
                    (p, Vec::new())
                })
                .1
                .push(i);
        }
    }
    let mut tools: Vec<Solid> = Vec::new();
    for k in order {
        let (v, es) = &corners[&k];
        if !picks.is_empty()
            && !picks
                .iter()
                .any(|p| (*p - *v).norm() < 1e-4 * scale.max(1.0))
        {
            continue;
        }
        if es.len() != 3 || es.iter().any(|&i| !edges[i].convex()) {
            continue;
        }
        if es.iter().any(|&i| edges[i].length() <= d) {
            continue;
        }
        let dirs: Vec<Pnt> = es
            .iter()
            .map(|&i| {
                let e = &edges[i];
                let far = if (e.a - *v).norm() < (e.b - *v).norm() {
                    e.b
                } else {
                    e.a
                };
                unit(far - *v)
            })
            .collect();
        let p: Vec<Pnt> = dirs.iter().map(|u| *v + *u * d).collect();
        let mut nc = unit((p[1] - p[0]).cross(p[2] - p[0]));
        if nc.dot(*v - p[0]) < 0.0 {
            nc = nc * -1.0;
        }
        let margin = 0.1 * d;
        let mut planes = vec![(nc * -1.0, -nc.dot(p[0]))];
        for (a, b, c) in [(0, 1, 2), (1, 2, 0), (2, 0, 1)] {
            let mut nf = unit(dirs[a].cross(dirs[b]));
            if nf.dot(dirs[c]) > 0.0 {
                nf = nf * -1.0;
            }
            planes.push((nf, nf.dot(*v) + margin));
        }
        let r = 3.0 * d;
        let t = features::polytope(
            &planes,
            Pnt::new(v.x - r, v.y - r, v.z - r),
            Pnt::new(v.x + r, v.y + r, v.z + r),
        );
        if !t.is_empty() {
            tools.push(t);
        }
    }
    if tools.is_empty() {
        return s.clone();
    }
    let tool = if tools.len() == 1 {
        tools.pop().unwrap()
    } else {
        fuse_all(&tools)
    };
    cut(s, &tool)
}

// ===================================================================
// PartingLineDraft
// ===================================================================

pub fn op_parting_draft(state: &mut State, id: &str, node: &DagNode) {
    let ang = num(state, node, "angle_deg").unwrap_or(0.0).to_radians();
    let both = match dep_id(&node.deps, "both_sides") {
        Some(b) => state.bools.get(&b).copied().unwrap_or(true),
        None => true,
    };
    let plane = dep_id(&node.deps, "parting_plane")
        .and_then(|p| state.planes.get(&p).copied())
        .map(|t| {
            (
                t.apply_point(Pnt::new(0.0, 0.0, 0.0)),
                t.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized(),
            )
        });
    let edge_rule = rule_for(state, id, node, "parting_edges");
    let finder = dep_id(&node.deps, "face_finder").is_some();
    let face_rule = rule_for(state, id, node, "face_finder");
    emit(state, id, node, move |s| {
        let (origin, pull) = match plane {
            Some(p) => p,
            None => match parting_plane_from_edges(s, &edge_rule) {
                Some(p) => p,
                None => return s.clone(),
            },
        };
        let scale = span_of(&s.bbox());
        let (lo, hi) = features::bound_of(s, 1.0 + scale);
        let upper = common(
            s,
            &features::half_space(pull * -1.0, -pull.dot(origin), lo, hi),
        );
        let lower = common(s, &features::half_space(pull, pull.dot(origin), lo, hi));
        if upper.is_empty() || lower.is_empty() {
            return draft(s, &face_rule, finder, origin, pull, ang);
        }
        let up = draft(&upper, &face_rule, finder, origin, pull, ang);
        let dn = if both {
            draft(&lower, &face_rule, finder, origin, pull * -1.0, ang)
        } else {
            lower
        };
        fuse(&up, &dn)
    });
}

/// The plane of the parting edges: centroid and a unit normal whose largest
/// component is positive (as the OCCT kernel orients it).
fn parting_plane_from_edges(s: &Solid, rule: &Rule) -> Option<(Pnt, Pnt)> {
    let edges = features::select_edges(&features::find_edges(s), rule);
    let mut pts: Vec<Pnt> = Vec::new();
    for e in &edges {
        match e.kind {
            EdgeKind::Line => {
                pts.push(e.a);
                pts.push(e.b);
            }
            EdgeKind::Circle => {
                let u = unit(e.a - e.center);
                let w = e.axis.cross(u);
                pts.push(e.center + u * e.radius);
                pts.push(e.center + w * e.radius);
                pts.push(e.center - u * e.radius);
            }
        }
    }
    if pts.len() < 3 {
        return None;
    }
    let c = pts.iter().fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p) * (1.0 / pts.len() as f64);
    let mut best = Pnt::new(0.0, 0.0, 0.0);
    for i in 0..pts.len() {
        for j in i + 1..pts.len() {
            let v = (pts[i] - c).cross(pts[j] - c);
            if v.norm() > best.norm() {
                best = v;
            }
        }
    }
    if best.norm() < 1e-12 {
        return None;
    }
    let mut n = unit(best);
    let comps = [n.x, n.y, n.z];
    let k = (0..3).fold(2, |m, i| {
        if comps[i].abs() > comps[m].abs() + 1e-12 {
            i
        } else {
            m
        }
    });
    if comps[k] < 0.0 {
        n = n * -1.0;
    }
    Some((c, n))
}

// ===================================================================
// ImportStep
// ===================================================================

pub fn op_import_step(state: &mut State, id: &str, node: &DagNode) {
    let Some(content) = string(state, node, "content") else {
        state.error(format!("ImportStep#{id}: no STEP text in the DAG"));
        return;
    };
    let segs = state.mesh_params.circle_segments.max(8);
    match crate::step_read::read_step_mesh(&content, segs) {
        Ok(solid) => {
            let solid = solid.transformed(&part_trsf(state, id));
            let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
            state.operations.insert(
                id.to_string(),
                OpResult {
                    solid,
                    cut,
                    shape: OpShape::Other,
                },
            );
        }
        Err(e) => state.error(format!("ImportStep#{id}: {e}")),
    }
}
