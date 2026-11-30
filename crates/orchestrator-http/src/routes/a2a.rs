//! A2A 1.0: the Agent Card and the HTTP+JSON protocol binding.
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

use std::convert::Infallible;
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{stream, StreamExt};
use orchestrator_api::AuthContext;
use orchestrator_observability::OpenStream;
use serde_json::{json, Value};

use super::discovery::DISCOVERY_CACHE_CONTROL;
use super::v1::{run_a2a_cart, run_a2a_checkout, run_a2a_identity_link, run_a2a_order_query};
use crate::auth::AuthContextExtractor;
use crate::error::ApiError;
use crate::state::AppState;

/// The only A2A version this binding speaks (`Major.Minor`, per A2A 1.0).
const A2A_BINDING_VERSION: &str = "1.0";
const A2A_MEDIA_TYPE: &str = "application/a2a+json";
const A2A_ERROR_DOMAIN: &str = "a2a-protocol.org";
/// Label of the `orchestrator_open_streams` gauge for A2A message streams.
const MESSAGE_STREAM: &str = "a2a_message_stream";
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
        "supportedInterfaces": [{
            "url": format!("{base}/api/v1/a2a"),
            "protocolBinding": "HTTP+JSON",
            "protocolVersion": A2A_BINDING_VERSION,
        }],
        "version": env!("CARGO_PKG_VERSION"),
        "documentationUrl":
            "https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/consumption-guide.md",
        "capabilities": {
            "streaming": true,
            "pushNotifications": false,
            "extendedAgentCard": false,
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
}

impl A2aError {
    fn protocol(status: StatusCode, reason: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.to_string(),
            domain: A2A_ERROR_DOMAIN,
            message: message.into(),
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::protocol(StatusCode::BAD_REQUEST, "INVALID_PARAMS", message)
    }

    fn unsupported_operation(message: impl Into<String>) -> Self {
        Self::protocol(StatusCode::BAD_REQUEST, "UNSUPPORTED_OPERATION", message)
    }

    fn task_not_found(task_id: &str) -> Self {
        orchestrator_observability::incr("a2a_task_not_found_total");
        Self::protocol(
            StatusCode::NOT_FOUND,
            "TASK_NOT_FOUND",
            format!("task '{task_id}' not found; this agent replies with messages, not tasks"),
        )
    }

    fn push_notifications_not_supported() -> Self {
        orchestrator_observability::incr("a2a_push_notification_unsupported_total");
        Self::protocol(
            StatusCode::BAD_REQUEST,
            "PUSH_NOTIFICATION_NOT_SUPPORTED",
            "this agent creates no tasks, so it sends no push notifications",
        )
    }

    /// Short label for metrics; never caller-controlled text.
    fn kind(&self) -> String {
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
            status,
            reason: code,
            domain: "commerce-orchestrator",
            message,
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
        None => send_message(&auth, &state, &body).await,
    };
    let status = match &outcome {
        Ok(_) => "success".to_string(),
        Err(error) => error.kind(),
    };
    orchestrator_observability::observe_operation(metric, &status, started.elapsed().as_secs_f64());
    match outcome {
        Ok(reply) if streaming => sse(vec![json!({ "message": reply })]),
        Ok(reply) => a2a_json(StatusCode::OK, json!({ "message": reply })),
        Err(error) => error.into_http(),
    }
}

/// Run a `SendMessageRequest` and return the agent's reply `Message`.
async fn send_message(
    auth: &AuthContext,
    state: &AppState,
    body: &[u8],
) -> Result<Value, A2aError> {
    let request: Value = serde_json::from_slice(body)
        .map_err(|error| A2aError::invalid_params(format!("body is not JSON: {error}")))?;
    let message = &request["message"];
    if message["messageId"].as_str().is_none_or(str::is_empty) {
        return Err(A2aError::invalid_params("message.messageId is required"));
    }
    if message["role"] != "ROLE_USER" {
        return Err(A2aError::invalid_params("message.role must be ROLE_USER"));
    }
    if let Some(task_id) = message["taskId"].as_str() {
        return Err(A2aError::task_not_found(task_id));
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
    Ok(json!({
        "messageId": uuid::Uuid::new_v4().to_string(),
        "contextId": context_id,
        "role": "ROLE_AGENT",
        "parts": [{ "data": data, "mediaType": "application/json" }],
    }))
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
    if version == A2A_BINDING_VERSION {
        None
    } else {
        orchestrator_observability::incr("a2a_version_unsupported_total");
        Some(A2aError::protocol(
            StatusCode::BAD_REQUEST,
            "VERSION_NOT_SUPPORTED",
            format!(
                "A2A-Version '{version}' is not supported; this interface speaks {A2A_BINDING_VERSION}"
            ),
        ))
    }
}

fn requested_version(headers: &HeaderMap) -> &str {
    headers
        .get("a2a-version")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("0.3")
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
