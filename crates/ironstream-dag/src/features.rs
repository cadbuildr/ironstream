//! Finder rules, mesh feature edges and faces, edge blends and face edits.
//!
//! IronStream solids are boundary meshes without B-rep topology, so the
//! foundation's `EdgeFinder` / `FaceFinder` selections and the operations that
//! consume them (Fillet, Chamfer, Shell with open faces, OffsetFace, MoveFace,
//! DeleteFace, Draft, Split, ...) are rebuilt geometrically from the mesh:
//!
//! * **Edges.** On the welded, conformed mesh a sharp edge is one whose two
//!   triangles have clearly different normals; collinear stretches with the
//!   same face pair merge into straight edges, and closed planar chains of
//!   short edges become circles (a cylinder meeting a cap).
//! * **Blends.** Edges that follow one another along an outline are cut with
//!   one swept tool, mitred at every joint: see [`blend`].
//! * **Faces.** Triangles joined across smooth edges (dihedral under the
//!   feature angle) form one face; a face whose triangles share a plane is
//!   planar.
//! * **Rules** follow the OCCT kernel's `applyEdgeFinder` / face finder
//!   semantics.

use ironstream::mesh::BBox;
use ironstream::prelude::*;
use ironstream::smooth_patch::SmoothPatch;
use std::collections::{HashMap, HashSet};
use std::f64::consts::PI;
use std::sync::Arc;

const FEATURE_ANGLE: f64 = 20.0 * PI / 180.0;
const ANGULAR_STEP: f64 = 2.0 * PI / 64.0;

// ===================================================================
// Rules
// ===================================================================

/// A compiled finder rule. Points and directions are part-local until
/// [`Rule::placed`] maps them into world space; `InPlane` is built from a
/// world-placed plane and is never moved.
#[derive(Clone, Debug)]
pub enum Rule {
    All,
    InDirection(Pnt),
    AtAngle {
        direction: Pnt,
        angle_deg: f64,
    },
    IsCircle,
    OfType(String),
    InPlane {
        origin: Pnt,
        normal: Pnt,
    },
    ContainsPoint(Pnt),
    AtDistance {
        distance: f64,
        point: Pnt,
    },
    InBox {
        lo: Pnt,
        hi: Pnt,
    },
    LengthRange(f64, f64),
    RadiusRange(f64, f64),
    And(Vec<Rule>),
    Either(Vec<Rule>),
    SortBy {
        rule: Box<Rule>,
        by: String,
        take: String,
        n: usize,
    },
}

impl Rule {
    /// The rule with its part-local points / directions mapped by `t`.
    pub fn placed(&self, t: &Trsf) -> Rule {
        match self {
            Rule::InDirection(d) => Rule::InDirection(t.apply_vector(*d)),
            Rule::AtAngle {
                direction,
                angle_deg,
            } => Rule::AtAngle {
                direction: t.apply_vector(*direction),
                angle_deg: *angle_deg,
            },
            Rule::ContainsPoint(p) => Rule::ContainsPoint(t.apply_point(*p)),
            Rule::AtDistance { distance, point } => Rule::AtDistance {
                distance: *distance,
                point: t.apply_point(*point),
            },
            Rule::InBox { lo, hi } => {
                let (a, b) = (t.apply_point(*lo), t.apply_point(*hi));
                Rule::InBox {
                    lo: Pnt::new(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z)),
                    hi: Pnt::new(a.x.max(b.x), a.y.max(b.y), a.z.max(b.z)),
                }
            }
            Rule::And(rs) => Rule::And(rs.iter().map(|r| r.placed(t)).collect()),
            Rule::Either(rs) => Rule::Either(rs.iter().map(|r| r.placed(t)).collect()),
            Rule::SortBy { rule, by, take, n } => Rule::SortBy {
                rule: Box::new(rule.placed(t)),
                by: by.clone(),
                take: take.clone(),
                n: *n,
            },
            other => other.clone(),
        }
    }
}

// ===================================================================
// Small vector helpers
// ===================================================================

fn unit(v: Pnt) -> Pnt {
    let n = v.norm();
    if n > 0.0 {
        v * (1.0 / n)
    } else {
        v
    }
}

pub fn scale_of(mesh: &TriMesh) -> f64 {
    let b = mesh.bbox();
    if b.is_empty() {
        return 1.0;
    }
    (b.max[0] - b.min[0])
        .max(b.max[1] - b.min[1])
        .max(b.max[2] - b.min[2])
        .max(1e-9)
}

pub(crate) fn rotate_about(v: Pnt, k: Pnt, ang: f64) -> Pnt {
    let k = unit(k);
    let (c, s) = (ang.cos(), ang.sin());
    v * c + k.cross(v) * s + k * (k.dot(v) * (1.0 - c))
}

/// A closed solid from a raw triangle soup, oriented outward.
pub fn solid_from_tris(mut m: TriMesh) -> Solid {
    m = m.welded(1e-9);
    if m.signed_volume() < 0.0 {
        m.flip();
    }
    Solid::from_mesh(m)
}

// ===================================================================
// Edges
// ===================================================================

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EdgeKind {
    Line,
    Circle,
}

#[derive(Clone, Debug)]
pub struct Edge {
    pub kind: EdgeKind,
    /// LINE: endpoints. CIRCLE: a point on the circle (both).
    pub a: Pnt,
    pub b: Pnt,
    /// Outward normals of the two faces (LINE: exact; CIRCLE: at `a`).
    pub n1: Pnt,
    pub n2: Pnt,
    /// Directions into face 1 / face 2, perpendicular to the edge.
    pub t1: Pnt,
    pub t2: Pnt,
    pub center: Pnt,
    pub axis: Pnt,
    pub radius: f64,
    /// CIRCLE: the mesh edges it is made of, in order around it.
    pub facets: Vec<Edge>,
}

impl Edge {
    pub fn length(&self) -> f64 {
        match self.kind {
            EdgeKind::Circle => 2.0 * PI * self.radius,
            EdgeKind::Line => (self.b - self.a).norm(),
        }
    }
    pub fn midpoint(&self) -> Pnt {
        match self.kind {
            EdgeKind::Circle => self.a,
            EdgeKind::Line => (self.a + self.b) * 0.5,
        }
    }
    pub fn direction(&self) -> Pnt {
        match self.kind {
            EdgeKind::Circle => self.axis,
            EdgeKind::Line => unit(self.b - self.a),
        }
    }
    pub fn convex(&self) -> bool {
        self.t1.dot(self.n2) < -1e-9 && self.t2.dot(self.n1) < -1e-9
    }
    /// An inside corner: a blend there adds material.
    pub fn concave(&self) -> bool {
        self.t1.dot(self.n2) > 1e-9 && self.t2.dot(self.n1) > 1e-9
    }
    /// Whether `p` lies on the edge.
    fn holds(&self, p: Pnt, tol: f64) -> bool {
        match self.kind {
            EdgeKind::Line => {
                let d = self.b - self.a;
                let f = ((p - self.a).dot(d) / d.dot(d)).clamp(0.0, 1.0);
                (self.a + d * f - p).norm() <= tol
            }
            EdgeKind::Circle => self.facets.iter().any(|f| f.holds(p, tol)),
        }
    }
}

/// A stretch of mesh edge between two faces: end vertices, then each side's
/// outward normal and the direction into that side.
type Seg = (usize, usize, Pnt, Pnt, Pnt, Pnt); // a, b, na, sa, nb, sb

/// Mesh edges whose two triangles meet at a feature angle. `mesh` is welded
/// and conformed, so the triangles on either side share the edge's vertices.
fn segments(mesh: &TriMesh, scale: f64) -> Vec<Seg> {
    let mut at: HashMap<(usize, usize), usize> = HashMap::new();
    let mut sides: Vec<((usize, usize), Vec<(Pnt, Pnt)>)> = Vec::new();
    for t in &mesh.tris {
        let v = t.map(|i| mesh.verts[i]);
        let n = (v[1] - v[0]).cross(v[2] - v[0]);
        if n.norm() < 1e-14 * scale * scale {
            continue;
        }
        let n = unit(n);
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            let key = (a.min(b), a.max(b));
            let i = *at.entry(key).or_insert_with(|| {
                sides.push((key, Vec::with_capacity(2)));
                sides.len() - 1
            });
            sides[i].1.push((n, unit(n.cross(v[(k + 1) % 3] - v[k]))));
        }
    }
    sides
        .into_iter()
        .filter_map(|((a, b), s)| match s.as_slice() {
            [(na, sa), (nb, sb)] => {
                let turn = na.dot(*nb).clamp(-1.0, 1.0).acos();
                (turn >= FEATURE_ANGLE).then_some((a, b, *na, *sa, *nb, *sb))
            }
            _ => None,
        })
        .collect()
}

/// Sharp edges of a mesh solid: straight edges and full circles.
pub fn find_edges(solid: &Solid) -> Vec<Edge> {
    if solid.mesh().verts.is_empty() {
        return Vec::new();
    }
    let scale = scale_of(solid.mesh());
    let mesh = solid
        .mesh()
        .welded(1e-7 * scale)
        .conformed(1e-6 * scale);
    let segs = segments(&mesh, scale);

    // merge collinear stretches that touch and lie between the same two faces
    let mut at_vertex: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, s) in segs.iter().enumerate() {
        at_vertex.entry(s.0).or_default().push(i);
        at_vertex.entry(s.1).or_default().push(i);
    }
    let dir = |s: &Seg| unit(mesh.verts[s.1] - mesh.verts[s.0]);
    let along = |a: Pnt, b: Pnt| a.dot(b) > 1.0 - 1e-8;
    let straight_on = |s: &Seg, o: &Seg, v: usize| {
        let out = |s: &Seg| if s.0 == v { dir(s) } else { dir(s) * -1.0 };
        along(out(s), out(o) * -1.0)
            && ((along(s.2, o.2) && along(s.4, o.4)) || (along(s.2, o.4) && along(s.4, o.2)))
    };
    let mut done = vec![false; segs.len()];
    let mut edges: Vec<Edge> = Vec::new();
    let mut ends: Vec<(usize, usize)> = Vec::new();
    for i in 0..segs.len() {
        if done[i] {
            continue;
        }
        done[i] = true;
        let mut reach = [segs[i].0, segs[i].1];
        for v in &mut reach {
            let mut cur = i;
            while let Some(&j) = at_vertex[v]
                .iter()
                .find(|&&j| !done[j] && straight_on(&segs[cur], &segs[j], *v))
            {
                done[j] = true;
                *v = if segs[j].0 == *v { segs[j].1 } else { segs[j].0 };
                cur = j;
            }
        }
        ends.push((reach[0], reach[1]));
        edges.push(line_edge(mesh.verts[reach[0]], mesh.verts[reach[1]], &segs[i]));
    }

    // circles: chains of short straight edges that close in a plane
    let short: Vec<usize> = (0..edges.len())
        .filter(|&i| edges[i].length() < 0.35 * scale)
        .collect();
    let mut by_pt: HashMap<usize, Vec<usize>> = HashMap::new();
    for (si, &i) in short.iter().enumerate() {
        by_pt.entry(ends[i].0).or_default().push(si);
        by_pt.entry(ends[i].1).or_default().push(si);
    }
    let mut used = vec![false; short.len()];
    let mut in_circle = vec![false; edges.len()];
    let mut circles: Vec<Edge> = Vec::new();
    for i0 in 0..short.len() {
        if used[i0] {
            continue;
        }
        used[i0] = true;
        let (first, mut cur) = ends[short[i0]];
        let mut chain = vec![i0];
        let mut ring = vec![mesh.verts[first]];
        while cur != first {
            let Some(j) = by_pt[&cur].iter().copied().find(|&j| !used[j]) else {
                break;
            };
            used[j] = true;
            chain.push(j);
            ring.push(mesh.verts[cur]);
            let (a, b) = ends[short[j]];
            cur = if a == cur { b } else { a };
        }
        if cur != first || chain.len() < 12 {
            continue;
        }
        let c =
            ring.iter().fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p) * (1.0 / ring.len() as f64);
        let rad = ring.iter().map(|p| (*p - c).norm()).sum::<f64>() / ring.len() as f64;
        if rad <= 0.0
            || ring
                .iter()
                .map(|p| ((*p - c).norm() - rad).abs())
                .fold(0.0, f64::max)
                > 1e-3 * rad
        {
            continue;
        }
        let mut nrm = Pnt::new(0.0, 0.0, 0.0);
        for k in 0..ring.len() {
            let (a, b) = (ring[k], ring[(k + 1) % ring.len()]);
            nrm = nrm
                + Pnt::new(
                    (a.y - b.y) * (a.z + b.z),
                    (a.z - b.z) * (a.x + b.x),
                    (a.x - b.x) * (a.y + b.y),
                );
        }
        let e0 = edges[short[chain[0]]].clone();
        for &j in &chain {
            in_circle[short[j]] = true;
        }
        circles.push(Edge {
            kind: EdgeKind::Circle,
            a: e0.midpoint(),
            b: e0.midpoint(),
            center: c,
            axis: unit(nrm),
            radius: rad,
            facets: chain.iter().map(|&j| edges[short[j]].clone()).collect(),
            ..e0
        });
    }
    let mut out: Vec<Edge> = edges
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !in_circle[*i])
        .map(|(_, e)| e)
        .collect();
    out.extend(circles);
    out
}

