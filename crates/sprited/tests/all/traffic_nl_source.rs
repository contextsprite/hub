//! Traffic in the Netherlands: the plugin asks for more room than usual,
//! fetches NDW's big table of road segments once and keeps what it needs
//! of it, and tells the delay and the incidents along a route's line.
//! NDW is a stand-in here, with a straight road north.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{Router, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("traffic-nl.wasm"), dir.join("traffic-nl.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join("traffic-nl.json")).unwrap()).unwrap();
    manifest["hosts"] = json!(["{host}"]);
    manifest["settings"] = json!([
        { "name": "host", "label": "Host", "default": "" },
        { "name": "sites_url", "label": "Segments", "default": "" },
        { "name": "live_url", "label": "Travel times", "default": "" },
        { "name": "incidents_url", "label": "Incidents", "default": "" },
        { "name": "refresh_ms", "label": "Wait", "default": "200" },
    ]);
    std::fs::write(dir.join("traffic-nl.json"), manifest.to_string()).unwrap();
    dir.to_str().unwrap().to_string()
}

fn packed(text: &str) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(text.as_bytes()).unwrap();
    out.finish().unwrap()
}

fn site(id: &str, name: &str, kind: &str, points: &[(f64, f64)]) -> String {
    let points: String = points
        .iter()
        .map(|(lat, lon)| format!("<pointCoordinates><latitude>{lat}</latitude><longitude>{lon}</longitude></pointCoordinates>"))
        .collect();
    format!(
        r#"<measurementSiteRecord id="{id}" version="1"><measurementSiteName><values><value lang="nl">{name}</value></values></measurementSiteName>
<measurementSpecificCharacteristics><measurementSpecificCharacteristics><specificMeasurementValueType>{kind}</specificMeasurementValueType></measurementSpecificCharacteristics></measurementSpecificCharacteristics>
<measurementSiteLocation><linearExtension><linearByCoordinatesExtension>{points}</linearByCoordinatesExtension></linearExtension></measurementSiteLocation>
</measurementSiteRecord>"#
    )
}

/// The table: two stretches on the road, one the other way, and enough
/// elsewhere that what is kept is more than a megabyte.
fn sites() -> String {
    let mut records = vec![
        site("ON", "A2 north", "travelTimeInformation", &[(52.005, 5.0), (52.010, 5.0), (52.015, 5.0)]),
        site("FLOWING", "A2 further", "travelTimeInformation", &[(52.020, 5.0), (52.028, 5.0)]),
        site("BACK", "A2 south", "travelTimeInformation", &[(52.015, 5.0001), (52.005, 5.0001)]),
        site("LOOP", "A2 counting loop", "trafficFlow", &[(52.005, 5.0), (52.015, 5.0)]),
    ];
    for i in 0..30_000 {
        let lat = 53.0 + f64::from(i) * 0.00001;
        records.push(site(
            &format!("FAR{i}"),
            "Some road far away",
            "travelTimeInformation",
            &[(lat, 6.5), (lat, 6.51)],
        ));
    }
    format!("<payload><measurementSiteTable>{}</measurementSiteTable></payload>", records.join("\n"))
}

fn live() -> String {
    let all: String = [("ON", 240, 60), ("FLOWING", 40, 45), ("BACK", 900, 60)]
        .iter()
        .map(|(id, measured, free)| {
            format!(
                r#"<siteMeasurements><measurementSiteReference id="{id}" version="1"/><measuredValue index="1"><measuredValue><basicData>
<travelTime><duration>{measured}</duration></travelTime>
<basicDataReferenceValue><travelTimeData><travelTime><duration>{free}</duration></travelTime></travelTimeData></basicDataReferenceValue>
</basicData></measuredValue></measuredValue></siteMeasurements>"#
            )
        })
        .collect();
    format!("<payload>{all}</payload>")
}

