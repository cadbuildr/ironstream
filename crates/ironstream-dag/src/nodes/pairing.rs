//! Which point of a section goes with point 0 of the section before.

use ironstream::prelude::*;

/// Edges of two sections are alike when their shares of the outline's length
/// differ by less than this part of a mean edge.
const SAME_EDGE: f64 = 0.01;

/// Pairing edge with edge may put the points this much further apart than the
/// nearest pairing does. Over 16,000 designs it was 1.05 where it was right
/// (a helical pinion) and 1.85 or more where it was wrong (a plank whose
/// nearly rectangular section came out turned half round).
const AS_NEAR: f64 = 1.3;

/// The index in `cur` that pairs with index 0 of `prev` (loops of equal length
/// turning the same way, with their centres).
///
/// The nearest one, or one about as near that lays each edge on an edge as
/// long. Nearest alone is wrong for an outline that turns along the loft (a helical tooth, a
/// thread): after a turn of about one facet every point is nearest to its
/// neighbour's old place, and a sharp edge comes out as a flight of stairs.
pub fn first_match(prev: &[Pnt], prev_centre: Pnt, cur: &[Pnt], cur_centre: Pnt) -> usize {
    let n = prev.len();
    let shares = |s: &[Pnt]| -> Vec<f64> {
        let len: Vec<f64> = (0..n).map(|j| s[j].distance(s[(j + 1) % n])).collect();
        let mean = len.iter().sum::<f64>() / n as f64;
        len.iter()
            .map(|l| l / mean.max(f64::MIN_POSITIVE))
            .collect()
    };
    let (a, b) = (shares(prev), shares(cur));
    let alike = |sh: usize| (0..n).all(|j| (a[j] - b[(j + sh) % n]).abs() < SAME_EDGE);
    let cost = |sh: usize| -> f64 {
        (0..n)
            .map(|j| {
                let v = (cur[(j + sh) % n] - cur_centre) - (prev[j] - prev_centre);
                v.dot(v)
            })
            .sum()
    };
    let nearest = |shifts: Vec<usize>| {
        shifts
            .into_iter()
            .map(|sh| (cost(sh), sh))
            .min_by(|x, y| x.0.total_cmp(&y.0))
    };
    let Some((least, sh)) = nearest((0..n).collect()) else {
        return 0;
    };
    match nearest((0..n).filter(|&sh| alike(sh)).collect()) {
        Some((c, same)) if c <= AS_NEAR * AS_NEAR * least => same,
        _ => sh,
    }
}

#[cfg(test)]
mod tests {
    use super::super::geom_helpers::{CurveKind, LoopCurve};
    use super::super::strips::SkinFaces;
    use super::*;
    use ironstream::face_topology::face_topology;

    const TEETH: usize = 17;
    /// One tooth: a square step off the root circle, then a curved flank drawn
    /// as short lines (radius, degrees).
    const TOOTH: [(f64, f64); 16] = [
        (43.4, 0.0),
        (45.9, 0.0),
        (47.9, 0.5),
        (49.9, 1.3),
        (51.8, 2.4),
        (53.8, 3.6),
        (55.8, 4.9),
        (55.8, 6.6),
        (55.8, 8.3),
        (53.8, 9.6),
        (51.8, 10.8),
        (49.9, 11.9),
        (47.9, 12.7),
        (45.9, 13.2),
        (43.4, 13.2),
        (43.4, 17.2),
    ];

    fn gear(turn: f64, z: f64) -> Vec<Pnt> {
        (0..TEETH)
            .flat_map(|t| {
                TOOTH.map(|(r, a)| {
                    let a = (turn + a + 360.0 * t as f64 / TEETH as f64).to_radians();
                    Pnt::new(r * a.cos(), r * a.sin(), z)
                })
            })
            .collect()
    }

    fn at(z: f64) -> Pnt {
        Pnt::new(0.0, 0.0, z)
    }

    #[test]
    fn a_turning_outline_keeps_its_corners() {
        for turn in [3.0, -3.0] {
            let (a, b) = (gear(0.0, 0.0), gear(turn, 8.0));
            assert_eq!(first_match(&a, at(0.0), &b, at(8.0)), 0, "turned {turn}");
        }
    }

    #[test]
    fn a_loop_drawn_from_another_point_is_turned_to_match() {
        let (a, mut b) = (gear(0.0, 0.0), gear(0.0, 8.0));
        b.rotate_left(3);
        assert_eq!(first_match(&a, at(0.0), &b, at(8.0)), a.len() - 3);
    }

    #[test]
    fn unlike_outlines_pair_by_distance() {
        let shape = |r: f64, z: f64| {
            [(1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)]
                .map(|(x, y): (f64, f64)| Pnt::new(r * x, 0.5 * r * r * y, z))
                .to_vec()
        };
        let mut b = shape(3.0, 1.0);
        b.rotate_left(1);
        assert_eq!(first_match(&shape(2.0, 0.0), at(0.0), &b, at(1.0)), 3);
    }

    /// Turned half round, this plank's edges match in length better than as it
    /// lies.
    #[test]
    fn a_plank_is_not_turned_over() {
        let plank = |low: f64, high: f64, z: f64| {
            [(-low, -1.0), (low, -1.0), (high, 1.0), (-high, 1.0)]
                .map(|(x, y)| Pnt::new(x, y, z))
                .to_vec()
        };
        let (a, b) = (plank(10.0, 11.0, 0.0), plank(11.0, 10.0, 50.0));
        assert_eq!(first_match(&a, at(0.0), &b, at(50.0)), 0);
    }

    /// No face of a helical gear runs over the corner at the root of a tooth.
    #[test]
    fn a_helical_gear_keeps_its_sharp_edges() {
        for turn in [3.0, -3.0] {
            let sections: Vec<Vec<Pnt>> = (0..12)
                .map(|i| gear(turn * i as f64, 8.0 * i as f64))
                .collect();
            let curves: Vec<LoopCurve> = (0..sections[0].len())
                .map(|k| LoopCurve {
                    id: k as u32,
                    kind: CurveKind::Line,
                })
                .collect();
            let faces = SkinFaces::new(&sections[0], &curves).map(SkinFaces::ruled);
            let solid = super::super::loft_sections_smooth(&sections, None, faces, false);
            let (m, topo) = (solid.mesh(), face_topology(&solid));
            let mut sides = std::collections::HashMap::new();
            for (i, t) in m.tris.iter().enumerate() {
                let v = t.map(|k| m.verts[k]);
                let n = (v[1] - v[0]).cross(v[2] - v[0]).normalized();
                for k in 0..3 {
                    let (a, b) = (t[k].min(t[(k + 1) % 3]), t[k].max(t[(k + 1) % 3]));
                    if let Some((f, o)) = sides.insert((a, b), (topo.tri_face[i], n)) {
                        let same: bool = f == topo.tri_face[i];
                        assert!(
                            !same || n.dot(o) > 0.7,
                            "turned {turn}: a corner inside face {f}"
                        );
                    }
                }
            }
        }
    }
}
