//! Sign-in for assistants that run in a provider's cloud (Claude or ChatGPT
//! on the web or a phone). Their servers reach the box at its public address
//! and expect OAuth 2.1 as the MCP authorization spec describes it: metadata
//! to discover, a client that registers itself, a code with PKCE, and access
//! tokens that are refreshed.
//!
//! There are no passwords. The person taps "Connect an assistant" in the app,
//! which opens a short window. An assistant that asks inside that window
//! shows up in the app with the site it returns to and a four-character code
//! that is also on the sign-in page. Only an answer signed by a paired device
//! lets it in. Outside a window the box turns every request away.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sprite_proto::{ConnectRequest, ConnectState, Grant, new_id, random_bytes, sha256_hex};
use url::Url;

use crate::hub::Hub;
use crate::now;
use crate::store::OWN_TYPES;

/// How long "Connect an assistant" keeps the door open.
const WINDOW_SECS: u64 = 600;
/// How long a request waits for the person's answer.
const REQUEST_SECS: u64 = 600;
/// How long an approved assistant has to collect its tokens.
const CODE_SECS: u64 = 300;
const ACCESS_SECS: u64 = 3600;
const MAX_WAITING: usize = 20;
const MAX_CLIENTS: i64 = 500;
const SCOPE: &str = "sprite";

/// What is in flight. Kept in memory only: a restart cancels it, and the
/// person taps Connect again.
#[derive(Default)]
pub struct Connect {
    /// Person id to the time their window closes.
    open: HashMap<String, u64>,
    requests: HashMap<String, Pending>,
}

struct Pending {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    state: Option<String>,
    challenge: String,
    /// Shown on the sign-in page and in the app.
    code: String,
    created_at: u64,
    outcome: Outcome,
}

enum Outcome {
    Waiting,
    Approved {
        agent_id: String,
        person_id: String,
        auth_code: String,
        at: u64,
    },
    Denied,
}

pub struct Client {
    pub id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
}

pub struct Tokens {
    pub access: String,
    pub refresh: String,
}

/// What the sign-in page learns when it asks how its request is doing.
pub enum Poll {
    Waiting,
    /// Go here: back to the assistant, with a code or with a refusal.
    Go(String),
}

fn secret(prefix: &str) -> String {
    format!("{prefix}{}", hex::encode(random_bytes::<32>()))
}

fn short_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    random_bytes::<4>().iter().map(|b| ALPHABET[(b & 31) as usize] as char).collect()
}

/// An assistant may return to an https address, or to this same computer.
fn redirect_ok(uri: &str) -> bool {
    let Ok(url) = Url::parse(uri) else {
        return false;
    };
    if url.fragment().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

fn with_query(uri: &str, pairs: &[(&str, &str)]) -> String {
    match Url::parse(uri) {
        Ok(mut url) => {
            url.query_pairs_mut().extend_pairs(pairs);
            url.into()
        }
        Err(_) => uri.to_string(),
    }
}

fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    let digest = hex::decode(sha256_hex(verifier.as_bytes())).unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest) == challenge
}

impl Hub {
    fn connect_lock(&self) -> std::sync::MutexGuard<'_, Connect> {
        self.connect.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drop what has run out of time. An assistant that was approved but
    /// never collected its tokens is revoked again.
    fn connect_prune(&self, c: &mut Connect) {
        let now = now();
        c.open.retain(|_, until| *until > now);
        let mut unused = Vec::new();
        c.requests.retain(|_, p| match &p.outcome {
            Outcome::Approved { agent_id, person_id, at, .. } if at + CODE_SECS <= now => {
                unused.push((person_id.clone(), agent_id.clone()));
                false
            }
            Outcome::Approved { .. } => true,
            _ => p.created_at + REQUEST_SECS > now,
        });
        for (person_id, agent_id) in unused {
            let _ = self.agent_revoke(&person_id, &agent_id);
        }
    }

    pub fn mcp_url(&self) -> String {
        if self.public_url.is_empty() {
            String::new()
        } else {
            format!("{}/mcp", self.public_url)
        }
    }

