//! UCP's MCP binding for the shopping service (`services/shopping/mcp.openrpc.json`).
//!
//! Served at [`UCP_MCP_PATH`], apart from the orchestrator's native MCP server:
//! both define `create_cart`, `get_cart` and `get_order`, with different
//! arguments. Every tool runs the same `run_ucp_*` functions as the UCP REST
//! binding, so the two transports cannot drift apart.
//!
//! Wire rules (UCP `2026-08-25` overview, "Model Context Protocol" and "Error
//! Handling"):
//! - Each operation is an MCP tool; its arguments are the OpenRPC params, with
//!   request metadata (`ucp-agent`, `idempotency-key`) in `arguments.meta`.
//! - A result carries the UCP payload in `structuredContent` and the same JSON
//!   serialized in `content[]`.
//! - Business outcomes (an unknown checkout, a declined payment) are results
//!   holding a UCP error response; protocol failures are JSON-RPC errors with the
//!   matching HTTP status: `-32001` for profile problems, `-32000` for
//!   401/403/409, `-32603` for server faults.
//!
//! [`UCP_MCP_PATH`]: orchestrator_api::UCP_MCP_PATH

use std::sync::LazyLock;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use orchestrator_api::AuthContext;
use orchestrator_core::contract::{
    CartStatus, CheckoutRequest, CustomerHint, PaymentIntent, TransactionStatus,
};
use orchestrator_core::UCP_LATEST_VERSION;
use orchestrator_mcp::MCP_SUPPORTED_VERSIONS;
use serde_json::{json, Map, Value};

use super::v1::{
    load_ucp_cart, run_ucp_cancel_cart, run_ucp_cancel_checkout, run_ucp_create_cart,
    run_ucp_create_checkout, run_ucp_get_cart, run_ucp_get_checkout, run_ucp_get_order,
    run_ucp_update_cart, run_ucp_update_checkout, start_ucp_checkout,
};
use crate::auth::AuthContextExtractor;
use crate::dto::{UcpCartRequestDto, UcpCartResponseDto, UcpEnvelopeDto};
use crate::error::ApiError;
use crate::state::AppState;
use crate::ucp_negotiation::{tool_capability, NegotiationError};

/// The official OpenRPC description of the binding, vendored unmodified with
/// the other UCP `2026-08-25` artifacts. Tool definitions are derived from it.
const OPENRPC: &str =
    include_str!("../../tests/fixtures/ucp/2026-08-25/services/shopping/mcp.openrpc.json");

/// OpenRPC methods this deployment serves as tools.
const SERVED_TOOLS: &[&str] = &[
    "search_catalog",
    "lookup_catalog",
    "get_product",
    "create_checkout",
    "get_checkout",
    "update_checkout",
    "complete_checkout",
    "cancel_checkout",
    "create_cart",
    "get_cart",
    "update_cart",
    "cancel_cart",
    "get_order",
];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
/// UCP: authentication, authorization, idempotency conflicts, rate limits.
const UCP_PROTOCOL_ERROR: i64 = -32000;
/// UCP: discovery and version failures (`invalid_profile_url`, ...).
const UCP_DISCOVERY_ERROR: i64 = -32001;

const SERVER_NAME: &str = "commerce-orchestrator-ucp";

struct ToolSpec {
    name: String,
    definition: Value,
    required: Vec<String>,
    needs_idempotency_key: bool,
}

static TOOLS: LazyLock<Vec<ToolSpec>> = LazyLock::new(|| {
    let spec: Value = serde_json::from_str(OPENRPC).expect("vendored UCP OpenRPC is valid JSON");
    let components = spec["components"]["schemas"].clone();
    spec["methods"]
        .as_array()
        .expect("OpenRPC methods")
        .iter()
        .filter(|method| SERVED_TOOLS.contains(&method["name"].as_str().unwrap_or("")))
        .map(|method| tool_spec(method, &components))
        .collect()
});

