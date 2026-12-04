//! Developable lofted bends (transitions, square-to-round hoppers), ported
//! from kernel-replicad's `sheetmetal/develop.ts` and `loftedSheet.ts`.
//!
//! Both profiles are sampled into polylines that keep every vertex (straight
//! edges one segment, curved edges subdivided, [`LOFT_CURVE_SEGMENTS`] over
//! the whole curved length). A dynamic program walks a monotone ruling path
//! between them, one triangle per step, minimising the crease between
//! consecutive triangles and the tangent-plane twist on smooth-smooth
//! rulings. The resulting strip, offset along each ruling's normal, is the
//! folded body; unrolled triangle by triangle at the K-factor neutral
//! surface it is the flat pattern.

use ironstream::prelude::*;

type P2 = [f64; 2];

/// Segments spent on the curved edges of a profile.
pub const LOFT_CURVE_SEGMENTS: usize = 96;
const LOFT_MAX_CREASE_DEG: f64 = 6.0;
const LOFT_MAX_TWIST_DEG: f64 = 4.0;

/// One profile edge, parametrised on [0, 1] (world coordinates).
pub enum Edge {
    Line(Pnt, Pnt),
    /// center, x-axis (unit, toward the start point) and y-axis (unit,
    /// in-plane, toward increasing angle), radius, sweep (radians, > 0)
    Arc {
        c: Pnt,
        ex: Pnt,
        ey: Pnt,
        r: f64,
        sweep: f64,
    },
}

impl Edge {
    fn at(&self, u: f64) -> Pnt {
        match self {
            Edge::Line(a, b) => *a + (*b - *a) * u,
            Edge::Arc { c, ex, ey, r, sweep } => {
                let t = sweep * u;
                *c + *ex * (r * t.cos()) + *ey * (r * t.sin())
            }
        }
    }
    fn length(&self) -> f64 {
        match self {
            Edge::Line(a, b) => a.distance(*b),
            Edge::Arc { r, sweep, .. } => r * sweep,
        }
    }
    fn is_line(&self) -> bool {
        matches!(self, Edge::Line(..))
    }
}

/// A profile polyline with the tangent cone at every sample.
#[derive(Clone)]
pub struct Samples {
    pts: Vec<Pnt>,
    tin: Vec<Pnt>,
    tout: Vec<Pnt>,
}

/// One ruling: endpoints on each profile plus the unit strip normal.
#[derive(Clone, Copy, Debug)]
pub struct Ruling {
    pub a: Pnt,
    pub b: Pnt,
    pub n: Pnt,
}

pub struct Development {
    pub rulings: Vec<Ruling>,
    pub failure: Option<String>,
}

fn unit(a: Pnt) -> Pnt {
    let l = a.norm();
    if l < 1e-12 {
        Pnt::new(0.0, 0.0, 0.0)
    } else {
        a * (1.0 / l)
    }
}

/// Sample a wire (edges in wire order) keeping every vertex.
pub fn sample_profile(edges: &[Edge]) -> Result<Samples, String> {
    if edges.is_empty() {
        return Err("develop: empty profile".into());
    }
    let curved_len: f64 = edges
        .iter()
        .filter(|e| !e.is_line())
        .map(|e| e.length())
        .sum::<f64>();
    let curved_len = if curved_len > 0.0 { curved_len } else { 1.0 };
    let (mut pts, mut tin, mut tout) = (Vec::new(), Vec::new(), Vec::new());
    let mut prev_end: Option<Pnt> = None;
    for (k, edge) in edges.iter().enumerate() {
        let s = edge.at(0.0);
        let e = edge.at(1.0);
        let reversed = if let Some(pe) = prev_end {
            e.distance(pe) < s.distance(pe)
        } else if edges.len() > 1 {
            let n0 = edges[1].at(0.0);
            let n1 = edges[1].at(1.0);
            s.distance(n0).min(s.distance(n1)) < e.distance(n0).min(e.distance(n1))
        } else {
            false
        };
        let at = |u: f64| edge.at(if reversed { 1.0 - u } else { u });
        let segs = if edge.is_line() {
            1
        } else {
            ((LOFT_CURVE_SEGMENTS as f64 * edge.length() / curved_len).ceil() as usize).max(2)
        };
        let tangent = |u: f64| {
            let h = 1e-4;
            unit(at((u + h).min(1.0)) - at((u - h).max(0.0)))
        };
        for i in 0..=segs {
            let u = i as f64 / segs as f64;
            let t = tangent(u);
            if i == 0 && k > 0 {
                *tout.last_mut().unwrap() = t;
                continue;
            }
            pts.push(at(u));
            tin.push(t);
            tout.push(t);
        }
        prev_end = Some(at(1.0));
    }
    Ok(Samples { pts, tin, tout })
}

