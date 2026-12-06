//! `sprite-mcp`: a small bridge that runs on your computer, next to an
//! agent such as Claude Code or Claude Desktop.
//!
//! The agent talks MCP to this program over stdin and stdout. This program
//! talks MCP to the Sprite box over HTTPS, trusting only that box's
//! certificate and sending the agent's token. Nothing else on the computer
//! can use the connection, and the box is never exposed to the internet.
//!
//! Usage: `sprite-mcp <config.json>`, where the file holds
//! `{"addr": "192.168.1.20:8443", "cert_pem": "…", "token": "sprite_…"}`.
//! The Sprite app writes that file when you add an agent.

use std::net::ToSocketAddrs;

use anyhow::{Context, Result, anyhow};
use rmcp::model::{CallToolRequestParams, CallToolResponse, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig};
use rmcp::service::{RequestContext, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt};
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    addr: String,
    cert_pem: String,
    token: String,
}

struct Bridge {
    upstream: RunningService<RoleClient, ()>,
}

fn upstream_error(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(format!("could not reach the Sprite box: {e}"), None)
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        if let Some(theirs) = self.upstream.peer_info() {
            if let Some(server) = theirs.server_info.clone() {
                info.server_info = server;
            }
            info.instructions = theirs.instructions.clone();
        }
        info
    }

    async fn list_tools(&self, request: Option<PaginatedRequestParams>, _context: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        self.upstream.list_tools(request).await.map_err(upstream_error)
    }

    async fn call_tool(&self, request: CallToolRequestParams, _context: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        self.upstream.call_tool_once(request).await.map_err(upstream_error)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args().nth(1).ok_or_else(|| anyhow!("usage: sprite-mcp <config.json>"))?;
    let config: Config = serde_json::from_str(&std::fs::read_to_string(&path).with_context(|| format!("read {path}"))?)
        .with_context(|| format!("{path} is not a Sprite agent config"))?;
    let addr = config
        .addr
        .to_socket_addrs()
        .with_context(|| format!("resolve {}", config.addr))?
        .next()
        .ok_or_else(|| anyhow!("no address for {}", config.addr))?;

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let http = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(config.cert_pem.as_bytes()).context("cert_pem is not a certificate")?])
        .resolve(sprite_proto::TLS_NAME, addr)
        .build()?;
    let uri = format!("https://{}:{}/mcp", sprite_proto::TLS_NAME, addr.port());
    let transport = StreamableHttpClientTransport::with_client(http, StreamableHttpClientTransportConfig::with_uri(uri).auth_header(config.token));
    let upstream = ().serve(transport).await.map_err(|e| anyhow!("could not connect to the Sprite box at {}: {e}", config.addr))?;

    // Logs go to stderr: stdout carries the protocol.
    eprintln!("sprite-mcp: connected to the Sprite box at {}", config.addr);
    Bridge { upstream }.serve(rmcp::transport::stdio()).await?.waiting().await?;
    Ok(())
}
