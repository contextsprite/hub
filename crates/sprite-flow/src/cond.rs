//! One condition language for workflows. An item from any source is a set
//! of named fields; a condition compares fields with operators, combined
//! with `all`, `any` and `not`:
//!
//! ```json
//! {"all": [{"field": "from", "op": "contains", "value": "energy"},
//!          {"field": "amount", "op": "between", "value": ["{amount} - 2", "{amount} + 2"]}]}
//! ```
//!
//! Values may hold `{variable}` from the run, and `{amount} + 2` style
//! arithmetic works for numbers. Text is compared without regard to case.
//! Times may be ISO, `HH:MM`, `now`, or relative to now such as `-2d`.

use chrono::Datelike;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::time::{Moment, WEEKDAYS, add, iso, parse_moment, span_words};

pub const OPS: [&str; 18] = [
    "eq",
    "ne",
    "contains",
    "not_contains",
    "starts",
    "ends",
    "matches",
    "gt",
    "gte",
    "lt",
    "lte",
    "between",
    "in",
    "not_in",
    "exists",
    "before",
    "after",
    "within",
];

/// The fields the clock gives a condition.
pub const TIME_FIELDS: [&str; 8] = ["now", "weekday", "time", "hour", "date", "day", "month", "year"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Cond {
    All {
        all: Vec<Cond>,
    },
    Any {
        any: Vec<Cond>,
    },
    Not {
        not: Box<Cond>,
    },
    Test(Test),
    /// Several conditions that must all hold.
    List(Vec<Cond>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Test {
    pub field: String,
    #[serde(default = "eq")]
    pub op: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub value: Value,
}

fn eq() -> String {
    "eq".into()
}

/// Named values: an item's fields, a run's variables, the clock.
pub type Fields = Map<String, Value>;

/// What the clock says, as fields.
pub fn time_fields(now: &Moment) -> Fields {
    let mut f = Fields::new();
    f.insert("now".into(), iso(now).into());
    f.insert("weekday".into(), WEEKDAYS[now.weekday().num_days_from_monday() as usize].into());
    f.insert("time".into(), now.format("%H:%M").to_string().into());
    f.insert("hour".into(), now.format("%H").to_string().parse::<u32>().unwrap_or(0).into());
    f.insert("date".into(), now.format("%Y-%m-%d").to_string().into());
    f.insert("day".into(), now.day().into());
    f.insert("month".into(), now.month().into());
    f.insert("year".into(), now.year().into());
    f
}

pub fn show(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Put a run's variables where a text says `{name}`; a name may have dots.
pub fn fill(text: &str, vars: &Fields, missing: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else { break };
        let name = &rest[open + 1..open + close];
        if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') {
            match vars.get(name).map(show).filter(|s| !s.is_empty()) {
                Some(value) => out.push_str(&value),
                None => out.push_str(missing),
            }
        } else {
            out.push_str(&rest[open..=open + close]);
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// The first section of a template: where it opens, its sign (`#` or
/// `^`), its name, its body, and where the text after it begins.
struct Section<'a> {
    open: usize,
    sign: char,
    name: &'a str,
    body: &'a str,
    after: usize,
}

fn section(text: &str) -> Result<Option<Section<'_>>, String> {
    let mut from = 0;
    while let Some(open) = text[from..].find('{').map(|i| i + from) {
        let Some(close) = text[open..].find('}').map(|i| i + open) else { break };
        let tag = &text[open + 1..close];
        let sign = tag.chars().next().unwrap_or(' ');
        if sign == '/' {
            return Err(format!("{{{tag}}} closes a part that was never opened"));
        }
        if sign == '#' || sign == '^' {
            let name = &tag[1..];
            let end = format!("{{/{name}}}");
            let Some(stop) = text[close + 1..].find(&end).map(|i| i + close + 1) else {
                return Err(format!("{{{tag}}} is never closed with {end}"));
            };
            return Ok(Some(Section {
                open,
                sign,
                name,
                body: &text[close + 1..stop],
                after: stop + end.len(),
            }));
        }
        from = close + 1;
    }
    Ok(None)
}

/// Whether a template's repeated parts open and close as they should.
pub fn render_check(template: &str) -> Result<(), String> {
    let mut rest = template;
    while let Some(part) = section(rest)? {
        render_check(part.body)?;
        rest = &rest[part.after..];
    }
    Ok(())
}

/// Fill a template in. `{name}` is a variable. `{#list}…{/list}` is
/// written once for each of `list.0`, `list.1`, …, and inside it `{field}`
/// is that one's field; `{^list}…{/list}` is written when there are none.
pub fn render(template: &str, vars: &Fields) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Ok(Some(Section { open, sign, name, body, after })) = section(rest) {
        out.push_str(&fill(&rest[..open], vars, ""));
        let each = |i: usize| format!("{name}.{i}.");
        let count = (0..).take_while(|i| vars.keys().any(|k| k.starts_with(&each(*i)))).count();
        if sign == '^' {
            if count == 0 {
                out.push_str(&render(body, vars));
            }
        } else {
            for i in 0..count {
                let mut inner = vars.clone();
                let prefix = each(i);
                for (k, v) in vars.iter().filter(|(k, _)| k.starts_with(&prefix)) {
                    inner.insert(k[prefix.len()..].to_string(), v.clone());
                }
                out.push_str(&render(body, &inner));
            }
        }
        rest = &rest[after..];
    }
    out.push_str(&fill(rest, vars, ""));
    out
}

/// A value with its variables filled in; `{amount} + 2` becomes a number.
fn fill_value(v: &Value, vars: &Fields) -> Value {
    match v {
        Value::Array(list) => Value::Array(list.iter().map(|x| fill_value(x, vars)).collect()),
        Value::String(s) if s.contains('{') => {
            let filled = fill(s, vars, "");
            match sum(&filled) {
                Some(n) => serde_json::Number::from_f64(n).map(Value::Number).unwrap_or(Value::String(filled)),
                None => Value::String(filled),
            }
        }
        other => other.clone(),
    }
}

/// `12.5 + 2 - 1`: numbers added and taken away, nothing else.
fn sum(text: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut sign = 1.0;
    let mut seen = false;
    for part in text.split_inclusive(['+', '-']) {
        let (number, next) = match part.chars().last() {
            Some(c @ ('+' | '-')) => (&part[..part.len() - 1], Some(c)),
            _ => (part, None),
        };
        let number = number.trim();
        if number.is_empty() && !seen && next == Some('-') {
            sign = -1.0;
            continue;
        }
        total += sign * number.parse::<f64>().ok()?;
        seen = true;
        sign = if next == Some('-') { -1.0 } else { 1.0 };
    }
    seen.then_some(total)
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().replace(',', ".").parse().ok(),
        _ => None,
    }
}

fn clock(v: &Value) -> Option<String> {
    let s = show(v);
    let (h, m) = s.trim().split_once(':')?;
    (h.len() <= 2 && m.len() == 2 && h.chars().chain(m.chars()).all(|c| c.is_ascii_digit())).then(|| format!("{h:0>2}:{m}"))
}

/// A moment: ISO, `now`, relative to now (`-2d`, `+3h`), or a moment and
/// a shift (`{leave} - 10m`).
fn when(v: &Value, now: &Moment) -> Option<Moment> {
    let s = show(v);
    let s = s.trim();
    if s == "now" {
        return Some(*now);
    }
    if let Some(rest) = s.strip_prefix(['+', '-']) {
        let sign = if s.starts_with('-') { -1 } else { 1 };
        if let Ok(t) = add(*now, rest.trim(), sign) {
            return Some(t);
        }
    }
    if let Some(at) = s.rfind([' ']).filter(|_| s.contains(" + ") || s.contains(" - ")) {
        let (head, shift) = (s[..at].trim_end(), s[at..].trim());
        if let Some(base) = head.strip_suffix(['+', '-']) {
            let sign = if head.ends_with('-') { -1 } else { 1 };
            if let (Some(base), Ok(_)) = (parse_moment(base.trim(), now), crate::time::span(shift)) {
                return add(base, shift, sign).ok();
            }
        }
    }
    parse_moment(s, now)
}

enum Pair {
    Clock(String, String),
    Moment(Moment, Moment),
}

fn times(a: &Value, b: &Value, now: &Moment) -> Option<Pair> {
    if let (Some(a), Some(b)) = (clock(a), clock(b)) {
        return Some(Pair::Clock(a, b));
    }
    Some(Pair::Moment(when(a, now)?, when(b, now)?))
}

fn test(c: &Test, fields: &Fields, vars: &Fields, now: &Moment) -> bool {
    let mut have = fields.get(&c.field).cloned().unwrap_or(Value::Null);
    let mut want = fill_value(&c.value, vars);
    if c.field == "weekday" {
        // "mon" and "monday" both work.
        let short = |v: &Value| Value::String(show(v).to_lowercase().chars().take(3).collect());
        have = short(&have);
        want = match &want {
            Value::Array(list) => Value::Array(list.iter().map(short).collect()),
            other => short(other),
        };
    }
    let empty = have.is_null() || have == Value::String(String::new());
    if c.op == "exists" {
        return !empty == (want != Value::Bool(false));
    }
    if have.is_null() {
        return false;
    }
    let (hs, ws) = (show(&have).to_lowercase(), show(&want).to_lowercase());
    let listed = || want.as_array().map(|l| l.iter().any(|x| show(x).to_lowercase() == hs)).unwrap_or(false);
    match c.op.as_str() {
        "gt" | "gte" | "lt" | "lte" => {
            let ord = match (num(&have), num(&want)) {
                (Some(a), Some(b)) => a.partial_cmp(&b),
                _ => match times(&have, &want, now) {
                    Some(Pair::Clock(a, b)) => Some(a.cmp(&b)),
                    Some(Pair::Moment(a, b)) => Some(a.cmp(&b)),
                    None => None,
                },
            };
            let Some(ord) = ord else { return false };
            match c.op.as_str() {
                "gt" => ord.is_gt(),
                "gte" => ord.is_ge(),
                "lt" => ord.is_lt(),
                _ => ord.is_le(),
            }
        }
        "between" => {
            let Some([lo, hi]) = want.as_array().map(Vec::as_slice) else { return false };
            if let (Some(a), Some(x), Some(y)) = (num(&have), num(lo), num(hi)) {
                return x <= a && a <= y;
            }
            match (times(&have, lo, now), times(&have, hi, now)) {
                // 22:00 to 06:00 crosses midnight.
                (Some(Pair::Clock(a, lo)), Some(Pair::Clock(_, hi))) if lo > hi => a >= lo || a <= hi,
                (Some(Pair::Clock(a, lo)), Some(Pair::Clock(_, hi))) => lo <= a && a <= hi,
                (Some(Pair::Moment(a, lo)), Some(Pair::Moment(_, hi))) => lo <= a && a <= hi,
                _ => false,
            }
        }
        "before" | "after" => match times(&have, &want, now) {
            Some(Pair::Clock(a, b)) => (c.op == "before") == (a < b) && a != b,
            Some(Pair::Moment(a, b)) => (c.op == "before") == (a < b) && a != b,
            None => false,
        },
        "within" => {
            let back = add(*now, ws.trim_start_matches(['-', '+']), -1).ok();
            matches!((when(&have, now), back), (Some(t), Some(from)) if from <= t && t <= *now)
        }
        "in" => listed(),
        "not_in" => !listed(),
        "eq" | "ne" => {
            let same = match (num(&have), num(&want)) {
                (Some(a), Some(b)) => a == b,
                _ => hs == ws,
            };
            same == (c.op == "eq")
        }
        "contains" => hs.contains(&ws),
        "not_contains" => !hs.contains(&ws),
        "starts" => hs.starts_with(&ws),
        "ends" => hs.ends_with(&ws),
        "matches" => regex::RegexBuilder::new(&show(&want))
            .case_insensitive(true)
            .build()
            .is_ok_and(|re| re.is_match(&show(&have))),
        _ => false,
    }
}

impl Cond {
    /// Whether the condition holds for these fields. `vars` fill `{name}`
    /// in the values compared against.
    pub fn holds(&self, fields: &Fields, vars: &Fields, now: &Moment) -> bool {
        match self {
            Cond::All { all } | Cond::List(all) => all.iter().all(|c| c.holds(fields, vars, now)),
            Cond::Any { any } => any.iter().any(|c| c.holds(fields, vars, now)),
            Cond::Not { not } => !not.holds(fields, vars, now),
            Cond::Test(t) => test(t, fields, vars, now),
        }
    }

    /// What is wrong with the condition, if anything. `allowed` names the
    /// fields that exist where it is used, when that is known.
    pub fn problems(&self, allowed: Option<&[&str]>, where_: &str, out: &mut Vec<String>) {
        match self {
            Cond::All { all: list } | Cond::Any { any: list } | Cond::List(list) => list.iter().for_each(|c| c.problems(allowed, where_, out)),
            Cond::Not { not } => not.problems(allowed, where_, out),
            Cond::Test(t) => {
                if !OPS.contains(&t.op.as_str()) {
                    out.push(format!("{where_}: op \"{}\" isn't one of {}", t.op, OPS.join(", ")));
                }
                if let Some(allowed) = allowed
                    && !allowed.contains(&t.field.as_str())
                {
                    out.push(format!("{where_}: field \"{}\" isn't available here ({})", t.field, allowed.join(", ")));
                }
                if t.op == "between" && t.value.as_array().is_none_or(|l| l.len() != 2) {
                    out.push(format!("{where_}: between needs [low, high]"));
                }
                if matches!(t.op.as_str(), "in" | "not_in") && !t.value.is_array() {
                    out.push(format!("{where_}: {} needs a list", t.op));
                }
                if t.op == "matches"
                    // A variable in it is filled in later: any word stands for it here.
                    && let Err(e) = regex::Regex::new(&fill(&show(&t.value), &Fields::new(), "x"))
                {
                    out.push(format!("{where_}: bad pattern: {e}"));
                }
            }
        }
    }

    /// Every field the condition looks at.
    pub fn fields(&self, out: &mut Vec<String>) {
        match self {
            Cond::All { all: list } | Cond::Any { any: list } | Cond::List(list) => list.iter().for_each(|c| c.fields(out)),
            Cond::Not { not } => not.fields(out),
            Cond::Test(t) => out.push(t.field.clone()),
        }
    }

    /// Whether the condition looks at the clock, so it can become true
    /// just by time passing.
    pub fn watches_clock(&self) -> bool {
        let mut fields = Vec::new();
        self.fields(&mut fields);
        fields.iter().any(|f| TIME_FIELDS.contains(&f.as_str()))
    }

    /// The condition in words: "steps < 6000", "weekday is mon, tue and time 18:00–18:05".
    pub fn words(&self) -> String {
        match self {
            Cond::All { all } | Cond::List(all) => all.iter().map(Cond::words).collect::<Vec<_>>().join(" and "),
            Cond::Any { any } => format!("({})", any.iter().map(Cond::words).collect::<Vec<_>>().join(" or ")),
            Cond::Not { not } => format!("not {}", not.words()),
            Cond::Test(t) => {
                let name = if t.field == "now" { "time".to_string() } else { var_words(&t.field) };
                let value = value_words(&t.value);
                let sym = match t.op.as_str() {
                    "eq" => "=",
                    "ne" => "≠",
                    "gt" => ">",
                    "gte" => "≥",
                    "lt" => "<",
                    "lte" => "≤",
                    _ => "",
                };
                let list = || t.value.as_array().map(|l| l.iter().map(value_words).collect::<Vec<_>>()).unwrap_or_default();
                match t.op.as_str() {
                    "eq" if !t.value.is_number() => format!("{name} is {value}"),
                    "ne" if !t.value.is_number() => format!("{name} is not {value}"),
                    _ if !sym.is_empty() => format!("{name} {sym} {value}"),
                    "between" if list().len() == 2 => format!("{name} {}–{}", list()[0], list()[1]),
                    "in" => format!("{name} is {}", list().join(", ")),
                    "not_in" => format!("{name} is not {}", list().join(", ")),
                    "contains" | "not_contains" | "starts" | "ends" => format!("{name} {} “{value}”", t.op.replace('_', " ")),
                    "matches" => format!("{name} matches /{value}/"),
                    "within" => format!("{name} in the last {}", span_words(&value)),
                    "exists" => format!("{name} is {}", if t.value == Value::Bool(false) { "empty" } else { "set" }),
                    op => format!("{name} {op} {value}"),
                }
            }
        }
    }
}

/// `trip.leave` is "trip leave": a name as a person reads it.
pub fn var_words(name: &str) -> String {
    name.replace(['.', '_'], " ")
}

/// `{trip.leave} - 10m` is "‹trip leave› − 10 min".
fn value_words(v: &Value) -> String {
    text_words(&show(v)).replace(" - ", " − ")
}

/// A text with `{name}` shown as ‹what it is›, so nobody reads a raw template.
pub fn text_words(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        match rest[open..].find('}') {
            Some(close) => {
                out.push_str(&format!("‹{}›", var_words(&rest[open + 1..open + close])));
                rest = &rest[open + close + 1..];
            }
            None => break,
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn holds(cond: Value, fields: Value, vars: Value) -> bool {
        let cond: Cond = serde_json::from_value(cond).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-09T18:02:00+01:00").unwrap();
        let mut all = time_fields(&now);
        all.extend(fields.as_object().unwrap().clone());
        cond.holds(&all, vars.as_object().unwrap(), &now)
    }

    #[test]
    fn every_operator() {
        let mail = json!({ "from": "Energy Billing <bills@example.org>", "subject": "Your invoice 2231", "amount": "82,40", "due": "2026-12-20", "seen_at": "2026-12-09T09:00:00+01:00" });
        let t = |field: &str, op: &str, value: Value| {
            holds(
                json!({ "field": field, "op": op, "value": value }),
                mail.clone(),
                json!({ "amount": 82.4, "due": "2026-12-20T09:00:00+01:00" }),
            )
        };
        assert!(t("from", "contains", json!("energy")));
        assert!(t("from", "not_contains", json!("water")));
        assert!(t("subject", "starts", json!("your")) && t("subject", "ends", json!("2231")));
        assert!(t("subject", "matches", json!(r"invoice \d+")) && !t("subject", "matches", json!("(")));
        assert!(t("amount", "eq", json!(82.4)) && t("amount", "ne", json!(80)));
        assert!(t("amount", "gt", json!(80)) && t("amount", "lte", json!("82.4")) && !t("amount", "lt", json!(80)));
        assert!(t("amount", "between", json!(["{amount} - 2", "{amount} + 2"])));
        assert!(!t("amount", "between", json!([90, 100])));
        assert!(t("subject", "in", json!(["your invoice 2231", "other"])) && t("subject", "not_in", json!(["other"])));
        assert!(t("from", "exists", Value::Null) && t("cc", "exists", json!(false)) && !t("cc", "exists", json!(true)));
        assert!(!t("cc", "eq", json!("")), "a field that is not there passes nothing but exists: false");
        assert!(t("due", "after", json!("now")) && t("due", "before", json!("+14d")) && !t("due", "before", json!("+3d")));
        assert!(t("now", "gte", json!("{due} - 11d")) && !t("now", "gte", json!("{due} - 10d")));
        assert!(t("seen_at", "within", json!("1d")) && !t("seen_at", "within", json!("2h")));
    }

    #[test]
    fn the_clock_and_combining() {
        let none = json!({});
        let workday_evening = json!({ "all": [
            { "field": "weekday", "op": "in", "value": ["mon", "tue", "wednesday", "thu", "fri"] },
            { "field": "time", "op": "between", "value": ["18:00", "18:05"] },
        ] });
        assert!(holds(workday_evening.clone(), none.clone(), none.clone()));
        assert_eq!(
            serde_json::from_value::<Cond>(workday_evening).unwrap().words(),
            "weekday is mon, tue, wednesday, thu, fri and time 18:00–18:05"
        );
        assert!(
            holds(
                json!({ "field": "time", "op": "between", "value": ["17:00", "02:00"] }),
                none.clone(),
                none.clone()
            ),
            "across midnight"
        );
        assert!(!holds(
            json!({ "field": "time", "op": "between", "value": ["22:00", "06:00"] }),
            none.clone(),
            none.clone()
        ));
        assert!(holds(
            json!({ "any": [{ "field": "hour", "op": "lt", "value": 6 }, { "not": { "field": "weekday", "value": "sunday" } }] }),
            none.clone(),
            none.clone()
        ));
        assert!(holds(
            json!([{ "field": "year", "value": 2026 }, { "field": "month", "op": "gte", "value": 12 }]),
            none.clone(),
            none
        ));
    }

    #[test]
    fn problems_and_words() {
        let cond: Cond = serde_json::from_value(json!({ "all": [
            { "field": "sender", "op": "like", "value": "x" },
            { "field": "amount", "op": "between", "value": 3 },
        ] }))
        .unwrap();
        let mut out = Vec::new();
        cond.problems(Some(&["from", "amount"]), "event PAID where", &mut out);
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out[1].contains("field \"sender\" isn't available here (from, amount)"));
        let words = |c: Value| serde_json::from_value::<Cond>(c).unwrap().words();
        assert_eq!(
            words(json!({ "field": "now", "op": "gte", "value": "{trip.leave} - 10m" })),
            "time ≥ ‹trip leave› − 10m"
        );
        assert_eq!(words(json!({ "field": "rain_chance", "op": "gt", "value": 60 })), "rain chance > 60");
        assert_eq!(words(json!({ "field": "arrived", "value": "Gym" })), "arrived is Gym");
        assert_eq!(
            fill(
                "Pay {amount} by {due} ({nothing}) {not a name}",
                json!({ "amount": 82.4, "due": "Friday" }).as_object().unwrap(),
                "?"
            ),
            "Pay 82.4 by Friday (?) {not a name}"
        );
    }
}