fn incidents() -> String {
    r#"<payload><situation><situationRecord xsi:type="Accident" id="a"><groupOfLocations>
<pointByCoordinates><pointCoordinates><latitude>52.013</latitude><longitude>5.0001</longitude></pointCoordinates></pointByCoordinates>
</groupOfLocations></situationRecord></situation>
<situation><situationRecord xsi:type="RoadOrCarriagewayOrLaneManagement" id="c">
<roadOrCarriagewayOrLaneManagementType>carriagewayClosures</roadOrCarriagewayOrLaneManagementType>
<groupOfLocations><posList>52.030 5.0 52.0325 5.0 52.035 5.0</posList></groupOfLocations></situationRecord></situation></payload>"#
        .to_string()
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

#[tokio::test(flavor = "multi_thread")]
async fn traffic_along_a_route_from_a_table_fetched_once() {
    let dir = tempfile::tempdir().unwrap();
    let table_fetched = Arc::new(AtomicUsize::new(0));
    let (sites, live, incidents) = (packed(&sites()), packed(&live()), packed(&incidents()));
    let counter = table_fetched.clone();
    let app = Router::new()
        .route(
            "/sites",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let sites = sites.clone();
                async move { sites }
            }),
        )
        .route("/live", get(move || async move { live }))
        .route("/incidents", get(move || async move { incidents }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let grants = json!({ "grants": [{ "type": "plugin:traffic-nl", "access": "read" }] });
    let (status, _) = phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await;
    assert_eq!(status, 200);

    // It says what room it wants, and is not turned on without a yes to it.
    let plugins: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let asks = plugins.iter().find(|p| p.id == "traffic-nl").unwrap().asks();
    assert!(asks.is_more());
    let settings = json!({
        "host": addr.to_string(),
        "sites_url": format!("http://{addr}/sites"),
        "live_url": format!("http://{addr}/live"),
        "incidents_url": format!("http://{addr}/incidents"),
    });
    let new = json!({ "connector": "traffic-nl", "name": "", "settings": settings });
    let (status, said) = phone.send("POST", "/v1/sources", Some(new.clone())).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("kept on your box"), "{said}");
    let mut allowed = new;
    allowed["room"] = json!({ "download_mb": asks.download_mb, "keep_mb": asks.keep_mb, "memory_mb": asks.memory_mb });
    let source: SourceInfo = phone.post("/v1/sources", allowed).await;

    // Turned on, it fetches the table by itself and says what it kept.
    for _ in 0..200 {
        let now: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
        if now.log.iter().any(|l| l.text.contains("30003 road segments")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(table_fetched.load(Ordering::SeqCst), 1);

    let line = encode(&[(52.0, 5.0), (52.025, 5.0), (52.05, 5.0)], 6);
    let mut out = Value::Null;
    for _ in 0..3 {
        out = agent.call("traffic-nl_delays", json!({ "line": line, "precision": 6 })).await;
    }
    assert_eq!(out["delay_min"], 3, "{out}");
    assert_eq!(out["segments"], 2, "{out}");
    assert_eq!(out["km"], 5.5);
    assert_eq!(out["slow"][0]["where"], "A2 north");
    assert_eq!(out["incidents"][0]["kind"], "accident");
    assert_eq!(out["incidents"][0]["confirmed"], true);
    assert_eq!(out["incidents"][1]["kind"], "closure");
    assert!(out["warning"].as_str().unwrap().contains("closure 3.3 km"), "{out}");
    assert!(out["as_of"].as_str().unwrap().len() == 5, "{out}");

    // The table was kept (it is over a megabyte), so it was fetched once
    // for all of that, and its age keeps the plugin from fetching it again.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(table_fetched.load(Ordering::SeqCst), 1);

    // A line that is no line is told so.
    let said = agent.refused("traffic-nl_delays", json!({ "line": "" })).await;
    assert!(said.contains("give the route's line"), "{said}");

    let mine: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
    assert!(mine.error.is_empty(), "{}", mine.error);
}

/// The same with NDW's real files, which are far bigger than the stand-in's:
/// 13 MB packed and over 400 MB unpacked for the table. Give a folder that
/// holds the three files as downloaded and `line.txt`, a car route's line
/// at precision 7:
///   NDW_FILES=<folder> cargo test -p sprited --test all traffic_nl_source:: -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs NDW's files, see above"]
async fn the_real_table_fits_in_the_room_it_asks_for() {
    let folder = std::path::PathBuf::from(std::env::var("NDW_FILES").expect("set NDW_FILES"));
    let file = |name: &str| std::fs::read(folder.join(name)).unwrap();
    let (sites, live, incidents) = (file("measurement_current.xml.gz"), file("traveltime.xml.gz"), file("actueel_beeld.xml.gz"));
    let line = std::fs::read_to_string(folder.join("line.txt")).unwrap();
    let app = Router::new()
        .route("/sites", get(move || async move { sites }))
        .route("/live", get(move || async move { live }))
        .route("/incidents", get(move || async move { incidents }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let grants = json!({ "grants": [{ "type": "plugin:traffic-nl", "access": "read" }] });
    phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await;
    let plugins: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let asks = plugins.iter().find(|p| p.id == "traffic-nl").unwrap().asks();
    let source: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({
                "connector": "traffic-nl", "name": "",
                "settings": {
                    "host": addr.to_string(),
                    "sites_url": format!("http://{addr}/sites"),
                    "live_url": format!("http://{addr}/live"),
                    "incidents_url": format!("http://{addr}/incidents"),
                },
                "room": { "download_mb": asks.download_mb, "keep_mb": asks.keep_mb, "memory_mb": asks.memory_mb },
            }),
        )
        .await;

    let started = std::time::Instant::now();
    let mut kept = String::new();
    for _ in 0..1200 {
        let now: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
        assert!(now.error.is_empty(), "{}", now.error);
        if let Some(line) = now.log.iter().find(|l| l.text.contains("road segments")) {
            kept = line.text.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("table: {kept} after {:?}", started.elapsed());
    assert!(!kept.is_empty(), "the table was not read");
    let now: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
    assert!(
        now.log.iter().all(|l| !l.text.contains("could not keep")),
        "{:?}",
        now.log.iter().map(|l| &l.text).collect::<Vec<_>>()
    );

    let started = std::time::Instant::now();
    let out = agent.call("traffic-nl_delays", json!({ "line": line.trim() })).await;
    println!("delays after {:?}: {out}", started.elapsed());
    assert!(out["segments"].as_u64().unwrap() > 5, "{out}");
    assert!(out["measured_share"].as_f64().unwrap() > 0.3, "{out}");
}
