//! The geometry cache on disk: what lets a build outlive the process that
//! made it.
//!
//! ```text
//! <cache dir>/v1/<namespace>/parts/<kk>/<key>.part     one part-local mesh
//!                           /builds/<kk>/<key>.build   one build: instances → meshes
//! ```
//!
//! The namespace is a hash of everything that changes what a key builds to
//! (kernel sources, tessellation, key and file format versions), so entries of
//! another kernel or tolerance are simply not found. Files are written to a
//! temporary name and renamed: readers in other processes see a whole file or
//! none. A file that does not parse is a miss and is removed.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::mesh::{hex, MeshKey as Key, PartMesh};

const PART_MAGIC: &[u8; 4] = b"ISP1";
const BUILD_MAGIC: &[u8; 4] = b"ISB1";
/// Default size budget of one cache directory.
pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);

/// One placed part of a stored build.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredInstance {
    pub node_id: String,
    pub name: String,
    pub mesh: Key,
    /// Part-local → world, column-major.
    pub transform: [f64; 16],
}

/// A stored build: enough to answer the same DAG again without the kernel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Manifest {
    pub instances: Vec<StoredInstance>,
    pub unsupported: Vec<String>,
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
}

struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let out = self.buf.get(self.at..end)?;
        self.at = end;
        Some(out)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn key(&mut self) -> Option<Key> {
        self.take(32)?.try_into().ok()
    }
    fn done(&self) -> bool {
        self.at == self.buf.len()
    }
}

fn put_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn encode_part(m: &PartMesh) -> Vec<u8> {
    let mut out = Vec::with_capacity(40 + m.verts.len() * 24 + m.tris.len() * 12);
    out.extend_from_slice(PART_MAGIC);
    out.extend_from_slice(&m.part_key.to_le_bytes());
    out.extend_from_slice(&m.volume.to_le_bytes());
    out.extend_from_slice(&(m.verts.len() as u32).to_le_bytes());
    out.extend_from_slice(&(m.tris.len() as u32).to_le_bytes());
    for v in &m.verts {
        for c in v {
            out.extend_from_slice(&c.to_le_bytes());
        }
    }
    for t in &m.tris {
        for i in t {
            out.extend_from_slice(&i.to_le_bytes());
        }
    }
    out
}

fn decode_part(key: Key, buf: &[u8]) -> Option<PartMesh> {
    let mut r = Reader { buf, at: 0 };
    if r.take(4)? != PART_MAGIC {
        return None;
    }
    let part_key = u128::from_le_bytes(r.take(16)?.try_into().ok()?);
    let volume = r.f64()?;
    let nv = r.u32()? as usize;
    let nt = r.u32()? as usize;
    if buf.len() != 36 + nv.checked_mul(24)? + nt.checked_mul(12)? {
        return None;
    }
    let mut verts = Vec::with_capacity(nv);
    for _ in 0..nv {
        verts.push([r.f64()?, r.f64()?, r.f64()?]);
    }
    let mut tris = Vec::with_capacity(nt);
    for _ in 0..nt {
        let t = [r.u32()?, r.u32()?, r.u32()?];
        if t.iter().any(|i| *i as usize >= nv) {
            return None;
        }
        tris.push(t);
    }
    r.done().then_some(PartMesh { key, part_key, volume, verts, tris })
}

fn encode_build(m: &Manifest) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(BUILD_MAGIC);
    out.extend_from_slice(&(m.instances.len() as u32).to_le_bytes());
    for i in &m.instances {
        put_string(&mut out, &i.node_id);
        put_string(&mut out, &i.name);
        out.extend_from_slice(&i.mesh);
        for x in &i.transform {
            out.extend_from_slice(&x.to_le_bytes());
        }
    }
    out.extend_from_slice(&(m.unsupported.len() as u32).to_le_bytes());
    for u in &m.unsupported {
        put_string(&mut out, u);
    }
    out
}

fn decode_build(buf: &[u8]) -> Option<Manifest> {
    let mut r = Reader { buf, at: 0 };
    if r.take(4)? != BUILD_MAGIC {
        return None;
    }
    let n = r.u32()? as usize;
    let mut instances = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let node_id = r.string()?;
        let name = r.string()?;
        let mesh = r.key()?;
        let mut transform = [0.0; 16];
        for x in &mut transform {
            *x = r.f64()?;
        }
        instances.push(StoredInstance { node_id, name, mesh, transform });
    }
    let n = r.u32()? as usize;
    let mut unsupported = Vec::with_capacity(n.min(1 << 16));
    for _ in 0..n {
        unsupported.push(r.string()?);
    }
    r.done().then_some(Manifest { instances, unsupported })
}

impl Store {
    /// Open (and create) the cache of `namespace` under `cache_dir`.
    pub fn open(cache_dir: &Path, namespace: &str, max_bytes: u64) -> io::Result<Self> {
        let root = cache_dir.join("v1").join(namespace);
        fs::create_dir_all(root.join("parts"))?;
        fs::create_dir_all(root.join("builds"))?;
        let store = Self { root };
        store.prune_if_due(cache_dir, max_bytes);
        Ok(store)
    }

