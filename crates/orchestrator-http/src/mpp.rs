//! MPP: the `Payment` authentication scheme (draft-httpauth-payment) on
//! checkout, over HTTP and over MCP.
//!
//! An MPP checkout without a credential is answered with a challenge that is
//! HMAC-bound to the realm, payment method, intent, amount, an expiry, and a
//! digest of the request. A credential that answers a challenge for this exact
//! request is used once, handed to the payment provider (which verifies the
//! method-specific proof), and answered with a receipt.
//!
//! - **HTTP** (`POST /api/v1/checkout/execute`): `402` with
//!   `WWW-Authenticate: Payment`, bound to the body's `Content-Digest`. API
//!   authentication already uses `Authorization`, so challenges select the
//!   `Payment-Authorization` header for the credential; the receipt is the
//!   `Payment-Receipt` header.
//! - **MCP** (`execute_checkout` on `POST /api/v1/mcp/message`): the MPP MCP
//!   transport's JSON-RPC error `-32042` with `data.challenges`, bound to the
//!   digest of the JCS-canonical tool `arguments`; the credential arrives in
//!   `params._meta["org.paymentauth/credential"]` and the receipt goes in
//!   `result._meta["org.paymentauth/receipt"]`. A refused proof is `-32043`.

use axum::{
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use orchestrator_api::mpp::{encode_json, MppChallenge, MppCredential, MppReceipt};
use orchestrator_core::contract::{
    CheckoutRequest, PaymentIntent, PaymentMethodType, TransactionResult, TransactionStatus,
};
use orchestrator_mcp::{JsonRpcRequest, JsonRpcResponse};
use serde_json::{json, Value};
use std::time::Instant;

use crate::error::ApiError;
use crate::state::AppState;

const CREDENTIAL_HEADER: &str = "Payment-Authorization";
const PROBLEM_BASE: &str = "https://paymentauth.org/problems/";
/// MPP MCP transport: JSON-RPC error for a tool call that needs payment.
const MCP_PAYMENT_REQUIRED: i64 = -32042;
/// MPP MCP transport: JSON-RPC error for a proof the payment method refused.
const MCP_VERIFICATION_FAILED: i64 = -32043;
const MCP_CREDENTIAL_META: &str = "org.paymentauth/credential";
const MCP_RECEIPT_META: &str = "org.paymentauth/receipt";
/// The one native MCP tool that charges.
const MCP_PAID_TOOL: &str = "execute_checkout";

/// Challenge secret, realm and challenge lifetime. Debug never shows the secret.
#[derive(Clone)]
pub struct MppSettings {
    secret: Vec<u8>,
    realm: String,
    ttl_secs: u64,
}

impl std::fmt::Debug for MppSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MppSettings")
            .field("realm", &self.realm)
            .field("ttl_secs", &self.ttl_secs)
            .finish_non_exhaustive()
    }
}

impl MppSettings {
    pub fn new(secret: Vec<u8>, realm: String, ttl_secs: u64) -> Result<Self, String> {
        if secret.is_empty() {
            return Err("the MPP challenge secret must not be empty".into());
        }
        if realm.is_empty() || !realm.bytes().all(|b| (33..127).contains(&b) && b != b'"') {
            return Err("the MPP realm must be printable ASCII without spaces or quotes".into());
        }
        if ttl_secs == 0 || ttl_secs > 3600 {
            return Err("the MPP challenge lifetime must be 1 to 3600 seconds".into());
        }
        Ok(Self {
            secret,
            realm,
            ttl_secs,
        })
    }

    pub fn realm(&self) -> &str {
        &self.realm
    }
}

/// Where a challenge was issued; names the metrics and selects the
/// credential's carrier.
#[derive(Clone, Copy)]
enum Transport {
    Http,
    Mcp,
}

impl Transport {
    /// Count `mpp_<what>_total`, and for MCP also `mpp_mcp_<what>_total`.
    fn count(self, what: &str) {
        orchestrator_observability::incr(&format!("mpp_{what}_total"));
        if let Transport::Mcp = self {
            orchestrator_observability::incr(&format!("mpp_mcp_{what}_total"));
        }
    }

