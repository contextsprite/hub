//! The box's console: commands run on the box's own machine that list a
//! person's devices, take a lost one off, and print a join code for a new
//! one. They talk to the running box over a socket in its data folder;
//! nothing of it is served over HTTPS.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

/// Run a console command against the box on this data folder: the exit
/// code, what it printed, and what it said went wrong.
fn console(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = std::process::Command::new(SPRITED)
        .args(args)
        .env("SPRITE_DATA", dir)
        .output()
        .expect("run sprited");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The code and the link `sprited join-code` printed.
fn printed_code(out: &str) -> (String, String) {
    let after = |start: &str| {
        let line = out.lines().find(|l| l.starts_with(start)).unwrap_or_else(|| panic!("no {start} line in {out}"));
        line.rsplit(' ').next().unwrap().to_string()
    };
    (after("Join code for"), after("Link:"))
}

async fn claimed(dir: &Path) -> (BoxProc, Phone) {
    let sprite = BoxProc::start(SPRITED, dir).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    (sprite, phone)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_console_lists_devices_takes_a_lost_one_off_and_lets_a_new_one_in() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone) = claimed(dir.path()).await;

    // A code from the console is a join code like any other: one device,
    // and the person's other devices are told.
    let (code, out, err) = console(dir.path(), &["join-code"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.contains("Noor"), "{out}");
    let (join, link) = printed_code(&out);
    assert_eq!(join.len(), 14, "{out}");
    let link = JoinLink::parse(&link).unwrap();
    assert_eq!((link.code.as_str(), link.addr), (join.as_str(), sprite.addr.to_string()));
    let desk = Phone::join(sprite.addr, &join, "Desk").await.expect("the console's code lets it in");
    assert_eq!((&desk.data_key, &desk.household_key), (&phone.data_key, &phone.household_key));
    assert_eq!(Phone::join(sprite.addr, &join, "Again").await.err().expect("used up").0, 403);
    let notices: Value = phone.get("/v1/notices").await;
    assert!(notices.to_string().contains("Desk was added with a join code"), "{notices}");

    // A new code replaces the one before, also one a device made.
    let made: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    let (_, out, _) = console(dir.path(), &["join-code", "noor"]);
    let (second, _) = printed_code(&out);
    assert_eq!(Phone::join(sprite.addr, &made.code, "Old code").await.err().expect("replaced").0, 403);

    // The list, by the person's id as well as by leaving it out.
    let (code, out, err) = console(dir.path(), &["devices", &phone.person_id]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    for known in [
        phone.device_id.as_str(),
        desk.device_id.as_str(),
        "Test phone",
        "Desk",
        "claimed the box",
        "joined with a code",
    ] {
        assert!(out.contains(known), "{known} is missing in {out}");
    }
    assert_eq!(console(dir.path(), &["devices", "p_nobody"]).0, 1);

    // The desk is lost: taken off at the console, it can do nothing more,
    // and joining through iCloud is off as with `?lost=1`.
    let mut desk = desk;
    assert_eq!(desk.lease("/v1/lease").await.0, 200);
    let person = DeviceKey::generate();
    assert_eq!(
        phone.send("PUT", "/v1/person/key", Some(json!({ "public_key": person.public_b64() }))).await.0,
        200
    );
    let (code, out, err) = console(dir.path(), &["remove-device", &desk.device_id]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.contains("as lost") && !out.contains("last device"), "{out}");
    assert_eq!(desk.send("GET", "/v1/status", None).await.0, 401);
    let seen: Vec<DeviceInfo> = phone.get("/v1/devices").await;
    assert_eq!(seen.iter().map(|d| d.device_id.as_str()).collect::<Vec<_>>(), [phone.device_id.as_str()]);
    assert!(!phone.get::<Status>("/v1/status").await.person_key, "joining through iCloud is off");
    let (code, out, err) = console(dir.path(), &["remove-device", &desk.device_id]);
    assert_eq!((code, out.as_str()), (1, ""), "gone already: {err}");
    assert!(!console(dir.path(), &["devices"]).1.contains(&desk.device_id));

    // The phone is lost too. The box says what that means, and with the
    // data still open a code from the console lets a new device in.
    let (code, out, _) = console(dir.path(), &["remove-device", &phone.device_id]);
    assert_eq!(code, 0);
    assert!(out.contains("last device") && out.contains("sprited join-code"), "{out}");
    assert_eq!(phone.send("GET", "/v1/status", None).await.0, 401);
    let (code, out, _) = console(dir.path(), &["devices"]);
    assert_eq!(code, 0);
    assert!(out.contains("none"), "{out}");

    let (_, out, _) = console(dir.path(), &["join-code"]);
    let new = Phone::join(sprite.addr, &printed_code(&out).0, "New phone")
        .await
        .expect("in, with no other device left");
    assert_eq!(
        Phone::join(sprite.addr, &second, "Late").await.err().expect("replaced by the newer code").0,
        403
    );
    assert_eq!((&new.data_key, &new.household_key), (&phone.data_key, &phone.household_key), "it has the keys");
    let status: Status = new.get("/v1/status").await;
    assert_eq!((status.state, status.person_name.as_str()), (BoxState::Ready, "Noor"));
    let seen: Vec<DeviceInfo> = new.get("/v1/devices").await;
    assert_eq!(
        seen.iter().map(|d| (d.name.as_str(), d.how.as_str())).collect::<Vec<_>>(),
        [("New phone", "code")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn locked_the_console_lists_and_removes_but_prints_no_code() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone) = claimed(dir.path()).await;
    let made: JoinCode = phone.post("/v1/devices/join", json!({})).await;
    let desk = Phone::join(sprite.addr, &made.code, "Desk").await.unwrap();

    // A code printed while open ends when the data is locked.
    let (_, out, _) = console(dir.path(), &["join-code"]);
    let (early, _) = printed_code(&out);
    assert_eq!(phone.send("POST", "/v1/lock", Some(json!({}))).await.0, 200);
    assert_eq!(Phone::join(sprite.addr, &early, "Early").await.err().expect("locked meanwhile").0, 403);

    let (code, out, err) = console(dir.path(), &["join-code"]);
    assert_eq!((code, out.as_str()), (1, ""), "nothing is printed: {err}");
    assert!(err.contains("locked"), "{err}");

    // The list and removal need nothing that is locked.
    let (code, out, _) = console(dir.path(), &["devices"]);
    assert_eq!(code, 0);
    assert!(out.contains(&phone.device_id) && out.contains(&desk.device_id), "{out}");
    assert!(!out.contains("Desk") && out.contains("names cannot be read"), "{out}");
    let (code, out, _) = console(dir.path(), &["remove-device", &desk.device_id]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(desk.send("GET", "/v1/status", None).await.0, 401);

    // Open again, a code is printed again.
    let unlock = json!({ "data_key": phone.data_key, "household_key": phone.household_key });
    assert_eq!(phone.send("POST", "/v1/unlock", Some(unlock)).await.0, 200);
    let (code, out, _) = console(dir.path(), &["join-code"]);
    assert_eq!(code, 0);
    Phone::join(sprite.addr, &printed_code(&out).0, "Pad").await.expect("open again");

    // Removing the last device of locked data says that nothing opens it.
    assert_eq!(phone.send("POST", "/v1/lock", Some(json!({}))).await.0, 200);
    let seen: Vec<String> = console(dir.path(), &["devices"])
        .1
        .lines()
        .filter_map(|l| l.trim().split(' ').next().filter(|id| id.starts_with("d_")).map(str::to_string))
        .collect();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(!console(dir.path(), &["remove-device", &seen[0]]).1.contains("last device"));
    let (_, out, _) = console(dir.path(), &["remove-device", &seen[1]]);
    assert!(out.contains("last device") && out.contains("nothing on this box can open it"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_device_is_listed_as_waiting_and_can_be_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone) = claimed(dir.path()).await;
    let person = DeviceKey::generate();
    assert_eq!(
        phone.send("PUT", "/v1/person/key", Some(json!({ "public_key": person.public_b64() }))).await.0,
        200
    );
    assert_eq!(phone.send("PUT", "/v1/person/ask", Some(json!({ "ask_first": true }))).await.0, 200);
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .expect("kept as waiting");

    let (_, out, _) = console(dir.path(), &["devices"]);
    let line = out
        .lines()
        .find(|l| l.contains(&mac.device_id))
        .unwrap_or_else(|| panic!("the waiting device is not in {out}"));
    assert!(line.contains("waiting to be allowed"), "{line}");
    let (code, out, _) = console(dir.path(), &["remove-device", &mac.device_id]);
    assert_eq!(code, 0);
    assert!(!out.contains("last device"), "{out}");
    assert!(!console(dir.path(), &["devices"]).1.contains(&mac.device_id));
    assert_eq!(
        phone.send("POST", &format!("/v1/devices/{}/allow", mac.device_id), Some(json!({}))).await.0,
        404
    );
    let notices: Value = phone.get("/v1/notices").await;
    assert!(!notices.to_string().contains("asks to join"), "the question about it is closed: {notices}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_console_is_a_socket_for_the_box_account_and_not_on_https() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone) = claimed(dir.path()).await;

    let socket = std::fs::metadata(dir.path().join("console.sock")).expect("the socket is in the data folder");
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.permissions().mode() & 0o777, 0o600);

    // Over HTTPS there is no console, and what a device may do there stays
    // for a device: unsigned, nothing lists, removes or makes a code.
    for path in ["/console.sock", "/console", "/v1/console", "/v1/console/join-code", "/v1/console/devices"] {
        for method in [reqwest::Method::GET, reqwest::Method::POST] {
            let status = phone.http.request(method, format!("{}{path}", phone.base)).send().await.unwrap().status();
            assert_eq!(status, 404, "{path}");
        }
    }
    let unsigned = |method: reqwest::Method, path: String| {
        let request = phone.http.request(method, format!("{}{path}", phone.base));
        async move { request.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(unsigned(reqwest::Method::GET, "/v1/devices".into()).await, 401);
    assert_eq!(unsigned(reqwest::Method::POST, "/v1/devices/join".into()).await, 401);
    assert_eq!(unsigned(reqwest::Method::DELETE, format!("/v1/devices/{}?lost=1", phone.device_id)).await, 401);
    assert_eq!(phone.send("GET", "/v1/status", None).await.0, 200, "still in");

    // An unknown command says how to use it and asks the box nothing.
    let (code, out, err) = console(dir.path(), &["open-sesame"]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("sprited join-code"), "{err}");

    // With no box running there is nothing to ask.
    sprite.stop();
    assert!(!dir.path().join("console.sock").exists(), "a box that stops takes its socket with it");
    let (code, out, err) = console(dir.path(), &["join-code"]);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("No box answers"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_data_folder_others_can_write_to_gets_no_console() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let (_sprite, phone) = claimed(dir.path()).await;
    assert_eq!(phone.send("GET", "/v1/status", None).await.0, 200, "the box itself runs");
    assert!(!dir.path().join("console.sock").exists());
    let (code, out, _) = console(dir.path(), &["join-code"]);
    assert_eq!((code, out.as_str()), (1, ""));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_with_line_breaks_or_terminal_controls_stays_on_its_own_line() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone) = claimed(dir.path()).await;
    let person = DeviceKey::generate();
    assert_eq!(
        phone.send("PUT", "/v1/person/key", Some(json!({ "public_key": person.public_b64() }))).await.0,
        200
    );
    assert_eq!(phone.send("PUT", "/v1/person/ask", Some(json!({ "ask_first": true }))).await.0, 200);
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    // A waiting device picks a name that would wipe its own row and draw
    // another in its place.
    let name = "Mac\x1b[2K\r\n  d_0000  Phone  claimed the box\u{202e}";
    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, name)
        .await
        .expect("kept as waiting");

    let (code, out, _) = console(dir.path(), &["devices"]);
    assert_eq!(code, 0);
    assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "a control reached the terminal: {out:?}");
    assert!(!out.contains('\u{202e}'), "{out:?}");
    // One heading and one line for each of the two devices, no more.
    assert_eq!(out.lines().count(), 3, "{out:?}");
    assert!(!out.lines().any(|l| l.trim_start().starts_with("d_0000")), "{out:?}");
    let line = out
        .lines()
        .find(|l| l.contains(&mac.device_id))
        .unwrap_or_else(|| panic!("not listed: {out:?}"));
    assert!(line.contains("Mac\\u{1b}[2K\\u{d}\\u{a}"), "{line:?}");
    assert!(line.ends_with("waiting to be allowed"), "{line:?}");
}

/// "Ask me on another device first" is on for a person who never touched
/// it, so with one device only, and that one lost, a device that joins
/// through iCloud waits for an answer nobody can give. The rule is not
/// bent for it: the way back in is the console.
#[tokio::test(flavor = "multi_thread")]
async fn one_device_lost_with_ask_first_on_comes_back_in_through_the_console() {
    let dir = tempfile::tempdir().unwrap();
    let (sprite, phone) = claimed(dir.path()).await;
    let person = DeviceKey::generate();
    assert_eq!(
        phone.send("PUT", "/v1/person/key", Some(json!({ "public_key": person.public_b64() }))).await.0,
        200
    );
    // The setting was never set: it reads as on.
    let status: Status = phone.get("/v1/status").await;
    assert!(status.ask_first, "on by default");
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();

    // The phone is lost: from here on nothing is sent as the phone. A new
    // Mac joins through iCloud and is kept waiting, with no keys.
    let mac = Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
        .await
        .expect("kept as waiting");
    assert!(mac.data_key.is_empty() && mac.household_key.is_empty(), "a waiting device has no keys");
    let answer = mac.send("GET", "/v1/status", None).await;
    assert_eq!((answer.0, answer.1["state"].as_str()), (403, Some("waiting")), "{answer:?}");

    // At the console: the list shows the lost phone and the Mac that
    // waits; the phone is taken off as lost, and so is the Mac, which
    // nobody can allow any more.
    let (code, out, err) = console(dir.path(), &["devices"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.contains(&phone.device_id), "{out}");
    let line = out.lines().find(|l| l.contains(&mac.device_id)).unwrap_or_else(|| panic!("no Mac in {out}"));
    assert!(line.contains("waiting to be allowed"), "{line}");
    assert_eq!(console(dir.path(), &["remove-device", &mac.device_id]).0, 0);
    let (code, out, _) = console(dir.path(), &["remove-device", &phone.device_id]);
    assert_eq!(code, 0);
    assert!(out.contains("last device") && out.contains("sprited join-code"), "{out}");
    assert_eq!(phone.send("GET", "/v1/status", None).await.0, 401, "the lost phone is out");
    assert_eq!(mac.send("GET", "/v1/status", None).await.0, 401, "and the Mac that waited");

    // Joining through iCloud is off after a loss, so the person key lets
    // nobody in; a code from the console does, with the keys.
    assert!(
        Phone::join_with_person_key(sprite.addr, &info.cert_pem, &info.box_id, &phone.person_id, &person, "Mac")
            .await
            .is_err(),
        "the person key is switched off"
    );
    let (code, out, err) = console(dir.path(), &["join-code"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let new = Phone::join(sprite.addr, &printed_code(&out).0, "New Mac")
        .await
        .expect("in through the console");
    assert_eq!((&new.data_key, &new.household_key), (&phone.data_key, &phone.household_key), "it has the keys");
    let status: Status = new.get("/v1/status").await;
    assert_eq!((status.state, status.person_name.as_str()), (BoxState::Ready, "Noor"));
    assert!(status.ask_first, "the setting is still on: nothing was weakened to get back in");
    let seen: Vec<DeviceInfo> = new.get("/v1/devices").await;
    assert_eq!(
        seen.iter().map(|d| (d.name.as_str(), d.how.as_str())).collect::<Vec<_>>(),
        [("New Mac", "code")]
    );
}

/// What is in a folder, by name.
fn names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn version_help_and_a_mistake_print_and_exit_without_starting_a_box() {
    let dir = tempfile::tempdir().unwrap();
    // The port a box would take is taken: one that tried to start would
    // say so and fail, and one that got another port would not come back.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(SPRITED)
            .args(args)
            .env("SPRITE_DATA", dir.path())
            .env("SPRITE_LISTEN", taken.local_addr().unwrap().to_string())
            .output()
            .expect("run sprited");
        assert_eq!(names(dir.path()), Vec::<String>::new(), "{args:?} left something in the data folder");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    for flag in ["--version", "-V"] {
        assert_eq!(run(&[flag]), (0, format!("sprited {}\n", env!("CARGO_PKG_VERSION")), String::new()), "{flag}");
    }
    for flag in ["--help", "-h", "help"] {
        let (code, out, err) = run(&[flag]);
        assert_eq!((code, err.as_str()), (0, ""), "{flag}: {out}");
        for word in ["sprited devices", "sprited remove-device", "sprited join-code", "sprited --version"] {
            assert!(out.contains(word), "{flag} does not mention {word}: {out}");
        }
    }
    for wrong in [&["--verison"][..], &["-x"], &["start"], &["--version", "extra"], &["remove-device"], &[""]] {
        let (code, out, err) = run(wrong);
        assert_eq!((code, out.as_str()), (2, ""), "{wrong:?}: {err}");
        assert!(err.starts_with("sprited: not a command: "), "{wrong:?}: {err}");
        assert!(err.contains("sprited join-code"), "{wrong:?} got no usage: {err}");
        assert!(!err.contains("in use") && !err.contains("listening"), "{wrong:?} went on to start a box: {err}");
    }
}
