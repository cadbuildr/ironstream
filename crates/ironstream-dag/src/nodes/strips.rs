//! Which face each strip of a skinned solid belongs to.
//!
//! A revolve, loft or sweep makes one face per curve of its profile. The
//! builders record that (`SmoothPatch`), so that the viewer does not have to
//! guess it from the angles between facets: a spline sampled where it bends
//! has facets of very different widths, and the guess cut it into strips.

use ironstream::geom::Surface;
use ironstream::gp::Ax3;
use ironstream::prelude::*;
use ironstream::smooth_patch::SmoothPatch;

use super::geom_helpers::{CurveKind, LoopCurve};
use super::loft_sheet::smooth_joint;

/// A path or outline turning by more than this (degrees) has a corner there.
const CORNER_DEG: f64 = 30.0;

/// A joint this part of whose length (one in so many) is sharp is an edge: a
/// bevel may run out to nothing along a plank.
const SHARP_PART: usize = 5;

/// Gaps between sections that differ by more than this are two stretches.
const MAX_GAP_RATIO: f64 = 2.5;

/// The faces of a skin through section loops.
pub struct SkinFaces {
    /// Face of each edge of the first section.
    pub column: Vec<u32>,
    /// Which stretch of the skin each gap between two sections is on; past its
    /// end, the first.
    row: Vec<u32>,
    count: u32,
    /// Of each face, whether it is drawn as straight edges: that they are
    /// facets of one curve is a guess from the outline.
    faceted: Vec<bool>,
    /// Straight from section to section: the rows follow from the sections.
    ruled: bool,
}

impl SkinFaces {
    /// One face per curve of `loop_`; straight edges that are facets of one
    /// curve (a circle drawn as a polygon) share theirs.
    pub fn new(loop_: &[Pnt], curves: &[LoopCurve]) -> Option<Self> {
        if loop_.len() != curves.len() || curves.is_empty() {
            return None;
        }
        let column = curve_faces(loop_, curves);
        let count = column.iter().max()? + 1;
        let mut faceted = vec![false; count as usize];
        for (f, c) in column.iter().zip(curves) {
            faceted[*f as usize] = c.kind == CurveKind::Line;
        }
        Some(SkinFaces {
            column,
            row: Vec::new(),
            count,
            faceted,
            ruled: false,
        })
    }

    pub fn with_rows(self, row: Vec<u32>) -> Self {
        SkinFaces { row, ..self }
    }

    pub fn ruled(self) -> Self {
        SkinFaces {
            ruled: true,
            ..self
        }
    }

    /// What only the finished skin shows, once its sections have matching
    /// points: the rows of a ruled one, and edges sharper than the outline.
    pub fn settle(&mut self, sections: &[Vec<Pnt>]) {
        if self.ruled {
            self.row = ruled_rows(sections);
        }
        self.split_at_edges(sections);
    }

    /// Facets nearly in line in the outline can meet at a sharp edge on the
    /// skin: a thread groove leaves the land at 26 degrees across a screw and
    /// at 65 square to the thread.
    fn split_at_edges(&mut self, sections: &[Vec<Pnt>]) {
        let n = self.column.len();
        let gaps = sections.len() - 1;
        let cos = CORNER_DEG.to_radians().cos();
        let normal = |w: &[Vec<Pnt>], i: usize| {
            let j = (i + 1) % n;
            (w[1][j] - w[0][i]).cross(w[1][i] - w[0][j])
        };
        let sharp = |i: usize| {
            let turned = |w: &&[Vec<Pnt>]| {
                let (a, b) = (normal(w, i), normal(w, (i + 1) % n));
                a.dot(b) < cos * a.norm() * b.norm()
            };
            SHARP_PART * sections.windows(2).filter(turned).count() > gaps
        };
        let ends: Vec<bool> = (0..n)
            .map(|i| {
                let (f, g) = (self.column[i], self.column[(i + 1) % n]);
                f != g || (self.faceted[f as usize] && sharp(i))
            })
            .collect();
        let Some(last) = ends.iter().position(|e| *e) else {
            return;
        };
        let mut face = 0;
        for k in 1..=n {
            let i = (last + k) % n;
            self.column[i] = face;
            face += ends[i] as u32;
        }
        self.count = face;
    }

    pub fn id(&self, row: usize, column: usize) -> u32 {
        self.column[column] + self.count * self.row.get(row).copied().unwrap_or(0)
    }

