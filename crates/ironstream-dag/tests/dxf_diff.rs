//! Sheet-metal flat-pattern DXF export and geometry diff, the two viewer
//! operations the IronStream adapter used to hand to replicad.
//!
//! Fixtures (`fixtures/nodes`) are foundation doc-example DAGs; the
//! references are what replicad (OpenCascade.js) returns for the same DAG
//! (kernel-replicad `src/bench/dxfDiffReference.ts`).

use ironstream_dag::{compile_json, diff, dxf, CompileResult, Compiler};
use std::path::PathBuf;

fn fixture(name: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn build(name: &str) -> CompileResult {
    let r = compile_json(&fixture(&format!("{name}.json"))).unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    r
}

#[test]
fn unfolded_bracket_dxf_is_replicads_file() {
    let r = build("sm_unfolded_bracket");
    assert_eq!(r.parts.len(), 1);
    let pattern = r
        .flat_patterns
        .get(&r.parts[0].node_id)
        .expect("the unfolded part has a flat pattern");
    // flange, flange, bend-allowance strip; one bend
    assert_eq!(pattern.outlines.len(), 3);
    assert_eq!(pattern.bend_lines.len(), 1);
    assert_eq!(
        dxf::write_dxf(pattern),
        fixture("sm_unfolded_bracket.replicad.dxf")
    );
}

#[test]
fn hat_channel_bends_up_and_down() {
    let r = build("sm_hat_channel");
    let with: Vec<_> = r
        .parts
        .iter()
        .filter_map(|p| r.flat_patterns.get(&p.node_id))
        .collect();
    // the folded part has none, the unfolded one has one (as replicad)
    assert_eq!(with.len(), 1);
    let p = with[0];
    assert_eq!(p.outlines.len(), 9);
    let up = p.bend_lines.iter().filter(|b| b.angle >= 0.0).count();
    assert_eq!((up, p.bend_lines.len() - up), (2, 2));
}

#[test]
fn instanced_and_cached_parts_keep_their_pattern() {
    let json = fixture("sm_unfolded_bracket.json");
    let input = ironstream_dag::dag::CompilerInputDag::from_json(&json).unwrap();
    let mut c = Compiler::new(Default::default());
    let first = c.compile(&input);
    // the second compile reuses the cached part: its ops are not rebuilt
    let second = c.compile(&input);
    assert_eq!(second.stats.parts_built, 0);
    let id = &first.parts[0].node_id;
    assert_eq!(first.flat_patterns.get(id), second.flat_patterns.get(id));
    assert!(second.flat_patterns.contains_key(id));
}

#[test]
fn diff_of_a_grown_cube_matches_replicad() {
    let a = build("diff_cube");
    let b = build("diff_cube_grow");
    let d = diff::diff(&a.parts, &b.parts);
    // replicad: added 9576, removed 0, common 8000 (a 20 mm cube grown to 26)
    assert!(
        (d.added.volume() - 9576.0).abs() < 1e-6,
        "{}",
        d.added.volume()
    );
    assert!(d.removed.is_empty() || d.removed.volume().abs() < 1e-9);
    assert!(
        (d.common.volume() - 8000.0).abs() < 1e-6,
        "{}",
        d.common.volume()
    );
}

#[test]
fn diff_of_identical_versions_is_all_common_and_of_nothing_all_added() {
    let a = build("diff_cube");
    let d = diff::diff(&a.parts, &a.parts);
    assert!(d.added.is_empty() && d.removed.is_empty());
    assert!((d.common.volume() - 8000.0).abs() < 1e-6);
    let d = diff::diff(&[], &a.parts);
    assert!((d.added.volume() - 8000.0).abs() < 1e-6);
    assert!(d.removed.is_empty() && d.common.is_empty());
    let d = diff::diff(&a.parts, &[]);
    assert!((d.removed.volume() - 8000.0).abs() < 1e-6);
}
