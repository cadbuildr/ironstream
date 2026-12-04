//! Node handlers — the node-by-node DAG processor.
//!
//! This mirrors the dispatch structure of the replicad and truck kernel
//! adapters: walk the DAG in dependency order and, for each node, run a handler
//! keyed by the node's **type name** (resolved per-DAG via `serializableNodes`).
//! Handlers resolve their dependencies from [`State`] and write their result
//! back under the node id.

use crate::dag::{dep_id, dep_ids, CompilerInputDag, DagNode};
use crate::instance::{self, Role};
use crate::state::{
    Curve2, Helix, OpResult, OpShape, PartInstance, PartResult, Profile, SketchInfo, SmBody, State,
    P2,
};
use ironstream::geom::Surface;
use ironstream::gp::Ax3;
use ironstream::prelude::*;
use std::f64::consts::PI;

mod edits;
mod geom_helpers;
mod misc;
use geom_helpers::*;

/// Dispatch a single node to its handler. Unknown node types are recorded for
/// coverage reporting but never abort the compile.
pub fn dispatch(state: &mut State, type_name: &str, id: &str, node: &DagNode) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle(state, type_name, id, node);
    }));
    if r.is_err() {
        state.error(format!("{type_name}#{id}: panicked during processing"));
    }
}

fn handle(state: &mut State, type_name: &str, id: &str, node: &DagNode) {
    match type_name {
        // ---- parameters -------------------------------------------------
        "FloatParameter" | "IntParameter" => {
            if let Some(v) = node.params.get("value").and_then(|v| v.as_f64()) {
                state.numbers.insert(id.to_string(), v);
            }
        }
        "BoolParameter" => {
            if let Some(v) = node.params.get("value").and_then(|v| v.as_bool()) {
                state.bools.insert(id.to_string(), v);
            }
        }
        "StringParameter" => {
            if let Some(v) = node.params.get("value").and_then(|v| v.as_str()) {
                state.strings.insert(id.to_string(), v.to_string());
            }
        }

        // ---- 2D geometry -------------------------------------------------
        "Point" => {
            let x = state.resolve_num(&dep_id(&node.deps, "x")).unwrap_or(0.0);
            let y = state.resolve_num(&dep_id(&node.deps, "y")).unwrap_or(0.0);
            state.points2d.insert(id.to_string(), P2 { x, y });
        }
        "Point3D" => {
            let x = state.resolve_num(&dep_id(&node.deps, "x")).unwrap_or(0.0);
            let y = state.resolve_num(&dep_id(&node.deps, "y")).unwrap_or(0.0);
            let z = state.resolve_num(&dep_id(&node.deps, "z")).unwrap_or(0.0);
            state.points3d.insert(id.to_string(), Pnt::new(x, y, z));
        }
        "Line" => {
            if let (Some(p1), Some(p2)) = (dep_id(&node.deps, "p1"), dep_id(&node.deps, "p2")) {
                state.curves.insert(id.to_string(), Curve2::Line { p1, p2 });
            }
        }
        "Arc" | "EllipseArc" => {
            // Foundation Arc semantics (schema + reference kernel): p1 = start,
            // p2 = THROUGH point on the arc, p3 = end — so the chord is p1->p3
            // and the bulge comes from p2. Nodes without a p3 degrade to the
            // legacy p1->p2 chord with an optional "mid"/"through" dep; with no
            // through point at all the arc degrades to a chord (bulge 0).
            if let (Some(p1), Some(p3)) = (dep_id(&node.deps, "p1"), dep_id(&node.deps, "p3")) {
                let bulge = arc_bulge(state, node, &p1, &p3, &["p2", "mid", "through"]);
                state
                    .curves
                    .insert(id.to_string(), Curve2::Arc { p1, p2: p3, bulge });
            } else if let (Some(p1), Some(p2)) =
                (dep_id(&node.deps, "p1"), dep_id(&node.deps, "p2"))
            {
                let bulge = arc_bulge(state, node, &p1, &p2, &["mid", "through"]);
                state
                    .curves
                    .insert(id.to_string(), Curve2::Arc { p1, p2, bulge });
            }
        }
        "Circle" => {
            let center = dep_id(&node.deps, "center");
            let radius = dep_id(&node.deps, "radius");
            state.circles.insert(id.to_string(), (center, radius));
        }
        "Ellipse" => {
            let center = dep_id(&node.deps, "center");
            let a = dep_id(&node.deps, "a");
            let b = dep_id(&node.deps, "b");
            state.ellipses.insert(id.to_string(), (center, a, b));
        }
        "Helix3D" => op_helix3d(state, id, node),
        // assembly metadata: placement is already chained through frames
        "Anchor" | "RigidJoint" | "RevoluteJoint" | "SliderJoint" | "JointLimits"
        | "Connection" | "BallJoint" | "CylindricalJoint" | "PinSlotJoint" | "PlanarJoint"
        | "ScrewJoint" => {}
        "Spline3D" => {
            let pts: Vec<Pnt> = dep_ids(&node.deps, "points")
                .iter()
                .filter_map(|pid| state.points3d.get(pid).copied())
                .collect();
            state.spline3ds.insert(id.to_string(), pts);
        }
        "Polygon" | "CustomClosedShape" | "Rectangle" | "Square" | "Hexagon" | "RegularPolygon"
        | "Triangle" | "Trapezoid" | "CustomOpenShape" => {
            let curves = gather_profile_curves(state, node);
            state.profiles.insert(
                id.to_string(),
                Profile {
                    curves,
                    explicit_points: explicit_point_loop(node),
                },
            );
        }

        // ---- construction geometry --------------------------------------
        "Frame" => {
            let local = frame_local_trsf(node);
            let parent = dep_id(&node.deps, "top_frame")
                .and_then(|p| state.frames.get(&p).copied())
                .unwrap_or_else(Trsf::identity);
            state.frames.insert(id.to_string(), local.then(&parent));
        }
        "Plane" => {
            let t = dep_id(&node.deps, "frame")
                .and_then(|f| state.frames.get(&f).copied())
                .unwrap_or_else(Trsf::identity);
            state.planes.insert(id.to_string(), t);
        }
        "Sketch" => {
            state.sketches.insert(
                id.to_string(),
                SketchInfo {
                    plane_id: dep_id(&node.deps, "plane"),
                    origin_id: dep_id(&node.deps, "origin"),
                },
            );
        }
        "Axis" => {
            // Axis can be given as a Line dep, or directly via p1/p2 points.
            if let Some(line_id) = dep_id(&node.deps, "line") {
                if let Some(Curve2::Line { p1, p2 }) = state.curves.get(&line_id).cloned() {
                    state.axes.insert(id.to_string(), (p1, p2));
                }
            } else if let (Some(p1), Some(p2)) =
                (dep_id(&node.deps, "p1"), dep_id(&node.deps, "p2"))
            {
                state.axes.insert(id.to_string(), (p1, p2));
            }
        }

        // ---- 3D operations ----------------------------------------------
        "Extrusion" => op_extrusion(state, id, node),
        "Hole" => op_hole(state, id, node),
        "Lathe" => op_lathe(state, id, node),
        "Box" => op_box(state, id, node),
        "Sphere" => op_sphere(state, id, node),
        "Cylinder" => op_cylinder(state, id, node),
        "Cone" => op_cone(state, id, node),
        "Torus" => op_torus(state, id, node),
        "Mirror" => op_mirror(state, id, node),
        "Scale" => op_scale(state, id, node),
        "Loft" | "SurfaceLoft" | "MultiSectionSweep" => op_loft(state, id, node),
        "Sweep" => op_sweep(state, id, node),
        "Shell" => {
            if !edits::op_shell(state, id, node) {
                op_shell(state, id, node)
            }
        }
        "Fillet" | "Chamfer" => edits::op_blend(state, type_name, id, node),
        "OffsetFace" | "MoveFace" | "DeleteFace" | "Draft" => {
            edits::op_face_edit(state, type_name, id, node)
        }
        "Split" => edits::op_split(state, id, node),
        "Rip" => misc::op_rip(state, id, node),
        "Enclose" => misc::op_enclose(state, id, node),
        "Emboss" | "Wrap" => misc::op_emboss(state, type_name, id, node),
        "VertexChamfer" => misc::op_vertex_chamfer(state, id, node),
        "PartingLineDraft" => misc::op_parting_draft(state, id, node),
        "ImportStep" => misc::op_import_step(state, id, node),
        "DeleteBodies" | "KeepBodies" => edits::op_select_bodies(state, type_name, id, node),
        t if edits::RULE_KINDS.contains(&t) => edits::rule_node(state, t, id, node),
        "Stitch" => op_stitch(state, id, node),
        "Thicken" => {
            if !edits::op_thicken(state, id, node) {
                op_thicken(state, id, node)
            }
        }
        "ExtrudedSurface" | "RevolvedSurface" | "RuledSurface" | "PlanarSurface" => {
            edits::op_surface(state, type_name, id, node)
        }
        "Spline" => {
            let pts: Vec<P2> = dep_ids(&node.deps, "points")
                .iter()
                .filter_map(|p| state.points2d.get(p).copied())
                .collect();
            if pts.len() >= 2 {
                let pts = interpolate_spline(&pts, 16);
                state.curves.insert(id.to_string(), Curve2::Poly { pts });
            }
        }
        "SheetMetalBaseFlange" => op_sm_base_flange(state, id, node),
        "SheetMetalToSolid" => op_sm_to_solid(state, id, node),
        "SheetMetalEdgeFlange" => op_sm_edge_flange(state, id, node),
        "SheetMetalBend"
        | "SheetMetalContourFlange"
        | "SheetMetalCornerSeam"
        | "SheetMetalHem"
        | "SheetMetalMiterFlange"
        | "SheetMetalSketchedBend"
        | "SheetMetalTab"
        | "Unfold" => op_sm_passthrough(state, id, node),
        // no-op construction nodes that produce no geometry
        "FixedTranslationConstraint" | "AssemblyInterface" | "InterfaceGridSpec" => {}

        "LinearPattern" | "PolarPattern" | "MoveBody" => {
            op_transform_copies(state, type_name, id, node)
        }
        "BooleanOperation" => op_boolean(state, id, node),

        // ---- assembly nodes ---------------------------------------------
        "PartRoot" | "Part" => finalize_part(state, id, node),
        "AssemblyRoot" | "Assembly" => { /* components already registered as parts */ }

        // ---- pure metadata / not geometry-bearing -----------------------
        "BoundingBox" => {
            if let Some(op) = dep_id(&node.deps, "shape").and_then(|s| state.operations.get(&s)) {
                let b = op.solid.bbox();
                if !b.is_empty() {
                    let solid = make_box(
                        Pnt::new(b.min[0], b.min[1], b.min[2]),
                        b.max[0] - b.min[0],
                        b.max[1] - b.min[1],
                        b.max[2] - b.min[2],
                    );
                    state.operations.insert(
                        id.to_string(),
                        OpResult {
                            solid,
                            cut: false,
                            shape: OpShape::Other,
                        },
                    );
                }
            }
        }
        "Material" | "SketchOrigin" | "Color" => {}

        other => {
            // foundation convenience nodes (@expand) carry a `result` dep
            // pointing at the primitive they expand to: delegate to it.
            if let Some(r) = dep_id(&node.deps, "result") {
                if delegate_result(state, id, &r) {
                    return;
                }
            }
            if !state.unsupported.iter().any(|u| u == other) {
                state.unsupported.push(other.to_string());
            }
        }
    }
}

