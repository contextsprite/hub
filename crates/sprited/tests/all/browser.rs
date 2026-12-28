//! The real authenticated API and durable mailbox, with a stand-in phone.
use serde_json::json;
use sprite_proto::*;
use sprite_testkit::*;
use sprited::{browser, hub::Hub};
use std::{sync::Arc, time::Duration};

struct BoxTest {
    _dir: tempfile::TempDir,
    hub: Arc<Hub>,
    phone: Arc<Phone>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for BoxTest {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn setup() -> BoxTest {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let addr = socket.local_addr().unwrap();
    let hub = Hub::open(&sprited::Config::new(dir.path(), addr), None).unwrap();
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem(hub.cert_pem.clone().into_bytes(), hub.key_pem.clone().into_bytes())
        .await
        .unwrap();
    let app = sprited::api::router(hub.clone());
    let task = tokio::spawn(async move {
        axum_server::from_tcp_rustls(socket, tls).unwrap().serve(app.into_make_service()).await.unwrap();
    });
    wait_until_up(addr).await;
    let link = ClaimLink::parse(std::fs::read_to_string(dir.path().join("claim.txt")).unwrap().lines().nth(1).unwrap()).unwrap();
    let phone = Arc::new(Phone::claim(addr, &link, "Person").await);
    BoxTest { _dir: dir, hub, phone, task }
}
fn command(id: &str, session: &str) -> BrowserStep {
    BrowserStep {
        id: id.into(),
        session: session.into(),
        executor: "in_app".into(),
        device: String::new(),
        model: "test-model".into(),
        why: "Read the page".into(),
        confirm: false,
        action: BrowserOp::Read,
    }
}
fn run(t: &BoxTest, s: BrowserStep) -> tokio::task::JoinHandle<Result<BrowserSeen, String>> {
    let hub = t.hub.clone();
    let p = t.phone.person_id.clone();
    let store = hub.store(&p).unwrap();
    tokio::spawn(async move { browser::step(&hub, &p, &store, s).await })
}
async fn listening(t: &BoxTest) -> tokio::task::JoinHandle<Option<BrowserDelivery>> {
    let phone = t.phone.clone();
    let poll = tokio::spawn(async move { phone.get("/v1/browser/next?wait=5&executor=in_app").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    poll
}
fn success(d: &BrowserDelivery) -> BrowserSeen {
    let mut r = BrowserSeen::failed(d, "", "", BrowserExecution::Executed);
    r.ok = true;
    r.outline = "h1 A page".into();
    r.url = "https://example.com/page?token=hidden#secret".into();
    r
}

#[tokio::test(flavor = "multi_thread")]
async fn delivery_is_owned_deduplicated_and_logged() {
    let t = setup().await;
    let store = t.hub.store(&t.phone.person_id).unwrap();
    assert!(run(&t, command("absent", "task")).await.unwrap().unwrap_err().contains("not open"));
    // Asked for between two polls of an open app: the next poll gets it.
    let cmd = command("first", "task");
    let work = run(&t, cmd.clone());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let poll = listening(&t).await;
    let d = poll.await.unwrap().unwrap();
    assert!(
        run(&t, command("other", "another"))
            .await
            .unwrap()
            .unwrap_err()
            .contains("another browser session")
    );
    assert!(run(&t, command("busy", "task")).await.unwrap().unwrap_err().contains("still running"));
    let again: Option<BrowserDelivery> = t.phone.get("/v1/browser/next?wait=0").await;
    assert_eq!(again.unwrap(), d);
    let mut changed = cmd.clone();
    changed.why = "Different".into();
    assert!(run(&t, changed).await.unwrap().unwrap_err().contains("different action"));
    let seen = success(&d);
    assert!(browser::done(&store, "another-device", seen.clone()).is_err());
    let mut wrong = seen.clone();
    wrong.session = "elsewhere".into();
    assert!(browser::done(&store, &t.phone.device_id, wrong).is_err());
    let _: serde_json::Value = t.phone.post("/v1/browser/done", &seen).await;
    let kept = work.await.unwrap().unwrap();
    assert_eq!(kept.url, "https://example.com/page");
    let _: serde_json::Value = t.phone.post("/v1/browser/done", &seen).await;
    assert_eq!(run(&t, cmd).await.unwrap().unwrap(), kept);
    let history: Vec<BrowserRecord> = t.phone.get("/v1/browser/steps?session=task&limit=10").await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].result.as_ref(), Some(&kept));
    let log = store.access_log(10).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].tool, "browser:read");
    assert_eq!(store.access_sent(log[0].id).unwrap().unwrap().sent, "h1 A page");
    let _: serde_json::Value = t
        .phone
        .post("/v1/browser/session", json!({"session":"task","executor":"in_app","state":"paused"}))
        .await;
    assert!(run(&t, command("paused", "task")).await.unwrap().unwrap_err().contains("took over"));
    let _: serde_json::Value = t
        .phone
        .post("/v1/browser/session", json!({"session":"task","executor":"in_app","state":"active"}))
        .await;
    let work = run(&t, command("failed", "task"));
    let d: Option<BrowserDelivery> = t.phone.get("/v1/browser/next?wait=5").await;
    let r = BrowserSeen::failed(&d.unwrap(), "refused", "this field is for the person to fill in", BrowserExecution::NotExecuted);
    let _: serde_json::Value = t.phone.post("/v1/browser/done", &r).await;
    assert!(!work.await.unwrap().unwrap().ok);
}

#[tokio::test(flavor = "multi_thread")]
async fn sites_and_payload_limits_are_enforced() {
    let t = setup().await;
    let (status, body) = t.phone.send("PUT", "/v1/browser/sites", Some(json!(["EXAMPLE.com", "example.com"]))).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!(["example.com"]));
    assert_eq!(t.phone.get::<Vec<String>>("/v1/browser/sites").await, vec!["example.com"]);
    for host in ["*.example.com", "example.com/path", "example.com:8443"] {
        assert_eq!(t.phone.send("PUT", "/v1/browser/sites", Some(json!([host]))).await.0, 400);
    }
    let poll = listening(&t).await;
    let work = run(&t, command("large", "limits"));
    let d = poll.await.unwrap().unwrap();
    let mut r = success(&d);
    r.outline = "x".repeat(20_001);
    assert_eq!(t.phone.send("POST", "/v1/browser/done", Some(serde_json::to_value(&r).unwrap())).await.0, 400);
    r = success(&d);
    r.shot = Some("picture".into());
    assert_eq!(t.phone.send("POST", "/v1/browser/done", Some(serde_json::to_value(&r).unwrap())).await.0, 400);
    let _: serde_json::Value = t
        .phone
        .post("/v1/browser/session", json!({"session":"limits","executor":"in_app","state":"ended"}))
        .await;
    assert_eq!(work.await.unwrap().unwrap().execution, BrowserExecution::Unknown);
    assert_eq!(
        t.phone
            .send("POST", "/v1/browser/done", Some(serde_json::to_value(success(&d)).unwrap()))
            .await
            .0,
        400
    );
    let _: serde_json::Value = t
        .phone
        .post("/v1/browser/session", json!({"session":"limits","executor":"in_app","state":"ended"}))
        .await;
    assert!(run(&t, command("late", "limits")).await.unwrap().unwrap_err().contains("ended"));
}
