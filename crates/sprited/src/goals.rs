//! Goals: something the person wants to hold to, counted by the box.
//!
//! A goal is one of the person's own things, of type `goal`: its `title`
//! and, in its fields, `per` (day, week or month), a number as `at_least`
//! or `at_most`, and `counts`: a question in SQL that gives one number
//! for a period, with `{from}` and `{to}` where the period's first day
//! and the day after its last go (as YYYY-MM-DD).
//!
//! Every ten minutes the box asks each open goal's question for the
//! running period and keeps the answer in the goal: `value`, `period`
//! and `state`, which is `met`, `on_track`, `behind` (less than the part
//! of the period that has passed calls for) or `over`. A change of state
//! is a change to the goal like any other, so a workflow can start on
//! it: `{item: goal, where: state is behind}`.

use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate};
use serde_json::Value;
use sprite_proto::{Goal, GoalCounted, GoalDetail, GoalPeriod};

use crate::hub::Hub;
use crate::store::Store;

const AT: &str = "goals_at";
const EVERY_SECS: u64 = 600;

/// The period a day falls in: its first day and the day after its last.
pub fn period(day: NaiveDate, per: &str) -> Option<(NaiveDate, NaiveDate)> {
    match per {
        "day" => Some((day, day + Duration::days(1))),
        "week" => {
            let start = day - Duration::days(day.weekday().num_days_from_monday() as i64);
            Some((start, start + Duration::days(7)))
        }
        "month" => {
            let start = day.with_day(1)?;
            let next = if start.month() == 12 {
                NaiveDate::from_ymd_opt(start.year() + 1, 1, 1)?
            } else {
                NaiveDate::from_ymd_opt(start.year(), start.month() + 1, 1)?
            };
            Some((start, next))
        }
        _ => None,
    }
}

/// How a goal stands: `passed` is the part of the period gone by, 0 to 1.
pub fn state(value: f64, at_least: Option<f64>, at_most: Option<f64>, passed: f64) -> &'static str {
    if let Some(most) = at_most {
        return if value > most { "over" } else { "on_track" };
    }
    let least = at_least.unwrap_or(1.0);
    if value >= least {
        "met"
    } else if value < (least * passed).floor() {
        "behind"
    } else {
        "on_track"
    }
}

/// Whether it is time to count again.
pub fn due(store: &Store) -> bool {
    let last = store.meta(AT).ok().flatten().and_then(|t| t.parse::<u64>().ok()).unwrap_or(0);
    crate::now() >= last + EVERY_SECS
}

