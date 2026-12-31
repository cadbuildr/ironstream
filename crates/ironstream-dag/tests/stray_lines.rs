//! No line crosses a smooth surface. The viewer draws a line wherever two
//! faces meet, so a scrap of a round surface taken for a face of its own shows
//! as a jagged outline on it. Rings with a rounded rim got dozens.

use ironstream::face_topology::{face_topology, FaceTopology};
use ironstream::gp::{Pnt, Trsf};
use ironstream::prelude::{cut_all, make_box, make_cylinder, MeshParams, Solid};
use ironstream_dag::features::{blend, find_edges, BlendMode};
use ironstream_dag::{dag::CompilerInputDag, Compiler};
use serde_json::{json, Map, Value};

const TYPES: [&str; 13] = [
    "PartRoot", "Frame", "Plane", "Sketch", "Point", "Line", "Arc", "Spline", "Circle",
    "CustomClosedShape", "Axis", "Lathe", "Extrusion",
];

/// Writes the design of one part.
struct Design {
    nodes: Map<String, Value>,
    ops: Vec<String>,
    root: String,
    name: String,
    no: String,
    yes: String,
}

/// A piece of an outline, up to its end point.
#[derive(Clone)]
enum To {
    Line(f64, f64),
    Arc([f64; 2], [f64; 2]),
    /// The points after the start.
    Spline(Vec<[f64; 2]>),
}

type Quat = [f64; 4];

fn turn(axis: [f64; 3], deg: f64) -> Quat {
    let (s, c) = (deg.to_radians() / 2.0).sin_cos();
    [c, axis[0] * s, axis[1] * s, axis[2] * s]
}

fn mul(a: Quat, b: Quat) -> Quat {
    [
        a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
        a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
        a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
        a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
    ]
}

const X: [f64; 3] = [1.0, 0.0, 0.0];
const Z: [f64; 3] = [0.0, 0.0, 1.0];

impl Design {
    fn new() -> Self {
        let mut d = Design {
            nodes: Map::new(),
            ops: vec![],
            root: String::new(),
            name: String::new(),
            no: String::new(),
            yes: String::new(),
        };
        d.no = d.add("BoolParameter", json!({"value": false}), json!({}));
        d.yes = d.add("BoolParameter", json!({"value": true}), json!({}));
        d.name = d.add("StringParameter", json!({"value": "part"}), json!({}));
        d.root = d.frame([0.0; 3], [1.0, 0.0, 0.0, 0.0]);
        d
    }

    fn type_id(t: &str) -> usize {
        let extra = ["BoolParameter", "StringParameter", "FloatParameter"];
        let mut all = TYPES.iter().chain(&extra);
        all.position(|x| *x == t).unwrap() + 1
    }

    fn add(&mut self, t: &str, params: Value, deps: Value) -> String {
        let id = format!("n{}", self.nodes.len());
        let node = json!({"type": Self::type_id(t), "params": params, "deps": deps});
        self.nodes.insert(id.clone(), node);
        id
    }

    fn num(&mut self, v: f64) -> String {
        self.add("FloatParameter", json!({"value": v}), json!({}))
    }

    fn point(&mut self, p: [f64; 2]) -> String {
        let (x, y) = (self.num(p[0]), self.num(p[1]));
        self.add("Point", json!({}), json!({"x": x, "y": y}))
    }

    fn frame(&mut self, at: [f64; 3], q: Quat) -> String {
        let mut deps = json!({"name": self.name, "display": self.no});
        if !self.root.is_empty() {
            deps["top_frame"] = json!(self.root);
        }
        self.add("Frame", json!({"position": at, "quaternion": q}), deps)
    }

    /// Returns the sketch's frame, plane and origin.
    fn plane(&mut self, at: [f64; 3], q: Quat) -> (String, String, String) {
        let f = self.frame(at, q);
        let deps = json!({"frame": f, "name": self.name, "display": self.no});
        let plane = self.add("Plane", json!({}), deps);
        let origin = self.point([0.0, 0.0]);
        (f, plane, origin)
    }

