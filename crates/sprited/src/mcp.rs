//! The MCP server for agents. Slice 1 has five of the 19 core tools:
//! `search`, `get`, `save`, `update` and `schema`.
//!
//! An agent holds a bearer token that belongs to one person and carries a
//! grant list. Every call is written to that person's access log. While the
//! person's data is locked the tool list stays the same and every data tool
//! answers with one fixed sentence.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Map, Value, json};
use sprite_notes::Edit;
use sprite_proto::{AgentInfo, b64, unb64};

use crate::hub::{AgentRef, Hub};
use crate::iso;
use crate::store::{NoteView, OWN_TYPES, Store};

pub const LOCKED: &str = "Sprite is locked. Ask the person to unlock it in the Sprite app.";

#[derive(Clone)]
pub struct SpriteMcp {
    hub: Arc<Hub>,
}

pub fn service(hub: Arc<Hub>) -> StreamableHttpService<SpriteMcp, LocalSessionManager> {
    let mut config = StreamableHttpServerConfig::default();
    // Stateless: nothing about an agent lives in this process between calls.
    config.legacy_session_mode = false;
    config.json_response = true;
    // Clients reach the box by address but name it by its certificate name.
    config.allowed_hosts = vec![sprite_proto::TLS_NAME.into(), "localhost".into(), "127.0.0.1".into()];
    if let Some(host) = url::Url::parse(&hub.public_url).ok().and_then(|u| u.host_str().map(str::to_string)) {
        config.allowed_hosts.push(host);
    }
    StreamableHttpService::new(move || Ok(SpriteMcp { hub: hub.clone() }), Default::default(), config)
}

/// Turn the bearer token into the agent it belongs to, or refuse.
pub async fn require_agent(State(hub): State<Arc<Hub>>, mut req: Request, next: Next) -> Response {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match token.and_then(|t| hub.agent_by_token(t.trim())) {
        Some(agent) => {
            req.extensions_mut().insert(agent);
            next.run(req).await
        }
        None => {
            // Tell an OAuth client where to find the sign-in details.
            let challenge = if hub.public_url.is_empty() {
                "Bearer".to_string()
            } else {
                format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"", hub.public_url)
            };
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, challenge)],
                "a Sprite agent token is required\n",
            )
                .into_response()
        }
    }
}

fn tool(name: &'static str, description: &'static str, schema: Value) -> Tool {
    let Value::Object(schema) = schema else {
        unreachable!("tool schemas are objects")
    };
    Tool::new(name, description, Arc::new(schema))
}

fn tools() -> Vec<Tool> {
    let types = json!({ "type": "string", "enum": OWN_TYPES });
    vec![
        tool(
            "schema",
            "List the types of item this person has and what you may do with each. Call this first: a type that is not listed has no data here, so don't offer answers about it.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "search",
            "Full-text search across the person's notes, tasks and list items. An empty query lists the most recently changed. Returns ids, titles and a snippet; use `get` for the whole item.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Words to look for. All must match; the last may be a prefix." },
                    "types": { "type": "array", "items": types, "description": "Only these types. Default: all you may read." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "get",
            "Read one item: its blocks with their ids, its text as Markdown, and the `version` you read. Pass that version to `update`.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
                "additionalProperties": false
            }),
        ),
        tool(
            "save",
            "Create a note, task or list item in the person's own store. The text is simple Markdown: headings, lists, `- [ ]` tasks, quotes, code. To change an existing item use `update`, never `save`.",
            json!({
                "type": "object",
                "properties": {
                    "type": types,
                    "title": { "type": "string" },
                    "text": { "type": "string", "description": "The body, as simple Markdown." },
                    "fields": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Typed fields such as status, due_at (ISO 8601) or list." }
                },
                "required": ["type"],
                "additionalProperties": false
            }),
        ),
        tool(
            "update",
            "Change an item with small edits to its blocks. Send the `version` from your last `get`: your edits are applied to what you read and merged with anything the person or another agent wrote since, so nobody's change is lost. Never resend a whole note. All edits apply or none do.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "version": { "type": "string", "description": "The version returned by `get` or by your last `update`." },
                    "edits": {
                        "type": "array",
                        "description": "Each edit is an object with an `op`. insert_block: {op, at: \"start\" | \"end\" | {after: blockId} | {before: blockId}, kind?: paragraph | heading | list_item | task | quote | code, level?, checked?, text}. replace_text: {op, block, find, replace} replaces the first match inside one block. set_text: {op, block, text}. set_checked: {op, block, checked}. set_kind: {op, block, kind, level?}. move_block: {op, block, at}. delete_block: {op, block}. set_title: {op, title}. set_field: {op, key, value}.",
                        "items": { "type": "object", "properties": { "op": { "type": "string" } }, "required": ["op"] }
                    },
                    "archive": { "type": "boolean", "description": "true archives the item, false brings it back." }
                },
                "required": ["id", "version"],
                "additionalProperties": false
            }),
        ),
    ]
}

