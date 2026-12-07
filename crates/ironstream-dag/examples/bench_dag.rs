//! One DAG through ironstream-dag, as the kernel benches time it: DAG JSON ->
//! tessellated parts, in-process, with the wasm `compile`'s mesh settings.
//!
//! usage: bench_dag <dag.json> <out.stl> [repeats=2]
//!
//! Prints one JSON line: coldMs (first compile), warmMs (median of the next
//! `repeats`), peakRssMb (VmHWM), parts, errors, unsupported. Writes every
//! part, in world space, to one binary STL.
use std::io::Write;

fn vmhwm() -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let l = s.lines().find(|l| l.starts_with("VmHWM:"))?;
    Some(l.split_whitespace().nth(1)?.parse::<f64>().ok()? / 1024.0)
}

fn esc(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let raw = std::fs::read_to_string(&a[1]).unwrap();
    let repeats: usize = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(2);
    let input = match ironstream_dag::dag::CompilerInputDag::from_json(&raw) {
        Ok(i) => i,
        Err(e) => {
            println!("{{\"ok\":false,\"error\":{}}}", esc(&e));
            return;
        }
    };
    let mut times = Vec::new();
    let mut result = None;
    for _ in 0..=repeats {
        let t = std::time::Instant::now();
        let r = ironstream_dag::compile(&input, ironstream::prelude::MeshParams::default());
        // the mesh is part of the work the other kernels' times include
        for p in &r.parts {
            std::hint::black_box(p.solid.mesh().tris.len());
        }
        times.push(t.elapsed().as_secs_f64() * 1e3);
        result = Some(r);
    }
    let r = result.unwrap();
    let mut warm = times[1..].to_vec();
    warm.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let warm_ms = if warm.is_empty() {
        times[0]
    } else {
        warm[(warm.len() - 1) / 2]
    };
    let mut tris: Vec<[[f32; 3]; 3]> = Vec::new();
    for p in &r.parts {
        let m = p.solid.mesh();
        for t in &m.tris {
            tris.push(t.map(|i| {
                let v = m.verts[i];
                [v.x as f32, v.y as f32, v.z as f32]
            }));
        }
    }
    let list = |v: &[String]| {
        format!(
            "[{}]",
            v.iter()
                .take(8)
                .map(|s| esc(&s.chars().take(200).collect::<String>()))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let mut un = r.unsupported.clone();
    un.sort();
    un.dedup();
    let head = format!(
        "\"coldMs\":{},\"warmMs\":{},\"peakRssMb\":{},\"parts\":{},\"errors\":{},\"unsupported\":{}",
        times[0],
        warm_ms,
        vmhwm().unwrap_or(0.0),
        r.parts.len(),
        list(&r.errors),
        list(&un)
    );
    if tris.is_empty() {
        let first = r.errors.first().cloned().unwrap_or_default();
        println!(
            "{{\"ok\":false,\"error\":{},{head}}}",
            esc(&format!("no mesh {first}"))
        );
        return;
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(&a[2]).unwrap());
    f.write_all(&[0u8; 80]).unwrap();
    f.write_all(&(tris.len() as u32).to_le_bytes()).unwrap();
    for t in tris {
        f.write_all(&[0u8; 12]).unwrap();
        for v in t {
            for c in v {
                f.write_all(&c.to_le_bytes()).unwrap();
            }
        }
        f.write_all(&[0u8; 2]).unwrap();
    }
    println!("{{\"ok\":true,{head}}}");
}
