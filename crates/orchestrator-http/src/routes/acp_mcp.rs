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

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use orchestrator_api::{
    negotiate_acp_version, parse_acp_session_id, AcpItemRef, AcpLineItem, AcpVersionError,
    AuthContext, ACP_API_VERSION,
};
use orchestrator_core::contract::{
    AddItemPayload, CartCommand, CartId, CartProjection, CartStatus, CheckoutRequest,
    CreateCartPayload, CustomerHint, PaymentIntent, TransactionStatus,
};
use orchestrator_mcp::MCP_SUPPORTED_VERSIONS;
use serde_json::{json, Map, Value};

use super::v1::{
    run_acp_cancel_session, run_acp_complete_session, run_acp_create_session, run_acp_get_session,
    run_acp_update_session,
};
use crate::auth::AuthContextExtractor;
use crate::error::ApiError;
use crate::mcp_transport;
use crate::state::AppState;

/// The `transports` entry `/.well-known/acp.json` lists for this binding. ACP
/// communicates the endpoint itself out of band.
pub const ACP_MCP_TRANSPORT: &str = "mcp";

/// The official OpenRPC description of the binding and the JSON Schema bundle
/// it references, vendored unmodified. Tools are derived from them.
const OPENRPC: &str =
    include_str!("../../tests/fixtures/acp/2026-04-17/openrpc/openrpc.agentic_checkout.json");
const SCHEMA_BUNDLE: &str =
    include_str!("../../tests/fixtures/acp/2026-04-17/json-schema/schema.agentic_checkout.json");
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
    /// `$defs` name of the `payload` schema, when the tool takes one.
    payload: Option<String>,
}

static BUNDLE_DEFS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let bundle: Value = serde_json::from_str(SCHEMA_BUNDLE).expect("vendored ACP schema is JSON");
    bundle["$defs"].as_object().cloned().expect("ACP $defs")
});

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

/// Payload validators, one per request schema, compiled against the bundle.
static VALIDATORS: LazyLock<HashMap<String, jsonschema::Validator>> = LazyLock::new(|| {
    TOOLS
        .iter()
        .filter_map(|tool| tool.payload.clone())
        .map(|name| {
            let schema = json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$ref": format!("{LOCAL_REF_PREFIX}{name}"),
                "$defs": *BUNDLE_DEFS,
            });
            let validator =
                jsonschema::validator_for(&schema).expect("ACP request schema compiles");
            (name, validator)
        })
        .collect()
});

fn tool_spec(method: &Value, components: &Value) -> ToolSpec {
    let name = method["name"].as_str().unwrap_or_default().to_string();
    let params = method["params"].as_array().cloned().unwrap_or_default();
    let mut properties = Map::new();
    let mut required = Vec::new();
    let mut payload = None;
    for param in &params {
        let param_name = param["name"].as_str().unwrap_or_default().to_string();
        let schema = match param["schema"]["$ref"].as_str() {
            Some(reference) if reference.starts_with("#/components/schemas/") => {
                components[reference.trim_start_matches("#/components/schemas/")].clone()
            }
            _ => param["schema"].clone(),
        };
        if param_name == "payload" {
            payload = bundle_def_name(&schema);
        }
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
        payload,
    }
}

fn bundle_def_name(schema: &Value) -> Option<String> {
    schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix(BUNDLE_REF_PREFIX))
        .map(str::to_string)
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
            if let Some(def) = BUNDLE_DEFS.get(&name) {
                collect_refs(def, &mut pending);
            }
        }
    }
    if !reached.is_empty() {
        let defs: Map<String, Value> = reached
            .into_iter()
            .filter_map(|name| BUNDLE_DEFS.get(&name).map(|def| (name, def.clone())))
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
    /// An ACP error; the value is the ACP `Error` object.
    Acp(Value),
}

