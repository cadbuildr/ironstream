//! Tessellation of lofted surfaces.
//!
//! A loft is a surface S(u, v): u runs along its sections, v from section to
//! section. Its triangles go where it bends. Every limit here is an angle or
//! a fraction of the surface's own size, so one shape meshes the same at 1 mm
//! and at 30 m.

use std::f64::consts::PI;

use ironstream::prelude::*;
use ironstream::smooth_patch::SmoothPatch;

use super::geom_helpers::OpenCurve;
use crate::features::scale_of;

/// The most a facet may sit off the surface, as a fraction of its size.
const SAG_RATIO: f64 = 2e-4;
/// Most segments one span of a loft, or one column of a twisted one, gets.
const MAX_STEPS: usize = 64;
/// Section polylines whose points sit at the same arc-length fractions (within
/// this) are paired point to point.
const SAME_FRACTION: f64 = 0.02;
/// Straight section edges meeting at less than this (degrees), about as long
/// as each other, are facets of one drawn curve: one face, not two.
const SMOOTH_JOINT_DEG: f64 = 30.0;
const MAX_FACET_RATIO: f64 = 2.5;

/// How finely to sample a surface.
#[derive(Clone, Copy)]
pub struct Fineness {
    /// Largest angle (radians) between neighbouring facets.
    angle: f64,
    /// Largest distance from a facet to the surface.
    sag: f64,
}

impl Fineness {
    pub fn new(mp: &MeshParams, size: f64) -> Self {
        let sag = SAG_RATIO * size;
        Fineness {
            angle: 2.0 * PI / mp.circle_segments.max(8) as f64,
            sag: if mp.deflection > 0.0 {
                sag.min(mp.deflection)
            } else {
                sag
            },
        }
    }
}

/// The curves through matched section points: `at(j, i, f)` is column `j`,
/// `f` of the way from section `i` to `i + 1`. Smooth ones are parameterised
/// uniformly, as OCCT's ThruSections: the polynomial through up to four
/// sections, a natural cubic spline beyond. Ruled ones are straight.
pub struct Columns<'a> {
    rows: &'a [Vec<Pnt>],
    /// Second derivatives of the splines (unit section spacing), `[i][j]`;
    /// empty when the curves are not splines.
    second: Vec<Vec<Pnt>>,
    smooth: bool,
}

impl<'a> Columns<'a> {
    pub fn new(rows: &'a [Vec<Pnt>], smooth: bool) -> Self {
        let (k, n) = (rows.len(), rows[0].len());
        let smooth = smooth && k >= 3;
        let mut second = Vec::new();
        if smooth && k > 4 {
            second = vec![vec![Pnt::origin(); n]; k];
            for j in 0..n {
                let (mut c, mut d) = (vec![0.0; k], vec![Pnt::origin(); k]);
                for i in 1..k - 1 {
                    let rhs = (rows[i + 1][j] - rows[i][j] * 2.0 + rows[i - 1][j]) * 6.0;
                    let denom = 4.0 - c[i - 1];
                    c[i] = 1.0 / denom;
                    d[i] = (rhs - d[i - 1]) * (1.0 / denom);
                }
                for i in (1..k - 1).rev() {
                    second[i][j] = d[i] - second[i + 1][j] * c[i];
                }
            }
        }
        Columns {
            rows,
            second,
            smooth,
        }
    }

    pub fn at(&self, j: usize, i: usize, f: f64) -> Pnt {
        let (p, q) = (self.rows[i][j], self.rows[i + 1][j]);
        if f == 0.0 {
            return p;
        }
        if !self.smooth {
            return p.lerp(q, f);
        }
        if self.second.is_empty() {
            let (k, t) = (self.rows.len(), i as f64 + f);
            return (0..k).fold(Pnt::origin(), |acc, a| {
                let l = (0..k)
                    .filter(|&b| b != a)
                    .map(|b| (t - b as f64) / (a as f64 - b as f64))
                    .product::<f64>();
                acc + self.rows[a][j] * l
            });
        }
        let (u, v) = (1.0 - f, f);
        p * u
            + q * v
            + (self.second[i][j] * (u * u * u - u) + self.second[i + 1][j] * (v * v * v - v))
                * (1.0 / 6.0)
    }

