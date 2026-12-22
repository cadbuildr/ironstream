//! Part instancing and the cross-compile caches.
//!
//! Two content-hash keys are computed before the walk:
//!
//! - an **operation key** per node: a hash of the node's type, params and the
//!   keys of everything it depends on. Two operations with the same key
//!   produce the same world-placed solid, so an operation whose key was built
//!   by an earlier compile is reused instead of rebuilt.
//! - a **part key** per part: the same hash over the part's sub-DAG, but with
//!   the part's own frame replaced by a placeholder. Two parts with the same
//!   part key are the same shape at different placements (102 identical beads
//!   on a cuff, repeated LEGO bricks). The first is built; the others reuse its
//!   part-local solid moved by their own frame, and their operations are not
//!   built at all.
//!
//! Names, display flags, materials and colours never change geometry, so they
//! are left out of the keys (each part still reports its own name; the viewer
//! reads materials per part).

use crate::dag::{dep_id, each_dep, hash_value, ids_in, CompilerInputDag};
use ironstream::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

pub type Key = u128;

/// Version of the key encoding below. Part of the namespace of the on-disk
/// cache (see [`crate::session`]): bump it when what a key covers changes.
pub const KEY_VERSION: &str = "ik2";

/// Node types whose `name` / `display` dependencies are labels only.
const LABELLED: &[&str] = &["Frame", "Plane", "Sketch", "Part", "PartRoot", "Anchor"];
const LABEL_DEPS: &[&str] = &["name", "display"];
/// Appearance-only node types: one constant key whatever their content.
const APPEARANCE: &[&str] = &["Material", "Color"];

/// Node types that build solids: the work instancing and the caches avoid.
pub const SOLID_OPS: &[&str] = &[
    "Extrusion",
    "Hole",
    "Lathe",
    "Box",
    "Sphere",
    "Cylinder",
    "Cone",
    "Torus",
    "Mirror",
    "Scale",
    "Loft",
    "SurfaceLoft",
    "MultiSectionSweep",
    "Sweep",
    "Shell",
    "Stitch",
    "Thicken",
    "LinearPattern",
    "PolarPattern",
    "MoveBody",
    "BooleanOperation",
];

/// The hash behind every key: SHA-256 over an explicit byte encoding, cut to
/// 128 bits. The same on every build, toolchain and platform, because the keys
/// also name the files of the on-disk cache (`std`'s hashers promise neither).
struct KeyHash(Sha256);

impl KeyHash {
    fn new(what: &str) -> Self {
        let mut h = Self(Sha256::new());
        h.text(what);
        h
    }

    fn count(&mut self, n: usize) {
        self.0.update((n as u64).to_be_bytes());
    }

    fn text(&mut self, s: &str) {
        self.count(s.len());
        self.0.update(s.as_bytes());
    }

    /// Dependency fields: name, then the keys of the nodes it points at.
    fn children(&mut self, children: &[(&str, Vec<Key>)]) {
        self.count(children.len());
        for (field, keys) in children {
            self.text(field);
            self.count(keys.len());
            for k in keys {
                self.0.update(k.to_be_bytes());
            }
        }
    }

    fn finish(self) -> Key {
        let digest = self.0.finalize();
        let mut head = [0u8; 16];
        head.copy_from_slice(&digest[..16]);
        u128::from_be_bytes(head)
    }
}

/// The key of a fixed marker (`<part-frame>`, `<missing>` + id, ...).
fn marker(what: &str, id: &str) -> Key {
    let mut h = KeyHash::new(what);
    h.text(id);
    h.finish()
}

/// Keys of the nodes that hash the same under every part: those that reach no
/// frame (numbers, names, points) and no solid operation. They are most of a
/// DAG, so each is hashed once instead of once per part.
type PlainKeys<'a> = HashMap<&'a str, Key>;

struct Hashing<'a, 'p> {
    input: &'a CompilerInputDag,
    names: &'a HashMap<u32, String>,
    /// The part frame replaced by a placeholder (None: hash absolute).
    part_frame: Option<&'a str>,
    memo: HashMap<&'a str, Key>,
    plain: &'p mut PlainKeys<'a>,
    /// False once the sub-DAG reaches a frame that is not below the part frame.
    relative: bool,
    closure: Vec<&'a str>,
}

impl<'a, 'p> Hashing<'a, 'p> {
    fn new(
        input: &'a CompilerInputDag,
        names: &'a HashMap<u32, String>,
        part_frame: Option<&'a str>,
        plain: &'p mut PlainKeys<'a>,
    ) -> Self {
        Self {
            input,
            names,
            part_frame,
            memo: HashMap::new(),
            plain,
            relative: true,
            closure: Vec::new(),
        }
    }

