//! Draw a workflow file: `cargo run -p sprite-flow --example draw -- in.json out.svg`.
use sprite_flow::{Anything, Workflow, graph, svg, words};

fn main() {
    let mut args = std::env::args().skip(1);
    let (file, out) = (args.next().expect("a workflow file"), args.next().expect("where to write the picture"));
    let mut w: Workflow = serde_json::from_str(&std::fs::read_to_string(file).expect("read")).expect("a workflow");
    w.add_gates(&Anything);
    for p in w.problems(&Anything) {
        eprintln!("problem: {p}");
    }
    let live = std::collections::HashMap::from([(w.initial.clone(), 0)]);
    std::fs::write(out, svg::svg(&graph(&w, &live))).expect("write");
    println!("{}", words::text(&w));
}