fn line_edge(a: Pnt, b: Pnt, s: &Seg) -> Edge {
    Edge {
        kind: EdgeKind::Line,
        a,
        b,
        n1: s.2,
        n2: s.4,
        t1: s.3,
        t2: s.5,
        center: Pnt::new(0.0, 0.0, 0.0),
        axis: Pnt::new(0.0, 0.0, 1.0),
        radius: 0.0,
        facets: Vec::new(),
    }
}

/// Filter edges by a (world-placed) rule, as the OCCT kernel's
/// `applyEdgeFinder` / `postFilterEdges`.
pub fn select_edges(edges: &[Edge], rule: &Rule) -> Vec<Edge> {
    let keep = |f: &dyn Fn(&Edge) -> bool| edges.iter().filter(|e| f(e)).cloned().collect();
    match rule {
        Rule::All => edges.to_vec(),
        Rule::And(rs) => {
            let mut out = edges.to_vec();
            for r in rs {
                out = select_edges(&out, r);
            }
            out
        }
        Rule::Either(rs) => {
            let mut out: Vec<Edge> = Vec::new();
            for r in rs {
                for e in select_edges(edges, r) {
                    if !out.iter().any(|o| {
                        (o.a - e.a).norm() < 1e-12 && (o.b - e.b).norm() < 1e-12 && o.kind == e.kind
                    }) {
                        out.push(e);
                    }
                }
            }
            out
        }
        Rule::InDirection(d) => {
            let d = unit(*d);
            keep(&|e| e.kind == EdgeKind::Line && (e.direction().dot(d).abs() - 1.0).abs() < 1e-6)
        }
        Rule::AtAngle {
            direction,
            angle_deg,
        } => {
            let d = unit(*direction);
            let want = angle_deg.to_radians();
            let want = want.min(PI - want);
            keep(&|e| {
                e.kind == EdgeKind::Line
                    && (e.direction().dot(d).abs().min(1.0).acos() - want).abs() < 1e-4
            })
        }
        Rule::IsCircle => keep(&|e| e.kind == EdgeKind::Circle),
        Rule::OfType(t) => {
            let t = t.to_ascii_uppercase();
            keep(&|e| match e.kind {
                EdgeKind::Line => t == "LINE",
                EdgeKind::Circle => t == "CIRCLE",
            })
        }
        Rule::InPlane { origin, normal } => {
            let n = unit(*normal);
            let on = |p: Pnt| (p - *origin).dot(n).abs() < 1e-6 * p.norm().max(1.0);
            let mut out: Vec<Edge> = keep(&|e| e.kind == EdgeKind::Line && on(e.a) && on(e.b));
            out.extend(
                edges
                    .iter()
                    .filter(|e| {
                        e.kind == EdgeKind::Circle
                            && on(e.center)
                            && (e.axis.dot(n).abs() - 1.0).abs() < 1e-6
                    })
                    .cloned(),
            );
            out
        }
        Rule::ContainsPoint(p) => keep(&|e| match e.kind {
            EdgeKind::Line => {
                let d = e.direction();
                let s = (*p - e.a).dot(d);
                let foot = e.a + d * s;
                s >= -1e-6
                    && s <= e.length() + 1e-6
                    && (*p - foot).norm() < 1e-6 * e.length().max(1.0)
            }
            EdgeKind::Circle => {
                ((*p - e.center).norm() - e.radius).abs() < 1e-4 * e.radius
                    && (*p - e.center).dot(e.axis).abs() < 1e-4 * e.radius
            }
        }),
        Rule::AtDistance { distance, point } => keep(&|e| {
            if e.kind != EdgeKind::Line {
                return false;
            }
            let d = e.direction();
            let s = (*point - e.a).dot(d).clamp(0.0, e.length());
            ((*point - (e.a + d * s)).norm() - distance).abs() < 1e-6 * distance.max(1.0)
        }),
        Rule::InBox { lo, hi } => keep(&|e| {
            let m = if e.kind == EdgeKind::Circle {
                e.center
            } else {
                e.midpoint()
            };
            m.x >= lo.x - 1e-9
                && m.x <= hi.x + 1e-9
                && m.y >= lo.y - 1e-9
                && m.y <= hi.y + 1e-9
                && m.z >= lo.z - 1e-9
                && m.z <= hi.z + 1e-9
        }),
        Rule::LengthRange(lo, hi) => keep(&|e| e.length() >= *lo && e.length() <= *hi),
        Rule::RadiusRange(lo, hi) => {
            keep(&|e| e.kind == EdgeKind::Circle && e.radius >= *lo && e.radius <= *hi)
        }
        Rule::SortBy { rule, by, take, n } => {
            let mut inner = select_edges(edges, rule);
            let by = by.to_ascii_uppercase();
            let key = |e: &Edge| {
                let m = if e.kind == EdgeKind::Circle {
                    e.center
                } else {
                    e.midpoint()
                };
                match by.as_str() {
                    "X" => m.x,
                    "Y" => m.y,
                    "Z" => m.z,
                    "LENGTH" => e.length(),
                    "RADIUS" => e.radius,
                    _ => 0.0,
                }
            };
            inner.sort_by(|a, b| key(a).partial_cmp(&key(b)).unwrap());
            match take.to_ascii_uppercase().as_str() {
                "FIRST" => inner.truncate(1),
                "LAST" => {
                    let l = inner.len();
                    inner.drain(..l.saturating_sub(1));
                }
                _ => inner.truncate((*n).max(1)),
            }
            inner
        }
    }
}

// ===================================================================
// Blends
// ===================================================================

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlendMode {
    Fillet,
    Chamfer,
}

/// Section (3D points in the plane through `e` perpendicular to the edge) of
/// the material a blend removes.
pub(crate) fn blend_section(
    e: Pnt,
    t1: Pnt,
    t2: Pnt,
    size: f64,
    mode: BlendMode,
    size2: Option<f64>,
) -> Vec<Pnt> {
    let th = t1.dot(t2).clamp(-1.0, 1.0).acos();
    let bis = unit(t1 + t2);
    let out = e - bis * (1e-3 * size);
    if mode == BlendMode::Chamfer {
        let d2 = size2.unwrap_or(size);
        return vec![out, e + t1 * size, e + t2 * d2];
    }
    let k = size / (th / 2.0).tan();
    let (p1, p2) = (e + t1 * k, e + t2 * k);
    let c = e + bis * (size / (th / 2.0).sin());
    let (a1, a2) = (unit(p1 - c), unit(p2 - c));
    let sweep = PI - th;
    // the margin keeps a right angle at 16 facets whatever its rounding
    let n = ((sweep / ANGULAR_STEP - 1e-6).ceil() as usize).max(2);
    let w = unit(a1.cross(a2));
    let mut pts = vec![out, p1];
    for i in 1..n {
        let ang = sweep * i as f64 / n as f64;
        let r = a1 * ang.cos() + w.cross(a1) * ang.sin();
        pts.push(c + r * size);
    }
    pts.push(p2);
    pts
}

/// Skin equal-length rings into a closed solid: `closed` joins the last ring
/// to the first (a revolution); otherwise both end rings are capped.
pub fn skin(rings: &[Vec<Pnt>], closed: bool) -> Solid {
    let mut m = TriMesh::new();
    let nr = rings.len();
    if nr < 2 {
        return Solid::empty();
    }
    let k = rings[0].len();
    let steps = if closed { nr } else { nr - 1 };
    for i in 0..steps {
        let (r0, r1) = (&rings[i], &rings[(i + 1) % nr]);
        for j in 0..k {
            let j2 = (j + 1) % k;
            m.push_triangle(r0[j], r0[j2], r1[j2]);
            m.push_triangle(r0[j], r1[j2], r1[j]);
        }
    }
    if !closed {
        // both caps fan out from the ring's first point: a blend's section is
        // concave, and only from that point does a fan stay inside it
        let first: Vec<Pnt> = rings[0][..1].iter().chain(rings[0][1..].iter().rev()).cloned().collect();
        m.push_polygon(&first);
        m.push_polygon(&rings[nr - 1]);
    }
    solid_from_tris(m)
}

/// Why a blend of `size` cannot fit on the `edges` of `solid`, or None
/// when it fits. A fillet (or chamfer) meets each face of an edge at a line
/// `k` away from the edge; when that line falls off the face, the blend has no
/// room. OCCT raises for these, so a build must not quietly keep the input
/// body instead (#1800 in cadbuildr/monorepo).
pub fn blend_misfit(
    solid: &Solid,
    edges: &[Edge],
    size: f64,
    size_end: Option<f64>,
    mode: BlendMode,
    size2: Option<f64>,
) -> Option<String> {
    let sharp: Vec<&Edge> = edges.iter().filter(|e| e.convex() || e.concave()).collect();
    if sharp.is_empty() || !(size > 0.0) {
        return None;
    }
    let mesh = solid.mesh();
    let size_max = size_end.map_or(size, |s1| size.max(s1));
    let what = if mode == BlendMode::Chamfer { "distance" } else { "radius" };
    for e in sharp {
        let th = e.t1.dot(e.t2).clamp(-1.0, 1.0).acos();
        let (k1, k2) = if mode == BlendMode::Chamfer {
            (size_max, size2.unwrap_or(size_max))
        } else {
            let k = size_max / (th / 2.0).tan();
            (k, k)
        };
        // Test points on the tangent lines, a hair inside the faces' interior
        // (just under the surface, just short of the line).
        let eps = 1e-6 * size_max.max(1.0);
        let starts = match e.kind {
            EdgeKind::Line => vec![e.midpoint(), e.a + (e.b - e.a) * 0.25, e.a + (e.b - e.a) * 0.75],
            EdgeKind::Circle => vec![e.a],
        };
        // On a face that tapers (the end of a wedge) the line may fall off near
        // the thin end only; the neighbouring blend trims it there. So the
        // blend has no room only where it runs off all along the edge.
        let runs_off = |p: &Pnt| {
            let q1 = *p + e.t1 * (k1 * (1.0 - 1e-4)) - e.n1 * eps;
            let q2 = *p + e.t2 * (k2 * (1.0 - 1e-4)) - e.n2 * eps;
            !crate::iou::point_in_mesh(&mesh, q1) || !crate::iou::point_in_mesh(&mesh, q2)
        };
        if starts.iter().all(runs_off) {
            let p = starts[0];
            return Some(format!(
                "{what} {size_max} is larger than the edges allow (the blend runs off a face next to the edge at ({:.3}, {:.3}, {:.3}))",
                p.x, p.y, p.z
            ));
        }
    }
    None
}

