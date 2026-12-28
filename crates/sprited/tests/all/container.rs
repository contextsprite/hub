//! Claims a box that is already running, such as a fresh container.
//! Run by `deploy/smoke.sh`; skipped in a plain `cargo test`.

use sprite_proto::*;
use sprite_testkit::*;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a running box: see deploy/smoke.sh"]
async fn a_fresh_container_is_claimed_and_keeps_a_note_across_a_restart() {
    let link = ClaimLink::parse(&std::env::var("SPRITE_SMOKE_LINK").expect("SPRITE_SMOKE_LINK")).unwrap();
    let addr: std::net::SocketAddr = link.addr.parse().unwrap();
    wait_until_up(addr).await;
    let phone = Phone::claim(addr, &link, "Smoke").await;
    let status: Status = phone.get("/v1/status").await;
    assert_eq!(status.state, BoxState::Ready);

    let note = sprite_notes::Note::from_markdown(7, "device:smoke", "", "Written into a container").unwrap();
    phone.sync("n_smoke", &note, "").await;

    // The image carries no plugins. The box installs mail from the real
    // index and its release, into its data volume, and mail runs in there:
    // with a read-only root, no capabilities and no shell, the component
    // compiles, starts, and reports in words that its server cannot be reached.
    let connectors: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(connectors.iter().all(|c| c.id == "health"), "{connectors:?}");
    let list: PluginList = phone.get("/v1/plugins").await;
    assert_eq!(list.problem, "");
    assert!(
        list.plugins.iter().any(|p| p.id == "mail" && p.installed.is_empty() && !p.available.is_empty()),
        "{list:?}"
    );
    let (code, got) = phone.send("POST", "/v1/plugins/mail", Some(serde_json::json!({}))).await;
    assert_eq!(code, 200, "{got}");
    let settings = serde_json::json!({ "user": "smoke@example.org", "password": "none", "imap_host": "127.0.0.1", "imap_port": "1", "smtp_host": "127.0.0.1", "smtp_port": "1" });
    let source: SourceInfo = phone
        .post("/v1/sources", serde_json::json!({ "connector": "mail", "settings": settings }))
        .await;
    let mut seen = source.clone();
    for _ in 0..300 {
        seen = phone.get(&format!("/v1/sources/{}", source.id)).await;
        if seen.state == "trouble" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(seen.error.starts_with("could not connect to 127.0.0.1:1"), "{seen:?}");
    assert_eq!(
        phone.send("DELETE", &format!("/v1/sources/{}", source.id), Some(serde_json::json!({}))).await.0,
        200
    );

    // The script restarts the container when this file appears, then the
    // box must come back locked and give the note back once unlocked.
    if let Ok(flag) = std::env::var("SPRITE_SMOKE_RESTART") {
        std::fs::write(&flag, "restart").unwrap();
        while std::path::Path::new(&flag).exists() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        wait_until_up(addr).await;
        let (code, _) = phone.send("GET", "/v1/notes", None).await;
        assert_eq!(code, 423, "a restarted box holds no key");
        let (code, body) = phone
            .send(
                "POST",
                "/v1/unlock",
                Some(serde_json::json!({ "data_key": phone.data_key, "household_key": phone.household_key })),
            )
            .await;
        assert_eq!(code, 200, "{body}");
        let kept: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
        assert_eq!(
            kept.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["health", "mail"],
            "an installed plugin outlives a restart"
        );
    }
    let list: NoteList = phone.get("/v1/notes").await;
    assert_eq!(list.notes[0].title, "Written into a container");
}
