//! A box is copied to cloud storage, lost, and brought back on a new one.

use std::time::Duration;

use serde_json::{Value, json};
use sprite_notes::{BlockKind, Edit, NewBlock, Place};
use sprite_proto::backup::*;
use sprite_proto::*;
use sprite_testkit::cloud::cloud;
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

async fn settled(phone: &Phone) -> BackupInfo {
    for _ in 0..200 {
        let info: BackupInfo = phone.get("/v1/backup").await;
        if !info.running && (info.last_ok > 0 || !info.error.is_empty()) {
            return info;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the backup did not end");
}

async fn cert_of(addr: std::net::SocketAddr) -> String {
    let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
    let info: Info = probe.get(format!("https://{addr}/v1/info")).send().await.unwrap().json().await.unwrap();
    info.cert_pem
}

async fn restore(addr: std::net::SocketAddr, req: &RestoreRequest) -> (u16, Value) {
    let http = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
    let resp = http.post(format!("https://{addr}/v1/restore")).json(req).send().await.unwrap();
    (resp.status().as_u16(), resp.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_box_comes_back_on_a_new_one() {
    let cloud = cloud().await;
    let env = [("SPRITE_TEST_BACKUP_URL", cloud.lock().unwrap().url.clone())];
    let (old_dir, new_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let old = BoxProc::start_with(SPRITED, old_dir.path(), &env).await;
    let cert_pem = cert_of(old.addr).await;
    let phone = Phone::claim(old.addr, &old.claim_link(), "Samira").await;
    let code: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    let tablet = Phone::join(old.addr, &code.code, "Tablet").await.unwrap();

    let note = sprite_notes::Note::new(1, "device:x").unwrap();
    note.apply(&[para("The spare key is with Noor")]).unwrap();
    phone.sync("n1", &note, "").await;
    let own = old_dir.path().join("own/mine");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("plugin.json"), "{}").unwrap();

    // ---- switching on ----
    assert!(!phone.get::<BackupInfo>("/v1/backup").await.on);
    let set = |id: &str, key: &str| Some(json!({ "key_id": id, "key": key }));
    let (status, said) = phone.send("PUT", "/v1/backup", set("one", "wrong")).await;
    assert_eq!((status, said["error"].as_str().unwrap()), (400, "Backblaze does not accept this key"));
    let (status, said) = phone.send("PUT", "/v1/backup", set("all", "secret")).await;
    assert!(status == 400 && said["error"].as_str().unwrap().contains("not for one bucket"), "{said}");
    assert!(!phone.get::<BackupInfo>("/v1/backup").await.on);

    cloud.lock().unwrap().busy = true;
    let (status, said) = phone.send("PUT", "/v1/backup", set(" one ", "secret\n")).await;
    assert_eq!(status, 200, "{said}");
    let started: BackupStarted = serde_json::from_value(said).unwrap();
    let info = settled(&phone).await;
    assert_eq!((info.bucket.as_str(), info.copies, info.error.as_str()), ("sprite-copies", 1, ""));
    assert!(info.checked > 0 && info.last_size > 0, "the first is fetched back and opened: {info:?}");

    // What is kept there says nothing to who keeps it.
    {
        let c = cloud.lock().unwrap();
        let (name, (_, body)) = c.files.first_key_value().unwrap();
        assert!(name.starts_with("sprite/box_") && !name.contains("Samira"));
        for word in ["Samira", "Noor", "SQLite format", "PRIVATE KEY", "manifest"] {
            assert!(!body.windows(word.len()).any(|w| w == word.as_bytes()), "{word}");
        }
    }
    assert!(!old_dir.path().join("backup.tmp").exists());

    // ---- another day's, with more in it ----
    note.apply(&[para("The meter is behind the coats")]).unwrap();
    phone.sync("n1", &note, "").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let _: BackupInfo = phone.post("/v1/backup", json!({})).await;
    let mut again = settled(&phone).await;
    for _ in 0..100 {
        if again.last_ok > info.last_ok {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        again = settled(&phone).await;
    }
    assert!(again.last_ok > info.last_ok && again.copies == 1, "one for each day: {again:?}");
    assert_eq!(cloud.lock().unwrap().files.len(), 1);

    // ---- the box is lost ----
    old.stop();
    let socket = test_listener();
    let new = BoxProc::start_init(SPRITED, new_dir.path(), &socket, &env).await;
    let key = DeviceKey::generate();
    let req = RestoreRequest {
        code: new.claim_link().code,
        recovery_code: started.recovery_code.to_lowercase(),
        from: BackupSet {
            key_id: "one".into(),
            key: "secret".into(),
        },
        device_name: "New phone".into(),
        device_key: key.public_b64(),
        confirms: true,
        have: false,
    };
    let but = |change: &dyn Fn(&mut RestoreRequest)| {
        let mut req = req.clone();
        change(&mut req);
        req
    };
    let (status, _) = restore(new.addr, &but(&|r| r.code = "AAAA-AAAA".into())).await;
    assert_eq!(status, 403, "not without the new box's own code");
    let (status, said) = restore(new.addr, &but(&|r| r.recovery_code = recovery_code())).await;
    assert!(
        status == 400 && said["error"].as_str().unwrap().contains("made with this recovery code"),
        "{said}"
    );
    let (status, _) = restore(new.addr, &but(&|r| r.recovery_code = "ABCD".into())).await;
    assert_eq!(status, 400);
    assert!(!new_dir.path().join("restore.next").exists());

    // The connection to the cloud breaks twice on the way, and the phone
    // goes out of reach while the box is at it: neither stops it.
    {
        let mut c = cloud.lock().unwrap();
        (c.cut, c.slow) = (2, Duration::from_millis(300));
        c.from.clear();
    }
    let gone = tokio::time::timeout(Duration::from_millis(100), restore(new.addr, &req)).await;
    assert!(gone.is_err(), "the phone left before the answer");
    let (status, said) = restore(new.addr, &but(&|r| r.device_key = DeviceKey::generate().public_b64())).await;
    assert!(
        status == 400 && said["error"].as_str().unwrap().contains("restored already"),
        "another cannot come between: {said}"
    );
    let (status, said) = restore(new.addr, &req).await;
    assert_eq!(status, 200, "{said}");
    {
        let from = cloud.lock().unwrap().from.clone();
        assert!(
            from.len() == 3 && from[0] == 0 && 0 < from[1] && from[1] < from[2],
            "it goes on where it was: {from:?}"
        );
    }
    // An answer lost on its way can be had again, until the phone has it.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let (status, again_said) = restore(new.addr, &req).await;
    assert_eq!((status, &again_said), (200, &said), "the box waits for the phone");
    assert_eq!(restore(new.addr, &but(&|r| r.have = true)).await.0, 200);
    let done: RestoreResponse = serde_json::from_value(said).unwrap();
    assert_eq!((&done.cert_pem, done.made_at), (&cert_pem, again.last_ok));
    let me = Phone::with(new.addr, &cert_pem, key, &done.claim);
    let mut state = None;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        state = me.try_send("GET", "/v1/status", None).await.filter(|(code, _)| *code == 200);
        if state.is_some() {
            break;
        }
    }
    let status: Status = serde_json::from_value(state.expect("the box is back").1).unwrap();
    assert_eq!(
        (status.state, status.person_name.as_str(), status.role.as_str()),
        (BoxState::Ready, "Samira", "admin")
    );
    assert_eq!(status.box_id, done.claim.box_id);

    // Everything is there, and the other device goes on as it was.
    let copy = sprite_notes::Note::new(2, "device:y").unwrap();
    me.sync("n1", &copy, "").await;
    let lines: Vec<String> = copy.blocks().into_iter().map(|b| b.text).collect();
    assert_eq!(lines, ["The spare key is with Noor", "The meter is behind the coats"]);
    let tablet = tablet.at(new.addr, &cert_pem);
    let names: Vec<String> = tablet.get::<Vec<DeviceInfo>>("/v1/devices").await.into_iter().map(|d| d.name).collect();
    assert!(names.contains(&"New phone".to_string()) && names.contains(&"Tablet".to_string()), "{names:?}");
    assert!(new_dir.path().join("own/mine/plugin.json").exists());
    assert!(!new_dir.path().join("restore.next").exists() && !new_dir.path().join("claim.txt").exists());
    // It makes backups again, under the same code, and cannot be filled twice.
    assert!(me.get::<BackupInfo>("/v1/backup").await.on);
    assert_eq!(restore(new.addr, &req).await.0, 409);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_does_not_open_is_told() {
    let cloud = cloud().await;
    let env = [("SPRITE_TEST_BACKUP_URL", cloud.lock().unwrap().url.clone())];
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start_with(SPRITED, dir.path(), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Samira").await;
    cloud.lock().unwrap().spoil = true;
    let (status, _) = phone.send("PUT", "/v1/backup", Some(json!({ "key_id": "one", "key": "secret" }))).await;
    assert_eq!(status, 200);
    let info = settled(&phone).await;
    assert!(info.error.contains("damaged") && info.checked == 0, "{info:?}");
    let notices: Value = phone.get("/v1/notices").await;
    assert!(notices.to_string().contains("A backup could not be opened"), "{notices}");

    let (_, off) = phone.send("DELETE", "/v1/backup", None).await;
    assert_eq!(off["on"], false);
    assert_eq!(cloud.lock().unwrap().files.len(), 1, "what was made stays");
}
