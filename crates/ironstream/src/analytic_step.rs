//! Analytic B-rep STEP writer.
//!
//! `mesh_io::write_step` emits every triangle as a tiny planar face
//! (`FACETED_BREP`) — geometrically faithful but semantically dead: a
//! half-cylinder arrives in a CAD tool as hundreds of planar slivers.
//!
//! This module instead reconstructs *analytic* faces from the tessellation
//! using the [`Solid`]'s surface provenance (`Solid::hints`, stamped by the
//! primitive builders and carried through booleans):
//!
//! 1. every triangle whose vertices lie on a hinted curved surface (cylinder,
//!    sphere, torus) is claimed by that surface;
//! 2. the remaining triangles are clustered into maximal coplanar regions;
//! 3. each region's boundary polylines are extracted and segmented into exact
//!    `LINE` / `CIRCLE` edges by line- and circle-fitting (falling back to a
//!    chain of short lines where nothing fits);
//! 4. faces are emitted as `ADVANCED_FACE` over `CYLINDRICAL_SURFACE` /
//!    `SPHERICAL_SURFACE` / `TOROIDAL_SURFACE` / `PLANE`, gathered into a
//!    `MANIFOLD_SOLID_BREP`.
//!
//! A half-cylinder therefore exports as *one* cylindrical face bounded by two
//! circular arcs and two straight lines — a real boundary representation —
//! while anything without provenance degrades gracefully to planar/faceted
//! faces in the same file.

use crate::geom::Surface;
use crate::gp::{Ax3, Pnt};
use crate::mesh::TriMesh;
use crate::mesh_io::StepEmitter;
use crate::topods::Solid;
use std::collections::{BTreeMap, HashMap};

/// On-surface tolerance, relative to the surface radius. BSP splits introduce
/// vertices on triangle *chords*, which sag below the true surface by
/// `r * (1 - cos(pi/segs))` — about 1.2e-3·r at 64 segments — so this must sit
/// comfortably above that while staying far below feature scale.
pub(crate) const REL_ON_SURF: f64 = 4e-3;
/// Absolute tolerance floor (model units).
pub(crate) const ABS_TOL: f64 = 1e-7;
/// Plane clustering: quantum for the unit normal and the plane offset.
const PLANE_QUANT: f64 = 1e-5;
/// Line fit: max deviation of interior points from the end-to-end segment,
/// relative to segment length.
const REL_LINE_TOL: f64 = 1e-3;
/// Circle fit: max radial residual relative to the fitted radius.
const REL_CIRCLE_TOL: f64 = 8e-3;

// ---------------------------------------------------------------------------
// classification
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum FaceSurf {
    /// Index into the hint list.
    Hint(usize),
    /// Detected plane: unit normal + signed offset (n·p = d).
    Plane { normal: Pnt, d: f64 },
}

struct FaceGroup {
    surf: FaceSurf,
    tris: Vec<usize>,
}

pub(crate) fn surf_distance(s: &Surface, p: Pnt) -> Option<f64> {
    match s {
        Surface::Cylinder { placement, radius } => {
            let rel = p - placement.location;
            let along = rel.dot(placement.z_dir);
            let radial = rel - placement.z_dir * along;
            Some((radial.norm() - radius).abs())
        }
        Surface::Sphere { placement, radius } => {
            Some(((p - placement.location).norm() - radius).abs())
        }
        Surface::Torus {
            placement,
            major,
            minor,
        } => {
            let rel = p - placement.location;
            let along = rel.dot(placement.z_dir);
            let radial = (rel - placement.z_dir * along).norm();
            Some((((radial - major).powi(2) + along * along).sqrt() - minor).abs())
        }
        Surface::Cone {
            placement,
            radius,
            half_angle,
        } => {
            // half_angle is stored so radius grows along +z_dir.
            let rel = p - placement.location;
            let along = rel.dot(placement.z_dir);
            let radial = (rel - placement.z_dir * along).norm();
            let expected = radius + along * half_angle.tan();
            if expected < -ABS_TOL {
                return Some(f64::INFINITY); // beyond the apex
            }
            // perpendicular distance to the slant ≈ radial error · cos(half_angle)
            Some((radial - expected).abs() * half_angle.cos())
        }
        _ => None,
    }
}

/// True for the analytic kinds the classifier can claim triangles onto.
pub(crate) fn is_classifiable(s: &Surface) -> bool {
    matches!(
        s,
        Surface::Cylinder { .. }
            | Surface::Sphere { .. }
            | Surface::Torus { .. }
            | Surface::Cone { .. }
    )
}

pub(crate) fn surf_scale(s: &Surface) -> f64 {
    match s {
        Surface::Cylinder { radius, .. } | Surface::Sphere { radius, .. } => *radius,
        Surface::Torus { minor, .. } => *minor,
        // reference radius is the wider end (stamped as `radius`); keep a floor
        // so a near-apex cone still gets a usable tolerance.
        Surface::Cone { radius, .. } => radius.max(1.0),
        _ => 1.0,
    }
}

/// Whether two surfaces are one, to within `tol`.
pub(crate) fn same_surface(a: &Surface, b: &Surface, tol: f64) -> bool {
    let near = |x: f64, y: f64| (x - y).abs() <= tol;
    let parallel = |p: &Ax3, q: &Ax3| p.z_dir.cross(q.z_dir).norm() <= 1e-6;
    match (a, b) {
        (
            Surface::Cylinder { placement: p, radius: r },
            Surface::Cylinder { placement: q, radius: s },
        ) => {
            let d = q.location - p.location;
            near(*r, *s)
                && parallel(p, q)
                && (d - p.z_dir * d.dot(p.z_dir)).norm() <= tol
        }
        (
            Surface::Sphere { placement: p, radius: r },
            Surface::Sphere { placement: q, radius: s },
        ) => near(*r, *s) && p.location.distance(q.location) <= tol,
        (
            Surface::Torus { placement: p, major: m, minor: r },
            Surface::Torus { placement: q, major: n, minor: s },
        ) => {
            near(*m, *n)
                && near(*r, *s)
                && parallel(p, q)
                && p.location.distance(q.location) <= tol
        }
        _ => false,
    }
}

