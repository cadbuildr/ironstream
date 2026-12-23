//! Sheet-metal bodies, ported from kernel-solidcore-native's
//! `geometry/sheet_metal.rs` (itself a port of replicad's
//! `SheetMetal*.ts` nodes and `sheetmetal/{edgeResolve,edgeFrame,bendRegion,
//! faceOutline}.ts`).
//!
//! A [`SmBody`] is the solid built so far plus one [`Flange`] record per flat
//! panel (its frame and 2D outline) and one [`Bend`] record per bend: later
//! operations find their edge and bend side from those records, as replicad's
//! `SheetMetalBody` does.
//!
//! The source kernel builds B-rep curves and sweeps; IronStream solids are
//! watertight triangle meshes, so every profile here is a sampled polygon
//! (arcs at [`ARC_SEGS`] segments per full turn) extruded with `make_prism`,
//! bend sectors are prisms of sampled annular sectors, partial revolutions are
//! skinned rings, and B-rep record queries (edges, faces) go through the mesh
//! finders of [`crate::features`].

use super::edits::part_trsf;
use super::geom_helpers::resolve_shape_loop;
use super::sm_flat::{bend_line, outline_to_bends, BendLine};
use crate::dag::{dep_id, dep_ids, DagNode};
use crate::features;
use crate::state::{Curve2, OpResult, OpShape, State};
use ironstream::prelude::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::f64::consts::{FRAC_PI_2, PI, TAU};

/// Facets per full turn for bend arcs and other curved sheet-metal sections.
const ARC_SEGS: f64 = 64.0;

type P2 = [f64; 2];
type R<T> = Result<T, String>;

// ===================================================================
// Records
// ===================================================================

/// A flat panel: frame (origin, unit x / y; normal = x × y), thickness and
/// 2D outline in the frame, plus holes cut through it.
#[derive(Clone, Debug)]
pub struct Flange {
    /// The node that made it (BaseFlange / EdgeFlange id, ...).
    pub id: String,
    pub origin: Pnt,
    pub x: Pnt,
    pub y: Pnt,
    pub thickness: f64,
    pub outline: Vec<P2>,
    pub cutouts: Vec<Vec<P2>>,
}

impl Flange {
    pub fn normal(&self) -> Pnt {
        self.x.cross(self.y).normalized()
    }
    pub fn to_world(&self, p: P2) -> Pnt {
        self.origin + self.x * p[0] + self.y * p[1]
    }
    pub fn to_local(&self, p: Pnt) -> P2 {
        let d = p - self.origin;
        [d.dot(self.x), d.dot(self.y)]
    }
    /// Frame -> world (z along the normal).
    pub fn trsf(&self) -> Trsf {
        frame_trsf(self.origin, self.x, self.y, self.normal())
    }
}

#[derive(Clone, Debug)]
pub struct Bend {
    /// A point on the bend axis (world); the axis runs along `edge_dir`.
    pub axis_origin: Pnt,
    pub parent: String,
    pub child: String,
    /// The parent's bend edge (start, unit direction), world.
    pub edge_origin: Pnt,
    pub edge_dir: Pnt,
    pub edge_len: f64,
    /// Signed bend angle (radians).
    pub angle: f64,
    pub radius: f64,
    pub k_factor: f64,
}

/// A 2D similarity placement p' = m·p + t.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    m: [[f64; 2]; 2],
    t: [f64; 2],
}

impl Place {
    const IDENTITY: Place = Place {
        m: [[1.0, 0.0], [0.0, 1.0]],
        t: [0.0, 0.0],
    };
    fn at(&self, p: P2) -> P2 {
        [
            self.m[0][0] * p[0] + self.m[0][1] * p[1] + self.t[0],
            self.m[1][0] * p[0] + self.m[1][1] * p[1] + self.t[1],
        ]
    }
    fn trsf(&self) -> Trsf {
        Trsf {
            m: [
                [self.m[0][0], self.m[0][1], 0.0],
                [self.m[1][0], self.m[1][1], 0.0],
                [0.0, 0.0, 1.0],
            ],
            t: [self.t[0], self.t[1], 0.0],
        }
    }
}

/// A sheet-metal body: the solid so far plus its flange and bend records.
#[derive(Clone, Debug)]
pub struct SmBody {
    pub solid: Solid,
    pub flanges: Vec<Flange>,
    pub bends: Vec<Bend>,
    pub root: String,
    pub last: Option<String>,
    pub thickness: f64,
    pub radius: f64,
    pub k_factor: f64,
    /// Set by Unfold: the folded body and each flange's flat placement.
    pub flat: Option<Box<Flat>>,
    /// Set by SheetMetalLoftedBend: the developable ruling strip.
    pub loft: Option<Vec<super::sm_loft::Ruling>>,
    /// Each edge flange's standalone wall (flange + bend region), before it
    /// was fused into the body (replicad's `FlangeRecord.shape`).
    pub walls: Vec<(String, Solid)>,
}

#[derive(Clone, Debug)]
pub struct Flat {
    source: SmBody,
    fixed: String,
    places: HashMap<String, Place>,
    /// The 2D flat pattern (outlines + bend lines) for DXF export.
    pub pattern: FlatPattern,
}

/// A flat pattern in the fixed flange's local 2D frame, as replicad's Unfold
/// records it for DXF export (`flatOutlines2D` + `bendLines2D`): one closed
/// outline per laid-out flange and bend-allowance strip, in layout order,
/// then the cut-outs; one line per developed bend.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlatPattern {
    pub outlines: Vec<FlatOutline>,
    pub bend_lines: Vec<FlatBendLine>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlatOutline {
    /// Flange id, `<bend>-strip` or `<flange>-cut-<i>`.
    pub id: String,
    pub polyline: Vec<P2>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlatBendLine {
    /// `<parent flange>-<child flange>`.
    pub id: String,
    /// Signed bend angle (radians): >= 0 is "up", < 0 "down".
    pub angle: f64,
    pub start: P2,
    pub end: P2,
}

impl SmBody {
    fn flange(&self, id: &str) -> Option<&Flange> {
        self.flanges.iter().find(|f| f.id == id)
    }
    fn root_flange(&self) -> R<&Flange> {
        self.flange(&self.root)
            .or_else(|| self.flanges.first())
            .ok_or_else(|| "sheet-metal body has no flange".to_string())
    }
    /// The outline of `f` in the flat pattern: cut back to the tangent of every
    /// bend made on its edges.
    fn flat_outlines(&self, f: &Flange) -> Vec<Vec<P2>> {
        let lines: Vec<BendLine> = self
            .bends
            .iter()
            .filter(|b| b.parent == f.id)
            .map(|b| parent_bend_line(f, b))
            .collect();
        outline_to_bends(&f.outline, &lines)
    }
}

/// Where `bend` meets `parent`, the flange it was made on.
fn parent_bend_line(parent: &Flange, bend: &Bend) -> BendLine {
    let e0 = bend.edge_origin;
    let edge = [
        parent.to_local(e0),
        parent.to_local(e0 + bend.edge_dir * bend.edge_len),
    ];
    bend_line(
        material_side(&parent.outline, edge[0], edge[1]),
        centroid2(&parent.outline),
        edge,
        parent.to_local(bend.axis_origin),
    )
}

/// An `EdgeRef` node: a sketch line, a side of a flange, or an edge finder.
#[derive(Clone, Debug)]
pub struct SmEdgeRef {
    line: Option<String>,
    flange: Option<String>,
    finder: Option<String>,
    flange_edge: String,
}

// ===================================================================
// Dispatch
// ===================================================================

/// Node types handled here.
pub const KINDS: &[&str] = &[
    "EdgeRef",
    "SheetMetalBaseFlange",
    "SheetMetalToSolid",
    "SheetMetalEdgeFlange",
    "Unfold",
    "SheetMetalHem",
    "SheetMetalTab",
    "SheetMetalCut",
    "SheetMetalSketchedBend",
    "SheetMetalJog",
    "SheetMetalCornerRelief",
    "SheetMetalMiterFlange",
    "SheetMetalCornerBreak",
    "SheetMetalContourFlange",
    "SheetMetalDimple",
    "SheetMetalExtrudedHole",
    "SheetMetalBead",
    "SheetMetalFold",
    "SheetMetalFromSolid",
    "SheetMetalFormTool",
    // not built yet: the upstream body passes through
    "SheetMetalBend",
    "SheetMetalCornerSeam",
    "SheetMetalClosedCorner",
    "SheetMetalLoftedBend",
];

pub fn handles(ty: &str) -> bool {
    KINDS.contains(&ty)
}

pub fn process(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    if ty == "EdgeRef" {
        let flange_edge = node
            .params
            .get("flange_edge")
            .and_then(|v| v.as_str())
            .unwrap_or("FREE")
            .to_uppercase();
        state.sm_edge_refs.insert(
            id.to_string(),
            SmEdgeRef {
                line: dep_id(&node.deps, "line"),
                flange: dep_id(&node.deps, "flange"),
                finder: dep_id(&node.deps, "finder"),
                flange_edge,
            },
        );
        return;
    }
    if ty == "SheetMetalToSolid" {
        let Some(b) = dep_id(&node.deps, "body") else {
            state.error(format!("SheetMetalToSolid#{id}: needs a body"));
            return;
        };
        let solid = match state.sm_bodies.get(&b) {
            Some(sm) => sm.solid.clone(),
            None => match state.operations.get(&b) {
                Some(op) => op.solid.clone(),
                None => {
                    state.error(format!(
                        "SheetMetalToSolid#{id}: sheet-metal body {b} was not built"
                    ));
                    return;
                }
            },
        };
        // As replicad's sidecar: only the solid of an Unfold has a flat
        // pattern (a refold or any later sheet-metal edit drops it).
        let pattern = (state.type_of.get(&b).map(String::as_str) == Some("Unfold"))
            .then(|| state.sm_bodies.get(&b))
            .flatten()
            .and_then(|sm| sm.flat.as_ref())
            .map(|f| std::sync::Arc::new(f.pattern.clone()));
        put_op(state, id, solid);
        if let (Some(p), Some(op)) = (pattern, state.operations.get_mut(id)) {
            op.shape = OpShape::Flat(p);
        }
        return;
    }
    let r = match ty {
        "SheetMetalBaseFlange" => base_flange(state, id, node),
        "SheetMetalEdgeFlange" => edge_flange(state, id, node),
        "Unfold" => unfold(state, node),
        "SheetMetalHem" => hem(state, id, node),
        "SheetMetalTab" => tab(state, id, node),
        "SheetMetalCut" => sm_cut(state, node),
        "SheetMetalSketchedBend" => sketched_bend(state, id, node),
        "SheetMetalJog" => jog(state, id, node),
        "SheetMetalCornerRelief" => corner_relief(state, node),
        "SheetMetalMiterFlange" => miter_flange(state, id, node),
        "SheetMetalCornerBreak" => corner_break(state, node),
        "SheetMetalContourFlange" => contour_flange(state, id, node),
        "SheetMetalDimple" | "SheetMetalExtrudedHole" | "SheetMetalBead" => {
            forming(state, ty, node)
        }
        "SheetMetalFold" => fold(state, node),
        "SheetMetalFromSolid" => from_solid(state, id, node),
        "SheetMetalFormTool" => form_tool(state, id, node),
        "SheetMetalLoftedBend" => lofted_bend(state, id, node),
        "SheetMetalClosedCorner" => closed_corner(state, node),
        other => {
            // Not built yet: the upstream body.
            let up = ["body", "target", "previous", "shape"]
                .iter()
                .find_map(|k| dep_id(&node.deps, k));
            match up {
                Some(up) => {
                    state.error(format!(
                        "{other}#{id}: not modelled by the IronStream kernel; the upstream body is shown"
                    ));
                    upstream(state, &up)
                }
                None => Err(format!("{other} has no upstream body")),
            }
        }
    };
    match r {
        Ok(mut body) => {
            body.solid = body.solid.cleaned(1e-9);
            put_op(state, id, body.solid.clone());
            state.sm_bodies.insert(id.to_string(), body);
        }
        Err(e) => state.error(format!("{ty}#{id}: {e}")),
    }
}

fn put_op(state: &mut State, id: &str, solid: Solid) {
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: false,
            shape: OpShape::Other,
        },
    );
}

/// The sheet-metal body made by node `id` (a copy).
fn upstream(state: &State, id: &str) -> R<SmBody> {
    state
        .sm_bodies
        .get(id)
        .cloned()
        .ok_or_else(|| format!("sheet-metal body {id} was not built"))
}

fn parent_body(state: &State, node: &DagNode) -> R<SmBody> {
    let p = dep_id(&node.deps, "body").ok_or("needs a body")?;
    upstream(state, &p)
}

// ===================================================================
// Small helpers
// ===================================================================

fn num(state: &State, node: &DagNode, key: &str) -> Option<f64> {
    state.resolve_num(&dep_id(&node.deps, key))
}

fn param(node: &DagNode, key: &str, default: &str) -> String {
    node.params
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or(default)
        .to_string()
}

fn frame_trsf(o: Pnt, x: Pnt, y: Pnt, z: Pnt) -> Trsf {
    Trsf {
        m: [[x.x, y.x, z.x], [x.y, y.y, z.y], [x.z, y.z, z.z]],
        t: [o.x, o.y, o.z],
    }
}

/// A frame with the given axes (z = x × y) at `origin`.
fn frame_at(origin: Pnt, x: Pnt, y: Pnt) -> Trsf {
    frame_trsf(origin, x, y, x.cross(y))
}

/// The sketch plane of a node's `sketch` dep (world placement).
fn sketch_trsf(state: &State, node: &DagNode) -> Trsf {
    dep_id(&node.deps, "sketch")
        .and_then(|s| state.sketches.get(&s))
        .and_then(|si| si.plane_id.as_ref())
        .and_then(|p| state.planes.get(p).copied())
        .unwrap_or_else(Trsf::identity)
}

/// (origin, x, y, z) of a placement.
fn axes(t: &Trsf) -> (Pnt, Pnt, Pnt, Pnt) {
    (
        t.apply_point(Pnt::new(0.0, 0.0, 0.0)),
        t.apply_vector(Pnt::new(1.0, 0.0, 0.0)).normalized(),
        t.apply_vector(Pnt::new(0.0, 1.0, 0.0)).normalized(),
        t.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized(),
    )
}

/// A Plane (or Frame) node's world origin and unit normal.
fn plane_of(state: &State, id: &str) -> R<(Pnt, Pnt)> {
    let t = state
        .planes
        .get(id)
        .or_else(|| state.frames.get(id))
        .ok_or_else(|| format!("plane {id} not resolved"))?;
    let (o, _, _, z) = axes(t);
    Ok((o, z))
}

fn point2(state: &State, id: &str) -> R<P2> {
    state
        .points2d
        .get(id)
        .map(|p| [p.x, p.y])
        .ok_or_else(|| format!("point {id} missing"))
}

