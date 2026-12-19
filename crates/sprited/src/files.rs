//! Files the person hands to their box in a conversation: a statement
//! from their card, a letter, an export. A file is read on the box: the
//! text is taken out of it here, and what the model gets is that text
//! when it asks for it, never the file. Lines of a statement, each a
//! date and an amount, are found by fixed rules and can be kept as
//! transactions without the model reading them one by one.
//!
//! A photo has no text to take out: the model is shown the latest few
//! of a conversation with what was said. A voice note comes with what
//! the phone heard in it, and those words are what the model gets.

use std::sync::LazyLock;

use chrono::{Datelike, NaiveDate};
use regex::Regex;
use serde_json::{Map, Value, json};
use sprite_proto::ChatFile;

use crate::store::Store;

/// The most one file may be, in bytes, and the most files with one message.
pub const MOST: usize = 8 * 1024 * 1024;
pub const MOST_FILES: usize = 4;
/// The most of a file's text that is kept.
const MOST_TEXT: usize = 2_000_000;
/// What a photo and a voice note are called, as a file's kind.
pub const PHOTO: &str = "photo";
pub const VOICE: &str = "voice note";
/// The largest photo the model is shown, in bytes: its service takes
/// no more once it is written as text.
pub const MOST_SHOWN: u64 = 3_600_000;
/// How many of a conversation's photos the model is shown: the latest.
pub const SHOWN: usize = 4;
/// The most of what was heard in a voice note that is kept, in characters.
const MOST_HEARD: usize = 8000;
/// The fewest lines with a date and an amount that make a statement.
const FEWEST: usize = 3;

/// What the box made of a file.
pub struct Read {
    pub kind: String,
    pub text: String,
    pub about: String,
}

/// What kind of picture these bytes are, by how they begin, as the
/// model's service names it; none when they are not one it takes.
pub fn picture(body: &[u8]) -> Option<&'static str> {
    if body.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if body.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if body.len() > 12 && body.starts_with(b"RIFF") && &body[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Whether a file is a recording of sound, by its name's ending.
fn sound(ending: &str) -> bool {
    ["m4a", "mp3", "wav", "aac", "caf", "ogg", "opus", "flac"].contains(&ending)
}

/// Read a file: what it is, the text in it, and a sentence about it.
/// `heard` is what the phone heard in a voice note; empty for the rest.
/// Slow for a large PDF: not for the async side.
pub fn read(name: &str, body: &[u8], heard: &str) -> Read {
    let ending = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if picture(body).is_some() {
        let about = if body.len() as u64 > MOST_SHOWN {
            "A photo, too large to be shown to the model."
        } else {
            "A photo."
        };
        return Read {
            kind: PHOTO.into(),
            text: String::new(),
            about: about.into(),
        };
    }
    if sound(&ending) {
        let heard: String = heard.trim().chars().take(MOST_HEARD).collect();
        let about = if heard.is_empty() {
            "A voice note; the phone could make out no words in it."
        } else {
            "A voice note; the phone wrote down what was said in it."
        };
        return Read {
            kind: VOICE.into(),
            text: heard,
            about: about.into(),
        };
    }
    let (kind, text, mut about) = if body.starts_with(b"%PDF") {
        match pdf(body) {
            Some(pages) => {
                let text = pages.join("\n");
                let count = format!("{} page{}", pages.len(), if pages.len() == 1 { "" } else { "s" });
                let about = if text.trim().is_empty() {
                    format!("A PDF of {count} with no text in it that the box can read; it may be a scan.")
                } else {
                    format!("A PDF of {count}.")
                };
                ("PDF", text, about)
            }
            None => ("PDF", String::new(), "A PDF the box could not open.".to_string()),
        }
    } else {
        match std::str::from_utf8(body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body)) {
            Ok(text) if !text.contains('\0') => {
                let kind = if ["csv", "tsv"].contains(&ending.as_str()) { "CSV" } else { "text" };
                let lines = text.lines().count();
                (kind, text.to_string(), format!("{lines} line{} of text.", if lines == 1 { "" } else { "s" }))
            }
            _ => ("", String::new(), "The box cannot read this kind of file.".to_string()),
        }
    };
    let kind = match kind {
        "" if ending.is_empty() || ending.len() > 5 => "file".to_string(),
        "" => ending.to_uppercase(),
        kind => kind.to_string(),
    };
    let text: String = if text.len() > MOST_TEXT {
        text.chars().take(MOST_TEXT).collect()
    } else {
        text
    };
    let lines = statement(&kind, &text);
    if lines.len() >= FEWEST {
        about.push(' ');
        about.push_str(&summary(&lines));
    }
    Read { kind, text, about }
}

