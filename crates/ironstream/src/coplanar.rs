//! Post-boolean mesh cleanup: re-merge coplanar fragments.
//!
//! The BSP boolean cuts every boundary polygon along the other solid's
//! partition planes, so one input triangle often leaves as dozens of coplanar
//! slivers. OCCT's mesher works from exact faces and never has them. This pass
//! groups edge-connected coplanar triangles, walks each group's boundary,
//! drops boundary vertices that are collinear and used by no triangle outside
//! the group (so no crack can open), and re-triangulates the region with
//! earcut. Groups that cannot be re-triangulated exactly keep their triangles.

use crate::edge_table::{ends, EdgeTable};
use crate::gp::Pnt;
use crate::mesh::TriMesh;

fn find(p: &mut [usize], mut x: usize) -> usize {
    while p[x] != x {
        p[x] = p[p[x]];
        x = p[x];
    }
    x
}

/// Merge coplanar fragments of a welded mesh (vertex indices must be shared).
pub fn merge_coplanar(m: &TriMesh) -> TriMesh {
    let nt = m.tris.len();
    if nt < 4 {
        return m.clone();
    }
    let bb = m.bbox();
    let scale = (0..3).map(|k| bb.max[k] - bb.min[k]).fold(1.0f64, f64::max);
    let d_tol = 1e-7 * scale;
    // per-triangle plane
    let mut planes: Vec<Option<(Pnt, f64, f64)>> = Vec::with_capacity(nt);
    for t in &m.tris {
        let (a, b, c) = (m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
        let n = (b - a).cross(c - a);
        let area2 = n.norm();
        if area2 < 1e-14 * scale * scale {
            planes.push(None);
        } else {
            let n = n * (1.0 / area2);
            planes.push(Some((n, n.dot(a), area2)));
        }
    }
    let edges = EdgeTable::new(&m.tris, m.verts.len());
    let mut parent: Vec<usize> = (0..nt).collect();
    for hs in edges.iter() {
        let &[h0, h1] = hs else { continue };
        let (i, j) = (h0 as usize / 3, h1 as usize / 3);
        if let (Some((ni, di, _)), Some((nj, dj, _))) = (planes[i], planes[j]) {
            if ni.dot(nj) > 1.0 - 1e-10 && (di - dj).abs() < d_tol {
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                if ri != rj {
                    parent[ri] = rj;
                }
            }
        }
    }
    // Groups in order of their first triangle: iterating a hash map here made
    // the output triangle order (and so every later BSP split) vary from run
    // to run, giving different meshes for the same input.
    let mut group_of = vec![usize::MAX; nt];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for i in 0..nt {
        let r = find(&mut parent, i);
        if group_of[r] == usize::MAX {
            group_of[r] = groups.len();
            groups.push(Vec::new());
        }
        groups[group_of[r]].push(i);
    }
    // vertex -> number of triangles using it
    let mut vuse = vec![0usize; m.verts.len()];
    for t in &m.tris {
        for &v in t {
            vuse[v] += 1;
        }
    }

    // vertices that exactly two coplanar groups share: a collinear one is a
    // clipper leftover on the straight edge between two faces, and both
    // faces may drop it (whatever one face keeps, the final conform splits
    // the other at)
    let mut touch: Vec<(usize, usize, u8)> = vec![(usize::MAX, usize::MAX, 0); m.verts.len()];
    for (gi, g) in groups.iter().enumerate() {
        for &ti in g {
            for &v in &m.tris[ti] {
                let e = &mut touch[v];
                if e.0 == gi || e.1 == gi {
                    continue;
                }
                match e.2 {
                    0 => *e = (gi, usize::MAX, 1),
                    1 => *e = (e.0, gi, 2),
                    _ => e.2 = 3,
                }
            }
        }
    }
    // ...and only where it is straight in both: every group-boundary edge at
    // the vertex runs along one line. A vertex one face still needs as a
    // corner stays, so no face is left with a T-junction to repair (repairs
    // there let later cuts leak tool points through near-coincident faces).
    let mut tri_group = vec![0usize; nt];
    for (gi, g) in groups.iter().enumerate() {
        for &ti in g {
            tri_group[ti] = gi;
        }
    }
    // Per half-edge, among the triangles on its edge: does the last one that
    // runs the other way lie in the same group (`inner`), does any (`paired`),
    // does another of the same group run the same way (`doubled`)?
    let mut flags = vec![HalfEdge::default(); nt * 3];
    for hs in edges.iter() {
        for &h in hs {
            let from = ends(&m.tris, h).0;
            let group = tri_group[h as usize / 3];
            let f = &mut flags[h as usize];
            for &o in hs {
                let same_group = tri_group[o as usize / 3] == group;
                if ends(&m.tris, o).0 != from {
                    f.inner = same_group;
                    f.paired |= same_group;
                } else if o != h && same_group {
                    f.doubled = true;
                }
            }
        }
    }
    let mut dir_at: Vec<Option<Pnt>> = vec![None; m.verts.len()];
    let mut straight = vec![true; m.verts.len()];
    for (ti, t) in m.tris.iter().enumerate() {
        for k in 0..3 {
            let (x, y) = (t[k], t[(k + 1) % 3]);
            if flags[3 * ti + k].inner {
                continue;
            }
            let d = m.verts[y] - m.verts[x];
            for v in [x, y] {
                match dir_at[v] {
                    None => dir_at[v] = Some(d),
                    Some(d0) => {
                        if d0.cross(d).norm() > 1e-9 * d0.norm() * d.norm() {
                            straight[v] = false;
                        }
                    }
                }
            }
        }
    }
    let mut shared2: Vec<bool> = touch
        .iter()
        .zip(&straight)
        .map(|(e, &st)| e.2 == 2 && st)
        .collect();
    // Both faces have to drop a shared vertex: when only one does (the other
    // is too small to merge, or cannot be re-triangulated) it would hang on
    // the first one's edge. Such vertices stay, and the faces that dropped
    // them are done again.
    let mut scratch = Scratch::new(m.verts.len());
    let mut merged: Vec<Option<Vec<[usize; 3]>>> = vec![None; groups.len()];
    let mut dropped: Vec<Vec<usize>> = vec![Vec::new(); groups.len()];
    let mut dropped_by = vec![0u8; m.verts.len()];
    // the last re-triangulation (counted by `turn`) that used the vertex
    let mut kept = vec![0usize; m.verts.len()];
    let mut turn = 0;
    let mut todo: Vec<usize> = (0..groups.len())
        .filter(|&gi| groups[gi].len() >= 3 && planes[groups[gi][0]].is_some())
        .collect();
    while !todo.is_empty() {
        for &gi in &todo {
            let g = &groups[gi];
            for v in std::mem::take(&mut dropped[gi]) {
                dropped_by[v] -= 1;
            }
            let n = planes[g[0]].unwrap().0;
            merged[gi] = retriangulate(m, g, n, &vuse, &shared2, &flags, &mut scratch)
                .filter(|tris| tris.len() < g.len());
            scratch.clear(m, g);
            let Some(tris) = &merged[gi] else { continue };
            turn += 1;
            for &v in tris.iter().flatten() {
                kept[v] = turn;
            }
            for &v in g.iter().flat_map(|&ti| &m.tris[ti]) {
                if shared2[v] && kept[v] != turn {
                    kept[v] = turn; // count it once
                    dropped_by[v] += 1;
                    dropped[gi].push(v);
                }
            }
        }
        todo = (0..groups.len())
            .filter(|&gi| dropped[gi].iter().any(|&v| dropped_by[v] == 1))
            .collect();
        for &v in todo.iter().flat_map(|&gi| &dropped[gi]) {
            if dropped_by[v] == 1 {
                shared2[v] = false;
            }
        }
    }
    let mut out = TriMesh {
        verts: m.verts.clone(),
        tris: Vec::with_capacity(nt),
    };
    for (g, merged) in groups.iter().zip(merged) {
        match merged {
            Some(tris) => out.tris.extend(tris),
            None => out.tris.extend(g.iter().map(|&i| m.tris[i])),
        }
    }
    compact(out)
}

/// What `merge_coplanar` knows of the edge a triangle corner starts.
#[derive(Clone, Copy, Default)]
struct HalfEdge {
    inner: bool,
    paired: bool,
    doubled: bool,
}

/// Per-vertex tables of the group being re-triangulated, reused between
/// groups: a mesh has thousands of them, most a few triangles large.
struct Scratch {
    /// How many corners of the group's triangles are at the vertex.
    own_use: Vec<u32>,
    /// The next vertex along the group's boundary (`usize::MAX`: not on it).
    next: Vec<usize>,
    seen: Vec<bool>,
}

impl Scratch {
    fn new(n_verts: usize) -> Scratch {
        Scratch {
            own_use: vec![0; n_verts],
            next: vec![usize::MAX; n_verts],
            seen: vec![false; n_verts],
        }
    }

    fn clear(&mut self, m: &TriMesh, g: &[usize]) {
        for &ti in g {
            for &v in &m.tris[ti] {
                self.own_use[v] = 0;
                self.next[v] = usize::MAX;
                self.seen[v] = false;
            }
        }
    }
}

/// Drop vertices no triangle references any more.
fn compact(m: TriMesh) -> TriMesh {
    let mut map = vec![usize::MAX; m.verts.len()];
    let mut verts = Vec::new();
    let mut tris = Vec::with_capacity(m.tris.len());
    for t in &m.tris {
        let mut nt = [0usize; 3];
        for k in 0..3 {
            let v = t[k];
            if map[v] == usize::MAX {
                map[v] = verts.len();
                verts.push(m.verts[v]);
            }
            nt[k] = map[v];
        }
        tris.push(nt);
    }
    TriMesh { verts, tris }
}

/// Drop the vertices of a closed loop that lie on the line between their
/// neighbours, first index first, where `may_drop` allows it.
///
/// A drop only changes the two neighbours, so the scan steps back one vertex
/// instead of starting over: starting over is quadratic, and the rim of a
/// plate with a thousand holes has tens of thousands of these vertices.
fn drop_collinear(
    lp: &mut Vec<usize>,
    p2: &impl Fn(usize) -> [f64; 2],
    may_drop: impl Fn(usize) -> bool,
) {
    let mut i = 0;
    while i < lp.len() && lp.len() > 3 {
        let k = lp.len();
        let (a, b, c) = (lp[(i + k - 1) % k], lp[i], lp[(i + 1) % k]);
        if !may_drop(b) {
            i += 1;
            continue;
        }
        let (pa, pb, pc) = (p2(a), p2(b), p2(c));
        let cr = (pb[0] - pa[0]) * (pc[1] - pa[1]) - (pb[1] - pa[1]) * (pc[0] - pa[0]);
        let len = ((pc[0] - pa[0]).powi(2) + (pc[1] - pa[1]).powi(2)).sqrt();
        if cr.abs() > 1e-9 * len * len.max(1.0) {
            i += 1;
            continue;
        }
        lp.remove(i);
        // the last vertex is also a neighbour of the first
        i = if i + 1 == k { 0 } else { i.saturating_sub(1) };
    }
}

fn retriangulate(
    m: &TriMesh,
    g: &[usize],
    n: Pnt,
    vuse: &[usize],
    shared2: &[bool],
    flags: &[HalfEdge],
    scratch: &mut Scratch,
) -> Option<Vec<[usize; 3]>> {
    let Scratch {
        own_use,
        next,
        seen,
    } = scratch;
    // boundary = the group's half-edges with no reverse twin in the group
    let mut starts: Vec<usize> = Vec::new();
    for &ti in g {
        let t = m.tris[ti];
        for k in 0..3 {
            own_use[t[k]] += 1;
            let f = flags[3 * ti + k];
            if f.doubled {
                return None;
            }
            if !f.paired {
                if next[t[k]] != usize::MAX {
                    return None; // pinch vertex: leave the group alone
                }
                next[t[k]] = t[(k + 1) % 3];
                starts.push(t[k]);
            }
        }
    }
    if starts.is_empty() {
        return None;
    }
    // chain loops
    let mut loops: Vec<Vec<usize>> = Vec::new();
    starts.sort_unstable();
    for s in starts {
        if seen[s] {
            continue;
        }
        let mut lp = vec![s];
        seen[s] = true;
        let mut cur = next[s];
        while cur != s {
            if cur == usize::MAX || seen[cur] {
                return None;
            }
            seen[cur] = true;
            lp.push(cur);
            cur = next[cur];
        }
        loops.push(lp);
    }
    // plane basis
    let u = n.any_perpendicular().normalized();
    let v = n.cross(u);
    let p2 = |i: usize| -> [f64; 2] {
        let p = m.verts[i];
        [p.dot(u), p.dot(v)]
    };
    // drop collinear boundary vertices nobody outside the group uses
    for lp in loops.iter_mut() {
        drop_collinear(lp, &p2, |b| vuse[b] == own_use[b] as usize || shared2[b]);
    }
    // outer loop = largest |area|; the others are holes of this connected region
    let area = |lp: &[usize]| -> f64 {
        let mut s = 0.0;
        for i in 0..lp.len() {
            let (a, b) = (p2(lp[i]), p2(lp[(i + 1) % lp.len()]));
            s += a[0] * b[1] - b[0] * a[1];
        }
        0.5 * s
    };
    loops.sort_by(|a, b| {
        area(b)
            .abs()
            .partial_cmp(&area(a).abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut flat: Vec<[f64; 2]> = Vec::new();
    let mut ids: Vec<usize> = Vec::new();
    let mut hole_starts = Vec::new();
    for (k, lp) in loops.iter().enumerate() {
        if k > 0 {
            hole_starts.push(flat.len());
        }
        for &i in lp {
            flat.push(p2(i));
            ids.push(i);
        }
    }
    let tris = crate::earcut::earcut(&flat, &hole_starts);
    // exactness guard: same area as the group
    let want: f64 = g
        .iter()
        .map(|&ti| {
            let t = m.tris[ti];
            (m.verts[t[1]] - m.verts[t[0]])
                .cross(m.verts[t[2]] - m.verts[t[0]])
                .norm()
                * 0.5
        })
        .sum();
    let got: f64 = tris
        .iter()
        .map(|t| {
            let (a, b, c) = (flat[t[0]], flat[t[1]], flat[t[2]]);
            ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() * 0.5
        })
        .sum();
    if (got - want).abs() > 1e-6 * want.max(1e-12) {
        return None;
    }
    // earcut winds all its triangles one way. Turn them together: the area of
    // a triangle whose corners are in line is rounding noise, and its sign
    // says nothing about which way round it goes.
    let turned: f64 = tris
        .iter()
        .map(|t| {
            let (a, b, c) = (flat[t[0]], flat[t[1]], flat[t[2]]);
            (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
        })
        .sum();
    Some(
        tris.into_iter()
            .map(|t| {
                let (a, b, c) = (ids[t[0]], ids[t[1]], ids[t[2]]);
                if turned >= 0.0 {
                    [a, b, c]
                } else {
                    [a, c, b]
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brep_algo_api::{cut, fuse};
    use crate::brep_prim_api::{make_box, make_cylinder, MeshParams};

    /// What `drop_collinear` replaces: start over after every drop.
    fn drop_collinear_from_the_start(
        lp: &mut Vec<usize>,
        p2: &impl Fn(usize) -> [f64; 2],
        may_drop: impl Fn(usize) -> bool,
    ) {
        'again: while lp.len() > 3 {
            let k = lp.len();
            for i in 0..k {
                let (a, b, c) = (p2(lp[(i + k - 1) % k]), p2(lp[i]), p2(lp[(i + 1) % k]));
                let cr = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
                let len = ((c[0] - a[0]).powi(2) + (c[1] - a[1]).powi(2)).sqrt();
                if may_drop(lp[i]) && cr.abs() <= 1e-9 * len * len.max(1.0) {
                    lp.remove(i);
                    continue 'again;
                }
            }
            return;
        }
    }

    #[test]
    fn stepping_back_drops_the_same_vertices_as_starting_over() {
        let mut seed = 7u64;
        let mut rnd = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for case in 0..400 {
            // walks on a small grid: many collinear runs, some across the
            // loop's end, some folding back, some vertices pinned
            let n = 3 + rnd(40) as usize;
            let mut at = [0.0f64, 0.0];
            let pts: Vec<[f64; 2]> = (0..n)
                .map(|_| {
                    let step = [[1.0, 0.0], [0.0, 1.0], [-1.0, 0.0], [1.0, 0.0]][rnd(4) as usize];
                    at = [at[0] + step[0], at[1] + step[1]];
                    at
                })
                .collect();
            let pinned: Vec<bool> = (0..n).map(|_| rnd(5) == 0).collect();
            let p2 = |i: usize| pts[i];
            let (mut a, mut b): (Vec<usize>, Vec<usize>) = ((0..n).collect(), (0..n).collect());
            drop_collinear(&mut a, &p2, |i| !pinned[i]);
            drop_collinear_from_the_start(&mut b, &p2, |i| !pinned[i]);
            assert_eq!(a, b, "case {case}: {pts:?}");
        }
    }

    #[test]
    fn merging_keeps_volume_and_shrinks_mesh() {
        let a = make_box(Pnt::new(-5.0, -5.0, 0.0), 10.0, 10.0, 10.0);
        let mut c = make_cylinder(2.0, 20.0, MeshParams::default());
        c.transform(&crate::gp::Trsf::translation(Pnt::new(0.0, 0.0, -5.0)));
        let raw = crate::bsp::subtract(a.mesh(), c.mesh(), crate::bsp::PLANE_EPS).welded(1e-6);
        let merged = merge_coplanar(&raw);
        assert!((merged.volume() - raw.volume()).abs() < 1e-6 * raw.volume());
        assert!(merged.tris.len() <= raw.tris.len());
        let u = fuse(
            &cut(&a, &c),
            &make_box(Pnt::new(4.0, -1.0, 2.0), 3.0, 2.0, 2.0),
        );
        assert!(u.volume() > 0.0);
    }
}
