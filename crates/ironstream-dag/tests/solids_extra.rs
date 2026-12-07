//! Wedge, Section and variable-radius Fillet (FilletRadiusPoint).
//!
//! Fixtures (`fixtures/nodes`) are foundation DAGs; the reference volumes are
//! OCCT's (replicad + OpenCascade.js) for the same DAG, from the doc-parity
//! bench.

use ironstream::prelude::*;
use ironstream_dag::{compile_json, CompileResult};
use std::path::PathBuf;

fn build(name: &str) -> CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let r = compile_json(&raw).unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    assert!(r.unsupported.is_empty(), "{name}: {:?}", r.unsupported);
    r
}

fn volume(r: &CompileResult) -> f64 {
    r.parts.iter().map(|p| p.solid.volume()).sum()
}

fn rel(a: f64, b: f64) -> f64 {
    (a - b).abs() / b.abs()
}

/// Volume of the solid inside a small cube centred on `c`.
fn probe(s: &Solid, c: Pnt) -> f64 {
    let h = 0.1;
    common(s, &make_box(Pnt::new(c.x - h, c.y - h, c.z - h), 2.0 * h, 2.0 * h, 2.0 * h)).volume()
}

#[test]
fn wedge_is_a_trapezoid_prism_on_its_center() {
    // center (5, -3), dx 40, dy 20, dz 15, ltx 12
    let r = build("wedge_offset");
    assert!((volume(&r) - 7800.0).abs() < 1e-6);
    let b = r.parts[0].solid.bbox();
    for (k, (lo, hi)) in [(-15.0, 25.0), (-13.0, 7.0), (0.0, 15.0)].iter().enumerate() {
        assert!((b.min[k] - lo).abs() < 1e-9 && (b.max[k] - hi).abs() < 1e-9, "{b:?}");
    }
    let r = build("wedge_union");
    assert!(rel(volume(&r), 6206.857119560242) < 1e-6);
}

#[test]
fn section_adds_no_volume() {
    // OCCT's section is a compound of edges: the part is the wedge alone
    let r = build("section_box");
    assert!((volume(&r) - 4000.0).abs() < 1e-6);
    let r = build("section_only");
    assert_eq!(volume(&r), 0.0);
}

#[test]
fn variable_fillet_follows_radius_points() {
    let r = build("variable_fillet_points");
    assert!(rel(volume(&r), 19797.506386416368) < 1e-3);
    let r = build("varfillet_vertical");
    assert!(rel(volume(&r), 47506.84188003597) < 1e-3);

    // back top edge of an 80 x 30 x 20 block, radius 2 -> 12 @ 0.2 -> 3 @ 0.5
    // -> 10 @ 0.8 -> 3, the edge running towards -X as OCCT orients it
    let r = build("varfillet_strong");
    let s = &r.parts[0].solid;
    assert!(rel(s.volume(), 46799.1717772769) < 1e-3);
    // 3.2 in from both faces: cut away where r = 12 (u = 0.2, x = 24), kept
    // where r = 10 (u = 0.8, x = -24)
    assert!(probe(s, Pnt::new(24.0, 15.0 - 3.2, 20.0 - 3.2)) < 1e-6);
    assert!(probe(s, Pnt::new(-24.0, 15.0 - 3.2, 20.0 - 3.2)) > 7e-3);
}
