//! Which point of a section goes with point 0 of the section before.

use ironstream::prelude::*;

/// Edges of two sections are alike when their shares of the outline's length
/// differ by less than this part of a mean edge.
const SAME_EDGE: f64 = 0.01;

/// The index in `cur` that pairs with index 0 of `prev` (loops of equal length
/// turning the same way, with their centres).
///
/// The nearest one, among those that lay each edge on an edge as long. Nearest
/// alone is wrong for an outline that turns along the loft (a helical tooth, a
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
            .map(|x| x.1)
    };
    nearest((0..n).filter(|&sh| alike(sh)).collect())
        .or_else(|| nearest((0..n).collect()))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gear outline: `teeth` teeth of four unequal edges, turned by `deg`.
    fn gear(teeth: usize, deg: f64, z: f64) -> Vec<Pnt> {
        let pitch = 360.0 / teeth as f64;
        (0..teeth)
            .flat_map(|t| {
                [(8.0, 0.0), (8.0, 0.4), (10.0, 0.5), (10.0, 0.9)].map(|(r, f)| {
                    let a = (deg + pitch * (t as f64 + f)).to_radians();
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
        // the turn is one short edge: the nearest points are the wrong ones
        let (a, b) = (gear(20, 0.0, 0.0), gear(20, 7.0, 1.0));
        assert_eq!(first_match(&a, at(0.0), &b, at(1.0)), 0);
    }

    #[test]
    fn a_loop_drawn_from_another_point_is_turned_to_match() {
        let (a, mut b) = (gear(20, 0.0, 0.0), gear(20, 0.0, 1.0));
        b.rotate_left(3);
        assert_eq!(first_match(&a, at(0.0), &b, at(1.0)), 77);
    }

    #[test]
    fn unlike_outlines_pair_by_distance() {
        let square = |r: f64, z: f64| {
            [(1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)]
                .map(|(x, y): (f64, f64)| Pnt::new(r * x, 0.5 * r * r * y, z))
                .to_vec()
        };
        let mut b = square(3.0, 1.0);
        b.rotate_left(1);
        assert_eq!(first_match(&square(2.0, 0.0), at(0.0), &b, at(1.0)), 3);
    }

    #[test]
    fn a_helical_gear_has_straight_teeth() {
        let sections: Vec<Vec<Pnt>> = (0..12)
            .map(|i| gear(20, 7.0 * i as f64, 4.0 * i as f64))
            .collect();
        let m = super::super::loft_sections(&sections).mesh().clone();
        let area: f64 = m
            .tris
            .iter()
            .map(|t| t.map(|i| m.verts[i]))
            .map(|[a, b, c]| 0.5 * (b - a).cross(c - a).norm())
            .sum();
        // each strip is a little wider than its edge is long, being oblique
        let round: f64 = (0..80)
            .map(|j| sections[0][j].distance(sections[0][(j + 1) % 80]))
            .sum();
        let ends = 2.0 * std::f64::consts::PI * 81.0;
        assert!(
            area < 1.12 * (44.0 * round + ends),
            "{area} for {}",
            44.0 * round + ends
        );
    }
}
