//! Viewer construction output (frames, planes, root-sketch SVG previews) and
//! the OCCT-style mesh tolerances. Expected strings are replicad's
//! `toSVGPaths()` / constructionElementsStore on the same doc-example DAGs
//! (kernel-replicad `src/bench/constructionReference.ts`).

use ironstream::prelude::MeshParams;
use ironstream_dag::{compile, dag::CompilerInputDag};
use std::path::PathBuf;

fn dag(name: &str) -> CompilerInputDag {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/construction")
        .join(name);
    CompilerInputDag::from_json(&std::fs::read_to_string(&p).unwrap()).unwrap()
}

#[test]
fn root_sketch_preview_matches_replicad() {
    let r = compile(&dag("circle_in_square.json"), MeshParams::default());
    let c = &r.construction;
    assert_eq!(c.sketches.len(), 1);
    let els = &c.sketches[0].elements;
    // The square is listed three times, the points and lines draw nothing.
    let types: Vec<&str> = els.iter().map(|e| e.type_name.as_str()).collect();
    assert_eq!(types, ["Square", "Square", "Circle", "Square"]);
    assert_eq!(
        els[0].paths,
        ["M -15 15 L 15 15 L 15 -15 L -15 -15 L -15 15 Z"]
    );
    assert_eq!(
        els[2].paths,
        ["M -30 0 A 30 30 0 0 1 30 0 A 30 30 0 0 1 -30 0 Z"]
    );
    assert_eq!(els[2].viewbox, "-31 -31 62 62");
    // Frames and planes: origin, xy_frame (child of origin), plane xy.
    let names: Vec<_> = c.frames.iter().map(|f| f.name.clone().unwrap()).collect();
    assert_eq!(names, ["origin", "xy_frame"]);
    assert_eq!(
        c.frames[1].parent_id.as_deref(),
        Some(c.frames[0].id.as_str())
    );
    assert_eq!(c.planes.len(), 1);
    assert_eq!(c.planes[0].name.as_deref(), Some("xy"));
}

#[test]
fn a_shape_occt_rejects_draws_nothing() {
    // The second pencil retraces its own edges (a zero-length edge for
    // OpenCascade): replicad shows only the first one.
    let r = compile(&dag("pencil_close.json"), MeshParams::default());
    let els = &r.construction.sketches[0].elements;
    assert_eq!(els.len(), 1);
    assert!(els[0].paths[0].starts_with("M 30 0 L 45 0 L 45 -3 L 43 -5 A "));
}

#[test]
fn parts_have_no_sketch_preview() {
    let r = compile(&dag("cylinder.json"), MeshParams::default());
    assert!(r.construction.sketches.is_empty());
    assert!(!r.construction.frames.is_empty());
}

#[test]
fn mesh_tolerances_follow_occt() {
    let mp = MeshParams::from_tolerances(1.0, 0.2);
    assert_eq!(mp.circle_segments, 32); // 2π / 0.2 = 31.4
    assert_eq!(mp.segs_for(10.0), 32);
    // A 500 mm circle at 32 segments sits 2.4 mm off: the 1 mm deflection
    // asks for 50 (rounded up to a multiple of 4).
    assert_eq!(mp.segs_for(500.0), 52);
    // Small circles keep the angular step: detail does not depend on size.
    assert_eq!(mp.segs_for(0.001), 32);
    // No tolerances = the kernel default, unchanged.
    let d = MeshParams::default();
    assert_eq!(
        format!("{d:?}"),
        format!("{:?}", MeshParams::from_tolerances(0.0, 0.0))
    );
    assert_eq!(d.segs_for(500.0), 64);

    let tris = |mp: MeshParams| -> usize {
        compile(&dag("cylinder.json"), mp)
            .parts
            .iter()
            .map(|p| p.solid.mesh().tris.len())
            .sum()
    };
    let coarse = tris(MeshParams::from_tolerances(1.0, 0.2));
    let default = tris(MeshParams::default());
    let fine = tris(MeshParams::from_tolerances(0.01, 0.05));
    assert!(
        coarse < default && default < fine,
        "{coarse} {default} {fine}"
    );
}