fn line_ends(state: &State, line: &str) -> R<(P2, P2)> {
    match state.curves.get(line) {
        Some(Curve2::Line { p1, p2 }) => Ok((point2(state, p1)?, point2(state, p2)?)),
        _ => Err(format!("line {line} missing")),
    }
}

/// A profile's loop in its own sketch's 2D coordinates.
fn local_loop(state: &State, shape: &str) -> R<Vec<P2>> {
    let l = resolve_shape_loop(state, shape, &Trsf::identity())
        .ok_or_else(|| format!("profile {shape} unresolved"))?;
    Ok(clean2(l.iter().map(|p| [p.x, p.y]).collect()))
}

/// Drop consecutive (and closing) duplicate points.
fn clean2(pts: Vec<P2>) -> Vec<P2> {
    let mut out: Vec<P2> = Vec::with_capacity(pts.len());
    for p in pts {
        if out
            .last()
            .is_none_or(|q| (q[0] - p[0]).hypot(q[1] - p[1]) > 1e-9)
        {
            out.push(p);
        }
    }
    while out.len() > 1 {
        let (a, b) = (out[0], out[out.len() - 1]);
        if (a[0] - b[0]).hypot(a[1] - b[1]) <= 1e-9 {
            out.pop();
        } else {
            break;
        }
    }
    out
}

fn clean3(pts: Vec<Pnt>) -> Vec<Pnt> {
    let mut out: Vec<Pnt> = Vec::with_capacity(pts.len());
    for p in pts {
        if out.last().is_none_or(|q| q.distance(p) > 1e-9) {
            out.push(p);
        }
    }
    while out.len() > 1 && out[0].distance(out[out.len() - 1]) <= 1e-9 {
        out.pop();
    }
    out
}

/// A planar polygon (world) extruded by `vec` (either winding).
fn prism_world(pts: Vec<Pnt>, vec: Pnt) -> Solid {
    let pts = clean3(pts);
    if pts.len() < 3 || vec.norm() < 1e-12 {
        return Solid::empty();
    }
    make_prism(&make_face(make_polygon(&pts)), vec)
}

/// A 2D polygon in frame `t` (z = 0 plane), extruded from z0 by `h`.
fn polygon_prism(t: &Trsf, poly: &[P2], z0: f64, h: f64) -> Solid {
    let pts: Vec<Pnt> = poly
        .iter()
        .map(|p| t.apply_point(Pnt::new(p[0], p[1], z0)))
        .collect();
    prism_world(pts, t.apply_vector(Pnt::new(0.0, 0.0, h)))
}

fn segs_for(sweep: f64) -> usize {
    ((sweep.abs() / (TAU / ARC_SEGS) - 1e-9).ceil() as usize).max(1)
}

fn circumcircle(a: P2, b: P2, c: P2) -> Option<(P2, f64)> {
    let d = 2.0 * (a[0] * (b[1] - c[1]) + b[0] * (c[1] - a[1]) + c[0] * (a[1] - b[1]));
    if d.abs() < 1e-14 {
        return None;
    }
    let (a2, b2, c2) = (
        a[0] * a[0] + a[1] * a[1],
        b[0] * b[0] + b[1] * b[1],
        c[0] * c[0] + c[1] * c[1],
    );
    let ux = (a2 * (b[1] - c[1]) + b2 * (c[1] - a[1]) + c2 * (a[1] - b[1])) / d;
    let uy = (a2 * (c[0] - b[0]) + b2 * (a[0] - c[0]) + c2 * (b[0] - a[0])) / d;
    Some(([ux, uy], (a[0] - ux).hypot(a[1] - uy)))
}

/// The circular arc from `a` through `m` to `b`, sampled: every point after
/// `a`, `b` included.
fn arc_pts(a: P2, m: P2, b: P2) -> Vec<P2> {
    let Some((c, r)) = circumcircle(a, m, b) else {
        return vec![b];
    };
    let ang = |p: P2| (p[1] - c[1]).atan2(p[0] - c[0]);
    let wrap = |x: f64| x.rem_euclid(TAU);
    let (aa, am, ab) = (ang(a), ang(m), ang(b));
    let s_ab = wrap(ab - aa);
    let sweep = if wrap(am - aa) <= s_ab {
        s_ab
    } else {
        s_ab - TAU
    };
    let n = segs_for(sweep);
    let mut out: Vec<P2> = (1..n)
        .map(|k| {
            let t = aa + sweep * k as f64 / n as f64;
            [c[0] + r * t.cos(), c[1] + r * t.sin()]
        })
        .collect();
    out.push(b);
    out
}

/// A closed 2D outline built from lines and three-point arcs.
struct Pen {
    pts: Vec<P2>,
}

impl Pen {
    fn new(p: P2) -> Self {
        Pen { pts: vec![p] }
    }
    fn line(&mut self, p: P2) {
        self.pts.push(p);
    }
    fn arc(&mut self, m: P2, b: P2) {
        let a = *self.pts.last().unwrap();
        self.pts.extend(arc_pts(a, m, b));
    }
    fn done(self) -> Vec<P2> {
        clean2(self.pts)
    }
}

fn point_in_polygon(p: P2, poly: &[P2]) -> bool {
    let mut inside = false;
    let n = poly.len();
    if n == 0 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let (a, b) = (poly[i], poly[j]);
        if (a[1] > p[1]) != (b[1] > p[1])
            && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0]
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// +1 when the material lies left of a→b, -1 right, 0 undecided.
fn material_side(poly: &[P2], a: P2, b: P2) -> i32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len = dx.hypot(dy);
    if len < 1e-12 || poly.len() < 3 {
        return 0;
    }
    let eps = (len * 1e-3).max(1e-4);
    let mid = [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0];
    let left = [mid[0] - dy / len * eps, mid[1] + dx / len * eps];
    let right = [mid[0] + dy / len * eps, mid[1] - dx / len * eps];
    match (point_in_polygon(left, poly), point_in_polygon(right, poly)) {
        (l, r) if l == r => 0,
        (true, _) => 1,
        _ => -1,
    }
}

fn centroid2(poly: &[P2]) -> Option<P2> {
    if poly.is_empty() {
        return None;
    }
    let n = poly.len() as f64;
    Some(
        poly.iter()
            .fold([0.0, 0.0], |s, p| [s[0] + p[0] / n, s[1] + p[1] / n]),
    )
}

/// A box around `s` grown by `pad` (corners).
fn bounds(s: &Solid, pad: f64) -> (Pnt, Pnt) {
    features::bound_of(s, pad)
}

/// The half space on the `normal` side of `point`, inside a box around `s`.
fn half_space_at(point: Pnt, normal: Pnt, s: &Solid) -> Solid {
    let (lo, hi) = bounds(s, 10.0 + 0.5 * diag(s));
    let n = normal.normalized();
    features::half_space(-n, -n.dot(point), lo, hi)
}

fn diag(s: &Solid) -> f64 {
    let b = s.bbox();
    if b.is_empty() {
        return 1.0;
    }
    Pnt::new(
        b.max[0] - b.min[0],
        b.max[1] - b.min[1],
        b.max[2] - b.min[2],
    )
    .norm()
}

