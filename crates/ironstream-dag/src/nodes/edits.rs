//! Finder rules and the operations that edit an existing body: Fillet,
//! Chamfer, Shell, OffsetFace, MoveFace, DeleteFace, Draft, Split,
//! DeleteBodies / KeepBodies. Geometry lives in [`crate::features`].

use crate::dag::{dep_id, dep_ids, DagNode};
use crate::features::{self, BlendMode, MFace, Modifier, Rule};
use crate::state::{OpResult, OpShape, State};
use ironstream::prelude::*;
use std::sync::Arc;

/// Finder rule node types (no geometry of their own).
pub const RULE_KINDS: &[&str] = &[
    "EdgeFinder",
    "FaceFinder",
    "InPlaneFinderRule",
    "AtAngleFinderRule",
    "AtDistanceFinderRule",
    "ContainsPointFinderRule",
    "InBoxFinderRule",
    "InDirectionFinderRule",
    "AndFinderRule",
    "EitherFinderRule",
    "IsCircleRule",
    "OfTypeRule",
    "LengthRangeRule",
    "RadiusRangeRule",
    "ParallelToAxisRule",
    "OnFaceRule",
    "SortByRule",
];

pub(super) fn num(state: &State, node: &DagNode, key: &str) -> Option<f64> {
    state.resolve_num(&dep_id(&node.deps, key))
}

pub(super) fn string(state: &State, node: &DagNode, key: &str) -> Option<String> {
    dep_id(&node.deps, key).and_then(|s| state.strings.get(&s).cloned())
}

pub(super) fn point(state: &State, node: &DagNode, key: &str) -> Option<Pnt> {
    dep_id(&node.deps, key).and_then(|p| state.points3d.get(&p).copied())
}

/// Compile a rule node into `state.rules`.
pub fn rule_node(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    let p = |k: &str| point(state, node, k).unwrap_or(Pnt::new(0.0, 0.0, 0.0));
    let sub = |k: &str| -> Vec<Rule> {
        dep_ids(&node.deps, k)
            .iter()
            .filter_map(|r| state.rules.get(r).cloned())
            .collect()
    };
    let rule = match ty {
        "EdgeFinder" | "FaceFinder" => dep_id(&node.deps, "rule")
            .and_then(|r| state.rules.get(&r).cloned())
            .unwrap_or(Rule::All),
        "InPlaneFinderRule" => {
            let t = dep_id(&node.deps, "plane")
                .and_then(|pl| state.planes.get(&pl).copied())
                .unwrap_or_else(Trsf::identity);
            let n = t.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized();
            let o = t.apply_point(Pnt::new(0.0, 0.0, 0.0));
            let dist = num(state, node, "distance").unwrap_or(0.0);
            Rule::InPlane {
                origin: o + n * dist,
                normal: n,
            }
        }
        "AtAngleFinderRule" => Rule::AtAngle {
            direction: p("direction"),
            angle_deg: num(state, node, "angle").unwrap_or(0.0),
        },
        "AtDistanceFinderRule" => Rule::AtDistance {
            distance: num(state, node, "distance").unwrap_or(0.0),
            point: p("point"),
        },
        "ContainsPointFinderRule" => Rule::ContainsPoint(p("point")),
        "InBoxFinderRule" => {
            let (a, b) = (p("corner1"), p("corner2"));
            Rule::InBox {
                lo: Pnt::new(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z)),
                hi: Pnt::new(a.x.max(b.x), a.y.max(b.y), a.z.max(b.z)),
            }
        }
        "InDirectionFinderRule" => Rule::InDirection(p("direction")),
        "AndFinderRule" => Rule::And(sub("rules")),
        "EitherFinderRule" => Rule::Either(sub("rules")),
        "IsCircleRule" => Rule::IsCircle,
        "OfTypeRule" => Rule::OfType(string(state, node, "type_name").unwrap_or_default()),
        "LengthRangeRule" => Rule::LengthRange(
            num(state, node, "min").unwrap_or(0.0),
            num(state, node, "max").unwrap_or(f64::INFINITY),
        ),
        "RadiusRangeRule" => Rule::RadiusRange(
            num(state, node, "min").unwrap_or(0.0),
            num(state, node, "max").unwrap_or(f64::INFINITY),
        ),
        "ParallelToAxisRule" => {
            let axis = string(state, node, "axis")
                .unwrap_or_default()
                .to_ascii_uppercase();
            Rule::InDirection(match axis.as_str() {
                "X" => Pnt::new(1.0, 0.0, 0.0),
                "Y" => Pnt::new(0.0, 1.0, 0.0),
                _ => Pnt::new(0.0, 0.0, 1.0),
            })
        }
        "SortByRule" => Rule::SortBy {
            rule: Box::new(
                dep_id(&node.deps, "rule")
                    .and_then(|r| state.rules.get(&r).cloned())
                    .unwrap_or(Rule::All),
            ),
            by: string(state, node, "by").unwrap_or_default(),
            take: string(state, node, "take").unwrap_or_else(|| "FIRST".into()),
            n: num(state, node, "n").unwrap_or(1.0) as usize,
        },
        // the OCCT kernel does not resolve OnFace either
        _ => Rule::All,
    };
    state.rules.insert(id.to_string(), rule);
}

/// The part frame owning node `id` (identity outside a part).
pub fn part_trsf(state: &State, id: &str) -> Trsf {
    state
        .owner_frame
        .get(id)
        .and_then(|f| state.frames.get(f).copied())
        .unwrap_or_else(Trsf::identity)
}