    /// The faces of `features::skin(rings, true)`.
    pub fn closed_skin(mut self, rings: &[Vec<Pnt>]) -> SmoothPatch {
        self.split_at_edges(rings);
        let mut tris = Vec::new();
        for i in 0..rings.len() {
            let (a, b) = (&rings[i], &rings[(i + 1) % rings.len()]);
            for j in 0..a.len() {
                let k = (j + 1) % a.len();
                tris.push(([a[j], a[k], b[k]], self.id(i, j)));
                tris.push(([a[j], b[k], b[j]], self.id(i, j)));
            }
        }
        SmoothPatch::new(tris)
    }
}

/// Face of each edge of a closed loop.
fn curve_faces(loop_: &[Pnt], curves: &[LoopCurve]) -> Vec<u32> {
    let n = loop_.len();
    let edge = |i: usize| [loop_[i % n], loop_[(i + 1) % n]];
    let joined = |i: usize| {
        let (a, b) = (curves[i % n], curves[(i + 1) % n]);
        a == b
            || (a.kind == CurveKind::Line
                && b.kind == CurveKind::Line
                && smooth_joint(&edge(i), &edge(i + 1)))
    };
    // number the faces from a corner, so that none is cut at point 0
    let start = (0..n).find(|&i| !joined(i)).map_or(0, |i| i + 1);
    let mut out = vec![0; n];
    let mut face = 0;
    for k in 1..n {
        if !joined(start + k - 1) {
            face += 1;
        }
        out[(start + k) % n] = face;
    }
    out
}

/// Points added to a path so that a profile twisting by `twist` over all of it
/// turns by no more than `step` from one point to the next. A coarser skin
/// cuts across what the profile sweeps: a ball screw's groove lost its edges.
pub fn finer(path: Vec<Pnt>, twist: f64, step: f64) -> Vec<Pnt> {
    let gaps = path.len().saturating_sub(1);
    if gaps == 0 {
        return path;
    }
    let parts = (twist.abs() / gaps as f64 / step - 1e-9).ceil().max(1.0) as usize;
    let mut out = Vec::with_capacity(gaps * parts + 1);
    for w in path.windows(2) {
        out.extend((0..parts).map(|k| w[0] + (w[1] - w[0]) * (k as f64 / parts as f64)));
    }
    out.extend(path.last());
    out
}

/// The stretch of a swept path each of its segments is on: a new one after
/// every corner.
pub fn smooth_rows(path: &[Pnt]) -> Vec<u32> {
    let cos = CORNER_DEG.to_radians().cos();
    let mut row = 0;
    let mut out = vec![0];
    for w in path.windows(3) {
        let (a, b) = (w[1] - w[0], w[2] - w[1]);
        if a.dot(b) < cos * a.norm() * b.norm() {
            row += 1;
        }
        out.push(row);
    }
    out
}

/// The stretch of a ruled skin each gap between two sections is on. Many
/// sections close together stand for a curved skin, which is one face; it
/// breaks where it bends, or where long gaps meet short ones (a straight
/// stretch and a bend).
fn ruled_rows(sections: &[Vec<Pnt>]) -> Vec<u32> {
    let cos = CORNER_DEG.to_radians().cos();
    let goes_on = |a: &[Pnt], b: &[Pnt], c: &[Pnt]| {
        let (mut before, mut after) = (0.0, 0.0);
        for ((p, q), r) in a.iter().zip(b).zip(c) {
            let (u, v) = (*q - *p, *r - *q);
            let (lu, lv) = (u.norm(), v.norm());
            if u.dot(v) < cos * lu * lv {
                return false;
            }
            before += lu;
            after += lv;
        }
        f64::max(before, after) <= MAX_GAP_RATIO * f64::min(before, after)
    };
    let mut row = 0;
    let mut out = vec![0];
    for w in sections.windows(3) {
        if !goes_on(&w[0], &w[1], &w[2]) {
            row += 1;
        }
        out.push(row);
    }
    out
}