// ===================================================================
// Operations
// ===================================================================

/// Resolve the sketch plane transform for an operation (identity if absent).
fn op_plane(state: &State, node: &DagNode) -> Trsf {
    dep_id(&node.deps, "sketch")
        .and_then(|s| state.sketches.get(&s))
        .and_then(|si| si.plane_id.as_ref())
        .and_then(|p| state.planes.get(p).copied())
        .unwrap_or_else(Trsf::identity)
}

fn op_extrusion(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let normal = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized();
    let start = state
        .resolve_num(&dep_id(&node.deps, "start"))
        .unwrap_or(0.0);
    let end = state.resolve_num(&dep_id(&node.deps, "end")).unwrap_or(0.0);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));

    let mut shape_ids = dep_ids(&node.deps, "shape");
    shape_ids.extend(dep_ids(&node.deps, "shapes"));
    if shape_ids.is_empty() {
        state.error(format!("Extrusion#{id}: no shape"));
        return;
    }
    let taper = state
        .resolve_num(&dep_id(&node.deps, "taper"))
        .unwrap_or(0.0);
    let cond = node
        .params
        .get("end_condition")
        .and_then(|v| v.as_str())
        .unwrap_or("BLIND")
        .to_ascii_uppercase();
    let (start, end) = match cond.as_str() {
        "SYMMETRIC" | "MIDPLANE" => (-end / 2.0, end / 2.0),
        _ => (start, end),
    };
    let thin = state
        .resolve_num(&dep_id(&node.deps, "thin_wall"))
        .unwrap_or(0.0);
    if cond.starts_with("THROUGH_ALL") || thin > 0.0 {
        let mut loops: Vec<Vec<Pnt>> = Vec::new();
        for sid in &shape_ids {
            match resolve_shape_loop(state, sid, &plane) {
                Some(l) if l.len() >= 3 => loops.push(l),
                _ => state.error(format!("Extrusion#{id}: shape {sid} unresolved")),
            }
        }
        if loops.is_empty() {
            return;
        }
        let origin = plane.apply_point(Pnt::origin());
        let (u, v) = (
            plane.apply_vector(Pnt::new(1.0, 0.0, 0.0)).normalized(),
            plane.apply_vector(Pnt::new(0.0, 1.0, 0.0)).normalized(),
        );
        let prism = move |loops: &[Vec<Pnt>], a: f64, b: f64| -> Solid {
            let off = normal * a;
            let lp: Vec<Vec<Pnt>> = loops
                .iter()
                .map(|l| l.iter().map(|p| *p + off).collect())
                .collect();
            prism_regions(&lp, normal, normal * (b - a))
        };
        // thin feature: only a band `thin` wide inside the outline
        let inset: Vec<Vec<Pnt>> = if thin > 0.0 {
            loops[..1]
                .iter()
                .map(|l| {
                    let p2: Vec<[f64; 2]> = l
                        .iter()
                        .map(|p| [(*p - origin).dot(u), (*p - origin).dot(v)])
                        .collect();
                    let area: f64 = (0..p2.len())
                        .map(|i| {
                            let (a, b) = (p2[i], p2[(i + 1) % p2.len()]);
                            a[0] * b[1] - b[0] * a[1]
                        })
                        .sum();
                    let d = if area >= 0.0 { -thin } else { thin };
                    ironstream::geom_offset_wire::offset_closed_wire(&p2, d)
                        .iter()
                        .map(|q| origin + u * q[0] + v * q[1])
                        .collect()
                })
                .collect()
        } else {
            Vec::new()
        };
        let build = move |a: f64, b: f64| -> Solid {
            let (lo, hi) = (a.min(b), a.max(b));
            let outer = prism(&loops, lo, hi);
            if inset.is_empty() || inset[0].len() < 3 {
                return outer;
            }
            ironstream::prelude::cut(&outer, &prism(&inset, lo - 1.0, hi + 1.0))
        };
        if !cond.starts_with("THROUGH_ALL") {
            state.operations.insert(
                id.to_string(),
                OpResult {
                    solid: build(start, end),
                    cut,
                    shape: OpShape::Other,
                },
            );
            return;
        }
        // through all: as deep as the part's body so far reaches
        let both = cond == "THROUGH_ALL_BOTH";
        let f = move |body: &Solid| -> Solid {
            let b = body.bbox();
            let mut far: f64 = 0.0;
            for x in [b.min[0], b.max[0]] {
                for y in [b.min[1], b.max[1]] {
                    for z in [b.min[2], b.max[2]] {
                        far = far.max((Pnt::new(x, y, z) - origin).norm());
                    }
                }
            }
            let depth = far + 1.0;
            let tool = if both {
                build(-depth, depth)
            } else if end < 0.0 {
                build(start - depth, start)
            } else {
                build(start, start + depth)
            };
            if cut {
                ironstream::prelude::cut(body, &tool)
            } else {
                fuse(body, &tool)
            }
        };
        state.operations.insert(
            id.to_string(),
            OpResult {
                solid: Solid::empty(),
                cut: false,
                shape: OpShape::Modify(crate::features::Modifier(std::sync::Arc::new(f))),
            },
        );
        return;
    }
    let offset = normal * start;
    let vec = normal * (end - start);
    // shape[0] is the outer loop, the rest are holes (foundation / OCCT).
    let mut loops: Vec<Vec<Pnt>> = Vec::new();
    for sid in &shape_ids {
        match resolve_shape_loop(state, sid, &plane) {
            Some(loop_pts) if loop_pts.len() >= 3 => {
                loops.push(loop_pts.iter().map(|p| *p + offset).collect());
            }
            _ => state.error(format!("Extrusion#{id}: shape {sid} unresolved")),
        }
    }
    if loops.is_empty() {
        return;
    }
    let solid = if taper != 0.0 && loops.len() == 1 {
        // draft: the profile scales about its centroid from 1 at the base to
        // 1 - taper at the top (replicad's linear extrusion profile)
        let base = &loops[0];
        let c = base.iter().fold(Pnt::origin(), |a, p| a + *p) * (1.0 / base.len() as f64);
        let f = 1.0 - taper;
        let top: Vec<Pnt> = base.iter().map(|p| c + (*p - c) * f + vec).collect();
        loft_sections(&[base.clone(), top])
    } else {
        prism_regions(&loops, normal, vec)
    };
    let mut solid = solid;
    if taper == 0.0 {
        for sid in &shape_ids {
            if let Some((c, r)) = state.circles.get(sid) {
                let radius = r
                    .as_ref()
                    .and_then(|r| state.numbers.get(r).copied())
                    .unwrap_or(0.0);
                let centre = c
                    .as_ref()
                    .and_then(|c| state.points2d.get(c).copied())
                    .unwrap_or(P2 { x: 0.0, y: 0.0 });
                let base = plane.apply_point(Pnt::new(centre.x, centre.y, 0.0)) + offset;
                if radius > 0.0 && vec.norm() > 0.0 {
                    solid.add_hint(Surface::Cylinder {
                        placement: Ax3::from_origin_normal(
                            base,
                            vec.normalized(),
                            normal.any_perpendicular(),
                        ),
                        radius,
                    });
                }
            }
        }
    }
    let shape = match (
        shape_ids.len(),
        taper == 0.0,
        state.circles.get(&shape_ids[0]),
    ) {
        (1, true, Some((c, r))) => {
            let radius = r
                .as_ref()
                .and_then(|r| state.numbers.get(r).copied())
                .unwrap_or(0.0);
            let centre = c
                .as_ref()
                .and_then(|c| state.points2d.get(c).copied())
                .unwrap_or(P2 { x: 0.0, y: 0.0 });
            let base = plane.apply_point(Pnt::new(centre.x, centre.y, 0.0)) + offset;
            OpShape::Cylinder { base, vec, radius }
        }
        _ => OpShape::Other,
    };
    state
        .operations
        .insert(id.to_string(), OpResult { solid, cut, shape });
}

/// Extrude planar loops by `vec`: a loop inside another is that loop's hole,
/// loops side by side are separate regions (several circles of one sketch).
fn prism_regions(loops: &[Vec<Pnt>], normal: Pnt, vec: Pnt) -> Solid {
    let u = normal.any_perpendicular().normalized();
    let v = normal.cross(u);
    let flat: Vec<Vec<(f64, f64)>> = loops
        .iter()
        .map(|l| l.iter().map(|p| (p.dot(u), p.dot(v))).collect())
        .collect();
    let inside = |p: (f64, f64), poly: &[(f64, f64)]| {
        let mut c = false;
        let n = poly.len();
        for i in 0..n {
            let (a, b) = (poly[i], poly[(i + 1) % n]);
            if (a.1 > p.1) != (b.1 > p.1) && p.0 < a.0 + (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) {
                c = !c;
            }
        }
        c
    };
    // depth = how many other loops contain loop i (even: outer, odd: hole)
    let n = loops.len();
    let depth: Vec<usize> = (0..n)
        .map(|i| {
            (0..n)
                .filter(|&j| j != i && inside(flat[i][0], &flat[j]))
                .count()
        })
        .collect();
    let mut solids = Vec::new();
    for i in (0..n).filter(|&i| depth[i] % 2 == 0) {
        let holes: Vec<_> = (0..n)
            .filter(|&j| depth[j] == depth[i] + 1 && inside(flat[j][0], &flat[i]))
            .map(|j| make_polygon(&loops[j]))
            .collect();
        let outer = make_polygon(&loops[i]);
        let face = if holes.is_empty() {
            make_face(outer)
        } else {
            Face::with_holes(outer, holes)
        };
        solids.push(make_prism(&face, vec));
    }
    if solids.len() == 1 {
        solids.pop().unwrap()
    } else {
        fuse_all(&solids)
    }
}

/// `Hole` — a subtractive feature. Handled as a cut prism/cylinder when it
/// carries a shape+sketch, otherwise recorded as unsupported.
fn op_hole(state: &mut State, id: &str, node: &DagNode) {
    let has_shape =
        !dep_ids(&node.deps, "shape").is_empty() || !dep_ids(&node.deps, "shapes").is_empty();
    if has_shape {
        op_extrusion(state, id, node);
        if let Some(op) = state.operations.get_mut(id) {
            op.cut = true; // a hole always subtracts
        }
    } else if !state.unsupported.iter().any(|u| u == "Hole") {
        state.unsupported.push("Hole".to_string());
    }
}

