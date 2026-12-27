//! Every solid must be closed, the right size, and the same however it is
//! placed. None of that needs a reference kernel: a blend's volume follows
//! from its outline, and turning a design changes nothing about it.
//!
//! cadbuildr/monorepo#3086: chamfers along an inside corner or a concave arc
//! came out as a comb of teeth, on a surface that rendered without an error.
//! Some of those were closed and nearly the right size: only the number of
//! faces gave them away (153 for 16).

use ironstream::face_topology::face_topology;
use ironstream::prelude::*;
use ironstream_dag::{compile_json, CompileResult};
use serde_json::{json, Map, Value};
use std::f64::consts::PI;

#[derive(Clone, Copy)]
enum Seg {
    To(f64, f64),
    /// Through the first point to the second.
    Arc(f64, f64, f64, f64),
}
use Seg::{Arc, To};

struct Outline {
    name: String,
    start: (f64, f64),
    segs: Vec<Seg>,
    hole: Option<(f64, f64, f64)>,
}

fn outline(name: &str, start: (f64, f64), segs: &[Seg]) -> Outline {
    Outline { name: name.into(), start, segs: segs.to_vec(), hole: None }
}

fn outlines() -> Vec<Outline> {
    let k = 0.5f64.sqrt();
    let mut all = vec![
        outline("box", (0., 0.), &[To(30., 0.), To(30., 20.), To(0., 20.), To(0., 0.)]),
        outline("inside corner", (0., 0.), &[To(30., 0.), To(30., 10.), To(12., 10.), To(12., 25.), To(0., 25.), To(0., 0.)]),
        outline("disc", (10., 0.), &[Arc(0., 10., -10., 0.), Arc(0., -10., 10., 0.)]),
        outline(
            "slot",
            (0., -6.),
            &[To(30., -6.), Arc(36., 0., 30., 6.), To(0., 6.), Arc(-6., 0., 0., -6.)],
        ),
        // an inside radius between two straight edges, and a corner into it
        outline(
            "foot",
            (0., 0.),
            &[
                To(40., 0.),
                To(40., 8.),
                To(20., 8.),
                Arc(12. + 8. * (1. - k), 16. - 8. * k, 12., 16.),
                To(12., 30.),
                To(0., 30.),
                To(0., 0.),
            ],
        ),
        // an arc bitten out of an edge, with a corner at each end
        outline(
            "bite",
            (0., 0.),
            &[To(40., 0.), To(40., 20.), To(28., 20.), Arc(20., 12., 12., 20.), To(0., 20.), To(0., 0.)],
        ),
    ];
    // notches from nearly flat to sharp
    for depth in [0.4, 1.5, 4.0, 9.0] {
        all.push(outline(
            &format!("notch {depth}"),
            (0., 0.),
            &[To(40., 0.), To(40., 20.), To(26., 20.), To(20., 20. - depth), To(14., 20.), To(0., 20.), To(0., 0.)],
        ));
    }
    let mut ring = outline("ring", (15., 0.), &[Arc(0., 15., -15., 0.), Arc(0., -15., 15., 0.)]);
    ring.hole = Some((0., 0., 8.));
    all.push(ring);
    all
}