    fn connect_view(&self, c: &Connect, person_id: &str) -> ConnectState {
        let open_until = c.open.get(person_id).copied().unwrap_or(0);
        let mut requests: Vec<ConnectRequest> = if open_until == 0 {
            Vec::new()
        } else {
            c.requests
                .iter()
                .filter(|(_, p)| matches!(p.outcome, Outcome::Waiting))
                .map(|(id, p)| ConnectRequest {
                    id: id.clone(),
                    client_name: p.client_name.clone(),
                    returns_to: Url::parse(&p.redirect_uri)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or_default(),
                    code: p.code.clone(),
                    created_at: p.created_at,
                })
                .collect()
        };
        requests.sort_by_key(|r| r.created_at);
        ConnectState {
            mcp_url: self.mcp_url(),
            open_until,
            requests,
        }
    }

    pub fn connect_state(&self, person_id: &str) -> ConnectState {
        let mut c = self.connect_lock();
        self.connect_prune(&mut c);
        self.connect_view(&c, person_id)
    }

    pub fn connect_open(&self, person_id: &str) -> ConnectState {
        let mut c = self.connect_lock();
        self.connect_prune(&mut c);
        c.open.insert(person_id.to_string(), now() + WINDOW_SECS);
        self.connect_view(&c, person_id)
    }

    /// The person's answer. `Some(Some(id))` is the new assistant,
    /// `Some(None)` a refusal, `None` a request that is no longer waiting.
    pub fn connect_answer(&self, person_id: &str, id: &str, approve: bool, write: bool) -> Result<Option<Option<String>>> {
        let mut c = self.connect_lock();
        self.connect_prune(&mut c);
        if !c.open.contains_key(person_id) {
            return Ok(None);
        }
        let Some(pending) = c.requests.get_mut(id) else {
            return Ok(None);
        };
        if !matches!(pending.outcome, Outcome::Waiting) {
            return Ok(None);
        }
        if !approve {
            pending.outcome = Outcome::Denied;
            return Ok(Some(None));
        }
        let access = if write { "write" } else { "read" };
        let grants: Vec<Grant> = OWN_TYPES
            .iter()
            .map(|t| Grant {
                kind: t.to_string(),
                access: access.into(),
            })
            .collect();
        let (agent_id, _) = self.agent_register(person_id, &pending.client_name, &grants, None)?;
        pending.outcome = Outcome::Approved {
            agent_id: agent_id.clone(),
            person_id: person_id.to_string(),
            auth_code: secret("sprite_ac_"),
            at: now(),
        };
        // One tap of Connect lets one assistant in.
        c.open.remove(person_id);
        Ok(Some(Some(agent_id)))
    }

    // ---- clients ----

    pub fn client_register(&self, name: &str, redirect_uris: &[String]) -> Result<Client> {
        if redirect_uris.is_empty() || redirect_uris.len() > 10 || !redirect_uris.iter().all(|u| u.len() <= 500 && redirect_ok(u)) {
            bail!("redirect_uris must be one to ten https addresses");
        }
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(60).collect();
        let name = if name.is_empty() { "Assistant".to_string() } else { name };
        let db = self.db();
        let count = |db: &rusqlite::Connection| db.query_row("SELECT count(*) FROM oauth_clients", [], |r| r.get::<_, i64>(0));
        if count(&db)? >= MAX_CLIENTS {
            // Registration is open to anyone who can reach the box, so forget
            // clients that never got as far as a token.
            db.execute(
                "DELETE FROM oauth_clients WHERE created_at < ?1 AND id NOT IN (SELECT client_id FROM oauth_tokens)",
                [now() as i64 - 86_400],
            )?;
            if count(&db)? >= MAX_CLIENTS {
                bail!("too many assistants have registered; try again tomorrow");
            }
        }
        let client = Client {
            id: new_id("c"),
            name,
            redirect_uris: redirect_uris.to_vec(),
        };
        db.execute(
            "INSERT INTO oauth_clients (id, name, redirect_uris, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![client.id, client.name, serde_json::to_string(&client.redirect_uris)?, now() as i64],
        )?;
        Ok(client)
    }

