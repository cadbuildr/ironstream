# ironstream-dag (integration crate)

## Summary

Integration layer between CADbuildr's kernel-agnostic foundation DAG and the
`ironstream` kernel. Walks a serialized `CompilerInputDAG` node-by-node (the same
processing model as the replicad/truck adapters), resolves each node's deps,
emits IronStream solids, and combines per-part operations (fuse additive, cut
subtractive). Also provides bbox + voxel IOU metrics, sheet-metal flat-pattern
DXF export (`CompileResult::flat_patterns` + `dxf::write_dxf`, the OCCT
adapter's file) and the viewer's geometry diff (`diff::diff`: added / removed /
common between two versions). `tests/dxf_diff.rs` checks both against replicad.

Feature picking (`pick`, `Compiler::feature_history`): which operation of a part produced the
surface at a point, with the rule of the Replicad adapter's `FeaturePicker`
(`tests/pick.rs` runs its fixtures). Per-face / per-edge topology of a part's
mesh for viewers is `ironstream::face_topology`.

### Session and geometry cache (`session`, not on wasm32)

`Compiler` builds one DAG and forgets. A `Session` is for a program that
builds models again and again: it returns the distinct part meshes in the
parts' own coordinates plus one placement per part, and keeps what it built.

| Level | Key | Holds | Lives |
|---|---|---|---|
| Build | the caller's identity of the DAG, else a hash of its content | which mesh, where, under which name | memory (last 4) + disk |
| Part | the walker's part key (`instance.rs`): the part's shape in its own coordinates | mesh and volume | memory (this build and the one before) + disk |
| Operation | the walker's operation key | the solid after that operation | memory, this session |

| Change | Kernel work |
|---|---|
| Same DAG again (same or another process) | none: answered from the build level; with `Session::lookup(identity)` the DAG is not even read |
| 1,000 identical parts | one part built, 999 placed |
| A part moved | none: a part key has no placement in it |
| One feature of one part edited | that part rebuilt; a live session reuses its operations on other sketches than the edited one |
| Another tessellation tolerance, other kernel sources | everything, in a new namespace |

Disk layout: `<cache>/v1/<namespace>/{parts,builds}/<kk>/<key>`. The namespace
is a hash of the cache format, the key version (`instance::KEY_VERSION`), a
fingerprint of the kernel sources and embedded fonts (`build.rs`) and the
tessellation settings,
so a change of any of them starts an empty cache and nothing has to be cleared
by hand. Writes are atomic (temp file + rename); a damaged file is a miss. The
directory is pruned by last use once a day down to its budget (2 GiB by
default). A cached part is a triangle mesh and its volume: it has no exact
faces, so `Session::step` always builds from scratch.

A build with kernel errors is returned and nothing of it is kept, in memory or
on disk: every build of that DAG reports the errors again, under the caller's
node ids. A cache directory that cannot be opened or written turns the disk
cache off for the session (`Session::cache_error` says why); it never fails a
build.

### DAG handle (`handle`)

A DAG normally arrives as JSON text (`CompilerInputDag::from_json`). A producer
in the same process can offer the DAG it already holds instead: `handle::read`
takes a "DAG handle, version 1" (a small C structure of callbacks, specified by
CADbuildr Foundation in `foundation-core/src/dag_handle.rs`) and replays its
nodes into a `CompilerInputDag`. No text is written or parsed, and neither side
links the other. `ironstream-python` reads it from the `PyCapsule` an object's
`__fdn_dag__()` returns.

## Tags

cad, rust, kernel, dag, iou

## Status

green

## Guidelines

- Dispatch on the node **type name** (resolved per-DAG via `serializableNodes`),
  never the raw type id.
- Keep `tests/iou_parity.rs` as the end-to-end regression bar.
- Part and operation keys (`instance.rs`) index the disk cache. They must be the
  same in every process, platform and toolchain: SHA-256 over explicit bytes,
  no `Hash` derive, nothing that depends on memory addresses or map order. A
  change to what a key covers is a new `KEY_VERSION`.
- Two parts with one part key must be one shape (`tests/session.rs` compares a
  session with a plain compile on every fixture, cold and from disk).
- `handle.rs` mirrors the declarations of Foundation's DAG handle. A change an
  existing producer or consumer would misread is a new ABI number on both sides.

## Dependencies

### Upstream

- `ironstream`, `serde`, `serde_json`, `sha2`

### Downstream

- `kernel-ironstream-native`, `@buildr/kernel-ironstream` (via the binary)
- `ironstream-python` (`compile_dag`, `Session`), and through it `castiron`