/// The world-placed rule a consumer's `key` dep names (`All` when absent).
pub(super) fn rule_for(state: &State, id: &str, node: &DagNode, key: &str) -> Rule {
    dep_id(&node.deps, key)
        .and_then(|r| state.rules.get(&r))
        .map(|r| r.placed(&part_trsf(state, id)))
        .unwrap_or(Rule::All)
}

pub(super) fn input_id(node: &DagNode) -> Option<String> {
    ["solid", "body", "shape", "operation"]
        .iter()
        .find_map(|k| dep_id(&node.deps, k))
}

pub(super) fn input_op(state: &State, node: &DagNode) -> Option<OpResult> {
    input_id(node).and_then(|s| state.operations.get(&s).cloned())
}

/// Record an edit: applied now to the `solid` input when there is one (its
/// result replaces the running body, or stays a cut tool), else deferred as a
/// modifier of the part's running body.
pub(super) fn emit<F>(state: &mut State, id: &str, node: &DagNode, f: F)
where
    F: Fn(&Solid) -> Solid + Send + Sync + 'static,
{
    try_emit(state, id, node, move |s| Ok(f(s)));
}

/// `emit` for an edit that can fail: the body stays as it was and the reason
/// is an error of the build.
fn try_emit<F>(state: &mut State, id: &str, node: &DagNode, f: F)
where
    F: Fn(&Solid) -> Result<Solid, String> + Send + Sync + 'static,
{
    let has_input = ["solid", "body", "shape", "operation"]
        .iter()
        .any(|k| dep_id(&node.deps, k).is_some());
    let op = if has_input {
        match input_op(state, node) {
            Some(base) => {
                let solid = match f(&base.solid) {
                    Ok(solid) => solid,
                    Err(why) => {
                        let ty = state.type_of.get(id).cloned().unwrap_or_default();
                        state.error(format!("{ty}#{id}: {why}"));
                        return;
                    }
                };
                OpResult {
                    solid,
                    cut: base.cut,
                    shape: OpShape::Edit(input_id(node).unwrap_or_default()),
                }
            }
            None => {
                let ty = state.type_of.get(id).cloned().unwrap_or_default();
                state.error(format!("{ty}#{id}: input body not built"));
                return;
            }
        }
    } else {
        OpResult {
            solid: Solid::empty(),
            cut: false,
            shape: OpShape::Modify(Modifier(Arc::new(f))),
        }
    };
    state.operations.insert(id.to_string(), op);
}

pub fn op_blend(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    let mode = if ty == "Chamfer" {
        BlendMode::Chamfer
    } else {
        BlendMode::Fillet
    };
    let size = num(state, node, "radius")
        .or_else(|| num(state, node, "distance"))
        .unwrap_or(1.0);
    let size_end = num(state, node, "radius_end");
    let size2 = if mode == BlendMode::Chamfer {
        num(state, node, "distance2")
            .or_else(|| num(state, node, "angle_deg").map(|a| size * a.to_radians().tan()))
    } else {
        None
    };
    let rule = rule_for(state, id, node, "edge_finder");
    if mode == BlendMode::Fillet {
        match super::solids_extra::radius_law(state, node, size, size_end) {
            Some(Ok(law)) => {
                try_emit(state, id, node, move |s| {
                    let edges = features::select_edges(&features::find_edges(s), &rule);
                    if edges.iter().any(|e| e.concave()) {
                        return Err(features::VARYING_INSIDE.into());
                    }
                    left(s, super::solids_extra::blend_law(s, &edges, &law))
                });
                return;
            }
            Some(Err(e)) => {
                state.error(format!("Fillet#{id}: {e}"));
                return;
            }
            None => {}
        }
    }
    // Refuse a blend that cannot fit, on an input body (#1800) or on the part's
    // running body (#3347): OCCT raises for these.
    try_emit(state, id, node, move |s| {
        let edges = features::select_edges(&features::find_edges(s), &rule);
        match features::blend_misfit(s, &edges, size, size_end, mode, size2) {
            Some(why) => Err(why),
            None => left(s, features::blend(s, &edges, size, size_end, mode, size2)?.0),
        }
    });
}

/// A blend rounds or cuts edges: one that leaves nothing of the body failed.
fn left(before: &Solid, after: Solid) -> Result<Solid, String> {
    if after.is_empty() && !before.is_empty() {
        return Err("nothing is left of the body, the blend is too large for its edges".into());
    }
    Ok(after)
}

/// Planar faces facing `up` at the body's highest level along it.
fn top_faces(faces: &[MFace], up: Pnt) -> Vec<usize> {
    let lv: Vec<(usize, f64)> = faces
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            f.plane
                .filter(|(n, _)| n.dot(up) > 1.0 - 1e-6)
                .map(|(_, d)| (i, d))
        })
        .collect();
    let top = lv.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max);
    lv.into_iter()
        .filter(|x| (x.1 - top).abs() < 1e-6 * top.abs().max(1.0))
        .map(|x| x.0)
        .collect()
}

pub fn op_shell(state: &mut State, id: &str, node: &DagNode) -> bool {
    let t = num(state, node, "thickness").unwrap_or(1.0).abs();
    let finder = dep_id(&node.deps, "face_finder").is_some();
    let rule = rule_for(state, id, node, "face_finder");
    let up = part_trsf(state, id)
        .apply_vector(Pnt::new(0.0, 0.0, 1.0))
        .normalized();
    let Some(base) = input_op(state, node) else {
        return false;
    };
    let faces = features::find_faces(&base.solid);
    let open = if finder {
        features::select_faces(&faces, &rule)
    } else {
        top_faces(&faces, up)
    };
    let Some(solid) = features::shell(&base.solid, &faces, &open, t) else {
        return false;
    };
    let is_cut = state.resolve_bool(&dep_id(&node.deps, "cut")) || base.cut;
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: is_cut,
            shape: OpShape::Edit(input_id(node).unwrap_or_default()),
        },
    );
    true
}