fn op_lathe(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let shape_id = match dep_id(&node.deps, "shape") {
        Some(s) => s,
        None => {
            state.error(format!("Lathe#{id}: no shape"));
            return;
        }
    };
    let loop_pts = match resolve_shape_loop(state, &shape_id, &plane) {
        Some(p) if p.len() >= 3 => p,
        _ => {
            state.error(format!("Lathe#{id}: shape unresolved"));
            return;
        }
    };
    let axis = match dep_id(&node.deps, "axis").and_then(|a| state.axes.get(&a).cloned()) {
        Some((p1, p2)) => {
            let a = state.world_point(&p1, &plane);
            let b = state.world_point(&p2, &plane);
            match (a, b) {
                (Some(a), Some(b)) => Ax1::new(a, b - a),
                _ => {
                    state.error(format!("Lathe#{id}: axis points unresolved"));
                    return;
                }
            }
        }
        None => {
            state.error(format!("Lathe#{id}: no axis"));
            return;
        }
    };
    // Clip the profile to one half-plane relative to the revolution axis so that
    // a closed shape (e.g. a full ellipse) is automatically trimmed to the half
    // that produces a valid solid when revolved.
    let profile_pts = clip_profile_to_axis(&loop_pts, &axis);
    let wire = make_polygon(&profile_pts);
    let angle = state
        .resolve_num(&dep_id(&node.deps, "angle"))
        .filter(|a| a.abs() > 1e-9 && a.abs() < 360.0 - 1e-9)
        .map(f64::to_radians);
    let mut solid = make_revol(&wire, axis, angle.unwrap_or(2.0 * PI), state.mesh_params);
    add_revolve_hints(&mut solid, &profile_pts, &axis);
    let shape = match angle {
        None => OpShape::Revolve {
            profile: profile_pts,
            axis,
        },
        Some(_) => OpShape::Other,
    };
    state
        .operations
        .insert(id.to_string(), OpResult { solid, cut, shape });
}

/// Analytic surfaces of a revolved polygonal profile, for the STEP writer:
/// runs of profile points on one circle become a sphere (centre on the axis)
/// or torus, edges parallel to the axis a cylinder, other slanted edges a
/// cone. Planes are recovered by the writer itself.
fn add_revolve_hints(solid: &mut Solid, profile: &[Pnt], axis: &Ax1) {
    let u = axis.direction.normalized();
    let o = axis.location;
    let n = profile.len();
    if n < 3 {
        return;
    }
    let rz = |p: Pnt| {
        let d = p - o;
        let z = d.dot(u);
        ((d - u * z).norm(), z)
    };
    let pts: Vec<(f64, f64)> = profile.iter().map(|p| rz(*p)).collect();
    let scale = pts
        .iter()
        .map(|p| p.0.abs().max(p.1.abs()))
        .fold(1e-9, f64::max);
    let tol = 1e-7 * scale;
    let place = |z: f64| Ax3::from_origin_normal(o + u * z, u, u.any_perpendicular());
    let mut seen: Vec<(i64, i64, i64)> = Vec::new();
    let mut push = |solid: &mut Solid, key: (f64, f64, f64), s: Surface| {
        let q = |v: f64| (v / tol).round() as i64;
        let k = (q(key.0), q(key.1), q(key.2));
        if !seen.contains(&k) {
            seen.push(k);
            solid.add_hint(s);
        }
    };
    // straight edges
    for i in 0..n {
        let (a, b) = (pts[i], pts[(i + 1) % n]);
        if (a.1 - b.1).abs() > tol && (a.0 - b.0).abs() <= tol && a.0 > tol {
            push(
                solid,
                (1.0, a.0, 0.0),
                Surface::Cylinder {
                    placement: place(0.0),
                    radius: a.0,
                },
            );
        }
    }
    // arcs: three consecutive points on one circle, extended greedily
    let mut i = 0;
    while i < n {
        let (a, b, c) = (pts[i], pts[(i + 1) % n], pts[(i + 2) % n]);
        let Some((cr, cz, r)) = circle3(a, b, c) else {
            i += 1;
            continue;
        };
        if r > 1e3 * scale {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j + 1 < n + i && {
            let p = pts[(j + 1) % n];
            ((p.0 - cr).hypot(p.1 - cz) - r).abs() <= 1e-6 * r.max(tol)
        } {
            j += 1;
        }
        if cr.abs() <= 1e-6 * r.max(tol) {
            push(
                solid,
                (2.0, cz, r),
                Surface::Sphere {
                    placement: place(cz),
                    radius: r,
                },
            );
        } else {
            push(
                solid,
                (3.0, cr, r),
                Surface::Torus {
                    placement: place(cz),
                    major: cr,
                    minor: r,
                },
            );
        }
        i = j;
    }
}

/// Circle through three points of the (r, z) half-plane: (centre r, centre z, radius).
fn circle3(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> Option<(f64, f64, f64)> {
    let d = 2.0 * (a.0 * (b.1 - c.1) + b.0 * (c.1 - a.1) + c.0 * (a.1 - b.1));
    if d.abs() < 1e-14 {
        return None;
    }
    let (a2, b2, c2) = (
        a.0 * a.0 + a.1 * a.1,
        b.0 * b.0 + b.1 * b.1,
        c.0 * c.0 + c.1 * c.1,
    );
    let x = (a2 * (b.1 - c.1) + b2 * (c.1 - a.1) + c2 * (a.1 - b.1)) / d;
    let y = (a2 * (c.0 - b.0) + b2 * (a.0 - c.0) + c2 * (b.0 - a.0)) / d;
    Some((x, y, (a.0 - x).hypot(a.1 - y)))
}

/// Copy whatever the `result` node produced under this node's id.
fn delegate_result(state: &mut State, id: &str, r: &str) -> bool {
    let id = id.to_string();
    macro_rules! copy {
        ($m:ident) => {
            if let Some(v) = state.$m.get(r).cloned() {
                state.$m.insert(id.clone(), v);
                return true;
            }
        };
    }
    copy!(operations);
    copy!(profiles);
    copy!(curves);
    copy!(circles);
    copy!(ellipses);
    copy!(points2d);
    copy!(points3d);
    copy!(spline3ds);
    copy!(numbers);
    false
}

/// A number from `params[key]` or a numeric dependency.
fn num_of(state: &State, node: &DagNode, key: &str) -> Option<f64> {
    node.params
        .get(key)
        .and_then(|v| v.as_f64())
        .or_else(|| state.resolve_num(&dep_id(&node.deps, key)))
}

/// A 3-vector from `params[key]` ([x, y, z]) or a Point3D dependency.
fn vec_of(state: &State, node: &DagNode, key: &str, default: Pnt) -> Pnt {
    if let Some(a) = node.params.get(key).and_then(|v| v.as_array()) {
        if a.len() == 3 {
            let c: Vec<f64> = a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect();
            return Pnt::new(c[0], c[1], c[2]);
        }
    }
    dep_id(&node.deps, key)
        .and_then(|d| state.points3d.get(&d).copied())
        .unwrap_or(default)
}

fn rotation(origin: Pnt, axis: Pnt, ang: f64) -> Trsf {
    let k = axis.normalized();
    let (c, s) = (ang.cos(), ang.sin());
    let t = 1.0 - c;
    let m = [
        [
            t * k.x * k.x + c,
            t * k.x * k.y - s * k.z,
            t * k.x * k.z + s * k.y,
        ],
        [
            t * k.x * k.y + s * k.z,
            t * k.y * k.y + c,
            t * k.y * k.z - s * k.x,
        ],
        [
            t * k.x * k.z - s * k.y,
            t * k.y * k.z + s * k.x,
            t * k.z * k.z + c,
        ],
    ];
    let rot = Trsf { m, t: [0.0; 3] };
    let o2 = rot.apply_point(origin);
    Trsf {
        m,
        t: [origin.x - o2.x, origin.y - o2.y, origin.z - o2.z],
    }
}

/// LinearPattern / PolarPattern / MoveBody of a seed operation.
fn op_transform_copies(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    let Some(seed) = dep_id(&node.deps, "shape").and_then(|s| state.operations.get(&s).cloned())
    else {
        state.error(format!("{ty}#{id}: seed operation missing"));
        return;
    };
    let ts: Vec<Trsf> = match ty {
        "LinearPattern" => {
            let d = vec_of(state, node, "direction", Pnt::new(1.0, 0.0, 0.0));
            if d.norm() == 0.0 {
                state.error(format!("{ty}#{id}: zero direction"));
                return;
            }
            let d = d.normalized();
            let step = num_of(state, node, "spacing").unwrap_or(0.0);
            let n = num_of(state, node, "count").unwrap_or(1.0).max(1.0) as usize;
            (0..n)
                .map(|i| Trsf::translation(d * (step * i as f64)))
                .collect()
        }
        "PolarPattern" => {
            let n = num_of(state, node, "count").unwrap_or(1.0).max(1.0) as usize;
            let angle = num_of(state, node, "angle")
                .filter(|a| *a != 0.0)
                .unwrap_or(360.0);
            let full = (angle - 360.0).abs() < 1e-9;
            let step = if full {
                angle / n as f64
            } else {
                angle / (n.max(2) - 1) as f64
            };
            let o = vec_of(state, node, "axis_origin", Pnt::origin());
            let a = vec_of(state, node, "axis_direction", Pnt::new(0.0, 0.0, 1.0));
            (0..n)
                .map(|i| rotation(o, a, (step * i as f64).to_radians()))
                .collect()
        }
        _ => {
            let o = vec_of(state, node, "rotation_origin", Pnt::origin());
            let a = vec_of(state, node, "rotation_axis", Pnt::new(0.0, 0.0, 1.0));
            let ang = num_of(state, node, "rotation_angle")
                .unwrap_or(0.0)
                .to_radians();
            let tr = vec_of(state, node, "translation", Pnt::origin());
            vec![rotation(o, a, ang).then(&Trsf::translation(tr))]
        }
    };
    // the pattern's points and axes are part-local: conjugate by the part frame
    let f = edits::part_trsf(state, id);
    let fi = instance::inverse(&f);
    let ts: Vec<Trsf> = ts.iter().map(|t| fi.then(t).then(&f)).collect();
    let copies: Vec<Solid> = ts.iter().map(|t| seed.solid.transformed(t)).collect();
    let solid = if copies.len() == 1 {
        copies.into_iter().next().unwrap()
    } else {
        fuse_all(&copies)
    };
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: seed.cut,
            shape: OpShape::Other,
        },
    );
}

/// BooleanOperation: target op (UNION | INTERSECT | SUBTRACT) the tools.
fn op_boolean(state: &mut State, id: &str, node: &DagNode) {
    let Some(target) = dep_id(&node.deps, "target").and_then(|s| state.operations.get(&s).cloned())
    else {
        state.error(format!("BooleanOperation#{id}: target missing"));
        return;
    };
    let tools: Vec<Solid> = dep_ids(&node.deps, "tools")
        .iter()
        .filter_map(|t| state.operations.get(t).map(|o| o.solid.clone()))
        .collect();
    let kind = node
        .params
        .get("op")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| dep_id(&node.deps, "op").and_then(|d| state.strings.get(&d).cloned()))
        .unwrap_or_else(|| "SUBTRACT".into())
        .to_uppercase();
    let kind = kind.rsplit('.').next().unwrap_or("SUBTRACT").to_string();
    let solid = if tools.is_empty() {
        target.solid.clone()
    } else {
        let tool = if tools.len() == 1 {
            tools[0].clone()
        } else {
            fuse_all(&tools)
        };
        match kind.as_str() {
            "UNION" => fuse(&target.solid, &tool),
            "INTERSECT" => common(&target.solid, &tool),
            _ => cut(&target.solid, &tool),
        }
    };
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: target.cut,
            shape: OpShape::Other,
        },
    );
}

