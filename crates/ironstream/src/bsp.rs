//! BSP-tree constructive solid geometry (CSG) — the boolean engine.
//!
//! This is a from-scratch Rust implementation of the binary space partitioning
//! CSG algorithm (Naylor, Amanatides & Thibault, "Merging BSP trees yields
//! polyhedral set operations", SIGGRAPH 1990). It is original code: no lines
//! are taken from any existing CAD kernel or CSG library — only the published
//! algorithm is shared.
//!
//! Solids enter and leave as [`TriMesh`] triangle soups. Internally we work on
//! convex polygons carrying a supporting plane, split them against partition
//! planes, and recombine. The boolean entry points run the (potentially deep)
//! recursion on a dedicated large-stack thread so big tessellations can't blow
//! the default stack.

use crate::winding::Winding;
use crate::gp::Pnt;
use crate::mesh::TriMesh;

/// Plane classification tolerance. Coarser than `gp::EPS` because it gates the
/// front/back/spanning decision on tessellated, slightly noisy geometry.
/// Every boolean takes it as an argument: [`crate::brep_algo_api`] tries
/// another when a result does not close.
pub const PLANE_EPS: f64 = 1.0e-7;

const COPLANAR: u8 = 0;
const FRONT: u8 = 1;
const BACK: u8 = 2;
const SPANNING: u8 = 3;

#[derive(Clone, Copy)]
struct Plane {
    n: Pnt,
    w: f64,
    /// Points this close count as on the plane.
    eps: f64,
}

impl Plane {
    fn from_points(a: Pnt, b: Pnt, c: Pnt, eps: f64) -> Option<Plane> {
        let n = (b - a).cross(c - a);
        let len = n.norm();
        // Below 1e-10 mm of height a triangle has no direction of its own: its
        // normal is rounding noise, and a cut along that plane goes anywhere.
        // Not higher: at 1e-9 a real shell loses triangles its cuts need, and
        // builds in 24 s instead of 1.
        let longest = (b - a).norm().max((c - b).norm()).max((a - c).norm());
        if len < 1.0e-12 || len < 1.0e-10 * longest {
            return None; // degenerate triangle
        }
        let n = n * (1.0 / len);
        Some(Plane { n, w: n.dot(a), eps })
    }

    fn flip(&mut self) {
        self.n = -self.n;
        self.w = -self.w;
    }
}

#[derive(Clone)]
struct Polygon {
    verts: Vec<Pnt>,
    plane: Plane,
}

impl Polygon {
    fn flip(&mut self) {
        self.verts.reverse();
        self.plane.flip();
    }
}

/// [`split_polygon`] for an owned polygon: polygons that do not span the plane
/// move into their bucket instead of being cloned. Tree building and clipping
/// route every polygon through every level, so on a convex solid (whose
/// plane-only tree is a chain) the clones dominated the cost.
fn split_owned(
    plane: &Plane,
    poly: Polygon,
    coplanar_front: &mut Vec<Polygon>,
    coplanar_back: &mut Vec<Polygon>,
    front: &mut Vec<Polygon>,
    back: &mut Vec<Polygon>,
) {
    let mut ty = 0u8;
    for v in &poly.verts {
        let t = plane.n.dot(*v) - plane.w;
        ty |= if t < -plane.eps {
            BACK
        } else if t > plane.eps {
            FRONT
        } else {
            COPLANAR
        };
    }
    match ty {
        COPLANAR => {
            if plane.n.dot(poly.plane.n) > 0.0 {
                coplanar_front.push(poly);
            } else {
                coplanar_back.push(poly);
            }
        }
        FRONT => front.push(poly),
        BACK => back.push(poly),
        _ => split_polygon(plane, &poly, coplanar_front, coplanar_back, front, back),
    }
}

