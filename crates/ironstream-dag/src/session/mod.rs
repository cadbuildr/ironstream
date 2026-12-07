//! A kernel session: builds DAGs to placed part meshes and remembers what it
//! built, in memory for the next build of this process and on disk for the
//! next process.
//!
//! [`crate::Compiler`] already reuses parts and operations between compiles of
//! one process. A session adds what a caller outside the kernel needs to pay
//! for a build only once:
//!
//! - **Parts in their own coordinates.** A build answers with one mesh per
//!   distinct part shape and one placement per part ([`Build`]): 1,000
//!   identical parts are one mesh and 1,000 transforms.
//! - **A cache that outlives the process** ([`store`]). Part meshes are stored
//!   under their part key ([`crate::instance`]), builds under the identity of
//!   their DAG. A part that only moved is not rebuilt, an edit rebuilds the
//!   part it touches, and a new process starts from what the last one built.
//! - **Identity first.** [`Session::lookup`] answers a build from its identity
//!   alone, before any DAG is handed over: a caller that knows the identity of
//!   its DAG (Foundation's root node hash) does not serialise an unchanged
//!   model at all.
//!
//! One build, in order:
//!
//! 1. The same DAG was built before (a stored manifest under its identity):
//!    answer from the manifest and the stored meshes. The kernel is not called.
//! 2. Otherwise walk the DAG. The walk asks this session for every part key
//!    it does not hold; a part found in memory or on disk is placed, not
//!    built. Of several identical new parts one is built and the rest are
//!    placed. Inside a part that has to be rebuilt, operations the previous
//!    build of this session made are reused.
//! 3. Store the new part meshes and the manifest.
//!
//! What a cached part is: its triangle mesh and volume. A part placed from
//! disk has no exact B-rep and no analytic surface hints, so
//! [`Session::step`] always builds without the cache.

pub mod mesh;
pub mod store;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use ironstream::gp::Trsf;
use ironstream::prelude::{MeshParams, Solid};
use sha2::{Digest, Sha256};

use crate::dag::CompilerInputDag;
use crate::instance::{Key as PartKey, KEY_VERSION};
use crate::state::{FlatPatternRef, OpResult, PartResult, State};

pub use mesh::{hex, shape_key, MeshKey, PartMesh};
use mesh::binary_stl;
use store::{Manifest, Store, StoredInstance, DEFAULT_MAX_BYTES};

/// A fingerprint of the kernel sources this crate was built from (`build.rs`).
/// Part of the cache namespace: geometry built by other sources is not found.
pub const KERNEL_FINGERPRINT: &str = env!("IRONSTREAM_SOURCE_FINGERPRINT");
/// Manifests kept in memory (the same DAG built again in this process).
const RECENT_BUILDS: usize = 4;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Directory of the geometry cache; `None` keeps the cache in memory only.
    pub cache_dir: Option<PathBuf>,
    /// Size budget of the cache directory (0: the default, 2 GiB).
    pub max_cache_bytes: u64,
    /// Linear deflection and angular tolerance (radians) of the tessellation;
    /// `None` is the kernel's default.
    pub tolerances: Option<(f64, f64)>,
}

/// One part of the model: which mesh, where.
#[derive(Clone, Debug)]
pub struct Instance {
    /// The part's node id in the DAG that was built.
    pub node_id: String,
    pub name: String,
    /// Index into [`Build::meshes`].
    pub mesh: usize,
    /// Part-local → world, column-major 4×4.
    pub transform: [f64; 16],
}

/// Where a build's time and work went.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub nodes: usize,
    pub parts: usize,
    pub distinct_meshes: usize,
    /// The whole build was answered from a stored manifest (no kernel call).
    pub from_manifest: bool,
    /// Parts the kernel built in this build.
    pub parts_built: usize,
    /// Parts placed from a twin built in this build.
    pub parts_instanced: usize,
    /// Parts placed from the cache (memory or disk).
    pub parts_cached: usize,
    /// Part meshes read from disk for this build.
    pub parts_from_disk: usize,
    pub ops_built: usize,
    pub ops_cached: usize,
    pub ops_skipped: usize,
    /// Microseconds: the DAG's identity (when the caller gave none), the
    /// short-id copy of the DAG, the kernel walk, cache reads and writes, and
    /// the whole build.
    pub identity_us: u64,
    pub compact_us: u64,
    pub kernel_us: u64,
    pub store_us: u64,
    pub total_us: u64,
}