fn op_box(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let w = state
        .resolve_num(&dep_id(&node.deps, "w"))
        .unwrap_or(0.0)
        .abs();
    let h = state
        .resolve_num(&dep_id(&node.deps, "h"))
        .unwrap_or(0.0)
        .abs();
    let d = state
        .resolve_num(&dep_id(&node.deps, "d"))
        .unwrap_or(0.0)
        .abs();
    let center = sketch_origin_local(state, node);
    // Local box centered in X/Y on the sketch origin, growing +Z.
    let local = make_box_centered_xy(Pnt::new(center.x, center.y, 0.0), w, h, d);
    let solid = transform(&local, &plane);
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut,
            shape: OpShape::Other,
        },
    );
}

fn op_sphere(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let r = state
        .resolve_num(&dep_id(&node.deps, "radius"))
        .unwrap_or(0.0);
    let center_world = dep_id(&node.deps, "center")
        .and_then(|c| state.world_point(&c, &plane))
        .unwrap_or_else(|| plane.apply_point(Pnt::origin()));
    let mut solid = make_sphere(r, state.mesh_params);
    solid.transform(&Trsf::translation(center_world));
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut,
            shape: OpShape::Other,
        },
    );
}

fn op_cylinder(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let r = first_num(state, node, &["radius", "r"]).unwrap_or(0.0);
    let h = first_num(state, node, &["height", "h", "depth"]).unwrap_or(0.0);
    let center = sketch_origin_local(state, node);
    let local = make_cylinder(r, h, state.mesh_params);
    let placed = transform(
        &local,
        &Trsf::translation(Pnt::new(center.x, center.y, 0.0)).then(&plane),
    );
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: placed,
            cut,
            shape: OpShape::Other,
        },
    );
}

fn op_cone(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let r1 = first_num(state, node, &["radius", "radius1", "r1", "bottom_radius"]).unwrap_or(0.0);
    let r2 = first_num(state, node, &["radius2", "r2", "top_radius"]).unwrap_or(0.0);
    let h = first_num(state, node, &["height", "h"]).unwrap_or(0.0);
    let center = sketch_origin_local(state, node);
    let local = make_cone(r1, r2, h, state.mesh_params);
    let placed = transform(
        &local,
        &Trsf::translation(Pnt::new(center.x, center.y, 0.0)).then(&plane),
    );
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: placed,
            cut,
            shape: OpShape::Other,
        },
    );
}

fn op_torus(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let major = first_num(state, node, &["major_radius", "radius1", "major", "r1"]).unwrap_or(0.0);
    let minor = first_num(state, node, &["minor_radius", "radius2", "minor", "r2"]).unwrap_or(0.0);
    let center = sketch_origin_local(state, node);
    let local = make_torus(major, minor, state.mesh_params);
    let placed = transform(
        &local,
        &Trsf::translation(Pnt::new(center.x, center.y, 0.0)).then(&plane),
    );
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: placed,
            cut,
            shape: OpShape::Other,
        },
    );
}

fn op_mirror(state: &mut State, id: &str, node: &DagNode) {
    // Reflect the input across a plane: the `plane` node's frame, else the
    // part frame's XY / YZ / XZ (`plane_name`, default XY).
    let src = dep_id(&node.deps, "operation")
        .or_else(|| dep_id(&node.deps, "shape"))
        .and_then(|s| state.operations.get(&s).cloned());
    let Some(op) = src else {
        if !state.unsupported.iter().any(|u| u == "Mirror") {
            state.unsupported.push("Mirror".to_string());
        }
        return;
    };
    let (o, n) = match dep_id(&node.deps, "plane").and_then(|p| state.planes.get(&p).copied()) {
        Some(t) => (
            t.apply_point(Pnt::origin()),
            t.apply_vector(Pnt::new(0.0, 0.0, 1.0)),
        ),
        None => {
            let f = edits::part_trsf(state, id);
            let name = dep_id(&node.deps, "plane_name")
                .and_then(|s| state.strings.get(&s).cloned())
                .unwrap_or_else(|| "XY".into())
                .to_ascii_uppercase();
            let n = match name.as_str() {
                "YZ" => Pnt::new(1.0, 0.0, 0.0),
                "XZ" => Pnt::new(0.0, 1.0, 0.0),
                _ => Pnt::new(0.0, 0.0, 1.0),
            };
            (f.apply_point(Pnt::origin()), f.apply_vector(n))
        }
    };
    let n = n.normalized();
    // x' = x - 2 n (n.(x - o))
    let mut m = [[0.0; 3]; 3];
    let nv = [n.x, n.y, n.z];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, c) in row.iter_mut().enumerate() {
            *c = if i == j { 1.0 } else { 0.0 } - 2.0 * nv[i] * nv[j];
        }
    }
    let k = 2.0 * n.dot(o);
    let refl = Trsf {
        m,
        t: [k * n.x, k * n.y, k * n.z],
    };
    let mut mesh = op.solid.mesh().transformed(&refl);
    mesh.flip();
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: Solid::from_mesh(mesh),
            cut: op.cut,
            shape: OpShape::Other,
        },
    );
}

fn op_scale(state: &mut State, id: &str, node: &DagNode) {
    let f = first_num(state, node, &["factor", "scale", "value"]).unwrap_or(1.0);
    let src = dep_id(&node.deps, "operation")
        .or_else(|| dep_id(&node.deps, "shape"))
        .and_then(|s| state.operations.get(&s).cloned());
    if let Some(op) = src {
        // about the part frame's origin
        let fr = edits::part_trsf(state, id);
        let t = instance::inverse(&fr)
            .then(&Trsf::scale_uniform(f.abs().max(1e-9)))
            .then(&fr);
        let solid = transform(&op.solid, &t);
        state.operations.insert(
            id.to_string(),
            OpResult {
                solid,
                cut: op.cut,
                shape: OpShape::Other,
            },
        );
    } else if !state.unsupported.iter().any(|u| u == "Scale") {
        state.unsupported.push("Scale".to_string());
    }
}

// ===================================================================
// Loft / Sweep / Shell helpers
// ===================================================================

/// Resolve the sketch plane for a section in a loft/sweep — first try it
/// directly as a plane, then as a sketch whose `plane_id` points to a plane.
fn resolve_section_plane(state: &State, sketch_id: &str) -> Trsf {
    if let Some(t) = state.planes.get(sketch_id) {
        return *t;
    }
    if let Some(si) = state.sketches.get(sketch_id) {
        if let Some(pid) = &si.plane_id {
            if let Some(t) = state.planes.get(pid) {
                return *t;
            }
        }
    }
    Trsf::identity()
}

/// Resample a closed polygon loop to exactly `n` evenly-spaced points by arc
/// length. Used to ensure matching vertex counts across loft sections.
fn resample_loop(pts: &[Pnt], n: usize) -> Vec<Pnt> {
    if pts.is_empty() || n == 0 {
        return Vec::new();
    }
    let m = pts.len();
    let mut lengths = vec![0.0f64; m + 1];
    for i in 0..m {
        lengths[i + 1] = lengths[i] + pts[i].distance(pts[(i + 1) % m]);
    }
    let total = lengths[m];
    if total < 1e-12 {
        return vec![pts[0]; n];
    }
    let mut out = Vec::with_capacity(n);
    let mut seg = 0usize;
    for k in 0..n {
        let t = total * k as f64 / n as f64;
        while seg + 1 < m && lengths[seg + 1] < t {
            seg += 1;
        }
        let seg_start = lengths[seg];
        let seg_end = lengths[seg + 1];
        let seg_len = seg_end - seg_start;
        let frac = if seg_len > 1e-12 {
            (t - seg_start) / seg_len
        } else {
            0.0
        };
        let a = pts[seg];
        let b = pts[(seg + 1) % m];
        out.push(Pnt::new(
            a.x + frac * (b.x - a.x),
            a.y + frac * (b.y - a.y),
            a.z + frac * (b.z - a.z),
        ));
    }
    out
}

/// Build a solid by linearly skinning between a sequence of closed-loop sections.
/// Newell normal of a closed 3D loop (unnormalised).
fn newell(pts: &[Pnt]) -> Pnt {
    let mut n = Pnt::origin();
    let m = pts.len();
    for i in 0..m {
        let (a, b) = (pts[i], pts[(i + 1) % m]);
        n = n + Pnt::new(
            (a.y - b.y) * (a.z + b.z),
            (a.z - b.z) * (a.x + b.x),
            (a.x - b.x) * (a.y + b.y),
        );
    }
    n
}