/// Whether `p` lies inside the closed mesh `s` (ray parity, two rays).
fn inside(s: &Solid, p: Pnt) -> bool {
    let m = s.mesh();
    let cast = |d: Pnt| -> bool {
        let mut hits = 0;
        for t in &m.tris {
            let (a, b, c) = (m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
            let (e1, e2) = (b - a, c - a);
            let h = d.cross(e2);
            let det = e1.dot(h);
            if det.abs() < 1e-14 {
                continue;
            }
            let f = 1.0 / det;
            let s0 = p - a;
            let u = f * s0.dot(h);
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let q = s0.cross(e1);
            let v = f * d.dot(q);
            if v < 0.0 || u + v > 1.0 {
                continue;
            }
            if f * e2.dot(q) > 0.0 {
                hits += 1;
            }
        }
        hits % 2 == 1
    };
    let votes = [
        Pnt::new(0.5773, 0.5774, 0.5775),
        Pnt::new(-0.3121, 0.8122, -0.4930),
        Pnt::new(0.7071, -0.1, 0.7),
    ]
    .iter()
    .filter(|d| cast(d.normalized()))
    .count();
    votes >= 2
}

// ===================================================================
// Base flange
// ===================================================================

fn base_flange(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let id = id.to_string();
    let profile = dep_id(&node.deps, "profile")
        .or_else(|| dep_id(&node.deps, "shape"))
        .ok_or("BaseFlange needs a profile")?;
    let plane = sketch_trsf(state, node);
    let (o, x, y, z) = axes(&plane);
    let t = num(state, node, "thickness").unwrap_or(1.0);
    let world = resolve_shape_loop(state, &profile, &plane)
        .ok_or_else(|| format!("profile {profile} unresolved"))?;
    let solid = prism_world(world.clone(), z * t);
    let flange = Flange {
        id: id.clone(),
        origin: o,
        x,
        y,
        thickness: t,
        outline: Vec::new(),
        cutouts: Vec::new(),
    };
    let outline = clean2(world.iter().map(|p| flange.to_local(*p)).collect());
    Ok(SmBody {
        solid,
        flanges: vec![Flange { outline, ..flange }],
        bends: Vec::new(),
        root: id.clone(),
        last: Some(id),
        thickness: t,
        radius: num(state, node, "default_bend_radius").unwrap_or(t),
        k_factor: num(state, node, "default_k_factor").unwrap_or(0.44),
        flat: None,
        loft: None,
        walls: Vec::new(),
    })
}

// ===================================================================
// Edge references and frames
// ===================================================================

struct EdgeAxis {
    origin: Pnt,
    dir: Pnt,
    length: f64,
}

fn axis_between(a: Pnt, b: Pnt) -> R<EdgeAxis> {
    let d = b - a;
    let length = d.norm();
    if length < 1e-9 {
        return Err("EdgeRef: degenerate edge (endpoints coincide)".into());
    }
    Ok(EdgeAxis {
        origin: a,
        dir: d * (1.0 / length),
        length,
    })
}

/// replicad's resolveEdgeRef: a `line` in the root flange's sketch, a side
/// (FREE / START_SIDE / END_SIDE) of another operation's flange, or the
/// longest straight edge an edge finder selects.
fn resolve_edge(state: &State, consumer: &str, edge_ref: &str, body: &SmBody) -> R<EdgeAxis> {
    let er = state
        .sm_edge_refs
        .get(edge_ref)
        .ok_or_else(|| format!("EdgeRef {edge_ref} missing"))?;
    if let Some(line) = &er.line {
        let (a, b) = line_ends(state, line)?;
        let root = body.root_flange()?;
        return axis_between(root.to_world(a), root.to_world(b));
    }
    if let Some(producer) = &er.flange {
        let made = upstream(state, producer)?;
        let fid = made.last.clone().ok_or(
            "EdgeRef(flange=…): that operation does not create a flange — reference the \
             BaseFlange / EdgeFlange / Tab whose edge you want",
        )?;
        let rec = body
            .flange(&fid)
            .or_else(|| made.flange(&fid))
            .ok_or("EdgeRef(flange=…): flange is not part of this body")?;
        if rec.outline.len() < 3 {
            return Err("EdgeRef(flange=…): flange has no outline".into());
        }
        let (mut x0, mut x1, mut y0, mut y1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for p in &rec.outline {
            x0 = x0.min(p[0]);
            x1 = x1.max(p[0]);
            y0 = y0.min(p[1]);
            y1 = y1.max(p[1]);
        }
        let (a, b) = match er.flange_edge.as_str() {
            "FREE" => ([x0, y1], [x1, y1]),
            "START_SIDE" => ([x0, y0], [x0, y1]),
            "END_SIDE" => ([x1, y0], [x1, y1]),
            other => return Err(format!("EdgeRef: unknown flange_edge {other}")),
        };
        return axis_between(rec.to_world(a), rec.to_world(b));
    }
    if let Some(finder) = &er.finder {
        let rule = state
            .rules
            .get(finder)
            .map(|r| r.placed(&part_trsf(state, consumer)))
            .unwrap_or(features::Rule::All);
        let edges = features::select_edges(&features::find_edges(&body.solid), &rule);
        let best = edges
            .iter()
            .filter(|e| e.kind == features::EdgeKind::Line)
            .max_by(|a, b| a.length().total_cmp(&b.length()))
            .ok_or("EdgeFlange: edge_finder matched no edges")?;
        return axis_between(best.a, best.b);
    }
    Err("EdgeRef: neither a constructed `line` nor a `finder` was provided".into())
}

struct EdgeFrame {
    outward: Pnt,
    wall_normal: Pnt,
    bend_origin: Pnt,
    flange: String,
}

/// replicad's deriveEdgeFrame: the flange holding the edge, the in-plane
/// direction away from its material, and the bend-side face origin.
fn edge_frame(body: &SmBody, origin: Pnt, dir: Pnt, length: f64) -> R<EdgeFrame> {
    let mid = origin + dir * (length / 2.0);
    let mut best: Option<(&Flange, f64)> = None;
    for f in &body.flanges {
        let n = f.normal();
        let dist = (mid - f.origin).dot(n).abs();
        let in_plane = dir.dot(n).abs();
        if dist <= f.thickness + 1e-3 && in_plane < 1e-3 && best.is_none_or(|b| dist < b.1) {
            best = Some((f, dist));
        }
    }
    let flange = match best {
        Some((f, _)) => f,
        None => body.root_flange()?,
    };
    let a = flange.to_local(origin);
    let b = flange.to_local(origin + dir * length);
    let ed = [b[0] - a[0], b[1] - a[1]];
    let el = ed[0].hypot(ed[1]).max(1e-12);
    let mut perp = [-ed[1] / el, ed[0] / el];
    let side = material_side(&flange.outline, a, b);
    if side > 0 {
        perp = [-perp[0], -perp[1]];
    } else if side == 0 {
        let c = centroid2(&flange.outline).unwrap_or([0.0, 0.0]);
        let to_edge = [(a[0] + b[0]) / 2.0 - c[0], (a[1] + b[1]) / 2.0 - c[1]];
        if perp[0] * to_edge[0] + perp[1] * to_edge[1] < 0.0 {
            perp = [-perp[0], -perp[1]];
        }
    }
    let outward = (flange.x * perp[0] + flange.y * perp[1]).normalized();
    let normal = flange.normal();
    let normal_comp = (origin - flange.origin).dot(normal);
    Ok(EdgeFrame {
        outward,
        wall_normal: normal,
        bend_origin: origin + normal * (flange.thickness - normal_comp),
        flange: flange.id.clone(),
    })
}

// ===================================================================
// Bend region
// ===================================================================

struct BendRegion {
    solid: Solid,
    axis_origin: Pnt,
    trim: Solid,
    child_origin: Pnt,
    child_x: Pnt,
    child_y: Pnt,
}

/// A closed 2D profile on the plane through `origin` spanned by `outward`
/// (u) and `outward × edge` (v), extruded `len` along `edge` — replicad's
/// sketchOnPlane (y flipped) + extrude.
fn sweep_profile(pts: &[P2], origin: Pnt, outward: Pnt, edge: Pnt, len: f64) -> Solid {
    let up = outward.cross(edge);
    let world: Vec<Pnt> = pts
        .iter()
        .map(|p| origin + outward * p[0] + up * p[1])
        .collect();
    prism_world(world, edge * len)
}

/// replicad's buildBendRegion (cross-section of bend + wall, swept along the
/// edge), for the flange positions the schema offers.
#[allow(clippy::too_many_arguments)]
fn bend_region(
    origin: Pnt,
    edge: Pnt,
    outward: Pnt,
    wall_normal: Pnt,
    edge_len: f64,
    t: f64,
    r: f64,
    theta: f64,
    wall: f64,
    position: &str,
    k: f64,
) -> BendRegion {
    let (s, c) = theta.sin_cos();
    let (sh, ch) = (theta / 2.0).sin_cos();
    let ti_u = [-r + r * s, r - r * c];
    let to_u = [-r + (r + t) * s, r - (r + t) * c];
    let shift = match position {
        "material-inside" => -to_u[0],
        "material-outside" => -ti_u[0],
        "bend-centerline" => r - (r + k * t) * sh,
        _ => 0.0,
    };
    let ti = [ti_u[0] + shift, ti_u[1]];
    let to = [to_u[0] + shift, to_u[1]];
    let ax = [-r + shift, r];
    let tip_i = [ti[0] + wall * c, ti[1] + wall * s];
    let tip_o = [to[0] + wall * c, to[1] + wall * s];
    let outer_mid = [ax[0] + (r + t) * sh, ax[1] - (r + t) * ch];
    let inner_mid = [ax[0] + r * sh, ax[1] - r * ch];
    let top = [ax[0], 0.0];
    let bot = [ax[0], -t];
    let bent = theta.abs() > 1e-9;
    let mut pen = Pen::new(bot);
    if bent {
        pen.arc(outer_mid, to);
    }
    pen.line(tip_o);
    pen.line(tip_i);
    pen.line(ti);
    if bent {
        pen.arc(inner_mid, top);
    }
    let solid = sweep_profile(&pen.done(), origin, outward, edge, edge_len);

    let reach = ax[0].abs() + r + t + 1.0;
    let m_y = (t * 0.05).max(1e-4);
    let q = [
        [ax[0], -t - m_y],
        [ax[0] + reach, -t - m_y],
        [ax[0] + reach, 0.0],
        [ax[0], 0.0],
    ];
    let trim = sweep_profile(&q, origin, outward, edge, edge_len);

    let world = |p: P2| origin + outward * p[0] + wall_normal * p[1];
    BendRegion {
        solid,
        axis_origin: world(ax),
        trim,
        child_origin: world(ti),
        child_x: edge.normalized(),
        child_y: (outward * c + wall_normal * s).normalized(),
    }
}

fn flange_position(node: &DagNode) -> String {
    let v = param(node, "flange_position", "MATERIAL_INSIDE")
        .trim()
        .to_lowercase()
        .replace('_', "-");
    match v.as_str() {
        "material-inside" | "material-outside" | "bend-from-virtual-sharp" => v,
        "bend-outside" => "bend-from-virtual-sharp".into(),
        _ => "material-inside".into(),
    }
}

struct FlangeSpec {
    wall: f64,
    /// Signed, radians.
    angle: f64,
    radius: f64,
    k_factor: f64,
    position: String,
    gap: f64,
}

fn edge_flange(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    if body.flanges.is_empty() {
        return Err("EdgeFlange: the parent body has no flat flange records".into());
    }
    let edge_ref = dep_id(&node.deps, "edge").ok_or("EdgeFlange needs an edge")?;
    let axis = resolve_edge(state, id, &edge_ref, &body)?;
    let spec = FlangeSpec {
        wall: num(state, node, "length").ok_or("EdgeFlange needs a length")?,
        angle: num(state, node, "bend_angle").unwrap_or(90.0).to_radians(),
        radius: num(state, node, "bend_radius").unwrap_or(body.radius),
        k_factor: num(state, node, "k_factor").unwrap_or(body.k_factor),
        position: flange_position(node),
        gap: num(state, node, "gap").unwrap_or(0.0).max(0.0),
    };
    let relief = param(node, "relief", "NONE");
    if !relief.eq_ignore_ascii_case("NONE") {
        return Err(format!(
            "EdgeFlange: relief {relief} is not built by this kernel yet"
        ));
    }
    add_edge_flange(&mut body, id, &axis, &spec)?;
    Ok(body)
}

/// replicad's SheetMetalEdgeFlange body: bend + wall on `axis`, recorded as
/// flange `id`.
fn add_edge_flange(body: &mut SmBody, id: &str, axis: &EdgeAxis, spec: &FlangeSpec) -> R<()> {
    let gap = spec.gap;
    let edge_len = axis.length - 2.0 * gap;
    if edge_len <= 1e-6 {
        return Err("EdgeFlange: gap leaves no edge to flange".into());
    }
    let dir = axis.dir;
    let origin = axis.origin + dir * gap;
    let t = body.thickness;
    let (r, k, angle, wall) = (spec.radius, spec.k_factor, spec.angle, spec.wall);
    let frame = edge_frame(body, origin, dir, edge_len)?;
    let back = angle < 0.0;
    let (wall_normal, edge_dir, bend_origin) = if back {
        (
            -frame.wall_normal,
            -dir,
            frame.bend_origin + frame.wall_normal * (-t) + dir * edge_len,
        )
    } else {
        (frame.wall_normal, dir, frame.bend_origin)
    };
    let region = bend_region(
        bend_origin,
        edge_dir,
        frame.outward,
        wall_normal,
        edge_len,
        t,
        r,
        angle.abs(),
        wall,
        &spec.position,
        k,
    );
    let trimmed = cut(&body.solid, &region.trim);
    if trimmed.is_empty() {
        return Err("EdgeFlange: trimming the parent left nothing".into());
    }
    body.solid = fuse(&trimmed, &region.solid);
    body.walls.push((id.to_string(), region.solid.clone()));
    body.bends.push(Bend {
        axis_origin: region.axis_origin,
        parent: frame.flange.clone(),
        child: id.to_string(),
        edge_origin: if back {
            origin + dir * edge_len
        } else {
            origin
        },
        edge_dir,
        edge_len,
        angle,
        radius: r,
        k_factor: k,
    });
    body.flanges.push(Flange {
        id: id.to_string(),
        origin: region.child_origin,
        x: region.child_x,
        y: region.child_y,
        thickness: t,
        outline: vec![[0.0, 0.0], [edge_len, 0.0], [edge_len, wall], [0.0, wall]],
        cutouts: Vec::new(),
    });
    body.last = Some(id.to_string());
    Ok(())
}

// ===================================================================
// Unfold
// ===================================================================

fn unit2(a: P2, b: P2) -> Option<P2> {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let l = dx.hypot(dy);
    (l >= 1e-9).then(|| [dx / l, dy / l])
}

fn sign_or(x: f64, d: f64) -> f64 {
    if x > 0.0 {
        1.0
    } else if x < 0.0 {
        -1.0
    } else {
        d
    }
}

/// replicad's alignPlacement: map segment `src` onto `dst`, the source's
/// material landing on the side of `dst` away from `away_from`.
fn align(
    src: [P2; 2],
    dst: [P2; 2],
    src_centroid: Option<P2>,
    away_from: Option<P2>,
) -> Option<Place> {
    let us = unit2(src[0], src[1])?;
    let ud = unit2(dst[0], dst[1])?;
    let ns = [-us[1], us[0]];
    let nd = [-ud[1], ud[0]];
    let bc = src_centroid.map_or(1.0, |c| {
        (c[0] - src[0][0]) * ns[0] + (c[1] - src[0][1]) * ns[1]
    });
    let away = away_from.map_or(-1.0, |c| {
        (c[0] - dst[0][0]) * nd[0] + (c[1] - dst[0][1]) * nd[1]
    });
    let sigma = -sign_or(away, -1.0) * sign_or(bc, 1.0);
    let m = [
        [
            ud[0] * us[0] + sigma * nd[0] * ns[0],
            ud[0] * us[1] + sigma * nd[0] * ns[1],
        ],
        [
            ud[1] * us[0] + sigma * nd[1] * ns[0],
            ud[1] * us[1] + sigma * nd[1] * ns[1],
        ],
    ];
    let t = [
        dst[0][0] - (m[0][0] * src[0][0] + m[0][1] * src[0][1]),
        dst[0][1] - (m[1][0] * src[0][0] + m[1][1] * src[0][1]),
    ];
    Some(Place { m, t })
}

/// replicad's pickFixedFlange: the flange one of whose faces lies on the plane.
fn fixed_flange(state: &State, body: &SmBody, plane: Option<String>) -> R<String> {
    let Some(plane) = plane else {
        return Ok(body.root.clone());
    };
    let (o, n) = plane_of(state, &plane)?;
    let t = body.thickness;
    for f in &body.flanges {
        if f.normal().dot(n).abs() < 0.999 {
            continue;
        }
        let z = (o - f.origin).dot(f.normal());
        if [0.0, t, -t].iter().any(|v| (z - v).abs() < 0.05) {
            return Ok(f.id.clone());
        }
    }
    Err("Unfold: fixed_face does not lie on any flange face".into())
}

/// Union of prisms (`t` thick, on frame `m`) of the `layouts`, minus `holes`.
fn flat_solid(m: &Trsf, layouts: &[Vec<P2>], holes: &[Vec<P2>], t: f64) -> R<Solid> {
    let plates: Vec<Solid> = layouts
        .iter()
        .filter(|p| p.len() >= 3 && area2(p).abs() > 1e-9)
        .map(|p| polygon_prism(m, p, 0.0, t))
        .filter(|s| !s.is_empty())
        .collect();
    if plates.is_empty() {
        return Err("Unfold: no flat outline".into());
    }
    let mut flat = if plates.len() == 1 {
        plates[0].clone()
    } else {
        fuse_all(&plates)
    };
    let tools: Vec<Solid> = holes
        .iter()
        .filter(|p| p.len() >= 3 && area2(p).abs() > 1e-9)
        .map(|p| polygon_prism(m, p, -1.0, t + 2.0))
        .collect();
    if !tools.is_empty() {
        let tool = if tools.len() == 1 {
            tools[0].clone()
        } else {
            fuse_all(&tools)
        };
        flat = cut(&flat, &tool);
    }
    Ok(flat)
}

fn area2(p: &[P2]) -> f64 {
    let n = p.len();
    (0..n)
        .map(|i| p[i][0] * p[(i + 1) % n][1] - p[(i + 1) % n][0] * p[i][1])
        .sum::<f64>()
        / 2.0
}

/// replicad's Unfold: lay every flange out flat around the fixed one, each
/// bend developed as a strip of its neutral-fibre length between the two bend
/// tangents, and extrude the union by the thickness on the fixed flange's
/// plane.
fn unfold(state: &State, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    if let Some(rulings) = body.loft.clone() {
        return unfold_lofted(body, &rulings);
    }
    let source = body.clone();
    if body.flanges.is_empty() {
        return Err("Unfold: this body has no flange records to develop".into());
    }
    let t = body.thickness;
    let fixed_id = fixed_flange(state, &body, dep_id(&node.deps, "fixed_face"))?;
    let fixed = body
        .flange(&fixed_id)
        .ok_or("Unfold: fixed flange not found")?
        .clone();
    let mut layouts: Vec<Vec<P2>> = Vec::new();
    let mut holes: Vec<Vec<P2>> = Vec::new();
    let mut placed_at: HashMap<String, Place> = HashMap::new();
    // The DXF view of the same layout: outlines (ids as replicad's) and bend lines.
    let mut outline_ids: Vec<String> = Vec::new();
    let mut hole_ids: Vec<String> = Vec::new();
    let mut bend_lines: Vec<FlatBendLine> = Vec::new();
    let mut place_flange = |f: &Flange,
                            p: Place,
                            layouts: &mut Vec<Vec<P2>>,
                            outline_ids: &mut Vec<String>,
                            placed_at: &mut HashMap<String, Place>| {
        for (i, poly) in source.flat_outlines(f).iter().enumerate() {
            layouts.push(poly.iter().map(|q| p.at(*q)).collect());
            outline_ids.push(match i {
                0 => f.id.clone(),
                _ => format!("{}-part-{}", f.id, i + 1),
            });
        }
        for c in &f.cutouts {
            holes.push(c.iter().map(|q| p.at(*q)).collect());
            hole_ids.push(f.id.clone());
        }
        placed_at.insert(f.id.clone(), p);
    };
    place_flange(
        &fixed,
        Place::IDENTITY,
        &mut layouts,
        &mut outline_ids,
        &mut placed_at,
    );
    let mut queue = VecDeque::from([fixed_id.clone()]);
    while let Some(id) = queue.pop_front() {
        let known_place = placed_at[&id];
        for bend in body
            .bends
            .iter()
            .filter(|b| b.parent == id || b.child == id)
        {
            let (Some(parent), Some(child)) = (body.flange(&bend.parent), body.flange(&bend.child))
            else {
                continue;
            };
            let known_is_parent = bend.parent == id;
            let other = if known_is_parent { child } else { parent };
            if placed_at.contains_key(&other.id) {
                continue;
            }
            let arc = (bend.radius + bend.k_factor * t) * bend.angle.abs();
            // The strip starts at the bend tangent, not at the parent's edge.
            let line = parent_bend_line(parent, bend);
            let fold_child = [[0.0, -arc], [bend.edge_len, -arc]];
            let inside_child = centroid2(&child.outline);
            let (src_fold, src_inside, dst_local, dst_inside) = if known_is_parent {
                (fold_child, inside_child, line.fold, Some(line.inside))
            } else {
                (line.fold, Some(line.inside), fold_child, inside_child)
            };
            let dst = [known_place.at(dst_local[0]), known_place.at(dst_local[1])];
            let Some(p) = align(
                src_fold,
                dst,
                src_inside,
                dst_inside.map(|q| known_place.at(q)),
            ) else {
                continue;
            };
            let other = other.clone();
            place_flange(&other, p, &mut layouts, &mut outline_ids, &mut placed_at);
            let child_place = if known_is_parent { p } else { known_place };
            let bend_id = format!("{}-{}", bend.parent, bend.child);
            bend_lines.push(FlatBendLine {
                id: bend_id.clone(),
                angle: bend.angle,
                start: child_place.at(fold_child[0]),
                end: child_place.at(fold_child[1]),
            });
            if arc > 1e-6 {
                let strip = [
                    [0.0, -arc],
                    [bend.edge_len, -arc],
                    [bend.edge_len, 0.0],
                    [0.0, 0.0],
                ];
                layouts.push(strip.iter().map(|q| child_place.at(*q)).collect());
                outline_ids.push(format!("{bend_id}-strip"));
            }
            queue.push_back(other.id.clone());
        }
    }
    body.solid = flat_solid(&fixed.trsf(), &layouts, &holes, t)?;
    // replicad keeps outlines with >= 3 points, then every cut-out.
    let mut outlines: Vec<FlatOutline> = outline_ids
        .into_iter()
        .zip(layouts)
        .filter(|(_, p)| p.len() >= 3)
        .map(|(id, polyline)| FlatOutline { id, polyline })
        .collect();
    outlines.extend(
        hole_ids
            .into_iter()
            .zip(holes)
            .enumerate()
            .map(|(i, (id, polyline))| FlatOutline {
                id: format!("{id}-cut-{i}"),
                polyline,
            }),
    );
    body.flat = Some(Box::new(Flat {
        source,
        fixed: fixed_id,
        places: placed_at,
        pattern: FlatPattern {
            outlines,
            bend_lines,
        },
    }));
    Ok(body)
}

// ===================================================================
// Hem / tab / cut
// ===================================================================

/// replicad's SheetMetalHem: a 180° (closed / open), 200° (teardrop) or 270°
/// (rolled) bend region on the edge, material inside.
fn hem(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    if body.flanges.is_empty() {
        return Err("Hem: the parent body has no flat flange records".into());
    }
    let t = body.thickness;
    let edge_ref = dep_id(&node.deps, "edge").ok_or("Hem needs an edge")?;
    let axis = resolve_edge(state, id, &edge_ref, &body)?;
    let frame = edge_frame(&body, axis.origin, axis.dir, axis.length)?;
    let kind = param(node, "hem_type", "CLOSED").to_uppercase();
    let g = num(state, node, "gap_or_radius").unwrap_or(0.0);
    let r = match kind.as_str() {
        "CLOSED" => (g * 0.5).max(t * 0.5),
        "ROLLED" => g.max(t),
        _ => g.max(t * 0.5),
    };
    let angle = match kind.as_str() {
        "TEARDROP" => 200.0_f64,
        "ROLLED" => 270.0,
        _ => 180.0,
    }
    .to_radians();
    let k = num(state, node, "k_factor").unwrap_or(body.k_factor);
    let wall = num(state, node, "length").unwrap_or(5.0);
    let region = bend_region(
        frame.bend_origin,
        axis.dir,
        frame.outward,
        frame.wall_normal,
        axis.length,
        t,
        r,
        angle,
        wall,
        "material-inside",
        k,
    );
    let trimmed = cut(&body.solid, &region.trim);
    if trimmed.is_empty() {
        return Err("Hem: trimming the parent left nothing".into());
    }
    body.solid = fuse(&trimmed, &region.solid);
    body.bends.push(Bend {
        axis_origin: region.axis_origin,
        parent: frame.flange.clone(),
        child: id.to_string(),
        edge_origin: axis.origin,
        edge_dir: axis.dir,
        edge_len: axis.length,
        angle,
        radius: r,
        k_factor: k,
    });
    body.flanges.push(Flange {
        id: id.to_string(),
        origin: region.child_origin,
        x: region.child_x,
        y: region.child_y,
        thickness: t,
        outline: vec![
            [0.0, 0.0],
            [axis.length, 0.0],
            [axis.length, wall],
            [0.0, wall],
        ],
        cutouts: Vec::new(),
    });
    Ok(body)
}

/// replicad's SheetMetalTab: the profile extruded by the thickness on its
/// sketch, fused, recorded as a new flat flange.
fn tab(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let t = body.thickness;
    let profile = dep_id(&node.deps, "profile").ok_or("Tab needs a profile")?;
    let plane = sketch_trsf(state, node);
    let (o, x, y, z) = axes(&plane);
    let world = resolve_shape_loop(state, &profile, &plane)
        .ok_or_else(|| format!("profile {profile} unresolved"))?;
    let shape = prism_world(world.clone(), z * t);
    body.solid = fuse(&body.solid, &shape);
    let mut f = Flange {
        id: id.to_string(),
        origin: o,
        x,
        y,
        thickness: t,
        outline: Vec::new(),
        cutouts: Vec::new(),
    };
    f.outline = clean2(world.iter().map(|p| f.to_local(*p)).collect());
    body.flanges.push(f);
    body.last = Some(id.to_string());
    Ok(body)
}

/// The flange one of whose faces holds the points (centroid inside its
/// outline) — replicad's findFlange.
fn find_flange(body: &SmBody, world: &[Pnt], normal: Pnt) -> Option<usize> {
    let t = body.thickness;
    let n = world.len().max(1) as f64;
    let c = world
        .iter()
        .fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p * (1.0 / n));
    body.flanges.iter().position(|f| {
        if f.normal().dot(normal).abs() < 0.999 {
            return false;
        }
        let z = (c - f.origin).dot(f.normal());
        if ![0.0, t, -t].iter().any(|v| (z - v).abs() < 0.05) {
            return false;
        }
        f.outline.len() < 3 || point_in_polygon(f.to_local(c), &f.outline)
    })
}

/// replicad's SheetMetalCut: a through-cut of the profile normal to its
/// sketch, recorded as a cut-out of the flange it lies on.
fn sm_cut(state: &State, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let t = body.thickness;
    let profile = dep_id(&node.deps, "profile").ok_or("SheetMetalCut needs a profile")?;
    let plane = sketch_trsf(state, node);
    let (_, _, _, z) = axes(&plane);
    let world = resolve_shape_loop(state, &profile, &plane)
        .ok_or_else(|| format!("profile {profile} unresolved"))?;
    let tool = prism_world(
        world.iter().map(|p| *p - z * (t + 1.0)).collect(),
        z * (2.0 * (t + 1.0)),
    );
    body.solid = cut(&body.solid, &tool);
    if body.solid.is_empty() {
        return Err("SheetMetalCut removed the whole body".into());
    }
    match find_flange(&body, &world, z) {
        Some(fi) => {
            let f = &mut body.flanges[fi];
            let local = world.iter().map(|p| f.to_local(*p)).collect();
            f.cutouts.push(local);
        }
        None => {
            return Err(
                "SheetMetalCut: the profile's sketch does not lie on any flange face — sketch on \
                 a plane coincident with one face of the flange you want to cut"
                    .into(),
            )
        }
    }
    Ok(body)
}

// ===================================================================
// Interior (sketched) bend
// ===================================================================

/// replicad's buildInteriorBend: fold the material on one side of a line
/// across the root flange (the side away from `fixed_point`).
#[allow(clippy::too_many_arguments)]
fn interior_bend(
    body: &mut SmBody,
    id: &str,
    start: Pnt,
    end: Pnt,
    r: f64,
    k: f64,
    angle: f64,
    position: &str,
    fixed_point: Option<Pnt>,
) -> R<()> {
    let root = body.root_flange()?.clone();
    let t = body.thickness;
    let edge_dir = (end - start).normalized();
    let edge_len = (end - start).norm();
    let wall_normal = root.normal();
    let mut outward = edge_dir.cross(wall_normal).normalized();
    let normal_comp = (start - root.origin).dot(wall_normal);
    let bend_origin = start + wall_normal * (t - normal_comp);
    let bb = body.solid.bbox();
    let (mut max_plus, mut max_minus) = (0.0_f64, 0.0_f64);
    for xi in [bb.min[0], bb.max[0]] {
        for yi in [bb.min[1], bb.max[1]] {
            for zi in [bb.min[2], bb.max[2]] {
                let p = (Pnt::new(xi, yi, zi) - bend_origin).dot(outward);
                max_plus = max_plus.max(p);
                max_minus = max_minus.max(-p);
            }
        }
    }
    let fixed_side = fixed_point.map_or(0.0, |p| (p - bend_origin).dot(outward));
    if fixed_side > 1e-6 || (fixed_side.abs() <= 1e-6 && max_plus < 1e-6 && max_minus > 1e-6) {
        outward = -outward;
        std::mem::swap(&mut max_plus, &mut max_minus);
    }
    let wall = max_plus;
    if wall < 1e-6 {
        return Err("SheetMetalSketchedBend: interior line has no material to fold".into());
    }
    let region = bend_region(
        bend_origin,
        edge_dir,
        outward,
        wall_normal,
        edge_len,
        t,
        r,
        angle,
        wall,
        position,
        k,
    );
    let tangent_u = (region.axis_origin - bend_origin).dot(outward);
    let u0 = tangent_u.min(0.0) - 1e-3;
    let u_end = wall + r + t + 2.0;
    let m_y = (t * 0.5).max(0.5);
    let q = [
        [u0, -t - m_y],
        [u_end, -t - m_y],
        [u_end, t + m_y],
        [u0, t + m_y],
    ];
    let over = 2.0;
    let trim = sweep_profile(
        &q,
        bend_origin + edge_dir * (-over),
        outward,
        edge_dir,
        edge_len + 2.0 * over,
    );
    let panel = cut(&body.solid, &trim);
    if panel.is_empty() {
        return Err("interior bend: trimming left nothing".into());
    }
    body.solid = fuse(&panel, &region.solid);
    body.bends.push(Bend {
        axis_origin: region.axis_origin,
        parent: root.id.clone(),
        child: id.to_string(),
        edge_origin: bend_origin,
        edge_dir,
        edge_len,
        angle,
        radius: r,
        k_factor: k,
    });
    body.flanges.push(Flange {
        id: id.to_string(),
        origin: region.child_origin,
        x: region.child_x,
        y: region.child_y,
        thickness: t,
        outline: vec![[0.0, 0.0], [edge_len, 0.0], [edge_len, wall], [0.0, wall]],
        cutouts: Vec::new(),
    });
    Ok(())
}

fn bend_position(node: &DagNode, default: &str) -> &'static str {
    match param(node, "bend_position", default)
        .to_uppercase()
        .as_str()
    {
        "MATERIAL_INSIDE" => "material-inside",
        "MATERIAL_OUTSIDE" => "material-outside",
        "BEND_OUTSIDE" => "bend-from-virtual-sharp",
        _ => "bend-centerline",
    }
}