/// Count every open goal now, in the person's own time, and keep what
/// changed. Says how many goals changed.
pub fn count(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, now: DateTime<FixedOffset>) -> anyhow::Result<usize> {
    store.set_meta(AT, &crate::now().to_string())?;
    let mut changed = 0;
    for (id, _, _, fields) in store.notes_of("goal")? {
        let fields: Value = serde_json::from_str(&fields).unwrap_or_default();
        let word = |k: &str| fields[k].as_str().unwrap_or("").trim().to_string();
        let number = |k: &str| fields[k].as_str().and_then(|v| v.trim().parse::<f64>().ok());
        if word("status") == "done" {
            continue;
        }
        let found: Result<(String, String, String), String> = (|| {
            let (from, to) = period(now.date_naive(), &word("per")).ok_or("`per` is day, week or month")?;
            if number("at_least").is_none() && number("at_most").is_none() {
                return Err("it needs a number as `at_least` or `at_most`".into());
            }
            let sql = word("counts").replace("{from}", &from.to_string()).replace("{to}", &to.to_string());
            if sql.is_empty() {
                return Err("`counts` is a question in SQL that gives one number".into());
            }
            let answer = crate::mcp::own_sql(hub, person_id, store, &sql).map_err(|e| e.to_string())?;
            let value = first(&answer);
            let start = from.and_hms_opt(0, 0, 0).unwrap_or_default();
            let passed = (now.naive_local() - start).num_seconds() as f64 / (to - from).num_seconds() as f64;
            Ok((
                text(value),
                state(value, number("at_least"), number("at_most"), passed.clamp(0.0, 1.0)).to_string(),
                from.to_string(),
            ))
        })();
        let want: Vec<(&str, String)> = match found {
            Ok((value, state, from)) => vec![("value", value), ("state", state), ("period", from), ("problem", String::new())],
            Err(problem) => vec![("state", "unknown".to_string()), ("problem", problem)],
        };
        let new: Vec<(&str, String)> = want.into_iter().filter(|(k, v)| word(k) != *v).collect();
        if !new.is_empty() {
            store.own_set(&id, &new, "box")?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// The one number a goal's question gives.
fn first(answer: &crate::store::SqlAnswer) -> f64 {
    let cell = answer.rows.first().and_then(|r| r.first());
    cell.map(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0.0)).unwrap_or(0.0)
}

fn text(value: f64) -> String {
    if value.fract() == 0.0 { format!("{value:.0}") } else { format!("{value:.2}") }
}

/// The person's own time now.
pub fn here(store: &Store) -> DateTime<FixedOffset> {
    let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i32>().ok()).unwrap_or(0);
    let zone = FixedOffset::east_opt(offset * 60).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    chrono::Utc::now().with_timezone(&zone)
}

/// A goal as the app shows it.
pub fn shown(id: &str, title: &str, fields: &Value) -> Goal {
    let number = |k: &str| fields[k].as_str().and_then(|v| v.trim().parse::<f64>().ok());
    Goal {
        id: id.into(),
        title: title.into(),
        per: fields["per"].as_str().unwrap_or("").into(),
        target: number("at_most").or(number("at_least")).unwrap_or(0.0),
        at_most: number("at_most").is_some(),
        value: number("value").unwrap_or(0.0),
        state: fields["state"].as_str().unwrap_or("unknown").into(),
    }
}

/// The question that lists what a goal's question counts: the same rows,
/// before they are counted. Only for a plain count or sum of one table or join.
fn listing(sql: &str) -> Option<String> {
    let begins = regex::Regex::new(r"(?is)^\s*select\s+(?:(?:coalesce|ifnull|round|abs)\s*\(\s*)*(-?)\s*(count|sum|total)\s*\(").ok()?;
    let found = begins.captures(sql)?;
    let inside = &sql[found.get(0)?.end()..];
    // Up to the bracket that closes the count or the sum.
    let mut open = 1;
    let end = inside.char_indices().find_map(|(at, c)| {
        open += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        (open == 0).then_some(at)
    })?;
    let (what, after) = (inside[..end].trim(), &inside[end + 1..]);
    let rest = regex::Regex::new(r"(?is)^[^(]*?\bfrom\b\s+(.+?);?\s*$").ok()?.captures(after)?;
    let rest = rest.get(1)?.as_str();
    if regex::Regex::new(r"(?i)\b(group\s+by|union|limit|having)\b").ok()?.is_match(rest) {
        return None;
    }
    let figure = if found[2].eq_ignore_ascii_case("count") {
        "NULL".to_string()
    } else {
        format!("{}({what})", &found[1])
    };
    Some(format!("SELECT *, {figure} AS goal_figure FROM {rest} LIMIT 200"))
}

/// Why a goal stands as it does, counted now.
pub fn detail(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, id: &str, now: DateTime<FixedOffset>) -> anyhow::Result<Option<GoalDetail>> {
    let Some((_, title, _, raw)) = store.notes_of("goal")?.into_iter().find(|(g, ..)| g == id) else {
        return Ok(None);
    };
    let fields: Value = serde_json::from_str(&raw).unwrap_or_default();
    let mut out = GoalDetail {
        goal: shown(id, &title, &fields),
        ..GoalDetail::default()
    };
    let per = out.goal.per.clone();
    let Some((from, to)) = period(now.date_naive(), &per) else {
        out.why = "I can't count this one: it does not say per day, week or month.".into();
        return Ok(Some(out));
    };
    (out.from, out.until) = (from.to_string(), (to - Duration::days(1)).to_string());
    let counts = fields["counts"].as_str().unwrap_or("").trim().to_string();
    let filled = |sql: &str, from: NaiveDate, to: NaiveDate| sql.replace("{from}", &from.to_string()).replace("{to}", &to.to_string());
    let value = match crate::mcp::own_sql(hub, person_id, store, &filled(&counts, from, to)) {
        Ok(answer) if !counts.is_empty() => first(&answer),
        _ => {
            out.why = "I could not count this one. What it counts may no longer come in; talk to me about it and I will set it right.".into();
            out.goal.state = "unknown".into();
            return Ok(Some(out));
        }
    };
    let (least, most) = if out.goal.at_most {
        (None, Some(out.goal.target))
    } else {
        (Some(out.goal.target), None)
    };
    let start = from.and_hms_opt(0, 0, 0).unwrap_or_default();
    let passed = ((now.naive_local() - start).num_seconds() as f64 / (to - from).num_seconds() as f64).clamp(0.0, 1.0);
    out.goal.value = value;
    out.goal.state = state(value, least, most, passed).into();
    out.why = why(&out.goal, passed, (to - now.date_naive()).num_days());

    let listed = listing(&counts).and_then(|sql| crate::mcp::own_sql(hub, person_id, store, &filled(&sql, from, to)).ok());
    if let Some(answer) = listed {
        let cell = |row: &[Value], names: &[&str]| {
            names.iter().find_map(|name| {
                let at = answer.columns.iter().position(|c| c.eq_ignore_ascii_case(name))?;
                let said = row.get(at).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))?;
                (!said.trim().is_empty() && said != "null").then(|| said.trim().to_string())
            })
        };
        for row in &answer.rows {
            let figure = cell(row, &["goal_figure"]).and_then(|f| f.parse::<f64>().ok()).map(text).unwrap_or_default();
            out.counted.push(GoalCounted {
                title: cell(row, &["counterparty", "title", "name", "description", "kind"]).unwrap_or_else(|| "One without a name".into()),
                day: cell(row, &["at", "start", "day", "date", "done_at", "due_at", "created"])
                    .map(|d| d.chars().take(10).collect())
                    .unwrap_or_default(),
                figure,
            });
        }
        out.counted.sort_by(|a, b| b.day.cmp(&a.day));
        out.more = answer.more || out.counted.len() > LISTED;
        out.counted.truncate(LISTED);
    } else {
        out.more = value != 0.0;
    }

    let mut begin = from;
    for _ in 0..BEFORE {
        let Some((earlier, end)) = period(begin - Duration::days(1), &per) else {
            break;
        };
        let Ok(answer) = crate::mcp::own_sql(hub, person_id, store, &filled(&counts, earlier, end)) else {
            break;
        };
        let value = first(&answer);
        out.before.push(GoalPeriod {
            from: earlier.to_string(),
            value,
            held: if out.goal.at_most {
                value <= out.goal.target
            } else {
                value >= out.goal.target
            },
        });
        begin = earlier;
    }
    // Before anything was counted there was no goal to speak of.
    while out.before.last().is_some_and(|p| p.value == 0.0) {
        out.before.pop();
    }
    Ok(Some(out))
}