fn tool_spec(method: &Value, components: &Value) -> ToolSpec {
    let name = method["name"].as_str().unwrap_or_default().to_string();
    let params = method["params"].as_array().cloned().unwrap_or_default();
    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in &params {
        let param_name = param["name"].as_str().unwrap_or_default().to_string();
        properties.insert(
            param_name.clone(),
            resolve_components(&param["schema"], components),
        );
        if param["required"] == true {
            required.push(param_name);
        }
    }
    let needs_idempotency_key = params
        .iter()
        .filter(|param| param["name"] == "meta")
        .flat_map(|param| {
            param["schema"]["allOf"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .any(|part| {
            part["required"]
                .as_array()
                .is_some_and(|names| names.iter().any(|n| n == "idempotency-key"))
        });
    let mut output = resolve_components(&method["result"]["schema"], components);
    if let Some(output) = output.as_object_mut() {
        output.insert("type".to_string(), json!("object"));
    }
    let description = method
        .get("description")
        .or_else(|| method.get("summary"))
        .cloned()
        .unwrap_or_default();
    ToolSpec {
        definition: json!({
            "name": name,
            "title": method["summary"],
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
            },
            "outputSchema": output,
        }),
        name,
        required,
        needs_idempotency_key,
    }
}

/// Inline the document-local `#/components/schemas/*` references, so a client
/// reading `tools/list` needs no OpenRPC context; `https://ucp.dev` schema
/// references stay as they are.
fn resolve_components(schema: &Value, components: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            if let Some(name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix("#/components/schemas/"))
            {
                return resolve_components(&components[name], components);
            }
            Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), resolve_components(v, components)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| resolve_components(v, components))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// POST /api/v1/ucp/mcp — one JSON-RPC message per request (MCP Streamable
/// HTTP, JSON responses).
pub async fn post_message(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        orchestrator_observability::incr("ucp_mcp_parse_error_total");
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
    if let Some(version) = headers
        .get("mcp-protocol-version")
        .and_then(|v| v.to_str().ok())
    {
        if !MCP_SUPPORTED_VERSIONS.contains(&version.trim()) {
            orchestrator_observability::incr("ucp_mcp_version_unsupported_total");
            return rpc_error(
                StatusCode::BAD_REQUEST,
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "Unsupported protocol version",
                Some(json!({ "supported": MCP_SUPPORTED_VERSIONS, "requested": version })),
            );
        }
    }
    let auth = match auth {
        Ok(AuthContextExtractor(auth)) => auth,
        Err(error) => {
            let failure = Failure::from(error);
            return failure.into_response(id.unwrap_or(Value::Null));
        }
    };
    // A notification gets no response body.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "initialize" => {
            orchestrator_observability::incr("ucp_mcp_initialize_total");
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
            orchestrator_observability::incr("ucp_mcp_tools_list_total");
            let tools: Vec<&Value> = TOOLS.iter().map(|tool| &tool.definition).collect();
            rpc_result(id, json!({ "tools": tools }))
        }
        "tools/call" => call_tool(&state, &auth, &params).await.into_rpc(id),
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

/// How a tool call ended, before it is put on the wire.
enum Outcome {
    /// A UCP payload for `structuredContent`: the resource, or a UCP error
    /// response for business outcomes.
    Payload(Value),
    Failure(Failure),
}

impl Outcome {
    fn into_rpc(self, id: Value) -> Response {
        match self {
            Outcome::Payload(payload) => {
                let text = payload.to_string();
                rpc_result(
                    id,
                    json!({
                        "structuredContent": payload,
                        "content": [{ "type": "text", "text": text }],
                    }),
                )
            }
            Outcome::Failure(failure) => failure.into_response(id),
        }
    }
}

/// A failure, classified the way UCP's MCP binding reports it.
enum Failure {
    /// Arguments that do not satisfy the tool's input schema.
    InvalidParams(String),
    /// `meta.ucp-agent.profile` missing or not a URL.
    InvalidProfile(String),
    /// The platform profile could not be negotiated.
    Negotiation(NegotiationError),
    /// A business outcome, reported as a result holding a UCP error response.
    Business {
        code: String,
        content: String,
        severity: &'static str,
    },
    /// A transport-level refusal or fault, reported as a JSON-RPC error with
    /// the matching HTTP status.
    Protocol {
        status: StatusCode,
        rpc_code: i64,
        code: String,
        message: String,
    },
}

impl Failure {
    fn business(code: &str, content: impl Into<String>, severity: &'static str) -> Self {
        Failure::Business {
            code: code.to_string(),
            content: content.into(),
            severity,
        }
    }

    /// Short label for metrics; never caller-controlled text.
    fn kind(&self) -> String {
        match self {
            Failure::InvalidParams(_) => "invalid_params".to_string(),
            Failure::InvalidProfile(_) => "invalid_profile_url".to_string(),
            Failure::Negotiation(error) => error.code().to_string(),
            Failure::Business { code, .. } => code.clone(),
            Failure::Protocol { code, .. } => code.to_ascii_lowercase(),
        }
    }

    fn into_response(self, id: Value) -> Response {
        match self {
            Failure::InvalidParams(message) => {
                rpc_error(StatusCode::OK, id, INVALID_PARAMS, message, None)
            }
            Failure::InvalidProfile(content) => rpc_error(
                StatusCode::BAD_REQUEST,
                id,
                UCP_DISCOVERY_ERROR,
                "UCP discovery failed",
                Some(json!({ "code": "invalid_profile_url", "content": content })),
            ),
            Failure::Negotiation(error) => rpc_error(
                error.status(),
                id,
                UCP_DISCOVERY_ERROR,
                "UCP discovery failed",
                Some(json!({ "code": error.code(), "content": error.content() })),
            ),
            Failure::Business {
                code,
                content,
                severity,
            } => Outcome::Payload(json!({
                "ucp": { "version": UCP_LATEST_VERSION, "status": "error" },
                "messages": [{
                    "type": "error",
                    "code": code,
                    "content": content,
                    "severity": severity,
                }],
            }))
            .into_rpc(id),
            Failure::Protocol {
                status,
                rpc_code,
                code,
                message,
            } => rpc_error(
                status,
                id,
                rpc_code,
                message.clone(),
                Some(json!({ "code": code, "content": message })),
            ),
        }
    }
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        let (status, code, message) = error.parts();
        match status {
            StatusCode::NOT_FOUND => Failure::business("not_found", message, "unrecoverable"),
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                let code = match code.as_str() {
                    "PAYMENT_ERROR" => "payment_failed".to_string(),
                    other => other.to_ascii_lowercase(),
                };
                Failure::business(&code, message, "recoverable")
            }
            StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::CONFLICT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::SERVICE_UNAVAILABLE => Failure::Protocol {
                status,
                rpc_code: UCP_PROTOCOL_ERROR,
                code,
                message,
            },
            _ => Failure::Protocol {
                status,
                rpc_code: INTERNAL_ERROR,
                code,
                message,
            },
        }
    }
}