/// The text of each page of a PDF. The reader is kept from taking the
/// box down with it over a file it does not understand.
fn pdf(body: &[u8]) -> Option<Vec<String>> {
    let body = body.to_vec();
    std::panic::catch_unwind(move || pdf_extract::extract_text_from_mem_by_pages(&body).ok())
        .ok()
        .flatten()
}

/// What a statement holds, in a sentence.
fn summary(lines: &[Line]) -> String {
    let from = lines.iter().map(|l| l.day.as_str()).min().unwrap_or("");
    let to = lines.iter().map(|l| l.day.as_str()).max().unwrap_or("");
    let out: f64 = lines.iter().filter(|l| l.amount < 0.0 && l.what.is_empty()).map(|l| -l.amount).sum();
    let back: f64 = lines.iter().filter(|l| l.amount > 0.0 && l.what.is_empty()).map(|l| l.amount).sum();
    format!(
        "It reads as a statement: {} lines with a date and an amount, {from} to {to}, {out:.2} out and {back:.2} in.",
        lines.len()
    )
}

/// What the model is told of the files that came with something said.
/// `shown` holds the ids of the photos it is shown beside these words.
pub fn told(files: &[ChatFile], shown: &std::collections::HashSet<String>) -> String {
    files
        .iter()
        .map(|f| {
            if f.kind == VOICE {
                return if f.heard.is_empty() {
                    "[They sent a voice note, kept on the box; the phone could make out no words in it. Ask them to say it again or to type it.]".to_string()
                } else {
                    // Their own words, as the phone heard them: it may have misheard a name.
                    format!(
                        "[They said this in a voice note, written down by their phone, which may have misheard a word:]\n{}",
                        f.heard
                    )
                };
            }
            let more = if f.kind != PHOTO {
                ""
            } else if shown.contains(&f.id) {
                " You are shown it here."
            } else if f.size > MOST_SHOWN {
                " Ask them for a smaller one if you need to look at it."
            } else {
                " It is not shown to you again here: ask them to send it once more if you need to look at it."
            };
            format!(
                "[With this they handed over a file, kept on the box: `{}` ({}, {} kB), id `{}`. {}{more}]",
                f.name,
                f.kind,
                f.size.div_ceil(1024),
                f.id,
                f.about
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A photo as the model's service takes one, to go beside what was said.
pub fn shown(store: &Store, id: &str) -> Option<Value> {
    let (_, _, body) = store.file_body(id).ok().flatten()?;
    let media = picture(&body)?;
    Some(json!({ "type": "image", "source": { "type": "base64", "media_type": media, "data": sprite_proto::b64(&body) } }))
}

/// The tool `file_read`: a file's text, a stretch at a time.
pub fn file_read(store: &Store, args: &Map<String, Value>, most: usize) -> Result<Value, String> {
    let id = args.get("file").and_then(Value::as_str).unwrap_or("");
    let Some(text) = store.file_text(id).map_err(|e| e.to_string())? else {
        return Err("there is no such file; its id is in the message it came with".into());
    };
    if text.trim().is_empty() {
        return Err("the box could read no text out of this file".into());
    }
    let from = args.get("from").and_then(Value::as_u64).unwrap_or(0) as usize;
    let room = most.saturating_sub(200).max(1000);
    let part: String = text.chars().skip(from).take(room).collect();
    let end = from + part.chars().count();
    let whole = text.chars().count();
    Ok(Value::String(if end < whole {
        format!("{part}\n\n[{end} of {whole} characters so far. For what follows, call again with from = {end}.]")
    } else {
        part
    }))
}

/// The tool `statement_keep`: the lines of a statement become the
/// person's transactions, each kept once however often it is asked.
/// A line that pays off the card's bill is left out: the bank account
/// it was paid from already has it.
pub fn statement_keep(hub: &crate::hub::Hub, store: &Store, args: &Map<String, Value>) -> Result<Value, String> {
    let id = args.get("file").and_then(Value::as_str).unwrap_or("");
    let account = args.get("account").and_then(Value::as_str).unwrap_or("").trim();
    if account.is_empty() {
        return Err("say in `account` which card or account the statement is of, as the person calls it".into());
    }
    let currency = args.get("currency").and_then(Value::as_str).unwrap_or("EUR").trim().to_uppercase();
    let (Some(file), Some(text)) = (store.file(id).map_err(|e| e.to_string())?, store.file_text(id).map_err(|e| e.to_string())?) else {
        return Err("there is no such file; its id is in the message it came with".into());
    };
    let lines = statement(&file.kind, &text);
    if lines.len() < FEWEST {
        return Err("the box finds no lines with a date and an amount in this file. Read it with `file_read`; \
                    rows you find yourself can be kept with `table_put`."
            .into());
    }
    // Where nothing brings transactions in yet, they get a table of their own.
    let sourced = hub.connectors.list().iter().any(|p| p.writes.iter().any(|k| k == "transaction"));
    if !sourced && store.table("transaction").map_err(|e| e.to_string())?.is_none() {
        let column = |name: &str, kind: &str| crate::store::TableColumn {
            name: name.into(),
            kind: kind.into(),
        };
        let columns = [
            column("day", "date"),
            column("amount", "number"),
            column("currency", "text"),
            column("counterparty", "text"),
            column("description", "text"),
            column("account", "text"),
        ];
        store
            .table_define("transaction", "Money in and out, a row a payment. Negative: money out.", &columns, "box")
            .map_err(|e| e.to_string())?;
    }
    let (mut kept, mut already, mut left_out) = (0, 0, 0);
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for line in &lines {
        if line.what == "payoff" {
            left_out += 1;
            continue;
        }
        // The same payment twice on a day is two payments: they are told apart by their turn.
        let same = format!("{}|{:.2}|{}", line.day, line.amount, line.description.to_lowercase());
        let turn = seen.entry(same.clone()).or_insert(0);
        *turn += 1;
        let key = format!("statement|{}|{same}|{turn}", account.to_lowercase());
        let mut fields = Map::new();
        fields.insert("day".into(), json!(line.day));
        fields.insert("amount".into(), json!(line.amount));
        fields.insert("currency".into(), json!(currency));
        fields.insert("counterparty".into(), json!(line.description));
        fields.insert("description".into(), json!(line.description));
        fields.insert("account".into(), json!(account));
        fields.insert("bank".into(), json!(account));
        fields.insert("from_file".into(), json!(file.name));
        if line.what == "transfer" {
            fields.insert("transfer".into(), json!(true));
        }
        let at = crate::day_start(&line.day);
        if store
            .record_put("transaction", &key, at, &line.description, &fields, false)
            .map_err(|e| e.to_string())?
        {
            kept += 1;
        } else {
            already += 1;
        }
    }
    let days = lines.iter().map(|l| l.day.as_str());
    Ok(json!({
        "kept": kept,
        "already_there": already,
        "left_out_as_paying_off_the_bill": left_out,
        "account": account,
        "from": days.clone().min(),
        "to": days.max(),
        "note": "They are rows of `transaction` now; count and sum them with `query`.",
    }))
}

// ---- finding the lines of a statement ----

/// One line of a statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    /// YYYY-MM-DD.
    pub day: String,
    /// Negative: money out.
    pub amount: f64,
    pub description: String,
    /// Empty for a payment or a refund; `payoff` for the bill being
    /// paid off; `transfer` for money moved onto or off the card.
    pub what: &'static str,
}

static AMOUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-+]?\d{1,3}(?:[.\s]\d{3})*,\d{2}|[-+]?\d+(?:,\d{3})*\.\d{2}|[-+]?\d+,\d{2}").unwrap());
static DUTCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\d{1,3}(?:\.\d{3})*,\d{1,2}|\d+,\d{1,2})$").unwrap());
static ENGLISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\d{1,3}(?:,\d{3})*\.\d{1,2}|\d+\.\d{1,2})$").unwrap());
static WORDED_DAY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d{1,2})\s+([a-z]{3})[a-z.]*\s*(\d{4})?$").unwrap());
static LINE_DAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d{1,2}[-/.]\d{1,2}[-/.]\d{2,4}|\d{4}-\d{2}-\d{2}|\d{1,2}\s+[a-z]{3}[a-z.]*(?:\s+\d{4})?)\s+").unwrap());
static SIGNED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s-\d[\d.]*,\d{2}\s*$").unwrap());
static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(20\d{2})\b").unwrap());
static TRANSFER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)positive balance|positief saldo|overboeking (naar|van)|transfer (to|from)").unwrap());
static PAYOFF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)aflossing|incasso ing creditcard|betaling ontvangen|payment received|^incasso$").unwrap());
static TOTALS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)vorig saldo|nieuw saldo|totaal|previous balance|new balance").unwrap());