/// Analytic outward normal of `s` at a point assumed on the surface.
pub(crate) fn surf_normal(s: &Surface, p: Pnt) -> Option<Pnt> {
    match s {
        Surface::Cylinder { placement, .. } => {
            let rel = p - placement.location;
            let along = rel.dot(placement.z_dir);
            Some((rel - placement.z_dir * along).normalized())
        }
        Surface::Sphere { placement, .. } => Some((p - placement.location).normalized()),
        Surface::Torus {
            placement, major, ..
        } => {
            let rel = p - placement.location;
            let along = rel.dot(placement.z_dir);
            let radial = rel - placement.z_dir * along;
            let ring = placement.location + radial.normalized() * *major;
            Some((p - ring).normalized())
        }
        Surface::Cone {
            placement,
            half_angle,
            ..
        } => {
            let rel = p - placement.location;
            let along = rel.dot(placement.z_dir);
            let radial = (rel - placement.z_dir * along).normalized();
            // outward normal: radial·cos(a) − axis·sin(a) (a=0 -> cylinder normal)
            Some(radial * half_angle.cos() - placement.z_dir * half_angle.sin())
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// boundary loops
// ---------------------------------------------------------------------------

/// One group per connected region.
fn split_components(tris: &[[usize; 3]], groups: Vec<FaceGroup>) -> Vec<FaceGroup> {
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        if g.tris.len() < 2 {
            out.push(g);
            continue;
        }
        let mut edge_owner: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        for (k, &t) in g.tris.iter().enumerate() {
            let [a, b, c] = tris[t];
            for (u, v) in [(a, b), (b, c), (c, a)] {
                edge_owner.entry((u.min(v), u.max(v))).or_default().push(k);
            }
        }
        let mut parent: Vec<usize> = (0..g.tris.len()).collect();
        fn find(p: &mut [usize], mut x: usize) -> usize {
            while p[x] != x {
                p[x] = p[p[x]];
                x = p[x];
            }
            x
        }
        for ks in edge_owner.values() {
            for w in ks.windows(2) {
                let (a, b) = (find(&mut parent, w[0]), find(&mut parent, w[1]));
                if a != b {
                    parent[a] = b;
                }
            }
        }
        let mut comp: HashMap<usize, usize> = HashMap::new();
        let mut parts: Vec<Vec<usize>> = Vec::new();
        for (k, &t) in g.tris.iter().enumerate() {
            let r = find(&mut parent, k);
            let ci = *comp.entry(r).or_insert_with(|| {
                parts.push(Vec::new());
                parts.len() - 1
            });
            parts[ci].push(t);
        }
        for tris in parts {
            out.push(FaceGroup {
                surf: g.surf.clone(),
                tris,
            });
        }
    }
    out
}

/// Give each triangle too small to have a normal to the face across its longest
/// edge. Left out, it would leave a hole: the faces around it would have an edge
/// that no other face shares.
fn adopt_slivers(
    tris: &[[usize; 3]],
    verts: &[Pnt],
    mut slivers: Vec<usize>,
    owner: &mut [Option<usize>],
    groups: &mut [FaceGroup],
) {
    if slivers.is_empty() {
        return;
    }
    let mut across: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for (ti, &[a, b, c]) in tris.iter().enumerate() {
        for e in [(a, b), (b, c), (c, a)] {
            across.entry(e).or_default().push(ti);
        }
    }
    // A sliver between two slivers waits for one of them to get a face. Slivers
    // that never do only touch each other: they enclose nothing.
    loop {
        let before = slivers.len();
        slivers.retain(|&ti| {
            let [a, b, c] = tris[ti];
            let mut edges = [(a, b), (b, c), (c, a)];
            edges.sort_by(|x, y| {
                let len = |e: &(usize, usize)| verts[e.0].distance(verts[e.1]);
                len(y).total_cmp(&len(x))
            });
            let face = edges
                .iter()
                .filter_map(|&(u, v)| across.get(&(v, u)))
                .flatten()
                .find_map(|&t| owner[t]);
            if let Some(gi) = face {
                owner[ti] = Some(gi);
                groups[gi].tris.push(ti);
            }
            face.is_none()
        });
        if slivers.is_empty() || slivers.len() == before {
            return;
        }
    }
}

/// The boundary of a triangle group as closed loops that visit no vertex twice.
///
/// More than two triangles may share an edge (folded slivers left by a cut, two
/// bodies that touch), so uses are counted. What stays after opposite uses
/// cancel has as many edges into each vertex as out of it: a walk along it can
/// only end where it began, and no edge is left over.
fn boundary_loops(tris: &[[usize; 3]], group: &[usize]) -> Vec<Vec<usize>> {
    let mut net: BTreeMap<(usize, usize), i32> = BTreeMap::new();
    for &t in group {
        let [a, b, c] = tris[t];
        for (u, v) in [(a, b), (b, c), (c, a)] {
            *net.entry((u.min(v), u.max(v))).or_default() += if u < v { 1 } else { -1 };
        }
    }
    let mut next: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for ((u, v), n) in net {
        let (from, to) = if n > 0 { (u, v) } else { (v, u) };
        for _ in 0..n.abs() {
            next.entry(from).or_default().push(to);
        }
    }
    let mut loops = Vec::new();
    let starts: Vec<usize> = next.keys().copied().collect();
    for start in starts {
        let mut path = vec![start];
        let mut place: HashMap<usize, usize> = HashMap::from([(start, 0)]);
        while let Some(to) = next.get_mut(&path[path.len() - 1]).and_then(Vec::pop) {
            if let Some(&at) = place.get(&to) {
                // back at a vertex of the path: that part is a loop of its own
                let lp = path.split_off(at);
                for v in &lp {
                    place.remove(v);
                }
                loops.push(lp);
            }
            place.insert(to, path.len());
            path.push(to);
        }
    }
    loops
}

// ---------------------------------------------------------------------------
// edge fitting
// ---------------------------------------------------------------------------

enum FittedEdge {
    /// Straight segment between two loop points.
    Line { a: usize, b: usize },
    /// Circular arc from `a` to `b` through the chain's interior points.
    Arc {
        a: usize,
        b: usize,
        center: Pnt,
        axis: Pnt,
        radius: f64,
    },
    /// Whole loop is one circle (no corners at all).
    FullCircle {
        at: usize,
        center: Pnt,
        axis: Pnt,
        radius: f64,
    },
}

fn max_line_dev(pts: &[Pnt]) -> f64 {
    let (a, b) = (pts[0], pts[pts.len() - 1]);
    let ab = b - a;
    let len = ab.norm();
    if len < ABS_TOL {
        return f64::INFINITY;
    }
    let d = ab * (1.0 / len);
    pts[1..pts.len() - 1]
        .iter()
        .map(|&p| {
            let rel = p - a;
            (rel - d * rel.dot(d)).norm()
        })
        .fold(0.0, f64::max)
}

/// Least-squares circle through `pts` (Kåsa fit in the best plane).
/// Returns (center, unit axis, radius, max residual).
fn fit_circle(pts: &[Pnt]) -> Option<(Pnt, Pnt, f64, f64)> {
    if pts.len() < 3 {
        return None;
    }
    let centroid = pts.iter().fold(Pnt::origin(), |s, &p| s + p) * (1.0 / pts.len() as f64);
    // Newell normal of the point fan (works for arcs too).
    let mut n = Pnt::origin();
    for i in 0..pts.len() - 1 {
        let (p, q) = (pts[i] - centroid, pts[i + 1] - centroid);
        n = n + p.cross(q);
    }
    if n.norm() < ABS_TOL {
        return None;
    }
    let n = n.normalized();
    // In-plane basis.
    let u = (pts[0] - centroid - n * (pts[0] - centroid).dot(n)).normalized();
    let v = n.cross(u);
    // Kåsa: minimize |(x,y) - c|^2 - r^2 linearly.
    let (mut sx, mut sy, mut sxx, mut syy, mut sxy, mut sxz, mut syz, mut sz) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for &p in pts {
        let rel = p - centroid;
        let (x, y) = (rel.dot(u), rel.dot(v));
        let z = x * x + y * y;
        sx += x;
        sy += y;
        sxx += x * x;
        syy += y * y;
        sxy += x * y;
        sxz += x * z;
        syz += y * z;
        sz += z;
    }
    let m = pts.len() as f64;
    let (a11, a12, a21, a22) = (
        2.0 * (sxx - sx * sx / m),
        2.0 * (sxy - sx * sy / m),
        2.0 * (sxy - sx * sy / m),
        2.0 * (syy - sy * sy / m),
    );
    let (b1, b2) = (sxz - sx * sz / m, syz - sy * sz / m);
    let det = a11 * a22 - a12 * a21;
    if det.abs() < 1e-12 {
        return None;
    }
    let cx = (b1 * a22 - b2 * a12) / det;
    let cy = (a11 * b2 - a21 * b1) / det;
    let center = centroid + u * cx + v * cy;
    let radius = (pts.iter().map(|&p| (p - center).norm()).sum::<f64>()) / m;
    let resid = pts
        .iter()
        .map(|&p| ((p - center).norm() - radius).abs())
        .fold(0.0, f64::max);
    // Planarity residual too.
    let planar = pts
        .iter()
        .map(|&p| (p - centroid).dot(n).abs())
        .fold(0.0, f64::max);
    Some((center, n, radius, resid.max(planar)))
}

/// Fit a single open chain of loop positions `[i0..=i1]` (indices into the
/// rotated loop) as one LINE, one ARC, or a fallback polyline of lines.
fn fit_chain(chain: &[usize], verts: &[Pnt]) -> Vec<FittedEdge> {
    let pts: Vec<Pnt> = chain.iter().map(|&vi| verts[vi]).collect();
    let (a, b) = (chain[0], chain[chain.len() - 1]);
    if chain.len() == 2 {
        return vec![FittedEdge::Line { a, b }];
    }
    let span = (pts[pts.len() - 1] - pts[0]).norm();
    if max_line_dev(&pts) <= REL_LINE_TOL * span.max(ABS_TOL) {
        return vec![FittedEdge::Line { a, b }];
    }
    if let Some((c, ax, r, resid)) = fit_circle(&pts) {
        if resid <= REL_CIRCLE_TOL * r {
            let (p0, p1) = (pts[0], pts[1]);
            let swept = (p0 - c).cross(p1 - c);
            let axis = if swept.dot(ax) >= 0.0 { ax } else { ax * -1.0 };
            return vec![FittedEdge::Arc {
                a,
                b,
                center: c,
                axis,
                radius: r,
            }];
        }
    }
    // fallback: one line per segment
    chain
        .windows(2)
        .map(|w| FittedEdge::Line { a: w[0], b: w[1] })
        .collect()
}

/// Segment one closed vertex loop into exact edges: detect the C0 corners,
/// then fit each corner-to-corner chain as a line or circular arc.
fn fit_loop(loop_verts: &[usize], verts: &[Pnt]) -> Vec<FittedEdge> {
    let n = loop_verts.len();
    let pt = |i: usize| verts[loop_verts[i % n]];

    // Corners: direction change above ~25 degrees (tessellation chords of a
    // 64-segment circle bend ~5.6 degrees, real corners are far sharper).
    const CORNER_COS: f64 = 0.90;
    let mut corners: Vec<usize> = (0..n)
        .filter(|&i| {
            let prev = (pt(i) - pt(i + n - 1)).normalized();
            let next = (pt(i + 1) - pt(i)).normalized();
            prev.dot(next) < CORNER_COS
        })
        .collect();

    if corners.is_empty() {
        // Smooth loop: one full circle if it fits, else polyline fallback.
        let all: Vec<Pnt> = (0..n).map(pt).collect();
        if let Some((c, ax, r, resid)) = fit_circle(&all) {
            if resid <= REL_CIRCLE_TOL * r {
                let (p0, p1) = (all[0], all[1]);
                let swept = (p0 - c).cross(p1 - c);
                let axis = if swept.dot(ax) >= 0.0 { ax } else { ax * -1.0 };
                return vec![FittedEdge::FullCircle {
                    at: loop_verts[0],
                    center: c,
                    axis,
                    radius: r,
                }];
            }
        }
        corners = vec![0]; // treat position 0 as an artificial corner
    }

    // Chains between consecutive corners (wrapping once around the loop).
    let mut edges = Vec::new();
    let k = corners.len();
    for ci in 0..k {
        let start = corners[ci];
        let end = corners[(ci + 1) % k];
        let len = if ci + 1 < k {
            end - start
        } else {
            n - start + end
        };
        if len == 0 {
            continue;
        }
        let chain: Vec<usize> = (0..=len).map(|o| loop_verts[(start + o) % n]).collect();
        edges.extend(fit_chain(&chain, verts));
    }
    edges
}

// ---------------------------------------------------------------------------
// emission
// ---------------------------------------------------------------------------

fn fmt_pnt(p: Pnt) -> String {
    format!("({:.9},{:.9},{:.9})", p.x, p.y, p.z)
}

struct Emit<'a> {
    e: &'a mut StepEmitter,
    vertex_ids: HashMap<usize, usize>,
}

impl<'a> Emit<'a> {
    fn vertex(&mut self, vi: usize, p: Pnt) -> usize {
        if let Some(&id) = self.vertex_ids.get(&vi) {
            return id;
        }
        let cp = self.e.add(&format!("CARTESIAN_POINT('',{})", fmt_pnt(p)));
        let vp = self.e.add(&format!("VERTEX_POINT('',#{cp})"));
        self.vertex_ids.insert(vi, vp);
        vp
    }

    fn axis2(&mut self, origin: Pnt, z: Pnt, x: Pnt) -> usize {
        let o = self
            .e
            .add(&format!("CARTESIAN_POINT('',{})", fmt_pnt(origin)));
        let zd = self
            .e
            .add(&format!("DIRECTION('',({:.9},{:.9},{:.9}))", z.x, z.y, z.z));
        let xd = self
            .e
            .add(&format!("DIRECTION('',({:.9},{:.9},{:.9}))", x.x, x.y, x.z));
        self.e
            .add(&format!("AXIS2_PLACEMENT_3D('',#{o},#{zd},#{xd})"))
    }

    fn edge(&mut self, fe: &FittedEdge, verts: &[Pnt]) -> usize {
        match *fe {
            FittedEdge::Line { a, b } => {
                let (pa, pb) = (verts[a], verts[b]);
                let va = self.vertex(a, pa);
                let vb = self.vertex(b, pb);
                let dir = (pb - pa).normalized();
                let cp = self.e.add(&format!("CARTESIAN_POINT('',{})", fmt_pnt(pa)));
                let d = self.e.add(&format!(
                    "DIRECTION('',({:.9},{:.9},{:.9}))",
                    dir.x, dir.y, dir.z
                ));
                let vec = self.e.add(&format!("VECTOR('',#{d},1.)"));
                let line = self.e.add(&format!("LINE('',#{cp},#{vec})"));
                self.e
                    .add(&format!("EDGE_CURVE('',#{va},#{vb},#{line},.T.)"))
            }
            FittedEdge::Arc {
                a,
                b,
                center,
                axis,
                radius,
            } => {
                let (pa, pb) = (verts[a], verts[b]);
                let va = self.vertex(a, pa);
                let vb = self.vertex(b, pb);
                let refd = (pa - center).normalized();
                let a2 = self.axis2(center, axis, refd);
                let circ = self.e.add(&format!("CIRCLE('',#{a2},{radius:.9})"));
                self.e
                    .add(&format!("EDGE_CURVE('',#{va},#{vb},#{circ},.T.)"))
            }
            FittedEdge::FullCircle {
                at,
                center,
                axis,
                radius,
            } => {
                let p = verts[at];
                let v = self.vertex(at, p);
                let refd = (p - center).normalized();
                let a2 = self.axis2(center, axis, refd);
                let circ = self.e.add(&format!("CIRCLE('',#{a2},{radius:.9})"));
                self.e.add(&format!("EDGE_CURVE('',#{v},#{v},#{circ},.T.)"))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// shared-edge topology
// ---------------------------------------------------------------------------

/// Corner threshold for node detection: cos of the turn angle. Tessellation
/// chords of a 64-segment circle bend ~5.6 degrees (cos 0.995); a real C0
/// corner is far sharper, so 0.90 (~25 degrees) separates them cleanly.
const NODE_CORNER_COS: f64 = 0.90;

fn fe_endpoints(fe: &FittedEdge) -> (usize, usize) {
    match *fe {
        FittedEdge::Line { a, b } => (a, b),
        FittedEdge::Arc { a, b, .. } => (a, b),
        FittedEdge::FullCircle { at, .. } => (at, at),
    }
}

/// Resolve BSP T-junctions in the mesh: whenever a mesh vertex lies on another
/// triangle's edge (but isn't one of its corners), re-triangulate that triangle
/// so the vertex is shared. The result is a *conforming* mesh — every edge is
/// shared by exactly two triangles — which is what makes group-boundary
/// extraction clean and lets faces share edges.
///
/// Re-triangulation fans the subdivided triangle from its centroid. On a
/// planar face the centroid stays on the plane; on a tessellated curved face it
/// sags by the chord depth (~1.2e-3·r at 64 segments), well inside the
/// on-surface tolerance, so classification is unaffected — and these interior
/// vertices never reach a boundary loop.
fn resolve_t_junctions(m: &TriMesh) -> TriMesh {
    const ON_EDGE: f64 = 1e-6;
    let verts = &m.verts;
    // Cells follow the part's size: an edge then crosses at most a few hundred,
    // whatever the part's scale.
    let bb = m.bbox();
    let size = (0..3)
        .map(|k| (bb.max[k] - bb.min[k]).powi(2))
        .sum::<f64>()
        .sqrt();
    let cell = if size > 0.0 && size.is_finite() {
        size / 256.0
    } else {
        1.0
    };
    let key = |p: Pnt| {
        (
            (p.x / cell).floor() as i64,
            (p.y / cell).floor() as i64,
            (p.z / cell).floor() as i64,
        )
    };
    let mut grid: HashMap<(i64, i64, i64), Vec<usize>> = HashMap::new();
    for (i, &p) in verts.iter().enumerate() {
        grid.entry(key(p)).or_default().push(i);
    }

    let on_edge = |a: usize, b: usize| -> Vec<usize> {
        let (pa, pb) = (verts[a], verts[b]);
        let ab = pb - pa;
        let len2 = ab.dot(ab);
        if len2 < ON_EDGE * ON_EDGE {
            return Vec::new();
        }
        // Only the cells along the edge: the edge's bounding box holds billions
        // of them when a long edge slants (cadbuildr/monorepo#2272). Samples at
        // most one cell apart, each with its 26 neighbours, miss no vertex.
        let steps = (len2.sqrt() / cell).ceil().max(1.0) as usize;
        let mut cells: Vec<(i64, i64, i64)> = Vec::with_capacity(27 * (steps + 1));
        for i in 0..=steps {
            let k = key(pa + ab * (i as f64 / steps as f64));
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        cells.push((k.0 + dx, k.1 + dy, k.2 + dz));
                    }
                }
            }
        }
        cells.sort_unstable();
        cells.dedup();
        let mut mids: Vec<(f64, usize)> = Vec::new();
        for &w in cells.iter().filter_map(|c| grid.get(c)).flatten() {
            if w == a || w == b {
                continue;
            }
            let pw = verts[w];
            let t = (pw - pa).dot(ab) / len2;
            if !(ON_EDGE..=1.0 - ON_EDGE).contains(&t) {
                continue;
            }
            if (pw - (pa + ab * t)).norm() <= ON_EDGE {
                mids.push((t, w));
            }
        }
        mids.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());
        mids.dedup_by_key(|x| x.1);
        mids.into_iter().map(|(_, w)| w).collect()
    };

    let mut out = TriMesh {
        verts: verts.clone(),
        tris: Vec::with_capacity(m.tris.len()),
    };
    for t in &m.tris {
        let [a, b, c] = *t;
        let (e0, e1, e2) = (on_edge(a, b), on_edge(b, c), on_edge(c, a));
        if e0.is_empty() && e1.is_empty() && e2.is_empty() {
            out.tris.push(*t);
            continue;
        }
        // ordered boundary polygon of the (convex) subdivided triangle
        let mut poly = vec![a];
        poly.extend(e0);
        poly.push(b);
        poly.extend(e1);
        poly.push(c);
        poly.extend(e2);
        // fan from the centroid (preserves winding, avoids collinear slivers)
        let cen = (verts[a] + verts[b] + verts[c]) * (1.0 / 3.0);
        let ci = out.verts.len();
        out.verts.push(cen);
        let np = poly.len();
        for i in 0..np {
            out.tris.push([ci, poly[i], poly[(i + 1) % np]]);
        }
    }
    out
}

/// Loop vertices that are C0 corners or junctions where the neighbouring face
/// changes. Splitting every loop at the same global node set makes the two
/// sides of a shared boundary produce identical vertex chains.
fn detect_nodes(
    group_loops: &[Vec<Vec<usize>>],
    he_owner: &HashMap<(usize, usize), usize>,
    verts: &[Pnt],
) -> std::collections::HashSet<usize> {
    use std::collections::HashSet;
    let mut nodes = HashSet::new();
    // Where a face meets itself at a vertex, or several faces run along one
    // edge, the way on is not the same seen from each side: always split there.
    let mut uses: HashMap<(usize, usize), u32> = HashMap::new();
    for loops in group_loops {
        let mut seen = HashSet::new();
        for lp in loops {
            for (i, &v) in lp.iter().enumerate() {
                if !seen.insert(v) {
                    nodes.insert(v);
                }
                *uses.entry((v, lp[(i + 1) % lp.len()])).or_default() += 1;
            }
        }
    }
    for (&(u, v), _) in uses.iter().filter(|(_, n)| **n > 1) {
        nodes.extend([u, v]);
    }
    for loops in group_loops {
        for lp in loops {
            let n = lp.len();
            if n < 3 {
                nodes.extend(lp.iter().copied());
                continue;
            }
            for i in 0..n {
                let prev = lp[(i + n - 1) % n];
                let cur = lp[i];
                let nxt = lp[(i + 1) % n];
                let d0 = (verts[cur] - verts[prev]).normalized();
                let d1 = (verts[nxt] - verts[cur]).normalized();
                if d0.dot(d1) < NODE_CORNER_COS {
                    nodes.insert(cur);
                    continue;
                }
                // junction: the neighbouring face changes here. Only split when
                // both neighbours are known and differ — a missing neighbour is
                // a BSP T-junction artefact, not a real junction, and splitting
                // on it would shatter smooth rims into line segments.
                if let (Some(a), Some(b)) = (he_owner.get(&(cur, prev)), he_owner.get(&(nxt, cur)))
                {
                    if a != b {
                        nodes.insert(cur);
                    }
                }
            }
        }
    }

    // Every loop needs >= 2 nodes. With none (a circular rim) or one, it would
    // become one closed EDGE_CURVE with a coincident start/end vertex, which
    // crashes some STEP readers. Give it a 2-point seam — its node, else its
    // lowest vertex id, and the loop vertex farthest from it — so that it
    // exports as two arcs. Ties are broken by id, not by loop order, so the two
    // faces sharing the rim pick the same seam.
    for lp in group_loops.iter().flatten() {
        let mut on = lp.iter().copied().filter(|v| nodes.contains(v));
        let (first, second) = (on.next(), on.next());
        if second.is_some() {
            continue;
        }
        let v0 = first.unwrap_or_else(|| *lp.iter().min().unwrap());
        let far = |v: usize| verts[v].distance(verts[v0]);
        let v1 = lp
            .iter()
            .copied()
            .max_by(|&x, &y| far(x).total_cmp(&far(y)).then(x.cmp(&y)))
            .unwrap();
        nodes.extend([v0, v1]);
    }
    nodes
}

/// Split a loop at node vertices into node-to-node chains (each includes both
/// endpoint nodes). Empty result => the loop has no nodes (fully smooth).
fn segment_loop(lp: &[usize], nodes: &std::collections::HashSet<usize>) -> Vec<Vec<usize>> {
    let n = lp.len();
    let positions: Vec<usize> = (0..n).filter(|&i| nodes.contains(&lp[i])).collect();
    if positions.is_empty() {
        return Vec::new();
    }
    let k = positions.len();
    let mut chains = Vec::with_capacity(k);
    for a in 0..k {
        let start = positions[a];
        let end = positions[(a + 1) % k];
        let len = if a + 1 < k {
            end - start
        } else {
            n - start + end
        };
        chains.push((0..=len).map(|o| lp[(start + o) % n]).collect());
    }
    chains
}

/// Fit a closed (node-free) loop as one full circle, else a polyline of lines.
fn fit_closed(lp: &[usize], verts: &[Pnt]) -> Vec<FittedEdge> {
    let pts: Vec<Pnt> = lp.iter().map(|&i| verts[i]).collect();
    if pts.len() >= 3 {
        if let Some((c, ax, r, resid)) = fit_circle(&pts) {
            if resid <= REL_CIRCLE_TOL * r {
                let swept = (pts[0] - c).cross(pts[1] - c);
                let axis = if swept.dot(ax) >= 0.0 { ax } else { ax * -1.0 };
                return vec![FittedEdge::FullCircle {
                    at: lp[0],
                    center: c,
                    axis,
                    radius: r,
                }];
            }
        }
    }
    (0..lp.len())
        .map(|i| FittedEdge::Line {
            a: lp[i],
            b: lp[(i + 1) % lp.len()],
        })
        .collect()
}

/// The `EDGE_CURVE`s of each chain that wait for the face on the other side.
type EdgeTable = HashMap<Vec<usize>, Vec<Vec<usize>>>;

/// Oriented-edge references for one chain, creating the shared `EDGE_CURVE`s on
/// first encounter and reusing them (reversed) on the second face.
fn chain_oriented_edges(
    chain: &[usize],
    closed: bool,
    edge_table: &mut EdgeTable,
    emit: &mut Emit,
    verts: &[Pnt],
) -> Vec<String> {
    // The face on the other side goes along this boundary the opposite way:
    // reverse order, flip sense. An edge belongs to two faces only, so a second
    // pair of faces that meets here (two bodies that touch) gets its own.
    let back: Vec<usize> = chain.iter().rev().copied().collect();
    if let Some(ids) = edge_table.get_mut(&back).and_then(Vec::pop) {
        return ids
            .iter()
            .rev()
            .map(|&id| {
                let oe = emit.e.add(&format!("ORIENTED_EDGE('',*,*,#{id},.F.)"));
                format!("#{oe}")
            })
            .collect();
    }
    let fitted = if closed {
        fit_closed(chain, verts)
    } else {
        fit_chain(chain, verts)
    };
    let mut ids = Vec::new();
    let mut refs = Vec::new();
    for fe in &fitted {
        // drop degenerate (zero-length) edges — they add free edges that stop
        // a shell from sewing without contributing any geometry
        let (s, en) = fe_endpoints(fe);
        if !matches!(fe, FittedEdge::FullCircle { .. }) && verts[s].distance(verts[en]) < ABS_TOL {
            continue;
        }
        let ec = emit.edge(fe, verts);
        ids.push(ec);
        let oe = emit.e.add(&format!("ORIENTED_EDGE('',*,*,#{ec},.T.)"));
        refs.push(format!("#{oe}"));
    }
    edge_table.entry(chain.to_vec()).or_default().push(ids);
    refs
}

/// Oriented-edge references for a whole boundary loop.
fn loop_oriented_edges(
    lp: &[usize],
    nodes: &std::collections::HashSet<usize>,
    edge_table: &mut EdgeTable,
    emit: &mut Emit,
    verts: &[Pnt],
) -> Vec<String> {
    let chains = segment_loop(lp, nodes);
    if chains.is_empty() {
        return chain_oriented_edges(lp, true, edge_table, emit, verts);
    }
    let mut out = Vec::new();
    for ch in &chains {
        out.extend(chain_oriented_edges(ch, false, edge_table, emit, verts));
    }
    out
}

/// Signed area magnitude of a 3D polygon (Newell) — used to pick outer loops.
fn loop_area(loop_verts: &[usize], verts: &[Pnt]) -> f64 {
    let mut n = Pnt::origin();
    let m = loop_verts.len();
    for i in 0..m {
        let p = verts[loop_verts[i]];
        let q = verts[loop_verts[(i + 1) % m]];
        n = n + p.cross(q);
    }
    0.5 * n.norm()
}

/// How many edges of a STEP file are not used once by each of two faces, going
/// opposite ways. Other programs read a solid only when there are none.
pub fn step_open_edges(step: &str) -> usize {
    let mut uses: HashMap<&str, (u32, u32)> = HashMap::new();
    for part in step.split("ORIENTED_EDGE('',*,*,").skip(1) {
        let Some((edge, rest)) = part.split_once(',') else {
            continue;
        };
        let n = uses.entry(edge).or_default();
        if rest.starts_with(".T.") {
            n.0 += 1;
        } else {
            n.1 += 1;
        }
    }
    uses.values().filter(|n| **n != (1, 1)).count()
}

/// Serialize a solid to STEP with analytic faces where provenance allows.
// occt: STEPControl_Writer
pub fn write_step_analytic(solid: &Solid, name: &str) -> String {
    write_step_analytic_multi(&[(solid, name)], name)
}

/// Several solids (an assembly's parts) in one STEP file: one shape
/// representation holding one `MANIFOLD_SOLID_BREP` per solid.
pub fn write_step_analytic_multi(solids: &[(&Solid, &str)], name: &str) -> String {
    let name = &name.replace('\'', "");
    let mut e = StepEmitter::new();
    let (app_ctx, ctx) = step_contexts(&mut e);
    let breps = solids
        .iter()
        .map(|(s, n)| format!("#{}", emit_solid_brep(&mut e, s, &n.replace('\'', ""))))
        .collect::<Vec<_>>()
        .join(",");
    let rep = e.add(&format!(
        "ADVANCED_BREP_SHAPE_REPRESENTATION('{name}',({breps}),#{ctx})"
    ));

    // Minimal product structure — STEP readers locate shapes by walking
    // PRODUCT_DEFINITION -> SHAPE_DEFINITION_REPRESENTATION; without this
    // skeleton the file parses but yields no roots.
    let prod_ctx = e.add(&format!("PRODUCT_CONTEXT('',#{app_ctx},'mechanical')"));
    let product = e.add(&format!("PRODUCT('{name}','{name}','',(#{prod_ctx}))"));
    let category = e.add(&format!(
        "PRODUCT_RELATED_PRODUCT_CATEGORY('part',$,(#{product}))"
    ));
    let _ = category;
    let formation = e.add(&format!("PRODUCT_DEFINITION_FORMATION('','',#{product})"));
    let pd_ctx = e.add(&format!(
        "PRODUCT_DEFINITION_CONTEXT('part definition',#{app_ctx},'design')"
    ));
    let pd = e.add(&format!(
        "PRODUCT_DEFINITION('design','',#{formation},#{pd_ctx})"
    ));
    let pds = e.add(&format!("PRODUCT_DEFINITION_SHAPE('','',#{pd})"));
    let _sdr = e.add(&format!("SHAPE_DEFINITION_REPRESENTATION(#{pds},#{rep})"));
    e.finish(name)
}

/// STEP header entities shared by every solid: (application context, geometric context).
fn step_contexts(e: &mut StepEmitter) -> (usize, usize) {
    let app_ctx = e.add("APPLICATION_CONTEXT('automotive design')");
    let _proto = e.add(&format!(
        "APPLICATION_PROTOCOL_DEFINITION('international standard','config_control_design',2010,#{app_ctx})"
    ));
    let dim = e.add("(LENGTH_UNIT()NAMED_UNIT(*)SI_UNIT(.MILLI.,.METRE.))");
    let angle = e.add("(NAMED_UNIT(*)PLANE_ANGLE_UNIT()SI_UNIT($,.RADIAN.))");
    let solid_angle = e.add("(NAMED_UNIT(*)SI_UNIT($,.STERADIAN.)SOLID_ANGLE_UNIT())");
    let uncert = e.add(&format!(
        "UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-06),#{dim},'distance','')"
    ));
    let ctx = e.add(&format!(
        "(GEOMETRIC_REPRESENTATION_CONTEXT(3)GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT((#{uncert}))GLOBAL_UNIT_ASSIGNED_CONTEXT((#{dim},#{angle},#{solid_angle}))REPRESENTATION_CONTEXT('Context','3D'))"
    ));
    (app_ctx, ctx)
}

fn emit_solid_brep(e: &mut StepEmitter, solid: &Solid, name: &str) -> usize {
    let m = resolve_t_junctions(&solid.mesh().welded(1e-7));
    let hints = solid.hints();

    // -- classify ----------------------------------------------------------
    let mut owner: Vec<Option<usize>> = vec![None; m.tris.len()]; // group index
    let mut groups: Vec<FaceGroup> = Vec::new();

    for (hi, h) in hints.iter().enumerate() {
        if !is_classifiable(h) {
            continue;
        }
        let tol = REL_ON_SURF * surf_scale(h) + ABS_TOL;
        let mut claimed = Vec::new();
        for (ti, t) in m.tris.iter().enumerate() {
            if owner[ti].is_some() {
                continue;
            }
            let on = t.iter().all(|&vi| {
                surf_distance(h, m.verts[vi])
                    .map(|d| d <= tol)
                    .unwrap_or(false)
            });
            if !on {
                continue;
            }
            // reject chords spanning the surface (e.g. caps of a sphere):
            // the triangle centroid must be on-surface too, and the geometric
            // normal must roughly agree with the analytic one.
            let (a, b, c) = (m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
            let centroid = (a + b + c) * (1.0 / 3.0);
            if surf_distance(h, centroid)
                .map(|d| d > 3.0 * tol)
                .unwrap_or(true)
            {
                continue;
            }
            let gn = (b - a).cross(c - a).normalized();
            if let Some(an) = surf_normal(h, centroid) {
                if gn.dot(an).abs() < 0.7 {
                    continue;
                }
            }
            claimed.push(ti);
        }
        if !claimed.is_empty() {
            for &ti in &claimed {
                owner[ti] = Some(groups.len());
            }
            groups.push(FaceGroup {
                surf: FaceSurf::Hint(hi),
                tris: claimed,
            });
        }
    }

    // planar clustering of the remainder
    let mut slivers: Vec<usize> = Vec::new();
    let mut plane_key: HashMap<(i64, i64, i64, i64), usize> = HashMap::new();
    for (ti, t) in m.tris.iter().enumerate() {
        if owner[ti].is_some() {
            continue;
        }
        let (a, b, c) = (m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
        let n = (b - a).cross(c - a);
        if n.norm() < ABS_TOL {
            slivers.push(ti);
            continue;
        }
        let n = n.normalized();
        let d = n.dot(a);
        let q = |x: f64| (x / PLANE_QUANT).round() as i64;
        let key = (q(n.x), q(n.y), q(n.z), q(d));
        let gi = *plane_key.entry(key).or_insert_with(|| {
            groups.push(FaceGroup {
                surf: FaceSurf::Plane { normal: n, d },
                tris: Vec::new(),
            });
            groups.len() - 1
        });
        owner[ti] = Some(gi);
        groups[gi].tris.push(ti);
    }

    adopt_slivers(&m.tris, &m.verts, slivers, &mut owner, &mut groups);

    // One STEP face per connected region: coplanar stud tops or the flanks of
    // separate teeth on one cylinder are distinct faces, and a face whose
    // "holes" are really other regions' outer bounds is invalid.
    let groups = split_components(&m.tris, groups);

    // -- emit ---------------------------------------------------------------

    // --- shared-edge topology --------------------------------------------
    let group_loops: Vec<Vec<Vec<usize>>> = groups
        .iter()
        .map(|g| {
            if g.tris.is_empty() {
                Vec::new()
            } else {
                boundary_loops(&m.tris, &g.tris)
            }
        })
        .collect();

    // which group owns each directed boundary half-edge
    let mut he_owner: HashMap<(usize, usize), usize> = HashMap::new();
    for (gi, loops) in group_loops.iter().enumerate() {
        for lp in loops {
            let n = lp.len();
            for i in 0..n {
                he_owner.insert((lp[i], lp[(i + 1) % n]), gi);
            }
        }
    }
    let nodes = detect_nodes(&group_loops, &he_owner, &m.verts);

    let mut emit = Emit {
        e: &mut *e,
        vertex_ids: HashMap::new(),
    };
    let mut edge_table = EdgeTable::new();
    let mut face_ids = Vec::new();

    for (gi, g) in groups.iter().enumerate() {
        if g.tris.is_empty() {
            continue;
        }
        let loops = &group_loops[gi];
        if loops.is_empty() {
            // closed surface with no boundary (e.g. a lone full sphere): STEP
            // still wants a bound — fall back to faceted for this group.
            for &ti in &g.tris {
                face_ids.push(emit_faceted_triangle(
                    &mut emit,
                    &m.verts,
                    m.tris[ti],
                    &mut edge_table,
                ));
            }
            continue;
        }

        // outer bound = largest loop; the rest are holes
        let mut order: Vec<usize> = (0..loops.len()).collect();
        order.sort_by(|&i, &j| {
            loop_area(&loops[j], &m.verts)
                .partial_cmp(&loop_area(&loops[i], &m.verts))
                .unwrap()
        });
        let mut bound_ids = Vec::new();
        for (rank, &li) in order.iter().enumerate() {
            let oriented =
                loop_oriented_edges(&loops[li], &nodes, &mut edge_table, &mut emit, &m.verts);
            let el = emit
                .e
                .add(&format!("EDGE_LOOP('',({}))", oriented.join(",")));
            let kind = if rank == 0 {
                "FACE_OUTER_BOUND"
            } else {
                "FACE_BOUND"
            };
            bound_ids.push(format!("#{}", emit.e.add(&format!("{kind}('',#{el},.T.)"))));
        }

        // surface geometry + sense
        let t0 = m.tris[g.tris[0]];
        let (a, b, c) = (m.verts[t0[0]], m.verts[t0[1]], m.verts[t0[2]]);
        let centroid = (a + b + c) * (1.0 / 3.0);
        let gn = (b - a).cross(c - a).normalized();
        let (surf_id, same_sense) = match &g.surf {
            FaceSurf::Hint(hi) => {
                let h = &hints[*hi];
                let (placement, body) = match h {
                    Surface::Cylinder { placement, radius } => {
                        (placement, format!("CYLINDRICAL_SURFACE('',@,{radius:.9})"))
                    }
                    Surface::Sphere { placement, radius } => {
                        (placement, format!("SPHERICAL_SURFACE('',@,{radius:.9})"))
                    }
                    Surface::Torus {
                        placement,
                        major,
                        minor,
                    } => (
                        placement,
                        format!("TOROIDAL_SURFACE('',@,{major:.9},{minor:.9})"),
                    ),
                    Surface::Cone {
                        placement,
                        radius,
                        half_angle,
                    } => (
                        placement,
                        format!("CONICAL_SURFACE('',@,{radius:.9},{half_angle:.9})"),
                    ),
                    _ => unreachable!("only curved hints are classified"),
                };
                let a2 = emit.axis2(placement.location, placement.z_dir, placement.x_dir);
                let body = body.replace('@', &format!("#{a2}"));
                let sid = emit.e.add(&body);
                let sense = surf_normal(h, centroid)
                    .map(|an| gn.dot(an) >= 0.0)
                    .unwrap_or(true);
                (sid, sense)
            }
            FaceSurf::Plane { normal, d } => {
                let origin = *normal * *d;
                // any in-plane x direction
                let xd = pick_perp(*normal);
                let a2 = emit.axis2(origin, *normal, xd);
                let sid = emit.e.add(&format!("PLANE('',#{a2})"));
                (sid, gn.dot(*normal) >= 0.0)
            }
        };
        let sense = if same_sense { ".T." } else { ".F." };
        let fid = emit.e.add(&format!(
            "ADVANCED_FACE('',({}),#{surf_id},{sense})",
            bound_ids.join(",")
        ));
        face_ids.push(fid);
    }

    let shell_refs = face_ids
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(",");
    let shell = e.add(&format!("CLOSED_SHELL('',({shell_refs}))"));
    let brep = e.add(&format!("MANIFOLD_SOLID_BREP('{name}',#{shell})"));
    brep
}

fn pick_perp(n: Pnt) -> Pnt {
    let cand = if n.x.abs() <= n.y.abs() && n.x.abs() <= n.z.abs() {
        Pnt::new(1.0, 0.0, 0.0)
    } else if n.y.abs() <= n.z.abs() {
        Pnt::new(0.0, 1.0, 0.0)
    } else {
        Pnt::new(0.0, 0.0, 1.0)
    };
    n.cross(cand).normalized()
}

fn emit_faceted_triangle(
    emit: &mut Emit,
    verts: &[Pnt],
    t: [usize; 3],
    edge_table: &mut EdgeTable,
) -> usize {
    let (a, b, c) = (verts[t[0]], verts[t[1]], verts[t[2]]);
    let n = (b - a).cross(c - a).normalized();
    let mut oriented = Vec::new();
    for (u, v) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
        oriented.extend(chain_oriented_edges(
            &[u, v],
            false,
            edge_table,
            emit,
            verts,
        ));
    }
    let el = emit
        .e
        .add(&format!("EDGE_LOOP('',({}))", oriented.join(",")));
    let bound = emit.e.add(&format!("FACE_OUTER_BOUND('',#{el},.T.)"));
    let a2 = emit.axis2(a, n, pick_perp(n));
    let plane = emit.e.add(&format!("PLANE('',#{a2})"));
    emit.e
        .add(&format!("ADVANCED_FACE('',(#{bound}),#{plane},.T.)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brep_algo_api::cut;
    use crate::brep_prim_api::{make_box, make_cylinder, MeshParams};

    #[test]
    fn half_cylinder_exports_analytic_cylinder_face() {
        let cyl = make_cylinder(10.0, 20.0, MeshParams::default());
        // cut away the x < 0 half
        let block = make_box(Pnt::new(-11.0, -11.0, -1.0), 11.0, 22.0, 22.0);
        let half = cut(&cyl, &block);
        assert!(half.volume() > 0.0);
        assert_eq!(half.hints().len(), 1, "hint survives the boolean");

        let step = write_step_analytic(&half, "half_cylinder");
        assert!(
            step.contains("CYLINDRICAL_SURFACE"),
            "analytic face emitted"
        );
        assert!(step.contains("MANIFOLD_SOLID_BREP"));
        assert!(step.contains("CIRCLE"), "cap boundary fitted as arcs");
        // The cylindrical wall must be ONE face, not hundreds of slivers:
        let n_cyl = step.matches("CYLINDRICAL_SURFACE").count();
        assert_eq!(n_cyl, 1, "single cylindrical face");
    }

    /// A long slanted beam: the T-junction search used to visit every 1 mm cell
    /// of each edge's bounding box, billions here (cadbuildr/monorepo#2272).
    #[test]
    fn long_slanted_beam_exports_quickly() {
        use crate::mesh::TriMesh;
        let mut m = make_box(Pnt::origin(), 9000.0, 180.0, 400.0).mesh().clone();
        // slant it about y, then about z: no edge follows an axis
        let ((s1, c1), (s2, c2)) = (0.15_f64.sin_cos(), 0.4_f64.sin_cos());
        for p in &mut m.verts {
            let q = Pnt::new(p.x * c1 - p.z * s1, p.y, p.x * s1 + p.z * c1);
            *p = Pnt::new(q.x * c2 - q.y * s2, q.x * s2 + q.y * c2, q.z);
        }
        let t = std::time::Instant::now();
        let step = write_step_analytic(&Solid::from_mesh(m), "beam");
        assert!(t.elapsed().as_secs() < 5, "took {:?}", t.elapsed());
        assert_eq!(step.matches("ADVANCED_FACE").count(), 6);

        // a vertex in the middle of a long slanted edge is still found
        let (a, b) = (Pnt::origin(), Pnt::new(9000.0, 3000.0, 1300.0));
        let split = TriMesh {
            verts: vec![
                a,
                b,
                Pnt::new(0.0, 500.0, 0.0),
                a + (b - a) * 0.37,
                Pnt::new(0.0, 0.0, -500.0),
            ],
            tris: vec![[0, 1, 2], [3, 0, 4], [1, 3, 4]],
        };
        assert_eq!(resolve_t_junctions(&split).tris.len(), 2 + 4);
    }

    #[test]
    fn full_cylinder_boundaries_are_circles() {
        let cyl = make_cylinder(5.0, 8.0, MeshParams::default());
        let step = write_step_analytic(&cyl, "cyl");
        assert!(step.contains("CYLINDRICAL_SURFACE"));
        // both rims fit as full circles
        assert!(step.matches("CIRCLE").count() >= 2);
    }

    #[test]
    fn cone_and_frustum_export_conical_surface() {
        use crate::brep_prim_api::make_cone;
        let cone = make_cone(8.0, 0.0, 15.0, MeshParams::default()); // true cone
        let step = write_step_analytic(&cone, "cone");
        assert_eq!(
            step.matches("CONICAL_SURFACE").count(),
            1,
            "one conical face"
        );
        assert!(!step.contains("CYLINDRICAL_SURFACE"));

        let frustum = make_cone(10.0, 5.0, 12.0, MeshParams::default());
        let step2 = write_step_analytic(&frustum, "frustum");
        assert_eq!(step2.matches("CONICAL_SURFACE").count(), 1);
    }

    #[test]
    fn through_hole_is_clean_analytic_topology() {
        // A drilled box: T-junction resolution must yield exactly 6 planes + 1
        // cylinder with a clean boundary (a handful of inner bounds), not the
        // dozens of spurious loops a non-conforming BSP mesh produces.
        let block = make_box(Pnt::new(0.0, 0.0, 0.0), 40.0, 40.0, 5.0);
        let hole = make_cylinder(8.0, 5.0, MeshParams::default());
        let hole = hole.transformed(&crate::gp::Trsf::translation(Pnt::new(20.0, 20.0, 0.0)));
        let part = cut(&block, &hole);
        let step = write_step_analytic(&part, "drilled");
        assert_eq!(step.matches("CYLINDRICAL_SURFACE").count(), 1);
        assert_eq!(
            step.matches("ADVANCED_FACE").count(),
            7,
            "6 planes + 1 cylinder"
        );
        // inner bounds: the two hole rims (top & bottom) — not dozens
        assert!(
            step.matches("FACE_BOUND('").count() <= 4,
            "clean boundary after T-junction resolution"
        );
    }

    /// A whole sphere or ring has no edge of its own: it is written as facets,
    /// which must share theirs.
    #[test]
    fn whole_sphere_and_ring_are_closed_solids() {
        use crate::brep_prim_api::{make_sphere, make_torus};
        let mp = MeshParams::default();
        for solid in [make_sphere(5.0, mp), make_torus(10.0, 1.5, mp)] {
            let step = write_step_analytic(&solid, "round");
            assert!(step.matches("ADVANCED_FACE").count() > 10);
            assert_eq!(step_open_edges(&step), 0);
        }
    }

    /// A tetrahedron with one corner cut off by a triangle too small to have a
    /// normal.
    #[test]
    fn a_tiny_triangle_leaves_no_hole() {
        let p = |x: f64, y: f64, z: f64| Pnt::new(x, y, z);
        let cut = 1e-4;
        let (x, y, z) = (p(cut, 0.0, 0.0), p(0.0, cut, 0.0), p(0.0, 0.0, cut));
        let (a, b, c) = (p(10.0, 0.0, 0.0), p(0.0, 10.0, 0.0), p(0.0, 0.0, 10.0));
        let mut m = TriMesh::new();
        m.push_triangle(a, b, c);
        m.push_triangle(x, z, y);
        for (from, to, near, far) in [(x, y, a, b), (y, z, b, c), (z, x, c, a)] {
            m.push_triangle(from, to, far);
            m.push_triangle(from, far, near);
        }
        let step = write_step_analytic(&Solid::from_mesh(m), "corner");
        assert_eq!(step_open_edges(&step), 0);
        assert_eq!(step.matches("ADVANCED_FACE").count(), 4);
    }

    /// Two boxes that touch along one edge: four faces meet there.
    #[test]
    fn boxes_that_touch_along_an_edge_stay_closed() {
        let mut m = TriMesh::new();
        for d in [0.0, 10.0] {
            let b = make_box(Pnt::new(d, d, 0.0), 10.0, 10.0, 10.0);
            let c = b.mesh();
            for t in &c.tris {
                let [x, y, z] = t.map(|i| c.verts[i]);
                m.push_triangle(x, y, z);
            }
        }
        let step = write_step_analytic(&Solid::from_mesh(m), "touching");
        assert_eq!(step_open_edges(&step), 0);
        assert_eq!(step.matches("ADVANCED_FACE").count(), 12);
    }

    #[test]
    fn plain_box_is_six_planes() {
        let b = make_box(Pnt::new(0.0, 0.0, 0.0), 4.0, 5.0, 6.0);
        let step = write_step_analytic(&b, "box");
        assert_eq!(step.matches("PLANE(").count(), 6);
        assert!(!step.contains("CYLINDRICAL_SURFACE"));
    }
}
