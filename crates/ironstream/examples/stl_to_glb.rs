//! Convert binary STL files to display-ready GLB (binary glTF) with
//! crease-aware smooth vertex normals, via the kernel's shading pipeline.
//!
//! Used to bake the project-page models (docs/models/*.glb):
//!
//! ```sh
//! cargo run -p ironstream --example stl_to_glb -- docs/models/*.stl
//! ```
//!
//! Each `foo.stl` produces a sibling `foo.glb`. STL carries no analytic
//! surface info, so normals come from welding + crease-aware averaging (see
//! `ironstream::mesh_shade`); solids exported straight from the kernel with
//! `write_glb_solid` additionally get exact analytic normals.

use ironstream::gp::Pnt;
use ironstream::mesh::TriMesh;
use ironstream::mesh_io::write_glb;
use ironstream::mesh_shade::{shade, DEFAULT_CREASE_ANGLE};

/// Parse a binary STL (84-byte header + 50 bytes per triangle) into a soup.
fn read_binary_stl(bytes: &[u8]) -> Result<TriMesh, String> {
    if bytes.len() < 84 {
        return Err("file shorter than the 84-byte binary STL header".into());
    }
    let n = u32::from_le_bytes(bytes[80..84].try_into().unwrap()) as usize;
    if bytes.len() < 84 + n * 50 {
        return Err(format!(
            "truncated: header claims {n} triangles, file has {} bytes",
            bytes.len()
        ));
    }
    let f = |off: usize| f32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as f64;
    let mut m = TriMesh::new();
    for i in 0..n {
        let t = 84 + i * 50 + 12; // skip the facet normal
        let p = |k: usize| Pnt::new(f(t + k * 12), f(t + k * 12 + 4), f(t + k * 12 + 8));
        m.push_triangle(p(0), p(1), p(2));
    }
    Ok(m)
}

fn main() {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("usage: stl_to_glb <file.stl>...");
        std::process::exit(2);
    }
    for path in &paths {
        let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let mesh = read_binary_stl(&bytes).unwrap_or_else(|e| panic!("parse {path}: {e}"));
        let stem = path.strip_suffix(".stl").unwrap_or(path);
        let name = stem.rsplit(['/', '\\']).next().unwrap_or(stem);
        let shaded = shade(&mesh, &[], DEFAULT_CREASE_ANGLE);
        let glb = write_glb(&shaded, name);
        let out = format!("{stem}.glb");
        std::fs::write(&out, &glb).unwrap_or_else(|e| panic!("write {out}: {e}"));
        println!(
            "{path} -> {out}: {} tris, {} verts, {} bytes",
            shaded.triangle_count(),
            shaded.vertex_count(),
            glb.len()
        );
    }
}