const MONTHS: [(&str, u32); 16] = [
    ("jan", 1),
    ("feb", 2),
    ("mrt", 3),
    ("mar", 3),
    ("maa", 3),
    ("apr", 4),
    ("mei", 5),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("okt", 10),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];
const DAY_COLUMNS: [&str; 6] = ["transactiedatum", "datum", "date", "transaction date", "boekingsdatum", "booking date"];
const AMOUNT_COLUMNS: [&str; 5] = ["bedrag (eur)", "bedrag", "amount", "amount (eur)", "eur"];
const WORD_COLUMNS: [&str; 6] = ["omschrijving", "description", "naam / omschrijving", "naam", "merchant", "tegenpartij"];
const SIGN_COLUMNS: [&str; 5] = ["af bij", "af/bij", "debit/credit", "credit/debit", "type"];

/// An amount as written, Dutch (1.234,56) or English (1,234.56).
pub fn amount(text: &str) -> Option<f64> {
    let t: String = text.trim().replace(['€', ' ', '\u{a0}'], "").replace("EUR", "");
    let negative = t.starts_with('-') || t.ends_with('-');
    let t = t.trim_matches(['+', '-']);
    let value: f64 = if DUTCH.is_match(t) {
        t.replace('.', "").replace(',', ".").parse().ok()?
    } else if ENGLISH.is_match(t) {
        t.replace(',', "").parse().ok()?
    } else if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
        t.parse().ok()?
    } else {
        return None;
    };
    Some(if negative { -value } else { value })
}

