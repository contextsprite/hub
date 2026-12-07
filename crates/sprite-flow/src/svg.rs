//! The diagram as a picture, for an assistant to show in a conversation
//! and for anywhere else that cannot draw the graph itself.
//!
//! It uses the four colours of the logo and nothing else, but for green
//! and red where they mean yes and no. Everything inside a box or a
//! label sits on a grid of 8: a column for the picture, a column for
//! the text, one line every 16.

use crate::graph::Graph;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// A picture for a kind of state, exit or action: lines in a box of 16.
fn glyph(kind: &str) -> &'static str {
    match kind {
        "wait" | "time" | "timer" | "stale" => r#"<circle cx="8" cy="8" r="6.2"/><path d="M8 4.6V8l2.4 1.6"/>"#,
        "poll" | "stay" => r#"<path d="M13.2 6.5A5.6 5.6 0 0 0 3 6.2M2.8 9.5A5.6 5.6 0 0 0 13 9.8"/><path d="M3 3.2v3h3M13 12.8v-3h-3"/>"#,
        "gate" => r#"<circle cx="8" cy="8" r="6.2"/><path d="M6.3 6.4a1.8 1.8 0 1 1 2.6 1.6c-.6.3-.9.7-.9 1.3M8 11.4v.1"/>"#,
        "think" => r#"<path d="M8 1.8l1.5 4.7L14.2 8l-4.7 1.5L8 14.2 6.5 9.5 1.8 8l4.7-1.5z"/>"#,
        "action" | "call" | "do" => r#"<path d="M9 1.8L3.6 9h3.6L6.6 14.2 12.4 7H8.6z"/>"#,
        "end" => r#"<circle cx="8" cy="8" r="6.2"/><path d="M5.2 8.2l2 2 3.6-4"/>"#,
        "yes" => r#"<path d="M3 8.4l3.2 3.2L13 4.8"/>"#,
        "no" => r#"<path d="M4 4l8 8M12 4l-8 8"/>"#,
        "item" => r#"<path d="M8 2v7M5 6.4l3 3 3-3M2.5 10v3h11v-3"/>"#,
        "reply" => r#"<path d="M2.5 3.5h11v7H7l-3 2.6v-2.6H2.5z"/>"#,
        "check" => r#"<circle cx="7" cy="7" r="4.2"/><path d="M10.2 10.2l3.4 3.4"/>"#,
        "tell" => r#"<path d="M4 11V7.5a4 4 0 0 1 8 0V11l1.2 1.4H2.8zM6.8 14.2h2.4"/>"#,
        "note" => r#"<path d="M4 2h6l2.5 2.5V14H4zM6 7h4.5M6 10h4.5"/>"#,
        "set" => r#"<path d="M3.5 6h9M3.5 10h9"/>"#,
        "always" => r#"<path d="M8 2.5v10M4.5 9L8 12.5 11.5 9"/>"#,
        _ => "",
    }
}

