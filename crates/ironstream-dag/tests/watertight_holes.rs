//! Planar faces with many holes stay watertight (cadbuildr/monorepo#2491).
//!
//! Fixtures are foundation DAGs: `plate_row_of_holes` is a 60 x 10 x 3 plate
//! with six Ø3.2 holes in a row along X (the minimal case), and
//! `chassis_plate_110x80` is `cadbuildr-robotics` `ChassisPlate(110, 80)`: a
//! rounded deck with a 10 mm grid of M3 holes and two wire slots.

use ironstream_dag::compile_json;
use std::path::PathBuf;

fn fixture(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Open edges summed over every part, after welding at 1e-6.
fn open_edges(rel: &str) -> usize {
    let r = compile_json(&fixture(rel)).unwrap();
    assert!(r.errors.is_empty(), "{rel}: {:?}", r.errors);
    assert!(!r.parts.is_empty(), "{rel}: no parts");
    r.parts.iter().map(|p| p.solid.mesh().open_edge_count(1e-6)).sum()
}

#[test]
fn plate_with_a_row_of_six_holes_is_closed() {
    assert_eq!(open_edges("holes/plate_row_of_holes.json"), 0);
}

#[test]
fn chassis_plate_110x80_is_closed() {
    assert_eq!(open_edges("holes/chassis_plate_110x80.json"), 0);
}
