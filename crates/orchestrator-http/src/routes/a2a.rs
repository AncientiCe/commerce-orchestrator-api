//! A2A 1.0: the Agent Card and the HTTP+JSON and JSON-RPC protocol bindings.
//!
//! The orchestrator's skills are synchronous commerce operations, so
//! `SendMessage` answers with an agent `Message` rather than a `Task`: the
//! request's DataPart carries a capability envelope (the same shape the
//! `/a2a/{cart,checkout,orders,identity/link}` routes accept), and the reply's
//! DataPart carries the result. No task is ever created, which is why the task
//! operations answer `TASK_NOT_FOUND`.
//!
//! Streaming needs no tasks either: A2A 1.0 §3.1.2 says that when the agent
//! returns a Message, "the stream MUST contain exactly one Message object and
//! then close immediately". `SendStreamingMessage` therefore runs the same
//! operation as `SendMessage` and sends its reply as one SSE event. Failures
//! are found before the stream opens and answered as ordinary error responses,
//! because A2A 1.0 defines no in-stream error event for HTTP+JSON.
//!
//! The JSON-RPC endpoint serves A2A 1.0 method names (`SendMessage`, ...) to
//! clients sending `A2A-Version: 1.0`, and the A2A 0.3 methods (`message/send`,
//! ...) with 0.3 message shapes (`kind`, `role: user|agent`) to clients sending
//! no version, which is what UCP's A2A checkout binding is written against.

use std::convert::Infallible;
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{stream, StreamExt};
use orchestrator_api::AuthContext;
use orchestrator_core::UCP_LATEST_VERSION;
use orchestrator_observability::OpenStream;
use serde_json::{json, Value};

use super::discovery::DISCOVERY_CACHE_CONTROL;
use super::v1::{run_a2a_cart, run_a2a_checkout, run_a2a_identity_link, run_a2a_order_query};
use crate::auth::AuthContextExtractor;
use crate::error::ApiError;
use crate::state::AppState;

/// The only A2A version this binding speaks (`Major.Minor`, per A2A 1.0).
const A2A_BINDING_VERSION: &str = "1.0";
/// The A2A version a request without `A2A-Version` speaks.
const A2A_LEGACY_VERSION: &str = "0.3";
const A2A_MEDIA_TYPE: &str = "application/a2a+json";
const A2A_ERROR_DOMAIN: &str = "a2a-protocol.org";
/// Label of the `orchestrator_open_streams` gauge for A2A message streams.
const MESSAGE_STREAM: &str = "a2a_message_stream";
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
/// Implementation-defined JSON-RPC server error, for orchestrator refusals.
const SERVER_ERROR: i64 = -32000;
const IDENTITY_CAPABILITIES: &[&str] = &[
    "dev.ucp.identity.linking",
    "dev.ucp.common.identity_linking",
];

