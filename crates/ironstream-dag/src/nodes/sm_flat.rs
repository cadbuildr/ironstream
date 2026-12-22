//! Flat outlines of a flange next to its bends.
//!
//! A flange record keeps the outline it was drawn with, up to the selected
//! edge. The folded body ends that flange earlier, at the bend tangent: the
//! bend takes the last `setback` of it (r + t for a 90° material-inside
//! flange). In the flat pattern the bend-allowance strip replaces that zone, so
//! the outline has to end at the tangent too, or the pattern is a setback too
//! long at every bend.
//!
//! The setback is read off the bend itself: the distance, in the parent's
//! plane, from the parent edge to the bend axis. That holds for every flange
//! position and angle, and is 0 for bends recorded at their tangent (contour
//! flanges).
//!
//! Port of kernel-replicad's `nodes/sheetmetal/flatOutline.ts`, step for step,
//! so both kernels write the same DXF.

type P2 = [f64; 2];

/// Points closer than this (mm) are the same point.
const POINT_TOLERANCE: f64 = 1e-7;
/// Loops with less area than this (mm²) are leftovers of the cut.
const AREA_TOLERANCE: f64 = 1e-6;
/// How far (mm) a sketched bend's knife runs past its line (as in the 3D cut).
const KNIFE_OVERSHOOT: f64 = 2.0;

/// Where a bend meets its parent flange, in the parent's local 2D frame.
#[derive(Clone, Debug)]
pub struct BendLine {
    /// The parent edge the bend was made on.
    pub edge: [P2; 2],
    /// Unit normal of the edge, into the parent's material.
    pub inward: P2,
    /// Distance from the edge back to the bend tangent.
    pub setback: f64,
    /// The bend tangent: `edge` moved `setback` inward.
    pub fold: [P2; 2],
    /// A point of the parent's side of `fold`.
    pub inside: P2,
    /// The edge is a line across the sheet (sketched bend), not on its outline.
    pub interior: bool,
}

/// `side`: which side of `edge` has material (+1 left, -1 right, 0 both);
/// `centroid` of the parent outline; `axis`: a point of the bend axis,
/// projected on the parent's plane.
pub fn bend_line(side: i32, centroid: Option<P2>, edge: [P2; 2], axis: P2) -> BendLine {
    let [a, b] = edge;
    let mut len = (b[0] - a[0]).hypot(b[1] - a[1]);
    if len == 0.0 {
        len = 1.0;
    }
    let left = [-(b[1] - a[1]) / len, (b[0] - a[0]) / len];
    let height = |p: P2| (p[0] - a[0]) * left[0] + (p[1] - a[1]) * left[1];
    let sign = if side != 0 {
        side as f64
    } else {
        // Material on both sides: the axis stands over the side that stays.
        let d = height(axis);
        let reference = if d.abs() > POINT_TOLERANCE {
            d
        } else {
            centroid.map_or(1.0, height)
        };
        if reference < 0.0 {
            -1.0
        } else {
            1.0
        }
    };
    let inward = [left[0] * sign, left[1] * sign];
    let reach = (axis[0] - a[0]) * inward[0] + (axis[1] - a[1]) * inward[1];
    let setback = if reach > POINT_TOLERANCE { reach } else { 0.0 };
    let shift = |p: P2, d: f64| [p[0] + inward[0] * d, p[1] + inward[1] * d];
    let fold = [shift(a, setback), shift(b, setback)];
    let inside = shift(
        [
            (fold[0][0] + fold[1][0]) / 2.0,
            (fold[0][1] + fold[1][1]) / 2.0,
        ],
        1.0,
    );
    BendLine {
        edge,
        inward,
        setback,
        fold,
        inside,
        interior: side == 0,
    }
}

/// The outline cut back to the tangent of each bend: usually one polygon, more
/// when a gap leaves an ear beside a bend.
pub fn outline_to_bends(outline: &[P2], lines: &[BendLine]) -> Vec<Vec<P2>> {
    lines.iter().fold(vec![outline.to_vec()], |polys, line| {
        polys.iter().flat_map(|p| cut_at_bend(p, line)).collect()
    })
}

