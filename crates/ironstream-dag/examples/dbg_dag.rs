//! Debug: per-operation and per-part volumes of a DAG.
//! usage: dbg_dag <dag.json> [op-type-filter]
use ironstream_dag::dag::CompilerInputDag;
use ironstream_dag::nodes;
use ironstream_dag::state::State;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let json = std::fs::read_to_string(&a[1]).unwrap();
    let dag = CompilerInputDag::from_json(&json).unwrap();
    let mut st = State::new();
    nodes::compile(&dag, &mut st);
    let mut ids: Vec<_> = st.operations.keys().cloned().collect();
    ids.sort();
    for id in ids {
        let ty = st.type_of.get(&id).cloned().unwrap_or_default();
        if a.len() > 2 && !a[2].split(',').any(|f| f == ty) {
            continue;
        }
        let op = &st.operations[&id];
        let b = op.solid.bbox();
        println!(
            "op {ty}#{id} cut={} vol={:.3} tris={} open={} bbox={:?}..{:?}",
            op.cut,
            op.solid.volume(),
            op.solid.mesh().tris.len(),
            op.solid.mesh().open_edge_count(1e-7),
            b.min,
            b.max
        );
    }
    for id in &st.part_order {
        let p = &st.parts[id];
        println!(
            "part {} vol={:.3} tris={}",
            p.name,
            p.solid.volume(),
            p.solid.mesh().tris.len()
        );
    }
    for e in &st.errors {
        println!("err {e}");
    }
}
