//! The leave-on-time workflow in `workflows/`, with the real plugins it
//! builds on: a calendar event with a place starts a run three hours
//! ahead, whether the event was on the box already or comes in later;
//! the run plans the drive from where the person is, looks up the delay
//! on that road, and shows a card with when to leave and the route; ten
//! minutes before that it tells them. The services are stand-ins.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::RawQuery, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const WORKFLOW: &str = include_str!("../../../../workflows/leave-on-time.json");

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    let extra: [(&str, &[&str]); 4] = [
        ("calendar", &["refresh_ms"]),
        ("location", &[]),
        ("transitous", &["host", "plan_url", "geocode_url"]),
        ("traffic-nl", &["host", "sites_url", "live_url", "incidents_url"]),
    ];
    for (id, settings) in extra {
        std::fs::copy(from.join(format!("{id}.wasm")), dir.join(format!("{id}.wasm"))).expect("fetch the plugins first: scripts/fetch-plugins.sh");
        let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join(format!("{id}.json"))).unwrap()).unwrap();
        if settings.contains(&"host") {
            manifest["hosts"] = json!(["{host}"]);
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

fn packed(text: &str) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(text.as_bytes()).unwrap();
    out.finish().unwrap()
}

/// A line the way route plugins give it.
fn encode(points: &[(f64, f64)], precision: i32) -> String {
    let factor = 10f64.powi(precision);
    let mut out = String::new();
    let (mut lat0, mut lon0) = (0i64, 0i64);
    for (lat, lon) in points {
        let (lat, lon) = ((lat * factor).round() as i64, (lon * factor).round() as i64);
        for mut v in [lat - lat0, lon - lon0] {
            v = if v < 0 { !(v << 1) } else { v << 1 };
            while v >= 0x20 {
                out.push((((0x20 | (v & 0x1f)) + 63) as u8) as char);
                v >>= 5;
            }
            out.push(((v + 63) as u8) as char);
        }
        (lat0, lon0) = (lat, lon);
    }
    out
}

fn event(uid: &str, title: &str, start: chrono::DateTime<chrono::Utc>, place: Option<&str>) -> String {
    let stamp = |t: chrono::DateTime<chrono::Utc>| t.format("%Y%m%dT%H%M%SZ").to_string();
    let place = place.map(|p| format!("LOCATION:{p}\r\n")).unwrap_or_default();
    format!(
        "BEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:{title}\r\nDTSTART:{}\r\nDTEND:{}\r\n{place}END:VEVENT\r\n",
        stamp(start),
        stamp(start + chrono::Duration::hours(1))
    )
}

