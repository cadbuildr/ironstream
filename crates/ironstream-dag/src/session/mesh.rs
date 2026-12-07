//! Part meshes in local coordinates, and the binary STL of a placed model.

use ironstream::mesh::TriMesh;
use ironstream::prelude::{Pnt, Solid};

/// Names one stored mesh.
pub type MeshKey = [u8; 32];

/// Lower-case hex of a key.
pub fn hex(key: &[u8]) -> String {
    let mut out = String::with_capacity(key.len() * 2);
    for b in key {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// The mesh key of a part shape: its part key (see [`crate::instance`]).
pub fn shape_key(part_key: u128) -> MeshKey {
    let mut key = [0u8; 32];
    key[16..].copy_from_slice(&part_key.to_be_bytes());
    key
}

/// One distinct part shape: a triangle mesh in the part's own coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct PartMesh {
    /// [`shape_key`] of the part key, or a key of one build only for a part
    /// that is not an instance (its mesh is in world coordinates).
    pub key: MeshKey,
    /// The part key of the shape; 0 for a part that is not an instance.
    pub part_key: u128,
    pub volume: f64,
    pub verts: Vec<[f64; 3]>,
    pub tris: Vec<[u32; 3]>,
}

impl PartMesh {
    pub fn from_solid(key: MeshKey, part_key: u128, solid: &Solid) -> Self {
        let mesh = solid.mesh();
        Self {
            key,
            part_key,
            volume: solid.volume(),
            verts: mesh.verts.iter().map(|p| [p.x, p.y, p.z]).collect(),
            tris: mesh.tris.iter().map(|t| [t[0] as u32, t[1] as u32, t[2] as u32]).collect(),
        }
    }

    /// The mesh as a kernel solid (what a cached part is placed from).
    pub fn to_solid(&self) -> Solid {
        Solid::from_mesh(TriMesh {
            verts: self.verts.iter().map(|v| Pnt::new(v[0], v[1], v[2])).collect(),
            tris: self.tris.iter().map(|t| [t[0] as usize, t[1] as usize, t[2] as usize]).collect(),
        })
    }

    /// Vertex positions as little-endian `f32` triples.
    pub fn positions_f32(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.verts.len() * 12);
        for v in &self.verts {
            for c in v {
                out.extend_from_slice(&(*c as f32).to_le_bytes());
            }
        }
        out
    }

    /// Triangle vertex indices as little-endian `u32` triples.
    pub fn indices_u32(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.tris.len() * 12);
        for t in &self.tris {
            for i in t {
                out.extend_from_slice(&i.to_le_bytes());
            }
        }
        out
    }

    pub fn bytes(&self) -> usize {
        self.verts.len() * 24 + self.tris.len() * 12
    }
}

/// `transform` (column-major 4×4, local → world) applied to a point.
pub fn apply(transform: &[f64; 16], p: &[f64; 3]) -> [f64; 3] {
    let t = transform;
    [
        t[0] * p[0] + t[4] * p[1] + t[8] * p[2] + t[12],
        t[1] * p[0] + t[5] * p[1] + t[9] * p[2] + t[13],
        t[2] * p[0] + t[6] * p[1] + t[10] * p[2] + t[14],
    ]
}

/// Binary STL of placed meshes (world coordinates), one solid.
pub fn binary_stl<'a>(placed: impl Iterator<Item = (&'a PartMesh, &'a [f64; 16])> + Clone) -> Vec<u8> {
    let count: usize = placed.clone().map(|(m, _)| m.tris.len()).sum();
    let mut out = Vec::with_capacity(84 + count * 50);
    let mut header = [0u8; 80];
    let title = b"CADbuildr ironstream-dag";
    header[..title.len()].copy_from_slice(title);
    out.extend_from_slice(&header);
    out.extend_from_slice(&(count as u32).to_le_bytes());
    for (mesh, transform) in placed {
        let world: Vec<[f64; 3]> = mesh.verts.iter().map(|v| apply(transform, v)).collect();
        for t in &mesh.tris {
            let (a, b, c) = (world[t[0] as usize], world[t[1] as usize], world[t[2] as usize]);
            let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let mut n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            if len > 0.0 {
                n = [n[0] / len, n[1] / len, n[2] / len];
            }
            for x in n.iter().chain(&a).chain(&b).chain(&c) {
                out.extend_from_slice(&(*x as f32).to_le_bytes());
            }
            out.extend_from_slice(&[0, 0]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stl_places_each_instance() {
        let mesh = PartMesh { key: [1; 32], part_key: 0, volume: 0.0, verts: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], tris: vec![[0, 1, 2]] };
        let id = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        let mut moved = id;
        moved[12] = 10.0;
        let placed = [(&mesh, &id), (&mesh, &moved)];
        let stl = binary_stl(placed.iter().copied());
        assert_eq!(stl.len(), 84 + 2 * 50);
        assert_eq!(u32::from_le_bytes(stl[80..84].try_into().unwrap()), 2);
        let f = |at: usize| f32::from_le_bytes(stl[at..at + 4].try_into().unwrap());
        // first triangle: normal +z, first vertex at the origin
        assert_eq!((f(84), f(88), f(92)), (0.0, 0.0, 1.0));
        assert_eq!(f(96), 0.0);
        // second triangle: first vertex moved by +10 in x
        assert_eq!(f(84 + 50 + 12), 10.0);
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    #[test]
    fn shape_keys_are_the_part_key_in_hex() {
        let key = shape_key(0x0123_4567_89ab_cdef_0011_2233_4455_6677);
        assert_eq!(hex(&key), format!("{}0123456789abcdef0011223344556677", "0".repeat(32)));
    }
}