/// One straight stretch of a blended outline, running `a` to `b`. Side 0 and
/// side 1 are the two faces it lies between.
#[derive(Clone)]
struct Run {
    a: Pnt,
    b: Pnt,
    n: [Pnt; 2],
    t: [Pnt; 2],
    /// Whether side 0 is the edge's face 2 (matters to a two-distance chamfer).
    swapped: bool,
}

impl Run {
    fn of(e: &Edge) -> Run {
        Run { a: e.a, b: e.b, n: [e.n1, e.n2], t: [e.t1, e.t2], swapped: false }
    }
    fn dir(&self) -> Pnt {
        unit(self.b - self.a)
    }
    fn length(&self) -> f64 {
        (self.b - self.a).norm()
    }
    fn reversed(&self) -> Run {
        Run { a: self.b, b: self.a, ..self.clone() }
    }
    fn mirrored(&self) -> Run {
        Run {
            n: [self.n[1], self.n[0]],
            t: [self.t[1], self.t[0]],
            swapped: !self.swapped,
            ..self.clone()
        }
    }
    /// The blend's section at `at`, sides in this run's order. The blend
    /// surface reaches a little past both faces, so the cut crosses them
    /// instead of ending on them; the first point is outside the body and the
    /// others lie along the blend.
    fn section(&self, at: Pnt, size: f64, mode: BlendMode, size2: Option<f64>) -> Vec<Pnt> {
        let mut s = if self.swapped {
            let mut s = blend_section(at, self.t[1], self.t[0], size, mode, size2);
            s[1..].reverse();
            s
        } else {
            blend_section(at, self.t[0], self.t[1], size, mode, size2)
        };
        let k = s.len() - 1;
        let past = if mode == BlendMode::Chamfer { 0.01 } else { 0.05 };
        let (first, last) = ((s[1] - s[2]) * past, (s[k] - s[k - 1]) * past);
        s[1] = s[1] + first;
        s[k] = s[k] + last;
        s
    }
}

/// `sec`, a section of a sweep along `d`, slid along it onto the plane through
/// `v` with normal `m`.
fn onto_plane(sec: &[Pnt], d: Pnt, v: Pnt, m: Pnt) -> Vec<Pnt> {
    let k = 1.0 / d.dot(m);
    sec.iter().map(|p| *p + d * ((v - *p).dot(m) * k)).collect()
}

/// The section `p` and `q` share where one ends and the other starts: in the
/// plane that halves the corner. None when their sweeps do not meet there.
fn mitre(
    p: &Run,
    q: &Run,
    size: f64,
    mode: BlendMode,
    size2: Option<f64>,
) -> Option<Vec<Pnt>> {
    let (dp, dq) = (p.dir(), q.dir());
    if dp.dot(dq) < -0.9 {
        return None;
    }
    let m = unit(dp + dq);
    let sp = onto_plane(&p.section(p.b, size, mode, size2), dp, p.b, m);
    let sq = onto_plane(&q.section(q.a, size, mode, size2), dq, p.b, m);
    let near = 0.02 * size;
    (sp.len() == sq.len() && sp.iter().zip(&sq).all(|(x, y)| (*x - *y).norm() < near))
        .then(|| sp.iter().zip(&sq).map(|(x, y)| (*x + *y) * 0.5).collect())
}

/// `q` turned round and mirrored so that it carries on from the end of `p`
/// with the same face on the same side; None when they share no face.
fn carry_on(p: &Run, q: &Run, tol: f64, two_sizes: bool) -> Option<Run> {
    let q = if (q.a - p.b).norm() <= tol { q.clone() } else { q.reversed() };
    let same = |x: Pnt, y: Pnt| x.dot(y) > 1.0 - 1e-6;
    let fits = |q: &Run| {
        // one flat face along both, or a curve that is smooth on both sides
        same(p.n[0], q.n[0])
            || same(p.n[1], q.n[1])
            || (0..2).all(|k| p.n[k].dot(q.n[k]) > FEATURE_ANGLE.cos())
    };
    let m = q.mirrored();
    let score = |r: &Run| p.n[0].dot(r.n[0]) + p.n[1].dot(r.n[1]);
    let r = if score(&m) > score(&q) { m } else { q };
    (fits(&r) && !(two_sizes && r.swapped != p.swapped)).then_some(r)
}

/// Edges as outlines: runs that follow one another, and whether the
/// last leads back to the first. A corner where more than two blended edges
/// meet ends the outlines there.
fn outlines(edges: &[Edge], tol: f64, two_sizes: bool) -> Vec<(Vec<Run>, bool)> {
    let runs: Vec<Run> = edges
        .iter()
        .flat_map(|e| match e.kind {
            EdgeKind::Line => vec![Run::of(e)],
            EdgeKind::Circle => e.facets.iter().map(Run::of).collect(),
        })
        .collect();
    let mut ends = TriMesh::new();
    ends.verts = runs.iter().flat_map(|r| [r.a, r.b]).collect();
    let corner = ends.corner_ids(tol);
    let mut at: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, &c) in corner.iter().enumerate() {
        at.entry(c).or_default().push(i / 2);
    }
    let mut used = vec![false; runs.len()];
    let mut out = Vec::new();
    for i in 0..runs.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let mut chain = vec![runs[i].clone()];
        let mut closed = false;
        // on from the end, then turned round and on from the start
        for start in [2 * i + 1, 2 * i] {
            let (mut last, mut from) = (i, corner[start]);
            loop {
                let here = &at[&from];
                let Some(&j) = here.iter().find(|&&j| j != last).filter(|_| here.len() == 2) else {
                    break;
                };
                let p = &chain[chain.len() - 1];
                if used[j] {
                    closed = j == i
                        && chain.len() > 2
                        && carry_on(p, &chain[0], tol, two_sizes)
                            .is_some_and(|r| r.swapped == chain[0].swapped);
                    break;
                }
                let Some(r) = carry_on(p, &runs[j], tol, two_sizes) else {
                    break;
                };
                used[j] = true;
                chain.push(r);
                let far = if corner[2 * j] == from { 2 * j + 1 } else { 2 * j };
                (last, from) = (j, corner[far]);
            }
            if closed {
                break;
            }
            chain = chain.iter().rev().map(Run::reversed).collect();
        }
        out.push((chain, closed));
    }
    out
}

/// The normal of the face an edge along `d` ends at in `at`: of the faces there
/// that are not the edge's own two (`sides`), the one most across the edge.
fn end_face(mesh: &TriMesh, at: Pnt, d: Pnt, sides: [Pnt; 2]) -> Option<Pnt> {
    let tol = 1e-6 * scale_of(mesh);
    mesh.tris
        .iter()
        .map(|t| t.map(|i| mesh.verts[i]))
        .filter(|t| t.iter().any(|p| (*p - at).norm() <= tol))
        .map(|[a, b, c]| (b - a).cross(c - a))
        .filter(|n| n.norm() > tol * tol)
        .map(unit)
        .filter(|n| n.dot(d) > 0.1 && sides.iter().all(|s| s.dot(*n) < 1.0 - 1e-6))
        .max_by(|p, q| p.dot(d).total_cmp(&q.dot(d)))
}

/// The tools that cut (or `fill`) one outline: a single sweep, mitred at its corners.
/// Where a corner turns tighter than the blend is wide the sweep would run
/// backwards, so it stops there and starts again: both parts then simply run
/// out through the corner, which is exact on a convex one.
fn outline_tools(
    solid: &Solid,
    chain: &[Run],
    closed: bool,
    size: f64,
    mode: BlendMode,
    size2: Option<f64>,
    fill: bool,
) -> Vec<Solid> {
    let n = chain.len();
    // joint[i]: the section shared by run i and the one after it
    let mut joint: Vec<Option<Vec<Pnt>>> = (0..n)
        .map(|i| {
            (i + 1 < n || closed)
                .then(|| mitre(&chain[i], &chain[(i + 1) % n], size, mode, size2))
                .flatten()
        })
        .collect();
    let ends = |joint: &[Option<Vec<Pnt>>], i: usize| {
        let r = &chain[i];
        let plain = |at: Pnt| r.section(at, size, mode, size2);
        let start = joint[(i + n - 1) % n].clone().unwrap_or_else(|| plain(r.a));
        let end = joint[i].clone().unwrap_or_else(|| plain(r.b));
        (start, end)
    };
    loop {
        let mut stable = true;
        for i in 0..n {
            let d = chain[i].dir();
            let (s, e) = ends(&joint, i);
            if s.iter().zip(&e).all(|(p, q)| (*q - *p).dot(d) > 1e-6 * size) {
                continue;
            }
            let short = |ring: &[Pnt], at: Pnt, d: Pnt| {
                ring[1..].iter().map(|p| (*p - at).dot(d)).fold(0.0, f64::min)
            };
            let before = short(&s, chain[i].a, d * -1.0);
            let after = short(&e, chain[i].b, d);
            let k = if after <= before { i } else { (i + n - 1) % n };
            if joint[k].take().is_some() {
                stable = false;
            }
        }
        if stable {
            break;
        }
    }
    // a plain end reaches past the edge, unless the body carries on there
    // (the edge stops at a wall)
    let mesh = solid.mesh();
    let past = |r: &Run, at: Pnt, d: Pnt| -> Vec<Pnt> {
        let sec = r.section(at, size, mode, size2);
        let ext = 1e-3 * size;
        let mid = at + (sec[1] + sec[sec.len() - 1] - at * 2.0) * 0.25;
        let wall = crate::iou::point_in_mesh(mesh, mid + d * ext);
        if fill && !wall {
            // added material ends in the face the edge ends at
            return match end_face(mesh, at, d, r.n) {
                Some(m) => onto_plane(&sec, d, at, m),
                None => sec,
            };
        }
        // removed material reaches past an end, added material into a wall
        let by = if wall == fill { ext } else { 0.0 };
        sec.iter().map(|p| *p + d * by).collect()
    };
    let start_at = (0..n).find(|&i| joint[i].is_none()).map_or(0, |i| (i + 1) % n);
    let whole = joint.iter().all(|j| j.is_some());
    // A closed outline with one stop would start and end in the same corner,
    // and a tool must not overlap itself: make it two that meet half-way.
    let stops = joint.iter().filter(|j| j.is_none()).count();
    let half = (closed && stops == 1).then_some((start_at + n / 2) % n);
    let face = blend_faces(chain, closed);
    let mut faces = Vec::new();
    let mut tools: Vec<Solid> = Vec::new();
    let mut i = 0;
    while i < n {
        let mut rings: Vec<Vec<Pnt>> = Vec::new();
        let mut of: Vec<usize> = Vec::new();
        loop {
            let k = (start_at + i) % n;
            let r = &chain[k];
            if rings.is_empty() {
                rings.push(match &joint[(k + n - 1) % n] {
                    Some(j) => j.clone(),
                    None => past(r, r.a, r.dir() * -1.0),
                });
            }
            of.push(k);
            i += 1;
            match &joint[k] {
                Some(_) if whole && i == n => break,
                Some(j) => {
                    rings.push(j.clone());
                    if half == Some(k) {
                        break;
                    }
                }
                None => {
                    rings.push(past(r, r.b, r.dir()));
                    break;
                }
            }
        }
        for (at, k) in of.iter().enumerate() {
            let (r0, r1) = (&rings[at], &rings[(at + 1) % rings.len()]);
            for j in 1..r0.len() - 1 {
                faces.push(([r0[j], r0[j + 1], r1[j + 1]], face[*k]));
                faces.push(([r0[j], r1[j + 1], r1[j]], face[*k]));
            }
        }
        tools.push(skin(&rings, whole));
    }
    // One record for the outline: a curve cut by several tools is one face.
    if let Some(tool) = tools.first_mut() {
        tool.add_patch(SmoothPatch::new(faces));
    }
    tools
}

