//! A plugin fed by the phone: the phone sends where it is and the places
//! the person names, the box keeps them, an assistant the plugin is
//! shared with reads the latest, and a plugin that is not phone-fed takes
//! nothing from a phone.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    for file in ["location.wasm", "location.json", "weather.wasm", "weather.json"] {
        std::fs::copy(from.join(file), dir.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    dir.to_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_feeds_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let env = [("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors")))];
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

    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    assert_eq!((source.name.as_str(), source.state.as_str()), ("Location", "working"));
    let items = format!("/v1/sources/{}/items", source.id);

    // The person names a place; the phone sends two fixes.
    let place = json!({ "kind": "place", "items": [{ "id": "gym", "title": "Gym", "fields": { "lat": 52.01, "lon": 5.02, "radius_m": 150 } }] });
    let (status, _) = phone.send("POST", &items, Some(place)).await;
    assert_eq!(status, 200);
    let fixes = json!({ "kind": "location", "items": [
        { "id": "fix-1000", "at": 1000, "title": "52.000, 5.000", "fields": { "lat": 52.0, "lon": 5.0, "accuracy_m": 30 } },
        { "id": "fix-2000", "at": 2000, "title": "Arrived at Gym", "text": "Gym", "fields": { "lat": 52.01, "lon": 5.02, "accuracy_m": 12, "place": "Gym", "arrived": "Gym" } },
    ] });
    let (status, said) = phone.send("POST", &items, Some(fixes.clone())).await;
    assert_eq!((status, said["changed"].as_u64()), (200, Some(2)));
    // Sent again after a lost answer: nothing doubles.
    let (_, said) = phone.send("POST", &items, Some(fixes)).await;
    assert_eq!(said["changed"], 0);
    let seen: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
    assert_eq!(seen.items, 3);

    // The phone reads the places back, to show them.
    let places: Vec<FedItem> = phone.get(&format!("{items}?kind=place")).await;
    assert_eq!(
        (places.len(), places[0].title.as_str(), places[0].fields["radius_m"].as_u64()),
        (1, "Gym", Some(150))
    );

    // An assistant sees none of it until the plugin is shared, then the latest first.
    let said = agent.refused("search", json!({ "types": ["location"] })).await;
    assert!(said.contains("no `location`"), "{said}");
    let grants = json!({ "grants": [{ "type": "plugin:location", "access": "read" }] });
    assert_eq!(phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await.0, 200);
    let latest = agent.call("search", json!({ "types": ["location"], "limit": 1 })).await;
    assert_eq!(latest["results"][0]["title"], "Arrived at Gym");
    let fix = agent.call("get", json!({ "id": latest["results"][0]["id"] })).await;
    assert_eq!((fix["place"].as_str(), fix["lat"].as_f64()), (Some("Gym"), Some(52.01)));
    let named = agent.call("search", json!({ "types": ["place"] })).await;
    assert_eq!(named["results"][0]["title"], "Gym");

    // The place is renamed away: keeping no ids drops it.
    let (status, _) = phone.send("POST", &items, Some(json!({ "kind": "place", "keep": [] }))).await;
    assert_eq!(status, 200);
    let places: Vec<FedItem> = phone.get(&format!("{items}?kind=place")).await;
    assert!(places.is_empty());

    // Only what the manifest lets a phone feed: not another type, not another plugin, not while off.
    let (status, _) = phone.send("POST", &items, Some(json!({ "kind": "email", "items": [] }))).await;
    assert_eq!(status, 403);
    let weather: SourceInfo = phone.post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": {} })).await;
    let (status, _) = phone
        .send(
            "POST",
            &format!("/v1/sources/{}/items", weather.id),
            Some(json!({ "kind": "location", "items": [] })),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(
        phone
            .send("POST", &format!("/v1/sources/{}", source.id), Some(json!({ "paused": true })))
            .await
            .0,
        200
    );
    let (status, _): (u16, Value) = phone.send("POST", &items, Some(json!({ "kind": "location", "items": [] }))).await;
    assert_eq!(status, 409);
}
