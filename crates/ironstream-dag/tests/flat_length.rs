//! Flat patterns have the right length: the flat sides between the bends plus
//! one bend allowance per bend, worked out by hand.
//!
//! All three doc examples use t = 2, r = 1, K = 0.44 and 90° material-inside
//! bends. Such a bend takes the last r + t = 3 mm of its parent flange, and the
//! flat pattern has a strip of (r + K·t)·π/2 = 2.953 mm there instead.

use ironstream_dag::{compile_json, state::PartResult, CompileResult};
use std::f64::consts::FRAC_PI_2;
use std::path::PathBuf;

const T: f64 = 2.0;
const SETBACK: f64 = 1.0 + T;
const ALLOWANCE: f64 = (1.0 + 0.44 * T) * FRAC_PI_2;

fn build(name: &str) -> CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    let r = compile_json(&std::fs::read_to_string(p).unwrap()).unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    r
}

fn size(p: &PartResult, k: usize) -> f64 {
    let b = p.solid.bbox();
    b.max[k] - b.min[k]
}

/// The part lying flat (one sheet thick), and the others.
fn flat_and_rest(r: &CompileResult) -> (&PartResult, Vec<&PartResult>) {
    let (flat, rest): (Vec<_>, Vec<_>) = r.parts.iter().partition(|p| size(p, 2) < T + 0.1);
    assert_eq!(flat.len(), 1);
    (flat[0], rest)
}

/// The pattern is `length` × `width` in the sheet's own frame (the examples turn
/// some parts in the scene), and the part is that plate with no holes.
fn assert_flat(r: &CompileResult, p: &PartResult, width: f64, length: f64) {
    let outlines = &r.flat_patterns[&p.node_id].outlines;
    let ys = || {
        outlines
            .iter()
            .flat_map(|o| o.polyline.iter().map(|q| q[1]))
    };
    let l = ys().fold(f64::MIN, f64::max) - ys().fold(f64::MAX, f64::min);
    assert!((l - length).abs() < 1e-6, "{l} vs {length}");
    let v = p.solid.volume();
    assert!((v - width * length * T).abs() < 1e-3, "volume {v}");
}

#[test]
fn one_bend() {
    // L-bracket: 40 mm base, 20 mm wall, 60 wide.
    let r = build("sm_unfolded_bracket");
    let length = 40.0 - SETBACK + ALLOWANCE + 20.0;
    assert!((length - 59.953).abs() < 1e-3);
    assert_flat(&r, &r.parts[0], 60.0, length);
}

#[test]
fn four_bends_in_a_row() {
    // Hat channel: 30 mm web, two 20 mm walls, two 12 mm feet, 80 wide. The web
    // gives up a setback at each side, each wall one at its foot.
    let r = build("sm_hat_channel");
    let length = 30.0 + 2.0 * 20.0 + 2.0 * 12.0 + 4.0 * (ALLOWANCE - SETBACK);
    assert!((length - 93.812).abs() < 1e-3);
    assert_flat(&r, flat_and_rest(&r).0, 80.0, length);
}

#[test]
fn two_bends_and_one_refolded() {
    // U-channel: 40 mm base, two 25 mm walls, 80 wide; folded, flat, and with
    // only the front wall folded back up.
    let r = build("sm_partial_fold");
    let (flat, rest) = flat_and_rest(&r);
    let length = 40.0 + 2.0 * (ALLOWANCE - SETBACK + 25.0);
    assert!((length - 89.906).abs() < 1e-3);
    assert_flat(&r, flat, 80.0, length);

    // The refolded bend stands where the folded body has it (the wall top at
    // the same height), and the back wall lies where the flat pattern has it.
    let (partial, folded) = if size(rest[0], 1) > size(rest[1], 1) {
        (rest[0], rest[1])
    } else {
        (rest[1], rest[0])
    };
    let (p, u, f) = (partial.solid.bbox(), folded.solid.bbox(), flat.solid.bbox());
    assert!((p.max[2] - u.max[2]).abs() < 1e-6);
    assert!((p.min[1] - u.min[1]).abs() < 1e-6);
    assert!((p.max[1] - f.max[1]).abs() < 1e-6);
    // Refolding swaps the flat strip for a bend with its middle fibre at t/2.
    let bend = (1.0 + T / 2.0) * FRAC_PI_2;
    let expected = 80.0 * T * (length - ALLOWANCE + bend);
    let v = partial.solid.volume();
    assert!((v / expected - 1.0).abs() < 1e-3, "{v} vs {expected}");
}

#[test]
fn a_corner_relief_goes_through_the_bends_beside_it() {
    // The Ø8 relief sits where two bends meet, so in the flat pattern it lies
    // mostly over their strips. Replicad (OpenCascade): 7716.08 mm³.
    let r = build("sm_corner_relief");
    let v = flat_and_rest(&r).0.solid.volume();
    assert!((v - 7716.08).abs() < 0.5, "{v}");
}
