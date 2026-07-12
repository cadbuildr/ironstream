//! Mesh I/O — binary STL, a faceted STEP (ISO-10303-21) writer, and a binary
//! glTF (GLB) writer.
//!
//! Binary STL is the primary interchange path. The STEP writer emits a
//! geometry-focused `FACETED_BREP` so parts can round-trip into other CAD
//! tools; it is a faceted (tessellated) representation, not an analytic
//! B-rep. The GLB writer is the display path: unlike STL it carries
//! per-vertex normals (exact surface normals where the solid has analytic
//! hints — see [`crate::mesh_shade`]), so viewers shade curved faces smooth
//! instead of showing the tessellation.

use crate::mesh::TriMesh;
use crate::mesh_shade::{shade_solid, ShadedMesh};
use crate::topods::Solid;

/// Serialize a mesh to binary STL bytes.
// occt: StlAPI_Writer
pub fn write_binary_stl(mesh: &TriMesh) -> Vec<u8> {
    let m = mesh.welded(1e-7);
    let mut out = Vec::with_capacity(84 + m.tris.len() * 50);
    // 80-byte header.
    let header = b"IronStream binary STL";
    let mut head = [0u8; 80];
    head[..header.len()].copy_from_slice(header);
    out.extend_from_slice(&head);
    out.extend_from_slice(&(m.tris.len() as u32).to_le_bytes());
    for t in &m.tris {
        let a = m.verts[t[0]];
        let b = m.verts[t[1]];
        let c = m.verts[t[2]];
        let n = (b - a).cross(c - a).normalized();
        for comp in [n.x, n.y, n.z] {
            out.extend_from_slice(&(comp as f32).to_le_bytes());
        }
        for v in [a, b, c] {
            for comp in [v.x, v.y, v.z] {
                out.extend_from_slice(&(comp as f32).to_le_bytes());
            }
        }
        out.extend_from_slice(&0u16.to_le_bytes()); // attribute byte count
    }
    out
}

/// Serialize a mesh to ASCII STL (handy for debugging / diffing).
pub fn write_ascii_stl(mesh: &TriMesh, name: &str) -> String {
    let m = mesh.welded(1e-7);
    let mut s = String::new();
    s.push_str(&format!("solid {name}\n"));
    for t in &m.tris {
        let a = m.verts[t[0]];
        let b = m.verts[t[1]];
        let c = m.verts[t[2]];
        let n = (b - a).cross(c - a).normalized();
        s.push_str(&format!("  facet normal {} {} {}\n", n.x, n.y, n.z));
        s.push_str("    outer loop\n");
        for v in [a, b, c] {
            s.push_str(&format!("      vertex {} {} {}\n", v.x, v.y, v.z));
        }
        s.push_str("    endloop\n  endfacet\n");
    }
    s.push_str(&format!("endsolid {name}\n"));
    s
}

/// Serialize a solid to binary glTF (GLB) with per-vertex normals, exact
/// where the solid's analytic surface hints apply. This is the preferred
/// display export: viewers shade it smooth without recomputing normals.
pub fn write_glb_solid(solid: &Solid, name: &str) -> Vec<u8> {
    write_glb(&shade_solid(solid), name)
}