    pub fn client(&self, id: &str) -> Option<Client> {
        let (name, uris): (String, String) = self
            .db()
            .query_row("SELECT name, redirect_uris FROM oauth_clients WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .ok()??;
        Some(Client {
            id: id.to_string(),
            name,
            redirect_uris: serde_json::from_str(&uris).ok()?,
        })
    }

    // ---- the sign-in itself ----

    /// An assistant asks to connect. `None` when nobody has tapped Connect.
    pub fn authorize_begin(&self, client: &Client, redirect_uri: &str, state: Option<String>, challenge: &str) -> Result<Option<(String, String)>> {
        let mut c = self.connect_lock();
        self.connect_prune(&mut c);
        if c.open.is_empty() {
            return Ok(None);
        }
        if c.requests.values().filter(|p| matches!(p.outcome, Outcome::Waiting)).count() >= MAX_WAITING {
            bail!("too many assistants are waiting for an answer; try again in a few minutes");
        }
        let (id, code) = (hex::encode(random_bytes::<16>()), short_code());
        c.requests.insert(
            id.clone(),
            Pending {
                client_id: client.id.clone(),
                client_name: client.name.clone(),
                redirect_uri: redirect_uri.to_string(),
                state,
                challenge: challenge.to_string(),
                code: code.clone(),
                created_at: now(),
                outcome: Outcome::Waiting,
            },
        );
        self.bump();
        Ok(Some((id, code)))
    }

    pub fn authorize_poll(&self, id: &str) -> Option<Poll> {
        let mut c = self.connect_lock();
        self.connect_prune(&mut c);
        let p = c.requests.get(id)?;
        let state = p.state.as_deref();
        let go = |first: (&str, &str)| {
            let mut pairs = vec![first];
            pairs.extend(state.map(|s| ("state", s)));
            Poll::Go(with_query(&p.redirect_uri, &pairs))
        };
        Some(match &p.outcome {
            Outcome::Waiting => Poll::Waiting,
            Outcome::Approved { auth_code, .. } => go(("code", auth_code)),
            Outcome::Denied => go(("error", "access_denied")),
        })
    }

    /// Swap the code from an approved sign-in for tokens. The error is an
    /// OAuth error code.
    pub fn token_from_code(&self, code: &str, client_id: &str, redirect_uri: &str, verifier: &str) -> std::result::Result<Tokens, &'static str> {
        let agent_id = {
            let mut c = self.connect_lock();
            self.connect_prune(&mut c);
            let id = c
                .requests
                .iter()
                .find(|(_, p)| matches!(&p.outcome, Outcome::Approved { auth_code, .. } if auth_code == code))
                .map(|(id, _)| id.clone())
                .ok_or("invalid_grant")?;
            // A code works once, whether or not the rest checks out.
            let p = c.requests.remove(&id).ok_or("invalid_grant")?;
            let Outcome::Approved { agent_id, person_id, .. } = p.outcome else {
                return Err("invalid_grant");
            };
            if p.client_id != client_id || p.redirect_uri != redirect_uri || !pkce_matches(verifier, &p.challenge) {
                let _ = self.agent_revoke(&person_id, &agent_id);
                return Err("invalid_grant");
            }
            agent_id
        };
        self.tokens_issue(&agent_id, client_id).map_err(|_| "server_error")
    }

    /// A refresh token works once and is replaced along with the access token.
    pub fn token_refresh(&self, refresh: &str, client_id: &str) -> std::result::Result<Tokens, &'static str> {
        let agent_id: String = self
            .db()
            .query_row(
                "SELECT t.agent_id FROM oauth_tokens t JOIN agents a ON a.id = t.agent_id
                 WHERE t.refresh_hash = ?1 AND t.client_id = ?2 AND a.revoked = 0",
                params![sha256_hex(refresh.as_bytes()), client_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| "server_error")?
            .ok_or("invalid_grant")?;
        self.tokens_issue(&agent_id, client_id).map_err(|_| "server_error")
    }

    fn tokens_issue(&self, agent_id: &str, client_id: &str) -> Result<Tokens> {
        let tokens = Tokens {
            access: secret("sprite_at_"),
            refresh: secret("sprite_rt_"),
        };
        let n = self.db().execute(
            "INSERT INTO oauth_tokens (agent_id, client_id, access_hash, access_expires, refresh_hash) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (agent_id) DO UPDATE SET access_hash = ?3, access_expires = ?4, refresh_hash = ?5",
            params![
                agent_id,
                client_id,
                sha256_hex(tokens.access.as_bytes()),
                (now() + ACCESS_SECS) as i64,
                sha256_hex(tokens.refresh.as_bytes())
            ],
        )?;
        if n == 0 {
            return Err(anyhow!("no token was stored"));
        }
        Ok(tokens)
    }
}

// ---- HTTP ----

pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { "This is a Sprite. Add this address plus /mcp to an assistant to connect it.\n" }),
        )
        .route("/.well-known/oauth-protected-resource", get(resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(server_metadata))
        .route("/oauth/register", post(register))
        .route("/oauth/authorize", get(authorize))
        .route("/oauth/requests/{id}", get(poll))
        .route("/oauth/token", post(token))
        .with_state(hub)
}

async fn resource_metadata(State(hub): State<Arc<Hub>>) -> Json<Value> {
    Json(json!({
        "resource": hub.mcp_url(),
        "authorization_servers": [hub.public_url],
        "bearer_methods_supported": ["header"],
        "scopes_supported": [SCOPE],
        "resource_name": "Sprite",
    }))
}

async fn server_metadata(State(hub): State<Arc<Hub>>) -> Json<Value> {
    let at = |path: &str| format!("{}{path}", hub.public_url);
    Json(json!({
        "issuer": hub.public_url,
        "authorization_endpoint": at("/oauth/authorize"),
        "token_endpoint": at("/oauth/token"),
        "registration_endpoint": at("/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": [SCOPE],
    }))
}

fn oauth_error(status: StatusCode, code: &str, description: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": code, "error_description": description })),
    )
        .into_response()
}

/// Dynamic client registration (RFC 7591). Clients are public: no secret.
async fn register(State(hub): State<Arc<Hub>>, Json(body): Json<Value>) -> Response {
    let uris: Vec<String> = body["redirect_uris"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let name = body["client_name"].as_str().unwrap_or("");
    match hub.client_register(name, &uris) {
        Ok(client) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "client_id": client.id,
                "client_name": client.name,
                "redirect_uris": client.redirect_uris,
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "client_id_issued_at": now(),
            })),
        )
            .into_response(),
        Err(e) => oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata", &e.to_string()),
    }
}

#[derive(Deserialize)]
struct AuthorizeQuery {
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    state: Option<String>,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
}

async fn authorize(State(hub): State<Arc<Hub>>, uri: axum::http::Uri, Query(q): Query<AuthorizeQuery>) -> Response {
    // Until the client and its return address check out, answer here: never
    // send the browser to an address nobody registered.
    let Some(client) = hub.client(&q.client_id) else {
        return page(
            StatusCode::BAD_REQUEST,
            "Sprite doesn't know this assistant",
            "<p>It has to register with this Sprite first. Remove the connection in the assistant and add it again.</p>",
            "",
        );
    };
    if !client.redirect_uris.contains(&q.redirect_uri) {
        return page(
            StatusCode::BAD_REQUEST,
            "This sign-in can't continue",
            "<p>The assistant asked to return to an address it did not register.</p>",
            "",
        );
    }
    let refuse = |error: &str| {
        let mut pairs = vec![("error", error)];
        pairs.extend(q.state.as_deref().map(|s| ("state", s)));
        Redirect::to(&with_query(&q.redirect_uri, &pairs)).into_response()
    };
    if q.response_type != "code" {
        return refuse("unsupported_response_type");
    }
    if q.code_challenge.is_empty() || q.code_challenge.len() > 200 || q.code_challenge_method != "S256" {
        return refuse("invalid_request");
    }
    if q.state.as_deref().is_some_and(|s| s.len() > 2000) {
        return refuse("invalid_request");
    }
    match hub.authorize_begin(&client, &q.redirect_uri, q.state.clone(), &q.code_challenge) {
        Ok(Some((id, code))) => page(StatusCode::OK, "Approve in the Sprite app", &waiting_html(&client.name, &id, &code), ""),
        Ok(None) => {
            // Tapping Connect in the app is all it takes; this page then moves on by itself.
            let again = esc(uri.path_and_query().map(|p| p.as_str()).unwrap_or("/oauth/authorize"));
            page(
                StatusCode::OK,
                "Open the Sprite app first",
                &format!(
                    "<p>This Sprite only lets an assistant in when you ask it to.</p>\
                     <ol><li>Open the Sprite app.</li><li>Tap <b>Connect an assistant</b>.</li></ol>\
                     <p class=\"quiet\">This page continues by itself once you have.</p>\
                     <p><a class=\"button\" href=\"{again}\">Try again</a></p>"
                ),
                "<meta http-equiv=\"refresh\" content=\"4\">",
            )
        }
        Err(e) => page(
            StatusCode::TOO_MANY_REQUESTS,
            "Try again in a few minutes",
            &format!("<p>{}</p>", esc(&e.to_string())),
            "",
        ),
    }
}

