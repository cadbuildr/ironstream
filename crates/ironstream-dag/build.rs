//! Fingerprints the kernel sources this crate is built from.
//!
//! The on-disk geometry cache (`src/session`) must never answer with what
//! other kernel code built. A crate version does not change with every
//! commit, so the cache namespace carries a hash of the sources themselves:
//! this crate's `src` and `assets` (the fonts text is built from) and the
//! kernel's `src` (`../ironstream/src`), plus this crate's version.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Files under `dir`: Rust sources, or everything when `all`.
fn collect(dir: &Path, all: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, all, out);
        } else if all || path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn main() {
    let here = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let roots = [
        (here.join("src"), false),
        (here.join("assets"), true),
        (here.join("../ironstream/src"), false),
    ];
    let mut files = Vec::new();
    for (root, all) in &roots {
        println!("cargo:rerun-if-changed={}", root.display());
        let before = files.len();
        collect(root, *all, &mut files);
        if files.len() == before {
            // Packaged without the kernel beside it: the version below is
            // then all that tells two kernels apart.
            println!(
                "cargo:warning=ironstream-dag: no sources under {}; the geometry cache namespace follows the crate version only",
                root.display()
            );
        }
    }
    files.sort();

    // FNV-1a, 128 bits: a fingerprint of our own files, not a secret.
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            hash ^= u128::from(*b);
            hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
        }
    };
    eat(env::var("CARGO_PKG_VERSION").unwrap_or_default().as_bytes());
    eat(&[0]);
    for file in &files {
        println!("cargo:rerun-if-changed={}", file.display());
        let name = file.strip_prefix(&here).unwrap_or(file);
        eat(name.to_string_lossy().replace('\\', "/").as_bytes());
        eat(&[0]);
        // Line endings of a source follow the checkout; the code does not.
        let mut text = fs::read(file).unwrap_or_default();
        if file.extension().is_some_and(|e| e == "rs") {
            text.retain(|b| *b != b'\r');
        }
        eat(&(text.len() as u64).to_be_bytes());
        eat(&text);
    }
    println!("cargo:rustc-env=IRONSTREAM_SOURCE_FINGERPRINT={hash:032x}");
}
