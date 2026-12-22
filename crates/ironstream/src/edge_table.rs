//! Every edge of a triangle mesh with the triangles on it.
//!
//! The mesh passes ask the same questions of every edge (how many triangles,
//! which ones, is there one running the other way). A hash map per question is
//! most of their time on a mesh of 100,000 triangles; this is one counting
//! sort, and edges come out in `(low vertex, high vertex)` order.

/// Corner `k` of triangle `t` stands for the edge from corner `k` to `k + 1`:
/// half-edge `3 * t + k`.
pub struct EdgeTable {
    /// Half-edges grouped by edge; inside an edge, in triangle order.
    half: Vec<u32>,
    /// Where each edge starts in `half`, plus the end.
    start: Vec<u32>,
}

impl EdgeTable {
    pub fn new(tris: &[[usize; 3]], n_verts: usize) -> EdgeTable {
        // bucket by the lower vertex, then sort each bucket by the higher one
        let ends = |t: &[usize; 3], k: usize| {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            (a.min(b), a.max(b))
        };
        let mut at = vec![0u32; n_verts + 1];
        for t in tris {
            for k in 0..3 {
                at[ends(t, k).0 + 1] += 1;
            }
        }
        for v in 0..n_verts {
            at[v + 1] += at[v];
        }
        let mut slot = at.clone();
        let mut items = vec![(0u32, 0u32); tris.len() * 3];
        for (ti, t) in tris.iter().enumerate() {
            for k in 0..3 {
                let (lo, hi) = ends(t, k);
                items[slot[lo] as usize] = (hi as u32, (3 * ti + k) as u32);
                slot[lo] += 1;
            }
        }
        let mut start = Vec::with_capacity(tris.len() * 3 / 2 + 1);
        for v in 0..n_verts {
            let (s, e) = (at[v] as usize, at[v + 1] as usize);
            items[s..e].sort_unstable();
            for i in s..e {
                if i == s || items[i].0 != items[i - 1].0 {
                    start.push(i as u32);
                }
            }
        }
        start.push(items.len() as u32);
        EdgeTable {
            half: items.into_iter().map(|(_, h)| h).collect(),
            start,
        }
    }

    /// The half-edges of each edge, edges by `(low vertex, high vertex)`.
    pub fn iter(&self) -> impl Iterator<Item = &[u32]> + '_ {
        self.start
            .windows(2)
            .map(|w| &self.half[w[0] as usize..w[1] as usize])
    }
}

/// The directed ends of a half-edge.
#[inline]
pub fn ends(tris: &[[usize; 3]], half: u32) -> (usize, usize) {
    let (t, k) = (&tris[half as usize / 3], half as usize % 3);
    (t[k], t[(k + 1) % 3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_come_sorted_with_their_triangles_in_order() {
        // two triangles on edge 1-2, a third on 0-1
        let tris = [[0, 1, 2], [2, 1, 3], [1, 0, 4]];
        let table = EdgeTable::new(&tris, 5);
        let edges: Vec<((usize, usize), Vec<u32>)> = table
            .iter()
            .map(|hs| {
                let (a, b) = ends(&tris, hs[0]);
                ((a.min(b), a.max(b)), hs.iter().map(|h| h / 3).collect())
            })
            .collect();
        assert_eq!(
            edges,
            vec![
                ((0, 1), vec![0, 2]),
                ((0, 2), vec![0]),
                ((0, 4), vec![2]),
                ((1, 2), vec![0, 1]),
                ((1, 3), vec![1]),
                ((1, 4), vec![2]),
                ((2, 3), vec![1]),
            ]
        );
    }
}
