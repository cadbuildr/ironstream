//! Deserialization of a CADbuildr foundation DAG (the `CompilerInputDAG` wire
//! format) and topological ordering.
//!
//! The DAG is the kernel-agnostic representation produced by the foundation
//! (`show_dag(...)` on the Python side, `CompilerInputDAG` on the TS side).
//! Node type IDs are **per-DAG** — defined by `serializableNodes` — so we
//! always dispatch on the type *name*, exactly like the replicad and truck
//! adapters do.

use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

/// One DAG node: a numeric type tag, literal params, and dependency edges.
#[derive(Debug, Clone, Deserialize)]
pub struct DagNode {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub type_id: u32,
    #[serde(default)]
    pub deps: serde_json::Value,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// The full compiler input DAG. Mirrors `@buildr/dag-utils::CompilerInputDAG`.
/// `rootNodeId` (TS) and `root_id` (older Python) are both accepted.
#[derive(Debug, Clone, Deserialize)]
pub struct CompilerInputDag {
    #[serde(rename = "DAG")]
    pub dag: BTreeMap<String, DagNode>,
    #[serde(rename = "rootNodeId", alias = "root_id", default)]
    pub root_node_id: String,
    #[serde(rename = "serializableNodes", default)]
    pub serializable_nodes: BTreeMap<String, u32>,
    #[serde(default)]
    pub version: Option<String>,
}

impl CompilerInputDag {
    pub fn from_json(s: &str) -> Result<Self, String> {
        serde_json::from_str(s).map_err(|e| format!("DAG parse error: {e}"))
    }

    pub fn node(&self, id: &str) -> Option<&DagNode> {
        self.dag.get(id)
    }

    /// Inverse of `serializableNodes`: type id -> type name.
    pub fn type_names(&self) -> HashMap<u32, String> {
        self.serializable_nodes
            .iter()
            .map(|(name, id)| (*id, name.clone()))
            .collect()
    }

    pub fn type_name_of(&self, node: &DagNode, names: &HashMap<u32, String>) -> String {
        self.type_name(node, names).into_owned()
    }

    /// [`Self::type_name_of`] without a copy (a big DAG asks per node).
    pub fn type_name<'a>(&self, node: &DagNode, names: &'a HashMap<u32, String>) -> Cow<'a, str> {
        match names.get(&node.type_id) {
            Some(name) => Cow::Borrowed(name),
            None => Cow::Owned(format!("<type {}>", node.type_id)),
        }
    }

    /// Dependency-first ordering (children before parents) via DFS post-order.
    /// Cycles are broken defensively (a node is emitted at most once).
    pub fn topo_order(&self) -> Vec<&str> {
        let mut visited: HashSet<&str> = HashSet::with_capacity(self.dag.len());
        let mut on_stack: HashSet<&str> = HashSet::new();
        let mut order: Vec<&str> = Vec::with_capacity(self.dag.len());

        // Iterative post-order DFS to avoid recursion limits on big DAGs.
        // Every node is a root, so disconnected params still get processed.
        let root = self.dag.get_key_value(&self.root_node_id);
        let roots = root.into_iter().chain(&self.dag);
        let mut stack: Vec<(&str, bool)> = Vec::new();
        for (root, _) in roots {
            if visited.contains(root.as_str()) {
                continue;
            }
            stack.push((root, false));
            while let Some((id, processed)) = stack.pop() {
                if processed {
                    on_stack.remove(id);
                    if visited.insert(id) {
                        order.push(id);
                    }
                    continue;
                }
                if visited.contains(id) || on_stack.contains(id) {
                    continue;
                }
                on_stack.insert(id);
                stack.push((id, true));
                if let Some(node) = self.dag.get(id) {
                    for dep in each_dep(&node.deps) {
                        if !visited.contains(dep) && !on_stack.contains(dep) {
                            stack.push((dep, false));
                        }
                    }
                }
            }
        }
        order
    }
}

/// The node ids one `deps` value points at: `"id"` or `["id", ...]`.
pub fn ids_in(value: &serde_json::Value) -> impl Iterator<Item = &str> {
    let (one, many) = match value {
        serde_json::Value::Array(a) => (None, a.as_slice()),
        v => (v.as_str(), [].as_slice()),
    };
    one.into_iter()
        .chain(many.iter().filter_map(|v| v.as_str()))
}

/// Every node id a `deps` object points at, in field order.
pub fn each_dep(deps: &serde_json::Value) -> impl Iterator<Item = &str> {
    deps.as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .flat_map(ids_in)
}

/// Collect all dependency node-ids referenced by a `deps` JSON object
/// (handles both `"k": "id"` and `"k": ["id", ...]` shapes).
pub fn dep_ids_all(deps: &serde_json::Value) -> Vec<String> {
    each_dep(deps).map(String::from).collect()
}

