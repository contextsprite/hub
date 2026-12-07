//! Workflows that use the tools of plugins: a run stops for a tool,
//! keeps its answer, and carries on; a state polls a tool and its checks
//! look at what came back; a tool that changes things waits for the
//! person's yes; a tool that cannot answer says so in the run.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::time::Duration;

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

/// The real Weather component, pointed at a stand-in service, and with
/// one more action in its manifest that needs the person's approval.
fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("weather.wasm"), dir.join("weather.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join("weather.json")).unwrap()).unwrap();
    manifest["hosts"] = json!(["{host}"]);
    manifest["settings"] = json!([
        { "name": "host", "label": "Host", "default": "" },
        { "name": "geocode_url", "label": "Geocoding", "default": "" },
        { "name": "forecast_url", "label": "Forecast", "default": "" },
    ]);
    let mut seed = manifest["actions"][0].clone();
    seed["name"] = json!("seed_clouds");
    seed["approval"] = json!("always");
    manifest["actions"].as_array_mut().unwrap().push(seed);
    std::fs::write(dir.join("weather.json"), manifest.to_string()).unwrap();
    for file in ["location.wasm", "location.json"] {
        std::fs::copy(from.join(file), dir.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    dir.to_str().unwrap().to_string()
}

async fn service() -> std::net::SocketAddr {
    let app = Router::new()
        .route(
            "/geo",
            get(|| async { Json(json!({ "results": [{ "name": "Utrecht", "admin1": "Utrecht", "country": "Netherlands", "latitude": 52.0908, "longitude": 5.1222 }] })) }),
        )
        .route(
            "/forecast",
            get(|| async {
                Json(json!({
                    "current": { "time": "2030-01-05T09:00", "temperature_2m": 4.5, "apparent_temperature": 1.0, "weather_code": 61, "precipitation": 0.4, "wind_speed_10m": 18.0 },
                    "daily": {
                        "time": ["2030-01-05"], "weather_code": [3], "temperature_2m_max": [6.0], "temperature_2m_min": [1.5],
                        "precipitation_probability_max": [70], "precipitation_sum": [2.1], "wind_speed_10m_max": [25.0],
                        "sunrise": ["2030-01-05T08:45"], "sunset": ["2030-01-05T16:44"]
                    }
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..300 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 30 seconds for {what}");
}

fn steps(run: &WfRun) -> Vec<&str> {
    run.steps.iter().map(|s| s.text.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_uses_tools_polls_and_asks_before_changing_things() {
    let dir = tempfile::tempdir().unwrap();
    let addr = service().await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let place = json!({ "place": "{town}", "days": 1 });
    let look = |name: &str| {
        json!({
            "name": name,
            "start": { "now": true },
            "initial": "LOOK",
            "states": {
                "LOOK": {
                    "entry": [{ "set": { "town": "Utrecht" } }, { "call": "weather.forecast", "args": place, "save": "w" }, { "tell": "Now in {w.place}: {w.now.conditions}" }],
                    "always": [{ "target": "WATCH" }],
                },
                "WATCH": {
                    "poll": { "tool": "weather.forecast", "args": place, "every": "5m", "save": "later" },
                    "checks": [{ "if": { "field": "later.now.conditions", "op": "contains", "value": "rain" }, "target": "END" }],
                    "stale": { "after": "1h", "target": "END" },
                },
                "END": { "entry": [{ "tell": "Sunset at {later.days.0.sunset}" }], "final": true },
            },
        })
    };
    let one = async |id: &str| phone.get::<WorkflowInfo>(&format!("/v1/workflows/{id}")).await;

    // ---- what the box refuses ----
    let mut wrong = look("x");
    wrong["states"]["LOOK"]["entry"][1]["call"] = json!("weather.almanac");
    wrong["states"]["WATCH"]["poll"]["tool"] = json!("weather.seed_clouds");
    let (status, said) = phone.send("POST", "/v1/workflows", Some(wrong)).await;
    let said = said["error"].as_str().unwrap().to_string();
    assert_eq!(status, 400);
    assert!(
        said.contains("no plugin on this box has the tool \"weather.almanac\"") && said.contains("\"weather.seed_clouds\" changes things; a poll only reads"),
        "{said}"
    );

    // ---- the plugin is not set up: the run says so and carries on ----
    let early: WorkflowInfo = phone.post("/v1/workflows", look("Too early")).await;
    let waits = |w: &WorkflowInfo| w.recent.first().is_some_and(|r| r.state == "WATCH" && r.wake_at > 0);
    let early = until("the run without a source", async || one(&early.id).await, waits).await;
    let run = &early.recent[0];
    assert_eq!(
        steps(run).iter().filter(|s| s.starts_with("Could not use")).count(),
        2,
        "the call and the first poll: {:?}",
        run.steps
    );
    assert!(
        steps(run)
            .iter()
            .any(|s| s.starts_with("Could not use weather forecast: Weather is not set up")),
        "{:?}",
        run.steps
    );
    assert!(run.vars["w.error"].as_str().unwrap().contains("not set up"), "{:?}", run.vars);
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert!(notices.iter().any(|n| n.title == "Now in ?: ?"), "{notices:?}");

    // ---- set up: a call, then a poll whose check holds on the first answer ----
    let settings = json!({ "host": addr.to_string(), "geocode_url": format!("http://{addr}/geo"), "forecast_url": format!("http://{addr}/forecast") });
    let _: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": settings }))
        .await;
    let rain: WorkflowInfo = phone.post("/v1/workflows", look("Rain")).await;
    let rain = until(
        "the run with the weather",
        async || one(&rain.id).await,
        |w| w.recent.first().is_some_and(|r| r.ended_at > 0),
    )
    .await;
    let run = &rain.recent[0];
    assert_eq!(run.outcome, "done", "{:?}", run.steps);
    assert_eq!(steps(run).iter().filter(|s| **s == "Used weather forecast.").count(), 2, "{:?}", run.steps);
    assert_eq!(run.vars["w.now.conditions"], "light rain");
    assert_eq!(run.vars["later.days.0.sunset"], "16:44");
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    let titles: Vec<&str> = notices.iter().map(|n| n.title.as_str()).collect();
    assert!(
        titles.contains(&"Now in Utrecht, Utrecht, Netherlands: light rain") && titles.contains(&"Sunset at 16:44"),
        "{titles:?}"
    );

    // ---- a poll whose check does not hold waits for the next look ----
    let mut dry = look("Dry");
    dry["states"]["WATCH"]["checks"][0]["if"]["value"] = json!("sunshine");
    let dry: WorkflowInfo = phone.post("/v1/workflows", dry).await;
    let dry = until("the run that keeps looking", async || one(&dry.id).await, waits).await;
    let run = &dry.recent[0];
    let wait = run.wake_at as i64 - run.started_at as i64;
    assert!((295..=310).contains(&wait), "looks again in five minutes, not {wait} s");
    assert_eq!(run.vars["later.now.conditions"], "light rain");

    // ---- a tool that changes things: the box puts the person's yes in front ----
    let seeds = json!({
        "name": "Seed",
        "start": { "now": true },
        "initial": "SEED",
        "states": {
            "SEED": { "entry": [{ "call": "weather.seed_clouds", "args": { "place": "Utrecht" }, "save": "s" }], "always": [{ "target": "END" }] },
            "END": { "final": true },
        },
    });
    let seed: WorkflowInfo = phone.post("/v1/workflows", seeds).await;
    assert_eq!(seed.def["initial"], "ASK_SEED", "{}", seed.def);
    let seed = until(
        "the question",
        async || one(&seed.id).await,
        |w| w.recent.first().is_some_and(|r| !r.question.is_empty()),
    )
    .await;
    let run = &seed.recent[0];
    assert!(
        !steps(run).iter().any(|s| s.contains("weather seed clouds")),
        "nothing is done before the yes: {:?}",
        run.steps
    );
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", run.id), json!({ "word": "yes" })).await;
    let seed = until(
        "the run after the yes",
        async || one(&seed.id).await,
        |w| w.recent.first().is_some_and(|r| r.ended_at > 0),
    )
    .await;
    let run = &seed.recent[0];
    // The component has no such action: what matters is that it was asked, and only then.
    assert!(steps(run).iter().any(|s| s.contains("use weather seed clouds")), "{:?}", run.steps);
    assert_eq!(run.outcome, "done");
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_reads_its_connections_and_lays_them_out() {
    let dir = tempfile::tempdir().unwrap();
    let addr = service().await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let settings = json!({ "host": addr.to_string(), "geocode_url": format!("http://{addr}/geo"), "forecast_url": format!("http://{addr}/forecast") });
    let _: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": settings }))
        .await;
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    let items = format!("/v1/sources/{}/items", source.id);
    let fixes = json!({ "kind": "location", "items": [
        { "id": "a", "at": now() - 3 * 86_400, "title": "Arrived at Gym", "fields": { "arrived": "Gym" } },
        { "id": "b", "at": now() - 60, "title": "Arrived at Office", "fields": { "arrived": "Office" } },
        { "id": "c", "at": now() - 30, "title": "Left Office", "fields": { "left": "Office" } },
        { "id": "d", "at": now() - 10, "title": "Arrived at Home", "fields": { "arrived": "Home" } },
    ] });
    assert_eq!(phone.send("POST", &items, Some(fixes)).await.0, 200);

    let summary = |from: &str| {
        json!({
            "name": "Where I went",
            "start": { "now": true },
            "connections": {
                "arrivals": { "items": "location", "where": { "field": "arrived", "op": "exists" }, "from": from },
                "trains": { "items": "location", "where": { "field": "arrived", "value": "Station" } },
                "weather": { "tool": "weather.forecast", "args": { "place": "Utrecht", "days": 1 } },
            },
            "templates": {
                "page": "{arrivals.count} places.\n{#arrivals}- {arrived} ({title})\n{/arrivals}{#trains}never{/trains}{^trains}No trains.\n{/trains}Now: {weather.now.conditions}. {missing}",
            },
            "initial": "TELL",
            "states": {
                "TELL": {
                    "entry": [{ "read": ["arrivals", "weather", "trains"] }, { "tell": "Today", "template": "page" }, { "note": "Places", "template": "page" }],
                    "always": [{ "if": { "field": "arrivals.count", "op": "gt", "value": 1 }, "target": "MANY" }, { "target": "END" }],
                },
                "MANY": { "entry": [{ "tell": "Busy day" }], "always": [{ "target": "END" }] },
                "END": { "final": true },
            },
        })
    };

    // ---- what the box refuses ----
    let mut wrong = summary("today");
    wrong["connections"]["arrivals"]["items"] = json!("fax");
    wrong["connections"]["arrivals"]["from"] = json!("whenever");
    wrong["connections"]["weather"]["tool"] = json!("weather.seed_clouds");
    wrong["templates"]["page"] = json!("{#arrivals} never closed");
    wrong["states"]["TELL"]["entry"][0]["read"] = json!(["arrivals", "nothing"]);
    wrong["states"]["MANY"]["entry"][0]["template"] = json!("letter");
    let (status, said) = phone.send("POST", "/v1/workflows", Some(wrong)).await;
    let said = said["error"].as_str().unwrap().to_string();
    assert_eq!(status, 400);
    for part in [
        "connection arrivals: no source on this box brings in \"fax\"",
        "connection arrivals: from is now, today or tomorrow",
        "\"weather.seed_clouds\" changes things; a connection only reads",
        "template page: {#arrivals} is never closed",
        "there is no connection \"nothing\" to read",
        "there is no template \"letter\"",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }

    // ---- since three days ago: every arrival, oldest first, then the weather ----
    let made: WorkflowInfo = phone.post("/v1/workflows", summary("today - 5d")).await;
    assert!(
        made.lines.iter().any(|l| l.text.starts_with("Can read arrivals: location items where arrived")),
        "{:?}",
        made.lines
    );
    let one = async |id: &str| phone.get::<WorkflowInfo>(&format!("/v1/workflows/{id}")).await;
    let done = until(
        "the summary",
        async || one(&made.id).await,
        |w| w.recent.first().is_some_and(|r| r.ended_at > 0),
    )
    .await;
    let run = &done.recent[0];
    assert_eq!(run.outcome, "done", "{:?}", run.steps);
    let want = "3 places.\n- Gym (Arrived at Gym)\n- Office (Arrived at Office)\n- Home (Arrived at Home)\nNo trains.\nNow: light rain. ";
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    let today = notices.iter().find(|n| n.title == "Today").expect("the summary was told");
    assert_eq!(today.text, want);
    assert!(notices.iter().any(|n| n.title == "Busy day"), "its count is there for conditions: {notices:?}");
    let notes: NoteList = phone.get("/v1/notes").await;
    assert_eq!(notes.notes.iter().filter(|n| n.title == "Places").count(), 1);
    assert!(
        steps(run).contains(&"Read arrivals: 3 found.") && steps(run).contains(&"Read trains: 0 found."),
        "{:?}",
        run.steps
    );
}