/// replicad's SheetMetalSketchedBend.
fn sketched_bend(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let line = dep_id(&node.deps, "fold_line").ok_or("SketchedBend needs a fold_line")?;
    let (a, b) = line_ends(state, &line)?;
    let root = body.root_flange()?.clone();
    let fixed = match dep_id(&node.deps, "fixed_face") {
        Some(p) => Some(plane_of(state, &p)?.0),
        None => None,
    };
    let r = num(state, node, "bend_radius").unwrap_or(body.radius);
    let k = num(state, node, "k_factor").unwrap_or(body.k_factor);
    let angle = num(state, node, "angle").unwrap_or(90.0).to_radians();
    let pos = bend_position(node, "BEND_CENTERLINE");
    interior_bend(
        &mut body,
        id,
        root.to_world(a),
        root.to_world(b),
        r,
        k,
        angle,
        pos,
        fixed,
    )?;
    Ok(body)
}

// ===================================================================
// Jog / corner relief
// ===================================================================

fn clip_polygon(poly: &[P2], a: P2, n: P2) -> Vec<P2> {
    let side = |p: P2| (p[0] - a[0]) * n[0] + (p[1] - a[1]) * n[1];
    let mut out = Vec::new();
    for i in 0..poly.len() {
        let (p, q) = (poly[i], poly[(i + 1) % poly.len()]);
        let (sp, sq) = (side(p), side(q));
        if sp <= 0.0 {
            out.push(p);
        }
        if (sp < 0.0 && sq > 0.0) || (sp > 0.0 && sq < 0.0) {
            let t = sp / (sp - sq);
            out.push([p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t]);
        }
    }
    out
}

/// replicad's SheetMetalJog: cut the root flange along the line, then an
/// up flange and a folded-back flange carrying the cut-off material.
fn jog(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let root = body.root_flange()?.clone();
    if root.outline.len() < 3 {
        return Err("Jog: body has no root flange outline".into());
    }
    let t = body.thickness;
    let line = dep_id(&node.deps, "line").ok_or("Jog needs a line")?;
    let (a, b) = line_ends(state, &line)?;
    let d = [b[0] - a[0], b[1] - a[1]];
    let dl = d[0].hypot(d[1]);
    if dl < 1e-9 {
        return Err("Jog: degenerate line".into());
    }
    let mut nrm = [d[1] / dl, -d[0] / dl];
    let side = |p: P2, n: P2| (p[0] - a[0]) * n[0] + (p[1] - a[1]) * n[1];
    let move_positive = match dep_id(&node.deps, "fixed_face") {
        Some(plane) => {
            let o = plane_of(state, &plane)?.0;
            side(root.to_local(o), nrm) < 0.0
        }
        None => {
            let plus = root
                .outline
                .iter()
                .map(|p| side(*p, nrm))
                .fold(0.0, f64::max);
            let minus = root
                .outline
                .iter()
                .map(|p| -side(*p, nrm))
                .fold(0.0, f64::max);
            plus <= minus
        }
    };
    if !move_positive {
        nrm = [-nrm[0], -nrm[1]];
    }
    let reach = root
        .outline
        .iter()
        .map(|p| side(*p, nrm))
        .fold(0.0, f64::max);
    if reach < 1e-6 {
        return Err("Jog: no material beyond the line on the moving side".into());
    }
    let big = 4.0 * diag(&body.solid) + 10.0;
    let ux = [d[0] / dl, d[1] / dl];
    let pt = |s: f64, o: f64| [a[0] + ux[0] * s + nrm[0] * o, a[1] + ux[1] * s + nrm[1] * o];
    let knife_poly = [pt(-big, 0.0), pt(big, 0.0), pt(big, big), pt(-big, big)];
    let knife = polygon_prism(&root.trsf(), &knife_poly, -(t + 1.0), 2.0 * t + 2.0);
    body.solid = cut(&body.solid, &knife);
    if body.solid.is_empty() {
        return Err("Jog: the cut left nothing".into());
    }
    if let Some(f) = body.flanges.iter_mut().find(|f| f.id == root.id) {
        f.outline = clip_polygon(&root.outline, a, nrm);
    }
    let r = num(state, node, "bend_radius").unwrap_or(body.radius);
    let k = num(state, node, "k_factor").unwrap_or(body.k_factor);
    let angle = num(state, node, "jog_angle").unwrap_or(90.0);
    let offset = num(state, node, "offset").ok_or("Jog needs an offset")?;
    let theta = angle.abs().to_radians();
    let rise = r * (1.0 - theta.cos());
    let target = match param(node, "dimension_position", "OUTSIDE")
        .to_uppercase()
        .as_str()
    {
        "INSIDE" => offset + t,
        "OVERALL" => offset - t,
        _ => offset,
    };
    let wall = (target - rise) / theta.sin();
    if wall <= 1e-6 {
        return Err(format!(
            "Jog: offset {offset} is too small for bend radius {r} at {angle}°"
        ));
    }
    let up_id = format!("{id}-up");
    let up_axis = axis_between(root.to_world(a), root.to_world(b))?;
    let spec = |wall: f64, angle: f64| FlangeSpec {
        wall,
        angle: angle.to_radians(),
        radius: r,
        k_factor: k,
        position: "material-inside".into(),
        gap: 0.0,
    };
    add_edge_flange(&mut body, &up_id, &up_axis, &spec(wall, angle))?;
    let up = body.flange(&up_id).ok_or("Jog: up flange")?.clone();
    let (x0, x1, y1) = up
        .outline
        .iter()
        .fold((f64::MAX, f64::MIN, f64::MIN), |acc, p| {
            (acc.0.min(p[0]), acc.1.max(p[0]), acc.2.max(p[1]))
        });
    let back_axis = axis_between(up.to_world([x0, y1]), up.to_world([x1, y1]))?;
    add_edge_flange(&mut body, id, &back_axis, &spec(reach, -angle))?;
    Ok(body)
}