/// The result of a build: distinct part meshes and their placements.
#[derive(Clone, Debug)]
pub struct Build {
    pub meshes: Vec<Arc<PartMesh>>,
    pub instances: Vec<Instance>,
    /// Kernel errors (a feature that failed is skipped; its part shows the rest).
    pub errors: Vec<String>,
    /// Node types the kernel has no handler for.
    pub unsupported: Vec<String>,
    pub stats: Stats,
}

impl Build {
    /// Binary STL of the whole model in world coordinates.
    pub fn stl(&self) -> Vec<u8> {
        binary_stl(
            self.instances
                .iter()
                .map(|i| (&*self.meshes[i.mesh], &i.transform)),
        )
    }

    /// Sum of the part volumes.
    pub fn volume(&self) -> f64 {
        self.instances
            .iter()
            .map(|i| self.meshes[i.mesh].volume)
            .sum()
    }

    pub fn triangles(&self) -> usize {
        self.instances
            .iter()
            .map(|i| self.meshes[i.mesh].tris.len())
            .sum()
    }
}

pub struct Session {
    mesh_params: MeshParams,
    namespace: String,
    store: Option<Store>,
    /// Why the cache on disk is not in use, when one was asked for.
    cache_error: Option<String>,
    // What `crate::Compiler` keeps between compiles.
    part_cache: HashMap<PartKey, Solid>,
    op_cache: HashMap<PartKey, OpResult>,
    flat_cache: HashMap<PartKey, FlatPatternRef>,
    prev_parts: HashSet<PartKey>,
    prev_ops: HashSet<PartKey>,
    /// Part meshes of the last two builds.
    meshes: HashMap<MeshKey, Arc<PartMesh>>,
    prev_meshes: HashSet<MeshKey>,
    recent: Vec<(MeshKey, Arc<Manifest>)>,
}

const IDENTITY: [f64; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn column_major(t: &Trsf) -> [f64; 16] {
    let m = t.m;
    [
        m[0][0], m[1][0], m[2][0], 0.0, m[0][1], m[1][1], m[2][1], 0.0, m[0][2], m[1][2], m[2][2],
        0.0, t.t[0], t.t[1], t.t[2], 1.0,
    ]
}

fn micros(since: Instant) -> u64 {
    since.elapsed().as_micros() as u64
}

fn sha(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p);
    }
    h.finalize().into()
}

/// The cache namespace of a kernel configuration.
pub fn namespace(mesh_params: &MeshParams) -> String {
    let text = format!("is1|{KEY_VERSION}|{KERNEL_FINGERPRINT}|{mesh_params:?}");
    hex(&sha(&[text.as_bytes()]))[..16].to_string()
}

/// The manifest key of a DAG whose identity the caller vouches for.
fn given(identity: &str) -> MeshKey {
    sha(&[b"given", identity.as_bytes()])
}

/// The manifest key of a DAG identified by its own content.
fn computed(input: &CompilerInputDag) -> MeshKey {
    sha(&[b"content", &input.content_key()])
}

