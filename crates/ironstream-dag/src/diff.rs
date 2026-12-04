//! Geometry diff between two versions of a model, as the OCCT viewer
//! adapter's `compileDiff` computes it (kernel-replicad
//! `replicadRuntimeAdapter.ts`): each version's parts are placed in world
//! space and fused into one solid, then
//!
//! - `added`   = new − previous,
//! - `removed` = previous − new,
//! - `common`  = new ∩ previous.
//!
//! A missing (or empty) side makes the other one all `added` / `removed`.

use crate::state::PartResult;
use ironstream::prelude::*;

/// The three solids of a diff (empty when there is nothing on that side).
pub struct GeometryDiff {
    pub added: Solid,
    pub removed: Solid,
    pub common: Solid,
}

/// Whether two solids are the same geometry (equal bounds, volume and
/// triangle count): the same part in both versions.
fn same(a: &Solid, b: &Solid) -> bool {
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

fn union(solids: &[&Solid]) -> Solid {
    let solids: Vec<Solid> = solids
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| (*s).clone())
        .collect();
    match solids.len() {
        0 => Solid::empty(),
        1 => solids.into_iter().next().unwrap(),
        _ => fuse_all(&solids),
    }
}

/// The diff of two compiled versions (their world-placed parts).
///
/// Parts present unchanged in both versions are common outright and skip the
/// booleans: a mesh boolean of two coincident solids is degenerate, and an
/// edit usually touches a few parts of many. Only what changed is cut and
/// intersected, against the whole other version.
pub fn diff(previous: &[PartResult], new: &[PartResult]) -> GeometryDiff {
    let prev: Vec<&Solid> = previous
        .iter()
        .map(|p| &p.solid)
        .filter(|s| !s.is_empty())
        .collect();
    let next: Vec<&Solid> = new
        .iter()
        .map(|p| &p.solid)
        .filter(|s| !s.is_empty())
        .collect();
    if prev.is_empty() || next.is_empty() {
        return GeometryDiff {
            added: union(&next),
            removed: union(&prev),
            common: Solid::empty(),
        };
    }
    // Pair each new part with an identical previous one (each used once).
    let mut prev_used = vec![false; prev.len()];
    let mut next_same = vec![false; next.len()];
    for (i, n) in next.iter().enumerate() {
        if let Some(j) = (0..prev.len()).find(|&j| !prev_used[j] && same(prev[j], n)) {
            prev_used[j] = true;
            next_same[i] = true;
        }
    }
    let unchanged: Vec<&Solid> = next
        .iter()
        .zip(&next_same)
        .filter(|(_, s)| **s)
        .map(|(n, _)| *n)
        .collect();
    let next_changed: Vec<&Solid> = next
        .iter()
        .zip(&next_same)
        .filter(|(_, s)| !**s)
        .map(|(n, _)| *n)
        .collect();
    let prev_changed: Vec<&Solid> = prev
        .iter()
        .zip(&prev_used)
        .filter(|(_, u)| !**u)
        .map(|(p, _)| *p)
        .collect();
    if next_changed.is_empty() && prev_changed.is_empty() {
        return GeometryDiff {
            added: Solid::empty(),
            removed: Solid::empty(),
            common: union(&unchanged),
        };
    }
    let all_prev = union(&prev);
    let all_next = union(&next);
    let nc = union(&next_changed);
    let pc = union(&prev_changed);
    // An unchanged part lies in both versions, so
    //   new − prev = changed(new) − prev,   prev − new = changed(prev) − new,
    //   new ∩ prev = unchanged ∪ (changed(new) ∩ prev).
    let added = if nc.is_empty() {
        Solid::empty()
    } else {
        cut(&nc, &all_prev)
    };
    let removed = if pc.is_empty() {
        Solid::empty()
    } else {
        cut(&pc, &all_next)
    };
    let overlap = if nc.is_empty() {
        Solid::empty()
    } else {
        common(&nc, &all_prev)
    };
    let mut kept = unchanged;
    kept.push(&overlap);
    GeometryDiff {
        added,
        removed,
        common: union(&kept),
    }
}
