//! Parity cases from the CADbuildr stdlib fasteners (#2257 bench, kernel-api
//! IronStream vs Replicad), checked against closed-form volumes.
//!
//! - `thread_nut_insert_bore`: an ISO 7040 M8 nylon-insert nut. A hex
//!   (s 13, m 6.8) with a collar, a thread bore r 4 through the hex, an insert
//!   bore r 3.3235 (D1/2) through the collar, then an internal M8x1.25 thread
//!   sweep and a chamfer cut. Both bores are coaxial with the thread. The
//!   thread fold took the nearest one, the insert bore, which the ridge does
//!   not overlap, and dropped the crests (+0.45 mm3 instead of ~23.5).
//! - `lathe_rivet_dome`: an ISO 15977 4 x 10 blind rivet, two lathes: a
//!   sleeve whose dome profile runs back down the bore line (r = 1.275) and
//!   a mandrel touching it at z = 0. Pappus gives 115.68 + 204.68 mm3.

use ironstream_dag::{compile_json, CompileResult};
use std::f64::consts::PI;
use std::path::PathBuf;

fn build(name: &str) -> CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/stdlib")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let r = compile_json(&raw).unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    assert_eq!(r.parts.len(), 1);
    r
}

fn rel(a: f64, b: f64) -> f64 {
    (a - b).abs() / b.abs()
}

/// Exact volume of the nylon-insert nut without its thread, plus the thread
/// crests inside the r = 4 bore, minus the chamfer: the CADbuildr Replicad
/// (OCCT) build of the same DAG measures 840.3 mm3.
#[test]
fn internal_thread_folds_into_its_own_bore_not_the_insert_bore() {
    let r = build("thread_nut_insert_bore");
    let v = r.parts[0].solid.volume();
    let (s, m, h) = (13.0f64, 6.8f64, 9.5f64);
    let hex = 3f64.sqrt() / 2.0 * s * s * m;
    let (rc, ch) = (0.45 * s, 0.5 * (h - m));
    let collar = PI * rc * rc * ch + PI * ch / 3.0 * (rc * rc + rc * (rc - ch) + (rc - ch).powi(2));
    let bore = PI * 4.0f64.powi(2) * m;
    let insert = PI * 3.3235f64.powi(2) * (h - m);
    // ISO internal thread ridge inside r = 4: a trapezoid 3H/8 deep, 5P/8 wide
    // at the wall and P/4 at the crest, centroid near r = 3.80, over
    // (m - P) / P turns.
    let (p, hh) = (1.25f64, 1.25 * 3f64.sqrt() / 2.0);
    let crest_area = (5.0 * p / 8.0 + p / 4.0) / 2.0 * (3.0 * hh / 8.0);
    let crests = crest_area * 2.0 * PI * 3.80 * (m - p) / p;
    let plain = hex + collar - bore - insert;
    assert!(crests > 20.0, "crests {crests:.1}");
    // the chamfer cut removes ~2.4 mm3; the tessellated bore is a little
    // smaller than the circle
    assert!(
        v > plain + 0.8 * crests - 5.0,
        "volume {v:.2}: the thread crests are missing (plain body {plain:.2}, crests {crests:.2})"
    );
    assert!(rel(v, 840.3) < 0.01, "volume {v:.2} vs Replicad 840.3");
}

#[test]
fn rivet_sleeve_and_mandrel_match_pappus() {
    let r = build("lathe_rivet_dome");
    let v = r.parts[0].solid.volume();
    let pappus = 115.680 + 204.680;
    assert!(rel(v, pappus) < 0.01, "volume {v:.2} vs Pappus {pappus:.2}");
}
