//! A plugin that only answers when asked: Weather makes web requests
//! through the box and offers a tool to assistants. The tool shows up only
//! once the person has turned the plugin on and shared it, the box refuses
//! hosts the manifest does not name, and every call lands in the access log.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::RawQuery, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

/// The real component, with a manifest that lets the test say where the
/// weather service is. The shipped manifest names open-meteo.com only.
fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("weather.wasm"), dir.join("weather.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join("weather.json")).unwrap()).unwrap();
    assert_eq!(manifest["runs"], false);
    manifest["hosts"] = json!(["{host}"]);
    manifest["settings"] = json!([
        { "name": "host", "label": "Host", "kind": "text" },
        { "name": "geocode_url", "label": "Geocoding", "kind": "text" },
        { "name": "forecast_url", "label": "Forecast", "kind": "text" },
    ]);
    std::fs::write(dir.join("weather.json"), manifest.to_string()).unwrap();
    dir.to_str().unwrap().to_string()
}

/// A stand-in for the weather service that remembers what it was asked.
async fn service(asked: Arc<Mutex<Vec<String>>>) -> std::net::SocketAddr {
    let (a, b) = (asked.clone(), asked);
    let app = Router::new()
        .route(
            "/geo",
            get(move |RawQuery(q): RawQuery| async move {
                a.lock().unwrap().push(format!("geo?{}", q.unwrap_or_default()));
                Json(json!({ "results": [{ "name": "Utrecht", "admin1": "Utrecht", "country": "Netherlands", "latitude": 52.0908, "longitude": 5.1222 }] }))
            }),
        )
        .route(
            "/forecast",
            get(move |RawQuery(q): RawQuery| async move {
                b.lock().unwrap().push(format!("forecast?{}", q.unwrap_or_default()));
                Json(json!({
                    "current": { "time": "2030-01-05T09:00", "temperature_2m": 4.5, "apparent_temperature": 1.0, "weather_code": 61, "precipitation": 0.4, "wind_speed_10m": 18.0 },
                    "daily": {
                        "time": ["2030-01-05"], "weather_code": [3], "temperature_2m_max": [6.0], "temperature_2m_min": [1.5],
                        "precipitation_probability_max": [70], "precipitation_sum": [2.1], "wind_speed_10m_max": [25.0],
                        "sunrise": ["2030-01-05T08:45"], "sunset": ["2030-01-05T16:44"]
                    }
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn grants(weather: bool) -> Value {
    let mut grants: Vec<Value> = vec![json!({ "type": "note", "access": "write" })];
    if weather {
        grants.push(json!({ "type": "plugin:weather", "access": "read" }));
    }
    json!({ "grants": grants })
}

#[tokio::test(flavor = "multi_thread")]
async fn weather_answers_once_turned_on_and_shared() {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let addr = service(asked.clone()).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let names = async || -> Vec<String> { agent.client.list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect() };
    let ask = json!({ "place": "Utrecht, Netherlands", "days": 1 });

    // Not turned on: no such tool.
    assert!(!names().await.contains(&"weather_forecast".to_string()));
    assert!(
        agent
            .client
            .call_tool(rmcp::model::CallToolRequestParams::new("weather_forecast"))
            .await
            .is_err()
    );

    // Turned on, with the stand-in as its service. It has nothing to run, so it is ready at once.
    let settings = json!({ "host": addr.to_string(), "geocode_url": format!("http://{addr}/geo"), "forecast_url": format!("http://{addr}/forecast") });
    let source: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": settings }))
        .await;
    assert_eq!((source.name.as_str(), source.state.as_str()), ("Weather", "working"));
    let (status, _) = phone
        .send("POST", "/v1/sources", Some(json!({ "connector": "weather", "name": "", "settings": settings })))
        .await;
    assert_ne!(status, 200, "a plugin without accounts is set up once");

    // On, but not shared with this assistant: still no tool.
    assert!(!names().await.contains(&"weather_forecast".to_string()));

    // Shared: the tool is listed, and the connector answers through the box.
    let (status, _) = phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants(true))).await;
    assert_eq!(status, 200);
    assert!(names().await.contains(&"weather_forecast".to_string()));
    let answer = agent.call("weather_forecast", ask.clone()).await;
    assert_eq!(answer["place"], "Utrecht, Utrecht, Netherlands");
    assert_eq!(answer["now"]["conditions"], "light rain");
    assert_eq!(answer["days"][0]["sunset"], "16:44");
    let seen = asked.lock().unwrap().clone();
    assert!(seen[0].starts_with("geo?name=Utrecht&"), "only the bare place name is sent: {seen:?}");
    assert!(seen[1].contains("latitude=52.09&longitude=5.12"), "the position is rounded: {seen:?}");
    let schema = agent.call("schema", json!({})).await;
    assert_eq!(schema["tools_from_sources"][0]["tool"], "weather_forecast");

    // The call is in the access log.
    let log: Vec<AccessEntry> = phone.get("/v1/access_log").await;
    assert!(log.iter().any(|e| e.tool == "weather_forecast" && e.ok), "{log:?}");

    // A host the manifest does not name is refused by the box, not the plugin.
    let source_id = source.id.clone();
    let (status, _) = phone.send("DELETE", &format!("/v1/sources/{source_id}"), None).await;
    assert_eq!(status, 200);
    assert!(!names().await.contains(&"weather_forecast".to_string()), "removed, the tool is gone");
    let elsewhere = json!({ "host": "127.0.0.1:9", "geocode_url": format!("http://{addr}/geo"), "forecast_url": format!("http://{addr}/forecast") });
    let _: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": elsewhere }))
        .await;
    let said = agent.refused("weather_forecast", ask.clone()).await;
    assert!(said.contains("not allowed to reach"), "{said}");

    // Switched off: the tool goes away again.
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    let (status, _) = phone
        .send("POST", &format!("/v1/sources/{}", sources[0].id), Some(json!({ "paused": true })))
        .await;
    assert_eq!(status, 200);
    assert!(!names().await.contains(&"weather_forecast".to_string()));
}