    /// Segments along every span: enough for each on its own, then more
    /// where two spans still meet at more than the angle (a loft that turns
    /// at one section).
    pub fn spans(&self, fine: &Fineness) -> Vec<usize> {
        let mut steps: Vec<usize> = (0..self.rows.len() - 1)
            .map(|i| self.steps(i, fine))
            .collect();
        for i in 1..steps.len() {
            while self.smooth && steps[i - 1].min(steps[i]) < MAX_STEPS {
                let (before, after) = (1.0 / steps[i - 1] as f64, 1.0 / steps[i] as f64);
                let wide = (0..self.rows[i].len()).any(|j| {
                    let (a, c) = (self.at(j, i - 1, 1.0 - before), self.at(j, i, after));
                    turn(a, self.rows[i][j], c) > fine.angle
                });
                if !wide {
                    break;
                }
                let coarser = if before >= after { i - 1 } else { i };
                steps[coarser] += 1;
            }
        }
        steps
    }

    /// Segments span `i` needs along the loft for its curves to turn by at
    /// most `angle` a facet and sag by at most `sag`.
    fn steps(&self, i: usize, fine: &Fineness) -> usize {
        const PROBES: usize = 8;
        if !self.smooth {
            return 1;
        }
        let mut need = 1.0_f64;
        for j in 0..self.rows[0].len() {
            let p: Vec<Pnt> = (0..PROBES)
                .map(|s| self.at(j, i, s as f64 / PROBES as f64))
                .chain([self.rows[i + 1][j]])
                .collect();
            let chord = p[PROBES] - p[0];
            let len = chord.norm();
            let off = |q: Pnt| {
                let d = q - p[0];
                if len > 0.0 {
                    d.cross(chord).norm() / len
                } else {
                    d.norm()
                }
            };
            let sag = p.iter().map(|&q| off(q)).fold(0.0, f64::max);
            if sag <= 1e-9 * fine.sag {
                continue;
            }
            // the probes miss half a step at each end
            let turn = p.windows(3).map(|w| turn(w[0], w[1], w[2])).sum::<f64>() * PROBES as f64
                / (PROBES - 1) as f64;
            need = need.max(turn / fine.angle).max((sag / fine.sag).sqrt());
        }
        ((need - 1e-9).ceil() as usize).clamp(1, MAX_STEPS)
    }
}

/// Angle (radians) the path a -> b -> c turns by at b.
fn turn(a: Pnt, b: Pnt, c: Pnt) -> f64 {
    let (u, v) = (b - a, c - b);
    if u.norm() > 0.0 && v.norm() > 0.0 {
        u.cross(v).norm().atan2(u.dot(v))
    } else {
        0.0
    }
}

/// Dense sections of a smooth loft through matched section loops.
pub fn smooth_sections(secs: &[Vec<Pnt>], mp: &MeshParams) -> Vec<Vec<Pnt>> {
    let mut all = TriMesh::new();
    all.verts = secs.iter().flatten().copied().collect();
    let fine = Fineness::new(mp, scale_of(&all));
    let cols = Columns::new(secs, true);
    let n = secs[0].len();
    let mut out = Vec::new();
    for (i, steps) in cols.spans(&fine).into_iter().enumerate() {
        for s in 0..steps {
            let f = s as f64 / steps as f64;
            out.push((0..n).map(|j| cols.at(j, i, f)).collect());
        }
    }
    out.push(secs[secs.len() - 1].clone());
    out
}

