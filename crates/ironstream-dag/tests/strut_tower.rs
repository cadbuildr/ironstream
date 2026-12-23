//! Round struts that meet at shared corners, all in one Part: the welded
//! launch escape tower of the Saturn V (cadbuildr/monorepo#2660). Where the
//! bars cross at shallow angles the union leaves sliver triangles, whose own
//! vertices test as spanning their own plane. Without the rule that a
//! partition plane always absorbs the polygon it came from (#23), the tree
//! build picks that plane again for ever: a stack overflow that takes the
//! process down while the build was recursive (before #16, and released as
//! cadbuildr-ironstream 0.5.0), an endless loop after.
//!
//! The expected volumes do not come from the kernel: they are point-sampling
//! estimates (standard error under 0.01%) from the axes, radii and cuts.
//!
//! All bars go into one union, each cut by the others as drawn. As a chain of
//! unions every step cut the needles the one before had left, and the full
//! tower ended with thousands of torn edges and 118,000 triangles.
//!
//! The fixtures are not in `fixtures/nodes`: `session.rs` compares two builds
//! of everything there to 1e-9, and the pinched edges left in the tower make
//! its volume depend on the part's position beyond that.
//!
//! Its own test binary, so a crash fails this target by name.

use ironstream_dag::compile_json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

/// Far above what a debug build needs; an endless build fails here by name.
const DEADLINE: Duration = Duration::from_secs(300);

/// Build the one-part fixture `name`, compare its volume with `expected` and
/// check its mesh: no holes, at most `pinched` edges with more than two
/// triangles, at most `max_tris` triangles.
fn build(name: &'static str, expected: f64, pinched: usize, max_tris: usize) {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/struts")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || done.send(compile_json(&raw)));
    let r = result
        .recv_timeout(DEADLINE)
        .unwrap_or_else(|e| panic!("{name}: no result ({e})"))
        .unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    assert_eq!(r.parts.len(), 1, "{name}: parts");
    let v = r.parts[0].solid.volume();
    // The 64-gon sections take off 0.16%.
    let off = (v - expected) / expected;
    assert!(
        off.abs() < 0.005,
        "{name}: volume {v:.0}, expected {expected:.0}"
    );
    let m = r.parts[0].solid.mesh().welded(1e-6);
    let mut edges: HashMap<(usize, usize), (usize, i64)> = HashMap::new();
    for t in &m.tris {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            let e = edges.entry((a.min(b), a.max(b))).or_default();
            e.0 += 1;
            e.1 += if a < b { 1 } else { -1 };
        }
    }
    let holes = edges.values().filter(|e| e.1 != 0).count();
    assert_eq!(holes, 0, "{name}: edges not matched by a neighbour");
    let many = edges.values().filter(|e| e.0 != 2).count();
    assert!(
        many <= pinched,
        "{name}: {many} edges with over two triangles"
    );
    let n = m.tris.len();
    assert!(n <= max_tris, "{name}: {n} triangles");
}

/// The smallest case that needs the rule: five bars and one bore.
#[test]
fn bars_meeting_at_a_corner_union() {
    build("corner_union", 17_825_022.0, 0, 3_000);
}

/// The smallest case that crashed cadbuildr-ironstream 0.5.0.
#[test]
fn ten_bars_union() {
    build("ten_bars", 20_472_881.0, 0, 5_000);
}

/// The real part: 28 struts, eight end bosses, their windows and bores.
#[test]
fn welded_tower_builds() {
    build("welded_tower", 91_120_734.0, 20, 40_000);
}
