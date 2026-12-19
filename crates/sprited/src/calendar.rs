//! What workflows read out of the mail for the person's calendar. The
//! box cannot write to a calendar it only reads by a link, so the phone
//! does: it asks what is waiting, puts each in the calendar the person
//! chose, and says so. Each is handed over until the phone has answered.

use serde_json::{Map, Value};
use sprite_proto::{CalendarAdd, CalendarAdded};

use crate::store::Store;

/// The kind of record a workflow keeps for something to put in the calendar.
pub const KIND: &str = "calendar_add";
const MOST: usize = 20;

/// A day or a moment as the phone takes it: YYYY-MM-DD or YYYY-MM-DDTHH:MM.
fn when(text: &str) -> Option<String> {
    let text = text.trim();
    let day = text.get(..10)?;
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    let clock = text.get(10..).unwrap_or("");
    if clock.is_empty() {
        return Some(day.to_string());
    }
    let clock = clock.strip_prefix(['T', ' '])?.get(..5)?;
    chrono::NaiveTime::parse_from_str(clock, "%H:%M").ok()?;
    Some(format!("{day}T{clock}"))
}

/// What waits to be put in the calendar: not answered for yet, and not over.
pub fn waiting(store: &Store) -> anyhow::Result<Vec<CalendarAdd>> {
    let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
    let today = chrono::DateTime::from_timestamp(crate::now() as i64 + offset * 60, 0)
        .map(|t| t.date_naive().to_string())
        .unwrap_or_default();
    let mut out = Vec::new();
    for (_, payload) in store.items_of(KIND, 500)? {
        let fields: Map<String, Value> = serde_json::from_str(&payload).unwrap_or_default();
        let word = |k: &str| fields.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        if !word("added").is_empty() {
            continue;
        }
        let Some(start) = when(&word("start")) else { continue };
        if start[..10] < *today {
            continue;
        }
        // Already in a calendar the box reads: it is not put there twice.
        let title = word("what");
        if title.is_empty() {
            continue;
        }
        if planned(store, &title, &start, offset) {
            let _ = done_as(store, &word("key"), "there", "");
            continue;
        }
        // The mail it came from, by its subject, for the event's notes.
        let mail = word("subject");
        out.push(CalendarAdd {
            key: word("key"),
            title,
            end: when(&word("end")).filter(|end| *end >= start).unwrap_or_default(),
            start,
            place: word("place"),
            note: if mail.is_empty() {
                "Added by Sprite from a mail.".into()
            } else {
                format!("Added by Sprite from the mail \"{mail}\".")
            },
        });
    }
    out.sort_by(|a, b| a.start.cmp(&b.start));
    out.truncate(MOST);
    Ok(out)
}

/// Whether a calendar the box reads already holds this: something at the
/// same time, or for a whole day, something that day with a word of its name.
fn planned(store: &Store, title: &str, start: &str, offset: i64) -> bool {
    let Ok(day) = chrono::NaiveDate::parse_from_str(&start[..10], "%Y-%m-%d") else {
        return false;
    };
    let local = |clock: chrono::NaiveTime| (day.and_time(clock).and_utc().timestamp() - offset * 60).max(0) as u64;
    if let Some(clock) = start.get(11..).and_then(|c| chrono::NaiveTime::parse_from_str(c, "%H:%M").ok()) {
        let at = local(clock);
        return store
            .titles_between("event", at.saturating_sub(600), at + 600)
            .is_ok_and(|found| !found.is_empty());
    }
    let from = local(chrono::NaiveTime::MIN);
    let words = |text: &str| -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 4)
            .map(str::to_string)
            .collect()
    };
    let mine = words(title);
    store
        .titles_between("event", from, from + 86_399)
        .is_ok_and(|found| found.iter().any(|other| words(other).iter().any(|w| mine.contains(w))))
}

fn done_as(store: &Store, key: &str, added: &str, event_id: &str) -> anyhow::Result<()> {
    let mut fields = Map::new();
    fields.insert("added".into(), added.into());
    if !event_id.is_empty() {
        fields.insert("event_id".into(), event_id.chars().take(200).collect::<String>().into());
    }
    store.record_put(KIND, key, None, "", &fields, true)?;
    Ok(())
}

/// The phone answered for one: it is not handed over again.
pub fn done(store: &Store, added: &CalendarAdded) -> anyhow::Result<()> {
    done_as(store, &added.key, if added.event_id.is_empty() { "no" } else { "yes" }, &added.event_id)
}

#[cfg(test)]
mod tests {
    use super::when;

    #[test]
    fn a_day_or_a_moment_is_taken_and_anything_else_is_not() {
        assert_eq!(when("2026-12-22").as_deref(), Some("2026-12-22"));
        assert_eq!(when("2026-12-22T14:30").as_deref(), Some("2026-12-22T14:30"));
        assert_eq!(when("2026-12-22T14:30:00Z").as_deref(), Some("2026-12-22T14:30"));
        assert_eq!(when("2026-12-22 09:05").as_deref(), Some("2026-12-22T09:05"));
        assert_eq!(when("next Tuesday"), None);
        assert_eq!(when("2026-13-40"), None);
    }
}