    fn check_operation(self) -> &'static str {
        match self {
            Transport::Http => "mpp_credential_check",
            Transport::Mcp => "mpp_mcp_credential_check",
        }
    }

    /// HTTP names the header to carry the credential; MCP uses `_meta`.
    fn credential_header(self) -> Option<String> {
        match self {
            Transport::Http => Some(CREDENTIAL_HEADER.to_string()),
            Transport::Mcp => None,
        }
    }
}

/// The request a challenge is bound to: what is charged and the bytes digested.
struct Bound {
    transport: Transport,
    intent: PaymentIntent,
    currency: String,
    bytes: Vec<u8>,
}

impl Bound {
    /// The challenge this request deserves, freshly bound.
    fn challenge(&self, settings: &MppSettings) -> Result<MppChallenge, ApiError> {
        let (Some(method), Some(kind)) = (
            self.intent.mpp_method.clone(),
            self.intent.mpp_intent.clone(),
        ) else {
            return Err(ApiError::BadRequest(
                "mpp_method and mpp_intent are required for payment_method_type=mpp".into(),
            ));
        };
        let charge = json!({
            "amount": self.intent.amount_minor.to_string(),
            "currency": self.currency.to_ascii_lowercase(),
        });
        let expires = jiff::Timestamp::now()
            .checked_add(jiff::SignedDuration::from_secs(settings.ttl_secs as i64))
            .map_err(|_| ApiError::Internal)?;
        let mut challenge = MppChallenge {
            id: String::new(),
            realm: settings.realm.clone(),
            method,
            intent: kind,
            request: encode_json(&charge).map_err(|_| ApiError::Internal)?,
            expires: Some(expires.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()),
            digest: Some(orchestrator_api::content_digest(&self.bytes)),
            // A per-challenge nonce: without it two challenges for the same request
            // in the same second would share an id, and the second would already be used.
            opaque: Some(
                encode_json(&json!({ "nonce": uuid::Uuid::new_v4().simple().to_string() }))
                    .map_err(|_| ApiError::Internal)?,
            ),
            header: self.transport.credential_header(),
            description: None,
        };
        challenge.bind(&settings.secret).map_err(|e| {
            ApiError::BadRequestWithCode(e.to_string(), "method-unsupported".into())
        })?;
        Ok(challenge)
    }
}

/// What checking a presented credential decided.
enum Check {
    /// Valid, unexpired, and now claimed: this is the challenge it answered.
    Accepted(Box<MppChallenge>),
    /// Refused with this problem type and detail.
    Refused(&'static str, &'static str),
}

/// Check a decoded credential (`None`: it could not be decoded) against the
/// challenge this request would get, and claim it once.
async fn check_credential(
    settings: &MppSettings,
    state: &AppState,
    fresh: &MppChallenge,
    bound: &Bound,
    credential: Option<&MppCredential>,
) -> Result<Check, ApiError> {
    let Some(credential) = credential else {
        return Ok(Check::Refused(
            "malformed-credential",
            "The credential could not be decoded.",
        ));
    };
    let echoed = &credential.challenge;
    if echoed.realm != fresh.realm
        || echoed.method != fresh.method
        || echoed.intent != fresh.intent
        || echoed.request != fresh.request
        || echoed.header != fresh.header
    {
        return Ok(Check::Refused(
            "invalid-challenge",
            "The credential answers a different challenge.",
        ));
    }
    let now = jiff::Timestamp::now().as_second();
    if let Err(error) = echoed.validate_request(&settings.secret, now, &bound.bytes) {
        return Ok(if error.0 == "challenge expired" {
            Check::Refused("payment-expired", "The challenge has expired.")
        } else {
            Check::Refused(
                "invalid-challenge",
                "The challenge was not issued for this request.",
            )
        });
    }

    let expires_at = echoed
        .expires
        .as_deref()
        .and_then(|v| v.parse::<jiff::Timestamp>().ok())
        .map_or(now + settings.ttl_secs as i64, |t| t.as_second());
    let first_use = state
        .facade
        .claim_payment_challenge(&format!("mpp:{}", echoed.id), expires_at)
        .await?;
    if !first_use {
        return Ok(Check::Refused(
            "invalid-challenge",
            "The challenge has already been used.",
        ));
    }
    Ok(Check::Accepted(Box::new(echoed.clone())))
}