fn reverse_profile(p: &Samples) -> Samples {
    Samples {
        pts: p.pts.iter().rev().copied().collect(),
        tin: p.tout.iter().rev().map(|t| *t * -1.0).collect(),
        tout: p.tin.iter().rev().map(|t| *t * -1.0).collect(),
    }
}

fn is_smooth(p: &Samples, i: usize) -> bool {
    let smooth_cos = (1.0f64).to_radians().cos();
    i > 0 && i + 1 < p.pts.len() && p.tin[i].dot(p.tout[i]) > smooth_cos
}

fn ruling_twist(a: &Samples, i: usize, b: &Samples, j: usize) -> f64 {
    if !is_smooth(a, i) || !is_smooth(b, j) {
        return 0.0;
    }
    let u = unit(b.pts[j] - a.pts[i]);
    let plane = a.tout[i].cross(u);
    let s = plane.norm();
    if s < 1e-6 {
        return 0.0;
    }
    b.tout[j].dot(plane).abs() / s
}

fn step_normal(a: &[Pnt], b: &[Pnt], i: usize, j: usize, i2: usize, j2: usize) -> Pnt {
    let step = (a[i2] - a[i]) + (b[j2] - b[j]);
    step.cross(b[j] - a[i])
}

fn angle_between(n1: Pnt, n2: Pnt) -> f64 {
    let (l1, l2) = (n1.norm(), n2.norm());
    if l1 < 1e-12 || l2 < 1e-12 {
        return 0.0;
    }
    (n1.dot(n2) / (l1 * l2)).clamp(-1.0, 1.0).acos()
}

