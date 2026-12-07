//! The diagram as a picture, for an assistant to show in a conversation
//! and for anywhere else that cannot draw the graph itself.

use crate::graph::Graph;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn icon(kind: &str) -> &'static str {
    match kind {
        "wait" => "⏳",
        "poll" => "🔄",
        "gate" => "✋",
        "think" => "🧠",
        "action" => "⚡",
        "end" => "✓",
        "item" => "📥",
        "reply" => "💬",
        "time" | "timer" => "⏱",
        "check" => "🔎",
        "yes" => "✓",
        "no" => "✕",
        "stale" => "⏱",
        "tell" => "🔔",
        "note" => "📝",
        "call" => "⚡",
        "set" => "✎",
        "stay" => "↻",
        _ => "",
    }
}

const STYLE: &str = r#"
.wf{--bg:#fbf8f3;--card:#fff;--ink:#1d1b18;--muted:#6f6a62;--line:#d9d2c6;--wait:#3b82c4;--poll:#0e9aa7;--gate:#d98a00;--think:#8b5cf6;--action:#e0662f;--end:#5c8a4e;--yes:#3f8f4f;--no:#c2453a;font-family:ui-rounded,system-ui,-apple-system,"Segoe UI",sans-serif}
@media(prefers-color-scheme:dark){.wf{--bg:#16150f;--card:#22201a;--ink:#f3efe6;--muted:#a39d91;--line:#3d3a31;--wait:#6fb0ea;--poll:#4fc7d1;--gate:#f0b040;--think:#b79cff;--action:#ff8f5c;--end:#8fc07e;--yes:#7fcf8f;--no:#f0827a}}
.wf .bg{fill:var(--bg)}
.wf .node rect.box{fill:var(--card);stroke-width:1.6}
.wf .node rect.bar{stroke:none}
.wf .node .t{font-size:14px;font-weight:700;fill:var(--ink)}
.wf .node .w{font-size:11px;fill:var(--muted)}
.wf .node .l{font-size:11.5px;fill:var(--ink)}
.wf .node line{stroke:var(--line)}
.wf .k-wait{--k:var(--wait)}.wf .k-poll{--k:var(--poll)}.wf .k-gate{--k:var(--gate)}.wf .k-think{--k:var(--think)}.wf .k-action{--k:var(--action)}.wf .k-end{--k:var(--end)}
.wf .node rect.box{stroke:var(--k)}.wf .node rect.bar{fill:var(--k)}
.wf .node.live rect.box{stroke-width:3}
.wf .badge{fill:var(--action)}.wf .b{font-size:11px;font-weight:800;fill:#fff;text-anchor:middle}
.wf .edge{fill:none;stroke:var(--muted);stroke-width:1.5}
.wf .e-yes{--e:var(--yes)}.wf .e-no{--e:var(--no)}.wf .e-think{--e:var(--think)}.wf .e-timer{--e:var(--gate)}.wf .e-stale{--e:var(--muted)}.wf .e-item,.wf .e-reply,.wf .e-time{--e:var(--wait)}.wf .e-check{--e:var(--poll)}.wf .e-always{--e:var(--action)}
.wf .edge{stroke:var(--e)}.wf .e-stale.edge{stroke-dasharray:5 4}.wf .e-always.edge{stroke-dasharray:1 4;stroke-linecap:round;stroke-width:2}
.wf .head{fill:var(--e)}
.wf .lab rect{fill:var(--bg);stroke:var(--e);stroke-opacity:.55}
.wf .lab text{font-size:10.5px;text-anchor:middle;fill:var(--ink)}
.wf .lab text.do{fill:var(--action);font-weight:700}
.wf .stub circle{fill:var(--card);stroke:var(--end);stroke-width:1.6}.wf .stub text{font-size:11px;font-weight:800;fill:var(--end);text-anchor:middle}
.wf .start rect{fill:var(--card);stroke:var(--action);stroke-width:1.4}
.wf .start .h{font-size:10px;font-weight:800;letter-spacing:.14em;fill:var(--action);text-anchor:middle}
.wf .start text{font-size:12px;fill:var(--ink);text-anchor:middle}
"#;

/// The diagram as an SVG that follows the reader's light or dark mode.
pub fn svg(g: &Graph) -> String {
    let mut o = format!(
        r#"<svg class="wf" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {:.0} {:.0}" role="img" aria-label="Diagram of the workflow {}"><style>{STYLE}</style><rect class="bg" width="100%" height="100%" rx="18"/>"#,
        g.width,
        g.height,
        esc(&g.name)
    );
    // The start box and its arrow to the first state.
    let (sx, sy, sw, sh) = g.start_box;
    o += &format!(
        r#"<g class="start"><rect x="{sx:.0}" y="{sy:.0}" width="{sw:.0}" height="{sh:.0}" rx="14"/><text class="h" x="{:.0}" y="{:.0}">STARTS</text>"#,
        sx + sw / 2.0,
        sy + 19.0
    );
    for (i, line) in g.start.iter().enumerate() {
        let line = if i == 0 { line.trim_start_matches("Starts ") } else { line };
        o += &format!(r#"<text x="{:.0}" y="{:.0}">{}</text>"#, sx + sw / 2.0, sy + 37.0 + 17.0 * i as f64, esc(line));
    }
    o += "</g>";
    if let Some(first) = g.nodes.first() {
        let (x1, y1, x2, y2) = (sx + sw / 2.0, sy + sh, first.x + first.w / 2.0, first.y);
        o += &format!(
            r#"<g class="e-always"><path class="edge" style="stroke-dasharray:none;stroke-width:1.5" d="M{x1:.0},{y1:.0} C{x1:.0},{:.0} {x2:.0},{:.0} {x2:.0},{:.0}"/>{}</g>"#,
            (y1 + y2) / 2.0,
            (y1 + y2) / 2.0,
            y2 - 7.0,
            head(x2, y2, (x2, (y1 + y2) / 2.0))
        );
    }
    for e in &g.edges {
        let p = &e.points;
        let mut d = format!("M{:.0},{:.0}", p[0].0, p[0].1);
        for c in p[1..].chunks(3) {
            if let [a, b, end] = c {
                d += &format!(" C{:.0},{:.0} {:.0},{:.0} {:.0},{:.0}", a.0, a.1, b.0, b.1, end.0, end.1);
            }
        }
        let (end, before) = (p[p.len() - 1], p[p.len() - 2]);
        o += &format!(r#"<g class="e-{}"><path class="edge" d="{d}"/>{}</g>"#, e.kind, head(end.0, end.1, before));
        if e.stub {
            o += &format!(
                r#"<g class="stub"><circle cx="{:.0}" cy="{:.0}" r="10"/><text x="{:.0}" y="{:.0}">✓</text></g>"#,
                end.0 + 11.0 * (end.0 - before.0).signum(),
                end.1,
                end.0 + 11.0 * (end.0 - before.0).signum(),
                end.1 + 4.0
            );
        }
    }
    for n in &g.nodes {
        o += &format!(
            r#"<g class="node k-{}{}"><rect class="box" x="{:.0}" y="{:.0}" width="{:.0}" height="{:.0}" rx="14"/><rect class="bar" x="{:.0}" y="{:.0}" width="5" height="{:.0}" rx="2.5"/>"#,
            n.kind,
            if n.live > 0 { " live" } else { "" },
            n.x,
            n.y,
            n.w,
            n.h,
            n.x + 8.0,
            n.y + 10.0,
            n.h - 20.0
        );
        o += &format!(
            r#"<text class="t" x="{:.0}" y="{:.0}">{} {}</text><text class="w" x="{:.0}" y="{:.0}">{}</text>"#,
            n.x + 22.0,
            n.y + 25.0,
            icon(&n.kind),
            esc(&n.title),
            n.x + 22.0,
            n.y + 43.0,
            esc(&n.waits)
        );
        if !n.lines.is_empty() {
            o += &format!(
                r#"<line x1="{:.0}" y1="{:.0}" x2="{:.0}" y2="{:.0}"/>"#,
                n.x + 22.0,
                n.y + 53.0,
                n.x + n.w - 12.0,
                n.y + 53.0
            );
        }
        for (i, (kind, text)) in n.lines.iter().enumerate() {
            let y = n.y + 71.0 + 17.0 * i as f64;
            o += &format!(
                r#"<text class="l" x="{:.0}" y="{y:.0}">{}</text><text class="l" x="{:.0}" y="{y:.0}">{}</text>"#,
                n.x + 22.0,
                icon(kind),
                n.x + 42.0,
                esc(text)
            );
        }
        if n.live > 0 {
            o += &format!(
                r#"<circle class="badge" cx="{:.0}" cy="{:.0}" r="11"/><text class="b" x="{:.0}" y="{:.0}">{}</text>"#,
                n.x + n.w - 4.0,
                n.y + 4.0,
                n.x + n.w - 4.0,
                n.y + 8.0,
                n.live
            );
        }
        o += "</g>";
    }
    for e in &g.edges {
        o += &format!(
            r#"<g class="lab e-{}"><rect x="{:.0}" y="{:.0}" width="{:.0}" height="{:.0}" rx="8"/>"#,
            e.kind,
            e.lx - e.lw / 2.0,
            e.ly - e.lh / 2.0,
            e.lw,
            e.lh
        );
        for (i, line) in e.label.iter().enumerate() {
            let text = if i == 0 { format!("{} {line}", icon(&e.kind)) } else { line.clone() };
            o += &format!(
                r#"<text{} x="{:.0}" y="{:.0}">{}</text>"#,
                if line.starts_with('⚡') { r#" class="do""# } else { "" },
                e.lx,
                e.ly - e.lh / 2.0 + 15.0 + 15.0 * i as f64,
                esc(&text)
            );
        }
        o += "</g>";
    }
    o + "</svg>"
}

/// An arrowhead at (x, y), pointing the way the line came from `from`.
fn head(x: f64, y: f64, from: (f64, f64)) -> String {
    let (dx, dy) = (x - from.0, y - from.1);
    let len = (dx * dx + dy * dy).sqrt().max(0.001);
    let (ux, uy) = (dx / len, dy / len);
    let (bx, by) = (x - ux * 9.0, y - uy * 9.0);
    format!(
        r#"<path class="head" d="M{x:.1},{y:.1} L{:.1},{:.1} L{:.1},{:.1} z"/>"#,
        bx - uy * 4.5,
        by + ux * 4.5,
        bx + uy * 4.5,
        by - ux * 4.5
    )
}
