//! Face and edge topology of a tessellated solid, for viewers.
//!
//! IronStream's solids are watertight triangle meshes (see `ARCHITECTURE.md`):
//! booleans run on triangles, so the output carries no face ids. A CAD viewer
//! still needs B-rep-like faces (to highlight and pick one) and B-rep edges (to
//! draw the model's outline and pick an edge). This module rebuilds them from
//! the mesh plus the solid's analytic provenance (`Solid::hints`), the same
//! inputs the analytic STEP writer uses:
//!
//! 1. every triangle on a hinted curved surface (cylinder, cone, sphere,
//!    torus) belongs to that surface, as in [`crate::analytic_step`];
//!    A freeform face its builder recorded (`Solid::patches`: a loft, a
//!    thickened sheet) is matched the same way;
//! 2. the other triangles join their neighbours across edges where the two
//!    meet at less than `smooth_angle_deg`: a flat face is one face, and an
//!    unhinted curved patch (a fillet, a loft, an arc in a profile) is one
//!    smooth face instead of hundreds of facets;
//! 3. a face is one connected region (two coplanar stud tops are two faces);
//! 4. an edge is a maximal chain of mesh segments between the same two faces,
//!    split at sharp corners (and at its ends where a third face starts).
//!
//! BSP booleans leave T-junctions (a segment split on one side of a seam but
//! not on the other). Adjacency is computed on the segments split at every
//! vertex lying on them, so faces still connect and edges still pair up.
//!
//! Face ids index `tri_face` in the order the solid's triangles are stored,
//! so they line up with `solid.mesh().tris`.

use crate::analytic_step::{
    is_classifiable, same_surface, surf_distance, surf_normal, surf_scale, ABS_TOL, REL_ON_SURF,
};
use crate::gp::Pnt;
use crate::topods::Solid;
use std::collections::{BTreeMap, HashMap};

/// A facet this parallel (cosine) to a surface's normal is on it: no need to
/// look for a better one. A facet of an arc in 24 leans by 7.5 degrees.
const WELL_ALIGNED: f64 = 0.99;

/// A facet leaning more than this from a surface (cosine, 23 degrees) is not on
/// it, however near: at the rim of a round, a crumb of the flat side next to it
/// is within the tolerance. A facet of a circle in 8 leans by up to 22.5.
const LEAST_ALIGNED: f64 = 0.92;

/// A speck is smaller than a square of this side, and narrower than this, both
/// relative to the solid's diagonal.
const SPECK_SIZE: f64 = 2e-3;
const SPECK_WIDTH: f64 = 2e-4;

/// A triangle at most this many weld distances wide has no visible width: it
/// belongs to whichever face it borders most.
const THREAD_WIDTH: f64 = 10.0;
/// Enough for long chains of them; every pass makes the outline shorter.
const MAX_THREAD_PASSES: usize = 64;

/// Neighbours closer to parallel than this (degrees) are one flat patch.
const COPLANAR_DEG: f64 = 0.25;
/// Two flat patches are facets of one curved surface when the wider is at
/// most this many times the narrower across their shared seam.
const MAX_FACET_WIDTH_RATIO: f64 = 2.5;

/// A recorded freeform face whose normals all stay within this angle (degrees)
/// is flat: it is classified as a plane, like any other flat face.
const FLAT_PATCH_DEG: f64 = 0.02;

/// No face on that side (an open mesh boundary).
pub const NO_FACE: u32 = u32::MAX;

/// Tuning for [`face_topology_with`].
#[derive(Clone, Copy, Debug)]
pub struct TopoParams {
    /// Unhinted facets meeting at less than this angle (degrees), and about
    /// as wide as each other, are one curved face. Above the facet angle of a
    /// tessellated arc (5.6° at 64 segments); the same as the viewer's
    /// crease angle, so no edge is drawn that the crease view would hide.
    pub smooth_angle_deg: f64,
    /// An edge polyline turning by more than this (degrees) at a vertex is
    /// split there into two edges.
    pub corner_angle_deg: f64,
}

impl Default for TopoParams {
    fn default() -> Self {
        TopoParams {
            smooth_angle_deg: 30.0,
            corner_angle_deg: 25.0,
        }
    }
}

/// One edge: a polyline (closed when its first and last points coincide)
/// between two faces.
#[derive(Clone, Debug)]
pub struct TopoEdge {
    pub points: Vec<Pnt>,
    /// The faces on either side; `NO_FACE` for an open boundary.
    pub faces: [u32; 2],
}

/// Faces and edges of a solid's mesh.
#[derive(Clone, Debug, Default)]
pub struct FaceTopology {
    /// Face id of every triangle of `solid.mesh()`, in order.
    pub tri_face: Vec<u32>,
    pub face_count: u32,
    pub edges: Vec<TopoEdge>,
}

struct Dsu(Vec<u32>);

impl Dsu {
    fn find(&mut self, mut x: u32) -> u32 {
        while self.0[x as usize] != x {
            let p = self.0[self.0[x as usize] as usize];
            self.0[x as usize] = p;
            x = p;
        }
        x
    }
    fn union(&mut self, a: u32, b: u32) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            // smaller root wins: ids stay deterministic
            if a < b {
                self.0[b as usize] = a;
            } else {
                self.0[a as usize] = b;
            }
        }
    }
}

/// Faces and edges with the default [`TopoParams`].
pub fn face_topology(solid: &Solid) -> FaceTopology {
    face_topology_with(solid, &TopoParams::default())
}