/// A day as written, as YYYY-MM-DD. `year` is for a day written without one.
pub fn day(text: &str, year: Option<i32>) -> Option<String> {
    let t = text.trim().to_lowercase();
    let sane = |d: NaiveDate| (1990..=2100).contains(&d.year()).then(|| d.format("%Y-%m-%d").to_string());
    if t.len() == 8 && t.chars().all(|c| c.is_ascii_digit()) {
        return NaiveDate::parse_from_str(&format!("{}-{}-{}", &t[..4], &t[4..6], &t[6..]), "%Y-%m-%d")
            .ok()
            .and_then(sane);
    }
    for format in ["%Y-%m-%d", "%d-%m-%Y", "%d/%m/%Y", "%d.%m.%Y", "%d-%m-%y", "%d/%m/%y"] {
        if let Some(found) = NaiveDate::parse_from_str(&t, format).ok().and_then(sane) {
            return Some(found);
        }
    }
    let worded = WORDED_DAY.captures(&t)?;
    let month = MONTHS.iter().find(|(name, _)| *name == &worded[2])?.1;
    let year = worded.get(3).and_then(|y| y.as_str().parse().ok()).or(year)?;
    NaiveDate::from_ymd_opt(year, month, worded[1].parse().ok()?).and_then(sane)
}

/// The lines of a statement in a file's text; none when it is not one.
pub fn statement(kind: &str, text: &str) -> Vec<Line> {
    let mut lines = if kind == "PDF" { Vec::new() } else { from_table(text) };
    if lines.is_empty() {
        lines = from_text(text);
    }
    for line in &mut lines {
        line.what = if PAYOFF.is_match(&line.description) {
            "payoff"
        } else if TRANSFER.is_match(&line.description) {
            "transfer"
        } else {
            ""
        };
    }
    lines
}

/// Rows of separated values, with quotes as spreadsheets write them.
fn rows(text: &str, by: char) -> Vec<Vec<String>> {
    let (mut all, mut row, mut cell, mut quoted) = (Vec::new(), Vec::new(), String::new(), false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cell.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == by && !quoted => row.push(std::mem::take(&mut cell)),
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut cell));
                all.push(std::mem::take(&mut row));
            }
            c => cell.push(c),
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        all.push(row);
    }
    all
}

