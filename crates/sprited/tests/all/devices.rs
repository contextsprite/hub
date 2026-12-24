//! One person's Sprite on several devices: a second device joins with a
//! code made on the first, or through the person key a synced keychain
//! carries; the box hands it the keys once; either device opens the box
//! after a restart; a device that is taken off can do nothing more. With
//! "Ask me on another device first" on, one that comes through the person
//! key waits until another device allows it.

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
    // "Ask me on another device first" is on by default; switch it off here
    // to exercise direct person-key enrolment without waiting.
    assert!(phone.get::<Status>("/v1/status").await.ask_first);
    assert_eq!(phone.send("PUT", "/v1/person/ask", Some(json!({ "ask_first": false }))).await.0, 200);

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

/// A claimed box whose person has a person key and has never touched
/// "Ask me on another device first" (on by default).
async fn asking(dir: &std::path::Path, env: &[(&str, String)]) -> (BoxProc, Phone, Info, DeviceKey) {
    let sprite = BoxProc::start_with(SPRITED, dir, env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let person = DeviceKey::generate();
    let key = json!({ "public_key": person.public_b64() });
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(key)).await.0, 200);
    (sprite, phone, info, person)
}

/// The notice that asks about a device, if the person can still answer it.
async fn question(phone: &Phone, device_id: &str) -> Option<Notice> {
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    notices.into_iter().find(|n| n.run == format!("{DEVICE_ASK_RUN}{device_id}"))
}

