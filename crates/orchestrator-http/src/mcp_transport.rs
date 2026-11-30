//! MCP Streamable HTTP transport rules shared by every MCP endpoint the
//! orchestrator serves (`/api/v1/mcp/message`, `/api/v1/ucp/mcp`,
//! `/api/v1/acp/mcp`).
//!
//! MCP `2026-07-28` (basic/transports/streamable-http):
//! - `Origin`, when present, must be one this deployment allows, or the
//!   request is refused with 403 (DNS-rebinding protection). Requests without
//!   `Origin` come from non-browser agents and are not affected.
//! - `MCP-Protocol-Version` names a supported version (else 400, `-32022`)
//!   and agrees with `params._meta["io.modelcontextprotocol/protocolVersion"]`.
//! - `Mcp-Method` repeats the body's `method` on every request, and `Mcp-Name`
//!   repeats `params.name` (`tools/call`, `prompts/get`) or `params.uri`
//!   (`resources/read`); missing or different values are 400, `-32020`.
//! - An unknown method is 404 with `-32601`; a notification is 202 with no
//!   body; every result carries `resultType`, and list/discovery results carry
//!   `ttlMs` and `cacheScope`.
//!
//! Back-compat: a request whose `MCP-Protocol-Version` is `2025-11-25` or
//! `2024-11-05`, or that has no header at all (a pre-`2025-06-18` client, which
//! the spec lets a server treat as legacy), is served exactly as before:
//! no `Mcp-Method`/`Mcp-Name` requirement, unknown methods stay HTTP 200 and
//! results are not decorated. Only the Origin check applies to every era.

use axum::body::Body;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use orchestrator_mcp::{MCP_MODERN_VERSION, MCP_SUPPORTED_VERSIONS};
use serde_json::{json, Value};

use crate::state::AppState;

/// MCP `2026-07-28`: a request header is missing or disagrees with the body.
pub const HEADER_MISMATCH: i64 = -32020;
/// MCP `2026-07-28`: the requested protocol version is not supported.
pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
const METHOD_NOT_FOUND: i64 = -32601;
const PROTOCOL_VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
/// How long clients may cache list and discovery results.
const LIST_TTL_MS: u64 = 300_000;
/// Upper bound on a JSON-RPC response this module re-reads to decorate.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Browser origins allowed to call the MCP endpoints (`MCP_ALLOWED_ORIGINS`).
///
/// The default allows none: server-to-server agents send no `Origin` header
/// and are unaffected, while a browser page (the DNS-rebinding vector) can
/// only reach the endpoints from an origin the operator lists. `*` turns the
/// check off for deployments that front the endpoints with their own CORS and
/// origin policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowedOrigins {
    Any,
    /// ASCII-serialized origins (`scheme://host[:port]`, lower case, default
    /// port omitted).
    List(Vec<String>),
}

impl Default for AllowedOrigins {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

impl AllowedOrigins {
    /// Parse a comma-separated origin list, or `*`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let entries: Vec<&str> = raw
            .split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .collect();
        if entries == ["*"] {
            return Ok(Self::Any);
        }
        entries
            .into_iter()
            .map(|entry| {
                let url = url::Url::parse(entry)
                    .map_err(|e| format!("MCP_ALLOWED_ORIGINS: {entry:?}: {e}"))?;
                let origin = url.origin();
                if !origin.is_tuple()
                    || url.path() != "/"
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(format!(
                        "MCP_ALLOWED_ORIGINS: {entry:?} is not an origin (scheme://host[:port])"
                    ));
                }
                Ok(origin.ascii_serialization())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Self::List)
    }

    /// True when no browser origin is allowed.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::List(list) if list.is_empty())
    }

    fn allows(&self, origin: &str) -> bool {
        match self {
            Self::Any => true,
            Self::List(list) => url::Url::parse(origin)
                .ok()
                .map(|url| url.origin())
                .filter(url::Origin::is_tuple)
                .is_some_and(|origin| list.contains(&origin.ascii_serialization())),
        }
    }
}

/// Which revision of the transport a request follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    /// `2026-07-28`: request headers checked, responses decorated.
    Modern,
    /// `2025-11-25`, `2024-11-05` or no version header: served as before.
    Legacy,
}

/// Check a POSTed message against the transport rules before it reaches the
/// endpoint's own handling (and before authentication). `message` is the
/// parsed body, or `None` when it is not JSON; the endpoint reports that.
pub fn check(
    state: &AppState,
    headers: &HeaderMap,
    message: Option<&Value>,
) -> Result<Era, Rejection> {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let allowed = origin
            .to_str()
            .is_ok_and(|origin| state.mcp_allowed_origins.allows(origin));
        if !allowed {
            reject("origin");
            return Err(Rejection {
                status: StatusCode::FORBIDDEN,
                id: None,
                code: -32600,
                message: "Origin not allowed".to_string(),
                data: None,
            });
        }
    }
    let message = message.filter(|m| m.is_object());
    let id = message.and_then(|m| m.get("id")).cloned();
    let header_version = match headers.get("mcp-protocol-version") {
        None => None,
        Some(value) => {
            let version = value.to_str().unwrap_or_default().trim();
            if !MCP_SUPPORTED_VERSIONS.contains(&version) {
                reject("unsupported_protocol_version");
                return Err(Rejection {
                    status: StatusCode::BAD_REQUEST,
                    id,
                    code: UNSUPPORTED_PROTOCOL_VERSION,
                    message: "Unsupported protocol version".to_string(),
                    data: Some(
                        json!({ "supported": MCP_SUPPORTED_VERSIONS, "requested": version }),
                    ),
                });
            }
            Some(version)
        }
    };
    let Some(message) = message else {
        return Ok(era_of(header_version));
    };
    let meta_version = message["params"]["_meta"][PROTOCOL_VERSION_META].as_str();
    match (header_version, meta_version) {
        (None, Some(_)) => {
            return Err(mismatch(id, "MCP-Protocol-Version header is required"));
        }
        (Some(header), Some(meta)) if header != meta.trim() => {
            return Err(mismatch(
                id,
                format!(
                    "Header mismatch: MCP-Protocol-Version header value '{header}' does not match body value '{meta}'"
                ),
            ));
        }
        _ => {}
    }
    let era = era_of(header_version);
    if era == Era::Modern {
        check_method_headers(headers, message, id)?;
    }
    Ok(era)
}