/// Grow a closed loop to `n` points by splitting its longest edge; the
/// original vertices (a polygon's corners) are kept.
fn upsample_loop(pts: &[Pnt], n: usize) -> Vec<Pnt> {
    let mut v = pts.to_vec();
    while v.len() < n {
        let m = v.len();
        let k = (0..m)
            .max_by(|&i, &j| {
                let di = v[i].distance(v[(i + 1) % m]);
                let dj = v[j].distance(v[(j + 1) % m]);
                di.partial_cmp(&dj).unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(0);
        let mid = (v[k] + v[(k + 1) % m]) * 0.5;
        v.insert(k + 1, mid);
    }
    v
}

/// Skin a closed solid through section loops (loft / sweep). Sections keep
/// their own vertices (shorter ones are upsampled), each is oriented CCW about
/// its local loft direction keeping vertex 0 (so vertex j pairs with vertex j
/// along a curling spine such as a helix), and the result is flipped outward
/// by signed volume. Mirrors castiron's `loft_solid`.
/// Dense sections of a smooth (non-ruled) loft: each matched point runs on
/// the curve through its sections, uniformly parameterised (OCCT
/// ThruSections): the polynomial through them for up to four sections, a
/// natural cubic spline beyond.
fn smooth_sections(secs: &[Vec<Pnt>], per_span: usize) -> Vec<Vec<Pnt>> {
    let k = secs.len();
    let n = secs[0].len();
    let samples = (k - 1) * per_span;
    let ts: Vec<f64> = (0..=samples).map(|i| i as f64 / samples as f64).collect();
    let knots: Vec<f64> = (0..k).map(|i| i as f64 / (k - 1) as f64).collect();
    // per point index: the curve through its k positions, evaluated at ts
    let mut out = vec![Vec::with_capacity(n); ts.len()];
    for j in 0..n {
        let ys: Vec<Pnt> = secs.iter().map(|s| s[j]).collect();
        let eval: Box<dyn Fn(f64) -> Pnt> = if k <= 4 {
            let knots = knots.clone();
            Box::new(move |t: f64| {
                let mut p = Pnt::origin();
                for a in 0..k {
                    let mut l = 1.0;
                    for b in 0..k {
                        if a != b {
                            l *= (t - knots[b]) / (knots[a] - knots[b]);
                        }
                    }
                    p = p + ys[a] * l;
                }
                p
            })
        } else {
            // natural cubic spline, uniform spacing h
            let h = 1.0 / (k - 1) as f64;
            let mut m = vec![Pnt::origin(); k]; // second derivatives
            let (mut c, mut d) = (vec![0.0; k], vec![Pnt::origin(); k]);
            for i in 1..k - 1 {
                let rhs = (ys[i + 1] - ys[i] * 2.0 + ys[i - 1]) * (6.0 / (h * h));
                let denom = 4.0 - c[i - 1];
                c[i] = 1.0 / denom;
                d[i] = (rhs - d[i - 1]) * (1.0 / denom);
            }
            for i in (1..k - 1).rev() {
                m[i] = d[i] - m[i + 1] * c[i];
            }
            Box::new(move |t: f64| {
                let i = ((t / h).floor() as usize).min(k - 2);
                let (a, b) = (i as f64 * h, (i + 1) as f64 * h);
                let (u, v) = ((b - t) / h, (t - a) / h);
                ys[i] * u
                    + ys[i + 1] * v
                    + (m[i] * (u * u * u - u) + m[i + 1] * (v * v * v - v)) * (h * h / 6.0)
            })
        };
        for (r, &t) in out.iter_mut().zip(&ts) {
            r.push(eval(t));
        }
    }
    out
}

fn loft_sections(sections: &[Vec<Pnt>]) -> Solid {
    loft_sections_smooth(sections, false)
}

fn loft_sections_smooth(sections: &[Vec<Pnt>], smooth: bool) -> Solid {
    let secs: Vec<&Vec<Pnt>> = sections.iter().filter(|s| s.len() >= 3).collect();
    if secs.len() < 2 {
        return Solid::empty();
    }
    let n = secs.iter().map(|s| s.len()).max().unwrap_or(0);
    let secs: Vec<Vec<Pnt>> = secs
        .iter()
        .map(|s| {
            if s.len() == n {
                (*s).clone()
            } else {
                upsample_loop(s, n)
            }
        })
        .collect();
    let cents: Vec<Pnt> = secs
        .iter()
        .map(|s| s.iter().fold(Pnt::origin(), |a, p| a + *p) * (1.0 / s.len() as f64))
        .collect();
    let k = secs.len();
    let secs: Vec<Vec<Pnt>> = secs
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let mut d = if i + 1 < k {
                cents[i + 1] - cents[i]
            } else {
                cents[i] - cents[i - 1]
            };
            if d.norm() < 1e-12 {
                d = newell(&sections[0]);
            }
            if newell(&s).dot(d) < 0.0 {
                let mut r = vec![s[0]];
                r.extend(s[1..].iter().rev().cloned());
                r
            } else {
                s
            }
        })
        .collect();
    let secs = if smooth && k >= 3 {
        smooth_sections(&secs, 16)
    } else {
        secs
    };
    let k = secs.len();
    let mut m = TriMesh::new();
    for w in secs.windows(2) {
        let (s0, s1) = (&w[0], &w[1]);
        for i in 0..n {
            let j = (i + 1) % n;
            // CCW sections about the ascent: (v00, v11, v10), (v00, v01, v11)
            m.push_triangle(s0[i], s1[j], s1[i]);
            m.push_triangle(s0[i], s0[j], s1[j]);
        }
    }
    // caps: first faces back along the loft, last faces forward
    let cap = |m: &mut TriMesh, loop_: &[Pnt], forward: bool| {
        let face = Face::new(make_polygon(loop_));
        let fwd_n = newell(loop_);
        for t in face.triangulate() {
            let tn = (t[1] - t[0]).cross(t[2] - t[0]);
            let same = tn.dot(fwd_n) >= 0.0;
            if same == forward {
                m.push_triangle(t[0], t[1], t[2]);
            } else {
                m.push_triangle(t[0], t[2], t[1]);
            }
        }
    };
    cap(&mut m, &secs[0], false);
    cap(&mut m, &secs[k - 1], true);
    let mut m = m.welded(1e-7);
    if m.signed_volume() < 0.0 {
        m.flip();
    }
    Solid::from_mesh(m)
}

fn op_loft(state: &mut State, id: &str, node: &DagNode) {
    let is_cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    // shapes/profiles are the profile ids; sketchs/sketches are the plane ids.
    let shape_ids: Vec<String> = {
        let mut v = dep_ids(&node.deps, "shapes");
        v.extend(dep_ids(&node.deps, "profiles"));
        v
    };
    let sketch_ids: Vec<String> = {
        let mut v = dep_ids(&node.deps, "sketchs");
        v.extend(dep_ids(&node.deps, "sketches"));
        v
    };
    if shape_ids.len() < 2 {
        state.unsupported.push(format!("Loft<2sections#{id}"));
        return;
    }
    let mut sections: Vec<Vec<Pnt>> = Vec::new();
    for (i, sid) in shape_ids.iter().enumerate() {
        let plane = if i < sketch_ids.len() {
            resolve_section_plane(state, &sketch_ids[i])
        } else {
            Trsf::identity()
        };
        if let Some(pts) = resolve_shape_loop(state, sid, &plane) {
            if pts.len() >= 3 {
                sections.push(pts);
            }
        }
    }
    if sections.len() < 2 {
        state.error(format!("Loft#{id}: fewer than 2 resolved sections"));
        return;
    }
    let ruled = state.resolve_bool(&dep_id(&node.deps, "ruled"));
    let solid = loft_sections_smooth(&sections, !ruled);
    if state.type_of.get(id).is_some_and(|t| t == "SurfaceLoft") {
        // the open lateral sheet: the closed loft without its two caps
        let mesh = solid.mesh();
        let ends: Vec<(Pnt, Pnt)> = [&sections[0], &sections[sections.len() - 1]]
            .iter()
            .map(|s| {
                let c = s.iter().fold(Pnt::origin(), |a, p| a + *p) * (1.0 / s.len() as f64);
                (c, newell(s).normalized())
            })
            .collect();
        let mut sheet = TriMesh::new();
        for t in &mesh.tris {
            let p = [mesh.verts[t[0]], mesh.verts[t[1]], mesh.verts[t[2]]];
            let on_cap = ends
                .iter()
                .any(|(c, n)| p.iter().all(|q| (*q - *c).dot(*n).abs() < 1e-7));
            if !on_cap {
                sheet.push_triangle(p[0], p[1], p[2]);
            }
        }
        state.operations.insert(
            id.to_string(),
            OpResult {
                solid,
                cut: is_cut,
                shape: OpShape::Sheet(sheet),
            },
        );
        return;
    }
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: is_cut,
            shape: OpShape::Other,
        },
    );
}

/// Build two perpendicular axes for a given forward direction.
fn perpendicular_basis(fwd: Pnt) -> (Pnt, Pnt) {
    let not_n = if fwd.x.abs() < 0.9 {
        Pnt::new(1.0, 0.0, 0.0)
    } else {
        Pnt::new(0.0, 1.0, 0.0)
    };
    let tx = fwd.cross(not_n).normalized();
    let ty = fwd.cross(tx).normalized();
    (tx, ty)
}

/// Rotation-minimizing path frames for sweeping a profile along a polyline.
fn build_path_frames(path: &[Pnt]) -> Vec<Trsf> {
    let n = path.len();
    if n < 2 {
        return Vec::new();
    }
    let mut frames = Vec::with_capacity(n);
    let fwd = (path[1] - path[0]).normalized();
    let (mut tx, mut ty) = perpendicular_basis(fwd);
    frames.push(Trsf {
        m: [
            [tx.x, ty.x, fwd.x],
            [tx.y, ty.y, fwd.y],
            [tx.z, ty.z, fwd.z],
        ],
        t: [path[0].x, path[0].y, path[0].z],
    });
    for i in 1..n {
        let new_fwd = if i + 1 < n {
            (path[i + 1] - path[i - 1]).normalized()
        } else {
            (path[i] - path[i - 1]).normalized()
        };
        // Project tx onto plane perpendicular to new_fwd (rotation-minimizing transport).
        let dot = tx.dot(new_fwd);
        let new_tx_raw = tx - new_fwd * dot;
        let new_tx = if new_tx_raw.norm() > 1e-9 {
            new_tx_raw.normalized()
        } else {
            tx
        };
        let new_ty_raw = new_fwd.cross(new_tx);
        let new_ty = if new_ty_raw.norm() > 1e-9 {
            new_ty_raw.normalized()
        } else {
            ty
        };
        tx = new_tx;
        ty = new_ty;
        frames.push(Trsf {
            m: [
                [tx.x, ty.x, new_fwd.x],
                [tx.y, ty.y, new_fwd.y],
                [tx.z, ty.z, new_fwd.z],
            ],
            t: [path[i].x, path[i].y, path[i].z],
        });
    }
    frames
}

/// The X direction OCCT's `gp_Ax2(P, V)` picks for main direction `V`, so a
/// helix on `gp_Ax3(center, dir)` starts where replicad's `makeHelix` does.
fn ax2_xdir(v: Pnt) -> Pnt {
    let (a, b, c) = (v.x, v.y, v.z);
    let (aa, ba, ca) = (a.abs(), b.abs(), c.abs());
    let x = if ba <= aa && ba <= ca {
        if aa > ca {
            Pnt::new(-c, 0.0, a)
        } else {
            Pnt::new(c, 0.0, -a)
        }
    } else if aa <= ba && aa <= ca {
        if ba > ca {
            Pnt::new(0.0, -c, b)
        } else {
            Pnt::new(0.0, c, -b)
        }
    } else if aa > ba {
        Pnt::new(-b, a, 0.0)
    } else {
        Pnt::new(b, -a, 0.0)
    };
    x.normalized()
}

const HELIX_SEG_PER_TURN: f64 = 36.0;

fn op_helix3d(state: &mut State, id: &str, node: &DagNode) {
    let num = |k: &str, d: f64| state.resolve_num(&dep_id(&node.deps, k)).unwrap_or(d);
    let (pitch, height, radius) = (num("pitch", 1.0), num("height", 1.0), num("radius", 1.0));
    let center = dep_id(&node.deps, "center")
        .and_then(|c| state.points3d.get(&c).copied())
        .unwrap_or_else(Pnt::origin);
    let axis = dep_id(&node.deps, "dir")
        .and_then(|c| state.points3d.get(&c).copied())
        .unwrap_or(Pnt::new(0.0, 0.0, 1.0))
        .normalized();
    let sign = if state.resolve_bool(&dep_id(&node.deps, "lefthand")) {
        -1.0
    } else {
        1.0
    };
    let e1 = ax2_xdir(axis);
    let e2 = axis.cross(e1);
    let turns = if pitch != 0.0 { height / pitch } else { 0.0 };
    let npts = ((turns * HELIX_SEG_PER_TURN).ceil() as usize).clamp(2, 6000);
    let pts: Vec<Pnt> = (0..=npts)
        .map(|i| {
            let f = i as f64 / npts as f64;
            let a = sign * 2.0 * PI * turns * f;
            center + (e1 * a.cos() + e2 * a.sin()) * radius + axis * (height * f)
        })
        .collect();
    state.spline3ds.insert(id.to_string(), pts);
    state.helices.insert(
        id.to_string(),
        Helix {
            center,
            axis,
            radius,
            pitch,
            height,
            sign,
        },
    );
}

/// Rodrigues rotation of vector `v` about unit `k` by `ang`.
fn rot_vec(v: Pnt, k: Pnt, ang: f64) -> Pnt {
    let (c, s) = (ang.cos(), ang.sin());
    v * c + k.cross(v) * s + k * (k.dot(v) * (1.0 - c))
}

