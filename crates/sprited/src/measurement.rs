//! Optional measurements. Requires both box and personal opt-in.
use crate::{mcp::Step, store::Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::LazyLock,
};

pub const SETTING: &str = "record_requests";
pub fn enabled(store: &Store) -> bool {
    std::env::var("SPRITE_MEASURE_REQUESTS").as_deref() == Ok("1") && store.meta(SETTING).is_ok_and(|v| v.as_deref() == Some("true"))
}

fn iban(s: &str) -> bool {
    let s = s.replace(' ', "").to_ascii_uppercase();
    let len = match &s[..2] {
        "NL" => 18,
        "GB" | "DE" => 22,
        "BE" => 16,
        "FR" | "IT" => 27,
        "ES" => 24,
        _ => s.len(),
    };
    s.len() == len
        && (15..=34).contains(&len)
        && s[4..].bytes().any(|b| b.is_ascii_digit())
        && s[4..].bytes().chain(s[..4].bytes()).fold(0u32, |r, b| {
            if b.is_ascii_digit() {
                (10 * r + u32::from(b - b'0')) % 97
            } else {
                (100 * r + u32::from(b - b'A' + 10)) % 97
            }
        }) == 1
}
fn number(s: &str, card: bool) -> bool {
    let d: Vec<_> = s.bytes().filter(u8::is_ascii_digit).map(|b| i32::from(b - b'0')).collect();
    if d.iter().all(|n| *n == 0) {
        return false;
    }
    if card {
        (13..=19).contains(&d.len())
            && d.iter()
                .rev()
                .enumerate()
                .map(|(i, &n)| if i % 2 == 0 { n } else { 2 * n - (if n >= 5 { 9 } else { 0 }) })
                .sum::<i32>()
                % 10
                == 0
    } else {
        d.len() == 9 && (d[..8].iter().enumerate().map(|(i, n)| (9 - i as i32) * n).sum::<i32>() - d[8]) % 11 == 0
    }
}

type Counts = BTreeMap<String, BTreeMap<String, usize>>;

#[derive(Serialize)]
struct Hit {
    kind: &'static str,
    class: &'static str,
    start: usize,
    end: usize,
}

fn detect(text: &str) -> Vec<Hit> {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i-u)\b(?:",
            r"(?P<email>[a-z0-9_%+-]+(?:\.[a-z0-9_%+-]+)*@[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*\.[a-z]{2,})",
            r"|(?P<iban>[a-z]{2}[0-9]{2}(?: [a-z0-9]{4}){2,7} [a-z0-9]{1,4}|[a-z]{2}[0-9]{2}[a-z0-9]{11,30})",
            r"|(?P<postcode>[1-9][0-9]{3} ?[a-z]{2})",
            r"|(?P<card>[0-9](?:[ -]?[0-9]){12,18})",
            r"|(?P<phone>0[1-9](?:[ -]?[0-9]){8})",
            r"|(?P<bsn>[0-9]{9}))\b",
            r"|(?P<international>\+[1-9](?:[ -]?[0-9]){7,14})\b"
        ))
        .unwrap()
    });
    let mut hits = vec![];
    for c in RE.captures_iter(text) {
        let m = c.get(0).unwrap();
        let kind = RE.capture_names().flatten().find(|k| c.name(k).is_some()).unwrap();
        let class = match kind {
            "iban" if iban(m.as_str()) => "checksum",
            "card" | "bsn" if number(m.as_str(), kind == "card") => "checksum",
            "iban" | "card" | "bsn" => continue,
            _ => "pattern",
        };
        let kind = if kind == "international" { "phone" } else { kind };
        hits.push(Hit {
            kind,
            class,
            start: m.start(),
            end: m.end(),
        });
    }
    hits
}

pub struct Capture {
    pub text: String,
    pub images: i64,
    pub truncated: bool,
    pub counts: String,
}
impl Capture {
    pub fn new(mut body: Value) -> Self {
        let mut images = 0;
        for message in body["messages"].as_array_mut().into_iter().flatten() {
            if let Some(blocks) = message["content"].as_array_mut() {
                blocks.retain(|b| {
                    let image = b["type"] == "image" || b["type"] == "image_url";
                    images += i64::from(image);
                    !image
                });
            }
        }
        let mut text = body.to_string();
        let mut counts = Counts::new();
        for h in detect(&text) {
            *counts.entry(h.kind.into()).or_default().entry(h.class.into()).or_default() += 1;
        }
        let limit = text.floor_char_boundary(256 * 1024);
        let truncated = limit < text.len();
        text.truncate(limit);
        Self {
            text,
            images,
            truncated,
            counts: json!(counts).to_string(),
        }
    }
}
pub fn detail(text: String, images: i64, truncated: bool, counts: String, lookup: Option<String>) -> Value {
    json!({
        "hits": detect(&text),
        "text": text,
        "images": images,
        "truncated": truncated,
        "counts": serde_json::from_str::<Counts>(&counts).ok(),
        "lookup": lookup.and_then(|s|serde_json::from_str::<Lookup>(&s).ok())
    })
}

