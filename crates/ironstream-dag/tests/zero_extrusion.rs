//! A zero-length extrusion is an error, not a flat body (cadbuildr/monorepo#1637).
//! `zero_extrusion`: a 20 mm square plate plus a circle extruded from 3 to 3.

use ironstream_dag::{compile_json, CompileResult};
use std::path::PathBuf;

fn compile(name: &str) -> CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    compile_json(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[test]
fn a_zero_length_extrusion_is_an_error_and_the_rest_still_builds() {
    let r = compile("zero_extrusion");
    let msg = format!("{:?}", r.errors);
    assert!(
        msg.contains("Extrusion#") && msg.contains("zero length"),
        "{msg}"
    );
    let volume: f64 = r.parts.iter().map(|p| p.solid.volume()).sum();
    assert!((volume - 4000.0).abs() < 1e-6, "volume {volume}");
}
