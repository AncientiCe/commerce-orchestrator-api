//! ACP's MCP transport binding for checkout
//! (`spec/2026-04-17/openrpc/openrpc.agentic_checkout.json`).
//!
//! Served at `/api/v1/acp/mcp`, apart from the native and UCP MCP servers: each
//! speaks its own protocol's errors (ACP puts its `Error` object in a `-32000`
//! JSON-RPC error), and an ACP agent gets exactly the five ACP tools. Every tool
//! runs the same `run_acp_*` functions as the ACP REST binding.
//!
//! Wire rules (ACP `docs/mcp-binding.md`):
//! - Arguments are `meta` (the REST headers: `api_version`, `idempotency_key`,
//!   ...), `id` (the session) and `payload` (the REST request body, validated
//!   against the ACP JSON Schema).
//! - A result is the ACP `CheckoutSession` / `CheckoutSessionWithOrder` itself.
//!   It also carries the MCP `structuredContent` and `content[]` views of the
//!   same object, so generic MCP clients can read it too.
//! - ACP errors are JSON-RPC `-32000` with the ACP `Error` (`type`, `code`,
//!   `message`, `param`) in `data`; `-32602` is kept for malformed calls.

use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use orchestrator_api::{negotiate_acp_version, AuthContext};
use orchestrator_mcp::MCP_SUPPORTED_VERSIONS;
use serde_json::{json, Map, Value};

use super::acp::{
    run_acp_cancel_session, run_acp_complete_session, run_acp_create_session, run_acp_get_session,
    run_acp_update_session, AcpError, CHECKOUT_DEFS,
};
use crate::auth::AuthContextExtractor;
use crate::error::ApiError;
use crate::mcp_transport;
use crate::state::AppState;

/// The `transports` entry `/.well-known/acp.json` lists for this binding. ACP
/// communicates the endpoint itself out of band.
pub const ACP_MCP_TRANSPORT: &str = "mcp";

/// The official OpenRPC description of the binding, vendored unmodified.
/// Tools are derived from it, with schemas from the vendored ACP bundle.
const OPENRPC: &str =
    include_str!("../../tests/fixtures/acp/2026-04-17/openrpc/openrpc.agentic_checkout.json");
/// How the OpenRPC file points into the bundle.
const BUNDLE_REF_PREFIX: &str = "../json-schema/schema.agentic_checkout.json#/$defs/";
const LOCAL_REF_PREFIX: &str = "#/$defs/";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
/// ACP: every ACP error, whatever its `data.type`.
const ACP_ERROR: i64 = -32000;

const SERVER_NAME: &str = "commerce-orchestrator-acp";

struct ToolSpec {
    name: String,
    definition: Value,
    required: Vec<String>,
}

static TOOLS: LazyLock<Vec<ToolSpec>> = LazyLock::new(|| {
    let spec: Value = serde_json::from_str(OPENRPC).expect("vendored ACP OpenRPC is JSON");
    let components = &spec["components"]["schemas"];
    spec["methods"]
        .as_array()
        .expect("OpenRPC methods")
        .iter()
        .map(|method| tool_spec(method, components))
        .collect()
});

fn tool_spec(method: &Value, components: &Value) -> ToolSpec {
    let name = method["name"].as_str().unwrap_or_default().to_string();
    let params = method["params"].as_array().cloned().unwrap_or_default();
    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in &params {
        let param_name = param["name"].as_str().unwrap_or_default().to_string();
        let schema = match param["schema"]["$ref"].as_str() {
            Some(reference) if reference.starts_with("#/components/schemas/") => {
                components[reference.trim_start_matches("#/components/schemas/")].clone()
            }
            _ => param["schema"].clone(),
        };
        properties.insert(param_name.clone(), localize_refs(&schema));
        if param["required"] == true {
            required.push(param_name);
        }
    }
    let input = with_defs(json!({
        "type": "object",
        "properties": properties,
        "required": required,
    }));
    let mut output = localize_refs(&method["result"]["schema"]);
    output["type"] = json!("object");
    ToolSpec {
        definition: json!({
            "name": name,
            "title": method["summary"],
            "description": method["description"],
            "inputSchema": input,
            "outputSchema": with_defs(output),
        }),
        name,
        required,
    }
}