/// Serialize a [`ShadedMesh`] to a self-contained binary glTF 2.0 container
/// (one scene, one node, one mesh primitive with `POSITION` + `NORMAL`).
pub fn write_glb(mesh: &ShadedMesh, name: &str) -> Vec<u8> {
    // --- BIN chunk: positions, then normals, then u32 indices ---
    let vcount = mesh.positions.len();
    let icount = mesh.indices.len();
    let pos_len = vcount * 12;
    let norm_len = vcount * 12;
    let idx_len = icount * 4;
    let mut bin = Vec::with_capacity(pos_len + norm_len + idx_len);
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for p in &mesh.positions {
        for i in 0..3 {
            min[i] = min[i].min(p[i]);
            max[i] = max[i].max(p[i]);
            bin.extend_from_slice(&p[i].to_le_bytes());
        }
    }
    for n in &mesh.normals {
        for c in n {
            bin.extend_from_slice(&c.to_le_bytes());
        }
    }
    for i in &mesh.indices {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }
    if vcount == 0 {
        min = [0.0; 3];
        max = [0.0; 3];
    }

    // --- JSON chunk (hand-rolled: the crate is dependency-free) ---
    let fmt3 = |v: [f32; 3]| format!("[{},{},{}]", v[0], v[1], v[2]);
    let name = name.replace(['"', '\\'], "_");
    let json = format!(
        concat!(
            r#"{{"asset":{{"version":"2.0","generator":"ironstream::mesh_io"}},"#,
            r#""scene":0,"scenes":[{{"nodes":[0]}}],"#,
            r#""nodes":[{{"mesh":0,"name":"{name}"}}],"#,
            r#""meshes":[{{"name":"{name}","primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1}},"indices":2,"mode":4}}]}}],"#,
            r#""buffers":[{{"byteLength":{buf_len}}}],"#,
            r#""bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{pos_len},"target":34962}},"#,
            r#"{{"buffer":0,"byteOffset":{pos_len},"byteLength":{norm_len},"target":34962}},"#,
            r#"{{"buffer":0,"byteOffset":{idx_off},"byteLength":{idx_len},"target":34963}}],"#,
            r#""accessors":[{{"bufferView":0,"componentType":5126,"count":{vcount},"type":"VEC3","min":{min},"max":{max}}},"#,
            r#"{{"bufferView":1,"componentType":5126,"count":{vcount},"type":"VEC3"}},"#,
            r#"{{"bufferView":2,"componentType":5125,"count":{icount},"type":"SCALAR"}}]}}"#,
        ),
        name = name,
        buf_len = bin.len(),
        pos_len = pos_len,
        norm_len = norm_len,
        idx_off = pos_len + norm_len,
        idx_len = idx_len,
        vcount = vcount,
        icount = icount,
        min = fmt3(min),
        max = fmt3(max),
    );
    let mut json = json.into_bytes();
    while json.len() % 4 != 0 {
        json.push(b' ');
    }

    // --- GLB container ---
    let total = 12 + 8 + json.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&0x46546C67u32.to_le_bytes()); // magic "glTF"
    out.extend_from_slice(&2u32.to_le_bytes()); // version
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // "JSON"
    out.extend_from_slice(&json);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x004E4942u32.to_le_bytes()); // "BIN\0"
    out.extend_from_slice(&bin);
    out
}

/// Serialize a mesh to a faceted STEP (`FACETED_BREP`) string.
// occt: STEPControl_Writer
pub fn write_step(mesh: &TriMesh, name: &str) -> String {
    let m = mesh.welded(1e-7);
    let mut e = StepEmitter::new();

    // Geometric/representation context boilerplate.
    let app_ctx = e.add("APPLICATION_CONTEXT('automotive design')");
    let _app_proto = e.add(&format!(
        "APPLICATION_PROTOCOL_DEFINITION('international standard','config_control_design',2010,#{app_ctx})"
    ));
    let dim = e.add("(NAMED_UNIT(*)SI_UNIT($,.METRE.)LENGTH_UNIT())");
    let angle = e.add("(NAMED_UNIT(*)PLANE_ANGLE_UNIT()SI_UNIT($,.RADIAN.))");
    let solid_angle = e.add("(NAMED_UNIT(*)SI_UNIT($,.STERADIAN.)SOLID_ANGLE_UNIT())");
    let uncert = e.add(&format!(
        "UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-06),#{dim},'distance','')"
    ));
    let ctx = e.add(&format!(
        "(GEOMETRIC_REPRESENTATION_CONTEXT(3)GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT((#{uncert}))GLOBAL_UNIT_ASSIGNED_CONTEXT((#{dim},#{angle},#{solid_angle}))REPRESENTATION_CONTEXT('Context','3D'))"
    ));

    // One CARTESIAN_POINT per welded vertex.
    let point_ids: Vec<usize> = m
        .verts
        .iter()
        .map(|v| {
            e.add(&format!(
                "CARTESIAN_POINT('',({:.6},{:.6},{:.6}))",
                v.x, v.y, v.z
            ))
        })
        .collect();

    // One planar FACE per triangle, bounded by a POLY_LOOP.
    let mut face_ids = Vec::with_capacity(m.tris.len());
    for t in &m.tris {
        let loop_id = e.add(&format!(
            "POLY_LOOP('',(#{},#{},#{}))",
            point_ids[t[0]], point_ids[t[1]], point_ids[t[2]]
        ));
        let bound = e.add(&format!("FACE_OUTER_BOUND('',#{loop_id},.T.)"));
        let face = e.add(&format!("FACE_OUTER_BOUND_FACE('',(#{bound}))"));
        face_ids.push(face);
    }
    let shell_refs = face_ids
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(",");
    let shell = e.add(&format!("CLOSED_SHELL('',({shell_refs}))"));
    let brep = e.add(&format!("FACETED_BREP('{name}',#{shell})"));
    let _rep = e.add(&format!(
        "ADVANCED_BREP_SHAPE_REPRESENTATION('{name}',(#{brep}),#{ctx})"
    ));

    e.finish(name)
}

