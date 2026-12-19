//! Views: pages the person looks at, drawn from what the box holds. A
//! view is a template in HTML with a few named questions in SQL; when it
//! is opened the box asks the questions and hands the page the answers
//! as `sprite.data`. The page is shown in the app with no way out: no
//! network, nothing kept, so a template can draw whatever it likes with
//! the person's data and send it nowhere.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};
use sprite_proto::{ViewInfo, ViewPage};

use crate::hub::Hub;
use crate::store::Store;

const MOST_VIEWS: usize = 50;
const MOST_HTML: usize = 200_000;
const MOST_QUERIES: usize = 12;

/// What every page starts with: nothing may be fetched, and a plain
/// look that follows the phone's light or dark.
const HEAD: &str = r#"<!doctype html><html><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<style>
:root { color-scheme: light dark; --navy: #1f2a44; --amber: #f2a93b; --cream: #f6efe2; --ink: #1c1c1e; --soft: #6b6b70; --card: #f2f2f7; --line: #d9d9de; }
@media (prefers-color-scheme: dark) { :root { --ink: #f2f2f7; --soft: #a0a0a8; --card: #1c1c1e; --line: #38383a; } }
html { -webkit-text-size-adjust: 100%; }
body { margin: 0; padding: 16px; font: 16px/1.4 -apple-system, system-ui, sans-serif; color: var(--ink); background: transparent; }
h1 { font-size: 22px; margin: 0 0 12px; } h2 { font-size: 17px; margin: 20px 0 8px; }
.card { background: var(--card); border-radius: 14px; padding: 12px 14px; margin: 0 0 10px; }
.soft { color: var(--soft); } .figure { font-variant-numeric: tabular-nums; }
table { width: 100%; border-collapse: collapse; } td, th { text-align: left; padding: 6px 4px; border-bottom: 1px solid var(--line); }
</style>"#;

pub fn save(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, args: &serde_json::Map<String, Value>, by: &str) -> Result<Value, String> {
    let word = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (title, html) = (word("title"), word("html"));
    if title.is_empty() || title.chars().count() > 80 {
        return Err("give the view a `title` of a few words".into());
    }
    if html.is_empty() || html.len() > MOST_HTML {
        return Err(format!("`html` is the page's body, at most {MOST_HTML} bytes"));
    }
    let queries: BTreeMap<String, String> = match args.get("queries") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(q) => serde_json::from_value(q.clone()).map_err(|_| "`queries` is an object: a name for each, and its SELECT".to_string())?,
    };
    if queries.len() > MOST_QUERIES {
        return Err(format!("at most {MOST_QUERIES} queries in a view"));
    }
    for (name, sql) in &queries {
        if !crate::store::column_name(name) {
            return Err(format!("{name:?} cannot name a query: lower-case letters, digits and _"));
        }
        // Tried now, so a mistake is the writer's to mend, not the person's to find.
        crate::mcp::own_sql(hub, person_id, store, sql).map_err(|e| format!("the query `{name}` does not run: {e}"))?;
    }
    let id = match word("id") {
        id if id.is_empty() => sprite_proto::new_id("view"),
        id if store.view(&id).ok().flatten().is_some() => id,
        _ => return Err("there is no view with that id; leave `id` out to make a new one".into()),
    };
    if store.view(&id).ok().flatten().is_none() && store.views().map_err(|e| e.to_string())?.len() >= MOST_VIEWS {
        return Err(format!("there are {MOST_VIEWS} views already; the person can delete some"));
    }
    store
        .view_put(&id, &title, &word("about"), &serde_json::to_string(&queries).unwrap_or_default(), &html, by)
        .map_err(|e| e.to_string())?;
    hub.bump();
    Ok(json!({ "id": id, "title": title, "state": "saved; the person can open it under your message" }))
}

/// A view as the app shows it: the whole page, with the answers to its
/// questions as they are now.
pub fn page(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, id: &str) -> Result<Option<ViewPage>, String> {
    // The day page is the box's own: it is always there.
    if id == crate::day::ID {
        return crate::day::page(hub, person_id, store).map(Some);
    }
    let Some((info, queries, html)) = store.view(id).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let queries: BTreeMap<String, String> = serde_json::from_str(&queries).unwrap_or_default();
    let mut data = serde_json::Map::new();
    for (name, sql) in &queries {
        data.insert(name.clone(), rows(hub, person_id, store, sql).unwrap_or_else(|e| json!({ "error": e })));
    }
    let page = document(store, &info.title, Value::Object(data), &html);
    Ok(Some(ViewPage { info, page }))
}

/// The answer to one of a page's questions, each row an object: a
/// template reads `row.title`, not `row[1]`.
pub(crate) fn rows(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, sql: &str) -> Result<Value, String> {
    let answer = crate::mcp::own_sql(hub, person_id, store, sql).map_err(|e| e.to_string())?;
    Ok(Value::Array(
        answer
            .rows
            .iter()
            .map(|row| Value::Object(answer.columns.iter().cloned().zip(row.iter().cloned()).collect()))
            .collect(),
    ))
}

/// A whole page: the head every view starts with, the answers as
/// `sprite.data`, and the template as its body.
pub(crate) fn document(store: &Store, title: &str, data: Value, html: &str) -> String {
    let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
    let given = json!({ "data": data, "now": crate::now(), "utc_offset_min": offset, "title": title });
    // Inside a script, the only way out of the text is its closing tag.
    let given = serde_json::to_string(&given).unwrap_or_default().replace("</", "<\\/");
    format!("{HEAD}<script>window.sprite = {given};</script></head><body>{html}</body></html>")
}

pub fn list(store: &Store) -> Result<Vec<ViewInfo>, String> {
    store.views().map_err(|e| e.to_string())
}