pub fn op_face_edit(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    let rule = rule_for(state, id, node, "face_finder");
    let frame = part_trsf(state, id);
    match ty {
        "OffsetFace" => {
            let dist = num(state, node, "distance").unwrap_or(0.0);
            emit(state, id, node, move |s| {
                let faces = features::find_faces(s);
                let mut out = s.clone();
                for i in features::select_faces(&faces, &rule) {
                    if let Some((n, d)) = faces[i].plane {
                        out = features::replace_plane(&out, &faces[i], n, d + dist);
                    } else {
                        out = offset_curved_face(&out, &faces, i, dist);
                    }
                }
                out
            });
        }
        "MoveFace" => {
            let tr = point(state, node, "translation")
                .map(|v| frame.apply_vector(v))
                .unwrap_or(Pnt::new(0.0, 0.0, 0.0));
            let ang = num(state, node, "rotation_angle")
                .unwrap_or(0.0)
                .to_radians();
            let axis = point(state, node, "rotation_axis")
                .map(|v| frame.apply_vector(v))
                .unwrap_or(Pnt::new(0.0, 0.0, 1.0));
            let origin = frame.apply_point(
                point(state, node, "rotation_origin").unwrap_or(Pnt::new(0.0, 0.0, 0.0)),
            );
            emit(state, id, node, move |s| {
                let faces = features::find_faces(s);
                let mut out = s.clone();
                for i in features::select_faces(&faces, &rule) {
                    let Some((n, d)) = faces[i].plane else {
                        continue;
                    };
                    let rot = Trsf::rotation(Ax1::new(origin, axis.normalized()), ang);
                    let n2 = rot.apply_vector(n).normalized();
                    let p0 = faces[i].points().next().copied().unwrap_or(n * d);
                    let p2 = rot.apply_point(p0) + tr;
                    out = features::replace_plane(&out, &faces[i], n2, n2.dot(p2));
                }
                out
            });
        }
        "DeleteFace" => {
            emit(state, id, node, move |s| {
                let faces = features::find_faces(s);
                let mut out = s.clone();
                for i in features::select_faces(&faces, &rule) {
                    out = features::delete_face(&out, &faces[i]);
                }
                out
            });
        }
        "Draft" => {
            let (origin, pull) = match dep_id(&node.deps, "neutral_plane")
                .and_then(|p| state.planes.get(&p).copied())
            {
                Some(t) => (
                    t.apply_point(Pnt::new(0.0, 0.0, 0.0)),
                    t.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized(),
                ),
                None => {
                    let name = string(state, node, "neutral_plane_name")
                        .unwrap_or_default()
                        .to_ascii_uppercase();
                    let n = match name.as_str() {
                        "YZ" => Pnt::new(1.0, 0.0, 0.0),
                        "XZ" => Pnt::new(0.0, 1.0, 0.0),
                        _ => Pnt::new(0.0, 0.0, 1.0),
                    };
                    (
                        frame.apply_point(Pnt::new(0.0, 0.0, 0.0)),
                        frame.apply_vector(n).normalized(),
                    )
                }
            };
            let ang = num(state, node, "angle_deg").unwrap_or(0.0).to_radians();
            let finder = dep_id(&node.deps, "face_finder").is_some();
            emit(state, id, node, move |s| {
                draft(s, &rule, finder, origin, pull, ang)
            });
        }
        _ => {}
    }
}

/// Tilt the faces parallel to `pull` (or the finder's faces) by `ang` about
/// their line on the neutral plane, so the body narrows along `pull`.
pub(super) fn draft(
    s: &Solid,
    rule: &Rule,
    finder: bool,
    origin: Pnt,
    pull: Pnt,
    ang: f64,
) -> Solid {
    let faces = features::find_faces(s);
    let picked: Vec<usize> = if finder {
        features::select_faces(&faces, rule)
    } else {
        (0..faces.len())
            .filter(|&i| {
                faces[i]
                    .plane
                    .is_some_and(|(n, _)| n.dot(pull).abs() < 1e-6)
            })
            .collect()
    };
    let tilt = |f: &MFace| -> Option<(Pnt, f64)> {
        let (n, _) = f.plane?;
        let c = f.points().fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p)
            * (1.0 / (f.tris.len() * 3) as f64);
        let q = c - pull * (c - origin).dot(pull);
        let n2 = (n * ang.cos() + pull * ang.sin()).normalized();
        Some((n2, n2.dot(q)))
    };
    if features::is_convex(s.mesh()) {
        let mut planes: Vec<(Pnt, f64)> = Vec::new();
        for (i, f) in faces.iter().enumerate() {
            match (picked.contains(&i), f.plane) {
                (true, Some(_)) => planes.extend(tilt(f)),
                (_, Some(p)) => planes.push(p),
                (_, None) => planes.extend(features::facet_planes(&f.mesh())),
            }
        }
        let scale = s.bbox();
        let pad = (scale.max[0] - scale.min[0]).max(scale.max[2] - scale.min[2]);
        let (lo, hi) = features::bound_of(s, pad);
        let out = features::polytope(&planes, lo, hi);
        if !out.is_empty() {
            return out;
        }
    }
    let mut out = s.clone();
    for i in picked {
        if let Some((n2, d2)) = tilt(&faces[i]) {
            out = features::replace_plane(&out, &faces[i], n2, d2);
        }
    }
    out
}

