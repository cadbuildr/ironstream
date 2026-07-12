//! Shaded mesh — an indexed triangle mesh with per-vertex normals, built for
//! display export (see `mesh_io::write_glb`).
//!
//! The kernel's [`TriMesh`] is a bare triangle soup: good for volume and CSG,
//! but a viewer shading it per-facet shows every tessellation triangle. This
//! module produces the normals a CAD viewer needs to hide the tessellation:
//!
//! 1. weld the soup and average face normals per vertex, but only across
//!    edges flatter than a crease angle — so a lathe body shades smooth while
//!    a box edge stays sharp;
//! 2. where the solid carries analytic surface hints (cylinder, sphere,
//!    torus, cone, plane — see [`crate::topods::Solid::hints`]), snap the
//!    averaged normal to the exact closed-form surface normal at that point.
//!
//! Corners that disagree across a crease get duplicated vertices, as GPU
//! vertex layouts require.

use crate::geom::Surface;
use crate::gp::Pnt;
use crate::mesh::TriMesh;
use crate::topods::Solid;
use std::collections::HashMap;

/// Default crease angle (radians) separating smooth shading groups: dihedral
/// edges sharper than this keep distinct normals. 30° matches common CAD and
/// DCC tooling defaults.
pub const DEFAULT_CREASE_ANGLE: f64 = 30.0 * std::f64::consts::PI / 180.0;

/// An indexed mesh with one normal per vertex, ready for GPU-friendly export.
#[derive(Clone, Debug, Default)]
pub struct ShadedMesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
}

impl ShadedMesh {
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }
}

/// Shade a solid with the default crease angle, using its analytic surface
/// hints for exact normals where they apply.
pub fn shade_solid(solid: &Solid) -> ShadedMesh {
    shade(solid.mesh(), solid.hints(), DEFAULT_CREASE_ANGLE)
}

