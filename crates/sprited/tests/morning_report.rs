//! The morning report in `workflows/`, with the real plugins it reads
//! from: today's events, the week's, unread mail since yesterday and
//! the weather, laid out on a card and told in a line. The calendar,
//! the mail server and the weather service are stand-ins.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::time::Duration;

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;
use sprite_wasm::standin::MailServer;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const WORKFLOW: &str = include_str!("../../../workflows/morning-report.json");
const USER: &str = "noor@example.org";
const PASSWORD: &str = "app-password-for-tests";

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    let extra: [(&str, &[&str]); 3] = [
        ("calendar", &["refresh_ms"]),
        ("mail", &[]),
        ("weather", &["host", "geocode_url", "forecast_url"]),
    ];
    for (id, settings) in extra {
        std::fs::copy(from.join(format!("{id}.wasm")), dir.join(format!("{id}.wasm"))).expect("fetch the plugins first: scripts/fetch-plugins.sh");
        let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join(format!("{id}.json"))).unwrap()).unwrap();
        if settings.contains(&"host") {
            manifest["hosts"] = json!(["{host}"]);
            manifest["settings"] = json!([]);
        }
        for name in settings {
            manifest["settings"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": name, "label": name, "default": "" }));
        }
        std::fs::write(dir.join(format!("{id}.json")), manifest.to_string()).unwrap();
    }
    dir.to_str().unwrap().to_string()
}

fn mail(from: &str, subject: &str, sent: chrono::DateTime<chrono::Utc>) -> String {
    format!(
        "From: {from} <someone@example.org>\r\nTo: Noor <{USER}>\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{}@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello.\r\n",
        sent.to_rfc2822(),
        subject.to_lowercase().replace(' ', "-")
    )
}

/// A calendar and a weather service.
async fn services() -> std::net::SocketAddr {
    let today = chrono::Utc::now().date_naive();
    let at = |days: i64, time: &str| format!("{}T{time}Z", (today + chrono::Duration::days(days)).format("%Y%m%d"));
    let event = |uid: &str, title: &str, days: i64, time: &str| {
        format!(
            "BEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:{title}\r\nDTSTART:{}\r\nDTEND:{}\r\nEND:VEVENT\r\n",
            at(days, time),
            at(days, "235900")
        )
    };
    let calendar = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Home\r\n{}{}{}{}BEGIN:VEVENT\r\nUID:bins\r\nSUMMARY:Bins out\r\nDTSTART;VALUE=DATE:{}\r\nDTEND;VALUE=DATE:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        event("dentist", "Dentist", 0, "140000"),
        event("standup", "Standup", 0, "090000"),
        event("dinner", "Dinner with Samira", 2, "180000"),
        event("far", "Holiday", 20, "090000"),
        today.format("%Y%m%d"),
        (today + chrono::Duration::days(1)).format("%Y%m%d"),
    );
    let app = Router::new()
        .route("/home.ics", get(move || async move { calendar }))
        .route(
            "/geo",
            get(|| async { Json(json!({ "results": [{ "name": "Amsterdam", "admin1": "North Holland", "country": "Netherlands", "latitude": 52.37, "longitude": 4.9 }] })) }),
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
    for _ in 0..400 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 40 seconds for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_day_is_laid_out_on_a_card_and_told_in_a_line() {
    let dir = tempfile::tempdir().unwrap();
    let addr = services().await;
    let now = chrono::Utc::now();
    let server = MailServer::start(
        USER,
        PASSWORD,
        &[
            mail("Samira Haddad", "The boiler is fixed", now - chrono::Duration::hours(2)),
            mail("The library", "Your books are due", now - chrono::Duration::hours(5)),
            mail("Old news", "Last week", now - chrono::Duration::days(6)),
        ],
    )
    .await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    // The times below are said in UTC.
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);

    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "weather", "name": "", "settings": { "host": addr.to_string(), "geocode_url": format!("http://{addr}/geo"), "forecast_url": format!("http://{addr}/forecast") } }),
        )
        .await;
    let home: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "calendar", "name": "Home", "settings": { "url": format!("http://{addr}/home.ics"), "refresh_ms": "300" } }),
        )
        .await;
    let post: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor" } }),
        )
        .await;
    until(
        "the calendar",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", home.id)).await,
        |s| s.items >= 5,
    )
    .await;
    until(
        "the mail",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", post.id)).await,
        |s| s.items >= 3,
    )
    .await;

    // As shipped it runs each morning; here, at once.
    let mut workflow: Value = serde_json::from_str(WORKFLOW).unwrap();
    assert_eq!(workflow["start"]["every"]["at"], "06:30");
    workflow["start"] = json!({ "now": true });
    let made: WorkflowInfo = phone.post("/v1/workflows", workflow).await;

    let cards = until("the card", async || phone.get::<Vec<Card>>("/v1/cards").await, |c| !c.is_empty()).await;
    let card = &cards[0];
    assert_eq!(card.name, "Today");
    assert_eq!(card.headline, "2 planned, 2 unread");
    let day = (now + chrono::Duration::days(2)).format("%A %-d %B");
    let want = format!(
        "overcast, 1.5° to 6.0°, 70% chance of rain.\n\nToday\n- Bins out (all day)\n- 09:00 Standup\n- 14:00 Dentist\n\nThis week\n- {day}, 18:00 Dinner with Samira\n\nUnread mail since yesterday\n- The library: Your books are due\n- Samira Haddad: The boiler is fixed\n"
    );
    assert_eq!(card.text, want);
    assert!(card.until > now.timestamp() as u64 + 19 * 3600);

    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert_eq!(notices[0].title, "Good morning");
    assert_eq!(notices[0].text, "2 planned today, 2 unread mail. overcast, up to 6.0°.");
    let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", made.id)).await;
    assert_eq!(info.recent[0].outcome, "done", "{:?}", info.recent[0].steps);

    // As shipped, on its schedule: nothing until morning, unless the person asks for it now.
    let shipped: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(WORKFLOW).unwrap()).await;
    assert!(shipped.on_demand && shipped.runs == 0);
    let one = format!("/v1/workflows/{}", shipped.id);
    assert_eq!(phone.send("POST", &one, Some(json!({ "run": true }))).await.0, 200);
    let ran = until(
        "the run asked for",
        async || phone.get::<WorkflowInfo>(&one).await,
        |w| w.runs == 1 && w.active == 0,
    )
    .await;
    assert_eq!(
        (ran.recent[0].outcome.as_str(), ran.recent[0].started_by.as_str()),
        ("done", "You asked for it")
    );
    assert_eq!(phone.get::<Vec<Notice>>("/v1/notices").await.len(), 2);
    // Once asked is once run, and the schedule is still to come.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(phone.get::<WorkflowInfo>(&one).await.runs, 1);
}