/// The open sheet through `sections`, smooth or ruled, and the face each of
/// its triangles belongs to: one face per section edge (per span too when
/// ruled), as OCCT's ThruSections makes them.
pub fn loft_sheet(sections: &[OpenCurve], ruled: bool, mp: &MeshParams) -> (TriMesh, SmoothPatch) {
    let (rows, col_face) = matched_rows(sections);
    let mut all = TriMesh::new();
    all.verts = rows.iter().flatten().copied().collect();
    let fine = Fineness::new(mp, scale_of(&all));
    let smooth = !ruled && rows.len() >= 3;
    let cols = Columns::new(&rows, smooth);
    let n = rows[0].len();

    // segments along each span, then the splits a twisted column still needs
    let mut across = vec![1usize; n - 1];
    let mut along = cols.spans(&fine);
    for (i, along) in along.iter_mut().enumerate() {
        let mut steps = *along as f64;
        let mut twists = Vec::with_capacity(n - 1);
        for j in 0..n - 1 {
            let (twist, turned) = twist(
                rows[i][j],
                rows[i][j + 1],
                rows[i + 1][j],
                rows[i + 1][j + 1],
            );
            // a bilinear cell cut in p x q sits |twist| / (4 p q) off its facets
            let cells = twist / (4.0 * fine.sag);
            if cells > 1.0 {
                steps = steps.max(turned / fine.angle).max(cells.sqrt());
            }
            twists.push(cells);
        }
        let steps = ((steps - 1e-9).ceil() as usize).clamp(1, MAX_STEPS);
        for (a, cells) in across.iter_mut().zip(twists) {
            let q = (cells / steps as f64 - 1e-9).ceil().max(1.0) as usize;
            *a = (*a).max(q.min(MAX_STEPS));
        }
        *along = steps;
    }

    let dense = |i: usize, f: f64| -> Vec<Pnt> {
        let row: Vec<Pnt> = (0..n).map(|j| cols.at(j, i, f)).collect();
        let mut out = Vec::new();
        for j in 0..n - 1 {
            for s in 0..across[j] {
                out.push(row[j].lerp(row[j + 1], s as f64 / across[j] as f64));
            }
        }
        out.push(row[n - 1]);
        out
    };
    let faces: Vec<u32> = (0..n - 1)
        .flat_map(|j| std::iter::repeat(col_face[j]).take(across[j]))
        .collect();
    let per_span = col_face.iter().max().map_or(1, |m| m + 1);

    let mut sheet = TriMesh::new();
    let mut tris = Vec::new();
    let mut prev = dense(0, 0.0);
    for i in 0..rows.len() - 1 {
        for s in 1..=along[i] {
            let next = if s < along[i] {
                dense(i, s as f64 / along[i] as f64)
            } else if i + 2 < rows.len() {
                dense(i + 1, 0.0)
            } else {
                dense(i, 1.0)
            };
            for (c, f) in faces.iter().enumerate() {
                let id = if smooth { *f } else { f + per_span * i as u32 };
                for t in [
                    [prev[c], prev[c + 1], next[c + 1]],
                    [prev[c], next[c + 1], next[c]],
                ] {
                    sheet.push_triangle(t[0], t[1], t[2]);
                    tris.push((t, id));
                }
            }
            prev = next;
        }
    }
    (sheet, SmoothPatch::new(tris))
}

/// How far the cell (p00, p01 on one section; p10, p11 on the next) is from
/// planar, as the length of its out-of-plane twist, and the angle its two
/// section edges make.
fn twist(p00: Pnt, p01: Pnt, p10: Pnt, p11: Pnt) -> (f64, f64) {
    let n = (p11 - p00).cross(p10 - p01).normalized();
    let off = (p00 + p11 - p01 - p10).dot(n).abs();
    (
        off,
        turn(Pnt::origin(), p01 - p00, (p01 - p00) + (p11 - p10)),
    )
}

