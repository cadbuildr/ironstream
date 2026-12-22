//! Lofted plates: triangles go where the surface bends, a smooth loft is one
//! face per section edge, and none of it depends on the part's size
//! (cadbuildr/monorepo#2570).
//!
//! The plate is a hull stringer in miniature: straight 80 mm sections every
//! 250 mm, flat amidships, turning ever faster towards the bow, thickened by
//! 8 mm.

use ironstream::face_topology::face_topology;
use ironstream::prelude::{MeshParams, Pnt, Solid, TriMesh};
use ironstream_dag::{compile, compile_json, dag::CompilerInputDag};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const TYPES: [&str; 15] = [
    "PartRoot",
    "Frame",
    "Plane",
    "Sketch",
    "Point",
    "Line",
    "CustomOpenShape",
    "CustomClosedShape",
    "SurfaceLoft",
    "Thicken",
    "Extrusion",
    "FloatParameter",
    "BoolParameter",
    "StringParameter",
    "AssemblyRoot",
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
    fn flag(&mut self, v: bool) -> String {
        self.node("BoolParameter", json!({ "value": v }), json!({}))
    }
    fn frame(&mut self, top: Option<&str>, at: [f64; 3]) -> String {
        let name = self.node("StringParameter", json!({"value": "f"}), json!({}));
        let display = self.flag(false);
        let mut deps = json!({"name": name, "display": display});
        if let Some(t) = top {
            deps["top_frame"] = json!(t);
        }
        let pose = json!({"position": at, "quaternion": [1.0, 0.0, 0.0, 0.0]});
        self.node("Frame", pose, deps)
    }
    /// A polyline on the XY plane moved to height `z`: (sketch, shape).
    fn polyline(&mut self, part: &str, z: f64, pts: &[[f64; 2]], closed: bool) -> (String, String) {
        let frame = self.frame(Some(part), [0.0, 0.0, z]);
        let name = self.node("StringParameter", json!({"value": "p"}), json!({}));
        let display = self.flag(false);
        let plane = self.node(
            "Plane",
            json!({}),
            json!({"frame": frame, "name": name, "display": display}),
        );
        let ids: Vec<String> = pts
            .iter()
            .map(|p| {
                let (x, y) = (self.num(p[0]), self.num(p[1]));
                self.node("Point", json!({}), json!({"x": x, "y": y}))
            })
            .collect();
        let n = ids.len();
        let lines: Vec<String> = (0..if closed { n } else { n - 1 })
            .map(|i| {
                let ends = json!({"p1": ids[i], "p2": ids[(i + 1) % n]});
                self.node("Line", json!({}), ends)
            })
            .collect();
        let zero = self.num(0.0);
        let origin = self.node("Point", json!({}), json!({"x": zero, "y": zero}));
        let sketch = self.node(
            "Sketch",
            json!({}),
            json!({"plane": plane, "origin": origin, "elements": lines}),
        );
        let ty = if closed {
            "CustomClosedShape"
        } else {
            "CustomOpenShape"
        };
        let shape = self.node(
            ty,
            json!({}),
            json!({"sketch": sketch, "primitives": lines}),
        );
        (sketch, shape)
    }
    fn finish(self, root: &str) -> String {
        let types: Map<String, Value> = TYPES
            .iter()
            .enumerate()
            .map(|(i, t)| (t.to_string(), json!(i)))
            .collect();
        json!({"version": "2.0", "rootNodeId": root, "DAG": self.0, "serializableNodes": types})
            .to_string()
    }
}

#[derive(Clone, Copy)]
struct Plate {
    /// Everything is this many times the real size.
    scale: f64,
    /// Where the bend starts (mm along the plate).
    bend_from: f64,
    /// Degrees it turns by at one section, on top of the bend.
    kink: f64,
    ruled: bool,
    /// Sections are an L (two edges at 90°) instead of one straight line.
    angle_bar: bool,
    /// Cut a slot through the plate.
    slot: bool,
}

const PLATE: Plate = Plate {
    scale: 1.0,
    bend_from: 5000.0,
    kink: 0.0,
    ruled: false,
    angle_bar: false,
    slot: false,
};
const STATIONS: usize = 41;