/// Rotation-minimising frames (double reflection) along a polyline:
/// (tangent, r) per point.
fn rmf(path: &[Pnt]) -> Vec<(Pnt, Pnt)> {
    let m = path.len();
    let tans: Vec<Pnt> = (0..m)
        .map(|i| (path[(i + 1).min(m - 1)] - path[i.saturating_sub(1)]).normalized())
        .collect();
    let (mut r, _) = perpendicular_basis(tans[0]);
    let mut out = vec![(tans[0], r)];
    for i in 0..m - 1 {
        let v1 = path[i + 1] - path[i];
        let c1 = v1.dot(v1);
        if c1 < 1e-24 {
            out.push((tans[i + 1], r));
            continue;
        }
        let rl = r - v1 * (2.0 / c1 * v1.dot(r));
        let tl = tans[i] - v1 * (2.0 / c1 * v1.dot(tans[i]));
        let v2 = tans[i + 1] - tl;
        let c2 = v2.dot(v2);
        r = if c2 < 1e-24 {
            rl
        } else {
            rl - v2 * (2.0 / c2 * v2.dot(rl))
        }
        .normalized();
        out.push((tans[i + 1], r));
    }
    out
}

/// Sweep the way the OCCT kernel does (replicad `genericSweep` with
/// `forceProfileSpineOthogonality`): the profile is drawn on its sketch
/// plane's axes re-origined at the path start, rotated about that point to be
/// orthogonal to the tangent, then moved by the path law — the exact helical
/// motion for a Helix3D, rotation-minimising frames otherwise.
fn op_sweep(state: &mut State, id: &str, node: &DagNode) {
    let is_cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let profile_id = match dep_id(&node.deps, "profile").or_else(|| dep_id(&node.deps, "shape")) {
        Some(p) => p,
        None => {
            state.error(format!("Sweep#{id}: no profile"));
            return;
        }
    };
    let path_id = match dep_id(&node.deps, "path") {
        Some(p) => p,
        None => {
            state.error(format!("Sweep#{id}: no path"));
            return;
        }
    };
    let local = match resolve_shape_loop(state, &profile_id, &Trsf::identity()) {
        Some(p) if p.len() >= 3 => p,
        _ => {
            state.error(format!("Sweep#{id}: profile unresolved"));
            return;
        }
    };
    let path = state.spline3ds.get(&path_id).cloned().unwrap_or_default();
    if path.len() < 2 {
        state.error(format!("Sweep#{id}: path has < 2 points"));
        return;
    }
    let twist = state
        .resolve_num(&dep_id(&node.deps, "twist"))
        .unwrap_or(0.0)
        .to_radians();
    // Point3D-built paths are in the owning part's frame; sketches are already
    // world-placed through their frame chain.
    let part = state
        .owner_frame
        .get(id)
        .and_then(|f| state.frames.get(f))
        .copied();
    let (path, helix_local) = match part {
        Some(t) => (
            path.iter().map(|p| t.apply_point(*p)).collect::<Vec<Pnt>>(),
            state.helices.get(&path_id).map(|h| Helix {
                center: t.apply_point(h.center),
                axis: t.apply_vector(h.axis).normalized(),
                ..*h
            }),
        ),
        None => (path, state.helices.get(&path_id).copied()),
    };
    let plane = op_plane(state, node);
    let xd = plane.apply_vector(Pnt::new(1.0, 0.0, 0.0)).normalized();
    let nd = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized();
    let yd = nd.cross(xd);
    let origin = path[0];
    let mut base: Vec<Pnt> = local.iter().map(|p| origin + xd * p.x + yd * p.y).collect();

    let helix = helix_local;
    let frames = if helix.is_none() {
        rmf(&path)
    } else {
        Vec::new()
    };
    let t0 = match helix {
        Some(h) => {
            let e1 = (path[0] - h.center).normalized();
            let e2 = h.axis.cross(e1);
            (e2 * (h.sign * 2.0 * PI * h.radius) + h.axis * h.pitch).normalized()
        }
        None => frames[0].0,
    };
    let n0 = if nd.dot(t0) >= 0.0 { nd } else { -nd };
    let ax = n0.cross(t0);
    let (sn, cs) = (ax.norm(), n0.dot(t0).clamp(-1.0, 1.0));
    if sn > 1e-12 {
        let (k, ang) = (ax * (1.0 / sn), sn.atan2(cs));
        base = base
            .iter()
            .map(|p| origin + rot_vec(*p - origin, k, ang))
            .collect();
    }

    let last = (path.len() - 1).max(1) as f64;
    let sections: Vec<Vec<Pnt>> = match helix {
        Some(h) => {
            let turns = if h.pitch != 0.0 {
                h.height / h.pitch
            } else {
                0.0
            };
            (0..path.len())
                .map(|i| {
                    let f = i as f64 / last;
                    let ang = h.sign * 2.0 * PI * turns * f;
                    base.iter()
                        .map(|p| {
                            let p = if twist != 0.0 {
                                origin + rot_vec(*p - origin, t0, twist * f)
                            } else {
                                *p
                            };
                            h.center + rot_vec(p - h.center, h.axis, ang) + h.axis * (h.height * f)
                        })
                        .collect()
                })
                .collect()
        }
        None => {
            let (t_0, r_0) = frames[0];
            let b_0 = t_0.cross(r_0);
            let loc: Vec<(f64, f64, f64)> = base
                .iter()
                .map(|p| {
                    let d = *p - origin;
                    (d.dot(r_0), d.dot(b_0), d.dot(t_0))
                })
                .collect();
            frames
                .iter()
                .enumerate()
                .map(|(i, &(t, r))| {
                    let b = t.cross(r);
                    let tw = twist * i as f64 / last;
                    let (c, s) = (tw.cos(), tw.sin());
                    loc.iter()
                        .map(|&(u, v, w)| {
                            path[i] + r * (u * c - v * s) + b * (u * s + v * c) + t * w
                        })
                        .collect()
                })
                .collect()
        }
    };
    let solid = loft_sections(&sections);
    let shape = match helix {
        Some(h) if twist == 0.0 => OpShape::Helical(crate::thread::HelicalSweep {
            section: base.clone(),
            center: h.center,
            axis: h.axis,
            sign: h.sign,
            pitch: h.pitch,
            height: h.height,
        }),
        _ => OpShape::Other,
    };
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: is_cut,
            shape,
        },
    );
}

fn op_shell(state: &mut State, id: &str, node: &DagNode) {
    let is_cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    let thickness = state
        .resolve_num(&dep_id(&node.deps, "thickness"))
        .unwrap_or(1.0);
    let solid_id = match dep_id(&node.deps, "solid")
        .or_else(|| dep_id(&node.deps, "body"))
        .or_else(|| dep_id(&node.deps, "operation"))
    {
        Some(s) => s,
        None => {
            state.error(format!("Shell#{id}: no solid"));
            return;
        }
    };
    let outer = match state.operations.get(&solid_id).map(|op| op.solid.clone()) {
        Some(s) => s,
        None => {
            state.error(format!("Shell#{id}: solid {solid_id} not found"));
            return;
        }
    };
    let bb = outer.bbox();
    let t = thickness;
    let ix = (bb.max[0] - bb.min[0] - 2.0 * t).max(0.0);
    let iy = (bb.max[1] - bb.min[1] - 2.0 * t).max(0.0);
    let iz = (bb.max[2] - bb.min[2] - t).max(0.0); // open on top
    if ix < 1e-9 || iy < 1e-9 || iz < 1e-9 {
        state.operations.insert(
            id.to_string(),
            OpResult {
                solid: outer,
                cut: is_cut,
                shape: OpShape::Other,
            },
        );
        return;
    }
    let inner = make_box(
        Pnt::new(bb.min[0] + t, bb.min[1] + t, bb.min[2] + t),
        ix,
        iy,
        iz,
    );
    let hollow = cut(&outer, &inner);
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: hollow,
            cut: is_cut,
            shape: OpShape::Other,
        },
    );
}

fn op_thicken(state: &mut State, id: &str, node: &DagNode) {
    // Thicken passes the surface/shape dep through (it's already a solid from SurfaceLoft).
    let solid_id = match dep_id(&node.deps, "surface")
        .or_else(|| dep_id(&node.deps, "shape"))
        .or_else(|| dep_id(&node.deps, "solid"))
    {
        Some(s) => s,
        None => return,
    };
    let is_cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    if let Some(op) = state.operations.get(&solid_id).cloned() {
        state.operations.insert(
            id.to_string(),
            OpResult {
                solid: op.solid,
                cut: is_cut,
                shape: OpShape::Other,
            },
        );
    }
}

fn op_stitch(state: &mut State, id: &str, node: &DagNode) {
    // Stitch joins a list of surfaces (operations) into a single solid via fuse_all.
    let surface_ids = dep_ids(&node.deps, "surfaces");
    if surface_ids.is_empty() {
        // Fall back to treating it like a Shell if a solid dep is present.
        op_shell(state, id, node);
        return;
    }
    let solids: Vec<Solid> = surface_ids
        .iter()
        .filter_map(|sid| state.operations.get(sid).map(|op| op.solid.clone()))
        .filter(|s| !s.is_empty())
        .collect();
    if solids.is_empty() {
        state.error(format!("Stitch#{id}: no resolved surfaces"));
        return;
    }
    let solid = fuse_all(&solids);
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: false,
            shape: OpShape::Other,
        },
    );
}

// ===================================================================
// Sheet-metal operations
// ===================================================================

fn op_sm_base_flange(state: &mut State, id: &str, node: &DagNode) {
    let plane = op_plane(state, node);
    let thickness = state
        .resolve_num(&dep_id(&node.deps, "thickness"))
        .unwrap_or(1.0);
    let direction = dep_id(&node.deps, "direction")
        .and_then(|d| state.strings.get(&d).cloned())
        .unwrap_or_else(|| "positive".to_string());
    let profile_id = match dep_id(&node.deps, "profile").or_else(|| dep_id(&node.deps, "shape")) {
        Some(p) => p,
        None => return,
    };
    let loop_pts = match resolve_shape_loop(state, &profile_id, &plane) {
        Some(p) if p.len() >= 3 => p,
        _ => return,
    };
    let normal = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized();
    let (start_off, end_off) = match direction.as_str() {
        "negative" => (-thickness, 0.0),
        "both" => (-thickness / 2.0, thickness / 2.0),
        _ => (0.0, thickness), // "positive"
    };
    let offset = normal * start_off;
    let vec = normal * (end_off - start_off);
    let shifted: Vec<Pnt> = loop_pts.iter().map(|p| *p + offset).collect();
    let face = make_face(make_polygon(&shifted));
    let solid = make_prism(&face, vec);
    state.sm_bodies.insert(
        id.to_string(),
        SmBody {
            solid: solid.clone(),
            thickness,
            plane,
        },
    );
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: false,
            shape: OpShape::Other,
        },
    );
}