/// Every section sampled at matching points, plus the face id of each column
/// of cells. Sections with as many edges as each other are paired edge to
/// edge, others end to end by arc length.
fn matched_rows(sections: &[OpenCurve]) -> (Vec<Vec<Pnt>>, Vec<u32>) {
    let edges = sections[0].joints.len();
    let paired = sections.iter().all(|s| s.joints.len() == edges);
    // pieces[section][piece]: the points of one edge, both ends included
    let pieces: Vec<Vec<&[Pnt]>> = sections
        .iter()
        .map(|s| {
            if !paired {
                return vec![&s.pts[..]];
            }
            let mut cuts = vec![0];
            cuts.extend(&s.joints);
            cuts.push(s.pts.len() - 1);
            cuts.windows(2).map(|w| &s.pts[w[0]..=w[1]]).collect()
        })
        .collect();
    let mut rows: Vec<Vec<Pnt>> = sections.iter().map(|s| vec![s.pts[0]]).collect();
    let mut col_face = Vec::new();
    let mut face = 0u32;
    for e in 0..pieces[0].len() {
        if e > 0 && !pieces.iter().all(|p| smooth_joint(p[e - 1], p[e])) {
            face += 1;
        }
        let edge: Vec<&[Pnt]> = pieces.iter().map(|p| p[e]).collect();
        for (row, pts) in rows.iter_mut().zip(sample_alike(&edge)) {
            row.extend(&pts[1..]);
        }
        col_face.resize(rows[0].len() - 1, face);
    }
    (rows, col_face)
}

/// Two straight edges that are facets of one drawn curve.
pub(super) fn smooth_joint(a: &[Pnt], b: &[Pnt]) -> bool {
    if a.len() != 2 || b.len() != 2 {
        return false;
    }
    let (la, lb) = ((a[1] - a[0]).norm(), (b[1] - b[0]).norm());
    turn(a[0], a[1], b[1]) < SMOOTH_JOINT_DEG.to_radians()
        && la.max(lb) <= MAX_FACET_RATIO * la.min(lb)
}

/// The same edge of every section, sampled at one set of points.
fn sample_alike(edge: &[&[Pnt]]) -> Vec<Vec<Pnt>> {
    let fractions: Vec<Vec<f64>> = edge.iter().map(|p| arc_fractions(p)).collect();
    let first = &fractions[0];
    let alike = fractions.iter().all(|f| {
        f.len() == first.len()
            && f.iter()
                .zip(first)
                .all(|(a, b)| (a - b).abs() < SAME_FRACTION)
    });
    if alike {
        return edge.iter().map(|p| p.to_vec()).collect();
    }
    let most = fractions.iter().map(|f| f.len()).max().unwrap_or(2);
    let gap = 0.5 / most as f64;
    let mut all: Vec<f64> = fractions.iter().flatten().copied().collect();
    all.sort_by(f64::total_cmp);
    let mut keep = vec![0.0];
    for f in all {
        if f - keep[keep.len() - 1] >= gap && 1.0 - f >= gap {
            keep.push(f);
        }
    }
    keep.push(1.0);
    edge.iter()
        .zip(&fractions)
        .map(|(p, f)| keep.iter().map(|&s| point_at(p, f, s)).collect())
        .collect()
}

fn arc_fractions(p: &[Pnt]) -> Vec<f64> {
    let mut acc = vec![0.0];
    for w in p.windows(2) {
        acc.push(acc[acc.len() - 1] + (w[1] - w[0]).norm());
    }
    let total = acc[acc.len() - 1];
    if total > 0.0 {
        acc.iter().map(|a| a / total).collect()
    } else {
        (0..p.len())
            .map(|i| i as f64 / (p.len() - 1) as f64)
            .collect()
    }
}

fn point_at(p: &[Pnt], fractions: &[f64], s: f64) -> Pnt {
    let k = fractions.partition_point(|&f| f < s).clamp(1, p.len() - 1);
    let (a, b) = (fractions[k - 1], fractions[k]);
    if b > a {
        p[k - 1].lerp(p[k], (s - a) / (b - a))
    } else {
        p[k]
    }
}