fn cut_at_bend(poly: &[P2], line: &BendLine) -> Vec<Vec<P2>> {
    let (n, setback) = (line.inward, line.setback);
    if setback == 0.0 || poly.len() < 3 {
        return vec![poly.to_vec()];
    }
    let [a, b] = line.edge;
    let length = (b[0] - a[0]).hypot(b[1] - a[1]);
    if length < POINT_TOLERANCE {
        return vec![poly.to_vec()];
    }
    let u = [(b[0] - a[0]) / length, (b[1] - a[1]) / length];
    // Edge frame: s along the edge, h into the material.
    let at = |s: f64, h: f64| [a[0] + u[0] * s + n[0] * h, a[1] + u[1] * s + n[1] * h];
    let local: Vec<P2> = poly
        .iter()
        .map(|p| {
            let d = [p[0] - a[0], p[1] - a[1]];
            [d[0] * u[0] + d[1] * u[1], d[0] * n[0] + d[1] * n[1]]
        })
        .collect();

    if line.interior {
        // The whole panel past the line folds; leave a sheet wider than the
        // line alone.
        let clear = local.iter().all(|[s, h]| {
            *h >= setback || (*s >= -KNIFE_OVERSHOOT && *s <= length + KNIFE_OVERSHOOT)
        });
        return vec![if clear {
            keep_above(poly, &local, setback)
        } else {
            poly.to_vec()
        }];
    }

    let mut path: Vec<P2> = Vec::with_capacity(poly.len() + 4);
    for i in 0..poly.len() {
        let j = (i + 1) % poly.len();
        path.push(poly[i]);
        let ([s0, h0], [s1, h1]) = (local[i], local[j]);
        if h0.abs() > 1e-4 || h1.abs() > 1e-4 {
            continue;
        }
        let from = s0.max(0.0).min(length);
        let to = s1.max(0.0).min(length);
        if (to - from).abs() < POINT_TOLERANCE {
            continue;
        }
        // Detour around the bend zone. Where the zone sticks out of the outline
        // the detour turns the other way round, and simple_loops drops it.
        path.extend([
            at(from, 0.0),
            at(from, setback),
            at(to, setback),
            at(to, 0.0),
        ]);
    }
    let sign = if signed_area(poly) < 0.0 { -1.0 } else { 1.0 };
    simple_loops(&path, sign)
}

/// The part of `poly` with h >= `height` (Sutherland–Hodgman).
fn keep_above(poly: &[P2], local: &[P2], height: f64) -> Vec<P2> {
    let mut out = Vec::with_capacity(poly.len() + 1);
    for i in 0..poly.len() {
        let j = (i + 1) % poly.len();
        let (p, q) = (poly[i], poly[j]);
        let (hp, hq) = (local[i][1] - height, local[j][1] - height);
        if hp >= 0.0 {
            out.push(p);
        }
        if (hp < 0.0 && hq > 0.0) || (hp > 0.0 && hq < 0.0) {
            let t = hp / (hp - hq);
            out.push([p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t]);
        }
    }
    out
}

fn same_point(p: P2, q: P2) -> bool {
    (p[0] - q[0]).abs() < POINT_TOLERANCE && (p[1] - q[1]).abs() < POINT_TOLERANCE
}

fn signed_area(p: &[P2]) -> f64 {
    let mut sum = 0.0;
    for i in 0..p.len() {
        let q = p[(i + 1) % p.len()];
        sum += p[i][0] * q[1] - q[0] * p[i][1];
    }
    sum / 2.0
}

