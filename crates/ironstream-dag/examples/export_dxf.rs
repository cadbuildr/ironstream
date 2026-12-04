//! Print, as JSON `{ parts: { <part name>: <DXF text> } }`, the flat-pattern
//! DXF of every part that has one (a `SheetMetalToSolid` of an `Unfold`).
//! usage: export_dxf <dag.json>
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let raw = std::fs::read_to_string(&a[1]).unwrap();
    let r = ironstream_dag::compile_json(&raw).unwrap();
    let mut parts = serde_json::Map::new();
    for p in &r.parts {
        if let Some(pattern) = r.flat_patterns.get(&p.node_id) {
            parts.insert(
                p.name.clone(),
                ironstream_dag::dxf::write_dxf(pattern).into(),
            );
        }
    }
    for e in &r.errors {
        eprintln!("error: {e}");
    }
    println!("{}", serde_json::json!({ "parts": parts }));
}
