//! A plugin that needs more room than plugins usually get (a bigger
//! download, more memory) says so in its manifest. The box turns it on
//! only with the person's yes to what it asks, gives it no more than
//! that, and takes it back when the person does.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

/// The real Weather component, pointed at a stand-in service whose
/// answers are too big for the usual room.
fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("weather.wasm"), dir.join("weather.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join("weather.json")).unwrap()).unwrap();
    manifest["hosts"] = json!(["{host}"]);
    manifest["settings"] = json!([
        { "name": "host", "label": "Host", "default": "" },
        { "name": "geocode_url", "label": "Geocoding", "default": "" },
        { "name": "forecast_url", "label": "Forecast", "default": "" },
    ]);
    manifest["room"] = json!({ "download_mb": 12, "memory_mb": 128 });
    std::fs::write(dir.join("weather.json"), manifest.to_string()).unwrap();
    dir.to_str().unwrap().to_string()
}

/// A weather service whose place search answers with nine megabytes.
async fn service() -> std::net::SocketAddr {
    let app = Router::new()
        .route(
            "/geo",
            get(|| async {
                let padding = "x".repeat(9 << 20);
                Json(json!({ "results": [{ "name": "Utrecht", "admin1": "Utrecht", "country": "Netherlands", "latitude": 52.0908, "longitude": 5.1222, "padding": padding }] }))
            }),
        )
        .route(
            "/forecast",
            get(|| async {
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

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_gets_more_room_only_with_the_persons_yes() {
    let dir = tempfile::tempdir().unwrap();
    let addr = service().await;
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
    let grants = json!({ "grants": [{ "type": "plugin:weather", "access": "read" }] });
    let (status, _) = phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await;
    assert_eq!(status, 200);

    // The app is told what the plugin asks for.
    let plugins: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let weather = plugins.iter().find(|p| p.id == "weather").unwrap();
    assert_eq!((weather.room.download_mb, weather.room.memory_mb, weather.room.keep_mb), (12, 128, 0));
    assert!(weather.asks().is_more());

    // Without the person's yes it is not turned on, and the box says what it wants.
    let settings = json!({ "host": addr.to_string(), "geocode_url": format!("http://{addr}/geo"), "forecast_url": format!("http://{addr}/forecast") });
    let (status, said) = phone
        .send("POST", "/v1/sources", Some(json!({ "connector": "weather", "name": "", "settings": settings })))
        .await;
    let said = said["error"].as_str().unwrap().to_string();
    assert_eq!(status, 400);
    assert!(
        said.contains("needs more room")
            && said.contains("downloads of up to 12 MB at a time")
            && said.contains("up to 128 MB of memory")
            && !said.contains("kept on your box"),
        "{said}"
    );
    // A yes to less than it asks is not a yes.
    let (status, _) = phone
        .send(
            "POST",
            "/v1/sources",
            Some(json!({ "connector": "weather", "name": "", "settings": settings, "room": { "download_mb": 12 } })),
        )
        .await;
    assert_eq!(status, 400);

    // Allowed: it gets what it asked, no more, and the big answer comes through.
    let allow = json!({ "download_mb": 60, "keep_mb": 60, "memory_mb": 128 });
    let source: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "weather", "name": "", "settings": settings, "room": allow }),
        )
        .await;
    assert_eq!((source.room.download_mb, source.room.memory_mb, source.room.keep_mb), (12, 128, 1));
    let ask = json!({ "place": "Utrecht", "days": 1 });
    let answer = agent.call("weather_forecast", ask.clone()).await;
    assert_eq!(answer["place"], "Utrecht, Utrecht, Netherlands");

    // Taken back: it is held to the usual again.
    let (status, _) = phone.send("POST", &format!("/v1/sources/{}", source.id), Some(json!({ "room": {} }))).await;
    assert_eq!(status, 200);
    let said = agent.refused("weather_forecast", ask).await;
    assert!(said.contains("more than this plugin may take in one answer (8 MB)"), "{said}");
}