fn panic_text(e: Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| e.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

impl Session {
    pub fn new(options: Options) -> Result<Self, String> {
        let mesh_params = match options.tolerances {
            Some((tolerance, angular)) => MeshParams::from_tolerances(tolerance, angular),
            None => MeshParams::default(),
        };
        let namespace = namespace(&mesh_params);
        // A cache directory that cannot be used (read-only home, full disk)
        // costs the cache, not the build.
        let mut cache_error = None;
        let store = options.cache_dir.as_ref().and_then(|dir| {
            let max = if options.max_cache_bytes == 0 {
                DEFAULT_MAX_BYTES
            } else {
                options.max_cache_bytes
            };
            Store::open(dir, &namespace, max)
                .map_err(|e| cache_error = Some(format!("geometry cache {}: {e}", dir.display())))
                .ok()
        });
        Ok(Self {
            mesh_params,
            namespace,
            store,
            cache_error,
            part_cache: HashMap::new(),
            op_cache: HashMap::new(),
            flat_cache: HashMap::new(),
            prev_parts: HashSet::new(),
            prev_ops: HashSet::new(),
            meshes: HashMap::new(),
            prev_meshes: HashSet::new(),
            recent: Vec::new(),
        })
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Why this session keeps its cache in memory only although a directory
    /// was given: it could not be opened, or a write to it failed.
    pub fn cache_error(&self) -> Option<&str> {
        self.cache_error.as_deref()
    }

    /// Write this build to disk. The first failure turns the disk cache off
    /// for the rest of the session: the build itself is done.
    fn persist(&mut self, id: &MeshKey, manifest: &Manifest, meshes: &[Arc<PartMesh>]) {
        let Some(store) = &self.store else { return };
        // Every mesh the manifest names, not only the ones made just now: one
        // made by a build that was not stored is still only in memory.
        let written = meshes
            .iter()
            .filter(|m| !store.has_part(&m.key))
            .try_for_each(|m| store.save_part(m))
            .and_then(|()| store.save_build(id, manifest));
        if let Err(e) = written {
            self.cache_error = Some(format!("geometry cache: {e}"));
            self.store = None;
        }
    }

    /// Forget everything held in memory (the disk cache stays).
    pub fn clear(&mut self) {
        self.part_cache.clear();
        self.op_cache.clear();
        self.flat_cache.clear();
        self.prev_parts.clear();
        self.prev_ops.clear();
        self.meshes.clear();
        self.prev_meshes.clear();
        self.recent.clear();
    }

    fn mesh(&mut self, key: &MeshKey, stats: &mut Stats) -> Option<Arc<PartMesh>> {
        if let Some(m) = self.meshes.get(key) {
            return Some(m.clone());
        }
        let loaded = Arc::new(self.store.as_ref()?.load_part(key)?);
        stats.parts_from_disk += 1;
        self.meshes.insert(*key, loaded.clone());
        Some(loaded)
    }

    fn manifest(&mut self, id: &MeshKey) -> Option<Arc<Manifest>> {
        if let Some((_, m)) = self.recent.iter().find(|(k, _)| k == id) {
            return Some(m.clone());
        }
        self.store.as_ref()?.load_build(id).map(Arc::new)
    }

    fn remember(&mut self, id: MeshKey, manifest: Arc<Manifest>) {
        self.recent.retain(|(k, _)| *k != id);
        self.recent.push((id, manifest));
        if self.recent.len() > RECENT_BUILDS {
            self.recent.remove(0);
        }
    }

    /// Keep the meshes of this build and the one before.
    fn retain_meshes(&mut self, used: HashSet<MeshKey>) {
        let prev = std::mem::take(&mut self.prev_meshes);
        self.meshes
            .retain(|k, _| used.contains(k) || prev.contains(k));
        self.prev_meshes = used;
    }

    fn answer_from(&mut self, id: MeshKey, manifest: Arc<Manifest>, stats: &mut Stats) -> Option<Build> {
        let mut meshes: Vec<Arc<PartMesh>> = Vec::new();
        let mut index: HashMap<MeshKey, usize> = HashMap::new();
        let mut instances = Vec::with_capacity(manifest.instances.len());
        for i in &manifest.instances {
            let at = match index.get(&i.mesh) {
                Some(at) => *at,
                None => {
                    let mesh = self.mesh(&i.mesh, stats)?;
                    meshes.push(mesh);
                    index.insert(i.mesh, meshes.len() - 1);
                    meshes.len() - 1
                }
            };
            instances.push(Instance {
                node_id: i.node_id.clone(),
                name: i.name.clone(),
                mesh: at,
                transform: i.transform,
            });
        }
        stats.from_manifest = true;
        stats.parts = instances.len();
        stats.parts_cached = instances.len();
        stats.distinct_meshes = meshes.len();
        self.retain_meshes(index.into_keys().collect());
        let unsupported = manifest.unsupported.clone();
        self.remember(id, manifest);
        Some(Build {
            meshes,
            instances,
            errors: Vec::new(),
            unsupported,
            stats: stats.clone(),
        })
    }

    /// The build of the DAG `identity` names, when this session or an earlier
    /// process built it: no DAG is needed, and the kernel is not called.
    ///
    /// `identity` is the caller's word that it changes whenever the DAG does
    /// (Foundation: the root node id, a hash of the whole DAG).
    pub fn lookup(&mut self, identity: &str) -> Option<Build> {
        let started = Instant::now();
        let id = given(identity);
        let manifest = self.manifest(&id)?;
        let mut stats = Stats::default();
        let mut build = self.answer_from(id, manifest, &mut stats)?;
        build.stats.store_us = micros(started);
        build.stats.total_us = build.stats.store_us;
        Some(build)
    }

    /// One kernel walk over `dag` with this session's caches.
    fn walk(&mut self, dag: &CompilerInputDag, stats: &mut Stats) -> Result<State, String> {
        let mut state = State::new();
        state.mesh_params = self.mesh_params;
        state.part_cache = std::mem::take(&mut self.part_cache);
        state.op_cache = std::mem::take(&mut self.op_cache);
        state.flat_cache = std::mem::take(&mut self.flat_cache);

        // Part shapes the walk does not hold: from the meshes of the last
        // builds, then from disk.
        let from_disk: Rc<RefCell<Vec<Arc<PartMesh>>>> = Rc::default();
        let held = self.meshes.clone();
        let store = self.store.clone();
        let read = from_disk.clone();
        state.part_source = Some(Box::new(move |key: PartKey| {
            let mesh_key = shape_key(key);
            if let Some(mesh) = held.get(&mesh_key) {
                return Some(mesh.to_solid());
            }
            let mesh = Arc::new(store.as_ref()?.load_part(&mesh_key)?);
            if mesh.part_key != key {
                return None;
            }
            let solid = mesh.to_solid();
            read.borrow_mut().push(mesh);
            Some(solid)
        }));

        let started = Instant::now();
        let walked = catch_unwind(AssertUnwindSafe(|| {
            crate::nodes::compile(dag, &mut state);
            state.part_source = None;
            state
        }));
        stats.kernel_us = micros(started);
        let mut state = match walked {
            Ok(state) => state,
            Err(e) => {
                // The caches went with the walk: start clean.
                self.clear();
                return Err(format!("the kernel panicked: {}", panic_text(e)));
            }
        };
        for mesh in from_disk.take() {
            stats.parts_from_disk += 1;
            self.meshes.insert(mesh.key, mesh);
        }

        // Keep what this build and the one before used: an edit and its undo
        // both stay cached, and memory follows the model.
        let used_parts = std::mem::take(&mut state.used_parts);
        let used_ops = std::mem::take(&mut state.used_ops);
        self.part_cache = std::mem::take(&mut state.part_cache);
        self.part_cache
            .retain(|k, _| used_parts.contains(k) || self.prev_parts.contains(k));
        self.op_cache = std::mem::take(&mut state.op_cache);
        self.op_cache
            .retain(|k, _| used_ops.contains(k) || self.prev_ops.contains(k));
        self.flat_cache = std::mem::take(&mut state.flat_cache);
        let parts_kept = &self.part_cache;
        self.flat_cache.retain(|k, _| parts_kept.contains_key(k));
        self.prev_parts = used_parts;
        self.prev_ops = used_ops;
        stats.parts_built = state.stats.parts_built;
        stats.parts_instanced = state.stats.parts_instanced;
        stats.parts_cached = state.stats.parts_cached;
        stats.ops_built = state.stats.ops_built;
        stats.ops_cached = state.stats.ops_cached;
        stats.ops_skipped = state.stats.ops_skipped;
        Ok(state)
    }

    /// Build the DAG.
    ///
    /// `identity`: see [`Session::lookup`]. Without one, the DAG is identified
    /// by its content ([`CompilerInputDag::content_key`]).
    pub fn build(&mut self, input: &CompilerInputDag, identity: Option<&str>) -> Result<Build, String> {
        let started = Instant::now();
        let mut stats = Stats {
            nodes: input.dag.len(),
            ..Stats::default()
        };

        let t = Instant::now();
        let id = match identity {
            Some(identity) => given(identity),
            None => computed(input),
        };
        stats.identity_us = micros(t);

        // The same DAG, built before.
        let t = Instant::now();
        if let Some(manifest) = self.manifest(&id) {
            if let Some(mut build) = self.answer_from(id, manifest, &mut stats) {
                build.stats.store_us = micros(t);
                build.stats.total_us = micros(started);
                return Ok(build);
            }
            stats = Stats {
                nodes: input.dag.len(),
                identity_us: stats.identity_us,
                ..Stats::default()
            };
        }
        stats.store_us = micros(t);

        let t = Instant::now();
        let compact = input.compact();
        stats.compact_us = micros(t);
        let dag = compact.as_ref().map_or(input, |c| &c.dag);
        let caller_id = |short: &str| -> String {
            compact
                .as_ref()
                .map_or(short, |c| c.caller_id(short))
                .to_string()
        };

        let state = self.walk(dag, &mut stats)?;

        // Collect: one mesh per distinct shape, one instance per part.
        let t = Instant::now();
        let mut meshes: Vec<Arc<PartMesh>> = Vec::new();
        let mut index: HashMap<MeshKey, usize> = HashMap::new();
        let mut instances = Vec::with_capacity(state.part_order.len());
        for short in &state.part_order {
            let Some(part) = state.parts.get(short) else {
                continue;
            };
            let node_id = caller_id(&part.node_id);
            let shared = part.instance.as_ref().and_then(|inst| {
                let key = PartKey::from_str_radix(&inst.key, 16).ok()?;
                Some((key, column_major(&inst.placement)))
            });
            let (mesh, transform) = match shared {
                Some((part_key, transform)) => {
                    let key = shape_key(part_key);
                    let mesh = match self.meshes.get(&key) {
                        Some(m) => m.clone(),
                        None => {
                            let Some(local) = self.part_cache.get(&part_key) else {
                                return Err(format!(
                                    "the kernel placed part {node_id} from a shape it does not hold"
                                ));
                            };
                            let m = Arc::new(PartMesh::from_solid(key, part_key, local));
                            self.meshes.insert(key, m.clone());
                            m
                        }
                    };
                    (mesh, transform)
                }
                None => {
                    // Not an instance: its mesh is in world coordinates and
                    // belongs to this DAG only.
                    let key = sha(&[b"world", &id, node_id.as_bytes()]);
                    let m = Arc::new(PartMesh::from_solid(key, 0, &part.solid));
                    self.meshes.insert(key, m.clone());
                    (m, IDENTITY)
                }
            };
            let at = *index.entry(mesh.key).or_insert_with(|| {
                meshes.push(mesh.clone());
                meshes.len() - 1
            });
            // A part without a name is called after its node: the caller's.
            let name = if part.name == format!("part_{}", part.node_id) {
                format!("part_{node_id}")
            } else {
                part.name.clone()
            };
            instances.push(Instance {
                node_id,
                name,
                mesh: at,
                transform,
            });
        }
        stats.parts = instances.len();
        stats.distinct_meshes = meshes.len();
        self.retain_meshes(index.keys().copied().collect());

        // A build with errors may hold half-built parts. It is not stored, and
        // nothing of it is kept: a part or an operation left in the caches
        // would be placed by the next build without its error.
        let errors: Vec<String> = state
            .errors
            .iter()
            .map(|e| compact.as_ref().map_or_else(|| e.clone(), |c| c.caller_text(e)))
            .collect();
        if !errors.is_empty() {
            self.clear();
        } else {
            let manifest = Arc::new(Manifest {
                instances: instances
                    .iter()
                    .map(|i| StoredInstance {
                        node_id: i.node_id.clone(),
                        name: i.name.clone(),
                        mesh: meshes[i.mesh].key,
                        transform: i.transform,
                    })
                    .collect(),
                unsupported: state.unsupported.clone(),
            });
            self.persist(&id, &manifest, &meshes);
            self.remember(id, manifest);
        }
        stats.store_us += micros(t);
        stats.total_us = micros(started);
        Ok(Build {
            meshes,
            instances,
            errors,
            unsupported: state.unsupported,
            stats,
        })
    }

    /// AP214 STEP of the whole model, one solid per part. Always a fresh
    /// kernel walk without caches: cached parts have no exact faces.
    pub fn step(&self, input: &CompilerInputDag, name: &str) -> Result<String, String> {
        let mesh_params = self.mesh_params;
        let result = catch_unwind(AssertUnwindSafe(|| crate::compile(input, mesh_params)))
            .map_err(|e| format!("the kernel panicked: {}", panic_text(e)))?;
        if result.parts.is_empty() {
            return Err(match result.errors.first() {
                Some(e) => format!("the kernel built no part: {e}"),
                None => "the kernel built no part".to_string(),
            });
        }
        let parts: Vec<&PartResult> = result.parts.iter().collect();
        Ok(crate::parts_step(&parts, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_follows_the_tessellation() {
        let a = namespace(&MeshParams::default());
        let b = namespace(&MeshParams::from_tolerances(0.01, 0.2));
        assert_eq!(a.len(), 16);
        assert_ne!(a, b);
        assert_eq!(a, namespace(&MeshParams::default()));
    }

    #[test]
    fn the_fingerprint_names_the_sources() {
        assert_eq!(KERNEL_FINGERPRINT.len(), 32);
        assert!(KERNEL_FINGERPRINT.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn a_given_identity_and_a_content_key_never_meet() {
        let dag = CompilerInputDag::from_json(r#"{"DAG":{},"rootNodeId":"r"}"#).unwrap();
        let content = hex(&dag.content_key());
        assert_ne!(given(&content), computed(&dag));
    }
}