/// Face of each edge of the revolved `profile`, `drawn` clipped at the axis,
/// and the torus or sphere an arc's face is on. Edges that revolve to a
/// cylinder or a plane are left to the solid's analytic hints, which also join
/// equal surfaces of other features.
pub fn revolved(
    drawn: &[Pnt],
    profile: &[Pnt],
    curves: Option<Vec<LoopCurve>>,
    axis: &Ax1,
) -> (Vec<Option<u32>>, Vec<Option<Surface>>) {
    let Some(curves) = curves.filter(|c| c.len() == drawn.len()) else {
        return Default::default();
    };
    let faces = curve_faces(drawn, &curves);
    let (n, dir) = (profile.len(), axis.direction.normalized());
    let size = profile
        .iter()
        .map(|p| (*p - profile[0]).norm())
        .fold(0.0, f64::max);
    let tol = 1e-7 * size;
    let edge_face = (0..n)
        .map(|i| {
            let (a, b) = (profile[i], profile[(i + 1) % n]);
            let mid = (a + b) * 0.5;
            let from = (0..drawn.len()).find(|&k| {
                let (p, q) = (drawn[k], drawn[(k + 1) % drawn.len()]);
                let len = (q - p).norm();
                len > 0.0 && (mid - p).norm() + (q - mid).norm() - len <= tol
            })?;
            let along = (b - a).dot(dir).abs();
            let analytic = curves[from].kind == CurveKind::Line
                && (along <= tol || (b - a).norm() - along <= tol * 1e-3);
            (!analytic).then_some(faces[from])
        })
        .collect();
    let on = arcs(drawn, &curves, &faces)
        .into_iter()
        .map(|arc| super::revolved_arc(arc?, profile, axis))
        .collect();
    (edge_face, on)
}

/// First, middle and last point of each face that is an arc, by face id.
fn arcs(loop_: &[Pnt], curves: &[LoopCurve], faces: &[u32]) -> Vec<Option<[Pnt; 3]>> {
    let n = loop_.len();
    let mut out = vec![None; faces.iter().max().map_or(0, |m| *m as usize + 1)];
    for start in 0..n {
        let f = faces[start];
        let starts = faces[(start + n - 1) % n] != f || (start == 0 && faces.iter().all(|g| *g == f));
        if curves[start].kind != CurveKind::Arc || !starts {
            continue;
        }
        let len = (0..n).take_while(|k| faces[(start + k) % n] == f).count();
        // a whole circle ends where it starts
        let last = if len == n { n - n / 4 } else { len };
        if len >= 2 {
            out[f as usize] = Some([0, last / 2, last].map(|k| loop_[(start + k) % n]));
        }
    }
    out
}

