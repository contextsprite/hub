//! Health, fed by the phone: the box takes it, the person's own app reads
//! it back, and an assistant reads nothing of it whatever it is granted,
//! until the person shares a part; then that part and no more.

use serde_json::json;
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

#[tokio::test(flavor = "multi_thread")]
async fn health_is_read_only_where_the_person_shares_it() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, &dir.path().join("data")).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    // Granted everything there is to grant, by plugin and by type.
    let grant = |kind: &str| Grant {
        kind: kind.into(),
        access: "read".into(),
    };
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: ["plugin:health", "health_activity", "health_heart", "sleep"].map(grant).to_vec(),
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;

    // The box has the plugin itself: nothing to install.
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "health", "name": "", "settings": {} })).await;
    assert_eq!((source.name.as_str(), source.state.as_str()), ("Health", "working"));
    let items = format!("/v1/sources/{}/items", source.id);
    let day = |steps: u64| json!({ "kind": "health_activity", "items": [{ "id": "2027-01-04", "at": 1000, "title": "4 January", "text": "steps", "fields": { "steps": steps } }] });
    assert_eq!(phone.send("POST", &items, Some(day(4000))).await.0, 200);
    // The day goes on: the same item, with more steps.
    assert_eq!(phone.send("POST", &items, Some(day(9000))).await.0, 200);
    assert_eq!(phone.send("POST", &items, Some(json!({ "kind": "email", "items": [] }))).await.0, 403);
    let days: Vec<FedItem> = phone.get(&format!("{items}?kind=health_activity")).await;
    assert_eq!((days.len(), days[0].fields["steps"].as_u64()), (1, Some(9000)));

    agent.refused("search", json!({ "types": ["health_activity"] })).await;
    agent.refused("query", json!({ "sql": "SELECT steps FROM health_activity" })).await;
    let changes: Changes = phone.get("/v1/changes?since=0").await;
    let id = changes
        .changes
        .iter()
        .find(|c| c.kind == "health_activity")
        .expect("the app is told")
        .id
        .clone();
    let said = agent.refused("get", json!({ "id": id })).await;
    assert!(said.contains("no item with id"), "{said}");
    for (tool, args) in [("schema", json!({})), ("sources", json!({})), ("search", json!({ "query": "steps" }))] {
        let said = agent.call(tool, args).await.to_string().to_lowercase();
        assert!(
            !said.contains("health_activity") && !said.contains("9000") && !said.contains("\"health\""),
            "{tool}: {said}"
        );
    }

    // Of another assistant, given nothing of health.
    let other: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "other".into(),
                grants: vec![grant("note")],
            },
        )
        .await;
    let other = Agent::connect(sprite.addr, &info.cert_pem, &other.token).await;
    let night = json!({ "kind": "sleep", "items": [{ "id": "sleep-2027-01-04", "at": 1000, "title": "Night to 4 January", "text": "", "fields": { "asleep_min": 432 } }] });
    assert_eq!(phone.send("POST", &items, Some(night)).await.0, 200);

    // Sleep is shared, and the steps are not.
    let share = |kinds: serde_json::Value| (format!("/v1/sources/{}", source.id), json!({ "shared": kinds }));
    let (path, body) = share(json!(["sleep"]));
    let now: SourceInfo = phone.post(&path, body).await;
    assert_eq!(now.shared, ["sleep"]);
    let said = agent.call("query", json!({ "sql": "SELECT asleep_min FROM sleep" })).await.to_string();
    assert!(said.contains("432"), "{said}");
    agent.refused("query", json!({ "sql": "SELECT steps FROM health_activity" })).await;
    assert!(!agent.call("schema", json!({})).await.to_string().contains("health_activity"));
    agent.refused("get", json!({ "id": id })).await;
    // Sharing opens it to those the person lets, not to everyone.
    other.refused("query", json!({ "sql": "SELECT asleep_min FROM sleep" })).await;

    // What is not of this source, or not such a source, cannot be shared.
    let (path, body) = share(json!(["email"]));
    assert_eq!(phone.send("POST", &path, Some(body)).await.0, 400);
    // Taken back, it is closed at once.
    let (path, body) = share(json!([]));
    assert_eq!(phone.send("POST", &path, Some(body)).await.0, 200);
    agent.refused("query", json!({ "sql": "SELECT asleep_min FROM sleep" })).await;

    // Removed, all of it goes.
    assert_eq!(phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await.0, 200);
    let left: Vec<SourceInfo> = phone.get("/v1/sources").await;
    assert!(left.is_empty());
}
