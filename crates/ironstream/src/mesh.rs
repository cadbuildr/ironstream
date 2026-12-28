//! Triangle mesh — the tessellated boundary representation IronStream produces
//! and on which volumes, bounding boxes and boolean operations are computed.
//!
//! This is the concrete carrier behind `TopoDS_Solid` (see `topods.rs`). The
//! kernel keeps analytic surface metadata on faces where it can, but every
//! solid can always be reduced to this watertight triangle soup for meshing,
//! STL export and CSG.

use crate::gp::{Pnt, Trsf};

/// An axis-aligned bounding box.
#[derive(Clone, Copy, Debug)]
// occt: Bnd_Box
pub struct BBox {
    pub min: [f64; 3],
    pub max: [f64; 3],
}

impl BBox {
    pub fn empty() -> Self {
        Self {
            min: [f64::INFINITY; 3],
            max: [f64::NEG_INFINITY; 3],
        }
    }

    pub fn add(&mut self, p: Pnt) {
        let a = p.as_array();
        for i in 0..3 {
            if a[i] < self.min[i] {
                self.min[i] = a[i];
            }
            if a[i] > self.max[i] {
                self.max[i] = a[i];
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.min[0] > self.max[0]
    }

    pub fn volume(&self) -> f64 {
        if self.is_empty() {
            return 0.0;
        }
        let dx = (self.max[0] - self.min[0]).max(0.0);
        let dy = (self.max[1] - self.min[1]).max(0.0);
        let dz = (self.max[2] - self.min[2]).max(0.0);
        dx * dy * dz
    }

    /// Intersection-over-union of two AABBs (a bounding-box overlap metric).
    pub fn iou(&self, other: &BBox) -> f64 {
        if self.is_empty() || other.is_empty() {
            return 0.0;
        }
        let mut imin = [0.0; 3];
        let mut imax = [0.0; 3];
        for i in 0..3 {
            imin[i] = self.min[i].max(other.min[i]);
            imax[i] = self.max[i].min(other.max[i]);
        }
        let mut inter = 1.0;
        for i in 0..3 {
            inter *= (imax[i] - imin[i]).max(0.0);
        }
        let union = self.volume() + other.volume() - inter;
        if union > 0.0 {
            inter / union
        } else {
            0.0
        }
    }
}

/// A watertight (by construction) triangle mesh.
#[derive(Clone, Debug, Default)]
// occt: Poly_Triangulation
pub struct TriMesh {
    pub verts: Vec<Pnt>,
    pub tris: Vec<[usize; 3]>,
}

/// The distinct points of `verts` on a grid of `tol`, and for each vertex the
/// one it stands for (see [`TriMesh::welded`]). Vertices of one cell are one
/// point, and two cells are joined where a vertex of each lies on the boundary
/// between them, so the answer does not depend on the order of the vertices.
pub(crate) fn weld_map(verts: &[Pnt], tol: f64) -> (Vec<Pnt>, Vec<usize>) {
    use crate::fasthash::{fast_map, FastMap};
    /// How close to a cell boundary counts as on it, as a share of a cell:
    /// well above rounding noise, small enough that few vertices do.
    const NEAR: f64 = 0.02;
    fn root(up: &mut [usize], mut i: usize) -> usize {
        while up[i] != i {
            up[i] = up[up[i]];
            i = up[i];
        }
        i
    }
    let inv = if tol > 0.0 { 1.0 / tol } else { 1.0e9 };
    // cell along one axis, and the boundary the point is on, if any
    let cell = |x: f64| -> (i64, Option<i64>) {
        let r = (x * inv).round();
        let off = x * inv - r;
        let edge = if off > 0.5 - NEAR {
            Some(r as i64)
        } else if off < NEAR - 0.5 {
            Some(r as i64 - 1)
        } else {
            None
        };
        (r as i64, edge)
    };
    let mut cells: FastMap<(i64, i64, i64), usize> = fast_map(verts.len() / 2);
    let mut borders: FastMap<(i64, i64, i64), usize> = fast_map(0);
    let mut first: Vec<Pnt> = Vec::new();
    let mut up: Vec<usize> = Vec::new();
    let mut remap = Vec::with_capacity(verts.len());
    for v in verts {
        let ((x, ex), (y, ey), (z, ez)) = (cell(v.x), cell(v.y), cell(v.z));
        let id = *cells.entry((x, y, z)).or_insert_with(|| {
            first.push(*v);
            up.push(up.len());
            up.len() - 1
        });
        if ex.is_some() || ey.is_some() || ez.is_some() {
            // odd numbers are boundaries, even ones cells
            let k = |c: i64, e: Option<i64>| e.map_or(2 * c, |e| 2 * e + 1);
            let other = *borders.entry((k(x, ex), k(y, ey), k(z, ez))).or_insert(id);
            let (a, b) = (root(&mut up, id), root(&mut up, other));
            up[a.max(b)] = a.min(b);
        }
        remap.push(id);
    }
    // number the joined cells in order of their first vertex
    let mut number = vec![usize::MAX; first.len()];
    let mut out: Vec<Pnt> = Vec::with_capacity(first.len());
    for i in 0..first.len() {
        let r = root(&mut up, i);
        if r == i {
            number[i] = out.len();
            out.push(first[i]);
        } else {
            number[i] = number[r];
        }
    }
    for id in &mut remap {
        *id = number[*id];
    }
    (out, remap)
}

/// Points [`TriMesh::conformed`] always inserts, however few triangles there are.
const MOST_POINTS: usize = 1_000_000;

impl TriMesh {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.tris.is_empty()
    }

    pub fn triangle_count(&self) -> usize {
        self.tris.len()
    }

    /// Push three world-space corners as a triangle, appending vertices.
    pub fn push_triangle(&mut self, a: Pnt, b: Pnt, c: Pnt) {
        let i = self.verts.len();
        self.verts.push(a);
        self.verts.push(b);
        self.verts.push(c);
        self.tris.push([i, i + 1, i + 2]);
    }

    /// Push a convex polygon (CCW) as a triangle fan.
    pub fn push_polygon(&mut self, poly: &[Pnt]) {
        if poly.len() < 3 {
            return;
        }
        for k in 1..poly.len() - 1 {
            self.push_triangle(poly[0], poly[k], poly[k + 1]);
        }
    }

    /// Append another mesh's geometry into this one.
    pub fn extend(&mut self, other: &TriMesh) {
        let base = self.verts.len();
        self.verts.extend_from_slice(&other.verts);
        for t in &other.tris {
            self.tris.push([t[0] + base, t[1] + base, t[2] + base]);
        }
    }

    pub fn bbox(&self) -> BBox {
        let mut b = BBox::empty();
        for v in &self.verts {
            b.add(*v);
        }
        b
    }

    /// Signed volume via the divergence theorem (sum of tetra signed volumes
    /// to the origin). For a closed, outward-oriented mesh the magnitude is the
    /// enclosed volume; the sign is positive when normals point outward.
    pub fn signed_volume(&self) -> f64 {
        let mut v = 0.0;
        for t in &self.tris {
            let a = self.verts[t[0]];
            let b = self.verts[t[1]];
            let c = self.verts[t[2]];
            v += a.dot(b.cross(c));
        }
        v / 6.0
    }

    pub fn volume(&self) -> f64 {
        self.signed_volume().abs()
    }

    pub fn surface_area(&self) -> f64 {
        let mut s = 0.0;
        for t in &self.tris {
            let a = self.verts[t[0]];
            let b = self.verts[t[1]];
            let c = self.verts[t[2]];
            s += (b - a).cross(c - a).norm() * 0.5;
        }
        s
    }

    /// Apply an affine transform in place. If the transform is
    /// orientation-reversing (negative determinant, e.g. a mirror) we flip
    /// triangle winding so normals stay outward and volume stays positive.
    pub fn transform(&mut self, t: &Trsf) {
        for v in &mut self.verts {
            *v = t.apply_point(*v);
        }
        if t.linear_det() < 0.0 {
            for tri in &mut self.tris {
                tri.swap(1, 2);
            }
        }
    }

    pub fn transformed(&self, t: &Trsf) -> TriMesh {
        let mut m = self.clone();
        m.transform(t);
        m
    }

    /// Flip every triangle's orientation (used by CSG inversion).
    pub fn flip(&mut self) {
        for tri in &mut self.tris {
            tri.swap(1, 2);
        }
    }

    /// For each vertex, a number shared by the vertices at the same point.
    pub fn corner_ids(&self, tol: f64) -> Vec<usize> {
        weld_map(&self.verts, tol).1
    }

    /// Weld coincident vertices on a grid of `tol` and drop degenerate / exactly
    /// duplicated triangles. Keeps STL output compact and the volume integral
    /// numerically clean without changing geometry.
    ///
    /// Two copies of a point that differ by rounding noise can fall on either
    /// side of a cell boundary; they still end up on the same vertex, wherever
    /// the solid is placed.
    pub fn welded(&self, tol: f64) -> TriMesh {
        let (verts, remap) = weld_map(&self.verts, tol);
        let mut out = TriMesh { verts, tris: Vec::with_capacity(self.tris.len()) };
        for t in &self.tris {
            let (a, b, c) = (remap[t[0]], remap[t[1]], remap[t[2]]);
            if a == b || b == c || a == c {
                continue; // degenerate
            }
            out.tris.push([a, b, c]);
        }
        out
    }

    /// Drop needle triangles: those whose height over their longest edge is
    /// below `tol` (collinear corners, including folded pairs the clipper
    /// emits along a rim). Their neighbours are re-joined by `conformed`.
    pub fn without_needles(&self, tol: f64) -> TriMesh {
        let tris = self
            .tris
            .iter()
            .filter(|t| {
                let (a, b, c) = (self.verts[t[0]], self.verts[t[1]], self.verts[t[2]]);
                let area2 = (b - a).cross(c - a).norm();
                let longest = (b - a).norm().max((c - b).norm()).max((a - c).norm());
                longest > 0.0 && area2 / longest > tol
            })
            .copied()
            .collect();
        TriMesh {
            verts: self.verts.clone(),
            tris,
        }
    }

    /// Close the thin slits left in the surface: loops of directed edges that
    /// no neighbour runs back along. Such edges always form closed loops, so
    /// filling each loop matches every one of them. Only loops narrower than
    /// `max_width` (area over length) are filled; a wide hole is a fault that
    /// should stay visible.
    pub fn without_slits(&self, max_width: f64) -> TriMesh {
        use crate::edge_table::{ends, EdgeTable};
        use std::collections::BTreeMap;
        // for each vertex, the ends of the edges missing from it: a missing
        // edge runs against the half-edge that has no partner
        let mut missing: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for hs in EdgeTable::new(&self.tris, self.verts.len()).iter() {
            let (lo, hi) = {
                let (a, b) = ends(&self.tris, hs[0]);
                (a.min(b), a.max(b))
            };
            let rising = hs.iter().filter(|&&h| ends(&self.tris, h).0 == lo).count();
            let falling = hs.len() - rising;
            for _ in falling..rising {
                missing.entry(hi).or_default().push(lo);
            }
            for _ in rising..falling {
                missing.entry(lo).or_default().push(hi);
            }
        }
        let mut out = self.clone();
        let mut path: Vec<usize> = Vec::new();
        while let Some(&start) = missing.keys().next() {
            path.clear();
            path.push(start);
            // walk on; whenever the walk meets itself, that loop is complete
            while let Some(&at) = path.last() {
                let Some(ends) = missing.get_mut(&at) else {
                    break;
                };
                let next = ends.pop();
                if ends.is_empty() {
                    missing.remove(&at);
                }
                let Some(next) = next else { break };
                match path.iter().position(|&v| v == next) {
                    Some(i) => {
                        let ring = path.split_off(i);
                        path.push(next);
                        out.tris.extend(self.slit_fill(ring, max_width));
                    }
                    None => path.push(next),
                }
            }
        }
        out
    }

    /// Triangles that fill `ring`, cutting off the smallest corner each time;
    /// none when the ring is wider than `max_width`.
    fn slit_fill(&self, mut ring: Vec<usize>, max_width: f64) -> Vec<[usize; 3]> {
        const MAX_RING: usize = 512;
        if ring.len() < 3 || ring.len() > MAX_RING {
            return Vec::new();
        }
        let length: f64 = (0..ring.len())
            .map(|i| (self.verts[ring[(i + 1) % ring.len()]] - self.verts[ring[i]]).norm())
            .sum();
        let mut fill = Vec::with_capacity(ring.len() - 2);
        let mut area = 0.0;
        while ring.len() >= 3 {
            let n = ring.len();
            let corner = |i: usize| [ring[(i + n - 1) % n], ring[i], ring[(i + 1) % n]];
            let size = |t: [usize; 3]| {
                let [a, b, c] = t.map(|v| self.verts[v]);
                (b - a).cross(c - a).norm() / 2.0
            };
            let i = (0..n)
                .min_by(|&i, &j| size(corner(i)).total_cmp(&size(corner(j))))
                .unwrap_or(0);
            area += size(corner(i));
            fill.push(corner(i));
            ring.remove(i);
        }
        if area > max_width * length {
            return Vec::new();
        }
        fill
    }

    /// Drop pairs of triangles on the same three corners that face opposite
    /// ways: a fold of no thickness, whose edges carry four triangles.
    pub fn without_folds(&self) -> TriMesh {
        use crate::fasthash::{fast_map, FastMap};
        // corners in rising order, and whether they run that way
        let key = |t: &[usize; 3]| {
            let mut s = *t;
            s.sort_unstable();
            let k = t.iter().position(|&v| v == s[0]).unwrap_or(0);
            (s, t[(k + 1) % 3] == s[1])
        };
        let mut waiting: FastMap<([usize; 3], bool), Vec<usize>> = fast_map(self.tris.len());
        let mut keep = vec![true; self.tris.len()];
        for (i, t) in self.tris.iter().enumerate() {
            let (corners, rising) = key(t);
            match waiting.get_mut(&(corners, !rising)).and_then(Vec::pop) {
                Some(o) => (keep[i], keep[o]) = (false, false),
                None => waiting.entry((corners, rising)).or_default().push(i),
            }
        }
        let tris = self.tris.iter().zip(&keep).filter(|(_, k)| **k);
        TriMesh {
            verts: self.verts.clone(),
            tris: tris.map(|(t, _)| *t).collect(),
        }
    }

    /// Split triangles at vertices that lie on their *open* edges (T-junctions
    /// left by polygon clipping), so every edge is shared by two triangles. A
    /// triangle with one split edge is fanned from the opposite corner; one
    /// with several from its centroid. Only open edges are searched, so a
    /// conforming mesh costs one edge count.
    pub fn conformed(&self, tol: f64) -> TriMesh {
        use crate::edge_table::{ends, EdgeTable};
        use crate::fasthash::{fast_map, FastMap};
        // half-edges alone on their edge, by (low, high) vertex
        let open: Vec<u32> = EdgeTable::new(&self.tris, self.verts.len())
            .iter()
            .filter(|hs| hs.len() == 1)
            .map(|hs| hs[0])
            .collect();
        let low_high = |h: u32| {
            let (a, b) = ends(&self.tris, h);
            (a.min(b), a.max(b))
        };
        if open.is_empty() {
            return self.clone();
        }
        // vertex grid sized to the open edges
        let avg = open
            .iter()
            .map(|&h| {
                let (a, b) = low_high(h);
                (self.verts[a] - self.verts[b]).norm()
            })
            .sum::<f64>()
            / open.len() as f64;
        let cell = avg.max(tol * 10.0).max(1e-9);
        let index = |x: f64| (x / cell).floor() as i64;
        // cell -> its first vertex; `after` chains the others, in index order
        const NONE: usize = usize::MAX;
        let mut grid: FastMap<(i64, i64, i64), usize> = fast_map(self.verts.len());
        let mut after = vec![NONE; self.verts.len()];
        for (i, &p) in self.verts.iter().enumerate().rev() {
            if let Some(next) = grid.insert((index(p.x), index(p.y), index(p.z)), i) {
                after[i] = next;
            }
        }
        // points to insert on each open edge, by its half-edge
        let mut mids: Vec<Vec<usize>> = Vec::new();
        let mut mids_of = vec![NONE; self.tris.len() * 3];
        for &h in &open {
            let (a, b) = low_high(h);
            let (pa, pb) = (self.verts[a], self.verts[b]);
            let ab = pb - pa;
            let len2 = ab.dot(ab);
            if len2 <= tol * tol {
                continue;
            }
            let mut on: Vec<(f64, usize)> = Vec::new();
            for_cells_along([pa.x, pa.y, pa.z], [pb.x, pb.y, pb.z], cell, tol, |c| {
                let mut w = grid.get(&c).copied().unwrap_or(NONE);
                while w != NONE {
                    if w != a && w != b {
                        let pw = self.verts[w];
                        let t = (pw - pa).dot(ab) / len2;
                        if t > 0.0 && t < 1.0 && (pw - (pa + ab * t)).norm() <= tol {
                            on.push((t, w));
                        }
                    }
                    w = after[w];
                }
            });
            if !on.is_empty() {
                on.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());
                on.dedup_by_key(|x| x.1);
                mids_of[h as usize] = mids.len();
                mids.push(on.into_iter().map(|x| x.1).collect());
            }
        }
        // Splinters piled up along one line each get every point of the others:
        // thousands turn into tens of millions, and the memory runs out. Such a
        // surface is past repair, so leave it open for the caller to see.
        let points: usize = mids.iter().map(Vec::len).sum();
        if mids.is_empty() || points > MOST_POINTS.max(20 * self.tris.len()) {
            return self.clone();
        }
        let mut out = TriMesh {
            verts: self.verts.clone(),
            tris: Vec::with_capacity(self.tris.len() + mids.len() * 2),
        };
        for (ti, t) in self.tris.iter().enumerate() {
            // inserted points along each directed edge
            let mut ring: Vec<usize> = Vec::with_capacity(6);
            let mut split_edges = 0;
            let mut split_k = 0;
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                ring.push(a);
                if let Some(ms) = mids.get(mids_of[3 * ti + k]) {
                    split_edges += 1;
                    split_k = k;
                    if a < b {
                        ring.extend(ms.iter().copied());
                    } else {
                        ring.extend(ms.iter().rev().copied());
                    }
                }
            }
            match split_edges {
                0 => out.tris.push(*t),
                1 => {
                    // fan from the corner opposite the split edge
                    let apex = t[(split_k + 2) % 3];
                    let start = ring.iter().position(|&v| v == apex).unwrap();
                    let n = ring.len();
                    for i in 1..n - 1 {
                        out.tris.push([
                            ring[start],
                            ring[(start + i) % n],
                            ring[(start + i + 1) % n],
                        ]);
                    }
                }
                _ => {
                    let c = (self.verts[t[0]] + self.verts[t[1]] + self.verts[t[2]]) * (1.0 / 3.0);
                    out.verts.push(c);
                    let ci = out.verts.len() - 1;
                    let n = ring.len();
                    for i in 0..n {
                        out.tris.push([ci, ring[i], ring[(i + 1) % n]]);
                    }
                }
            }
        }
        out
    }

    /// Edges the surface does not run across evenly: as many triangles must go
    /// one way along an edge as the other. Zero means closed. Unlike
    /// [`Self::open_edge_count`] it accepts two walls that touch along an edge.
    pub fn torn_edge_count(&self, tol: f64) -> usize {
        use crate::edge_table::{ends, EdgeTable};
        let w = self.welded(tol);
        EdgeTable::new(&w.tris, w.verts.len())
            .iter()
            .filter(|hs| {
                let lo = ends(&w.tris, hs[0]).0.min(ends(&w.tris, hs[0]).1);
                2 * hs.iter().filter(|&&h| ends(&w.tris, h).0 == lo).count() != hs.len()
            })
            .count()
    }

    /// Number of boundary edges (edges used by exactly one triangle). Zero for a
    /// closed manifold; a quick watertightness sanity signal.
    pub fn open_edge_count(&self, tol: f64) -> usize {
        let welded = self.welded(tol);
        crate::edge_table::EdgeTable::new(&welded.tris, welded.verts.len())
            .iter()
            .filter(|hs| hs.len() != 2)
            .count()
    }
}