/// Split a closed path where it meets itself; keep the loops that turn like
/// `sign`.
fn simple_loops(path: &[P2], sign: f64) -> Vec<Vec<P2>> {
    let pts: Vec<P2> = (0..path.len())
        .filter(|&i| !same_point(path[i], path[(i + 1) % path.len()]))
        .map(|i| path[i])
        .collect();
    let n = pts.len();
    // Where the path meets edge i, by position along it.
    let mut stops: Vec<Vec<(f64, P2)>> = vec![Vec::new(); n];
    let mut add_stop = |i: usize, p: P2| {
        let (a, b) = (pts[i], pts[(i + 1) % n]);
        let d = [b[0] - a[0], b[1] - a[1]];
        let len = d[0].hypot(d[1]);
        let e = [p[0] - a[0], p[1] - a[1]];
        let t = (e[0] * d[0] + e[1] * d[1]) / len;
        let off = (d[0] * e[1] - d[1] * e[0]).abs() / len;
        if off < POINT_TOLERANCE && t > POINT_TOLERANCE && t < len - POINT_TOLERANCE {
            stops[i].push((t, p));
        }
    };
    for i in 0..n {
        let (a, b) = (pts[i], pts[(i + 1) % n]);
        let d = [b[0] - a[0], b[1] - a[1]];
        for j in i + 1..n {
            let (c, e) = (pts[j], pts[(j + 1) % n]);
            add_stop(i, c);
            add_stop(i, e);
            add_stop(j, a);
            add_stop(j, b);
            let f = [e[0] - c[0], e[1] - c[1]];
            let det = d[0] * f[1] - d[1] * f[0];
            if det.abs() < 1e-12 {
                continue;
            }
            let g = [c[0] - a[0], c[1] - a[1]];
            let t = (g[0] * f[1] - g[1] * f[0]) / det;
            let v = (g[0] * d[1] - g[1] * d[0]) / det;
            if t <= 0.0 || t >= 1.0 || v <= 0.0 || v >= 1.0 {
                continue;
            }
            let p = [a[0] + d[0] * t, a[1] + d[1] * t];
            add_stop(i, p);
            add_stop(j, p);
        }
    }

    let mut loops: Vec<Vec<P2>> = Vec::new();
    let mut keep = |l: &[P2]| {
        if l.len() >= 3 && signed_area(l) * sign > AREA_TOLERANCE {
            loops.push(l.to_vec());
        }
    };
    let mut open: Vec<P2> = Vec::new();
    for i in 0..n {
        stops[i].sort_by(|x, y| x.0.total_cmp(&y.0));
        for p in std::iter::once(pts[i]).chain(stops[i].iter().map(|s| s.1)) {
            match open.iter().position(|q| same_point(p, *q)) {
                None => open.push(p),
                Some(k) => {
                    keep(&open[k..]);
                    open.truncate(k + 1);
                }
            }
        }
    }
    keep(&open);
    loops
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f64 = 60.0;
    const D: f64 = 40.0;

    fn plate() -> Vec<P2> {
        vec![[0.0, 0.0], [W, 0.0], [W, D], [0.0, D]]
    }
    /// A bend on `edge` of a plate that lies left of it, axis `setback` inside.
    fn line(edge: [P2; 2], setback: f64) -> BendLine {
        let [a, b] = edge;
        let l = (b[0] - a[0]).hypot(b[1] - a[1]);
        let n = [-(b[1] - a[1]) / l, (b[0] - a[0]) / l];
        bend_line(
            1,
            None,
            edge,
            [a[0] + n[0] * setback, a[1] + n[1] * setback],
        )
    }
    fn area(polys: &[Vec<P2>]) -> f64 {
        polys.iter().map(|p| signed_area(p).abs()).sum()
    }

    #[test]
    fn a_bend_shortens_the_plate_by_its_setback() {
        let out = outline_to_bends(&plate(), &[line([[0.0, 0.0], [W, 0.0]], 3.0)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), 4);
        assert!((area(&out) - W * (D - 3.0)).abs() < 1e-9);
    }

    #[test]
    fn bends_on_all_sides_shorten_it_on_all_sides() {
        let p = plate();
        let lines: Vec<BendLine> = (0..4).map(|i| line([p[i], p[(i + 1) % 4]], 3.0)).collect();
        let out = outline_to_bends(&p, &lines);
        assert_eq!(out.len(), 1);
        assert!((area(&out) - (W - 6.0) * (D - 6.0)).abs() < 1e-9);
    }

    #[test]
    fn a_gap_keeps_the_ears_beside_the_bend() {
        let out = outline_to_bends(&plate(), &[line([[10.0, 0.0], [W - 10.0, 0.0]], 3.0)]);
        assert_eq!(out.len(), 1);
        assert!((area(&out) - (W * D - (W - 20.0) * 3.0)).abs() < 1e-9);
    }

    #[test]
    fn a_slanted_neighbour_edge_adds_nothing() {
        // The plate narrows into the bend zone: the zone sticks out of it.
        let p = vec![[0.0, 0.0], [W, 0.0], [W - 10.0, 10.0], [10.0, 10.0]];
        let out = outline_to_bends(&p, &[line([[0.0, 0.0], [W, 0.0]], 4.0)]);
        // Left: the trapezoid from height 4 (width W - 8) to 10 (width W - 20).
        assert!((area(&out) - (W - 8.0 + W - 20.0) / 2.0 * 6.0).abs() < 1e-9);
    }

    #[test]
    fn a_contour_bend_has_no_setback() {
        let l = line([[0.0, 0.0], [W, 0.0]], 0.0);
        assert_eq!(l.fold, l.edge);
        assert_eq!(outline_to_bends(&plate(), &[l]), vec![plate()]);
    }

    #[test]
    fn a_line_across_the_sheet_keeps_the_side_under_the_axis() {
        let edge = [[0.0, 10.0], [W, 10.0]];
        // Axis below the line: the lower 10 mm stay, though the centroid is above.
        let l = bend_line(0, Some([W / 2.0, D / 2.0]), edge, [0.0, 8.5]);
        assert!((l.setback - 1.5).abs() < 1e-12);
        assert!((area(&outline_to_bends(&plate(), &[l])) - W * 8.5).abs() < 1e-9);
    }
}
