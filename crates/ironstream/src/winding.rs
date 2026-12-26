//! Winding number of a triangle mesh about a point: 1 inside, 0 outside.
//!
//! It sums the solid angle of the whole surface, so one bad facet, a gap or a
//! fold hardly moves it, where a ray or a partition tree can be sent the wrong
//! way by a single plane. Far groups of facets are summed as one dipole
//! (Barill et al., "Fast winding numbers for soups and clouds", 2018).

use crate::gp::Pnt;
use crate::mesh::TriMesh;

const LEAF: usize = 8;
/// A group this many radii away counts as a dipole.
const FAR: f64 = 3.0;
/// Points [`misread`] looks at, shared among the operands.
const SAMPLES: usize = 256;

struct Group {
    centre: Pnt,
    radius: f64,
    /// Sum of the facets' area vectors.
    area: Pnt,
    /// Facets `from..to`; `to - from <= LEAF` for a leaf.
    from: usize,
    to: usize,
    /// Index of the second child; the first follows its parent.
    second: usize,
}

pub(crate) struct Winding {
    tris: Vec<[Pnt; 3]>,
    groups: Vec<Group>,
}

impl Winding {
    pub(crate) fn new(m: &TriMesh) -> Winding {
        let mut tris: Vec<[Pnt; 3]> = m.tris.iter().map(|t| t.map(|i| m.verts[i])).collect();
        let mut groups = Vec::new();
        if !tris.is_empty() {
            let n = tris.len();
            group(&mut tris, 0, n, &mut groups);
        }
        Winding { tris, groups }
    }

    /// Whether `p` is inside the solid the mesh bounds.
    pub(crate) fn contains(&self, p: Pnt) -> bool {
        self.about(p) > 0.5
    }

    /// Whether a facet's box comes within `gap` of the box `lo..hi`.
    pub(crate) fn meets(&self, lo: &[f64; 3], hi: &[f64; 3], gap: f64) -> bool {
        let apart = |a: &[f64; 3], b: &[f64; 3]| {
            (0..3).any(|k| a[k] > hi[k] + gap || b[k] < lo[k] - gap)
        };
        let mut work = vec![0usize];
        while let Some(i) = work.pop() {
            let Some(g) = self.groups.get(i) else { break };
            let (c, r) = ([g.centre.x, g.centre.y, g.centre.z], g.radius);
            if apart(&c.map(|x| x - r), &c.map(|x| x + r)) {
                continue;
            }
            if g.to - g.from > LEAF {
                work.push(i + 1);
                work.push(g.second);
            } else if self.tris[g.from..g.to].iter().any(|t| {
                let on = |f: fn(f64, f64) -> f64| {
                    let c = t.map(|v| [v.x, v.y, v.z]);
                    [0, 1, 2].map(|k| f(f(c[0][k], c[1][k]), c[2][k]))
                };
                !apart(&on(f64::min), &on(f64::max))
            }) {
                return true;
            }
        }
        false
    }

    fn about(&self, p: Pnt) -> f64 {
        let mut sum = 0.0;
        let mut work = vec![0usize];
        while let Some(i) = work.pop() {
            let Some(g) = self.groups.get(i) else { break };
            let d = g.centre - p;
            let dist = d.norm();
            if dist > FAR * g.radius {
                sum += g.area.dot(d) / (dist * dist * dist);
            } else if g.to - g.from <= LEAF {
                sum += self.tris[g.from..g.to].iter().map(|t| solid_angle(t, p)).sum::<f64>();
            } else {
                work.push(i + 1);
                work.push(g.second);
            }
        }
        sum / (4.0 * std::f64::consts::PI)
    }
}

/// The share of sample points where a boolean's result is not what `inside`
/// makes of its operands. A tree sent the wrong way can leave a whole tool out
/// of a cut, and what it returns is closed and of a believable size.
///
/// The points lie on chords between random facets of each operand, so even a
/// small tool gets its own. One that disagrees counts only if those around it
/// do too: the clean-up may move a face by a hair.
pub(crate) fn misread(operands: &[&TriMesh], inside: impl Fn(&[bool]) -> bool, result: &TriMesh) -> f64 {
    let solids: Vec<Winding> = operands.iter().map(|m| Winding::new(m)).collect();
    let built = Winding::new(result);
    let boxes: Vec<_> = operands.iter().map(|m| m.bbox()).collect();
    let wrong = |p: Pnt| {
        let at = [p.x, p.y, p.z];
        let held: Vec<bool> = solids
            .iter()
            .zip(&boxes)
            .map(|(s, b)| (0..3).all(|k| b.min[k] <= at[k] && at[k] <= b.max[k]) && s.contains(p))
            .collect();
        inside(&held) != built.contains(p)
    };
    // a fixed sequence: the same boolean always gets the same verdict
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let each = (SAMPLES / operands.len().max(1)).clamp(4, 32);
    let (mut bad, mut all) = (0, 0);
    for (m, b) in operands.iter().zip(&boxes) {
        let area = |t: &[usize; 3]| (m.verts[t[1]] - m.verts[t[0]]).cross(m.verts[t[2]] - m.verts[t[0]]).norm();
        let mut upto = Vec::with_capacity(m.tris.len());
        let mut total = 0.0;
        for t in &m.tris {
            total += area(t);
            upto.push(total);
        }
        if !(total > 0.0) {
            continue;
        }
        let near = (0..3).map(|k| b.max[k] - b.min[k]).fold(0.0, f64::max) * 1e-3;
        let mut on_surface = || {
            let at = random() * total;
            let t = m.tris[upto.partition_point(|u| *u < at).min(m.tris.len() - 1)].map(|i| m.verts[i]);
            let (u, v) = (random().sqrt(), random());
            t[0] * (1.0 - u) + t[1] * (u * (1.0 - v)) + t[2] * (u * v)
        };
        for k in 0..each {
            let (p, q) = (on_surface(), on_surface());
            let c = p + (q - p) * (0.05 + 0.9 * (k as f64 + 0.5) / each as f64);
            all += 1;
            let around = [(1., 0., 0.), (-1., 0., 0.), (0., 1., 0.), (0., -1., 0.), (0., 0., 1.), (0., 0., -1.)];
            if wrong(c) && around.iter().all(|a| wrong(c + Pnt::new(a.0, a.1, a.2) * near)) {
                bad += 1;
            }
        }
    }
    bad as f64 / all.max(1) as f64
}

