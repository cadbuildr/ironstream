//! Node handlers — the node-by-node DAG processor.
//!
//! This mirrors the dispatch structure of the replicad and truck kernel
//! adapters: walk the DAG in dependency order and, for each node, run a handler
//! keyed by the node's **type name** (resolved per-DAG via `serializableNodes`).
//! Handlers resolve their dependencies from [`State`] and write their result
//! back under the node id.

use crate::dag::{dep_id, dep_ids, each_dep, ids_in, CompilerInputDag, DagNode};
use crate::instance::{self, Role};
use crate::state::{
    Curve2, Helix, OpResult, OpShape, PartInstance, PartResult, Profile, SketchInfo, State, P2,
};
use ironstream::geom::Surface;
use ironstream::gp::Ax3;
use ironstream::brep_prim_api::make_revol_faces;
use ironstream::prelude::*;
use ironstream::smooth_patch::SmoothPatch;
use std::f64::consts::PI;

mod curves;
mod curves_extra;
mod edits;
mod geom_helpers;
mod loft_match;
mod loft_sheet;
mod misc;
pub mod sheet_metal;
mod sm_flat;
mod sm_loft;
mod solids_extra;
mod pairing;
mod strips;
mod svg;
mod text;
use geom_helpers::*;
use strips::SkinFaces;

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
        "Point" | "SketchOrigin" => {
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
            // a straight 2-point path still needs sections for twist
            let per = if pts.len() <= 2 { 32 } else { 16 };
            state
                .spline3ds
                .insert(id.to_string(), interpolate_spline3(&pts, per));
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
        "Wedge" => solids_extra::op_wedge(state, id, node),
        "Section" => solids_extra::op_section(state, id, node),
        "FilletRadiusPoint" => solids_extra::radius_point(state, id, node),
        "FullRound" => edits::op_full_round(state, id, node),
        "Rip" => misc::op_rip(state, id, node),
        "Enclose" => misc::op_enclose(state, id, node),
        "Emboss" | "Wrap" => misc::op_emboss(state, type_name, id, node),
        "VertexChamfer" => misc::op_vertex_chamfer(state, id, node),
        "PartingLineDraft" => misc::op_parting_draft(state, id, node),
        "ImportStep" => misc::op_import_step(state, id, node),
        "DeleteBodies" | "KeepBodies" => edits::op_select_bodies(state, type_name, id, node),
        t if edits::RULE_KINDS.contains(&t) => edits::rule_node(state, t, id, node),
        "Stitch" => {
            if !edits::op_stitch_sheets(state, id, node) {
                op_stitch(state, id, node)
            }
        }
        "Text" => text::op_text(state, id, node),
        "SVGShape" => svg::op_svg_shape(state, id, node),
        "TextOnPath" => text::op_text_on_path(state, id, node),
        "IntersectionCurve" => curves::op_intersection_curve(state, id, node),
        "IsoparametricCurve" => curves::op_iso_curve(state, id, node),
        "ProjectedEdges" => curves::op_projected_edges(state, id, node),
        "Bezier" => curves_extra::op_bezier(state, id, node),
        "BSpline" => curves_extra::op_bspline(state, id, node),
        "Offset2D" => curves_extra::op_offset2d(state, id, node),
        "Trace" => curves_extra::op_trace(state, id, node),
        "CompositeCurve" => curves_extra::op_composite_curve(state, id, node),
        "ProjectedCurve" => curves_extra::op_projected_curve(state, id, node),
        "Project" => curves_extra::op_project(state, id, node),
        "FillSurface" | "BoundarySurface" | "OffsetSurface" | "ExtendSurface" => {
            edits::op_surface_tool(state, type_name, id, node)
        }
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
                let (pts, spans) = interpolate_spline_adaptive(&pts, &state.mesh_params);
                state
                    .curves
                    .insert(id.to_string(), Curve2::Poly { pts, spans });
            }
        }
        t if sheet_metal::handles(t) => sheet_metal::process(state, t, id, node),
        // no-op construction nodes that produce no geometry
        "FixedTranslationConstraint" | "AssemblyInterface" | "InterfaceGridSpec" => {}

        "LinearPattern" | "PolarPattern" | "MoveBody" | "CurvePattern" => {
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
        "Material" | "Color" => {}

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
    // It would make a body with no thickness, or none at all
    // (cadbuildr/monorepo#1637).
    if !cond.starts_with("THROUGH_ALL") && (end - start).abs() < 1e-9 {
        state.error(format!(
            "Extrusion#{id}: zero length, it starts and ends at {start}"
        ));
        return;
    }
    let thin = state
        .resolve_num(&dep_id(&node.deps, "thin_wall"))
        .unwrap_or(0.0);
    if cond.starts_with("THROUGH_ALL") || thin > 0.0 {
        let mut loops: Vec<Vec<Pnt>> = Vec::new();
        let mut curves = Vec::new();
        for sid in &shape_ids {
            if let Some(ml) = multi_loops_world(state, sid, &plane) {
                curves.extend(ml.iter().map(|_| None));
                loops.extend(ml);
                continue;
            }
            match resolve_shape_loop(state, sid, &plane) {
                Some(l) if l.len() >= 3 => {
                    loops.push(l);
                    curves.push(shape_loop_curves(state, sid));
                }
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
            let vec = normal * (b - a);
            let mut solid = prism_regions(&lp, normal, vec);
            if let Some(p) = strips::extruded(&lp, &curves, vec) {
                solid.add_patch(p);
            }
            solid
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
        let f = move |body: &Solid| -> Result<Solid, String> {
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
            Ok(if cut {
                ironstream::prelude::cut(body, &tool)
            } else {
                fuse(body, &tool)
            })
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
    let mut curves = Vec::new();
    for sid in &shape_ids {
        if let Some(ml) = multi_loops_world(state, sid, &plane) {
            curves.extend(ml.iter().map(|_| None));
            loops.extend(
                ml.into_iter()
                    .map(|l| l.iter().map(|p| *p + offset).collect()),
            );
            continue;
        }
        match resolve_shape_loop(state, sid, &plane) {
            Some(loop_pts) if loop_pts.len() >= 3 => {
                loops.push(loop_pts.iter().map(|p| *p + offset).collect());
                curves.push(shape_loop_curves(state, sid));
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
        if let Some(p) = strips::extruded(&loops, &curves, vec) {
            solid.add_patch(p);
        }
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
/// A multi-loop shape (Text) in world space on `plane`.
fn multi_loops_world(state: &State, sid: &str, plane: &Trsf) -> Option<Vec<Vec<Pnt>>> {
    let ml = state.multi_loops.get(sid)?;
    Some(
        ml.iter()
            .map(|l| {
                l.iter()
                    .map(|p| plane.apply_point(Pnt::new(p.x, p.y, 0.0)))
                    .collect()
            })
            .collect(),
    )
}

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
    let (edge_face, on) = strips::revolved(&loop_pts, &profile_pts, shape_loop_curves(state, &shape_id), &axis);
    let angle = state
        .resolve_num(&dep_id(&node.deps, "angle"))
        .filter(|a| a.abs() > 1e-9 && a.abs() < 360.0 - 1e-9)
        .map(f64::to_radians);
    let angle_or_full = angle.unwrap_or(2.0 * PI);
    let mut solid = make_revol_faces(&wire, axis, angle_or_full, state.mesh_params, &edge_face);
    if edge_face.iter().any(Option::is_some) {
        solid.name_patch_surfaces(on);
    }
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

/// The torus or sphere an arc through three points revolves to.
fn revolved_arc(arc: [Pnt; 3], profile: &[Pnt], axis: &Ax1) -> Option<Surface> {
    let u = axis.direction.normalized();
    let o = axis.location;
    let radial = |p: Pnt| (p - o) - u * (p - o).dot(u);
    // the half-plane the profile is in: a drawn arc may cross the axis
    let out = profile
        .iter()
        .map(|p| radial(*p))
        .max_by(|a, b| a.norm().total_cmp(&b.norm()))?
        .normalized();
    let [a, b, c] = arc.map(|p| (radial(p).dot(out), (p - o).dot(u)));
    let (cr, cz, r) = circle3(a, b, c)?;
    let placement = Ax3::from_origin_normal(o + u * cz, u, u.any_perpendicular());
    Some(if cr.abs() <= 1e-6 * r {
        Surface::Sphere { placement, radius: r }
    } else {
        Surface::Torus { placement, major: cr, minor: r }
    })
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
            let d2 = vec_of(state, node, "direction2", Pnt::origin());
            let n2 = num_of(state, node, "count2").unwrap_or(1.0).max(1.0) as usize;
            let step2 = num_of(state, node, "spacing2").unwrap_or(0.0);
            let d2 = if d2.norm() > 0.0 { d2.normalized() } else { d2 };
            let n2 = if d2.norm() > 0.0 { n2 } else { 1 };
            (0..n2)
                .flat_map(|j| {
                    (0..n).map(move |i| {
                        Trsf::translation(d * (step * i as f64) + d2 * (step2 * j as f64))
                    })
                })
                .collect()
        }
        "CurvePattern" => {
            let n = num_of(state, node, "count").unwrap_or(1.0).max(1.0) as usize;
            let align = state.resolve_bool(&dep_id(&node.deps, "align_to_path"));
            let pid = dep_id(&node.deps, "path").unwrap_or_default();
            let Some(mut path) = state.spline3ds.get(&pid).cloned() else {
                state.error(format!("{ty}#{id}: path unresolved"));
                return;
            };
            if let Some(h) = state.helices.get(&pid) {
                // the exact helix (its stored samples are chords)
                let e1 = ax2_xdir(h.axis);
                let e2 = h.axis.cross(e1);
                let turns = if h.pitch != 0.0 {
                    h.height / h.pitch
                } else {
                    0.0
                };
                path = (0..=2048)
                    .map(|i| {
                        let f = i as f64 / 2048.0;
                        let a = h.sign * 2.0 * PI * turns * f;
                        h.center
                            + (e1 * a.cos() + e2 * a.sin()) * h.radius
                            + h.axis * (h.height * f)
                    })
                    .collect();
            }
            if path.len() < 2 {
                state.error(format!("{ty}#{id}: path has < 2 points"));
                return;
            }
            curve_placements(&path, n, align)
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

/// CurvePattern placements (port of the OCCT kernel's `pathPlacements`):
/// `count` points evenly spaced by arc length; each copy moves by
/// (point − start) and, aligned, turns with the path frame (T, N, T×N) about
/// the start, N following the curvature (or carried along when straight).
fn curve_placements(path: &[Pnt], count: usize, align: bool) -> Vec<Trsf> {
    const SAMPLES: usize = 1024;
    let pts = crate::features::resample_polyline(path, SAMPLES + 1);
    let mut s = vec![0.0];
    for k in 1..=SAMPLES {
        s.push(s[k - 1] + (pts[k] - pts[k - 1]).norm());
    }
    let length = s[SAMPLES];
    if length <= 1e-9 {
        return vec![Trsf::identity()];
    }
    let at = |k: isize| k.clamp(0, SAMPLES as isize) as usize;
    let unit = |v: Pnt| if v.norm() > 0.0 { v.normalized() } else { v };
    let perp = |a: Pnt, u: Pnt| a - u * a.dot(u);
    let t: Vec<Pnt> = (0..=SAMPLES as isize)
        .map(|k| unit(pts[at(k + 1)] - pts[at(k - 1)]))
        .collect();
    let kv: Vec<Pnt> = (0..=SAMPLES as isize)
        .map(|k| {
            let ds = s[at(k + 1)] - s[at(k - 1)];
            perp(
                (t[at(k + 1)] - t[at(k - 1)]) * (1.0 / if ds != 0.0 { ds } else { 1.0 }),
                t[k as usize],
            )
        })
        .collect();
    let any_perp = |t: Pnt| {
        let r = if t.x.abs() < 0.9 {
            Pnt::new(1.0, 0.0, 0.0)
        } else {
            Pnt::new(0.0, 1.0, 0.0)
        };
        unit(perp(r, t))
    };
    let curved: Vec<bool> = kv.iter().map(|k| k.norm() * length > 1e-4).collect();
    let mut nn: Vec<Pnt> = Vec::new();
    if curved.iter().all(|c| *c) {
        for (k, v) in kv.iter().enumerate() {
            let mut n = unit(*v);
            if k > 0 && n.dot(nn[k - 1]) < 0.0 {
                n = -n;
            }
            nn.push(n);
        }
    } else {
        let first = curved.iter().position(|c| *c);
        let n0 = first
            .map(|f| perp(unit(kv[f]), t[0]))
            .unwrap_or(Pnt::origin());
        nn.push(if n0.norm() > 1e-6 {
            unit(n0)
        } else {
            any_perp(t[0])
        });
        for k in 1..=SAMPLES {
            let n = perp(nn[k - 1], t[k]);
            nn.push(if n.norm() > 1e-9 {
                unit(n)
            } else {
                any_perp(t[k])
            });
        }
    }
    let closed = (pts[0] - pts[SAMPLES]).norm() <= 1e-6 * length.max(1.0);
    let step = if count <= 1 {
        0.0
    } else {
        length / if closed { count } else { count - 1 } as f64
    };
    let mut places: Vec<(Pnt, [Pnt; 3])> = Vec::new();
    let mut k = 0;
    for i in 0..count {
        let target = (step * i as f64).min(length);
        while k < SAMPLES - 1 && s[k + 1] < target {
            k += 1;
        }
        let f = ((target - s[k])
            / if s[k + 1] - s[k] != 0.0 {
                s[k + 1] - s[k]
            } else {
                1.0
            })
        .clamp(0.0, 1.0);
        let near = if f < 0.5 { k } else { k + 1 };
        let p = pts[k] + (pts[k + 1] - pts[k]) * f;
        let tt = t[near];
        let n = perp(nn[near], tt);
        let n = if n.norm() > 1e-9 {
            unit(n)
        } else {
            any_perp(tt)
        };
        places.push((p, [tt, n, tt.cross(n)]));
    }
    let (p0, a) = places[0];
    places
        .iter()
        .map(|(p, b)| {
            let mut m = [[0.0; 3]; 3];
            if align {
                let g = |v: Pnt, i: usize| [v.x, v.y, v.z][i];
                for r in 0..3 {
                    for c in 0..3 {
                        m[r][c] = (0..3).map(|q| g(b[q], r) * g(a[q], c)).sum();
                    }
                }
            } else {
                m = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
            }
            let rp0 = Pnt::new(
                m[0][0] * p0.x + m[0][1] * p0.y + m[0][2] * p0.z,
                m[1][0] * p0.x + m[1][1] * p0.y + m[1][2] * p0.z,
                m[2][0] * p0.x + m[2][1] * p0.y + m[2][2] * p0.z,
            );
            let tr = *p - rp0;
            Trsf {
                m,
                t: [tr.x, tr.y, tr.z],
            }
        })
        .collect()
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
    // `transformed` turns the triangles round for a reflection
    let mesh = op.solid.mesh().transformed(&refl);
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
fn upsample_loop(pts: &[Pnt], n: usize, mut faces: Option<&mut Vec<u32>>) -> Vec<Pnt> {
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
        if let Some(f) = faces.as_deref_mut() {
            f.insert(k + 1, f[k]);
        }
    }
    v
}

/// Skin a closed solid through section loops (loft / sweep). Sections keep
/// their own vertices (shorter ones are upsampled), each is oriented CCW about
/// its local loft direction keeping vertex 0 (so vertex j pairs with vertex j
/// along a curling spine such as a helix), and the result is flipped outward
/// by signed volume. Mirrors castiron's `loft_solid`.
fn loft_sections(sections: &[Vec<Pnt>]) -> Solid {
    loft_sections_smooth(sections, None, None, false)
}

/// [`loft_sections`]; with mesh params, smooth instead of ruled; with `faces`,
/// the solid keeps which face each strip of the skin belongs to. `paired`:
/// point j of one section is known to go with point j of the next.
fn loft_sections_smooth(
    sections: &[Vec<Pnt>],
    smooth: Option<&MeshParams>,
    faces: Option<SkinFaces>,
    paired: bool,
) -> Solid {
    let mut faces = faces.filter(|f| f.column.len() == sections[0].len());
    let secs: Vec<&Vec<Pnt>> = sections.iter().filter(|s| s.len() >= 3).collect();
    if secs.len() < 2 {
        return Solid::empty();
    }
    let n = secs.iter().map(|s| s.len()).max().unwrap_or(0);
    let secs: Vec<Vec<Pnt>> = secs
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if s.len() == n {
                (*s).clone()
            } else {
                let first = faces.as_mut().filter(|_| i == 0);
                upsample_loop(s, n, first.map(|f| &mut f.column))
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
                if let Some(f) = faces.as_mut().filter(|_| i == 0) {
                    f.column.reverse();
                }
                let mut r = vec![s[0]];
                r.extend(s[1..].iter().rev().cloned());
                r
            } else {
                s
            }
        })
        .collect();
    let mut secs = secs;
    if !paired {
        for i in 1..k {
            let best = pairing::first_match(&secs[i - 1], cents[i - 1], &secs[i], cents[i]);
            secs[i].rotate_left(best);
        }
    }
    let secs = match smooth {
        Some(mp) if k >= 3 => loft_sheet::smooth_sections(&secs, mp),
        _ => secs,
    };
    let k = secs.len();
    let mut m = TriMesh::new();
    if let Some(f) = faces.as_mut() {
        f.settle(&secs);
    }
    let mut strips = Vec::new();
    for (row, w) in secs.windows(2).enumerate() {
        let (s0, s1) = (&w[0], &w[1]);
        for i in 0..n {
            let j = (i + 1) % n;
            // CCW sections about the ascent, each patch split along its shorter
            // diagonal: the same way on both sides of a thin wall, which run in
            // opposite senses. Split by index, a twisted patch bulged through
            // the one behind it.
            let cell = if s0[j].distance(s1[i]) < s0[i].distance(s1[j]) * (1.0 - 1e-9) {
                [[s0[i], s0[j], s1[i]], [s0[j], s1[j], s1[i]]]
            } else {
                [[s0[i], s1[j], s1[i]], [s0[i], s0[j], s1[j]]]
            };
            for t in cell {
                m.push_triangle(t[0], t[1], t[2]);
                if let Some(f) = &faces {
                    strips.push((t, f.id(row, i)));
                }
            }
        }
    }
    // caps: first faces back along the loft, last faces forward
    let cap = |m: &mut TriMesh, loop_: &[Pnt], forward: bool| {
        let face = Face::new(make_polygon(loop_));
        let fwd_n = newell(loop_);
        let tris = face.triangulate();
        let turned: f64 = tris.iter().map(|t| (t[1] - t[0]).cross(t[2] - t[0]).dot(fwd_n)).sum();
        for t in tris {
            if (turned >= 0.0) == forward {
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
    let mut solid = Solid::from_mesh(m);
    if !strips.is_empty() {
        solid.add_patch(SmoothPatch::new(strips));
    }
    solid
}

/// MultiSectionSweep (OCCT pipe shell): each section stays where it is but
/// turns about its centre square to the spine; in between, the section shape
/// (in spine-frame coordinates) and its centre are interpolated, and placed on
/// the rotation-minimizing spine frame.
fn pipe_shell(sections: &[Vec<Pnt>], path: &[Pnt]) -> Solid {
    let k = sections.len();
    let n = sections.iter().map(|s| s.len()).max().unwrap_or(0);
    let frames = rmf(path);
    let mut cents = Vec::new();
    let mut idx = Vec::new();
    let mut local: Vec<Vec<(f64, f64)>> = Vec::new();
    for sec in sections {
        let sec = if sec.len() == n {
            sec.clone()
        } else {
            upsample_loop(sec, n, None)
        };
        let c = sec.iter().fold(Pnt::origin(), |a, p| a + *p) * (1.0 / sec.len() as f64);
        let n0 = newell(&sec).normalized();
        let ki = (0..path.len())
            .min_by(|&a, &b| (path[a] - c).norm().total_cmp(&(path[b] - c).norm()))
            .unwrap();
        let (tg, r) = frames[ki];
        let flip = if tg.dot(n0) < 0.0 { -1.0 } else { 1.0 };
        // turn the section square to the spine
        let ax = n0.cross(tg * flip);
        let (sn, cs) = (ax.norm(), n0.dot(tg * flip).clamp(-1.0, 1.0));
        let b = tg.cross(r);
        local.push(
            sec.iter()
                .map(|p| {
                    let v = if sn > 1e-12 {
                        rot_vec(*p - c, ax * (1.0 / sn), sn.atan2(cs))
                    } else {
                        *p - c
                    };
                    (v.dot(r), v.dot(b))
                })
                .collect(),
        );
        cents.push(c);
        idx.push(ki as f64);
    }
    // pair the sections' points as OCCT's compatible wires do (same turning
    // sense, origins matched): start each section at the cyclic shift that
    // best matches the one before, in spine-frame coordinates
    for i in 1..k {
        let cost = |cur: &[(f64, f64)], sh: usize| -> f64 {
            (0..n)
                .map(|j| {
                    let (a, b) = (cur[(j + sh) % n], local[i - 1][j]);
                    (a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)
                })
                .sum()
        };
        let mut best = (f64::INFINITY, 0usize, false);
        for rev in [false, true] {
            let cur: Vec<(f64, f64)> = if rev {
                local[i].iter().rev().copied().collect()
            } else {
                local[i].clone()
            };
            for sh in 0..n {
                let c = cost(&cur, sh);
                if c < best.0 - 1e-9 {
                    best = (c, sh, rev);
                }
            }
        }
        let (_, sh, rev) = best;
        let cur: Vec<(f64, f64)> = if rev {
            local[i].iter().rev().copied().collect()
        } else {
            local[i].clone()
        };
        local[i] = (0..n).map(|j| cur[(j + sh) % n]).collect();
    }
    let knots: Vec<f64> = (0..k).map(|i| i as f64 / (k - 1) as f64).collect();
    let weights = |s: f64| -> Vec<f64> {
        if k <= 4 {
            (0..k)
                .map(|a| {
                    (0..k)
                        .filter(|&b| b != a)
                        .map(|b| (s - knots[b]) / (knots[a] - knots[b]))
                        .product()
                })
                .collect()
        } else {
            let f = s * (k - 1) as f64;
            let i = (f.floor() as usize).min(k - 2);
            let u = f - i as f64;
            (0..k)
                .map(|a| {
                    if a == i {
                        1.0 - u
                    } else if a == i + 1 {
                        u
                    } else {
                        0.0
                    }
                })
                .collect()
        }
    };
    let samples = (k - 1) * 24;
    let rings: Vec<Vec<Pnt>> = (0..=samples)
        .map(|j| {
            let s = j as f64 / samples as f64;
            let w = weights(s);
            let c = cents
                .iter()
                .zip(&w)
                .fold(Pnt::origin(), |a, (p, x)| a + *p * *x);
            // spine frame: linear in the section's spine index
            let f = s * (k - 1) as f64;
            let i = (f.floor() as usize).min(k - 2);
            let u = f - i as f64;
            let ki = (idx[i] * (1.0 - u) + idx[i + 1] * u).round() as usize;
            let (tg, r) = frames[ki.min(frames.len() - 1)];
            let b = tg.cross(r);
            (0..n)
                .map(|q| {
                    let (x, y) = local
                        .iter()
                        .zip(&w)
                        .fold((0.0, 0.0), |a, (l, x)| (a.0 + l[q].0 * x, a.1 + l[q].1 * x));
                    c + r * x + b * y
                })
                .collect()
        })
        .collect();
    crate::features::skin(&rings, false)
}

/// Loft with guide rails (port of the OCCT kernel's `railLoft`): sections
/// as polar radii r(θ) about their plane origins, six intermediate sections
/// per gap bent onto every rail with a cos² bump, then a smooth loft.
fn guided_loft(
    sections: &[Vec<Pnt>],
    planes: &[Trsf],
    rails: &[Vec<Pnt>],
    mp: &MeshParams,
) -> Option<Solid> {
    const NT: usize = 96;
    const PER_GAP: usize = 6;
    let n = sections.len();
    if n < 2 || planes.len() < n {
        return None;
    }
    let frame = |t: &Trsf| {
        (
            t.apply_point(Pnt::origin()),
            t.apply_vector(Pnt::new(1.0, 0.0, 0.0)).normalized(),
            t.apply_vector(Pnt::new(0.0, 1.0, 0.0)).normalized(),
            t.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized(),
        )
    };
    let frames: Vec<_> = planes[..n].iter().map(frame).collect();
    let o0 = frames[0].0;
    let z0 = frames[0].3;
    let axis = if (frames[n - 1].0 - o0).dot(z0) >= 0.0 {
        z0
    } else {
        -z0
    };
    let heights: Vec<f64> = frames.iter().map(|f| (f.0 - o0).dot(axis)).collect();
    let two_pi = 2.0 * PI;
    let polar = |sec: &[Pnt], f: &(Pnt, Pnt, Pnt, Pnt)| -> Option<Vec<f64>> {
        let p2: Vec<(f64, f64)> = sec
            .iter()
            .map(|p| ((*p - f.0).dot(f.1), (*p - f.0).dot(f.2)))
            .collect();
        (0..NT)
            .map(|k| {
                let th = k as f64 / NT as f64 * two_pi;
                let (dx, dy) = (th.cos(), th.sin());
                let mut best: Option<f64> = None;
                for i in 0..p2.len() {
                    let (a, b) = (p2[i], p2[(i + 1) % p2.len()]);
                    let (ex, ey) = (b.0 - a.0, b.1 - a.1);
                    let den = dx * ey - dy * ex;
                    if den.abs() < 1e-12 {
                        continue;
                    }
                    let s = (a.0 * ey - a.1 * ex) / den;
                    let u = (a.0 * dy - a.1 * dx) / den;
                    if (-1e-9..=1.0 + 1e-9).contains(&u) && s > 1e-9 {
                        best = Some(best.map_or(s, |x: f64| x.max(s)));
                    }
                }
                best
            })
            .collect()
    };
    let radii: Vec<Vec<f64>> = sections
        .iter()
        .zip(&frames)
        .map(|(s, f)| polar(s, f))
        .collect::<Option<_>>()?;
    let rail_at = |pts: &[Pnt], h: f64| -> Option<Pnt> {
        for w in pts.windows(2) {
            let (ha, hb) = ((w[0] - o0).dot(axis), (w[1] - o0).dot(axis));
            if (h - ha) * (h - hb) <= 0.0 && ha != hb {
                return Some(w[0] + (w[1] - w[0]) * ((h - ha) / (hb - ha)));
            }
        }
        None
    };
    let radius_at = |r: &[f64], th: f64| {
        let x = th.rem_euclid(two_pi) / two_pi * NT as f64;
        let i = x.floor() as usize % NT;
        let u = x - x.floor();
        r[i] * (1.0 - u) + r[(i + 1) % NT] * u
    };
    let bump = |d: f64| (d / 2.0).cos().powi(2);
    let ring = |r: &[f64], o: Pnt, x: Pnt, y: Pnt| -> Vec<Pnt> {
        (0..NT)
            .map(|k| {
                let th = k as f64 / NT as f64 * two_pi;
                o + x * (r[k] * th.cos()) + y * (r[k] * th.sin())
            })
            .collect()
    };
    let mut all: Vec<Vec<Pnt>> = Vec::new();
    for i in 0..n {
        all.push(ring(&radii[i], frames[i].0, frames[i].1, frames[i].2));
        if i == n - 1 {
            break;
        }
        for k in 1..=PER_GAP {
            let u = k as f64 / (PER_GAP + 1) as f64;
            let h = heights[i] * (1.0 - u) + heights[i + 1] * u;
            let o = frames[i].0 * (1.0 - u) + frames[i + 1].0 * u;
            let (x, y) = (frames[i].1, frames[i].2);
            let base: Vec<f64> = (0..NT)
                .map(|j| radii[i][j] * (1.0 - u) + radii[i + 1][j] * u)
                .collect();
            let targets: Vec<(f64, f64)> = rails
                .iter()
                .filter_map(|r| rail_at(r, h))
                .map(|p| {
                    let d = p - o;
                    let (a, b) = (d.dot(x), d.dot(y));
                    (b.atan2(a), a.hypot(b))
                })
                .collect();
            let g = targets.len();
            // solve A c = deltas, A[i][j] = bump(θi − θj)
            let mut m: Vec<Vec<f64>> = targets
                .iter()
                .map(|ti| {
                    let mut row: Vec<f64> = targets.iter().map(|tj| bump(ti.0 - tj.0)).collect();
                    row.push(ti.1 - radius_at(&base, ti.0));
                    row
                })
                .collect();
            for c in 0..g {
                let p = (c..g)
                    .max_by(|&a, &b| m[a][c].abs().total_cmp(&m[b][c].abs()))
                    .unwrap();
                m.swap(c, p);
                if m[c][c].abs() < 1e-9 {
                    return None;
                }
                for r in 0..g {
                    if r != c {
                        let f = m[r][c] / m[c][c];
                        for col in c..=g {
                            m[r][col] -= f * m[c][col];
                        }
                    }
                }
            }
            let coef: Vec<f64> = (0..g).map(|r| m[r][g] / m[r][r]).collect();
            let bent: Vec<f64> = (0..NT)
                .map(|j| {
                    let th = j as f64 / NT as f64 * two_pi;
                    base[j]
                        + (0..g)
                            .map(|q| coef[q] * bump(th - targets[q].0))
                            .sum::<f64>()
                })
                .collect();
            all.push(ring(&bent, o, x, y));
        }
    }
    Some(loft_sections_smooth(&all, Some(mp), None, false))
}

fn edits_part_trsf(state: &State, id: &str) -> Trsf {
    edits::part_trsf(state, id)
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
    let is_surface = state.type_of.get(id).is_some_and(|t| t == "SurfaceLoft");
    let open = shape_ids
        .iter()
        .any(|s| state.type_of.get(s).is_some_and(|t| t == "CustomOpenShape"));
    let ruled = state.resolve_bool(&dep_id(&node.deps, "ruled"));
    if is_surface && open {
        let mut sections = Vec::new();
        for (i, sid) in shape_ids.iter().enumerate() {
            let plane = sketch_ids
                .get(i)
                .map(|s| resolve_section_plane(state, s))
                .unwrap_or_else(Trsf::identity);
            if let Some(c) = resolve_open_edges(state, sid, &plane) {
                sections.push(c);
            }
        }
        if sections.len() < 2 {
            state.error(format!("SurfaceLoft#{id}: fewer than 2 resolved sections"));
            return;
        }
        let (sheet, faces) = loft_sheet::loft_sheet(&sections, ruled, &state.mesh_params);
        let mut solid = Solid::from_mesh(sheet.clone());
        solid.add_patch(faces);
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
    let mut sections: Vec<Vec<Pnt>> = Vec::new();
    let mut drawn: Vec<(String, Trsf)> = Vec::new();
    for (i, sid) in shape_ids.iter().enumerate() {
        let plane = if i < sketch_ids.len() {
            resolve_section_plane(state, &sketch_ids[i])
        } else {
            Trsf::identity()
        };
        if let Some(pts) = resolve_shape_loop(state, sid, &plane) {
            if pts.len() >= 3 {
                sections.push(pts);
                drawn.push((sid.clone(), plane));
            }
        }
    }
    if sections.len() < 2 {
        state.error(format!("Loft#{id}: fewer than 2 resolved sections"));
        return;
    }
    let mut curves = shape_loop_curves(state, &drawn[0].0);
    if let Some((matched, c)) = loft_match::matched_loops(state, &drawn) {
        sections = matched;
        curves = Some(c);
    }
    if let Some(path) = dep_id(&node.deps, "path").and_then(|p| state.spline3ds.get(&p).cloned()) {
        let t = edits_part_trsf(state, id);
        let path: Vec<Pnt> = path.iter().map(|p| t.apply_point(*p)).collect();
        if path.len() >= 2 {
            let solid = pipe_shell(&sections, &path);
            state.operations.insert(
                id.to_string(),
                OpResult {
                    solid,
                    cut: is_cut,
                    shape: OpShape::Other,
                },
            );
            return;
        }
    }
    let guides: Vec<Vec<Pnt>> = {
        let t = edits_part_trsf(state, id);
        dep_ids(&node.deps, "guides")
            .iter()
            .filter_map(|g| state.spline3ds.get(g))
            .map(|g| g.iter().map(|p| t.apply_point(*p)).collect())
            .collect()
    };
    if !guides.is_empty() && !is_surface {
        let planes: Vec<Trsf> = sketch_ids
            .iter()
            .map(|s| resolve_section_plane(state, s))
            .collect();
        let Some(solid) = guided_loft(&sections, &planes, &guides, &state.mesh_params) else {
            state.error(format!(
                "Loft#{id}: guides must run section to section on parallel planes"
            ));
            return;
        };
        state.operations.insert(
            id.to_string(),
            OpResult {
                solid,
                cut: is_cut,
                shape: OpShape::Other,
            },
        );
        return;
    }
    let faces = curves
        .and_then(|c| SkinFaces::new(&sections[0], &c))
        .map(|f| if ruled { f.ruled() } else { f });
    let solid = loft_sections_smooth(&sections, (!ruled).then_some(&state.mesh_params), faces, false);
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

/// Whether a profile swept along a helix overlaps its own next turn. Unrolled
/// along the helix, every section is the same outline and the next turn is
/// that outline one pitch higher.
fn turns_overlap(profile: &[Pnt], h: &Helix) -> bool {
    let pitch = h.pitch.abs();
    if pitch < 1e-9 || h.height.abs() <= pitch {
        return false;
    }
    let e1 = (profile[0] - h.center) - h.axis * (profile[0] - h.center).dot(h.axis);
    if e1.norm() < 1e-9 {
        return false;
    }
    let e1 = e1.normalized();
    let e2 = h.axis.cross(e1);
    let flat: Vec<[f64; 2]> = profile
        .iter()
        .map(|p| {
            let d = *p - h.center;
            let (x, y) = (d.dot(e1), d.dot(e2));
            let turn = h.sign * y.atan2(x) / (2.0 * PI);
            [x.hypot(y), d.dot(h.axis) - h.pitch * turn]
        })
        .collect();
    let n = flat.len();
    let c = flat.iter().fold([0.0; 2], |c, p| {
        [c[0] + p[0] / n as f64, c[1] + p[1] / n as f64]
    });
    let inside = |q: [f64; 2]| {
        (0..n).fold(false, |hit, i| {
            let (a, b) = (flat[i], flat[(i + 1) % n]);
            let crosses = (a[1] > q[1]) != (b[1] > q[1])
                && q[0] < a[0] + (b[0] - a[0]) * (q[1] - a[1]) / (b[1] - a[1]);
            hit != crosses
        })
    };
    // Turns that only touch, or overlap by a hair, are fine: threads do that.
    let shrink = |p: [f64; 2]| [c[0] + (p[0] - c[0]) * 0.98, c[1] + (p[1] - c[1]) * 0.98];
    (0..n).any(|i| {
        let (a, b) = (flat[i], flat[(i + 1) % n]);
        [a, [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0]]
            .into_iter()
            .map(shrink)
            .any(|q| inside([q[0], q[1] + pitch]) || inside([q[0], q[1] - pitch]))
    })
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
    let reach = local.iter().map(|p| p.x.hypot(p.y)).fold(0.0, f64::max);
    let step = 2.0 * PI / state.mesh_params.segs_for(reach) as f64;
    let path = strips::finer(path, twist, step);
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

    // The coil is still built, so the user sees what is wrong, but later cuts
    // may leave it open (cadbuildr/monorepo#1618).
    if let Some(h) = helix.filter(|h| twist == 0.0 && turns_overlap(&base, h)) {
        state.error(format!(
            "Sweep#{id}: the coil runs into itself, its profile overlaps the next turn at pitch {}",
            h.pitch
        ));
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
    // a closed path (an intersection loop, ...) skins round without caps
    let closed = helix.is_none()
        && path.len() > 3
        && (path[0] - path[path.len() - 1]).norm()
            < 1e-6 * (path[1] - path[0]).norm().max(1e-9) * 1e3;
    let faces = shape_loop_curves(state, &profile_id)
        .and_then(|c| SkinFaces::new(&sections[0], &c))
        .map(|f| f.with_rows(strips::smooth_rows(&path)));
    let solid = if closed {
        let rings = &sections[..sections.len() - 1];
        let mut solid = crate::features::skin(rings, true);
        if let Some(f) = faces {
            solid.add_patch(f.closed_skin(rings));
        }
        solid
    } else {
        loft_sections_smooth(&sections, None, faces, true)
    };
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
    // what is left of the body's faces is where it was
    for p in ops[0].solid.patches() {
        solid.add_patch(p.clone());
    }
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
                // The thread's own bore spans the ridge along the axis and
                // its wall cuts through the ridge. Another coaxial bore (a
                // nut's insert counterbore, a stepped bore) is skipped, not
                // folded into: the ridge would be dropped.
                let len = vec.norm();
                if !ridge_crosses_bore(&sw, &f, radius, len) {
                    continue;
                }
                // A through-bore's caps lie in the body's end faces; coplanar
                // faces are where the mesh boolean leaves gaps. Where nothing
                // is beyond an end, run the tool a little past it.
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

/// Does a helical ridge sit across the wall of a bore of `radius` running
/// from 0 to `len` along `f`? Every sampled ridge point lies within the
/// bore's length (a pitch of slack at each end), and the ridge reaches both
/// inside and outside the bore radius.
fn ridge_crosses_bore(
    sw: &crate::thread::HelicalSweep,
    f: &crate::thread::AxisFrame,
    radius: f64,
    len: f64,
) -> bool {
    let turns = sw.height / sw.pitch;
    let (mut zlo, mut zhi) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut rlo, mut rhi) = (f64::INFINITY, f64::NEG_INFINITY);
    for i in 0..=8 {
        let t = i as f64 / 8.0;
        let ang = sw.sign * 2.0 * PI * turns * t;
        for p in &sw.section {
            let q = sw.center + rot_vec(*p - sw.center, sw.axis, ang) + sw.axis * (sw.height * t);
            let d = q - f.o;
            let z = d.dot(f.u);
            let r = (d - f.u * z).norm();
            zlo = zlo.min(z);
            zhi = zhi.max(z);
            rlo = rlo.min(r);
            rhi = rhi.max(r);
        }
    }
    let slack = sw.pitch;
    zlo >= -slack && zhi <= len + slack && rlo < radius && rhi > radius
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
            if let Some(p) = state.flat_cache.get(&key).cloned() {
                state.flat_patterns.insert(id.to_string(), p);
            }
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
                match (m.0)(&body) {
                    Ok(edited) => body = edited,
                    Err(why) => {
                        let ty = state.type_of.get(oid).cloned().unwrap_or_default();
                        state.error(format!(
                            "{ty}#{oid} in part {name}: {why}; the part is shown without it"
                        ));
                    }
                }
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
    let mut solid = body.cleaned(1e-6);
    // a part of open surfaces is a sheet
    let open_sheet = |o: &String| {
        state.operations.get(o).is_some_and(|op| {
            op.solid.is_sheet() || (matches!(op.shape, OpShape::Sheet(_)) && op.solid.open_edges() > 0)
        })
    };
    if op_ids.iter().any(open_sheet) {
        solid.mark_sheet();
    }
    // replicad exports a DXF for a part whose body is the flat solid itself:
    // its one built operation is a `SheetMetalToSolid` of an `Unfold`.
    let built: Vec<&String> = op_ids
        .iter()
        .filter(|o| state.operations.contains_key(*o))
        .collect();
    let pattern = match built.as_slice() {
        [only] => match &state.operations[*only].shape {
            OpShape::Flat(p) => Some(p.clone()),
            _ => None,
        },
        _ => None,
    };
    if let Some(p) = &pattern {
        state.flat_patterns.insert(id.to_string(), p.clone());
    }
    let inst = if let Some(Role::Build(key)) = role {
        state
            .part_cache
            .insert(key, solid.transformed(&instance::inverse(&frame)));
        if let Some(p) = pattern {
            state.flat_cache.insert(key, p);
        }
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

/// Whether two solids are the same geometry: equal bounds and volume, and
/// equal corners. Bounds and volume alone also match a slot at +60 degrees and
/// its mirror image at -60.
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
        && [Pnt::new(0.3713, 0.5291, 0.7629), Pnt::new(-0.6173, 0.7411, 0.2639)]
            .iter()
            .all(|d| {
                // corner heights along a direction no design is symmetric about
                let heights = |s: &Solid| {
                    let m = s.mesh();
                    let mut h: Vec<f64> = m.tris.iter().flatten().map(|i| m.verts[*i].dot(*d)).collect();
                    h.sort_by(f64::total_cmp);
                    h.dedup_by(|a, b| (*a - *b).abs() < 1e-8 * span);
                    h
                };
                let (ha, hb) = (heights(a), heights(b));
                ha.len() == hb.len() && ha.iter().zip(&hb).all(|(x, y)| (x - y).abs() < 1e-8 * span)
            })
}

#[cfg(test)]
mod same_solid_tests {
    use super::*;

    #[test]
    fn a_mirrored_slot_is_another_slot() {
        let turned = |deg: f64| {
            let slot = make_box(Pnt::new(-12.0, -0.7, 0.0), 24.0, 1.4, 30.0);
            let z = Ax1::new(Pnt::origin(), Pnt::new(0.0, 0.0, 1.0));
            slot.transformed(&Trsf::rotation(z, deg.to_radians()))
        };
        assert!(same_solid(&turned(60.0), &turned(60.0)));
        assert!(same_solid(&turned(60.0), &turned(240.0)));
        assert!(!same_solid(&turned(60.0), &turned(-60.0)));
    }
}

/// Combine a run of plain operations into `body`: each stretch of
/// consecutive same-direction operations becomes ONE boolean (as castiron
/// does): A op (B u C) equals the sequential form, the union of disjoint tools
/// is a cheap concatenation, and the body is cut or fused once instead of
/// being re-fragmented by every stud or hole.
pub(crate) fn apply_run(mut body: Solid, mut ops: Vec<OpResult>, mp: MeshParams) -> Solid {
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
        // one pass per run: the tools are not fused into one solid first
        // (see `cut_all` / `fuse_all`: scattered tools stay one CSG pass)
        body = if is_cut {
            cut_all(&body, &tools)
        } else {
            tools.insert(0, body);
            fuse_all(&tools)
        };
        i = j;
    }
    body
}

// ===================================================================
// Top-level walk
// ===================================================================

/// Compile a whole DAG into the accumulated [`State`].
pub fn compile(input: &CompilerInputDag, state: &mut State) {
    compile_with(input, state, &mut |_| {})
}

/// [`compile`], calling `on_part` each time the walk finishes a part.
pub fn compile_with(
    input: &CompilerInputDag,
    state: &mut State,
    on_part: &mut dyn FnMut(crate::Progress),
) {
    let names = input.type_names();
    let order = input.topo_order();
    // owner part frame of every node reachable from a part's operations
    for id in &order {
        let Some(node) = input.node(id) else {
            continue;
        };
        let tn = input.type_name(node, &names);
        if tn != "Part" && tn != "PartRoot" {
            continue;
        }
        let Some(frame) = dep_id(&node.deps, "frame") else {
            continue;
        };
        let operations = node.deps.get("operations");
        let mut stack: Vec<&str> = operations.into_iter().flat_map(ids_in).collect();
        let mut seen = std::collections::HashSet::new();
        while let Some(n) = stack.pop() {
            if !seen.insert(n) {
                continue;
            }
            let Some(nn) = input.node(n) else { continue };
            let t = input.type_name(nn, &names);
            if t == "Part" || t == "PartRoot" {
                continue;
            }
            if !state.owner_frame.contains_key(n) {
                state.owner_frame.insert(n.to_string(), frame.clone());
            }
            stack.extend(each_dep(&nn.deps));
        }
    }
    state.preexisting_parts = state.part_cache.keys().copied().collect();
    // Part shapes the compile does not hold may still be known outside it
    // (`State::part_source`): fetched here, they are placed like held ones.
    let mut source = state.part_source.take();
    let mut fetched: std::collections::HashMap<instance::Key, Solid> = Default::default();
    let held = &state.preexisting_parts;
    let plan = instance::plan(input, &order, &names, &mut |key| {
        if held.contains(&key) || fetched.contains_key(&key) {
            return true;
        }
        match source.as_mut().and_then(|fetch| fetch(key)) {
            Some(solid) => {
                fetched.insert(key, solid);
                true
            }
            None => false,
        }
    });
    state.plan = plan;
    state.part_source = source;
    for (key, solid) in fetched {
        state.preexisting_parts.insert(key);
        state.part_cache.insert(key, solid);
    }
    for id in order {
        let Some(node) = input.node(id) else {
            continue;
        };
        if state.plan.skip.contains(id) {
            state.stats.ops_skipped += 1;
            continue;
        }
        let type_name = input.type_name_of(node, &names);
        state.type_of.insert(id.to_string(), type_name.clone());
        if let Some(key) = state.plan.op_keys.get(id).copied() {
            if let Some(op) = state.op_cache.get(&key).cloned() {
                state.operations.insert(id.to_string(), op);
                state.used_ops.insert(key);
                state.stats.ops_cached += 1;
                continue;
            }
            dispatch(state, &type_name, id, node);
            state.stats.ops_built += 1;
            if let Some(op) = state.operations.get(id).cloned() {
                state.op_cache.insert(key, op);
                state.used_ops.insert(key);
            }
            continue;
        }
        let done = state.part_order.len();
        dispatch(state, &type_name, id, node);
        if state.part_order.len() > done {
            on_part(crate::Progress { state });
        }
    }
}

/// A closed sketch shape's loop in sketch-local coordinates (for previews).
pub fn shape_loop_local(state: &State, shape_id: &str) -> Option<Vec<P2>> {
    resolve_shape_loop(state, shape_id, &Trsf::identity())
        .map(|l| l.iter().map(|p| P2 { x: p.x, y: p.y }).collect())
}
