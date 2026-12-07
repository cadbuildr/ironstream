//! The session: parts in their own coordinates, and a cache that outlives the
//! process.
//!
//! The `session/*.json` fixtures are Foundation DAGs of a rack of three
//! identical drilled plates (`rack`), the same rack with one plate lifted
//! (`rack_moved`) or one plate with a wider hole (`rack_edited`), and a plate
//! with seven holes whose last hole is drawn on its own sketch or on the
//! plate's (`drilled_*`), at two diameters, and a rack whose middle plate
//! has a hole of radius zero, which the kernel cannot build (`rack_broken`).
//! A "new process" is a new `Session` on the same cache directory.

use ironstream_dag::dag::CompilerInputDag;
use ironstream_dag::session::{Build, Options, Session};
use std::path::PathBuf;

fn dag(name: &str) -> CompilerInputDag {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/session")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    CompilerInputDag::from_json(&text).unwrap()
}

fn cache(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ironstream-session-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn in_memory() -> Session {
    Session::new(Options::default()).unwrap()
}

fn on(dir: &PathBuf) -> Session {
    Session::new(Options {
        cache_dir: Some(dir.clone()),
        ..Options::default()
    })
    .unwrap()
}

/// Instance name → world translation.
fn placed(build: &Build) -> Vec<(String, [f64; 3])> {
    let mut out: Vec<(String, [f64; 3])> = build
        .instances
        .iter()
        .map(|i| (i.name.clone(), [i.transform[12], i.transform[13], i.transform[14]]))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
}

#[test]
fn identical_parts_are_one_mesh_and_many_placements() {
    let build = in_memory().build(&dag("rack"), None).unwrap();
    assert!(build.errors.is_empty(), "{:?}", build.errors);
    assert_eq!(build.instances.len(), 3);
    assert_eq!(build.meshes.len(), 1);
    assert_eq!(build.stats.parts_built, 1);
    assert_eq!(build.stats.parts_instanced, 2);
    // a 40 × 20 × 5 plate with a 4 mm hole: the hole is a polygon, a little
    // smaller than the circle
    let plate = build.meshes[0].volume;
    assert!(plate < 4000.0 && plate > 4000.0 - 3.15 * 4.0 * 5.0, "{plate}");
    assert!(close(build.volume(), 3.0 * plate));
    assert_eq!(build.stl().len(), 84 + 50 * build.triangles());
    assert_eq!(
        placed(&build).iter().map(|p| p.1).collect::<Vec<_>>(),
        vec![[0.0, 0.0, 0.0], [50.0, 0.0, 0.0], [100.0, 0.0, 0.0]]
    );
}

#[test]
fn the_same_session_does_not_build_a_shape_twice() {
    let mut session = in_memory();
    let first = session.build(&dag("rack"), None).unwrap();
    let moved = session.build(&dag("rack_moved"), None).unwrap();
    assert_eq!(moved.stats.parts_built, 0);
    assert_eq!(moved.stats.parts_cached, 3);
    assert!(close(moved.volume(), first.volume()));
    // the same DAG again: answered from the manifest held in memory
    let again = session.build(&dag("rack"), None).unwrap();
    assert!(again.stats.from_manifest);
    assert_eq!(again.stl(), first.stl());
}

#[test]
fn the_cache_outlives_the_session() {
    let dir = cache("outlives");
    let cold = on(&dir).build(&dag("rack"), None).unwrap();
    assert!(!cold.stats.from_manifest);
    assert_eq!(cold.stats.parts_built, 1);

    let again = on(&dir).build(&dag("rack"), None).unwrap();
    assert!(again.stats.from_manifest);
    assert_eq!((again.stats.parts_built, again.stats.ops_built), (0, 0));
    assert_eq!(again.stats.parts_from_disk, 1);
    assert_eq!(again.stl(), cold.stl());
    assert_eq!(placed(&again), placed(&cold));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_move_reuses_every_shape_and_an_edit_rebuilds_one() {
    let dir = cache("move-edit");
    let base = on(&dir).build(&dag("rack"), None).unwrap();

    let moved = on(&dir).build(&dag("rack_moved"), None).unwrap();
    assert!(!moved.stats.from_manifest);
    assert_eq!(moved.stats.parts_built, 0);
    assert_eq!(moved.stats.parts_cached, 3);
    assert_eq!(moved.stats.parts_from_disk, 1);
    assert_eq!(moved.meshes[0].key, base.meshes[0].key);
    assert!(close(moved.volume(), base.volume()));
    let (was, is) = (placed(&base), placed(&moved));
    let lifted: Vec<_> = was.iter().zip(&is).filter(|(a, b)| a != b).collect();
    assert_eq!(lifted.len(), 1);
    assert_eq!(lifted[0].1 .1[2] - lifted[0].0 .1[2], 30.0);

    let edited = on(&dir).build(&dag("rack_edited"), None).unwrap();
    assert_eq!(edited.stats.parts_built, 1);
    assert_eq!(edited.stats.parts_cached, 2);
    assert_eq!(edited.meshes.len(), 2);
    assert!(edited.volume() < base.volume());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_identity_answers_before_any_dag_is_handed_over() {
    let dir = cache("identity");
    let built = on(&dir).build(&dag("rack"), Some("rack-v1")).unwrap();
    assert!(!built.stats.from_manifest);

    let mut later = on(&dir);
    assert!(later.lookup("rack-v2").is_none());
    let found = later.lookup("rack-v1").expect("built by the session before");
    assert!(found.stats.from_manifest);
    assert_eq!(found.stl(), built.stl());
    assert_eq!(found.instances.len(), 3);
    // a session without a cache directory knows its own builds only
    assert!(in_memory().lookup("rack-v1").is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_edit_rebuilds_the_operations_it_reaches() {
    let mut session = in_memory();
    let first = session.build(&dag("drilled_own_4"), None).unwrap();
    assert_eq!(first.stats.ops_built, 8);
    let edited = session.build(&dag("drilled_own_6"), None).unwrap();
    assert_eq!(edited.stats.parts_built, 1);
    assert_eq!((edited.stats.ops_built, edited.stats.ops_cached), (1, 7));
    assert!(edited.volume() < first.volume());

    // An operation is keyed by its whole sketch: an edit on a shared sketch
    // rebuilds every operation drawn on it.
    session.build(&dag("drilled_shared_4"), None).unwrap();
    let shared = session.build(&dag("drilled_shared_6"), None).unwrap();
    assert_eq!((shared.stats.ops_built, shared.stats.ops_cached), (8, 0));
}

/// A feature the kernel could not build is reported by every build of that
/// DAG: nothing of a build with errors is kept, in memory or on disk.
#[test]
fn a_failed_feature_is_reported_every_time() {
    let dir = cache("broken");
    let input = dag("rack_broken");
    let mut session = on(&dir);
    let first = session.build(&input, Some("broken-v1")).unwrap();
    assert!(!first.errors.is_empty());
    assert_eq!(first.instances.len(), 3);
    // errors name nodes by the caller's ids, as a plain compile does
    let plain = ironstream_dag::compile(&input, Default::default());
    assert_eq!(first.errors, plain.errors);

    // the same session: again, and after builds answered from manifests
    for _ in 0..2 {
        let again = session.build(&input, Some("broken-v1")).unwrap();
        assert!(!again.stats.from_manifest);
        assert_eq!(again.errors, first.errors);
        assert!(session.build(&dag("rack"), None).unwrap().errors.is_empty());
        assert!(session.build(&dag("rack"), None).unwrap().stats.from_manifest);
    }
    assert!(session.lookup("broken-v1").is_none());

    // the next process: no stored build, and no stored part without its error
    let mut later = on(&dir);
    assert!(later.lookup("broken-v1").is_none());
    let rebuilt = later.build(&input, Some("broken-v1")).unwrap();
    assert_eq!(rebuilt.errors, first.errors);
    assert!(close(rebuilt.volume(), first.volume()));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A part made by a build that was not stored is written by the build that
/// is: a stored build never names a part file that does not exist.
#[test]
fn a_stored_build_has_all_its_parts_on_disk() {
    let dir = cache("complete");
    let mut session = on(&dir);
    session.build(&dag("rack_broken"), None).unwrap();
    let good = session.build(&dag("rack"), None).unwrap();
    assert!(good.errors.is_empty());

    let later = on(&dir).build(&dag("rack"), None).unwrap();
    assert!(later.stats.from_manifest);
    assert_eq!(later.stl(), good.stl());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A cache directory that cannot be used costs the cache, never the build.
#[test]
fn an_unusable_cache_directory_does_not_fail_a_build() {
    let file = cache("not-a-directory");
    std::fs::write(&file, b"in the way").unwrap();
    let mut session = on(&file);
    assert!(session.cache_error().is_some());
    let build = session.build(&dag("rack"), None).unwrap();
    assert!(build.errors.is_empty());
    assert_eq!(build.instances.len(), 3);
    // in memory it still remembers
    assert!(session.build(&dag("rack"), None).unwrap().stats.from_manifest);
    std::fs::remove_file(&file).unwrap();

    let dir = cache("usable");
    assert!(on(&dir).cache_error().is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn another_tolerance_is_another_cache() {
    let dir = cache("tolerance");
    on(&dir).build(&dag("rack"), None).unwrap();
    let mut finer = Session::new(Options {
        cache_dir: Some(dir.clone()),
        tolerances: Some((0.01, 0.1)),
        ..Options::default()
    })
    .unwrap();
    let build = finer.build(&dag("rack"), None).unwrap();
    assert!(!build.stats.from_manifest);
    assert_eq!(build.stats.parts_built, 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn key_order_and_number_spelling_do_not_change_the_identity() {
    let a = CompilerInputDag::from_json(
        r#"{"rootNodeId":"r","serializableNodes":{"FloatParameter":0},"DAG":{"r":{"type":0,"params":{"value":2,"unit":"mm"},"deps":{}}}}"#,
    )
    .unwrap();
    let b = CompilerInputDag::from_json(
        r#"{"DAG":{"r":{"deps":{},"params":{"unit":"mm","value":2.0},"type":0}},"serializableNodes":{"FloatParameter":0},"rootNodeId":"r"}"#,
    )
    .unwrap();
    let c = CompilerInputDag::from_json(
        r#"{"rootNodeId":"r","serializableNodes":{"FloatParameter":0},"DAG":{"r":{"type":0,"params":{"value":2.5,"unit":"mm"},"deps":{}}}}"#,
    )
    .unwrap();
    assert_eq!(a.content_key(), b.content_key());
    assert_ne!(a.content_key(), c.content_key());
}

/// Every fixture of the walker's own tests builds to the same parts through a
/// session as through a plain compile, cold and from the disk cache.
#[test]
fn a_session_builds_what_a_compile_builds() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let dir = cache("corpus");
    let mut checked = 0;
    for folder in ["corpus", "nodes", "construction", "pick", "session"] {
        let mut files: Vec<PathBuf> = std::fs::read_dir(root.join(folder))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let Ok(input) = CompilerInputDag::from_json(&text) else {
                continue;
            };
            let plain = ironstream_dag::compile(&input, Default::default());
            let volume: f64 = plain.parts.iter().map(|p| p.solid.volume()).sum();
            let names = |b: &Build| -> Vec<String> {
                let mut n: Vec<String> = b.instances.iter().map(|i| i.name.clone()).collect();
                n.sort();
                n
            };
            let mut expected: Vec<String> = plain.parts.iter().map(|p| p.name.clone()).collect();
            expected.sort();

            let cold = on(&dir).build(&input, None).unwrap();
            let what = file.display();
            assert_eq!(names(&cold), expected, "{what}");
            assert!(close(cold.volume(), volume), "{what}: {} vs {volume}", cold.volume());
            // the same messages, under the caller's node ids
            assert_eq!(cold.errors, plain.errors, "{what}");
            assert_eq!(cold.unsupported, plain.unsupported, "{what}");

            let warm = on(&dir).build(&input, None).unwrap();
            assert_eq!(names(&warm), expected, "{what} (from disk)");
            assert!(close(warm.volume(), volume), "{what} (from disk)");
            assert_eq!(warm.stats.from_manifest, cold.errors.is_empty(), "{what}");
            checked += 1;
        }
    }
    assert!(checked >= 30, "only {checked} fixtures found");
    std::fs::remove_dir_all(&dir).unwrap();
}
