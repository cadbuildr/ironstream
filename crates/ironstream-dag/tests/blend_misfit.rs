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