fn column(header: &[String], names: &[&str]) -> Option<usize> {
    let header: Vec<String> = header.iter().map(|c| c.trim().to_lowercase()).collect();
    names
        .iter()
        .find_map(|name| header.iter().position(|c| c == name))
        .or_else(|| header.iter().position(|c| names.iter().any(|name| c.contains(name))))
}

/// A statement exported as a table: a header naming a date and an
/// amount, then a row a line.
fn from_table(text: &str) -> Vec<Line> {
    let head: String = text.lines().take(10).collect::<Vec<_>>().join("\n");
    let by = [';', ',', '\t', '|'].into_iter().max_by_key(|by| head.matches(*by).count()).unwrap_or(',');
    let rows = rows(text, by);
    let Some(top) = rows
        .iter()
        .take(10)
        .position(|r| column(r, &DAY_COLUMNS).is_some() && column(r, &AMOUNT_COLUMNS).is_some())
    else {
        return Vec::new();
    };
    let header = &rows[top];
    let (Some(day_at), Some(amount_at)) = (column(header, &DAY_COLUMNS), column(header, &AMOUNT_COLUMNS)) else {
        return Vec::new();
    };
    let (words_at, sign_at) = (column(header, &WORD_COLUMNS), column(header, &SIGN_COLUMNS));
    let mut lines = Vec::new();
    let mut any_sign = false;
    for row in &rows[top + 1..] {
        let (Some(day_cell), Some(amount_cell)) = (row.get(day_at), row.get(amount_at)) else {
            continue;
        };
        let (Some(day), Some(mut amount)) = (day(day_cell, None), amount(amount_cell)) else {
            continue;
        };
        any_sign |= amount < 0.0;
        match sign_at.and_then(|at| row.get(at)).map(|s| s.trim().to_lowercase()).as_deref() {
            Some("af" | "debit" | "d" | "uitgave") => {
                amount = -amount.abs();
                any_sign = true;
            }
            Some("bij" | "credit" | "c") => {
                amount = amount.abs();
                any_sign = true;
            }
            _ => {}
        }
        lines.push(Line {
            day,
            amount,
            description: words_at.and_then(|at| row.get(at)).map(|w| w.trim().to_string()).unwrap_or_default(),
            what: "",
        });
    }
    // A card's export that marks no direction anywhere lists what was spent as plain amounts.
    if !any_sign {
        for line in &mut lines {
            line.amount = -line.amount;
        }
    }
    lines
}

