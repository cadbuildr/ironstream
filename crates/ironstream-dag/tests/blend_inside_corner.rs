//! A blend on an inside corner fills it. It used to leave the part as it was,
//! without an error.

use ironstream::prelude::*;
use ironstream_dag::features::{blend, blend_misfit, find_edges, BlendMode, Edge};
use std::f64::consts::PI;

const TILT: [bool; 2] = [false, true];

/// Foot 24 x 8 and upright 8 x 60, 36 deep; the inside corner runs along y at
/// x = 20, z = 8.
fn bracket() -> Solid {
    fuse(
        &make_box(Pnt::new(0.0, 0.0, 0.0), 28.0, 36.0, 8.0),
        &make_box(Pnt::new(20.0, 0.0, 0.0), 8.0, 36.0, 60.0),
    )
}

/// Turn a solid so that nothing lies along an axis.
fn placed(s: &Solid, tilted: bool) -> Solid {
    if !tilted {
        return s.clone();
    }
    let (c, s1) = (0.7f64.cos(), 0.7f64.sin());
    let (d, s2) = (0.4f64.cos(), 0.4f64.sin());
    let mut m = s.mesh().clone();
    for v in &mut m.verts {
        let (x, y) = (v.x * c - v.y * s1, v.x * s1 + v.y * c);
        *v = Pnt::new(x + 3.0, y * d - v.z * s2, y * s2 + v.z * d - 7.0);
    }
    Solid::from_mesh(m)
}

fn volume(s: &Solid) -> f64 {
    s.mesh().signed_volume()
}

fn close(got: f64, want: f64, part: f64, what: &str) {
    assert!((got / want - 1.0).abs() < part, "{what}: {got:.4}, not {want:.4}");
}

/// Blend the edges `pick` wants; what it added. The result must be closed.
fn added(body: &Solid, size: f64, mode: BlendMode, pick: impl Fn(&Edge) -> bool, what: &str) -> f64 {
    let edges: Vec<Edge> = find_edges(body).into_iter().filter(|e| pick(e)).collect();
    assert!(!edges.is_empty(), "{what}: no edge");
    assert_eq!(blend_misfit(body, &edges, size, None, mode, None), None, "{what}");
    let (out, _) = blend(body, &edges, size, None, mode, None).unwrap();
    assert_eq!(out.open_edges(), 0, "{what}: open");
    volume(&out) - volume(body)
}

/// Area of a fillet's section, and twice its moment about the edge.
fn fillet(r: f64) -> (f64, f64) {
    (r * r * (1.0 - PI / 4.0), r.powi(3) * (5.0 / 3.0 - PI / 2.0))
}

#[test]
fn an_inside_corner_is_filled() {
    for tilted in TILT {
        let body = placed(&bracket(), tilted);
        for r in [3.0, 5.0, 10.0] {
            let got = added(&body, r, BlendMode::Fillet, Edge::concave, "fillet");
            close(got, fillet(r).0 * 36.0, 0.03, "fillet");
        }
        let got = added(&body, 5.0, BlendMode::Chamfer, Edge::concave, "chamfer");
        close(got, 12.5 * 36.0, 1e-3, "chamfer");
    }
}

#[test]
fn the_foot_of_a_round_boss_is_filled() {
    let plate = make_box(Pnt::new(-15.0, -15.0, -5.0), 30.0, 30.0, 5.0);
    let boss = make_cylinder(5.0, 12.0, MeshParams::default());
    for tilted in TILT {
        let body = placed(&fuse(&plate, &boss), tilted);
        let (a, m) = fillet(2.0);
        let got = added(&body, 2.0, BlendMode::Fillet, Edge::concave, "boss");
        close(got, 2.0 * PI * (5.0 * a + m / 2.0), 0.03, "boss");
    }
}

#[test]
fn the_floor_of_a_pocket_is_filled() {
    let block = make_box(Pnt::new(0.0, 0.0, 0.0), 40.0, 30.0, 20.0);
    let body = cut(&block, &make_box(Pnt::new(5.0, 5.0, 8.0), 30.0, 20.0, 20.0));
    let floor = |e: &Edge| e.concave() && e.a.z < 8.1 && e.b.z < 8.1;
    let (a, m) = fillet(3.0);
    let got = added(&body, 3.0, BlendMode::Fillet, floor, "floor");
    close(got, 100.0 * a - 4.0 * m, 0.03, "floor");
    // all twelve ends meet in the corners
    let all = added(&body, 3.0, BlendMode::Fillet, Edge::concave, "pocket");
    assert!(all > got + 0.9 * 4.0 * 9.0 * a, "uprights too: {all:.2}");
    assert!(all < got + 4.0 * 12.0 * a, "nothing twice: {all:.2}");
}