async fn call_tool(state: &AppState, auth: &AuthContext, params: &Value) -> Outcome {
    let started = Instant::now();
    let name = params["name"].as_str().unwrap_or_default();
    let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) else {
        orchestrator_observability::observe_operation(
            "ucp_mcp_unknown_tool",
            "invalid_params",
            started.elapsed().as_secs_f64(),
        );
        return Outcome::Failure(Failure::InvalidParams(format!("Unknown tool: {name}")));
    };
    let outcome = match run_tool(state, auth, tool, &params["arguments"]).await {
        Ok(payload) => Outcome::Payload(payload),
        Err(failure) => Outcome::Failure(failure),
    };
    let kind = match &outcome {
        Outcome::Payload(_) => "success".to_string(),
        Outcome::Failure(failure) => failure.kind(),
    };
    observe(tool, &kind, started);
    outcome
}

fn observe(tool: &ToolSpec, status: &str, started: Instant) {
    orchestrator_observability::observe_operation(
        &format!("ucp_mcp_{}", tool.name),
        status,
        started.elapsed().as_secs_f64(),
    );
}

async fn run_tool(
    state: &AppState,
    auth: &AuthContext,
    tool: &ToolSpec,
    arguments: &Value,
) -> Result<Value, Failure> {
    if !arguments.is_object() {
        return Err(Failure::InvalidParams(
            "arguments must be an object".to_string(),
        ));
    }
    // `meta["ucp-agent"]` identifies the platform; without it the call is a
    // discovery failure rather than a malformed one.
    let meta = &arguments["meta"];
    check_profile(meta)?;
    let negotiated = match &state.ucp_negotiation {
        Some(negotiator) => {
            let negotiated = negotiator
                .negotiate(
                    "mcp",
                    meta["ucp-agent"]["profile"].as_str(),
                    &state.ucp_business_capabilities(),
                )
                .await
                .map_err(Failure::Negotiation)?;
            match negotiator.admit(negotiated, tool_capability(&tool.name)) {
                Ok(negotiated) => negotiated,
                Err(incompatible) => return Ok(incompatible),
            }
        }
        None => None,
    };
    let mut payload = run_operation(state, auth, tool, arguments, meta).await?;
    if let Some(negotiated) = negotiated {
        negotiated.restrict(&mut payload);
    }
    Ok(payload)
}