impl Plate {
    fn dag(self) -> String {
        let mut d = Dag::default();
        let s = self.scale;
        let origin = d.frame(None, [0.0; 3]);
        let (mut sketches, mut shapes) = (Vec::new(), Vec::new());
        for i in 0..STATIONS {
            let z = 250.0 * i as f64;
            let bent = (z - self.bend_from).max(0.0) / 1000.0;
            // the bow: 0 to about 40 degrees off the centre line
            let (mut x, lean) = (11.0 * bent * bent * bent, 0.02 * bent);
            x += (z - 7000.0).max(0.0) * self.kink.to_radians().tan();
            let mut pts = vec![[x, 0.0], [x + 80.0 * lean.sin(), 80.0 * lean.cos()]];
            if self.angle_bar {
                pts.push([pts[1][0] + 60.0, pts[1][1]]);
            }
            let pts: Vec<[f64; 2]> = pts.iter().map(|p| p.map(|c| c * s)).collect();
            let (sketch, shape) = d.polyline(&origin, z * s, &pts, false);
            sketches.push(sketch);
            shapes.push(shape);
        }
        let (ruled, no, yes) = (d.flag(self.ruled), d.flag(false), d.flag(true));
        let loft = d.node(
            "SurfaceLoft",
            json!({"guides": []}),
            json!({"shapes": shapes, "sketchs": sketches, "ruled": ruled, "closed": no}),
        );
        let t = d.num(-8.0 * s);
        let mut ops = vec![d.node(
            "Thicken",
            json!({}),
            json!({"surface": loft, "thickness": t, "both_sides": no}),
        )];
        if self.slot {
            // an open notch in the lower edge, in the flat and in the bend
            for z in [2100.0, 8100.0] {
                let sq = [
                    [-900.0, -10.0],
                    [900.0, -10.0],
                    [900.0, 30.0],
                    [-900.0, 30.0],
                ]
                .map(|p| p.map(|c| c * s));
                let (sketch, shape) = d.polyline(&origin, z * s, &sq, true);
                let (a, b, taper) = (d.num(0.0), d.num(60.0 * s), d.num(0.0));
                ops.push(d.node(
                    "Extrusion",
                    json!({}),
                    json!({"shape": [shape], "sketch": sketch, "start": a, "end": b,
                           "cut": yes, "taper": taper}),
                ));
            }
        }
        let name = d.node("StringParameter", json!({"value": "plate"}), json!({}));
        let root = d.node(
            "PartRoot",
            json!({"planes": [], "anchors": []}),
            json!({"frame": origin, "name": name, "operations": ops}),
        );
        d.finish(&root)
    }

    fn solid(self) -> Solid {
        let mut r = compile_json(&self.dag()).unwrap();
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.parts.len(), 1);
        r.parts.remove(0).solid
    }
}

/// Edges not shared by exactly two triangles.
fn bad_edges(m: &TriMesh) -> usize {
    let mut uses: HashMap<(usize, usize), u32> = HashMap::new();
    for t in &m.tris {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            *uses.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    uses.values().filter(|&&n| n != 2).count()
}

/// The largest angle (degrees) under `limit` between two facets that meet.
fn largest_smooth_angle(m: &TriMesh, limit: f64) -> f64 {
    let normal = |t: &[usize; 3]| -> Pnt {
        let [a, b, c] = t.map(|i| m.verts[i]);
        (b - a).cross(c - a).normalized()
    };
    let mut first: HashMap<(usize, usize), Pnt> = HashMap::new();
    let mut most = 0.0_f64;
    for t in &m.tris {
        let n = normal(t);
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            if let Some(o) = first.insert((a.min(b), a.max(b)), n) {
                let deg = o.cross(n).norm().atan2(o.dot(n)).to_degrees();
                if deg < limit {
                    most = most.max(deg);
                }
            }
        }
    }
    most
}

fn counts(s: &Solid) -> (usize, usize, usize) {
    let t = face_topology(s);
    (s.mesh().tris.len(), t.face_count as usize, t.edges.len())
}