/// A calendar, a route planner and NDW in one: a straight road north
/// with one slow stretch (three minutes) and an accident on it, twenty
/// minutes' drive without traffic.
async fn services(calendar: Arc<Mutex<String>>, asked: Arc<Mutex<Vec<String>>>) -> std::net::SocketAddr {
    let line = encode(&[(52.0, 5.0), (52.025, 5.0), (52.05, 5.0)], 6);
    let point = |lat: f64| format!("<pointCoordinates><latitude>{lat}</latitude><longitude>5.0</longitude></pointCoordinates>");
    let sites = packed(&format!(
        r#"<payload><measurementSiteRecord id="ON" version="1"><measurementSiteName><values><value lang="nl">A2 north</value></values></measurementSiteName>
<measurementSpecificCharacteristics><measurementSpecificCharacteristics><specificMeasurementValueType>travelTimeInformation</specificMeasurementValueType></measurementSpecificCharacteristics></measurementSpecificCharacteristics>
<measurementSiteLocation><linearExtension><linearByCoordinatesExtension>{}{}</linearByCoordinatesExtension></linearExtension></measurementSiteLocation></measurementSiteRecord></payload>"#,
        point(52.005),
        point(52.015)
    ));
    let live = packed(
        r#"<payload><siteMeasurements><measurementSiteReference id="ON" version="1"/><measuredValue index="1"><measuredValue><basicData>
<travelTime><duration>240</duration></travelTime><basicDataReferenceValue><travelTimeData><travelTime><duration>60</duration></travelTime></travelTimeData></basicDataReferenceValue>
</basicData></measuredValue></measuredValue></siteMeasurements></payload>"#,
    );
    let incidents = packed(
        r#"<payload><situation><situationRecord xsi:type="Accident" id="a"><groupOfLocations>
<pointByCoordinates><pointCoordinates><latitude>52.013</latitude><longitude>5.0001</longitude></pointCoordinates></pointByCoordinates>
</groupOfLocations></situationRecord></situation></payload>"#,
    );
    let (a, b) = (asked.clone(), asked);
    let app = Router::new()
        .route(
            "/home.ics",
            get(move || async move {
                format!(
                    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Home\r\n{}END:VCALENDAR\r\n",
                    calendar.lock().unwrap()
                )
            }),
        )
        .route(
            "/geocode",
            get(move |RawQuery(q): RawQuery| async move {
                a.lock().unwrap().push(format!("geocode?{}", q.unwrap_or_default()));
                Json(json!([{ "name": "The office", "lat": 52.05, "lon": 5.0, "areas": [] }]))
            }),
        )
        .route(
            "/plan",
            get(move |RawQuery(q): RawQuery| async move {
                b.lock().unwrap().push(format!("plan?{}", q.unwrap_or_default()));
                // By public transport: a train that leaves in three minutes.
                let at = |minutes: i64| {
                    (chrono::Utc::now() + chrono::Duration::minutes(minutes))
                        .format("%Y-%m-%dT%H:%M:%SZ")
                        .to_string()
                };
                let train = json!({ "mode": "RAIL", "routeShortName": "IC", "duration": 1500, "startTime": at(3), "endTime": at(28),
                                    "from": { "name": "Here" }, "to": { "name": "There" } });
                Json(json!({
                    "direct": [{ "duration": 1200, "legs": [{ "distance": 5500, "legGeometry": { "points": line, "precision": 6 } }] }],
                    "itineraries": [{ "startTime": at(3), "endTime": at(28), "legs": [train] }],
                }))
            }),
        )
        .route("/sites", get(move || async move { sites }))
        .route("/live", get(move || async move { live }))
        .route("/incidents", get(move || async move { incidents }));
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

fn in_minutes(minutes: i64) -> chrono::DateTime<chrono::Utc> {
    // On the minute, so the times on the card are easy to say.
    let at = chrono::Utc::now() + chrono::Duration::minutes(minutes);
    chrono::DateTime::from_timestamp(at.timestamp() / 60 * 60, 0).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_meeting_with_a_place_shows_when_to_leave_and_tells_in_time() {
    let dir = tempfile::tempdir().unwrap();
    let (far, near) = (in_minutes(90), in_minutes(36));
    // On the box before the workflow is: a meeting within three hours, one
    // without a place, one tomorrow, and one that has begun.
    let calendar = Arc::new(Mutex::new(
        event("review", "Review", far, Some("The office, Utrecht"))
            + &event("call", "Call", in_minutes(60), None)
            + &event("later", "Dinner", in_minutes(26 * 60), Some("A restaurant"))
            + &event("begun", "Standup", in_minutes(-10), Some("The office, Utrecht")),
    ));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let addr = services(calendar.clone(), asked.clone()).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    // The times below are said in UTC.
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);

    // The person's sources: where they are, their calendar, routes, traffic.
    let location: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    let now = chrono::Utc::now().timestamp();
    let fix = json!({ "kind": "location", "items": [{ "id": "fix-1", "at": now, "title": "52.000, 5.000", "fields": { "lat": 52.0, "lon": 5.0, "accuracy_m": 20 } }] });
    let (status, _) = phone.send("POST", &format!("/v1/sources/{}/items", location.id), Some(fix)).await;
    assert_eq!(status, 200);
    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "transitous", "name": "", "settings": { "host": addr.to_string(), "plan_url": format!("http://{addr}/plan"), "geocode_url": format!("http://{addr}/geocode"), "timezone": "UTC", "car_factor": "1.0" } }),
        )
        .await;
    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({
                "connector": "traffic-nl", "name": "",
                "settings": { "host": addr.to_string(), "sites_url": format!("http://{addr}/sites"), "live_url": format!("http://{addr}/live"), "incidents_url": format!("http://{addr}/incidents") },
                "room": { "download_mb": 16, "keep_mb": 16, "memory_mb": 128 },
            }),
        )
        .await;
    let home: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "calendar", "name": "Home", "settings": { "url": format!("http://{addr}/home.ics"), "refresh_ms": "300" } }),
        )
        .await;
    until(
        "the calendar",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", home.id)).await,
        |s| s.items >= 4,
    )
    .await;

    // Switched on, it takes the meeting that is already within its look ahead.
    let workflow: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(WORKFLOW).unwrap()).await;
    assert!(
        workflow.lines.iter().any(|l| l.text.contains("3 h before the time of an event item")),
        "{:?}",
        workflow.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
    let cards = until("the card", async || phone.get::<Vec<Card>>("/v1/cards").await, |c| !c.is_empty()).await;
    let card = &cards[0];
    // Twenty minutes' drive, three of traffic, five to spare.
    let leave = far - chrono::Duration::minutes(28);
    assert_eq!(card.name, "Review");
    assert_eq!(card.headline, format!("Leave at {}", leave.format("%H:%M")));
    assert_eq!(card.text, "20 min by car to The office, Utrecht, 3 min of traffic now.");
    assert!(!card.urgent);
    assert_eq!(card.until, far.timestamp() as u64);
    let map = card.map.as_ref().unwrap();
    assert_eq!((map.precision, map.from.as_str(), map.to.as_str()), (6, "You", "Review"));
    assert!(!map.line.is_empty());
    let kinds: Vec<&str> = map.marks.iter().map(|m| m.kind.as_str()).collect();
    assert!(kinds.contains(&"accident"), "{:?}", map.marks);
    assert!(map.marks.iter().any(|m| m.label == "A2 north"), "{:?}", map.marks);

    let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", workflow.id)).await;
    // One run: not for the call without a place, the dinner tomorrow, or what has begun.
    assert_eq!(info.runs, 1, "{:?}", info.recent.iter().map(|r| &r.started_by).collect::<Vec<_>>());
    assert_eq!(info.recent[0].state, "WAIT");
    {
        let asked = asked.lock().unwrap();
        assert!(
            asked
                .iter()
                .any(|a| a.starts_with("geocode?text=The%20office,%20Utrecht&place=52.00000,5.00000")),
            "{asked:?}"
        );
        let plan = asked.iter().find(|a| a.starts_with("plan?")).unwrap();
        assert!(
            plan.contains("fromPlace=52.00000,5.00000") && plan.contains("toPlace=52.05000,5.00000") && plan.contains("arriveBy=true"),
            "{plan}"
        );
    }
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert!(notices.is_empty(), "it does not tell before it is time");

    // A meeting comes into the calendar that is nearer than the look ahead,
    // and so near that it is time to say so: 36 minutes off, leave in 8.
    *calendar.lock().unwrap() += &event("visit", "Visit", near, Some("The office, Utrecht"));
    let notices = until("the notice", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| !n.is_empty()).await;
    let leave = near - chrono::Duration::minutes(28);
    assert_eq!(notices[0].title, format!("Leave at {} for Visit", leave.format("%H:%M")));
    assert_eq!(notices[0].text, "20 min by car to The office, Utrecht, 3 min of traffic now.");
    // The notice carries the route and what is on it, to show as a map.
    let shown = notices[0].map.as_ref().unwrap();
    assert_eq!((shown.precision, shown.to.as_str()), (6, "Visit"));
    assert!(!shown.line.is_empty() && shown.marks.iter().any(|m| m.kind == "accident"), "{shown:?}");
    // One push names the notice; a phone asks for it by number.
    let one: Notice = phone.get(&format!("/v1/notices/{}", notices[0].seq)).await;
    assert_eq!(one.map, notices[0].map);
    // The card is now about the nearer meeting, and urgent.
    let cards = until(
        "the urgent card",
        async || phone.get::<Vec<Card>>("/v1/cards").await,
        |c| c.first().is_some_and(|c| c.urgent),
    )
    .await;
    assert_eq!((cards.len(), cards[0].name.as_str()), (1, "Visit"));
    let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", workflow.id)).await;
    assert_eq!(info.runs, 2);

    // They would rather take the train: the run plans that instead and says when to leave.
    let visit = info.recent.iter().find(|r| r.state == "TOLD").expect("the run that told").clone();
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", visit.id), json!({ "word": "train" })).await;
    let notices = until(
        "the train",
        async || phone.get::<Vec<Notice>>("/v1/notices").await,
        |n| n.iter().any(|n| n.title.starts_with("By public transport: leave at")),
    )
    .await;
    assert!(
        notices.iter().any(|n| n.text == "25 min to The office, Utrecht."),
        "{:?}",
        notices.iter().map(|n| &n.text).collect::<Vec<_>>()
    );
    // Leaving is five minutes before a train three minutes off: it is time, and it says so.
    until(
        "time to leave",
        async || phone.get::<Vec<Notice>>("/v1/notices").await,
        |n| n.iter().any(|n| n.title == "Time to leave for Visit"),
    )
    .await;
    // Not going after all: its card goes.
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", visit.id), json!({ "word": "skip" })).await;
    until(
        "the card to go",
        async || phone.get::<Vec<Card>>("/v1/cards").await,
        |c| !c.iter().any(|c| c.name == "Visit"),
    )
    .await;

    // A reminder with a place and a time is planned for like a meeting.
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![Grant {
        kind: "reminder".into(),
        access: "write".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let due = in_minutes(120).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    agent
        .call(
            "save",
            json!({ "type": "reminder", "title": "Pick up the parcel", "fields": { "due_at": due, "place": "The office, Utrecht" } }),
        )
        .await;
    agent
        .call("save", json!({ "type": "reminder", "title": "Water the plants", "fields": { "due_at": due } }))
        .await;
    let cards = until(
        "the errand's card",
        async || phone.get::<Vec<Card>>("/v1/cards").await,
        |c| c.iter().any(|c| c.name == "Pick up the parcel"),
    )
    .await;
    let card = cards.iter().find(|c| c.name == "Pick up the parcel").unwrap();
    assert_eq!(
        card.headline,
        format!("Leave at {}", (in_minutes(120) - chrono::Duration::minutes(28)).format("%H:%M"))
    );
    assert!(!cards.iter().any(|c| c.name == "Water the plants"));
}