impl Outline {
    /// Area, perimeter and corner term of the outline (counter-clockwise):
    /// moved inwards by `o` it holds `area - perimeter * o + corners * o^2`.
    fn measures(&self) -> (f64, f64, f64) {
        let mut p = vec![self.start];
        for s in &self.segs {
            let a = *p.last().unwrap();
            match *s {
                To(x, y) => p.push((x, y)),
                Arc(mx, my, x, y) => {
                    let (bx, by, cx, cy) = (mx - a.0, my - a.1, x - a.0, y - a.1);
                    let d = 2.0 * (bx * cy - by * cx);
                    let (b2, c2) = (bx * bx + by * by, cx * cx + cy * cy);
                    let o = (a.0 + (cy * b2 - by * c2) / d, a.1 + (bx * c2 - cx * b2) / d);
                    let at = |q: (f64, f64)| (q.1 - o.1).atan2(q.0 - o.0);
                    let r = (a.0 - o.0).hypot(a.1 - o.1);
                    let mut sweep = (at((x, y)) - at(a)).rem_euclid(2.0 * PI);
                    if d < 0.0 {
                        sweep -= 2.0 * PI;
                    }
                    for k in 1..=2000 {
                        let t = at(a) + sweep * k as f64 / 2000.0;
                        p.push((o.0 + r * t.cos(), o.1 + r * t.sin()));
                    }
                }
            }
        }
        p.pop();
        let n = p.len();
        let (mut area, mut per, mut corners) = (0.0, 0.0, 0.0);
        for i in 0..n {
            let (a, b, c) = (p[i], p[(i + 1) % n], p[(i + 2) % n]);
            area += (a.0 * b.1 - b.0 * a.1) / 2.0;
            per += (b.0 - a.0).hypot(b.1 - a.1);
            let (u, v) = ((b.0 - a.0, b.1 - a.1), (c.0 - b.0, c.1 - b.1));
            corners += ((u.0 * v.1 - u.1 * v.0).atan2(u.0 * v.0 + u.1 * v.1) / 2.0).tan();
        }
        if let Some((_, _, r)) = self.hole {
            area -= PI * r * r;
            per += 2.0 * PI * r;
            corners -= PI;
        }
        (area, per, corners)
    }
}

struct Dag {
    nodes: Map<String, Value>,
}

const TYPES: [(&str, u32); 14] = [
    ("Extrusion", 2),
    ("Sketch", 3),
    ("Point", 4),
    ("Plane", 5),
    ("Frame", 6),
    ("Line", 7),
    ("FloatParameter", 8),
    ("BoolParameter", 10),
    ("StringParameter", 11),
    ("PartRoot", 13),
    ("Circle", 15),
    ("Fillet", 25),
    ("Chamfer", 26),
    ("CustomClosedShape", 29),
];

impl Dag {
    fn add(&mut self, ty: &str, params: Value, deps: Value) -> String {
        let id = format!("n{}", self.nodes.len());
        let ty = match ty {
            "Arc" => 30,
            "InPlaneFinderRule" => 89,
            "EdgeFinder" => 90,
            _ => TYPES.iter().find(|t| t.0 == ty).unwrap().1,
        };
        self.nodes.insert(id.clone(), json!({ "type": ty, "params": params, "deps": deps }));
        id
    }
    fn num(&mut self, v: f64) -> String {
        self.add("FloatParameter", json!({ "value": v }), json!({}))
    }
    fn point(&mut self, x: f64, y: f64) -> String {
        let (x, y) = (self.num(x), self.num(y));
        self.add("Point", json!({}), json!({ "x": x, "y": y }))
    }
}

const HEIGHT: f64 = 12.0;