async fn poll(State(hub): State<Arc<Hub>>, Path(id): Path<String>) -> Response {
    let body = match hub.authorize_poll(&id) {
        Some(Poll::Waiting) => json!({ "state": "waiting" }),
        Some(Poll::Go(to)) => json!({ "state": "done", "to": to }),
        None => json!({ "state": "expired" }),
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

#[derive(Deserialize)]
struct TokenForm {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_verifier: String,
    #[serde(default)]
    refresh_token: String,
}

async fn token(State(hub): State<Arc<Hub>>, Form(form): Form<TokenForm>) -> Response {
    let result = match form.grant_type.as_str() {
        "authorization_code" => hub.token_from_code(&form.code, &form.client_id, &form.redirect_uri, &form.code_verifier),
        "refresh_token" => hub.token_refresh(&form.refresh_token, &form.client_id),
        _ => Err("unsupported_grant_type"),
    };
    match result {
        Ok(tokens) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "access_token": tokens.access,
                "token_type": "Bearer",
                "expires_in": ACCESS_SECS,
                "refresh_token": tokens.refresh,
                "scope": SCOPE,
            })),
        )
            .into_response(),
        Err("server_error") => oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "Sprite could not store the tokens"),
        Err(code) => oauth_error(StatusCode::BAD_REQUEST, code, "the code or token is not valid"),
    }
}

// ---- the sign-in page ----

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn waiting_html(client_name: &str, id: &str, code: &str) -> String {
    // `id` and `code` are ours: hex and capital letters, safe inside the script.
    format!(
        "<p><b>{name}</b> is asking to connect to this Sprite.</p>\
         <p>Open the Sprite app. It shows this request with the same code:</p>\
         <p class=\"code\">{code}</p>\
         <p><a class=\"button\" href=\"sprite://approve?req={id}\">Open Sprite</a></p>\
         <p class=\"quiet\" id=\"status\">Waiting for your answer in the app\u{2026}</p>\
         <script>\
         (function tick() {{\
           fetch('/oauth/requests/{id}', {{cache: 'no-store'}}).then(function (r) {{ return r.json(); }}).then(function (s) {{\
             if (s.state === 'done') {{ location.replace(s.to); return; }}\
             if (s.state === 'expired') {{ document.getElementById('status').textContent = 'This request ran out of time. Start again from the assistant.'; return; }}\
             setTimeout(tick, 1500);\
           }}).catch(function () {{ setTimeout(tick, 3000); }});\
         }})();\
         </script>",
        name = esc(client_name),
    )
}

/// One small page in the app's colours. `body` is trusted HTML: escape
/// anything that came from outside before it gets here.
fn page(status: StatusCode, title: &str, body: &str, head: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">{head}<title>{title}</title>\
         <style>\
         body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#2C3859;color:#FFF6DC;\
           font:17px/1.5 -apple-system,system-ui,sans-serif}}\
         main{{max-width:26rem;padding:2rem}}h1{{font-size:1.6rem;line-height:1.2;margin:0 0 1rem}}\
         .code{{font:600 2.2rem ui-monospace,monospace;letter-spacing:.3em;color:#FFC23D;margin:.5rem 0 1.5rem}}\
         .button{{display:inline-block;background:#FFC23D;color:#2C3859;font-weight:600;text-decoration:none;\
           padding:.8rem 1.4rem;border-radius:.9rem}}\
         .quiet{{color:#9DC4F2;font-size:.95rem}}li{{margin:.3rem 0}}\
         </style></head><body><main><h1>{title}</h1>{body}</main></body></html>",
        title = esc(title),
    );
    let mut response = (status, Html(html)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_is_the_rfc_example() {
        // RFC 7636, appendix B.
        assert!(pkce_matches(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        ));
        assert!(!pkce_matches("something else", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
    }

    #[test]
    fn where_an_assistant_may_return() {
        assert!(redirect_ok("https://claude.ai/api/mcp/auth_callback"));
        assert!(redirect_ok("http://localhost:6274/oauth/callback"));
        assert!(!redirect_ok("http://example.com/callback"));
        assert!(!redirect_ok("javascript:alert(1)"));
        assert!(!redirect_ok("https://example.com/cb#fragment"));
        assert_eq!(
            with_query("https://example.com/cb?x=1", &[("code", "a b"), ("state", "s&t")]),
            "https://example.com/cb?x=1&code=a+b&state=s%26t"
        );
    }
}