/// The blend's faces, for `face_topology`, by run: one along each straight run,
/// one along each curve (runs of like length that turn little from one to the
/// next).
fn blend_faces(chain: &[Run], closed: bool) -> Vec<u32> {
    let curve = |i: usize, j: usize| {
        let (p, q) = (&chain[i], &chain[j]);
        let turn = p.dir().dot(q.dir()).clamp(-1.0, 1.0).acos();
        let (x, y) = (p.length(), q.length());
        turn > 1e-6 && turn < FEATURE_ANGLE && x.max(y) < 3.0 * x.min(y)
    };
    let mut face = vec![0u32; chain.len()];
    for i in 1..chain.len() {
        face[i] = face[i - 1] + u32::from(!curve(i - 1, i));
    }
    let last = face[chain.len() - 1];
    if closed && last > 0 && curve(chain.len() - 1, 0) {
        for f in &mut face {
            if *f == last {
                *f = 0;
            }
        }
    }
    face
}

/// Put fillets / chamfers of `size` on the `edges` of `solid`: outward edges are
/// cut, inside corners are filled. `size_end` makes the radius of a fillet on a
/// straight outward edge vary linearly from `size` at the edge start to
/// `size_end` at its end. Returns the solid and the number of cuts and fills, or
/// why it could not be built.
///
/// Edges that follow one another are cut by one tool swept along all of them.
/// One tool per edge does not work on an outline: at an inside corner two
/// tools with square ends leave a wedge between them, and along a curve made
/// of short edges those wedges are a comb.
pub fn blend(
    solid: &Solid,
    edges: &[Edge],
    size: f64,
    size_end: Option<f64>,
    mode: BlendMode,
    size2: Option<f64>,
) -> Result<(Solid, usize), String> {
    let mut tools: Vec<Solid> = Vec::new();
    let varying = size_end.filter(|s1| (s1 - size).abs() > 1e-12);
    let tol = 1e-6 * scale_of(solid.mesh());
    let two_sizes = mode == BlendMode::Chamfer && size2.is_some_and(|d| (d - size).abs() > 1e-12);

    let inside: Vec<Edge> = edges.iter().filter(|e| e.concave()).cloned().collect();
    if varying.is_some() && !inside.is_empty() {
        return Err(VARYING_INSIDE.into());
    }
    if !inside.is_empty() {
        // An outward edge that stands on a corner of an inside outline (a boss on
        // a plate) is rounded first, and the fill then runs around the round. Two
        // fills that meet in a sharp seam there cannot be rounded afterwards: the
        // seam runs out to nothing, and what is cut along it are splinters.
        let (corners, outward): (Vec<Edge>, Vec<Edge>) = edges
            .iter()
            .filter(|e| e.convex())
            .cloned()
            .partition(|e| mode == BlendMode::Fillet && stands_on_corner(e, &inside, 10.0 * tol));
        let (body, inside, cuts) = if corners.is_empty() {
            (solid.clone(), inside, 0)
        } else {
            let (body, n) = blend(solid, &corners, size, None, mode, size2)?;
            let inside = edges_after(solid, &body, &inside, Edge::concave, tol);
            (body, inside, n)
        };
        let fills: Vec<Solid> = outlines(&inside, tol, two_sizes)
            .iter()
            .flat_map(|(chain, closed)| outline_tools(&body, chain, *closed, size, mode, size2, true))
            .collect();
        let filled = fill_in_passes(&body, &fills)
            .ok_or("the body breaks into too many pieces: use fewer edges, or another size")?;
        if outward.is_empty() {
            return Ok((filled, cuts + fills.len()));
        }
        let mut now = edges_after(&body, &filled, &outward, Edge::convex, tol);
        if !corners.is_empty() {
            // away from the fill the edges are cut as drawn, not as the rounds
            // above left them: the rounds of one corner meet in a ball
            let near = 10.0 * tol;
            let apart = |e: &&Edge| !inside.iter().any(|i| [i.a, i.b].iter().any(|p| e.holds(*p, near)));
            let drawn: Vec<Edge> = outward.iter().filter(apart).cloned().collect();
            now.retain(|e| !drawn.iter().any(|d| d.holds(e.midpoint(), near)));
            now.extend(drawn);
        }
        let (out, n) = blend(&filled, &now, size, None, mode, size2)?;
        return Ok((out, n + cuts + fills.len()));
    }

    let mut plain: Vec<Edge> = Vec::new();
    for e in edges.iter().filter(|e| e.convex()) {
        match (e.kind, varying) {
            (EdgeKind::Line, Some(s1)) => {
                let d = e.direction();
                let ext = 1e-3 * size;
                let a = e.a - d * ext;
                let len = e.length() + 2.0 * ext;
                let n = 24;
                let rings: Vec<Vec<Pnt>> = (0..=n)
                    .map(|i| {
                        let f = i as f64 / n as f64;
                        let r = size + (s1 - size) * f;
                        blend_section(a + d * (len * f), e.t1, e.t2, r, mode, size2)
                    })
                    .collect();
                tools.push(skin(&rings, false));
            }
            _ => plain.push(e.clone()),
        }
    }
    for (chain, closed) in outlines(&plain, tol, two_sizes) {
        tools.extend(outline_tools(solid, &chain, closed, size, mode, size2, false));
    }
    if tools.is_empty() {
        return Ok((solid.clone(), 0));
    }
    let count = tools.len();
    // Neighbouring tools overlap at shared corners with nearly coplanar faces,
    // which a single union of all tools mis-classifies: those are cut one after
    // the other. Tools apart from each other share a pass over the body.
    // Where a cut leaves splinters that cannot be merged again, every further
    // one multiplies them, until the memory runs out. That is rare, and which
    // cuts do it is luck: try shared passes, then one cut per tool, then say so.
    let given: usize = tools.iter().chain([solid]).map(|s| s.mesh().tris.len()).sum();
    let one_each = || tools.chunks(1).map(<[Solid]>::to_vec).collect();
    let out = cut_in_passes(solid, passes(&tools), GROWTH * given)
        .or_else(|| cut_in_passes(solid, one_each(), MOST_TRIANGLES.max(GROWTH_ONE_EACH * given)))
        .ok_or("the body breaks into too many pieces: use fewer edges, or another size")?;
    Ok((out, count))
}

pub const VARYING_INSIDE: &str = "a radius that varies along the edge is not supported on an inside corner";

/// Whether an end of `e` is where two of the `inside` edges meet.
fn stands_on_corner(e: &Edge, inside: &[Edge], near: f64) -> bool {
    e.kind == EdgeKind::Line
        && [e.a, e.b].iter().any(|p| {
            let ends = inside.iter().filter(|i| [i.a, i.b].iter().any(|q| (*q - *p).norm() <= near));
            ends.count() >= 2
        })
}

/// The edges to blend once other blends are made: what is left of `wanted`, and
/// the edges those blends made that carry on from them (an outline that ran
/// through an inside corner now runs along the end of its fill). `side`: outward
/// or inside edges.
fn edges_after(before: &Solid, after: &Solid, wanted: &[Edge], side: fn(&Edge) -> bool, tol: f64) -> Vec<Edge> {
    let near = 10.0 * tol;
    let old = find_edges(before);
    let on = |es: &[Edge], e: &Edge| es.iter().any(|o| o.holds(e.midpoint(), near));
    let (mut keep, rest): (Vec<Edge>, Vec<Edge>) =
        find_edges(after).into_iter().filter(side).partition(|e| on(wanted, e));
    let mut made: Vec<Edge> = rest.into_iter().filter(|e| !on(&old, e)).collect();
    loop {
        let meets = |e: &Edge| {
            keep.iter().any(|k| [e.a, e.b].iter().any(|p| (*p - k.a).norm() <= near || (*p - k.b).norm() <= near))
        };
        let (next, left): (Vec<Edge>, Vec<Edge>) = made.into_iter().partition(meets);
        if next.is_empty() {
            return keep;
        }
        keep.extend(next);
        made = left;
    }
}

/// Add the tools to the body, those that do not meet in one go. `None` when the
/// result has too many triangles, as for cuts.
fn fill_in_passes(solid: &Solid, tools: &[Solid]) -> Option<Solid> {
    let given: usize = tools.iter().chain([solid]).map(|s| s.mesh().tris.len()).sum();
    let most = MOST_TRIANGLES.max(GROWTH_ONE_EACH * given);
    passes(tools).iter().try_fold(solid.clone(), |out, pass| {
        let out = pass.iter().fold(out, |out, tool| fuse(&out, tool));
        (out.mesh().tris.len() <= most).then_some(out)
    })
}

/// How many times the triangles of the body and its tools a blend may reach
/// in shared passes. More, and one cut per tool may do better.
const GROWTH: usize = 3;
/// The same with one cut per tool, where more is an error. A blend with few
/// tools can pass 20 times and still build, so never below `MOST_TRIANGLES`:
/// that many still fit in memory.
const GROWTH_ONE_EACH: usize = 20;
const MOST_TRIANGLES: usize = 1_000_000;

/// Cut the tools pass by pass, or `None` once there are more than `most`
/// triangles.
fn cut_in_passes(solid: &Solid, passes: Vec<Vec<Solid>>, most: usize) -> Option<Solid> {
    passes.iter().try_fold(solid.clone(), |out, pass| {
        let out = cut_all(&out, pass);
        (out.mesh().tris.len() <= most).then_some(out)
    })
}

/// Sort `tools` into passes: no two in one pass meet, and of two that meet the
/// earlier one is in the earlier pass.
fn passes(tools: &[Solid]) -> Vec<Vec<Solid>> {
    let mut out: Vec<Vec<Solid>> = Vec::new();
    let mut boxes: Vec<Vec<BBox>> = Vec::new();
    for t in tools {
        let b = t.bbox();
        let gap = 1e-3 * (0..3).map(|k| b.max[k] - b.min[k]).fold(0.0, f64::max);
        let meets = |o: &BBox| {
            (0..3).all(|k| b.min[k] <= o.max[k] + gap && o.min[k] <= b.max[k] + gap)
        };
        let at = boxes.iter().rposition(|pass| pass.iter().any(meets)).map_or(0, |i| i + 1);
        if at == out.len() {
            out.push(Vec::new());
            boxes.push(Vec::new());
        }
        out[at].push(t.clone());
        boxes[at].push(b);
    }
    out
}

#[cfg(test)]
mod pass_tests {
    use super::*;