    fn key(&mut self, id: &'a str) -> Key {
        if Some(id) == self.part_frame {
            return marker("<part-frame>", "");
        }
        if let Some(k) = self.plain.get(id).or_else(|| self.memo.get(id)) {
            return *k;
        }
        let Some(node) = self.input.node(id) else {
            return marker("<missing>", id);
        };
        // provisional entry: breaks (invalid) cycles
        self.memo.insert(id, marker("<cycle>", id));
        self.closure.push(id);
        let tn = self.input.type_name(node, self.names);
        if APPEARANCE.contains(&tn.as_ref()) {
            let k = marker("<appearance>", "");
            self.memo.insert(id, k);
            return k;
        }
        if tn == "Frame" && dep_id(&node.deps, "top_frame").is_none() {
            self.relative = false;
        }
        let labelled = LABELLED.contains(&tn.as_ref());
        let mut children: Vec<(&str, Vec<Key>)> = Vec::new();
        if let Some(obj) = node.deps.as_object() {
            let mut ks: Vec<&String> = obj.keys().collect();
            ks.sort();
            for k in ks {
                if labelled && LABEL_DEPS.contains(&k.as_str()) {
                    continue;
                }
                if !(obj[k].is_string() || obj[k].is_array()) {
                    continue;
                }
                let keys = ids_in(&obj[k]).map(|d| self.key(d)).collect();
                children.push((k, keys));
            }
        }
        let mut h = KeyHash::new("node");
        h.text(&tn);
        hash_value(&node.params, &mut h.0);
        h.children(&children);
        let k = h.finish();
        if tn != "Frame"
            && !SOLID_OPS.contains(&tn.as_ref())
            && each_dep(&node.deps).all(|d| self.plain.contains_key(d))
        {
            self.plain.insert(id, k);
        }
        self.memo.insert(id, k);
        k
    }
}

/// What the walk does with one part.
#[derive(Clone, Copy, Debug)]
pub enum Role {
    /// Build it, then remember its part-local solid under the key.
    Build(Key),
    /// Same shape as a built or cached part: place the cached solid.
    Reuse(Key),
}

#[derive(Default)]
pub struct Plan {
    pub roles: HashMap<String, Role>,
    /// Operation nodes that only reused parts need: never built.
    pub skip: HashSet<String>,
    /// Absolute content key of every solid operation.
    pub op_keys: HashMap<String, Key>,
}

/// `cached` says whether the part-local solid of a part key is at hand (held
/// from an earlier compile, or fetched now from a cache that outlives the
/// process). It is asked at most once per key that is not. `order` is
/// `input.topo_order()`.
pub fn plan(
    input: &CompilerInputDag,
    order: &[&str],
    names: &HashMap<u32, String>,
    cached: &mut dyn FnMut(Key) -> bool,
) -> Plan {
    let mut plan = Plan::default();

    // absolute keys for the operation cache
    let mut plain = PlainKeys::default();
    let mut abs = Hashing::new(input, names, None, &mut plain);
    for &id in order {
        let Some(node) = input.node(id) else { continue };
        if SOLID_OPS.contains(&input.type_name(node, names).as_ref()) {
            let k = abs.key(id);
            plan.op_keys.insert(id.to_string(), k);
        }
    }

    let mut first_built: HashSet<Key> = HashSet::new();
    let mut keep: HashSet<&str> = HashSet::new();
    let mut reused: HashSet<&str> = HashSet::new();
    for &id in order {
        let Some(node) = input.node(id) else { continue };
        let tn = input.type_name(node, names);
        if tn != "Part" && tn != "PartRoot" {
            continue;
        }
        let frame = node.deps.get("frame").and_then(|v| ids_in(v).next());
        let mut h = Hashing::new(input, names, frame, &mut plain);
        let mut children: Vec<(&str, Vec<Key>)> = Vec::new();
        if let Some(obj) = node.deps.as_object() {
            let mut ks: Vec<&String> = obj.keys().collect();
            ks.sort();
            for k in ks {
                if k == "name" || k == "frame" {
                    continue;
                }
                if !(obj[k].is_string() || obj[k].is_array()) {
                    continue;
                }
                let keys = ids_in(&obj[k]).map(|d| h.key(d)).collect();
                children.push((k, keys));
            }
        }
        let mut kh = KeyHash::new("part");
        kh.text(&tn);
        kh.children(&children);
        let key = kh.finish();
        let instanceable = frame.is_some() && h.relative;
        let role = if !instanceable {
            None
        } else if first_built.contains(&key) || cached(key) {
            Some(Role::Reuse(key))
        } else {
            first_built.insert(key);
            Some(Role::Build(key))
        };
        match role {
            Some(Role::Reuse(_)) => reused.extend(h.closure),
            _ => keep.extend(h.closure),
        }
        if let Some(r) = role {
            plan.roles.insert(id.to_string(), r);
        }
    }
    for id in reused {
        if keep.contains(id) {
            continue;
        }
        let Some(node) = input.node(id) else {
            continue;
        };
        if SOLID_OPS.contains(&input.type_name(node, names).as_ref()) {
            plan.skip.insert(id.to_string());
        }
    }
    plan
}

/// Inverse of an affine transform (rigid frames in practice).
pub fn inverse(t: &Trsf) -> Trsf {
    let m = t.m;
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    let d = if det.abs() < 1e-300 { 1.0 } else { 1.0 / det };
    let inv = [
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * d,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * d,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * d,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * d,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * d,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * d,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * d,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * d,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * d,
        ],
    ];
    let tt = t.t;
    let t2 = [
        -(inv[0][0] * tt[0] + inv[0][1] * tt[1] + inv[0][2] * tt[2]),
        -(inv[1][0] * tt[0] + inv[1][1] * tt[1] + inv[1][2] * tt[2]),
        -(inv[2][0] * tt[0] + inv[2][1] * tt[1] + inv[2][2] * tt[2]),
    ];
    Trsf { m: inv, t: t2 }
}
