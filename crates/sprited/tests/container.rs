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
    }
    let list: NoteList = phone.get("/v1/notes").await;
    assert_eq!(list.notes[0].title, "Written into a container");
}
