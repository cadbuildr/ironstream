//! A fillet on every edge of a plate with many holes (cadbuildr/monorepo#3365).
//!
//! Every rim used to be a cut of its own, each on the fragments of the one
//! before, and 121 holes ran out of memory. Rims apart from each other are now
//! cut together.

use ironstream::prelude::*;
use ironstream_dag::features::{blend, find_edges, BlendMode};

/// A plate 10 thick with `n` x `n` square holes of 10, 30 apart.
fn plate(n: usize) -> Solid {
    let w = 40.0 + 30.0 * n as f64;
    let body = make_box(Pnt::new(0.0, 0.0, 0.0), w, w, 10.0);
    let holes: Vec<Solid> = (0..n * n)
        .map(|i| {
            let at = |k: usize| 20.0 + 30.0 * k as f64;
            make_box(Pnt::new(at(i % n), at(i / n), -1.0), 10.0, 10.0, 12.0)
        })
        .collect();
    cut_all(&body, &holes)
}

/// Triangles of the plate with every edge filleted, and the volume that took.
fn filleted(n: usize) -> (usize, f64) {
    let body = plate(n);
    let (out, _) = blend(&body, &find_edges(&body), 1.0, None, BlendMode::Fillet, None).expect("a blend");
    assert_eq!(out.mesh().torn_edge_count(1e-6), 0, "{n} x {n} holes: torn");
    (out.mesh().tris.len(), body.volume() - out.volume())
}

#[test]
fn triangles_and_volume_grow_with_the_number_of_holes() {
    let (few, small) = filleted(3);
    let (many, large) = filleted(9);
    // 9 times the holes; the rim of the plate grows only 3 times
    assert!(many < 9 * few, "{few} triangles for 9 holes, {many} for 81");
    // what one hole takes, from 9 to 81 holes and from 9 to 36
    let (_, middle) = filleted(6);
    let rim = |n: f64| 4.0 * 2.0 * (40.0 + 30.0 * n) * (1.0 - std::f64::consts::PI / 4.0);
    let per_hole = |v: f64, n: f64| (v - small - (rim(n) - rim(3.0))) / (n * n - 9.0);
    let (a, b) = (per_hole(middle, 6.0), per_hole(large, 9.0));
    assert!((a - b).abs() < 0.01 * a, "a hole takes {a} of 36, {b} of 81");
}
