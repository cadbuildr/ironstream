//! A Fillet that cannot fit on its edges is an error, not a silent no-op
//! (cadbuildr/monorepo#1800). `fillet_too_large`: a 10 mm cube with
//! Fillet(solid=cube, radius=20); `fillet`: the same cube with radius 1.

use ironstream_dag::compile_json;
use std::path::PathBuf;

fn compile(name: &str) -> ironstream_dag::CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    compile_json(&raw).unwrap()
}

#[test]
fn an_impossible_fillet_is_an_error() {
    let r = compile("fillet_too_large");
    let msg = format!("{:?}", r.errors);
    assert!(msg.contains("Fillet#"), "expected a Fillet error, got {msg}");
    assert!(msg.contains("larger than the edges allow"), "{msg}");
}

#[test]
fn a_fillet_that_fits_still_builds_without_errors() {
    let r = compile("fillet");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
}

/// `fillet_edges(50)` and `chamfer_edges(50)` have no `solid` input: they edit
/// the part's running body (cadbuildr/monorepo#3347). The first fixture is two
/// 20 x 20 x 10 mm blocks, one with `fillet_edges(1)`.
#[test]
fn an_impossible_part_level_blend_is_an_error_and_the_part_stays() {
    let r = compile("part_level_fillet_too_large");
    let msg = format!("{:?}", r.errors);
    assert_eq!(r.errors.len(), 1, "{msg}");
    assert!(msg.contains("Fillet#") && msg.contains("in part b_2: radius 50"), "{msg}");
    let volumes: Vec<f64> = r.parts.iter().map(|p| p.solid.volume()).collect();
    assert_eq!(volumes.len(), 2);
    assert!(volumes.iter().any(|v| (v - 4000.0).abs() < 1e-6), "{volumes:?}");
    assert!(volumes.iter().any(|v| (3900.0..3999.0).contains(v)), "{volumes:?}");

    let r = compile("part_level_chamfer_too_large");
    let msg = format!("{:?}", r.errors);
    assert!(r.errors.len() == 1 && msg.contains("Chamfer#") && msg.contains("distance 50"), "{msg}");
    assert!((r.parts[0].solid.volume() - 4000.0).abs() < 1e-6);
}

/// Building the same design again must not lose the error to the part cache.
#[test]
fn a_failed_part_level_blend_is_reported_on_every_compile() {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes/part_level_fillet_too_large.json");
    let raw = std::fs::read_to_string(p).unwrap();
    let input = ironstream_dag::dag::CompilerInputDag::from_json(&raw).unwrap();
    let mut compiler = ironstream_dag::Compiler::new(Default::default());
    for _ in 0..3 {
        let r = compiler.compile(&input);
        assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
        assert_eq!(r.parts.len(), 2);
    }
}

/// `fillet_edges(3)` on a 40 x 8 x 20 mm wedge: at the thin end the blend is
/// taller than the face, but it fits along the rest of each edge.
#[test]
fn a_blend_that_only_runs_off_the_thin_end_still_builds() {
    let r = compile("part_level_fillet_on_wedge");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let v = r.parts[0].solid.volume();
    assert!((1400.0..1500.0).contains(&v), "{v}");
}
