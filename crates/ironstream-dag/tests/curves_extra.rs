//! Bezier, BSpline, Offset2D, Trace, CompositeCurve, ProjectedCurve and
//! Project. Each fixture (`fixtures/nodes/curves_*.json`, foundation DAGs)
//! builds a solid whose shape depends on the node; the expected volume and
//! bounds are OCCT's (kernel-replicad through doc_parity), held to the
//! bench's match tolerances (volume 2 %, bbox 1 % of the diagonal).

use ironstream_dag::compile_json;
use std::path::PathBuf;

fn compile(name: &str) -> ironstream_dag::CompileResult {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let r = compile_json(&raw).unwrap();
    assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
    assert!(r.unsupported.is_empty(), "{name}: {:?}", r.unsupported);
    r
}

fn check(name: &str, volume: f64, lo: [f64; 3], hi: [f64; 3]) {
    let r = compile(name);
    let v: f64 = r.parts.iter().map(|p| p.solid.volume().abs()).sum();
    assert!(
        (v / volume - 1.0).abs() <= 0.02,
        "{name}: volume {v:.2}, OCCT {volume:.2}"
    );
    let mut blo = [f64::INFINITY; 3];
    let mut bhi = [f64::NEG_INFINITY; 3];
    for p in &r.parts {
        let b = p.solid.bbox();
        for k in 0..3 {
            blo[k] = blo[k].min(b.min[k]);
            bhi[k] = bhi[k].max(b.max[k]);
        }
    }
    let diag = (0..3).map(|k| (hi[k] - lo[k]).powi(2)).sum::<f64>().sqrt();
    for k in 0..3 {
        assert!(
            (blo[k] - lo[k]).abs() <= 0.01 * diag && (bhi[k] - hi[k]).abs() <= 0.01 * diag,
            "{name}: bbox {blo:?}..{bhi:?}, OCCT {lo:?}..{hi:?}"
        );
    }
}

#[test]
fn bezier_closes_a_shape() {
    check("curves_bezier", 7994.86, [0.0, 0.0, 0.0], [44.33, 27.5, 8.0]);
}

#[test]
fn bspline_starts_tangent_to_the_edge_before() {
    check("curves_bspline", 5723.47, [0.0, 0.0, 0.0], [42.261, 35.109, 6.0]);
}

#[test]
fn offset2d_grows_with_round_corners() {
    check("curves_offset2d_out", 4181.64, [-3.0, -3.0, 0.0], [33.0, 28.0, 5.0]);
}

#[test]
fn offset2d_shrinks_and_grows_a_circle() {
    check("curves_offset2d_in", 2973.59, [3.0, 2.002, 0.0], [68.0, 27.0, 5.0]);
}

#[test]
fn trace_is_a_round_capped_stroke() {
    check("curves_trace", 906.91, [-2.0, -2.0, 0.0], [32.0, 32.0, 3.0]);
}

#[test]
fn composite_curve_chains_and_flips() {
    check(
        "curves_composite",
        1481.09,
        [-2.186, -7.499, -1.715],
        [42.186, 7.499, 61.715],
    );
}

#[test]
fn projected_curve_flattens_onto_a_plane() {
    check(
        "curves_projected_curve",
        958.67,
        [-1.894, -2.0, 0.582],
        [46.922, 2.0, 28.397],
    );
}

#[test]
fn project_footprint_is_a_flat_sheet() {
    // a 4x4x5 reference box plus the footprint sheet (no volume)
    check("curves_project", 80.0, [0.0, -3.586, 0.0], [32.555, 19.438, 10.0]);
    let r = compile("curves_project");
    let mut area = 0.0;
    for p in &r.parts {
        let m = p.solid.mesh();
        for t in &m.tris {
            let (a, b, c) = (m.verts[t[0]], m.verts[t[1]], m.verts[t[2]]);
            if a.z.abs() < 1e-9 && b.z.abs() < 1e-9 && c.z.abs() < 1e-9 {
                area += (b - a).cross(c - a).norm() / 2.0;
            }
        }
    }
    // OCCT's footprint face: 476.727
    assert!((area - 476.727).abs() < 0.01, "footprint area {area}");
}
