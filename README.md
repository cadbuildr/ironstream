# IronStream

A from-scratch **CAD geometry kernel in pure Rust**, with **zero third-party
dependencies**. IronStream is an original, clean-room implementation whose public
API deliberately mirrors [OpenCascade](https://github.com/Open-Cascade-SAS/OCCT)'s
package boundary — a reader who knows OCCT will recognize the same shape — while
every line of the implementation is new Rust.

The kernel is a tessellating B-rep today (see [ARCHITECTURE.md](ARCHITECTURE.md));
the exact-geometry path and how far it mirrors OCCT are tracked in
[OPENCASCADE_PARITY.md](OPENCASCADE_PARITY.md).

![A queen forged by IronStream, in the viewer on the project site](docs/assets/readme-hero.png)

- Site: <https://cadbuildr--ironstream.cadbuildr.io> (models computed by the
  kernel, and a live in-browser demo)
- Playground: <https://cadbuildr--castiron.cadbuildr.io> (write a CADbuildr
  Foundation design, IronStream meshes it in your browser)
- Hub: <https://hub.cadbuildr.com/projects/cadbuildr/ironstream>

## Install

Rust (the crate is not on crates.io yet):

```toml
[dependencies]
ironstream = { git = "https://github.com/cadbuildr/ironstream" }
```

Python, through the [binding](https://github.com/cadbuildr/ironstream-python):

```bash
pip install cadbuildr-ironstream
```

## Module boundary

| OCCT package | IronStream module | Contents |
|---|---|---|
| `gp` | `gp` | points, vectors, axes, transforms |
| `Geom` | `geom` | analytic surface/curve descriptors |
| `TopoDS` | `topods` | `Vertex` / `Wire` / `Face` / `Solid` / `Compound` |
| `BRepBuilderAPI` | `brep_builder_api` | polygon/face builders, transforms |
| `BRepPrimAPI` | `brep_prim_api` | box / cylinder / sphere / cone / torus, prism, revol |
| `BRepAlgoAPI` | `brep_algo_api` | fuse / cut / common (boolean) |
| `BRepMesh` | `mesh` | the triangle mesh + volume / bbox / area |
| `StlAPI` / STEP | `mesh_io` | binary STL and faceted STEP writers |

## Example

```rust
use ironstream::prelude::*;

// A 20mm cube minus a cylindrical hole, exported to STL.
let cube = make_box(Pnt::new(0.0, 0.0, 0.0), 20.0, 20.0, 20.0);
let drill = make_cylinder(5.0, 20.0, MeshParams::default());
let part = cut(&cube, &drill);

println!("volume = {:.1}", part.volume());
std::fs::write("part.stl", write_binary_stl(part.mesh())).unwrap();
```

## Python bindings & toolchain

The whole kernel is exposed to Python via PyO3, and a compiler turns
[CADbuildr foundation](https://github.com/cadbuildr) designs into IronStream
geometry:

| Repo | What it is |
|---|---|
| [`cadbuildr/ironstream-python`](https://github.com/cadbuildr/ironstream-python) | PyO3 bindings — the full prelude as `import ironstream`, with pyOCCT-style namespaces (`ironstream.gp`, `.prim`, `.algo`, `.io`) |
| [`cadbuildr/castiron`](https://github.com/cadbuildr/castiron) | compiles CADbuildr Foundation designs on IronStream: `compile(part, format="stl")`, fully offline |

```python
import ironstream as ist

part = ist.cut(ist.make_box(ist.Pnt(0, 0, 0), 20, 20, 20),
               ist.make_cylinder(5, 20))
print(part.volume())
```

The [project site](https://cadbuildr--ironstream.cadbuildr.io) shows models forged
by IronStream in an interactive viewer — every STL on it was computed and
written by this kernel.

## Build & test

```bash
cargo build
cargo test -p ironstream --lib   # fast: inline unit tests (recommended loop)
cargo test                       # full: also builds the ported OCCT gtest suite
```

The crate carries a large corpus of OpenCascade unit tests ported to Rust under
`crates/ironstream/tests/`. They link the full kernel rlib, so a bounded job
count is set in `.cargo/config.toml`; the `--lib` loop above skips them for a
fast iteration cycle.

## OpenCascade parity

IronStream treats OCCT as the reference. `parity/parity.py` compares the full
OCCT class inventory against the IronStream modules that mirror it — a class
counts as covered when a Rust line carries a `// occt: <ClassName>` marker — and
reports per-package coverage:

```bash
python3 parity/parity.py            # per-package coverage summary
python3 parity/parity.py --missing TKMath
```

See [`parity/README.md`](parity/README.md).

## License

MIT — see [LICENSE](LICENSE).