/// GET /.well-known/agent-card.json — A2A 1.0 Agent Card. Public, like UCP discovery.
pub async fn agent_card(State(state): State<AppState>) -> impl IntoResponse {
    orchestrator_observability::incr("a2a_agent_card_total");
    let base = state.discovery_base_url.trim_end_matches('/');
    let mut skills = vec![
        skill(
            "cart",
            "Cart",
            "Create and change a cart. DataPart: {\"capability\": \"dev.ucp.shopping.checkout\", \
             \"payload\": {\"command\": {\"kind\": \"create_cart\" | \"add_item\" | ...}, \"cart_id\"?}}.",
            &["commerce", "cart", "ucp"],
        ),
        skill(
            "checkout",
            "Checkout",
            "Execute checkout for a cart with a payment intent. DataPart: {\"capability\": \
             \"dev.ucp.shopping.checkout\", \"payload\": <checkout request>}.",
            &["commerce", "checkout", "payments", "ap2", "mpp"],
        ),
        skill(
            "order-lookup",
            "Order lookup",
            "Read an order. DataPart: {\"capability\": \"dev.ucp.order.query\", \"payload\": \
             {\"order_id\": \"...\"}}.",
            &["commerce", "orders"],
        ),
    ];
    skills.push(skill(
        "ucp-checkout",
        "UCP checkout",
        "UCP's A2A checkout binding (extension https://ucp.dev/2026-08-25/specification/reference).          Send the UCP-Agent header and a DataPart {\"action\": \"add_to_checkout\" |          \"create_checkout\" | \"get_checkout\" | \"update_checkout\" | \"cancel_checkout\" |          \"complete_checkout\", ...}; the checkout comes back under a2a.ucp.checkout and the          contextId is the checkout id.",
        &["commerce", "checkout", "ucp"],
    ));
    if state.facade.supports_identity_linking() {
        skills.push(skill(
            "identity-linking",
            "Identity linking",
            "Link an agent identity to a shopper account. DataPart: {\"capability\": \
             \"dev.ucp.common.identity_linking\", \"payload\": <identity link request>}.",
            &["identity", "account-linking"],
        ));
    }
    let mut card = json!({
        "name": "Commerce Orchestrator",
        "description": "Cart, checkout, order and identity operations over a merchant's \
                        commerce providers, with UCP, ACP, AP2 and MPP support.",
        "supportedInterfaces": [
            {
                "url": format!("{base}/api/v1/a2a"),
                "protocolBinding": "HTTP+JSON",
                "protocolVersion": A2A_BINDING_VERSION,
            },
            {
                "url": format!("{base}/api/v1/a2a/jsonrpc"),
                "protocolBinding": "JSONRPC",
                "protocolVersion": A2A_BINDING_VERSION,
            },
            {
                "url": format!("{base}/api/v1/a2a/jsonrpc"),
                "protocolBinding": "JSONRPC",
                "protocolVersion": A2A_LEGACY_VERSION,
            },
        ],
        "version": env!("CARGO_PKG_VERSION"),
        "documentationUrl":
            "https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/consumption-guide.md",
        "capabilities": {
            "streaming": true,
            "pushNotifications": false,
            "extendedAgentCard": false,
            "extensions": [{
                "uri": super::ucp_a2a::ucp_extension_uri(),
                "description": "Business agent supporting UCP checkout",
                "params": {
                    "capabilities": {
                        "dev.ucp.shopping.checkout": [{ "version": UCP_LATEST_VERSION }],
                    }
                },
            }],
        },
        "defaultInputModes": ["application/json"],
        "defaultOutputModes": ["application/json"],
        "skills": skills,
    });
    if state.authn.is_some() {
        card["securitySchemes"] = json!({
            "bearer": { "httpAuthSecurityScheme": { "scheme": "Bearer" } }
        });
        card["securityRequirements"] = json!([{ "schemes": { "bearer": { "list": [] } } }]);
    }
    (DISCOVERY_CACHE_CONTROL, axum::Json(card))
}

fn skill(id: &str, name: &str, description: &str, tags: &[&str]) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": description,
        "tags": tags,
        "inputModes": ["application/json"],
        "outputModes": ["application/json"],
    })
}

/// An A2A error: its HTTP status, `ErrorInfo` reason and domain, and message.
pub(crate) struct A2aError {
    status: StatusCode,
    reason: String,
    domain: &'static str,
    message: String,
    /// The JSON-RPC error code (A2A 1.0 §5.4).
    rpc_code: i64,
    /// UCP error code (`invalid_profile_url`, ...) for UCP binding failures,
    /// put in JSON-RPC `error.data.code` as UCP's JSON-RPC bindings do.
    ucp_code: Option<&'static str>,
}

