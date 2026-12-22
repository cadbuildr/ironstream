//! `Compiler::compile_with` reports parts while the design still builds. What
//! it reports is what the result holds: a viewer shows it as a preview.

use ironstream::prelude::MeshParams;
use ironstream_dag::{dag::CompilerInputDag, Compiler};
use std::path::PathBuf;

type Seen = (String, String, usize, Option<(String, usize)>);

/// Compiles every small fixture with and without the callback.
#[test]
fn parts_are_reported_once_in_result_order_and_final() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut assemblies = 0;
    let mut paths: Vec<PathBuf> = ["corpus", "nodes", "session"]
        .iter()
        .flat_map(|dir| std::fs::read_dir(fixtures.join(dir)).unwrap())
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        // (the big ones take minutes in a debug build)
        .filter(|p| std::fs::metadata(p).unwrap().len() < 150_000)
        .collect();
    paths.sort();
    for path in paths {
        let Ok(input) = CompilerInputDag::from_json(&std::fs::read_to_string(&path).unwrap())
        else {
            continue;
        };
        let mut compiler = Compiler::new(MeshParams::default());
        // Cold, then warm: cached parts are reported like built ones.
        for run in ["cold", "warm"] {
            let mut seen: Vec<Seen> = Vec::new();
            let result = compiler.compile_with(&input, &mut |progress| {
                assert_eq!(progress.parts_done(), seen.len() + 1);
                let (part, local) = progress.part(seen.len()).unwrap();
                assert!(progress.part(seen.len() + 1).is_none());
                let shared = part
                    .instance
                    .as_ref()
                    .map(|i| (i.key.clone(), local.unwrap().mesh().tris.len()));
                seen.push((
                    part.node_id.clone(),
                    part.name.clone(),
                    part.solid.mesh().tris.len(),
                    shared,
                ));
            });
            let kept: Vec<Seen> = result
                .parts
                .iter()
                .map(|p| {
                    let shared = p.instance.as_ref().map(|i| {
                        let local = compiler.part_local(&i.key).unwrap();
                        (i.key.clone(), local.mesh().tris.len())
                    });
                    (
                        p.node_id.clone(),
                        p.name.clone(),
                        p.solid.mesh().tris.len(),
                        shared,
                    )
                })
                .collect();
            assert_eq!(seen, kept, "{run} {}", path.display());
            assemblies += (seen.len() > 1) as usize;
        }
    }
    assert!(assemblies > 2, "the fixtures have assemblies");
}
