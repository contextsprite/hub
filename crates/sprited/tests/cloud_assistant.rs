//! An assistant in a provider's cloud signs in the way the MCP authorization
//! spec lays out, and gets in only when the person has tapped Connect and
//! approved it from a paired phone.

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const BACK: &str = "https://assistant.example/callback";
// RFC 7636, appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

fn between<'a>(text: &'a str, before: &str, after: &str) -> &'a str {
    let start = text.find(before).unwrap_or_else(|| panic!("{before} not in {text}")) + before.len();
    &text[start..start + text[start..].find(after).expect("end marker")]
}

#[tokio::test(flavor = "multi_thread")]
async fn cloud_assistant_signs_in_with_the_phones_approval() {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let public = format!("http://127.0.0.1:{port}");
    let sprite = BoxProc::start_with(
        SPRITED,
        dir.path(),
        &[("SPRITE_PUBLIC_URL", public.clone()), ("SPRITE_PUBLIC_LISTEN", format!("127.0.0.1:{port}"))],
    )
    .await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Samira").await;
    let web = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let get = |path: String| web.get(format!("{public}{path}")).send();

    // ---- only sign-in and MCP are public ----
    assert_eq!(get("/v1/info".into()).await.unwrap().status(), 404, "the app API is not on the public address");
    let unauthorized = web.post(format!("{public}/mcp")).json(&json!({})).send().await.unwrap();
    assert_eq!(unauthorized.status(), 401);
    let challenge = unauthorized.headers()["www-authenticate"].to_str().unwrap().to_string();
    assert!(
        challenge.contains(&format!("resource_metadata=\"{public}/.well-known/oauth-protected-resource\"")),
        "{challenge}"
    );

    // ---- discovery ----
    let resource: Value = get("/.well-known/oauth-protected-resource".into()).await.unwrap().json().await.unwrap();
    assert_eq!(resource["resource"], format!("{public}/mcp"));
    assert_eq!(resource["authorization_servers"][0], public);
    let meta: Value = get("/.well-known/oauth-authorization-server".into()).await.unwrap().json().await.unwrap();
    assert_eq!(meta["issuer"], public);
    assert_eq!(meta["code_challenge_methods_supported"][0], "S256");

    // ---- registration ----
    let register = meta["registration_endpoint"].as_str().unwrap();
    let bad = web
        .post(register)
        .json(&json!({ "client_name": "x", "redirect_uris": ["http://elsewhere.example/cb"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400, "a plain-http return address is refused");
    let made = web
        .post(register)
        .json(&json!({ "client_name": "Claude <b>", "redirect_uris": [BACK] }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201);
    let client: Value = made.json().await.unwrap();
    let client_id = client["client_id"].as_str().unwrap().to_string();
    assert_eq!(client["token_endpoint_auth_method"], "none");

    let authorize = |redirect: &str, challenge: &str| {
        format!(
            "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={}&state=xyz&code_challenge={challenge}&code_challenge_method=S256",
            redirect.replace(':', "%3A").replace('/', "%2F")
        )
    };

    // ---- nobody tapped Connect: the box turns it away ----
    let closed = get(authorize(BACK, CHALLENGE)).await.unwrap();
    assert_eq!(closed.status(), 200);
    assert!(closed.text().await.unwrap().contains("Open the Sprite app first"));
    let state: ConnectState = phone.get("/v1/connect").await;
    assert_eq!((state.open_until, state.requests.len()), (0, 0));
    assert_eq!(state.mcp_url, format!("{public}/mcp"));

    // An unregistered return address never gets a redirect.
    let elsewhere = get(authorize("https://evil.example/cb", CHALLENGE)).await.unwrap();
    assert_eq!(elsewhere.status(), 400);

    // ---- Connect, ask, approve ----
    let state: ConnectState = phone.post("/v1/connect", json!({})).await;
    assert!(state.open_until > 0);
    let page = get(authorize(BACK, CHALLENGE)).await.unwrap().text().await.unwrap();
    assert!(
        page.contains("Claude &lt;b&gt;") && !page.contains("<b>Claude <b>"),
        "the assistant's name is escaped"
    );
    let request_id = between(&page, "sprite://approve?req=", "\"").to_string();
    let shown_code = between(&page, "class=\"code\">", "<").to_string();

    let poll: Value = get(format!("/oauth/requests/{request_id}")).await.unwrap().json().await.unwrap();
    assert_eq!(poll["state"], "waiting");

    let state: ConnectState = phone.get("/v1/connect").await;
    assert_eq!(state.requests.len(), 1);
    let request = &state.requests[0];
    assert_eq!(
        (request.id.as_str(), request.code.as_str(), request.returns_to.as_str()),
        (request_id.as_str(), shown_code.as_str(), "assistant.example")
    );

    let done: ConnectDone = phone
        .post(&format!("/v1/connect/{request_id}"), ConnectAnswer { approve: true, write: true })
        .await;
    let agent_id = done.agent_id.expect("approved");
    let (status, _) = phone.send("POST", &format!("/v1/connect/{request_id}"), Some(json!({ "approve": true }))).await;
    assert_eq!(status, 404, "a request is answered once");

    let poll: Value = get(format!("/oauth/requests/{request_id}")).await.unwrap().json().await.unwrap();
    assert_eq!(poll["state"], "done");
    let to = poll["to"].as_str().unwrap();
    assert!(to.starts_with(&format!("{BACK}?code=")) && to.ends_with("&state=xyz"), "{to}");
    let code = between(to, "code=", "&").to_string();

    // ---- tokens ----
    let token = |form: Vec<(&'static str, String)>| {
        let web = web.clone();
        let url = format!("{public}/oauth/token");
        async move {
            let resp = web.post(url).form(&form).send().await.unwrap();
            (resp.status().as_u16(), resp.json::<Value>().await.unwrap())
        }
    };
    let code_form = |verifier: &str| {
        vec![
            ("grant_type", "authorization_code".to_string()),
            ("client_id", client_id.clone()),
            ("code", code.clone()),
            ("redirect_uri", BACK.to_string()),
            ("code_verifier", verifier.to_string()),
        ]
    };
    let (status, tokens) = token(code_form(VERIFIER)).await;
    assert_eq!(status, 200, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let (status, again) = token(code_form(VERIFIER)).await;
    assert_eq!((status, again["error"].as_str()), (400, Some("invalid_grant")), "a code works once");

    // ---- the assistant works, as the person allowed ----
    let agent = Agent::connect_url(&format!("{public}/mcp"), &access).await;
    let saved = agent.call("save", json!({ "type": "note", "title": "From the cloud", "text": "hello" })).await;
    assert!(saved["id"].is_string(), "{saved}");
    let agents: Vec<AgentInfo> = phone.get("/v1/agents").await;
    let mine = agents.iter().find(|a| a.agent_id == agent_id).expect("listed");
    assert_eq!(mine.name, "Claude <b>");
    let log: Vec<AccessEntry> = phone.get("/v1/access_log").await;
    assert!(log.iter().any(|e| e.tool == "save" && e.agent == "Claude <b>"));

    // ---- refresh replaces both tokens ----
    let refresh_form = |t: &str| {
        vec![
            ("grant_type", "refresh_token".to_string()),
            ("client_id", client_id.clone()),
            ("refresh_token", t.to_string()),
        ]
    };
    let (status, fresh) = token(refresh_form(&refresh)).await;
    assert_eq!(status, 200, "{fresh}");
    let access2 = fresh["access_token"].as_str().unwrap().to_string();
    assert_ne!(access2, access);
    assert_eq!(token(refresh_form(&refresh)).await.0, 400, "a refresh token works once");
    let mcp = |bearer: String| {
        let web = web.clone();
        let url = format!("{public}/mcp");
        async move { web.post(url).bearer_auth(bearer).json(&json!({})).send().await.unwrap().status().as_u16() }
    };
    assert_eq!(mcp(access.clone()).await, 401, "the old access token stops working");
    assert_ne!(mcp(access2.clone()).await, 401);

    // ---- a wrong verifier burns the code and the assistant ----
    let _: ConnectState = phone.post("/v1/connect", json!({})).await;
    let page = get(authorize(BACK, CHALLENGE)).await.unwrap().text().await.unwrap();
    let second = between(&page, "sprite://approve?req=", "\"").to_string();
    let done: ConnectDone = phone
        .post(&format!("/v1/connect/{second}"), ConnectAnswer { approve: true, write: false })
        .await;
    let poll: Value = get(format!("/oauth/requests/{second}")).await.unwrap().json().await.unwrap();
    let stolen = between(poll["to"].as_str().unwrap(), "code=", "&").to_string();
    let form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("client_id", client_id.clone()),
        ("code", stolen),
        ("redirect_uri", BACK.to_string()),
        ("code_verifier", "not-the-verifier".to_string()),
    ];
    assert_eq!(token(form).await.0, 400);
    let agents: Vec<AgentInfo> = phone.get("/v1/agents").await;
    assert!(agents.iter().find(|a| Some(&a.agent_id) == done.agent_id.as_ref()).expect("listed").revoked);

    // ---- saying no ----
    let _: ConnectState = phone.post("/v1/connect", json!({})).await;
    let page = get(authorize(BACK, CHALLENGE)).await.unwrap().text().await.unwrap();
    let third = between(&page, "sprite://approve?req=", "\"").to_string();
    let done: ConnectDone = phone
        .post(&format!("/v1/connect/{third}"), ConnectAnswer { approve: false, write: false })
        .await;
    assert!(done.agent_id.is_none());
    let poll: Value = get(format!("/oauth/requests/{third}")).await.unwrap().json().await.unwrap();
    assert_eq!(poll["to"], format!("{BACK}?error=access_denied&state=xyz"));

    // ---- revoking from the phone ends it ----
    let (status, _) = phone.send("DELETE", &format!("/v1/agents/{agent_id}"), None).await;
    assert_eq!(status, 200);
    assert_eq!(mcp(access2).await, 401);
    assert_eq!(token(refresh_form(fresh["refresh_token"].as_str().unwrap())).await.0, 400);
}
