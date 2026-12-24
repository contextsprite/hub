//! Show without reading (docs/show-without-reading.md): in a
//! conversation the model writes a query and a caption, the box runs the
//! query and fills a card for the app. The model is told one of three
//! things: `shown`, `nothing matched`, or what is wrong with the query.
//! No row reaches it.

use serde_json::{Map, Value, json};
use sprite_proto::{CardRow, CardSection, ChatCard};

use crate::mcp::Step;
use crate::store::{SqlAnswer, Store};

/// How often `show` may be used for one question; a failed one counts.
pub const MOST_SHOWS: usize = 3;
/// The most rows on a shown card; the rest are counted under it.
pub const MOST_SHOWN: usize = 50;
/// A text column by one of these names says what kind of thing a row
/// is: its values may be listed to the model when they are few and short.
const KIND_COLUMNS: [&str; 5] = ["category", "status", "list", "kind", "state"];
const MOST_VALUES: usize = 30;
const MOST_VALUE: usize = 24;

pub const SHOWN: &str = "shown";
pub const NOTHING: &str = "nothing matched";
/// All that is said of a query that failed while it ran over the rows.
pub const FAILED: &str = "the query failed while it ran; why is not told, as that could quote a row. Check each function and what it is given.";

/// The two tools, as offered to the model in a conversation.
pub fn tools() -> [Value; 2] {
    [
        json!({
            "name": "shape",
            "description": "What `show` can ask: each type of thing kept here with what it is about and its columns, and for a column that says what kind of thing a row is \
                            (a category, a status, a list) the values it takes. No rows and no counts. Call it before the first `show`.",
            "input_schema": { "type": "object", "properties": {} },
        }),
        json!({
            "name": "show",
            "description": "Show the person the answer to a lookup without reading it yourself: you write the query, the box runs it and the app draws the result as a card under your message. \
                            You are told only `shown`, `nothing matched`, or what is wrong with the query; never the rows, so say nothing about what is on the card. \
                            The SQL is as for `query`: one SELECT each. At most 3 uses for one question, and one that fails counts.",
            "input_schema": { "type": "object", "required": ["title", "rows"], "properties": {
                "title": { "type": "string", "description": "What the card is, in a few words, such as Energy, November." },
                "rows": { "type": "string", "description": "One SELECT for the lines of the card, in the order to show them. The first date column stands in front, \
                                                            the first text column is the line's title, the last number its figure; the first 50 rows are shown." },
                "totals": { "type": "string", "description": "One SELECT that returns exactly one row, with a name for each column (AS paid), for the caption." },
                "caption": { "type": "string", "description": "The card's main line, with `{name}` where a column of `totals` goes, such as \"You paid {paid} in {n} payments.\" The box fills it in." } } },
        }),
    ]
}

/// The shape of what the caller may read, from what `schema` gives:
/// types, what they are about, columns and their kinds. No counts. With
/// it, the values of the few columns that may be listed.
pub fn shape(schema: &Value, ask: &dyn Fn(&str) -> Result<SqlAnswer, String>) -> Value {
    let mut types = Vec::new();
    for listed in schema["types"].as_array().into_iter().flatten() {
        let Some(name) = listed["type"].as_str().filter(|n| !n.contains('"')) else {
            continue;
        };
        let mut entry = json!({ "type": name, "columns": listed["columns"] });
        if let Some(about) = listed["about"].as_str().filter(|a| !a.is_empty()) {
            entry["about"] = json!(about);
        }
        let mut values = Map::new();
        for column in listed["columns"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            // A column reads `name` or `name (kind)`; only text may be listed.
            let (column, kind) = column.split_once(" (").unwrap_or((column, "text)"));
            if kind != "text)" || !KIND_COLUMNS.contains(&column) {
                continue;
            }
            let sql = format!(
                "SELECT DISTINCT \"{column}\" FROM \"{name}\" WHERE \"{column}\" IS NOT NULL AND \"{column}\" != '' ORDER BY 1 LIMIT {}",
                MOST_VALUES + 1
            );
            let Ok(found) = ask(&sql) else { continue };
            let list: Option<Vec<&str>> = found.rows.iter().map(|r| r.first().and_then(Value::as_str)).collect();
            if let Some(list) = list
                && !list.is_empty()
                && list.len() <= MOST_VALUES
                && list.iter().all(|v| v.chars().count() <= MOST_VALUE)
            {
                values.insert(column.to_string(), json!(list));
            }
        }
        if !values.is_empty() {
            entry["values"] = Value::Object(values);
        }
        types.push(entry);
    }
    json!({
        "types": types,
        "note": "Each type is a table for `show` and `query`. `values` lists every value such a column takes now; other columns are not listed, match them with LIKE on words the person used.",
    })
}

