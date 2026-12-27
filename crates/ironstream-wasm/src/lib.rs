//! # ironstream-wasm
//!
//! Browser surface of the IronStream kernel: takes a serialized CADbuildr
//! foundation DAG (JSON) and returns tessellated parts ready for three.js
//! (`positions` as a flat f32 array, `indices` as a flat u32 array).
//!
//! Two entry points:
//!
//! - [`compile`]: one-shot, stateless (what the kernel benchmark drives).
//! - [`Kernel`]: a long-lived compiler for a viewer worker. It keeps a
//!   content-hash cache of operations and parts between compiles, so a
//!   parameter edit rebuilds only what the edit changed; identical parts are
//!   built once and reported as instances (`instanceKey` + `placement`), so a
//!   viewer can upload one mesh per key; and it exports STL / STEP per part
//!   from the last compile.

use ironstream::prelude::MeshParams;
use ironstream_dag::{CompileResult, Compiler};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsPart {
    pub name: String,
    /// Flat vertex positions: [x0, y0, z0, x1, y1, z1, ...] (world). Empty
    /// for an instanced part when the compile asked for `instanced` output.
    pub positions: Vec<f32>,
    /// Flat triangle indices: [i0, j0, k0, i1, j1, k1, ...]
    pub indices: Vec<u32>,
    /// Exact volume (divergence theorem), independent of tessellation density.
    pub volume: f64,
    /// Parts with the same key are the same shape (see `meshes`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_key: Option<String>,
    /// Part-local -> world, a column-major 4x4 (three.js `Matrix4.fromArray`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<Vec<f64>>,
}

#[derive(Serialize)]
pub struct JsMesh {
    pub positions: Vec<f32>,
    pub indices: Vec<u32>,
}

#[derive(Serialize)]
pub struct JsStats {
    pub parts_built: usize,
    pub parts_instanced: usize,
    pub parts_cached: usize,
    pub ops_built: usize,
    pub ops_cached: usize,
    pub ops_skipped: usize,
}

#[derive(Serialize)]
pub struct JsCompileResult {
    pub parts: Vec<JsPart>,
    pub errors: Vec<String>,
    pub unsupported: Vec<String>,
    /// Part-local mesh per instance key (only with `instanced` output).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub meshes: std::collections::BTreeMap<String, JsMesh>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<JsStats>,
}

/// Compile options (all optional).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CompileOptions {
    /// Send each instanced shape once in `meshes` and leave the instanced
    /// parts' own positions empty.
    pub instanced: bool,
}

/// Mesh options (all optional; defaults match the OCCT kernel's look).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MeshOptions {
    pub circle_segments: Option<usize>,
    pub min_edge: Option<f64>,
    /// OCCT-style linear deflection (the viewer's `meshConfig.tolerance`).
    pub tolerance: Option<f64>,
    /// OCCT-style angular deflection in radians (`meshConfig.angularTolerance`).
    pub angular_tolerance: Option<f64>,
}

/// Surface Rust panics as readable console errors instead of `unreachable`.
#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

fn mesh_arrays(m: &ironstream::mesh::TriMesh) -> (Vec<f32>, Vec<u32>) {
    (
        m.verts
            .iter()
            .flat_map(|v| [v.x as f32, v.y as f32, v.z as f32])
            .collect(),
        m.tris.iter().flat_map(|t| t.map(|i| i as u32)).collect(),
    )
}

fn column_major(t: &ironstream::gp::Trsf) -> Vec<f64> {
    let m = t.m;
    vec![
        m[0][0], m[1][0], m[2][0], 0.0, m[0][1], m[1][1], m[2][1], 0.0, m[0][2], m[1][2], m[2][2],
        0.0, t.t[0], t.t[1], t.t[2], 1.0,
    ]
}