/// The fill ends in the slanted face, not square past it or short of it.
#[test]
fn a_fill_follows_a_slanted_end() {
    let wedge = {
        let mut m = make_box(Pnt::new(-10.0, 0.0, -10.0), 60.0, 60.0, 90.0).mesh().clone();
        for v in &mut m.verts {
            if v.y < 1.0 {
                v.y = 30.0 - 0.5 * v.x; // the end leans across the corner
            }
        }
        Solid::from_mesh(m)
    };
    let body = cut(&bracket(), &wedge);
    let got = added(&body, 6.0, BlendMode::Fillet, Edge::concave, "slant");
    // over the section, x lies on average m / 2a before the corner at x = 20
    let (a, m) = fillet(6.0);
    close(got, a * (30.0 - 0.5 * (20.0 - m / (2.0 * a))), 0.03, "slant");
}

/// Both kinds at once: the outward edges at the ends follow the filled corner.
#[test]
fn inside_and_outward_edges_go_together() {
    for tilted in TILT {
        let body = placed(&bracket(), tilted);
        let edges = find_edges(&body);
        let (out, _) = blend(&body, &edges, 2.0, None, BlendMode::Fillet, None).unwrap();
        assert_eq!(out.open_edges(), 0);
        let outward: Vec<Edge> = edges.iter().filter(|e| e.convex()).cloned().collect();
        let (cut_only, _) = blend(&body, &outward, 2.0, None, BlendMode::Fillet, None).unwrap();
        let more = volume(&out) - volume(&cut_only);
        close(more, fillet(2.0).0 * 36.0, 0.1, "the fill's share");
    }
}

#[test]
fn a_fill_too_large_for_the_foot_is_refused() {
    let body = bracket();
    let inside: Vec<Edge> = find_edges(&body).into_iter().filter(Edge::concave).collect();
    assert!(blend_misfit(&body, &inside, 25.0, None, BlendMode::Fillet, None).is_some());
    assert!(blend(&body, &inside, 3.0, Some(5.0), BlendMode::Fillet, None).is_err());
}

/// Plate 40 x 30 x 8 with a boss 20 x 16 x 12 on it, in its middle or at its
/// front edge.
fn boss_on_plate(at_edge: bool) -> Solid {
    let y = if at_edge { -15.0 } else { -8.0 };
    fuse(
        &make_box(Pnt::new(-20.0, -15.0, 0.0), 40.0, 30.0, 8.0),
        &make_box(Pnt::new(-10.0, y, 7.0), 20.0, 16.0, 13.0),
    )
}

/// The fill runs round the rounded corner of the boss, as a ring does.
#[test]
fn a_fill_runs_round_a_rounded_corner() {
    for tilted in TILT {
        let body = placed(&boss_on_plate(false), tilted);
        let edges = find_edges(&body);
        let inside: Vec<Edge> = edges.iter().filter(|e| e.concave()).cloned().collect();
        assert_eq!(inside.len(), 4);
        let foot = |e: &Edge| inside.iter().any(|i| [i.a, i.b].iter().any(|p| (*p - e.a).norm().min((*p - e.b).norm()) < 1e-6));
        let upright: Vec<Edge> = edges.iter().filter(|e| e.convex() && foot(e)).cloned().collect();
        assert_eq!(upright.len(), 4);
        for r in [1.0, 2.0, 4.0] {
            let (cut_only, _) = blend(&body, &upright, r, None, BlendMode::Fillet, None).unwrap();
            let all = [upright.clone(), inside.clone()].concat();
            let (out, _) = blend(&body, &all, r, None, BlendMode::Fillet, None).unwrap();
            assert_eq!(out.open_edges(), 0, "{r}");
            let (a, m) = fillet(r);
            let want = a * (72.0 - 8.0 * r) + 2.0 * PI * (a * r + m / 2.0);
            close(volume(&out) - volume(&cut_only), want, 0.03, "ring of fill");
        }
    }
}

/// Every edge rounded at once: no splinters where three rounds and the fill
/// meet. There were 343 faces.
#[test]
fn rounding_a_boss_on_a_plate_leaves_no_splinters() {
    for tilted in TILT {
        for at_edge in [false, true] {
            let body = placed(&boss_on_plate(at_edge), tilted);
            let edges = find_edges(&body);
            for r in [1.0, 2.0, 3.0] {
                let (out, _) = blend(&body, &edges, r, None, BlendMode::Fillet, None).unwrap();
                assert_eq!(out.open_edges(), 0, "{at_edge} {r}");
                let faces = ironstream::face_topology::face_topology(&out).face_count;
                assert!(faces <= 70, "{at_edge} {r} {tilted}: {faces} faces");
            }
        }
    }
}
