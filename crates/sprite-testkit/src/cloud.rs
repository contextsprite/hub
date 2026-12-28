//! A stand-in for the cloud storage backups go to.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sprite_proto::b64;

/// A stand-in for Backblaze B2, with one bucket and two keys.
#[derive(Default)]
pub struct Cloud {
    pub url: String,
    pub files: BTreeMap<String, (String, Vec<u8>)>,
    pub uploads: u32,
    /// Answer the next upload as a busy machine does.
    pub busy: bool,
    /// Keep the next file with one byte changed.
    pub spoil: bool,
    /// Break the connection halfway through this many downloads.
    pub cut: u32,
    /// Where each download began.
    pub from: Vec<usize>,
    /// How long a download takes to begin.
    pub slow: std::time::Duration,
}
type Shared = State<Arc<Mutex<Cloud>>>;
type Answer = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn no(code: u16, why: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::from_u16(code).unwrap(), Json(json!({ "status": code, "code": why })))
}

fn signed_in(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    (headers.get("authorization").and_then(|h| h.to_str().ok()) == Some("tok"))
        .then_some(())
        .ok_or_else(|| no(401, "bad_auth_token"))
}

pub async fn cloud() -> Arc<Mutex<Cloud>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cloud = Arc::new(Mutex::new(Cloud {
        url: format!("http://{}", listener.local_addr().unwrap()),
        ..Cloud::default()
    }));
    let app = Router::new()
        .route(
            "/b2api/v4/b2_authorize_account",
            get(|State(c): Shared, headers: HeaderMap| async move {
                let given = headers["authorization"].to_str().unwrap().to_string();
                let is = |pair: &str| given == format!("Basic {}", b64(pair.as_bytes()));
                let buckets = if is("one:secret") {
                    json!([{ "id": "b1", "name": "sprite-copies" }])
                } else if is("all:secret") {
                    Value::Null
                } else {
                    return Err(no(401, "unauthorized"));
                };
                let url = c.lock().unwrap().url.clone();
                Ok(Json(json!({ "accountId": "a", "authorizationToken": "tok", "apiInfo": { "storageApi": {
                    "apiUrl": url, "downloadUrl": url,
                    "allowed": { "buckets": buckets, "namePrefix": null, "capabilities": ["listFiles", "readFiles", "writeFiles", "deleteFiles"] },
                } } })))
            }),
        )
        .route(
            "/b2api/v4/b2_get_upload_url",
            post(|State(c): Shared, headers: HeaderMap| async move {
                signed_in(&headers)?;
                let url = format!("{}/upload", c.lock().unwrap().url);
                Answer::Ok(Json(json!({ "uploadUrl": url, "authorizationToken": "up" })))
            }),
        )
        .route(
            "/upload",
            post(|State(c): Shared, headers: HeaderMap, body: Bytes| async move {
                let head = |name: &str| headers[name].to_str().unwrap().to_string();
                assert_eq!((head("authorization").as_str(), head("content-length")), ("up", body.len().to_string()));
                let mut c = c.lock().unwrap();
                if std::mem::take(&mut c.busy) {
                    return Err(no(503, "service_unavailable"));
                }
                assert_eq!(head("x-bz-content-sha1"), hex::encode(<sha1::Sha1 as sha1::Digest>::digest(&body)));
                c.uploads += 1;
                let (id, name) = (format!("f{}", c.uploads), head("x-bz-file-name"));
                let mut body = body.to_vec();
                if std::mem::take(&mut c.spoil) {
                    let middle = body.len() / 2;
                    body[middle] ^= 1;
                }
                c.files.insert(name.clone(), (id.clone(), body));
                Answer::Ok(Json(json!({ "fileId": id, "fileName": name })))
            })
            .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/b2api/v4/b2_list_file_names",
            post(|State(c): Shared, headers: HeaderMap, Json(ask): Json<Value>| async move {
                signed_in(&headers)?;
                let c = c.lock().unwrap();
                let from = ask["startFileName"].as_str().unwrap_or_default();
                let all: Vec<_> = c
                    .files
                    .iter()
                    .filter(|(n, _)| n.starts_with(ask["prefix"].as_str().unwrap()) && n.as_str() >= from)
                    .collect();
                // Two at a time, so that the next page is asked for.
                let page: Vec<Value> = all.iter().take(2).map(|(n, (id, _))| json!({ "fileId": id, "fileName": n })).collect();
                Answer::Ok(Json(json!({ "files": page, "nextFileName": all.get(2).map(|(n, _)| n) })))
            }),
        )
        .route(
            "/b2api/v4/b2_download_file_by_id",
            get(|State(c): Shared, headers: HeaderMap, Query(q): Query<BTreeMap<String, String>>| async move {
                signed_in(&headers)?;
                let slow = c.lock().unwrap().slow;
                tokio::time::sleep(slow).await;
                let mut c = c.lock().unwrap();
                let found = c.files.values().find(|(id, _)| *id == q["fileId"]).map(|(_, body)| body.clone());
                let mut body = found.ok_or_else(|| no(404, "not_found"))?;
                let range = headers
                    .get("range")
                    .and_then(|r| r.to_str().ok()?.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok());
                let from: usize = range.unwrap_or(0);
                c.from.push(from);
                body.drain(..from);
                let whole = body.len();
                let broken = c.cut > 0;
                if broken {
                    c.cut -= 1;
                    body.truncate(whole / 2);
                }
                let end = broken.then(|| Err(std::io::Error::other("cut")));
                let sent = futures_util::stream::iter([Ok(Bytes::from(body))].into_iter().chain(end));
                // Time for the first half to leave before the break.
                let sent = futures_util::StreamExt::then(sent, |piece| async {
                    if piece.is_err() {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    piece
                });
                let status = if range.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
                Result::<_, (StatusCode, Json<Value>)>::Ok((status, [("content-length", whole.to_string())], axum::body::Body::from_stream(sent)))
            }),
        )
        .route(
            "/b2api/v4/b2_delete_file_version",
            post(|State(c): Shared, headers: HeaderMap, Json(ask): Json<Value>| async move {
                signed_in(&headers)?;
                c.lock()
                    .unwrap()
                    .files
                    .remove(ask["fileName"].as_str().unwrap())
                    .ok_or_else(|| no(400, "file_not_present"))?;
                Answer::Ok(Json(ask))
            }),
        )
        .with_state(cloud.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    cloud
}
