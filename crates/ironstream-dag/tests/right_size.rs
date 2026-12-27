//! Small designs whose volume and surface area follow from the drawing. Each
//! one came out closed, or nearly, with no error and the wrong size.

use ironstream_dag::compile_json;
use std::f64::consts::PI;

/// Builds the fixture and compares both sizes, within what 64-sided circles
/// give away. Area too: a face of no thickness changes only that.
fn check(name: &str, volume: f64, area: f64) {
    let path = format!("{}/tests/fixtures/nodes/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let r = compile_json(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(r.errors, Vec::<String>::new(), "{name}");
    let s = &r.parts[0].solid;
    assert_eq!(s.open_edges(), 0, "{name}: open edges");
    let (v, m, a) = (s.volume(), s.mesh().signed_volume(), s.surface_area());
    assert!((v / volume - 1.0).abs() < 2e-3, "{name}: volume {v}, not {volume}");
    assert!((m / volume - 1.0).abs() < 2e-3, "{name}: mesh volume {m}, not {volume}");
    assert!((a / area - 1.0).abs() < 2e-3, "{name}: area {a}, not {area}");
}

/// Area and arc length of the piece of a disc of radius `r` beyond a line at `h`.
fn segment(r: f64, h: f64) -> (f64, f64) {
    let a = (h / r).acos();
    (r * r * a - h * (r * r - h * h).sqrt(), 2.0 * a * r)
}

/// A mirrored feature was inside out: a boss took material away.
#[test]
fn a_mirrored_feature_is_the_same_feature() {
    let (plate, sides, disc) = (60.0 * 20.0 * 5.0, 2.0 * 60.0 * 20.0 + 2.0 * 80.0 * 5.0, PI * 36.0);
    let round = 2.0 * PI * 6.0;
    check("boss_mirrored", plate + 2.0 * disc * 10.0, sides + 2.0 * round * 10.0);
    check("hole_mirrored", plate - 2.0 * disc * 5.0, sides + 2.0 * (round * 5.0 - 2.0 * disc));
}

/// Every point of a double D lies on one circle: it was taken for the circle.
#[test]
fn a_double_d_is_not_a_circle() {
    let (seg, arc) = segment(10.0, 7.0);
    let face = PI * 100.0 - 2.0 * seg;
    let edge = 2.0 * PI * 10.0 - 2.0 * arc + 4.0 * 51.0f64.sqrt();
    check("double_d_shaft", face * 30.0, 2.0 * face + edge * 30.0);
    let panel = 80.0 * 40.0 - face - PI * 4.0;
    check("double_d_cutout", panel * 3.0, 2.0 * panel + (240.0 + edge + 4.0 * PI) * 3.0);
}

/// A round groove along the top of a bar was skipped without a word.
#[test]
fn a_groove_along_a_bar_is_cut() {
    let (seg, arc) = segment(2.5, 1.0);
    let face = 60.0 * 20.0 - (4.0 - PI) * 9.0;
    let edge = 2.0 * (54.0 + 14.0) + 2.0 * PI * 3.0;
    // the bar's top corners are round, so the groove is a little shorter than 60
    let chord = 2.0 * (2.5f64 * 2.5 - 1.0).sqrt();
    check("groove_along_bar", face * 30.0 - seg * 58.0, 2.0 * face + edge * 30.0 + (arc - chord) * 56.0);
}

/// A hole along one leg of an L left faces of no thickness across the notch.
#[test]
fn a_hole_along_a_leg_leaves_nothing_in_the_notch() {
    check("l_cross_drilled", 14_000.0 - PI * 9.0 * 40.0, 4_600.0 + 2.0 * PI * 3.0 * 40.0 - 2.0 * PI * 9.0);
}