fn op_sm_to_solid(state: &mut State, id: &str, node: &DagNode) {
    let body_id = match dep_id(&node.deps, "body") {
        Some(b) => b,
        None => return,
    };
    let solid = if let Some(sm) = state.sm_bodies.get(&body_id).cloned() {
        sm.solid
    } else if let Some(op) = state.operations.get(&body_id).cloned() {
        op.solid
    } else {
        return;
    };
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: false,
            shape: OpShape::Other,
        },
    );
}

fn op_sm_edge_flange(state: &mut State, id: &str, node: &DagNode) {
    let body_id = match dep_id(&node.deps, "body") {
        Some(b) => b,
        None => return,
    };
    let length = state
        .resolve_num(&dep_id(&node.deps, "length"))
        .unwrap_or(20.0);
    let bend_angle_deg = state
        .resolve_num(&dep_id(&node.deps, "bend_angle"))
        .unwrap_or(90.0);

    // Retrieve the parent sm body (or promote an operation to one).
    let parent = if let Some(sm) = state.sm_bodies.get(&body_id).cloned() {
        sm
    } else if let Some(op) = state.operations.get(&body_id).cloned() {
        let t = 2.0; // default thickness guess
        SmBody {
            solid: op.solid,
            thickness: t,
            plane: Trsf::identity(),
        }
    } else {
        return;
    };

    let bb = parent.solid.bbox();
    let t = parent.thickness;
    let dx = bb.max[0] - bb.min[0];
    let dy = bb.max[1] - bb.min[1];
    let bend_rad = bend_angle_deg.to_radians();
    let flange_z = (length * bend_rad.sin()).max(1e-3);

    // Attach a simple perpendicular flange to the longer horizontal edge.
    let flange = if dy >= dx {
        make_box(
            Pnt::new(bb.max[0] - t, bb.min[1], bb.max[2]),
            t,
            dy,
            flange_z,
        )
    } else {
        make_box(
            Pnt::new(bb.min[0], bb.max[1] - t, bb.max[2]),
            dx,
            t,
            flange_z,
        )
    };

    let new_solid = fuse(&parent.solid, &flange);
    state.sm_bodies.insert(
        id.to_string(),
        SmBody {
            solid: new_solid.clone(),
            thickness: t,
            plane: parent.plane,
        },
    );
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: new_solid,
            cut: false,
            shape: OpShape::Other,
        },
    );
}

fn op_sm_passthrough(state: &mut State, id: &str, node: &DagNode) {
    let ty = state
        .type_of
        .get(id)
        .cloned()
        .unwrap_or_else(|| "SheetMetal".into());
    state.error(format!(
        "{ty}#{id}: bend/unfold not modelled by the IronStream kernel; the flat body is shown"
    ));
    let body_id = dep_id(&node.deps, "body")
        .or_else(|| dep_id(&node.deps, "solid"))
        .or_else(|| dep_id(&node.deps, "operation"));
    if let Some(bid) = body_id {
        if let Some(sm) = state.sm_bodies.get(&bid).cloned() {
            state.sm_bodies.insert(id.to_string(), sm.clone());
            state.operations.insert(
                id.to_string(),
                OpResult {
                    solid: sm.solid,
                    cut: false,
                    shape: OpShape::Other,
                },
            );
        } else if let Some(op) = state.operations.get(&bid).cloned() {
            state.operations.insert(id.to_string(), op);
        }
    }
}

// ===================================================================
// Part assembly
// ===================================================================

/// A revolved body followed by through-bores on its own axis (beads, washers,
/// pulleys, turned parts): cut the bores out of the *profile* (keep r >= bore
/// radius) and revolve once. Exact, and it avoids the mesh boolean of a
/// cylinder through a revolved surface, which shatters the facets near the
/// axis into slivers.
fn fold_coaxial_bores(ops: &mut Vec<OpResult>, mp: MeshParams) {
    if ops.len() < 2 || ops[0].cut {
        return;
    }
    let OpShape::Revolve { profile, axis } = ops[0].shape.clone() else {
        return;
    };
    let u = axis.direction.normalized();
    let o = axis.location;
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut rmax = 0.0f64;
    for p in &profile {
        let t = (*p - o).dot(u);
        lo = lo.min(t);
        hi = hi.max(t);
        rmax = rmax.max(((*p - o) - u * t).norm());
    }
    let tol = 1e-9 * (hi - lo).abs().max(rmax).max(1.0);
    // in-plane radial direction of the profile
    let c = profile.iter().fold(Pnt::origin(), |a, p| a + *p) * (1.0 / profile.len() as f64);
    let w = (c - o) - u * (c - o).dot(u);
    if w.norm() < tol {
        return;
    }
    let w = w.normalized();
    let mut prof = profile.clone();
    let mut k = 1;
    while k < ops.len() && ops[k].cut {
        let OpShape::Cylinder { base, vec, radius } = ops[k].shape else {
            break;
        };
        let d = vec.normalized();
        let off = (base - o) - u * (base - o).dot(u);
        if d.cross(u).norm() > 1e-9 || off.norm() > tol || radius <= 0.0 {
            break;
        }
        let (t0, t1) = {
            let a = (base - o).dot(u);
            let b = (base + vec - o).dot(u);
            (a.min(b), a.max(b))
        };
        if t0 > lo + tol || t1 < hi - tol {
            break; // blind bore: leave it to the boolean
        }
        prof = clip_min_radius(&prof, o, w, radius);
        if prof.len() < 3 {
            return; // bore removes everything: let the boolean say so
        }
        k += 1;
    }
    if k == 1 {
        return;
    }
    let mut solid = make_revol(&make_polygon(&prof), axis, 2.0 * PI, mp);
    add_revolve_hints(&mut solid, &prof, &axis);
    ops[0] = OpResult {
        solid,
        cut: false,
        shape: OpShape::Revolve {
            profile: prof,
            axis,
        },
    };
    ops.drain(1..k);
}

/// Meridians around a threaded surface: half a plain circle's count. The
/// helical crest and root lines carry the shape, so the facets between them
/// can be twice as wide at the same look (OCCT's thread meshes are coarser
/// still).
fn thread_columns(mp: MeshParams, radius: f64) -> usize {
    (mp.segs_for(radius) / 2).max(24)
}

/// Fold a helical thread sweep into the solid it belongs to (see `thread`):
/// - external: an additive revolve, any additive ops, then the additive
///   sweep on the revolve's axis -> one threaded revolve;
/// - internal: a through-bore cut, any cuts, then the additive sweep on the
///   bore's axis -> one threaded-bore cut tool, when every sampled ridge
///   point lies inside the material the bore went through.
/// Anything else, or a ridge that does not touch its body, keeps the boolean.
fn fold_threads(ops: &mut Vec<OpResult>, mp: MeshParams) {
    use crate::thread::{threaded_solid, AxisFrame, Radius};
    if std::env::var("IRONSTREAM_NO_THREAD_FOLD").is_ok() {
        return;
    }
    let dbg = std::env::var("IRONSTREAM_DEBUG_FOLD").is_ok();
    let mut s = 0;
    while s < ops.len() {
        let OpShape::Helical(sw) = ops[s].shape.clone() else {
            s += 1;
            continue;
        };
        if ops[s].cut {
            s += 1;
            continue;
        }
        let mut folded = false;
        // external: the nearest revolve or straight cylinder before it, with
        // only additive ops or cuts clear of the ridge in between
        let ridge_box = ops[s].solid.bbox();
        let clear = |o: &OpResult| {
            let b = o.solid.bbox();
            (0..3).any(|k| b.max[k] < ridge_box.min[k] || b.min[k] > ridge_box.max[k])
        };
        let mut a = s;
        while a > 0 && (!ops[a - 1].cut || clear(&ops[a - 1])) {
            a -= 1;
            if ops[a].cut {
                continue;
            }
            let body = match ops[a].shape.clone() {
                OpShape::Revolve { profile, axis } => {
                    let f = AxisFrame::new(axis.location, axis.direction);
                    let rmax = profile
                        .iter()
                        .map(|p| {
                            let d = *p - f.o;
                            (d - f.u * d.dot(f.u)).norm()
                        })
                        .fold(0.0, f64::max);
                    Radius::of_revolve_profile(&profile, &f).map(|r| (f, r, rmax))
                }
                OpShape::Cylinder { base, vec, radius } => {
                    let f = AxisFrame::new(base, vec);
                    Some((f, Radius::constant(0.0, vec.norm(), radius), radius))
                }
                _ => continue,
            };
            let Some((f, body, rmax)) = body else { break };
            let co = f.coaxial(sw.center, sw.axis, 1e-7 * rmax.max(1.0));
            if dbg {
                eprintln!("ext: coaxial={co}");
            }
            if co {
                let r = threaded_solid(&body, &sw, &f, true, thread_columns(mp, rmax));
                if dbg {
                    eprintln!("ext: threaded={}", r.is_some());
                }
                if let Some(solid) = r {
                    ops[a] = OpResult {
                        solid,
                        cut: false,
                        shape: OpShape::Other,
                    };
                    ops.remove(s);
                    folded = true;
                }
            }
            break;
        }
        if folded {
            continue;
        }
        // internal: nearest through-bore cut before it, only cuts between
        let mut c = s;
        while c > 0 && ops[c - 1].cut {
            c -= 1;
            if let OpShape::Cylinder { base, vec, radius } = ops[c].shape {
                let f = AxisFrame::new(base, vec);
                if !f.coaxial(sw.center, sw.axis, 1e-7 * radius.max(1.0)) {
                    continue;
                }
                // A through-bore's caps lie in the body's end faces; coplanar
                // faces are where the mesh boolean leaves gaps. Where nothing
                // is beyond an end, run the tool a little past it.
                let len = vec.norm();
                let reach = 1e-3 * len.max(radius).max(1.0);
                let clear_beyond = |z: f64| {
                    (0..8).all(|k| {
                        let a = 2.0 * PI * k as f64 / 8.0;
                        let q = f.o + f.u * z + (f.e1 * a.cos() + f.e2 * a.sin()) * (radius * 1.05);
                        !ops[..c]
                            .iter()
                            .any(|o| !o.cut && crate::iou::point_in_mesh(o.solid.mesh(), q))
                    })
                };
                let z0 = if clear_beyond(-reach) { -reach } else { 0.0 };
                let z1 = if clear_beyond(len + reach) {
                    len + reach
                } else {
                    len
                };
                let body = Radius::constant(z0, z1, radius);
                // ridge must sit in material: sample the swept section
                let material: Vec<&Solid> = ops[..c]
                    .iter()
                    .filter(|o| !o.cut)
                    .map(|o| &o.solid)
                    .collect();
                let turns = sw.height / sw.pitch;
                let inside = (0..=8).all(|i| {
                    let t = i as f64 / 8.0;
                    let ang = sw.sign * 2.0 * PI * turns * t;
                    sw.section.iter().all(|p| {
                        let q = sw.center
                            + rot_vec(*p - sw.center, sw.axis, ang)
                            + sw.axis * (sw.height * t);
                        let d = q - f.o;
                        let r = (d - f.u * d.dot(f.u)).norm();
                        r <= radius + 1e-9
                            || material
                                .iter()
                                .any(|m| crate::iou::point_in_mesh(m.mesh(), q))
                    })
                });
                if !inside {
                    break;
                }
                // A thread that starts or ends exactly in the body's end face
                // puts tool vertices on that face; the mesh boolean then
                // pinches the rim. Nudge the ridge a hair (1e-5 pitch) off it.
                let nudge = f.u * (1e-5 * sw.pitch);
                let sw = crate::thread::HelicalSweep {
                    section: sw.section.iter().map(|p| *p + nudge).collect(),
                    center: sw.center + nudge,
                    ..sw.clone()
                };
                if let Some(solid) =
                    threaded_solid(&body, &sw, &f, false, thread_columns(mp, radius))
                {
                    if dbg {
                        let mut ec: std::collections::HashMap<(usize, usize), u32> =
                            Default::default();
                        for t in &solid.mesh().tris {
                            for k in 0..3 {
                                let (a, b) = (t[k], t[(k + 1) % 3]);
                                *ec.entry((a.min(b), a.max(b))).or_insert(0) += 1;
                            }
                        }
                        let bad: Vec<_> = ec
                            .iter()
                            .filter(|(_, &c)| c != 2)
                            .map(|(e, c)| (solid.mesh().verts[e.0], solid.mesh().verts[e.1], *c))
                            .take(4)
                            .collect();
                        eprintln!(
                            "int tool: {} edges not shared by exactly 2: {:?}",
                            ec.values().filter(|&&c| c != 2).count(),
                            bad
                        );
                        let reference = cut(&ops[c].solid, &ops[s].solid);
                        eprintln!("int: tool vol {:.3} vs bore-minus-ridge {:.3} (bore {:.3}, ridge {:.3}) r={radius} pitch={} h={}", solid.volume(), reference.volume(), ops[c].solid.volume(), ops[s].solid.volume(), sw.pitch, sw.height);
                    }
                    ops[c] = OpResult {
                        solid,
                        cut: true,
                        shape: OpShape::Other,
                    };
                    ops.remove(s);
                    folded = true;
                }
                break;
            }
        }
        if !folded {
            s += 1;
        }
    }
}

