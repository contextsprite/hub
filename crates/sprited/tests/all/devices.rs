//! One person's Sprite on several devices: a second device joins with a
//! code made on the first, or through the person key a synced keychain
//! carries; the box hands it the keys once; either device opens the box
//! after a restart; a device that is taken off can do nothing more.

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

async fn claimed(dir: &std::path::Path) -> (BoxProc, Phone, Info) {
    let sprite = BoxProc::start(SPRITED, dir).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    (sprite, phone, info)
}

fn names(devices: &[DeviceInfo]) -> Vec<(&str, &str)> {
    devices.iter().map(|d| (d.name.as_str(), d.how.as_str())).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_device_joins_with_a_code_and_is_taken_off_again() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone, _) = claimed(dir.path()).await;

    // The phone asks for a code; the desktop has it typed in with the address.
    let made: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    assert_eq!(made.code.len(), 14, "{}", made.code);
    let link = JoinLink::parse(&made.link).unwrap();
    assert_eq!((link.code.as_str(), link.addr), (made.code.as_str(), sprite.addr.to_string()));

    let desktop = Phone::join(sprite.addr, &made.code.to_lowercase(), "Desk").await.expect("the code lets it in");
    assert_eq!(desktop.person_id, phone.person_id);
    assert_eq!(
        (&desktop.data_key, &desktop.household_key),
        (&phone.data_key, &phone.household_key),
        "the box hands over the keys"
    );
    let status: Status = desktop.get("/v1/status").await;
    assert_eq!((status.state, status.person_name.as_str()), (BoxState::Ready, "Noor"));

    // Both see both, each itself first; the phone is told.
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Test phone", "claim"), ("Desk", "code")]);
    let seen: Vec<DeviceInfo> = desktop.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Desk", "code"), ("Test phone", "claim")]);
    let notices: Value = phone.get("/v1/notices").await;
    assert!(notices.to_string().contains("Desk was added with a join code"), "{notices}");

    // A code is for one device. The keys came in the answer; the device's
    // own signed fetch gives them once more (for a lost answer), then never.
    let (status, _) = Phone::join(sprite.addr, &made.code, "Again").await.err().expect("used up");
    assert_eq!(status, 403);
    assert_eq!(desktop.send("GET", "/v1/keys", None).await.0, 200);
    assert_eq!(desktop.send("GET", "/v1/keys", None).await.0, 410);

    // Either renames either; a name is needed.
    let path = format!("/v1/devices/{}", desktop.device_id);
    assert_eq!(phone.send("PUT", &path, Some(json!({ "name": "Desktop upstairs" }))).await.0, 200);
    assert_eq!(phone.send("PUT", &path, Some(json!({ "name": " " }))).await.0, 400);

    // Taken off: its requests stop at once, and its key is not let back in.
    let mut desktop = desktop;
    assert_eq!(desktop.lease("/v1/lease").await.0, 200);
    assert_eq!(phone.send("DELETE", &path, None).await.0, 200);
    assert_eq!(desktop.send("GET", "/v1/status", None).await.0, 401);
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Test phone", "claim")]);
    assert_eq!(phone.send("DELETE", &path, None).await.0, 404, "it is gone already");
    assert_eq!(phone.send("DELETE", "/v1/devices/d_nobody", None).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_code_or_another_certificate_lets_nobody_in() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone, info) = claimed(dir.path()).await;
    // No code was made: nothing fits.
    assert_eq!(Phone::join(sprite.addr, "ABCD-EFGH-JKMN", "Desk").await.err().unwrap().0, 403);

    let made: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    // Someone in the middle shows another certificate: the device's proof is
    // made over that one, and the box refuses it without giving anything away.
    let key = DeviceKey::generate();
    let req = EnrolRequest {
        device_key: key.public_b64(),
        device_name: "Desk".into(),
        proof: join_proof(&made.code, "device", &"00".repeat(32), &key.public_b64()),
        ..Default::default()
    };
    let http = pinned_client(sprite.addr, &info.cert_pem);
    let url = format!("{}/v1/enrol", phone.base);
    let resp = http.post(&url).json(&req).send().await.unwrap();
    assert_eq!(resp.status(), 403);
    assert!(!resp.text().await.unwrap().contains("key"), "a refusal carries no keys and no proof");

    // Wrong tries by anyone do not end the code for the one who has it.
    for _ in 0..8 {
        assert_eq!(Phone::join(sprite.addr, "ABCD-EFGH-JKMN", "Desk").await.err().unwrap().0, 403);
    }
    // A new code replaces the old one and works.
    let newer: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    assert_eq!(
        Phone::join(sprite.addr, &made.code, "Desk").await.err().unwrap().0,
        403,
        "one live code per person"
    );
    assert!(Phone::join(sprite.addr, &newer.code, "Desk").await.is_ok());
    // Neither a proof nor a signature, or both, is not a request.
    let both = json!({ "device_key": key.public_b64(), "device_name": "Desk", "proof": "x", "signature": "y" });
    assert_eq!(http.post(&url).json(&both).send().await.unwrap().status(), 400);
    let neither = json!({ "device_key": key.public_b64(), "device_name": "Desk" });
    assert_eq!(http.post(&url).json(&neither).send().await.unwrap().status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_person_key_lets_a_device_in_and_a_locked_box_hands_keys_later() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone, info) = claimed(dir.path()).await;
    let person = DeviceKey::generate();
    let join = async |name: &str, key: &DeviceKey| Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, key, name).await;

    // No person key on the box yet: its signature lets nobody in.
    assert!(!phone.get::<Status>("/v1/status").await.person_key);
    assert_eq!(join("Mac", &person).await.err().unwrap().0, 403);
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(json!({ "public_key": "short" }))).await.0, 400);
    assert_eq!(
        phone.send("PUT", "/v1/person/key", Some(json!({ "public_key": person.public_b64() }))).await.0,
        200
    );
    assert!(phone.get::<Status>("/v1/status").await.person_key);

    let mac = join("Mac", &person).await.expect("the person key lets it in");
    assert_eq!(mac.data_key, phone.data_key);
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Test phone", "claim"), ("Mac", "icloud")]);
    let notices: Value = phone.get("/v1/notices").await;
    assert!(notices.to_string().contains("Mac was added through iCloud"), "{notices}");

    // Another key, an old request, or a request for another box: refused.
    assert_eq!(join("Thief", &DeviceKey::generate()).await.err().unwrap().0, 403);
    let key = DeviceKey::generate();
    let old = sprited::now() - 3600;
    let stale = EnrolRequest {
        device_key: key.public_b64(),
        device_name: "Old".into(),
        person_id: phone.person_id.clone(),
        time: old,
        signature: person.sign_message(&enrol_message(&info.box_id, &phone.person_id, &key.public_b64(), "Old", old)),
        ..Default::default()
    };
    let http = pinned_client(sprite.addr, &info.cert_pem);
    let url = format!("{}/v1/enrol", phone.base);
    assert_eq!(http.post(&url).json(&stale).send().await.unwrap().status(), 403);

    // The same request sent twice gives the same device, but the keys were
    // in the first answer only: a repeat need not come from the device.
    let (key, at) = (DeviceKey::generate(), sprited::now());
    let twice = EnrolRequest {
        device_key: key.public_b64(),
        device_name: "Twice".into(),
        person_id: phone.person_id.clone(),
        time: at,
        signature: person.sign_message(&enrol_message(&info.box_id, &phone.person_id, &key.public_b64(), "Twice", at)),
        ..Default::default()
    };
    let first: Value = http.post(&url).json(&twice).send().await.unwrap().json().await.unwrap();
    let second: Value = http.post(&url).json(&twice).send().await.unwrap().json().await.unwrap();
    assert!(first["keys"]["data_key"].is_string());
    assert_eq!(first["device_id"], second["device_id"]);
    assert!(second["keys"].is_null(), "{second}");
    let path = format!("/v1/devices/{}", first["device_id"].as_str().unwrap());
    assert_eq!(phone.send("DELETE", &path, None).await.0, 200);

    // While the data is locked a device is let in without keys, and gets
    // them once after another device has opened the box.
    assert_eq!(phone.send("POST", "/v1/lock", Some(json!({}))).await.0, 200);
    let pad = join("Pad", &person).await.expect("let in while locked");
    assert!(pad.data_key.is_empty());
    assert_eq!(pad.send("GET", "/v1/keys", None).await.0, 423);
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock)).await.0, 200);
    let keys: DeviceKeys = pad.get("/v1/keys").await;
    assert_eq!(keys.data_key, phone.data_key);
    assert_eq!(pad.send("GET", "/v1/keys", None).await.0, 410);
    // Its name and the notice were written when the data was opened.
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Test phone", "claim"), ("Mac", "icloud"), ("Pad", "icloud")]);
    assert!(phone.get::<Value>("/v1/notices").await.to_string().contains("Pad was added through iCloud"));

    // "It is lost": the device goes, and so does joining through the keychain.
    let path = format!("/v1/devices/{}?lost=1", mac.device_id);
    assert_eq!(phone.send("DELETE", &path, None).await.0, 200);
    assert!(!phone.get::<Status>("/v1/status").await.person_key);
    assert_eq!(join("Mac again", &person).await.err().unwrap().0, 403);

    // Bad signatures are refused and do not shut the person out.
    assert_eq!(
        phone.send("PUT", "/v1/person/key", Some(json!({ "public_key": person.public_b64() }))).await.0,
        200
    );
    for _ in 0..8 {
        assert_eq!(join("Thief", &DeviceKey::generate()).await.err().unwrap().0, 403);
    }
    let again = join("Phone 2", &person).await.expect("still let in");
    // It got the keys in the answer; its own signed fetch works once more, then never.
    assert_eq!(again.send("GET", "/v1/keys", None).await.0, 200);
    assert_eq!(again.send("GET", "/v1/keys", None).await.0, 410);
    assert_eq!(phone.send("DELETE", "/v1/person/key", None).await.0, 200);
    assert!(!phone.get::<Status>("/v1/status").await.person_key);
}

