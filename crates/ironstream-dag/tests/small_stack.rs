//! The browser runs the wasm kernel in a Web Worker whose native stack is
//! around 1 MB, and a stack overflow there is an `unreachable` trap. A convex
//! tessellation (a sphere) turns into a BSP chain as deep as its face count,
//! so a recursive tree build overflowed that stack on 64 fused spheres while
//! the native build (CSG on a 256 MB thread) passed. This test runs the CSG
//! passes and the compile itself on 256 KB stacks so native CI catches it.
//! Native frames are much smaller than wasm ones: the recursive build still
//! fit in 1 MB natively but overflowed at 512 KB; the iterative one passes
//! at 32 KB.
//!
//! Its own test binary: the CSG stack size is process-global.

use ironstream_dag::compile_json;
use std::path::PathBuf;

const STACK: usize = 256 << 10;

fn build_small(name: &str) {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nodes")
        .join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    ironstream::bsp::set_csg_stack_size(STACK);
    let r = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || compile_json(&raw).map(|r| (r.errors.len(), r.parts.len())))
        .unwrap()
        .join()
        .unwrap_or_else(|_| panic!("{name}: build panicked on a 256 KB stack"))
        .unwrap();
    assert_eq!(r, (0, 1), "{name}: (errors, parts)");
}

#[test]
fn sixty_four_fused_spheres_build_on_a_browser_sized_stack() {
    build_small("many_spheres_64");
    build_small("many_blind_cuts_96");
}
