//! Simple Markdown as a view of a note: headings, lists, tasks, quotes, code
//! and paragraphs. Inline marks (bold, italic, links, inline code) stay in the
//! block text as typed.

use crate::{Block, BlockKind, NewBlock};

pub fn render_markdown(blocks: &[Block]) -> String {
    let mut out = String::new();
    let mut prev: Option<BlockKind> = None;
    for b in blocks {
        let listy = |k: BlockKind| matches!(k, BlockKind::ListItem | BlockKind::Task);
        if let Some(p) = prev {
            // Consecutive list lines and quote lines stay together.
            let tight = (listy(p) && listy(b.kind)) || (p == BlockKind::Quote && b.kind == BlockKind::Quote);
            out.push_str(if tight { "\n" } else { "\n\n" });
        }
        match b.kind {
            BlockKind::Paragraph => out.push_str(&b.text),
            BlockKind::Heading => {
                out.push_str(&"#".repeat(b.level.clamp(1, 6) as usize));
                out.push(' ');
                out.push_str(&b.text);
            }
            BlockKind::ListItem => {
                out.push_str(&"  ".repeat(b.level as usize));
                out.push_str("- ");
                out.push_str(&b.text);
            }
            BlockKind::Task => {
                out.push_str(&"  ".repeat(b.level as usize));
                out.push_str(if b.checked { "- [x] " } else { "- [ ] " });
                out.push_str(&b.text);
            }
            BlockKind::Quote => {
                for (i, line) in b.text.split('\n').enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str("> ");
                    out.push_str(line);
                }
            }
            BlockKind::Code => {
                out.push_str("```\n");
                out.push_str(&b.text);
                out.push_str("\n```");
            }
        }
        prev = Some(b.kind);
    }
    out
}

pub fn parse_markdown(md: &str) -> Vec<NewBlock> {
    let mut out: Vec<NewBlock> = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let mut code: Option<Vec<&str>> = None;

    fn flush(para: &mut Vec<&str>, out: &mut Vec<NewBlock>) {
        if !para.is_empty() {
            out.push(NewBlock {
                kind: BlockKind::Paragraph,
                level: 0,
                checked: false,
                text: para.join("\n"),
            });
            para.clear();
        }
    }

    for line in md.lines() {
        if let Some(lines) = code.as_mut() {
            if line.trim_start().starts_with("```") {
                out.push(NewBlock {
                    kind: BlockKind::Code,
                    level: 0,
                    checked: false,
                    text: lines.join("\n"),
                });
                code = None;
            } else {
                lines.push(line);
            }
            continue;
        }
        let trimmed = line.trim_start();
        let indent = ((line.len() - trimmed.len()) / 2).min(8) as u8;
        if trimmed.starts_with("```") {
            flush(&mut para, &mut out);
            code = Some(Vec::new());
        } else if trimmed.is_empty() {
            flush(&mut para, &mut out);
        } else if let Some((level, text)) = heading(trimmed) {
            flush(&mut para, &mut out);
            out.push(NewBlock {
                kind: BlockKind::Heading,
                level,
                checked: false,
                text: text.to_string(),
            });
        } else if let Some(rest) = bullet(trimmed) {
            flush(&mut para, &mut out);
            let (kind, checked, text) = match task(rest) {
                Some((checked, text)) => (BlockKind::Task, checked, text),
                None => (BlockKind::ListItem, false, rest),
            };
            out.push(NewBlock {
                kind,
                level: indent,
                checked,
                text: text.to_string(),
            });
        } else if let Some(rest) = trimmed.strip_prefix('>') {
            flush(&mut para, &mut out);
            let text = rest.strip_prefix(' ').unwrap_or(rest);
            match out.last_mut() {
                // Lines of one quote are one block.
                Some(last) if last.kind == BlockKind::Quote && !last.text.is_empty() => {
                    last.text.push('\n');
                    last.text.push_str(text);
                }
                _ => out.push(NewBlock {
                    kind: BlockKind::Quote,
                    level: 0,
                    checked: false,
                    text: text.to_string(),
                }),
            }
            // A blank line ends the quote: mark it by the paragraph flush above.
        } else {
            para.push(trimmed);
        }
    }
    if let Some(lines) = code {
        out.push(NewBlock {
            kind: BlockKind::Code,
            level: 0,
            checked: false,
            text: lines.join("\n"),
        });
    }
    flush(&mut para, &mut out);
    out
}

fn heading(s: &str) -> Option<(u8, &str)> {
    let level = s.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&level) {
        let rest = &s[level..];
        if let Some(text) = rest.strip_prefix(' ') {
            return Some((level as u8, text.trim()));
        }
    }
    None
}

fn bullet(s: &str) -> Option<&str> {
    s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")).or_else(|| s.strip_prefix("+ "))
}

fn task(s: &str) -> Option<(bool, &str)> {
    for (mark, checked) in [("[ ] ", false), ("[x] ", true), ("[X] ", true)] {
        if let Some(text) = s.strip_prefix(mark) {
            return Some((checked, text));
        }
    }
    match s {
        "[ ]" => Some((false, "")),
        "[x]" | "[X]" => Some((true, "")),
        _ => None,
    }
}