/// RFC 9457 problem details for a refusal (or the first challenge).
fn problem(problem: &str, detail: &str) -> Value {
    json!({
        "type": format!("{PROBLEM_BASE}{problem}"),
        "title": "Payment Required",
        "status": 402,
        "detail": detail,
    })
}

/// Count a challenge and, unless it is the first one, the refusal behind it.
fn count_challenge(transport: Transport, problem: &str) {
    transport.count("challenge_issued");
    if problem != "payment-required" {
        transport.count(&format!(
            "credential_rejected_{}",
            problem.replace('-', "_")
        ));
    }
}

/// The receipt for a settled checkout.
fn receipt(method: String, challenge_id: String, result: &TransactionResult) -> MppReceipt {
    MppReceipt {
        status: "success".into(),
        method,
        timestamp: jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
        reference: result
            .payment_reference
            .clone()
            .unwrap_or_else(|| result.transaction_id.clone()),
        challenge_id,
    }
}

// --- HTTP -------------------------------------------------------------------

/// What the gate decided for one checkout request.
pub(crate) enum Gate {
    /// The credential checked out and was claimed; run checkout with it.
    Paid(Box<Paid>),
    /// Answer with this response instead of running checkout.
    Respond(Response),
}

pub(crate) struct Paid {
    settings: MppSettings,
    challenge: MppChallenge,
    bound: Bound,
}

/// `402` with a fresh challenge and an RFC 9457 problem body.
fn payment_required(
    challenge: &MppChallenge,
    kind: &str,
    detail: &str,
) -> Result<Response, ApiError> {
    let www_authenticate = challenge
        .www_authenticate()
        .map_err(|_| ApiError::Internal)?;
    count_challenge(Transport::Http, kind);
    let mut response = (StatusCode::PAYMENT_REQUIRED, Json(problem(kind, detail))).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&www_authenticate).map_err(|_| ApiError::Internal)?,
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    Ok(response)
}