/// The developable ruling strip between two profiles (develop.ts
/// `developableRulings`).
pub fn developable_rulings(start: &Samples, end_in: &Samples) -> Result<Development, String> {
    let sa = &start.pts;
    let eb = &end_in.pts;
    let same = sa[0].distance(eb[0]) + sa[sa.len() - 1].distance(eb[eb.len() - 1]);
    let flipped = sa[0].distance(eb[eb.len() - 1]) + sa[sa.len() - 1].distance(eb[0]);
    let big_a = start.clone();
    let big_b = if flipped < same {
        reverse_profile(end_in)
    } else {
        end_in.clone()
    };
    let (a, b) = (&big_a.pts, &big_b.pts);
    if a.len() < 2 || b.len() < 2 {
        return Err("develop: each profile needs at least two points".into());
    }
    let (n, m) = (a.len() - 1, b.len() - 1);
    let span = a
        .iter()
        .map(|p| p.distance(a[0]))
        .chain(b.iter().map(|p| p.distance(b[0])))
        .fold(1e-9f64, f64::max);
    let idx = |i: usize, j: usize, d: usize| 2 * (i * (m + 1) + j) + d;
    let size = 2 * (n + 1) * (m + 1);
    let mut cost = vec![f64::INFINITY; size];
    let mut from = vec![-1i32; size];
    let twist_cost = |i: usize, j: usize| {
        let s = ruling_twist(&big_a, i, &big_b, j);
        let l = a[i].distance(b[j]) / span;
        s * s + 1e-6 * l * l
    };
    let prev_of = |i: usize, j: usize, d: usize| -> Option<(usize, usize)> {
        if d == 0 {
            i.checked_sub(1).map(|pi| (pi, j))
        } else {
            j.checked_sub(1).map(|pj| (i, pj))
        }
    };
    for i in 0..=n {
        for j in 0..=m {
            if i == 0 && j == 0 {
                continue;
            }
            for d in 0..2 {
                let Some((pi, pj)) = prev_of(i, j, d) else {
                    continue;
                };
                let here = step_normal(a, b, pi, pj, i, j);
                let mut best = f64::INFINITY;
                let mut arg = -1i32;
                if pi == 0 && pj == 0 {
                    best = twist_cost(0, 0);
                } else {
                    for pd in 0..2 {
                        let c = cost[idx(pi, pj, pd)];
                        if !c.is_finite() {
                            continue;
                        }
                        let (qi, qj) = prev_of(pi, pj, pd).unwrap();
                        let crease = angle_between(step_normal(a, b, qi, qj, pi, pj), here);
                        let total = c + crease * crease;
                        if total < best {
                            best = total;
                            arg = pd as i32;
                        }
                    }
                }
                cost[idx(i, j, d)] = best + twist_cost(i, j);
                from[idx(i, j, d)] = arg;
            }
        }
    }
    let mut d = if cost[idx(n, m, 0)] <= cost[idx(n, m, 1)] {
        0
    } else {
        1
    };
    let mut path = vec![(n, m)];
    let (mut i, mut j) = (n, m);
    while i > 0 || j > 0 {
        let pd = from[idx(i, j, d)];
        let (pi, pj) = prev_of(i, j, d).ok_or("develop: broken ruling path")?;
        i = pi;
        j = pj;
        path.push((i, j));
        if pd < 0 && (i > 0 || j > 0) {
            return Err("develop: broken ruling path".into());
        }
        d = pd.max(0) as usize;
    }
    path.reverse();

    let tri_n: Vec<Pnt> = path
        .windows(2)
        .map(|w| unit(step_normal(a, b, w[0].0, w[0].1, w[1].0, w[1].1)))
        .collect();
    let mut max_crease = 0.0f64;
    for k in 0..tri_n.len().saturating_sub(1) {
        max_crease = max_crease.max(angle_between(tri_n[k], tri_n[k + 1]));
    }
    let max_twist = path
        .iter()
        .map(|&(pi, pj)| ruling_twist(&big_a, pi, &big_b, pj).min(1.0).asin())
        .fold(0.0f64, f64::max);
    let last_t = tri_n.len() - 1;
    let mut normals: Vec<Pnt> = (0..path.len())
        .map(|k| unit(tri_n[k.saturating_sub(1)] + tri_n[k.min(last_t)]))
        .collect();
    let mids: Vec<Pnt> = path.iter().map(|&(pi, pj)| (a[pi] + b[pj]) * 0.5).collect();
    let c = mids
        .iter()
        .fold(Pnt::new(0.0, 0.0, 0.0), |s, p| s + *p)
        * (1.0 / mids.len() as f64);
    let side: f64 = normals
        .iter()
        .zip(&mids)
        .map(|(nk, mk)| nk.dot(*mk - c))
        .sum();
    if side < 0.0 {
        normals = normals.into_iter().map(|v| v * -1.0).collect();
    }
    let rulings = path
        .iter()
        .zip(&normals)
        .map(|(&(pi, pj), nk)| Ruling {
            a: a[pi],
            b: b[pj],
            n: *nk,
        })
        .collect();

    let turn = |p: &Samples| {
        let mut mx = 0.0f64;
        for k in 0..p.pts.len() - 1 {
            if is_smooth(p, k) || is_smooth(p, k + 1) {
                mx = mx.max(angle_between(p.tout[k], p.tin[k + 1]));
            }
        }
        mx
    };
    let slack = 2.5 * turn(&big_a).max(turn(&big_b)).to_degrees();
    let twist_limit = LOFT_MAX_TWIST_DEG.max(slack);
    let crease_limit = LOFT_MAX_CREASE_DEG.max(slack);
    let failure = if max_twist.to_degrees() > twist_limit {
        Some(format!(
            "the profiles' tangents leave the sheet's tangent plane by {:.1}° (limit {twist_limit:.1}°): \
             the transition twists, so it cannot be formed from a flat blank without stretching",
            max_twist.to_degrees()
        ))
    } else if max_crease.to_degrees() > crease_limit {
        Some(format!(
            "no smooth developable sheet joins the profiles — the best ruling layout creases {:.1}° \
             (limit {crease_limit:.1}°); the profiles are twisted relative to each other",
            max_crease.to_degrees()
        ))
    } else {
        None
    };
    Ok(Development { rulings, failure })
}

