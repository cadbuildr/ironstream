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
    let has_input = ["solid", "body", "shape", "operation"]
        .iter()
        .any(|k| dep_id(&node.deps, k).is_some());
    let op = if has_input {
        match input_op(state, node) {
            Some(base) => {
                let solid = f(&base.solid);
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
    emit(state, id, node, move |s| {
        let edges = features::select_edges(&features::find_edges(s), &rule);
        features::blend(s, &edges, size, size_end, mode, size2).0
    });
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
                out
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
    let solid = features::thicken_sheet(sheet, a, b);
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
