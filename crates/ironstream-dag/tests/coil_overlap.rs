//! A coil that runs into its own next turn is an error (cadbuildr/monorepo#1618).
//! `coil_overlapping` / `coil_touching` / `coil_spaced`: a 4 mm round wire coiled
//! at pitch 3 / 4.05 / 10, then cut in half.

use ironstream_dag::{compile_json, CompileResult};
use std::path::PathBuf;

fn compile(name: &str) -> CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    compile_json(&std::fs::read_to_string(p).unwrap()).unwrap()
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