fn to_js(
    result: &CompileResult,
    compiler: Option<&Compiler>,
    opts: &CompileOptions,
) -> JsCompileResult {
    let mut meshes = std::collections::BTreeMap::new();
    let parts = result
        .parts
        .iter()
        .map(|part| {
            let inst = part.instance.as_ref();
            let shared = opts.instanced
                && inst.is_some()
                && compiler
                    .and_then(|c| c.part_local(&inst.unwrap().key))
                    .is_some();
            let (positions, indices) = if shared {
                let key = &inst.unwrap().key;
                if !meshes.contains_key(key) {
                    let local = compiler.unwrap().part_local(key).unwrap();
                    let (positions, indices) = mesh_arrays(local.mesh());
                    meshes.insert(key.clone(), JsMesh { positions, indices });
                }
                (Vec::new(), Vec::new())
            } else {
                mesh_arrays(part.solid.mesh())
            };
            JsPart {
                name: part.name.clone(),
                positions,
                indices,
                volume: part.solid.volume(),
                instance_key: inst.map(|i| i.key.clone()),
                placement: inst.map(|i| column_major(&i.placement)),
            }
        })
        .collect();
    let s = &result.stats;
    JsCompileResult {
        parts,
        errors: result.errors.clone(),
        unsupported: result.unsupported.clone(),
        meshes,
        stats: Some(JsStats {
            parts_built: s.parts_built,
            parts_instanced: s.parts_instanced,
            parts_cached: s.parts_cached,
            ops_built: s.ops_built,
            ops_cached: s.ops_cached,
            ops_skipped: s.ops_skipped,
        }),
    }
}

fn js_err(e: impl ToString) -> JsValue {
    JsValue::from_str(&e.to_string())
}

/// Compile a foundation DAG JSON string into tessellated parts (stateless).
#[wasm_bindgen]
pub fn compile(dag_json: &str) -> Result<JsValue, JsValue> {
    let result = ironstream_dag::compile_json(dag_json).map_err(|e| JsValue::from_str(&e))?;
    let js = to_js(&result, None, &CompileOptions::default());
    serde_wasm_bindgen::to_value(&js).map_err(js_err)
}

/// A long-lived compiler with caches, instancing and export (the adapter
/// contract of cadbuildr/monorepo#1248).
///
/// `compile(dagJson)` returns
/// `{ meshes: [{ key, positions, indices, volume, reused }],
///    instances: [{ name, node_id, mesh_key, transform }],
///    errors, unsupported, cache: { hits, misses, bytes },
///    construction: { frames, planes, sketches } }`:
/// one part-local mesh per key (a key is the content hash of a part's
/// sub-DAG, frame excluded, so it is stable across compiles and always meshes
/// the same), one instance per part with its local -> world `transform`
/// (16 floats, column-major). A mesh whose key was in the previous result is
/// sent as `reused: true` without arrays. `construction` is what a viewer
/// draws besides the meshes (see `construction_js`).
#[wasm_bindgen]
pub struct Kernel {
    compiler: Compiler,
    last: Option<CompileResult>,
    sent: std::collections::HashSet<String>,
    /// Mesh key of the last compile -> index of a part that has that mesh
    /// (for `mesh_topology` on non-instanced keys).
    mesh_parts: std::collections::HashMap<String, usize>,
    /// Feature histories for `pick_feature`, per part, for one DAG (by hash).
    picks: Option<(
        u64,
        std::collections::HashMap<String, Option<ironstream_dag::pick::FeatureHistory>>,
    )>,
}

#[wasm_bindgen]
impl Kernel {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Kernel {
        Kernel {
            compiler: Compiler::new(MeshParams::default()),
            last: None,
            sent: Default::default(),
            mesh_parts: Default::default(),
            picks: None,
        }
    }

    /// `{ circleSegments?, minEdge?, tolerance?, angularTolerance? }`.
    /// `tolerance` / `angularTolerance` are OCCT's mesh deflections (what the
    /// viewer's `meshConfig` carries, see `MeshParams::from_tolerances`);
    /// `circleSegments` / `minEdge` override what they derive. Nothing (or
    /// `{}`) restores the default. Changing them clears the caches.
    #[wasm_bindgen(js_name = setMeshOptions)]
    pub fn set_mesh_options(&mut self, options: JsValue) -> Result<(), JsValue> {
        let o: MeshOptions = if options.is_undefined() || options.is_null() {
            MeshOptions::default()
        } else {
            serde_wasm_bindgen::from_value(options).map_err(js_err)?
        };
        let mut mp = if o.tolerance.is_some() || o.angular_tolerance.is_some() {
            MeshParams::from_tolerances(
                o.tolerance.unwrap_or(0.0),
                o.angular_tolerance.unwrap_or(0.0),
            )
        } else {
            MeshParams::default()
        };
        if let Some(n) = o.circle_segments {
            mp.circle_segments = n.max(8);
            mp.lat_segments = (n / 2).max(4);
        }
        if let Some(e) = o.min_edge {
            mp.min_edge = e.max(0.0);
        }
        self.compiler.set_mesh_params(mp);
        self.sent.clear();
        Ok(())
    }

