//! The box alone takes observations. Bindings are reviewed against each
//! plugin's disclosure: no arbitrary manifest can request a location.
use std::{sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sprite_proto::{ConnectorInfo, Reading, Rounds};

use crate::{
    hub::Hub,
    store::{SourceRow, Store},
};

const HOME: &str = "home-assistant";
const TIMEOUT: Duration = Duration::from_secs(10);

const BINDINGS: &[(&str, &str, &str)] = &[
    ("weather", "forecast", "place"),
    ("rain-nl", "next_hours", "position"),
    ("traffic-nl", "delays", "route"),
    ("train-ns", "disruptions", "station"),
    (HOME, "status", "climate"),
];

pub fn refused(plugin: &ConnectorInfo) -> Option<String> {
    let r = plugin.reading.as_ref()?;
    let mut actions = plugin.actions.iter().filter(|a| a.name == r.action);
    if !actions.next().is_some_and(|a| a.approval == "never") || actions.next().is_some() {
        return Some(format!("reading needs one read-only action '{}' with approval never", r.action));
    }
    // 'never' alone is insufficient (for example browser.open). Only
    // grant the reviewed action its own input, with no delegated calls.
    if !plugin.writes.is_empty() || !plugin.uses.is_empty() || !BINDINGS.contains(&(plugin.id.as_str(), r.action.as_str(), r.input.as_str())) {
        return Some("reading is not an allowed read-only action and input for this plugin".into());
    }
    if !(1..=1440).contains(&r.fresh_minutes) || r.fields.len() > 8 || !r.fields.iter().any(|f| f.field.model) {
        return Some("reading needs 1–1440 fresh minutes and up to eight fields including one marked model".into());
    }
    for f in &r.fields {
        let name = &f.field.name;
        if name.is_empty()
            || name.len() > 48
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._".contains(&b))
            || !matches!(f.fact.as_str(), "" | "display" | "drift" | "positive")
        {
            return Some("invalid reading field path or fact".into());
        }
        if plugin.id == HOME && f.field.model && name != "heating_mode" {
            return Some("home readings may show only the household heating_mode".into());
        }
    }
    None
}

fn input(store: &Store, rounds: &Rounds, r: &Reading) -> Option<Value> {
    let saved = rounds.readings.as_ref();
    match r.input.as_str() {
        "place" | "position" => {
            let (_, _, raw) = store.items_latest_without("location", 1, rounds.left_out()).ok()?.pop()?;
            let fix: Value = serde_json::from_str(&raw).ok()?;
            if r.input == "place" {
                let place = fix["place"].as_str()?.trim();
                return (place.chars().any(char::is_alphabetic) && place.len() <= 120).then(|| json!({"place": place}));
            }
            let (lat, lon) = (fix["lat"].as_f64()?, fix["lon"].as_f64()?);
            (lat.abs() <= 90. && lon.abs() <= 180.).then(|| json!({"position":format!("{lat:.2},{lon:.2}")}))
        }
        "route" => {
            let s = saved?;
            (!s.line.is_empty()).then(|| json!({"line":s.line,"precision":s.precision.unwrap_or(7)}))
        }
        "station" => {
            let station = saved?.station.trim();
            (!station.is_empty()).then(|| json!({"station": station}))
        }
        "climate" => saved?.home.then(|| json!({"kind":"climate"})),
        _ => None,
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Row {
    pub source: String,
    pub plugin: String,
    pub line: String,
    pub facts: Vec<String>,
}

impl Row {
    pub fn part(&self) -> &'static str {
        BINDINGS.iter().find(|b| b.0 == self.plugin).map_or("reading", |b| b.0)
    }
}

fn scalar(answer: &Value, path: &str) -> Option<Value> {
    let mut v = answer;
    let mut keys = path.split('.').peekable();
    while let Some(key) = keys.next() {
        v = match v {
            Value::Array(a) if key == "count" && keys.peek().is_none() => return Some(json!(a.len())),
            Value::Array(a) => a.get(key.parse::<usize>().ok()?)?,
            _ => v.get(key)?,
        };
    }
    match v {
        Value::String(s) => Some(Value::String(s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect())),
        Value::Number(_) | Value::Bool(_) => Some(v.clone()),
        _ => None,
    }
}

// Reduce climate entities locally. Never accept names, rooms, presence
// states or even arbitrary text from a field named "heating_mode".
fn heating(answer: &Value) -> Option<Value> {
    let mut on = false;
    let mut known = false;
    for thing in answer["things"].as_array()? {
        if !thing["id"].as_str().is_some_and(|id| id.starts_with("climate.")) {
            continue;
        }
        match thing["state"].as_str() {
            Some("heat") => on = true,
            Some("off" | "cool" | "dry" | "fan_only") => known = true,
            _ => continue,
        }
    }
    (on || known).then(|| json!(on))
}

fn project(plugin: &ConnectorInfo, source: &SourceRow, r: &Reading, answer: &Value) -> Option<Row> {
    let mut line = String::new();
    let mut facts = Vec::new();
    for f in r.fields.iter().filter(|f| f.field.model) {
        let name = &f.field.name;
        let value = if plugin.id == HOME { heating(answer) } else { scalar(answer, name) };
        let Some(value) = value else { continue };
        let shown = value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
        let next = format!("{name}={shown}");
        if shown.is_empty() || line.chars().count() + next.chars().count() + usize::from(!line.is_empty()) * 2 > 160 {
            continue;
        }
        if !line.is_empty() {
            line.push_str(", ");
        }
        line.push_str(&next);
        let key = format!("reading:{}:{name}", plugin.id);
        match f.fact.as_str() {
            "display" => (),
            "positive" => facts.push(format!("{key}={}", value.as_f64()? > 0.)),
            "drift" => facts.push(format!("~{key}={shown}")),
            _ => facts.push(format!("{key}={shown}")),
        }
    }
    (!line.is_empty()).then(|| Row {
        source: source.id.clone(),
        plugin: plugin.id.clone(),
        line,
        facts,
    })
}

#[derive(Serialize, Deserialize)]
struct Cache {
    until: u64,
    context: String,
    row: Option<Row>,
}

// Rounds are serialized per person. Reserve even a failed attempt for
// its window, across restarts. A move or change of source invalidates the
// answer without granting another call before the window ends.
async fn one<F: Future<Output = Result<String, String>>>(
    store: &Store,
    plugin: &ConnectorInfo,
    now: u64,
    call: impl FnOnce(SourceRow, String) -> F,
) -> Option<Row> {
    let r = plugin.reading.as_ref()?;
    let rounds = crate::rounds::settings(store);
    let source = store
        .sources()
        .ok()?
        .into_iter()
        .find(|s| s.connector == plugin.id && !s.paused && !rounds.left_out().contains(&s.id))?;
    let args = input(store, &rounds, r)?.to_string();
    let context = hex::encode(Sha256::digest(serde_json::to_vec(&(&source.id, &source.settings, plugin, &args)).ok()?));
    let key = format!("reading:{}", plugin.id);
    if let Some(raw) = store.meta(&key).ok()?
        && let Ok(cache) = serde_json::from_str::<Cache>(&raw)
        && now < cache.until
    {
        return cache.row.filter(|_| cache.context == context);
    }
    let mut cache = Cache {
        until: now + u64::from(r.fresh_minutes) * 60,
        context,
        row: None,
    };
    store.set_meta(&key, &serde_json::to_string(&cache).ok()?).ok()?;
    let outcome = tokio::time::timeout(TIMEOUT, call(source.clone(), args)).await;
    let reason = match outcome {
        Ok(Ok(raw)) => {
            cache.row = serde_json::from_str(&raw).ok().and_then(|v| project(plugin, &source, r, &v));
            if cache.row.is_some() { "ok" } else { "no usable fields" }
        }
        Ok(Err(_)) => "failed",
        Err(_) => "timed out",
    };
    let tool = format!("{}.{}", plugin.id, r.action);
    let detail = format!("Automatic reading for the picture of now ({}) — {reason}", source.id);
    if store.log_access("sprite", "Sprite", &tool, &detail, cache.row.is_some(), "").is_err() {
        eprintln!("sprited: could not log reading {tool}");
    }
    if cache.row.is_none() {
        store.source_log(&source.id, "warn", &detail);
    }
    store.set_meta(&key, &serde_json::to_string(&cache).ok()?).ok()?;
    cache.row
}

pub async fn take(hub: &Arc<Hub>, store: &Arc<Store>, plugins: &[ConnectorInfo]) -> Vec<Row> {
    let mut rows = Vec::new();
    for plugin in plugins {
        let Some(r) = &plugin.reading else { continue };
        if let Some(row) = one(store, plugin, crate::now(), |source, args| async move {
            hub.source_act(store, plugin, &source, &r.action, &args).await
        })
        .await
        {
            rows.push(row);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{picture, rounds};
    use sprite_proto::ReadingSettings;

    // Exercise the exact examples we ask the plugin maintainers to ship.
    fn plugin(id: &str) -> ConnectorInfo {
        let docs = include_str!("../../../docs/readings.md");
        let body = docs.split_once(&format!("### {id}\n")).unwrap().1;
        let mut manifest: Value = serde_json::from_str(body.split_once("```json").unwrap().1.split("```").next().unwrap()).unwrap();
        manifest["id"] = json!(id);
        manifest["name"] = json!(id);
        manifest["actions"] = json!([{"name":manifest["reading"]["action"],"about":"Stub","approval":"never"}]);
        let info = serde_json::from_value(manifest).unwrap();
        assert_eq!(picture::refused(&info), None);
        info
    }

    fn setup(dir: &std::path::Path) -> Store {
        let store = Store::open(&dir.join("test.db"), &[8; 32], true).unwrap();
        store
            .item_put("fix", "", "location", "1", 1, "Hill", "", r#"{"place":"Hill","lat":11.1234,"lon":-22.9876}"#)
            .unwrap();
        for id in ["weather", "rain-nl", "traffic-nl", "train-ns", HOME] {
            store.source_add(id, id, id, "{}", "").unwrap();
        }
        store
    }

    async fn unexpected(_: SourceRow, _: String) -> Result<String, String> {
        panic!("unexpected call")
    }

    #[tokio::test]
    async fn freshness_exclusions_failures_and_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = setup(dir.path());
        let mut p = plugin("weather");
        let fields = &mut p.reading.as_mut().unwrap().fields;
        for name in ["title", "at", "secret"] {
            fields.push(serde_json::from_value(json!({"name":name})).unwrap());
        }
        let first = one(&store, &p, 100, |_, args| async move {
            assert_eq!(args, r#"{"place":"Hill"}"#);
            Ok(json!({"now":{"temp_c":14,"hidden":"hidden"},"title":"hidden","at":"hidden","secret":"hidden"}).to_string())
        })
        .await
        .unwrap();
        assert_eq!(first.line, "now.temp_c=14");
        assert!(!store.meta("reading:weather").unwrap().unwrap().contains("hidden"));
        assert_eq!(one(&store, &p, 1300, unexpected).await.unwrap().line, first.line);
        for id in ["weather", "fix"] {
            rounds::set(
                &store,
                &Rounds {
                    leave_out: Some(vec![id.into()]),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(one(&store, &p, 2500, unexpected).await.is_none());
            assert!(one(&store, &p, 3700, unexpected).await.is_none());
        }
        rounds::set(
            &store,
            &Rounds {
                leave_out: Some(vec![]),
                ..Default::default()
            },
        )
        .unwrap();
        store.source_pause("weather", true).unwrap();
        assert!(one(&store, &p, 3700, unexpected).await.is_none());
        store.source_pause("weather", false).unwrap();
        store.item_put("fix", "", "location", "2", 2, "Vale", "", r#"{"place":"Vale"}"#).unwrap();
        assert!(one(&store, &p, 3699, unexpected).await.is_none());
        let next = one(&store, &p, 3700, |_, args| async move {
            assert_eq!(args, r#"{"place":"Vale"}"#);
            Ok(json!({"now":{"temp_c":15}}).to_string())
        })
        .await
        .unwrap();
        assert!(!picture::changed(&first.facts, &next.facts));
        assert!(one(&store, &p, 7300, |_, _| async { Err("hidden".into()) }).await.is_none());
        assert!(one(&store, &p, 8500, unexpected).await.is_none());
        let entries = store.access_log(10).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(!entries[0].ok && entries[1].ok && entries[2].ok);
        assert!(
            entries
                .iter()
                .all(|e| e.tool == "weather.forecast" && e.detail.contains("picture of now") && !e.detail.contains("hidden") && e.bytes == 0)
        );
    }

    #[tokio::test]
    async fn a_stalled_reading_is_logged_and_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let store = setup(dir.path());
        let p = plugin("weather");
        assert!(one(&store, &p, 1, |_, _| std::future::pending()).await.is_none());
        assert!(store.access_log(1).unwrap()[0].detail.contains("timed out"));
        assert!(one(&store, &p, 2, unexpected).await.is_none());
    }

    #[test]
    fn refuses_changing_and_misdirected_actions() {
        for approval in ["always", "some", ""] {
            let mut p = plugin("weather");
            p.actions[0].approval = approval.into();
            assert!(picture::refused(&p).unwrap().contains("approval"));
            assert!(picture::fit(p).reading.is_none());
        }
        let mut p = plugin(HOME);
        p.reading.as_mut().unwrap().fields[0].field.name = "things.0.state".into();
        assert!(picture::refused(&p).is_some());
        let mut p = plugin("weather");
        p.reading.as_mut().unwrap().input = "position".into();
        assert!(picture::refused(&p).is_some());
        p.actions[0].name = "change".into();
        p.reading.as_mut().unwrap().action = "change".into();
        assert!(picture::refused(&p).is_some());
    }

    #[tokio::test]
    async fn bindings_picture_cost_and_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = setup(dir.path());
        for id in [HOME, "traffic-nl", "train-ns"] {
            assert!(one(&store, &plugin(id), 1, unexpected).await.is_none());
        }
        let saved = ReadingSettings {
            home: true,
            station: "Vale".into(),
            line: "abc".into(),
            precision: Some(6),
        };
        rounds::set(
            &store,
            &Rounds {
                readings: Some(saved.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rounds::set(&store, &Rounds::default()).unwrap().readings, Some(saved));
        let mut rows = vec![];
        for (id, args, answer) in [
            (
                "weather",
                json!({"place":"Hill"}),
                json!({"now":{"conditions":"dry","temp_c":12},"days":[{"rain_chance_pct":30}]}),
            ),
            (
                "rain-nl",
                json!({"position":"11.12,-22.99"}),
                json!({"peak_mm_per_hour":0,"steps":[{"mm_per_hour":0}],"summary":"dry"}),
            ),
            ("traffic-nl", json!({"line":"abc","precision":6}), json!({"delay_min":1,"incidents":[]})),
            ("train-ns", json!({"station":"Vale"}), json!({"disruptions":[]})),
            (
                HOME,
                json!({"kind":"climate"}),
                json!({"things":[{"id":"climate.hidden","state":"heat"},{"id":"person.hidden","state":"asleep"}]}),
            ),
        ] {
            rows.push(
                one(&store, &plugin(id), 1, |_, got| async move {
                    assert_eq!(serde_json::from_str::<Value>(&got).unwrap(), args);
                    Ok(answer.to_string())
                })
                .await
                .unwrap(),
            );
        }
        let build = |rows: &[Row]| picture::with_readings(rows, &[], &store, &[], &[], 1, 0, false);
        let full = build(&rows);
        let added = full.text.chars().count() - build(&[]).text.chars().count();
        assert_eq!(added, 256);
        assert!(added <= 876 && full.text.len() <= picture::LIMIT);
        assert!(full.text.contains("heating_mode=true") && !full.text.contains("hidden") && !full.text.contains("asleep"));
        let rain = |n| async move { Ok(json!({"peak_mm_per_hour":n,"steps":[{"mm_per_hour":n}],"summary":"new time"}).to_string()) };
        let dry = one(&store, &plugin("rain-nl"), 1201, |_, _| rain(0.)).await.unwrap();
        assert!(!picture::changed(&rows[1].facts, &dry.facts));
        let wet = one(&store, &plugin("rain-nl"), 2401, |_, _| rain(0.1)).await.unwrap();
        assert!(picture::changed(&rows[1].facts, &wet.facts));
        let train = one(&store, &plugin("train-ns"), 1201, |_, _| async { Ok(json!({"disruptions":[{}]}).to_string()) })
            .await
            .unwrap();
        assert!(picture::changed(&rows[3].facts, &train.facts));
        rounds::set(
            &store,
            &Rounds {
                readings: Some(Default::default()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(one(&store, &plugin(HOME), 2, unexpected).await.is_none());
        assert!(!build(&rows).text.contains("heating_mode"));
    }
}
