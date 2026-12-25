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
            let value = answer
                .rows
                .first()
                .and_then(|r| r.first())
                .map(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0.0))
                .unwrap_or(0.0);
            let start = from.and_hms_opt(0, 0, 0).unwrap_or_default();
            let passed = (now.naive_local() - start).num_seconds() as f64 / (to - from).num_seconds() as f64;
            let value_text = if value.fract() == 0.0 { format!("{value:.0}") } else { format!("{value:.2}") };
            Ok((
                value_text,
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
    }
}
