//! A fast hasher for the mesh passes, whose maps are keyed by vertex indices,
//! edges and grid cells: millions of short integer keys per model, where the
//! standard SipHash was a third of a boolean's cleanup time.
//!
//! Not for keys an attacker picks, and never iterate one of these maps where
//! the order could reach the output (the same rule as for the standard map).

use std::hash::{BuildHasherDefault, Hasher};

pub type FastMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FastHasher>>;

/// A map with room for `n` entries, so filling it does not rehash.
pub fn fast_map<K, V>(n: usize) -> FastMap<K, V> {
    FastMap::with_capacity_and_hasher(n, Default::default())
}

/// Multiply-xor over 64-bit words (the "Fx" scheme).
#[derive(Default, Clone, Copy)]
pub struct FastHasher(u64);

const K: u64 = 0xf135_7aea_2e62_a9c5;

impl FastHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(K);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut b = [0u8; 8];
            b[..c.len()].copy_from_slice(c);
            self.add(u64::from_le_bytes(b));
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add(i as u64);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    /// The multiply leaves its entropy in the high bits; the table picks its
    /// bucket from the low ones.
    #[inline]
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{Hash, Hasher};

    #[test]
    fn grid_edges_spread_over_buckets() {
        // edges of a regular strip, the worst case for a weak hash
        let mut low = std::collections::HashSet::new();
        for a in 0..4096usize {
            let mut h = FastHasher::default();
            (a, a + 1).hash(&mut h);
            low.insert(h.finish() & 4095);
        }
        assert!(low.len() > 2000, "only {} buckets used", low.len());
    }
}
