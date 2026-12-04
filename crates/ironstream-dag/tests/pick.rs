//! Feature picking (`Compiler::feature_history` + `FeatureHistory::pick`),
//! on the fixtures and expectations of the Replicad adapter's
//! `pickFeature.test.ts` (cadbuildr monorepo, kernel-replicad).
//!
//! - pick_plate_hole_fillet: [plate 60×40×10 (z 0..10), Ø8 through hole at
//!   (15, 0), Fillet r=5 of the plate's 4 vertical edges (replaces the plate
//!   in place)].
//! - fillet_edges_body: [flange 20×20×5, collar 10×10 z 5..15,
//!   fillet_edges(1) on the body so far, block 4×4×4 at (-30, 0)].

use ironstream::face_topology::face_topology;
use ironstream::gp::Pnt;
use ironstream::prelude::MeshParams;
use ironstream_dag::{dag::CompilerInputDag, Compiler};
use std::path::PathBuf;

fn load(name: &str) -> CompilerInputDag {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pick")
        .join(name);
    CompilerInputDag::from_json(&std::fs::read_to_string(&p).unwrap()).unwrap()
}

fn ops(dag: &CompilerInputDag) -> Vec<String> {
    ironstream_dag::dag::dep_ids(&dag.node(&dag.root_node_id).unwrap().deps, "operations")
}

#[test]
fn plate_hole_fillet_picks_like_replicad() {
    let dag = load("pick_plate_hole_fillet.json");
    let ops = ops(&dag);
    let mut c = Compiler::new(MeshParams::default());
    let r = c.compile(&dag);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let h = c.feature_history(&dag, &dag.root_node_id).expect("history");
    let pick = |x: f64, y: f64, z: f64| h.pick(Pnt::new(x, y, z)).map(|p| p.node_id);

    // hole wall -> the hole
    assert_eq!(pick(19.0, 0.0, 5.0).as_deref(), Some(ops[1].as_str()));
    assert_eq!(pick(15.0, 4.0, 9.0).as_deref(), Some(ops[1].as_str()));
    // top face away from the hole -> the plate
    assert_eq!(pick(-10.0, 10.0, 10.0).as_deref(), Some(ops[0].as_str()));
    assert_eq!(pick(24.0, -10.0, 10.0).as_deref(), Some(ops[0].as_str()));
    // fillet round -> the fillet
    let k = std::f64::consts::FRAC_1_SQRT_2 * 5.0;
    assert_eq!(
        pick(25.0 + k, 15.0 + k, 5.0).as_deref(),
        Some(ops[2].as_str())
    );
    assert_eq!(
        pick(-25.0 - k, -15.0 - k, 1.0).as_deref(),
        Some(ops[2].as_str())
    );
    // bottom and side faces -> the plate
    assert_eq!(pick(-10.0, -10.0, 0.0).as_deref(), Some(ops[0].as_str()));
    assert_eq!(pick(30.0, 0.0, 5.0).as_deref(), Some(ops[0].as_str()));
    // 0.2 mm inside the hole is projected onto the wall
    let p = h.pick(Pnt::new(18.8, 0.0, 5.0)).unwrap();
    assert_eq!(p.node_id, ops[1]);
    assert!(p.distance < 0.25, "{}", p.distance);
    // off the part
    assert!(h.pick(Pnt::new(0.0, 0.0, 50.0)).is_none());
}

#[test]
fn fillet_on_body_so_far_picks_like_replicad() {
    let dag = load("fillet_edges_body.json");
    let ops = ops(&dag);
    let mut c = Compiler::new(MeshParams::default());
    let r = c.compile(&dag);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let h = c.feature_history(&dag, &dag.root_node_id).expect("history");
    let pick = |x: f64, y: f64, z: f64| h.pick(Pnt::new(x, y, z)).map(|p| p.node_id);
    let k = std::f64::consts::FRAC_1_SQRT_2;
    assert_eq!(pick(10.0, 0.0, 2.5).as_deref(), Some(ops[0].as_str())); // flange side
    assert_eq!(pick(5.0, 0.0, 10.0).as_deref(), Some(ops[1].as_str())); // collar side
    assert_eq!(
        pick(9.0 + k, 0.0, 4.0 + k).as_deref(),
        Some(ops[2].as_str())
    ); // round
    assert_eq!(pick(-30.0, 0.0, 4.0).as_deref(), Some(ops[3].as_str())); // block after the fillet
}

#[test]
fn feature_history_is_none_for_non_parts() {
    let dag = load("pick_plate_hole_fillet.json");
    let ops = ops(&dag);
    let mut c = Compiler::new(MeshParams::default());
    c.compile(&dag);
    assert!(c.feature_history(&dag, &ops[0]).is_none());
    assert!(c.feature_history(&dag, "nope").is_none());
}

#[test]
fn plate_hole_fillet_faces_and_edges() {
    let dag = load("pick_plate_hole_fillet.json");
    let r = ironstream_dag::compile(&dag, MeshParams::default());
    let topo = face_topology(&r.parts[0].solid);
    // OCCT: 6 plate faces + 4 rounds + the bore = 11 (the faces Replicad
    // reports): the unhinted rounds stay apart from their tangent sides.
    assert_eq!(topo.face_count, 11);
    // OCCT's 27 less the bore's seam: 8 + 8 outline, 8 tangent lines, 2 rims.
    assert_eq!(topo.edges.len(), 26);
    assert_eq!(topo.tri_face.len(), r.parts[0].solid.mesh().tris.len());
}