    fn outline(&mut self, start: [f64; 2], path: &[To]) -> String {
        let first = self.point(start);
        let mut at = first.clone();
        let mut curves = Vec::new();
        for (k, to) in path.iter().enumerate() {
            let last = k + 1 == path.len();
            let mut end = |d: &mut Self, p: [f64; 2]| if last { first.clone() } else { d.point(p) };
            let (e, curve) = match to {
                To::Line(x, y) => {
                    let e = end(self, [*x, *y]);
                    let c = self.add("Line", json!({}), json!({"p1": at, "p2": e}));
                    (e, c)
                }
                To::Arc(mid, p) => {
                    let (m, e) = (self.point(*mid), end(self, *p));
                    let c = self.add("Arc", json!({}), json!({"p1": at, "p2": m, "p3": e}));
                    (e, c)
                }
                To::Spline(ps) => {
                    let (tail, mids) = ps.split_last().unwrap();
                    let mut ids = vec![at.clone()];
                    ids.extend(mids.iter().map(|p| self.point(*p)));
                    let e = end(self, *tail);
                    ids.push(e.clone());
                    (e, self.add("Spline", json!({}), json!({"points": ids})))
                }
            };
            curves.push(curve);
            at = e;
        }
        self.add("CustomClosedShape", json!({}), json!({"primitives": curves}))
    }

    /// Revolve an outline about the y axis of its plane.
    fn lathe(&mut self, start: [f64; 2], path: &[To], at: [f64; 3], q: Quat) {
        let (frame, plane, origin) = self.plane(at, q);
        let shape = self.outline(start, path);
        let up = self.point([0.0, 1.0]);
        let line = self.add("Line", json!({}), json!({"p1": origin, "p2": up}));
        let deps = json!({"plane": plane, "elements": [shape, line], "origin": origin});
        let sketch = self.add("Sketch", json!({}), deps);
        let deps = json!({"line": line, "sketch": sketch, "frame": frame});
        let axis = self.add("Axis", json!({}), deps);
        let deps = json!({"shape": shape, "axis": axis, "cut": self.no, "sketch": sketch});
        let op = self.add("Lathe", json!({}), deps);
        self.ops.push(op);
    }

    fn extrude(&mut self, shape: String, from: f64, to: f64, cut: bool, at: [f64; 3], q: Quat) {
        let (_, plane, origin) = self.plane(at, q);
        let deps = json!({"plane": plane, "elements": [shape], "origin": origin});
        let sketch = self.add("Sketch", json!({}), deps);
        let (start, end, taper) = (self.num(from), self.num(to), self.num(0.0));
        let cut = if cut { &self.yes } else { &self.no };
        let deps = json!({"shape": [shape], "start": start, "end": end, "cut": cut,
                          "sketch": sketch, "taper": taper});
        let op = self.add("Extrusion", json!({"end_condition": "BLIND"}), deps);
        self.ops.push(op);
    }

    fn circle(&mut self, r: f64) -> String {
        let (c, r) = (self.point([0.0, 0.0]), self.num(r));
        self.add("Circle", json!({}), json!({"center": c, "radius": r}))
    }

    fn build(mut self, what: &str) -> Solid {
        let deps = json!({"frame": self.root, "name": self.name, "operations": self.ops});
        let root = self.add("PartRoot", json!({}), deps);
        let names = TYPES
            .iter()
            .chain(&["BoolParameter", "StringParameter", "FloatParameter"]);
        let types: Map<String, Value> =
            names.map(|t| (t.to_string(), json!(Self::type_id(t)))).collect();
        let dag = json!({"version": "2.0", "rootNodeId": root,
                         "serializableNodes": types, "DAG": self.nodes});
        let dag = CompilerInputDag::from_json(&dag.to_string()).unwrap();
        let out = Compiler::new(MeshParams::default()).compile(&dag);
        assert!(out.errors.is_empty(), "{what}: {:?}", out.errors);
        assert_eq!(out.parts.len(), 1, "{what}");
        let s = out.parts[0].solid.clone();
        assert_eq!(s.open_edges(), 0, "{what}: open");
        s
    }
}