pub fn op_split(state: &mut State, id: &str, node: &DagNode) {
    let frame = part_trsf(state, id);
    let name = string(state, node, "plane_name")
        .unwrap_or_else(|| "XY".into())
        .to_ascii_uppercase();
    let n = frame
        .apply_vector(match name.as_str() {
            "YZ" => Pnt::new(1.0, 0.0, 0.0),
            "XZ" => Pnt::new(0.0, 1.0, 0.0),
            _ => Pnt::new(0.0, 0.0, 1.0),
        })
        .normalized();
    let o = frame.apply_point(Pnt::new(0.0, 0.0, 0.0));
    let keep = string(state, node, "keep")
        .unwrap_or_else(|| "BOTH".into())
        .to_ascii_uppercase();
    emit(state, id, node, move |s| {
        let (lo, hi) = features::bound_of(s, 1.0 + s.bbox().volume().cbrt());
        match keep.as_str() {
            "TOP" | "ABOVE" | "POSITIVE" => common(s, &features::half_space(-n, -n.dot(o), lo, hi)),
            "BOTTOM" | "BELOW" | "NEGATIVE" => {
                common(s, &features::half_space(n, n.dot(o), lo, hi))
            }
            _ => s.clone(),
        }
    });
}

pub fn op_select_bodies(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    let keep = ty == "KeepBodies";
    let refs: Vec<Solid> = dep_ids(&node.deps, "bodies")
        .iter()
        .filter_map(|b| state.operations.get(b).map(|o| o.solid.clone()))
        .collect();
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: Solid::empty(),
            cut: false,
            shape: OpShape::Modify(Modifier(Arc::new(move |s: &Solid| {
                let lumps = features::lumps(s);
                let mut out = Solid::empty();
                for l in lumps {
                    let lb = l.bbox();
                    let hit = refs.iter().any(|r| {
                        let rb = r.bbox();
                        let overlap =
                            (0..3).all(|k| lb.min[k] <= rb.max[k] && rb.min[k] <= lb.max[k]);
                        overlap && {
                            let c = common(&l, r);
                            !c.is_empty() && c.volume() > 1e-9
                        }
                    });
                    if hit == keep {
                        out = if out.is_empty() { l } else { fuse(&out, &l) };
                    }
                }
                Ok(out)
            }))),
        },
    );
}

fn sheet_op(state: &mut State, id: &str, sheet: TriMesh) {
    if sheet.tris.is_empty() {
        state.error(format!("surface #{id}: empty"));
        return;
    }
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid: Solid::from_mesh(sheet.clone()),
            cut: false,
            shape: OpShape::Sheet(sheet),
        },
    );
}

fn sketch_plane(state: &State, node: &DagNode, key: &str) -> Trsf {
    dep_id(&node.deps, key)
        .and_then(|s| state.sketches.get(&s))
        .and_then(|si| si.plane_id.as_ref())
        .and_then(|p| state.planes.get(p).copied())
        .unwrap_or_else(Trsf::identity)
}