/// Point references into the bundle at the tool schema's own `$defs`.
fn localize_refs(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| match (key.as_str(), value.as_str()) {
                    ("$ref", Some(reference)) if reference.starts_with(BUNDLE_REF_PREFIX) => (
                        key.clone(),
                        json!(reference.replacen(BUNDLE_REF_PREFIX, LOCAL_REF_PREFIX, 1)),
                    ),
                    _ => (key.clone(), localize_refs(value)),
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(localize_refs).collect()),
        other => other.clone(),
    }
}

/// Attach every bundle definition the schema reaches, so the tool schema
/// stands alone (the binding requires `$ref` targets to be bundled).
fn with_defs(mut schema: Value) -> Value {
    let mut reached = BTreeSet::new();
    let mut pending = Vec::new();
    collect_refs(&schema, &mut pending);
    while let Some(name) = pending.pop() {
        if reached.insert(name.clone()) {
            if let Some(def) = CHECKOUT_DEFS.get(&name) {
                collect_refs(def, &mut pending);
            }
        }
    }
    if !reached.is_empty() {
        let defs: Map<String, Value> = reached
            .into_iter()
            .filter_map(|name| CHECKOUT_DEFS.get(&name).map(|def| (name, def.clone())))
            .collect();
        schema["$defs"] = Value::Object(defs);
    }
    schema
}

fn collect_refs(schema: &Value, out: &mut Vec<String>) {
    match schema {
        Value::Object(map) => {
            if let Some(name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix(LOCAL_REF_PREFIX))
            {
                out.push(name.to_string());
            }
            map.values().for_each(|v| collect_refs(v, out));
        }
        Value::Array(items) => items.iter().for_each(|v| collect_refs(v, out)),
        _ => {}
    }
}

/// POST /api/v1/acp/mcp — one JSON-RPC message per request (MCP Streamable
/// HTTP, JSON responses).
pub async fn post_message(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let message = serde_json::from_slice::<Value>(&body).ok();
    let era = match mcp_transport::check(&state, &headers, message.as_ref()) {
        Ok(era) => era,
        Err(rejection) => return rejection.into_response(),
    };
    let method = message
        .as_ref()
        .and_then(|m| m["method"].as_str())
        .unwrap_or_default()
        .to_string();
    let response = respond(&state, auth, message).await;
    mcp_transport::finish(era, &method, response).await
}

async fn respond(
    state: &AppState,
    auth: Result<AuthContextExtractor, ApiError>,
    message: Option<Value>,
) -> Response {
    let Some(message) = message else {
        orchestrator_observability::incr("acp_mcp_parse_error_total");
        return rpc_error(
            StatusCode::BAD_REQUEST,
            Value::Null,
            PARSE_ERROR,
            "Parse error",
            None,
        );
    };
    let id = message.get("id").cloned();
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "Invalid Request",
            None,
        );
    };
    // MCP server-level authentication is outside the ACP error model.
    let AuthContextExtractor(auth) = match auth {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "initialize" => {
            orchestrator_observability::incr("acp_mcp_initialize_total");
            let requested = params["protocolVersion"].as_str().unwrap_or_default();
            let version = MCP_SUPPORTED_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .copied()
                .unwrap_or(orchestrator_mcp::MCP_LEGACY_2025_VERSION);
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": server_info(),
                }),
            )
        }
        "server/discover" => rpc_result(
            id,
            json!({
                "protocolVersions": MCP_SUPPORTED_VERSIONS,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": server_info(),
            }),
        ),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => {
            orchestrator_observability::incr("acp_mcp_tools_list_total");
            let tools: Vec<&Value> = TOOLS.iter().map(|tool| &tool.definition).collect();
            rpc_result(id, json!({ "tools": tools }))
        }
        "tools/call" => call_tool(state, &auth, &params).await.into_rpc(id),
        _ => rpc_error(
            StatusCode::OK,
            id,
            METHOD_NOT_FOUND,
            format!("method not found: {method}"),
            None,
        ),
    }
}

fn server_info() -> Value {
    json!({ "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") })
}

/// Why a tool call failed, before it is put on the wire.
enum Failure {
    /// The call itself is malformed (unknown tool, missing argument).
    InvalidParams(String),
    Acp(AcpError),
}