/// Check the `Payment-Authorization` credential on an MPP checkout. On success
/// the credential replaces `token_or_reference`, so the payment provider gets it.
pub(crate) async fn gate(
    settings: &MppSettings,
    state: &AppState,
    request: &mut CheckoutRequest,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Gate, ApiError> {
    let started = Instant::now();
    let outcome = gate_inner(settings, state, request, headers, body).await;
    let status = match &outcome {
        Ok(Gate::Paid(_)) => "accepted",
        Ok(Gate::Respond(_)) => "challenged",
        Err(_) => "error",
    };
    orchestrator_observability::observe_operation(
        Transport::Http.check_operation(),
        status,
        started.elapsed().as_secs_f64(),
    );
    outcome
}

async fn gate_inner(
    settings: &MppSettings,
    state: &AppState,
    request: &mut CheckoutRequest,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Gate, ApiError> {
    let bound = Bound {
        transport: Transport::Http,
        intent: request.payment_intent.clone(),
        currency: request.currency.clone(),
        bytes: body.to_vec(),
    };
    let fresh = bound.challenge(settings)?;
    let reject = |kind: &str, detail: &str| -> Result<Gate, ApiError> {
        payment_required(&fresh, kind, detail).map(Gate::Respond)
    };

    let mut presented = headers.get_all(CREDENTIAL_HEADER).iter();
    let Some(value) = presented.next() else {
        return reject("payment-required", "This checkout requires payment.");
    };
    if presented.next().is_some() {
        return Err(ApiError::BadRequestWithCode(
            "send exactly one Payment credential".into(),
            "bad-request".into(),
        ));
    }
    let Ok(value) = value.to_str() else {
        return reject("malformed-credential", "The credential is not valid text.");
    };
    let credential = MppCredential::from_header(value).ok();
    match check_credential(settings, state, &fresh, &bound, credential.as_ref()).await? {
        Check::Refused(kind, detail) => reject(kind, detail),
        Check::Accepted(challenge) => {
            request.payment_intent.token_or_reference = value
                .split_once(' ')
                .map_or("", |(_, data)| data.trim())
                .to_string();
            Ok(Gate::Paid(Box::new(Paid {
                settings: settings.clone(),
                challenge: *challenge,
                bound,
            })))
        }
    }
}

impl Paid {
    /// Turn the checkout outcome into the response: a receipt when it settled,
    /// a fresh challenge when the payment provider refused the proof.
    pub(crate) fn respond(
        self,
        result: TransactionResult,
        dto: crate::dto::TransactionResultDto,
    ) -> Result<Response, ApiError> {
        match result.status {
            TransactionStatus::AuthFailed => {
                let fresh = self.bound.challenge(&self.settings)?;
                payment_required(
                    &fresh,
                    "verification-failed",
                    "The payment proof was not accepted.",
                )
            }
            TransactionStatus::Completed => {
                let receipt = receipt(self.challenge.method, self.challenge.id, &result)
                    .to_header()
                    .map_err(|_| ApiError::Internal)?;
                Transport::Http.count("receipt_issued");
                let mut response = Json(dto).into_response();
                let headers = response.headers_mut();
                headers.insert(
                    "payment-receipt",
                    HeaderValue::from_str(&receipt).map_err(|_| ApiError::Internal)?,
                );
                headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
                Ok(response)
            }
            _ => Ok(Json(dto).into_response()),
        }
    }
}

// --- MCP --------------------------------------------------------------------

/// What the MCP gate decided for one JSON-RPC request.
pub(crate) enum McpGate {
    /// Not an MPP checkout: handle the request as usual.
    Pass,
    /// The credential checked out and was claimed; run the tool, then
    /// [`McpPaid::respond`].
    Paid(Box<McpPaid>),
    /// Answer with this JSON-RPC error instead of running the tool.
    Respond(JsonRpcResponse),
}

pub(crate) struct McpPaid {
    settings: MppSettings,
    challenge: MppChallenge,
    bound: Bound,
}

/// The `-32042` / `-32043` error carrying a fresh challenge.
fn mcp_payment_error(
    id: Value,
    code: i64,
    challenge: &MppChallenge,
    kind: &str,
    detail: &str,
) -> JsonRpcResponse {
    count_challenge(Transport::Mcp, kind);
    let message = if code == MCP_VERIFICATION_FAILED {
        "Payment Verification Failed"
    } else {
        "Payment Required"
    };
    JsonRpcResponse::error_with_data(
        id,
        code,
        message,
        json!({
            "httpStatus": 402,
            "challenges": [challenge],
            "problem": problem(kind, detail),
        }),
    )
}

/// Check the `_meta` credential on an MPP `execute_checkout` tool call. On
/// success the credential, base64url-encoded as over HTTP, replaces
/// `payment_intent.token_or_reference`, so the payment provider gets it.
pub(crate) async fn mcp_gate(
    settings: &MppSettings,
    state: &AppState,
    request: &mut JsonRpcRequest,
) -> McpGate {
    let started = Instant::now();
    let outcome = mcp_gate_inner(settings, state, request).await;
    let status = match &outcome {
        McpGate::Pass => None,
        McpGate::Paid(_) => Some("accepted"),
        McpGate::Respond(response) => match response.error.as_ref().map(|e| e.code) {
            Some(MCP_PAYMENT_REQUIRED) => Some("challenged"),
            _ => Some("error"),
        },
    };
    if let Some(status) = status {
        orchestrator_observability::observe_operation(
            Transport::Mcp.check_operation(),
            status,
            started.elapsed().as_secs_f64(),
        );
    }
    outcome
}

async fn mcp_gate_inner(
    settings: &MppSettings,
    state: &AppState,
    request: &mut JsonRpcRequest,
) -> McpGate {
    let Some(params) = request.params.as_mut() else {
        return McpGate::Pass;
    };
    if request.method != "tools/call" || params["name"] != MCP_PAID_TOOL {
        return McpGate::Pass;
    }
    // Arguments the tool would refuse anyway are left for it to refuse.
    let Ok(intent) =
        serde_json::from_value::<PaymentIntent>(params["arguments"]["payment_intent"].clone())
    else {
        return McpGate::Pass;
    };
    let Some(currency) = params["arguments"]["currency"].as_str() else {
        return McpGate::Pass;
    };
    if intent.payment_method_type != Some(PaymentMethodType::Mpp) {
        return McpGate::Pass;
    }
    let id = request.id.clone();
    let internal = |id: Value| {
        McpGate::Respond(JsonRpcResponse::error(
            id,
            orchestrator_mcp::INTERNAL_ERROR,
            "internal error",
        ))
    };
    let Ok(bytes) = serde_jcs::to_vec(&params["arguments"]) else {
        return internal(id);
    };
    let bound = Bound {
        transport: Transport::Mcp,
        intent,
        currency: currency.to_string(),
        bytes,
    };
    let fresh = match bound.challenge(settings) {
        Ok(challenge) => challenge,
        Err(ApiError::Internal) => return internal(id),
        Err(error) => {
            return McpGate::Respond(JsonRpcResponse::error(
                id,
                orchestrator_mcp::INVALID_PARAMS,
                error.to_string(),
            ))
        }
    };
    let reject = |kind: &str, detail: &str| {
        McpGate::Respond(mcp_payment_error(
            id.clone(),
            MCP_PAYMENT_REQUIRED,
            &fresh,
            kind,
            detail,
        ))
    };

    let Some(presented) = params
        .get("_meta")
        .and_then(|meta| meta.get(MCP_CREDENTIAL_META))
        .filter(|value| !value.is_null())
    else {
        return reject("payment-required", "This checkout requires payment.");
    };
    let credential = serde_json::from_value::<MppCredential>(presented.clone()).ok();
    let checked = check_credential(settings, state, &fresh, &bound, credential.as_ref()).await;
    match checked {
        Err(_) => internal(id),
        Ok(Check::Refused(kind, detail)) => reject(kind, detail),
        Ok(Check::Accepted(challenge)) => {
            let Some(token) = credential.as_ref().and_then(|c| encode_json(c).ok()) else {
                return internal(id);
            };
            params["arguments"]["payment_intent"]["token_or_reference"] = Value::String(token);
            McpGate::Paid(Box::new(McpPaid {
                settings: settings.clone(),
                challenge: *challenge,
                bound,
            }))
        }
    }
}

impl McpPaid {
    /// Turn the tool's answer into the response: the receipt in `result._meta`
    /// when checkout settled, `-32043` with a fresh challenge when the payment
    /// provider refused the proof.
    pub(crate) fn respond(self, mut response: JsonRpcResponse) -> JsonRpcResponse {
        let Some(result) = response.result.as_mut() else {
            return response;
        };
        let Ok(settled) = serde_json::from_value::<TransactionResult>(result.clone()) else {
            return response;
        };
        match settled.status {
            TransactionStatus::AuthFailed => match self.bound.challenge(&self.settings) {
                Ok(fresh) => mcp_payment_error(
                    response.id,
                    MCP_VERIFICATION_FAILED,
                    &fresh,
                    "verification-failed",
                    "The payment proof was not accepted.",
                ),
                Err(_) => JsonRpcResponse::error(
                    response.id,
                    orchestrator_mcp::INTERNAL_ERROR,
                    "internal error",
                ),
            },
            TransactionStatus::Completed => {
                let receipt = receipt(self.challenge.method, self.challenge.id, &settled);
                if let Some(object) = result.as_object_mut() {
                    let meta = object.entry("_meta").or_insert_with(|| json!({}));
                    if let Some(meta) = meta.as_object_mut() {
                        meta.insert(MCP_RECEIPT_META.to_string(), json!(receipt));
                        Transport::Mcp.count("receipt_issued");
                    }
                }
                response
            }
            _ => response,
        }
    }
}