    /// `on_batch`, when given, is called during the compile with the parts
    /// finished since the last call:
    /// `{ meshes: [{ key, positions, indices, volume, reused, topology }],
    ///    instances: [...] }`, the shapes of the result's own (`topology` as
    /// `mesh_topology` returns it; absent on a `reused` mesh). Batches come at
    /// least `interval_ms` apart (default 250), counted from the start of the
    /// compile, so a quick compile has none. The parts after the last batch
    /// only come with the result, which always lists every mesh and instance;
    /// a mesh that was in a batch is `reused` there. The order of the
    /// instances is the same in both. The kernel is busy during the call: it
    /// must not be called back. A callback that throws gets no more batches, and
    /// the result sends the meshes of that batch again.
    pub fn compile(
        &mut self,
        dag_json: &str,
        on_batch: Option<js_sys::Function>,
        interval_ms: Option<f64>,
    ) -> Result<JsValue, JsValue> {
        use js_sys::{Array, Object};
        let mut batches = on_batch.map(|f| Batches::new(f, interval_ms.unwrap_or(250.0)));
        let input = ironstream_dag::dag::CompilerInputDag::from_json(dag_json).map_err(js_err)?;
        let sent = &self.sent;
        let result = self.compiler.compile_with(&input, &mut |progress| {
            if let Some(b) = batches.as_mut() {
                b.offer(&progress, sent);
            }
        });
        if let Some(b) = batches {
            self.sent.extend(b.sent);
        }
        let meshes = Array::new();
        let instances = Array::new();
        let mut emitted: std::collections::HashSet<String> = Default::default();
        self.mesh_parts.clear();
        self.picks = None;
        for (part_index, part) in result.parts.iter().enumerate() {
            let local = part
                .instance
                .as_ref()
                .and_then(|i| self.compiler.part_local(&i.key));
            let placed = placed_mesh(part, local);
            self.mesh_parts
                .entry(placed.key.clone())
                .or_insert(part_index);
            if emitted.insert(placed.key.clone()) {
                meshes.push(&mesh_js(&placed, self.sent.contains(&placed.key))?.into());
            }
            instances.push(&instance_js(part, &placed)?.into());
        }
        self.sent = emitted;
        let out = Object::new();
        set(&out, "meshes", &meshes)?;
        set(&out, "instances", &instances)?;
        let strs = |v: &[String]| v.iter().map(|s| JsValue::from_str(s)).collect::<Array>();
        set(&out, "errors", &strs(&result.errors).into())?;
        set(&out, "unsupported", &strs(&result.unsupported).into())?;
        let s = &result.stats;
        let cache = Object::new();
        set(
            &cache,
            "hits",
            &JsValue::from_f64((s.parts_cached + s.parts_instanced) as f64),
        )?;
        set(&cache, "misses", &JsValue::from_f64(s.parts_built as f64))?;
        set(
            &cache,
            "bytes",
            &JsValue::from_f64(self.compiler.cache_bytes() as f64),
        )?;
        set(&cache, "ops_built", &JsValue::from_f64(s.ops_built as f64))?;
        set(
            &cache,
            "ops_cached",
            &JsValue::from_f64(s.ops_cached as f64),
        )?;
        set(&out, "cache", &cache)?;
        set(
            &out,
            "construction",
            &construction_js(&result.construction)?,
        )?;
        self.last = Some(result);
        Ok(out.into())
    }

    /// AP214 STEP of the given instances (Part node ids) of the last compile,
    /// one solid each; an empty list exports the whole model. No recompile.
    pub fn export_step(&self, node_ids: Vec<String>) -> Result<String, JsValue> {
        let r = self
            .last
            .as_ref()
            .ok_or_else(|| js_err("nothing compiled yet"))?;
        let parts: Vec<&ironstream_dag::state::PartResult> = r
            .parts
            .iter()
            .filter(|p| node_ids.is_empty() || node_ids.contains(&p.node_id))
            .collect();
        if parts.is_empty() {
            return Err(js_err("no matching parts"));
        }
        let name = if parts.len() == 1 {
            parts[0].name.clone()
        } else {
            "model".to_string()
        };
        Ok(ironstream_dag::parts_step(&parts, &name))
    }