/// Calls `f` for the grid cells that can hold a point within `tol` of the
/// segment `a`-`b`, in (x, y, z) order. Only cells near the segment: the box
/// around a long diagonal edge holds thousands of cells it never comes near.
fn for_cells_along(
    a: [f64; 3],
    b: [f64; 3],
    cell: f64,
    tol: f64,
    mut f: impl FnMut((i64, i64, i64)),
) {
    // twice the tolerance, plus what dividing by `cell` can round away
    let reach = |k: usize| 2.0 * tol + 1e-9 * (a[k].abs().max(b[k].abs()) + cell);
    // cells along axis `k` that the part `t0..=t1` of the segment comes near
    let cells = |k: usize, (t0, t1): (f64, f64)| {
        let (p, q) = (a[k] + (b[k] - a[k]) * t0, a[k] + (b[k] - a[k]) * t1);
        let r = reach(k);
        (
            ((p.min(q) - r) / cell).floor() as i64,
            ((p.max(q) + r) / cell).floor() as i64,
        )
    };
    // the part of `t0..=t1` that comes near cell `c` along axis `k`
    let part = |k: usize, c: i64, (t0, t1): (f64, f64)| {
        let d = b[k] - a[k];
        let r = reach(k);
        let (lo, hi) = (c as f64 * cell - r - a[k], (c + 1) as f64 * cell + r - a[k]);
        if d.abs() <= r {
            return (t0, t1); // runs along the slab
        }
        let (u, v) = (lo / d, hi / d);
        (t0.max(u.min(v)).min(t1), t1.min(u.max(v)).max(t0))
    };
    let (x0, x1) = cells(0, (0.0, 1.0));
    for cx in x0..=x1 {
        let tx = part(0, cx, (0.0, 1.0));
        let (y0, y1) = cells(1, tx);
        for cy in y0..=y1 {
            let (z0, z1) = cells(2, part(1, cy, tx));
            for cz in z0..=z1 {
                f((cx, cy, cz));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gp::Pnt;

    /// A unit cube built by hand should have volume 1 and area 6.
    fn unit_cube() -> TriMesh {
        let p = |x: f64, y: f64, z: f64| Pnt::new(x, y, z);
        let mut m = TriMesh::new();
        // 8 corners
        let v = [
            p(0.0, 0.0, 0.0),
            p(1.0, 0.0, 0.0),
            p(1.0, 1.0, 0.0),
            p(0.0, 1.0, 0.0),
            p(0.0, 0.0, 1.0),
            p(1.0, 0.0, 1.0),
            p(1.0, 1.0, 1.0),
            p(0.0, 1.0, 1.0),
        ];
        // outward-facing quads (CCW seen from outside) -> two tris each
        let quad = |m: &mut TriMesh, a: usize, b: usize, c: usize, d: usize| {
            m.push_triangle(v[a], v[b], v[c]);
            m.push_triangle(v[a], v[c], v[d]);
        };
        quad(&mut m, 0, 3, 2, 1); // bottom (z=0, normal -Z)
        quad(&mut m, 4, 5, 6, 7); // top (z=1, normal +Z)
        quad(&mut m, 0, 1, 5, 4); // y=0
        quad(&mut m, 1, 2, 6, 5); // x=1
        quad(&mut m, 2, 3, 7, 6); // y=1
        quad(&mut m, 3, 0, 4, 7); // x=0
        m
    }

    /// Slits along the top's diagonal and one edge close; a missing triangle
    /// is a hole and stays.
    #[test]
    fn slits_close_and_holes_stay() {
        let unmatched = |m: &TriMesh| {
            let mut net = std::collections::BTreeMap::new();
            for t in &m.tris {
                for k in 0..3 {
                    let (a, b) = (t[k], t[(k + 1) % 3]);
                    *net.entry((a.min(b), a.max(b))).or_insert(0) += if a < b { 1 } else { -1 };
                }
            }
            net.values().filter(|n| **n != 0).count()
        };
        let mut m = unit_cube().welded(1e-9);
        let at = |m: &TriMesh, x: f64, y: f64, z: f64| {
            let p = Pnt::new(x, y, z);
            m.verts.iter().position(|v| v.distance(p) < 1e-9).unwrap()
        };
        // the top half (0,0,1) (1,1,1) (0,1,1), split at a point just off the
        // diagonal and at one just off its edge x = 0
        let (a, b, c) = (at(&m, 0., 0., 1.), at(&m, 1., 1., 1.), at(&m, 0., 1., 1.));
        let half = |t: &[usize; 3]| t.contains(&a) && t.contains(&b) && t.contains(&c);
        m.tris.retain(|t| !half(t));
        let holed = m.clone();
        assert_eq!(unmatched(&holed), 3);
        assert_eq!(holed.without_slits(1e-3).tris.len(), holed.tris.len());
        let d = m.verts.len();
        m.verts.push(Pnt::new(0.5, 0.5002, 1.0));
        m.verts.push(Pnt::new(0.0002, 0.5, 1.0));
        m.tris.extend([[a, d, d + 1], [d, b, c], [d, c, d + 1]]);
        assert_eq!(unmatched(&m), 6);
        let closed = m.without_slits(1e-3);
        assert_eq!(unmatched(&closed), 0);
        assert!((closed.signed_volume() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn cells_along_a_segment_hold_every_point_near_it() {
        let mut seed = 11u64;
        let mut rnd = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as f64 / (1u64 << 31) as f64 - 0.5
        };
        for case in 0..2000 {
            // every third segment runs along an axis, on a cell wall
            let (cell, tol) = (0.7, 0.01);
            let mut a = [rnd() * 40.0, rnd() * 40.0, rnd() * 40.0];
            let mut b = [rnd() * 40.0, rnd() * 40.0, rnd() * 40.0];
            if case % 3 == 0 {
                a[case % 2] = 7.0 * cell;
                b[case % 2] = 7.0 * cell;
            }
            let mut cells = Vec::new();
            for_cells_along(a, b, cell, tol, |c| cells.push(c));
            assert!(cells.windows(2).all(|w| w[0] < w[1]), "in order, once each");
            for _ in 0..40 {
                let t = rnd() + 0.5;
                let p = |k: usize| a[k] + (b[k] - a[k]) * t + rnd_in(tol, k, t);
                let c = |k: usize| (p(k) / cell).floor() as i64;
                let at = (c(0), c(1), c(2));
                assert!(cells.binary_search(&at).is_ok(), "{at:?} for {a:?} {b:?}");
            }
        }
        fn rnd_in(tol: f64, k: usize, t: f64) -> f64 {
            // a push of at most tol / sqrt(3) per axis
            ((t * 1e6 + k as f64 * 2.1).sin()) * tol * 0.57
        }
    }

    #[test]
    fn cube_volume_and_area() {
        let m = unit_cube();
        assert!((m.volume() - 1.0).abs() < 1e-9, "vol={}", m.volume());
        assert!((m.surface_area() - 6.0).abs() < 1e-9);
        assert_eq!(m.open_edge_count(1e-6), 0, "cube must be watertight");
    }

    #[test]
    fn bbox_iou_identity() {
        let m = unit_cube();
        let b = m.bbox();
        assert!((b.iou(&b) - 1.0).abs() < 1e-12);
    }
}
