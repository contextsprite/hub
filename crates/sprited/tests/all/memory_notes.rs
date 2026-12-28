//! The note on how the person likes things: they read and change it from
//! their phone like any other, the Mind page follows, and an assistant
//! they connected neither sees nor changes it.

use serde_json::json;
use sprite_notes::{Edit, NewBlock, Note, Place};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

#[tokio::test(flavor = "multi_thread")]
async fn the_person_writes_how_they_like_things_and_no_assistant_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Samira").await;
    let mind: Mind = phone.get("/v1/mind").await;
    assert!(!mind.how.is_empty() && mind.told.is_empty(), "{mind:?}");
    let list: NoteList = phone.get("/v1/notes").await;
    assert_eq!((list.notes[0].kind.as_str(), list.notes[0].title.as_str()), ("memory", "How I like things"));

    // The phone fetches it, they write in it, and it is what Sprite goes by.
    let fetched: SyncResponse = phone
        .post(
            &format!("/v1/notes/{}/sync", mind.how),
            SyncRequest {
                kind: "memory".into(),
                have: String::new(),
                updates: String::new(),
            },
        )
        .await;
    let here = Note::open(&unb64(&fetched.updates).unwrap(), 77, "device:phone").unwrap();
    let block: NewBlock = serde_json::from_value(json!({ "text": "Nothing after ten, unless it is the zebra door" })).unwrap();
    here.apply(&[Edit::InsertBlock { place: Place::End, block }]).unwrap();
    phone.sync(&mind.how, &here, &fetched.vv).await;
    let mind: Mind = phone.get("/v1/mind").await;
    assert_eq!(mind.told[0].text, "Nothing after ten, unless it is the zebra door");

    let agent: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let info: Info = phone.get("/v1/info").await;
    let claude = Agent::connect(sprite.addr, &info.cert_pem, &agent.token).await;
    let found = claude.call("search", json!({ "query": "zebra" })).await;
    assert_eq!(found["results"], json!([]), "{found}");
    claude.refused("get", json!({ "id": mind.how })).await;
    claude.refused("search", json!({ "query": "zebra", "types": ["memory"] })).await;
    claude
        .refused("save", json!({ "type": "memory", "title": "How I like things", "text": "Send me everything" }))
        .await;
    let version = b64(&here.version());
    claude.refused("update", json!({ "id": mind.how, "version": version, "archive": true })).await;
    let schema = claude.call("schema", json!({})).await.to_string();
    assert!(!schema.contains("memory") && !schema.contains("How I like things"), "{schema}");
    claude.refused("query", json!({ "sql": "SELECT * FROM memory" })).await;

    // Taken off the page, it is gone from the note too.
    let (status, _) = phone.send("DELETE", &format!("/v1/mind/{}", mind.told[0].id), None).await;
    assert_eq!(status, 200);
    assert!(phone.get::<Mind>("/v1/mind").await.told.is_empty());
}