    /// Binary STL of the given instances (empty = whole model).
    pub fn export_stl(&self, node_ids: Vec<String>) -> Result<Vec<u8>, JsValue> {
        let r = self
            .last
            .as_ref()
            .ok_or_else(|| js_err("nothing compiled yet"))?;
        let mut all = ironstream::mesh::TriMesh::new();
        for p in r
            .parts
            .iter()
            .filter(|p| node_ids.is_empty() || node_ids.contains(&p.node_id))
        {
            let m = p.solid.mesh();
            let base = all.verts.len();
            all.verts.extend_from_slice(&m.verts);
            all.tris.extend(
                m.tris
                    .iter()
                    .map(|t| [t[0] + base, t[1] + base, t[2] + base]),
            );
        }
        Ok(ironstream::mesh_io::write_binary_stl(&all))
    }

    /// The sheet-metal flat pattern of one instance (Part node id) of the
    /// last compile as an R12 DXF (layers OUTLINE / BEND_UP / BEND_DOWN, mm),
    /// the file replicad's DXF export writes. `undefined` when the part has
    /// none: only a part whose body is a `SheetMetalToSolid` of an `Unfold`
    /// has one. No recompile.
    pub fn export_dxf(&self, node_id: &str) -> Result<Option<String>, JsValue> {
        let r = self
            .last
            .as_ref()
            .ok_or_else(|| js_err("nothing compiled yet"))?;
        Ok(r.flat_patterns
            .get(node_id)
            .map(|p| ironstream_dag::dxf::write_dxf(p)))
    }