/// ExtrudedSurface / RevolvedSurface / RuledSurface / PlanarSurface: open
/// sheets (Thicken makes them solid).
pub fn op_surface(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    use super::geom_helpers::{resolve_open_curve, resolve_shape_loop};
    let plane = sketch_plane(state, node, "sketch");
    let open = |state: &State, key: &str, plane: &Trsf| {
        dep_id(&node.deps, key).and_then(|s| {
            resolve_open_curve(state, &s, plane).or_else(|| {
                resolve_shape_loop(state, &s, plane).map(|mut l| {
                    l.push(l[0]);
                    l
                })
            })
        })
    };
    let sheet = match ty {
        "ExtrudedSurface" => {
            let Some(c) = open(state, "shape", &plane) else {
                state.error(format!("{ty}#{id}: shape unresolved"));
                return;
            };
            let d = num(state, node, "distance").unwrap_or(0.0);
            let v = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0)).normalized() * d;
            let top: Vec<Pnt> = c.iter().map(|p| *p + v).collect();
            state
                .sheet_grids
                .insert(id.to_string(), vec![c.clone(), top.clone()]);
            features::sheet_from_rows(&[c, top], false)
        }
        "RevolvedSurface" => {
            let Some(c) = open(state, "shape", &plane) else {
                state.error(format!("{ty}#{id}: shape unresolved"));
                return;
            };
            let Some((p1, p2)) =
                dep_id(&node.deps, "axis").and_then(|a| state.axes.get(&a).cloned())
            else {
                state.error(format!("{ty}#{id}: no axis"));
                return;
            };
            let (Some(a), Some(b)) = (
                state.world_point(&p1, &plane),
                state.world_point(&p2, &plane),
            ) else {
                return;
            };
            let ang = num(state, node, "angle").unwrap_or(360.0).to_radians();
            let full = (ang.abs() - 2.0 * std::f64::consts::PI).abs() < 1e-9;
            let n = ((64.0 * ang.abs() / (2.0 * std::f64::consts::PI)).ceil() as usize).max(4);
            let ax = Ax1::new(a, (b - a).normalized());
            let rows: Vec<Vec<Pnt>> = (0..=n)
                .map(|i| {
                    let t = Trsf::rotation(ax, ang * i as f64 / n as f64);
                    c.iter().map(|p| t.apply_point(*p)).collect()
                })
                .collect();
            let rows = if full { rows[..n].to_vec() } else { rows };
            // rows run around the axis: join consecutive rows as columns
            let cols: Vec<Vec<Pnt>> = (0..c.len())
                .map(|j| rows.iter().map(|r| r[j]).collect())
                .collect();
            features::sheet_from_rows(&cols, full)
        }
        "RuledSurface" => {
            let pa = sketch_plane(state, node, "start_sketch");
            let pb = sketch_plane(state, node, "end_sketch");
            let (Some(a), Some(b)) = (open(state, "start", &pa), open(state, "end", &pb)) else {
                state.error(format!("{ty}#{id}: sections unresolved"));
                return;
            };
            let n = a.len().max(b.len()).max(32);
            let (a, b) = (
                features::resample_polyline(&a, n),
                features::resample_polyline(&b, n),
            );
            {
                // OCCT thickens a ruled surface along the other normal.
                // intermediate rows: the strip between two curves is a
                // ruled (often twisted) surface, not one row of triangles
                let rows: Vec<Vec<Pnt>> = (0..=8)
                    .map(|k| {
                        let t = k as f64 / 8.0;
                        b.iter()
                            .zip(&a)
                            .map(|(p, q)| {
                                Pnt::new(
                                    p.x + (q.x - p.x) * t,
                                    p.y + (q.y - p.y) * t,
                                    p.z + (q.z - p.z) * t,
                                )
                            })
                            .collect()
                    })
                    .collect();
                let mut m = features::sheet_from_rows(&rows, false);
                m.flip();
                m
            }
        }
        "PlanarSurface" => {
            let Some(l) =
                dep_id(&node.deps, "shape").and_then(|s| resolve_shape_loop(state, &s, &plane))
            else {
                state.error(format!("{ty}#{id}: shape unresolved"));
                return;
            };
            let mut m = TriMesh::new();
            let n = plane.apply_vector(Pnt::new(0.0, 0.0, 1.0));
            for t in Face::new(make_polygon(&l)).triangulate() {
                if (t[1] - t[0]).cross(t[2] - t[0]).dot(n) >= 0.0 {
                    m.push_triangle(t[0], t[1], t[2]);
                } else {
                    m.push_triangle(t[0], t[2], t[1]);
                }
            }
            m
        }
        _ => return,
    };
    sheet_op(state, id, sheet);
}

/// Thicken an open sheet (one side along its normals, or `thickness` on each
/// side); a closed solid passes through.
pub fn op_thicken(state: &mut State, id: &str, node: &DagNode) -> bool {
    let Some(src) = ["surface", "shape", "solid"]
        .iter()
        .find_map(|k| dep_id(&node.deps, k))
        .and_then(|s| state.operations.get(&s).cloned())
    else {
        return false;
    };
    let OpShape::Sheet(sheet) = &src.shape else {
        return false;
    };
    let t = num(state, node, "thickness").unwrap_or(1.0);
    let both = state.resolve_bool(&dep_id(&node.deps, "both_sides"));
    let (a, b) = if both {
        (-t.abs(), t.abs())
    } else if t >= 0.0 {
        (0.0, t)
    } else {
        (t, 0.0)
    };
    // a loft knows which face each triangle of its sheet is on
    let faces: Option<Vec<u32>> = src
        .solid
        .patches()
        .first()
        .map(|p| p.face_ids().collect())
        .filter(|f: &Vec<u32>| f.len() == sheet.tris.len());
    let solid = features::thicken_faces(sheet, faces.as_deref(), a, b);
    let cut = state.resolve_bool(&dep_id(&node.deps, "cut"));
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut,
            shape: OpShape::Other,
        },
    );
    true
}

// ---- surface tools ----------------------------------------------------

fn sheet_of(state: &State, node: &DagNode, key: &str) -> Option<TriMesh> {
    let op = dep_id(&node.deps, key).and_then(|s| state.operations.get(&s))?;
    match &op.shape {
        OpShape::Sheet(m) => Some(m.clone()),
        _ => None,
    }
}

/// 3D curves (Spline3D, ...) in world space, chained end to start.
fn chained_curves(state: &State, id: &str, node: &DagNode) -> Vec<Vec<Pnt>> {
    let t = part_trsf(state, id);
    let mut cs: Vec<Vec<Pnt>> = dep_ids(&node.deps, "curves")
        .iter()
        .filter_map(|c| state.spline3ds.get(c))
        .map(|c| c.iter().map(|p| t.apply_point(*p)).collect())
        .collect();
    for i in 1..cs.len() {
        let end = *cs[i - 1].last().unwrap();
        let (a, b) = (cs[i][0], *cs[i].last().unwrap());
        if (b - end).norm() < (a - end).norm() {
            cs[i].reverse();
        }
        if i == 1 {
            // the first curve may also run backwards
            let (a0, b0) = (cs[0][0], *cs[0].last().unwrap());
            let d = |p: Pnt| {
                (cs[1][0] - p)
                    .norm()
                    .min((*cs[1].last().unwrap() - p).norm())
            };
            if d(a0) < d(b0) {
                cs[0].reverse();
                let end = *cs[0].last().unwrap();
                if (cs[1][0] - end).norm() > (*cs[1].last().unwrap() - end).norm() {
                    cs[1].reverse();
                }
            }
        }
    }
    cs
}