impl A2aError {
    fn protocol(
        status: StatusCode,
        reason: &str,
        rpc_code: i64,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            reason: reason.to_string(),
            domain: A2A_ERROR_DOMAIN,
            message: message.into(),
            rpc_code,
            ucp_code: None,
        }
    }

    /// A UCP discovery failure (`-32001`), such as a missing platform profile.
    pub(crate) fn ucp_discovery(code: &'static str, content: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            reason: code.to_ascii_uppercase(),
            domain: "ucp.dev",
            message: content,
            rpc_code: -32001,
            ucp_code: Some(code),
        }
    }

    pub(crate) fn invalid_params(message: impl Into<String>) -> Self {
        Self::protocol(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMS",
            INVALID_PARAMS,
            message,
        )
    }

    fn unsupported_operation(message: impl Into<String>) -> Self {
        Self::protocol(
            StatusCode::BAD_REQUEST,
            "UNSUPPORTED_OPERATION",
            -32004,
            message,
        )
    }

    fn method_not_found(method: &str) -> Self {
        Self::protocol(
            StatusCode::BAD_REQUEST,
            "METHOD_NOT_FOUND",
            METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        )
    }

    fn task_not_found(task_id: &str) -> Self {
        orchestrator_observability::incr("a2a_task_not_found_total");
        Self::protocol(
            StatusCode::NOT_FOUND,
            "TASK_NOT_FOUND",
            -32001,
            format!("task '{task_id}' not found; this agent replies with messages, not tasks"),
        )
    }

    fn push_notifications_not_supported() -> Self {
        orchestrator_observability::incr("a2a_push_notification_unsupported_total");
        Self::protocol(
            StatusCode::BAD_REQUEST,
            "PUSH_NOTIFICATION_NOT_SUPPORTED",
            -32003,
            "this agent creates no tasks, so it sends no push notifications",
        )
    }

    fn version_not_supported(version: &str, served: &str) -> Self {
        orchestrator_observability::incr("a2a_version_unsupported_total");
        Self::protocol(
            StatusCode::BAD_REQUEST,
            "VERSION_NOT_SUPPORTED",
            -32009,
            format!(
                "A2A-Version '{version}' is not supported here; this interface speaks {served}"
            ),
        )
    }

    /// A JSON-RPC error response. Transport refusals (401, 403, 409, 429, 503)
    /// keep their HTTP status, as UCP's JSON-RPC bindings do; every other error
    /// travels in a `200`.
    fn into_rpc(self, id: Value) -> Response {
        let status = match self.status.as_u16() {
            401 | 403 | 409 | 429 | 503 => self.status,
            _ => StatusCode::OK,
        };
        let mut data = json!({ "reason": self.reason, "domain": self.domain });
        if let Some(code) = self.ucp_code {
            data["code"] = json!(code);
            data["content"] = json!(self.message);
        }
        a2a_json(
            status,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": self.rpc_code,
                    "message": self.message,
                    "data": data,
                }
            }),
        )
    }

    /// Short label for metrics; never caller-controlled text.
    pub(crate) fn kind(&self) -> String {
        self.reason.to_ascii_lowercase()
    }

    /// A2A HTTP+JSON errors are `google.rpc.Status` with a `google.rpc.ErrorInfo` detail.
    fn into_http(self) -> Response {
        a2a_json(
            self.status,
            json!({
                "error": {
                    "code": self.status.as_u16(),
                    "status": grpc_status(&self.reason, self.status),
                    "message": self.message,
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": self.reason,
                        "domain": self.domain,
                    }],
                }
            }),
        )
    }
}

impl From<ApiError> for A2aError {
    fn from(error: ApiError) -> Self {
        let (status, code, message) = error.parts();
        Self {
            // A dependency that is down (503) is an outage the caller can
            // retry, not a fault in this agent.
            rpc_code: if status.is_server_error() && status != StatusCode::SERVICE_UNAVAILABLE {
                INTERNAL_ERROR
            } else {
                SERVER_ERROR
            },
            status,
            reason: code,
            domain: "commerce-orchestrator",
            message,
            ucp_code: None,
        }
    }
}