/// How the rounded rim is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rim {
    Arc,
    Spline,
}

/// Where the bore comes from.
#[derive(Clone, Copy, Debug)]
enum Bore {
    /// It is part of the outline.
    Drawn,
    /// It is cut out of the revolved body.
    Cut,
}

/// A ring about the y axis of its frame: outer radius `r`, half as wide as
/// `w`, its rim bulged by `b`.
fn ring(d: &mut Design, rim: Rim, bore: Bore, [r, w, b]: [f64; 3], at: [f64; 3], q: Quat) {
    let inner = 0.62 * r;
    let rim = match rim {
        Rim::Arc => To::Arc([r + b, 0.0], [r, w]),
        Rim::Spline => To::Spline(
            [-0.8, -0.4, 0.0, 0.4, 0.8, 1.0f64]
                .map(|t| [r + b * (1.0 - t * t), w * t])
                .to_vec(),
        ),
    };
    let x = match bore {
        Bore::Drawn => inner,
        Bore::Cut => 0.0,
    };
    let path = [rim, To::Line(x, w), To::Line(x, -w), To::Line(r, -w)];
    d.lathe([r, -w], &path, at, q);
    if let Bore::Cut = bore {
        let c = d.circle(inner);
        d.extrude(c, -2.0 * w, 2.0 * w, true, at, mul(q, turn(X, 90.0)));
    }
}

/// The triangles' normals on both sides of every piece of every drawn line;
/// the smallest angle (degrees) they meet at, and where.
fn flattest_line(s: &Solid, topo: &FaceTopology) -> (f64, Pnt) {
    let m = s.mesh();
    let size = m.bbox();
    let size = (0..3).map(|k| size.max[k] - size.min[k]).fold(0.0, f64::max);
    let tris: Vec<([Pnt; 3], Pnt, u32)> = m
        .tris
        .iter()
        .zip(&topo.tri_face)
        .filter_map(|(t, f)| {
            let t = t.map(|v| m.verts[v]);
            let n = (t[1] - t[0]).cross(t[2] - t[0]);
            // a sliver's direction is rounding
            let long = (0..3).map(|k| t[k].distance(t[(k + 1) % 3])).fold(0.0, f64::max);
            (n.norm() > 1e-5 * size * long).then(|| (t, n.normalized(), *f))
        })
        .collect();
    let normal = |p: Pnt, face: u32| {
        let tol = 1e-6 * size;
        tris.iter()
            .filter(|(t, n, f)| {
                *f == face
                    && (p - t[0]).dot(*n).abs() <= tol
                    && (0..3).all(|k| {
                        let inward = n.cross(t[(k + 1) % 3] - t[k]).normalized();
                        (p - t[k]).dot(inward) >= -tol
                    })
            })
            .map(|t| t.1)
            .next()
    };
    let mut worst = (180.0, Pnt::new(0.0, 0.0, 0.0));
    for e in &topo.edges {
        for w in e.points.windows(2) {
            let mid = (w[0] + w[1]) * 0.5;
            if let (Some(a), Some(b)) = (normal(mid, e.faces[0]), normal(mid, e.faces[1])) {
                let angle = a.dot(b).clamp(-1.0, 1.0).acos().to_degrees();
                if angle < worst.0 {
                    worst = (angle, mid);
                }
            }
        }
    }
    worst
}

/// Two facets of a round surface meet at 5.6 degrees, or 11 across a corner;
/// the real edges of the shapes here at more than 20.
fn no_stray_line(s: &Solid, what: &str) {
    let topo = face_topology(s);
    let (angle, at) = flattest_line(s, &topo);
    assert!(
        angle > 15.0,
        "{what}: a line crosses a smooth surface at {at:?} ({angle:.1} degrees, {} faces)",
        topo.face_count
    );
}