    fn path(&self, kind: &str, key: &str, ext: &str) -> PathBuf {
        self.root.join(kind).join(&key[..2]).join(format!("{key}.{ext}"))
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        let mut f = File::open(path).ok()?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).ok()?;
        // Last use, for pruning.
        let _ = f.set_modified(SystemTime::now());
        Some(buf)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let dir = path.parent().expect("cache file has a parent");
        fs::create_dir_all(dir)?;
        // A name no other writer of this key has: processes in two containers
        // can share a pid, two sessions in one process share it for sure.
        static WRITES: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = dir.join(format!(
            ".{}.{}.{}.{}.tmp",
            std::process::id(),
            WRITES.fetch_add(1, Ordering::Relaxed),
            nanos,
            path.file_name().and_then(|n| n.to_str()).unwrap_or("entry")
        ));
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        if let Err(e) = f.write_all(bytes) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        drop(f);
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e
        })
    }

    pub fn has_part(&self, key: &Key) -> bool {
        self.path("parts", &hex(key), "part").is_file()
    }

    pub fn load_part(&self, key: &Key) -> Option<PartMesh> {
        let path = self.path("parts", &hex(key), "part");
        let buf = self.read(&path)?;
        let part = decode_part(*key, &buf);
        if part.is_none() {
            let _ = fs::remove_file(&path);
        }
        part
    }

    pub fn save_part(&self, mesh: &PartMesh) -> io::Result<()> {
        self.write(&self.path("parts", &hex(&mesh.key), "part"), &encode_part(mesh))
    }

    pub fn load_build(&self, id: &Key) -> Option<Manifest> {
        let path = self.path("builds", &hex(id), "build");
        let buf = self.read(&path)?;
        let manifest = decode_build(&buf);
        if manifest.is_none() {
            let _ = fs::remove_file(&path);
        }
        manifest
    }

    pub fn save_build(&self, id: &Key, manifest: &Manifest) -> io::Result<()> {
        self.write(&self.path("builds", &hex(id), "build"), &encode_build(manifest))
    }

    /// Once a day, bring the whole cache directory back under `max_bytes` by
    /// removing the files used longest ago.
    fn prune_if_due(&self, cache_dir: &Path, max_bytes: u64) {
        let marker = cache_dir.join("v1").join(".pruned");
        let due = match fs::metadata(&marker).and_then(|m| m.modified()) {
            Ok(t) => t.elapsed().map(|d| d > PRUNE_EVERY).unwrap_or(true),
            Err(_) => true,
        };
        if !due {
            return;
        }
        let _ = File::create(&marker);
        prune(&cache_dir.join("v1"), max_bytes);
    }
}

fn walk(dir: &Path, out: &mut Vec<(SystemTime, u64, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_dir() {
            walk(&path, out);
        } else if matches!(path.extension().and_then(|x| x.to_str()), Some("part" | "build" | "tmp")) {
            out.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), path));
        }
    }
}

/// Remove the least recently used cache files under `root` until it holds at
/// most 80% of `max_bytes`. Returns the bytes removed.
pub fn prune(root: &Path, max_bytes: u64) -> u64 {
    let mut files = Vec::new();
    walk(root, &mut files);
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= max_bytes {
        return 0;
    }
    files.sort_by_key(|f| f.0);
    let target = max_bytes / 5 * 4;
    let mut removed = 0;
    for (_, size, path) in files {
        if total <= target {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total -= size;
            removed += size;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ironstream-dag-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn mesh(key: u8) -> PartMesh {
        PartMesh {
            key: [key; 32],
            part_key: 0x0123_4567_89ab_cdef_0011_2233_4455_6677,
            volume: 6.5,
            verts: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.5, 0.0], [0.0, 0.0, -2.25]],
            tris: vec![[0, 1, 2], [0, 2, 3], [0, 3, 1], [1, 3, 2]],
        }
    }

    #[test]
    fn parts_and_builds_round_trip() {
        let dir = tmp("roundtrip");
        let store = Store::open(&dir, "ns", DEFAULT_MAX_BYTES).unwrap();
        let m = mesh(7);
        assert!(!store.has_part(&m.key));
        store.save_part(&m).unwrap();
        assert!(store.has_part(&m.key));
        assert_eq!(store.load_part(&m.key).unwrap(), m);
        let manifest = Manifest {
            instances: vec![StoredInstance {
                node_id: "abcd".into(),
                name: "wheel é".into(),
                mesh: m.key,
                transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 5.0, 6.0, 7.0, 1.0],
            }],
            unsupported: vec!["Helix".into()],
        };
        store.save_build(&[9; 32], &manifest).unwrap();
        assert_eq!(store.load_build(&[9; 32]).unwrap(), manifest);
        assert!(store.load_build(&[8; 32]).is_none());
        // another namespace sees nothing
        let other = Store::open(&dir, "other", DEFAULT_MAX_BYTES).unwrap();
        assert!(other.load_part(&m.key).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_file_is_a_miss_and_is_removed() {
        let dir = tmp("damaged");
        let store = Store::open(&dir, "ns", DEFAULT_MAX_BYTES).unwrap();
        let m = mesh(3);
        store.save_part(&m).unwrap();
        let path = store.path("parts", &hex(&m.key), "part");
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - 5);
        fs::write(&path, &bytes).unwrap();
        assert!(store.load_part(&m.key).is_none());
        assert!(!path.exists());
        // an index past the vertices is refused too
        let mut bad = mesh(4);
        bad.tris[0] = [0, 1, 99];
        store.save_part(&bad).unwrap();
        assert!(store.load_part(&bad.key).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prune_removes_the_oldest_files_first() {
        let dir = tmp("prune");
        let store = Store::open(&dir, "ns", DEFAULT_MAX_BYTES).unwrap();
        let old = mesh(1);
        let new = mesh(2);
        store.save_part(&old).unwrap();
        store.save_part(&new).unwrap();
        let old_path = store.path("parts", &hex(&old.key), "part");
        File::options().write(true).open(&old_path).unwrap().set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
        let size = fs::metadata(&old_path).unwrap().len();
        let removed = prune(&dir.join("v1"), size + size / 2);
        assert_eq!(removed, size);
        assert!(!store.has_part(&old.key));
        assert!(store.has_part(&new.key));
        fs::remove_dir_all(&dir).unwrap();
    }
}