async fn run_operation(
    state: &AppState,
    auth: &AuthContext,
    tool: &ToolSpec,
    arguments: &Value,
    meta: &Value,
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
    let idempotency_key = idempotency_key(meta, tool.needs_idempotency_key)?;
    let id = || {
        arguments["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Failure::InvalidParams("id must be a string".to_string()))
    };
    let body = |param: &str| {
        serde_json::from_value::<UcpCartRequestDto>(arguments[param].clone())
            .map_err(|e| Failure::InvalidParams(format!("{param}: {e}")))
    };

    let payload = match tool.name.as_str() {
        "create_checkout" => {
            to_value(run_ucp_create_checkout(state, auth, body("checkout")?).await?)
        }
        "get_checkout" => {
            let id = existing_id(id()?)?;
            to_value(run_ucp_get_checkout(state, auth, &id).await?)
        }
        "update_checkout" => {
            let id = existing_id(id()?)?;
            to_value(run_ucp_update_checkout(state, auth, &id, body("checkout")?).await?)
        }
        "complete_checkout" => {
            let id = existing_id(id()?)?;
            let key = idempotency_key.unwrap_or_default();
            complete_checkout(state, auth, &id, &arguments["checkout"], key).await?
        }
        "cancel_checkout" => {
            let id = existing_id(id()?)?;
            let current = load_ucp_cart(state, auth, &id).await?;
            if current.status == CartStatus::Cancelled {
                to_value(UcpCartResponseDto::from(current).into_checkout(&state.payment_handlers))
            } else {
                to_value(run_ucp_cancel_checkout(state, auth, &id).await?)
            }
        }
        "create_cart" => to_value(run_ucp_create_cart(state, auth, body("cart")?).await?),
        "get_cart" => {
            let id = existing_id(id()?)?;
            to_value(run_ucp_get_cart(state, auth, &id).await?)
        }
        "update_cart" => {
            let id = existing_id(id()?)?;
            to_value(run_ucp_update_cart(state, auth, &id, body("cart")?).await?)
        }
        "cancel_cart" => {
            let id = existing_id(id()?)?;
            let current = load_ucp_cart(state, auth, &id).await?;
            if current.status == CartStatus::Cancelled {
                to_value(UcpCartResponseDto::from(current))
            } else {
                to_value(run_ucp_cancel_cart(state, auth, &id).await?)
            }
        }
        "get_order" => to_value(run_ucp_get_order(state, auth, &id()?).await?),
        "search_catalog" => search_catalog(state, &arguments["catalog"]).await?,
        "lookup_catalog" => lookup_catalog(state, &arguments["catalog"]).await?,
        "get_product" => get_product(state, &arguments["catalog"]).await?,
        other => {
            return Err(Failure::InvalidParams(format!("Unknown tool: {other}")));
        }
    };
    Ok(payload)
}

fn to_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Checkout and cart ids are UUIDs; anything else names nothing that exists.
fn existing_id(id: String) -> Result<String, Failure> {
    if uuid::Uuid::parse_str(&id).is_ok() {
        Ok(id)
    } else {
        Err(Failure::business(
            "not_found",
            format!("no checkout or cart {id}"),
            "unrecoverable",
        ))
    }
}

/// `meta.ucp-agent.profile` must be an absolute http(s) URL. With negotiation
/// enabled (`UCP_PROFILE_NEGOTIATION`), the profile is then fetched and must
/// also be HTTPS.
fn check_profile(meta: &Value) -> Result<(), Failure> {
    let profile = meta["ucp-agent"]["profile"].as_str().ok_or_else(|| {
        Failure::InvalidProfile("meta[\"ucp-agent\"].profile is required".to_string())
    })?;
    match url::Url::parse(profile) {
        Ok(url) if matches!(url.scheme(), "https" | "http") => Ok(()),
        _ => Err(Failure::InvalidProfile(format!(
            "platform profile {profile} is not an http(s) URL"
        ))),
    }
}

/// `meta["idempotency-key"]`, a UUID; required where the binding requires it.
fn idempotency_key(meta: &Value, required: bool) -> Result<Option<String>, Failure> {
    match meta.get("idempotency-key") {
        None if required => Err(Failure::InvalidParams(
            "meta[\"idempotency-key\"] is required".to_string(),
        )),
        None => Ok(None),
        Some(key) => key
            .as_str()
            .filter(|key| uuid::Uuid::parse_str(key).is_ok())
            .map(|key| Some(key.to_string()))
            .ok_or_else(|| {
                Failure::InvalidParams("meta[\"idempotency-key\"] must be a UUID".to_string())
            }),
    }
}

/// UCP Complete Checkout: pay with the checkout's payment instrument and place
/// the order. The idempotency key is the checkout runner's, so a retry replays
/// the first outcome; a key already spent on another checkout is a conflict.
async fn complete_checkout(
    state: &AppState,
    auth: &AuthContext,
    id: &str,
    checkout: &Value,
    idempotency_key: String,
) -> Result<Value, Failure> {
    let mut projection = load_ucp_cart(state, auth, id).await?;
    if projection.status == CartStatus::Draft {
        projection = start_ucp_checkout(state, auth, projection).await?;
    }
    let instrument = &checkout["payment"]["instruments"][0];
    let token = instrument["credential"]["token"].as_str().ok_or_else(|| {
        Failure::business(
            "missing",
            "checkout.payment.instruments[0].credential.token is required",
            "recoverable",
        )
    })?;
    let buyer = &checkout["buyer"];
    let full_name = [buyer["first_name"].as_str(), buyer["last_name"].as_str()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let cart_id = projection.cart_id;
    let request = CheckoutRequest {
        tenant_id: auth.tenant_id.clone(),
        merchant_id: projection.merchant_id.clone(),
        cart_id,
        cart_version: projection.version,
        currency: projection.currency.clone(),
        customer: buyer.is_object().then(|| CustomerHint {
            email: buyer["email"].as_str().map(str::to_string),
            full_name: (!full_name.is_empty()).then_some(full_name),
        }),
        location: None,
        payment_intent: PaymentIntent {
            amount_minor: projection.total_minor,
            token_or_reference: token.to_string(),
            ap2_consent_proof: None,
            payment_handler_id: instrument["handler_id"].as_str().map(str::to_string),
            payment_method_type: None,
            mpp_method: None,
            mpp_intent: None,
        },
        idempotency_key,
    };
    let result = state
        .facade
        .execute_checkout_authorized(auth, request)
        .await
        .map_err(ApiError::from)?;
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
        orchestrator_observability::incr("ucp_mcp_idempotency_conflict_total");
        return Err(Failure::Protocol {
            status: StatusCode::CONFLICT,
            rpc_code: UCP_PROTOCOL_ERROR,
            code: "IDEMPOTENCY_CONFLICT".to_string(),
            message: "Idempotency key reused with different payload".to_string(),
        });
    }
    orchestrator_observability::incr("ucp_checkout_complete_total");
    let mut payload =
        to_value(UcpCartResponseDto::from(projection).into_checkout(&state.payment_handlers));
    match (result.status, order) {
        (TransactionStatus::Completed, Some(order)) => {
            payload["status"] = json!("completed");
            payload["order"] = json!({
                "id": order.order_id,
                "permalink_url": absolute_url(&state.discovery_base_url, &order.permalink_url),
            });
        }
        (status, _) => {
            payload["messages"] = json!([{
                "type": "error",
                "code": "payment_failed",
                "content": format!("checkout ended {status:?}"),
                "severity": "recoverable",
            }]);
        }
    }
    Ok(payload)
}

/// A three-letter ISO 4217 code, upper-cased.
pub(crate) fn iso_currency(code: &str) -> Option<String> {
    let code = code.trim();
    (code.len() == 3 && code.chars().all(|c| c.is_ascii_alphabetic()))
        .then(|| code.to_ascii_uppercase())
}

/// The currency catalog prices are given in: the request's `context.currency`,
/// then the deployment's `UCP_CATALOG_CURRENCY`. The catalog provider returns
/// minor-unit amounts without a currency, and UCP prices need one.
fn catalog_currency(state: &AppState, catalog: &Value) -> Result<String, Failure> {
    if let Some(requested) = catalog["context"]["currency"].as_str() {
        return iso_currency(requested).ok_or_else(|| {
            Failure::business(
                "invalid_currency",
                format!("context.currency {requested:?} is not a three-letter ISO 4217 code"),
                "recoverable",
            )
        });
    }
    state.catalog_currency.clone().ok_or_else(|| {
        Failure::business(
            "currency_required",
            "context.currency is required: send it or configure UCP_CATALOG_CURRENCY",
            "recoverable",
        )
    })
}

/// A catalog item as a UCP product with one variant. `input` is the lookup
/// identifier that resolved to it, for `lookup_catalog`'s correlation.
fn ucp_product(
    item: &provider_contracts::CatalogItem,
    currency: &str,
    input: Option<&str>,
) -> Value {
    let price = json!({ "amount": item.price_minor, "currency": currency });
    let mut variant = json!({
        "id": item.id,
        "title": item.title,
        "description": { "plain": item.title },
        "price": price,
    });
    if let Some(input) = input {
        variant["inputs"] = json!([{ "id": input, "match": "exact" }]);
    }
    json!({
        "id": item.id,
        "title": item.title,
        "description": { "plain": item.title },
        "price_range": { "min": price, "max": price },
        "variants": [variant],
    })
}

fn catalog_envelope(capability: &str) -> Value {
    to_value(UcpEnvelopeDto::for_capabilities(&[capability]))
}

/// UCP `search_catalog`: free-text search through the catalog provider.
/// Filters and pagination are not applied; every match is returned.
async fn search_catalog(state: &AppState, catalog: &Value) -> Result<Value, Failure> {
    let currency = catalog_currency(state, catalog)?;
    let items = state
        .facade
        .search_catalog_items(catalog["query"].as_str())
        .await
        .map_err(ApiError::from)?;
    orchestrator_observability::incr("ucp_catalog_search_total");
    Ok(json!({
        "ucp": catalog_envelope("dev.ucp.shopping.catalog.search"),
        "products": items.iter().map(|item| ucp_product(item, &currency, None)).collect::<Vec<_>>(),
    }))
}

/// UCP `lookup_catalog`: batch lookup by item id; identifiers that resolve to
/// nothing are reported as `not_found` warnings beside the products found.
async fn lookup_catalog(state: &AppState, catalog: &Value) -> Result<Value, Failure> {
    let ids: Vec<String> = catalog["ids"]
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str().map(str::to_string))
                .collect()
        })
        .ok_or_else(|| {
            Failure::InvalidParams("catalog.ids must be an array of strings".to_string())
        })?;
    let currency = catalog_currency(state, catalog)?;
    let items = state
        .facade
        .lookup_catalog_items(&ids)
        .await
        .map_err(ApiError::from)?;
    let products: Vec<Value> = items
        .iter()
        .map(|item| ucp_product(item, &currency, Some(&item.id)))
        .collect();
    let messages: Vec<Value> = ids
        .iter()
        .filter(|id| !items.iter().any(|item| &item.id == *id))
        .map(|id| {
            json!({
                "type": "warning",
                "code": "not_found",
                "content": format!("no product or variant {id}"),
            })
        })
        .collect();
    orchestrator_observability::incr("ucp_catalog_lookup_total");
    let mut payload = json!({
        "ucp": catalog_envelope("dev.ucp.shopping.catalog.lookup"),
        "products": products,
    });
    if !messages.is_empty() {
        payload["messages"] = Value::Array(messages);
    }
    Ok(payload)
}

/// UCP `get_product`: one product by id, or a `not_found` error response.
async fn get_product(state: &AppState, catalog: &Value) -> Result<Value, Failure> {
    let id = catalog["id"]
        .as_str()
        .ok_or_else(|| Failure::InvalidParams("catalog.id must be a string".to_string()))?;
    let currency = catalog_currency(state, catalog)?;
    let items = state
        .facade
        .lookup_catalog_items(&[id.to_string()])
        .await
        .map_err(ApiError::from)?;
    let item = items.first().ok_or_else(|| {
        Failure::business("not_found", format!("no product {id}"), "unrecoverable")
    })?;
    orchestrator_observability::incr("ucp_catalog_product_total");
    Ok(json!({
        "ucp": catalog_envelope("dev.ucp.shopping.catalog.lookup"),
        "product": ucp_product(item, &currency, None),
    }))
}

fn absolute_url(base: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else {
        format!("{}{}", base.trim_end_matches('/'), path)
    }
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
    let mut error = json!({ "code": code, "message": message.into() });
    if let Some(data) = data {
        error["data"] = data;
    }
    (
        status,
        Json(json!({ "jsonrpc": "2.0", "id": id, "error": error })),
    )
        .into_response()
}