/// The outline extruded, with `(kind, end, size)` blends round its ends.
fn design(o: &Outline, blends: &[(&str, f64, f64)], tilted: bool) -> CompileResult {
    let mut d = Dag { nodes: Map::new() };
    let no = d.add("BoolParameter", json!({ "value": false }), json!({}));
    let name = d.add("StringParameter", json!({ "value": "p" }), json!({}));
    let (q, at) = if tilted {
        (json!([0.8300635, 0.3131219, -0.1874103, 0.4210237]), json!([13.7, -41.3, 27.9]))
    } else {
        (json!([1.0, 0.0, 0.0, 0.0]), json!([0.0, 0.0, 0.0]))
    };
    let root = d.add("Frame", json!({ "position": at, "quaternion": q }), json!({ "name": name, "display": no }));
    let frame = d.add(
        "Frame",
        json!({ "position": [0.0, 0.0, 0.0], "quaternion": [1.0, 0.0, 0.0, 0.0] }),
        json!({ "top_frame": root, "name": name, "display": no }),
    );
    let plane = d.add("Plane", json!({}), json!({ "frame": frame, "name": name, "display": no }));
    let origin = d.point(0.0, 0.0);
    let first = d.point(o.start.0, o.start.1);
    let (mut from, mut prims) = (first.clone(), Vec::new());
    for (i, s) in o.segs.iter().enumerate() {
        let (To(x, y) | Arc(_, _, x, y)) = *s;
        let to = if i + 1 == o.segs.len() { first.clone() } else { d.point(x, y) };
        prims.push(match *s {
            To(..) => d.add("Line", json!({}), json!({ "p1": from, "p2": to })),
            Arc(mx, my, ..) => {
                let mid = d.point(mx, my);
                d.add("Arc", json!({}), json!({ "p1": from, "p2": mid, "p3": to }))
            }
        });
        from = to;
    }
    let mut shape = vec![d.add("CustomClosedShape", json!({}), json!({ "primitives": prims }))];
    if let Some((x, y, r)) = o.hole {
        let (c, r) = (d.point(x, y), d.num(r));
        shape.push(d.add("Circle", json!({}), json!({ "center": c, "radius": r })));
    }
    let sketch = d.add("Sketch", json!({}), json!({ "plane": plane, "elements": shape, "origin": origin }));
    let (zero, top) = (d.num(0.0), d.num(HEIGHT));
    let mut ops = vec![d.add(
        "Extrusion",
        json!({ "end_condition": "BLIND" }),
        json!({ "shape": shape, "start": zero, "end": top, "cut": no, "sketch": sketch, "taper": zero }),
    )];
    for &(kind, z, size) in blends {
        let (z, size) = (d.num(z), d.num(size));
        let rule = d.add("InPlaneFinderRule", json!({}), json!({ "plane": plane, "distance": z }));
        let finder = d.add("EdgeFinder", json!({}), json!({ "rule": rule }));
        ops.push(d.add(kind, json!({}), json!({ "radius": size, "edge_finder": finder })));
    }
    let id = d.add("PartRoot", json!({}), json!({ "frame": root, "name": name, "operations": ops }));
    let mut types: Map<String, Value> = TYPES.iter().map(|(n, t)| (n.to_string(), json!(t))).collect();
    for (n, t) in [("Arc", 30), ("InPlaneFinderRule", 89), ("EdgeFinder", 90)] {
        types.insert(n.into(), json!(t));
    }
    let dag = json!({ "version": "2.0", "rootNodeId": id, "serializableNodes": types, "DAG": d.nodes });
    compile_json(&dag.to_string()).unwrap()
}

/// What is wrong with a build, if anything: errors, or open edges.
fn flaws(r: &CompileResult) -> Vec<String> {
    let mut out = r.errors.clone();
    for p in &r.parts {
        let open = p.solid.open_edges();
        if open > 0 {
            out.push(format!("{}: {open} open edges", p.name));
        }
    }
    out
}

