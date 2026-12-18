//! An agent on the computer reaches the box through `sprite-mcp` over
//! stdin and stdout, exactly as Claude Code or Claude Desktop would.

use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::TokioChildProcess;
use serde_json::json;
use sprite_proto::*;
use sprite_testkit::*;

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_reaches_the_box_through_the_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let config = sprited::Config {
        advertised: addr.to_string(),
        ..sprited::Config::new(dir.path().join("data"), addr)
    };
    tokio::spawn(async move { sprited::run(config).await.unwrap() });
    wait_until_up(addr).await;

    let link = ClaimLink::parse(std::fs::read_to_string(dir.path().join("data/claim.txt")).unwrap().lines().nth(1).unwrap()).unwrap();
    let phone = Phone::claim(addr, &link, "Samira").await;
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();

    // The file the app writes when the person adds an agent.
    let config_path = dir.path().join("agent.json");
    std::fs::write(
        &config_path,
        json!({ "addr": addr.to_string(), "cert_pem": info.cert_pem, "token": created.token }).to_string(),
    )
    .unwrap();

    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sprite-mcp"));
    command.arg(&config_path);
    let agent = ().serve(TokioChildProcess::new(command).unwrap()).await.expect("the bridge starts and answers");

    let server = agent.peer_info().expect("server info");
    assert_eq!(server.server_info.as_ref().map(|s| s.name.as_str()), Some("sprite"));
    let tools: Vec<String> = agent.list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect();
    assert_eq!(
        tools,
        [
            "schema",
            "search",
            "get",
            "save",
            "update",
            "query",
            "table_define",
            "table_put",
            "sources",
            "refresh",
            "send_email",
            "workflows",
            "workflow_propose",
            "use_tool",
            "request_status"
        ]
    );

    let saved = agent
        .call_tool(CallToolRequestParams::new("save").with_arguments(json!({ "type": "note", "text": "Through the bridge" }).as_object().unwrap().clone()))
        .await
        .unwrap();
    assert_ne!(saved.is_error, Some(true), "{}", text_of(&saved));
    let list: NoteList = phone.get("/v1/notes").await;
    assert_eq!(list.notes[0].title, "Through the bridge");

    // A bad token never gets as far as a tool list.
    std::fs::write(
        &config_path,
        json!({ "addr": addr.to_string(), "cert_pem": info.cert_pem, "token": "sprite_wrong" }).to_string(),
    )
    .unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sprite-mcp"));
    command.arg(&config_path).stderr(std::process::Stdio::null());
    assert!(().serve(TokioChildProcess::new(command).unwrap()).await.is_err());
}