impl Failure {
    fn acp(kind: &str, code: &str, message: impl Into<String>, param: Option<&str>) -> Self {
        let mut error = json!({ "type": kind, "code": code, "message": message.into() });
        if let Some(param) = param {
            error["param"] = json!(param);
        }
        Failure::Acp(error)
    }

    /// Metric label; never caller-controlled text.
    fn kind(&self) -> String {
        match self {
            Failure::InvalidParams(_) => "invalid_params".to_string(),
            Failure::Acp(error) => error["code"].as_str().unwrap_or("error").to_string(),
        }
    }
}

impl From<AcpVersionError> for Failure {
    fn from(error: AcpVersionError) -> Self {
        let mut data = error.to_json();
        data["param"] = json!("$.meta.api_version");
        Failure::Acp(data)
    }
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        let (status, code, message) = error.parts();
        let (kind, code) = match (status, code.as_str()) {
            (StatusCode::NOT_FOUND, _) => ("invalid_request", "session_not_found"),
            (StatusCode::UNAUTHORIZED, _) => ("invalid_request", "unauthorized"),
            (StatusCode::FORBIDDEN, _) => ("invalid_request", "forbidden"),
            (StatusCode::CONFLICT, _) => ("invalid_request", "idempotency_conflict"),
            (_, "PAYMENT_ERROR") => ("processing_error", "payment_declined"),
            (StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS, _) => {
                ("service_unavailable", "service_unavailable")
            }
            (status, _) if status.is_client_error() => {
                return Failure::acp("invalid_request", &code.to_ascii_lowercase(), message, None)
            }
            _ => ("processing_error", "internal_error"),
        };
        let param = (code == "session_not_found").then_some("$.id");
        Failure::acp(kind, code, message, param)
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
                let message = error["message"].as_str().unwrap_or_default().to_string();
                rpc_error(StatusCode::OK, id, ACP_ERROR, message, Some(error))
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
        Outcome::Failure(failure) => failure.kind(),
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
    negotiate_acp_version(meta["api_version"].as_str())?;
    let payload = &arguments["payload"];
    if let (Some(schema), true) = (&tool.payload, args.contains_key("payload")) {
        validate_payload(schema, payload)?;
    }
    let session = || -> Result<(String, CartId), Failure> {
        let id = arguments["id"]
            .as_str()
            .ok_or_else(|| Failure::InvalidParams("id must be a string".to_string()))?;
        let cart_id = parse_acp_session_id(id).map_err(|_| {
            Failure::acp(
                "invalid_request",
                "session_not_found",
                format!("Checkout session {id} not found"),
                Some("$.id"),
            )
        })?;
        Ok((id.to_string(), cart_id))
    };

    match tool.name.as_str() {
        "create_checkout_session" => {
            let merchant_id = merchant(state, meta)?;
            let currency = payload["currency"].as_str().unwrap_or_default().to_string();
            let items = item_quantities(&payload["line_items"])
                .into_iter()
                .map(|(item_id, quantity)| {
                    CartCommand::AddItem(AddItemPayload { item_id, quantity })
                })
                .collect();
            let create = CartCommand::CreateCart(CreateCartPayload {
                merchant_id,
                currency,
                tenant_id: None,
            });
            let projection = run_acp_create_session(state, auth, create, items).await?;
            Ok(acp_session(&projection))
        }
        "get_checkout_session" => {
            let (_, cart_id) = session()?;
            Ok(acp_session(
                &run_acp_get_session(state, auth, cart_id).await?,
            ))
        }
        "update_checkout_session" => {
            let (_, cart_id) = session()?;
            let current = run_acp_get_session(state, auth, cart_id).await?;
            let projection = match payload.get("line_items") {
                Some(items) => {
                    let lines = item_quantities(items)
                        .into_iter()
                        .map(|(item_id, quantity)| AcpLineItem {
                            id: current
                                .lines
                                .iter()
                                .find(|line| line.item_id == item_id)
                                .map(|line| line.line_id.clone()),
                            item: AcpItemRef { id: item_id },
                            quantity,
                        })
                        .collect();
                    run_acp_update_session(state, auth, cart_id, lines).await?
                }
                None => current,
            };
            Ok(acp_session(&projection))
        }
        "complete_checkout_session" => {
            let (id, cart_id) = session()?;
            complete(state, auth, &id, cart_id, meta, payload).await
        }
        "cancel_checkout_session" => {
            let (_, cart_id) = session()?;
            let current = run_acp_get_session(state, auth, cart_id).await?;
            let projection = if current.status == CartStatus::Cancelled {
                current
            } else {
                run_acp_cancel_session(state, auth, cart_id).await?
            };
            Ok(acp_session(&projection))
        }
        other => Err(Failure::InvalidParams(format!("Unknown tool: {other}"))),
    }
}