#[test]
fn blends_are_closed_exact_and_placement_free() {
    let mut wrong = Vec::new();
    for o in outlines() {
        let (area, per, corners) = o.measures();
        let edges = o.segs.len() + o.hole.iter().count();
        for size in [0.3f64, 1.0, 2.0] {
            // (first, second moment of the inward offset over the height)
            let c = (size * size / 2.0, size.powi(3) / 3.0);
            let f = (size * size * (1.0 - PI / 4.0), size.powi(3) * (5.0 / 3.0 - PI / 2.0));
            for (blends, (m1, m2)) in [
                (vec![("Chamfer", HEIGHT, size)], c),
                (vec![("Fillet", HEIGHT, size)], f),
                (vec![("Chamfer", 0.0, size), ("Chamfer", HEIGHT, size)], (2.0 * c.0, 2.0 * c.1)),
            ] {
                let removed = per * m1 - corners * m2;
                for tilted in [false, true] {
                    let what = format!("{} {} x{} {size} tilted {tilted}", o.name, blends[0].0, blends.len());
                    let r = design(&o, &blends, tilted);
                    wrong.extend(flaws(&r).into_iter().map(|f| format!("{what}: {f}")));
                    let plain = design(&o, &[], tilted);
                    let (Some(s), Some(p)) = (r.parts.first(), plain.parts.first()) else {
                        wrong.push(format!("{what}: no part"));
                        continue;
                    };
                    if (p.solid.mesh().signed_volume() / (area * HEIGHT) - 1.0).abs() > 0.004 {
                        wrong.push(format!("{what}: extrusion {} not {}", p.solid.mesh().signed_volume(), area * HEIGHT));
                    }
                    let got = p.solid.mesh().signed_volume() - s.solid.mesh().signed_volume();
                    if (got / removed - 1.0).abs() > 0.03 {
                        wrong.push(format!("{what}: took off {got:.4}, not {removed:.4}"));
                    }
                    let (faces, want) = (face_topology(&s.solid).face_count as usize, edges * (1 + blends.len()) + 2);
                    // fewer is fine: two arcs of one circle are one face
                    if faces > want {
                        wrong.push(format!("{what}: {faces} faces, not {want}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// A fillet wider than the corner it runs round is cut in many steps there;
/// they are still one face per corner.
#[test]
fn a_fillet_round_tight_corners_has_one_face_per_corner() {
    let k = 1.0 - 0.5f64.sqrt();
    let o = outline(
        "tight corners",
        (1., 0.),
        &[
            To(29., 0.),
            Arc(30. - k, k, 30., 1.),
            To(30., 19.),
            Arc(30. - k, 20. - k, 29., 20.),
            To(1., 20.),
            Arc(k, 20. - k, 0., 19.),
            To(0., 1.),
            Arc(k, k, 1., 0.),
        ],
    );
    for tilted in [false, true] {
        let r = design(&o, &[("Fillet", HEIGHT, 1.7)], tilted);
        assert_eq!(flaws(&r), Vec::<String>::new());
        // two ends, and a wall and a fillet for each of the eight sides
        let faces = face_topology(&r.parts[0].solid).face_count;
        assert!(faces <= 18, "tilted {tilted}: {faces} faces, not 18");
    }
}

/// Designs that still come out open, and with how many edges. One joins the
/// list only with a reason, and may not get worse.
const KNOWN_OPEN: [(&str, usize); 2] = [
    // a coil that runs into itself, cut in half: reported as an error
    ("coil_overlapping", 528),
    // imported artwork whose outlines cross themselves: no volume to be exact about
    ("mountain_svg", 22),
];

/// Every fixture of the crate builds closed solids (or sheets, open by design).
#[test]
fn every_fixture_is_closed() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut wrong = Vec::new();
    let mut seen = 0;
    for dir in ["fixtures", "tests/fixtures/nodes", "tests/fixtures/corpus", "tests/fixtures/holes"] {
        for f in std::fs::read_dir(root.join(dir)).unwrap() {
            let path = f.unwrap().path();
            let Ok(raw) = std::fs::read_to_string(&path) else { continue };
            let Ok(r) = compile_json(&raw) else { continue };
            seen += 1;
            for p in &r.parts {
                let open = p.solid.open_edges();
                let file = path.file_stem().unwrap().to_string_lossy();
                let known = KNOWN_OPEN.iter().find(|(f, _)| *f == file).map_or(0, |k| k.1);
                if open > known {
                    wrong.push(format!("{dir}/{file}: {} has {open} open edges", p.name));
                }
            }
        }
    }
    assert!(seen > 50, "only {seen} fixtures found");
    assert!(wrong.is_empty(), "{} open:\n{}", wrong.len(), wrong.join("\n"));
}