/// The walls of loops extruded by `vec` that are not flat: each arc or spline
/// is one face. `None` if there is none.
pub fn extruded(loops: &[Vec<Pnt>], curves: &[Option<Vec<LoopCurve>>], vec: Pnt) -> Option<SmoothPatch> {
    let (mut tris, mut on) = (Vec::new(), Vec::new());
    for (l, c) in loops.iter().zip(curves) {
        let Some(c) = c.as_ref().filter(|c| c.len() == l.len()) else {
            continue;
        };
        let faces = curve_faces(l, c);
        let first = on.len() as u32;
        for i in (0..l.len()).filter(|&i| c[i].kind != CurveKind::Line) {
            let (a, b) = (l[i], l[(i + 1) % l.len()]);
            let f = first + faces[i];
            // the wall as make_prism splits it, or its other half: one plane
            tris.push(([a, b, b + vec], f));
            tris.push(([a, b + vec, a + vec], f));
        }
        on.extend(arcs(l, c, &faces).into_iter().map(|arc| {
            let [a, b, c] = arc?;
            let (u, w) = (b - a, c - a);
            let n = u.cross(w);
            let nn = n.dot(n);
            if nn <= 1e-24 * u.dot(u) * w.dot(w) {
                return None;
            }
            let to = (n.cross(u) * w.dot(w) + w.cross(n) * u.dot(u)) * (0.5 / nn);
            let axis = vec.normalized();
            // an arc extruded at a slant is no round cylinder
            (axis.cross(n).norm() <= 1e-9 * nn.sqrt()).then(|| Surface::Cylinder {
                placement: Ax3::from_origin_normal(a + to, axis, axis.any_perpendicular()),
                radius: to.norm(),
            })
        }));
    }
    (!tris.is_empty()).then(|| SmoothPatch::new(tris).on_surfaces(on))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: u32, kind: CurveKind) -> LoopCurve {
        LoopCurve { id, kind }
    }

    #[test]
    fn a_curve_is_one_face_even_across_the_first_point() {
        let p = |x, y| Pnt::new(x, y, 0.0);
        // the loop starts in the middle of the spline
        let pts = [
            p(5.0, 1.0),
            p(10.0, 0.0),
            p(10.0, -8.0),
            p(0.0, -8.0),
            p(0.0, 0.0),
        ];
        let (free, line) = (CurveKind::Free, CurveKind::Line);
        let curves = [c(0, free), c(1, line), c(2, line), c(3, line), c(0, free)];
        let f = SkinFaces::new(&pts, &curves).unwrap().column;
        assert_eq!(f[0], f[4]);
        assert_eq!(f.iter().collect::<std::collections::HashSet<_>>().len(), 4);
    }

    #[test]
    fn a_ruled_skin_breaks_where_it_bends() {
        let square = |r: f64, z: f64| -> Vec<Pnt> {
            [(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)]
                .map(|(x, y): (f64, f64)| Pnt::new(x * r, y * r, z))
                .to_vec()
        };
        // a gentle barrel, a shoulder, then a long straight neck
        let skin = [
            square(10.0, 0.0),
            square(10.5, 5.0),
            square(10.6, 10.0),
            square(5.0, 11.0),
            square(5.0, 40.0),
        ];
        assert_eq!(ruled_rows(&skin), vec![0, 0, 1, 2]);
    }

    #[test]
    fn a_path_starts_new_faces_at_its_corners_only() {
        let p = |x, y| Pnt::new(x, y, 0.0);
        let path = [
            p(0.0, 0.0),
            p(5.0, 0.0),
            p(10.0, 1.0),
            p(10.0, 9.0),
            p(10.5, 18.0),
        ];
        assert_eq!(smooth_rows(&path), vec![0, 0, 1, 1]);
    }

    #[test]
    fn a_bevel_that_runs_out_is_an_edge() {
        let line = |id| c(id, CurveKind::Line);
        let curves: Vec<LoopCurve> = (0..5).map(line).collect();
        let faces = |bevelled: usize| {
            let sections: Vec<Vec<Pnt>> = (0..11)
                .map(|i| {
                    let drop = if i >= 11 - bevelled { 12.0 } else { 0.5 };
                    [
                        (0.0, 0.0),
                        (10.0, 0.0),
                        (20.0, drop),
                        (20.0, 30.0),
                        (0.0, 30.0),
                    ]
                    .map(|(x, y)| Pnt::new(x, y, 50.0 * i as f64))
                    .to_vec()
                })
                .collect();
            let mut f = SkinFaces::new(&sections[0], &curves).unwrap();
            f.settle(&sections);
            f.count
        };
        assert_eq!((faces(0), faces(4)), (4, 5));
    }

    #[test]
    fn a_shallow_groove_wound_steeply_has_edges() {
        // a round bar with a groove that starts at 26 degrees to the land
        let ring = |turn: f64, z: f64| -> Vec<Pnt> {
            (0..48)
                .map(|k| {
                    let r = [9.58, 9.34, 9.17, 9.34, 9.58]
                        .get(k)
                        .copied()
                        .unwrap_or(10.0);
                    let a = (turn + 7.5 * k as f64).to_radians();
                    Pnt::new(r * a.cos(), r * a.sin(), z)
                })
                .collect()
        };
        let line = |id| c(id, CurveKind::Line);
        let curves: Vec<LoopCurve> = (0..48).map(line).collect();
        let faces = |pitch: f64| {
            let sections: Vec<Vec<Pnt>> = (0..60)
                .map(|i| ring(5.0 * i as f64, pitch * i as f64 / 72.0))
                .collect();
            let mut f = SkinFaces::new(&sections[0], &curves).unwrap();
            f.settle(&sections);
            let ids: std::collections::HashSet<_> = f.column.iter().copied().collect();
            assert_eq!(ids.len(), f.count as usize);
            ids.len()
        };
        assert_eq!(faces(1e6), 1, "a straight flute this shallow is smooth");
        assert!(faces(5.0) >= 2, "wound at 5 mm a turn it has edges");
    }

    #[test]
    fn a_twisting_path_gets_the_points_it_needs() {
        let line = || -> Vec<Pnt> { (0..4).map(|i| Pnt::new(0.0, 0.0, i as f64)).collect() };
        assert_eq!(finer(line(), 0.0, 0.1).len(), 4);
        assert_eq!(finer(line(), 0.3, 0.1).len(), 4);
        let fine = finer(line(), -0.9, 0.1);
        assert_eq!(fine.len(), 10);
        assert!((fine[1].z - 1.0 / 3.0).abs() < 1e-12 && fine[9].z == 3.0);
    }
}