/// POST /api/v1/a2a/{operation} — `message:send` and `message:stream`.
pub async fn post_operation(
    AuthContextExtractor(auth): AuthContextExtractor,
    State(state): State<AppState>,
    Path(operation): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (metric, streaming) = match operation.as_str() {
        "message:send" => ("a2a_send_message", false),
        "message:stream" => ("a2a_send_streaming_message", true),
        _ => {
            return A2aError::unsupported_operation(format!(
                "'{operation}' is not supported by this agent"
            ))
            .into_http()
        }
    };
    let started = Instant::now();
    let outcome = match version_error(&headers) {
        Some(error) => Err(error),
        None => match serde_json::from_slice::<Value>(&body) {
            Ok(request) => send_message(&auth, &state, &headers, &request, Dialect::V1).await,
            Err(error) => Err(A2aError::invalid_params(format!(
                "body is not JSON: {error}"
            ))),
        },
    };
    let status = match &outcome {
        Ok(_) => "success".to_string(),
        Err(error) => error.kind(),
    };
    orchestrator_observability::observe_operation(metric, &status, started.elapsed().as_secs_f64());
    let response = match outcome {
        Ok(reply) if streaming => sse(vec![json!({ "message": reply })]),
        Ok(reply) => a2a_json(StatusCode::OK, json!({ "message": reply })),
        Err(error) => error.into_http(),
    };
    echo_extensions(&headers, response)
}

/// A2A extensions a request may activate (`A2A-Extensions`, or the
/// `X-A2A-Extensions` name UCP's binding uses), echoed back on the response
/// when this agent supports them.
fn echo_extensions(headers: &HeaderMap, mut response: Response) -> Response {
    let supported = super::ucp_a2a::ucp_extension_uri();
    for name in ["a2a-extensions", "x-a2a-extensions"] {
        let requested = headers
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|uri| uri.trim() == supported);
        if requested {
            orchestrator_observability::incr("a2a_ucp_extension_activated_total");
            if let Ok(value) = header::HeaderValue::from_str(&supported) {
                response
                    .headers_mut()
                    .insert(header::HeaderName::from_static(name), value);
            }
        }
    }
    response
}

/// The message shapes of an A2A version.
#[derive(Clone, Copy)]
enum Dialect {
    /// A2A 1.0: `ROLE_USER`/`ROLE_AGENT`, parts named by their content member.
    V1,
    /// A2A 0.3: `kind: "message"`, `role: user|agent`, parts with `kind`.
    V03,
}

impl Dialect {
    fn user_role(self) -> &'static str {
        match self {
            Dialect::V1 => "ROLE_USER",
            Dialect::V03 => "user",
        }
    }

    /// An agent message carrying `data` in one DataPart.
    fn agent_message(self, context_id: String, data: Value) -> Value {
        let message_id = uuid::Uuid::new_v4().to_string();
        match self {
            Dialect::V1 => json!({
                "messageId": message_id,
                "contextId": context_id,
                "role": "ROLE_AGENT",
                "parts": [{ "data": data, "mediaType": "application/json" }],
            }),
            Dialect::V03 => json!({
                "kind": "message",
                "messageId": message_id,
                "contextId": context_id,
                "role": "agent",
                "parts": [{ "kind": "data", "data": data }],
            }),
        }
    }
}