fn circle2(c: P2, r: f64, n: usize) -> Vec<P2> {
    (0..n)
        .map(|k| {
            let a = TAU * k as f64 / n as f64;
            [c[0] + r * a.cos(), c[1] + r * a.sin()]
        })
        .collect()
}

/// replicad's SheetMetalCornerRelief: a square or round hole through every
/// corner where two bends off the same flange meet.
fn corner_relief(state: &State, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let t = body.thickness;
    let kind = param(node, "relief_type", "RECTANGULAR").to_uppercase();
    let size = num(state, node, "size").unwrap_or(2.0);
    let h = size / 2.0;
    let ends = |b: &Bend| {
        [
            b.edge_origin,
            b.edge_origin + b.edge_dir.normalized() * b.edge_len,
        ]
    };
    let bends = body.bends.clone();
    let mut tools = Vec::new();
    for i in 0..bends.len() {
        for j in i + 1..bends.len() {
            let (bi, bj) = (&bends[i], &bends[j]);
            if bi.parent != bj.parent {
                continue;
            }
            let Some(corner) = ends(bi)
                .into_iter()
                .find(|p| ends(bj).iter().any(|q| q.distance(*p) < 1e-3))
            else {
                continue;
            };
            let rec = body
                .flange(&bi.parent)
                .ok_or("CornerRelief: flange")?
                .clone();
            let c = rec.to_local(corner);
            let (outline, tool_poly) = if kind == "RECTANGULAR" {
                let sq = vec![
                    [c[0] - h, c[1] - h],
                    [c[0] + h, c[1] - h],
                    [c[0] + h, c[1] + h],
                    [c[0] - h, c[1] + h],
                ];
                (sq.clone(), sq)
            } else {
                (circle2(c, h, 24), circle2(c, h, ARC_SEGS as usize))
            };
            let depth = 4.0 * t + 2.0 * bi.radius.max(bj.radius) + 2.0;
            tools.push(polygon_prism(&rec.trsf(), &tool_poly, -depth / 2.0, depth));
            if let Some(f) = body.flanges.iter_mut().find(|f| f.id == rec.id) {
                f.cutouts.push(outline);
            }
        }
    }
    if tools.is_empty() {
        return Err("CornerRelief: no corner where two bends off the same flange meet".into());
    }
    for tool in tools {
        body.solid = cut(&body.solid, &tool);
    }
    if body.solid.is_empty() {
        return Err("CornerRelief removed the whole body".into());
    }
    Ok(body)
}

// ===================================================================
// Miter flange
// ===================================================================

struct Run {
    origin: Pnt,
    end: Pnt,
    dir: Pnt,
    length: f64,
    frame: EdgeFrame,
}

/// replicad's SheetMetalMiterFlange: the profile swept along each edge,
/// mitred where consecutive edges meet.
fn miter_flange(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let t = body.thickness;
    let r = num(state, node, "bend_radius").unwrap_or(body.radius);
    let k = num(state, node, "k_factor").unwrap_or(body.k_factor);
    let gap = num(state, node, "gap").unwrap_or(0.0).max(0.0);
    let start_offset = num(state, node, "start_offset").unwrap_or(0.0);
    let end_offset = num(state, node, "end_offset").unwrap_or(0.0);
    let profile_id = dep_id(&node.deps, "profile").ok_or("MiterFlange needs a profile")?;
    let pts = local_loop(state, &profile_id)?;
    let (mut x0, mut x1, mut y0, mut y1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for p in &pts {
        x0 = x0.min(p[0]);
        x1 = x1.max(p[0]);
        y0 = y0.min(p[1]);
        y1 = y1.max(p[1]);
    }
    let (section_w, section_h) = (x1 - x0, y1 - y0);
    let reach = section_w.max(section_h) + 2.0 * t + r;
    let pos = param(node, "flange_position", "MATERIAL_INSIDE").to_uppercase();
    let shift = match pos.as_str() {
        "MATERIAL_OUTSIDE" => t,
        "BEND_OUTSIDE" | "BEND_FROM_VIRTUAL_SHARP" => t + r,
        _ => 0.0,
    };
    let mut runs = Vec::new();
    for e in dep_ids(&node.deps, "edges") {
        let a = resolve_edge(state, id, &e, &body)?;
        runs.push(Run {
            origin: a.origin,
            end: a.origin + a.dir * a.length,
            dir: a.dir,
            length: a.length,
            frame: edge_frame(&body, a.origin, a.dir, a.length)?,
        });
    }
    let n = runs.len();
    if n == 0 {
        return Err("MiterFlange needs at least one edge".into());
    }
    let close = |a: Pnt, b: Pnt| a.distance(b) < 1e-3;
    let joins_next = |i: usize| {
        n > 1
            && (i < n - 1 || close(runs[n - 1].end, runs[0].origin))
            && close(runs[i].end, runs[(i + 1) % n].origin)
    };
    for i in 0..n {
        let run = &runs[i];
        let mit_start = if i > 0 {
            joins_next(i - 1)
        } else {
            joins_next(n - 1) && n > 2
        };
        let mit_end = joins_next(i);
        let out = run.frame.outward.normalized();
        let up = run.frame.wall_normal.normalized();
        let s0 = if mit_start {
            -reach
        } else {
            start_offset + gap
        };
        let s1 = if mit_end {
            run.length + reach
        } else {
            run.length - end_offset - gap
        };
        if s1 - s0 <= 1e-6 {
            return Err("MiterFlange: offsets/gap leave no edge to sweep".into());
        }
        let base = run.frame.bend_origin + out * shift;
        let far = base + run.dir * s1;
        let back = -run.dir;
        let mut wall = polygon_prism(&frame_at(far, out, back.cross(out)), &pts, 0.0, s1 - s0);
        let cut_at = |wall: Solid,
                      d_in: Pnt,
                      d_out: Pnt,
                      out_in: Pnt,
                      out_out: Pnt,
                      corner: Pnt,
                      incoming: bool|
         -> R<Solid> {
            let mut nrm = d_in + d_out;
            if nrm.norm() < 1e-9 {
                return Ok(wall);
            }
            if !incoming {
                nrm = -nrm;
            }
            let denom = 1.0 + out_in.dot(out_out);
            let q = corner
                + (run.frame.bend_origin - run.origin)
                + (out_in + out_out) * (if denom > 1e-9 { shift / denom } else { 0.0 });
            let w = cut(&wall, &half_space_at(q, nrm, &wall));
            if w.is_empty() {
                return Err("MiterFlange: mitre removed the wall".into());
            }
            Ok(w)
        };
        if mit_end {
            let nx = &runs[(i + 1) % n];
            wall = cut_at(
                wall,
                run.dir,
                nx.dir,
                out,
                nx.frame.outward.normalized(),
                run.end,
                true,
            )?;
        }
        if mit_start {
            let pv = &runs[(i + n - 1) % n];
            wall = cut_at(
                wall,
                pv.dir,
                run.dir,
                pv.frame.outward.normalized(),
                out,
                run.origin,
                false,
            )?;
        }
        body.solid = fuse(&body.solid, &wall);
        let a = if mit_start { 0.0 } else { start_offset + gap };
        let b = if mit_end {
            run.length
        } else {
            run.length - end_offset - gap
        };
        let edge_start = run.origin + run.dir * a;
        let fid = format!("{id}-{i}");
        body.flanges.push(Flange {
            id: fid.clone(),
            origin: base + run.dir * a + out * (r + t),
            x: run.dir,
            y: up,
            thickness: t,
            outline: vec![
                [0.0, 0.0],
                [b - a, 0.0],
                [b - a, section_h],
                [0.0, section_h],
            ],
            cutouts: Vec::new(),
        });
        body.bends.push(Bend {
            axis_origin: edge_start,
            parent: run.frame.flange.clone(),
            child: fid.clone(),
            edge_origin: edge_start,
            edge_dir: run.dir,
            edge_len: b - a,
            angle: FRAC_PI_2,
            radius: r,
            k_factor: k,
        });
        body.last = Some(fid);
    }
    Ok(body)
}

// ===================================================================
// Corner break
// ===================================================================

/// replicad's breakOutlineCorner: the flange outline with corner `i`
/// rounded (sampled arc) or chamfered. Also returns the new corner points
/// (from the back setback point to the forward one).
fn break_outline_corner(
    poly: &[P2],
    i: usize,
    radius: f64,
    fillet: bool,
    samples: usize,
) -> R<(Vec<P2>, Vec<P2>)> {
    let n = poly.len();
    let d2 = |a: P2, b: P2| [a[0] - b[0], a[1] - b[1]];
    let unit = |a: P2| {
        let l = a[0].hypot(a[1]);
        [a[0] / l, a[1] / l]
    };
    let v = poly[i];
    let u1 = unit(d2(poly[(i + n - 1) % n], v));
    let u2 = unit(d2(poly[(i + 1) % n], v));
    let theta = (u1[0] * u2[0] + u1[1] * u2[1]).clamp(-1.0, 1.0).acos();
    if PI - theta < 5f64.to_radians() {
        return Err(
            "SheetMetalCornerBreak: the selected point is not a corner of the flange outline"
                .into(),
        );
    }
    let setback = if fillet {
        radius / (theta / 2.0).tan()
    } else {
        radius
    };
    let walk = |step: isize| -> Option<(P2, usize)> {
        let at = |k: isize| poly[((i as isize + step * k).rem_euclid(n as isize)) as usize];
        let dir = unit(d2(at(1), v));
        let mut passed = 0;
        for k in 1..n as isize {
            let d = d2(at(k), v);
            let along = d[0] * dir[0] + d[1] * dir[1];
            if (d[0] * dir[1] - d[1] * dir[0]).abs() > 1e-6 {
                return None;
            }
            if along >= setback - 1e-9 {
                return Some(([v[0] + dir[0] * setback, v[1] + dir[1] * setback], passed));
            }
            passed += 1;
        }
        None
    };
    let (Some(back), Some(fwd)) = (walk(-1), walk(1)) else {
        return Err(format!(
            "SheetMetalCornerBreak: a break of {radius} needs {setback:.3} mm of straight edge on both sides of the corner"
        ));
    };
    let pts: Vec<P2> = if !fillet {
        vec![back.0, fwd.0]
    } else {
        let bis = unit([u1[0] + u2[0], u1[1] + u2[1]]);
        let dc = radius / (theta / 2.0).sin();
        let c = [v[0] + bis[0] * dc, v[1] + bis[1] * dc];
        let a0 = (back.0[1] - c[1]).atan2(back.0[0] - c[0]);
        let mut sweep = (fwd.0[1] - c[1]).atan2(fwd.0[0] - c[0]) - a0;
        while sweep > PI {
            sweep -= TAU;
        }
        while sweep < -PI {
            sweep += TAU;
        }
        (0..=samples)
            .map(|k| {
                let a = a0 + sweep * k as f64 / samples as f64;
                [c[0] + radius * a.cos(), c[1] + radius * a.sin()]
            })
            .collect()
    };
    let mut drop = HashSet::from([i]);
    for k in 1..=back.1 {
        drop.insert((i + n - k) % n);
    }
    for k in 1..=fwd.1 {
        drop.insert((i + k) % n);
    }
    let mut out: Vec<P2> = (0..n)
        .map(|k| (i + 1 + fwd.1 + k) % n)
        .filter(|idx| !drop.contains(idx))
        .map(|idx| poly[idx])
        .collect();
    out.extend(pts.iter().copied());
    Ok((out, pts))
}

/// replicad's SheetMetalCornerBreak: fillet / chamfer the free edge across
/// the thickness at each outline corner. The B-rep blend is replaced by
/// cutting the corner's spandrel (corner point → break curve) through the
/// flange thickness.
fn corner_break(state: &State, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let t = body.thickness;
    let radius = num(state, node, "radius").ok_or("CornerBreak needs a radius")?;
    if radius <= 0.0 {
        return Err("SheetMetalCornerBreak: radius must be positive".into());
    }
    let fillet = !param(node, "break_type", "FILLET").eq_ignore_ascii_case("CHAMFER");
    let plane = sketch_trsf(state, node);
    let (_, _, _, sn) = axes(&plane);
    let corners = dep_ids(&node.deps, "corners");
    if corners.is_empty() {
        return Err("SheetMetalCornerBreak: give at least one corner point".into());
    }
    for c in corners {
        let p = point2(state, &c)?;
        let world = plane.apply_point(Pnt::new(p[0], p[1], 0.0));
        let hit = body.flanges.iter().enumerate().find_map(|(fi, f)| {
            if f.normal().dot(sn).abs() < 0.999 || f.outline.len() < 3 {
                return None;
            }
            let z = (world - f.origin).dot(f.normal());
            if ![0.0, t, -t].iter().any(|v| (z - v).abs() < 0.05) {
                return None;
            }
            let l = f.to_local(world);
            f.outline
                .iter()
                .enumerate()
                .map(|(k, q)| (k, (q[0] - l[0]).hypot(q[1] - l[1])))
                .filter(|(_, d)| *d < 0.05)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(k, _)| (fi, k))
        });
        let (fi, k) = hit.ok_or_else(|| {
            format!(
                "SheetMetalCornerBreak: the point ({}, {}) is not on a corner of any flange",
                p[0], p[1]
            )
        })?;
        let f = body.flanges[fi].clone();
        let cpt = f.outline[k];
        let (outline, _) = break_outline_corner(&f.outline, k, radius, fillet, 16)?;
        body.flanges[fi].outline = outline;
        // the solid: cut the spandrel between the corner and a finely
        // sampled break curve, through the flange's thickness
        let (_, curve) = break_outline_corner(&f.outline, k, radius, fillet, segs_for(PI).max(16))?;
        let mut spandrel = vec![cpt];
        spandrel.extend(curve);
        // material lies on one side of the flange frame: find which
        let c = cpt;
        let probe = |z: f64| {
            let q = f.to_world([c[0], c[1]]);
            let dir_in = centroid2(&f.outline)
                .map(|m| {
                    let d = [m[0] - c[0], m[1] - c[1]];
                    let l = d[0].hypot(d[1]).max(1e-12);
                    f.x * (d[0] / l) + f.y * (d[1] / l)
                })
                .unwrap_or(Pnt::new(0.0, 0.0, 0.0));
            inside(&body.solid, q + dir_in * (0.05 * radius) + f.normal() * z)
        };
        let (z0, h) = if probe(t / 2.0) {
            (-0.01 * t, 1.02 * t)
        } else if probe(-t / 2.0) {
            (-1.01 * t, 1.02 * t)
        } else {
            (-1.01 * t, 2.02 * t)
        };
        let tool = polygon_prism(&f.trsf(), &spandrel, z0, h);
        body.solid = cut(&body.solid, &tool);
    }
    Ok(body)
}