#[tokio::test(flavor = "multi_thread")]
async fn either_leased_device_opens_a_restarted_box() {
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let mut phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let made: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    let mut desktop = Phone::join(sprite.addr, &made.code, "Desk").await.unwrap();
    assert_eq!(phone.lease("/v1/lease").await.0, 200);
    assert_eq!(desktop.lease("/v1/lease").await.0, 200);
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert!(seen.iter().all(|d| d.leased), "{seen:?}");

    sprite.stop();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    assert_eq!(phone.get::<Status>("/v1/status").await.state, BoxState::Locked);
    // The second device answers first and opens it; the first finds it open
    // and only renews. Each keeps its own lease and its own key.
    assert_eq!(desktop.lease("/v1/lease/answer").await.0, 200);
    assert_eq!(phone.get::<Status>("/v1/status").await.state, BoxState::Ready);
    assert_eq!(phone.lease("/v1/lease/answer").await.0, 200);

    // And the other way round after the next restart.
    sprite.stop();
    let _sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    assert_eq!(phone.lease("/v1/lease/answer").await.0, 200);
    assert_eq!(desktop.get::<Status>("/v1/status").await.state, BoxState::Ready);
    assert_eq!(desktop.lease("/v1/lease/answer").await.0, 200);

    // Taking the desktop off drops its lease: after a restart it opens nothing.
    assert_eq!(phone.send("DELETE", &format!("/v1/devices/{}", desktop.device_id), None).await.0, 200);
    assert_eq!(desktop.send("GET", "/v1/lease", None).await.0, 401);
    assert!(
        !phone
            .get::<Vec<DeviceInfo>>("/v1/devices")
            .await
            .iter()
            .any(|d| d.device_id == desktop.device_id)
    );
}