const LISTED: usize = 50;
const BEFORE: usize = 6;

/// How it stands, in words. `days` are those left, today included.
fn why(goal: &Goal, passed: f64, days: i64) -> String {
    let left = match (goal.per.as_str(), days) {
        ("day", _) => "today".to_string(),
        (_, 1) => "today, the last day".to_string(),
        (_, n) => format!("in the {n} days left, today included"),
    };
    let (value, target) = (text(goal.value), text(goal.target));
    let rest = (goal.target - goal.value).abs();
    if goal.at_most {
        return if goal.value > goal.target {
            format!("You are at {value}, which is {} over the {target} you set.", text(rest))
        } else {
            format!("You are at {value} of at most {target}: {} to go {left}.", text(rest))
        };
    }
    match goal.state.as_str() {
        "met" => format!("You did it: {value}, and {target} was the goal."),
        "behind" => format!(
            "{value} of {target} so far. To be on pace you would be at {} by now. You still get there with {} more {left}.",
            text((goal.target * passed).floor()),
            text(rest)
        ),
        _ => format!("{value} of {target} so far, which is on pace. {} more to go {left}.", text(rest)),
    }
}

/// Another number to hold to. False when there is no such goal.
pub fn change(store: &Store, id: &str, target: f64) -> anyhow::Result<bool> {
    let Some((.., raw)) = store.notes_of("goal")?.into_iter().find(|(g, ..)| g == id) else {
        return Ok(false);
    };
    anyhow::ensure!(target.is_finite() && target > 0.0, "a goal needs a number above zero");
    let fields: Value = serde_json::from_str(&raw).unwrap_or_default();
    let key = if fields["at_most"].as_str().is_some_and(|v| !v.trim().is_empty()) {
        "at_most"
    } else {
        "at_least"
    };
    store.own_set(id, &[(key, text(target))], "person")?;
    // Counted again at the next tick, with the new number.
    store.set_meta(AT, "0")?;
    Ok(true)
}