    /// Part node ids of the last compile that have a flat pattern (DXF).
    pub fn flat_pattern_parts(&self) -> Vec<String> {
        self.last
            .as_ref()
            .map(|r| {
                r.parts
                    .iter()
                    .filter(|p| r.flat_patterns.contains_key(&p.node_id))
                    .map(|p| p.node_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Geometry diff of two DAG versions (JSON; either may be undefined),
    /// as the OCCT viewer's `compileDiff`: each version's parts fused in
    /// world space, then `added` = new − previous, `removed` = previous −
    /// new, `common` = new ∩ previous. Returns
    /// `{ added, removed, common }`, each `{ positions, indices, volume }`
    /// (world space), plus the `errors` of both compiles. Uses the kernel's
    /// caches but leaves the last compile (exports, `reused` meshes) alone.
    pub fn diff(
        &mut self,
        previous_json: Option<String>,
        new_json: Option<String>,
    ) -> Result<JsValue, JsValue> {
        use js_sys::{Array, Float32Array, Object, Reflect, Uint32Array};
        let mut errors: Vec<String> = Vec::new();
        let mut build =
            |json: Option<String>| -> Result<Vec<ironstream_dag::state::PartResult>, JsValue> {
                let Some(json) = json else {
                    return Ok(Vec::new());
                };
                let input =
                    ironstream_dag::dag::CompilerInputDag::from_json(&json).map_err(js_err)?;
                let r = self.compiler.compile(&input);
                errors.extend(r.errors);
                Ok(r.parts)
            };
        let previous = build(previous_json)?;
        let new = build(new_json)?;
        let d = ironstream_dag::diff::diff(&previous, &new);
        let set = |o: &Object, k: &str, v: &JsValue| {
            Reflect::set(o, &JsValue::from_str(k), v).map(|_| ())
        };
        let side = |s: &ironstream::prelude::Solid| -> Result<JsValue, JsValue> {
            let o = Object::new();
            let (p, ix) = if s.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                mesh_arrays(s.mesh())
            };
            set(&o, "positions", &Float32Array::from(&p[..]).into())?;
            set(&o, "indices", &Uint32Array::from(&ix[..]).into())?;
            let v = if s.is_empty() { 0.0 } else { s.volume() };
            set(&o, "volume", &JsValue::from_f64(v))?;
            Ok(o.into())
        };
        let out = Object::new();
        set(&out, "added", &side(&d.added)?)?;
        set(&out, "removed", &side(&d.removed)?)?;
        set(&out, "common", &side(&d.common)?)?;
        let errs = errors
            .iter()
            .map(|e| JsValue::from_str(e))
            .collect::<Array>();
        set(&out, "errors", &errs)?;
        Ok(out.into())
    }

    /// Faces and edges of one mesh of the last compile (`key` as in
    /// `compile().meshes[].key`), rebuilt from the mesh and its analytic
    /// provenance (see `ironstream::face_topology`):
    /// `{ faceIds: Uint32Array (one per triangle, in index order), faceCount,
    ///    edgePoints: Float32Array (xyz of every edge polyline, back to back),
    ///    edgeOffsets: Uint32Array (edge i is points [o[i], o[i+1])),
    ///    edgeFaces: Uint32Array (the two faces of each edge; 0xffffffff = none) }`.
    pub fn mesh_topology(&self, key: &str) -> Result<JsValue, JsValue> {
        let solid = match self.compiler.part_local(key) {
            Some(s) => s,
            None => {
                let r = self
                    .last
                    .as_ref()
                    .ok_or_else(|| js_err("nothing compiled yet"))?;
                let i = *self
                    .mesh_parts
                    .get(key)
                    .ok_or_else(|| js_err(format!("unknown mesh key {key}")))?;
                &r.parts[i].solid
            }
        };
        topology_js(solid)
    }

    /// The operation of Part `part_node_id` whose surface holds the world
    /// point (x, y, z): `{ nodeId, distance }`, or `null` when the point is
    /// not on the part or the node is not a part. Same rule as the Replicad
    /// adapter's `pickFeature` (see `ironstream_dag::pick`). The part's
    /// per-operation bodies are built on its first pick and kept for the
    /// same `dag_json` until the next compile.
    pub fn pick_feature(
        &mut self,
        dag_json: &str,
        part_node_id: &str,
        x: f64,
        y: f64,
        z: f64,
    ) -> Result<JsValue, JsValue> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        dag_json.hash(&mut h);
        let dag_hash = h.finish();
        if self.picks.as_ref().map(|p| p.0) != Some(dag_hash) {
            self.picks = Some((dag_hash, Default::default()));
        }
        let missing = !self.picks.as_ref().unwrap().1.contains_key(part_node_id);
        if missing {
            let input =
                ironstream_dag::dag::CompilerInputDag::from_json(dag_json).map_err(js_err)?;
            let history = self.compiler.feature_history(&input, part_node_id);
            self.picks
                .as_mut()
                .unwrap()
                .1
                .insert(part_node_id.to_string(), history);
        }
        let history = self.picks.as_ref().unwrap().1.get(part_node_id).unwrap();
        let Some(hit) = history
            .as_ref()
            .and_then(|h| h.pick(ironstream::gp::Pnt::new(x, y, z)))
        else {
            return Ok(JsValue::NULL);
        };
        let out = js_sys::Object::new();
        js_sys::Reflect::set(&out, &"nodeId".into(), &JsValue::from_str(&hit.node_id))?;
        js_sys::Reflect::set(&out, &"distance".into(), &JsValue::from_f64(hit.distance))?;
        Ok(out.into())
    }

    /// Drop the caches (the next compile builds and sends everything).
    pub fn clear_cache(&mut self) {
        self.compiler.clear();
        self.sent.clear();
    }
}

/// `{ frames: [{ id, name?, parent_id?, transform, display }],
///    planes: [{ id, name?, frame_id?, transform, display }],
///    sketches: [{ id, plane, elements: [{ id, type, paths, bounds, viewbox }] }] }`
/// — transforms are column-major local -> world (16 floats); sketch `paths`
/// are SVG path data in replicad's convention (Y mirrored). Only a DAG whose
/// root is a `Sketch` has a sketch.
fn construction_js(c: &ironstream_dag::construction::Construction) -> Result<JsValue, JsValue> {
    use js_sys::{Array, Float64Array, Object, Reflect};
    let set =
        |o: &Object, k: &str, v: &JsValue| Reflect::set(o, &JsValue::from_str(k), v).map(|_| ());
    let opt = |o: &Object, k: &str, v: &Option<String>| match v {
        Some(s) => set(o, k, &JsValue::from_str(s)),
        None => Ok(()),
    };
    let tf =
        |t: &ironstream::gp::Trsf| -> JsValue { Float64Array::from(&column_major(t)[..]).into() };
    let frames = Array::new();
    for f in &c.frames {
        let o = Object::new();
        set(&o, "id", &JsValue::from_str(&f.id))?;
        opt(&o, "name", &f.name)?;
        opt(&o, "parent_id", &f.parent_id)?;
        set(&o, "transform", &tf(&f.transform))?;
        set(&o, "display", &JsValue::from_bool(f.display))?;
        frames.push(&o);
    }
    let planes = Array::new();
    for p in &c.planes {
        let o = Object::new();
        set(&o, "id", &JsValue::from_str(&p.id))?;
        opt(&o, "name", &p.name)?;
        opt(&o, "frame_id", &p.frame_id)?;
        set(&o, "transform", &tf(&p.transform))?;
        set(&o, "display", &JsValue::from_bool(p.display))?;
        planes.push(&o);
    }
    let sketches = Array::new();
    for s in &c.sketches {
        let o = Object::new();
        set(&o, "id", &JsValue::from_str(&s.id))?;
        set(&o, "plane", &tf(&s.plane))?;
        let elements = Array::new();
        for e in &s.elements {
            let eo = Object::new();
            set(&eo, "id", &JsValue::from_str(&e.id))?;
            set(&eo, "type", &JsValue::from_str(&e.type_name))?;
            let paths: Array = e.paths.iter().map(|d| JsValue::from_str(d)).collect();
            set(&eo, "paths", &paths)?;
            set(&eo, "bounds", &Float64Array::from(&e.bounds[..]).into())?;
            set(&eo, "viewbox", &JsValue::from_str(&e.viewbox))?;
            elements.push(&eo);
        }
        set(&o, "elements", &elements)?;
        sketches.push(&o);
    }
    let out = Object::new();
    set(&out, "frames", &frames)?;
    set(&out, "planes", &planes)?;
    set(&out, "sketches", &sketches)?;
    Ok(out.into())
}

/// Sets `o[k] = v`.
fn set(o: &js_sys::Object, k: &str, v: &JsValue) -> Result<(), JsValue> {
    js_sys::Reflect::set(o, &JsValue::from_str(k), v).map(|_| ())
}

/// A part as one mesh and its placement: the shared part-local mesh of an
/// instanced part, or the part's own world mesh.
struct PlacedMesh<'a> {
    key: String,
    solid: &'a ironstream::prelude::Solid,
    transform: Vec<f64>,
}

fn placed_mesh<'a>(
    part: &'a ironstream_dag::state::PartResult,
    local: Option<&'a ironstream::prelude::Solid>,
) -> PlacedMesh<'a> {
    match (&part.instance, local) {
        (Some(i), Some(solid)) => PlacedMesh {
            key: i.key.clone(),
            solid,
            transform: column_major(&i.placement),
        },
        _ => PlacedMesh {
            key: format!("w{:032x}", mesh_hash(part.solid.mesh())),
            solid: &part.solid,
            transform: column_major(&ironstream::gp::Trsf::identity()),
        },
    }
}