#[derive(Default, Serialize, Deserialize)]
struct Lookup {
    tools: usize,
    rows: usize,
    read_only: bool,
    copied: usize,
    characters: usize,
    lookup: bool,
}
fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}
fn measure(steps: &[Step], answer: &str) -> Lookup {
    let mut l = Lookup {
        tools: steps.len(),
        characters: answer.chars().count(),
        read_only: !steps.is_empty(),
        ..Default::default()
    };
    // Consume each matching word at most once. Keep only the answer vocabulary.
    let mut remaining = HashMap::<String, usize>::new();
    for word in words(answer) {
        *remaining.entry(word.to_lowercase()).or_default() += 1;
    }
    for s in steps {
        l.read_only &= s.ok
            && matches!(
                s.tool.as_str(),
                "schema" | "query" | "search" | "get" | "sources" | "workflows" | "about" | "who_is" | "file_read"
            );
        if !s.ok {
            continue;
        }
        let v = serde_json::from_str::<Value>(&s.gave).unwrap_or_default();
        let data = ["rows", "items", "results", "sources", "matches", "types", "workflows"]
            .iter()
            .find_map(|k| v[*k].is_array().then_some(&v[*k]))
            .unwrap_or(&v);
        l.rows += data.as_array().map_or(usize::from(!data.is_null()), Vec::len);
        let mut values = vec![data];
        while let Some(value) = values.pop() {
            match value {
                Value::Array(a) => values.extend(a),
                Value::Object(o) => values.extend(o.values()),
                Value::Null => (),
                _ => {
                    let raw = value.to_string();
                    for word in words(value.as_str().unwrap_or(&raw)) {
                        if let Some(n) = remaining.get_mut(&word.to_lowercase())
                            && *n > 0
                        {
                            l.copied += word.chars().count();
                            *n -= 1;
                        }
                    }
                }
            }
        }
    }
    l.lookup = l.read_only && l.rows > 0 && l.characters > 0 && l.copied * 100 >= 60 * l.characters;
    l
}
pub fn finish(store: &Store, run: &str, steps: &[Step], answer: &str) {
    if enabled(store) {
        let data = json!(measure(steps, answer)).to_string();
        let _ = store.db().execute(
            "UPDATE model_calls SET lookup=? WHERE id=(SELECT max(id) FROM model_calls WHERE task='chat' AND run=?) AND request IS NOT NULL",
            [data.as_str(), run],
        );
    }
}

#[derive(Default, Serialize)]
struct Summary {
    requests: usize,
    with_hits: usize,
    hits: Counts,
    answers: usize,
    lookups: usize,
    read_only: usize,
    tools: usize,
    rows: usize,
    copied: usize,
    characters: usize,
}
pub fn summary(store: &Store, from: u64) -> anyhow::Result<Value> {
    let db = store.db();
    let mut stmt = db.prepare("SELECT task,step,counts,lookup FROM model_calls WHERE at>=? AND counts IS NOT NULL")?;
    let mut rows = stmt.query([from as i64])?;
    let mut groups = BTreeMap::<(String, String), Summary>::new();
    while let Some(r) = rows.next()? {
        let g = groups.entry((r.get(0)?, r.get(1)?)).or_default();
        let counts: Counts = serde_json::from_str(&r.get::<_, String>(2)?)?;
        g.requests += 1;
        g.with_hits += usize::from(!counts.is_empty());
        for (k, classes) in counts {
            for (c, n) in classes {
                *g.hits.entry(k.clone()).or_default().entry(c).or_default() += n;
            }
        }
        if let Some(data) = r.get::<_, Option<String>>(3)? {
            let l: Lookup = serde_json::from_str(&data)?;
            g.answers += 1;
            g.lookups += usize::from(l.lookup);
            g.read_only += usize::from(l.read_only);
            g.tools += l.tools;
            g.rows += l.rows;
            g.copied += l.copied;
            g.characters += l.characters;
        }
    }
    Ok(Value::Array(
        groups
            .into_iter()
            .map(|((task, step), g)| {
                let mut v = json!(g);
                v["task"] = json!(task);
                v["step"] = json!(step);
                v
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identifiers() {
        for (kind, valid, invalid, near) in [
            ("iban", "NL91 ABNA 0417 1643 00", "NL90ABNA0417164300", "NL91ABNA041716430"),
            ("card", "4242 4242 4242 4242", "4242424242424241", "x4242424242424242"),
            ("bsn", "123456782", "123456783", "12345678"),
            ("phone", "+1 202 555 0100", "+12", "x0612345678"),
            ("postcode", "1234 AB", "0123 AB", "1234 ABC"),
            ("email", "test+tag@example.org", "test@invalid", "test@example.o"),
        ] {
            let hits = detect(valid);
            assert_eq!(hits.len(), 1, "{valid}");
            assert_eq!(hits[0].kind, kind);
            for s in [invalid, near] {
                assert!(detect(s).is_empty(), "{s}");
            }
        }
    }
    #[test]
    fn photos_and_bound() {
        let c = Capture::new(
            json!({"messages":[{"content":[{"type":"image","source":{"data":"SECRET"}},{"type":"image_url","image_url":"SECRET"},{"type":"text","text":"😀".repeat(70000)+" test@example.org"}]}]}),
        );
        assert!(c.truncated && c.text.len() <= 256 * 1024 && !c.text.contains("SECRET"));
        assert_eq!(c.images, 2);
        assert_eq!(c.counts, r#"{"email":{"pattern":1}}"#);
    }
    #[test]
    fn writes_and_commentary_are_not_lookups() {
        let mut steps = [Step {
            tool: "save".into(),
            ok: true,
            gave: r#"{"rows":["blue"]}"#.into(),
            card: None,
        }];
        assert!(!measure(&steps, "blue").lookup);
        steps[0].tool = "query".into();
        assert!(!measure(&steps, "blue is an excellent choice for this").lookup);
    }
}