/// Split `poly` by `plane`, routing the (possibly fragmented) result into the
/// four output buckets.
fn split_polygon(
    plane: &Plane,
    poly: &Polygon,
    coplanar_front: &mut Vec<Polygon>,
    coplanar_back: &mut Vec<Polygon>,
    front: &mut Vec<Polygon>,
    back: &mut Vec<Polygon>,
) {
    let mut poly_type = 0u8;
    let mut types = Vec::with_capacity(poly.verts.len());
    for v in &poly.verts {
        let t = plane.n.dot(*v) - plane.w;
        let ty = if t < -plane.eps {
            BACK
        } else if t > plane.eps {
            FRONT
        } else {
            COPLANAR
        };
        poly_type |= ty;
        types.push(ty);
    }

    match poly_type {
        COPLANAR => {
            if plane.n.dot(poly.plane.n) > 0.0 {
                coplanar_front.push(poly.clone());
            } else {
                coplanar_back.push(poly.clone());
            }
        }
        FRONT => front.push(poly.clone()),
        BACK => back.push(poly.clone()),
        _ => {
            // SPANNING — cut the polygon along `plane`.
            let n = poly.verts.len();
            let mut fv: Vec<Pnt> = Vec::new();
            let mut bv: Vec<Pnt> = Vec::new();
            for i in 0..n {
                let j = (i + 1) % n;
                let ti = types[i];
                let tj = types[j];
                let vi = poly.verts[i];
                let vj = poly.verts[j];
                if ti != BACK {
                    fv.push(vi);
                }
                if ti != FRONT {
                    bv.push(vi);
                }
                if (ti | tj) == SPANNING {
                    let denom = plane.n.dot(vj - vi);
                    if denom.abs() > 1.0e-18 {
                        let t = (plane.w - plane.n.dot(vi)) / denom;
                        let v = vi.lerp(vj, t);
                        fv.push(v);
                        bv.push(v);
                    }
                }
            }
            if fv.len() >= 3 {
                front.push(Polygon {
                    verts: fv,
                    plane: poly.plane,
                });
            }
            if bv.len() >= 3 {
                back.push(Polygon {
                    verts: bv,
                    plane: poly.plane,
                });
            }
        }
    }
}

/// One partition node; children are indices into the tree's arena.
#[derive(Clone, Copy)]
struct Node {
    plane: Plane,
    front: Option<u32>,
    back: Option<u32>,
}

/// Pick a partition plane among a few candidate polygons: the one that splits
/// the fewest of a sample (ties broken by balance). Using `polygons[0]` blindly
/// — the textbook choice — fragments curved tessellations (threads, fillets,
/// many-hole plates) quadratically; this keeps trees and fragment counts small.
fn choose_splitter(polygons: &[Polygon]) -> Plane {
    let n = polygons.len();
    if n <= 6 {
        return polygons[0].plane;
    }
    let cands = 7.min(n);
    let samples = 40.min(n);
    let mut best = polygons[0].plane;
    let mut best_score = usize::MAX;
    for c in 0..cands {
        let pl = polygons[c * n / cands].plane;
        let (mut f, mut b, mut sp) = (0usize, 0usize, 0usize);
        for k in 0..samples {
            let poly = &polygons[k * n / samples];
            let mut ty = 0u8;
            for v in &poly.verts {
                let t = pl.n.dot(*v) - pl.w;
                ty |= if t < -pl.eps {
                    BACK
                } else if t > pl.eps {
                    FRONT
                } else {
                    COPLANAR
                };
            }
            match ty {
                FRONT => f += 1,
                BACK => b += 1,
                SPANNING => sp += 1,
                _ => {}
            }
        }
        let score = sp * 6 + f.abs_diff(b);
        if score < best_score {
            best_score = score;
            best = pl;
        }
    }
    best
}

/// The partition tree of one solid, stored as an arena and walked with
/// explicit work lists. A convex tessellation (a sphere, a cylinder) turns
/// into a chain as deep as its face count, and recursion that deep overflows
/// the small native stack a browser gives a Web Worker running the wasm
/// kernel (natively each CSG pass runs on a thread with a 256 MB stack).
#[derive(Default)]
struct Nodes {
    nodes: Vec<Node>,
}