/// Single dependency id for `key`, if present and scalar (or first of array).
pub fn dep_id(deps: &serde_json::Value, key: &str) -> Option<String> {
    match deps.get(key) {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Array(a)) => a.first().and_then(|e| e.as_str()).map(String::from),
        _ => None,
    }
}

/// All dependency ids for an array-valued `key`.
pub fn dep_ids(deps: &serde_json::Value, key: &str) -> Vec<String> {
    match deps.get(key) {
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|e| e.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

/// Feed `v` to `h` in a canonical form: object keys in byte order, and a
/// number by its value (`2` and `2.0` are the same number), so two DAGs that
/// differ only in key order or number spelling hash alike.
pub fn hash_value(v: &serde_json::Value, h: &mut sha2::Sha256) {
    use serde_json::Value;
    use sha2::Digest;
    fn text(h: &mut sha2::Sha256, s: &str) {
        h.update((s.len() as u64).to_be_bytes());
        h.update(s.as_bytes());
    }
    match v {
        Value::Null => h.update([0u8]),
        Value::Bool(false) => h.update([1u8]),
        Value::Bool(true) => h.update([2u8]),
        Value::Number(n) => {
            // An integer a double cannot hold keeps its digits.
            let exact = n.is_f64()
                || n.as_i64().is_some_and(|i| i.unsigned_abs() <= 1 << 53)
                || n.as_u64().is_some_and(|u| u <= 1 << 53);
            match n.as_f64() {
                Some(x) if exact => {
                    h.update([3u8]);
                    h.update((if x == 0.0 { 0.0 } else { x }).to_bits().to_be_bytes());
                }
                _ => {
                    h.update([7u8]);
                    text(h, &n.to_string());
                }
            }
        }
        Value::String(s) => {
            h.update([4u8]);
            text(h, s);
        }
        Value::Array(items) => {
            h.update([5u8]);
            h.update((items.len() as u64).to_be_bytes());
            for item in items {
                hash_value(item, h);
            }
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            h.update([6u8]);
            h.update((keys.len() as u64).to_be_bytes());
            for k in keys {
                text(h, k);
                hash_value(&map[k], h);
            }
        }
    }
}

/// Dependency field that stamps a node with the library it came from:
/// provenance, not geometry. No handler reads it.
pub const LIBRARY_DEP: &str = "library";

/// A DAG under short node ids, and the way back to the caller's ids.
pub struct Compact {
    pub dag: CompilerInputDag,
    /// Short id `n<i>` → caller id, by index.
    pub ids: Vec<String>,
}

impl Compact {
    /// The caller's id of node `short` (`short` itself when it is not ours).
    pub fn caller_id<'a>(&'a self, short: &'a str) -> &'a str {
        short
            .strip_prefix('n')
            .and_then(|i| i.parse::<usize>().ok())
            .and_then(|i| self.ids.get(i))
            .map_or(short, String::as_str)
    }

    /// `text` with every short id in it replaced by the caller's: the kernel
    /// names nodes in its error messages.
    pub fn caller_text(&self, text: &str) -> String {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while !rest.is_empty() {
            let end = rest.find(|c: char| !word(c)).unwrap_or(rest.len());
            if end == 0 {
                let c = rest.chars().next().expect("rest is not empty");
                out.push(c);
                rest = &rest[c.len_utf8()..];
            } else {
                // `n12`, or the default name of a part: `part_n12`.
                let token = &rest[..end];
                match token.strip_prefix("part_") {
                    Some(id) if self.caller_id(id) != id => {
                        out.push_str("part_");
                        out.push_str(self.caller_id(id));
                    }
                    _ => out.push_str(self.caller_id(token)),
                }
                rest = &rest[end..];
            }
        }
        out
    }
}

impl CompilerInputDag {
    /// SHA-256 over everything in the DAG (the root, and every node's id, type
    /// name, params and deps), in a canonical form. Two DAGs with the same key
    /// build to the same parts under the same node ids.
    pub fn content_key(&self) -> [u8; 32] {
        use sha2::Digest;
        let names = self.type_names();
        let mut h = sha2::Sha256::new();
        let text = |h: &mut sha2::Sha256, s: &str| {
            h.update((s.len() as u64).to_be_bytes());
            h.update(s.as_bytes());
        };
        text(&mut h, "ironstream-dag content");
        text(&mut h, &self.root_node_id);
        h.update((self.dag.len() as u64).to_be_bytes());
        for (id, node) in &self.dag {
            text(&mut h, id);
            text(&mut h, &self.type_name_of(node, &names));
            hash_value(&node.params, &mut h);
            hash_value(&node.deps, &mut h);
        }
        h.finalize().into()
    }

    /// The nodes reachable from the root, under short ids (`n0` is the root)
    /// and without `library` stamps. The walk keys many maps by node id; the
    /// 64-character hashes Foundation uses as ids would be hashed and cloned
    /// at every lookup. `None` when the DAG has no root node.
    pub fn compact(&self) -> Option<Compact> {
        self.dag.get(&self.root_node_id)?;
        let kept = |node: &'_ DagNode| -> Vec<(String, serde_json::Value)> {
            node.deps
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| k.as_str() != LIBRARY_DEP)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        fn refs<'a>(
            v: &'a serde_json::Value,
            dag: &'a BTreeMap<String, DagNode>,
            out: &mut Vec<&'a str>,
        ) {
            match v {
                serde_json::Value::String(s) => {
                    if let Some((id, _)) = dag.get_key_value(s) {
                        out.push(id);
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|x| refs(x, dag, out)),
                _ => {}
            }
        }

        // Reachable nodes, depth first from the root.
        let mut index: HashMap<&str, usize> = HashMap::with_capacity(self.dag.len());
        let mut order: Vec<&str> = Vec::with_capacity(self.dag.len());
        let mut stack: Vec<&str> = vec![self.dag.get_key_value(&self.root_node_id)?.0];
        while let Some(id) = stack.pop() {
            if index.contains_key(id) {
                continue;
            }
            index.insert(id, order.len());
            order.push(id);
            let node = &self.dag[id];
            let mut children = Vec::new();
            if let Some(deps) = node.deps.as_object() {
                for (k, v) in deps {
                    if k != LIBRARY_DEP {
                        refs(v, &self.dag, &mut children);
                    }
                }
            }
            stack.extend(children.into_iter().rev());
        }

        fn renamed(v: serde_json::Value, index: &HashMap<&str, usize>) -> serde_json::Value {
            match v {
                serde_json::Value::String(s) => match index.get(s.as_str()) {
                    Some(i) => serde_json::Value::String(format!("n{i}")),
                    None => serde_json::Value::String(s),
                },
                serde_json::Value::Array(items) => {
                    serde_json::Value::Array(items.into_iter().map(|x| renamed(x, index)).collect())
                }
                other => other,
            }
        }

        let names = self.type_names();
        let mut dag = BTreeMap::new();
        let mut serializable_nodes = BTreeMap::new();
        for (i, id) in order.iter().enumerate() {
            let node = &self.dag[*id];
            if let Some(name) = names.get(&node.type_id) {
                serializable_nodes.insert(name.clone(), node.type_id);
            }
            let deps: serde_json::Map<String, serde_json::Value> = kept(node)
                .into_iter()
                .map(|(k, v)| (k, renamed(v, &index)))
                .collect();
            dag.insert(
                format!("n{i}"),
                DagNode {
                    id: None,
                    type_id: node.type_id,
                    deps: serde_json::Value::Object(deps),
                    params: node.params.clone(),
                },
            );
        }
        Some(Compact {
            dag: CompilerInputDag {
                dag,
                root_node_id: "n0".to_string(),
                serializable_nodes,
                version: self.version.clone(),
            },
            ids: order.into_iter().map(String::from).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    fn hashed(json: &str) -> Vec<u8> {
        let mut h = sha2::Sha256::new();
        hash_value(&serde_json::from_str(json).unwrap(), &mut h);
        h.finalize().to_vec()
    }

    #[test]
    fn a_number_hashes_by_value_and_a_big_integer_by_its_digits() {
        assert_eq!(hashed("2"), hashed("2.0"));
        assert_eq!(hashed("0"), hashed("-0.0"));
        assert_ne!(hashed("2"), hashed("2.5"));
        // 2^53 + 1 is not a double: it must not hash as 2^53
        assert_ne!(hashed("9007199254740993"), hashed("9007199254740992"));
        assert_ne!(hashed("-9007199254740993"), hashed("-9007199254740992"));
        assert_eq!(hashed("9007199254740992"), hashed("9007199254740992.0"));
    }

    #[test]
    fn errors_come_back_under_the_callers_ids() {
        let input = CompilerInputDag::from_json(
            r#"{"rootNodeId":"root","serializableNodes":{"A":0},"DAG":{
                "root":{"type":0,"params":{},"deps":{"child":"long-id-of-the-child"}},
                "long-id-of-the-child":{"type":0,"params":{},"deps":{}}}}"#,
        )
        .unwrap();
        let compact = input.compact().unwrap();
        assert_eq!(compact.caller_id("n1"), "long-id-of-the-child");
        assert_eq!(
            compact.caller_text("Extrusion#n1: shape n0 unresolved (in part part_n1, n=3, n7)"),
            "Extrusion#long-id-of-the-child: shape root unresolved (in part part_long-id-of-the-child, n=3, n7)"
        );
    }
}