    fn cube(x: f64, size: f64) -> Solid {
        make_box(Pnt::new(x, 0.0, 0.0), size, size, size)
    }

    #[test]
    fn tools_that_meet_keep_their_order_and_the_others_share_a_pass() {
        // the 2nd meets the 1st, the 4th the 2nd; the 3rd stands alone
        let tools = [cube(0.0, 2.0), cube(1.0, 3.0), cube(20.0, 2.0), cube(3.5, 2.0)];
        let at: Vec<Vec<f64>> = passes(&tools)
            .iter()
            .map(|pass| pass.iter().map(|t| t.bbox().min[0]).collect())
            .collect();
        assert_eq!(at, [vec![0.0, 20.0], vec![1.0], vec![3.5]]);
    }

    #[test]
    fn a_body_that_grows_past_the_limit_is_given_up() {
        let body = cube(0.0, 10.0);
        let hole = make_box(Pnt::new(4.0, 4.0, -1.0), 2.0, 2.0, 12.0);
        let cut = |most| cut_in_passes(&body, vec![vec![hole.clone()]], most);
        assert_eq!(cut(1000).expect("a plain hole").volume().round(), 960.0);
        assert!(cut(12).is_none());
    }
}

// ===================================================================
// Faces
// ===================================================================

/// A face of a mesh solid: triangles joined across smooth edges.
#[derive(Clone, Debug)]
pub struct MFace {
    pub tris: Vec<[Pnt; 3]>,
    /// (unit outward normal, plane offset) when every triangle is coplanar.
    pub plane: Option<(Pnt, f64)>,
}

impl MFace {
    pub fn points(&self) -> impl Iterator<Item = &Pnt> {
        self.tris.iter().flat_map(|t| t.iter())
    }
    pub fn bbox_diag(&self) -> f64 {
        let mut b = BBox::empty();
        for p in self.points() {
            b.add(*p);
        }
        Pnt::new(
            b.max[0] - b.min[0],
            b.max[1] - b.min[1],
            b.max[2] - b.min[2],
        )
        .norm()
    }
    pub fn distance(&self, p: Pnt) -> f64 {
        self.tris
            .iter()
            .map(|t| point_triangle_distance(p, t[0], t[1], t[2]))
            .fold(f64::INFINITY, f64::min)
    }
    /// Boundary loops (directed as the face's triangles run them).
    pub fn boundary_loops(&self) -> Vec<Vec<Pnt>> {
        let m = self.mesh().welded(1e-7);
        let mut count: HashMap<(usize, usize), i32> = HashMap::new();
        for t in &m.tris {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                *count.entry((a.min(b), a.max(b))).or_insert(0) += 1;
            }
        }
        let mut next: HashMap<usize, usize> = HashMap::new();
        for t in &m.tris {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                if count[&(a.min(b), a.max(b))] == 1 {
                    next.insert(a, b);
                }
            }
        }
        let mut loops = Vec::new();
        let mut seen: std::collections::HashSet<usize> = Default::default();
        let mut starts: Vec<usize> = next.keys().copied().collect();
        starts.sort();
        for s in starts {
            if seen.contains(&s) {
                continue;
            }
            let mut lp = Vec::new();
            let mut cur = s;
            while seen.insert(cur) {
                lp.push(m.verts[cur]);
                match next.get(&cur) {
                    Some(&n) => cur = n,
                    None => break,
                }
            }
            if lp.len() >= 3 {
                loops.push(lp);
            }
        }
        loops
    }
    pub fn mesh(&self) -> TriMesh {
        let mut m = TriMesh::new();
        for t in &self.tris {
            m.push_triangle(t[0], t[1], t[2]);
        }
        m
    }
}

fn point_triangle_distance(p: Pnt, a: Pnt, b: Pnt, c: Pnt) -> f64 {
    // Ericson, Real-Time Collision Detection 5.1.5
    let (ab, ac, ap) = (b - a, c - a, p - a);
    let (d1, d2) = (ab.dot(ap), ac.dot(ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return (p - a).norm();
    }
    let bp = p - b;
    let (d3, d4) = (ab.dot(bp), ac.dot(bp));
    if d3 >= 0.0 && d4 <= d3 {
        return (p - b).norm();
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return (p - (a + ab * v)).norm();
    }
    let cp = p - c;
    let (d5, d6) = (ab.dot(cp), ac.dot(cp));
    if d6 >= 0.0 && d5 <= d6 {
        return (p - c).norm();
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return (p - (a + ac * w)).norm();
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return (p - (b + (c - b) * w)).norm();
    }
    let denom = 1.0 / (va + vb + vc);
    let (v, w) = (vb * denom, vc * denom);
    (p - (a + ab * v + ac * w)).norm()
}

/// Faces of a mesh solid.
pub fn find_faces(solid: &Solid) -> Vec<MFace> {
    let scale = scale_of(solid.mesh());
    let m = solid.mesh().welded(1e-7 * scale).conformed(1e-7 * scale);
    let nt = m.tris.len();
    let normals: Vec<Pnt> = m
        .tris
        .iter()
        .map(|t| unit((m.verts[t[1]] - m.verts[t[0]]).cross(m.verts[t[2]] - m.verts[t[0]])))
        .collect();
    let mut edge_tris: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for (i, t) in m.tris.iter().enumerate() {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            edge_tris.entry((a.min(b), a.max(b))).or_default().push(i);
        }
    }
    // union-find over smooth edges
    let mut parent: Vec<usize> = (0..nt).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    for ts in edge_tris.values() {
        if ts.len() != 2 {
            continue;
        }
        let (i, j) = (ts[0], ts[1]);
        if normals[i].dot(normals[j]).clamp(-1.0, 1.0).acos() < FEATURE_ANGLE {
            let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
            if ri != rj {
                parent[ri] = rj;
            }
        }
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut gorder = Vec::new();
    for i in 0..nt {
        if normals[i].norm() < 0.5 {
            continue;
        }
        let r = find(&mut parent, i);
        groups
            .entry(r)
            .or_insert_with(|| {
                gorder.push(r);
                Vec::new()
            })
            .push(i);
    }
    let mut faces = Vec::new();
    for r in gorder {
        let ids = &groups[&r];
        let tris: Vec<[Pnt; 3]> = ids
            .iter()
            .map(|&i| {
                let t = m.tris[i];
                [m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]]
            })
            .collect();
        // area-weighted normal; planar when every vertex lies on its plane
        let mut n = Pnt::new(0.0, 0.0, 0.0);
        for t in &tris {
            n = n + (t[1] - t[0]).cross(t[2] - t[0]);
        }
        let n = unit(n);
        let d = tris[0][0].dot(n);
        let planar = n.norm() > 0.5
            && tris
                .iter()
                .flat_map(|t| t.iter())
                .all(|p| (p.dot(n) - d).abs() <= 1e-6 * scale.max(1.0));
        faces.push(MFace {
            tris,
            plane: planar.then_some((n, d)),
        });
    }
    faces
}

/// Faces a (world-placed) rule selects.
pub fn select_faces(faces: &[MFace], rule: &Rule) -> Vec<usize> {
    match rule {
        Rule::ContainsPoint(p) => {
            let d: Vec<f64> = faces.iter().map(|f| f.distance(*p)).collect();
            let exact: Vec<usize> = (0..faces.len()).filter(|&i| d[i] <= 1e-3).collect();
            if !exact.is_empty() {
                return exact;
            }
            // a point on a curved face lies off the facets by up to the sagitta
            let best = (0..faces.len())
                .filter(|&i| faces[i].plane.is_none() && d[i] <= 0.02 * faces[i].bbox_diag())
                .min_by(|&a, &b| d[a].partial_cmp(&d[b]).unwrap());
            best.into_iter().collect()
        }
        Rule::And(rs) => {
            let mut keep: Vec<usize> = (0..faces.len()).collect();
            for r in rs {
                let s = select_faces(faces, r);
                keep.retain(|i| s.contains(i));
            }
            keep
        }
        Rule::Either(rs) => {
            let mut out: Vec<usize> = Vec::new();
            for r in rs {
                for i in select_faces(faces, r) {
                    if !out.contains(&i) {
                        out.push(i);
                    }
                }
            }
            out.sort();
            out
        }
        _ => (0..faces.len())
            .filter(|&i| face_matches(&faces[i], rule))
            .collect(),
    }
}

fn face_matches(f: &MFace, rule: &Rule) -> bool {
    match rule {
        Rule::All => true,
        Rule::InPlane { origin, normal } => {
            let n = unit(*normal);
            f.points()
                .all(|p| (*p - *origin).dot(n).abs() <= 1e-4 * p.norm().max(1.0))
        }
        Rule::InDirection(d) => f
            .plane
            .is_some_and(|(n, _)| (n.dot(unit(*d)).abs() - 1.0).abs() < 1e-6),
        Rule::InBox { lo, hi } => f.points().all(|p| {
            p.x >= lo.x - 1e-6
                && p.x <= hi.x + 1e-6
                && p.y >= lo.y - 1e-6
                && p.y <= hi.y + 1e-6
                && p.z >= lo.z - 1e-6
                && p.z <= hi.z + 1e-6
        }),
        Rule::OfType(t) => {
            let t = t.to_ascii_uppercase();
            (t == "PLANE") == f.plane.is_some()
        }
        _ => false,
    }
}

// ===================================================================
// Convex polytopes and half-spaces
// ===================================================================

/// The convex polytope `{x : n·x <= d}` over `planes`, clipped to `bound`
/// (min, max corners). Empty when the planes enclose nothing.
pub fn polytope(planes: &[(Pnt, f64)], lo: Pnt, hi: Pnt) -> Solid {
    let p = |i: usize, j: usize, k: usize| {
        Pnt::new(
            if i == 0 { lo.x } else { hi.x },
            if j == 0 { lo.y } else { hi.y },
            if k == 0 { lo.z } else { hi.z },
        )
    };
    let mut polys: Vec<Vec<Pnt>> = vec![
        vec![p(0, 0, 0), p(0, 1, 0), p(1, 1, 0), p(1, 0, 0)],
        vec![p(0, 0, 1), p(1, 0, 1), p(1, 1, 1), p(0, 1, 1)],
        vec![p(0, 0, 0), p(1, 0, 0), p(1, 0, 1), p(0, 0, 1)],
        vec![p(0, 1, 0), p(0, 1, 1), p(1, 1, 1), p(1, 1, 0)],
        vec![p(0, 0, 0), p(0, 0, 1), p(0, 1, 1), p(0, 1, 0)],
        vec![p(1, 0, 0), p(1, 1, 0), p(1, 1, 1), p(1, 0, 1)],
    ];
    let span = (hi - lo).norm().max(1e-9);
    let eps = 1e-10 * span;
    for &(n0, d0) in planes {
        let nn = n0.norm();
        if nn < 1e-12 {
            continue;
        }
        let (n, d) = (n0 * (1.0 / nn), d0 / nn);
        let mut cap: Vec<Pnt> = Vec::new();
        let mut next = Vec::new();
        for poly in &polys {
            let k = poly.len();
            let mut out = Vec::new();
            for i in 0..k {
                let (a, b) = (poly[i], poly[(i + 1) % k]);
                let (da, db) = (a.dot(n) - d, b.dot(n) - d);
                if da <= eps {
                    out.push(a);
                }
                if (da < -eps && db > eps) || (da > eps && db < -eps) {
                    let x = a + (b - a) * (da / (da - db));
                    out.push(x);
                    cap.push(x);
                } else if da.abs() <= eps {
                    cap.push(a);
                }
            }
            if out.len() >= 3 {
                next.push(out);
            }
        }
        polys = next;
        if polys.is_empty() {
            return Solid::empty();
        }
        // cap polygon on the plane, ordered counter-clockwise about n
        let mut uniq: Vec<Pnt> = Vec::new();
        for c in cap {
            if !uniq.iter().any(|u| (*u - c).norm() < 1e-9 * span) {
                uniq.push(c);
            }
        }
        if uniq.len() >= 3 {
            let ctr = uniq.iter().fold(Pnt::new(0.0, 0.0, 0.0), |a, q| a + *q)
                * (1.0 / uniq.len() as f64);
            let u = unit(n.any_perpendicular());
            let v = n.cross(u);
            uniq.sort_by(|a, b| {
                let (pa, pb) = (*a - ctr, *b - ctr);
                pa.dot(v)
                    .atan2(pa.dot(u))
                    .partial_cmp(&pb.dot(v).atan2(pb.dot(u)))
                    .unwrap()
            });
            polys.push(uniq);
        }
    }
    let mut m = TriMesh::new();
    for poly in &polys {
        m.push_polygon(poly);
    }
    let m = m.welded(1e-9 * span).conformed(1e-9 * span);
    let mut m = m;
    if m.signed_volume() < 0.0 {
        m.flip();
    }
    Solid::from_mesh(m)
}