impl Nodes {
    /// Build a classification tree. Coplanar fragments are absorbed by the
    /// node's plane (classification never needs them back), so the tree holds
    /// planes only — the boundary polygons we output are never fragmented by
    /// their own solid's partition.
    fn build(polygons: Vec<Polygon>) -> Nodes {
        let mut tree = Nodes::default();
        if polygons.is_empty() {
            return tree;
        }
        // (node to fill, its polygons, where to link it in its parent)
        let mut work: Vec<(Vec<Polygon>, Option<(u32, bool)>)> = vec![(polygons, None)];
        while let Some((polygons, link)) = work.pop() {
            let plane = choose_splitter(&polygons);
            let id = tree.nodes.len() as u32;
            tree.nodes.push(Node { plane, front: None, back: None });
            if let Some((parent, is_front)) = link {
                let parent = &mut tree.nodes[parent as usize];
                if is_front {
                    parent.front = Some(id);
                } else {
                    parent.back = Some(id);
                }
            }
            let mut cf = Vec::new();
            let mut cb = Vec::new();
            let mut front = Vec::new();
            let mut back = Vec::new();
            for p in polygons {
                // A polygon that carries the partition plane itself is
                // absorbed here even when its vertices test as spanning it:
                // a sliver triangle's plane is poorly conditioned, its own
                // vertices can sit beyond PLANE_EPS, and splitting it would
                // hand fragments with the same plane to the child, which
                // picks it again, forever (#1874). Absorbing by identity
                // means every level removes one plane, so the tree depth is
                // bounded by the number of distinct planes.
                if p.plane.n == plane.n && p.plane.w == plane.w {
                    cf.push(p);
                    continue;
                }
                split_owned(&plane, p, &mut cf, &mut cb, &mut front, &mut back);
            }
            if !back.is_empty() {
                work.push((back, Some((id, false))));
            }
            if !front.is_empty() {
                work.push((front, Some((id, true))));
            }
        }
        tree
    }

    /// Return the subset of `polygons` that lies outside this tree's solid,
    /// in the order the recursive front-then-back walk produces.
    fn clip_polygons(&self, polygons: Vec<Polygon>) -> Vec<Polygon> {
        if self.nodes.is_empty() {
            return polygons;
        }
        let mut out = Vec::new();
        let mut work: Vec<(u32, Vec<Polygon>)> = vec![(0, polygons)];
        while let Some((id, polygons)) = work.pop() {
            let node = self.nodes[id as usize];
            let mut coplanar_front = Vec::new();
            let mut coplanar_back = Vec::new();
            let mut front = Vec::new();
            let mut back = Vec::new();
            for p in polygons {
                split_owned(
                    &node.plane,
                    p,
                    &mut coplanar_front,
                    &mut coplanar_back,
                    &mut front,
                    &mut back,
                );
            }
            // Coplanar-front fragments lie outside on this plane; coplanar-back
            // are on it but facing inward — route them with front/back.
            front.extend(coplanar_front);
            back.extend(coplanar_back);
            // Back is processed after front (LIFO): push it first. Without a
            // back child the back polygons are inside the solid -> discard.
            if let Some(b) = node.back {
                work.push((b, back));
            }
            match node.front {
                Some(f) => work.push((f, front)),
                None => out.extend(front),
            }
        }
        out
    }

    /// Cut `polygon` along every partition plane it meets, and keep all of it.
    fn pieces(&self, polygon: Polygon) -> Vec<Polygon> {
        let mut out = Vec::new();
        let mut work: Vec<(Option<u32>, Vec<Polygon>)> = vec![(Some(0), vec![polygon])];
        while let Some((id, polygons)) = work.pop() {
            let Some(node) = id.and_then(|i| self.nodes.get(i as usize)) else {
                out.extend(polygons);
                continue;
            };
            let (mut cf, mut cb, mut front, mut back) = (vec![], vec![], vec![], vec![]);
            for p in polygons {
                split_owned(&node.plane, p, &mut cf, &mut cb, &mut front, &mut back);
            }
            front.extend(cf);
            back.extend(cb);
            for (child, polygons) in [(node.front, front), (node.back, back)] {
                if !polygons.is_empty() {
                    work.push((child, polygons));
                }
            }
        }
        out
    }