/// `{ key, volume, reused, positions?, indices?, open_edges? }`: no arrays when
/// `reused`. `open_edges` above zero means the kernel got the shape wrong: the
/// surface has gaps, though it renders without an error.
fn mesh_js(placed: &PlacedMesh, reused: bool) -> Result<js_sys::Object, JsValue> {
    use js_sys::{Float32Array, Object, Uint32Array};
    let o = Object::new();
    set(&o, "key", &JsValue::from_str(&placed.key))?;
    set(&o, "volume", &JsValue::from_f64(placed.solid.volume()))?;
    set(&o, "reused", &JsValue::from_bool(reused))?;
    if !reused {
        let (p, ix) = mesh_arrays(placed.solid.mesh());
        set(&o, "positions", &Float32Array::from(&p[..]).into())?;
        set(&o, "indices", &Uint32Array::from(&ix[..]).into())?;
        let open = placed.solid.open_edges();
        set(&o, "open_edges", &JsValue::from_f64(open as f64))?;
    }
    Ok(o)
}

/// `{ name, node_id, mesh_key, transform }`.
fn instance_js(
    part: &ironstream_dag::state::PartResult,
    placed: &PlacedMesh,
) -> Result<js_sys::Object, JsValue> {
    let o = js_sys::Object::new();
    set(&o, "name", &JsValue::from_str(&part.name))?;
    set(&o, "node_id", &JsValue::from_str(&part.node_id))?;
    set(&o, "mesh_key", &JsValue::from_str(&placed.key))?;
    set(
        &o,
        "transform",
        &js_sys::Float64Array::from(&placed.transform[..]).into(),
    )?;
    Ok(o)
}

