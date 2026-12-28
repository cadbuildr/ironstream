//! Feature picking: which operation of a part produced the surface at a
//! clicked point — the IronStream side of the viewer's `pickFeature`.
//!
//! Same rule as the Replicad adapter's `FeaturePicker` (no topological
//! history needed): a part's body is its `operations` folded in order. Keep
//! the body after each one; a point P on the final surface came from
//! operation `i` when P is on the surface of every body from `i` on and not on
//! body `i - 1`'s. Scanning back from the last body and stopping at the first
//! body P is not on handles a hole wall (inside the plate before the hole), a
//! fillet's round (inside the sharp corner before it), a boss's side (absent
//! before the boss) and the base plate's own faces (on the surface from the
//! first body on).
//!
//! The history is built on demand for one part: its sub-DAG is walked again
//! (operations come from the compiler's operation cache when it has them) and
//! folded one operation at a time.

use crate::dag::{dep_id, dep_ids, dep_ids_all, CompilerInputDag};
use crate::instance::Key;
use crate::state::{OpResult, OpShape, State};
use ironstream::gp::Pnt;
use ironstream::prelude::{MeshParams, Solid};
use std::collections::{BTreeMap, HashMap, HashSet};

/// "On the surface" tolerance, relative to the part's bounding-box diagonal.
const ON_SURFACE_REL_TOL: f64 = 1e-3;
const ON_SURFACE_MIN_TOL: f64 = 1e-4;
/// A query farther than this (× diagonal) from the final surface is not on the part.
const OFF_PART_REL_TOL: f64 = 0.05;

/// A part's body after each of its operations.
pub struct FeatureHistory {
    /// (operation node id, body after it), in fold order.
    pub steps: Vec<(String, Solid)>,
    tol: f64,
    off_part_tol: f64,
}

/// The operation whose surface holds a picked point.
#[derive(Clone, Debug, PartialEq)]
pub struct FeaturePick {
    pub node_id: String,
    /// Distance from the query point to the part's final surface.
    pub distance: f64,
}

/// Folds part `part_id` of `input` operation by operation. `op_cache` is the
/// compiler's operation cache (keys are content hashes, so they match).
/// None when the node is not a Part or has no buildable operation.
pub fn feature_history(
    input: &CompilerInputDag,
    part_id: &str,
    mesh_params: MeshParams,
    op_cache: &mut HashMap<Key, OpResult>,
) -> Option<FeatureHistory> {
    let names = input.type_names();
    let part = input.node(part_id)?;
    let tn = input.type_name_of(part, &names);
    if tn != "Part" && tn != "PartRoot" {
        return None;
    }
    let op_ids = dep_ids(&part.deps, "operations");
    if op_ids.is_empty() {
        return None;
    }

    // The part's sub-DAG, without the part itself (its fold is done here).
    let is_part = |id: &str| {
        input
            .node(id)
            .map(|n| {
                let t = input.type_name_of(n, &names);
                t == "Part" || t == "PartRoot"
            })
            .unwrap_or(true)
    };
    let mut sub: BTreeMap<String, crate::dag::DagNode> = BTreeMap::new();
    let mut stack = dep_ids_all(&part.deps);
    while let Some(id) = stack.pop() {
        if sub.contains_key(&id) || is_part(&id) {
            continue;
        }
        let Some(node) = input.node(&id) else {
            continue;
        };
        stack.extend(dep_ids_all(&node.deps));
        sub.insert(id, node.clone());
    }
    let sub_dag = CompilerInputDag {
        dag: sub,
        root_node_id: op_ids[0].clone(),
        serializable_nodes: input.serializable_nodes.clone(),
        version: input.version.clone(),
    };

    let mut state = State::new();
    state.mesh_params = mesh_params;
    // What `nodes::compile` derives from the Part node: its operations'
    // nodes resolve part-local points against the part frame.
    if let Some(frame) = dep_id(&part.deps, "frame") {
        let mut seen = HashSet::new();
        let mut stack = op_ids.clone();
        while let Some(n) = stack.pop() {
            if !seen.insert(n.clone()) || is_part(&n) {
                continue;
            }
            let Some(node) = input.node(&n) else { continue };
            state.owner_frame.insert(n.clone(), frame.clone());
            stack.extend(dep_ids_all(&node.deps));
        }
    }
    state.op_cache = std::mem::take(op_cache);
    crate::nodes::compile(&sub_dag, &mut state);
    *op_cache = std::mem::take(&mut state.op_cache);

    // Fold in operation order, as Replicad's `PartRoot.fold` does (and with
    // `finalize_part`'s rules): an Edit takes its input's slot among the
    // operations since the last Modify, and the body is re-folded from that
    // slot on; a Modify edits the running body. Each operation's step is the
    // running body right after it.
    let mut slots: Vec<(String, OpResult)> = Vec::new();
    let mut prefix: Vec<Solid> = Vec::new(); // body after slots[..=i]
    let mut base = Solid::empty(); // body before slots[0]
    let mut steps: Vec<(String, Solid)> = Vec::new();
    for oid in &op_ids {
        let Some(op) = state.operations.get(oid).cloned() else {
            continue;
        };
        let running =
            |prefix: &[Solid], base: &Solid| prefix.last().cloned().unwrap_or_else(|| base.clone());
        match &op.shape {
            OpShape::Modify(m) => {
                let before = running(&prefix, &base);
                base = (m.0)(&before).unwrap_or(before); // the build reports why
                slots.clear();
                prefix.clear();
                steps.push((oid.clone(), base.clone()));
                continue;
            }
            OpShape::Edit(input_id) => {
                if let Some(j) = slots.iter().position(|(id, _)| id == input_id) {
                    slots[j] = (oid.clone(), op);
                    prefix.truncate(j);
                    for i in j..slots.len() {
                        let before = running(&prefix, &base);
                        let after =
                            crate::nodes::apply_run(before, vec![slots[i].1.clone()], mesh_params);
                        prefix.push(after);
                    }
                    steps.push((oid.clone(), running(&prefix, &base)));
                    continue;
                }
            }
            _ => {}
        }
        let after = crate::nodes::apply_run(running(&prefix, &base), vec![op.clone()], mesh_params);
        slots.push((oid.clone(), op));
        prefix.push(after.clone());
        steps.push((oid.clone(), after));
    }
    if steps.is_empty() {
        return None;
    }
    let final_body = &steps.last()?.1;
    if final_body.is_empty() {
        return None;
    }
    let bb = final_body.bbox();
    let diag = ((bb.max[0] - bb.min[0]).powi(2)
        + (bb.max[1] - bb.min[1]).powi(2)
        + (bb.max[2] - bb.min[2]).powi(2))
    .sqrt();
    if !(diag > 0.0) {
        return None;
    }
    Some(FeatureHistory {
        steps,
        tol: (ON_SURFACE_REL_TOL * diag).max(ON_SURFACE_MIN_TOL),
        off_part_tol: OFF_PART_REL_TOL * diag,
    })
}

