//! Round struts that meet at shared corners, all in one Part: the welded
//! launch escape tower of the Saturn V (cadbuildr/monorepo#2660). Released
//! kernels up to cadbuildr-ironstream 0.5.0 built the partition tree by
//! recursion, which never ended on these unions: the CSG thread ran out of
//! stack and took the whole process down (bus error, no Python error).
//!
//! The expected volumes do not come from the kernel: they are point-sampling
//! estimates (standard error under 0.01%) from the bar axes, radii and cuts.
//!
//! Its own test binary, so a crash fails this target by name.

use ironstream_dag::compile_json;
use std::path::PathBuf;

/// Build the one-part fixture `name` and compare its volume with `expected`.
fn build(name: &str, expected: f64) {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let r = compile_json(&raw).unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    assert_eq!(r.parts.len(), 1, "{name}: parts");
    let v = r.parts[0].solid.volume();
    let off = (v - expected) / expected;
    println!("{name}: volume {v:.0}, expected {expected:.0} ({:+.3}%)", off * 100.0);
    // Tight enough to tell the union from the plain sum of the bars, which is
    // 2% larger on the ten bars; the 64-gon sections take off 0.16%.
    assert!(off.abs() < 0.01, "{name}: volume {v:.0}, expected {expected:.0}");
}

/// The smallest failing case: drop any one of the ten bars and 0.5.0 builds it.
#[test]
fn ten_struts_meeting_at_shared_corners_union() {
    build("strut_tower_bars", 20_472_881.0);
}

/// The real part: 28 struts, eight end bosses, their windows and bores.
#[test]
fn welded_tower_part_builds() {
    build("strut_tower_welded", 91_120_734.0);
}