/// What a column of an answer holds, going by its values.
#[derive(Clone, Copy, PartialEq)]
enum Holds {
    Date,
    Number,
    Text,
    Nothing,
}

/// A day, or a day and a time, as SQLite and the sources write them, in
/// UTC: a time written with its own offset (`+02:00`, `-0500`) is moved
/// by it. A day without a time is kept at noon. With it, whether it is a
/// time to show: a day alone is not, and neither is midnight or noon
/// written without an offset or with `Z`, which is how sources write a
/// day. A time written with its own offset always is, whatever it comes
/// to in UTC.
fn moment(text: &str) -> Option<(chrono::NaiveDateTime, bool)> {
    use chrono::Timelike;
    let text = text.trim().trim_end_matches('Z');
    if text.len() < 10 || !text.is_char_boundary(10) {
        return None;
    }
    let day = chrono::NaiveDate::parse_from_str(&text[..10], "%Y-%m-%d").ok()?;
    let rest = text[10..].trim_start_matches(['T', ' ']);
    if rest.is_empty() {
        return Some((day.and_hms_opt(12, 0, 0)?, false));
    }
    let (rest, ahead, placed) = match rest.find(['+', '-']) {
        Some(at) => {
            let (sign, by) = (if rest[at..].starts_with('-') { -1 } else { 1 }, &rest[at + 1..]);
            let (hours, minutes) = match (by.len(), by.split_once(':')) {
                (_, Some((hours, minutes))) => (hours, minutes),
                (4, None) if by.is_ascii() => by.split_at(2),
                _ => (by, "0"),
            };
            let (hours, minutes) = (hours.parse::<u8>().ok()?, minutes.parse::<u8>().ok()?);
            if hours > 14 || minutes > 59 {
                return None;
            }
            (&rest[..at], sign * (i64::from(hours) * 60 + i64::from(minutes)), true)
        }
        None => (rest, 0, false),
    };
    let rest = rest.split('.').next().unwrap_or("");
    let time = chrono::NaiveTime::parse_from_str(rest, "%H:%M:%S")
        .or_else(|_| chrono::NaiveTime::parse_from_str(rest, "%H:%M"))
        .ok()?;
    let timed = placed || !(time.minute() == 0 && time.second() == 0 && (time.hour() == 0 || time.hour() == 12));
    Some((day.and_time(time) - chrono::Duration::minutes(ahead), timed))
}

fn holds(answer: &SqlAnswer, column: usize) -> Holds {
    let mut found = Holds::Nothing;
    for cell in answer.rows.iter().filter_map(|r| r.get(column)).filter(|c| !c.is_null()) {
        let this = match cell {
            Value::Number(_) => Holds::Number,
            Value::String(s) if moment(s).is_some() => Holds::Date,
            _ => Holds::Text,
        };
        if found != Holds::Nothing && found != this {
            return Holds::Text;
        }
        found = this;
    }
    found
}