/// Coons patch through four chained boundary curves.
fn coons(cs: &[Vec<Pnt>], n: usize) -> TriMesh {
    let r: Vec<Vec<Pnt>> = cs
        .iter()
        .map(|c| features::resample_polyline(c, n))
        .collect();
    let (bot, right) = (&r[0], &r[1]);
    let top: Vec<Pnt> = r[2].iter().rev().copied().collect();
    let left: Vec<Pnt> = r[3].iter().rev().copied().collect();
    let (p00, p10, p01, p11) = (bot[0], bot[n - 1], top[0], top[n - 1]);
    let rows: Vec<Vec<Pnt>> = (0..n)
        .map(|j| {
            let v = j as f64 / (n - 1) as f64;
            (0..n)
                .map(|i| {
                    let u = i as f64 / (n - 1) as f64;
                    bot[i] * (1.0 - v) + top[i] * v + left[j] * (1.0 - u) + right[j] * u
                        - (p00 * ((1.0 - u) * (1.0 - v))
                            + p10 * (u * (1.0 - v))
                            + p01 * ((1.0 - u) * v)
                            + p11 * (u * v))
                })
                .collect()
        })
        .collect();
    features::sheet_from_rows(&rows, false)
}

fn newell(lp: &[Pnt]) -> Pnt {
    let mut n = Pnt::new(0.0, 0.0, 0.0);
    for i in 0..lp.len() {
        let (a, b) = (lp[i], lp[(i + 1) % lp.len()]);
        n = n + a.cross(b);
    }
    n.normalized()
}

/// FillSurface / BoundarySurface / OffsetSurface / ExtendSurface.
pub fn op_surface_tool(state: &mut State, ty: &str, id: &str, node: &DagNode) {
    let sheet = match ty {
        "OffsetSurface" | "ExtendSurface" => {
            let Some(src) = sheet_of(state, node, "surface") else {
                state.error(format!("{ty}#{id}: input is not a surface"));
                return;
            };
            let d = num(state, node, "distance").unwrap_or(0.0);
            if ty == "OffsetSurface" {
                features::offset_sheet(&src, d)
            } else {
                extend_planar(&src, d).unwrap_or_else(|| {
                    state.error(format!("{ty}#{id}: only planar sheets are extended"));
                    src
                })
            }
        }
        "BoundarySurface" => {
            let cs = chained_curves(state, id, node);
            match cs.len() {
                4 => coons(&cs, 33),
                2 => {
                    let n = cs[0].len().max(cs[1].len()).max(33);
                    let mut b = features::resample_polyline(&cs[1], n);
                    b.reverse();
                    features::sheet_from_rows(&[features::resample_polyline(&cs[0], n), b], false)
                }
                k => {
                    state.error(format!("{ty}#{id}: {k} boundary curves"));
                    return;
                }
            }
        }
        "FillSurface" => {
            let Some(m) = fill_surface(state, id, node) else {
                state.error(format!("{ty}#{id}: no boundary"));
                return;
            };
            m
        }
        _ => return,
    };
    sheet_op(state, id, sheet);
}

fn extend_planar(src: &TriMesh, d: f64) -> Option<TriMesh> {
    let m = src.welded(1e-7 * features::scale_of(src));
    let loops = features::boundary_loops(&m);
    let pts: Vec<Vec<Pnt>> = loops
        .iter()
        .map(|l| l.iter().map(|&i| m.verts[i]).collect())
        .collect();
    let outer = pts.iter().max_by(|a, b| {
        let area = |l: &Vec<Pnt>| newell_area(l);
        area(a).total_cmp(&area(b))
    })?;
    let n = newell(outer);
    let o = outer[0];
    if m.verts
        .iter()
        .any(|v| (*v - o).dot(n).abs() > 1e-6 * features::scale_of(src))
    {
        return None;
    }
    let x = (outer[1] - o).normalized();
    let y = n.cross(x);
    let l2: Vec<[f64; 2]> = outer
        .iter()
        .map(|p| [(*p - o).dot(x), (*p - o).dot(y)])
        .collect();
    let grown = ironstream::geom_offset_wire::offset_closed_wire(&l2, d);
    let l3: Vec<Pnt> = grown.iter().map(|q| o + x * q[0] + y * q[1]).collect();
    // keep the sheet's side: compare with the source triangle normals
    let src_n = {
        let t = m.tris[0];
        (m.verts[t[1]] - m.verts[t[0]]).cross(m.verts[t[2]] - m.verts[t[0]])
    };
    let mut out = TriMesh::new();
    for t in Face::new(make_polygon(&l3)).triangulate() {
        if (t[1] - t[0]).cross(t[2] - t[0]).dot(src_n) >= 0.0 {
            out.push_triangle(t[0], t[1], t[2]);
        } else {
            out.push_triangle(t[0], t[2], t[1]);
        }
    }
    Some(out)
}

fn newell_area(l: &[Pnt]) -> f64 {
    let mut n = Pnt::new(0.0, 0.0, 0.0);
    for i in 0..l.len() {
        n = n + l[i].cross(l[(i + 1) % l.len()]);
    }
    n.norm() / 2.0
}