/// ACP payloads carry no merchant: `meta.merchant_id` (meta is open for
/// extensions), else the deployment's default merchant.
fn merchant(state: &AppState, meta: &Value) -> Result<String, Failure> {
    meta["merchant_id"]
        .as_str()
        .map(str::to_string)
        .or_else(|| state.default_merchant_id.clone())
        .ok_or_else(|| {
            Failure::acp(
                "invalid_request",
                "merchant_required",
                "merchant_id is required: send meta.merchant_id or configure UCP_DEFAULT_MERCHANT_ID",
                Some("$.meta.merchant_id"),
            )
        })
}

/// ACP `Item`s carry no quantity: each entry is one unit. Quantities per item,
/// in first-seen order.
fn item_quantities(items: &Value) -> Vec<(String, u32)> {
    let mut order = Vec::new();
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for id in items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["id"].as_str())
    {
        let count = counts.entry(id.to_string()).or_insert(0);
        if *count == 0 {
            order.push(id.to_string());
        }
        *count += 1;
    }
    order
        .into_iter()
        .map(|id| {
            let quantity = counts[&id];
            (id, quantity)
        })
        .collect()
}

fn validate_payload(schema: &str, payload: &Value) -> Result<(), Failure> {
    let Some(validator) = VALIDATORS.get(schema) else {
        return Ok(());
    };
    let Some(error) = validator.iter_errors(payload).next() else {
        return Ok(());
    };
    let mut param = String::from("$.payload");
    for segment in error.instance_path().as_str().split('/').skip(1) {
        match segment.parse::<usize>() {
            Ok(index) => param.push_str(&format!("[{index}]")),
            Err(_) => param.push_str(&format!(".{segment}")),
        }
    }
    if let jsonschema::error::ValidationErrorKind::Required { property } = error.kind() {
        if let Some(property) = property.as_str() {
            param.push_str(&format!(".{property}"));
        }
    }
    Err(Failure::acp(
        "invalid_request",
        "invalid_payload",
        format!("payload does not match {schema}: {error}"),
        Some(&param),
    ))
}

