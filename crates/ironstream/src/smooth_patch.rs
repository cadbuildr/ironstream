//! Provenance of freeform faces: which triangles sample which smooth face.
//!
//! `Solid::hints` names the analytic surfaces (cylinder, cone, ...) a mesh
//! samples. A lofted or thickened sheet has no such formula, so its builder
//! records the triangles it made, each with the id of the face it belongs to.
//! Like a hint, a patch is matched by position: it survives rigid moves and
//! booleans (a fragment lies on the triangle it was cut from), and is advisory
//! only. [`crate::face_topology`] reads it.

use crate::geom::{transform_hints, Surface};
use crate::gp::{Pnt, Trsf};
use std::collections::HashMap;
use std::sync::Arc;

/// Triangles of one or more smooth faces, as their builder made them.
#[derive(Clone, Debug)]
pub struct SmoothPatch {
    tris: Arc<Vec<([Pnt; 3], u32)>>,
    /// Where the triangles are now (they are stored as first built).
    at: Trsf,
    /// The analytic surface a face is part of, where it has one (by face id):
    /// two features on one surface make one face.
    on: Vec<Option<Surface>>,
}

impl SmoothPatch {
    /// `tris`: each triangle with the id of its face (ids are local to the
    /// patch, `0..face_count`).
    pub fn new(tris: Vec<([Pnt; 3], u32)>) -> Self {
        SmoothPatch {
            tris: Arc::new(tris),
            at: Trsf::identity(),
            on: Vec::new(),
        }
    }

    /// Name the surface each face is part of.
    pub fn on_surfaces(mut self, on: Vec<Option<Surface>>) -> Self {
        self.on = on;
        self
    }

    /// The surface `face` is part of, if its builder named one.
    pub(crate) fn surface(&self, face: u32) -> Option<&Surface> {
        self.on.get(face as usize)?.as_ref()
    }

    pub fn transformed(&self, t: &Trsf) -> Self {
        SmoothPatch {
            tris: self.tris.clone(),
            at: self.at.then(t),
            on: self
                .on
                .iter()
                .map(|s| transform_hints(std::slice::from_ref(s.as_ref()?), t).pop())
                .collect(),
        }
    }

    /// Face id of every triangle, in the builder's order.
    pub fn face_ids(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.tris.iter().map(|t| t.1)
    }

    pub fn face_count(&self) -> u32 {
        self.face_ids().max().map_or(0, |m| m + 1)
    }

    /// Whether both are the same faces at the same place (a boolean merges
    /// the lists of both its operands).
    pub(crate) fn same(&self, o: &SmoothPatch) -> bool {
        Arc::ptr_eq(&self.tris, &o.tris) && self.at.m == o.at.m && self.at.t == o.at.t
    }

    pub(crate) fn index(&self) -> PatchIndex {
        PatchIndex::new(
            self.tris
                .iter()
                .map(|(t, f)| (t.map(|p| self.at.apply_point(p)), *f))
                .collect(),
        )
    }
}

/// Finds the patch triangle under a point.
pub(crate) struct PatchIndex {
    tris: Vec<([Pnt; 3], Pnt, u32)>,
    cell: f64,
    grid: HashMap<[i64; 3], Vec<u32>>,
    lo: [f64; 3],
    hi: [f64; 3],
}

/// Fragments and patch triangles closer to parallel than this are one facet.
const COS_SAME_FACET: f64 = 0.99999;

impl PatchIndex {
    fn new(src: Vec<([Pnt; 3], u32)>) -> Self {
        let tris: Vec<([Pnt; 3], Pnt, u32)> = src
            .into_iter()
            .filter_map(|(t, f)| {
                let n = (t[1] - t[0]).cross(t[2] - t[0]);
                let len = n.norm();
                (len > 0.0 && len.is_finite()).then(|| (t, n * (1.0 / len), f))
            })
            .collect();
        let extent = |t: &[Pnt; 3]| {
            let (lo, hi) = bounds(t);
            (0..3).map(|k| hi[k] - lo[k]).fold(0.0, f64::max)
        };
        let widest = tris.iter().map(|t| extent(&t.0)).fold(0.0, f64::max);
        let mean = tris.iter().map(|t| extent(&t.0)).sum::<f64>() / tris.len().max(1) as f64;
        // a few triangles much longer than the rest must not fill the grid
        let cell = mean.max(widest / 32.0).max(f64::MIN_POSITIVE);
        let mut grid: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
        let (mut low, mut high) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for (i, (t, _, _)) in tris.iter().enumerate() {
            let (lo, hi) = bounds(t);
            for k in 0..3 {
                low[k] = low[k].min(lo[k]);
                high[k] = high[k].max(hi[k]);
            }
            let (a, b) = (lo.map(|x| key(x, cell)), hi.map(|x| key(x, cell)));
            for x in a[0]..=b[0] {
                for y in a[1]..=b[1] {
                    for z in a[2]..=b[2] {
                        grid.entry([x, y, z]).or_default().push(i as u32);
                    }
                }
            }
        }
        PatchIndex {
            tris,
            cell,
            grid,
            lo: low,
            hi: high,
        }
    }

    /// The face whose triangle holds `p` (within `tol`) and is parallel to `n`.
    pub(crate) fn face_at(&self, p: Pnt, n: Pnt, tol: f64) -> Option<u32> {
        let q = [p.x, p.y, p.z];
        if (0..3).any(|k| q[k] < self.lo[k] - tol || q[k] > self.hi[k] + tol) {
            return None;
        }
        let range = |x: f64| key(x - tol, self.cell)..=key(x + tol, self.cell);
        for x in range(p.x) {
            for y in range(p.y) {
                for z in range(p.z) {
                    for &i in self.grid.get(&[x, y, z]).into_iter().flatten() {
                        let (t, tn, f) = &self.tris[i as usize];
                        if tn.dot(n).abs() >= COS_SAME_FACET
                            && (p - t[0]).dot(*tn).abs() <= tol
                            && (0..3).all(|k| {
                                let (a, b) = (t[k], t[(k + 1) % 3]);
                                let inward = tn.cross(b - a);
                                (p - a).dot(inward) >= -tol * inward.norm()
                            })
                        {
                            return Some(*f);
                        }
                    }
                }
            }
        }
        None
    }
}

fn key(x: f64, cell: f64) -> i64 {
    (x / cell).floor() as i64
}

fn bounds(t: &[Pnt; 3]) -> ([f64; 3], [f64; 3]) {
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in t {
        for (k, v) in [p.x, p.y, p.z].into_iter().enumerate() {
            lo[k] = lo[k].min(v);
            hi[k] = hi[k].max(v);
        }
    }
    (lo, hi)
}