// ===================================================================
// Contour flange
// ===================================================================

type Segment = (P2, P2, f64);

/// replicad's contourSection, built straight into a profile polygon: the
/// polyline offset to the two mold lines `lo` / `hi`, corners rounded with
/// the bend radius on the inside face. Returns the loop and, per segment,
/// (start, dir, length) of its flat run, and per bend (angle, centre).
fn contour_section(
    points: &[P2],
    t: f64,
    radius: f64,
    lo: f64,
) -> R<(Vec<P2>, Vec<Segment>, Vec<f64>, Vec<P2>)> {
    if points.len() < 2 {
        return Err("ContourFlange: needs at least 2 points".into());
    }
    let hi = lo + t;
    let add2 = |a: P2, b: P2| [a[0] + b[0], a[1] + b[1]];
    let sub2 = |a: P2, b: P2| [a[0] - b[0], a[1] - b[1]];
    let mul2 = |a: P2, k: f64| [a[0] * k, a[1] * k];
    let len2 = |a: P2| a[0].hypot(a[1]);
    let unit = |a: P2| {
        let l = a[0].hypot(a[1]).max(1e-300);
        [a[0] / l, a[1] / l]
    };
    let left = |d: P2| [-d[1], d[0]];
    let mut dirs = Vec::new();
    let mut seg_len = Vec::new();
    for i in 0..points.len() - 1 {
        let d = sub2(points[i + 1], points[i]);
        if len2(d) < 1e-9 {
            return Err(format!("ContourFlange: points {i} and {} coincide", i + 1));
        }
        dirs.push(unit(d));
        seg_len.push(len2(d));
    }
    // (angle, centre, setback, sigma, dist)
    let mut corners: Vec<(f64, P2, f64, f64, f64)> = Vec::new();
    for i in 1..points.len() - 1 {
        let (d1, d2) = (dirs[i - 1], dirs[i]);
        let angle = (d1[0] * d2[1] - d1[1] * d2[0]).atan2(d1[0] * d2[0] + d1[1] * d2[1]);
        if angle.abs() < 1e-9 {
            return Err(format!("ContourFlange: points around {i} are collinear"));
        }
        if (angle.abs() - PI).abs() < 1e-6 {
            return Err(format!(
                "ContourFlange: the profile folds back on itself at point {i}"
            ));
        }
        let sigma = if angle > 0.0 { 1.0 } else { -1.0 };
        let dist = if sigma > 0.0 {
            radius + hi
        } else {
            radius - lo
        };
        if dist <= 0.0 {
            return Err("ContourFlange: bend radius too small for this direction".into());
        }
        let n1 = mul2(left(d1), sigma);
        let n2 = mul2(left(d2), sigma);
        let center = add2(
            points[i],
            mul2(add2(n1, n2), dist / (1.0 + n1[0] * n2[0] + n1[1] * n2[1])),
        );
        corners.push((angle, center, dist * (angle.abs() / 2.0).tan(), sigma, dist));
    }
    let mut segments: Vec<Segment> = Vec::new();
    for (i, dir) in dirs.iter().enumerate() {
        let sb0 = if i > 0 { corners[i - 1].2 } else { 0.0 };
        let sb1 = if i < corners.len() { corners[i].2 } else { 0.0 };
        let length = seg_len[i] - sb0 - sb1;
        if length <= 1e-6 {
            return Err(format!(
                "ContourFlange: segment {i} is too short for its bends"
            ));
        }
        segments.push((add2(points[i], mul2(*dir, sb0)), *dir, length));
    }
    // One mold face as (first point, [(to, Some(mid) for arcs)]).
    let face = |w: f64| {
        let first = add2(points[0], mul2(left(dirs[0]), w));
        let mut ops: Vec<(P2, Option<P2>)> = Vec::new();
        for (i, c) in corners.iter().enumerate() {
            let (s0, d0, l0) = segments[i];
            let (s1, d1, _) = segments[i + 1];
            let a = add2(add2(s0, mul2(d0, l0)), mul2(left(d0), w));
            let b = add2(s1, mul2(left(d1), w));
            let r = (c.3 * c.4 - w).abs();
            ops.push((a, None));
            if r > 1e-9 {
                let m = unit(sub2(mul2(add2(a, b), 0.5), c.1));
                ops.push((b, Some(add2(c.1, mul2(m, r)))));
            }
        }
        let last = *dirs.last().unwrap();
        ops.push((add2(points[points.len() - 1], mul2(left(last), w)), None));
        (first, ops)
    };
    let (lo_first, lo_ops) = face(lo);
    let (hi_first, hi_ops) = face(hi);
    let mut hi_pts = vec![hi_first];
    hi_pts.extend(hi_ops.iter().map(|o| o.0));
    let mut pen = Pen::new(lo_first);
    let go = |pen: &mut Pen, to: P2, mid: Option<P2>| {
        let last = *pen.pts.last().unwrap();
        if (to[0] - last[0]).hypot(to[1] - last[1]) > 1e-9 {
            match mid {
                Some(m) => pen.arc(m, to),
                None => pen.line(to),
            }
        }
    };
    for (to, mid) in &lo_ops {
        go(&mut pen, *to, *mid);
    }
    go(&mut pen, *hi_pts.last().unwrap(), None);
    for k in (0..hi_ops.len()).rev() {
        go(&mut pen, hi_pts[k], hi_ops[k].1);
    }
    Ok((
        pen.done(),
        segments,
        corners.iter().map(|c| c.0).collect(),
        corners.iter().map(|c| c.1).collect(),
    ))
}

/// replicad's SheetMetalContourFlange: a bent section extruded by `extent`.
fn contour_flange(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let t = num(state, node, "thickness").ok_or("ContourFlange needs a thickness")?;
    let r = num(state, node, "default_bend_radius").unwrap_or(1.0);
    let k = num(state, node, "default_k_factor").unwrap_or(0.44);
    let extent = num(state, node, "extent").ok_or("ContourFlange needs an extent")?;
    if extent <= 0.0 {
        return Err("ContourFlange: extent must be positive".into());
    }
    let pts: Vec<P2> = dep_ids(&node.deps, "points")
        .iter()
        .map(|p| point2(state, p))
        .collect::<R<_>>()?;
    let lo = match param(node, "direction", "POSITIVE").to_uppercase().as_str() {
        "NEGATIVE" => -t,
        "SYMMETRIC" => -t / 2.0,
        _ => 0.0,
    };
    let (profile, segments, angles, centers) = contour_section(&pts, t, r, lo)?;
    let plane = sketch_trsf(state, node);
    let (_, sx, sy, sn) = axes(&plane);
    let solid = polygon_prism(&plane, &profile, 0.0, extent);
    let w = |p: P2| plane.apply_point(Pnt::new(p[0], p[1], 0.0));
    let wd = |d: P2| (sx * d[0] + sy * d[1]).normalized();
    let left = |d: P2| [-d[1], d[0]];
    let mut flanges = Vec::new();
    for (i, (start, dir, len)) in segments.iter().enumerate() {
        let l = left(*dir);
        flanges.push(Flange {
            id: format!("{id}-{i}"),
            origin: w([start[0] + l[0] * lo, start[1] + l[1] * lo]),
            x: sn,
            y: wd(*dir),
            thickness: t,
            outline: vec![[0.0, 0.0], [extent, 0.0], [extent, *len], [0.0, *len]],
            cutouts: Vec::new(),
        });
    }
    let mut bends = Vec::new();
    for (j, angle) in angles.iter().enumerate() {
        let (start, dir, len) = segments[j];
        let l = left(dir);
        bends.push(Bend {
            axis_origin: w(centers[j]),
            parent: format!("{id}-{j}"),
            child: format!("{id}-{}", j + 1),
            edge_origin: w([
                start[0] + dir[0] * len + l[0] * lo,
                start[1] + dir[1] * len + l[1] * lo,
            ]),
            edge_dir: sn,
            edge_len: extent,
            angle: *angle,
            radius: r,
            k_factor: k,
        });
    }
    Ok(SmBody {
        solid,
        root: format!("{id}-0"),
        last: Some(format!("{id}-{}", segments.len() - 1)),
        flanges,
        bends,
        thickness: t,
        radius: r,
        k_factor: k,
        flat: None,
        loft: None,
        walls: Vec::new(),
    })
}

// ===================================================================
// Forming
// ===================================================================

/// A cylinder of `radius` from `from` along unit `dir`, `pad` longer at
/// both ends.
fn rod(from: Pnt, dir: Pnt, radius: f64, length: f64, pad: f64) -> Solid {
    let d = dir.normalized();
    let x = d.any_perpendicular().normalized();
    let y = d.cross(x);
    let base = from - d * pad;
    let pts: Vec<Pnt> = circle2([0.0, 0.0], radius, ARC_SEGS as usize)
        .iter()
        .map(|p| base + x * p[0] + y * p[1])
        .collect();
    prism_world(pts, d * (length + 2.0 * pad))
}

fn sphere(c: Pnt, r: f64, mp: MeshParams) -> Solid {
    let mp = MeshParams {
        circle_segments: mp.circle_segments.max(ARC_SEGS as usize),
        lat_segments: mp.lat_segments.max(ARC_SEGS as usize / 2),
        min_edge: 0.0,
        deflection: 0.0,
    };
    make_sphere(r, mp).transformed(&Trsf::translation(c))
}

/// A closed profile (world points on a plane through the axis, one side of
/// it) revolved `angle` about the axis, as skinned rings with planar caps.
fn revolve_partial(profile: &[Pnt], o: Pnt, d: Pnt, angle: f64) -> Solid {
    let d = d.normalized();
    let n = segs_for(angle).max(2);
    let rot = |p: Pnt, a: f64| {
        let v = p - o;
        let (s, c) = a.sin_cos();
        o + v * c + d.cross(v) * s + d * (d.dot(v) * (1.0 - c))
    };
    let k = profile.len();
    let rings: Vec<Vec<Pnt>> = (0..=n)
        .map(|i| {
            let a = angle * i as f64 / n as f64;
            profile.iter().map(|p| rot(*p, a)).collect()
        })
        .collect();
    let mut m = TriMesh::new();
    let on_axis = |p: Pnt| {
        let v = p - o;
        (v - d * d.dot(v)).norm() < 1e-9
    };
    for i in 0..n {
        let (r0, r1) = (&rings[i], &rings[i + 1]);
        for j in 0..k {
            let j2 = (j + 1) % k;
            let (a0, b0) = (on_axis(profile[j]), on_axis(profile[j2]));
            if a0 && b0 {
                continue;
            }
            if !b0 {
                m.push_triangle(r0[j], r0[j2], r1[j2]);
            }
            if !a0 {
                m.push_triangle(r0[j], r1[j2], r1[j]);
            }
        }
    }
    let cap = make_face(make_polygon(profile)).triangulate();
    for tri in &cap {
        m.push_triangle(tri[0], tri[2], tri[1]);
        m.push_triangle(rot(tri[0], angle), rot(tri[1], angle), rot(tri[2], angle));
    }
    features::solid_from_tris(m)
}

/// replicad's SheetMetal{Dimple,ExtrudedHole,Bead} (SheetMetalForming.ts).
fn forming(state: &State, kind: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let t = body.thickness;
    let mp = state.mesh_params;
    let plane = sketch_trsf(state, node);
    let (_, _, _, sn) = axes(&plane);
    let uv: Vec<P2> = if kind == "SheetMetalBead" {
        let path = dep_id(&node.deps, "path").ok_or("Bead needs a path")?;
        let (a, b) = line_ends(state, &path)?;
        vec![a, b]
    } else {
        let c = dep_id(&node.deps, "center").ok_or_else(|| format!("{kind} needs a center"))?;
        vec![point2(state, &c)?]
    };
    let world: Vec<Pnt> = uv
        .iter()
        .map(|p| plane.apply_point(Pnt::new(p[0], p[1], 0.0)))
        .collect();
    let fi = find_flange(&body, &world, sn)
        .ok_or("Forming feature: its sketch does not lie on any flange face")?;
    let rec = body.flanges[fi].clone();
    let fz = rec.normal();
    let zc = (world[0] - rec.origin).dot(fz);
    let lo = if (zc + t).abs() < 0.05 { -t } else { 0.0 };
    let up = sn.dot(fz) >= 0.0;
    let dir = if up { fz } else { -fz };
    let top_z = if up { lo + t } else { lo };
    let top: Vec<Pnt> = world
        .iter()
        .map(|p| rec.to_world(rec.to_local(*p)) + fz * top_z)
        .collect();
    let shape = body.solid.clone();
    body.solid = match kind {
        "SheetMetalDimple" => {
            let a = num(state, node, "radius").ok_or("Dimple needs a radius")?;
            let h = num(state, node, "depth").ok_or("Dimple needs a depth")?;
            if a <= 0.0 || h <= 0.0 {
                return Err("Dimple: radius and depth must be positive".into());
            }
            let r = (a * a + h * h) / (2.0 * h);
            let c = top[0] + dir * (h - r);
            let shell = cut(&sphere(c, r, mp), &sphere(c - dir * t, r, mp));
            let bottom = top[0] - dir * t;
            let cap = common(&shell, &rod(bottom, dir, a, t + h, 0.001));
            let holed = cut(&shape, &rod(bottom, dir, a, t, 0.5));
            fuse(&holed, &cap)
        }
        "SheetMetalExtrudedHole" => {
            let a = num(state, node, "radius").ok_or("ExtrudedHole needs a radius")?;
            let h = num(state, node, "height").ok_or("ExtrudedHole needs a height")?;
            if a <= 0.0 || h <= 0.0 {
                return Err("ExtrudedHole: radius and height must be positive".into());
            }
            let bottom = top[0] - dir * t;
            let collar = cut(
                &rod(bottom, dir, a + t, h, 0.0),
                &rod(bottom, dir, a, h, 0.5),
            );
            let holed = cut(&shape, &rod(bottom, dir, a, t, 0.5));
            let r_flat = (a + t / 2.0 - h).max(0.3 * a);
            let c = rec.to_local(top[0]);
            body.flanges[fi].cutouts.push(circle2(c, r_flat, 32));
            fuse(&holed, &collar)
        }
        _ => {
            let rho = num(state, node, "radius").ok_or("Bead needs a radius")?;
            if rho <= 0.0 {
                return Err("Bead: radius must be positive".into());
            }
            let p1 = top[0] - dir * t;
            let p2 = top[1] - dir * t;
            let l = (p2 - p1).norm();
            if l < 1e-6 {
                return Err("Bead: path is degenerate".into());
            }
            let along = (p2 - p1) * (1.0 / l);
            // The half of a capsule above the sheet, as a 180° revolve of a
            // half-stadium about the path.
            let y = dir.cross(along);
            let half = |outer: f64, inner: f64| -> Solid {
                let c45 = std::f64::consts::FRAC_1_SQRT_2;
                let mut pen = Pen::new([-outer, 0.0]);
                pen.arc([-outer * c45, outer * c45], [0.0, outer]);
                pen.line([l, outer]);
                pen.arc([l + outer * c45, outer * c45], [l + outer, 0.0]);
                if inner > 0.0 {
                    pen.line([l + inner, 0.0]);
                    pen.arc([l + inner * c45, inner * c45], [l, inner]);
                    pen.line([0.0, inner]);
                    pen.arc([-inner * c45, inner * c45], [-inner, 0.0]);
                }
                let prof: Vec<Pnt> = pen
                    .done()
                    .iter()
                    .map(|p| p1 + along * p[0] + y * p[1])
                    .collect();
                // revolve from +y towards `dir` (above the sheet)
                let axis = if y.cross(dir).dot(along) >= 0.0 {
                    along
                } else {
                    -along
                };
                revolve_partial(&prof, p1, axis, PI)
            };
            let ridge = half(rho + t, rho);
            let groove = half(rho, 0.0);
            fuse(&cut(&shape, &groove), &ridge)
        }
    };
    if body.solid.is_empty() {
        return Err(format!("{kind}: boolean left nothing"));
    }
    Ok(body)
}