/// A value as the person reads it. The box keeps no locale: a number is
/// written whole or with two decimals, a day as `4 Nov`, with its year
/// when that is not this one and its time when it has one. A day without
/// a time is kept at noon, so noon and midnight are left out unless they
/// were written with an offset of their own.
fn written(value: &Value, offset_min: i64, year: i32) -> String {
    use chrono::Datelike;
    match value {
        Value::Null => "\u{2014}".into(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{f:.0}"),
            Some(f) => format!("{f:.2}"),
            None => n.to_string(),
        },
        Value::String(s) => match moment(s) {
            Some((at, timed)) => {
                let at = if timed { at + chrono::Duration::minutes(offset_min) } else { at };
                let mut out = at.format("%-d %b").to_string();
                if at.year() != year {
                    out.push_str(&format!(" {}", at.year()));
                }
                if timed {
                    out.push_str(&at.format(" %H:%M").to_string());
                }
                out
            }
            None => s.trim().to_string(),
        },
        other => other.to_string(),
    }
}

/// The caption with each `{name}` filled from the one row of totals; a
/// name the totals do not have is shown as a dash.
fn caption(caption: &str, totals: Option<&SqlAnswer>, offset_min: i64, year: i32) -> String {
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\{([^{}]*)\}").unwrap());
    NAME.replace_all(caption.trim(), |found: &regex::Captures<'_>| {
        totals
            .and_then(|t| {
                let at = t.columns.iter().position(|c| c == found[1].trim())?;
                Some(written(t.rows.first()?.get(at)?, offset_min, year))
            })
            .unwrap_or_else(|| "\u{2014}".into())
    })
    .to_string()
}

/// Run a `show` for the model: `Ok(Some(card))` when there is something
/// to show, `Ok(None)` when nothing matched, `Err` with what is wrong
/// with the call. `ask` answers one SELECT with the session's rights.
pub fn show(args: &Map<String, Value>, ask: &dyn Fn(&str) -> Result<SqlAnswer, String>, offset_min: i64, year: i32) -> Result<Option<ChatCard>, String> {
    let word = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (title, rows_sql, totals_sql) = (word("title"), word("rows"), word("totals"));
    if title.is_empty() || rows_sql.is_empty() {
        return Err("`show` needs a `title` and a SELECT in `rows`".into());
    }
    let table = ask(&rows_sql).map_err(|e| format!("`rows`: {e}"))?;
    let totals = if totals_sql.is_empty() {
        None
    } else {
        let totals = ask(&totals_sql).map_err(|e| format!("`totals`: {e}"))?;
        if totals.rows.len() != 1 {
            return Err("`totals` must return exactly one row: aggregate without GROUP BY".into());
        }
        Some(totals)
    };
    if table.rows.is_empty() {
        return Ok(None);
    }
    let kinds: Vec<Holds> = (0..table.columns.len()).map(|i| holds(&table, i)).collect();
    let first = |what: Holds| kinds.iter().position(|k| *k == what);
    let lead = first(Holds::Date);
    let figure = kinds.iter().rposition(|k| *k == Holds::Number);
    // Every line needs a title: without a text column the day is it, or the first column.
    let name = first(Holds::Text).or(lead).unwrap_or(0);
    let lead = lead.filter(|l| *l != name);
    let figure = figure.filter(|f| *f != name);
    let lines = table
        .rows
        .iter()
        .take(MOST_SHOWN)
        .map(|row| {
            let cell = |at: Option<usize>| {
                at.and_then(|i| row.get(i))
                    .filter(|c| !c.is_null())
                    .map(|c| written(c, offset_min, year))
                    .unwrap_or_default()
            };
            let detail: Vec<String> = (0..table.columns.len())
                .filter(|i| Some(*i) != lead && Some(*i) != figure && *i != name)
                .filter_map(|i| {
                    let value = row.get(i).filter(|c| !c.is_null())?;
                    let text = written(value, offset_min, year);
                    // A number in the small line is nothing without its name.
                    Some(if kinds[i] == Holds::Number {
                        format!("{} {text}", table.columns[i])
                    } else {
                        text
                    })
                })
                .filter(|t| !t.is_empty())
                .collect();
            let title = cell(Some(name));
            CardRow {
                lead: cell(lead),
                title: if title.is_empty() { "\u{2014}".into() } else { title },
                detail: detail.join(" \u{b7} "),
                figure: cell(figure),
            }
        })
        .collect::<Vec<_>>();
    let left = table.rows.len().saturating_sub(MOST_SHOWN);
    let text = match (left, table.more) {
        (0, _) => String::new(),
        (left, false) => format!("The first {MOST_SHOWN}; {left} more are not shown."),
        (left, true) => format!("The first {MOST_SHOWN}; more than {left} more are not shown."),
    };
    // What the model wrote, for it to recall instead of the card's lines.
    let asked = json!({ "title": title, "rows": rows_sql, "totals": totals_sql, "caption": word("caption") }).to_string();
    Ok(Some(ChatCard {
        title,
        headline: caption(&word("caption"), totals.as_ref(), offset_min, year),
        text,
        sections: vec![CardSection {
            rows: lines,
            ..Default::default()
        }],
        asked,
    }))
}