/// The person no longer holds to it: it is done with, and kept.
pub fn stop(store: &Store, id: &str) -> anyhow::Result<bool> {
    if !store.notes_of("goal")?.iter().any(|(g, ..)| g == id) {
        return Ok(false);
    }
    store.own_set(id, &[("status", "done".to_string())], "person")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_and_states() {
        let day = |text: &str| NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap();
        assert_eq!(period(day("2026-12-18"), "week"), Some((day("2026-12-14"), day("2026-12-21"))));
        assert_eq!(period(day("2026-12-18"), "month"), Some((day("2026-12-01"), day("2027-01-01"))));
        assert_eq!(period(day("2026-12-18"), "year"), None);
        // Four a week: nothing by Wednesday noon is behind, two is on track, four is met.
        assert_eq!(state(0.0, Some(4.0), None, 0.36), "behind");
        assert_eq!(state(2.0, Some(4.0), None, 0.36), "on_track");
        assert_eq!(state(0.0, Some(4.0), None, 0.1), "on_track");
        assert_eq!(state(4.0, Some(4.0), None, 0.5), "met");
        assert_eq!(
            (state(151.0, None, Some(150.0), 0.2), state(20.0, None, Some(150.0), 0.9)),
            ("over", "on_track")
        );
    }

    #[test]
    fn why_a_goal_stands_as_it_does() {
        let goal = |value, target, at_most, state: &str| Goal {
            per: "week".into(),
            value,
            target,
            at_most,
            state: state.into(),
            ..Goal::default()
        };
        assert_eq!(
            why(&goal(1.0, 4.0, false, "behind"), 0.6, 3),
            "1 of 4 so far. To be on pace you would be at 2 by now. You still get there with 3 more in the 3 days left, today included."
        );
        assert_eq!(
            why(&goal(171.5, 150.0, true, "over"), 0.6, 3),
            "You are at 171.50, which is 21.50 over the 150 you set."
        );
        for (sql, listed) in [
            (
                "SELECT count(*) FROM workout WHERE at >= '{from}'",
                Some("SELECT *, NULL AS goal_figure FROM workout WHERE at >= '{from}' LIMIT 200"),
            ),
            (
                "select coalesce(sum(-amount), 0) from transaction where amount < 0;",
                Some("SELECT *, (-amount) AS goal_figure FROM transaction where amount < 0 LIMIT 200"),
            ),
            (
                "SELECT count(DISTINCT date(at)) FROM visit",
                Some("SELECT *, NULL AS goal_figure FROM visit LIMIT 200"),
            ),
            ("SELECT count(*) FROM (SELECT 1 FROM visit GROUP BY at)", None),
            ("SELECT max(value) FROM reading", None),
        ] {
            assert_eq!(listing(sql).as_deref(), listed, "{sql}");
        }
    }

    #[test]
    fn the_box_counts_a_goal_and_keeps_how_it_stands() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&crate::Config::new(dir.path(), "127.0.0.1:0".parse().unwrap()), None).unwrap();
        let text = std::fs::read_to_string(dir.path().join("claim.txt")).unwrap();
        let claim = hub
            .claim(&sprite_proto::ClaimRequest {
                code: text.lines().next().unwrap().into(),
                person_name: "Person".into(),
                device_name: "Phone".into(),
                device_key: sprite_proto::DeviceKey::generate().public_b64(),
                person_key: String::new(),
            })
            .unwrap();
        let (person, store) = (claim.person_id.clone(), hub.store(&claim.person_id).unwrap());
        let field = |k: &str, v: &str| (k.to_string(), v.to_string());
        let goal = store
            .note_create(
                "goal",
                "Two tasks a week",
                "",
                &[
                    field("per", "week"),
                    field("at_least", "2"),
                    field("counts", "SELECT count(*) FROM task WHERE created >= '{from}' AND created < '{to}'"),
                ],
                "person",
            )
            .unwrap()
            .summary
            .id;
        let broken = store
            .note_create(
                "goal",
                "Broken",
                "",
                &[field("per", "week"), field("at_least", "1"), field("counts", "SELECT nothing FROM nowhere")],
                "person",
            )
            .unwrap()
            .summary
            .id;
        let fields = |id: &str| -> Value { serde_json::from_str(&store.own(id).unwrap().unwrap().3).unwrap() };
        // Sunday evening with nothing done: behind.
        let now = chrono::Utc::now().fixed_offset();
        let sunday = now + Duration::days(6 - now.weekday().num_days_from_monday() as i64);
        assert_eq!(count(&hub, &person, &store, sunday).unwrap(), 2);
        assert_eq!((fields(&goal)["value"].as_str(), fields(&goal)["state"].as_str()), (Some("0"), Some("behind")));
        assert_eq!(fields(&broken)["state"], "unknown");
        assert!(fields(&broken)["problem"].as_str().is_some_and(|p| !p.is_empty()), "{}", fields(&broken));
        // Nothing new, nothing written.
        assert_eq!(count(&hub, &person, &store, sunday).unwrap(), 0);
        store.note_create("task", "One", "", &[], "person").unwrap();
        store.note_create("task", "Two", "", &[], "person").unwrap();
        assert_eq!(count(&hub, &person, &store, now).unwrap(), 1);
        assert_eq!((fields(&goal)["value"].as_str(), fields(&goal)["state"].as_str()), (Some("2"), Some("met")));

        // Why it stands so: what was counted, by name and day.
        let why = detail(&hub, &person, &store, &goal, now).unwrap().unwrap();
        assert_eq!((why.goal.value, why.goal.state.as_str()), (2.0, "met"));
        let mut names: Vec<&str> = why.counted.iter().map(|c| c.title.as_str()).collect();
        names.sort_unstable();
        assert_eq!((names, why.more), (vec!["One", "Two"], false));
        assert!(why.counted.iter().all(|c| c.day.len() == 10 && c.figure.is_empty()), "{why:?}");
        assert!(why.before.is_empty() && why.why.starts_with("You did it"), "{why:?}");
        // One that can not be counted says so, in words for a person.
        let why = detail(&hub, &person, &store, &broken, now).unwrap().unwrap();
        assert!(why.why.starts_with("I could not count this one") && !why.why.contains("nowhere"), "{why:?}");
        // Another number, and then no longer a goal.
        assert!(change(&store, &goal, 3.0).unwrap() && change(&store, &goal, 0.0).is_err());
        assert_eq!(fields(&goal)["at_least"], "3");
        assert!(due(&store));
        assert!(stop(&store, &goal).unwrap() && !stop(&store, "nothing").unwrap());
        assert_eq!(fields(&goal)["status"], "done");
    }
}