/// Rows of the strip offset by `d` along each ruling's normal.
pub fn offset_rulings(rulings: &[Ruling], d: f64) -> (Vec<Pnt>, Vec<Pnt>) {
    (
        rulings.iter().map(|r| r.a + r.n * d).collect(),
        rulings.iter().map(|r| r.b + r.n * d).collect(),
    )
}

fn apex(p: P2, q: P2, dp: f64, dq: f64) -> P2 {
    let (ux, uy) = (q[0] - p[0], q[1] - p[1]);
    let l = {
        let l = ux.hypot(uy);
        if l > 0.0 {
            l
        } else {
            1e-12
        }
    };
    let ex = [ux / l, uy / l];
    let ey = [-ex[1], ex[0]];
    let a = (dp * dp - dq * dq + l * l) / (2.0 * l);
    let h = (dp * dp - a * a).max(0.0).sqrt();
    [p[0] + a * ex[0] + h * ey[0], p[1] + a * ex[1] + h * ey[1]]
}

/// Flat outline of the ruled strip between matched rows A and B (true
/// triangle side lengths): A'0..A'n, B'n..B'0.
pub fn develop_ruled(a: &[Pnt], b: &[Pnt]) -> Vec<P2> {
    let n = a.len();
    let mut a2: Vec<P2> = vec![[0.0, 0.0]];
    let mut b2: Vec<P2> = vec![[a[0].distance(b[0]), 0.0]];
    for i in 0..n - 1 {
        let na = apex(a2[i], b2[i], a[i].distance(a[i + 1]), b[i].distance(a[i + 1]));
        a2.push(na);
        let nb = apex(a2[i + 1], b2[i], a[i + 1].distance(b[i + 1]), b[i].distance(b[i + 1]));
        b2.push(nb);
    }
    a2.extend(b2.into_iter().rev());
    a2
}

/// Polygon faces of a (possibly degenerate) quad, as triangles.
fn quad_tris(p: [Pnt; 4], m: &mut TriMesh) {
    let mut q: Vec<Pnt> = Vec::with_capacity(4);
    for v in p {
        if q.last().is_none_or(|l: &Pnt| l.distance(v) > 1e-7) {
            q.push(v);
        }
    }
    while q.len() > 1 && q[0].distance(q[q.len() - 1]) <= 1e-7 {
        q.pop();
    }
    if q.len() < 3 {
        return;
    }
    m.push_triangle(q[0], q[1], q[2]);
    if q.len() == 4 {
        m.push_triangle(q[0], q[2], q[3]);
    }
}

/// The folded solid: the strip thickened by `t` along the ruling normals
/// (loftedSheet.ts `buildLoftedSheetSolid`).
pub fn lofted_sheet_solid(rulings: &[Ruling], t: f64) -> Solid {
    let a: Vec<Pnt> = rulings.iter().map(|r| r.a).collect();
    let b: Vec<Pnt> = rulings.iter().map(|r| r.b).collect();
    let (oa, ob) = offset_rulings(rulings, t);
    let last = rulings.len() - 1;
    let mut m = TriMesh::new();
    quad_tris([a[0], b[0], ob[0], oa[0]], &mut m);
    quad_tris([a[last], oa[last], ob[last], b[last]], &mut m);
    for k in 0..last {
        quad_tris([a[k], a[k + 1], b[k + 1], b[k]], &mut m);
        quad_tris([oa[k], ob[k], ob[k + 1], oa[k + 1]], &mut m);
        quad_tris([a[k], oa[k], oa[k + 1], a[k + 1]], &mut m);
        quad_tris([b[k], b[k + 1], ob[k + 1], ob[k]], &mut m);
    }
    crate::features::solid_from_tris(m)
}
