//! Hold the exact result in the chat task. Only the question and a
//! single-use decision go in chat metadata, never the pending rows.
use crate::store::Store;
use rusqlite::params;
use serde_json::{Value, json};
use sprite_proto::{CardRow, CardSection, ChatCard, PrivacyQuestion};

pub fn restricted(store: &Store) -> bool {
    store
        .db()
        .query_row("SELECT EXISTS(SELECT 1 FROM sources WHERE privacy)", [], |r| r.get(0))
        .unwrap_or(true)
}
fn event(db: &rusqlite::Connection, key: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO privacy_trial VALUES(date('now'),?1,1) ON CONFLICT(day,event) DO UPDATE SET n=n+1",
        [key],
    )?;
    Ok(())
}
pub fn counts(store: &Store, from: &str) -> anyhow::Result<Value> {
    let db = store.db();
    let mut out = json!({"asked":0,"send":0,"show":0});
    let mut stmt = db.prepare("SELECT event,sum(n) FROM privacy_trial WHERE day>=?1 GROUP BY event")?;
    let mut rows = stmt.query([from])?;
    while let Some(row) = rows.next()? {
        out[row.get::<_, String>(0)?] = json!(row.get::<_, i64>(1)?);
    }
    Ok(out)
}
pub fn answer(store: &Store, seq: u64, id: &str, send: bool) -> anyhow::Result<bool> {
    let mut db = store.db();
    let tx = db.transaction()?;
    if tx.execute("UPDATE chat SET extra=json_set(json_remove(extra,'$.privacy'),'$.send',?3) WHERE seq=?1 AND state='thinking' AND json_extract(extra,'$.privacy.id')=?2",params![seq,id,send])?==0{return Ok(false)}
    event(&tx, if send { "send" } else { "show" })?;
    tx.commit()?;
    drop(db);
    store.changed("chat", &seq.to_string(), "update");
    Ok(true)
}

async fn wait(store: &Store, hub: &crate::Hub, seq: u64, text: String) -> anyhow::Result<bool> {
    let q = PrivacyQuestion {
        id: crate::model::run_name(),
        text,
    };
    {
        let mut db = store.db();
        let tx = db.transaction()?;
        anyhow::ensure!(
            tx.execute(
                "UPDATE chat SET extra=json_set(json_remove(extra,'$.send'),'$.privacy',json(?2),'$.doing',?3) WHERE seq=?1 AND state='thinking'",
                params![seq, serde_json::to_string(&q)?, q.text]
            )? == 1,
            "chat closed"
        );
        event(&tx, "asked")?;
        tx.commit()?;
    }
    store.changed("chat", &seq.to_string(), "update");
    hub.bump();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if let Some(send) = store
            .db()
            .query_row("SELECT json_extract(extra,'$.send') FROM chat WHERE seq=?1 AND state='thinking'", [seq], |r| {
                r.get::<_, Option<bool>>(0)
            })?
        {
            return Ok(send);
        }
    }
}

pub async fn gate(
    store: &Store,
    hub: &crate::Hub,
    seq: Option<u64>,
    ids: Vec<String>,
    value: Value,
    tool: &str,
    args: &serde_json::Map<String, Value>,
) -> anyhow::Result<(Value, Option<ChatCard>)> {
    let sources: Vec<_> = store.sources()?.into_iter().filter(|s| ids.contains(&s.id)).collect();
    if !sources.iter().any(|s| s.privacy) {
        return Ok((value, None));
    }
    let seq = seq.ok_or_else(|| anyhow::anyhow!("private source requires chat"))?;
    let names = sources
        .iter()
        .map(|s| if s.name.is_empty() { s.connector.as_str() } else { &s.name })
        .collect::<Vec<_>>()
        .join(", ");
    let rows = value["rows"]
        .as_array()
        .or_else(|| value["results"].as_array())
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(&value));
    let text = format!(
        "To answer this I need to read the rows themselves: about {} rows from {names}. They would be sent to the model. Send them · Just show me",
        rows.len()
    );
    if wait(store, hub, seq, text).await? {
        return Ok((value, None));
    }
    let lines = rows
        .iter()
        .take(50)
        .map(|row| {
            let title = if let Some(cells) = row.as_array() {
                cells
                    .iter()
                    .zip(value["columns"].as_array().into_iter().flatten())
                    .map(|(v, k)| format!("{}: {}", k.as_str().unwrap_or_default(), v))
                    .collect::<Vec<_>>()
                    .join(" · ")
            } else {
                row.to_string()
            };
            CardRow { title, ..Default::default() }
        })
        .collect();
    let card = ChatCard {
        title: names,
        headline: format!("{} rows", rows.len()),
        text: if rows.len() > 50 || value.get("note").is_some() {
            "Only the first 50 rows are shown.".into()
        } else {
            String::new()
        },
        sections: vec![CardSection {
            rows: lines,
            ..Default::default()
        }],
        asked: json!({"tool":tool,"input":args}).to_string(),
    };
    Ok((json!("The person chose to look for themselves."), Some(card)))
}