/// An N-sided patch over a closed loop: the support sheet's free edges
/// picked by `edge_finder` (or its only free loop), or chained `curves`.
/// G1 against the support raises a paraboloid dome continuing the support's
/// slope; G0 is flat.
fn fill_surface(state: &State, id: &str, node: &DagNode) -> Option<TriMesh> {
    let g1 = node
        .params
        .get("continuity")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.to_uppercase().ends_with("G1"));
    if let Some(sup) = sheet_of(state, node, "support") {
        let m = sup.welded(1e-7 * features::scale_of(&sup));
        let loops = features::boundary_loops(&m);
        let rule = rule_for(state, id, node, "edge_finder");
        let score = |l: &Vec<usize>| {
            let edges: Vec<features::Edge> = (0..l.len())
                .map(|k| line_edge(m.verts[l[k]], m.verts[l[(k + 1) % l.len()]]))
                .collect();
            features::select_edges(&edges, &rule).len()
        };
        let lp = loops.iter().max_by_key(|l| score(l))?;
        let pts: Vec<Pnt> = lp.iter().map(|&i| m.verts[i]).collect();
        let mut n = newell(&pts);
        let c = pts.iter().fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p) * (1.0 / pts.len() as f64);
        let r = pts.iter().map(|p| (*p - c).norm()).sum::<f64>() / pts.len() as f64;
        let mut h = 0.0;
        if g1 {
            // slope of the support across the rim, from each rim vertex's
            // interior neighbours
            let on: std::collections::HashSet<usize> = lp.iter().copied().collect();
            let (mut sum, mut cnt) = (0.0, 0);
            for &vi in lp {
                let q = m.verts[vi];
                let rin = {
                    let d = c - q;
                    (d - n * d.dot(n)).normalized()
                };
                for tr in &m.tris {
                    if !tr.contains(&vi) {
                        continue;
                    }
                    for &w in tr {
                        if on.contains(&w) {
                            continue;
                        }
                        let dir = q - m.verts[w];
                        let run = dir.dot(rin);
                        if run > 1e-9 {
                            sum += dir.dot(n) / run;
                            cnt += 1;
                        }
                    }
                }
            }
            if cnt > 0 {
                h = sum / cnt as f64 * r / 2.0;
            }
        }
        if h < 0.0 {
            n = -n;
            h = -h;
        }
        let mut cap = features::dome_cap(&pts, n, h, 16);
        let _ = &mut cap;
        return Some(cap);
    }
    let cs = chained_curves(state, id, node);
    if cs.is_empty() {
        return None;
    }
    let mut pts: Vec<Pnt> = Vec::new();
    for c in &cs {
        pts.extend(c.iter().skip(if pts.is_empty() { 0 } else { 1 }));
    }
    if pts.len() > 2 && (pts[0] - *pts.last().unwrap()).norm() < 1e-9 {
        pts.pop();
    }
    let n = newell(&pts);
    Some(features::dome_cap(&pts, n, 0.0, 1))
}

fn line_edge(a: Pnt, b: Pnt) -> features::Edge {
    let z = Pnt::new(0.0, 0.0, 0.0);
    features::Edge {
        kind: features::EdgeKind::Line,
        a,
        b,
        n1: z,
        n2: z,
        t1: z,
        t2: z,
        center: z,
        axis: z,
        radius: 0.0,
        facets: Vec::new(),
    }
}

/// Stitch of open sheets: one closed solid from their welded triangles.
pub fn op_stitch_sheets(state: &mut State, id: &str, node: &DagNode) -> bool {
    let ids = dep_ids(&node.deps, "surfaces");
    let mut all = TriMesh::new();
    let mut any_sheet = false;
    for s in &ids {
        let Some(op) = state.operations.get(s) else {
            continue;
        };
        match &op.shape {
            OpShape::Sheet(m) => {
                any_sheet = true;
                all.extend(m);
            }
            _ => all.extend(op.solid.mesh()),
        }
    }
    if !any_sheet || all.tris.is_empty() {
        return false;
    }
    let tol = 1e-6 * features::scale_of(&all);
    let m = features::orient_consistent(&all.welded(tol));
    let mut solid = features::solid_from_tris(m);
    // surfaces that do not meet all round stay a surface
    if solid.open_edges() > 0 {
        solid.mark_sheet();
    }
    state.operations.insert(
        id.to_string(),
        OpResult {
            solid,
            cut: false,
            shape: OpShape::Other,
        },
    );
    true
}

/// FullRound: the selected planar face becomes a half-round tangent to its
/// two long sides (radius = half the face's width).
pub fn op_full_round(state: &mut State, id: &str, node: &DagNode) {
    let rule = rule_for(state, id, node, "face_finder");
    emit(state, id, node, move |s| {
        let faces = features::find_faces(s);
        let mut out = s.clone();
        for i in features::select_faces(&faces, &rule) {
            let Some((n, d)) = faces[i].plane else {
                continue;
            };
            out = full_round(&out, &faces[i], n, d);
        }
        out
    })
}