/// Every triangle plane of a mesh (outward normal, offset), deduplicated.
pub fn facet_planes(mesh: &TriMesh) -> Vec<(Pnt, f64)> {
    let mut out: Vec<(Pnt, f64)> = Vec::new();
    let mut seen: std::collections::HashSet<[i64; 4]> = Default::default();
    let scale = scale_of(mesh);
    for t in &mesh.tris {
        let (a, b, c) = (mesh.verts[t[0]], mesh.verts[t[1]], mesh.verts[t[2]]);
        let n = (b - a).cross(c - a);
        if n.norm() < 1e-12 * scale * scale {
            continue;
        }
        let n = unit(n);
        let d = a.dot(n);
        let key = [
            (n.x * 1e7).round() as i64,
            (n.y * 1e7).round() as i64,
            (n.z * 1e7).round() as i64,
            (d / scale * 1e7).round() as i64,
        ];
        if seen.insert(key) {
            out.push((n, d));
        }
    }
    out
}

/// Whether a mesh solid is convex: every vertex lies inside every facet plane.
pub fn is_convex(mesh: &TriMesh) -> bool {
    let scale = scale_of(mesh);
    let planes = facet_planes(mesh);
    planes
        .iter()
        .all(|(n, d)| mesh.verts.iter().all(|v| v.dot(*n) <= d + 1e-6 * scale))
}

/// A box comfortably containing `solid` (corners), grown by `pad`.
pub fn bound_of(solid: &Solid, pad: f64) -> (Pnt, Pnt) {
    let b = solid.bbox();
    (
        Pnt::new(b.min[0] - pad, b.min[1] - pad, b.min[2] - pad),
        Pnt::new(b.max[0] + pad, b.max[1] + pad, b.max[2] + pad),
    )
}

/// The half-space `{x : n·x <= d}` inside the box `lo..hi`.
pub fn half_space(n: Pnt, d: f64, lo: Pnt, hi: Pnt) -> Solid {
    polytope(&[(n, d)], lo, hi)
}

/// Closed solid swept by translating a set of triangles (a face) by `v`.
pub fn extrude_tris(tris: &[[Pnt; 3]], v: Pnt) -> Solid {
    let mut m = TriMesh::new();
    for t in tris {
        m.push_triangle(t[0], t[2], t[1]);
        m.push_triangle(t[0] + v, t[1] + v, t[2] + v);
    }
    let face = MFace {
        tris: tris.to_vec(),
        plane: None,
    };
    for lp in face.boundary_loops() {
        let k = lp.len();
        for i in 0..k {
            let (a, b) = (lp[i], lp[(i + 1) % k]);
            m.push_triangle(a, b, b + v);
            m.push_triangle(a, b + v, a + v);
        }
    }
    solid_from_tris(m)
}

// ===================================================================
// Body modifiers
// ===================================================================

/// A deferred edit of the part's running body (an operation with no `solid`
/// input: it applies to whatever the part has built so far), or why it can't
/// be made.
#[derive(Clone)]
pub struct Modifier(pub Arc<dyn Fn(&Solid) -> Result<Solid, String> + Send + Sync>);

impl std::fmt::Debug for Modifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Modifier")
    }
}

// ===================================================================
// Face edits
// ===================================================================

/// Hollow `solid` inward by `t`, leaving `open` faces open. Exact for convex
/// solids (the cavity is the polytope of the facet planes moved in by `t`);
/// otherwise the cavity is the extrusion of the cross-section, which is right
/// for prisms (boxes, extruded profiles) opened on a cap.
pub fn shell(solid: &Solid, faces: &[MFace], open: &[usize], t: f64) -> Option<Solid> {
    let mesh = solid.mesh();
    let scale = scale_of(mesh);
    let (lo, hi) = bound_of(solid, 0.5 * scale + 2.0 * t.abs());
    let open_planes: Vec<(Pnt, f64)> = open.iter().filter_map(|&i| faces[i].plane).collect();
    let is_open = |n: Pnt, d: f64| {
        open_planes
            .iter()
            .any(|(on, od)| (on.dot(n) - 1.0).abs() < 1e-9 && (od - d).abs() < 1e-6 * scale)
    };
    if std::env::var("ISDAG_DEBUG").is_ok() {
        eprintln!(
            "shell: {} faces, open {:?}, convex {}",
            faces.len(),
            open,
            is_convex(mesh)
        );
    }
    if is_convex(mesh) {
        let planes: Vec<(Pnt, f64)> = facet_planes(mesh)
            .into_iter()
            .filter(|(n, d)| !is_open(*n, *d))
            .map(|(n, d)| (n, d - t))
            .collect();
        let inner = polytope(&planes, lo, hi);
        if inner.is_empty() {
            return None;
        }
        return Some(cut(solid, &inner));
    }
    // prism: an axis along which every face is either a cap or parallel
    for &fi in open {
        let Some((n, d)) = faces[fi].plane else {
            continue;
        };
        let walls_ok = faces.iter().all(|f| match f.plane {
            Some((m, _)) => (m.dot(n).abs() - 1.0).abs() < 1e-6 || m.dot(n).abs() < 1e-6,
            None => f.tris.iter().all(|tr| {
                let fn_ = unit((tr[1] - tr[0]).cross(tr[2] - tr[0]));
                fn_.dot(n).abs() < 1e-6
            }),
        });
        if !walls_ok {
            continue;
        }
        // cross-section = the bottom (opposite) cap faces, offset inward
        let bottom: Vec<&MFace> = faces
            .iter()
            .filter(|f| f.plane.is_some_and(|(m, _)| (m.dot(n) + 1.0).abs() < 1e-6))
            .collect();
        let zmin = bottom
            .iter()
            .filter_map(|f| f.plane.map(|(_, dd)| -dd))
            .fold(f64::INFINITY, f64::min);
        if !zmin.is_finite() {
            continue;
        }
        // a prism has caps only at its two ends
        let mid_cap = faces.iter().any(|f| {
            f.plane.is_some_and(|(m, dd)| {
                let lvl = dd * m.dot(n).signum();
                (m.dot(n).abs() - 1.0).abs() < 1e-6
                    && (lvl - d).abs() > 1e-6 * scale
                    && (lvl - zmin).abs() > 1e-6 * scale
            })
        });
        if mid_cap {
            continue;
        }
        let height = d - zmin;
        if height <= t {
            return None;
        }
        // section loops of the open cap: inset by t in the cap plane
        let cap = &faces[fi];
        let u = unit(n.any_perpendicular());
        let v = n.cross(u);
        let mut tools: Vec<Solid> = Vec::new();
        for lp in cap.boundary_loops() {
            let pts2: Vec<[f64; 2]> = lp.iter().map(|p| [p.dot(u), p.dot(v)]).collect();
            let area: f64 = (0..pts2.len())
                .map(|i| {
                    let (a, b) = (pts2[i], pts2[(i + 1) % pts2.len()]);
                    a[0] * b[1] - b[0] * a[1]
                })
                .sum::<f64>()
                * 0.5;
            if area <= 0.0 {
                continue; // a hole loop of the cap
            }
            let inset = ironstream::geom_offset_wire::offset_closed_wire(&pts2, -t);
            if inset.len() < 3 {
                continue;
            }
            let base = zmin + t;
            let pts3: Vec<Pnt> = inset
                .iter()
                .map(|q| u * q[0] + v * q[1] + n * base)
                .collect();
            let face = make_face(make_polygon(&pts3));
            tools.push(make_prism(&face, n * (height - t + 0.01 * scale)));
        }
        if tools.is_empty() {
            return None;
        }
        let tool = if tools.len() == 1 {
            tools.pop().unwrap()
        } else {
            fuse_all(&tools)
        };
        return Some(cut(solid, &tool));
    }
    shell_general(solid, faces, open, t)
}