/// ACP Complete Checkout Session. The idempotency key is `meta.idempotency_key`,
/// else one derived from the session (a session can be paid for only once), so
/// a retry replays the first outcome; a key spent on another session is a
/// conflict.
async fn complete(
    state: &AppState,
    auth: &AuthContext,
    session_id: &str,
    cart_id: CartId,
    meta: &Value,
    payload: &Value,
) -> Result<Value, Failure> {
    let payment = &payload["payment_data"];
    let token = payment["instrument"]["credential"]["token"]
        .as_str()
        .ok_or_else(|| {
            Failure::acp(
                "invalid_request",
                "unsupported_payment_method",
                "payment_data needs handler_id and instrument.credential.token; purchase orders are not supported",
                Some("$.payload.payment_data"),
            )
        })?
        .to_string();
    let idempotency_key = meta["idempotency_key"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("acp-mcp-complete:{session_id}"));
    let buyer = &payload["buyer"];
    let full_name = buyer["full_name"].as_str().map(str::to_string).or_else(|| {
        let name = [buyer["first_name"].as_str(), buyer["last_name"].as_str()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        (!name.is_empty()).then_some(name)
    });
    let (projection, result) =
        run_acp_complete_session(state, auth, cart_id, |projection| CheckoutRequest {
            tenant_id: auth.tenant_id.clone(),
            merchant_id: projection.merchant_id.clone(),
            cart_id,
            cart_version: projection.version,
            currency: projection.currency.clone(),
            customer: buyer.is_object().then(|| CustomerHint {
                email: buyer["email"].as_str().map(str::to_string),
                full_name: full_name.clone(),
            }),
            location: None,
            payment_intent: PaymentIntent {
                amount_minor: projection.total_minor,
                token_or_reference: token.clone(),
                ap2_consent_proof: None,
                payment_handler_id: payment["handler_id"].as_str().map(str::to_string),
                payment_method_type: None,
                mpp_method: None,
                mpp_intent: None,
            },
            idempotency_key: idempotency_key.clone(),
        })
        .await?;
    let order = match &result.order_id {
        Some(order_id) => state
            .facade
            .get_order(order_id)
            .await
            .map_err(ApiError::from)?,
        None => None,
    };
    if order
        .as_ref()
        .is_some_and(|order| order.checkout_id != cart_id)
    {
        return Err(Failure::acp(
            "invalid_request",
            "idempotency_conflict",
            "Idempotency key reused with a different checkout session",
            Some("$.meta.idempotency_key"),
        ));
    }
    match (result.status, order) {
        (TransactionStatus::Completed, Some(order)) => {
            let mut session = acp_session(&projection);
            session["status"] = json!("completed");
            session["order"] = json!({
                "id": order.order_id,
                "checkout_session_id": session_id,
                "permalink_url": absolute_url(&state.discovery_base_url, &order.permalink_url),
            });
            Ok(session)
        }
        (status, _) => Err(Failure::acp(
            "processing_error",
            "payment_declined",
            format!("checkout ended {status:?}"),
            None,
        )),
    }
}

fn absolute_url(base: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }
}

fn total(kind: &str, display_text: &str, amount: i64) -> Value {
    json!({ "type": kind, "display_text": display_text, "amount": amount })
}

/// A cart as an ACP `2026-04-17` `CheckoutSession`.
fn acp_session(projection: &CartProjection) -> Value {
    let status = match projection.status {
        CartStatus::Cancelled => "canceled",
        _ if projection.lines.is_empty() => "not_ready_for_payment",
        _ => "ready_for_payment",
    };
    let line_items: Vec<Value> = projection
        .lines
        .iter()
        .map(|line| {
            let amount = line.unit_price_minor * i64::from(line.quantity);
            json!({
                "id": line.line_id,
                "item": { "id": line.item_id },
                "quantity": line.quantity,
                "name": line.title,
                "unit_amount": line.unit_price_minor,
                "totals": [total("subtotal", "Subtotal", amount), total("total", "Total", amount)],
            })
        })
        .collect();
    let mut totals = vec![total("subtotal", "Subtotal", projection.subtotal_minor)];
    if projection.discount_minor > 0 {
        totals.push(total("discount", "Discount", projection.discount_minor));
    }
    if projection.fulfillment_minor > 0 {
        totals.push(total(
            "fulfillment",
            "Fulfillment",
            projection.fulfillment_minor,
        ));
    }
    totals.push(total("tax", "Tax", projection.tax_minor));
    totals.push(total("total", "Total", projection.total_minor));
    json!({
        "id": orchestrator_api::cart_id_to_acp_session_id(projection.cart_id),
        "protocol": { "version": ACP_API_VERSION },
        "capabilities": {},
        "status": status,
        "currency": projection.currency,
        "line_items": line_items,
        "fulfillment_options": [],
        "totals": totals,
        "messages": [],
        "links": [],
    })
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