    fn invert(&mut self) {
        for node in &mut self.nodes {
            node.plane.flip();
            std::mem::swap(&mut node.front, &mut node.back);
        }
    }
}

type Aabb = ([f64; 3], [f64; 3]);

fn poly_aabb(p: &Polygon) -> Aabb {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for v in &p.verts {
        for (k, c) in [v.x, v.y, v.z].into_iter().enumerate() {
            lo[k] = lo[k].min(c);
            hi[k] = hi[k].max(c);
        }
    }
    (lo, hi)
}

/// A solid's classification tree plus its bounds. `inverted` = the tree
/// describes the complement of the solid.
struct Tree {
    root: Nodes,
    lo: [f64; 3],
    hi: [f64; 3],
    inverted: bool,
}

impl Tree {
    fn new(polygons: &[Polygon]) -> Tree {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for p in polygons {
            let (a, b) = poly_aabb(p);
            for k in 0..3 {
                lo[k] = lo[k].min(a[k]);
                hi[k] = hi[k].max(b[k]);
            }
        }
        let root = Nodes::build(polygons.to_vec());
        Tree { root, lo, hi, inverted: false }
    }

    /// Whether the bounds of the two solids meet.
    fn touches(&self, o: &Tree) -> bool {
        let ext = (0..3).map(|k| self.hi[k] - self.lo[k]).fold(0.0, f64::max);
        let eps = 1.0e-6 * ext.max(1.0);
        (0..3).all(|k| self.lo[k] <= o.hi[k] + eps && o.lo[k] <= self.hi[k] + eps)
    }

    fn invert(&mut self) {
        self.root.invert();
        self.inverted = !self.inverted;
    }

    /// Clip `polygons` to the outside of this tree's solid. Polygons whose
    /// bounds miss the solid's bounds are outside it by construction, so they
    /// skip the tree entirely (kept, or dropped for a complement tree) instead
    /// of being cut by every partition plane in the tree.
    fn clip(&self, polygons: Vec<Polygon>) -> Vec<Polygon> {
        let ext = (0..3).map(|k| self.hi[k] - self.lo[k]).fold(0.0, f64::max);
        let eps = 1.0e-6 * ext.max(1.0);
        let (mut near, mut far) = (Vec::new(), Vec::new());
        for p in polygons {
            let (a, b) = poly_aabb(&p);
            let hit = (0..3).all(|k| a[k] <= self.hi[k] + eps && b[k] >= self.lo[k] - eps);
            if hit {
                near.push(p);
            } else {
                far.push(p);
            }
        }
        let mut out = self.root.clip_polygons(near);
        if !self.inverted {
            out.extend(far);
        }
        out
    }
}

fn flipped(mut polys: Vec<Polygon>) -> Vec<Polygon> {
    for p in &mut polys {
        p.flip();
    }
    polys
}

fn mesh_to_polygons(m: &TriMesh, eps: f64) -> Vec<Polygon> {
    let mut out = Vec::with_capacity(m.tris.len());
    for t in &m.tris {
        let a = m.verts[t[0]];
        let b = m.verts[t[1]];
        let c = m.verts[t[2]];
        if let Some(plane) = Plane::from_points(a, b, c, eps) {
            out.push(Polygon {
                verts: vec![a, b, c],
                plane,
            });
        }
    }
    out
}

fn polygons_to_mesh(polys: &[Polygon]) -> TriMesh {
    let mut m = TriMesh::new();
    for p in polys {
        m.push_polygon(&p.verts); // fan-triangulate convex fragments
    }
    m
}

