//! Three 8 mm round bars in one Part, two meeting end to end and the third
//! starting where another ends (boat rigging, cadbuildr/monorepo#1874). The
//! BSP union recursed without end on these near-coincident caps and took the
//! process down with a native stack overflow (exit 139, no Python error).
//!
//! Its own test binary, so a crash fails this target by name.

use ironstream_dag::compile_json;
use std::path::PathBuf;

#[test]
fn three_co_terminal_bars_union_without_crashing() {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nodes/coterminal_bars.json");
    let raw = std::fs::read_to_string(&p).unwrap();
    let r = compile_json(&raw).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let v: f64 = r.parts.iter().map(|p| p.solid.volume()).sum();
    // Each bar alone: b0 ~ 181.0e3, b1 ~ 82.5e3, b2 ~ 82.5e3 (mm^3); the union
    // loses only the small overlaps at the shared ends.
    assert!(v > 300e3 && v < 350e3, "union volume {v}");
}