/// A statement as text, as it comes out of a PDF: a line starts with a
/// date and ends with an amount. Signed amounts are trusted; otherwise
/// the word for the kind of line (or Af/Bij after it) gives the direction.
fn from_text(text: &str) -> Vec<Line> {
    let year = YEAR.captures(text).and_then(|y| y[1].parse().ok());
    let all: Vec<&str> = text.lines().map(str::trim).collect();
    let signed = all.iter().any(|line| LINE_DAY.is_match(line) && SIGNED.is_match(line));
    let mut lines = Vec::new();
    for line in all {
        let Some(first) = LINE_DAY.captures(line) else {
            continue;
        };
        let mut rest = &line[first.get(0).unwrap().end()..];
        // A second date, of booking, right after the first.
        if let Some(second) = LINE_DAY.find(rest) {
            rest = &rest[second.end()..];
        }
        let Some(last) = AMOUNT.find_iter(rest).last() else {
            continue;
        };
        let Some(mut amount) = amount(last.as_str()) else {
            continue;
        };
        let mut words: Vec<&str> = rest[..last.start()].trim_matches([' ', '-']).split_whitespace().collect();
        let tail = rest[last.end()..].trim().to_lowercase();
        let direction = words.last().and_then(|word| match word.to_lowercase().as_str() {
            "betaling" | "kosten" | "af" | "debit" => Some(-1.0),
            "ontvangst" | "bij" | "terugboeking" | "refund" | "credit" => Some(1.0),
            _ => None,
        });
        if direction.is_some() {
            words.pop();
        }
        if !signed {
            amount = if tail.starts_with("bij") || tail.starts_with("cr") || direction == Some(1.0) {
                amount.abs()
            } else {
                -amount.abs()
            };
        }
        let description = words.join(" ");
        let Some(day) = day(&first[1], year) else {
            continue;
        };
        if description.is_empty() || TOTALS.is_match(&description) {
            continue;
        }
        lines.push(Line {
            day,
            amount,
            description,
            what: "",
        });
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_and_days_are_read_as_written() {
        assert_eq!(amount("-1.631,00"), Some(-1631.0));
        assert_eq!(amount("€ 12,50"), Some(12.5));
        assert_eq!(amount("1,234.56"), Some(1234.56));
        assert_eq!(amount("12,50-"), Some(-12.5));
        assert_eq!(amount("twelve"), None);
        assert_eq!(day("12-10-2026", None).as_deref(), Some("2026-10-12"));
        assert_eq!(day("2026-10-12", None).as_deref(), Some("2026-10-12"));
        assert_eq!(day("20261012", None).as_deref(), Some("2026-10-12"));
        assert_eq!(day("12-10-26", None).as_deref(), Some("2026-10-12"));
        assert_eq!(day("3 okt", Some(2026)).as_deref(), Some("2026-10-03"));
        assert_eq!(day("3 okt", None), None);
        assert_eq!(day("soon", Some(2026)), None);
    }

    #[test]
    fn a_table_with_a_direction_column_is_a_statement() {
        let text = "\u{feff}Datum;Naam / Omschrijving;Af Bij;Bedrag (EUR)\n\
                    20261003;\"Example Hosting; Inc\";Af;12,50\n\
                    20261005;Refund Shop;Bij;5,00\n\
                    20261009;INCASSO ING CREDITCARD;Bij;100,00\n";
        let lines = statement("CSV", text.trim_start_matches('\u{feff}'));
        assert_eq!(lines.len(), 3);
        assert_eq!(
            (lines[0].day.as_str(), lines[0].amount, lines[0].description.as_str()),
            ("2026-10-03", -12.5, "Example Hosting; Inc")
        );
        assert_eq!(lines[1].amount, 5.0);
        assert_eq!(lines[2].what, "payoff");
    }

    #[test]
    fn a_table_without_any_direction_lists_what_was_spent() {
        let lines = statement("CSV", "date,description,amount\n2026-10-03,Shop,12.50\n2026-10-04,Cafe,3.00\n");
        assert_eq!(lines.iter().map(|l| l.amount).collect::<Vec<_>>(), vec![-12.5, -3.0]);
        // With a sign somewhere, the amounts are trusted as they are.
        let lines = statement("CSV", "date,description,amount\n2026-10-03,Shop,-12.50\n2026-10-04,Refund,3.00\n");
        assert_eq!(lines.iter().map(|l| l.amount).collect::<Vec<_>>(), vec![-12.5, 3.0]);
    }

    #[test]
    fn lines_of_a_printed_statement_are_found() {
        let text = "Statement October 2026\n\
                    Vorig saldo 0,00\n\
                    12-10-2026 13-10-2026 Example Hosting Betaling 1.631,00\n\
                    14-10-2026 Refund Shop Ontvangst 20,00\n\
                    15 okt Overboeking naar rekening Betaling 50,00\n\
                    20-10-2026 Totaal 1.661,00\n";
        let lines = statement("PDF", text);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(
            (lines[0].day.as_str(), lines[0].amount, lines[0].description.as_str()),
            ("2026-10-12", -1631.0, "Example Hosting")
        );
        assert_eq!(lines[1].amount, 20.0);
        assert_eq!((lines[2].day.as_str(), lines[2].what), ("2026-10-15", "transfer"));
        assert!(statement("text", "Dear madam,\nthank you for your letter of 12-10-2026.\n").is_empty());
    }

    #[test]
    fn a_file_is_described_by_what_it_holds() {
        let read = super::read(
            "card.csv",
            b"date,description,amount\n2026-10-03,Shop,12.50\n2026-10-04,Cafe,3.00\n2026-10-09,Bar,4.50\n",
            "",
        );
        assert_eq!(read.kind, "CSV");
        assert!(
            read.about.contains("3 lines with a date and an amount, 2026-10-03 to 2026-10-09, 20.00 out"),
            "{}",
            read.about
        );
        let read = super::read("photo.heic", &[0, 159, 146, 150], "");
        assert_eq!((read.kind.as_str(), read.text.as_str()), ("HEIC", ""));
        assert!(read.about.contains("cannot read"));
    }
}