/// Tiny incremental ISO-10303-21 entity emitter.
pub(crate) struct StepEmitter {
    lines: Vec<String>,
    next: usize,
}

impl StepEmitter {
    pub(crate) fn new() -> Self {
        Self {
            lines: Vec::new(),
            next: 1,
        }
    }

    pub(crate) fn add(&mut self, body: &str) -> usize {
        let id = self.next;
        self.next += 1;
        self.lines.push(format!("#{id} = {body};"));
        id
    }

    pub(crate) fn finish(self, name: &str) -> String {
        let mut s = String::new();
        s.push_str("ISO-10303-21;\nHEADER;\n");
        s.push_str("FILE_DESCRIPTION(('IronStream faceted solid'),'2;1');\n");
        s.push_str(&format!(
            "FILE_NAME('{name}.step','',(''),(''),'IronStream','IronStream','');\n"
        ));
        s.push_str("FILE_SCHEMA(('CONFIG_CONTROL_DESIGN'));\nENDSEC;\nDATA;\n");
        for l in &self.lines {
            s.push_str(l);
            s.push('\n');
        }
        s.push_str("ENDSEC;\nEND-ISO-10303-21;\n");
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brep_prim_api::make_box;
    use crate::gp::Pnt;

    #[test]
    fn stl_roundtrip_size() {
        let s = make_box(Pnt::origin(), 1.0, 1.0, 1.0);
        let bytes = write_binary_stl(s.mesh());
        let tri_count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
        assert_eq!(bytes.len(), 84 + tri_count * 50);
        assert_eq!(tri_count, 12);
    }

    #[test]
    fn glb_container_is_well_formed() {
        let s = make_box(Pnt::origin(), 2.0, 3.0, 4.0);
        let glb = write_glb_solid(&s, "box");
        assert_eq!(&glb[0..4], b"glTF");
        assert_eq!(u32::from_le_bytes([glb[4], glb[5], glb[6], glb[7]]), 2);
        let total = u32::from_le_bytes([glb[8], glb[9], glb[10], glb[11]]) as usize;
        assert_eq!(total, glb.len());
        let json_len = u32::from_le_bytes([glb[12], glb[13], glb[14], glb[15]]) as usize;
        assert_eq!(&glb[16..20], b"JSON");
        assert_eq!(json_len % 4, 0);
        let json = std::str::from_utf8(&glb[20..20 + json_len]).unwrap();
        assert!(json.contains("\"POSITION\":0"));
        assert!(json.contains("\"NORMAL\":1"));
        let bin_off = 20 + json_len;
        let bin_len =
            u32::from_le_bytes(glb[bin_off..bin_off + 4].try_into().unwrap()) as usize;
        assert_eq!(&glb[bin_off + 4..bin_off + 7], b"BIN");
        assert_eq!(bin_off + 8 + bin_len, glb.len());
    }

    #[test]
    fn glb_of_empty_solid_still_parses() {
        let glb = write_glb_solid(&crate::topods::Solid::empty(), "void");
        assert_eq!(&glb[0..4], b"glTF");
        let total = u32::from_le_bytes([glb[8], glb[9], glb[10], glb[11]]) as usize;
        assert_eq!(total, glb.len());
    }

    #[test]
    fn step_emits_header_and_data() {
        let s = make_box(Pnt::origin(), 1.0, 1.0, 1.0);
        let step = write_step(s.mesh(), "box");
        assert!(step.starts_with("ISO-10303-21;"));
        assert!(step.contains("FACETED_BREP"));
        assert!(step.trim_end().ends_with("END-ISO-10303-21;"));
    }
}