/// The picture with its top left corner at (x, y).
fn icon(kind: &str, x: f64, y: f64) -> String {
    format!(r#"<g class="ic" transform="translate({x:.0} {y:.0})">{}</g>"#, glyph(kind))
}

const STYLE: &str = r#"
.wf{--navy:#2C3859;--amber:#FFC23D;--sky:#9DC4F2;--cream:#FFF6DC;--yes:#2e8b57;--no:#c0392b;--bg:var(--cream);--card:#2C38590a;--ink:var(--navy);--muted:#2C385999;--rule:#2C385926;--acts:var(--amber);--waits:var(--navy);font-family:ui-rounded,system-ui,-apple-system,"Segoe UI",sans-serif}
@media(prefers-color-scheme:dark){.wf{--bg:var(--navy);--card:#FFF6DC12;--ink:var(--cream);--muted:#FFF6DC99;--rule:#FFF6DC26;--acts:var(--amber);--waits:var(--sky);--yes:#6fcf97;--no:#ff8a80}}
.wf .bg{fill:var(--bg)}
.wf .ic{fill:none;stroke:var(--k);stroke-width:1.5;stroke-linecap:round;stroke-linejoin:round}
.wf .k-wait,.wf .k-poll,.wf .k-gate,.wf .k-think{--k:var(--waits)}.wf .k-action{--k:var(--acts)}.wf .k-end{--k:var(--muted)}
.wf .node rect{fill:var(--card);stroke:var(--k);stroke-width:2}
.wf .node.live rect{stroke-width:3}
.wf .node .t{font-size:14px;font-weight:700;fill:var(--ink)}
.wf .node .w{font-size:11px;fill:var(--muted)}
.wf .node .l{font-size:11.5px;fill:var(--ink)}
.wf .node line{stroke:var(--rule)}
.wf .node .lines .ic{--k:var(--muted)}
.wf .badge{fill:var(--amber)}.wf .b{font-size:11px;font-weight:800;fill:var(--navy);text-anchor:middle}
.wf .e-item,.wf .e-reply,.wf .e-time,.wf .e-check,.wf .e-think{--k:var(--waits)}.wf .e-timer,.wf .e-always{--k:var(--acts)}.wf .e-stale{--k:var(--muted)}.wf .e-yes{--k:var(--yes)}.wf .e-no{--k:var(--no)}
.wf .edge{fill:none;stroke:var(--k);stroke-width:1.5}.wf .e-stale .edge{stroke-dasharray:5 4}
.wf .head{fill:var(--k)}
.wf .lab rect{fill:var(--bg);stroke:var(--k);stroke-width:1}
.wf .lab text{font-size:10.5px;fill:var(--ink)}
.wf .lab .do{--k:var(--acts)}
.wf .stub{--k:var(--muted)}.wf .stub circle{fill:var(--bg);stroke:var(--k);stroke-width:1.5}
.wf .start{--k:var(--acts)}.wf .start rect{fill:var(--card);stroke:var(--k);stroke-width:1.6}
.wf .start .h{font-size:10px;font-weight:800;letter-spacing:.14em;fill:var(--muted)}
.wf .start text{font-size:12px;fill:var(--ink)}
"#;

/// The diagram as an SVG that follows the reader's light or dark mode.
pub fn svg(g: &Graph) -> String {
    let mut o = format!(
        r#"<svg class="wf" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {:.0} {:.0}" role="img" aria-label="Diagram of the workflow {}"><style>{STYLE}</style><rect class="bg" width="100%" height="100%" rx="16"/>"#,
        g.width,
        g.height,
        esc(&g.name)
    );
    // The start box: a heading, then its lines, all from the same left edge.
    let (sx, sy, sw, sh) = g.start_box;
    o += &format!(
        r#"<g class="start"><rect x="{sx:.0}" y="{sy:.0}" width="{sw:.0}" height="{sh:.0}" rx="12"/>{}<text class="h" x="{:.0}" y="{:.0}">STARTS</text>"#,
        icon("action", sx + 16.0, sy + 12.0),
        sx + 40.0,
        sy + 24.0
    );
    for (i, line) in g.start.iter().enumerate() {
        let line = if i == 0 { line.trim_start_matches("Starts ") } else { line };
        o += &format!(r#"<text x="{:.0}" y="{:.0}">{}</text>"#, sx + 40.0, sy + 44.0 + 16.0 * i as f64, esc(line));
    }
    if let Some(first) = g.nodes.first() {
        let (x1, y1, x2, y2) = (sx + sw / 2.0, sy + sh, first.x + first.w / 2.0, first.y);
        let my = (y1 + y2) / 2.0;
        o += &format!(
            r#"<path class="edge" d="M{x1:.0},{y1:.0} C{x1:.0},{my:.0} {x2:.0},{my:.0} {x2:.0},{y2:.0}"/>{}"#,
            head(x2, y2, (x2, my))
        );
    }
    o += "</g>";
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
            let cx = end.0 + 11.0 * (end.0 - before.0).signum();
            o += &format!(
                r#"<g class="stub"><circle cx="{cx:.0}" cy="{:.0}" r="10"/>{}</g>"#,
                end.1,
                icon("yes", cx - 8.0, end.1 - 8.0)
            );
        }
    }
    for n in &g.nodes {
        // Columns: the picture at 16, the text at 40. Rows: every 16.
        let (ix, tx) = (n.x + 16.0, n.x + 40.0);
        o += &format!(
            r#"<g class="node k-{}{}"><rect x="{:.0}" y="{:.0}" width="{:.0}" height="{:.0}" rx="12"/>"#,
            n.kind,
            if n.live > 0 { " live" } else { "" },
            n.x,
            n.y,
            n.w,
            n.h
        );
        o += &icon(&n.kind, ix, n.y + 16.0);
        o += &format!(
            r#"<text class="t" x="{tx:.0}" y="{:.0}">{}</text><text class="w" x="{tx:.0}" y="{:.0}">{}</text>"#,
            n.y + 29.0,
            esc(&n.title),
            n.y + 48.0,
            esc(&n.waits)
        );
        if !n.lines.is_empty() {
            o += &format!(
                r#"<line x1="{:.0}" y1="{:.0}" x2="{:.0}" y2="{:.0}"/><g class="lines">"#,
                ix,
                n.y + 64.0,
                n.x + n.w - 16.0,
                n.y + 64.0
            );
            for (i, (kind, text)) in n.lines.iter().enumerate() {
                let top = n.y + 76.0 + 16.0 * i as f64;
                if !kind.is_empty() {
                    o += &icon(kind, ix, top - 1.0);
                }
                o += &format!(r#"<text class="l" x="{tx:.0}" y="{:.0}">{}</text>"#, top + 11.0, esc(text));
            }
            o += "</g>";
        }
        if n.live > 0 {
            o += &format!(
                r#"<circle class="badge" cx="{:.0}" cy="{:.0}" r="11"/><text class="b" x="{:.0}" y="{:.0}">{}</text>"#,
                n.x + n.w,
                n.y,
                n.x + n.w,
                n.y + 4.0,
                n.live
            );
        }
        o += "</g>";
    }
    for e in &g.edges {
        let (left, top) = (e.lx - e.lw / 2.0, e.ly - e.lh / 2.0);
        o += &format!(
            r#"<g class="lab e-{}"><rect x="{left:.0}" y="{top:.0}" width="{:.0}" height="{:.0}" rx="8"/>"#,
            e.kind, e.lw, e.lh
        );
        for (i, line) in e.label.iter().enumerate() {
            let row = top + 8.0 + 16.0 * i as f64;
            let done = line.strip_prefix("⚡ ");
            if i == 0 {
                o += &icon(&e.kind, left + 8.0, row);
            } else if done.is_some() {
                o += &format!(r#"<g class="do">{}</g>"#, icon("do", left + 8.0, row));
            }
            o += &format!(r#"<text x="{:.0}" y="{:.0}">{}</text>"#, left + 32.0, row + 12.0, esc(done.unwrap_or(line)));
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
