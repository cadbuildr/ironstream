//! Many separate boolean features on one part: N blind cut extrusions (each its
//! own sketch) and N small spheres fused onto a disc. Both used to run one BSP
//! union + clean per tool on an ever growing mesh (minutes for N = 96 in the
//! browser); they now take one CSG pass per layer of disjoint tools. These pin
//! the geometry: the volume each run removes / adds, and a surface at least as
//! closed as the left fold left it.
//!
//! Fixtures are foundation 0.4 DAGs: a disc r = 40 (z -20..0, resp. -10..0)
//! with 96 blind holes r = 1.6, 8 deep on two bolt circles, resp. 64 spheres
//! r = 1.5 centred on its top face (an 8 x 8 grid, half sunk). The chamfer
//! fixture is the same 96 holes (disc z -10..0) with a 2 mm chamfer on the top
//! outer edge, as the Prototype viewer makes it from an edge pick.

use ironstream_dag::{compile_json, CompileResult};
use std::f64::consts::PI;
use std::path::PathBuf;

fn build(name: &str) -> CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let r = compile_json(&raw).unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    assert_eq!(r.parts.len(), 1);
    r
}

/// Volume of the 64-segment tessellation of a disc of radius `r`, height `h`.
fn disc(r: f64, h: f64) -> f64 {
    let n = 64.0;
    0.5 * n * r * r * (2.0 * PI / n).sin() * h
}

fn rel(a: f64, b: f64) -> f64 {
    (a - b).abs() / b.abs()
}

#[test]
fn ninety_six_blind_cuts_remove_every_hole() {
    let r = build("many_blind_cuts_96");
    let s = &r.parts[0].solid;
    let removed = disc(40.0, 20.0) - s.volume();
    let holes = 96.0 * PI * 1.6 * 1.6 * 8.0;
    assert!(rel(removed, holes) < 0.03, "removed {removed:.1}, holes {holes:.1}");
    // The mesh BSP leaves a few unmatched edges at coincident fragments; the
    // left fold left 25 on this part.
    let open = s.mesh().welded(1e-6).open_edge_count(1e-6);
    assert!(open <= 5, "{open} open edges");
}

#[test]
fn sixty_four_spheres_fuse_their_upper_halves() {
    let r = build("many_spheres_64");
    let s = &r.parts[0].solid;
    let added = s.volume() - disc(40.0, 10.0);
    let caps = 64.0 * 2.0 / 3.0 * PI * 1.5f64.powi(3);
    assert!(rel(added, caps) < 0.03, "added {added:.1}, caps {caps:.1}");
    // the left fold took 50 s (native) and left 3 open edges on this part
    let open = s.mesh().welded(1e-6).open_edge_count(1e-6);
    assert!(open <= 5, "{open} open edges");
}

/// The viewer's edge pick on the 96-hole disc makes a Chamfer whose `solid`
/// is the disc extrusion (the face's owner), applied after the 96 cuts.
/// IronStream applies an edit to its input's body: the cuts must still be in
/// the result, and the chamfer must take off its own 2 x 2 mm ring.
#[test]
fn a_chamfer_after_ninety_six_cuts_keeps_every_hole() {
    let r = build("many_blind_cuts_96_chamfer");
    let s = &r.parts[0].solid;
    let removed = disc(40.0, 10.0) - s.volume();
    let holes = 96.0 * PI * 1.6 * 1.6 * 8.0;
    // 2 mm^2 cross-section around the rim, centroid 2/3 mm inside it.
    let chamfer = 2.0 * 2.0 * PI * (40.0 - 2.0 / 3.0);
    assert!(rel(removed, holes + chamfer) < 0.03, "removed {removed:.1}, holes + chamfer {:.1}", holes + chamfer);
    assert!(rel(removed - holes, chamfer) < 0.1, "chamfer took {:.1}, expected {chamfer:.1}", removed - holes);
    let open = s.mesh().welded(1e-6).open_edge_count(1e-6);
    assert!(open <= 5, "{open} open edges");
}