/// Sutherland-Hodgman clip of a profile (in a plane containing the axis) to
/// the side `(p - o) . w >= r`.
fn clip_min_radius(pts: &[Pnt], o: Pnt, w: Pnt, r: f64) -> Vec<Pnt> {
    let f = |p: Pnt| (p - o).dot(w) - r;
    let mut out = Vec::with_capacity(pts.len() + 2);
    for i in 0..pts.len() {
        let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
        let (fa, fb) = (f(a), f(b));
        if fa >= 0.0 {
            out.push(a);
        }
        if (fa >= 0.0) != (fb >= 0.0) {
            let t = fa / (fa - fb);
            out.push(a + (b - a) * t);
        }
    }
    out.dedup_by(|a, b| (*a - *b).norm() < 1e-12);
    out
}

fn finalize_part(state: &mut State, id: &str, node: &DagNode) {
    let name = dep_id(&node.deps, "name")
        .and_then(|n| state.strings.get(&n).cloned())
        .unwrap_or_else(|| format!("part_{id}"));
    let frame = dep_id(&node.deps, "frame")
        .and_then(|f| state.frames.get(&f).copied())
        .unwrap_or_else(Trsf::identity);
    let role = state.plan.roles.get(id).copied();
    if let Some(Role::Reuse(key)) = role {
        // Same shape as a part built earlier (this compile or a previous one):
        // place its part-local solid; its operations were never built.
        if let Some(local) = state.part_cache.get(&key) {
            let solid = local.transformed(&frame);
            state.used_parts.insert(key);
            if state.preexisting_parts.contains(&key) {
                state.stats.parts_cached += 1;
            } else {
                state.stats.parts_instanced += 1;
            }
            state.parts.insert(
                id.to_string(),
                PartResult {
                    name,
                    node_id: id.to_string(),
                    solid,
                    instance: Some(PartInstance {
                        key: format!("{key:032x}"),
                        placement: frame,
                    }),
                },
            );
            state.part_order.push(id.to_string());
            return;
        }
        state.error(format!(
            "Part#{id}: instance source missing from the part cache"
        ));
    }
    state.stats.parts_built += 1;
    let op_ids = dep_ids(&node.deps, "operations");
    // Fail loudly: an operation the kernel could not build is an error on the
    // compile result, never a silently missing feature.
    for oid in &op_ids {
        if !state.operations.contains_key(oid) {
            let ty = state
                .type_of
                .get(oid)
                .cloned()
                .unwrap_or_else(|| "operation".into());
            state.error(format!(
                "{ty}#{oid} in part {name}: not built by the IronStream kernel; the part is shown without it"
            ));
        }
    }
    // An `OpShape::Edit` op takes its input's place in the pending run (or
    // is a feature of its own); an `OpShape::Modify` op edits the body built
    // so far. The plain runs between modifiers are batched.
    let mut body = Solid::empty();
    let mut run: Vec<(String, OpResult)> = Vec::new();
    for oid in &op_ids {
        let Some(op) = state.operations.get(oid).cloned() else {
            continue;
        };
        match &op.shape {
            OpShape::Edit(input) => match run.iter().position(|(o, _)| o == input) {
                Some(k) => run[k] = (oid.clone(), op),
                None => run.push((oid.clone(), op)),
            },
            OpShape::Modify(m) => {
                let ops = std::mem::take(&mut run).into_iter().map(|x| x.1).collect();
                body = apply_run(body, ops, state.mesh_params);
                body = (m.0)(&body);
            }
            _ => run.push((oid.clone(), op)),
        }
        if std::env::var("ISDAG_DEBUG").is_ok() {
            eprintln!(
                "part {name}: after {oid} body vol={:.3} (pending {})",
                body.volume(),
                run.len()
            );
        }
    }
    let body = apply_run(
        body,
        run.into_iter().map(|x| x.1).collect(),
        state.mesh_params,
    );
    // No part-frame transform here: every sketch plane already chains through
    // `top_frame` up to the (assembly-positioned) part frame, so operation
    // solids are world-placed. Applying the part frame again put assembly
    // parts at twice their offset (LegoRow, gear_pair, Playground, PrusaI3).
    let solid = body.cleaned(1e-6);
    let inst = if let Some(Role::Build(key)) = role {
        state
            .part_cache
            .insert(key, solid.transformed(&instance::inverse(&frame)));
        state.used_parts.insert(key);
        Some(PartInstance {
            key: format!("{key:032x}"),
            placement: frame,
        })
    } else {
        None
    };
    state.parts.insert(
        id.to_string(),
        PartResult {
            name,
            node_id: id.to_string(),
            solid,
            instance: inst,
        },
    );
    state.part_order.push(id.to_string());
}

/// Whether two solids are the same geometry (equal bounds and volume).
fn same_solid(a: &Solid, b: &Solid) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (ba, bb) = (a.bbox(), b.bbox());
    let span = (0..3)
        .map(|k| ba.max[k] - ba.min[k])
        .fold(0.0, f64::max)
        .max(1e-9);
    (0..3).all(|k| {
        (ba.min[k] - bb.min[k]).abs() < 1e-9 * span && (ba.max[k] - bb.max[k]).abs() < 1e-9 * span
    }) && (a.volume() - b.volume()).abs() < 1e-9 * a.volume().abs().max(1e-12)
        && a.mesh().tris.len() == b.mesh().tris.len()
}

/// Combine a run of plain operations into `body`: each stretch of
/// consecutive same-direction operations becomes ONE boolean (as castiron
/// does): A op (B u C) equals the sequential form, the union of disjoint tools
/// is a cheap concatenation, and the body is cut or fused once instead of
/// being re-fragmented by every stud or hole.
fn apply_run(mut body: Solid, mut ops: Vec<OpResult>, mp: MeshParams) -> Solid {
    if ops.is_empty() {
        return body;
    }
    fold_coaxial_bores(&mut ops, mp);
    fold_threads(&mut ops, mp);
    let mut i = 0;
    while i < ops.len() {
        let is_cut = ops[i].cut;
        let mut j = i;
        let mut tools: Vec<Solid> = Vec::new();
        while j < ops.len() && ops[j].cut == is_cut {
            // a tool identical to one already in the run (a mirror of a
            // symmetric feature) adds nothing, and the mesh union of two
            // coincident solids is degenerate
            let s = &ops[j].solid;
            if !tools
                .iter()
                .chain(std::iter::once(&body))
                .any(|t| same_solid(t, s))
            {
                tools.push(s.clone());
            }
            j += 1;
        }
        if tools.is_empty() {
            i = j;
            continue;
        }
        let tool = if tools.len() == 1 {
            tools.pop().unwrap()
        } else {
            fuse_all(&tools)
        };
        if is_cut {
            body = cut(&body, &tool);
        } else {
            body = fuse(&body, &tool);
        }
        i = j;
    }
    body
}

// ===================================================================
// Top-level walk
// ===================================================================

/// Compile a whole DAG into the accumulated [`State`].
pub fn compile(input: &CompilerInputDag, state: &mut State) {
    let names = input.type_names();
    // owner part frame of every node reachable from a part's operations
    for id in input.topo_order() {
        let Some(node) = input.node(&id) else {
            continue;
        };
        let tn = input.type_name_of(node, &names);
        if tn != "Part" && tn != "PartRoot" {
            continue;
        }
        let Some(frame) = dep_id(&node.deps, "frame") else {
            continue;
        };
        let mut stack = dep_ids(&node.deps, "operations");
        let mut seen = std::collections::HashSet::new();
        while let Some(n) = stack.pop() {
            if !seen.insert(n.clone()) {
                continue;
            }
            let Some(nn) = input.node(&n) else { continue };
            let t = input.type_name_of(nn, &names);
            if t == "Part" || t == "PartRoot" {
                continue;
            }
            state
                .owner_frame
                .entry(n.clone())
                .or_insert_with(|| frame.clone());
            for v in nn.deps.as_object().into_iter().flat_map(|o| o.values()) {
                match v {
                    serde_json::Value::String(s) => stack.push(s.clone()),
                    serde_json::Value::Array(a) => {
                        stack.extend(a.iter().filter_map(|x| x.as_str().map(String::from)))
                    }
                    _ => {}
                }
            }
        }
    }
    state.preexisting_parts = state.part_cache.keys().copied().collect();
    state.plan = instance::plan(input, &names, &state.preexisting_parts);
    for id in input.topo_order() {
        let Some(node) = input.node(&id) else {
            continue;
        };
        if state.plan.skip.contains(&id) {
            state.stats.ops_skipped += 1;
            continue;
        }
        let type_name = input.type_name_of(node, &names);
        state.type_of.insert(id.clone(), type_name.clone());
        if let Some(key) = state.plan.op_keys.get(&id).copied() {
            if let Some(op) = state.op_cache.get(&key).cloned() {
                state.operations.insert(id.clone(), op);
                state.used_ops.insert(key);
                state.stats.ops_cached += 1;
                continue;
            }
            dispatch(state, &type_name, &id, node);
            state.stats.ops_built += 1;
            if let Some(op) = state.operations.get(&id).cloned() {
                state.op_cache.insert(key, op);
                state.used_ops.insert(key);
            }
            continue;
        }
        dispatch(state, &type_name, &id, node);
    }
}