pub fn face_topology_with(solid: &Solid, params: &TopoParams) -> FaceTopology {
    let m = solid.mesh();
    let nt = m.tris.len();
    if nt == 0 {
        return FaceTopology::default();
    }
    let bb = m.bbox();
    let diag = ((bb.max[0] - bb.min[0]).powi(2)
        + (bb.max[1] - bb.min[1]).powi(2)
        + (bb.max[2] - bb.min[2]).powi(2))
    .sqrt()
    .max(1e-9);

    // -- canonical vertices (coincident positions share an id) -------------
    let weld = (diag * 1e-7).max(1e-9);
    let (cpos, canon) = crate::mesh::weld_map(&m.verts, weld);
    let tri_v = |t: usize| -> [u32; 3] {
        let [a, b, c] = m.tris[t];
        [canon[a] as u32, canon[b] as u32, canon[c] as u32]
    };

    // -- triangle normals (None: degenerate) ---------------------------------
    // A triangle flatter than the weld distance has none: a cap over points in
    // line is full of them, and rounding alone decides where they face.
    let mut normals: Vec<Option<Pnt>> = (0..nt)
        .map(|t| {
            let [a, b, c] = m.tris[t];
            let n = (m.verts[b] - m.verts[a]).cross(m.verts[c] - m.verts[a]);
            let len = n.norm();
            let long = (0..3)
                .map(|k| (m.verts[m.tris[t][(k + 1) % 3]] - m.verts[m.tris[t][k]]).norm())
                .fold(0.0, f64::max);
            if len <= weld * long || !len.is_finite() {
                None
            } else {
                Some(n * (1.0 / len))
            }
        })
        .collect();

    // -- faces their builder recorded, numbered after the hints. They come
    // first: a hint can be loose (a revolved spline carries a torus through
    // every three of its points) and would cut such a face into strips.
    let mut hint_of: Vec<i32> = vec![-1; nt];
    let first_patch = solid.hints().len() as i32;
    let mut next = first_patch;
    // A face on an analytic surface goes by the first number that surface has,
    // so that two features on one cylinder still make one face.
    let mut named: Vec<(&crate::geom::Surface, i32)> = (0..).zip(solid.hints()).map(|(i, h)| (h, i)).collect();
    for patch in solid.patches() {
        let index = patch.index();
        let mut number: HashMap<u32, i32> = HashMap::new();
        for t in 0..nt {
            if hint_of[t] >= 0 {
                continue;
            }
            let Some(n) = normals[t] else { continue };
            let [a, b, c] = m.tris[t];
            let centroid = (m.verts[a] + m.verts[b] + m.verts[c]) * (1.0 / 3.0);
            if let Some(f) = index.face_at(centroid, n, diag * 1e-6) {
                hint_of[t] = *number.entry(f).or_insert_with(|| {
                    let own = next + f as i32;
                    let Some(s) = patch.surface(f) else {
                        return own;
                    };
                    let known = named.iter().find(|(h, _)| same_surface(h, s, diag * 1e-6));
                    known.map(|k| k.1).unwrap_or_else(|| {
                        named.push((s, own));
                        own
                    })
                });
            }
        }
        next += patch.face_count() as i32;
    }

    // -- analytic classification: the first hint that fits claims, unless a
    // later one is clearly better aligned (where a pin crosses a drum, a strip
    // of it lies near the drum's surface too, at an angle).
    let mut aligned: Vec<f64> = hint_of.iter().map(|&h| f64::from(h >= 0)).collect();
    let mut seen_hints: Vec<String> = Vec::new();
    for (hi, h) in solid.hints().iter().enumerate() {
        if !is_classifiable(h) {
            continue;
        }
        let tag = format!("{h:?}");
        if seen_hints.contains(&tag) {
            continue; // the same surface twice (a boolean merges both hint lists)
        }
        seen_hints.push(tag);
        let tol = REL_ON_SURF * surf_scale(h) + ABS_TOL;
        for t in 0..nt {
            if aligned[t] >= WELL_ALIGNED {
                continue;
            }
            let Some(gn) = normals[t] else { continue };
            let [a, b, c] = m.tris[t];
            let (pa, pb, pc) = (m.verts[a], m.verts[b], m.verts[c]);
            let on = |p: Pnt| surf_distance(h, p).map(|d| d <= tol).unwrap_or(false);
            if !(on(pa) && on(pb) && on(pc)) {
                continue;
            }
            let centroid = (pa + pb + pc) * (1.0 / 3.0);
            if surf_distance(h, centroid)
                .map(|d| d > 3.0 * tol)
                .unwrap_or(true)
            {
                continue;
            }
            let fit = surf_normal(h, centroid).map_or(LEAST_ALIGNED, |an| gn.dot(an).abs());
            if fit < LEAST_ALIGNED || (hint_of[t] >= 0 && fit < aligned[t] + 0.05) {
                continue;
            }
            hint_of[t] = hi as i32;
            aligned[t] = fit;
        }
    }

    // -- segments, split at T-junctions --------------------------------------
    // (lo, hi, tri) for every triangle side; sorting groups shared sides.
    let mut sides: Vec<(u32, u32, u32)> = Vec::with_capacity(nt * 3);
    for t in 0..nt {
        let v = tri_v(t);
        for k in 0..3 {
            let (a, b) = (v[k], v[(k + 1) % 3]);
            if a != b {
                sides.push((a.min(b), a.max(b), t as u32));
            }
        }
    }
    sides.sort_unstable();
    let mut open: Vec<usize> = Vec::new();
    {
        let mut i = 0;
        while i < sides.len() {
            let mut j = i + 1;
            while j < sides.len() && sides[j].0 == sides[i].0 && sides[j].1 == sides[i].1 {
                j += 1;
            }
            if j - i == 1 {
                open.push(i);
            }
            i = j;
        }
    }
    let mut segs: Vec<(u32, u32, u32)> = Vec::with_capacity(sides.len() + open.len());
    if open.is_empty() {
        segs = sides;
    } else {
        let splits = split_open_sides(&sides, &open, &cpos, diag);
        let mut oi = 0;
        for (i, s) in sides.iter().enumerate() {
            if oi < open.len() && open[oi] == i {
                let mids = &splits[oi];
                oi += 1;
                if !mids.is_empty() {
                    let mut prev = s.0;
                    for &w in mids.iter().chain(std::iter::once(&s.1)) {
                        segs.push((prev.min(w), prev.max(w), s.2));
                        prev = w;
                    }
                    continue;
                }
            }
            segs.push(*s);
        }
        segs.sort_unstable();
    }

    // -- faces: union neighbours that belong together ------------------------
    let mut groups: Vec<(usize, usize)> = Vec::new(); // [i, j) ranges of `segs`
    {
        let mut i = 0;
        while i < segs.len() {
            let mut j = i + 1;
            while j < segs.len() && segs[j].0 == segs[i].0 && segs[j].1 == segs[i].1 {
                j += 1;
            }
            groups.push((i, j));
            i = j;
        }
    }
    let pairs = |groups: &[(usize, usize)]| -> Vec<(usize, usize, usize)> {
        // (tri, tri, segment index) of every adjacent pair
        let mut out = Vec::new();
        for &(i, j) in groups {
            for x in i..j {
                for y in x + 1..j {
                    let (s, t) = (segs[x].2 as usize, segs[y].2 as usize);
                    if s != t {
                        out.push((s, t, x));
                    }
                }
            }
        }
        out
    };
    let adjacent = pairs(&groups);
    // Twice when the first pass leaves specks: they are then slivers too.
    let mut swept = false;
    let (tri_face, face_count) = loop {
        // Degenerate slivers join a neighbour's face: `adopted` is a triangle of it.
        let mut adopted: Vec<Option<u32>> = vec![None; nt];
        loop {
            let mut changed = false;
            for &(i, j) in &groups {
                for x in i..j {
                    let s = segs[x].2 as usize;
                    if normals[s].is_some() || adopted[s].is_some() {
                        continue;
                    }
                    for y in i..j {
                        let t = segs[y].2 as usize;
                        if t != s && (normals[t].is_some() || adopted[t].is_some()) {
                            adopted[s] = Some(adopted[t].unwrap_or(t as u32));
                            changed = true;
                            break;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        // One collapsed to a point has no sides: it goes with whatever is there.
        if (0..nt).any(|t| normals[t].is_none() && adopted[t].is_none()) {
            let mut at: HashMap<u32, u32> = HashMap::new();
            for t in 0..nt {
                if let Some(f) = adopted[t].or(normals[t].map(|_| t as u32)) {
                    for v in tri_v(t) {
                        at.entry(v).or_insert(f);
                    }
                }
            }
            for t in 0..nt {
                if normals[t].is_none() && adopted[t].is_none() {
                    adopted[t] = tri_v(t).iter().find_map(|v| at.get(v).copied());
                }
            }
        }
        let across = across_slivers(&normals, &adjacent, &segs, &cpos, weld);
        let cos_flat = COPLANAR_DEG.to_radians().cos();
        let cos_flat_patch = FLAT_PATCH_DEG.to_radians().cos();
        // A connected run of triangles claimed by one hint that is flat is not
        // that curved surface: a hint can be loose (a revolve stamps a torus
        // through any three profile corners), and a ring of tiny ears on a flat
        // annulus fits it. Such runs go back to the planar classification.
        {
            let mut hd = Dsu((0..nt as u32).collect());
            for (s, t) in adjacent
                .iter()
                .map(|&(s, t, _)| (s, t))
                .chain(across.iter().copied())
            {
                if hint_of[s] >= 0 && hint_of[s] == hint_of[t] {
                    hd.union(s as u32, t as u32);
                }
            }
            let mut first: HashMap<u32, (Pnt, bool)> = HashMap::new();
            for t in 0..nt {
                if hint_of[t] < 0 {
                    continue;
                }
                let n = normals[t].unwrap_or(Pnt::new(0.0, 0.0, 0.0));
                let e = first.entry(hd.find(t as u32)).or_insert((n, true));
                let cos_run = if hint_of[t] >= first_patch {
                    cos_flat_patch
                } else {
                    cos_flat
                };
                if e.1 && e.0.dot(n).abs() < cos_run {
                    e.1 = false;
                }
            }
            for t in 0..nt {
                if hint_of[t] >= 0 && first[&hd.find(t as u32)].1 {
                    hint_of[t] = -1;
                }
            }
        }
        let cos_smooth = params.smooth_angle_deg.to_radians().cos();
        let mut dsu = Dsu((0..nt as u32).collect());
        // (1) one surface: the same hint, or coplanar unhinted neighbours. A
        // neighbour folded back onto the same plane (a zero-thickness fin the
        // BSP left behind) is part of that face too, not a face of its own.
        for &(s, t, _) in &adjacent {
            let (Some(ns), Some(nt_)) = (normals[s], normals[t]) else {
                continue;
            };
            let same = match (hint_of[s], hint_of[t]) {
                (-1, -1) => ns.dot(nt_).abs() >= cos_flat,
                (a, b) => a == b,
            };
            if same {
                dsu.union(s as u32, t as u32);
            }
        }
        // (2) facets of one unhinted curved surface: neighbours meeting at a
        // shallow angle whose flat patches are about as wide as each other
        // across the seam (the strips of a tessellated arc). A flat face meeting
        // a tangent round is much wider than the round's facets, so it stays its
        // own face, as in OCCT.
        let mut patch_verts: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut patch_tris: HashMap<u32, u32> = HashMap::new();
        for t in 0..nt {
            if hint_of[t] < 0 && normals[t].is_some() {
                let r = dsu.find(t as u32);
                patch_verts.entry(r).or_default().extend(tri_v(t));
                *patch_tris.entry(r).or_default() += 1;
            }
        }
        for v in patch_verts.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        let width = |patch: u32, n: Pnt, seam: Pnt| -> f64 {
            let across = n.cross(seam);
            let len = across.norm();
            if !(len > 0.0) {
                return 0.0;
            }
            let across = across * (1.0 / len);
            let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
            for &v in &patch_verts[&patch] {
                let d = cpos[v as usize].dot(across);
                lo = lo.min(d);
                hi = hi.max(d);
            }
            hi - lo
        };
        let mut decided: HashMap<(u32, u32), bool> = HashMap::new();
        let mut merges: Vec<(u32, u32)> = Vec::new();
        for &(s, t, x) in &adjacent {
            if hint_of[s] >= 0 || hint_of[t] >= 0 {
                continue;
            }
            let (Some(ns), Some(nt_)) = (normals[s], normals[t]) else {
                continue;
            };
            let c = ns.dot(nt_);
            if c >= cos_flat || c < cos_smooth {
                continue;
            }
            let (ps, pt) = (dsu.find(s as u32), dsu.find(t as u32));
            if ps == pt {
                continue;
            }
            let key = (ps.min(pt), ps.max(pt));
            let ok = *decided.entry(key).or_insert_with(|| {
                let seam = cpos[segs[x].1 as usize] - cpos[segs[x].0 as usize];
                let (ws, wt) = (width(ps, ns, seam), width(pt, nt_, seam));
                let (lo, hi) = (ws.min(wt), ws.max(wt));
                // A lone triangle (not coplanar with any neighbour) is a facet of
                // a freeform surface (a loft or sweep strip), never a flat face.
                let lone = patch_tris[&ps] == 1 || patch_tris[&pt] == 1;
                lone || (lo > 0.0 && hi <= MAX_FACET_WIDTH_RATIO * lo)
            });
            if ok {
                merges.push((ps, pt));
            }
        }
        for (a, b) in merges {
            dsu.union(a, b);
        }
        // The two sides of a sliver are one face when they are on one surface.
        for &(a, b) in &across {
            let (Some(na), Some(nb)) = (normals[a], normals[b]) else {
                continue;
            };
            let same = match (hint_of[a], hint_of[b]) {
                (-1, -1) => {
                    let apart = m.verts[m.tris[b][0]] - m.verts[m.tris[a][0]];
                    na.dot(nb) >= cos_flat && apart.dot(na).abs() <= 10.0 * weld
                }
                (x, y) => x == y,
            };
            if same {
                dsu.union(a as u32, b as u32);
            }
        }
        let mut root_id: HashMap<u32, u32> = HashMap::new();
        let mut tri_face = Vec::with_capacity(nt);
        for t in 0..nt {
            let r = dsu.find(adopted[t].unwrap_or(t as u32));
            let next = root_id.len() as u32;
            tri_face.push(*root_id.entry(r).or_insert(next));
        }
        let face_count = root_id.len() as u32;
        if !swept {
            swept = true;
            let specks = specks(m, &tri_face, face_count, &hint_of, &adjacent, diag);
            if !specks.is_empty() {
                for t in specks {
                    normals[t] = None;
                }
                continue;
            }
        }
        break (tri_face, face_count);
    };
    let (tri_face, face_count) =
        settle_threads(m, tri_face, face_count, &normals, &segs, &groups, &cpos, weld);

    // -- edges: boundary segments between two faces, chained ------------------
    let mut by_pair: BTreeMap<(u32, u32), Vec<(u32, u32)>> = BTreeMap::new();
    for &(i, j) in &groups {
        let fa = tri_face[segs[i].2 as usize];
        let fb = (i + 1..j)
            .map(|x| tri_face[segs[x].2 as usize])
            .find(|&f| f != fa);
        let pair = match fb {
            Some(fb) => (fa.min(fb), fa.max(fb)),
            None if j - i == 1 => (fa, NO_FACE),
            None => continue, // interior to one face
        };
        by_pair
            .entry(pair)
            .or_default()
            .push((segs[i].0, segs[i].1));
    }
    let cos_corner = params.corner_angle_deg.to_radians().cos();
    let mut edges = Vec::new();
    for (pair, list) in by_pair {
        for chain in chain_segments(&list, &cpos, cos_corner) {
            edges.push(TopoEdge {
                points: chain.iter().map(|&v| cpos[v as usize]).collect(),
                faces: [pair.0, pair.1],
            });
        }
    }

    FaceTopology {
        tri_face,
        face_count,
        edges,
    }
}

/// Gives every triangle without a visible width to the face it shares the
/// longest border with. In another face it is a thread of that face lying
/// across this one, and its outline a line there and back.
///
/// Runs of such triangles move first. A run can be a thread end to end with thin
/// facets that are where they belong, so then the strips move: triangles that
/// lie side by side. Then single ones. Each move makes the lines between faces
/// shorter, so it ends.
#[allow(clippy::too_many_arguments)]
fn settle_threads(
    m: &crate::mesh::TriMesh,
    mut face: Vec<u32>,
    face_count: u32,
    normals: &[Option<Pnt>],
    segs: &[(u32, u32, u32)],
    groups: &[(usize, usize)],
    cpos: &[Pnt],
    weld: f64,
) -> (Vec<u32>, u32) {
    let long = |t: usize| {
        let [a, b, c] = m.tris[t].map(|v| m.verts[v]);
        (b - a).norm().max((c - b).norm()).max((a - c).norm())
    };
    let thin: Vec<bool> = (0..face.len())
        .map(|t| {
            let [a, b, c] = m.tris[t].map(|v| m.verts[v]);
            normals[t].is_none() || (b - a).cross(c - a).norm() <= THREAD_WIDTH * weld * long(t)
        })
        .collect();
    let near: Vec<(usize, usize, f64)> = groups
        .iter()
        .filter(|&&(i, j)| (i..j).any(|x| thin[segs[x].2 as usize]))
        .map(|&(i, j)| (i, j, (cpos[segs[i].1 as usize] - cpos[segs[i].0 as usize]).norm()))
        .collect();
    // how much border two such triangles share
    let mut touching: BTreeMap<(u32, u32), f64> = BTreeMap::new();
    for &(i, j, len) in &near {
        for x in i..j {
            for y in x + 1..j {
                let (s, t) = (segs[x].2.min(segs[y].2), segs[x].2.max(segs[y].2));
                if s != t && thin[s as usize] && thin[t as usize] {
                    *touching.entry((s, t)).or_default() += len;
                }
            }
        }
    }
    // the share of the shorter one's long side that puts two in one group
    let mut stages = [0.0, 0.5, f64::INFINITY].into_iter();
    let mut share = stages.next().unwrap_or(f64::INFINITY);
    for _ in 0..MAX_THREAD_PASSES {
        let mut run = Dsu((0..face.len() as u32).collect());
        for (&(s, t), &len) in &touching {
            let same = face[s as usize] == face[t as usize];
            if same && len >= share * long(s as usize).min(long(t as usize)) {
                run.union(s, t);
            }
        }
        // the border every run shares with each face around it
        let mut border: BTreeMap<u32, BTreeMap<u32, f64>> = BTreeMap::new();
        for &(i, j, len) in &near {
            for x in i..j {
                let s = segs[x].2;
                if !thin[s as usize] {
                    continue;
                }
                let r = run.find(s);
                let mut seen: Vec<u32> = Vec::new();
                for y in i..j {
                    let t = segs[y].2;
                    let f = face[t as usize];
                    if t != s && run.find(t) != r && !seen.contains(&f) {
                        seen.push(f);
                        *border.entry(r).or_default().entry(f).or_default() += len;
                    }
                }
            }
        }
        // Neighbours do not move in one pass: each would count on the other.
        let mut to: BTreeMap<u32, u32> = BTreeMap::new();
        for (&r, sides) in &border {
            let own = face[r as usize];
            let here = sides.get(&own).copied().unwrap_or(0.0);
            let (mut best, mut most) = (own, here + weld);
            for (&f, &len) in sides {
                if len > most {
                    (best, most) = (f, len);
                }
            }
            if best != own {
                to.insert(r, best);
            }
        }
        let mut still: std::collections::BTreeSet<u32> = Default::default();
        for &(i, j, _) in &near {
            let mut first = None;
            for x in i..j {
                let r = run.find(segs[x].2);
                if to.contains_key(&r) && !still.contains(&r) {
                    match first {
                        None => first = Some(r),
                        Some(f) if f != r => {
                            still.insert(r);
                        }
                        _ => {}
                    }
                }
            }
        }
        to.retain(|r, _| !still.contains(r));
        if to.is_empty() {
            match stages.next() {
                Some(next) => share = next,
                None => break,
            }
            continue;
        }
        for t in 0..face.len() as u32 {
            if thin[t as usize] {
                if let Some(&f) = to.get(&run.find(t)) {
                    face[t as usize] = f;
                }
            }
        }
    }
    // a face of nothing but threads can be gone
    let mut number = vec![NO_FACE; face_count as usize];
    let mut count = 0;
    for f in face.iter_mut() {
        let n = &mut number[*f as usize];
        if *n == NO_FACE {
            *n = count;
            count += 1;
        }
        *f = *n;
    }
    (face, count)
}

/// The triangles of faces too small to be any: crumbs a boolean leaves where
/// two curved surfaces cross, too short for their direction to tell which of
/// the two they are on. Only next to a curved surface; between flat faces a
/// tiny face is a small feature.
fn specks(
    m: &crate::mesh::TriMesh,
    tri_face: &[u32],
    face_count: u32,
    hint_of: &[i32],
    adjacent: &[(usize, usize, usize)],
    diag: f64,
) -> Vec<usize> {
    let n = face_count as usize;
    let mut area = vec![0.0; n];
    let mut known = vec![false; n];
    let mut by_curve = vec![false; n];
    let mut lo = vec![[f64::INFINITY; 3]; n];
    let mut hi = vec![[f64::NEG_INFINITY; 3]; n];
    for (t, &f) in tri_face.iter().enumerate() {
        let f = f as usize;
        let [a, b, c] = m.tris[t].map(|v| m.verts[v]);
        area[f] += (b - a).cross(c - a).norm() * 0.5;
        known[f] |= hint_of[t] >= 0;
        for p in [a, b, c] {
            for (k, x) in [p.x, p.y, p.z].into_iter().enumerate() {
                lo[f][k] = lo[f][k].min(x);
                hi[f][k] = hi[f][k].max(x);
            }
        }
    }
    for &(s, t, _) in adjacent {
        by_curve[tri_face[s] as usize] |= hint_of[t] >= 0;
        by_curve[tri_face[t] as usize] |= hint_of[s] >= 0;
    }
    let speck: Vec<bool> = (0..n)
        .map(|f| {
            let long = (0..3)
                .map(|k| (hi[f][k] - lo[f][k]).powi(2))
                .sum::<f64>()
                .sqrt();
            !known[f]
                && by_curve[f]
                && area[f] < (SPECK_SIZE * diag).powi(2)
                && area[f] < SPECK_WIDTH * diag * long
        })
        .collect();
    if speck.iter().all(|&s| s) {
        return Vec::new();
    }
    (0..tri_face.len())
        .filter(|&t| speck[tri_face[t] as usize])
        .collect()
}

/// Pairs of triangles that touch across slivers (triangles without a normal).
/// A sliver has no width, and neither has a run of them side by side: two
/// triangles on its border lie against each other where their sides overlap.
fn across_slivers(
    normals: &[Option<Pnt>],
    adjacent: &[(usize, usize, usize)],
    segs: &[(u32, u32, u32)],
    cpos: &[Pnt],
    weld: f64,
) -> Vec<(usize, usize)> {
    let mut runs = Dsu((0..normals.len() as u32).collect());
    for &(s, t, _) in adjacent {
        if normals[s].is_none() && normals[t].is_none() {
            runs.union(s as u32, t as u32);
        }
    }
    let mut border: BTreeMap<u32, Vec<(Pnt, Pnt, usize)>> = BTreeMap::new();
    for &(s, t, x) in adjacent {
        let (sliver, solid) = match (&normals[s], &normals[t]) {
            (None, Some(_)) => (s, t),
            (Some(_), None) => (t, s),
            _ => continue,
        };
        let (a, b) = (cpos[segs[x].0 as usize], cpos[segs[x].1 as usize]);
        border
            .entry(runs.find(sliver as u32))
            .or_default()
            .push((a, b, solid));
    }
    let mut out = Vec::new();
    for sides in border.values_mut() {
        // sweep along the direction the run is longest in
        let span = |f: fn(&Pnt) -> f64| {
            let all = || sides.iter().flat_map(|s| [f(&s.0), f(&s.1)]);
            all().fold(f64::NEG_INFINITY, f64::max) - all().fold(f64::INFINITY, f64::min)
        };
        let axes: [fn(&Pnt) -> f64; 3] = [|p| p.x, |p| p.y, |p| p.z];
        let along = axes
            .into_iter()
            .max_by(|f, g| span(*f).total_cmp(&span(*g)))
            .unwrap_or(axes[0]);
        for s in sides.iter_mut() {
            if along(&s.0) > along(&s.1) {
                *s = (s.1, s.0, s.2);
            }
        }
        sides.sort_by(|s, t| along(&s.0).total_cmp(&along(&t.0)).then(s.2.cmp(&t.2)));
        for (i, s) in sides.iter().enumerate() {
            let end = along(&s.1);
            for t in sides[i + 1..].iter().take_while(|t| along(&t.0) <= end) {
                if s.2 != t.2 && overlap((s.0, s.1), (t.0, t.1), 4.0 * weld) {
                    out.push((s.2.min(t.2), s.2.max(t.2)));
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Whether two segments run along one line and share a stretch of it.
fn overlap(s: (Pnt, Pnt), t: (Pnt, Pnt), tol: f64) -> bool {
    // measured on the longer one
    let ((a, b), (c, d)) = if (s.1 - s.0).norm() >= (t.1 - t.0).norm() {
        (s, t)
    } else {
        (t, s)
    };
    let len = (b - a).norm();
    if len <= tol {
        return false;
    }
    let dir = (b - a) * (1.0 / len);
    let at = |p: Pnt| (p - a).dot(dir);
    let off = |p: Pnt| (p - a - dir * at(p)).norm();
    let shared = at(c).max(at(d)).min(len) - at(c).min(at(d)).max(0.0);
    off(c) <= tol && off(d) <= tol && shared > tol.min(0.5 * (d - c).norm())
}

/// For each open side (`sides[open[k]]`), the canonical vertices lying on it,
/// ordered from its `lo` end: the far side of a T-junction.
fn split_open_sides(
    sides: &[(u32, u32, u32)],
    open: &[usize],
    cpos: &[Pnt],
    diag: f64,
) -> Vec<Vec<u32>> {
    let tol = (diag * 1e-7).max(1e-9);
    // grid over the endpoints of open sides (T-junction vertices are those)
    let total: f64 = open
        .iter()
        .map(|&i| (cpos[sides[i].0 as usize] - cpos[sides[i].1 as usize]).norm())
        .sum();
    let cell = (total / open.len() as f64).max(tol * 100.0);
    let key = |p: Pnt| {
        (
            (p.x / cell).floor() as i64,
            (p.y / cell).floor() as i64,
            (p.z / cell).floor() as i64,
        )
    };
    let mut grid: HashMap<(i64, i64, i64), Vec<u32>> = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for &i in open {
        for v in [sides[i].0, sides[i].1] {
            if seen.insert(v) {
                grid.entry(key(cpos[v as usize])).or_default().push(v);
            }
        }
    }
    let mut out = Vec::with_capacity(open.len());
    let mut cells = std::collections::HashSet::new();
    for &i in open {
        let (a, b) = (sides[i].0, sides[i].1);
        let (pa, pb) = (cpos[a as usize], cpos[b as usize]);
        let ab = pb - pa;
        let len2 = ab.dot(ab);
        let mut on: Vec<(f64, u32)> = Vec::new();
        if len2 > tol * tol {
            // cells the segment passes through (sampled at half a cell) and
            // their neighbours
            cells.clear();
            let steps = ((len2.sqrt() / (0.5 * cell)).ceil() as usize).max(1);
            for s in 0..=steps {
                let (cx, cy, cz) = key(pa + ab * (s as f64 / steps as f64));
                for dx in -1..=1 {
                    for dy in -1..=1 {
                        for dz in -1..=1 {
                            cells.insert((cx + dx, cy + dy, cz + dz));
                        }
                    }
                }
            }
            for c in &cells {
                let Some(cands) = grid.get(c) else { continue };
                for &w in cands {
                    if w == a || w == b {
                        continue;
                    }
                    let pw = cpos[w as usize];
                    let t = (pw - pa).dot(ab) / len2;
                    if t <= 0.0 || t >= 1.0 {
                        continue;
                    }
                    if (pw - (pa + ab * t)).norm() <= tol {
                        on.push((t, w));
                    }
                }
            }
        }
        on.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap().then(x.1.cmp(&y.1)));
        on.dedup_by_key(|x| x.1);
        out.push(on.into_iter().map(|x| x.1).collect());
    }
    out
}

/// Chains undirected segments into polylines: open chains run node to node
/// (a node is a vertex used by other than two segments, or a sharp corner);
/// what is left are closed loops (first point repeated last).
fn chain_segments(list: &[(u32, u32)], cpos: &[Pnt], cos_corner: f64) -> Vec<Vec<u32>> {
    let mut list: Vec<(u32, u32)> = list.to_vec();
    list.sort_unstable();
    list.dedup();
    let mut inc: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (k, &(a, b)) in list.iter().enumerate() {
        inc.entry(a).or_default().push(k);
        inc.entry(b).or_default().push(k);
    }
    let other = |k: usize, v: u32| if list[k].0 == v { list[k].1 } else { list[k].0 };
    let is_node = |v: u32| -> bool {
        let e = &inc[&v];
        if e.len() != 2 {
            return true;
        }
        let p = cpos[v as usize];
        let d0 = p - cpos[other(e[0], v) as usize];
        let d1 = cpos[other(e[1], v) as usize] - p;
        let (l0, l1) = (d0.norm(), d1.norm());
        l0 > 0.0 && l1 > 0.0 && d0.dot(d1) / (l0 * l1) < cos_corner
    };
    let nodes: Vec<u32> = inc.keys().copied().filter(|&v| is_node(v)).collect();
    let node_set: std::collections::HashSet<u32> = nodes.iter().copied().collect();
    let mut used = vec![false; list.len()];
    let mut chains = Vec::new();
    let walk = |start: u32, first: usize, used: &mut Vec<bool>| -> Vec<u32> {
        let mut chain = vec![start];
        let (mut cur, mut k) = (start, first);
        loop {
            used[k] = true;
            cur = other(k, cur);
            chain.push(cur);
            if node_set.contains(&cur) || cur == start {
                break;
            }
            match inc[&cur].iter().find(|&&e| !used[e]) {
                Some(&e) => k = e,
                None => break,
            }
        }
        chain
    };
    for &v in &nodes {
        for &k in &inc[&v] {
            if !used[k] {
                chains.push(walk(v, k, &mut used));
            }
        }
    }
    for k in 0..list.len() {
        if !used[k] {
            chains.push(walk(list[k].0, k, &mut used));
        }
    }
    chains
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brep_prim_api::{make_box, make_cylinder, MeshParams};

    #[test]
    fn box_has_six_faces_and_twelve_edges() {
        let s = make_box(Pnt::new(0.0, 0.0, 0.0), 10.0, 20.0, 30.0);
        let topo = face_topology(&s);
        assert_eq!(topo.face_count, 6);
        assert_eq!(topo.edges.len(), 12);
        assert_eq!(topo.tri_face.len(), s.mesh().tris.len());
        for e in &topo.edges {
            assert_eq!(e.points.len(), 2, "box edges are single segments");
            assert!(e.faces[1] != NO_FACE);
        }
    }

    #[test]
    fn plate_with_hole_keeps_the_bore_as_one_face() {
        let plate = make_box(Pnt::new(-20.0, -20.0, 0.0), 40.0, 40.0, 10.0);
        let mp = MeshParams::default();
        let tool = make_cylinder(5.0, 30.0, mp)
            .transformed(&crate::gp::Trsf::translation(Pnt::new(0.0, 0.0, -10.0)));
        let s = crate::brep_algo_api::cut(&plate, &tool);
        let topo = face_topology(&s);
        // 6 box faces + the bore
        assert_eq!(topo.face_count, 7, "faces");
        // 12 box edges + the two rims (closed circles)
        assert_eq!(topo.edges.len(), 14, "edges");
        let closed = topo
            .edges
            .iter()
            .filter(|e| {
                e.points.len() > 4 && e.points[0].distance(*e.points.last().unwrap()) < 1e-9
            })
            .count();
        assert_eq!(closed, 2);
    }

    /// Two rectangles that share an edge, with a triangle of no height in it.
    fn sheet_with_sliver(right: Pnt) -> Solid {
        let p = Pnt::new;
        let up = p(0.0, 10.0, 0.0);
        let (a, mid, b) = (p(0.0, 0.0, 0.0), p(0.0, 5.0, 0.0), up);
        let (l0, l1) = (p(-10.0, 0.0, 0.0), p(-10.0, 10.0, 0.0));
        let mut m = crate::mesh::TriMesh::new();
        for t in [
            [l0, a, mid],
            [l0, mid, l1],
            [l1, mid, b],
            [a, b, mid],
            [a, right, right + up],
            [a, right + up, b],
        ] {
            m.push_triangle(t[0], t[1], t[2]);
        }
        Solid::from_mesh(m)
    }

    #[test]
    fn a_sliver_joins_one_plane_and_keeps_two_apart() {
        let faces = |right| face_topology(&sheet_with_sliver(right)).face_count;
        assert_eq!(faces(Pnt::new(10.0, 0.0, 0.0)), 1);
        assert_eq!(faces(Pnt::new(0.0, 0.0, -10.0)), 2);
    }

    #[test]
    fn a_flat_strip_past_a_sliver_stays_on_its_curved_face() {
        // a bent sheet recorded as one face: a sliver cuts off its last strip
        let mut s = sheet_with_sliver(Pnt::new(10.0, 0.0, -1.0));
        let m = s.mesh();
        let tris = m.tris.iter().map(|t| (t.map(|v| m.verts[v]), 0)).collect();
        s.add_patch(crate::smooth_patch::SmoothPatch::new(tris));
        assert_eq!(face_topology(&s).face_count, 1);
    }

    #[test]
    fn a_run_of_slivers_does_not_hide_the_face_behind_it() {
        // two slivers side by side between the halves of one plane, the first
        // of them also on the edge of a wall
        let p = Pnt::new;
        let (a, b) = (p(0.0, 0.0, 0.0), p(0.0, 9.0, 0.0));
        let (c, d) = (p(0.0, 3.0, 0.0), p(0.0, 6.0, 0.0));
        let mut m = crate::mesh::TriMesh::new();
        for t in [
            [a, c, p(0.0, 0.0, -9.0)],
            [a, d, c],
            [a, b, d],
            [c, d, p(-9.0, 3.0, 0.0)],
            [d, b, p(-9.0, 3.0, 0.0)],
            [b, a, p(9.0, 3.0, 0.0)],
        ] {
            m.push_triangle(t[0], t[1], t[2]);
        }
        assert_eq!(face_topology(&Solid::from_mesh(m)).face_count, 2);
    }

    #[test]
    fn a_pin_through_a_drum_keeps_its_own_face() {
        let mp = MeshParams::default();
        let shift = |x, z| crate::gp::Trsf::translation(Pnt::new(x, 0.0, z));
        // the pin's axis is just inside the drum's wall
        let drum = make_cylinder(73.0, 14.0, mp);
        let pin = make_cylinder(4.0, 30.0, mp).transformed(&shift(76.0, -20.0));
        let s = crate::brep_algo_api::fuse(&drum, &pin);
        // two ends and a wall each
        assert_eq!(face_topology(&s).face_count, 6);
    }

    #[test]
    fn sides_that_overlap_along_a_line_touch() {
        let p = |x, y| Pnt::new(x, y, 0.0);
        let s = (p(0.0, 0.0), p(10.0, 0.0));
        assert!(overlap(s, (p(9.0, 0.0), p(14.0, 0.0)), 1e-3));
        assert!(!overlap(s, (p(10.0, 0.0), p(14.0, 0.0)), 1e-3));
        assert!(!overlap(s, (p(2.0, 1.0), p(8.0, 1.0)), 1e-3));
        assert!(!overlap(s, (p(5.0, 0.0), p(5.0, 3.0)), 1e-3));
    }

    /// A quarter pipe with a small triangle raised off it where `size` says.
    fn pipe_with_crumb(size: f64) -> Solid {
        let at = |a: f64, z: f64| Pnt::new(10.0 * a.cos(), 10.0 * a.sin(), z);
        let step = std::f64::consts::PI / 32.0;
        let mut m = crate::mesh::TriMesh::new();
        for k in 0..16 {
            let (a, b) = (step * k as f64, step * (k + 1) as f64);
            m.push_triangle(at(a, 0.0), at(b, 0.0), at(b, 30.0));
            m.push_triangle(at(a, 0.0), at(b, 30.0), at(a, 30.0));
        }
        let (a, b) = (at(0.0, 30.0), at(step, 30.0));
        let along = (b - a) * (size / (b - a).norm());
        // standing on the rim, facing up
        m.push_triangle(
            a,
            a + along,
            a + along * 0.5 - Pnt::new(0.1 * size, 0.0, 0.0),
        );
        let mut s = Solid::from_mesh(m);
        s.add_hint(crate::geom::Surface::Cylinder {
            placement: crate::gp::Ax3::from_origin_normal(
                Pnt::new(0.0, 0.0, 0.0),
                Pnt::new(0.0, 0.0, 1.0),
                Pnt::new(1.0, 0.0, 0.0),
            ),
            radius: 10.0,
        });
        s
    }

    #[test]
    fn a_speck_beside_a_curved_face_is_not_a_face() {
        assert_eq!(face_topology(&pipe_with_crumb(0.02)).face_count, 1);
        assert_eq!(face_topology(&pipe_with_crumb(0.9)).face_count, 2);
    }

    #[test]
    fn corners_in_line_do_not_add_faces() {
        use crate::brep_builder_api::{make_face, make_polygon};
        // a plate whose sides are drawn in many short pieces
        let mut pts = Vec::new();
        for (x, y, dx, dy) in [
            (0., 0., 1., 0.),
            (30., 0., 0., 1.),
            (30., 30., -1., 0.),
            (0., 30., 0., -1.),
        ] {
            for k in 0..10 {
                let d = 0.3 * (k * k) as f64;
                pts.push(Pnt::new(x + dx * d, y + dy * d, 0.0));
            }
        }
        let s = crate::brep_prim_api::make_prism(
            &make_face(make_polygon(&pts)),
            Pnt::new(0.0, 0.0, 4.0),
        );
        assert_eq!(face_topology(&s).face_count, 6);
    }

    #[test]
    fn a_revolved_curve_is_the_one_face_its_builder_recorded() {
        use crate::brep_builder_api::make_polygon;
        use crate::gp::Ax1;
        // a wavy wall sampled very unevenly, between two flat ends
        let mut pts = vec![Pnt::new(0.0, 0.0, 0.0)];
        for k in 0..=14 {
            let z = 40.0 * (k as f64 / 14.0).powi(2);
            pts.push(Pnt::new(12.0 + 4.0 * (z * 0.2).sin(), 0.0, z));
        }
        pts.push(Pnt::new(0.0, 0.0, 40.0));
        let faces: Vec<Option<u32>> = (0..pts.len())
            .map(|i| (1..=14).contains(&i).then_some(0))
            .collect();
        let s = crate::brep_prim_api::make_revol_faces(
            &make_polygon(&pts),
            Ax1::new(Pnt::new(0.0, 0.0, 0.0), Pnt::new(0.0, 0.0, 1.0)),
            2.0 * std::f64::consts::PI,
            MeshParams::default(),
            &faces,
        );
        assert_eq!(face_topology(&s).face_count, 3);
    }
}