/// Build a [`ShadedMesh`] from a triangle soup.
///
/// `hints` are analytic surfaces the boundary is known to sample (may be
/// empty — shading then relies purely on crease-aware averaging).
/// `crease_angle` is the dihedral threshold in radians above which an edge
/// shades sharp.
pub fn shade(mesh: &TriMesh, hints: &[Surface], crease_angle: f64) -> ShadedMesh {
    let m = mesh.welded(1e-7);
    if m.tris.is_empty() {
        return ShadedMesh::default();
    }

    // Per-triangle unit normals (degenerate triangles keep a zero normal and
    // contribute nothing below).
    let face_normal: Vec<Pnt> = m
        .tris
        .iter()
        .map(|t| {
            let n = (m.verts[t[1]] - m.verts[t[0]]).cross(m.verts[t[2]] - m.verts[t[0]]);
            if n.norm() > 0.0 {
                n.normalized()
            } else {
                Pnt::origin()
            }
        })
        .collect();

    // vertex -> incident (triangle, corner angle) pairs.
    let mut incident: Vec<Vec<(usize, f64)>> = vec![Vec::new(); m.verts.len()];
    for (ti, t) in m.tris.iter().enumerate() {
        for c in 0..3 {
            let v = m.verts[t[c]];
            let a = m.verts[t[(c + 1) % 3]];
            let b = m.verts[t[(c + 2) % 3]];
            let angle = (a - v).angle(b - v);
            incident[t[c]].push((ti, angle));
        }
    }

    // Snap tolerance: mesh vertices sample the analytic surfaces exactly, so
    // a tight tolerance relative to model size suffices.
    let bb = m.bbox();
    let diag = if bb.is_empty() {
        1.0
    } else {
        let d = [
            bb.max[0] - bb.min[0],
            bb.max[1] - bb.min[1],
            bb.max[2] - bb.min[2],
        ];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    };
    let snap_tol = (diag * 1e-6).max(1e-9);

    let cos_crease = crease_angle.cos();
    // A hint normal must roughly agree with the smoothed one to apply — this
    // keeps a cap-plane corner from snapping to the side wall's cylinder.
    const MIN_HINT_AGREEMENT: f64 = 0.7;

    let mut out = ShadedMesh::default();
    // (welded vertex, quantized normal) -> output vertex index.
    let mut dedup: HashMap<(usize, [i32; 3]), u32> = HashMap::new();

    for (ti, t) in m.tris.iter().enumerate() {
        let fnorm = face_normal[ti];
        for &vi in t {
            // Angle-weighted average over incident faces within the crease
            // cone of this triangle's own normal.
            let mut n = Pnt::origin();
            for &(tj, w) in &incident[vi] {
                let fj = face_normal[tj];
                if fj.dot(fnorm) >= cos_crease {
                    n = n + fj * w;
                }
            }
            let mut n = if n.norm() > 0.0 { n.normalized() } else { fnorm };

            // Snap to the best-agreeing analytic surface normal, sign-aligned
            // with the smoothed one (a drilled hole samples its cylinder from
            // the inside).
            let p = m.verts[vi];
            let mut best = MIN_HINT_AGREEMENT;
            for h in hints {
                if let Some(hn) = h.normal_at_point(p, snap_tol) {
                    let d = hn.dot(n);
                    if d.abs() > best {
                        best = d.abs();
                        n = if d < 0.0 { hn * -1.0 } else { hn };
                    }
                }
            }

            let key = (
                vi,
                [
                    (n.x * 1e5).round() as i32,
                    (n.y * 1e5).round() as i32,
                    (n.z * 1e5).round() as i32,
                ],
            );
            let idx = *dedup.entry(key).or_insert_with(|| {
                out.positions.push([p.x as f32, p.y as f32, p.z as f32]);
                out.normals.push([n.x as f32, n.y as f32, n.z as f32]);
                (out.positions.len() - 1) as u32
            });
            out.indices.push(idx);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brep_prim_api::{make_box, make_cylinder, MeshParams};
    use crate::gp::Pnt;

    #[test]
    fn cube_keeps_sharp_axis_aligned_normals() {
        let s = make_box(Pnt::origin(), 1.0, 1.0, 1.0);
        let sh = shade_solid(&s);
        assert_eq!(sh.triangle_count(), 12);
        for n in &sh.normals {
            let sorted = {
                let mut a = [n[0].abs(), n[1].abs(), n[2].abs()];
                a.sort_by(|x, y| x.partial_cmp(y).unwrap());
                a
            };
            // exactly one ±1 component: no bleeding across the 90° edges
            assert!(sorted[2] > 0.999 && sorted[1] < 1e-3, "normal {n:?}");
        }
    }

    #[test]
    fn cylinder_side_normals_snap_to_exact_radial() {
        let s = make_cylinder(2.0, 5.0, MeshParams::default());
        let sh = shade_solid(&s);
        let mut side_verts = 0;
        for (p, n) in sh.positions.iter().zip(&sh.normals) {
            // side vertices have a mostly-horizontal normal
            if n[2].abs() < 0.5 {
                let r = (p[0] as f64 * p[0] as f64 + p[1] as f64 * p[1] as f64).sqrt();
                let exact = Pnt::new(p[0] as f64 / r, p[1] as f64 / r, 0.0);
                let got = Pnt::new(n[0] as f64, n[1] as f64, n[2] as f64);
                assert!(
                    got.dot(exact) > 1.0 - 1e-6,
                    "normal {got:?} vs exact {exact:?}"
                );
                side_verts += 1;
            } else {
                // caps stay exactly ±Z
                assert!(n[0].abs() < 1e-5 && n[1].abs() < 1e-5, "cap normal {n:?}");
            }
        }
        assert!(side_verts > 0);
    }

    #[test]
    fn empty_mesh_shades_empty() {
        let sh = shade(&TriMesh::new(), &[], DEFAULT_CREASE_ANGLE);
        assert_eq!(sh.vertex_count(), 0);
        assert_eq!(sh.triangle_count(), 0);
    }
}