/// The wall of a shell as the union of every closed face's slab (the face
/// swept `t` inward along its vertex normals) and, on each reflex edge, the
/// block between the two faces' offsets (OCCT's intersection join), clipped
/// to the solid. Sharp convex corners come out exact; curved faces follow
/// their facets.
fn shell_general(solid: &Solid, faces: &[MFace], open: &[usize], t: f64) -> Option<Solid> {
    let mut parts: Vec<Solid> = Vec::new();
    for (i, f) in faces.iter().enumerate() {
        if open.contains(&i) {
            continue;
        }
        let s = face_slab(f, t);
        if !s.is_empty() {
            parts.push(s);
        }
    }
    for e in find_edges(solid) {
        if e.convex() {
            continue;
        }
        let sec = |p: Pnt| vec![p, p - e.n1 * t, p - e.n1 * t - e.n2 * t, p - e.n2 * t];
        match e.kind {
            EdgeKind::Line => {
                let d = e.direction();
                let ext = 1e-4 * t;
                let a = e.a - d * ext;
                let face = make_face(make_polygon(&sec(a)));
                parts.push(make_prism(&face, d * (e.length() + 2.0 * ext)));
            }
            EdgeKind::Circle => {
                let base = sec(e.a);
                // the face normals at `a` turn with the circle
                let n = 64;
                let rings: Vec<Vec<Pnt>> = (0..n)
                    .map(|k| {
                        let ang = 2.0 * PI * k as f64 / n as f64;
                        base.iter()
                            .map(|p| e.center + rotate_about(*p - e.center, e.axis, ang))
                            .collect()
                    })
                    .collect();
                parts.push(skin(&rings, true));
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let dbg = std::env::var("ISDAG_DEBUG").is_ok();
    if dbg {
        for p in &parts {
            eprintln!(
                "shell part vol={:.3} open={}",
                p.volume(),
                p.mesh().open_edge_count(1e-7)
            );
        }
    }
    let wall = fuse_all(&parts);
    if dbg {
        eprintln!("wall vol={:.3}", wall.volume());
    }
    let out = common(solid, &wall);
    (!out.is_empty()).then_some(out)
}

/// A face swept `t` inward along its vertex normals, as a closed solid.
fn face_slab(f: &MFace, t: f64) -> Solid {
    let m = f.mesh().welded(1e-7);
    let mut vn = vec![Pnt::new(0.0, 0.0, 0.0); m.verts.len()];
    for tr in &m.tris {
        let n = (m.verts[tr[1]] - m.verts[tr[0]]).cross(m.verts[tr[2]] - m.verts[tr[0]]);
        for &k in tr {
            vn[k] = vn[k] + n;
        }
    }
    let inner: Vec<Pnt> = m
        .verts
        .iter()
        .zip(&vn)
        .map(|(v, n)| *v - unit(*n) * t)
        .collect();
    let mut out = TriMesh::new();
    for tr in &m.tris {
        out.push_triangle(m.verts[tr[0]], m.verts[tr[1]], m.verts[tr[2]]);
        out.push_triangle(inner[tr[0]], inner[tr[2]], inner[tr[1]]);
    }
    let mut count: HashMap<(usize, usize), i32> = HashMap::new();
    for tr in &m.tris {
        for k in 0..3 {
            let (a, b) = (tr[k], tr[(k + 1) % 3]);
            *count.entry((a.min(b), a.max(b))).or_insert(0) += 1;
        }
    }
    for tr in &m.tris {
        for k in 0..3 {
            let (a, b) = (tr[k], tr[(k + 1) % 3]);
            if count[&(a.min(b), a.max(b))] == 1 {
                out.push_triangle(m.verts[b], m.verts[a], inner[a]);
                out.push_triangle(m.verts[b], inner[a], inner[b]);
            }
        }
    }
    solid_from_tris(out)
}

/// Replace planar face `f` by the plane `(n2, d2)` over the face's footprint:
/// material between the old and new planes is added or removed inside the
/// prism the face sweeps along its normal. Exact when the face's neighbours
/// meet it at right angles (offset / move of a box face).
pub fn replace_plane(solid: &Solid, f: &MFace, n2: Pnt, d2: f64) -> Solid {
    let Some((n, d)) = f.plane else {
        return solid.clone();
    };
    let scale = scale_of(solid.mesh());
    let reach = 4.0 * scale + (d2 - d).abs() * 4.0;
    let (lo, hi) = {
        let (a, b) = bound_of(solid, reach);
        (a, b)
    };
    let back: Vec<[Pnt; 3]> = f
        .tris
        .iter()
        .map(|t| [t[0] - n * reach, t[1] - n * reach, t[2] - n * reach])
        .collect();
    let prism = extrude_tris(&back, n * (2.0 * reach));
    // remove: inside the prism, outside the new plane
    let above_new = half_space(-n2, -d2, lo, hi);
    let removed = cut(solid, &common(&prism, &above_new));
    // add: inside the prism, under the new plane, outside the old one
    let below_new = half_space(n2, d2, lo, hi);
    let above_old = half_space(-n, -d, lo, hi);
    let add = common(&common(&prism, &below_new), &above_old);
    if add.is_empty() || add.volume() < 1e-12 {
        removed
    } else {
        fuse(&removed, &add)
    }
}

/// Fill the void a deleted face bounded: the face (reversed) closed by a cap
/// on each of its boundary loops, fused into the solid.
pub fn delete_face(solid: &Solid, f: &MFace) -> Solid {
    let mut m = TriMesh::new();
    for t in &f.tris {
        m.push_triangle(t[0], t[2], t[1]);
    }
    for lp in f.boundary_loops() {
        let c = lp.iter().fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p) * (1.0 / lp.len() as f64);
        for i in 0..lp.len() {
            m.push_triangle(c, lp[i], lp[(i + 1) % lp.len()]);
        }
    }
    let void = solid_from_tris(m);
    if void.is_empty() {
        return solid.clone();
    }
    fuse(solid, &void)
}

/// Split a mesh solid into its connected shells, each cavity shell attached
/// to the shell that encloses it.
pub fn lumps(solid: &Solid) -> Vec<Solid> {
    let scale = scale_of(solid.mesh());
    let m = solid.mesh().welded(1e-7 * scale);
    let nt = m.tris.len();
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
    for i in 0..nt {
        let t = m.tris[i];
        let r = find(&mut parent, t[0]);
        groups
            .entry(r)
            .or_insert_with(|| {
                order.push(r);
                TriMesh::new()
            })
            .push_triangle(m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
    }
    let shells: Vec<TriMesh> = order
        .into_iter()
        .map(|r| groups.remove(&r).unwrap())
        .collect();
    let (outer, inner): (Vec<TriMesh>, Vec<TriMesh>) =
        shells.into_iter().partition(|s| s.signed_volume() >= 0.0);
    let mut outs: Vec<TriMesh> = outer;
    for cav in inner {
        let p = cav.verts[0];
        let host = outs.iter().position(|o| {
            let b = o.bbox();
            p.x >= b.min[0]
                && p.x <= b.max[0]
                && p.y >= b.min[1]
                && p.y <= b.max[1]
                && p.z >= b.min[2]
                && p.z <= b.max[2]
        });
        match host {
            Some(h) => outs[h].extend(&cav),
            None => {}
        }
    }
    outs.into_iter().map(Solid::from_mesh).collect()
}

// ===================================================================
// Sheets
// ===================================================================

/// The farthest a crease vertex goes when a sheet is thickened, in
/// thicknesses (a fold sharper than about 29 degrees is cut short).
const MAX_MITRE: f64 = 4.0;

/// Thicken an open sheet: its vertices moved `a` and `b` along their normals
/// (a < b) bound the solid, joined by walls along the sheet's open edges.
pub fn thicken_sheet(sheet: &TriMesh, a: f64, b: f64) -> Solid {
    thicken_faces(sheet, None, a, b)
}

/// [`thicken_sheet`] of a sheet whose faces are known (`faces`: the smooth
/// face of each triangle). The solid keeps them as a [`SmoothPatch`]: the two
/// offsets of each face, and one wall per smooth stretch of its open edge.
pub fn thicken_faces(sheet: &TriMesh, faces: Option<&[u32]>, a: f64, b: f64) -> Solid {
    let scale = scale_of(sheet);
    let (m, faces) = match faces {
        Some(f) => {
            let (m, f) = welded_faces(sheet, f, 1e-7 * scale);
            (m, Some(f))
        }
        None => (sheet.welded(1e-7 * scale), None),
    };
    let mut vn = vec![Pnt::new(0.0, 0.0, 0.0); m.verts.len()];
    let mut angles = vec![0.0; m.verts.len()];
    for tr in &m.tris {
        let (p0, p1, p2) = (m.verts[tr[0]], m.verts[tr[1]], m.verts[tr[2]]);
        // angle-weighted vertex normals keep creases square
        let n = unit((p1 - p0).cross(p2 - p0));
        for (k, &vi) in tr.iter().enumerate() {
            let (o, u, w) = (
                m.verts[vi],
                m.verts[tr[(k + 1) % 3]],
                m.verts[tr[(k + 2) % 3]],
            );
            let ang = unit(u - o).dot(unit(w - o)).clamp(-1.0, 1.0).acos();
            vn[vi] = vn[vi] + n * ang;
            angles[vi] += ang;
        }
    }
    // At a crease the vertex goes to the mitre, farther than the thickness:
    // the faces on both sides stay `a..b` thick along their whole width.
    let vn: Vec<Pnt> = vn
        .into_iter()
        .zip(angles)
        .map(|(n, ang)| unit(n) * (ang / n.norm()).max(1.0).min(MAX_MITRE))
        .collect();
    let lo: Vec<Pnt> = m.verts.iter().zip(&vn).map(|(v, n)| *v + *n * a).collect();
    let hi: Vec<Pnt> = m.verts.iter().zip(&vn).map(|(v, n)| *v + *n * b).collect();
    let mut out = TriMesh::new();
    for tr in &m.tris {
        out.push_triangle(hi[tr[0]], hi[tr[1]], hi[tr[2]]);
        out.push_triangle(lo[tr[0]], lo[tr[2]], lo[tr[1]]);
    }
    let mut count: HashMap<(usize, usize), i32> = HashMap::new();
    for tr in &m.tris {
        for k in 0..3 {
            let (x, y) = (tr[k], tr[(k + 1) % 3]);
            *count.entry((x.min(y), x.max(y))).or_insert(0) += 1;
        }
    }
    for tr in &m.tris {
        for k in 0..3 {
            let (x, y) = (tr[k], tr[(k + 1) % 3]);
            if count[&(x.min(y), x.max(y))] == 1 {
                out.push_triangle(hi[y], hi[x], lo[x]);
                out.push_triangle(hi[y], lo[x], lo[y]);
            }
        }
    }
    let ids = faces.map(|f| thickened_face_ids(&m, &f, &count));
    let patch = ids.map(|ids| {
        let tri = |t: &[usize; 3]| t.map(|i| out.verts[i]);
        SmoothPatch::new(out.tris.iter().map(tri).zip(ids).collect())
    });
    let mut solid = solid_from_tris(out);
    if let Some(p) = patch {
        solid.add_patch(p);
    }
    solid
}

/// `TriMesh::welded`, keeping the face of each triangle that is left.
fn welded_faces(sheet: &TriMesh, faces: &[u32], tol: f64) -> (TriMesh, Vec<u32>) {
    let key = |p: Pnt| [p.x, p.y, p.z].map(|x| (x / tol).round() as i64);
    let mut ids: HashMap<[i64; 3], usize> = HashMap::new();
    let mut m = TriMesh::new();
    let mut kept = Vec::with_capacity(faces.len());
    for (t, f) in sheet.tris.iter().zip(faces) {
        let w = t.map(|i| {
            let p = sheet.verts[i];
            *ids.entry(key(p)).or_insert_with(|| {
                m.verts.push(p);
                m.verts.len() - 1
            })
        });
        if w[0] != w[1] && w[1] != w[2] && w[2] != w[0] {
            m.tris.push(w);
            kept.push(*f);
        }
    }
    (m, kept)
}

/// The face of every triangle `thicken_faces` makes, in the order it makes
/// them. Neighbouring stretches of a face's open edge share a wall unless the
/// edge turns a corner between them.
fn thickened_face_ids(m: &TriMesh, faces: &[u32], count: &HashMap<(usize, usize), i32>) -> Vec<u32> {
    const CORNER_DEG: f64 = 30.0;
    let n = faces.iter().max().map_or(0, |f| f + 1);
    let mut ids: Vec<u32> = faces.iter().flat_map(|&f| [f, f + n]).collect();
    // open edges in the order the walls are made: (from, to, face)
    let mut open = Vec::new();
    for (tr, &f) in m.tris.iter().zip(faces) {
        for k in 0..3 {
            let (x, y) = (tr[k], tr[(k + 1) % 3]);
            if count[&(x.min(y), x.max(y))] == 1 {
                open.push((x, y, f));
            }
        }
    }
    let from: HashMap<usize, usize> = open.iter().enumerate().map(|(i, e)| (e.0, i)).collect();
    let next = |i: usize| -> Option<usize> {
        let (x, y, f) = open[i];
        let &j = from.get(&y)?;
        let (_, z, g) = open[j];
        let turn = unit(m.verts[y] - m.verts[x]).dot(unit(m.verts[z] - m.verts[y]));
        (f == g && turn > CORNER_DEG.to_radians().cos()).then_some(j)
    };
    let follows: HashSet<usize> = (0..open.len()).filter_map(next).collect();
    let mut wall = vec![u32::MAX; open.len()];
    let mut id = 2 * n;
    // walls from their first stretch, then those that close on themselves
    let firsts = (0..open.len()).filter(|i| !follows.contains(i));
    for start in firsts.chain(0..open.len()) {
        let mut at = Some(start);
        let mut used = false;
        while let Some(i) = at.filter(|&i| wall[i] == u32::MAX) {
            wall[i] = id;
            used = true;
            at = next(i);
        }
        id += used as u32;
    }
    ids.extend(wall.iter().flat_map(|&w| [w, w]));
    ids
}

/// A sheet joining equal-length point rows (`closed`: each row is a loop).
pub fn sheet_from_rows(rows: &[Vec<Pnt>], closed: bool) -> TriMesh {
    let mut m = TriMesh::new();
    for w in rows.windows(2) {
        let (r0, r1) = (&w[0], &w[1]);
        let n = r0.len().min(r1.len());
        let segs = if closed { n } else { n.saturating_sub(1) };
        for i in 0..segs {
            let j = (i + 1) % n;
            m.push_triangle(r0[i], r0[j], r1[j]);
            m.push_triangle(r0[i], r1[j], r1[i]);
        }
    }
    m
}

/// Resample a polyline to `n` points evenly spaced by arc length.
pub fn resample_polyline(pts: &[Pnt], n: usize) -> Vec<Pnt> {
    let mut acc = vec![0.0];
    for w in pts.windows(2) {
        acc.push(acc.last().unwrap() + (w[1] - w[0]).norm());
    }
    let total = *acc.last().unwrap();
    (0..n)
        .map(|i| {
            let s = total * i as f64 / (n - 1).max(1) as f64;
            let k = acc.partition_point(|&x| x < s).clamp(1, pts.len() - 1);
            let (s0, s1) = (acc[k - 1], acc[k]);
            let f = if s1 > s0 { (s - s0) / (s1 - s0) } else { 0.0 };
            pts[k - 1] + (pts[k] - pts[k - 1]) * f
        })
        .collect()
}

/// Unit, angle-weighted vertex normals of a welded sheet.
pub fn vertex_normals(m: &TriMesh) -> Vec<Pnt> {
    let mut vn = vec![Pnt::new(0.0, 0.0, 0.0); m.verts.len()];
    for tr in &m.tris {
        let (p0, p1, p2) = (m.verts[tr[0]], m.verts[tr[1]], m.verts[tr[2]]);
        let n = unit((p1 - p0).cross(p2 - p0));
        for (k, &vi) in tr.iter().enumerate() {
            let (o, u, w) = (
                m.verts[vi],
                m.verts[tr[(k + 1) % 3]],
                m.verts[tr[(k + 2) % 3]],
            );
            let ang = unit(u - o).dot(unit(w - o)).clamp(-1.0, 1.0).acos();
            vn[vi] = vn[vi] + n * ang;
        }
    }
    vn.into_iter().map(unit).collect()
}

/// A sheet moved `d` along its vertex normals.
pub fn offset_sheet(sheet: &TriMesh, d: f64) -> TriMesh {
    let mut m = sheet.welded(1e-7 * scale_of(sheet));
    let vn = vertex_normals(&m);
    for (v, n) in m.verts.iter_mut().zip(&vn) {
        *v = *v + *n * d;
    }
    m
}

/// The open-edge loops of a sheet (welded), each a vertex-index cycle that
/// follows the sheet's orientation.
pub fn boundary_loops(m: &TriMesh) -> Vec<Vec<usize>> {
    let mut count: HashMap<(usize, usize), i32> = HashMap::new();
    for tr in &m.tris {
        for k in 0..3 {
            let (x, y) = (tr[k], tr[(k + 1) % 3]);
            *count.entry((x.min(y), x.max(y))).or_insert(0) += 1;
        }
    }
    let mut next: HashMap<usize, usize> = HashMap::new();
    for tr in &m.tris {
        for k in 0..3 {
            let (x, y) = (tr[k], tr[(k + 1) % 3]);
            if count[&(x.min(y), x.max(y))] == 1 {
                next.insert(x, y);
            }
        }
    }
    let mut loops = Vec::new();
    let mut keys: Vec<usize> = next.keys().copied().collect();
    keys.sort();
    let mut seen = std::collections::HashSet::new();
    for s in keys {
        if seen.contains(&s) {
            continue;
        }
        let mut lp = vec![s];
        seen.insert(s);
        let mut c = s;
        while let Some(&n) = next.get(&c) {
            if n == s || !seen.insert(n) {
                break;
            }
            lp.push(n);
            c = n;
        }
        if lp.len() >= 3 {
            loops.push(lp);
        }
    }
    loops
}

/// A cap over a closed loop: rings shrinking to the centroid, raised
/// `h (1 - t^2)` along `n` (t = 1 on the loop): a paraboloid dome for
/// `h != 0`, flat for 0.
pub fn dome_cap(lp: &[Pnt], n: Pnt, h: f64, rings: usize) -> TriMesh {
    let c = lp.iter().fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p) * (1.0 / lp.len() as f64);
    let mut rows: Vec<Vec<Pnt>> = Vec::new();
    for k in 0..rings {
        let t = 1.0 - k as f64 / rings as f64;
        rows.push(
            lp.iter()
                .map(|q| c + (*q - c) * t + n * (h * (1.0 - t * t)))
                .collect(),
        );
    }
    let mut m = sheet_from_rows(&rows, true);
    let apex = c + n * h;
    let last = rows.last().unwrap();
    for i in 0..last.len() {
        m.push_triangle(last[i], last[(i + 1) % last.len()], apex);
    }
    m
}

/// Orient a triangle soup consistently across shared edges (per component).
pub fn orient_consistent(m: &TriMesh) -> TriMesh {
    let mut m = m.clone();
    let mut by_edge: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for (i, tr) in m.tris.iter().enumerate() {
        for k in 0..3 {
            let (x, y) = (tr[k], tr[(k + 1) % 3]);
            by_edge.entry((x.min(y), x.max(y))).or_default().push(i);
        }
    }
    let has =
        |tr: &[usize; 3], x: usize, y: usize| (0..3).any(|k| tr[k] == x && tr[(k + 1) % 3] == y);
    let mut done = vec![false; m.tris.len()];
    for s in 0..m.tris.len() {
        if done[s] {
            continue;
        }
        done[s] = true;
        let mut stack = vec![s];
        while let Some(i) = stack.pop() {
            let tr = m.tris[i];
            for k in 0..3 {
                let (x, y) = (tr[k], tr[(k + 1) % 3]);
                for &j in &by_edge[&(x.min(y), x.max(y))] {
                    if done[j] {
                        continue;
                    }
                    done[j] = true;
                    if has(&m.tris[j], x, y) {
                        m.tris[j].swap(1, 2);
                    }
                    stack.push(j);
                }
            }
        }
    }
    m
}

/// Refine a 2D triangulation (counter-clockwise triangles over `verts`)
/// until no edge spans more than `max_dx` in x: every longer edge is split at
/// its midpoint, and each triangle is re-split by how many of its edges were
/// (red-green), so the mesh stays conforming. Used to lay a flat
/// triangulation onto a surface curved along x (a developed cylinder).
pub fn refine_x(verts: &mut Vec<[f64; 2]>, tris: &mut Vec<[usize; 3]>, max_dx: f64) {
    if !(max_dx > 0.0) {
        return;
    }
    for _ in 0..40 {
        let mut mid: HashMap<(usize, usize), usize> = HashMap::new();
        for t in tris.iter() {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                if (verts[a][0] - verts[b][0]).abs() > max_dx {
                    let key = (a.min(b), a.max(b));
                    if !mid.contains_key(&key) {
                        let (p, q) = (verts[a], verts[b]);
                        verts.push([0.5 * (p[0] + q[0]), 0.5 * (p[1] + q[1])]);
                        mid.insert(key, verts.len() - 1);
                    }
                }
            }
        }
        if mid.is_empty() {
            return;
        }
        let m = |a: usize, b: usize| mid.get(&(a.min(b), a.max(b))).copied();
        let mut out = Vec::with_capacity(tris.len() * 2);
        for t in tris.iter() {
            let ms = [m(t[0], t[1]), m(t[1], t[2]), m(t[2], t[0])];
            match ms.iter().filter(|x| x.is_some()).count() {
                0 => out.push(*t),
                3 => {
                    let (a, b, c) = (t[0], t[1], t[2]);
                    let (ab, bc, ca) = (ms[0].unwrap(), ms[1].unwrap(), ms[2].unwrap());
                    out.extend([[a, ab, ca], [ab, b, bc], [ca, bc, c], [ab, bc, ca]]);
                }
                1 => {
                    // rotate so edge 0 (t0 -> t1) is the split one
                    let k = ms.iter().position(|x| x.is_some()).unwrap();
                    let (a, b, c) = (t[k], t[(k + 1) % 3], t[(k + 2) % 3]);
                    let x = ms[k].unwrap();
                    out.extend([[a, x, c], [x, b, c]]);
                }
                _ => {
                    // rotate so edge 2 (t2 -> t0) is the unsplit one
                    let k = ms.iter().position(|x| x.is_none()).unwrap();
                    let r = (k + 1) % 3;
                    let (a, b, c) = (t[r], t[(r + 1) % 3], t[(r + 2) % 3]);
                    let (x, y) = (ms[r].unwrap(), ms[(r + 1) % 3].unwrap());
                    out.extend([[x, b, y], [a, x, y], [a, y, c]]);
                }
            }
        }
        *tris = out;
    }
}

/// Lawson edge flips on a 2D triangulation (counter-clockwise triangles)
/// toward the Delaunay one: boundary edges (one triangle) stay. An ear-clipped
/// polygon has long fan diagonals; flipped, its triangles join near
/// neighbours (a developed cylinder becomes one strip).
pub fn delaunay_flip(verts: &[[f64; 2]], tris: &mut [[usize; 3]]) {
    let orient = |a: [f64; 2], b: [f64; 2], c: [f64; 2]| {
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    };
    let in_circle = |a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]| {
        let (ax, ay) = (a[0] - d[0], a[1] - d[1]);
        let (bx, by) = (b[0] - d[0], b[1] - d[1]);
        let (cx, cy) = (c[0] - d[0], c[1] - d[1]);
        let det = (ax * ax + ay * ay) * (bx * cy - cx * by)
            - (bx * bx + by * by) * (ax * cy - cx * ay)
            + (cx * cx + cy * cy) * (ax * by - bx * ay);
        let s = [a, b, c]
            .iter()
            .map(|p| (p[0] - d[0]).hypot(p[1] - d[1]))
            .fold(0.0, f64::max);
        det > 1e-12 * s.powi(4)
    };
    for _ in 0..200 {
        let mut owner: HashMap<(usize, usize), usize> = HashMap::new();
        for (i, t) in tris.iter().enumerate() {
            for k in 0..3 {
                owner.insert((t[k], t[(k + 1) % 3]), i);
            }
        }
        let mut changed = false;
        let mut touched = vec![false; tris.len()];
        for i in 0..tris.len() {
            if touched[i] {
                continue;
            }
            for k in 0..3 {
                let t = tris[i];
                let (a, b, c) = (t[k], t[(k + 1) % 3], t[(k + 2) % 3]);
                let Some(&j) = owner.get(&(b, a)) else {
                    continue;
                };
                if j == i || touched[j] {
                    continue;
                }
                let u = tris[j];
                let d = u[0] + u[1] + u[2] - a - b;
                if d == c || !in_circle(verts[a], verts[b], verts[c], verts[d]) {
                    continue;
                }
                if orient(verts[a], verts[d], verts[c]) <= 0.0
                    || orient(verts[d], verts[b], verts[c]) <= 0.0
                {
                    continue;
                }
                tris[i] = [a, d, c];
                tris[j] = [d, b, c];
                touched[i] = true;
                touched[j] = true;
                changed = true;
                break;
            }
        }
        if !changed {
            return;
        }
    }
}