impl FeatureHistory {
    /// The operation that produced the surface at `point` (world space, the
    /// frame the part's operations are built in). None when the point is not
    /// on the part.
    pub fn pick(&self, point: Pnt) -> Option<FeaturePick> {
        let (distance, closest) = closest_on_surface(&self.steps.last()?.1, point)?;
        if distance > self.off_part_tol {
            return None;
        }
        // Search from the point projected onto the final surface: a click on
        // a triangle sits off the exact surface by the chord error.
        let mut producer = 0;
        for j in (0..self.steps.len().saturating_sub(1)).rev() {
            if !within(&self.steps[j].1, closest, self.tol) {
                producer = j + 1;
                break;
            }
        }
        Some(FeaturePick {
            node_id: self.steps[producer].0.clone(),
            distance,
        })
    }
}

/// Distance from `p` to the closest point of triangle (a, b, c), and that point
/// (Ericson, Real-Time Collision Detection 5.1.5).
fn closest_on_triangle(p: Pnt, a: Pnt, b: Pnt, c: Pnt) -> Pnt {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;
    let d1 = ab.dot(ap);
    let d2 = ac.dot(ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = p - b;
    let d3 = ab.dot(bp);
    let d4 = ac.dot(bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return a + ab * (d1 / (d1 - d3));
    }
    let cp = p - c;
    let d5 = ab.dot(cp);
    let d6 = ac.dot(cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return a + ac * (d2 / (d2 - d6));
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        return b + (c - b) * ((d4 - d3) / ((d4 - d3) + (d5 - d6)));
    }
    let denom = 1.0 / (va + vb + vc);
    a + ab * (vb * denom) + ac * (vc * denom)
}

/// Closest point of a solid's boundary to `p`.
fn closest_on_surface(s: &Solid, p: Pnt) -> Option<(f64, Pnt)> {
    let m = s.mesh();
    let mut best: Option<(f64, Pnt)> = None;
    for t in &m.tris {
        let q = closest_on_triangle(p, m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
        let d = q.distance(p);
        if best.map(|(bd, _)| d < bd).unwrap_or(true) {
            best = Some((d, q));
        }
    }
    best
}

/// Whether `p` is within `tol` of a solid's boundary.
fn within(s: &Solid, p: Pnt, tol: f64) -> bool {
    let m = s.mesh();
    for t in &m.tris {
        let (a, b, c) = (m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
        // cheap reject: the point is outside the triangle's box grown by tol
        if p.x < a.x.min(b.x).min(c.x) - tol
            || p.x > a.x.max(b.x).max(c.x) + tol
            || p.y < a.y.min(b.y).min(c.y) - tol
            || p.y > a.y.max(b.y).max(c.y) + tol
            || p.z < a.z.min(b.z).min(c.z) - tol
            || p.z > a.z.max(b.z).max(c.z) + tol
        {
            continue;
        }
        if closest_on_triangle(p, a, b, c).distance(p) <= tol {
            return true;
        }
    }
    false
}