fn waits(answer: &(u16, Value)) -> bool {
    answer.0 == 403 && answer.1["state"] == STATE_WAITING
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_first_a_device_waits_until_another_allows_it() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone, info, person) = asking(dir.path(), &[]).await;
    assert!(phone.get::<Status>("/v1/status").await.ask_first);
    assert!(phone.get::<AskFirst>("/v1/person/ask").await.ask_first);

    let mut mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .expect("it is taken as waiting");
    assert!(mac.data_key.is_empty() && mac.household_key.is_empty(), "a waiting device gets no keys");

    // Everything it signs is refused, in a way it can tell from "removed".
    assert!(waits(&mac.send("GET", "/v1/status", None).await));
    assert!(waits(&mac.send("GET", "/v1/keys", None).await));
    assert!(waits(&mac.send("GET", "/v1/notes", None).await));
    assert!(waits(&mac.send("GET", "/v1/lease", None).await));
    assert!(waits(&mac.send("POST", "/v1/devices/join", Some(json!({}))).await));
    // It cannot allow itself, and a request it did not sign says nothing.
    assert!(waits(&mac.send("POST", &format!("/v1/devices/{}/allow", mac.device_id), Some(json!({}))).await));
    let forged = Phone {
        key: DeviceKey::generate(),
        ..Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Pad")
            .await
            .unwrap()
    };
    assert_eq!(forged.send("GET", "/v1/status", None).await.0, 401);

    // The phone lists both as waiting and is asked about each by name.
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Test phone", "claim"), ("Mac", "icloud"), ("Pad", "icloud")]);
    assert_eq!(seen.iter().map(|d| d.waiting).collect::<Vec<_>>(), [false, true, true]);
    let asked = question(&phone, &mac.device_id).await.expect("the phone is asked");
    assert!(asked.text.contains("Mac asks to join"), "{asked:?}");
    assert_eq!(asked.choices, ["allow", "refuse"]);

    // Allowed: a device like any other, with the keys handed over once.
    assert_eq!(phone.send("POST", "/v1/devices/d_nobody/allow", Some(json!({}))).await.0, 404);
    let allow = format!("/v1/devices/{}/allow", mac.device_id);
    assert_eq!(phone.send("POST", &allow, Some(json!({}))).await.0, 200);
    assert_eq!(phone.send("POST", &allow, Some(json!({}))).await.0, 404, "it waits no longer");
    mac.fetch_keys().await.expect("the keys, at once");
    assert_eq!((&mac.data_key, &mac.household_key), (&phone.data_key, &phone.household_key));
    assert_eq!(mac.fetch_keys().await.err().unwrap().0, 410);
    assert_eq!(mac.get::<Status>("/v1/status").await.state, BoxState::Ready);
    assert_eq!(mac.lease("/v1/lease").await.0, 200);
    let seen: Vec<DeviceInfo> = mac.get("/v1/devices").await;
    assert_eq!(seen.iter().map(|d| d.waiting).collect::<Vec<_>>(), [false, false, true]);
    // The question is gone and the usual notice stands in its place.
    assert!(question(&phone, &mac.device_id).await.is_none());
    let notices: Value = phone.get("/v1/notices").await;
    assert!(notices.to_string().contains("Mac was added through iCloud"), "{notices}");
    // The one still waiting can be allowed by the device that was just let in.
    assert!(question(&mac, &forged.device_id).await.is_some());

    // A join code is a yes already: that device is in at once.
    let made: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    let desk = Phone::join(sprite.addr, &made.code, "Desk").await.expect("the code lets it in");
    assert_eq!(desk.data_key, phone.data_key);
    assert_eq!(desk.get::<Status>("/v1/status").await.state, BoxState::Ready);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_device_is_taken_off_and_waiting_ones_count() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone, info, person) = asking(dir.path(), &[]).await;
    let join = async |name: &str| Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, name).await;

    let mac = join("Mac").await.unwrap();
    assert!(waits(&mac.send("GET", "/v1/status", None).await));
    let refuse = format!("/v1/devices/{}/refuse", mac.device_id);
    assert_eq!(phone.send("POST", &refuse, Some(json!({}))).await.0, 200);
    // Refused is removed: 401 as for any device taken off, and no keys.
    assert_eq!(mac.send("GET", "/v1/status", None).await.0, 401);
    assert_eq!(mac.send("GET", "/v1/keys", None).await.0, 401);
    assert_eq!(phone.send("POST", &refuse, Some(json!({}))).await.0, 404);
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", mac.device_id), Some(json!({}))).await.0,
        404
    );
    assert!(question(&phone, &mac.device_id).await.is_none());
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Test phone", "claim")]);

    // A device that is in cannot be refused this way.
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/refuse", phone.device_id), Some(json!({}))).await.0,
        404
    );

    // Waiting devices count toward the twelve.
    for n in 0..11 {
        join(&format!("Pad {n}")).await.expect("there is room");
    }
    assert_eq!(join("One too many").await.err().unwrap().0, 409);
    assert_eq!(phone.get::<Vec<DeviceInfo>>("/v1/devices").await.iter().filter(|d| d.waiting).count(), 11);

    // Asked while the data is locked: allowed there too, and the keys come
    // once the box is open.
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(phone.send("DELETE", &format!("/v1/devices/{}", seen[1].device_id), None).await.0, 200);
    assert_eq!(phone.send("POST", "/v1/lock", Some(json!({}))).await.0, 200);
    let mut late = join("Late").await.unwrap();
    assert!(waits(&late.send("GET", "/v1/keys", None).await));
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", late.device_id), Some(json!({}))).await.0,
        200
    );
    assert_eq!(late.fetch_keys().await.err().unwrap().0, 423);
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock)).await.0, 200);
    late.fetch_keys().await.expect("the keys, once it is open");
    assert_eq!(late.data_key, phone.data_key);
    assert!(phone.get::<Value>("/v1/notices").await.to_string().contains("Late was added through iCloud"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_device_is_dropped_when_nobody_answers() {
    let dir = tempfile::tempdir().unwrap();
    // Ten minutes, cut to two seconds for the test.
    let (sprite, phone, info, person) = asking(dir.path(), &[("SPRITE_TEST_ASK_SECS", "2".into())]).await;
    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .unwrap();
    assert!(waits(&mac.send("GET", "/v1/status", None).await));
    assert!(question(&phone, &mac.device_id).await.is_some());

    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    assert_eq!(mac.send("GET", "/v1/status", None).await.0, 401, "gone, not waiting");
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(names(&seen), [("Test phone", "claim")]);
    assert!(question(&phone, &mac.device_id).await.is_none());
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", mac.device_id), Some(json!({}))).await.0,
        404
    );

    // It may ask again, and is asked about again.
    let again = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .unwrap();
    assert!(waits(&again.send("GET", "/v1/status", None).await));
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_switch_off_a_device_comes_in_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let person = DeviceKey::generate();
    let key = json!({ "public_key": person.public_b64() });
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(key)).await.0, 200);
    // On by default; switching it off stays off across a restart.
    assert!(phone.get::<Status>("/v1/status").await.ask_first);
    assert!(phone.get::<AskFirst>("/v1/person/ask").await.ask_first);
    assert_eq!(phone.send("PUT", "/v1/person/ask", Some(json!({ "ask_first": false }))).await.0, 200);
    assert!(!phone.get::<Status>("/v1/status").await.ask_first);
    assert!(!phone.get::<AskFirst>("/v1/person/ask").await.ask_first);

    sprite.stop();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock)).await.0, 200);
    assert!(!phone.get::<Status>("/v1/status").await.ask_first);
    assert!(!phone.get::<AskFirst>("/v1/person/ask").await.ask_first);

    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .unwrap();
    assert_eq!((&mac.data_key, &mac.household_key), (&phone.data_key, &phone.household_key));
    assert_eq!(mac.get::<Status>("/v1/status").await.state, BoxState::Ready);
    let seen: Value = phone.get("/v1/devices").await;
    assert!(!seen.to_string().contains("waiting"), "{seen}");
    assert!(question(&phone, &mac.device_id).await.is_none());
    assert!(phone.get::<Value>("/v1/notices").await.to_string().contains("Mac was added through iCloud"));
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", mac.device_id), Some(json!({}))).await.0,
        404
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_person_without_the_setting_gets_ask_first_on_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let person = DeviceKey::generate();
    let key = json!({ "public_key": person.public_b64() });
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(key)).await.0, 200);
    sprite.stop();

    // Simulate a box upgraded from before the ask_first column existed.
    {
        let db = rusqlite::Connection::open(dir.path().join("box.db")).unwrap();
        db.execute_batch(
            "ALTER TABLE people DROP COLUMN ask_first_set;
             ALTER TABLE people DROP COLUMN ask_first;",
        )
        .unwrap();
    }

    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock)).await.0, 200);
    assert!(phone.get::<Status>("/v1/status").await.ask_first);
    assert!(phone.get::<AskFirst>("/v1/person/ask").await.ask_first);

    // An iCloud joiner for this untouched person waits and gets no keys.
    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .expect("taken as waiting");
    assert!(mac.data_key.is_empty() && mac.household_key.is_empty());
    assert!(waits(&mac.send("GET", "/v1/status", None).await));
    assert!(question(&phone, &mac.device_id).await.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_box_upgraded_from_default_off_turns_ask_first_on_until_explicitly_set() {
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let person = DeviceKey::generate();
    let key = json!({ "public_key": person.public_b64() });
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(key)).await.0, 200);
    sprite.stop();

    // Simulate a box already migrated by the earlier DEFAULT 0 build:
    // ask_first exists with DEFAULT 0 (row has 0) and ask_first_set is absent.
    {
        let db = rusqlite::Connection::open(dir.path().join("box.db")).unwrap();
        db.execute_batch(
            "ALTER TABLE people DROP COLUMN ask_first_set;
             ALTER TABLE people DROP COLUMN ask_first;
             ALTER TABLE people ADD COLUMN ask_first INTEGER NOT NULL DEFAULT 0;",
        )
        .unwrap();
    }

    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock.clone())).await.0, 200);
    assert!(phone.get::<Status>("/v1/status").await.ask_first);
    assert!(phone.get::<AskFirst>("/v1/person/ask").await.ask_first);

    // An untouched person's iCloud joiner waits and gets no keys.
    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .expect("taken as waiting");
    assert!(mac.data_key.is_empty() && mac.household_key.is_empty());
    assert!(waits(&mac.send("GET", "/v1/status", None).await));
    assert!(question(&phone, &mac.device_id).await.is_some());

    // Explicitly turning it off persists across a restart.
    assert_eq!(phone.send("PUT", "/v1/person/ask", Some(json!({ "ask_first": false }))).await.0, 200);
    assert!(!phone.get::<Status>("/v1/status").await.ask_first);
    sprite.stop();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock)).await.0, 200);
    assert!(!phone.get::<Status>("/v1/status").await.ask_first);
    assert!(!phone.get::<AskFirst>("/v1/person/ask").await.ask_first);
    let pad = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Pad")
        .await
        .unwrap();
    assert_eq!((&pad.data_key, &pad.household_key), (&phone.data_key, &phone.household_key));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_claim_on_a_default_off_schema_gets_ask_first_on() {
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    sprite.stop();

    // Unclaimed box whose schema was created by the earlier DEFAULT 0 build.
    {
        let db = rusqlite::Connection::open(dir.path().join("box.db")).unwrap();
        db.execute_batch(
            "ALTER TABLE people DROP COLUMN ask_first_set;
             ALTER TABLE people DROP COLUMN ask_first;
             ALTER TABLE people ADD COLUMN ask_first INTEGER NOT NULL DEFAULT 0;",
        )
        .unwrap();
    }

    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let person = DeviceKey::generate();
    let key = json!({ "public_key": person.public_b64() });
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(key)).await.0, 200);

    assert!(phone.get::<Status>("/v1/status").await.ask_first);
    assert!(phone.get::<AskFirst>("/v1/person/ask").await.ask_first);
    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .expect("taken as waiting");
    assert!(mac.data_key.is_empty() && mac.household_key.is_empty());
    assert!(waits(&mac.send("GET", "/v1/status", None).await));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_device_and_its_question_outlive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let person = DeviceKey::generate();
    let key = json!({ "public_key": person.public_b64() });
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(key)).await.0, 200);
    let addr = sprite.addr;
    let join = async |name: &str| {
        Phone::join_with_person_key(addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, name)
            .await
            .unwrap()
    };
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });

    // Two are asked about while the data is open, one while it is locked.
    let mut mac = join("Mac").await;
    let pad = join("Pad").await;
    assert!(question(&phone, &mac.device_id).await.is_some());
    assert_eq!(phone.send("POST", "/v1/lock", Some(json!({}))).await.0, 200);
    let late = join("Late").await;

    sprite.stop();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    assert_eq!(phone.get::<Status>("/v1/status").await.state, BoxState::Locked);
    // All three still wait and are listed so. One is allowed before the
    // data is open.
    assert!(waits(&mac.send("GET", "/v1/status", None).await));
    assert!(waits(&late.send("GET", "/v1/status", None).await));
    assert_eq!(phone.get::<Vec<DeviceInfo>>("/v1/devices").await.iter().filter(|d| d.waiting).count(), 3);
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", pad.device_id), Some(json!({}))).await.0,
        200
    );

    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock.clone())).await.0, 200);
    // The question that was kept can be answered; the one already answered
    // is gone with the usual notice in its place; the one never written is
    // asked now, without the name that was only in memory.
    assert!(question(&phone, &pad.device_id).await.is_none());
    assert!(phone.get::<Value>("/v1/notices").await.to_string().contains("Pad was added through iCloud"));
    let asked = question(&phone, &late.device_id).await.expect("asked on opening");
    assert!(asked.text.contains("A new device asks to join"), "{asked:?}");
    assert_eq!(asked.choices, ["allow", "refuse"]);
    let asked = question(&phone, &mac.device_id).await.expect("still asked");
    assert_eq!(asked.choices, ["allow", "refuse"]);
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", mac.device_id), Some(json!({}))).await.0,
        200
    );
    mac.fetch_keys().await.expect("the keys");
    assert_eq!(mac.data_key, phone.data_key);

    // One whose time runs out while the data is locked: its question goes
    // when the data is opened.
    sprite.stop();
    let _sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[("SPRITE_TEST_ASK_SECS", "1".into())]).await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(late.send("GET", "/v1/status", None).await.0, 401, "gone, not waiting");
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock)).await.0, 200);
    assert!(question(&phone, &late.device_id).await.is_none());
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", late.device_id), Some(json!({}))).await.0,
        404
    );
}