fn full_round(s: &Solid, f: &features::MFace, n: Pnt, d: f64) -> Solid {
    let mut pts: Vec<Pnt> = Vec::new();
    for p in f.points() {
        if !pts.iter().any(|q| (*q - *p).norm() < 1e-9) {
            pts.push(*p);
        }
    }
    let c = pts.iter().fold(Pnt::new(0.0, 0.0, 0.0), |a, p| a + *p) * (1.0 / pts.len() as f64);
    // in-plane principal axis (2x2 covariance)
    let e1 = {
        let a = if n.x.abs() < 0.9 {
            Pnt::new(1.0, 0.0, 0.0)
        } else {
            Pnt::new(0.0, 1.0, 0.0)
        };
        (a - n * a.dot(n)).normalized()
    };
    let e2 = n.cross(e1);
    let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
    for p in &pts {
        let (x, y) = ((*p - c).dot(e1), (*p - c).dot(e2));
        sxx += x * x;
        sxy += x * y;
        syy += y * y;
    }
    let th = 0.5 * (2.0 * sxy).atan2(sxx - syy);
    let l = e1 * th.cos() + e2 * th.sin();
    let w = n.cross(l);
    let ext = |v: Pnt| {
        let xs: Vec<f64> = pts.iter().map(|p| p.dot(v)).collect();
        (
            xs.iter().cloned().fold(f64::INFINITY, f64::min),
            xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
        )
    };
    let ((l0, l1), (w0, w1)) = (ext(l), ext(w));
    let r = (w1 - w0) / 2.0;
    if r <= 1e-9 {
        return s.clone();
    }
    let (lo, hi) = features::bound_of(s, 1.0 + r);
    let eps = 1e-6 * (l1 - l0).max(r);
    let slab = features::polytope(
        &[
            (n, d + eps.max(1e-3)),
            (-n, -(d - r)),
            (l, l1 + eps),
            (-l, -(l0 - eps)),
            (w, w1 + eps),
            (-w, -(w0 - eps)),
        ],
        lo,
        hi,
    );
    let axis0 = n * (d - r) + w * ((w0 + w1) / 2.0);
    let seg = 64;
    let ring = |t: f64| -> Vec<Pnt> {
        (0..seg)
            .map(|k| {
                let a = k as f64 / seg as f64 * 2.0 * std::f64::consts::PI;
                axis0 + l * t + w * (r * a.cos()) + n * (r * a.sin())
            })
            .collect()
    };
    let cyl = features::skin(&[ring(l0), ring(l1)], false);
    let upper = features::polytope(&[(-n, -(d - r))], lo, hi);
    let half = common(&cyl, &upper);
    fuse(&cut(s, &slab), &half)
}

/// Offset a curved face by `dist` along its normals: a slab grown from the
/// face (extended past its edges) is clipped by the planes of the planar
/// faces around it (a convex neighbour bounds the slab from inside, a concave
/// one from outside), then fused on (dist > 0) or cut away (dist < 0).
fn offset_curved_face(s: &Solid, faces: &[features::MFace], i: usize, dist: f64) -> Solid {
    if dist.abs() < 1e-12 {
        return s.clone();
    }
    let mut sheet = TriMesh::new();
    for t in &faces[i].tris {
        sheet.push_triangle(t[0], t[1], t[2]);
    }
    let scale = features::scale_of(&sheet);
    let sheet = sheet.welded(1e-7 * scale);
    let normals = features::vertex_normals(&sheet);
    // push the open boundary out along the surface
    let loops = features::boundary_loops(&sheet);
    let on_b: std::collections::HashSet<usize> = loops.iter().flatten().copied().collect();
    let mut grown = sheet.clone();
    let mut push = vec![Pnt::new(0.0, 0.0, 0.0); sheet.verts.len()];
    for tr in &sheet.tris {
        for k in 0..3 {
            let (a, b, c) = (tr[k], tr[(k + 1) % 3], tr[(k + 2) % 3]);
            if !(on_b.contains(&a) && on_b.contains(&b)) {
                continue;
            }
            // only true open edges
            let shared = sheet
                .tris
                .iter()
                .filter(|t| t.contains(&a) && t.contains(&b))
                .count();
            if shared != 1 {
                continue;
            }
            let (pa, pb, pc) = (sheet.verts[a], sheet.verts[b], sheet.verts[c]);
            let e = (pb - pa).normalized();
            let foot = pa + e * (pc - pa).dot(e);
            let out = (foot - pc).normalized();
            push[a] = push[a] + out;
            push[b] = push[b] + out;
        }
    }
    let ext = 2.0 * dist.abs() + 1e-3 * scale;
    for (vi, p) in push.iter().enumerate() {
        if p.norm() > 1e-12 {
            let n = normals[vi];
            let d = (*p - n * p.dot(n)).normalized();
            grown.verts[vi] = grown.verts[vi] + d * ext;
        }
    }
    let tool = if dist > 0.0 {
        features::thicken_sheet(&grown, 0.0, dist)
    } else {
        features::thicken_sheet(&grown, dist, 0.0)
    };
    // planar neighbours (sharing a boundary point)
    let bpts: Vec<Pnt> = on_b.iter().map(|&v| sheet.verts[v]).collect();
    let tol = 1e-6 * scale.max(1.0);
    let mut planes: Vec<(Pnt, f64)> = Vec::new();
    for (j, f) in faces.iter().enumerate() {
        if j == i {
            continue;
        }
        let Some((n, d)) = f.plane else { continue };
        let touch: Vec<&Pnt> = bpts
            .iter()
            .filter(|b| f.points().any(|q| (*q - **b).norm() < tol))
            .collect();
        if touch.is_empty() {
            continue;
        }
        // convex edge: the neighbour lies behind the curved face's normal
        let b = *touch[0];
        // centroid of the neighbour's triangle at that point
        let Some(t) = f
            .tris
            .iter()
            .find(|t| t.iter().any(|q| (*q - b).norm() < tol))
        else {
            continue;
        };
        let fc = (t[0] + t[1] + t[2]) * (1.0 / 3.0);
        let bi = sheet
            .verts
            .iter()
            .position(|v| (*v - b).norm() < tol)
            .unwrap_or(0);
        let convex = normals[bi].dot(fc - b) < 0.0;
        planes.push(if convex { (n, d) } else { (-n, -d) });
    }
    let (lo, hi) = features::bound_of(&tool, 1.0);
    let tool = if planes.is_empty() {
        tool
    } else {
        common(&tool, &features::polytope(&planes, lo, hi))
    };
    if dist > 0.0 {
        fuse(s, &tool)
    } else {
        cut(s, &tool)
    }
}