/// Run a `SendMessageRequest` and return the agent's reply `Message`.
async fn send_message(
    auth: &AuthContext,
    state: &AppState,
    headers: &HeaderMap,
    request: &Value,
    dialect: Dialect,
) -> Result<Value, A2aError> {
    let message = &request["message"];
    if message["messageId"].as_str().is_none_or(str::is_empty) {
        return Err(A2aError::invalid_params("message.messageId is required"));
    }
    if message["role"] != dialect.user_role() {
        return Err(A2aError::invalid_params(format!(
            "message.role must be {}",
            dialect.user_role()
        )));
    }
    if let Some(task_id) = message["taskId"].as_str() {
        return Err(A2aError::task_not_found(task_id));
    }
    let datas: Vec<&serde_json::Map<String, Value>> = message["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("data").and_then(Value::as_object))
        .collect();
    if super::ucp_a2a::is_ucp(&datas) {
        orchestrator_observability::incr("a2a_message_send_ucp_checkout_total");
        let reply = super::ucp_a2a::handle(auth, state, headers, message, &datas).await?;
        return Ok(dialect.agent_message(reply.context_id, reply.data));
    }
    let envelope = message["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|part| part.get("data").filter(|data| data.is_object()))
        .ok_or_else(|| {
            A2aError::invalid_params(
                "message.parts must include a DataPart carrying {capability, payload}",
            )
        })?;

    let skill = skill_for(envelope);
    orchestrator_observability::incr(&format!(
        "a2a_message_send_{}_total",
        skill.replace('-', "_")
    ));
    let result = match skill {
        "identity-linking" => run_a2a_identity_link(auth, state, envelope)
            .await
            .and_then(to_value),
        "order-lookup" => run_a2a_order_query(auth, state, envelope).await,
        "cart" => run_a2a_cart(auth, state, envelope).await.and_then(to_value),
        _ => run_a2a_checkout(auth, state, envelope)
            .await
            .and_then(to_value),
    };
    let data = result.map_err(|error| {
        orchestrator_observability::incr("a2a_message_send_error_total");
        A2aError::from(error)
    })?;
    let context_id = message["contextId"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    Ok(dialect.agent_message(context_id, data))
}

/// A2A 1.0 JSON-RPC methods, answered when the client sends `A2A-Version: 1.0`.
const V1_METHODS: &[&str] = &[
    "SendMessage",
    "SendStreamingMessage",
    "GetTask",
    "ListTasks",
    "CancelTask",
    "SubscribeToTask",
    "CreateTaskPushNotificationConfig",
    "GetTaskPushNotificationConfig",
    "ListTaskPushNotificationConfigs",
    "DeleteTaskPushNotificationConfig",
    "GetExtendedAgentCard",
];

/// A2A 0.3 JSON-RPC methods, answered when the client sends no `A2A-Version`
/// (or `0.3`).
const V03_METHODS: &[&str] = &[
    "message/send",
    "message/stream",
    "tasks/get",
    "tasks/cancel",
    "tasks/resubscribe",
    "tasks/pushNotificationConfig/set",
    "tasks/pushNotificationConfig/get",
    "tasks/pushNotificationConfig/list",
    "tasks/pushNotificationConfig/delete",
    "agent/getAuthenticatedExtendedCard",
];

/// POST /api/v1/a2a/jsonrpc — the A2A JSON-RPC binding, one request per POST.
pub async fn post_jsonrpc(
    State(state): State<AppState>,
    auth: Result<AuthContextExtractor, ApiError>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        orchestrator_observability::incr("a2a_jsonrpc_parse_error_total");
        return A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "PARSE_ERROR",
            PARSE_ERROR,
            "Parse error",
        )
        .into_rpc(Value::Null);
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request["method"]
        .as_str()
        .filter(|_| request["jsonrpc"] == "2.0" && request.get("id").is_some());
    let Some(method) = method else {
        return A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            INVALID_REQUEST,
            "Invalid Request",
        )
        .into_rpc(id);
    };
    let metric = if V1_METHODS.contains(&method) || V03_METHODS.contains(&method) {
        format!(
            "a2a_jsonrpc_{}",
            method.replace('/', "_").to_ascii_lowercase()
        )
    } else {
        "a2a_jsonrpc_unknown_method".to_string()
    };
    let started = Instant::now();
    let auth = auth.map(|AuthContextExtractor(auth)| auth);
    let outcome = dispatch_rpc(&state, auth, &headers, method, &request["params"]).await;
    let status = match &outcome {
        Ok(_) => "success".to_string(),
        Err(error) => error.kind(),
    };
    orchestrator_observability::observe_operation(
        &metric,
        &status,
        started.elapsed().as_secs_f64(),
    );
    let response = match outcome {
        Ok(Reply::Result(result)) => a2a_json(
            StatusCode::OK,
            json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        ),
        Ok(Reply::Stream(result)) => sse(vec![
            json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        ]),
        Err(error) => error.into_rpc(id),
    };
    echo_extensions(&headers, response)
}

/// A JSON-RPC result, sent as one response or as a one-event stream.
enum Reply {
    Result(Value),
    Stream(Value),
}

async fn dispatch_rpc(
    state: &AppState,
    auth: Result<AuthContext, ApiError>,
    headers: &HeaderMap,
    method: &str,
    params: &Value,
) -> Result<Reply, A2aError> {
    let version = requested_version(headers);
    let dialect = if V1_METHODS.contains(&method) {
        if version != A2A_BINDING_VERSION {
            return Err(A2aError::version_not_supported(
                version,
                A2A_BINDING_VERSION,
            ));
        }
        Dialect::V1
    } else if V03_METHODS.contains(&method) && version == A2A_LEGACY_VERSION {
        Dialect::V03
    } else {
        return Err(A2aError::method_not_found(method));
    };
    let auth = auth.map_err(A2aError::from)?;
    let task_id = || {
        params["id"]
            .as_str()
            .or_else(|| params["taskId"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    match method {
        "SendMessage" => {
            let reply = send_message(&auth, state, headers, params, dialect).await?;
            Ok(Reply::Result(json!({ "message": reply })))
        }
        "SendStreamingMessage" => {
            let reply = send_message(&auth, state, headers, params, dialect).await?;
            Ok(Reply::Stream(json!({ "message": reply })))
        }
        "message/send" => Ok(Reply::Result(
            send_message(&auth, state, headers, params, dialect).await?,
        )),
        "message/stream" => Ok(Reply::Stream(
            send_message(&auth, state, headers, params, dialect).await?,
        )),
        "GetTask" | "CancelTask" | "SubscribeToTask" | "tasks/get" | "tasks/cancel"
        | "tasks/resubscribe" => Err(A2aError::task_not_found(&task_id())),
        "ListTasks" => Ok(Reply::Result(empty_task_list())),
        "GetExtendedAgentCard" | "agent/getAuthenticatedExtendedCard" => {
            orchestrator_observability::incr("a2a_extended_agent_card_unsupported_total");
            Err(A2aError::unsupported_operation(
                "this agent has no extended agent card",
            ))
        }
        _ => Err(A2aError::push_notifications_not_supported()),
    }
}

/// Which skill an envelope asks for, read from its capability and payload.
fn skill_for(envelope: &Value) -> &'static str {
    let capability = envelope["capability"].as_str().unwrap_or_default();
    let payload = &envelope["payload"];
    if IDENTITY_CAPABILITIES.contains(&capability) {
        "identity-linking"
    } else if payload.get("order_id").is_some() {
        "order-lookup"
    } else if payload.get("command").is_some() {
        "cart"
    } else {
        "checkout"
    }
}

fn to_value<T: serde::Serialize>(dto: T) -> Result<Value, ApiError> {
    serde_json::to_value(dto).map_err(|_| ApiError::Internal)
}

/// GET /api/v1/a2a/tasks/{id} (and GET `{id}:subscribe`, the method `a2a.proto`
/// gives SubscribeToTask) — this agent never creates tasks.
pub async fn get_task(
    AuthContextExtractor(_auth): AuthContextExtractor,
    Path(task): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(error) = version_error(&headers) {
        return error.into_http();
    }
    let id = task.strip_suffix(":subscribe").unwrap_or(&task);
    A2aError::task_not_found(id).into_http()
}

/// POST /api/v1/a2a/tasks/{id}:cancel (and `:subscribe`) — no task exists to act on.
pub async fn post_task(
    AuthContextExtractor(_auth): AuthContextExtractor,
    Path(task): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(error) = version_error(&headers) {
        return error.into_http();
    }
    match task.rsplit_once(':') {
        Some((id, "cancel" | "subscribe")) => A2aError::task_not_found(id).into_http(),
        _ => A2aError::unsupported_operation("unknown task operation").into_http(),
    }
}

/// GET /api/v1/a2a/tasks — ListTasks: there are never any.
pub async fn list_tasks(
    AuthContextExtractor(_auth): AuthContextExtractor,
    headers: HeaderMap,
) -> Response {
    if let Some(error) = version_error(&headers) {
        return error.into_http();
    }
    orchestrator_observability::incr("a2a_list_tasks_total");
    a2a_json(StatusCode::OK, empty_task_list())
}

fn empty_task_list() -> Value {
    json!({ "tasks": [], "nextPageToken": "", "pageSize": 0, "totalSize": 0 })
}

/// `/api/v1/a2a/tasks/{id}/pushNotificationConfigs[/{configId}]` — the Agent
/// Card declares `pushNotifications: false`, so every config operation answers
/// `PUSH_NOTIFICATION_NOT_SUPPORTED` (A2A 1.0 §3.3.4).
pub async fn push_notification_configs(
    AuthContextExtractor(_auth): AuthContextExtractor,
    headers: HeaderMap,
) -> Response {
    if let Some(error) = version_error(&headers) {
        return error.into_http();
    }
    A2aError::push_notifications_not_supported().into_http()
}

/// GET /api/v1/a2a/extendedAgentCard — the Agent Card declares
/// `extendedAgentCard: false`: everything this agent offers is on the public card.
pub async fn extended_agent_card(
    AuthContextExtractor(_auth): AuthContextExtractor,
    headers: HeaderMap,
) -> Response {
    if let Some(error) = version_error(&headers) {
        return error.into_http();
    }
    orchestrator_observability::incr("a2a_extended_agent_card_unsupported_total");
    A2aError::unsupported_operation("this agent has no extended agent card").into_http()
}

/// The `A2A-Version` service parameter. An absent value means `0.3`, which this
/// `1.0` interface does not serve.
fn version_error(headers: &HeaderMap) -> Option<A2aError> {
    let version = requested_version(headers);
    (version != A2A_BINDING_VERSION)
        .then(|| A2aError::version_not_supported(version, A2A_BINDING_VERSION))
}

fn requested_version(headers: &HeaderMap) -> &str {
    headers
        .get("a2a-version")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(A2A_LEGACY_VERSION)
}

/// The gRPC status name A2A pairs with an error (A2A 1.0 §5.4).
fn grpc_status(reason: &str, status: StatusCode) -> &'static str {
    match reason {
        "UNSUPPORTED_OPERATION"
        | "PUSH_NOTIFICATION_NOT_SUPPORTED"
        | "VERSION_NOT_SUPPORTED"
        | "TASK_NOT_CANCELABLE"
        | "EXTENDED_AGENT_CARD_NOT_CONFIGURED"
        | "EXTENSION_SUPPORT_REQUIRED" => "FAILED_PRECONDITION",
        _ => match status.as_u16() {
            400 => "INVALID_ARGUMENT",
            401 => "UNAUTHENTICATED",
            403 => "PERMISSION_DENIED",
            404 => "NOT_FOUND",
            409 => "ABORTED",
            422 => "FAILED_PRECONDITION",
            501 => "UNIMPLEMENTED",
            502..=504 => "UNAVAILABLE",
            _ => "INTERNAL",
        },
    }
}

fn a2a_json(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, A2A_MEDIA_TYPE)],
        body.to_string(),
    )
        .into_response()
}

/// An SSE response carrying `events` as `data:` lines, then closing. The
/// stream counts in `orchestrator_open_streams` until its body is dropped.
fn sse(events: Vec<Value>) -> Response {
    let open = OpenStream::open(MESSAGE_STREAM);
    orchestrator_observability::incr("a2a_streams_opened_total");
    let frames = events
        .into_iter()
        .map(|event| Ok::<_, Infallible>(Bytes::from(format!("data: {event}\n\n"))));
    let body = stream::iter(frames).map(move |frame| {
        let _open = &open;
        frame
    });
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from_stream(body),
    )
        .into_response()
}