/// Signed solid angle of a triangle seen from `p` (Van Oosterom & Strackee).
fn solid_angle(t: &[Pnt; 3], p: Pnt) -> f64 {
    let [a, b, c] = t.map(|v| v - p);
    let (la, lb, lc) = (a.norm(), b.norm(), c.norm());
    let below = la * lb * lc + a.dot(b) * lc + b.dot(c) * la + c.dot(a) * lb;
    2.0 * a.dot(b.cross(c)).atan2(below)
}

/// Halving on the longest side: the depth is log2 of the facet count.
fn group(tris: &mut [[Pnt; 3]], from: usize, to: usize, groups: &mut Vec<Group>) -> usize {
    let mid = |t: &[Pnt; 3]| (t[0] + t[1] + t[2]) * (1.0 / 3.0);
    let part = &mut tris[from..to];
    let (mut weight, mut centre, mut area) = (0.0, Pnt::origin(), Pnt::origin());
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for t in part.iter() {
        let v = (t[1] - t[0]).cross(t[2] - t[0]) * 0.5;
        let w = v.norm() + 1e-300;
        let c = mid(t);
        area = area + v;
        centre = centre + c * w;
        weight += w;
        for (k, x) in [c.x, c.y, c.z].into_iter().enumerate() {
            lo[k] = lo[k].min(x);
            hi[k] = hi[k].max(x);
        }
    }
    let centre = centre * (1.0 / weight);
    let radius = part.iter().flatten().map(|v| (*v - centre).norm()).fold(0.0, f64::max);
    let id = groups.len();
    groups.push(Group { centre, radius, area, from, to, second: 0 });
    if to - from > LEAF {
        let k = (0..3).max_by(|&a, &b| (hi[a] - lo[a]).total_cmp(&(hi[b] - lo[b]))).unwrap_or(0);
        let key = |t: &[Pnt; 3]| {
            let c = mid(t);
            [c.x, c.y, c.z][k]
        };
        let half = part.len() / 2;
        part.select_nth_unstable_by(half, |a, b| key(a).total_cmp(&key(b)));
        group(tris, from, from + half, groups);
        let second = group(tris, from + half, to, groups);
        groups[id].second = second;
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brep_prim_api::{make_box, make_sphere};

    #[test]
    fn inside_and_outside() {
        let b = Winding::new(make_box(Pnt::origin(), 2.0, 2.0, 2.0).mesh());
        assert!(b.contains(Pnt::new(1.0, 1.0, 1.0)));
        assert!(b.contains(Pnt::new(1e-6, 1.0, 1.0)));
        assert!(!b.contains(Pnt::new(-1e-6, 1.0, 1.0)));
        assert!(!b.contains(Pnt::new(9.0, 1.0, 1.0)));
    }

    #[test]
    fn a_cut_that_skips_a_tool_is_misread() {
        let a = make_box(Pnt::origin(), 10.0, 10.0, 10.0);
        let t = |x: f64| make_box(Pnt::new(x, -1.0, -1.0), 0.5, 12.0, 3.0);
        let (t1, t2) = (t(2.0), t(6.0));
        let ops = [t1.mesh(), t2.mesh(), a.mesh()];
        let cut = |i: &[bool]| i[2] && !i[0] && !i[1];
        let both = crate::brep_algo_api::cut_all(&a, &[t1.clone(), t2.clone()]);
        assert_eq!(misread(&ops, cut, both.mesh()), 0.0);
        let one = crate::brep_algo_api::cut(&a, &t1);
        assert!(misread(&ops, cut, one.mesh()) > 0.0);
    }

    #[test]
    fn far_groups_keep_the_sum() {
        let s = make_sphere(5.0, Default::default());
        let w = Winding::new(s.mesh());
        for p in [Pnt::new(0.0, 0.0, 0.0), Pnt::new(4.5, 0.3, 0.2)] {
            assert!((w.about(p) - 1.0).abs() < 0.05, "{}", w.about(p));
        }
        for p in [Pnt::new(5.2, 0.0, 0.0), Pnt::new(0.0, 40.0, 3.0)] {
            assert!(w.about(p).abs() < 0.05, "{}", w.about(p));
        }
    }
}