// ===================================================================
// Fold
// ===================================================================

/// `a ∘ b` (apply `b` first).
fn mul(a: &Trsf, b: &Trsf) -> Trsf {
    b.then(a)
}

/// replicad's plate(): `poly` (z = 0) mapped by `m`, extruded along m·(0,0,t).
fn plate(m: &Trsf, poly: &[P2], t: f64) -> Solid {
    let pts: Vec<Pnt> = poly
        .iter()
        .map(|p| m.apply_point(Pnt::new(p[0], p[1], 0.0)))
        .collect();
    prism_world(pts, m.apply_vector(Pnt::new(0.0, 0.0, t)))
}

/// replicad's bendSector: the bend's annular sector, carried by `m`.
fn bend_sector(m: &Trsf, bend: &Bend, parent: &Flange, t: f64) -> Solid {
    let a = bend.axis_origin;
    let d = bend.edge_dir.normalized();
    let e0 = bend.edge_origin;
    // The sweep starts at the bend tangent, where the sheet lies straight above
    // or below the axis, and leaves the parent across its edge.
    let z = parent.normal();
    let axis_height = (a - parent.origin).dot(z);
    let v0 = if axis_height > t / 2.0 { -z } else { z };
    let inward = parent_bend_line(parent, bend).inward;
    let w = -(parent.x * inward[0] + parent.y * inward[1]);
    let s0 = (e0 - a).dot(d);
    let s1 = s0 + bend.edge_len * bend.edge_dir.normalized().dot(d);
    let big_a = m.apply_point(a);
    let big_d = m.apply_vector(d).normalized();
    let big_x = m.apply_vector(v0).normalized();
    let big_w = m.apply_vector(w).normalized();
    let mut big_n = big_d;
    if big_n.cross(big_x).dot(big_w) < 0.0 {
        big_n = -big_n;
    }
    let s_start = if big_n.dot(big_d) > 0.0 {
        s0.min(s1)
    } else {
        s0.max(s1)
    };
    let origin = big_a + big_d * s_start;
    let (r, rr, phi) = (bend.radius, bend.radius + t, bend.angle.abs());
    let at = |rad: f64, ang: f64| [rad * ang.cos(), rad * ang.sin()];
    let mut pen = Pen::new(at(r, 0.0));
    pen.line(at(rr, 0.0));
    pen.arc(at(rr, phi / 2.0), at(rr, phi));
    pen.line(at(r, phi));
    pen.arc(at(r, phi / 2.0), at(r, 0.0));
    // sketch plane: x = big_x, y = big_n × big_x, extruded along big_n
    let y = big_n.cross(big_x);
    let pts: Vec<Pnt> = pen
        .done()
        .iter()
        .map(|p| origin + big_x * p[0] + y * p[1])
        .collect();
    prism_world(pts, big_n * (s1 - s0).abs())
}

/// replicad's SheetMetalFold: refold some bends of an unfolded body.
fn fold(state: &State, node: &DagNode) -> R<SmBody> {
    let flat = parent_body(state, node)?;
    let info = flat
        .flat
        .ok_or("Fold: body must be an Unfold (there is nothing to refold)")?;
    let source = info.source;
    if node
        .params
        .get("bend_ids")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
    {
        return Err(
            "Fold: bend_ids are kernel-specific; pass the flange operations in `refold`".into(),
        );
    }
    let mut ids = HashSet::new();
    for op in dep_ids(&node.deps, "refold") {
        let made = upstream(state, &op)?;
        let fid = made.last.ok_or("Fold: a `refold` entry made no flange")?;
        let idx = source
            .bends
            .iter()
            .position(|b| b.child == fid)
            .ok_or("Fold: a `refold` entry isn't a bend of this body")?;
        ids.insert(idx);
    }
    if ids.is_empty() || ids.len() == source.bends.len() {
        return Ok(source);
    }
    let t = source.thickness;
    let fixed = source
        .flange(&info.fixed)
        .ok_or("Fold: fixed flange missing")?
        .clone();
    let flat_pose = |f: &Flange| -> R<Trsf> {
        let p = info
            .places
            .get(&f.id)
            .ok_or_else(|| format!("Fold: flange {} has no flat placement", f.id))?;
        Ok(mul(&fixed.trsf(), &p.trsf()))
    };
    let inv = crate::instance::inverse;
    let mut pose: HashMap<String, Trsf> = HashMap::from([(fixed.id.clone(), flat_pose(&fixed)?)]);
    let mut pieces: Vec<Solid> = Vec::new();
    let mut queue = VecDeque::from([fixed.id.clone()]);
    while let Some(id) = queue.pop_front() {
        let known = source.flange(&id).unwrap().clone();
        let c = pose[&id];
        for (bi, bend) in source.bends.iter().enumerate() {
            if bend.parent != id && bend.child != id {
                continue;
            }
            let other_id = if bend.parent == id {
                &bend.child
            } else {
                &bend.parent
            };
            if pose.contains_key(other_id) {
                continue;
            }
            let Some(other) = source.flange(other_id) else {
                continue;
            };
            let folded = ids.contains(&bi);
            let rel = if folded {
                mul(&inv(&known.trsf()), &other.trsf())
            } else {
                mul(&inv(&flat_pose(&known)?), &flat_pose(other)?)
            };
            pose.insert(other_id.clone(), mul(&c, &rel));
            queue.push_back(other_id.clone());
            let parent = source.flange(&bend.parent).unwrap();
            if folded {
                let to_target = mul(&pose[&parent.id], &inv(&parent.trsf()));
                pieces.push(bend_sector(&to_target, bend, parent, t));
            } else {
                let arc = (bend.radius + bend.k_factor * t) * bend.angle.abs();
                if arc > 1e-6 {
                    let strip = [
                        [0.0, -arc],
                        [bend.edge_len, -arc],
                        [bend.edge_len, 0.0],
                        [0.0, 0.0],
                    ];
                    let p = plate(&pose[&bend.child], &strip, t);
                    if !p.is_empty() {
                        pieces.push(p);
                    }
                }
            }
        }
    }
    let mut parts: Vec<Solid> = Vec::new();
    for f in &source.flanges {
        let Some(m) = pose.get(&f.id) else { continue };
        let plates: Vec<Solid> = source
            .flat_outlines(f)
            .iter()
            .map(|p| plate(m, p, t))
            .filter(|s| !s.is_empty())
            .collect();
        if plates.is_empty() {
            continue;
        }
        let mut solid = fuse_all(&plates);
        for c in f.cutouts.iter().filter(|c| c.len() >= 3) {
            let below = mul(m, &Trsf::translation(Pnt::new(0.0, 0.0, -t)));
            let tool = plate(&below, c, 3.0 * t);
            if !tool.is_empty() {
                solid = cut(&solid, &tool);
            }
        }
        parts.push(solid);
    }
    parts.extend(pieces);
    if parts.is_empty() {
        return Err("Fold: nothing to rebuild".into());
    }
    let mut out = source;
    out.solid = fuse_all(&parts);
    Ok(out)
}

// ===================================================================
// From solid
// ===================================================================

/// replicad's SheetMetalFromSolid: the solid's base face as a plate of the
/// sheet thickness (into the solid), then a 90° edge flange up each side
/// wall, held back by half the rip gap at the corners.
fn from_solid(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    let solid_id = dep_id(&node.deps, "solid").ok_or("FromSolid needs a solid")?;
    let solid = state
        .operations
        .get(&solid_id)
        .map(|o| o.solid.clone())
        .ok_or("FromSolid: its solid was not built")?;
    let t = num(state, node, "thickness").ok_or("FromSolid needs a thickness")?;
    let r = num(state, node, "default_bend_radius").unwrap_or(1.0);
    let k = num(state, node, "default_k_factor").unwrap_or(0.44);
    let rip_gap = num(state, node, "rip_gap").unwrap_or(0.5);
    let faces = features::find_faces(&solid);
    let rule = dep_id(&node.deps, "base_face")
        .and_then(|r| state.rules.get(&r))
        .map(|r| r.placed(&part_trsf(state, id)))
        .ok_or("SheetMetalFromSolid: base_face must be a face finder")?;
    let picked = features::select_faces(&faces, &rule);
    let base_i = *picked
        .first()
        .ok_or("SheetMetalFromSolid: base_face selected no face")?;
    let base = &faces[base_i];
    let (natural, _) = base
        .plane
        .ok_or("SheetMetalFromSolid: base_face must select a planar face")?;
    let mut loops = base.boundary_loops();
    if loops.is_empty() {
        return Err("SheetMetalFromSolid: could not trace the base face outline".into());
    }
    // outer loop: the largest; the rest are holes
    let hint = natural.any_perpendicular().normalized();
    let hint2 = natural.cross(hint);
    let area3 = |l: &Vec<Pnt>| {
        let p: Vec<P2> = l.iter().map(|q| [q.dot(hint), q.dot(hint2)]).collect();
        area2(&p).abs()
    };
    loops.sort_by(|a, b| area3(b).total_cmp(&area3(a)));
    let outer = simplify_loop(&loops[0]);
    if outer.len() < 3 {
        return Err("SheetMetalFromSolid: could not trace the base face outline".into());
    }
    let n = outer.len() as f64;
    let origin = outer
        .iter()
        .fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p * (1.0 / n));
    let bb = solid.bbox();
    let mid = Pnt::new(
        (bb.min[0] + bb.max[0]) / 2.0,
        (bb.min[1] + bb.max[1]) / 2.0,
        (bb.min[2] + bb.max[2]) / 2.0,
    );
    let outward = if (mid - origin).dot(natural) > 0.0 {
        -natural
    } else {
        natural
    };
    let z = -outward;
    // straight edges of the outline: runs of collinear points longer than a
    // sampled arc's facet
    let m = outer.len();
    let sharp = features::find_edges(&solid);
    let straight: Vec<(Pnt, Pnt)> = (0..m)
        .map(|i| (outer[i], outer[(i + 1) % m]))
        .filter(|(a, b)| is_straight_edge(&sharp, *a, *b))
        .collect();
    let x = straight
        .first()
        .map(|(a, b)| (*b - *a).normalized())
        .unwrap_or_else(|| {
            let h = if z.x.abs() < 0.9 {
                Pnt::new(1.0, 0.0, 0.0)
            } else {
                Pnt::new(0.0, 1.0, 0.0)
            };
            h.cross(z).normalized()
        });
    let y = z.cross(x).normalized();
    let root = Flange {
        id: id.to_string(),
        origin,
        x,
        y,
        thickness: t,
        outline: Vec::new(),
        cutouts: Vec::new(),
    };
    let outline: Vec<P2> = outer.iter().map(|p| root.to_local(*p)).collect();
    let holes: Vec<Vec<P2>> = loops[1..]
        .iter()
        .map(|l| l.iter().map(|p| root.to_local(*p)).collect::<Vec<P2>>())
        .filter(|h| h.len() >= 3)
        .collect();
    let frame = frame_at(origin, x, y);
    let mut plate_s = polygon_prism(&frame, &outline, 0.0, t);
    for h in &holes {
        plate_s = cut(&plate_s, &polygon_prism(&frame, h, -1.0, t + 2.0));
    }
    let mut body = SmBody {
        solid: plate_s,
        flanges: vec![Flange {
            outline,
            cutouts: holes,
            ..root
        }],
        bends: Vec::new(),
        root: id.to_string(),
        last: Some(id.to_string()),
        thickness: t,
        radius: r,
        k_factor: k,
        flat: None,
        loft: None,
        walls: Vec::new(),
    };
    let inset = rip_gap / 2.0 + r + t;
    for (i, (a, b)) in straight.iter().enumerate() {
        // the side face: planar, holding the edge, not the base
        let mid_e = (*a + *b) * 0.5;
        let Some(side) = faces.iter().enumerate().find(|(fi, f)| {
            *fi != base_i
                && f.plane.is_some_and(|(sn, _)| sn.dot(outward).abs() <= 1e-3)
                && f.distance(mid_e) < 1e-6 * (1.0 + diag(&solid))
        }) else {
            continue;
        };
        let height = side
            .1
            .points()
            .map(|p| (*p - origin).dot(z))
            .fold(f64::MIN, f64::max);
        let wall = height - r - t;
        if wall <= 0.0 {
            continue;
        }
        // The bend region rises along outward × edge: run each edge so
        // that is into the solid.
        let mut axis = axis_between(*a, *b)?;
        let f = edge_frame(&body, axis.origin, axis.dir, axis.length)?;
        if f.outward.cross(axis.dir).dot(f.wall_normal) < 0.0 {
            axis = axis_between(*b, *a)?;
        }
        let spec = FlangeSpec {
            wall,
            angle: FRAC_PI_2,
            radius: r,
            k_factor: k,
            position: "material-inside".into(),
            gap: inset,
        };
        add_edge_flange(&mut body, &format!("{id}-wall-{i}"), &axis, &spec)?;
    }
    Ok(body)
}