/// Stack size of the thread each native CSG pass runs on.
#[cfg(not(target_family = "wasm"))]
static CSG_STACK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(256 << 20);

/// Set the stack size of the thread each native CSG pass runs on (default
/// 256 MB). Tests shrink it to the order of a browser worker stack so that
/// recursion depth that only overflows in wasm fails natively too.
#[cfg(not(target_family = "wasm"))]
#[doc(hidden)]
pub fn set_csg_stack_size(bytes: usize) {
    CSG_STACK.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// Run a boolean op on its own thread (see [`set_csg_stack_size`]).
///
/// WebAssembly targets have no threads; there the op runs inline on the
/// caller's stack, which in a browser Web Worker is small (around 1 MB). The
/// tree walks are iterative so they never need more than that.
#[cfg(not(target_family = "wasm"))]
fn run_csg<F>(f: F) -> TriMesh
where
    F: FnOnce() -> TriMesh + Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(CSG_STACK.load(std::sync::atomic::Ordering::Relaxed))
        .spawn(f)
        .expect("spawn csg thread")
        .join()
        .expect("csg thread panicked")
}

#[cfg(target_family = "wasm")]
fn run_csg<F>(f: F) -> TriMesh
where
    F: FnOnce() -> TriMesh + Send + 'static,
{
    f()
}

/// A ∪ B (`BRepAlgoAPI_Fuse`).
///
/// Same set algebra as the classic BSP merge (Naylor et al.; csg.js), but on
/// polygon lists against plane-only trees: each solid's boundary is clipped by
/// the other's tree, the second pass with flipped polygons drops the duplicate
/// of coincident same-facing faces, and the results are concatenated instead
/// of being re-split into one merged tree.
pub fn union(a: &TriMesh, b: &TriMesh, eps: f64) -> TriMesh {
    let (pa, pb) = (mesh_to_polygons(a, eps), mesh_to_polygons(b, eps));
    run_csg(move || {
        let ta = Tree::new(&pa);
        let tb = Tree::new(&pb);
        let mut a1 = tb.clip(pa);
        let b1 = ta.clip(pb);
        let b1 = flipped(ta.clip(flipped(b1)));
        a1.extend(b1);
        polygons_to_mesh(&a1)
    })
}

/// A \ B (`BRepAlgoAPI_Cut`).
pub fn subtract(a: &TriMesh, b: &TriMesh, eps: f64) -> TriMesh {
    let (pa, pb) = (mesh_to_polygons(a, eps), mesh_to_polygons(b, eps));
    run_csg(move || {
        let mut ta = Tree::new(&pa);
        let tb = Tree::new(&pb);
        ta.invert();
        let mut a1 = tb.clip(flipped(pa));
        let b1 = ta.clip(pb);
        let b1 = flipped(ta.clip(flipped(b1)));
        a1.extend(b1);
        polygons_to_mesh(&flipped(a1))
    })
}

/// The part of tool `i`'s boundary (`polys`) outside every other tool. Faces
/// two tools share stay with the first one.
fn outside_other_tools(i: usize, mut polys: Vec<Polygon>, trees: &[Tree]) -> Vec<Polygon> {
    for (j, t) in trees.iter().enumerate() {
        if j == i || !trees[i].touches(t) {
            continue;
        }
        polys = t.clip(polys);
        if j < i {
            polys = flipped(t.clip(flipped(polys)));
        }
    }
    polys
}

