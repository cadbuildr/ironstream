//! Closed lofts through sections that bend differently: every curve is
//! sampled where it bends, and matching points of all sections stay paired
//! (cadbuildr/monorepo#2660).
//!
//! The wing is a NACA 00tt airfoil of constant chord whose thickness grows
//! from station to station, each section two splines (47 points in all) and a
//! straight trailing edge. With the points of its sections paired, its skin
//! at height z is the airfoil of the thickness at z, so the expected volume
//! and skin come from the NACA formula, not from the kernel.

use ironstream::prelude::{MeshParams, TriMesh};
use ironstream_dag::{compile, dag::CompilerInputDag};
use serde_json::{json, Map, Value};
use std::f64::consts::PI;

const TYPES: [&str; 12] = [
    "PartRoot",
    "Frame",
    "Plane",
    "Sketch",
    "Point",
    "Line",
    "Spline",
    "CustomClosedShape",
    "Circle",
    "Loft",
    "FloatParameter",
    "BoolParameter",
];

/// The nodes of a foundation DAG.
#[derive(Default)]
struct Dag(Map<String, Value>);

impl Dag {
    fn node(&mut self, ty: &str, params: Value, deps: Value) -> String {
        let id = format!("n{}", self.0.len());
        let ty = TYPES.iter().position(|t| *t == ty).unwrap();
        self.0.insert(
            id.clone(),
            json!({"type": ty, "params": params, "deps": deps}),
        );
        id
    }
    fn num(&mut self, v: f64) -> String {
        self.node("FloatParameter", json!({ "value": v }), json!({}))
    }
    fn point(&mut self, [x, y]: [f64; 2]) -> String {
        let (x, y) = (self.num(x), self.num(y));
        self.node("Point", json!({}), json!({"x": x, "y": y}))
    }
    fn frame(&mut self, top: Option<&str>, z: f64) -> String {
        let pose = json!({"position": [0.0, 0.0, z], "quaternion": [1.0, 0.0, 0.0, 0.0]});
        let deps = top.map_or(json!({}), |t| json!({ "top_frame": t }));
        self.node("Frame", pose, deps)
    }
    fn sketch(&mut self, origin: &str, z: f64) -> String {
        let frame = self.frame(Some(origin), z);
        let plane = self.node("Plane", json!({}), json!({ "frame": frame }));
        let o = self.point([0.0, 0.0]);
        self.node(
            "Sketch",
            json!({}),
            json!({"plane": plane, "origin": o, "elements": []}),
        )
    }
}

/// Builds the loft of `sections` (height, and what draws the closed shape).
fn loft(
    sections: &[(f64, Box<dyn Fn(&mut Dag) -> String>)],
    ruled: bool,
    mp: MeshParams,
) -> TriMesh {
    let mut d = Dag::default();
    let origin = d.frame(None, 0.0);
    let (mut sketches, mut shapes) = (Vec::new(), Vec::new());
    for (z, draw) in sections {
        sketches.push(d.sketch(&origin, *z));
        shapes.push(draw(&mut d));
    }
    let ruled = d.node("BoolParameter", json!({ "value": ruled }), json!({}));
    let no = d.node("BoolParameter", json!({"value": false}), json!({}));
    let op = d.node(
        "Loft",
        json!({"guides": []}),
        json!({"shapes": shapes, "sketchs": sketches, "ruled": ruled, "closed": no, "cut": no}),
    );
    let root = d.node(
        "PartRoot",
        json!({"planes": []}),
        json!({"frame": origin, "operations": [op]}),
    );
    let types: Map<String, Value> = TYPES
        .iter()
        .enumerate()
        .map(|(i, t)| (t.to_string(), json!(i)))
        .collect();
    let dag = json!({"version": "2.0", "rootNodeId": root, "DAG": d.0, "serializableNodes": types});
    let r = compile(&CompilerInputDag::from_json(&dag.to_string()).unwrap(), mp);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.parts.len(), 1);
    let m = r.parts[0].solid.mesh().welded(1e-6);
    assert_eq!(m.open_edge_count(1e-6), 0, "open edges");
    m
}

const CHORD: f64 = 200.0;
const STEP: f64 = 120.0;
/// Thickness at each station, as a fraction of the chord.
const THICK: [f64; 6] = [0.04, 0.07, 0.10, 0.13, 0.16, 0.19];

/// Half thickness of the NACA 00tt airfoil at `x` (fractions of the chord).
fn half(x: f64, t: f64) -> f64 {
    5.0 * t
        * (0.2969 * x.sqrt() - 0.1260 * x - 0.3516 * x * x + 0.2843 * x.powi(3)
            - 0.1015 * x.powi(4))
}

/// Its area for t = 1, chord = 1: the integral of `half`, both sides.
const AREA: f64 =
    10.0 * (0.2969 * 2.0 / 3.0 - 0.1260 / 2.0 - 0.3516 / 3.0 + 0.2843 / 4.0 - 0.1015 / 5.0);

