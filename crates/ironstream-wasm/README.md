# ironstream-wasm

Browser surface of the IronStream kernel — the kernel backbone of the CADmium rewrite
(see `docs/REWRITE.md`, Phase 1). One exported function:

```ts
compile(dagJson: string): {
  parts: { name: string; positions: number[]; indices: number[]; volume: number }[];
  errors: string[];
  unsupported: string[];
}
```

Input is a serialized CADbuildr foundation DAG; output is three.js-ready geometry
(`positions` flat xyz, `indices` flat triangles) plus exact per-part volume.

The viewer uses the stateful `Kernel` class instead (see the doc comments in
`src/lib.rs`). Besides meshes and instances, `Kernel.compile()` returns
`construction`: every Frame and Plane with its world transform (column-major),
name, parent and `display` flag, and, when the DAG's root is a `Sketch`, an SVG
preview of each of its shapes in replicad's convention (Y mirrored, `viewbox`
with a 1-unit margin). `Kernel.setMeshOptions({ tolerance, angularTolerance })`
tessellates the way OCCT's mesher reads those numbers
(`MeshParams::from_tolerances`); `setMeshOptions()` restores the default.

`Kernel.compile(dagJson, onBatch?, intervalMs?)` can hand parts over while the design
still builds: `onBatch({ meshes, instances })` gets the parts finished since the last
call, in result order, at most every `intervalMs` (default 250). A batch's meshes carry
their `topology` (what `mesh_topology` returns), because the kernel must not be called
from inside the callback. The result is complete either way; a mesh a batch already
carried is `reused` there, without its arrays. Without `onBatch` nothing changes.

Other viewer operations beyond meshing:

- `export_dxf(partNodeId): string | undefined`: the sheet-metal flat pattern of a part of
  the last compile as an R12 DXF (layers `OUTLINE`, `BEND_UP`, `BEND_DOWN`), the same file
  the OCCT adapter writes. Only a part whose body is a `SheetMetalToSolid` of an `Unfold`
  has one. `flat_pattern_parts()` lists those parts.
- `diff(previousJson?, newJson?)`: geometry diff of two DAG versions, as the OCCT
  adapter's `compileDiff`: `{ added, removed, common }` (each `{ positions, indices,
  volume }`, world space) = new − previous, previous − new, new ∩ previous, plus `errors`.

## Build

Until `ironstream-dag` merges to the ironstream repo's main and is consumable as a git
dependency, point `.ironstream` at repo root (gitignored) to an ironstream checkout that
contains `crates/ironstream-dag`:

```sh
ln -s <ironstream-checkout> ../../.ironstream   # from this directory
wasm-pack build --target web --release           # → pkg/ (~270 KB wasm)
```

`.cargo/config.toml` raises the wasm shadow stack to 64 MB: BSP CSG booleans recurse deeply
and run on the caller's stack under wasm (no threads).

## Demo / verification

```sh
python3 -m http.server 8741 --directory .   # from this directory
# open http://localhost:8741/demo/index.html
```

The demo compiles canonical monorepo fixtures (from
`tsjs/packages/cad/kernel-truck/src/__tests__/fixtures/`) and renders them with three.js.
Cross-check any fixture against the native build with:

```sh
cargo run --example native_check demo/fixtures/<name>.json
```

Volumes must match the browser output exactly (same kernel, same tessellation params).

Measured on 2026-07-06: gold_star 20 ms, cube 4 ms, donut 5 ms, push_pin 9 ms,
chess_knight 80 ms (M-series MacBook, release build).

Known kernel-side gaps (tracked for Phase 6): no face/edge IDs (no picking), no vertex
normals (demo flat-shades), full-DAG recompute (no caching yet), some fixtures compile
empty (`plate`), BSP output can carry inconsistent winding (demo renders `DoubleSide`).