/// Opening the data settles the questions against the devices that wait.
/// A device that comes in while that runs keeps its question.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_joins_while_the_data_is_opened_keeps_its_question() {
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[]).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let person = DeviceKey::generate();
    let key = json!({ "public_key": person.public_b64() });
    assert_eq!(phone.send("PUT", "/v1/person/key", Some(key)).await.0, 200);
    let addr = sprite.addr;
    let join = async |name: &str| {
        Phone::join_with_person_key(addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, name)
            .await
            .unwrap()
    };
    // One waits from before, so that there is something to settle.
    let early = join("Early").await;
    sprite.stop();
    let _sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &[("SPRITE_TEST_SETTLE_MS", "1500".into())]).await;
    assert_eq!(phone.get::<Status>("/v1/status").await.state, BoxState::Locked);

    // The opening stops in the middle of settling; the Mac comes in there.
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });
    let (opened, mut mac) = tokio::join!(phone.send("POST", "/v1/unlock", Some(unlock)), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        join("Mac").await
    });
    assert_eq!(opened.0, 200);
    assert!(waits(&mac.send("GET", "/v1/status", None).await));

    // Both are asked about, each once, and the Mac by its name.
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    let about = |id: &str| notices.iter().filter(|n| n.run == format!("{DEVICE_ASK_RUN}{id}")).collect::<Vec<_>>();
    assert_eq!(about(&early.device_id).len(), 1, "{notices:?}");
    let asked = about(&mac.device_id);
    assert_eq!(asked.len(), 1, "{notices:?}");
    assert_eq!(asked[0].choices, ["allow", "refuse"]);
    assert!(asked[0].text.contains("Mac asks to join"), "{:?}", asked[0]);

    // And it can be answered.
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", mac.device_id), Some(json!({}))).await.0,
        200
    );
    mac.fetch_keys().await.expect("the keys");
    assert_eq!(mac.data_key, phone.data_key);
    assert!(question(&phone, &mac.device_id).await.is_none());
}