/// Count one answered question for the trial: how its `show` ended, if
/// it used one, and whether it went on to read rows with `query`,
/// `search` or `get`. Only these words and a number are kept.
pub fn count(store: &Store, steps: &[Step]) {
    let reads = |s: &&Step| ["query", "search", "get"].contains(&s.tool.as_str());
    let first = steps.iter().position(|s| s.tool == "show");
    // A use over the limit was not run: it is no outcome.
    let last = steps.iter().filter(|s| s.tool == "show").take(MOST_SHOWS).last();
    let show = match last {
        None => "none",
        Some(s) if s.gave == SHOWN => "shown",
        Some(s) if s.gave == NOTHING => "nothing",
        Some(_) => "error",
    };
    let read = steps.iter().skip(first.map_or(0, |f| f + 1)).any(|s| reads(&s));
    if show == "none" && !read {
        return;
    }
    let day = chrono::DateTime::from_timestamp(crate::now() as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string();
    let _ = store.db().execute(
        "INSERT INTO show_trial (day, show, read, questions) VALUES (?1, ?2, ?3, 1)
         ON CONFLICT (day, show, read) DO UPDATE SET questions = questions + 1",
        rusqlite::params![day, show, read],
    );
}

/// The trial's counts from a day on: for each day, how `show` ended
/// (`shown`, `nothing`, `error`, or `none` when it was not used),
/// whether rows were read after it, and how many questions went so.
pub fn counts(store: &Store, from_day: &str) -> anyhow::Result<Value> {
    let db = store.db();
    let mut stmt = db.prepare("SELECT day, show, read, questions FROM show_trial WHERE day >= ?1 ORDER BY day, show, read")?;
    let rows = stmt.query_map([from_day], |r| {
        Ok(json!({ "day": r.get::<_, String>(0)?, "show": r.get::<_, String>(1)?, "read": r.get::<_, bool>(2)?, "questions": r.get::<_, i64>(3)? }))
    })?;
    Ok(Value::Array(rows.collect::<rusqlite::Result<_>>()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(columns: &[&str], rows: Value) -> SqlAnswer {
        SqlAnswer {
            sources: vec![],
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: serde_json::from_value(rows).unwrap(),
            more: false,
        }
    }

    #[test]
    fn a_card_is_laid_out_from_the_columns() {
        let ask = |sql: &str| -> Result<SqlAnswer, String> {
            Ok(if sql.contains("sum") {
                answer(&["paid", "n"], json!([[175.75, 2]]))
            } else {
                answer(
                    &["at", "title", "category", "fee", "amount"],
                    json!([
                        ["2026-11-04 12:00:00", "Fixture Energy", "energy", 1.5, -84.5],
                        ["2025-11-27 08:05:00", "Fixture Energy", null, null, -91.25]
                    ]),
                )
            })
        };
        let args = json!({ "title": "Energy", "rows": "SELECT 1", "totals": "SELECT sum(1)", "caption": "You paid {paid} in {n} payments, {unknown}." });
        let card = show(args.as_object().unwrap(), &ask, 60, 2026).unwrap().unwrap();
        assert_eq!(card.headline, "You paid 175.75 in 2 payments, \u{2014}.");
        let rows = &card.sections[0].rows;
        assert_eq!(
            rows[0],
            CardRow {
                lead: "4 Nov".into(),
                title: "Fixture Energy".into(),
                detail: "energy \u{b7} fee 1.50".into(),
                figure: "-84.50".into()
            }
        );
        assert_eq!((rows[1].lead.as_str(), rows[1].detail.as_str()), ("27 Nov 2025 09:05", ""));
        assert!(card.text.is_empty() && card.asked.contains("SELECT sum(1)"));
    }

    #[test]
    fn a_time_with_its_own_offset_is_moved_by_it() {
        // The person is at UTC+1.
        let shown = |text: &str| written(&json!(text), 60, 2026);
        assert_eq!(shown("2026-11-04T09:30:00+02:00"), "4 Nov 08:30");
        assert_eq!(shown("2026-11-04 09:30+0200"), "4 Nov 08:30");
        assert_eq!(shown("2026-11-04T09:30:00.250-05:00"), "4 Nov 15:30");
        assert_eq!(shown("2026-11-04T23:30:00-05"), "5 Nov 05:30");
        assert_eq!(shown("2026-11-04T09:30:00Z"), "4 Nov 10:30");
        assert_eq!(shown("2026-11-04"), "4 Nov");
        // A time that comes to midnight or noon in UTC is still a time.
        assert_eq!(shown("2026-11-04T01:00:00+01:00"), "4 Nov 01:00");
        assert_eq!(shown("2026-11-04T14:00:00+02:00"), "4 Nov 13:00");
        assert_eq!(shown("2026-11-04T00:00:00+00:00"), "4 Nov 01:00");
        // The person is at UTC-5: the day rolls back.
        let west = |text: &str| written(&json!(text), -300, 2026);
        assert_eq!(west("2026-11-04T01:00:00+01:00"), "3 Nov 19:00");
        assert_eq!(west("2026-01-01T03:00:00+03:00"), "31 Dec 2025 19:00");
        // A day written as midnight or noon stays that day wherever the person is.
        assert_eq!(west("2026-11-04T00:00:00Z"), "4 Nov");
        assert_eq!(west("2026-11-04 00:00:00"), "4 Nov");
        assert_eq!(west("2026-11-04T12:00:00.000Z"), "4 Nov");
        // Not a time: left as it is written.
        assert_eq!(shown("2026-11-04T09:30+99:00"), "2026-11-04T09:30+99:00");
        assert_eq!(shown("2026-11-04 to 2026-11-09"), "2026-11-04 to 2026-11-09");
    }

    #[test]
    fn long_answers_are_cut_and_totals_are_one_row() {
        let many = |sql: &str| -> Result<SqlAnswer, String> {
            Ok(if sql == "two" {
                answer(&["n"], json!([[1], [2]]))
            } else {
                answer(&["n"], Value::Array((0..73).map(|n| json!([n])).collect()))
            })
        };
        let args = json!({ "title": "Many", "rows": "many" });
        let card = show(args.as_object().unwrap(), &many, 0, 2026).unwrap().unwrap();
        assert_eq!((card.sections[0].rows.len(), card.text.as_str()), (50, "The first 50; 23 more are not shown."));
        assert_eq!((card.sections[0].rows[7].title.as_str(), card.headline.as_str()), ("7", ""));
        let args = json!({ "title": "Many", "rows": "many", "totals": "two" });
        assert!(show(args.as_object().unwrap(), &many, 0, 2026).unwrap_err().contains("exactly one row"));
    }
}