const SIZES: [[f64; 3]; 5] = [
    [12.0, 4.2, 1.0],
    [20.0, 7.0, 3.0],
    [20.0, 12.0, 4.0],
    [35.0, 12.25, 7.0],
    // thin and strongly rounded
    [60.0, 4.0, 2.4],
];

fn rings() -> impl Iterator<Item = (Rim, Bore, [f64; 3])> {
    [Rim::Arc, Rim::Spline].into_iter().flat_map(|rim| {
        [Bore::Drawn, Bore::Cut]
            .into_iter()
            .flat_map(move |bore| SIZES.map(|s| (rim, bore, s)))
    })
}

#[test]
fn a_ring_with_a_rounded_rim_has_four_faces() {
    for (rim, bore, size) in rings() {
        for q in [turn(X, 0.0), mul(turn(Z, 31.0), turn(X, 17.0))] {
            let what = format!("{rim:?} {bore:?} {size:?} {q:?}");
            let mut d = Design::new();
            ring(&mut d, rim, bore, size, [3.0, -5.0, 7.0], q);
            let s = d.build(&what);
            assert_eq!(face_topology(&s).face_count, 4, "{what}");
            no_stray_line(&s, &what);
        }
    }
}

#[test]
fn no_line_crosses_the_rim_of_a_ring_on_a_pedestal() {
    for (rim, bore, size) in rings() {
        let r = size[0];
        for (about, lean) in [(0.0, 0.0), (23.0, 0.0), (0.0, 12.0), (40.0, 35.0)] {
            for ring_first in [false, true] {
                let what = format!("{rim:?} {bore:?} {size:?} {about} {lean} {ring_first}");
                let mut d = Design::new();
                let q = mul(turn(Z, about), turn(X, lean));
                let foot = [
                    To::Line(2.0 * r, 3.0),
                    To::Line(1.3 * r, 3.0),
                    To::Line(0.5 * r, 0.35 * r + 3.0),
                    To::Line(0.0, 0.35 * r + 3.0),
                    To::Line(0.0, 0.0),
                    To::Line(2.0 * r, 0.0),
                ];
                let at = [0.0, 0.0, 1.25 * r + 3.0];
                if ring_first {
                    ring(&mut d, rim, bore, size, at, q);
                }
                d.lathe([2.0 * r, 0.0], &foot, [0.0; 3], turn(X, 90.0));
                if !ring_first {
                    ring(&mut d, rim, bore, size, at, q);
                }
                no_stray_line(&d.build(&what), &what);
            }
        }
    }
}

/// A bar with a rounded top: `w` wide, `h` high, the top bulged by `b`.
fn bar(d: &mut Design, rim: Rim, [w, h, b]: [f64; 3], from: f64, to: f64) {
    let top = match rim {
        Rim::Arc => To::Arc([0.0, h + b], [-w, h]),
        Rim::Spline => To::Spline(
            [0.8, 0.3, 0.0, -0.5, -0.85, -1.0f64]
                .map(|t| [w * t, h + b * (1.0 - t * t)])
                .to_vec(),
        ),
    };
    let path = [To::Line(w, h), top, To::Line(-w, 0.0), To::Line(w, 0.0)];
    let shape = d.outline([w, 0.0], &path);
    d.extrude(shape, from, to, false, [0.0; 3], turn(X, 90.0));
}

const BARS: [[f64; 3]; 3] = [[10.0, 6.0, 4.0], [30.0, 5.0, 9.0], [4.0, 20.0, 1.5]];

#[test]
fn no_line_crosses_the_round_top_of_a_bar() {
    for rim in [Rim::Arc, Rim::Spline] {
        for size in BARS {
            let what = format!("{rim:?} {size:?}");
            let mut d = Design::new();
            bar(&mut d, rim, size, 0.0, 50.0);
            assert_eq!(face_topology(&d.build(&what)).face_count, 6, "{what}");

            // three slanted holes through the top
            let mut d = Design::new();
            bar(&mut d, rim, size, 0.0, 50.0);
            for k in 0..3 {
                let c = d.circle(0.3 * size[0]);
                // the hole meets the round top there, well inside its edges
                let at = [0.1 * size[0] * k as f64, -10.0 - 15.0 * k as f64, size[1]];
                let q = mul(turn(Z, 25.0 * k as f64), turn(X, 9.0 * k as f64));
                d.extrude(c, -60.0, 60.0, true, at, q);
            }
            no_stray_line(&d.build(&what), &what);
        }
    }
}