impl From<AcpError> for Failure {
    fn from(error: AcpError) -> Self {
        Failure::Acp(error.nested_under("$.payload"))
    }
}

/// How a tool call ended.
enum Outcome {
    Payload(Value),
    Failure(Failure),
}

impl Outcome {
    fn into_rpc(self, id: Value) -> Response {
        match self {
            // The ACP object is the result; the MCP views repeat it.
            Outcome::Payload(payload) => {
                let mut result = payload.clone();
                result["content"] = json!([{ "type": "text", "text": payload.to_string() }]);
                result["structuredContent"] = payload;
                rpc_result(id, result)
            }
            Outcome::Failure(Failure::InvalidParams(message)) => {
                rpc_error(StatusCode::OK, id, INVALID_PARAMS, message, None)
            }
            Outcome::Failure(Failure::Acp(error)) => {
                let message = error.message();
                rpc_error(
                    StatusCode::OK,
                    id,
                    ACP_ERROR,
                    message,
                    Some(error.into_body()),
                )
            }
        }
    }
}

async fn call_tool(state: &AppState, auth: &AuthContext, params: &Value) -> Outcome {
    let started = Instant::now();
    let name = params["name"].as_str().unwrap_or_default();
    let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) else {
        orchestrator_observability::observe_operation(
            "acp_mcp_unknown_tool",
            "invalid_params",
            started.elapsed().as_secs_f64(),
        );
        return Outcome::Failure(Failure::InvalidParams(format!("Unknown tool: {name}")));
    };
    let outcome = match run_tool(state, auth, tool, &params["arguments"]).await {
        Ok(payload) => Outcome::Payload(payload),
        Err(failure) => Outcome::Failure(failure),
    };
    let status = match &outcome {
        Outcome::Payload(_) => "success".to_string(),
        Outcome::Failure(Failure::InvalidParams(_)) => "invalid_params".to_string(),
        Outcome::Failure(Failure::Acp(error)) => error.code().to_string(),
    };
    orchestrator_observability::observe_operation(
        &format!("acp_mcp_{}", tool.name),
        &status,
        started.elapsed().as_secs_f64(),
    );
    outcome
}

async fn run_tool(
    state: &AppState,
    auth: &AuthContext,
    tool: &ToolSpec,
    arguments: &Value,
) -> Result<Value, Failure> {
    let Some(args) = arguments.as_object() else {
        return Err(Failure::InvalidParams(
            "arguments must be an object".to_string(),
        ));
    };
    if let Some(missing) = tool.required.iter().find(|p| !args.contains_key(*p)) {
        return Err(Failure::InvalidParams(format!(
            "missing required argument: {missing}"
        )));
    }
    let meta = &arguments["meta"];
    if !meta.is_object() {
        return Err(Failure::InvalidParams("meta must be an object".to_string()));
    }
    negotiate_acp_version(meta["api_version"].as_str())
        .map_err(|e| Failure::Acp(AcpError::from(e).with_param("$.meta.api_version")))?;
    let id = || {
        arguments["id"]
            .as_str()
            .ok_or_else(|| Failure::InvalidParams("id must be a string".to_string()))
    };
    let payload = &arguments["payload"];
    let result = match tool.name.as_str() {
        "create_checkout_session" => {
            run_acp_create_session(state, auth, meta["merchant_id"].as_str(), payload).await
        }
        "get_checkout_session" => run_acp_get_session(state, auth, id()?).await,
        "update_checkout_session" => run_acp_update_session(state, auth, id()?, payload).await,
        "complete_checkout_session" => {
            let id = id()?;
            // Without a key the session is the key: it can be paid for once.
            let key = meta["idempotency_key"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("acp-mcp-complete:{id}"));
            run_acp_complete_session(state, auth, id, key, payload).await
        }
        "cancel_checkout_session" => {
            let payload = args.get("payload");
            run_acp_cancel_session(state, auth, id()?, payload).await
        }
        other => return Err(Failure::InvalidParams(format!("Unknown tool: {other}"))),
    };
    result.map_err(Failure::from)
}

fn rpc_result(id: Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn rpc_error(
    status: StatusCode,
    id: Value,
    code: i64,
    message: impl Into<String>,
    data: Option<Value>,
) -> Response {
    mcp_transport::rpc_error(status, Some(id), code, message, data)
}