#[test]
fn a_smooth_plate_is_six_faces_with_triangles_only_where_it_bends() {
    let s = PLATE.solid();
    let (tris, faces, edges) = counts(&s);
    assert_eq!((faces, edges), (6, 12));
    assert_eq!(bad_edges(s.mesh()), 0);
    // It took 64 columns across the straight 80 mm: 10 000 triangles.
    assert!((300..1500).contains(&tris), "{tris} triangles");
    // The default mesh steps 5.625 degrees at a time.
    let bend = largest_smooth_angle(s.mesh(), 45.0);
    assert!(bend < 5.7, "facets meet at {bend} degrees");
}

#[test]
fn a_plate_that_turns_at_one_section_is_rounded_there() {
    let s = Plate { kink: 7.0, ..PLATE }.solid();
    let (_, faces, edges) = counts(&s);
    assert_eq!((faces, edges), (6, 12));
    assert_eq!(bad_edges(s.mesh()), 0);
    let bend = largest_smooth_angle(s.mesh(), 45.0);
    assert!(bend < 5.7, "facets meet at {bend} degrees");
}

#[test]
fn alike_plates_have_the_same_faces() {
    for bend_from in [3000.0, 4000.0, 5100.0, 6000.0, 7900.0] {
        let s = Plate { bend_from, ..PLATE }.solid();
        let (_, faces, edges) = counts(&s);
        assert_eq!((faces, edges), (6, 12), "bend from {bend_from}");
        assert_eq!(bad_edges(s.mesh()), 0);
    }
}

#[test]
fn a_corner_in_the_section_keeps_its_faces_apart() {
    let s = Plate {
        angle_bar: true,
        ..PLATE
    }
    .solid();
    let (_, faces, edges) = counts(&s);
    // Two sides of two flanges, two long edges, one flat end, and the end in
    // the bow, whose two walls (one per flange) are not in one plane.
    assert_eq!((faces, edges), (9, 19));
    assert_eq!(bad_edges(s.mesh()), 0);
    // Both flanges are 8 mm thick up to the mitre at their corner.
    let flat = Plate {
        angle_bar: true,
        bend_from: 1e9,
        ..PLATE
    }
    .solid();
    let want = (80.0 * 8.0 + 68.0 * 8.0) * 10_000.0;
    let v = flat.volume();
    assert!((v - want).abs() < 1e-6 * want, "{v}");
}

#[test]
fn a_ruled_loft_stays_straight_between_its_sections() {
    let ruled = Plate {
        ruled: true,
        ..PLATE
    }
    .solid();
    let (tris, _, _) = counts(&ruled);
    assert_eq!(bad_edges(ruled.mesh()), 0);
    // 40 spans, 2 triangles on each of 4 sides, 2 at each end
    assert!(tris <= 40 * 8 + 4, "{tris} triangles");
    let (v, w) = (ruled.volume(), PLATE.solid().volume());
    assert!((v - w).abs() < 5e-3 * v, "{v} {w}");
}

#[test]
fn faces_survive_a_boolean() {
    let whole = PLATE.solid();
    let cut = Plate {
        slot: true,
        ..PLATE
    }
    .solid();
    assert_eq!(bad_edges(cut.mesh()), 0);
    assert!(cut.volume() < whole.volume());
    // Each notch splits the lower edge face and adds three walls.
    assert_eq!(counts(&cut).1, 6 + 2 * (1 + 3));
}

#[test]
fn detail_does_not_depend_on_size() {
    let base = PLATE.solid();
    let want = counts(&base);
    for scale in [1e-3, 1e-2, 0.1, 10.0] {
        let s = Plate { scale, ..PLATE }.solid();
        assert_eq!(counts(&s), want, "scale {scale}");
        assert_eq!(bad_edges(s.mesh()), 0, "scale {scale}");
        let v = s.volume() / scale.powi(3);
        assert!((v - base.volume()).abs() < 1e-6 * v, "scale {scale}: {v}");
    }
}

#[test]
fn a_finer_tolerance_only_adds_detail() {
    let dag = CompilerInputDag::from_json(&PLATE.dag()).unwrap();
    let tris = |mp| compile(&dag, mp).parts[0].solid.mesh().tris.len();
    let normal = tris(MeshParams::default());
    assert!(tris(MeshParams::from_tolerances(0.0, 0.02)) > normal);
    assert!(tris(MeshParams::from_tolerances(0.05, 0.0)) > normal);
}
