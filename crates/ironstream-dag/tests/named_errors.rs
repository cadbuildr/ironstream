//! Operations that cannot make a sound body say so, by name.
//! `zero_extrusion`: a 20 mm square plate plus a circle extruded from 3 to 3
//! (cadbuildr/monorepo#1637). `coil_overlapping` / `coil_spaced`: a 4 mm round
//! wire coiled at pitch 3 / 10, then cut in half (cadbuildr/monorepo#1618).
//! `coil_touching`: the same wire at pitch 4.05, turns almost touching.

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

#[test]
fn a_coil_that_runs_into_itself_is_an_error() {
    let msg = format!("{:?}", compile("coil_overlapping").errors);
    assert!(
        msg.contains("Sweep#") && msg.contains("runs into itself"),
        "{msg}"
    );
}

#[test]
fn spaced_and_touching_coils_are_not() {
    for name in ["coil_spaced", "coil_touching"] {
        let r = compile(name);
        assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    }
}