/// A ∪ B₁ ∪ … ∪ Bₙ in one step; the tools may overlap.
///
/// One tree per operand, each as given: every boundary is clipped by the
/// others' own trees, never by a union made on the way. A chain of unions cuts
/// the fragments of the one before, and where many bodies meet (struts at a
/// node) their needles pile up until the surface tears. One small tree per
/// tool also beats a single tree over all of them, whose planes slice through
/// every other tool and A's large faces: here each tree culls by its own box,
/// so A's polygons only meet the planes of the tools they touch.
pub fn union_many(a: &TriMesh, tools: &[&TriMesh], eps: f64) -> TriMesh {
    let pa = mesh_to_polygons(a, eps);
    let pbs: Vec<Vec<Polygon>> = tools.iter().map(|b| mesh_to_polygons(b, eps)).collect();
    run_csg(move || {
        let ta = Tree::new(&pa);
        let trees: Vec<Tree> = pbs.iter().map(|pb| Tree::new(pb)).collect();
        let mut a1 = pa;
        let mut out = Vec::new();
        for (i, pb) in pbs.into_iter().enumerate() {
            a1 = trees[i].clip(a1);
            let b1 = ta.clip(pb);
            let b1 = flipped(ta.clip(flipped(b1)));
            out.extend(outside_other_tools(i, b1, &trees));
        }
        a1.extend(out);
        polygons_to_mesh(&a1)
    })
}

/// A \ (B₁ ∪ … ∪ Bₙ) in one step; the tools may overlap. See [`union_many`]
/// for why every operand keeps its own tree.
pub fn subtract_many(a: &TriMesh, tools: &[&TriMesh], eps: f64) -> TriMesh {
    let pa = mesh_to_polygons(a, eps);
    let pbs: Vec<Vec<Polygon>> = tools.iter().map(|b| mesh_to_polygons(b, eps)).collect();
    run_csg(move || {
        let mut ta = Tree::new(&pa);
        ta.invert();
        let trees: Vec<Tree> = pbs.iter().map(|pb| Tree::new(pb)).collect();
        let mut a1 = flipped(pa);
        let mut out = Vec::new();
        for (i, pb) in pbs.into_iter().enumerate() {
            a1 = trees[i].clip(a1);
            let b1 = ta.clip(pb);
            let b1 = flipped(ta.clip(flipped(b1)));
            out.extend(outside_other_tools(i, b1, &trees));
        }
        a1.extend(out);
        polygons_to_mesh(&flipped(a1))
    })
}

/// A ∩ B (`BRepAlgoAPI_Common`).
pub fn intersect(a: &TriMesh, b: &TriMesh, eps: f64) -> TriMesh {
    let (pa, pb) = (mesh_to_polygons(a, eps), mesh_to_polygons(b, eps));
    run_csg(move || {
        let mut ta = Tree::new(&pa);
        let mut tb = Tree::new(&pb);
        ta.invert();
        let b1 = ta.clip(pb);
        let b1 = flipped(b1);
        tb.invert();
        let mut a1 = tb.clip(flipped(pa));
        let b1 = ta.clip(b1);
        a1.extend(b1);
        polygons_to_mesh(&flipped(a1))
    })
}