/// A loop with collinear points merged.
fn simplify_loop(l: &[Pnt]) -> Vec<Pnt> {
    let mut pts = clean3(l.to_vec());
    loop {
        let n = pts.len();
        if n < 4 {
            return pts;
        }
        let drop = (0..n).find(|&i| {
            let (p, q, r) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
            let (u, v) = (q - p, r - q);
            u.cross(v).norm() <= 1e-9 * u.norm().max(1e-12) * v.norm().max(1e-12) * 1e3
                && u.dot(v) > 0.0
        });
        match drop {
            Some(i) => {
                pts.remove(i);
            }
            None => return pts,
        }
    }
}

/// Whether the outline segment a→b is a straight (sharp, line) edge of the
/// solid rather than one facet of a sampled curve.
fn is_straight_edge(sharp: &[features::Edge], a: Pnt, b: Pnt) -> bool {
    let len = (b - a).norm();
    if len < 1e-9 {
        return false;
    }
    sharp.iter().any(|e| {
        e.kind == features::EdgeKind::Line
            && ((e.a.distance(a) < 1e-6 * (1.0 + len) && e.b.distance(b) < 1e-6 * (1.0 + len))
                || (e.a.distance(b) < 1e-6 * (1.0 + len) && e.b.distance(a) < 1e-6 * (1.0 + len)))
    })
}

// ===================================================================
// Form tool
// ===================================================================

/// replicad's SheetMetalFormTool: the part of the tool standing out of the
/// sheet on `face`'s side, hollowed to the sheet thickness (open on the
/// face), fused, with the sheet cut away under its opening.
fn form_tool(state: &State, _id: &str, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let t = body.thickness;
    let face = dep_id(&node.deps, "face").ok_or("SheetMetalFormTool: `face` must be a plane")?;
    let (o, n) = plane_of(state, &face)?;
    let mut dir = None;
    'flanges: for f in &body.flanges {
        let fz = f.normal();
        if fz.dot(n).abs() < 0.999 {
            continue;
        }
        let z = (o - f.origin).dot(fz);
        for (fa, other) in [(0.0, t), (t, 0.0), (0.0, -t), (-t, 0.0)] {
            if (z - fa).abs() >= 0.05 || !material_between(&body, f, fa, other) {
                continue;
            }
            dir = Some(if other > fa { -fz } else { fz });
            break 'flanges;
        }
    }
    let dir = dir.ok_or(
        "SheetMetalFormTool: `face` does not lie on a flange face — use a plane coincident with \
         one face of the flange to form",
    )?;
    let tool_id = dep_id(&node.deps, "tool").ok_or("FormTool needs a tool")?;
    let tool = state
        .operations
        .get(&tool_id)
        .map(|o| o.solid.clone())
        .ok_or("FormTool: its tool was not built")?;
    let outside = common(&tool, &half_space_at(o, dir, &tool));
    if outside.is_empty() {
        return Err(
            "SheetMetalFormTool: no part of the tool stands out of the sheet on the side of `face`"
                .into(),
        );
    }
    let scale = 1.0 + diag(&outside);
    let on_face = |f: &features::MFace| {
        f.plane.is_some_and(|(fnn, _)| {
            fnn.dot(dir).abs() > 0.999 && f.points().all(|p| (*p - o).dot(dir).abs() < 1e-6 * scale)
        })
    };
    let faces = features::find_faces(&outside);
    let base: Vec<usize> = (0..faces.len()).filter(|&i| on_face(&faces[i])).collect();
    if base.is_empty() {
        return Err("SheetMetalFormTool: the tool does not sit flat on `face`".into());
    }
    let form = features::shell(&outside, &faces, &base, t)
        .ok_or("SheetMetalFormTool: hollowing the tool failed")?;
    // The sheet under the form's opening: the cavity's faces on the plane,
    // pushed through the sheet.
    let cavity = cut(&outside, &form);
    if cavity.is_empty() {
        return Err("SheetMetalFormTool: the hollowed tool has no cavity".into());
    }
    let mut shape = body.solid.clone();
    for f in features::find_faces(&cavity).iter().filter(|f| on_face(f)) {
        let tool = features::extrude_tris(&f.tris, -dir * (t + 0.5));
        shape = cut(&shape, &tool);
    }
    body.solid = fuse(&shape, &form);
    Ok(body)
}

/// Whether there is material at the flange outline's centroid, between
/// heights `a` and `b` of its frame.
fn material_between(body: &SmBody, f: &Flange, a: f64, b: f64) -> bool {
    let Some(c) = centroid2(&f.outline) else {
        return false;
    };
    if f.outline.len() < 3 {
        return false;
    }
    inside(&body.solid, f.to_world(c) + f.normal() * ((a + b) / 2.0))
}

// ===================================================================
// Lofted bend
// ===================================================================

/// The world-space edges of an open profile (`CustomOpenShape`) in wire
/// order, arcs kept exact.
fn profile_edges(state: &State, shape: &str, plane: &Trsf) -> R<Vec<super::sm_loft::Edge>> {
    use super::sm_loft::Edge;
    let curves: Vec<Curve2> = match state.profiles.get(shape) {
        Some(p) => p.curves.clone(),
        None => vec![state
            .curves
            .get(shape)
            .cloned()
            .ok_or_else(|| format!("profile {shape} unresolved"))?],
    };
    let w = |p: P2| plane.apply_point(Pnt::new(p[0], p[1], 0.0));
    let mut out = Vec::new();
    for c in &curves {
        match c {
            Curve2::Line { p1, p2 } => {
                out.push(Edge::Line(w(point2(state, p1)?), w(point2(state, p2)?)))
            }
            Curve2::Arc { p1, p2, bulge } => {
                let (a, b) = (point2(state, p1)?, point2(state, p2)?);
                let d = [b[0] - a[0], b[1] - a[1]];
                let l = d[0].hypot(d[1]);
                if l < 1e-12 {
                    continue;
                }
                if bulge.abs() < 1e-9 {
                    out.push(Edge::Line(w(a), w(b)));
                    continue;
                }
                let m = [
                    (a[0] + b[0]) / 2.0 - d[1] / l * bulge,
                    (a[1] + b[1]) / 2.0 + d[0] / l * bulge,
                ];
                let (c2, r) = circumcircle(a, m, b).ok_or("degenerate arc")?;
                let ang = |p: P2| (p[1] - c2[1]).atan2(p[0] - c2[0]);
                let (a0, am, a1) = (ang(a), ang(m), ang(b));
                let ccw = |x: f64| (x - a0).rem_euclid(TAU);
                // counter-clockwise a -> b passes through m?
                let ccw_ok = ccw(am) < ccw(a1);
                let sweep = if ccw_ok { ccw(a1) } else { TAU - ccw(a1) };
                let sgn = if ccw_ok { 1.0 } else { -1.0 };
                let c = w(c2);
                let ex = (w(a) - c).normalized();
                let ey = plane
                    .apply_vector(Pnt::new(-a0.sin() * sgn, a0.cos() * sgn, 0.0))
                    .normalized();
                out.push(Edge::Arc { c, ex, ey, r, sweep });
            }
            Curve2::Poly { pts, .. } => {
                for s in pts.windows(2) {
                    out.push(Edge::Line(w([s[0].x, s[0].y]), w([s[1].x, s[1].y])));
                }
            }
        }
    }
    Ok(out)
}

fn plane_trsf_of_sketch(state: &State, sketch: Option<String>) -> Trsf {
    sketch
        .and_then(|s| state.sketches.get(&s))
        .and_then(|si| si.plane_id.as_ref())
        .and_then(|p| state.planes.get(p).copied())
        .unwrap_or_else(Trsf::identity)
}

/// replicad's SheetMetalLoftedBend: the developable ruling strip between the
/// two profiles thickened outward (sheetmetal/develop.ts, loftedSheet.ts).
fn lofted_bend(state: &State, id: &str, node: &DagNode) -> R<SmBody> {
    use super::sm_loft as sl;
    let t = num(state, node, "thickness").unwrap_or(1.0);
    let ps = dep_id(&node.deps, "profile_start").ok_or("needs profile_start")?;
    let pe = dep_id(&node.deps, "profile_end").ok_or("needs profile_end")?;
    let start_plane = plane_trsf_of_sketch(state, dep_id(&node.deps, "start_sketch"));
    let end_plane = plane_trsf_of_sketch(state, dep_id(&node.deps, "end_sketch"));
    let a = sl::sample_profile(&profile_edges(state, &ps, &start_plane)?)?;
    let b = sl::sample_profile(&profile_edges(state, &pe, &end_plane)?)?;
    let dev = sl::developable_rulings(&a, &b)?;
    // Not developable: replicad thickens a smooth loft instead; the best
    // ruling strip stands in for it here, and Unfold refuses it.
    let solid = sl::lofted_sheet_solid(&dev.rulings, t);
    let (o, x, y, _) = axes(&start_plane);
    Ok(SmBody {
        solid,
        flanges: vec![Flange {
            id: id.to_string(),
            origin: o,
            x,
            y,
            thickness: t,
            outline: Vec::new(),
            cutouts: Vec::new(),
        }],
        bends: Vec::new(),
        root: id.to_string(),
        last: Some(id.to_string()),
        thickness: t,
        radius: num(state, node, "bend_radius").unwrap_or(1.0),
        k_factor: 0.44,
        flat: None,
        loft: match dev.failure {
            None => Some(dev.rulings),
            Some(_) => None,
        },
        walls: Vec::new(),
    })
}

/// Unfold.ts `developLoftedBody`: the strip at the K-factor neutral surface
/// unrolled with true lengths onto the start profile's sketch plane, then
/// extruded by the thickness.
fn unfold_lofted(mut body: SmBody, rulings: &[super::sm_loft::Ruling]) -> R<SmBody> {
    use super::sm_loft as sl;
    let source = body.clone();
    let t = body.thickness;
    let (na, nb) = sl::offset_rulings(rulings, body.k_factor * t);
    let outline = clean2(sl::develop_ruled(&na, &nb));
    if outline.len() < 3 {
        return Err("Unfold: the lofted bend developed into a degenerate outline".into());
    }
    let root = body.root_flange()?.clone();
    body.solid = flat_solid(&root.trsf(), std::slice::from_ref(&outline), &[], t)?;
    body.flat = Some(Box::new(Flat {
        source,
        fixed: root.id.clone(),
        places: HashMap::new(),
        pattern: FlatPattern {
            outlines: vec![FlatOutline {
                id: root.id.clone(),
                polyline: outline,
            }],
            bend_lines: Vec::new(),
        },
    }));
    body.loft = None;
    Ok(body)
}

// ===================================================================
// Closed corner
// ===================================================================

/// replicad's SheetMetalClosedCorner: every pair of bent walls sharing a
/// corner is mitered to the corner bisector (each wall's standalone shape
/// cut before the union), on the trimmed base (body minus the full walls).
fn closed_corner(state: &State, node: &DagNode) -> R<SmBody> {
    let mut body = parent_body(state, node)?;
    let corner = param(node, "corner_type", "BUTT").to_uppercase();
    let gap = num(state, node, "gap").unwrap_or(0.0).max(0.0);
    let overlap_ratio = num(state, node, "overlap_ratio").unwrap_or(0.5);
    let t = body.thickness;
    let plane_normal = body.root_flange()?.normal();
    struct Wall {
        shape: Solid,
        o: Pnt,
        e: Pnt,
    }
    let walls: Vec<Wall> = body
        .walls
        .iter()
        .filter_map(|(fid, shape)| {
            let b = body.bends.iter().find(|b| &b.child == fid)?;
            Some(Wall {
                shape: shape.clone(),
                o: b.edge_origin,
                e: b.edge_origin + b.edge_dir.normalized() * b.edge_len,
            })
        })
        .collect();
    if walls.len() < 2 {
        return Ok(body);
    }
    let d = diag(&body.solid).max(1e-9);
    let tol = 1e-4 * d;
    let shapes: Vec<Solid> = walls.iter().map(|w| w.shape.clone()).collect();
    let mut mitered = shapes.clone();
    let mut excess: Vec<Solid> = Vec::new();
    let shared = |a: &Wall, b: &Wall| -> Option<Pnt> {
        for pa in [a.o, a.e] {
            for pb in [b.o, b.e] {
                if pa.distance(pb) <= tol {
                    return Some(pa);
                }
            }
        }
        None
    };
    let dir_into = |w: &Wall, p: Pnt| -> Pnt {
        let far = if p.distance(w.o) <= tol { w.e } else { w.o };
        (far - p).normalized()
    };
    for i in 0..walls.len() {
        for j in i + 1..walls.len() {
            let Some(p) = shared(&walls[i], &walls[j]) else {
                continue;
            };
            let (ui, uj) = (dir_into(&walls[i], p), dir_into(&walls[j], p));
            let bis = ui + uj;
            if bis.norm().powi(2) < 1e-9 {
                continue;
            }
            let bis = bis.normalized();
            let n = bis.cross(plane_normal);
            if n.norm().powi(2) < 1e-9 {
                continue;
            }
            let n = n.normalized();
            let sgn = |x: f64, d: f64| if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { d };
            let rm_i = n * -sgn(ui.dot(n), 1.0);
            let rm_j = n * -sgn(uj.dot(n), -1.0);
            let (mut off_i, mut off_j) = if gap > 0.0 { (gap / 2.0, gap / 2.0) } else { (0.0, 0.0) };
            let lap = t * 2.0 * overlap_ratio;
            if corner == "OVERLAP" {
                off_j = lap;
            } else if corner == "UNDERLAP" {
                off_i = lap;
            }
            let hs_i = half_space_at(p - rm_i * off_i, rm_i, &body.solid);
            let hs_j = half_space_at(p - rm_j * off_j, rm_j, &body.solid);
            excess.push(common(&shapes[i], &hs_i));
            excess.push(common(&shapes[j], &hs_j));
            mitered[i] = cut(&mitered[i], &hs_i);
            mitered[j] = cut(&mitered[j], &hs_j);
        }
    }
    // (body − walls) ∪ mitered walls, without re-cutting the base: the
    // body with the un-gouged mitered walls added, less what lies past the
    // bisectors and in no mitered wall
    let kept = fuse_all(&mitered);
    let excess: Vec<Solid> = excess.into_iter().filter(|e| !e.is_empty()).collect();
    let mut solid = fuse(&body.solid, &kept);
    if !excess.is_empty() {
        solid = cut(&solid, &cut(&fuse_all(&excess), &kept));
    }
    // the cuts along the bisector leave slivers of ~1e-4 between nearly
    // coincident boolean vertices; weld them
    body.solid = solid.cleaned(1e-2 * t.max(1e-3));
    Ok(body)
}
