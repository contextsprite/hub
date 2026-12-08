//! The diagram of a workflow: boxes for states, arrows for exits, laid
//! out top to bottom. The same layout is drawn two ways: by an app on a
//! canvas the person can zoom and pan, and as a picture ([`crate::svg`])
//! for an assistant to show in a conversation.
//!
//! Pictures and colour tell the kinds of state apart, not shapes.

use std::collections::HashMap;

use serde::Serialize;

use crate::def::*;
use crate::time::span_words;
use crate::words::{action_short, action_words, cap, delay_words, event_words, repeat_words, short, start_words, title};

pub const NODE_W: f64 = 240.0;
/// Everything inside a box or a label sits on this grid.
pub const GRID: f64 = 8.0;
const COL_GAP: f64 = 70.0;
const ROW_GAP: f64 = 120.0;
const LINE_H: f64 = 16.0;
const PAD: f64 = 40.0;

/// What a state is: it waits for its input, polls for it, asks the
/// person, asks the model, only acts, or ends the run.
pub fn state_kind(s: &State) -> &'static str {
    if s.final_ {
        "end"
    } else if s.ask.is_some() {
        "gate"
    } else if s.think.is_some() {
        "think"
    } else if s.poll.is_some() {
        "poll"
    } else if !s.always.is_empty() {
        "action"
    } else {
        "wait"
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Node {
    pub id: String,
    /// `wait`, `poll`, `gate`, `think`, `action` or `end`.
    pub kind: String,
    pub title: String,
    /// What it is waiting for, in a few words.
    pub waits: String,
    /// What happens here, one line each: `[kind, text]`.
    pub lines: Vec<(String, String)>,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// How many runs are in this state now.
    pub live: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    /// `item`, `reply`, `time`, `timer`, `check`, `always`, `yes`, `no`,
    /// `stale` or `think`.
    pub kind: String,
    /// The label, line by line; a line starting with ⚡ is something done on the way.
    pub label: Vec<String>,
    /// The curve: a start point, then three points for each bend.
    pub points: Vec<(f64, f64)>,
    /// The middle of the label.
    pub lx: f64,
    pub ly: f64,
    pub lw: f64,
    pub lh: f64,
    /// The arrow stops short at a small end mark of its own, in place of
    /// a long line to the state where the run ends.
    pub stub: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Graph {
    pub name: String,
    pub width: f64,
    pub height: f64,
    /// The "starts" box at the top: its lines and where it sits.
    pub start: Vec<String>,
    pub start_box: (f64, f64, f64, f64),
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(last) if last.chars().count() + 1 + word.chars().count() <= width => {
                last.push(' ');
                last.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    if lines.len() > max {
        lines.truncate(max);
        if let Some(last) = lines.last_mut() {
            *last = short(&format!("{last} …"), width);
        }
    }
    lines
}

/// The label of an exit: what is checked, and under it what is done on the way.
fn label(first: String, acts: &[Action]) -> Vec<String> {
    let mut out = wrap(&first, 30, 3);
    let done: Vec<String> = acts
        .iter()
        .map(|a| {
            action_short(a).unwrap_or_else(|| {
                if a.tell.is_some() {
                    "tell you".into()
                } else if a.record.is_some() {
                    "keep a record".into()
                } else {
                    "keep a note".into()
                }
            })
        })
        .collect();
    if !done.is_empty() {
        out.push(format!("⚡ {}", short(&done.join(", "), 30)));
    }
    out
}

fn raw_edges(w: &Workflow) -> Vec<(String, String, &'static str, Vec<String>)> {
    let mut out = Vec::new();
    for (name, s) in &w.states {
        let mut push = |to: &str, kind: &'static str, label: Vec<String>| out.push((name.clone(), to.to_string(), kind, label));
        for b in &s.always {
            let text = match &b.if_ {
                Some(c) => c.words(),
                None if s.always.len() == 1 => "then".into(),
                None => "otherwise".into(),
            };
            push(&b.target, "always", label(text, &[]));
        }
        for t in &s.on {
            let (Some(target), Some(e)) = (&t.target, w.events.get(&t.event)) else {
                continue;
            };
            let kind = if e.reply.is_some() {
                "reply"
            } else if e.time.is_some() {
                "time"
            } else {
                "item"
            };
            let mut text = event_words(e);
            for c in [&t.where_, &t.if_].into_iter().flatten() {
                text += &format!(" · {}", c.words());
            }
            push(target, kind, label(text, &t.do_));
        }
        for t in &s.after {
            if let Some(target) = &t.target {
                push(target, "timer", label(format!("still here {}", delay_words(&t.delay)), &t.do_));
            }
        }
        for c in &s.checks {
            push(&c.target, "check", label(c.if_.words(), &c.do_));
        }
        if let Some(a) = &s.ask {
            push(&a.yes, "yes", vec!["you say yes".into()]);
            push(&a.no, "no", vec!["you say no".into()]);
            push(
                &a.no_answer,
                "stale",
                vec![format!("no answer in {}", span_words(a.within.as_deref().unwrap_or(ASK_WITHIN)))],
            );
        }
        if let Some(t) = &s.think {
            for (answer, target) in &t.choices {
                push(target, "think", vec![format!("it says {answer}")]);
            }
            push(&t.unclear, "stale", vec!["it isn't sure".into()]);
        }
        if let Some(st) = &s.stale {
            push(
                &st.target,
                "stale",
                vec![format!("still here after {}", span_words(&st.after)), "give up".into()],
            );
        }
    }
    // One arrow from a state to another, however many ways lead there:
    // their labels joined. Arrows side by side between the same two
    // boxes cannot each keep a label beside its own line.
    let mut merged: Vec<(String, String, &'static str, Vec<String>)> = Vec::new();
    for (a, b, kind, label) in out {
        match merged.iter_mut().find(|m| m.0 == a && m.1 == b) {
            Some(m) => {
                // Green, red and the dashes each mean one thing; an arrow
                // that stands for several is drawn as a plain answer.
                if m.2 != kind {
                    let answers = |k: &str| matches!(k, "yes" | "no" | "reply");
                    if answers(m.2) || answers(kind) {
                        m.2 = "reply";
                    }
                }
                m.3.push("or".into());
                m.3.extend(label);
                m.3.truncate(8);
            }
            None => merged.push((a, b, kind, label)),
        }
    }
    merged
}

fn node_lines(w: &Workflow, s: &State) -> (String, Vec<(String, String)>) {
    let mut lines: Vec<(String, String)> = Vec::new();
    let mut add = |kind: &str, text: String| {
        lines.extend(
            wrap(&text, 33, 3)
                .into_iter()
                .enumerate()
                .map(|(i, l)| (if i == 0 { kind.to_string() } else { String::new() }, l)),
        )
    };
    for a in &s.entry {
        let kind = if a.tell.is_some() || a.show.is_some() || a.hide {
            "tell"
        } else if a.note.is_some() || a.record.is_some() {
            "note"
        } else if a.call.is_some() || a.read.is_some() {
            "call"
        } else {
            "set"
        };
        add(kind, cap(&action_words(a)));
    }
    let waits = if s.final_ {
        "the run ends".to_string()
    } else if let Some(a) = &s.ask {
        add("gate", format!("“{}”", crate::cond::text_words(&a.question)));
        "waits for your answer".into()
    } else if let Some(t) = &s.think {
        add("think", format!("“{}”", crate::cond::text_words(&t.question)));
        "asks the model".into()
    } else if let Some(p) = &s.poll {
        format!(
            "looks up {} every {}",
            p.tool.replace(['.', '_'], " "),
            span_words(p.every.as_deref().unwrap_or("15m"))
        )
    } else if !s.always.is_empty() {
        "acts, then moves on".into()
    } else {
        let mut what: Vec<&str> = Vec::new();
        for t in &s.on {
            match w.events.get(&t.event) {
                Some(e) if e.reply.is_some() => what.push("your answer"),
                Some(e) if e.time.is_some() => what.push("the clock"),
                Some(e) => what.push(e.item.as_deref().unwrap_or("an item")),
                None => {}
            }
        }
        what.dedup();
        if what.is_empty() {
            "waits".into()
        } else {
            format!("waits for {}", what.join(", ").replace('_', " "))
        }
    };
    // What happens while the run stays here.
    for t in s.on.iter().filter(|t| t.target.is_none()) {
        if let Some(e) = w.events.get(&t.event) {
            add(
                "stay",
                format!("On {}: {}", event_words(e), t.do_.iter().map(action_words).collect::<Vec<_>>().join(", ")),
            );
        }
    }
    for t in s.after.iter().filter(|t| t.target.is_none()) {
        let again = t.repeat.as_ref().map(|r| format!(", {}", repeat_words(r))).unwrap_or_default();
        add(
            "timer",
            format!(
                "{}{again}: {}",
                cap(&delay_words(&t.delay)),
                t.do_.iter().map(action_words).collect::<Vec<_>>().join(", ")
            ),
        );
    }
    (waits, lines)
}

/// Lay the workflow out. `live` says how many runs sit in each state.
///
/// A label belongs beside its own arrow. Where the labels between two
/// rows do not all fit there, the rows move apart until they do.
pub fn graph(w: &Workflow, live: &HashMap<String, u32>) -> Graph {
    let mut extra: Vec<f64> = Vec::new();
    for _ in 0..60 {
        let (graph, tight) = layout(w, live, &extra);
        let Some(row) = tight else { return graph };
        if extra.len() <= row {
            extra.resize(row + 1, 0.0);
        }
        extra[row] += 24.0;
    }
    layout(w, live, &extra).0
}

/// One pass: `extra` is more room under each row. Also says the first row
/// with a label that found no free place beside its arrow.
fn layout(w: &Workflow, live: &HashMap<String, u32>, extra: &[f64]) -> (Graph, Option<usize>) {
    let mut tight: Option<usize> = None;
    let edges = raw_edges(w);
    let ids: Vec<&String> = w.states.keys().collect();
    // Rows: the longest way from the first state, not counting arrows
    // that lead back up; ends on the bottom row.
    let mut back: Vec<bool> = vec![false; edges.len()];
    let mut mark: HashMap<&str, u8> = HashMap::new();
    let mut stack: Vec<(&str, usize)> = vec![(w.initial.as_str(), 0)];
    mark.insert(w.initial.as_str(), 1);
    while let Some((a, from)) = stack.pop() {
        match edges.iter().enumerate().skip(from).find(|(_, e)| e.0 == a) {
            Some((i, e)) => {
                stack.push((a, i + 1));
                match mark.get(e.1.as_str()) {
                    Some(1) => back[i] = true,
                    Some(_) => {}
                    None => {
                        mark.insert(e.1.as_str(), 1);
                        stack.push((e.1.as_str(), 0));
                    }
                }
            }
            None => {
                mark.insert(a, 2);
            }
        }
    }
    let mut layer: HashMap<&str, usize> = HashMap::from([(w.initial.as_str(), 0)]);
    for _ in 0..ids.len() {
        for (i, (from, to, _, _)) in edges.iter().enumerate() {
            if let (false, Some(&l)) = (back[i], layer.get(from.as_str())) {
                let have = layer.entry(to.as_str()).or_insert(0);
                *have = (*have).max(l + 1);
            }
        }
    }
    let deepest = layer.values().copied().max().unwrap_or(0);
    for id in &ids {
        layer.entry(id).or_insert(deepest + 1);
    }
    let working = ids.iter().filter(|id| !w.states[**id].final_).map(|id| layer[id.as_str()]).max().unwrap_or(0);
    for id in &ids {
        if w.states[*id].final_ {
            layer.insert(id, working + 1);
        }
    }
    let rows_n = layer.values().copied().max().unwrap_or(0) + 1;
    let mut rows: Vec<Vec<&str>> = vec![Vec::new(); rows_n];
    for id in &ids {
        rows[layer[id.as_str()]].push(id);
    }
    rows.retain(|r| !r.is_empty());
    let row_of: HashMap<&str, usize> = rows.iter().enumerate().flat_map(|(i, r)| r.iter().map(move |id| (*id, i))).collect();
    // Each state under the states that lead to it.
    let mut order: HashMap<&str, f64> = HashMap::new();
    #[allow(clippy::needless_range_loop)]
    for i in 0..rows.len() {
        if i > 0 {
            let bary = |id: &str| {
                let ps: Vec<f64> = edges
                    .iter()
                    .filter(|e| e.1 == id && row_of[e.0.as_str()] < i)
                    .filter_map(|e| order.get(e.0.as_str()).copied())
                    .collect();
                if ps.is_empty() { 0.5 } else { ps.iter().sum::<f64>() / ps.len() as f64 }
            };
            let mut keyed: Vec<(f64, &str)> = rows[i].iter().map(|id| (bary(id), *id)).collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
            rows[i] = keyed.into_iter().map(|(_, id)| id).collect();
        }
        let n = rows[i].len() as f64;
        for (k, id) in rows[i].iter().enumerate() {
            order.insert(id, (k as f64 + 1.0) / (n + 1.0));
        }
    }
    // Sizes and places.
    let widest = rows.iter().map(Vec::len).max().unwrap_or(1) as f64;
    let far = |e: &(String, String, &'static str, Vec<String>)| row_of[e.1.as_str()] > row_of[e.0.as_str()] + 1 && w.states[&e.1].final_;
    let lanes = edges.iter().filter(|e| row_of[e.1.as_str()] != row_of[e.0.as_str()] + 1 && !far(e)).count() as f64;
    let side = 30.0 + 16.0 * lanes + if edges.iter().any(&far) { 210.0 } else { 0.0 };
    let inner = (widest * NODE_W + (widest - 1.0) * COL_GAP).max(360.0);
    let width = inner + 2.0 * (PAD + side);
    let start = wrap(&format!("Starts {}", start_words(w)), 52, 5);
    let start_h = 48.0 + LINE_H * start.len() as f64;
    let start_box = (width / 2.0 - 190.0, PAD, 380.0, start_h);
    let mut nodes: Vec<Node> = Vec::new();
    let mut y = PAD + start_h + 70.0;
    let mut last_gap = ROW_GAP;
    for (r, row) in rows.iter().enumerate() {
        let n = row.len() as f64;
        let row_w = n * NODE_W + (n - 1.0) * COL_GAP;
        let mut tallest: f64 = 0.0;
        for (k, id) in row.iter().enumerate() {
            let s = &w.states[*id];
            let (waits, lines) = node_lines(w, s);
            let h = 64.0 + if lines.is_empty() { 0.0 } else { LINE_H * lines.len() as f64 + 24.0 };
            tallest = tallest.max(h);
            nodes.push(Node {
                id: id.to_string(),
                kind: state_kind(s).into(),
                title: title(id),
                waits,
                lines,
                x: (width - row_w) / 2.0 + k as f64 * (NODE_W + COL_GAP),
                y,
                w: NODE_W,
                h,
                live: live.get(*id).copied().unwrap_or(0),
            });
        }
        let leaving = edges.iter().filter(|e| row.contains(&e.0.as_str())).map(|e| e.3.len()).sum::<usize>() as f64;
        last_gap = ROW_GAP + (10.0 * (leaving - 3.0)).clamp(0.0, 90.0) + extra.get(r).copied().unwrap_or(0.0);
        y += tallest + last_gap;
    }
    let height = y - last_gap + PAD;
    let at: HashMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    // Arrows. Each leaves its state at its own point along the bottom and
    // arrives at its own point along the top, in the order of where it goes.
    let mut outs: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut ins: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, e) in edges.iter().enumerate() {
        if row_of[e.1.as_str()] > row_of[e.0.as_str()] && !far(e) {
            outs.entry(e.0.as_str()).or_default().push(i);
            ins.entry(e.1.as_str()).or_default().push(i);
        }
    }
    for list in outs.values_mut() {
        list.sort_by(|a, b| at[edges[*a].1.as_str()].x.total_cmp(&at[edges[*b].1.as_str()].x));
    }
    for list in ins.values_mut() {
        list.sort_by(|a, b| at[edges[*a].0.as_str()].x.total_cmp(&at[edges[*b].0.as_str()].x));
    }
    let port = |list: &Vec<usize>, i: usize, n: &Node| {
        let k = list.iter().position(|x| *x == i).unwrap_or(0) as f64;
        n.x + n.w * (k + 1.0) / (list.len() as f64 + 1.0)
    };
    let mut placed: Vec<(f64, f64, f64, f64)> = nodes.iter().map(|n| (n.x + n.w / 2.0, n.y + n.h / 2.0, n.w, n.h)).collect();
    let (mut left, mut right) = (0.0, 0.0);
    // The left and right edges of the boxes in some rows.
    let span = |from: usize, to: usize| {
        let inside = nodes.iter().filter(|n| (from..=to).contains(&row_of[n.id.as_str()]));
        inside.fold((f64::MAX, 0.0_f64), |(lo, hi), n| (lo.min(n.x), hi.max(n.x + n.w)))
    };
    let mut drawn: Vec<Edge> = Vec::new();
    for (i, (from, to, kind, label)) in edges.iter().enumerate() {
        let (a, b) = (at[from.as_str()], at[to.as_str()]);
        let (ra, rb) = (row_of[from.as_str()], row_of[to.as_str()]);
        let lw = ((label.iter().map(|l| l.chars().count()).max().unwrap_or(4) as f64 * 5.5 + 48.0) / GRID).ceil() * GRID;
        let lh = 16.0 + LINE_H * label.len() as f64;
        let mut points;
        let mut stub = false;
        let mut spots: Vec<(f64, f64)> = Vec::new();
        if rb == ra + 1 {
            let (sx, sy) = (port(&outs[from.as_str()], i, a), a.y + a.h);
            let (tx, ty) = (port(&ins[to.as_str()], i, b), b.y);
            let my = (sy + ty) / 2.0;
            points = vec![(sx, sy), (sx, my), (tx, my), (tx, ty)];
            // Along the arrow, the middle first, never so near an end
            // that the label would sit on a box.
            let reach = (0.5 - (lh / 2.0 + 10.0) / (ty - sy)).clamp(0.0, 0.4);
            let steps = (1..=10).flat_map(|k| [-1.0, 1.0].map(|d| 0.5 + d * reach * k as f64 / 10.0));
            for t in std::iter::once(0.5).chain(steps) {
                let u = 1.0 - t;
                let at = |a: f64, b: f64, c: f64, d: f64| u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d;
                spots.push((at(sx, sx, tx, tx), at(sy, my, my, ty)));
            }
        } else if far(&edges[i]) {
            // A long way down to the end: stop at an end mark beside the state.
            let row = &rows[ra];
            let go_left = row.len() > 1 && row.first() == Some(&from.as_str());
            let mine: Vec<usize> = edges.iter().enumerate().filter(|(_, e)| e.0 == *from && far(e)).map(|(k, _)| k).collect();
            let k = mine.iter().position(|x| *x == i).unwrap_or(0) as f64;
            let y = a.y + a.h * (k + 1.0) / (mine.len() as f64 + 1.0);
            let dir = if go_left { -1.0 } else { 1.0 };
            let sx = if go_left { a.x } else { a.x + a.w };
            let end = sx + dir * (lw + 34.0);
            stub = true;
            points = vec![(sx, y), (sx + dir * 10.0, y), (end - dir * 10.0, y), (end, y)];
            spots.push((sx + dir * (lw / 2.0 + 14.0), y));
        } else if rb > ra {
            // Past a row or more: down a lane at the side, not through the boxes.
            let (sx, sy) = (port(&outs[from.as_str()], i, a), a.y + a.h);
            let (tx, ty) = (port(&ins[to.as_str()], i, b), b.y);
            // The lane hugs the boxes it passes, on the side nearer the arrow.
            let (lo, hi) = span(ra + 1, rb - 1);
            let mid = (sx + tx) / 2.0;
            let go_left = (mid - lo).abs() < (hi - mid).abs();
            let lane = if go_left {
                left += 1.0;
                lo.min(sx).min(tx) - 8.0 - 16.0 * left
            } else {
                right += 1.0;
                hi.max(sx).max(tx) + 8.0 + 16.0 * right
            };
            points = vec![
                (sx, sy),
                (sx, sy + 40.0),
                (lane, sy + 10.0),
                (lane, sy + 60.0),
                (lane, sy + 60.0),
                (lane, ty - 60.0),
                (lane, ty - 60.0),
                (lane, ty - 10.0),
                (tx, ty - 40.0),
                (tx, ty),
            ];
            for f in [0.12, 0.3, 0.5, 0.7, 0.88] {
                spots.push((lane, sy + 60.0 + f * (ty - sy - 120.0)));
            }
        } else {
            // Back up, or sideways: round the right-hand side.
            right += 1.0;
            let lane = span(rb, ra).1 + 8.0 + 16.0 * right;
            let (sx, sy) = (a.x + a.w, a.y + a.h / 2.0);
            let (tx, ty) = (b.x + b.w, b.y + b.h / 2.0 + if rb == ra { 0.0 } else { 8.0 });
            points = vec![(sx, sy), (lane, sy), (lane, ty), (tx, ty)];
            for f in [0.5, 0.3, 0.7] {
                spots.push((lane - 8.0, sy + f * (ty - sy)));
            }
        }
        // Keep the label off the boxes and off other labels.
        let clear = |x: f64, y: f64| {
            !placed
                .iter()
                .any(|r| (r.0 - x).abs() < (r.2 + lw) / 2.0 + 3.0 && (r.1 - y).abs() < (r.3 + lh) / 2.0 + 3.0)
        };
        let fit = |x: f64| x.clamp(lw / 2.0 + 4.0, width - lw / 2.0 - 4.0);
        let found = spots.iter().map(|(x, y)| (fit(*x), *y)).find(|(x, y)| clear(*x, *y));
        let (lx, mut ly) = found.unwrap_or((fit(spots[0].0), spots[0].1));
        if found.is_none() && rb == ra + 1 {
            // No room beside this arrow: the rows have to move apart.
            tight = tight.or(Some(ra));
        } else if found.is_none() {
            // Down the lane or along the stub it is still beside its line.
            for _ in 0..12 {
                if clear(lx, ly) {
                    break;
                }
                ly += 18.0;
            }
        }
        if stub {
            for p in points.iter_mut() {
                p.1 = ly;
            }
        }
        placed.push((lx, ly, lw, lh));
        drawn.push(Edge {
            from: from.clone(),
            to: to.clone(),
            kind: kind.to_string(),
            label: label.clone(),
            points,
            lx,
            ly,
            lw,
            lh,
            stub,
        });
    }
    // Trim the picture to what was drawn, with the same margin all round.
    let mut start_box = start_box;
    let mut lo = start_box.0;
    let mut hi = start_box.0 + start_box.2;
    for n in &nodes {
        lo = lo.min(n.x);
        hi = hi.max(n.x + n.w);
    }
    for e in &drawn {
        lo = e.points.iter().fold(lo.min(e.lx - e.lw / 2.0), |m, p| m.min(p.0));
        hi = e.points.iter().fold(hi.max(e.lx + e.lw / 2.0), |m, p| m.max(p.0)) + if e.stub { 24.0 } else { 0.0 };
        hi = hi.max(e.lx + e.lw / 2.0);
    }
    let shift = PAD - lo;
    start_box.0 += shift;
    nodes.iter_mut().for_each(|n| n.x += shift);
    for e in drawn.iter_mut() {
        e.lx += shift;
        e.points.iter_mut().for_each(|p| p.0 += shift);
    }
    let width = hi - lo + 2.0 * PAD;
    let graph = Graph {
        name: w.name.clone(),
        width,
        height,
        start,
        start_box,
        nodes,
        edges: drawn,
    };
    (graph, tight)
}
