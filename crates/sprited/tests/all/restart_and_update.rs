//! Slice 2: the box survives restarts and updates.
//!
//! - After a restart a leased phone unlocks the box without the person, and
//!   only that phone's newest lease key does.
//! - An update swaps `sprited` under `sprite-init` without locking anyone,
//!   and a broken release is rolled back in under a minute.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use sprite_proto::update::*;
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

#[tokio::test]
async fn concurrent_boxes_keep_distinct_ports() {
    const COUNT: usize = 12;
    let ready = Arc::new(tokio::sync::Barrier::new(COUNT));
    let mut starts = tokio::task::JoinSet::new();
    for _ in 0..COUNT {
        let ready = ready.clone();
        let dir = tempfile::tempdir().unwrap();
        starts.spawn(async move {
            ready.wait().await;
            let sprite = BoxProc::start_with(SPRITED, dir.path(), &[("TOKIO_WORKER_THREADS", "1".into())]).await;
            (sprite, dir)
        });
    }

    // Keep every daemon alive until all have answered the HTTPS readiness probe.
    let boxes = starts.join_all().await;
    let mut ports = std::collections::HashSet::new();
    for (sprite, _) in &boxes {
        assert!(ports.insert(sprite.addr.port()), "duplicate port at {}", sprite.addr);
    }
}