struct Caller {
    info: AgentInfo,
    store: Arc<Store>,
}

impl Caller {
    fn can(&self, kind: &str, write: bool) -> bool {
        self.info
            .grants
            .iter()
            .any(|g| g.kind == kind && (g.access == "write" || (!write && g.access == "read")))
    }

    fn readable(&self) -> Vec<String> {
        OWN_TYPES.iter().filter(|t| self.can(t, false)).map(|t| t.to_string()).collect()
    }

    fn by(&self) -> String {
        format!("agent:{}", self.info.name)
    }
}

type ToolResult = Result<Value, String>;

fn arg_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{key}` is required and must be a string"))
}

fn note_json(view: &NoteView) -> Value {
    json!({
        "id": view.summary.id,
        "type": view.summary.kind,
        "title": view.note.title(),
        "version": b64(&view.note.version()),
        "updated_at": iso(view.summary.updated_at),
        "archived": view.summary.archived,
        "fields": view.note.fields().into_iter().collect::<std::collections::BTreeMap<_, _>>(),
        "blocks": view.note.blocks(),
        "markdown": view.note.to_markdown(),
        "writers": view.note.authors().into_iter().map(|(_, name)| name).collect::<std::collections::BTreeSet<_>>(),
    })
}

impl SpriteMcp {
    fn schema(&self, caller: &Caller) -> ToolResult {
        let counts = caller.store.counts().map_err(|e| e.to_string())?;
        let types: Vec<Value> = OWN_TYPES
            .iter()
            .filter(|t| caller.can(t, false))
            .map(|t| {
                json!({
                    "type": t,
                    "access": if caller.can(t, true) { "read and write" } else { "read" },
                    "count": counts.iter().find(|(k, _)| k == t).map(|(_, n)| *n).unwrap_or(0),
                    "source": "written by the person and their agents",
                    "fields": ["title", "text (Markdown blocks)", "status", "due_at", "list"],
                })
            })
            .collect();
        Ok(json!({
            "types": types,
            "note": "Only the types listed exist on this Sprite. No other source (mail, calendar, money, health) is connected, so there is no such data to query.",
        }))
    }

    fn search(&self, caller: &Caller, args: &Map<String, Value>) -> ToolResult {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10).clamp(1, 50) as usize;
        let readable = caller.readable();
        let mut kinds: Vec<String> = match args.get("types").and_then(Value::as_array) {
            Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            None => readable.clone(),
        };
        if let Some(denied) = kinds.iter().find(|k| !readable.contains(k)) {
            return Err(format!("you may not read `{denied}`; `schema` lists what you may"));
        }
        if kinds.is_empty() {
            kinds = readable;
        }
        let hits = caller.store.search(query, &kinds, limit).map_err(|e| e.to_string())?;
        let results: Vec<Value> = hits
            .iter()
            .map(|h| json!({ "id": h.id, "type": h.kind, "title": h.title, "snippet": h.snippet, "updated_at": iso(h.updated_at) }))
            .collect();
        Ok(json!({ "results": results }))
    }

    fn get(&self, caller: &Caller, args: &Map<String, Value>) -> ToolResult {
        let id = arg_str(args, "id")?;
        let view = caller.store.note(id).map_err(|e| e.to_string())?.filter(|v| caller.can(&v.summary.kind, false));
        // The same answer for "no such item" and "not yours to read".
        view.map(|v| note_json(&v)).ok_or_else(|| format!("no item with id {id}"))
    }

    fn save(&self, caller: &Caller, args: &Map<String, Value>) -> ToolResult {
        let kind = arg_str(args, "type")?;
        if !OWN_TYPES.contains(&kind) {
            return Err(format!("`type` must be one of {}", OWN_TYPES.join(", ")));
        }
        if !caller.can(kind, true) {
            return Err(format!("you may not write `{kind}`"));
        }
        let title = args.get("title").and_then(Value::as_str).unwrap_or("");
        let text = args.get("text").and_then(Value::as_str).unwrap_or("");
        if title.trim().is_empty() && text.trim().is_empty() {
            return Err("give a `title`, a `text`, or both".into());
        }
        let mut fields = Vec::new();
        if let Some(obj) = args.get("fields").and_then(Value::as_object) {
            for (k, v) in obj {
                fields.push((k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())));
            }
        }
        let view = caller.store.note_create(kind, title, text, &fields, &caller.by()).map_err(|e| e.to_string())?;
        self.hub.bump();
        Ok(json!({ "id": view.summary.id, "type": kind, "version": b64(&view.note.version()) }))
    }

    fn update(&self, caller: &Caller, args: &Map<String, Value>) -> ToolResult {
        let id = arg_str(args, "id")?;
        let version = unb64(arg_str(args, "version")?).map_err(|_| "`version` is not one this Sprite gave you; call `get` again".to_string())?;
        let edits: Vec<Edit> = match args.get("edits") {
            Some(v) => serde_json::from_value(v.clone()).map_err(|e| format!("could not read `edits`: {e}"))?,
            None => Vec::new(),
        };
        let archive = args.get("archive").and_then(Value::as_bool);
        if edits.is_empty() && archive.is_none() {
            return Err("nothing to do: give `edits`, `archive`, or both".into());
        }
        let existing = caller.store.note(id).map_err(|e| e.to_string())?.filter(|v| caller.can(&v.summary.kind, false));
        let Some(existing) = existing else {
            return Err(format!("no item with id {id}"));
        };
        if !caller.can(&existing.summary.kind, true) {
            return Err(format!("you may read `{}` but not change it", existing.summary.kind));
        }
        let (view, created) = caller.store.note_edit(id, &version, &edits, archive, &caller.by()).map_err(|e| e.to_string())?;
        self.hub.bump();
        Ok(json!({
            "id": id,
            "version": b64(&view.note.version()),
            "new_blocks": created,
            "archived": view.summary.archived,
            "markdown": view.note.to_markdown(),
        }))
    }
}

/// What the access log says a call touched. It is stored inside the person's
/// encrypted database, next to the data it describes.
fn detail(name: &str, args: &Map<String, Value>) -> String {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match name {
        "search" => format!("query: {}", s("query")),
        "get" => s("id"),
        "save" => format!("{} {}", s("type"), s("title")).trim().to_string(),
        "update" => {
            let n = args.get("edits").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            format!("{} ({n} edits, from version {})", s("id"), s("version"))
        }
        _ => String::new(),
    }
}

impl ServerHandler for SpriteMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("sprite", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Sprite is this person's own data box. Call `schema` first to see which types exist here. \
                 Read with `search` and `get`; create with `save`; change with `update`, sending small edits \
                 and the version you read. Never resend a whole note.",
            )
    }

    async fn list_tools(&self, _request: Option<PaginatedRequestParams>, _context: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(&self, request: CallToolRequestParams, context: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        let agent = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<AgentRef>())
            .cloned()
            .ok_or_else(|| ErrorData::invalid_request("no agent token on this call", None))?;
        let name = request.name.to_string();
        let args = request.arguments.unwrap_or_default();
        if !tools().iter().any(|t| t.name == name) {
            return Err(ErrorData::invalid_params(format!("unknown tool {name}"), None));
        }

        let fail = |text: &str| Ok(CallToolResult::error(vec![ContentBlock::text(text.to_string())]).into());
        let Some(store) = self.hub.store(&agent.person_id) else {
            return fail(LOCKED);
        };
        let info = match store.agent(&agent.agent_id) {
            Ok(Some(info)) if !info.revoked => info,
            _ => return fail("this agent is no longer allowed on this Sprite"),
        };
        let caller = Caller { info, store };

        let hub = self.clone();
        let (tool_name, call_args) = (name.clone(), args.clone());
        // Database work is blocking; keep it off the async workers.
        let (caller, result) = tokio::task::spawn_blocking(move || {
            let result = match tool_name.as_str() {
                "schema" => hub.schema(&caller),
                "search" => hub.search(&caller, &call_args),
                "get" => hub.get(&caller, &call_args),
                "save" => hub.save(&caller, &call_args),
                "update" => hub.update(&caller, &call_args),
                _ => Err("unknown tool".to_string()),
            };
            (caller, result)
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

        let _ = caller
            .store
            .log_access(&caller.info.agent_id, &caller.info.name, &name, &detail(&name, &args), result.is_ok());
        match result {
            Ok(value) => Ok(CallToolResult::success(vec![ContentBlock::text(serde_json::to_string_pretty(&value).unwrap_or_default())]).into()),
            Err(text) => fail(&text),
        }
    }
}