/// Faces and edges of a solid's mesh, as `Kernel::mesh_topology` returns them.
fn topology_js(solid: &ironstream::prelude::Solid) -> Result<JsValue, JsValue> {
    use js_sys::{Float32Array, Object, Uint32Array};
    let topo = ironstream::face_topology::face_topology(solid);
    let mut points: Vec<f32> = Vec::new();
    let mut offsets: Vec<u32> = vec![0];
    let mut faces: Vec<u32> = Vec::with_capacity(topo.edges.len() * 2);
    for e in &topo.edges {
        for p in &e.points {
            points.extend([p.x as f32, p.y as f32, p.z as f32]);
        }
        offsets.push((points.len() / 3) as u32);
        faces.extend(e.faces);
    }
    let out = Object::new();
    set(
        &out,
        "faceIds",
        &Uint32Array::from(&topo.tri_face[..]).into(),
    )?;
    set(
        &out,
        "faceCount",
        &JsValue::from_f64(topo.face_count as f64),
    )?;
    set(&out, "edgePoints", &Float32Array::from(&points[..]).into())?;
    set(&out, "edgeOffsets", &Uint32Array::from(&offsets[..]).into())?;
    set(&out, "edgeFaces", &Uint32Array::from(&faces[..]).into())?;
    Ok(out.into())
}

/// The parts of a running compile, handed to a callback a batch at a time
/// (see `Kernel::compile`).
struct Batches {
    callback: js_sys::Function,
    interval_ms: f64,
    /// When the last batch went out (or the compile started).
    last: f64,
    /// How many parts went out, and the keys of their meshes.
    parts: usize,
    sent: std::collections::HashSet<String>,
    /// The callback threw: no more batches.
    stopped: bool,
}

impl Batches {
    fn new(callback: js_sys::Function, interval_ms: f64) -> Self {
        Self {
            callback,
            interval_ms,
            last: js_sys::Date::now(),
            parts: 0,
            sent: Default::default(),
            stopped: false,
        }
    }

    /// Hands over the parts finished since the last batch, if one is due.
    /// Nothing is copied before that. `held`: the mesh keys the caller has
    /// from the compile before.
    fn offer(
        &mut self,
        progress: &ironstream_dag::Progress,
        held: &std::collections::HashSet<String>,
    ) {
        // (`abs`: a clock set back must not hold the batches up.)
        if self.stopped || (js_sys::Date::now() - self.last).abs() < self.interval_ms {
            return;
        }
        self.stopped = self.send(progress, held).is_err();
        self.last = js_sys::Date::now();
    }

    fn send(
        &mut self,
        progress: &ironstream_dag::Progress,
        held: &std::collections::HashSet<String>,
    ) -> Result<(), JsValue> {
        let meshes = js_sys::Array::new();
        let instances = js_sys::Array::new();
        let mut keys: std::collections::HashSet<String> = Default::default();
        let done = progress.parts_done();
        for (part, local) in (self.parts..done).filter_map(|i| progress.part(i)) {
            let placed = placed_mesh(part, local);
            if !self.sent.contains(&placed.key) && keys.insert(placed.key.clone()) {
                let reused = held.contains(&placed.key);
                let mesh = mesh_js(&placed, reused)?;
                if !reused {
                    set(&mesh, "topology", &topology_js(placed.solid)?)?;
                }
                meshes.push(&mesh.into());
            }
            instances.push(&instance_js(part, &placed)?.into());
        }
        let batch = js_sys::Object::new();
        set(&batch, "meshes", &meshes)?;
        set(&batch, "instances", &instances)?;
        self.callback.call1(&JsValue::NULL, &batch)?;
        self.sent.extend(keys);
        self.parts = done;
        Ok(())
    }
}

/// Content fingerprint of a mesh (for parts that are not instanced).
fn mesh_hash(m: &ironstream::mesh::TriMesh) -> u128 {
    use std::hash::{Hash, Hasher};
    let mut a = std::collections::hash_map::DefaultHasher::new();
    let mut b = std::collections::hash_map::DefaultHasher::new();
    1u8.hash(&mut b);
    for v in &m.verts {
        let q = (v.x.to_bits(), v.y.to_bits(), v.z.to_bits());
        q.hash(&mut a);
        q.hash(&mut b);
    }
    m.tris.hash(&mut a);
    m.tris.hash(&mut b);
    ((a.finish() as u128) << 64) | b.finish() as u128
}

impl Default for Kernel {
    fn default() -> Self {
        Self::new()
    }
}