/// Trailing edge to nose along the top, nose to trailing edge below, closed by
/// a line: 24 points a side, the nose shared.
fn airfoil(d: &mut Dag, t: f64) -> String {
    let side = |sign: f64| -> Vec<[f64; 2]> {
        (0..24)
            .map(|k| {
                let x = 0.5 * (1.0 - (PI * k as f64 / 23.0).cos());
                [CHORD * x, sign * CHORD * half(x, t)]
            })
            .collect()
    };
    let (top, below) = (side(1.0), side(-1.0));
    let nose = d.point(top[0]);
    let mut up: Vec<String> = top[1..].iter().rev().map(|p| d.point(*p)).collect();
    up.push(nose.clone());
    let mut down = vec![nose];
    down.extend(below[1..].iter().map(|p| d.point(*p)));
    let ends = json!({"p1": down[23], "p2": up[0]});
    let edges = [
        d.node("Spline", json!({}), json!({ "points": up })),
        d.node("Spline", json!({}), json!({ "points": down })),
        d.node("Line", json!({}), ends),
    ];
    d.node(
        "CustomClosedShape",
        json!({}),
        json!({ "primitives": edges }),
    )
}

fn wing(ruled: bool, mp: MeshParams) -> TriMesh {
    let sections: Vec<(f64, Box<dyn Fn(&mut Dag) -> String>)> = THICK
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            let draw: Box<dyn Fn(&mut Dag) -> String> = Box::new(move |d| airfoil(d, t));
            (STEP * i as f64, draw)
        })
        .collect();
    loft(&sections, ruled, mp)
}

/// How far (in mm of half thickness) the middle of any skin facet is from the
/// airfoil at its height.
fn worst_skin_error(m: &TriMesh) -> f64 {
    let top = STEP * (THICK.len() - 1) as f64;
    m.tris
        .iter()
        .filter_map(|t| {
            let p = t.map(|i| m.verts[i]);
            let c = (p[0] + p[1] + p[2]) * (1.0 / 3.0);
            // not the caps, not the flat trailing edge
            let cap = p.iter().all(|q| q.z < 1e-9) || p.iter().all(|q| q.z > top - 1e-9);
            if cap || p.iter().all(|q| q.x > CHORD - 1e-6) {
                return None;
            }
            let thick = THICK[0] + (THICK[1] - THICK[0]) * c.z / STEP;
            let x = (c.x / CHORD).clamp(0.0, 1.0);
            Some((c.y.abs() - CHORD * half(x, thick)).abs())
        })
        .fold(0.0, f64::max)
}

#[test]
fn a_wing_keeps_its_volume_and_skin_at_every_tolerance() {
    let mean = THICK.iter().sum::<f64>() / THICK.len() as f64;
    let expected = AREA * mean * CHORD * CHORD * STEP * (THICK.len() - 1) as f64;
    for ruled in [true, false] {
        for (tol, angle, volume_off, skin_off) in [
            (0.0, 0.1, 0.003, 0.35),
            (1.0, 0.1, 0.003, 0.35),
            (0.05, 0.1, 0.003, 0.35),
            (0.0, 0.5, 0.02, 1.5),
        ] {
            let what = format!("ruled {ruled}, tolerance {tol}, angle {angle}");
            let m = wing(ruled, MeshParams::from_tolerances(tol, angle));
            let off = m.volume() / expected - 1.0;
            assert!(off.abs() < volume_off, "{what}: volume off by {off:.4}");
            let skin = worst_skin_error(&m);
            assert!(skin < skin_off, "{what}: skin off by {skin:.3} mm");
        }
    }
}

#[test]
fn a_wing_gets_the_triangles_its_tolerance_asks_for() {
    let tris = |tol, angle| {
        wing(false, MeshParams::from_tolerances(tol, angle))
            .tris
            .len()
    };
    let (coarse, default, fine) = (tris(0.0, 0.5), tris(0.0, 0.1), tris(0.005, 0.1));
    // Sixteen segments a span, whatever its shape, was 737 a section.
    let fixed = 2 * 737 * (THICK.len() - 1);
    assert!(default < fixed / 3, "{default} triangles, fixed {fixed}");
    assert!(coarse < default, "coarse {coarse}, default {default}");
    assert!(fine > default, "fine {fine}, default {default}");
}

/// Circles whose sizes ask for different segment counts at a given tolerance.
#[test]
fn a_cone_between_circles_of_different_segment_counts() {
    let circle = |r: f64| -> Box<dyn Fn(&mut Dag) -> String> {
        Box::new(move |d| {
            let (c, r) = (d.point([0.0, 0.0]), d.num(r));
            d.node("Circle", json!({}), json!({"center": c, "radius": r}))
        })
    };
    let (a, b, h) = (5.0, 400.0, 300.0);
    let mp = MeshParams::from_tolerances(0.05, 0.1);
    assert_ne!(mp.segs_for(a), mp.segs_for(b), "the case under test");
    let m = loft(&[(0.0, circle(a)), (h, circle(b))], true, mp);
    let expected = PI * h / 3.0 * (a * a + a * b + b * b);
    let off = m.volume() / expected - 1.0;
    assert!(off.abs() < 0.002, "volume off by {off:.4}");
}
