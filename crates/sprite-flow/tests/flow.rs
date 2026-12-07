use std::collections::HashMap;

use serde_json::{Value, json};
use sprite_flow::{Anything, Catalog, Workflow, graph, svg, words};

struct Box_;

impl Catalog for Box_ {
    fn fields(&self, kind: &str) -> Option<Vec<String>> {
        let f = |names: &[&str]| Some(names.iter().map(|s| s.to_string()).collect());
        match kind {
            "email" => f(&["from", "subject", "text", "title"]),
            "bank" => f(&["text", "amount", "direction"]),
            "calendar" => f(&["title", "start", "location"]),
            "location" => f(&["place", "event"]),
            _ => None,
        }
    }
    fn tool(&self, name: &str) -> Option<bool> {
        match name {
            "travel.drive" => Some(false),
            "home.climate_on" => Some(true),
            _ => None,
        }
    }
}

fn load(name: &str) -> Workflow {
    serde_json::from_str(&std::fs::read_to_string(format!("{}/tests/{name}.json", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap()
}

fn changed(name: &str, change: impl FnOnce(&mut Value)) -> Vec<String> {
    let mut v = serde_json::to_value(load(name)).unwrap();
    change(&mut v);
    match serde_json::from_value::<Workflow>(v) {
        Ok(w) => w.problems(&Box_),
        Err(e) => vec![e.to_string()],
    }
}

#[test]
fn a_whole_workflow_is_valid_and_reads_in_words() {
    let bill = load("bill");
    assert_eq!(bill.problems(&Box_), Vec::<String>::new());
    assert!(bill.needs_model().is_empty());
    let text = words::text(&bill);
    assert!(
        text.contains("Starts when an email where from contains “energy.example” and subject contains “invoice” comes in — a run each time"),
        "{text}"
    );
    assert!(text.contains("Remembers due: 2 weeks after started"));
    assert!(text.contains("If amount > 150 → Ask pay"));
    assert!(text.contains("When you answer “later”: put this step's reminders off by 1 day, and stays here"));
    assert!(text.contains("If still here 3 days before due (then every 1 day, 3 times at most): tell you: “Energy bill ‹amount› is due in 3 days”"));
    // It survives being written out and read back.
    let again: Workflow = serde_json::from_value(serde_json::to_value(&bill).unwrap()).unwrap();
    assert_eq!(again, bill);
}

#[test]
fn what_changes_things_gets_your_yes_first() {
    let mut leave = load("leave");
    assert!(!leave.states.contains_key("ASK_WARM"));
    leave.add_gates(&Box_);
    assert_eq!(leave.problems(&Box_), Vec::<String>::new());
    let gate = leave.states["ASK_WARM"].ask.as_ref().unwrap();
    assert_eq!(
        (gate.question.as_str(), gate.yes.as_str(), gate.no.as_str()),
        ("OK to climate on car (home)?", "WARM", "END")
    );
    assert_eq!(leave.states["GO"].always[0].target, "ASK_WARM");
    // A second pass adds nothing: it is already behind a gate.
    let before = leave.clone();
    leave.add_gates(&Box_);
    assert_eq!(leave, before);
    assert_eq!(
        leave.needs_model(),
        vec!["deciding: “Traffic adds {trip.delay_min} minutes. Is it better to leave now or to call and move the appointment?”"]
    );
}

#[test]
fn what_is_wrong_is_said_plainly() {
    let has = |problems: Vec<String>, part: &str| assert!(problems.iter().any(|p| p.contains(part)), "{part}: {problems:?}");
    has(
        changed("bill", |v| v["states"]["WAIT_PAID"]["on"][1]["target"] = json!("NOWHERE")),
        "there is no state \"NOWHERE\"",
    );
    has(
        changed("bill", |v| v["states"]["WAIT_PAID"]["on"][2]["target"] = json!("WAIT_PAID")),
        "cannot lead back into itself",
    );
    has(
        changed("bill", |v| v["events"]["BILL"]["where"]["all"][0]["field"] = json!("sender")),
        "field \"sender\" isn't available here",
    );
    has(
        changed("bill", |v| v["events"]["BILL"]["item"] = json!("fax")),
        "no source on this box brings in \"fax\"",
    );
    has(changed("bill", |v| v["start"]["on"] = json!(["DONE"])), "a reply (DONE) cannot start a run");
    has(
        changed("bill", |v| v["start"]["every"] = json!({ "freq": "daily" })),
        "exactly one of on, at, every and now",
    );
    has(
        changed("bill", |v| v["states"]["WAIT_PAID"]["entry"][0]["choices"] = json!(["paid"])),
        "the choice \"paid\" is not a reply event",
    );
    has(
        changed("bill", |v| v["states"]["CHECK"]["always"][1]["if"] = json!({ "field": "amount", "value": 1 })),
        "the last has none",
    );
    has(
        changed("bill", |v| v["states"]["WAIT_PAID"]["after"][0]["repeat"] = json!({ "every": "10s" })),
        "a minute or more",
    );
    has(
        changed("bill", |v| v["states"]["EXTRA"] = json!({ "final": true })),
        "state EXTRA: nothing leads to it",
    );
    has(changed("bill", |v| v["states"]["PAID"] = json!({ "entry": [] })), "nothing leads out of it");
    has(changed("bill", |v| v["states"]["PAID"]["colour"] = json!("red")), "unknown field `colour`");
    has(
        changed("leave", |v| v["states"]["WATCH"]["poll"]["every"] = json!("1m")),
        "no more often than every 5m",
    );
    has(
        changed("leave", |v| v["states"]["WATCH"]["poll"]["tool"] = json!("home.climate_on")),
        "a poll only reads",
    );
    has(
        changed("leave", |v| v["states"]["GO"]["always"][0] = json!({ "target": "END" })),
        "state WARM: nothing leads to it",
    );
    has(
        changed("leave", |v| v["states"]["THINK"]["think"]["why"] = json!("because")),
        "what a plain check cannot decide",
    );
    has(
        changed("leave", |v| v["states"]["WATCH"]["on"][0]["do"] = json!([{ "call": "home.climate_on" }])),
        "goes in the entry of a state",
    );
}

#[test]
fn the_diagram_has_every_state_and_exit() {
    let mut leave = load("leave");
    leave.add_gates(&Anything);
    let g = graph(&leave, &HashMap::from([("WATCH".to_string(), 1)]));
    assert_eq!(g.nodes.len(), leave.states.len());
    let kind = |id: &str| g.nodes.iter().find(|n| n.id == id).unwrap().kind.clone();
    assert_eq!(
        (kind("IDLE"), kind("WATCH"), kind("THINK"), kind("ASK_WARM"), kind("GO"), kind("END")),
        ("wait".into(), "poll".into(), "think".into(), "gate".into(), "action".into(), "end".into())
    );
    assert_eq!(g.nodes.iter().find(|n| n.id == "WATCH").unwrap().live, 1);
    // One arrow from a state to each state it can lead to.
    let exits: usize = leave
        .states
        .keys()
        .map(|s| leave.exits(s).iter().map(|e| e.1).collect::<std::collections::BTreeSet<_>>().len())
        .sum();
    assert_eq!(g.edges.len(), exits);
    // Each state sits below the states that lead to it, and nothing overlaps.
    let y = |id: &str| g.nodes.iter().find(|n| n.id == id).unwrap().y;
    assert!(y("IDLE") < y("WATCH") && y("WATCH") < y("THINK") && y("THINK") < y("GO") && y("ASK_WARM") < y("WARM") && y("WARM") < y("END"));
    for (i, a) in g.nodes.iter().enumerate() {
        assert!(a.x >= 0.0 && a.x + a.w <= g.width && a.y + a.h <= g.height);
        for b in &g.nodes[i + 1..] {
            assert!(
                a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y,
                "{} over {}",
                a.id,
                b.id
            );
        }
    }
    for e in &g.edges {
        assert!(e.points.len() % 3 == 1 && !e.label.is_empty());
        assert!(
            e.lx - e.lw / 2.0 >= 0.0 && e.lx + e.lw / 2.0 <= g.width,
            "label of {} → {} off the picture",
            e.from,
            e.to
        );
    }
    let picture = svg::svg(&g);
    assert!(picture.starts_with("<svg") && picture.ends_with("</svg>"));
    assert!(picture.contains("you say yes") && picture.contains("OK to climate on car (home)?") && !picture.contains("<script"));
}

/// Every label sits beside its own arrow: between the two boxes the arrow
/// joins, and on no box and no other label.
fn labels_are_beside_their_arrows(g: &sprite_flow::Graph) {
    let node = |id: &str| g.nodes.iter().find(|n| n.id == id).unwrap();
    for (i, e) in g.edges.iter().enumerate() {
        let (a, b) = (node(&e.from), node(&e.to));
        let (top, bottom) = (e.ly - e.lh / 2.0, e.ly + e.lh / 2.0);
        // An arrow straight down to the next row: its label is in the gap.
        if e.points.len() == 4 && !e.stub && b.y > a.y + a.h && e.points[0].1 == a.y + a.h {
            assert!(top >= a.y + a.h && bottom <= b.y, "label of {} → {} is not between them", e.from, e.to);
        }
        for n in &g.nodes {
            assert!(
                e.lx + e.lw / 2.0 <= n.x || n.x + n.w <= e.lx - e.lw / 2.0 || bottom <= n.y || n.y + n.h <= top,
                "label of {} → {} on {}",
                e.from,
                e.to,
                n.id
            );
        }
        for o in &g.edges[i + 1..] {
            assert!(
                (e.lx - o.lx).abs() >= (e.lw + o.lw) / 2.0 || (e.ly - o.ly).abs() >= (e.lh + o.lh) / 2.0,
                "label of {} → {} on that of {} → {}",
                e.from,
                e.to,
                o.from,
                o.to
            );
        }
    }
}

#[test]
fn a_label_stays_beside_its_arrow() {
    // Yes, no and no answer all lead to the same state: one arrow says so.
    let timer = load("timer");
    let g = graph(&timer, &HashMap::new());
    let between: Vec<_> = g.edges.iter().filter(|e| e.from == "question_1" && e.to == "wait_1").collect();
    assert_eq!(between.len(), 1);
    assert_eq!(between[0].label, ["you say yes", "or", "you say no", "or", "no answer in 5 min"]);
    assert_eq!(between[0].kind, "reply");
    labels_are_beside_their_arrows(&g);

    // Yes and no part ways, and no answer goes where no goes.
    let mut v = serde_json::to_value(&timer).unwrap();
    v["states"]["question_1"]["ask"]["yes"] = json!("question_3");
    v["states"]["question_1"]["ask"]["no_answer"] = json!("gave_up");
    v["states"]["question_1"]["ask"]["no"] = json!("gave_up");
    let g = graph(&serde_json::from_value(v).unwrap(), &HashMap::new());
    labels_are_beside_their_arrows(&g);

    // Many long ways from one state to the next row.
    let mut v = serde_json::to_value(&timer).unwrap();
    for word in ["alpha", "beta", "gamma", "delta"] {
        v["events"][word] = json!({ "reply": word });
        v["states"][word] = json!({ "entry": [{ "tell": word }], "always": [{ "target": "finished" }] });
        let on = v["states"]["question_3"]["on"].as_array_mut().unwrap();
        on.push(json!({ "event": word, "do": [{ "set": { "verdict": word } }, { "tell": "A long thing to say on the way" }], "target": word }));
    }
    let g = graph(&serde_json::from_value(v).unwrap(), &HashMap::new());
    labels_are_beside_their_arrows(&g);

    for name in ["bill", "leave"] {
        let mut w = load(name);
        w.add_gates(&Anything);
        labels_are_beside_their_arrows(&graph(&w, &HashMap::new()));
    }
}