/// A stand-in push relay: it records what boxes ask it to send, and says
/// which network it saw them on.
async fn push_relay() -> (String, Arc<Mutex<Vec<PushRequest>>>) {
    let seen: Arc<Mutex<Vec<PushRequest>>> = Arc::default();
    let app = Router::new()
        .route("/v1/net", get(|| async { Json(PushSent { net: "net-home".into() }) }))
        .route(
            "/v1/push",
            post(|State(seen): State<Arc<Mutex<Vec<PushRequest>>>>, Json(req): Json<PushRequest>| async move {
                seen.lock().unwrap().push(req);
                Json(PushSent { net: "net-home".into() })
            }),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

async fn cert(addr: SocketAddr) -> String {
    let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
    let info: Info = probe.get(format!("https://{addr}/v1/info")).send().await.unwrap().json().await.unwrap();
    info.cert_pem
}

async fn state_of(phone: &Phone) -> (BoxState, String) {
    let status: Status = phone.get("/v1/status").await;
    (status.state, status.person_name)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leased_phone_unlocks_a_restarted_box() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let env = [("SPRITE_PUSH_URL", relay)];
    let socket = test_listener();
    let addr = socket.local_addr().unwrap();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    let cert_pem = cert(addr).await;
    let mut phone = Phone::claim(addr, &sprite.claim_link(), "Samira").await;

    // ---- the phone gives its push token and makes a lease ----
    let (code, _) = phone
        .send(
            "PUT",
            "/v1/push",
            Some(json!({ "platform": "apns", "token": "token-1", "environment": "sandbox" })),
        )
        .await;
    assert_eq!(code, 200);
    let before: LeaseState = phone.get("/v1/lease").await;
    assert!(!before.leased && before.state == BoxState::Ready);
    let (code, made) = phone.lease("/v1/lease").await;
    assert_eq!(code, 200, "{made}");
    let made: LeaseMade = serde_json::from_value(made).unwrap();
    assert_eq!(made.home.net, "net-home", "the phone learns where the box is from the relay's view");
    assert!(made.expires_at > sprited::now() + LEASE_SECS - 60);
    let first_key = phone.lease_keys.clone();
    assert!(phone.get::<LeaseState>("/v1/lease").await.leased);

    // What is on disk does not open the data: the box's copy is locked
    // under a key only the phone holds.
    let box_db = std::fs::read(dir.path().join("box.db")).unwrap();
    let data_key = unb64(&phone.data_key).unwrap();
    assert!(!box_db.windows(32).any(|w| w == data_key.as_slice()), "the data key is not on disk");

    // ---- restart: the box asks the relay to wake the phone, and the phone answers ----
    sprite.stop();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    let mut phone = phone.at(addr, &cert_pem);
    assert_eq!(state_of(&phone).await, (BoxState::Locked, String::new()));
    let woke = Instant::now();
    while pushes.lock().unwrap().is_empty() {
        assert!(woke.elapsed() < Duration::from_secs(10), "the box asked the relay for a wake-up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let push = pushes.lock().unwrap()[0].clone();
    assert_eq!(
        (push.kind.as_str(), push.token.as_str(), push.platform.as_str()),
        ("restart", "token-1", "apns")
    );
    assert_eq!(
        serde_json::to_value(&push).unwrap().as_object().unwrap().keys().collect::<Vec<_>>(),
        ["box_id", "environment", "kind", "platform", "token"],
        "a wake-up carries nothing the box holds"
    );

    // An answer made for the start before this one is refused.
    let stale = LeaseState {
        boot_id: before.boot_id.clone(),
        boot_key: before.boot_key.clone(),
        ..phone.get("/v1/lease").await
    };
    let req = stale
        .request(&LeaseKeys {
            held: phone.lease_keys.clone(),
            next: b64(&[1u8; 32]),
        })
        .unwrap();
    assert_eq!(phone.send("POST", "/v1/lease/answer", Some(serde_json::to_value(req).unwrap())).await.0, 409);

    let (code, body) = phone.lease("/v1/lease/answer").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        state_of(&phone).await,
        (BoxState::Ready, "Samira".to_string()),
        "unlocked with no key typed, tapped or sent in the clear"
    );
    assert_ne!(phone.lease_keys, first_key, "each answer moves the lease to a new key");

    // ---- an old lease key, as from a phone backup, opens nothing ----
    sprite.stop();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    let current = phone.lease_keys.clone();
    phone.lease_keys = first_key;
    assert_eq!(phone.lease("/v1/lease/answer").await.0, 403);
    assert_eq!(state_of(&phone).await.0, BoxState::Locked);

    // ---- an answer whose reply was lost: the phone still holds the key
    // it proposed, and offers it with the one before ----
    phone.lease_keys = current.clone();
    let state: LeaseState = phone.get("/v1/lease").await;
    let proposed = b64(&[9u8; 32]);
    let req = state
        .request(&LeaseKeys {
            held: current.clone(),
            next: proposed.clone(),
        })
        .unwrap();
    assert_eq!(phone.send("POST", "/v1/lease/answer", Some(serde_json::to_value(req).unwrap())).await.0, 200);
    sprite.stop();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    phone.lease_keys = vec![proposed, current[0].clone()];
    assert_eq!(phone.lease("/v1/lease/answer").await.0, 200);
    assert_eq!(state_of(&phone).await.0, BoxState::Ready);

    // ---- "Lock now" also ends the lease ----
    assert_eq!(phone.send("POST", "/v1/lock", Some(json!({}))).await.0, 200);
    assert!(!phone.get::<LeaseState>("/v1/lease").await.leased);
    assert_eq!(phone.lease("/v1/lease/answer").await.0, 410);
    let (code, _) = phone
        .send(
            "POST",
            "/v1/unlock",
            Some(json!({ "data_key": phone.data_key, "household_key": phone.household_key })),
        )
        .await;
    assert_eq!(code, 200, "the key the phone keeps behind Face ID still opens it");

    // ---- a lease that ran out is as good as none ----
    phone.lease_keys.clear();
    assert_eq!(phone.lease("/v1/lease").await.0, 200);
    sprite.stop();
    let db = rusqlite::Connection::open(dir.path().join("box.db")).unwrap();
    db.execute("UPDATE leases SET expires_at = 1", []).unwrap();
    drop(db);
    let before_pushes = pushes.lock().unwrap().len();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    assert_eq!(phone.lease("/v1/lease/answer").await.0, 410);
    assert_eq!(state_of(&phone).await.0, BoxState::Locked);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(pushes.lock().unwrap().len(), before_pushes, "no wake-up for a lease that ran out");
    sprite.stop();
}

// ---- updates ----

struct Releases {
    dir: PathBuf,
    secret: [u8; 32],
}

impl Releases {
    /// Publish `binary` as the newest release.
    fn publish(&self, version: &str, counter: u64, binary: &Path, signed_by: &[u8; 32]) {
        let bytes = std::fs::read(binary).unwrap();
        let manifest = Manifest {
            product: "sprited".into(),
            version: version.into(),
            counter,
            expires: sprited::now() + 3600,
            files: [(
                arch().to_string(),
                ReleaseFile {
                    sha256: sha256_hex(&bytes),
                    size: bytes.len() as u64,
                },
            )]
            .into(),
        };
        let manifest = serde_json::to_vec(&manifest).unwrap();
        std::fs::write(self.dir.join(binary_file(arch())), bytes).unwrap();
        std::fs::write(self.dir.join(SIGNATURE_FILE), sign_manifest(signed_by, &manifest).unwrap()).unwrap();
        std::fs::write(self.dir.join(MANIFEST_FILE), manifest).unwrap();
    }

    async fn serve(&self) -> String {
        let dir = self.dir.clone();
        let app = Router::new().route(
            "/{file}",
            get(move |axum::extract::Path(file): axum::extract::Path<String>| {
                let dir = dir.clone();
                async move { std::fs::read(dir.join(file)).map_err(|_| axum::http::StatusCode::NOT_FOUND) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }
}

async fn update_state(phone: &Phone) -> Option<UpdateState> {
    match phone.try_send("GET", "/v1/update", None).await {
        Some((200, body)) => serde_json::from_value(body).ok(),
        _ => None,
    }
}

/// Ask for the install, then wait for `sprite-init` to say how it went.
async fn install(phone: &Phone, version: &str) -> (UpdateResult, Duration) {
    let started = Instant::now();
    let (code, body) = phone.send("POST", "/v1/update", Some(json!({ "action": "install" }))).await;
    assert_eq!(code, 200, "{body}");
    loop {
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "the update to {version} neither installed nor rolled back"
        );
        if let Some(UpdateState { last: Some(last), .. }) = update_state(phone).await
            && last.version == version
        {
            return (last, started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_locks_nobody_and_a_broken_one_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let releases = Releases {
        dir: dir.path().join("releases"),
        secret: random_bytes(),
    };
    std::fs::create_dir_all(&releases.dir).unwrap();
    let keys_file = dir.path().join("release.keys");
    std::fs::write(&keys_file, format!("# test release key\n{}\n", release_public(&releases.secret).unwrap())).unwrap();
    let env = [
        ("SPRITE_UPDATE_URL", releases.serve().await),
        ("SPRITE_RELEASE_KEYS", keys_file.to_str().unwrap().to_string()),
    ];
    let socket = test_listener();
    let addr = socket.local_addr().unwrap();
    let broken = sibling(SPRITED, "sprite-broken");
    // A test build of sprited carries hundreds of megabytes of debug
    // information, more than a release may weigh; publish it stripped.
    let good = dir.path().join("sprited-stripped");
    let stripped = std::process::Command::new("strip").arg("-o").arg(&good).arg(SPRITED).status();
    assert!(stripped.is_ok_and(|s| s.success()), "this test needs `strip` (binutils)");

    let sprite = BoxProc::start_init(SPRITED, &data, &socket, &env).await;
    let cert_pem = cert(addr).await;
    let phone = Phone::claim(addr, &sprite.claim_link(), "Samira").await;
    let state = update_state(&phone).await.unwrap();
    assert!(state.can_update && state.last.is_none() && state.available.is_none(), "{state:?}");
    assert_eq!(state.running, env!("CARGO_PKG_VERSION"));

    // ---- a good release: swapped in, and nobody has to unlock ----
    releases.publish("0.1.1-test", 1, &good, &releases.secret);
    let (code, body) = phone.send("POST", "/v1/update", Some(json!({ "action": "check" }))).await;
    assert_eq!((code, body["available"].as_str()), (200, Some("0.1.1-test")), "{body}");
    let (last, _) = install(&phone, "0.1.1-test").await;
    assert_eq!(last.result, "installed", "{last:?}");
    assert_eq!(state_of(&phone).await, (BoxState::Ready, "Samira".to_string()), "the update locked nobody");
    assert_eq!(update_state(&phone).await.unwrap().running, "0.1.1-test");

    // ---- `sprited` on the image's PATH runs the installed release ----
    // The image's own is given as one that cannot run, to tell them apart.
    let wrapper = |data: &Path, baseline: &str, args: &[&str]| {
        let out = std::process::Command::new(sibling(SPRITED, "sprite-console"))
            .args(args)
            .env("SPRITE_DATA", data)
            .env("SPRITE_SPRITED", baseline)
            .env("SPRITE_RELEASE_KEYS", &keys_file)
            .output()
            .expect("run the wrapper");
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // The release cannot be run from where it lies, so the wrapper cannot
    // have run it by its path: it loads it as sprite-init does.
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(data.join("updates/current/sprited")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the installed release is not executable");
    }
    let version = format!("sprited {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(wrapper(&data, "/nowhere/sprited", &["--version"]), (0, version.clone()));
    let (code, out) = wrapper(&data, "/nowhere/sprited", &["devices"]);
    assert!(code == 0 && out.contains("Samira"), "the console of the box that runs: {code} {out}");
    // Without a command it shows the usage; it never starts a second box.
    let (code, out) = wrapper(&data, "/nowhere/sprited", &[]);
    assert!(code == 0 && out.contains("sprited join-code"), "{code} {out}");
    // No release installed, or one that does not check out: the image's.
    let other = dir.path().join("other");
    std::fs::create_dir_all(other.join("updates/current")).unwrap();
    assert_eq!(wrapper(&other, SPRITED, &["--version"]), (0, version.clone()));
    for file in std::fs::read_dir(data.join("updates/current")).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), other.join("updates/current").join(file.file_name())).unwrap();
    }
    assert_eq!(wrapper(&other, "/nowhere/sprited", &["--version"]), (0, version.clone()), "a whole copy runs");
    let mut bytes = std::fs::read(other.join("updates/current/sprited")).unwrap();
    bytes.push(0);
    std::fs::write(other.join("updates/current/sprited"), bytes).unwrap();
    assert_eq!(wrapper(&other, "/nowhere/sprited", &["--version"]).0, 126, "a changed release is not run");
    assert_eq!(wrapper(&other, SPRITED, &["--version"]), (0, version));

    // ---- a release that stops as soon as it starts ----
    releases.publish("0.1.2-broken", 2, &broken, &releases.secret);
    let (last, took) = install(&phone, "0.1.2-broken").await;
    assert_eq!(last.result, "rolled_back", "{last:?}");
    assert!(took < Duration::from_secs(60), "rolled back in {took:?}");
    assert_eq!(state_of(&phone).await, (BoxState::Ready, "Samira".to_string()), "the rollback locked nobody");
    assert_eq!(update_state(&phone).await.unwrap().running, "0.1.1-test");

    // ---- a release that starts and never comes up ----
    std::fs::write(data.join("hang"), "").unwrap();
    releases.publish("0.1.3-hangs", 3, &broken, &releases.secret);
    let (last, took) = install(&phone, "0.1.3-hangs").await;
    assert_eq!(last.result, "rolled_back", "{last:?}");
    assert!(took < Duration::from_secs(60), "rolled back in {took:?}");
    assert_eq!(state_of(&phone).await, (BoxState::Ready, "Samira".to_string()));

    // ---- releases the box will not even try ----
    let stranger: [u8; 32] = random_bytes();
    releases.publish("6.6.6", 9, &good, &stranger);
    let (code, body) = phone.send("POST", "/v1/update", Some(json!({ "action": "install" }))).await;
    assert_eq!(code, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("not signed by a key this box trusts"), "{body}");
    releases.publish("0.1.0-old", 1, &good, &releases.secret);
    let (code, body) = phone.send("POST", "/v1/update", Some(json!({ "action": "install" }))).await;
    assert_eq!(code, 409, "an older release, even a signed one: {body}");
    assert_eq!(update_state(&phone).await.unwrap().running, "0.1.1-test");

    // ---- restarting the container forgets the keys and keeps the release ----
    sprite.stop();
    let sprite = BoxProc::start_init(SPRITED, &data, &socket, &env).await;
    let phone = phone.at(addr, &cert_pem);
    assert_eq!(state_of(&phone).await.0, BoxState::Locked, "sprite-init held the keys in memory only");
    assert_eq!(update_state(&phone).await.unwrap().running, "0.1.1-test");
    sprite.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_box_looks_for_updates_itself_and_tells_its_admin_once() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let releases = Releases {
        dir: dir.path().join("releases"),
        secret: random_bytes(),
    };
    std::fs::create_dir_all(&releases.dir).unwrap();
    let keys_file = dir.path().join("release.keys");
    std::fs::write(&keys_file, format!("{}\n", release_public(&releases.secret).unwrap())).unwrap();
    let env = [
        ("SPRITE_UPDATE_URL", releases.serve().await),
        ("SPRITE_RELEASE_KEYS", keys_file.to_str().unwrap().to_string()),
        ("SPRITE_TEST_UPDATE_MS", "200".to_string()),
    ];
    let socket = test_listener();
    let addr = socket.local_addr().unwrap();
    let sprite = BoxProc::start_init(SPRITED, &data, &socket, &env).await;
    let phone = Phone::claim(addr, &sprite.claim_link(), "Samira").await;

    // Nobody asks the box to look.
    releases.publish("0.1.1-test", 1, Path::new(SPRITED), &releases.secret);
    let told = || async {
        let (code, body) = phone.send("GET", "/v1/notices", None).await;
        assert_eq!(code, 200, "{body}");
        body.as_array().unwrap().iter().filter(|n| n["title"] == "An update is ready").count()
    };
    let started = Instant::now();
    while told().await == 0 {
        assert!(started.elapsed() < Duration::from_secs(30), "the box never said an update is ready");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(update_state(&phone).await.unwrap().available.as_deref(), Some("0.1.1-test"));

    // It keeps looking, and says it once.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(told().await, 1);
    sprite.stop();
}
