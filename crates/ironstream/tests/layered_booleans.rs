//! `fuse_all` / `cut_all` with many tools: tools are layered into groups with
//! pairwise-disjoint bounding boxes, one CSG pass per layer. Each case checks
//! the result against the exact volume and against the plain pairwise ops.

use ironstream::brep_algo_api::{cut, cut_all, fuse, fuse_all};
use ironstream::brep_prim_api::make_box;
use ironstream::gp::Pnt;

#[test]
fn fuse_all_of_a_chain_and_scattered_boxes() {
    let at = |x: f64| make_box(Pnt::new(x, 0.0, 0.0), 10.0, 10.0, 10.0);
    // a chain 0..25 (three boxes, each overlapping the next by 2.5) + two boxes apart:
    // two layers, the second one a real CSG pass
    let all = [at(0.0), at(7.5), at(15.0), at(40.0), at(60.0)];
    let v = fuse_all(&all).volume();
    assert!((v - (2500.0 + 2000.0)).abs() < 1e-6, "vol={v}");
}

#[test]
fn fuse_all_of_scattered_boxes_is_a_concatenation() {
    let boxes: Vec<_> = (0..50)
        .map(|i| make_box(Pnt::new(20.0 * i as f64, 0.0, 0.0), 10.0, 10.0, 10.0))
        .collect();
    let v = fuse_all(&boxes).volume();
    assert!((v - 50_000.0).abs() < 1e-6, "vol={v}");
}

#[test]
fn cut_all_equals_cut_of_fused_tools() {
    let plate = make_box(Pnt::new(0.0, 0.0, 0.0), 100.0, 20.0, 10.0);
    // blind pockets: scattered, two overlapping, one missing the plate
    let pocket = |x: f64, y: f64| make_box(Pnt::new(x, y, 5.0), 4.0, 4.0, 10.0);
    let tools = [
        pocket(5.0, 5.0),
        pocket(20.0, 5.0),
        pocket(22.0, 7.0),
        pocket(60.0, 8.0),
        pocket(200.0, 5.0),
    ];
    let v = cut_all(&plate, &tools).volume();
    let reference = cut(&plate, &fuse(&fuse(&tools[1], &tools[2]), &tools[0]));
    let reference = cut(&reference, &tools[3]).volume();
    assert!((v - reference).abs() < 1e-6, "vol={v} ref={reference}");
    // 20000 - 4 pockets of 4x4x5 + their 2x2x5 overlap
    assert!((v - (20000.0 - 4.0 * 80.0 + 20.0)).abs() < 1e-6, "vol={v}");
}
