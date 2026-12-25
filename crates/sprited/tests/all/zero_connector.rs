//! The zero-connector run (build plan 1.6): a fresh box with no sources is
//! claimed, a phone writes notes, an agent connects over MCP and edits one,
//! both sets of changes merge, and everything survives a restart.
//!
//! This runs on every merge, so no later slice can quietly start to depend
//! on a source.

use serde_json::{Value, json};
use sprite_notes::{BlockKind, Edit, NewBlock, Note, Place};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn para(text: &str) -> Edit {
    Edit::InsertBlock {
        place: Place::End,
        block: NewBlock {
            kind: BlockKind::Paragraph,
            level: 0,
            checked: false,
            text: text.into(),
        },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_box_phone_note_agent_edit_merge_restart() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let addr = sprite.addr;
    let link = sprite.claim_link();
    assert_eq!(link.addr, addr.to_string());

    // ---- claim ----
    let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
    let wrong = ClaimRequest {
        code: "AAAA-AAAA".into(),
        person_name: "x".into(),
        device_name: "x".into(),
        device_key: DeviceKey::generate().public_b64(),
        person_key: String::new(),
    };
    let resp = probe.post(format!("https://{addr}/v1/claim")).json(&wrong).send().await.unwrap();
    assert_eq!(resp.status(), 403, "a wrong code is refused");

    let phone = Phone::claim(addr, &link, "Samira").await;
    assert!(!dir.path().join("claim.txt").exists(), "the claim code is deleted once used");
    let info: Info = probe.get(format!("https://{addr}/v1/info")).send().await.unwrap().json().await.unwrap();
    assert!(info.claimed);
    let again = ClaimRequest {
        code: link.code.clone(),
        ..wrong.clone()
    };
    assert_eq!(
        probe.post(format!("https://{addr}/v1/claim")).json(&again).send().await.unwrap().status(),
        409,
        "a claimed box ignores claims"
    );

    // An unsigned request, and one signed by an unknown device, get nothing.
    assert_eq!(phone.http.get(format!("{}/v1/notes", phone.base)).send().await.unwrap().status(), 401);
    let stranger = Phone {
        key: DeviceKey::generate(),
        http: phone.http.clone(),
        base: phone.base.clone(),
        device_id: phone.device_id.clone(),
        person_id: String::new(),
        data_key: String::new(),
        household_key: String::new(),
        lease_keys: Vec::new(),
    };
    assert_eq!(stranger.send("GET", "/v1/notes", None).await.0, 401);

    let status: Status = phone.get("/v1/status").await;
    assert_eq!(
        (status.state, status.person_name.as_str(), status.role.as_str()),
        (BoxState::Ready, "Samira", "admin")
    );

    // ---- the phone writes a quick note ----
    let note_id = new_id("n");
    let on_phone = Note::new(u64::from_le_bytes(random_bytes()), &format!("device:{}", phone.device_id)).unwrap();
    let ids = on_phone.apply(&[para("Buy milk"), para("Call the plumber about the boiler")]).unwrap();
    let synced = phone.sync(&note_id, &on_phone, "").await;
    let list: NoteList = phone.get("/v1/notes").await;
    assert_eq!(list.notes.len(), 1);
    assert_eq!(list.notes[0].title, "Buy milk");
    assert_eq!(list.notes[0].vv, synced.vv);

    // ---- an agent connects over MCP ----
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let agent = Agent::connect(addr, &info.cert_pem, &created.token).await;
    let tools: Vec<String> = agent.client.list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect();
    assert_eq!(
        tools,
        [
            "schema",
            "search",
            "get",
            "save",
            "update",
            "query",
            "table_define",
            "table_put",
            "sources",
            "refresh",
            "send_email",
            "workflows",
            "workflow_propose",
            "use_tool",
            "request_status"
        ]
    );

    let schema = agent.call("schema", json!({})).await;
    let types: Vec<&str> = schema["types"].as_array().unwrap().iter().map(|t| t["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        ["note", "task", "list_item", "reminder", "chore", "goal"],
        "only types this person has; no mail, money or health"
    );
    assert_eq!(schema["types"][0]["count"], 1);

    let found = agent.call("search", json!({ "query": "plumb" })).await;
    assert_eq!(found["results"][0]["id"], note_id.as_str());
    let read = agent.call("get", json!({ "id": note_id })).await;
    assert_eq!(read["blocks"][1]["text"], "Call the plumber about the boiler");
    assert_eq!(read["blocks"][1]["id"], ids[1].as_str());

    // ---- both edit: the phone offline, the agent from what it read ----
    on_phone
        .apply(&[Edit::InsertText {
            block: ids[0].clone(),
            offset: 8,
            text: " and eggs".into(),
        }])
        .unwrap();
    let updated = agent
        .call(
            "update",
            json!({
                "id": note_id,
                "version": read["version"],
                "edits": [
                    { "op": "replace_text", "block": ids[1], "find": "plumber", "replace": "plumber (020 555 0100)" },
                    { "op": "insert_block", "at": { "after": ids[1] }, "kind": "task", "text": "Ask for a quote" }
                ]
            }),
        )
        .await;
    assert_eq!(updated["new_blocks"].as_array().unwrap().len(), 1);

    // The phone hears about the agent's change on the feed, then syncs.
    let feed: Changes = phone.get(&format!("/v1/changes?since={}&wait=5", list.seq)).await;
    assert!(feed.changes.iter().any(|c| c.id == note_id && c.by == "agent:claude"), "{feed:?}");
    phone.sync(&note_id, &on_phone, &synced.vv).await;

    let merged = "Buy milk and eggs\n\nCall the plumber (020 555 0100) about the boiler\n\n- [ ] Ask for a quote";
    assert_eq!(on_phone.to_markdown(), merged, "the phone shows both changes");
    let on_box = agent.call("get", json!({ "id": note_id })).await;
    assert_eq!(on_box["markdown"], merged, "and so does the box");
    let writers: Vec<&str> = on_box["writers"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(
        writers.contains(&"agent:claude") && writers.iter().any(|w| w.starts_with("device:")),
        "{writers:?}"
    );

    // An edit based on a version the box never gave out is refused whole.
    let said = agent
        .refused(
            "update",
            json!({ "id": note_id, "version": "AAAA", "edits": [{ "op": "set_title", "title": "x" }] }),
        )
        .await;
    assert!(said.contains("version"), "{said}");
    let said = agent
        .refused(
            "update",
            json!({ "id": note_id, "version": on_box["version"], "edits": [{ "op": "set_checked", "block": "nope", "checked": true }] }),
        )
        .await;
    assert!(said.contains("no block"), "{said}");

    // ---- the agent saves a task; the phone picks it up ----
    let saved = agent
        .call(
            "save",
            json!({ "type": "task", "title": "Renew passport", "text": "- [ ] photos\n- [ ] form", "fields": { "due_at": "2027-01-15" } }),
        )
        .await;
    let task_id = saved["id"].as_str().unwrap().to_string();
    let fetched = Note::new(u64::from_le_bytes(random_bytes()), &format!("device:{}", phone.device_id)).unwrap();
    phone.sync(&task_id, &fetched, "").await;
    assert_eq!(fetched.title(), "Renew passport");
    assert_eq!(fetched.blocks().len(), 2);
    assert_eq!(fetched.fields(), [("due_at".to_string(), "2027-01-15".to_string())]);
    let schema = agent.call("schema", json!({})).await;
    assert_eq!(schema["types"][1]["count"], 1);

    // ---- grants: a read-only agent can't write, and sees only its types ----
    let reader: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "reader".into(),
                grants: vec![Grant {
                    kind: "note".into(),
                    access: "read".into(),
                }],
            },
        )
        .await;
    let reader_agent = Agent::connect(addr, &info.cert_pem, &reader.token).await;
    let schema = reader_agent.call("schema", json!({})).await;
    assert_eq!(schema["types"].as_array().unwrap().len(), 1);
    assert!(
        reader_agent
            .refused("save", json!({ "type": "note", "text": "x" }))
            .await
            .contains("may not write")
    );
    assert!(
        reader_agent.refused("get", json!({ "id": task_id })).await.contains("no item"),
        "a task is invisible to it"
    );
    assert!(
        reader_agent
            .refused("update", json!({ "id": note_id, "version": on_box["version"], "archive": true }))
            .await
            .contains("not change")
    );
    assert_eq!(
        reader_agent.call("search", json!({ "query": "" })).await["results"].as_array().unwrap().len(),
        1
    );

    // A token the box doesn't know gets no MCP at all.
    let resp = phone
        .http
        .post(format!("{}/mcp", phone.base))
        .header("authorization", "Bearer sprite_nope")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // ---- the access log shows every agent call ----
    let log: Vec<AccessEntry> = phone.get("/v1/access_log?limit=50").await;
    assert!(log.iter().any(|e| e.agent == "claude" && e.tool == "update" && e.ok));
    assert!(log.iter().any(|e| e.agent == "claude" && e.tool == "update" && !e.ok));
    assert!(log.iter().any(|e| e.agent == "reader" && e.tool == "save" && !e.ok));

    // ---- restart: locked until the phone sends the key back ----
    drop(agent);
    drop(reader_agent);
    sprite.stop();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let addr = sprite.addr;
    let phone = Phone {
        http: pinned_client(addr, &info.cert_pem),
        base: format!("https://{TLS_NAME}:{}", addr.port()),
        ..phone
    };
    let status: Status = phone.get("/v1/status").await;
    assert_eq!(
        (status.state, status.person_name.as_str()),
        (BoxState::Locked, ""),
        "a locked box says nothing about what it holds"
    );
    let (code, body) = phone.send("GET", "/v1/notes", None).await;
    assert_eq!((code, body), (423, json!({ "state": "locked" })));

    let agent = Agent::connect(addr, &info.cert_pem, &created.token).await;
    assert_eq!(
        agent.client.list_all_tools().await.unwrap().len(),
        15,
        "the tool list stays the same while locked"
    );
    assert_eq!(agent.refused("get", json!({ "id": note_id })).await, sprited::mcp::LOCKED);

    let (code, _) = phone.send("POST", "/v1/unlock", Some(json!({ "data_key": b64(&[7u8; 32]) }))).await;
    assert_eq!(code, 403, "a wrong key opens nothing");
    let _: Locked = phone
        .post(
            "/v1/unlock",
            UnlockRequest {
                data_key: phone.data_key.clone(),
                household_key: Some(phone.household_key.clone()),
            },
        )
        .await;

    let after = agent.call("get", json!({ "id": note_id })).await;
    assert_eq!(after["markdown"], merged, "notes survive a restart");
    let list: NoteList = phone.get("/v1/notes").await;
    assert_eq!(list.notes.len(), 2);

    // The phone's copy still syncs cleanly with the reopened box.
    on_phone.apply(&[para("Book the dentist")]).unwrap();
    let vv = list.notes.iter().find(|n| n.id == note_id).unwrap().vv.clone();
    phone.sync(&note_id, &on_phone, &vv).await;
    assert!(
        agent.call("get", json!({ "id": note_id })).await["markdown"]
            .as_str()
            .unwrap()
            .ends_with("Book the dentist")
    );

    // "Lock now" from the phone.
    let _: Locked = phone.post("/v1/lock", json!({})).await;
    assert_eq!(phone.send("GET", "/v1/notes", None).await.0, 423);
    // Locked, the box does not look by itself, and says that is why.
    let (code, why) = phone.send("GET", "/v1/rounds", None).await;
    assert_eq!((code, why["state"].as_str(), why["reason"].as_str()), (423, Some("locked"), Some("locked")));
    assert!(why["reason_text"].as_str().unwrap().starts_with("The data on this box is locked"), "{why}");

    // Nothing readable is on disk: the database is not SQLite to anyone
    // without the key, and no note text appears in any file.
    sprite.stop();
    let db = std::fs::read(dir.path().join("people").join(format!("{}.db", phone.person_id))).unwrap();
    assert_ne!(&db[..15], b"SQLite format 3");
    for entry in walk(dir.path()) {
        let bytes = std::fs::read(&entry).unwrap();
        for secret in ["plumber", "Samira", "passport"] {
            assert!(!contains(&bytes, secret.as_bytes()), "{secret:?} is readable in {}", entry.display());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn five_wrong_codes_pause_claiming() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
    let url = format!("https://{}/v1/claim", sprite.addr);
    let mut req = ClaimRequest {
        code: "AAAA-AAAA".into(),
        person_name: "x".into(),
        device_name: "x".into(),
        device_key: DeviceKey::generate().public_b64(),
        person_key: String::new(),
    };
    for _ in 0..5 {
        assert_eq!(probe.post(&url).json(&req).send().await.unwrap().status(), 403);
    }
    // Even the right code waits now.
    req.code = sprite.claim_link().code;
    assert_eq!(probe.post(&url).json(&req).send().await.unwrap().status(), 429);
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        // What holds data is folders and files; the console's socket holds none.
        if path.is_dir() {
            out.extend(walk(&path))
        } else if path.is_file() {
            out.push(path)
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}