fn era_of(header_version: Option<&str>) -> Era {
    if header_version == Some(MCP_MODERN_VERSION) {
        Era::Modern
    } else {
        Era::Legacy
    }
}

/// `Mcp-Method` on every request, `Mcp-Name` where the method names a target.
/// The revision leaves notification headers undefined, so a notification is
/// only held to a header it does send.
fn check_method_headers(
    headers: &HeaderMap,
    message: &Value,
    id: Option<Value>,
) -> Result<(), Rejection> {
    let method = message["method"].as_str().unwrap_or_default();
    let is_request = id.is_some();
    match header_text(headers, "mcp-method") {
        Some(value) if value != method => {
            return Err(mismatch(
                id,
                format!("Header mismatch: Mcp-Method header value '{value}' does not match body value '{method}'"),
            ));
        }
        None if is_request => return Err(mismatch(id, "Mcp-Method header is required")),
        _ => {}
    }
    let target = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return Ok(()),
    };
    let expected = message["params"][target].as_str().unwrap_or_default();
    match headers.get("mcp-name").map(|v| decode_name(v.as_bytes())) {
        Some(Some(value)) if value == expected => Ok(()),
        Some(value) => Err(mismatch(
            id,
            format!(
                "Header mismatch: Mcp-Name header value '{}' does not match body value '{expected}'",
                value.unwrap_or_default()
            ),
        )),
        None if is_request => Err(mismatch(id, "Mcp-Name header is required")),
        None => Ok(()),
    }
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|v| v.to_str().unwrap_or_default().to_string())
}

/// A header value, decoding the `=?base64?...?=` form clients use for names
/// that are not plain ASCII. `None` when the value cannot be decoded.
fn decode_name(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    match text
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    {
        Some(encoded) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        None => Some(text.to_string()),
    }
}

fn mismatch(id: Option<Value>, message: impl Into<String>) -> Rejection {
    reject("header_mismatch");
    Rejection {
        status: StatusCode::BAD_REQUEST,
        id,
        code: HEADER_MISMATCH,
        message: message.into(),
        data: None,
    }
}

/// A request refused by the transport rules, before the endpoint saw it.
#[derive(Debug)]
pub struct Rejection {
    status: StatusCode,
    id: Option<Value>,
    code: i64,
    message: String,
    data: Option<Value>,
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        rpc_error(self.status, self.id, self.code, self.message, self.data)
    }
}

fn reject(reason: &str) {
    orchestrator_observability::incr(&format!("mcp_transport_rejected_{reason}_total"));
}

/// Apply the response rules of the request's era to an endpoint's response.
pub async fn finish(era: Era, method: &str, response: Response) -> Response {
    if era == Era::Legacy || response.status() == StatusCode::ACCEPTED {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_RESPONSE_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut message) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if message["error"]["code"] == METHOD_NOT_FOUND {
        parts.status = StatusCode::NOT_FOUND;
    }
    if let Some(result) = message.get_mut("result").and_then(Value::as_object_mut) {
        result
            .entry("resultType")
            .or_insert_with(|| json!("complete"));
        let ttl = match method {
            "server/discover"
            | "tools/list"
            | "prompts/list"
            | "resources/list"
            | "resources/templates/list" => Some(LIST_TTL_MS),
            "resources/read" => Some(0),
            _ => None,
        };
        if let Some(ttl) = ttl {
            result.entry("ttlMs").or_insert_with(|| json!(ttl));
            // Responses depend on the caller's credentials.
            result
                .entry("cacheScope")
                .or_insert_with(|| json!("private"));
        }
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(message.to_string()))
}

/// A JSON-RPC error response; `id: None` leaves the member out, as the spec
/// does for errors that answer no particular request.
pub fn rpc_error(
    status: StatusCode,
    id: Option<Value>,
    code: i64,
    message: impl Into<String>,
    data: Option<Value>,
) -> Response {
    let mut error = json!({ "code": code, "message": message.into() });
    if let Some(data) = data {
        error["data"] = data;
    }
    let mut body = json!({ "jsonrpc": "2.0", "error": error });
    if let Some(id) = id {
        body["id"] = id;
    }
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_compared_in_ascii_serialized_form() {
        let origins =
            AllowedOrigins::parse("https://Agent.Example:443, http://localhost:6274").unwrap();
        assert!(origins.allows("https://agent.example"));
        assert!(origins.allows("http://localhost:6274"));
        assert!(!origins.allows("http://localhost:6275"));
        assert!(!origins.allows("null"));
    }

    #[test]
    fn base64_names_are_decoded() {
        assert_eq!(
            decode_name(b"=?base64?Z2V0X2NhcnQ=?=").as_deref(),
            Some("get_cart")
        );
        assert_eq!(decode_name(b"get_cart").as_deref(), Some("get_cart"));
        assert_eq!(decode_name(b"=?base64?!!?="), None);
    }
}