/// The same booleans, slower and sturdier, for operands the trees misread.
///
/// Clipping discards a piece on the word of the last plane it met, and where
/// faces almost coincide that can be the wrong one: a strip goes missing from
/// an otherwise sound result. Here the trees only cut the boundaries where
/// they cross; what each piece borders is read off the operands' winding
/// numbers just in front of it and just behind it. `inside` says whether a
/// point is in the result, given which operands it is in; a piece bounds the
/// result where that answer changes across it.
pub fn by_winding(
    operands: &[&TriMesh],
    eps: f64,
    inside: impl Fn(&[bool]) -> bool + Send + 'static,
) -> TriMesh {
    let polys: Vec<Vec<Polygon>> = operands.iter().map(|m| mesh_to_polygons(m, eps)).collect();
    let solids: Vec<Winding> = operands.iter().map(|m| Winding::new(m)).collect();
    run_csg(move || {
        let trees: Vec<Tree> = polys.iter().map(|p| Tree::new(p)).collect();
        let mut out = Vec::new();
        for (i, own) in polys.into_iter().enumerate() {
            for poly in own {
                let (lo, hi) = poly_aabb(&poly);
                let size = (0..3).map(|k| trees[i].hi[k] - trees[i].lo[k]).fold(0.0, f64::max);
                let step = (5.0 * eps).max(2e-7 * size);
                let near: Vec<usize> = (0..trees.len())
                    .filter(|&j| {
                        let t = &trees[j];
                        j != i && (0..3).all(|k| lo[k] <= t.hi[k] + step && t.lo[k] <= hi[k] + step)
                    })
                    .collect();
                let mut pieces = vec![poly.clone()];
                for &j in near.iter().filter(|&&j| solids[j].meets(&lo, &hi, step)) {
                    pieces = pieces.into_iter().flat_map(|p| trees[j].root.pieces(p)).collect();
                }
                let sides: Vec<i8> = pieces
                    .iter()
                    .map(|p| {
                        let n = p.verts.len() as f64;
                        let c = p.verts.iter().fold(Pnt::origin(), |a, v| a + *v) * (1.0 / n);
                        let (mut front, mut back) = (vec![false; solids.len()], vec![false; solids.len()]);
                        back[i] = true;
                        for &j in &near {
                            front[j] = solids[j].contains(c + poly.plane.n * step);
                            back[j] = solids[j].contains(c - poly.plane.n * step);
                            // a face two operands share comes from the first
                            if j < i && front[j] != back[j] {
                                return 0;
                            }
                        }
                        inside(&back) as i8 - inside(&front) as i8
                    })
                    .collect();
                // cut only what is kept in part
                let whole = sides.iter().all(|s| *s == sides[0]).then(|| sides[0]);
                let kept = match whole {
                    Some(side) => vec![(poly, side)],
                    None => pieces.into_iter().zip(sides).collect(),
                };
                for (mut p, side) in kept {
                    if side < 0 {
                        p.flip();
                    }
                    if side != 0 {
                        out.push(p);
                    }
                }
            }
        }
        polygons_to_mesh(&out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brep_prim_api::make_box;

    /// Three points spread over 1.5 m and 1e-11 mm off one line: the normal of
    /// such a triangle is rounding noise (a ring frame of a real design came
    /// out with 26 open edges).
    #[test]
    fn a_triangle_of_no_height_has_no_plane() {
        let (a, b) = (Pnt::origin(), Pnt::new(1500.0, 0.0, 0.0));
        let plane = |h: f64| Plane::from_points(a, b, Pnt::new(700.0, h, 0.0), PLANE_EPS);
        assert!(plane(1.0e-11).is_none());
        // thin is fine
        assert!(plane(1.0e-3).is_some_and(|p| (p.n.z - 1.0).abs() < 1.0e-12));
    }

    #[test]
    fn union_of_disjoint_boxes_adds_volume() {
        let a = make_box(Pnt::origin(), 1.0, 1.0, 1.0).mesh().clone();
        let b = make_box(Pnt::new(5.0, 0.0, 0.0), 1.0, 1.0, 1.0)
            .mesh()
            .clone();
        let u = union(&a, &b, PLANE_EPS).welded(1e-6);
        assert!((u.volume() - 2.0).abs() < 1e-6, "vol={}", u.volume());
    }

    #[test]
    fn subtract_overlapping_boxes() {
        // 2x2x2 box minus a 1x2x2 slab -> volume 4. The surface stays
        // volumetrically closed (exact divergence-theorem volume) even though
        // BSP CSG leaves T-junctions where faces coincide; those are immaterial
        // to volume / bbox / voxel IOU.
        let a = make_box(Pnt::origin(), 2.0, 2.0, 2.0).mesh().clone();
        let b = make_box(Pnt::origin(), 1.0, 2.0, 2.0).mesh().clone();
        let d = subtract(&a, &b, PLANE_EPS).welded(1e-6);
        assert!((d.volume() - 4.0).abs() < 1e-6, "vol={}", d.volume());
    }

    #[test]
    fn drill_hole_through_box_volume() {
        // Box 10x10x10 with a cylinder (r=2, tall) drilled through Z. The tool
        // is taller than the box so its caps don't coincide with box faces.
        let a = make_box(Pnt::new(-5.0, -5.0, 0.0), 10.0, 10.0, 10.0)
            .mesh()
            .clone();
        let mut tool = crate::brep_prim_api::make_cylinder(
            2.0,
            20.0,
            crate::brep_prim_api::MeshParams::default(),
        );
        tool.transform(&crate::gp::Trsf::translation(Pnt::new(0.0, 0.0, -5.0)));
        let d = subtract(&a, tool.mesh(), PLANE_EPS).welded(1e-6);
        let expected = 1000.0 - std::f64::consts::PI * 4.0 * 10.0;
        let ratio = d.volume() / expected;
        assert!(
            ratio > 0.99 && ratio < 1.01,
            "vol={} ratio={ratio}",
            d.volume()
        );
    }

    #[test]
    fn intersection_of_overlapping_boxes() {
        // 2x2x2 box ∩ a box shifted by (1,1,1) -> a 1x1x1 overlap, volume 1.
        let a = make_box(Pnt::origin(), 2.0, 2.0, 2.0).mesh().clone();
        let b = make_box(Pnt::new(1.0, 1.0, 1.0), 2.0, 2.0, 2.0)
            .mesh()
            .clone();
        let i = intersect(&a, &b, PLANE_EPS).welded(1e-6);
        assert!((i.volume() - 1.0).abs() < 1e-6, "vol={}", i.volume());
    }

    /// Boxes over a unit grid: volume and closed surface of tools that
    /// overlap, share faces and nest, in every order.
    #[test]
    fn many_overlapping_tools_in_one_step() {
        let b = |x: f64, y: f64, z: f64, dx: f64, dy: f64, dz: f64| {
            make_box(Pnt::new(x, y, z), dx, dy, dz).mesh().clone()
        };
        let boxes = [
            ([0, 0, 0], [6, 6, 6]),
            ([4, 1, 1], [5, 3, 3]),
            ([7, 1, 1], [4, 3, 5]), // shares faces with the one before
            ([5, 2, 0], [2, 6, 4]),
            ([1, 1, 1], [2, 2, 2]), // inside the first
            ([6, 0, 0], [2, 2, 6]), // stands on a face of the first
        ];
        let inside = |c: [i32; 3], (o, d): &([i32; 3], [i32; 3])| {
            (0..3).all(|k| c[k] >= o[k] && c[k] < o[k] + d[k])
        };
        let cells = |keep: &dyn Fn([i32; 3]) -> bool| {
            let r = 0..12;
            r.clone()
                .flat_map(|x| r.clone().map(move |y| (x, y)))
                .flat_map(|(x, y)| r.clone().map(move |z| [x, y, z]))
                .filter(|c| keep(*c))
                .count() as f64
        };
        let mesh = |(o, d): &([i32; 3], [i32; 3])| {
            let f = |v: i32| f64::from(v);
            b(f(o[0]), f(o[1]), f(o[2]), f(d[0]), f(d[1]), f(d[2]))
        };
        for shift in 0..boxes.len() {
            let mut order = boxes;
            order.rotate_left(shift);
            let meshes: Vec<TriMesh> = order.iter().map(mesh).collect();
            let tools: Vec<&TriMesh> = meshes[1..].iter().collect();
            let all = cells(&|c| order.iter().any(|b| inside(c, b)));
            let v = union_many(&meshes[0], &tools, PLANE_EPS).signed_volume();
            assert!((v - all).abs() < 1e-6, "union, shift {shift}: {v}, not {all}");
            let left =
                cells(&|c| inside(c, &order[0]) && !order[1..].iter().any(|b| inside(c, b)));
            let v = subtract_many(&meshes[0], &tools, PLANE_EPS).signed_volume();
            assert!((v - left).abs() < 1e-6, "cut, shift {shift}: {v}, not {left}");
        }
    }
}
