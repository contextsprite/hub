//! The day page: one view every box has, drawn from what it holds now.
//! What is on the calendar today, what is due, what is to pay, the
//! parcels on their way, the mail not read yet, and the weather a
//! workflow last showed. It is a view like the ones the model writes,
//! shown where it can fetch nothing, but its template ships with the box
//! and it is not in the list of views: the app opens it by its id.

use std::sync::Arc;

use serde_json::{Value, json};
use sprite_proto::{Todo, ViewInfo, ViewPage};

use crate::hub::Hub;
use crate::store::Store;

/// The id the day page is opened by.
pub const ID: &str = "day";
const TITLE: &str = "Today";
const TEMPLATE: &str = include_str!("day.html");
/// How old the weather a workflow showed may be and still be today's.
const WEATHER_FRESH_SECS: u64 = 3 * 3600;

/// The page's questions. Each is asked by itself: a kind the box does not
/// hold gives no rows, and the rest of the page is drawn all the same.
const QUERIES: &[(&str, &str)] = &[
    (
        "events",
        "SELECT * FROM event WHERE at >= datetime('now', '-2 days') AND at < datetime('now', '+2 days') ORDER BY at LIMIT 100",
    ),
    ("bills", "SELECT * FROM bill WHERE at >= datetime('now', '-60 days') ORDER BY at LIMIT 100"),
    (
        "parcels",
        "SELECT * FROM parcel WHERE at >= datetime('now', '-21 days') ORDER BY at DESC LIMIT 50",
    ),
    // Mail the box sorted as asking something of the person: while it is unread, or for two days.
    (
        "needs",
        "SELECT t.title, t.sender, t.what, t.urgent, t.by, t.at FROM triage t LEFT JOIN email e ON e.message_id = t.mail AND t.mail <> '' \
         WHERE t.sort = 'needs_you' AND t.at >= datetime('now', '-7 days') AND (e.unread = 1 OR t.at >= datetime('now', '-2 days')) ORDER BY t.at DESC LIMIT 12",
    ),
    // What they wait for from others: money on its way, not arrived yet.
    (
        "waiting",
        "SELECT title, who, amount, currency, about, status, at FROM waiting WHERE status IN ('open', 'late', 'reminded') AND at >= datetime('now', '-60 days') ORDER BY at LIMIT 12",
    ),
    (
        "mail",
        "SELECT title, at FROM email WHERE unread = 1 AND folder = 'INBOX' AND at >= datetime('now', '-1 day') ORDER BY at DESC LIMIT 5",
    ),
    (
        "unread",
        "SELECT count(*) AS n FROM email WHERE unread = 1 AND folder = 'INBOX' AND at >= datetime('now', '-1 day')",
    ),
];

/// A day page the person had saved among their views before the box had
/// its own: with both there were two. It is removed once; one saved under
/// such a name later stays.
pub fn drop_saved(store: &Store) {
    const DONE: &str = "saved_day_page_dropped";
    const NAMES: &[&str] = &["day overview", "daily overview", "daily report", "morning report"];
    if store.meta(DONE).ok().flatten().is_some() {
        return;
    }
    let Ok(views) = store.views() else { return };
    for view in views
        .iter()
        .filter(|v| v.by != "box" && NAMES.contains(&v.title.trim().to_lowercase().as_str()))
    {
        let _ = store.view_remove(&view.id);
    }
    let _ = store.set_meta(DONE, "1");
}

/// What is still to do: reminders, chores and tasks not done, the soonest
/// first and those with no day last.
pub fn todo(store: &Store) -> anyhow::Result<Vec<Todo>> {
    // A due time is written as the person's clock shows it.
    let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
    let mut out = Vec::new();
    for kind in ["reminder", "chore", "task"] {
        for (id, title, _, fields) in store.notes_of(kind)? {
            let fields: Value = serde_json::from_str(&fields).unwrap_or_default();
            if fields["status"] == "done" {
                continue;
            }
            let due = fields["due_at"].as_str().unwrap_or("");
            out.push(Todo {
                id,
                kind: kind.into(),
                title,
                due_at: crate::mcp::moment_local(due, offset).unwrap_or(0),
                every: fields["every"].as_str().unwrap_or("").into(),
                // Only a web address is passed on: the apps open it when it is pressed.
                link: fields["link"]
                    .as_str()
                    .map(str::trim)
                    .filter(|l| l.starts_with("https://") || l.starts_with("http://"))
                    .unwrap_or("")
                    .into(),
            });
        }
    }
    out.sort_by_key(|t| if t.due_at == 0 { u64::MAX } else { t.due_at });
    Ok(out)
}

/// The day page, drawn now.
pub fn page(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>) -> Result<ViewPage, String> {
    let mut data = serde_json::Map::new();
    for (name, sql) in QUERIES {
        // A kind that is not there, such as mail on a box with no mail, is no rows.
        data.insert((*name).into(), crate::views::rows(hub, person_id, store, sql).unwrap_or_else(|_| json!([])));
    }
    data.insert("todo".into(), serde_json::to_value(todo(store).map_err(|e| e.to_string())?).unwrap_or_default());
    // The weather is what a workflow named Weather last put on the dashboard.
    let now = crate::now();
    let weather = store
        .cards()
        .unwrap_or_default()
        .into_iter()
        .find(|c| c.name.eq_ignore_ascii_case("weather") && c.at + WEATHER_FRESH_SECS >= now);
    if let Some(card) = weather {
        data.insert("weather".into(), json!({ "headline": card.headline, "text": card.text }));
    }
    let info = ViewInfo {
        id: ID.into(),
        title: TITLE.into(),
        about: "What today holds.".into(),
        by: "box".into(),
        updated_at: now,
    };
    Ok(ViewPage {
        page: crate::views::document(store, &info.title, Value::Object(data), TEMPLATE),
        info,
    })
}

#[cfg(test)]
mod tests {
    use crate::mcp::moment_local;

    #[test]
    fn a_due_time_without_a_zone_is_on_the_persons_clock() {
        // Nine in the morning, an hour ahead of UTC, is eight in UTC.
        assert_eq!(moment_local("2026-12-21T09:00:00", 60), Some(1_797_840_000));
        // In UTC it is nine; and a time that names its zone is that time wherever they are.
        assert_eq!(moment_local("2026-12-21T09:00:00", 0), Some(1_797_843_600));
        assert_eq!(moment_local("2026-12-21T09:00:00+01:00", -300), Some(1_797_840_000));
        // A day alone is nine in the morning there.
        assert_eq!(moment_local("2026-12-21", 60), Some(1_797_840_000));
    }
}