#[test]
fn two_bars_end_to_end_have_one_round_top() {
    for size in BARS {
        let mut d = Design::new();
        bar(&mut d, Rim::Arc, size, 0.0, 20.0);
        bar(&mut d, Rim::Arc, size, 20.0, 50.0);
        assert_eq!(face_topology(&d.build("two bars")).face_count, 6, "{size:?}");
    }
}

#[test]
fn an_arc_and_a_circle_on_one_cylinder_are_one_face() {
    // a half round (radius 10) added to a disc of the same radius
    let mut d = Design::new();
    let c = d.circle(10.0);
    d.extrude(c, 0.0, 5.0, false, [0.0; 3], turn(X, 0.0));
    let half = d.outline([10.0, 0.0], &[To::Arc([0.0, 10.0], [-10.0, 0.0]), To::Line(10.0, 0.0)]);
    d.extrude(half, 5.0, 12.0, false, [0.0; 3], turn(X, 0.0));
    // round wall, bottom, step, half's flat side and top
    assert_eq!(face_topology(&d.build("half round")).face_count, 5);
}

/// How much line lies inside the flat top and bottom of a plate `w` wide and 6
/// thick, clear of its `n` x `n` holes and of its rim. There should be none.
fn line_on_the_flat(s: &Solid, n: usize, w: f64, r: f64) -> f64 {
    let clear = |p: Pnt| {
        let flat = p.z.abs() < 1e-3 || (p.z - 6.0).abs() < 1e-3;
        let rim = w / 2.0 - p.x.abs().max(p.y.abs());
        // the nearest hole's middle
        let last = 2.5 * (n as f64 - 1.0);
        let to = |x: f64| x - (((x + last) / 5.0).round() * 5.0 - last).clamp(-last, last);
        let hole = (to(p.x).powi(2) + to(p.y).powi(2)).sqrt() - 1.2;
        flat && rim > r + 0.05 && hole > r + 0.05
    };
    let mut line = 0.0;
    for e in &face_topology(s).edges {
        for p in e.points.windows(2) {
            let d = p[1] - p[0];
            line += (0..50).filter(|&k| clear(p[0] + d * ((k as f64 + 0.5) / 50.0))).count() as f64 / 50.0 * d.norm();
        }
    }
    line
}

/// A plate 6 thick with `n` x `n` round holes 5 apart, every edge blended.
fn holed_plate(n: usize, r: f64, mode: BlendMode) -> Solid {
    let w = 5.0 * n as f64 + 5.0;
    let holes: Vec<Solid> = (0..n * n)
        .map(|i| {
            let at = |k: usize| 5.0 * k as f64 - 2.5 * (n as f64 - 1.0);
            make_cylinder(1.2, 8.0, MeshParams::default())
                .transformed(&Trsf::translation(Pnt::new(at(i % n), at(i / n), -1.0)))
        })
        .collect();
    let body = cut_all(&make_box(Pnt::new(-w / 2.0, -w / 2.0, 0.0), w, w, 6.0), &holes);
    blend(&body, &find_edges(&body), r, None, mode, None).expect("a blend").0
}

#[test]
fn no_line_crosses_the_flat_of_a_plate_with_blended_holes() {
    for mode in [BlendMode::Fillet, BlendMode::Chamfer] {
        for n in 1..=5 {
            for r in [0.2, 0.3, 0.5] {
                let s = holed_plate(n, r, mode);
                let line = line_on_the_flat(&s, n, 5.0 * n as f64 + 5.0, r);
                assert!(line == 0.0, "{n} x {n} holes, {mode:?} {r}: {line} mm of line on the flat");
            }
        }
    }
}
