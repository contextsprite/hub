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
    if tx.execute(
        "UPDATE chat SET extra=json_set(json_remove(extra,'$.privacy'),'$.send',?3)
         WHERE seq=?1 AND state='thinking' AND json_extract(extra,'$.privacy.id')=?2",
        params![seq as i64, id, send],
    )? == 0
    {
        return Ok(false);
    }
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
                params![seq as i64, serde_json::to_string(&q)?, q.text]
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
        if let Some(send) = store.db().query_row(
            "SELECT json_extract(extra,'$.send') FROM chat WHERE seq=?1 AND state='thinking'",
            [seq as i64],
            |r| r.get::<_, Option<bool>>(0),
        )? {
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
    let rows = match tool {
        "query" => value["rows"].as_array().unwrap().as_slice(),
        "search" => value["results"].as_array().unwrap().as_slice(),
        _ => std::slice::from_ref(&value),
    };
    let unit = if rows.len() == 1 { "row" } else { "rows" };
    let text = format!(
        "To answer this I need to read the rows themselves: about {} {unit} from {names}. They would be sent to the model.",
        rows.len()
    );
    if wait(store, hub, seq, text).await? {
        return Ok((value, None));
    }
    let lines = rows
        .iter()
        .take(50)
        .map(|row| {
            let display = |v: &Value| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string());
            if let Some(cells) = row.as_array() {
                let title = cells
                    .iter()
                    .zip(value["columns"].as_array().into_iter().flatten())
                    .map(|(v, k)| format!("{}: {}", k.as_str().unwrap_or_default(), display(v)))
                    .collect::<Vec<_>>()
                    .join(" · ");
                CardRow { title, ..Default::default() }
            } else {
                let detail = row
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(k, _)| !matches!(k.as_str(), "title" | "id" | "source"))
                    .map(|(k, v)| format!("{k}: {}", display(v)))
                    .collect::<Vec<_>>()
                    .join(" · ");
                CardRow {
                    title: row["title"].as_str().unwrap_or("Item").to_owned(),
                    detail,
                    ..Default::default()
                }
            }
        })
        .collect();
    let card = ChatCard {
        title: names,
        headline: format!("{} {unit}", rows.len()),
        text: if rows.len() > 50 || (tool == "query" && value.get("note").is_some()) {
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

#[tokio::test]
async fn mixed_aggregate_names_both_sources() {
    use crate::hub::Hub;
    use sprite_proto::{ClaimRequest, DeviceKey};
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(&crate::Config::new(dir.path(), "127.0.0.1:0".parse().unwrap()), None).unwrap();
    let text = std::fs::read_to_string(dir.path().join("claim.txt")).unwrap();
    let claim = hub
        .claim(&ClaimRequest {
            code: text.lines().next().unwrap().into(),
            person_name: "Person".into(),
            device_name: "Phone".into(),
            device_key: DeviceKey::generate().public_b64(),
            person_key: String::new(),
        })
        .unwrap();
    let store = hub.store(&claim.person_id).unwrap();

    for (id, kind) in [("Bank", "payment"), ("Station", "weather")] {
        store.source_add(id, kind, id, "{}", "").unwrap();
        store.item_put(id, "", kind, "key", 1, "Fixture", "", "{}").unwrap();
    }
    store.db().execute("UPDATE sources SET privacy=1 WHERE id='Bank'", []).unwrap();
    let kinds = ["payment".into(), "weather".into()];
    let public = store.ask_sql("SELECT title FROM weather", &kinds, &[]).unwrap();
    assert_eq!(public.sources, ["Station"]);
    let sql = "SELECT count(*) FROM payment CROSS JOIN weather";
    let result = store.ask_sql(sql, &kinds, &[]).unwrap();
    store.chat_say("", "Compare", &[]).unwrap();
    let seq = store.chat_begin("").unwrap().unwrap().seq;
    let input = serde_json::Map::new();
    let read = gate(
        &store,
        &hub,
        Some(seq),
        result.sources,
        json!({"columns":result.columns,"rows":result.rows}),
        "query",
        &input,
    );
    let decide = async {
        let q = store.chat_one(seq).unwrap().privacy.unwrap();
        assert!(q.text.contains("Bank") && q.text.contains("Station"));
        answer(&store, seq, &q.id, false).unwrap();
    };
    let (result, ()) = tokio::join!(biased; read,decide);
    assert!(result.unwrap().1.is_some());
}
